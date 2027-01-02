//! Vapor Superworkspace discovery.
//!
//! Development storage follows the modeled hierarchy:
//!
//! Vapor Superworkspace
//! ├── Container Repo
//! │   └── Source Repo / Vapor Workspace
//! │       └── Vapor Project
//! └── Source Repo / Vapor Workspace
//!     └── Vapor Project
//!
//! A Superworkspace is a local checkout container and is not itself a Git
//! repository or source-bearing Vapor identity.
//!
//! Container Repos are traversed only through the Source Repo paths explicitly
//! declared by their `.gitmodules`. Vapor does not recursively scan arbitrary
//! filesystem descendants looking for repositories.
//!
//! Repositories may be direct children of a Superworkspace or direct children
//! of its explicit `sources/` directory. No other descendants are scanned.
//!
//! A Superworkspace-local `.vaporignore` may exclude checked-out repositories
//! from the active local development view. This is local development-storage
//! configuration only; it does not define canonical ecosystem membership,
//! publication state, or Git tracking.

use crate::{VaporProject, VaporWorkspace, WORKSPACE_MANIFEST_FILE_NAME};
use std::collections::BTreeSet;
use std::fmt;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

const GITMODULES_FILE: &str = ".gitmodules";
const VAPOR_IGNORE_FILE: &str = ".vaporignore";
const SOURCES_DIRECTORY: &str = "sources";
pub const SUPERWORKSPACE_MANIFEST_FILE_NAME: &str = "Superworkspace.vapor.toml";

#[derive(Debug, Clone)]
pub struct VaporSuperworkspace {
    pub root: PathBuf,
    pub repositories: Vec<SuperworkspaceRepository>,
    pub projects: Vec<SuperworkspaceProject>,
}

#[derive(Debug, Clone)]
pub struct SuperworkspaceRepository {
    /// Path-like display name relative to the Superworkspace.
    ///
    /// Examples:
    ///
    /// - `Vapor-Client`
    /// - `Vapor-Client/Vapor`
    /// - `Vapor-Client/Vapor-Examples`
    pub name: String,

    pub root: PathBuf,

    pub kind: SuperworkspaceRepositoryKind,
}

#[derive(Debug, Clone)]
pub enum SuperworkspaceRepositoryKind {
    ContainerRepo,

    VaporWorkspace,

    IncompatibleVaporWorkspace { message: String },
}

impl fmt::Display for SuperworkspaceRepositoryKind {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::ContainerRepo => "Container Repo",

            Self::VaporWorkspace => "Vapor Workspace",

            Self::IncompatibleVaporWorkspace { .. } => "incompatible Vapor Workspace",
        })
    }
}

#[derive(Debug, Clone)]
pub struct SuperworkspaceProject {
    pub repository: String,
    pub project: VaporProject,
}

#[derive(Debug, Clone, Default)]
struct VaporIgnore {
    entries: Vec<String>,
}

impl VaporIgnore {
    fn load(superworkspace_root: &Path) -> Result<Self, SuperworkspaceError> {
        let path = superworkspace_root.join(VAPOR_IGNORE_FILE);

        let source = match fs::read_to_string(&path) {
            Ok(source) => source,

            Err(source) if source.kind() == io::ErrorKind::NotFound => {
                return Ok(Self::default());
            }

            Err(source) => {
                return Err(SuperworkspaceError::Io { path, source });
            }
        };

        let mut entries = source
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty() && !line.starts_with('#'))
            .map(normalize_ignore_path)
            .filter(|entry| !entry.is_empty())
            .collect::<Vec<_>>();

        entries.sort();
        entries.dedup();

        Ok(Self { entries })
    }

    fn ignores(&self, relative_path: &str) -> bool {
        let relative_path = normalize_ignore_path(relative_path);

        self.entries.iter().any(|entry| {
            relative_path == *entry
                || relative_path
                    .strip_prefix(entry)
                    .is_some_and(|suffix| suffix.starts_with('/'))
        })
    }
}

