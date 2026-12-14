//! Whole-root copy, verification, and launcher-locator repointing.

use ring::digest::{Context, SHA256};
use std::{
    fmt, fs, io,
    io::{Read, Write},
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

const COPY_BUFFER_BYTES: usize = 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VaporRootRelocationPreview {
    pub source_root: PathBuf,
    pub destination_root: PathBuf,
    pub required_bytes: u64,
    pub file_count: u64,
    pub directory_count: u64,
    pub destination_exists: bool,
    pub destination_is_vapor_root: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VaporRootRelocationReport {
    pub preview: VaporRootRelocationPreview,
    pub copied: bool,
    pub locator_repointed: bool,
}

#[derive(Debug)]
pub enum VaporRootRelocationError {
    Io { path: PathBuf, source: io::Error },
    InvalidPath { path: PathBuf, reason: &'static str },
    SourceChanged,
    DestinationConflict(PathBuf),
    VerificationFailed(PathBuf),
    Cancelled,
}

impl fmt::Display for VaporRootRelocationError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io { path, source } => {
                write!(formatter, "{}: {source}", path.display())
            }
            Self::InvalidPath { path, reason } => {
                write!(formatter, "{}: {reason}", path.display())
            }
            Self::SourceChanged => formatter.write_str(
                "the Vapor root changed during copying; the destination was not activated",
            ),
            Self::DestinationConflict(path) => write!(
                formatter,
                "destination already contains unrelated files: {}",
                path.display()
            ),
            Self::VerificationFailed(path) => write!(
                formatter,
                "copied Vapor root did not verify: {}",
                path.display()
            ),
            Self::Cancelled => formatter.write_str("Vapor root relocation was cancelled"),
        }
    }
}

impl std::error::Error for VaporRootRelocationError {}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VaporRootRelocationProgress {
    pub copied_bytes: u64,
    pub total_bytes: u64,
    pub current_path: Option<PathBuf>,
}

/// Inspect the selected root and destination without writing either path.
pub fn preview_vapor_root_relocation(
    source_root: &Path,
    destination_root: &Path,
) -> Result<VaporRootRelocationPreview, VaporRootRelocationError> {
    preview_vapor_root_relocation_with(source_root, destination_root, &mut || false)
}

fn preview_vapor_root_relocation_with(
    source_root: &Path,
    destination_root: &Path,
    is_cancelled: &mut impl FnMut() -> bool,
) -> Result<VaporRootRelocationPreview, VaporRootRelocationError> {
    let (source_root, destination_root) = validate_roots(source_root, destination_root)?;
    let mut entries = Vec::new();
    collect_entries_with_cancel(&source_root, &source_root, &mut entries, is_cancelled)?;
    let mut required_bytes = 0u64;
    let mut file_count = 0u64;
    let mut directory_count = 0u64;
    for (_, _, kind, size, _) in entries {
        if is_cancelled() {
            return Err(VaporRootRelocationError::Cancelled);
        }
        if kind == 1 {
            required_bytes = required_bytes.saturating_add(size);
            file_count += 1;
        } else {
            directory_count += 1;
        }
    }
    let destination_exists = match fs::symlink_metadata(&destination_root) {
        Ok(_) => true,
        Err(error) if error.kind() == io::ErrorKind::NotFound => false,
        Err(source) => {
            return Err(VaporRootRelocationError::Io {
                path: destination_root,
                source,
            });
        }
    };
    let destination_is_vapor_root =
        destination_exists && vapor_product_layout::has_valid_vapor_root_marker(&destination_root);
    if destination_exists && !destination_is_vapor_root {
        let is_empty = fs::read_dir(&destination_root)
            .map_err(|source| VaporRootRelocationError::Io {
                path: destination_root.clone(),
                source,
            })?
            .next()
            .is_none();
        if !is_empty {
            return Err(VaporRootRelocationError::DestinationConflict(
                destination_root,
            ));
        }
    }
    Ok(VaporRootRelocationPreview {
        source_root,
        destination_root,
        required_bytes,
        file_count,
        directory_count,
        destination_exists,
        destination_is_vapor_root,
    })
}

