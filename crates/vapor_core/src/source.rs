//! Vapor User Data registration and resolution of source roots.
//!
//! Authored source lives in the canonical Superworkspace, outside the active
//! App Instance and Vapor User Data. User Data remembers the selected
//! Superworkspace, known source roots, and one active source context.
//!
//! One-shot CLI context resolution follows:
//!
//! 1. explicit command source/root;
//! 2. the most-specific known source containing the process working directory;
//! 3. the remembered active source.
//!
//! The raw process working directory is never promoted into Vapor source
//! identity merely because a command happened to be launched there.
//!
//! A future stateful Vapor Shell may insert its session cursor between explicit
//! command context and ambient process working-directory refinement.

use crate::{InstallationError, VaporInstallation, VaporSuperworkspace};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

const SOURCE_STATE_FILE_NAME: &str = "sources.toml";

#[derive(Debug, Clone)]
pub struct SourceState {
    pub superworkspace: Option<PathBuf>,
    pub active: Option<PathBuf>,
    pub known: Vec<PathBuf>,
    pub state_path: PathBuf,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SourceContextSource {
    Explicit,
    WorkingDirectory,
    Active,
}

impl fmt::Display for SourceContextSource {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Explicit => "explicit command context",
            Self::WorkingDirectory => "working directory",
            Self::Active => "remembered active source",
        })
    }
}

#[derive(Debug, Clone)]
pub struct ResolvedSourceContext {
    pub root: PathBuf,
    pub source: SourceContextSource,
}

#[derive(Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
struct PersistedSourceState {
    #[serde(default)]
    superworkspace: Option<PathBuf>,

    active: Option<PathBuf>,

    #[serde(default)]
    known: Vec<PathBuf>,
}

/// Merge two supported source-registration snapshots during migration from
/// App Instance state to shared User Data. The canonical User Data selection
/// wins when both snapshots have one; known roots are unioned so migration
/// does not discard source registrations unique to either snapshot.
pub(crate) fn merge_legacy_source_state_files(
    legacy_path: &Path,
    canonical_path: &Path,
) -> io::Result<bool> {
    let legacy_source = fs::read_to_string(legacy_path)?;
    let canonical_source = fs::read_to_string(canonical_path)?;
    let Ok(legacy) = toml::from_str::<PersistedSourceState>(&legacy_source) else {
        return Ok(false);
    };
    let Ok(canonical) = toml::from_str::<PersistedSourceState>(&canonical_source) else {
        return Ok(false);
    };

    let known = canonical
        .known
        .iter()
        .chain(&legacy.known)
        .cloned()
        .collect::<BTreeSet<_>>();
    let active = canonical
        .active
        .clone()
        .filter(|path| known.contains(path))
        .or_else(|| legacy.active.clone().filter(|path| known.contains(path)));
    let merged = PersistedSourceState {
        superworkspace: canonical
            .superworkspace
            .clone()
            .or(legacy.superworkspace.clone()),
        active,
        known: known.into_iter().collect(),
    };

    if merged == canonical {
        return Ok(true);
    }

    let encoded = toml::to_string_pretty(&merged)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error.to_string()))?;
    let temporary_path = canonical_path.with_file_name(format!(
        ".{SOURCE_STATE_FILE_NAME}.migration-{}.tmp",
        std::process::id()
    ));
    let backup_path = canonical_path.with_file_name(format!(
        ".{SOURCE_STATE_FILE_NAME}.migration-{}.bak",
        std::process::id()
    ));
    let result = (|| -> io::Result<()> {
        let mut temporary = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temporary_path)?;
        use std::io::Write;
        temporary.write_all(encoded.as_bytes())?;
        temporary.sync_all()?;
        fs::set_permissions(&temporary_path, fs::metadata(canonical_path)?.permissions())?;

        // Windows cannot rename a file over an existing destination. Move the
        // old index aside first and restore it if promotion fails.
        fs::rename(canonical_path, &backup_path)?;
        if let Err(error) = fs::rename(&temporary_path, canonical_path) {
            let restore = fs::rename(&backup_path, canonical_path);
            return Err(match restore {
                Ok(()) => error,
                Err(restore_error) => io::Error::new(
                    restore_error.kind(),
                    format!(
                        "{error}; failed to restore the previous source index: {restore_error}"
                    ),
                ),
            });
        }
        fs::remove_file(&backup_path)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temporary_path);
    }
    result?;
    Ok(true)
}