impl VaporSuperworkspace {
    /// Create or adopt an explicit canonical Superworkspace root.
    pub fn setup(root: &Path) -> Result<Self, SuperworkspaceError> {
        Self::setup_with_marker_status(root).map(|(workspace, _)| workspace)
    }

    /// Create or adopt an explicit canonical Superworkspace root and report
    /// whether this call created its marker. Marker creation is exclusive and
    /// atomic so concurrent setup callers never truncate one another's file.
    pub(crate) fn setup_with_marker_status(
        root: &Path,
    ) -> Result<(Self, bool), SuperworkspaceError> {
        if root.exists() && !root.is_dir() {
            return Err(SuperworkspaceError::InvalidStart {
                path: root.to_path_buf(),
            });
        }

        fs::create_dir_all(root).map_err(|source| SuperworkspaceError::Io {
            path: root.to_path_buf(),
            source,
        })?;

        let root = fs::canonicalize(root).map_err(|source| SuperworkspaceError::Io {
            path: root.to_path_buf(),
            source,
        })?;

        if is_container_repo(&root) || is_vapor_workspace(&root) {
            return Err(SuperworkspaceError::InvalidStart { path: root });
        }

        let manifest = root.join(SUPERWORKSPACE_MANIFEST_FILE_NAME);
        let marker_created = create_superworkspace_marker(&manifest)?;

        let workspace = match Self::load_candidate(&root) {
            Ok(Some(workspace)) => workspace,
            Ok(None) => {
                return Err(SuperworkspaceError::NotFound {
                    start: root.clone(),
                });
            }
            Err(error) if marker_created => {
                return Err(SuperworkspaceError::MarkerCreatedButLoadFailed {
                    marker_path: manifest,
                    message: error.to_string(),
                });
            }
            Err(error) => return Err(error),
        };
        Ok((workspace, marker_created))
    }

    /// Discover the nearest Vapor Superworkspace containing `start`.
    ///
    /// A candidate:
    ///
    /// - is not itself a Container Repo;
    /// - is not itself a Vapor Workspace;
    /// - directly contains a Container Repo or Vapor Workspace, or declares a
    ///   Superworkspace manifest and contains one under `sources/`.
    ///
    /// Container Repo members are subsequently discovered through their
    /// declared `.gitmodules` paths.
    pub fn discover_from(start: &Path) -> Result<Self, SuperworkspaceError> {
        let start = fs::canonicalize(start).map_err(|source| SuperworkspaceError::Io {
            path: start.to_path_buf(),
            source,
        })?;

        let start_directory = if start.is_dir() {
            start.clone()
        } else {
            start
                .parent()
                .ok_or_else(|| SuperworkspaceError::InvalidStart {
                    path: start.clone(),
                })?
                .to_path_buf()
        };

        for candidate in start_directory.ancestors() {
            if is_container_repo(candidate) || is_vapor_workspace(candidate) {
                continue;
            }

            if let Some(superworkspace) = Self::load_candidate(candidate)? {
                return Ok(superworkspace);
            }
        }

        Err(SuperworkspaceError::NotFound {
            start: start_directory,
        })
    }