/// Copy and verify the selected Vapor root, then update the user's external
/// launcher locator. The original root is always retained. The caller must
/// ensure Vapor and managed child processes are stopped before applying.
pub fn relocate_vapor_root(
    source_root: &Path,
    destination_root: &Path,
    user_home: &Path,
    apply: bool,
) -> Result<VaporRootRelocationReport, VaporRootRelocationError> {
    relocate_vapor_root_with(
        source_root,
        destination_root,
        user_home,
        apply,
        || false,
        |_| {},
    )
}

/// Cancellable relocation with streamed copy progress for frontend operations.
pub fn relocate_vapor_root_with(
    source_root: &Path,
    destination_root: &Path,
    user_home: &Path,
    apply: bool,
    mut is_cancelled: impl FnMut() -> bool,
    mut report_progress: impl FnMut(VaporRootRelocationProgress),
) -> Result<VaporRootRelocationReport, VaporRootRelocationError> {
    if apply && is_cancelled() {
        return Err(VaporRootRelocationError::Cancelled);
    }
    let preview = if apply {
        preview_vapor_root_relocation_with(source_root, destination_root, &mut is_cancelled)?
    } else {
        preview_vapor_root_relocation(source_root, destination_root)?
    };
    if !apply {
        return Ok(VaporRootRelocationReport {
            preview,
            copied: false,
            locator_repointed: false,
        });
    }

    let copied = copy_verified_tree(
        &preview.source_root,
        &preview.destination_root,
        preview.required_bytes,
        &mut is_cancelled,
        &mut report_progress,
    )?;
    if !vapor_product_layout::has_valid_vapor_root_marker(&preview.destination_root) {
        return Err(VaporRootRelocationError::VerificationFailed(
            preview.destination_root,
        ));
    }
    if is_cancelled() {
        return Err(VaporRootRelocationError::Cancelled);
    }
    vapor_product_layout::write_registered_vapor_root_at(user_home, &preview.destination_root)
        .map_err(|source| VaporRootRelocationError::Io {
            path: user_home.join(vapor_product_layout::VAPOR_ROOT_POINTER_FILE_NAME),
            source,
        })?;

    Ok(VaporRootRelocationReport {
        preview,
        copied,
        locator_repointed: true,
    })
}

fn validate_roots(
    source_root: &Path,
    destination_root: &Path,
) -> Result<(PathBuf, PathBuf), VaporRootRelocationError> {
    for path in [source_root, destination_root] {
        if !path.is_absolute() {
            return Err(VaporRootRelocationError::InvalidPath {
                path: path.to_path_buf(),
                reason: "root path must be absolute",
            });
        }
    }
    let source_metadata =
        fs::symlink_metadata(source_root).map_err(|source| VaporRootRelocationError::Io {
            path: source_root.to_path_buf(),
            source,
        })?;
    if source_metadata.file_type().is_symlink() || !source_metadata.is_dir() {
        return Err(VaporRootRelocationError::InvalidPath {
            path: source_root.to_path_buf(),
            reason: "source must be a real directory",
        });
    }
    let source_root =
        fs::canonicalize(source_root).map_err(|source| VaporRootRelocationError::Io {
            path: source_root.to_path_buf(),
            source,
        })?;
    if !vapor_product_layout::has_valid_vapor_root_marker(&source_root) {
        return Err(VaporRootRelocationError::InvalidPath {
            path: source_root,
            reason: "source does not contain a valid Vapor root marker",
        });
    }

    let destination_name =
        destination_root
            .file_name()
            .ok_or_else(|| VaporRootRelocationError::InvalidPath {
                path: destination_root.to_path_buf(),
                reason: "destination must name a child folder",
            })?;
    let parent =
        destination_root
            .parent()
            .ok_or_else(|| VaporRootRelocationError::InvalidPath {
                path: destination_root.to_path_buf(),
                reason: "destination must have an existing parent directory",
            })?;
    let parent_metadata =
        fs::symlink_metadata(parent).map_err(|source| VaporRootRelocationError::Io {
            path: parent.to_path_buf(),
            source,
        })?;
    if parent_metadata.file_type().is_symlink() || !parent_metadata.is_dir() {
        return Err(VaporRootRelocationError::InvalidPath {
            path: parent.to_path_buf(),
            reason: "destination parent must be a real directory",
        });
    }
    let parent = fs::canonicalize(parent).map_err(|source| VaporRootRelocationError::Io {
        path: parent.to_path_buf(),
        source,
    })?;
    let destination_root = parent.join(destination_name);
    if source_root.starts_with(&destination_root) || destination_root.starts_with(&source_root) {
        return Err(VaporRootRelocationError::InvalidPath {
            path: destination_root,
            reason: "source and destination must not overlap",
        });
    }
    match fs::symlink_metadata(&destination_root) {
        Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_dir() => {
            return Err(VaporRootRelocationError::InvalidPath {
                path: destination_root,
                reason: "destination must be a real directory",
            });
        }
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(source) => {
            return Err(VaporRootRelocationError::Io {
                path: destination_root,
                source,
            });
        }
    }
    Ok((source_root, destination_root))
}