/// Inspect source registration belonging to one Vapor Installation.
pub fn source_state(installation: &VaporInstallation) -> Result<SourceState, SourceError> {
    let state_root = installation
        .ensure_state_root()
        .map_err(SourceError::Installation)?;
    let state_path = state_root.join(SOURCE_STATE_FILE_NAME);
    let persisted = load(&state_path)?;

    Ok(source_state_from_persisted(state_path, persisted))
}

/// Inspect source registration directly from canonical Vapor User Data.
///
/// Standalone setup and removal tools may run after the installed App Instance
/// has already been removed, so they cannot rely on installation discovery.
pub fn source_state_at_user_data_root(user_data_root: &Path) -> Result<SourceState, SourceError> {
    let state_path = user_data_root.join("state").join(SOURCE_STATE_FILE_NAME);
    let persisted = load(&state_path)?;
    Ok(source_state_from_persisted(state_path, persisted))
}

fn source_state_from_persisted(
    state_path: PathBuf,
    persisted: PersistedSourceState,
) -> SourceState {
    SourceState {
        superworkspace: persisted.superworkspace,
        active: persisted.active,
        known: persisted.known,
        state_path,
    }
}

/// Configure the one canonical Superworkspace without changing the active
/// authoring source. The supplied directory is initialized or adopted using
/// Vapor's Superworkspace rules, then persisted in shared User Data state.
pub fn configure_superworkspace(
    installation: &VaporInstallation,
    root: &Path,
) -> Result<VaporSuperworkspace, SourceError> {
    let candidate = fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    validate_superworkspace_location(installation, &candidate)?;

    let superworkspace = VaporSuperworkspace::setup(root)
        .map_err(|error| SourceError::Superworkspace(error.to_string()))?;
    let mut persisted = load_installation_state(installation)?;
    persisted.superworkspace = Some(superworkspace.root.clone());
    // A Superworkspace owns and organizes authored source roots; it is not
    // itself one of those roots. Keeping it in `known` makes the source picker
    // report the Vapor Home as an unavailable source because it has no
    // Workspace.vapor.toml.
    persisted
        .known
        .retain(|known| known != &superworkspace.root);
    save(installation, &persisted)?;
    Ok(superworkspace)
}

/// Return the currently selected source root.
pub fn active_source(installation: &VaporInstallation) -> Result<Option<PathBuf>, SourceError> {
    Ok(source_state(installation)?.active)
}

/// Resolve the effective source root for one one-shot Vapor operation.
pub fn resolve_source_context(
    installation: &VaporInstallation,
    explicit: Option<PathBuf>,
) -> Result<ResolvedSourceContext, SourceError> {
    if let Some(root) = explicit {
        return Ok(ResolvedSourceContext {
            root,
            source: SourceContextSource::Explicit,
        });
    }

    let working_directory = std::env::current_dir().map_err(SourceError::CurrentDirectory)?;

    let state = source_state(installation)?;

    select_source_context(&state, &working_directory).ok_or(SourceError::NoContext {
        working_directory,
        state_path: state.state_path,
    })
}

/// Validate and remember one source root without changing the active source.
pub fn remember_source(
    installation: &VaporInstallation,
    source: &Path,
) -> Result<SourceState, SourceError> {
    let source = fs::canonicalize(source).map_err(|source_error| SourceError::Io {
        path: source.to_path_buf(),
        source: source_error,
    })?;

    if !source.is_dir() {
        return Err(SourceError::NotDirectory { path: source });
    }

    validate_source_location(installation, &source)?;

    crate::VaporWorkspace::load(&source).map_err(|error| SourceError::InvalidWorkspace {
        path: source.clone(),
        message: error.to_string(),
    })?;

    let mut persisted = load_installation_state(installation)?;
    if !persisted.known.contains(&source) {
        persisted.known.push(source);
        persisted.known.sort();
        save(installation, &persisted)?;
    }

    source_state(installation)
}