    fn load_candidate(root: &Path) -> Result<Option<Self>, SuperworkspaceError> {
        let explicit = root.join(SUPERWORKSPACE_MANIFEST_FILE_NAME).is_file();
        if !explicit
            && root
                .file_name()
                .is_some_and(|name| name == SOURCES_DIRECTORY)
            && root
                .parent()
                .is_some_and(|parent| parent.join(SUPERWORKSPACE_MANIFEST_FILE_NAME).is_file())
        {
            return Ok(None);
        }
        let ignore = VaporIgnore::load(root)?;

        let mut repositories = Vec::new();

        let mut projects = Vec::new();

        let mut seen_roots = BTreeSet::new();

        let mut candidate_roots = Vec::new();
        for directory in [
            Some(root),
            explicit.then(|| root.join(SOURCES_DIRECTORY)).as_deref(),
        ]
        .into_iter()
        .flatten()
        {
            if !directory.is_dir() {
                continue;
            }
            let entries = fs::read_dir(directory).map_err(|source| SuperworkspaceError::Io {
                path: directory.to_path_buf(),
                source,
            })?;
            for entry in entries {
                let entry = entry.map_err(|source| SuperworkspaceError::Io {
                    path: directory.to_path_buf(),
                    source,
                })?;
                candidate_roots.push(entry.path());
            }
        }

        for repository_root in candidate_roots {
            if !repository_root.is_dir() {
                continue;
            }

            let name = relative_display_name(root, &repository_root);

            if ignore.ignores(&name) {
                continue;
            }

            if is_container_repo(&repository_root) {
                register_container_repo(
                    root,
                    &repository_root,
                    name,
                    &ignore,
                    &mut repositories,
                    &mut projects,
                    &mut seen_roots,
                )?;

                continue;
            }

            if is_vapor_workspace(&repository_root) {
                register_workspace(
                    &repository_root,
                    name,
                    &mut repositories,
                    &mut projects,
                    &mut seen_roots,
                )?;
            }
        }

        if repositories.is_empty() && !explicit {
            return Ok(None);
        }

        repositories.sort_by(|left, right| left.name.cmp(&right.name));

        projects.sort_by(|left, right| {
            left.repository
                .cmp(&right.repository)
                .then_with(|| left.project.name.cmp(&right.project.name))
        });

        Ok(Some(Self {
            root: root.to_path_buf(),
            repositories,
            projects,
        }))
    }
}

fn create_superworkspace_marker(path: &Path) -> Result<bool, SuperworkspaceError> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_file() => return Ok(false),
        Ok(_) => return Err(invalid_marker_path(path)),
        Err(source) if source.kind() == io::ErrorKind::NotFound => {}
        Err(source) => {
            return Err(SuperworkspaceError::Io {
                path: path.to_path_buf(),
                source,
            });
        }
    }

    let parent = path.parent().ok_or_else(|| SuperworkspaceError::Io {
        path: path.to_path_buf(),
        source: io::Error::new(io::ErrorKind::InvalidInput, "marker path has no parent"),
    })?;
    let mut temporary =
        tempfile::NamedTempFile::new_in(parent).map_err(|source| SuperworkspaceError::Io {
            path: parent.to_path_buf(),
            source,
        })?;
    temporary
        .write_all(b"schema = 1\n\n[superworkspace]\n")
        .and_then(|()| temporary.as_file().sync_all())
        .map_err(|source| SuperworkspaceError::Io {
            path: temporary.path().to_path_buf(),
            source,
        })?;

    match temporary.persist_noclobber(path) {
        Ok(_) => Ok(true),
        Err(error) if error.error.kind() == io::ErrorKind::AlreadyExists => {
            match fs::symlink_metadata(path) {
                Ok(metadata) if metadata.file_type().is_file() => Ok(false),
                Ok(_) => Err(invalid_marker_path(path)),
                Err(source) => Err(SuperworkspaceError::Io {
                    path: path.to_path_buf(),
                    source,
                }),
            }
        }
        Err(error) => Err(SuperworkspaceError::Io {
            path: path.to_path_buf(),
            source: error.error,
        }),
    }
}

fn invalid_marker_path(path: &Path) -> SuperworkspaceError {
    SuperworkspaceError::Io {
        path: path.to_path_buf(),
        source: io::Error::new(
            io::ErrorKind::InvalidData,
            "an existing Superworkspace marker path is not a regular file",
        ),
    }
}