#[derive(Debug)]
struct TreeInventory {
    digest: Vec<u8>,
}

fn inventory_with_cancel(
    root: &Path,
    is_cancelled: &mut impl FnMut() -> bool,
) -> Result<TreeInventory, VaporRootRelocationError> {
    let mut entries = Vec::new();
    collect_entries_with_cancel(root, root, &mut entries, is_cancelled)?;
    entries.sort_by(|left, right| left.0.cmp(&right.0));
    let mut digest = Context::new(&SHA256);
    for (relative, path, kind, _size, _) in entries {
        if is_cancelled() {
            return Err(VaporRootRelocationError::Cancelled);
        }
        let name = path_bytes(&relative);
        digest.update(&[kind]);
        digest.update(&name);
        digest.update(&[0]);
        if kind == 1 {
            let mut file =
                fs::File::open(&path).map_err(|source| VaporRootRelocationError::Io {
                    path: path.clone(),
                    source,
                })?;
            let mut buffer = vec![0; COPY_BUFFER_BYTES];
            loop {
                if is_cancelled() {
                    return Err(VaporRootRelocationError::Cancelled);
                }
                let count =
                    file.read(&mut buffer)
                        .map_err(|source| VaporRootRelocationError::Io {
                            path: path.clone(),
                            source,
                        })?;
                if count == 0 {
                    break;
                }
                digest.update(&buffer[..count]);
            }
        }
        digest.update(&[0xff]);
    }
    Ok(TreeInventory {
        digest: digest.finish().as_ref().to_vec(),
    })
}

#[cfg(unix)]
fn path_bytes(path: &Path) -> Vec<u8> {
    use std::os::unix::ffi::OsStrExt;
    path.as_os_str().as_bytes().to_vec()
}

#[cfg(windows)]
fn path_bytes(path: &Path) -> Vec<u8> {
    use std::os::windows::ffi::OsStrExt;
    path.as_os_str()
        .encode_wide()
        .flat_map(u16::to_le_bytes)
        .collect()
}

#[cfg(not(any(unix, windows)))]
fn path_bytes(path: &Path) -> Vec<u8> {
    path.to_string_lossy().as_bytes().to_vec()
}

fn metadata_snapshot_with_cancel(
    root: &Path,
    is_cancelled: &mut impl FnMut() -> bool,
) -> Result<Vec<(PathBuf, u8, u64, Option<SystemTime>)>, VaporRootRelocationError> {
    let mut entries = Vec::new();
    collect_entries_with_cancel(root, root, &mut entries, is_cancelled)?;
    entries.sort_by(|left, right| left.0.cmp(&right.0));
    Ok(entries
        .into_iter()
        .map(|(relative, _, kind, size, modified)| (relative, kind, size, modified))
        .collect())
}