/// Validate, remember, and select one source root.
pub fn open_source(
    installation: &VaporInstallation,
    source: &Path,
) -> Result<SourceState, SourceError> {
    let source = fs::canonicalize(source).map_err(|source_error| SourceError::Io {
        path: source.to_path_buf(),
        source: source_error,
    })?;

    if !source.is_dir() {
        return Err(SourceError::NotDirectory { path: source });
    }

    validate_source_location(installation, &source)?;

    let state_root = installation
        .ensure_state_root()
        .map_err(SourceError::Installation)?;
    let state_path = state_root.join(SOURCE_STATE_FILE_NAME);
    let mut persisted = load(&state_path)?;

    if !persisted.known.contains(&source) {
        persisted.known.push(source.clone());
        persisted.known.sort();
    }

    persisted.active = Some(source);

    save(installation, &persisted)?;

    source_state(installation)
}

/// Validate that an authored source root is outside the installed App Instance
/// and Vapor User Data. Sources under the canonical Superworkspace are already
/// separate from both roots and remain available across app version changes.
pub fn validate_source_location(
    installation: &VaporInstallation,
    source: &Path,
) -> Result<(), SourceError> {
    let installation_root =
        fs::canonicalize(&installation.root).unwrap_or_else(|_| installation.root.clone());
    let data_root = installation.user_data_root();
    let user_data_root = fs::canonicalize(&data_root).unwrap_or(data_root);
    if source_location_is_allowed(source, &installation_root, &user_data_root) {
        return Ok(());
    }

    Err(SourceError::OverlapsInstallation {
        source: source.to_path_buf(),
        installation: installation_root,
    })
}

fn source_location_is_allowed(
    source: &Path,
    installation_root: &Path,
    user_data_root: &Path,
) -> bool {
    !roots_overlap(source, installation_root) && !roots_overlap(source, user_data_root)
}

fn superworkspace_location_is_allowed(
    candidate: &Path,
    installation_root: &Path,
    user_data_root: &Path,
    canonical_vapor_home: &Path,
) -> bool {
    // Keep compatibility with explicitly selected legacy data roots nested
    // under the source home. The current platform defaults keep them separate.
    let legacy_managed_child = canonical_vapor_home.join("user-data");
    let is_legacy_shared_home = candidate == canonical_vapor_home
        && user_data_root == legacy_managed_child
        && installation_root.starts_with(user_data_root);
    is_legacy_shared_home
        || (!roots_overlap(candidate, installation_root)
            && !roots_overlap(candidate, user_data_root))
}

/// Ensure a registered or requested Superworkspace cannot be erased as part
/// of the replaceable App Instance or Vapor User Data.
pub fn validate_superworkspace_location(
    installation: &VaporInstallation,
    root: &Path,
) -> Result<(), SourceError> {
    let installation_root =
        fs::canonicalize(&installation.root).unwrap_or_else(|_| installation.root.clone());
    let data_root = installation.user_data_root();
    let user_data_root = fs::canonicalize(&data_root).unwrap_or(data_root);
    let candidate = fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let canonical_home = vapor_product_layout::canonical_vapor_home_root()
        .map(|root| fs::canonicalize(&root).unwrap_or(root))
        .unwrap_or_default();
    if !superworkspace_location_is_allowed(
        &candidate,
        &installation_root,
        &user_data_root,
        &canonical_home,
    ) {
        return Err(SourceError::UnsafeSuperworkspace {
            path: candidate,
            installation: installation_root,
            user_data: user_data_root,
        });
    }
    Ok(())
}

/// Clear the active authoring source without unregistering it.
pub fn close_source(installation: &VaporInstallation) -> Result<SourceState, SourceError> {
    let state_root = installation
        .ensure_state_root()
        .map_err(SourceError::Installation)?;
    let state_path = state_root.join(SOURCE_STATE_FILE_NAME);
    let mut persisted = load(&state_path)?;
    if persisted.active.take().is_some() {
        save(installation, &persisted)?;
    }
    source_state(installation)
}

/// Forget one canonical source root without deleting authored files.
pub fn forget_source(
    installation: &VaporInstallation,
    source: &Path,
) -> Result<SourceState, SourceError> {
    let source = fs::canonicalize(source).unwrap_or_else(|_| source.to_path_buf());
    let state_root = installation
        .ensure_state_root()
        .map_err(SourceError::Installation)?;
    let state_path = state_root.join(SOURCE_STATE_FILE_NAME);
    let mut persisted = load(&state_path)?;

    persisted.known.retain(|known| known != &source);

    if persisted.active.as_ref() == Some(&source) {
        persisted.active = None;
    }

    if persisted.superworkspace.as_ref() == Some(&source) {
        persisted.superworkspace = None;
    }

    save(installation, &persisted)?;
    source_state(installation)
}

