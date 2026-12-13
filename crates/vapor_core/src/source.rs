//! Vapor-root registration and resolution of source roots.
//!
//! Vapor manages its first-party source home below the selected root. Explicitly
//! opened external projects remain user-owned. Root state remembers the
//! selected Superworkspace, known source roots, and one active source context.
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
use std::io::{self, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

const SOURCE_STATE_FILE_NAME: &str = "sources.toml";

#[derive(Debug, Clone)]
pub struct SourceState {
    pub superworkspace: Option<PathBuf>,
    pub active: Option<PathBuf>,
    pub known: Vec<PathBuf>,
    pub state_path: PathBuf,
}

/// One source-state path that can be made relocatable relative to the selected
/// Vapor root.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourcePathRepair {
    pub field: String,
    pub previous: PathBuf,
    pub repaired: PathBuf,
}

/// Result of previewing or applying source registry path repairs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourcePathRepairReport {
    pub state_path: PathBuf,
    pub changes: Vec<SourcePathRepair>,
    pub written: bool,
}

/// Preview or result of aligning the registered Superworkspace with the
/// explicitly selected Vapor root. This operation changes registry metadata
/// only; it never moves source checkouts or changes active/known source roots.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CanonicalSuperworkspaceRepairReport {
    pub current: Option<PathBuf>,
    pub selected_root: PathBuf,
    pub needs_repair: bool,
    pub written: bool,
}

/// Preview or result of moving a managed source home under the selected root.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceHomeMigrationReport {
    pub source_home: PathBuf,
    pub destination: PathBuf,
    pub registered_sources: usize,
    pub written: bool,
    pub already_migrated: bool,
    pub timestamps_reconciled: usize,
    /// Selected-root Superworkspace state that was or would be repointed.
    pub superworkspace_repoint: Option<PathBuf>,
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

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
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
    let persisted = load(&state_path, &installation.user_data_root())?;

    Ok(source_state_from_persisted(state_path, persisted))
}