fn collect_entries_with_cancel(
    root: &Path,
    directory: &Path,
    entries: &mut Vec<(PathBuf, PathBuf, u8, u64, Option<SystemTime>)>,
    is_cancelled: &mut impl FnMut() -> bool,
) -> Result<(), VaporRootRelocationError> {
    if is_cancelled() {
        return Err(VaporRootRelocationError::Cancelled);
    }
    let children = fs::read_dir(directory).map_err(|source| VaporRootRelocationError::Io {
        path: directory.to_path_buf(),
        source,
    })?;
    for child in children {
        if is_cancelled() {
            return Err(VaporRootRelocationError::Cancelled);
        }
        let child = child.map_err(|source| VaporRootRelocationError::Io {
            path: directory.to_path_buf(),
            source,
        })?;
        let path = child.path();
        let metadata =
            fs::symlink_metadata(&path).map_err(|source| VaporRootRelocationError::Io {
                path: path.clone(),
                source,
            })?;
        let relative = path
            .strip_prefix(root)
            .expect("walked path stays beneath selected root")
            .to_path_buf();
        if metadata.file_type().is_symlink() {
            return Err(VaporRootRelocationError::InvalidPath {
                path,
                reason: "root contains a symbolic link or reparse point that cannot be safely relocated",
            });
        }
        if metadata.is_dir() {
            entries.push((relative, path.clone(), 2, 0, metadata.modified().ok()));
            collect_entries_with_cancel(root, &path, entries, is_cancelled)?;
        } else if metadata.is_file() {
            entries.push((relative, path, 1, metadata.len(), metadata.modified().ok()));
        } else {
            return Err(VaporRootRelocationError::InvalidPath {
                path,
                reason: "root contains a special file",
            });
        }
    }
    Ok(())
}