fn select_source_context(
    state: &SourceState,
    working_directory: &Path,
) -> Option<ResolvedSourceContext> {
    if let Some(root) = state
        .known
        .iter()
        .filter(|root| working_directory.starts_with(root))
        .max_by_key(|root| root.components().count())
    {
        return Some(ResolvedSourceContext {
            root: root.clone(),
            source: SourceContextSource::WorkingDirectory,
        });
    }

    state.active.as_ref().map(|root| ResolvedSourceContext {
        root: root.clone(),
        source: SourceContextSource::Active,
    })
}

fn roots_overlap(left: &Path, right: &Path) -> bool {
    left.starts_with(right) || right.starts_with(left)
}

fn load_installation_state(
    installation: &VaporInstallation,
) -> Result<PersistedSourceState, SourceError> {
    let state_root = installation
        .ensure_state_root()
        .map_err(SourceError::Installation)?;
    load(&state_root.join(SOURCE_STATE_FILE_NAME))
}

fn load(path: &Path) -> Result<PersistedSourceState, SourceError> {
    if !path.is_file() {
        return Ok(PersistedSourceState::default());
    }

    let source = fs::read_to_string(path).map_err(|source| SourceError::Io {
        path: path.to_path_buf(),
        source,
    })?;

    toml::from_str(&source).map_err(|error| SourceError::InvalidState {
        path: path.to_path_buf(),
        message: error.to_string(),
    })
}

fn save(installation: &VaporInstallation, state: &PersistedSourceState) -> Result<(), SourceError> {
    let state_root = installation
        .ensure_state_root()
        .map_err(SourceError::Installation)?;

    let path = state_root.join(SOURCE_STATE_FILE_NAME);

    let source = toml::to_string_pretty(state).map_err(|error| SourceError::Encode {
        message: error.to_string(),
    })?;

    fs::write(&path, source).map_err(|source| SourceError::Io { path, source })
}

#[derive(Debug)]
pub enum SourceError {
    Installation(InstallationError),

    CurrentDirectory(io::Error),

    NoContext {
        working_directory: PathBuf,
        state_path: PathBuf,
    },

    NotDirectory {
        path: PathBuf,
    },

    OverlapsInstallation {
        source: PathBuf,
        installation: PathBuf,
    },

    UnsafeSuperworkspace {
        path: PathBuf,
        installation: PathBuf,
        user_data: PathBuf,
    },

    Superworkspace(String),

    InvalidWorkspace {
        path: PathBuf,
        message: String,
    },

    InvalidState {
        path: PathBuf,
        message: String,
    },

    Encode {
        message: String,
    },

    Io {
        path: PathBuf,
        source: io::Error,
    },
}

impl fmt::Display for SourceError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Installation(error) => error.fmt(formatter),

            Self::CurrentDirectory(error) => {
                write!(
                    formatter,
                    "failed to determine current source context: {error}"
                )
            }

            Self::NoContext {
                working_directory,
                state_path,
            } => {
                write!(
                    formatter,
                    "no Vapor source context is available; `{}` is not inside \
                     a known source and no active source is recorded in `{}`",
                    working_directory.display(),
                    state_path.display(),
                )
            }

            Self::NotDirectory { path } => {
                write!(
                    formatter,
                    "Vapor source root is not a directory: `{}`",
                    path.display()
                )
            }

            Self::OverlapsInstallation {
                source,
                installation,
            } => {
                write!(
                    formatter,
                    "Vapor source must be outside the active App Instance and User Data; source `{}` overlaps installation `{}`",
                    source.display(),
                    installation.display()
                )
            }

            Self::UnsafeSuperworkspace {
                path,
                installation,
                user_data,
            } => write!(
                formatter,
                "Superworkspace `{}` must be separate from the active App Instance `{}` and User Data `{}`",
                path.display(),
                installation.display(),
                user_data.display()
            ),

            Self::Superworkspace(message) => formatter.write_str(message),

            Self::InvalidWorkspace { path, message } => {
                write!(
                    formatter,
                    "`{}` is not a valid Vapor Workspace: {message}",
                    path.display()
                )
            }

            Self::InvalidState { path, message } => {
                write!(
                    formatter,
                    "invalid Vapor source state `{}`: {message}",
                    path.display()
                )
            }

            Self::Encode { message } => {
                write!(formatter, "failed to encode Vapor source state: {message}")
            }

            Self::Io { path, source } => {
                write!(
                    formatter,
                    "failed to access Vapor source state `{}`: {source}",
                    path.display()
                )
            }
        }
    }
}