fn register_container_repo(
    superworkspace_root: &Path,
    container_root: &Path,
    name: String,
    ignore: &VaporIgnore,
    repositories: &mut Vec<SuperworkspaceRepository>,
    projects: &mut Vec<SuperworkspaceProject>,
    seen_roots: &mut BTreeSet<PathBuf>,
) -> Result<(), SuperworkspaceError> {
    let canonical = canonical_or_original(container_root);

    if !seen_roots.insert(canonical) {
        return Ok(());
    }

    repositories.push(SuperworkspaceRepository {
        name,
        root: container_root.to_path_buf(),
        kind: SuperworkspaceRepositoryKind::ContainerRepo,
    });

    let submodules = container_submodule_paths(container_root)?;

    for relative_path in submodules {
        if relative_path.is_absolute() {
            return Err(SuperworkspaceError::InvalidContainerRepo {
                container: container_root.to_path_buf(),
                message: format!("submodule path `{}` is absolute", relative_path.display()),
            });
        }

        let workspace_root = container_root.join(&relative_path);

        let name = relative_display_name(superworkspace_root, &workspace_root);

        if ignore.ignores(&name) {
            continue;
        }

        // A declared submodule may not currently be initialized/checked out.
        // That is valid local development-storage state; it simply contributes
        // no local Workspace or Project yet.
        if !workspace_root.is_dir() {
            continue;
        }

        if is_container_repo(&workspace_root) {
            return Err(SuperworkspaceError::NestedContainerRepo {
                container: container_root.to_path_buf(),
                nested: workspace_root,
            });
        }

        if !is_vapor_workspace(&workspace_root) {
            continue;
        }

        register_workspace(&workspace_root, name, repositories, projects, seen_roots)?;
    }

    Ok(())
}

fn register_workspace(
    workspace_root: &Path,
    name: String,
    repositories: &mut Vec<SuperworkspaceRepository>,
    projects: &mut Vec<SuperworkspaceProject>,
    seen_roots: &mut BTreeSet<PathBuf>,
) -> Result<(), SuperworkspaceError> {
    let canonical = canonical_or_original(workspace_root);

    if !seen_roots.insert(canonical) {
        return Ok(());
    }

    match VaporWorkspace::load(workspace_root) {
        Ok(workspace) => {
            for project in workspace.projects {
                projects.push(SuperworkspaceProject {
                    repository: name.clone(),
                    project,
                });
            }

            repositories.push(SuperworkspaceRepository {
                name,
                root: workspace_root.to_path_buf(),
                kind: SuperworkspaceRepositoryKind::VaporWorkspace,
            });
        }

        Err(error) => {
            repositories.push(SuperworkspaceRepository {
                name,
                root: workspace_root.to_path_buf(),
                kind: SuperworkspaceRepositoryKind::IncompatibleVaporWorkspace {
                    message: error.to_string(),
                },
            });
        }
    }

    Ok(())
}

/// Read Source Repo paths from a Container Repo's `.gitmodules`.
///
/// `.gitmodules` is Git config syntax rather than TOML. For the single piece
/// of information Vapor needs here, parsing `path = ...` assignments is both
/// sufficient and avoids spawning Git merely to understand already-authored
/// Container Repo topology.
pub(crate) fn container_submodule_paths(
    container_root: &Path,
) -> Result<Vec<PathBuf>, SuperworkspaceError> {
    let path = container_root.join(GITMODULES_FILE);

    let source = fs::read_to_string(&path).map_err(|source| SuperworkspaceError::Io {
        path: path.clone(),
        source,
    })?;

    let mut paths = Vec::new();

    for line in source.lines() {
        let line = line.trim();

        if line.is_empty()
            || line.starts_with('#')
            || line.starts_with(';')
            || line.starts_with('[')
        {
            continue;
        }

        let Some((key, value)) = line.split_once('=') else {
            continue;
        };

        if key.trim() != "path" {
            continue;
        }

        let value = value.trim();

        let value = value
            .strip_prefix('"')
            .and_then(|value| value.strip_suffix('"'))
            .unwrap_or(value);

        if value.is_empty() {
            return Err(SuperworkspaceError::InvalidContainerRepo {
                container: container_root.to_path_buf(),
                message: "empty submodule path in .gitmodules".to_owned(),
            });
        }

        paths.push(PathBuf::from(value));
    }

    paths.sort();
    paths.dedup();

    Ok(paths)
}

fn relative_display_name(superworkspace_root: &Path, repository_root: &Path) -> String {
    repository_root
        .strip_prefix(superworkspace_root)
        .unwrap_or(repository_root)
        .to_string_lossy()
        .replace('\\', "/")
}

fn normalize_ignore_path(path: &str) -> String {
    path.replace('\\', "/").trim_matches('/').to_owned()
}