fn destination_matches(
    source: &Path,
    destination: &Path,
    is_cancelled: &mut impl FnMut() -> bool,
) -> Result<bool, VaporRootRelocationError> {
    if is_cancelled() {
        return Err(VaporRootRelocationError::Cancelled);
    }
    match fs::symlink_metadata(destination) {
        Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_dir() => {
            Err(VaporRootRelocationError::InvalidPath {
                path: destination.to_path_buf(),
                reason: "destination must be a real directory",
            })
        }
        Ok(_) if !vapor_product_layout::has_valid_vapor_root_marker(destination) => {
            let mut entries =
                fs::read_dir(destination).map_err(|source| VaporRootRelocationError::Io {
                    path: destination.to_path_buf(),
                    source,
                })?;
            if entries.next().is_none() {
                Ok(false)
            } else {
                Err(VaporRootRelocationError::DestinationConflict(
                    destination.to_path_buf(),
                ))
            }
        }
        Ok(_) => {
            if inventory_with_cancel(source, is_cancelled)?.digest
                == inventory_with_cancel(destination, is_cancelled)?.digest
            {
                Ok(true)
            } else {
                Err(VaporRootRelocationError::DestinationConflict(
                    destination.to_path_buf(),
                ))
            }
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(source) => Err(VaporRootRelocationError::Io {
            path: destination.to_path_buf(),
            source,
        }),
    }
}

fn copy_verified_tree(
    source: &Path,
    destination: &Path,
    total_bytes: u64,
    is_cancelled: &mut impl FnMut() -> bool,
    report_progress: &mut impl FnMut(VaporRootRelocationProgress),
) -> Result<bool, VaporRootRelocationError> {
    if destination_matches(source, destination, is_cancelled)? {
        return Ok(false);
    }
    let source_metadata_before = metadata_snapshot_with_cancel(source, is_cancelled)?;
    let source_before = inventory_with_cancel(source, is_cancelled)?;
    let destination_parent = destination.parent().expect("validated destination parent");
    let existing_empty_destination = match fs::symlink_metadata(destination) {
        Ok(_) => true,
        Err(error) if error.kind() == io::ErrorKind::NotFound => false,
        Err(source) => {
            return Err(VaporRootRelocationError::Io {
                path: destination.to_path_buf(),
                source,
            });
        }
    };
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let staging = destination_parent.join(format!(
        ".{}.vapor-relocating-{}-{nonce}",
        destination
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("root"),
        std::process::id()
    ));
    fs::create_dir(&staging).map_err(|source| VaporRootRelocationError::Io {
        path: staging.clone(),
        source,
    })?;
    report_progress(VaporRootRelocationProgress {
        copied_bytes: 0,
        total_bytes,
        current_path: None,
    });
    let mut copied_bytes = 0u64;
    let copy_result = copy_children(
        source,
        &staging,
        &mut copied_bytes,
        total_bytes,
        is_cancelled,
        report_progress,
    );
    if let Err(error) = copy_result {
        let _ = fs::remove_dir_all(&staging);
        return Err(error);
    }
    if is_cancelled() {
        let _ = fs::remove_dir_all(&staging);
        return Err(VaporRootRelocationError::Cancelled);
    }
    let source_metadata_after = match metadata_snapshot_with_cancel(source, is_cancelled) {
        Ok(snapshot) => snapshot,
        Err(error) => {
            let _ = fs::remove_dir_all(&staging);
            return Err(error);
        }
    };
    let staged = match inventory_with_cancel(&staging, is_cancelled) {
        Ok(inventory) => inventory,
        Err(error) => {
            let _ = fs::remove_dir_all(&staging);
            return Err(error);
        }
    };
    if source_metadata_before != source_metadata_after || source_before.digest != staged.digest {
        let _ = fs::remove_dir_all(&staging);
        return Err(VaporRootRelocationError::SourceChanged);
    }
    if is_cancelled() {
        let _ = fs::remove_dir_all(&staging);
        return Err(VaporRootRelocationError::Cancelled);
    }
    let source_metadata = match fs::metadata(source) {
        Ok(metadata) => metadata,
        Err(source_error) => {
            let _ = fs::remove_dir_all(&staging);
            return Err(VaporRootRelocationError::Io {
                path: source.to_path_buf(),
                source: source_error,
            });
        }
    };
    fs::set_permissions(&staging, source_metadata.permissions()).map_err(|source| {
        let _ = fs::remove_dir_all(&staging);
        VaporRootRelocationError::Io {
            path: staging.clone(),
            source,
        }
    })?;
    if existing_empty_destination {
        fs::remove_dir(destination).map_err(|source| VaporRootRelocationError::Io {
            path: destination.to_path_buf(),
            source,
        })?;
    }
    fs::rename(&staging, destination).map_err(|source| {
        let _ = fs::remove_dir_all(&staging);
        VaporRootRelocationError::Io {
            path: destination.to_path_buf(),
            source,
        }
    })?;
    Ok(true)
}

fn copy_children(
    source_dir: &Path,
    destination: &Path,
    copied_bytes: &mut u64,
    total_bytes: u64,
    is_cancelled: &mut impl FnMut() -> bool,
    report_progress: &mut impl FnMut(VaporRootRelocationProgress),
) -> Result<(), VaporRootRelocationError> {
    for child in fs::read_dir(source_dir).map_err(|source| VaporRootRelocationError::Io {
        path: source_dir.to_path_buf(),
        source,
    })? {
        if is_cancelled() {
            return Err(VaporRootRelocationError::Cancelled);
        }
        let child = child.map_err(|source| VaporRootRelocationError::Io {
            path: source_dir.to_path_buf(),
            source,
        })?;
        let from = child.path();
        let to = destination.join(child.file_name());
        let metadata =
            fs::symlink_metadata(&from).map_err(|source| VaporRootRelocationError::Io {
                path: from.clone(),
                source,
            })?;
        if metadata.file_type().is_symlink() {
            return Err(VaporRootRelocationError::InvalidPath {
                path: from,
                reason: "root changed during copy and now contains a symlink",
            });
        }
        if metadata.is_dir() {
            fs::create_dir(&to).map_err(|source| VaporRootRelocationError::Io {
                path: to.clone(),
                source,
            })?;
            copy_children(
                &from,
                &to,
                copied_bytes,
                total_bytes,
                is_cancelled,
                report_progress,
            )?;
            fs::set_permissions(&to, metadata.permissions())
                .map_err(|source| VaporRootRelocationError::Io { path: to, source })?;
        } else if metadata.is_file() {
            let mut input =
                fs::File::open(&from).map_err(|source| VaporRootRelocationError::Io {
                    path: from.clone(),
                    source,
                })?;
            let mut output = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&to)
                .map_err(|source| VaporRootRelocationError::Io {
                    path: to.clone(),
                    source,
                })?;
            let mut buffer = vec![0; COPY_BUFFER_BYTES];
            loop {
                if is_cancelled() {
                    return Err(VaporRootRelocationError::Cancelled);
                }
                let count =
                    input
                        .read(&mut buffer)
                        .map_err(|source| VaporRootRelocationError::Io {
                            path: from.clone(),
                            source,
                        })?;
                if count == 0 {
                    break;
                }
                output.write_all(&buffer[..count]).map_err(|source| {
                    VaporRootRelocationError::Io {
                        path: to.clone(),
                        source,
                    }
                })?;
                *copied_bytes = copied_bytes.saturating_add(count as u64);
                report_progress(VaporRootRelocationProgress {
                    copied_bytes: *copied_bytes,
                    total_bytes,
                    current_path: Some(from.clone()),
                });
            }
            output
                .flush()
                .map_err(|source| VaporRootRelocationError::Io {
                    path: to.clone(),
                    source,
                })?;
            let mut writable = metadata.permissions();
            writable.set_readonly(false);
            fs::set_permissions(&to, writable).map_err(|source| VaporRootRelocationError::Io {
                path: to.clone(),
                source,
            })?;
            let file = fs::OpenOptions::new()
                .write(true)
                .open(&to)
                .map_err(|source| VaporRootRelocationError::Io {
                    path: to.clone(),
                    source,
                })?;
            if let Ok(modified) = metadata.modified() {
                file.set_times(fs::FileTimes::new().set_modified(modified))
                    .map_err(|source| VaporRootRelocationError::Io {
                        path: to.clone(),
                        source,
                    })?;
            }
            fs::set_permissions(&to, metadata.permissions())
                .map_err(|source| VaporRootRelocationError::Io { path: to, source })?;
        } else {
            return Err(VaporRootRelocationError::InvalidPath {
                path: from,
                reason: "root contains a special file",
            });
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{cell::Cell, fs, path::Path};
    use tempfile::TempDir;

    fn vapor_root(parent: &Path, name: &str) -> std::path::PathBuf {
        let root = parent.join(name);
        vapor_product_layout::initialize_vapor_root(&root).expect("initialize root");
        root
    }

    #[test]
    fn preview_counts_files_and_bytes_without_mutating_paths() {
        let temp = TempDir::new().expect("temporary directory");
        let source = vapor_root(temp.path(), "source");
        fs::write(source.join("file.txt"), b"hello").expect("source file");
        let destination = temp.path().join("destination");

        let preview =
            preview_vapor_root_relocation(&source, &destination).expect("preview root relocation");

        assert_eq!(preview.source_root, fs::canonicalize(&source).unwrap());
        assert_eq!(preview.destination_root, destination);
        assert_eq!(preview.file_count, 2, "marker and payload file");
        assert!(preview.required_bytes >= 5);
        assert!(source.exists());
        assert!(!preview.destination_root.exists());
    }

    #[test]
    fn apply_copies_verifies_and_repoints_without_removing_source() {
        let temp = TempDir::new().expect("temporary directory");
        let home = temp.path().join("home");
        fs::create_dir(&home).expect("home");
        let source = vapor_root(temp.path(), "source");
        fs::create_dir_all(source.join("tools/cargo/home/registry")).expect("target directories");
        fs::write(
            source.join("tools/cargo/home/registry/index"),
            b"cache data",
        )
        .expect("cache file");
        let destination = temp.path().join("destination");

        let report =
            relocate_vapor_root(&source, &destination, &home, true).expect("apply root relocation");

        assert!(report.copied);
        assert!(report.locator_repointed);
        assert!(source.join("tools/cargo/home/registry/index").is_file());
        assert_eq!(
            fs::read(destination.join("tools/cargo/home/registry/index")).unwrap(),
            b"cache data"
        );
        assert_eq!(
            vapor_product_layout::read_registered_vapor_root_at(&home),
            Some(fs::canonicalize(&destination).unwrap())
        );
    }

    #[test]
    fn apply_preserves_file_modification_time_and_readonly_bit() {
        let temp = TempDir::new().expect("temporary directory");
        let home = temp.path().join("home");
        fs::create_dir(&home).expect("home");
        let source = vapor_root(temp.path(), "source");
        let source_file = source.join("file.txt");
        fs::write(&source_file, b"portable metadata").expect("source file");
        let fixed_time = UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000);
        fs::OpenOptions::new()
            .write(true)
            .open(&source_file)
            .unwrap()
            .set_times(fs::FileTimes::new().set_modified(fixed_time))
            .unwrap();
        let mut permissions = fs::metadata(&source_file).unwrap().permissions();
        permissions.set_readonly(true);
        fs::set_permissions(&source_file, permissions).unwrap();
        let source_metadata = fs::metadata(&source_file).unwrap();
        let destination = temp.path().join("destination");

        relocate_vapor_root(&source, &destination, &home, true).unwrap();

        let copied_metadata = fs::metadata(destination.join("file.txt")).unwrap();
        assert_eq!(
            copied_metadata.modified().unwrap(),
            source_metadata.modified().unwrap()
        );
        assert_eq!(
            copied_metadata.permissions().readonly(),
            source_metadata.permissions().readonly()
        );
    }

    #[test]
    fn verified_existing_destination_allows_locator_retry() {
        let temp = TempDir::new().expect("temporary directory");
        let home = temp.path().join("home");
        fs::create_dir(&home).expect("home");
        let source = vapor_root(temp.path(), "source");
        fs::write(source.join("file.txt"), b"same").expect("source file");
        let destination = temp.path().join("destination");
        let mut cancelled = || false;
        let mut progress = |_| {};
        copy_verified_tree(
            &source,
            &destination,
            preview_vapor_root_relocation(&source, &destination)
                .unwrap()
                .required_bytes,
            &mut cancelled,
            &mut progress,
        )
        .unwrap();

        let report =
            relocate_vapor_root(&source, &destination, &home, true).expect("retry locator repoint");

        assert!(!report.copied);
        assert!(report.locator_repointed);
    }

    #[test]
    fn conflicting_destination_is_never_overwritten() {
        let temp = TempDir::new().expect("temporary directory");
        let home = temp.path().join("home");
        fs::create_dir(&home).expect("home");
        let source = vapor_root(temp.path(), "source");
        let destination = temp.path().join("destination");
        fs::create_dir(&destination).expect("destination");
        fs::write(destination.join("authored.txt"), b"keep me").expect("authored file");

        assert!(relocate_vapor_root(&source, &destination, &home, true).is_err());
        assert_eq!(
            fs::read(destination.join("authored.txt")).unwrap(),
            b"keep me"
        );
        assert!(!source.join("authored.txt").exists());
    }

    #[test]
    fn different_marked_destination_is_never_overwritten() {
        let temp = TempDir::new().expect("temporary directory");
        let home = temp.path().join("home");
        fs::create_dir(&home).expect("home");
        let source = vapor_root(temp.path(), "source");
        let destination = vapor_root(temp.path(), "destination");
        fs::write(source.join("file.txt"), b"source").expect("source file");
        fs::write(destination.join("file.txt"), b"destination")
            .expect("different destination file");

        assert!(relocate_vapor_root(&source, &destination, &home, true).is_err());
        assert_eq!(
            fs::read(destination.join("file.txt")).unwrap(),
            b"destination"
        );
        assert_eq!(
            vapor_product_layout::read_registered_vapor_root_at(&home),
            None
        );
    }

    #[test]
    fn cancellation_removes_only_staging_and_keeps_source_active() {
        let temp = TempDir::new().expect("temporary directory");
        let home = temp.path().join("home");
        fs::create_dir(&home).expect("home");
        let source = vapor_root(temp.path(), "source");
        fs::write(source.join("file.txt"), vec![7; COPY_BUFFER_BYTES * 3])
            .expect("large test file");
        let destination = temp.path().join("destination");
        let cancel_after_progress = Cell::new(false);
        let result = relocate_vapor_root_with(
            &source,
            &destination,
            &home,
            true,
            || cancel_after_progress.get(),
            |progress| {
                if progress.copied_bytes > 0 {
                    cancel_after_progress.set(true);
                }
            },
        );

        assert!(matches!(result, Err(VaporRootRelocationError::Cancelled)));
        assert!(source.join("file.txt").is_file());
        assert!(!destination.exists());
        assert_eq!(
            vapor_product_layout::read_registered_vapor_root_at(&home),
            None
        );
        assert!(fs::read_dir(temp.path()).unwrap().all(|entry| {
            !entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .contains("vapor-relocating")
        }));
    }

    #[test]
    fn pre_cancelled_relocation_stops_before_scan_or_progress() {
        let temp = TempDir::new().expect("temporary directory");
        let home = temp.path().join("home");
        fs::create_dir(&home).expect("home");
        let source = vapor_root(temp.path(), "source");
        fs::write(source.join("file.txt"), b"content").expect("source file");
        let destination = temp.path().join("destination");
        let progress_reported = Cell::new(false);

        let result = relocate_vapor_root_with(
            &source,
            &destination,
            &home,
            true,
            || true,
            |_| progress_reported.set(true),
        );

        assert!(matches!(result, Err(VaporRootRelocationError::Cancelled)));
        assert!(
            !progress_reported.get(),
            "cancel before staging/copy progress"
        );
        assert!(source.join("file.txt").is_file());
        assert!(!destination.exists());
        assert_eq!(
            vapor_product_layout::read_registered_vapor_root_at(&home),
            None
        );
    }

    #[test]
    fn inventory_observes_cancellation_between_hash_chunks() {
        let temp = TempDir::new().expect("temporary directory");
        let root = temp.path().join("source");
        fs::create_dir(&root).expect("source directory");
        fs::write(root.join("large.bin"), vec![3; COPY_BUFFER_BYTES * 3]).expect("large test file");
        let polls = Cell::new(0);

        let result = inventory_with_cancel(&root, &mut || {
            let count = polls.get() + 1;
            polls.set(count);
            count >= 5
        });

        assert!(matches!(result, Err(VaporRootRelocationError::Cancelled)));
        assert_eq!(polls.get(), 5, "poll before reading the next hash chunk");
    }

    #[test]
    fn source_change_during_copy_prevents_activation() {
        let temp = TempDir::new().expect("temporary directory");
        let home = temp.path().join("home");
        fs::create_dir(&home).expect("home");
        let source = vapor_root(temp.path(), "source");
        fs::write(source.join("large.bin"), vec![9; COPY_BUFFER_BYTES * 2])
            .expect("large test file");
        let destination = temp.path().join("destination");
        let mut changed = false;
        let result = relocate_vapor_root_with(
            &source,
            &destination,
            &home,
            true,
            || false,
            |progress| {
                if progress.copied_bytes > 0 && !changed {
                    fs::write(source.join("late.txt"), b"changed during copy")
                        .expect("mutate source during copy");
                    changed = true;
                }
            },
        );

        assert!(matches!(
            result,
            Err(VaporRootRelocationError::SourceChanged)
        ));
        assert!(source.join("late.txt").is_file());
        assert!(!destination.exists());
        assert_eq!(
            vapor_product_layout::read_registered_vapor_root_at(&home),
            None
        );
    }
}