/// Inspect source registration directly from canonical Vapor User Data.
///
/// Standalone setup and removal tools may run after the installed App Instance
/// has already been removed, so they cannot rely on installation discovery.
pub fn source_state_at_user_data_root(user_data_root: &Path) -> Result<SourceState, SourceError> {
    let state_path = vapor_product_layout::state_root_for(user_data_root)
        .map_err(|error| SourceError::InvalidState {
            path: user_data_root.to_path_buf(),
            message: error.to_string(),
        })?
        .join(SOURCE_STATE_FILE_NAME);
    let persisted = load(&state_path, user_data_root)?;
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

/// Preview or apply conversion of legacy absolute source paths that are
/// already inside the selected Vapor root into root-relative paths. Paths
/// outside the root remain absolute. This changes registry metadata only; it
/// never moves source directories.
pub fn repair_source_state_paths(
    installation: &VaporInstallation,
    write_changes: bool,
) -> Result<SourcePathRepairReport, SourceError> {
    let state_path = installation
        .state_root()
        .map_err(SourceError::Installation)?
        .join(SOURCE_STATE_FILE_NAME);
    let mut persisted = if state_path.is_file() {
        let source = fs::read_to_string(&state_path).map_err(|source| SourceError::Io {
            path: state_path.clone(),
            source,
        })?;
        toml::from_str::<PersistedSourceState>(&source).map_err(|error| {
            SourceError::InvalidState {
                path: state_path.clone(),
                message: error.to_string(),
            }
        })?
    } else {
        PersistedSourceState::default()
    };
    let root = installation.user_data_root();
    let canonical_root = fs::canonicalize(&root).unwrap_or(root);
    let mut changes = Vec::new();

    let mut repair = |field: String, path: &mut PathBuf| {
        if !path.is_absolute() {
            return;
        }
        let canonical = fs::canonicalize(&*path).unwrap_or_else(|_| path.clone());
        let Ok(relative) = canonical.strip_prefix(&canonical_root) else {
            return;
        };
        let repaired = if relative.as_os_str().is_empty() {
            PathBuf::from(".")
        } else {
            relative.to_path_buf()
        };
        changes.push(SourcePathRepair {
            field,
            previous: path.clone(),
            repaired: repaired.clone(),
        });
        *path = repaired;
    };

    if let Some(path) = &mut persisted.superworkspace {
        repair("superworkspace".to_owned(), path);
    }
    if let Some(path) = &mut persisted.active {
        repair("active".to_owned(), path);
    }
    for (index, path) in persisted.known.iter_mut().enumerate() {
        repair(format!("known[{index}]"), path);
    }

    let written = write_changes && !changes.is_empty();
    if written {
        write_persisted_source_state(&state_path, &persisted)?;
    }
    Ok(SourcePathRepairReport {
        state_path,
        changes,
        written,
    })
}

/// Preview or apply the explicit-root Superworkspace registration repair.
/// Startup callers should use preview mode and report a mismatch; only an
/// explicit repair/install operation should pass `write_changes = true`.
pub fn repair_canonical_superworkspace(
    installation: &VaporInstallation,
    write_changes: bool,
) -> Result<CanonicalSuperworkspaceRepairReport, SourceError> {
    let selected_root = installation.user_data_root();
    let selected_root = fs::canonicalize(&selected_root).map_err(|source| SourceError::Io {
        path: selected_root,
        source,
    })?;
    validate_superworkspace_location(installation, &selected_root)?;

    let current_state = source_state_at_user_data_root(&installation.user_data_root())?;
    let current = current_state.superworkspace;
    let needs_repair = current.as_deref() != Some(selected_root.as_path());
    let written = write_changes && needs_repair;
    if written {
        VaporSuperworkspace::setup(&selected_root)
            .map_err(|error| SourceError::Superworkspace(error.to_string()))?;
        save(
            installation,
            &PersistedSourceState {
                superworkspace: Some(selected_root.clone()),
                active: current_state.active,
                known: current_state.known,
            },
        )?;
    }

    Ok(CanonicalSuperworkspaceRepairReport {
        current,
        selected_root,
        needs_repair,
        written,
    })
}

/// Copy a registered source home to `<VAPOR_ROOT>/sources`, verify every
/// entry, then repoint Vapor's source registry. The original source home is
/// intentionally retained. An existing destination is accepted only when it
/// is empty or byte-for-byte equivalent, making interrupted runs recoverable
/// without overwriting unrelated authored files.
pub fn migrate_source_home(
    installation: &VaporInstallation,
    source_home: &Path,
    write_changes: bool,
) -> Result<SourceHomeMigrationReport, SourceError> {
    let input_metadata = fs::symlink_metadata(source_home).map_err(|source| SourceError::Io {
        path: source_home.to_path_buf(),
        source,
    })?;
    if input_metadata.file_type().is_symlink() || !input_metadata.is_dir() {
        return Err(SourceError::InvalidSourceHome {
            path: source_home.to_path_buf(),
            reason: "source home must be a real directory",
        });
    }
    let source_home = fs::canonicalize(source_home).map_err(|source| SourceError::Io {
        path: source_home.to_path_buf(),
        source,
    })?;
    let source_metadata = fs::symlink_metadata(&source_home).map_err(|source| SourceError::Io {
        path: source_home.clone(),
        source,
    })?;
    if source_metadata.file_type().is_symlink() || !source_metadata.is_dir() {
        return Err(SourceError::InvalidSourceHome {
            path: source_home,
            reason: "source home must be a real directory",
        });
    }

    let root = installation.user_data_root();
    let root = fs::canonicalize(&root).unwrap_or(root);
    let destination = root.join("sources");
    let target_superworkspace = if root
        .join(crate::SUPERWORKSPACE_MANIFEST_FILE_NAME)
        .is_file()
    {
        let superworkspace = VaporSuperworkspace::discover_from(&root)
            .map_err(|error| SourceError::Superworkspace(error.to_string()))?;
        (superworkspace.root == root).then_some(superworkspace.root)
    } else {
        None
    };
    if source_home.starts_with(&destination) || destination.starts_with(&source_home) {
        return Err(SourceError::InvalidSourceHome {
            path: source_home,
            reason: "source home and managed destination must not overlap",
        });
    }

    let state_path = installation
        .state_root()
        .map_err(SourceError::Installation)?
        .join(SOURCE_STATE_FILE_NAME);
    let mut persisted = if state_path.is_file() {
        let source = fs::read_to_string(&state_path).map_err(|source| SourceError::Io {
            path: state_path.clone(),
            source,
        })?;
        toml::from_str::<PersistedSourceState>(&source).map_err(|error| {
            SourceError::InvalidState {
                path: state_path.clone(),
                message: error.to_string(),
            }
        })?
    } else {
        PersistedSourceState::default()
    };
    let mut mapping = Vec::new();
    for source in &persisted.known {
        let source = resolve_state_path(source, &root);
        if source.starts_with(&source_home) {
            let relative = source
                .strip_prefix(&source_home)
                .expect("prefix checked above")
                .to_path_buf();
            if !is_safe_source_relative_path(&relative) {
                return Err(SourceError::InvalidSourceHome {
                    path: source_home,
                    reason: "registered source must be a child of the source home",
                });
            }
            let original = fs::canonicalize(&source).map_err(|error| SourceError::Io {
                path: source.clone(),
                source: error,
            })?;
            if !original.is_dir() {
                return Err(SourceError::NotDirectory { path: original });
            }
            mapping.push((source, destination.join(relative)));
        }
    }
    if mapping.is_empty() {
        let already_registered = persisted
            .known
            .iter()
            .map(|path| resolve_state_path(path, &root))
            .filter(|path| path.starts_with(&destination))
            .count();
        if already_registered > 0 {
            let timestamps_reconciled =
                reconcile_matching_source_timestamps(&source_home, &destination, write_changes)?;
            let superworkspace_repoint = pending_superworkspace_repoint(
                persisted.superworkspace.as_deref(),
                target_superworkspace.as_deref(),
                &root,
            );
            if write_changes {
                if let Some(target) = &superworkspace_repoint {
                    persisted.superworkspace = Some(target.clone());
                    save(installation, &persisted)?;
                }
            }
            return Ok(SourceHomeMigrationReport {
                source_home,
                destination,
                registered_sources: already_registered,
                written: write_changes
                    && (timestamps_reconciled > 0 || superworkspace_repoint.is_some()),
                already_migrated: true,
                timestamps_reconciled,
                superworkspace_repoint,
            });
        }
        return Err(SourceError::NoRegisteredSourcesInHome { path: source_home });
    }

    if !write_changes {
        return Ok(SourceHomeMigrationReport {
            source_home,
            destination,
            registered_sources: mapping.len(),
            written: false,
            already_migrated: false,
            timestamps_reconciled: 0,
            superworkspace_repoint: pending_superworkspace_repoint(
                persisted.superworkspace.as_deref(),
                target_superworkspace.as_deref(),
                &root,
            ),
        });
    }

    let destination_matches = match fs::symlink_metadata(&destination) {
        Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_dir() => {
            return Err(SourceError::InvalidSourceHome {
                path: destination,
                reason: "managed sources destination must be a real directory",
            });
        }
        Ok(_) if is_directory_empty(&destination)? => {
            // An empty directory from initial root setup may be replaced by
            // the verified copy below.
            false
        }
        Ok(_) if source_trees_match(&source_home, &destination)? => {
            // A previous attempt may have completed the copy but stopped
            // before updating registry state. Reuse the verified copy.
            true
        }
        Ok(_) => {
            return Err(SourceError::SourceHomeDestinationConflict { path: destination });
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => false,
        Err(source) => {
            return Err(SourceError::Io {
                path: destination,
                source,
            });
        }
    };

    if !destination_matches {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let staging = root
            .join("tmp")
            .join(format!(".source-home-{}-{nonce}", std::process::id()));
        fs::create_dir_all(staging.parent().expect("Vapor tmp has parent")).map_err(|source| {
            SourceError::Io {
                path: staging.clone(),
                source,
            }
        })?;
        let copy_result = copy_source_tree(&source_home, &staging)
            .and_then(|()| verify_source_tree(&source_home, &staging));
        if let Err(error) = copy_result {
            let _ = fs::remove_dir_all(&staging);
            return Err(error);
        }
        if fs::symlink_metadata(&destination).is_ok() {
            fs::remove_dir(&destination).map_err(|source| SourceError::Io {
                path: destination.clone(),
                source,
            })?;
        }
        if let Err(source) = fs::rename(&staging, &destination) {
            let _ = fs::remove_dir_all(&staging);
            return Err(SourceError::Io {
                path: destination,
                source,
            });
        }
    }

    for path in [&mut persisted.superworkspace, &mut persisted.active]
        .into_iter()
        .flatten()
    {
        let absolute = resolve_state_path(path, &root);
        if let Ok(relative) = absolute.strip_prefix(&source_home) {
            *path = destination.join(relative);
        }
    }
    for path in &mut persisted.known {
        let absolute = resolve_state_path(path, &root);
        if let Ok(relative) = absolute.strip_prefix(&source_home) {
            *path = destination.join(relative);
        }
    }
    let superworkspace_repoint = pending_superworkspace_repoint(
        persisted.superworkspace.as_deref(),
        target_superworkspace.as_deref(),
        &root,
    );
    if let Some(target) = &superworkspace_repoint {
        persisted.superworkspace = Some(target.clone());
    }
    if let Err(error) = save(installation, &persisted) {
        return Err(SourceError::SourceHomeMigrationPartial {
            destination,
            message: error.to_string(),
        });
    }

    Ok(SourceHomeMigrationReport {
        source_home,
        destination,
        registered_sources: mapping.len(),
        written: true,
        already_migrated: false,
        timestamps_reconciled: 0,
        superworkspace_repoint,
    })
}

fn resolve_state_path(path: &Path, root: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        root.join(path)
    }
}

fn pending_superworkspace_repoint(
    current: Option<&Path>,
    target: Option<&Path>,
    root: &Path,
) -> Option<PathBuf> {
    target
        .filter(|target| {
            current.is_none_or(|current| {
                let current = resolve_state_path(current, root);
                let current = fs::canonicalize(&current).unwrap_or(current);
                current != *target
            })
        })
        .map(Path::to_path_buf)
}

fn is_directory_empty(path: &Path) -> Result<bool, SourceError> {
    let mut entries = fs::read_dir(path).map_err(|source| SourceError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    Ok(entries.next().is_none())
}

fn source_trees_match(source: &Path, target: &Path) -> Result<bool, SourceError> {
    match (source_tree_digest(source)?, source_tree_digest(target)) {
        (_, Err(SourceError::Io { source, .. })) if source.kind() == io::ErrorKind::NotFound => {
            Ok(false)
        }
        (source, target) => Ok(source == target?),
    }
}

fn verify_source_tree(source: &Path, target: &Path) -> Result<(), SourceError> {
    if source_trees_match(source, target)? {
        return Ok(());
    }
    Err(SourceError::SourceHomeVerificationFailed {
        source: source.to_path_buf(),
        destination: target.to_path_buf(),
    })
}

fn source_tree_digest(root: &Path) -> Result<Vec<u8>, SourceError> {
    let mut entries = Vec::new();
    collect_source_entries(root, root, &mut entries)?;
    entries.sort_by(|left, right| left.0.cmp(&right.0));
    let mut context = ring::digest::Context::new(&ring::digest::SHA256);
    for (relative, path, kind) in entries {
        context.update(&[kind]);
        context.update(relative.to_string_lossy().as_bytes());
        context.update(&[0]);
        if kind == 1 {
            let mut file = fs::File::open(&path).map_err(|source| SourceError::Io {
                path: path.clone(),
                source,
            })?;
            let mut buffer = [0; 64 * 1024];
            loop {
                let count = file.read(&mut buffer).map_err(|source| SourceError::Io {
                    path: path.clone(),
                    source,
                })?;
                if count == 0 {
                    break;
                }
                context.update(&buffer[..count]);
            }
        }
        context.update(&[0xff]);
    }
    Ok(context.finish().as_ref().to_vec())
}

fn collect_source_entries(
    root: &Path,
    directory: &Path,
    entries: &mut Vec<(PathBuf, PathBuf, u8)>,
) -> Result<(), SourceError> {
    let mut children = fs::read_dir(directory)
        .map_err(|source| SourceError::Io {
            path: directory.to_path_buf(),
            source,
        })?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|source| SourceError::Io {
            path: directory.to_path_buf(),
            source,
        })?;
    children.sort_by_key(|entry| entry.file_name());
    for child in children {
        let path = child.path();
        let metadata = fs::symlink_metadata(&path).map_err(|source| SourceError::Io {
            path: path.clone(),
            source,
        })?;
        if metadata.file_type().is_symlink() {
            return Err(SourceError::UnsupportedSourceEntry { path });
        }
        if metadata.is_dir() {
            let relative = path
                .strip_prefix(root)
                .expect("walked descendants remain beneath root")
                .to_path_buf();
            entries.push((relative, path.clone(), 0));
            collect_source_entries(root, &path, entries)?;
        } else if metadata.is_file() {
            validate_git_path_reference(root, &path)?;
            let relative = path
                .strip_prefix(root)
                .expect("walked descendants remain beneath root")
                .to_path_buf();
            entries.push((relative, path, 1));
        } else {
            return Err(SourceError::UnsupportedSourceEntry { path });
        }
    }
    Ok(())
}

fn validate_git_path_reference(root: &Path, path: &Path) -> Result<(), SourceError> {
    let name = path.file_name().and_then(|name| name.to_str());
    let in_git_metadata = path
        .ancestors()
        .any(|ancestor| ancestor.file_name().is_some_and(|name| name == ".git"));
    if !matches!(name, Some(".git" | "commondir" | "alternates"))
        && !(name == Some("config") && in_git_metadata)
    {
        return Ok(());
    }
    let contents = fs::read_to_string(path).map_err(|source| SourceError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    let references = if name == Some(".git") {
        contents
            .strip_prefix("gitdir:")
            .map(str::trim)
            .into_iter()
            .collect::<Vec<_>>()
    } else if name == Some("config") {
        contents
            .lines()
            .filter_map(|line| {
                let (key, value) = line.split_once('=')?;
                (key.trim().eq_ignore_ascii_case("worktree")).then_some(value.trim())
            })
            .collect::<Vec<_>>()
    } else {
        contents.lines().map(str::trim).collect::<Vec<_>>()
    };
    for reference in references.into_iter().filter(|value| !value.is_empty()) {
        let referenced_path = Path::new(reference);
        if referenced_path.is_absolute() {
            return Err(SourceError::UnsafeGitReference {
                path: path.to_path_buf(),
                reference: reference.to_owned(),
            });
        }
        let base = path.parent().unwrap_or(root);
        if let Ok(resolved) = fs::canonicalize(base.join(referenced_path))
            && !resolved.starts_with(root)
        {
            return Err(SourceError::UnsafeGitReference {
                path: path.to_path_buf(),
                reference: reference.to_owned(),
            });
        }
    }
    Ok(())
}

fn copy_source_tree(source: &Path, destination: &Path) -> Result<(), SourceError> {
    let metadata = fs::symlink_metadata(source).map_err(|error| SourceError::Io {
        path: source.to_path_buf(),
        source: error,
    })?;
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Err(SourceError::UnsupportedSourceEntry {
            path: source.to_path_buf(),
        });
    }
    fs::create_dir(destination).map_err(|source| SourceError::Io {
        path: destination.to_path_buf(),
        source,
    })?;
    copy_source_children(source, destination)?;
    fs::set_permissions(destination, metadata.permissions()).map_err(|source| SourceError::Io {
        path: destination.to_path_buf(),
        source,
    })?;
    Ok(())
}

fn copy_source_children(source: &Path, destination: &Path) -> Result<(), SourceError> {
    for entry in fs::read_dir(source).map_err(|error| SourceError::Io {
        path: source.to_path_buf(),
        source: error,
    })? {
        let entry = entry.map_err(|error| SourceError::Io {
            path: source.to_path_buf(),
            source: error,
        })?;
        let from = entry.path();
        let to = destination.join(entry.file_name());
        let metadata = fs::symlink_metadata(&from).map_err(|source| SourceError::Io {
            path: from.clone(),
            source,
        })?;
        if metadata.file_type().is_symlink() {
            return Err(SourceError::UnsupportedSourceEntry { path: from });
        }
        if metadata.is_dir() {
            fs::create_dir(&to).map_err(|source| SourceError::Io {
                path: to.clone(),
                source,
            })?;
            copy_source_children(&from, &to)?;
            fs::set_permissions(&to, metadata.permissions())
                .map_err(|source| SourceError::Io { path: to, source })?;
        } else if metadata.is_file() {
            fs::copy(&from, &to).map_err(|source| SourceError::Io {
                path: from.clone(),
                source,
            })?;
            set_file_modified_time(
                &to,
                metadata.modified().map_err(|source| SourceError::Io {
                    path: from.clone(),
                    source,
                })?,
                metadata.permissions(),
            )?;
        } else {
            return Err(SourceError::UnsupportedSourceEntry { path: from });
        }
    }
    Ok(())
}

fn set_file_modified_time(
    path: &Path,
    modified: SystemTime,
    permissions: fs::Permissions,
) -> Result<(), SourceError> {
    let mut writable = permissions.clone();
    writable.set_readonly(false);
    fs::set_permissions(path, writable).map_err(|source| SourceError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    let file = fs::OpenOptions::new()
        .write(true)
        .open(path)
        .map_err(|source| SourceError::Io {
            path: path.to_path_buf(),
            source,
        })?;
    file.set_times(fs::FileTimes::new().set_modified(modified))
        .map_err(|source| SourceError::Io {
            path: path.to_path_buf(),
            source,
        })?;
    fs::set_permissions(path, permissions).map_err(|source| SourceError::Io {
        path: path.to_path_buf(),
        source,
    })
}

/// Restore mtimes only for matching content, which can retain Cargo's source
/// timestamp baseline after a completed copy without overwriting later edits.
fn reconcile_matching_source_timestamps(
    source: &Path,
    destination: &Path,
    apply: bool,
) -> Result<usize, SourceError> {
    let source_entries = read_directory_entries(source)?;
    let destination_entries = read_directory_entries(destination)?;
    let destination_by_name = destination_entries
        .iter()
        .map(|entry| (entry.file_name(), entry.path()))
        .collect::<std::collections::BTreeMap<_, _>>();
    let mut reconciled = 0;
    for source_entry in &source_entries {
        let Some(destination_path) = destination_by_name.get(&source_entry.file_name()) else {
            continue;
        };
        let source_path = source_entry.path();
        let source_metadata =
            fs::symlink_metadata(&source_path).map_err(|source| SourceError::Io {
                path: source_path.clone(),
                source,
            })?;
        let destination_metadata =
            fs::symlink_metadata(destination_path).map_err(|source| SourceError::Io {
                path: destination_path.clone(),
                source,
            })?;
        if source_metadata.is_dir()
            && destination_metadata.is_dir()
            && !source_metadata.file_type().is_symlink()
            && !destination_metadata.file_type().is_symlink()
        {
            reconciled +=
                reconcile_matching_source_timestamps(&source_path, destination_path, apply)?;
        } else if source_metadata.is_file()
            && destination_metadata.is_file()
            && !source_metadata.file_type().is_symlink()
            && !destination_metadata.file_type().is_symlink()
            && file_contents_match(&source_path, destination_path)?
        {
            let source_modified = source_metadata
                .modified()
                .map_err(|source| SourceError::Io {
                    path: source_path.clone(),
                    source,
                })?;
            if destination_metadata.modified().ok() != Some(source_modified) {
                reconciled += 1;
                if apply {
                    set_file_modified_time(
                        destination_path,
                        source_modified,
                        destination_metadata.permissions(),
                    )?;
                }
            }
        }
    }
    Ok(reconciled)
}

fn read_directory_entries(path: &Path) -> Result<Vec<fs::DirEntry>, SourceError> {
    let mut entries = fs::read_dir(path)
        .map_err(|source| SourceError::Io {
            path: path.to_path_buf(),
            source,
        })?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|source| SourceError::Io {
            path: path.to_path_buf(),
            source,
        })?;
    entries.sort_by_key(|entry| entry.file_name());
    Ok(entries)
}

fn file_contents_match(left: &Path, right: &Path) -> Result<bool, SourceError> {
    let left_metadata = fs::metadata(left).map_err(|source| SourceError::Io {
        path: left.to_path_buf(),
        source,
    })?;
    let right_metadata = fs::metadata(right).map_err(|source| SourceError::Io {
        path: right.to_path_buf(),
        source,
    })?;
    if left_metadata.len() != right_metadata.len() {
        return Ok(false);
    }
    Ok(file_digest(left)? == file_digest(right)?)
}

fn file_digest(path: &Path) -> Result<Vec<u8>, SourceError> {
    let mut file = fs::File::open(path).map_err(|source| SourceError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    let mut context = ring::digest::Context::new(&ring::digest::SHA256);
    let mut buffer = [0; 64 * 1024];
    loop {
        let count = file.read(&mut buffer).map_err(|source| SourceError::Io {
            path: path.to_path_buf(),
            source,
        })?;
        if count == 0 {
            break;
        }
        context.update(&buffer[..count]);
    }
    Ok(context.finish().as_ref().to_vec())
}

/// Configure the one canonical Superworkspace without changing the active
/// authoring source. The supplied directory is initialized or adopted using
/// Vapor's Superworkspace rules, then persisted in the selected root state.
pub fn configure_superworkspace(
    installation: &VaporInstallation,
    root: &Path,
) -> Result<VaporSuperworkspace, SourceError> {
    let candidate = fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    validate_superworkspace_location(installation, &candidate)?;

    let superworkspace = VaporSuperworkspace::setup(root)
        .map_err(|error| SourceError::Superworkspace(error.to_string()))?;
    let state_root = installation
        .ensure_state_root()
        .map_err(SourceError::Installation)?;
    let state_path = state_root.join(SOURCE_STATE_FILE_NAME);
    let mut persisted = load(&state_path, &installation.user_data_root())?;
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

/// Register one restored source snapshot as a single persisted state update.
/// Existing source registrations are retained; the restored Superworkspace,
/// newly verified source roots, and optional active source are committed
/// together so callers do not leave a half-registered profile after a later
/// source fails validation.
pub fn register_restored_sources(
    installation: &VaporInstallation,
    superworkspace_root: &Path,
    registered_sources: &[PathBuf],
    active_source: Option<&Path>,
) -> Result<SourceState, SourceError> {
    register_restored_sources_with_save(
        installation,
        superworkspace_root,
        registered_sources,
        active_source,
        save,
    )
}

fn register_restored_sources_with_save(
    installation: &VaporInstallation,
    superworkspace_root: &Path,
    registered_sources: &[PathBuf],
    active_source: Option<&Path>,
    persist: impl FnOnce(&VaporInstallation, &PersistedSourceState) -> Result<(), SourceError>,
) -> Result<SourceState, SourceError> {
    for relative in registered_sources {
        if !is_safe_source_relative_path(relative) {
            return Err(SourceError::UnsafeRestoredSourcePath {
                path: relative.clone(),
            });
        }
    }
    if let Some(active) = active_source {
        if !is_safe_source_relative_path(active) {
            return Err(SourceError::UnsafeRestoredSourcePath {
                path: active.to_path_buf(),
            });
        }
        if !registered_sources.iter().any(|source| source == active) {
            return Err(SourceError::RestoredActiveSourceUnregistered {
                path: active.to_path_buf(),
            });
        }
    }

    let root = fs::canonicalize(superworkspace_root).map_err(|source| SourceError::Io {
        path: superworkspace_root.to_path_buf(),
        source,
    })?;
    validate_superworkspace_location(installation, &root)?;
    let mut verified_sources = Vec::with_capacity(registered_sources.len());
    for relative in registered_sources {
        let unresolved = root.join(relative);
        let source_root = fs::canonicalize(&unresolved).map_err(|source| SourceError::Io {
            path: unresolved,
            source,
        })?;
        if !source_root.starts_with(&root) {
            return Err(SourceError::UnsafeRestoredSourcePath {
                path: relative.clone(),
            });
        }
        if !source_root.is_dir() {
            return Err(SourceError::NotDirectory { path: source_root });
        }
        validate_source_location(installation, &source_root)?;
        crate::VaporWorkspace::load(&source_root).map_err(|error| {
            SourceError::InvalidWorkspace {
                path: source_root.clone(),
                message: error.to_string(),
            }
        })?;
        if !verified_sources.contains(&source_root) {
            verified_sources.push(source_root);
        }
    }

    let active_source = match active_source {
        Some(relative) => {
            let unresolved = root.join(relative);
            let active = fs::canonicalize(&unresolved).map_err(|source| SourceError::Io {
                path: unresolved,
                source,
            })?;
            if !verified_sources.contains(&active) {
                return Err(SourceError::RestoredActiveSourceUnregistered {
                    path: relative.to_path_buf(),
                });
            }
            Some(active)
        }
        None => None,
    };

    let state_root = installation
        .ensure_state_root()
        .map_err(SourceError::Installation)?;
    let state_path = state_root.join(SOURCE_STATE_FILE_NAME);
    let mut persisted = load(&state_path, &installation.user_data_root())?;

    let (superworkspace, marker_created) =
        match VaporSuperworkspace::setup_with_marker_status(&root) {
            Ok(result) => result,
            Err(crate::SuperworkspaceError::MarkerCreatedButLoadFailed {
                marker_path,
                message,
            }) => {
                return Err(SourceError::RegistrationPartial {
                    marker_path,
                    state_error: message,
                });
            }
            Err(error) => return Err(SourceError::Superworkspace(error.to_string())),
        };

    persisted.superworkspace = Some(superworkspace.root.clone());
    persisted.known.extend(verified_sources);
    persisted.known.sort();
    persisted.known.dedup();
    persisted.active = active_source;
    if let Err(state_error) = persist(installation, &persisted) {
        if marker_created {
            return Err(SourceError::RegistrationPartial {
                marker_path: superworkspace
                    .root
                    .join(crate::SUPERWORKSPACE_MANIFEST_FILE_NAME),
                state_error: state_error.to_string(),
            });
        }
        return Err(state_error);
    }
    Ok(source_state_from_persisted(state_path, persisted))
}

fn is_safe_source_relative_path(path: &Path) -> bool {
    !path.as_os_str().is_empty()
        && path
            .components()
            .all(|component| matches!(component, Component::Normal(_)))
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
    let mut persisted = load(&state_path, &installation.user_data_root())?;

    if !persisted.known.contains(&source) {
        persisted.known.push(source.clone());
        persisted.known.sort();
    }

    persisted.active = Some(source);

    save(installation, &persisted)?;

    source_state(installation)
}

/// Validate that an authored source root is outside the replaceable App
/// Instance. The selected Vapor root's dedicated `sources` child is the one
/// allowed source location inside the otherwise-owned root.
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
    let sources_root = user_data_root.join("sources");
    !roots_overlap(source, installation_root)
        && (source.starts_with(&sources_root) || !roots_overlap(source, user_data_root))
}

fn superworkspace_location_is_allowed(
    candidate: &Path,
    installation_root: &Path,
    user_data_root: &Path,
    canonical_vapor_home: &Path,
) -> bool {
    // The current portable layout places the registered Superworkspace at the
    // selected root, beside apps/tools/data. The marker establishes ownership
    // and the app releases must remain below that same root.
    let is_selected_root = candidate == canonical_vapor_home
        && candidate == user_data_root
        && installation_root.starts_with(candidate.join("apps"));

    // Keep compatibility with explicitly selected legacy data roots nested
    // under the source home.
    let legacy_managed_child = canonical_vapor_home.join("user-data");
    let is_legacy_shared_home = candidate == canonical_vapor_home
        && user_data_root == legacy_managed_child
        && installation_root.starts_with(user_data_root);
    is_selected_root
        || is_legacy_shared_home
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
    let canonical_home = vapor_product_layout::vapor_root_from_directory(&candidate)
        .filter(|root| root == &candidate)
        .or_else(vapor_product_layout::canonical_vapor_home_root)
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
    let mut persisted = load(&state_path, &installation.user_data_root())?;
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
    let mut persisted = load(&state_path, &installation.user_data_root())?;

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
    load(
        &state_root.join(SOURCE_STATE_FILE_NAME),
        &installation.user_data_root(),
    )
}

fn load(path: &Path, vapor_root: &Path) -> Result<PersistedSourceState, SourceError> {
    if !path.is_file() {
        return Ok(PersistedSourceState::default());
    }

    let source = fs::read_to_string(path).map_err(|source| SourceError::Io {
        path: path.to_path_buf(),
        source,
    })?;

    let mut state = toml::from_str(&source).map_err(|error| SourceError::InvalidState {
        path: path.to_path_buf(),
        message: error.to_string(),
    })?;
    map_persisted_paths(&mut state, |stored| {
        if stored.is_absolute() {
            stored.to_path_buf()
        } else {
            vapor_root.join(stored)
        }
    });
    Ok(state)
}

fn save(installation: &VaporInstallation, state: &PersistedSourceState) -> Result<(), SourceError> {
    let state_root = installation
        .ensure_state_root()
        .map_err(SourceError::Installation)?;

    let path = state_root.join(SOURCE_STATE_FILE_NAME);

    let vapor_root = installation.user_data_root();
    let canonical_root = fs::canonicalize(&vapor_root).unwrap_or_else(|_| vapor_root.clone());
    let mut portable = state.clone();
    map_persisted_paths(&mut portable, |value| {
        let canonical = fs::canonicalize(value).unwrap_or_else(|_| value.to_path_buf());
        canonical
            .strip_prefix(&canonical_root)
            .map(|relative| {
                if relative.as_os_str().is_empty() {
                    PathBuf::from(".")
                } else {
                    relative.to_path_buf()
                }
            })
            .unwrap_or_else(|_| value.to_path_buf())
    });

    write_persisted_source_state(&path, &portable)
}

fn write_persisted_source_state(
    path: &Path,
    state: &PersistedSourceState,
) -> Result<(), SourceError> {
    let source = toml::to_string_pretty(state).map_err(|error| SourceError::Encode {
        message: error.to_string(),
    })?;
    let parent = path.parent().unwrap_or_else(|| Path::new("."));

    let mut temporary =
        tempfile::NamedTempFile::new_in(parent).map_err(|source| SourceError::Io {
            path: parent.to_path_buf(),
            source,
        })?;
    temporary
        .write_all(source.as_bytes())
        .and_then(|()| temporary.as_file().sync_all())
        .map_err(|source| SourceError::Io {
            path: temporary.path().to_path_buf(),
            source,
        })?;
    temporary.persist(path).map_err(|error| SourceError::Io {
        path: path.to_path_buf(),
        source: error.error,
    })?;
    Ok(())
}

fn map_persisted_paths(state: &mut PersistedSourceState, mut map: impl FnMut(&Path) -> PathBuf) {
    if let Some(superworkspace) = &mut state.superworkspace {
        *superworkspace = map(superworkspace);
    }
    if let Some(active) = &mut state.active {
        *active = map(active);
    }
    for known in &mut state.known {
        *known = map(known);
    }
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

    InvalidSourceHome {
        path: PathBuf,
        reason: &'static str,
    },

    NoRegisteredSourcesInHome {
        path: PathBuf,
    },

    SourceHomeDestinationConflict {
        path: PathBuf,
    },

    SourceHomeVerificationFailed {
        source: PathBuf,
        destination: PathBuf,
    },

    SourceHomeMigrationPartial {
        destination: PathBuf,
        message: String,
    },

    UnsupportedSourceEntry {
        path: PathBuf,
    },

    UnsafeGitReference {
        path: PathBuf,
        reference: String,
    },

    UnsafeRestoredSourcePath {
        path: PathBuf,
    },

    RestoredActiveSourceUnregistered {
        path: PathBuf,
    },

    RegistrationPartial {
        marker_path: PathBuf,
        state_error: String,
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

            Self::InvalidSourceHome { path, reason } => {
                write!(
                    formatter,
                    "invalid source home `{}`: {reason}",
                    path.display()
                )
            }

            Self::NoRegisteredSourcesInHome { path } => write!(
                formatter,
                "no registered source roots are inside `{}`",
                path.display()
            ),

            Self::SourceHomeDestinationConflict { path } => write!(
                formatter,
                "managed sources destination `{}` already contains different files; it was left unchanged",
                path.display()
            ),

            Self::SourceHomeVerificationFailed {
                source,
                destination,
            } => write!(
                formatter,
                "copied source home `{}` did not verify against `{}`",
                destination.display(),
                source.display()
            ),

            Self::SourceHomeMigrationPartial {
                destination,
                message,
            } => write!(
                formatter,
                "source home was verified at `{}` but registry repoint failed: {message}; the original source home remains intact",
                destination.display()
            ),

            Self::UnsupportedSourceEntry { path } => write!(
                formatter,
                "source home contains a symbolic link or unsupported filesystem entry at `{}`",
                path.display()
            ),

            Self::UnsafeGitReference { path, reference } => write!(
                formatter,
                "Git metadata `{}` refers outside the relocatable source home: `{reference}`",
                path.display()
            ),

            Self::UnsafeRestoredSourcePath { path } => write!(
                formatter,
                "restored source path must be a safe relative path inside the Superworkspace: `{}`",
                path.display()
            ),

            Self::RestoredActiveSourceUnregistered { path } => write!(
                formatter,
                "restored active source `{}` is not among the registered source roots",
                path.display()
            ),

            Self::RegistrationPartial {
                marker_path,
                state_error,
            } => write!(
                formatter,
                "could not complete source registration: {state_error}; the new Superworkspace marker `{}` remains initialized, while the previous Vapor source state is unchanged",
                marker_path.display()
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
    fn selected_vapor_root_can_also_own_the_superworkspace() {
        let root = Path::new("/mnt/Big Fat 1TB Storage/Vapor");
        let installation = root.join("apps/vapor/releases/current");
        assert!(superworkspace_location_is_allowed(
            root,
            &installation,
            root,
            root,
        ));
        assert!(source_location_is_allowed(
            &root.join("sources/Vapor-Client"),
            &installation,
            root,
        ));
        assert!(!source_location_is_allowed(
            &root.join("tools/rustup"),
            &installation,
            root,
        ));
    }

    #[test]
    fn legacy_canonical_vapor_superworkspace_is_separate_from_xdg_managed_data() {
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

    #[test]
    fn source_state_paths_move_with_selected_root_but_external_projects_do_not() {
        let temporary = tempfile::tempdir().expect("temporary parent");
        let original_root = temporary.path().join("Vapor A");
        vapor_product_layout::initialize_vapor_root(&original_root)
            .expect("initialize original root");
        let source_root = original_root.join("sources/client");
        fs::create_dir_all(&source_root).expect("create managed source");
        let release = original_root.join("apps/vapor/releases/0.5.0");
        fs::create_dir_all(&release).expect("create app release");
        fs::write(
            release.join(crate::VAPOR_HOME_MANIFEST_FILE_NAME),
            "schema = 1\n\n[vapor]\nid = \"ghf-studios/vapor\"\n",
        )
        .expect("write app marker");
        let installation = VaporInstallation::from_explicit_root(release)
            .expect("discover installation in selected root");
        let external_source = temporary.path().join("external project");
        fs::create_dir_all(&external_source).expect("create external project");
        let state = PersistedSourceState {
            superworkspace: Some(original_root.clone()),
            active: Some(source_root.clone()),
            known: vec![source_root.clone(), external_source.clone()],
        };

        save(&installation, &state).expect("save source state");
        let state_file = installation
            .state_root()
            .expect("resolve state")
            .join(SOURCE_STATE_FILE_NAME);
        let persisted = fs::read_to_string(state_file).expect("read persisted state");
        let persisted: PersistedSourceState =
            toml::from_str(&persisted).expect("parse persisted state");
        assert_eq!(persisted.superworkspace.as_deref(), Some(Path::new(".")));
        assert_eq!(
            persisted.active.as_deref(),
            Some(Path::new("sources/client"))
        );
        assert!(persisted.known.contains(&PathBuf::from("sources/client")));
        assert!(persisted.known.contains(&external_source));

        let moved_root = temporary.path().join("Vapor B");
        fs::rename(&original_root, &moved_root).expect("move selected root");

        let restored = source_state_at_user_data_root(&moved_root).expect("load moved state");
        assert_eq!(
            restored.superworkspace.as_deref(),
            Some(moved_root.as_path())
        );
        assert_eq!(
            restored.active.as_deref(),
            Some(moved_root.join("sources/client").as_path())
        );
        assert!(restored.known.contains(&moved_root.join("sources/client")));
        assert!(restored.known.contains(&external_source));
    }

    #[test]
    fn source_path_repair_previews_and_normalizes_legacy_absolute_paths() {
        let temporary = tempfile::tempdir().expect("temporary parent");
        let root = temporary.path().join("Vapor home");
        vapor_product_layout::initialize_vapor_root(&root).expect("initialize Vapor root");
        let release = root.join("apps/vapor/releases/test");
        fs::create_dir_all(&release).expect("create app release");
        fs::write(
            release.join(crate::VAPOR_HOME_MANIFEST_FILE_NAME),
            "schema = 1\n\n[vapor]\nid = \"ghf-studios/vapor\"\n",
        )
        .expect("write app marker");
        let installation = VaporInstallation::from_explicit_root(release)
            .expect("discover installation in selected root");
        let managed_source = root.join("sources/Vapor-Client");
        let external_source = temporary.path().join("external project");
        fs::create_dir_all(&managed_source).expect("create managed source");
        fs::create_dir_all(&external_source).expect("create external source");
        let state_root = installation.ensure_state_root().expect("state root");
        let state_path = state_root.join(SOURCE_STATE_FILE_NAME);
        let legacy = PersistedSourceState {
            superworkspace: Some(root.clone()),
            active: Some(managed_source.clone()),
            known: vec![
                managed_source.clone(),
                external_source.clone(),
                PathBuf::from("sources/already-relative"),
            ],
        };
        fs::write(
            &state_path,
            toml::to_string_pretty(&legacy).expect("encode legacy state"),
        )
        .expect("write legacy state");

        let preview = repair_source_state_paths(&installation, false).expect("preview path repair");
        assert!(!preview.written);
        assert_eq!(preview.changes.len(), 3);
        assert_eq!(
            toml::from_str::<PersistedSourceState>(
                &fs::read_to_string(&state_path).expect("read unchanged state")
            )
            .expect("parse unchanged state"),
            legacy
        );

        let applied = repair_source_state_paths(&installation, true).expect("apply path repair");
        assert!(applied.written);
        assert_eq!(applied.changes.len(), 3);
        let persisted = toml::from_str::<PersistedSourceState>(
            &fs::read_to_string(&state_path).expect("read repaired state"),
        )
        .expect("parse repaired state");
        assert_eq!(persisted.superworkspace.as_deref(), Some(Path::new(".")));
        assert_eq!(
            persisted.active.as_deref(),
            Some(Path::new("sources/Vapor-Client"))
        );
        assert!(
            persisted
                .known
                .contains(&PathBuf::from("sources/Vapor-Client"))
        );
        assert!(persisted.known.contains(&external_source));
        assert!(
            persisted
                .known
                .contains(&PathBuf::from("sources/already-relative"))
        );

        let no_op = repair_source_state_paths(&installation, true).expect("repeat repair");
        assert!(no_op.changes.is_empty());
        assert!(!no_op.written);
    }

    #[test]
    fn canonical_superworkspace_repair_previews_and_repoints_without_losing_sources() {
        let temporary = tempfile::tempdir().expect("temporary parent");
        let root = temporary.path().join("Vapor root");
        vapor_product_layout::initialize_vapor_root(&root).expect("initialize Vapor root");
        fs::write(
            root.join(crate::SUPERWORKSPACE_MANIFEST_FILE_NAME),
            "schema = 1\n\n[superworkspace]\n",
        )
        .expect("write selected-root Superworkspace marker");
        let release = root.join("apps/vapor/releases/test");
        fs::create_dir_all(&release).expect("create app release");
        fs::write(
            release.join(crate::VAPOR_HOME_MANIFEST_FILE_NAME),
            "schema = 1\n\n[vapor]\nid = \"ghf-studios/vapor\"\n",
        )
        .expect("write app marker");
        let installation = VaporInstallation::from_explicit_root(release)
            .expect("discover installation in selected root");
        let managed_source = root.join("sources/Vapor-Client");
        let external_source = temporary.path().join("user project");
        let previous_superworkspace = temporary.path().join("previous workspace");
        fs::create_dir_all(&managed_source).expect("create managed source");
        fs::create_dir_all(&external_source).expect("create external source");
        fs::create_dir_all(&previous_superworkspace).expect("create old Superworkspace");
        save(
            &installation,
            &PersistedSourceState {
                superworkspace: Some(previous_superworkspace.clone()),
                active: Some(managed_source.clone()),
                known: vec![managed_source.clone(), external_source.clone()],
            },
        )
        .expect("write old Superworkspace registration");

        let preview = repair_canonical_superworkspace(&installation, false)
            .expect("preview selected-root repair");
        assert_eq!(
            preview.current.as_deref(),
            Some(previous_superworkspace.as_path())
        );
        assert_eq!(preview.selected_root, root);
        assert!(preview.needs_repair);
        assert!(!preview.written);
        let unchanged = source_state(&installation).expect("read previewed state");
        assert_eq!(
            unchanged.superworkspace.as_deref(),
            Some(previous_superworkspace.as_path())
        );
        assert_eq!(unchanged.active.as_deref(), Some(managed_source.as_path()));
        assert!(unchanged.known.contains(&external_source));

        let applied = repair_canonical_superworkspace(&installation, true)
            .expect("apply selected-root repair");
        assert!(applied.needs_repair);
        assert!(applied.written);
        let repaired = source_state(&installation).expect("read repaired state");
        assert_eq!(repaired.superworkspace.as_deref(), Some(root.as_path()));
        assert_eq!(repaired.active.as_deref(), Some(managed_source.as_path()));
        assert!(repaired.known.contains(&managed_source));
        assert!(repaired.known.contains(&external_source));
        assert_eq!(
            repaired.known,
            vec![managed_source.clone(), external_source.clone()]
        );

        let repeated = repair_canonical_superworkspace(&installation, true)
            .expect("repeat selected-root repair");
        assert!(!repeated.needs_repair);
        assert!(!repeated.written);
    }

    #[test]
    fn source_home_migration_copies_verifies_and_repoints_without_removing_original() {
        let temporary = tempfile::tempdir().expect("temporary parent");
        let root = temporary.path().join("Vapor root");
        vapor_product_layout::initialize_vapor_root(&root).expect("initialize Vapor root");
        fs::write(
            root.join(crate::SUPERWORKSPACE_MANIFEST_FILE_NAME),
            "schema = 1\n\n[superworkspace]\n",
        )
        .expect("write selected-root Superworkspace marker");
        assert_eq!(
            VaporSuperworkspace::discover_from(&root)
                .expect("discover selected-root Superworkspace")
                .root,
            root
        );
        let release = root.join("apps/vapor/releases/test");
        fs::create_dir_all(&release).expect("create app release");
        fs::write(
            release.join(crate::VAPOR_HOME_MANIFEST_FILE_NAME),
            "schema = 1\n\n[vapor]\nid = \"ghf-studios/vapor\"\n",
        )
        .expect("write app marker");
        let installation = VaporInstallation::from_explicit_root(release)
            .expect("discover installation in selected root");
        assert_eq!(
            installation.user_data_root(),
            root,
            "migration resolves the selected Vapor root"
        );
        let source_home = temporary.path().join("existing-sources");
        let client = source_home.join("Vapor-Client");
        fs::create_dir_all(client.join(".git/modules/Vapor")).expect("create Git metadata");
        fs::write(client.join(".git/HEAD"), "ref: refs/heads/dev\n").expect("write Git HEAD");
        fs::write(
            client.join(".git/modules/Vapor/HEAD"),
            "ref: refs/heads/dev\n",
        )
        .expect("write nested repository metadata");
        fs::write(client.join("tracked.rs"), "authored source\n").expect("write source");
        let external = temporary.path().join("user-project");
        fs::create_dir_all(&external).expect("create external project");
        let old_superworkspace = temporary.path().join("old-superworkspace");
        save(
            &installation,
            &PersistedSourceState {
                superworkspace: Some(old_superworkspace),
                active: Some(client.clone()),
                known: vec![client.clone(), external.clone()],
            },
        )
        .expect("register current source paths");

        let preview = migrate_source_home(&installation, &source_home, false)
            .expect("preview source migration");
        let destination = root.join("sources");
        assert!(!preview.written);
        assert_eq!(preview.destination, destination);
        assert!(client.join("tracked.rs").is_file());
        assert!(is_directory_empty(&destination).expect("check untouched destination"));

        let conflict = destination.join("unrelated.txt");
        fs::write(&conflict, "keep this").expect("create destination conflict");
        assert!(matches!(
            migrate_source_home(&installation, &source_home, true),
            Err(SourceError::SourceHomeDestinationConflict { .. })
        ));
        assert_eq!(
            fs::read(&conflict).expect("preserved conflict"),
            b"keep this"
        );
        fs::remove_file(conflict).expect("clear test conflict");

        let applied =
            migrate_source_home(&installation, &source_home, true).expect("apply source migration");
        assert!(applied.written);
        assert_eq!(
            applied.superworkspace_repoint.as_deref(),
            Some(root.as_path()),
            "apply reports the selected-root Superworkspace update: {applied:?}"
        );
        assert_eq!(applied.registered_sources, 1);
        assert!(client.join("tracked.rs").is_file(), "original is retained");
        assert_eq!(
            fs::read(destination.join("Vapor-Client/tracked.rs")).expect("read copied source"),
            b"authored source\n"
        );
        assert_eq!(
            fs::metadata(client.join("tracked.rs"))
                .expect("source metadata")
                .modified()
                .expect("source mtime"),
            fs::metadata(destination.join("Vapor-Client/tracked.rs"))
                .expect("copied metadata")
                .modified()
                .expect("copied mtime"),
            "copy keeps file timestamps to help Cargo retain its incremental state"
        );
        let copied_source = destination.join("Vapor-Client/tracked.rs");
        let source_mtime = fs::metadata(client.join("tracked.rs"))
            .expect("source metadata")
            .modified()
            .expect("source mtime");
        let shifted_mtime = source_mtime - std::time::Duration::from_secs(30);
        fs::OpenOptions::new()
            .write(true)
            .open(&copied_source)
            .expect("open copied source")
            .set_times(fs::FileTimes::new().set_modified(shifted_mtime))
            .expect("shift copied mtime");
        let preview_reconcile = migrate_source_home(&installation, &source_home, false)
            .expect("preview timestamp reconciliation");
        assert_eq!(preview_reconcile.timestamps_reconciled, 1);
        assert_eq!(
            fs::metadata(&copied_source)
                .expect("copied metadata after preview")
                .modified()
                .expect("copied mtime after preview"),
            shifted_mtime,
            "preview must not change filesystem timestamps"
        );
        let applied_reconcile = migrate_source_home(&installation, &source_home, true)
            .expect("apply timestamp reconciliation");
        assert!(applied_reconcile.written, "timestamp changes are writes");
        assert_eq!(applied_reconcile.timestamps_reconciled, 1);
        assert_eq!(
            fs::metadata(&copied_source)
                .expect("copied metadata after reconciliation")
                .modified()
                .expect("copied mtime after reconciliation"),
            source_mtime
        );
        assert_eq!(
            fs::read(destination.join("Vapor-Client/.git/modules/Vapor/HEAD"))
                .expect("read copied nested Git metadata"),
            b"ref: refs/heads/dev\n"
        );
        let updated = source_state(&installation).expect("load repointed state");
        assert_eq!(
            updated.active.as_deref(),
            Some(destination.join("Vapor-Client").as_path())
        );
        assert!(updated.known.contains(&destination.join("Vapor-Client")));
        assert!(updated.known.contains(&external));
        assert_eq!(
            updated.superworkspace.as_deref(),
            Some(root.as_path()),
            "migration repoints the canonical Superworkspace to the selected root"
        );

        fs::write(&copied_source, "new active edit\n").expect("simulate edits after migration");
        let repeat = migrate_source_home(&installation, &source_home, true)
            .expect("repeat migration from verified existing destination");
        assert!(
            !repeat.written,
            "repeat migration should be a no-op: {repeat:?}"
        );
        assert!(repeat.already_migrated);
        assert_eq!(
            fs::read(&copied_source).expect("read destination edit"),
            b"new active edit\n"
        );
    }

    #[test]
    fn source_home_migration_rejects_git_metadata_with_absolute_checkout_paths() {
        let temporary = tempfile::tempdir().expect("temporary root");
        let repository = temporary.path().join("sources/client");
        fs::create_dir_all(&repository).expect("create repository fixture");
        let git_pointer = repository.join(".git");
        fs::write(&git_pointer, "gitdir: /outside/shared-git-dir\n")
            .expect("write absolute Git pointer");

        let error = validate_git_path_reference(&temporary.path().join("sources"), &git_pointer)
            .expect_err("absolute gitdir must not survive relocation");
        assert!(matches!(error, SourceError::UnsafeGitReference { .. }));
    }

    #[test]
    fn restored_source_registration_commits_the_complete_snapshot_once_and_preserves_other_sources()
    {
        let temporary = tempfile::tempdir().expect("temporary state root");
        let installation_root = temporary.path().join("vapor-home");
        let user_data = temporary.path().join("vapor-data");
        let installation = VaporInstallation::initialize_home(&installation_root)
            .expect("initialize Vapor home")
            .with_test_user_data_root(user_data);
        let previous_superworkspace = temporary.path().join("previous-workspace");
        let previous_source = temporary.path().join("other-project");
        fs::create_dir_all(&previous_source).expect("create existing source");
        save(
            &installation,
            &PersistedSourceState {
                superworkspace: Some(previous_superworkspace),
                active: Some(previous_source.clone()),
                known: vec![previous_source.clone()],
            },
        )
        .expect("persist prior source state");

        let superworkspace_root = temporary.path().join("restored-workspace");
        let source_root = superworkspace_root.join("sources/client");
        fs::create_dir_all(&source_root).expect("create restored source");
        fs::write(
            source_root.join(crate::WORKSPACE_MANIFEST_FILE_NAME),
            "schema = 1\n\n[workspace]\nname = \"fixture\"\norganization = \"example\"\nversion = \"0.1.0\"\nrepository = \"https://example.invalid/fixture\"\n\n[toolchain]\nchannel = \"stable\"\nversion = \"1.97.0\"\ndate = \"2026-07-09\"\n\n[[project]]\nname = \"fixture\"\npath = \".\"\n",
        )
        .expect("write Vapor workspace manifest");
        fs::write(
            source_root.join("Cargo.toml"),
            "[package]\nname = \"fixture\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        )
        .expect("write Cargo manifest");

        let canonical_superworkspace = fs::canonicalize(&superworkspace_root).unwrap();
        let restored = register_restored_sources(
            &installation,
            &superworkspace_root,
            &[PathBuf::from("sources/client")],
            Some(Path::new("sources/client")),
        )
        .expect("register restored source snapshot");

        let canonical_source = fs::canonicalize(source_root).expect("canonical source");
        assert_eq!(
            restored.superworkspace.as_deref(),
            Some(canonical_superworkspace.as_path())
        );
        assert_eq!(restored.active.as_deref(), Some(canonical_source.as_path()));
        assert_eq!(restored.known.len(), 2);
        assert!(restored.known.contains(&canonical_source));
        assert!(restored.known.contains(&previous_source));
    }

    #[test]
    fn restored_source_registration_clears_a_previous_active_source_when_profile_has_none() {
        let temporary = tempfile::tempdir().expect("temporary state root");
        let installation_root = temporary.path().join("vapor-home");
        let user_data = temporary.path().join("vapor-data");
        let installation = VaporInstallation::initialize_home(&installation_root)
            .expect("initialize Vapor home")
            .with_test_user_data_root(user_data);
        let previous_source = temporary.path().join("other-project");
        fs::create_dir_all(&previous_source).expect("create existing source");
        save(
            &installation,
            &PersistedSourceState {
                superworkspace: None,
                active: Some(previous_source),
                known: Vec::new(),
            },
        )
        .expect("persist prior source state");

        let superworkspace_root = temporary.path().join("restored-workspace");
        let source_root = superworkspace_root.join("sources/client");
        write_restorable_source(&source_root);

        let restored = register_restored_sources(
            &installation,
            &superworkspace_root,
            &[PathBuf::from("sources/client")],
            None,
        )
        .expect("register profile with no selected source");

        assert!(restored.active.is_none());
    }

    #[test]
    fn restored_source_registration_reports_marker_when_source_state_save_fails() {
        let temporary = tempfile::tempdir().expect("temporary state root");
        let installation_root = temporary.path().join("vapor-home");
        let user_data = temporary.path().join("vapor-data");
        let installation = VaporInstallation::initialize_home(&installation_root)
            .expect("initialize Vapor home")
            .with_test_user_data_root(user_data.clone());
        let prior_source = temporary.path().join("prior-project");
        fs::create_dir_all(&prior_source).expect("create prior source");
        let prior_state = PersistedSourceState {
            superworkspace: None,
            active: Some(prior_source.clone()),
            known: vec![prior_source],
        };
        save(&installation, &prior_state).expect("save prior state");
        let state_path = vapor_product_layout::state_root_for(&user_data)
            .unwrap()
            .join(SOURCE_STATE_FILE_NAME);
        let original_state = fs::read(&state_path).expect("read prior state bytes");

        let superworkspace_root = temporary.path().join("restored-workspace");
        write_restorable_source(&superworkspace_root.join("sources/client"));
        let error = register_restored_sources_with_save(
            &installation,
            &superworkspace_root,
            &[PathBuf::from("sources/client")],
            Some(Path::new("sources/client")),
            |_, _| {
                Err(SourceError::Encode {
                    message: "injected save failure".to_owned(),
                })
            },
        )
        .expect_err("injected state save failure must be returned");

        let marker = superworkspace_root.join(crate::SUPERWORKSPACE_MANIFEST_FILE_NAME);
        assert!(
            error
                .to_string()
                .contains("could not complete source registration")
        );
        assert!(error.to_string().contains(&marker.display().to_string()));
        assert_eq!(
            fs::read(&marker).unwrap(),
            b"schema = 1\n\n[superworkspace]\n"
        );
        assert_eq!(fs::read(state_path).unwrap(), original_state);
    }

    #[test]
    fn restored_source_registration_reports_marker_when_workspace_scan_fails() {
        let temporary = tempfile::tempdir().expect("temporary state root");
        let installation_root = temporary.path().join("vapor-home");
        let user_data = temporary.path().join("vapor-data");
        let installation = VaporInstallation::initialize_home(&installation_root)
            .expect("initialize Vapor home")
            .with_test_user_data_root(user_data.clone());
        let previous_source = temporary.path().join("prior-project");
        fs::create_dir_all(&previous_source).expect("create prior source");
        save(
            &installation,
            &PersistedSourceState {
                superworkspace: None,
                active: Some(previous_source.clone()),
                known: vec![previous_source],
            },
        )
        .expect("save prior state");
        let state_path = vapor_product_layout::state_root_for(&user_data)
            .unwrap()
            .join(SOURCE_STATE_FILE_NAME);
        let original_state = fs::read(&state_path).expect("read prior state bytes");

        let superworkspace_root = temporary.path().join("restored-workspace");
        write_restorable_source(&superworkspace_root.join("sources/client"));
        fs::write(superworkspace_root.join(".vaporignore"), [0xff])
            .expect("write unreadable ignore file");

        let error = register_restored_sources(
            &installation,
            &superworkspace_root,
            &[PathBuf::from("sources/client")],
            Some(Path::new("sources/client")),
        )
        .expect_err("workspace scan failure must be reported");

        let marker = superworkspace_root.join(crate::SUPERWORKSPACE_MANIFEST_FILE_NAME);
        assert!(matches!(error, SourceError::RegistrationPartial { .. }));
        assert!(error.to_string().contains(&marker.display().to_string()));
        assert!(marker.is_file());
        assert_eq!(fs::read(state_path).unwrap(), original_state);
    }

    #[test]
    fn invalid_existing_source_state_is_rejected_before_superworkspace_mutation() {
        let temporary = tempfile::tempdir().expect("temporary state root");
        let installation_root = temporary.path().join("vapor-home");
        let user_data = temporary.path().join("vapor-data");
        let installation = VaporInstallation::initialize_home(&installation_root)
            .expect("initialize Vapor home")
            .with_test_user_data_root(user_data.clone());

        let superworkspace_root = temporary.path().join("restored-workspace");
        let source_root = superworkspace_root.join("sources/client");
        write_restorable_source(&source_root);
        let state_root = user_data.join("state");
        fs::create_dir_all(&state_root).expect("create source state directory");
        fs::write(state_root.join(SOURCE_STATE_FILE_NAME), "not = [valid").unwrap();

        let error = register_restored_sources(
            &installation,
            &superworkspace_root,
            &[PathBuf::from("sources/client")],
            Some(Path::new("sources/client")),
        )
        .expect_err("invalid prior state must fail before Superworkspace setup");

        assert!(error.to_string().contains("invalid Vapor source state"));
        assert!(
            !superworkspace_root
                .join(crate::SUPERWORKSPACE_MANIFEST_FILE_NAME)
                .exists(),
            "existing registry errors must not mutate Superworkspace metadata"
        );
    }

    fn write_restorable_source(source_root: &Path) {
        fs::create_dir_all(source_root).expect("create restored source");
        fs::write(
            source_root.join(crate::WORKSPACE_MANIFEST_FILE_NAME),
            "schema = 1\n\n[workspace]\nname = \"fixture\"\norganization = \"example\"\nversion = \"0.1.0\"\nrepository = \"https://example.invalid/fixture\"\n\n[toolchain]\nchannel = \"stable\"\nversion = \"1.97.0\"\ndate = \"2026-07-09\"\n\n[[project]]\nname = \"fixture\"\npath = \".\"\n",
        )
        .expect("write Vapor workspace manifest");
        fs::write(
            source_root.join("Cargo.toml"),
            "[package]\nname = \"fixture\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        )
        .expect("write Cargo manifest");
    }

    #[test]
    fn invalid_active_restore_path_is_rejected_before_superworkspace_mutation() {
        let temporary = tempfile::tempdir().expect("temporary state root");
        let installation_root = temporary.path().join("vapor-home");
        let installation = VaporInstallation::initialize_home(&installation_root)
            .expect("initialize Vapor home")
            .with_test_user_data_root(temporary.path().join("vapor-data"));
        let superworkspace_root = temporary.path().join("restored-workspace");
        let source_root = superworkspace_root.join("sources/client");
        fs::create_dir_all(&source_root).expect("create restored source");
        fs::write(
            source_root.join(crate::WORKSPACE_MANIFEST_FILE_NAME),
            "schema = 1\n\n[workspace]\nname = \"fixture\"\norganization = \"example\"\nversion = \"0.1.0\"\nrepository = \"https://example.invalid/fixture\"\n\n[toolchain]\nchannel = \"stable\"\nversion = \"1.97.0\"\ndate = \"2026-07-09\"\n\n[[project]]\nname = \"fixture\"\npath = \".\"\n",
        )
        .expect("write Vapor workspace manifest");
        fs::write(
            source_root.join("Cargo.toml"),
            "[package]\nname = \"fixture\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        )
        .expect("write Cargo manifest");

        let error = register_restored_sources(
            &installation,
            &superworkspace_root,
            &[PathBuf::from("sources/client")],
            Some(Path::new("sources/missing")),
        )
        .expect_err("an active source outside the registered set must fail");

        assert!(
            error
                .to_string()
                .contains("not among the registered source roots")
        );
        assert!(
            !superworkspace_root
                .join(crate::SUPERWORKSPACE_MANIFEST_FILE_NAME)
                .exists(),
            "validation failure must not create Superworkspace metadata"
        );
    }
}