fn canonical_or_original(path: &Path) -> PathBuf {
    fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

fn is_container_repo(root: &Path) -> bool {
    root.join(GITMODULES_FILE).is_file()
}

fn is_vapor_workspace(root: &Path) -> bool {
    root.join(WORKSPACE_MANIFEST_FILE_NAME).is_file()
}

#[derive(Debug)]
pub enum SuperworkspaceError {
    InvalidStart {
        path: PathBuf,
    },

    NotFound {
        start: PathBuf,
    },

    InvalidContainerRepo {
        container: PathBuf,
        message: String,
    },

    NestedContainerRepo {
        container: PathBuf,
        nested: PathBuf,
    },

    Io {
        path: PathBuf,
        source: io::Error,
    },

    MarkerCreatedButLoadFailed {
        marker_path: PathBuf,
        message: String,
    },
}

impl fmt::Display for SuperworkspaceError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidStart { path } => {
                write!(
                    formatter,
                    "cannot discover a Vapor Superworkspace from `{}`",
                    path.display()
                )
            }

            Self::NotFound { start } => {
                write!(
                    formatter,
                    "could not find a Vapor Superworkspace containing `{}`",
                    start.display()
                )
            }

            Self::InvalidContainerRepo { container, message } => {
                write!(
                    formatter,
                    "invalid Vapor Container Repo `{}`: {message}",
                    container.display()
                )
            }

            Self::NestedContainerRepo { container, nested } => {
                write!(
                    formatter,
                    "Vapor Container Repo `{}` contains nested Container Repo `{}`; \
                     Container Repos may not be submodules of other Container Repos",
                    container.display(),
                    nested.display()
                )
            }

            Self::Io { path, source } => {
                write!(
                    formatter,
                    "failed to inspect Vapor development storage `{}`: {source}",
                    path.display()
                )
            }

            Self::MarkerCreatedButLoadFailed {
                marker_path,
                message,
            } => write!(
                formatter,
                "{message}; the new Superworkspace marker `{}` remains initialized",
                marker_path.display()
            ),
        }
    }
}

impl std::error::Error for SuperworkspaceError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io { source, .. } => Some(source),

            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn marker_creation_rejects_an_existing_directory_at_the_marker_path() {
        let temporary = tempfile::tempdir().expect("temporary directory");
        let marker = temporary.path().join(SUPERWORKSPACE_MANIFEST_FILE_NAME);
        fs::create_dir(&marker).expect("create conflicting directory");

        let error = create_superworkspace_marker(&marker)
            .expect_err("a directory is not a valid existing marker");

        assert!(matches!(error, SuperworkspaceError::Io { .. }));
    }
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn explicit_sources_directory_is_discovered_without_scanning_other_descendants() {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!("vapor-superworkspace-sources-{stamp}"));
        fs::create_dir_all(root.join("sources/container")).unwrap();
        fs::create_dir_all(root.join("other/hidden")).unwrap();
        fs::write(
            root.join(SUPERWORKSPACE_MANIFEST_FILE_NAME),
            "schema = 1\n\n[superworkspace]\n",
        )
        .unwrap();
        fs::write(root.join("sources/container/.gitmodules"), "").unwrap();
        fs::write(root.join("other/hidden/.gitmodules"), "").unwrap();

        let workspace =
            VaporSuperworkspace::discover_from(&root.join("sources/container")).unwrap();
        assert_eq!(workspace.root, root);
        assert_eq!(workspace.repositories.len(), 1);
        assert_eq!(workspace.repositories[0].name, "sources/container");

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn vapor_ignore_matches_repository_and_descendants() {
        let ignore = VaporIgnore {
            entries: vec![
                "Loo-Cast".to_owned(),
                "Vapor-Client/Vapor-Studio".to_owned(),
            ],
        };

        assert!(ignore.ignores("Loo-Cast",));

        assert!(ignore.ignores("Loo-Cast/something",));

        assert!(ignore.ignores("Vapor-Client/Vapor-Studio",));

        assert!(ignore.ignores("Vapor-Client/Vapor-Studio/crates/foo",));

        assert!(!ignore.ignores("Vapor-Client/Vapor",));

        assert!(!ignore.ignores("Vapor-Client/Vapor-Examples",));
    }
}