impl std::error::Error for SourceError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Installation(error) => Some(error),
            Self::CurrentDirectory(error) => Some(error),
            Self::Io { source, .. } => Some(source),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state(active: Option<&str>, known: &[&str]) -> SourceState {
        SourceState {
            superworkspace: None,
            active: active.map(PathBuf::from),
            known: known.iter().map(PathBuf::from).collect(),
            state_path: PathBuf::from("state"),
        }
    }

    #[test]
    fn working_directory_chooses_most_specific_known_source() {
        let state = state(Some("elsewhere"), &["root", "root/nested"]);

        let context = select_source_context(&state, Path::new("root/nested/project")).unwrap();

        assert_eq!(context.source, SourceContextSource::WorkingDirectory);

        assert_eq!(context.root, PathBuf::from("root/nested"));
    }

    #[test]
    fn active_source_is_used_outside_known_sources() {
        let state = state(Some("root"), &["root"]);

        let context = select_source_context(&state, Path::new("unrelated")).unwrap();

        assert_eq!(context.source, SourceContextSource::Active);

        assert_eq!(context.root, PathBuf::from("root"));
    }

    #[test]
    fn unrelated_working_directory_is_not_a_source_context() {
        let state = state(None, &[]);

        assert!(select_source_context(&state, Path::new("somewhere"),).is_none());
    }

    #[test]
    fn source_under_canonical_superworkspace_is_allowed_outside_release_instance() {
        let home = Path::new("/users/tester");
        let installation = home.join("Vapor/user-data/apps/vapor/releases/current");
        let user_data = home.join("Vapor/user-data");
        let sources = home.join("Vapor/sources");
        let checkout = sources.join("Vapor-Client");

        assert!(source_location_is_allowed(
            &checkout,
            &installation,
            &user_data,
        ));
        assert!(!source_location_is_allowed(
            &installation.join("sources/embedded-checkout"),
            &installation,
            &user_data,
        ));
        assert!(!source_location_is_allowed(
            &user_data.join("apps/vapor/releases/old/sources/Vapor-Client"),
            &installation,
            &user_data,
        ));
    }

    #[test]
    fn registered_superworkspace_inside_a_versioned_app_is_rejected() {
        let installation_root =
            Path::new("/simulated-user/.local/share/vapor/apps/vapor/releases/old");
        let installation = VaporInstallation {
            root: installation_root.to_path_buf(),
            root_source: crate::InstallationRootSource::Explicit,
            user_data_root_override: None,
        };
        let old_registered_root = installation_root.join("sources");

        assert!(matches!(
            validate_superworkspace_location(&installation, &old_registered_root),
            Err(SourceError::UnsafeSuperworkspace { .. })
        ));
    }

    #[test]
    fn canonical_vapor_superworkspace_is_separate_from_xdg_managed_data() {
        let home = Path::new("/users/tester/Vapor");
        let data = Path::new("/users/tester/.local/share/vapor");
        let installation = data.join("apps/vapor/releases/current");
        assert!(superworkspace_location_is_allowed(
            home,
            &installation,
            &data,
            home,
        ));
    }

    #[test]
    fn legacy_data_child_exception_is_limited_to_the_exact_old_root() {
        let home = Path::new("/users/tester/Vapor");
        let installation = home.join("user-data/apps/vapor/releases/current");
        let canonical_data = home.join("user-data");
        assert!(!superworkspace_location_is_allowed(
            &canonical_data.join("nested-workspace"),
            &installation,
            &canonical_data,
            home,
        ));
        assert!(!superworkspace_location_is_allowed(
            home,
            &installation,
            &home.join("different-data"),
            home,
        ));
    }
}
