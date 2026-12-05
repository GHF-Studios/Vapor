//! Bounded extraction for Vapor-owned, digest-pinned tool archives.
//!
//! This handles only the tar formats currently used by Vapor's managed
//! cross-target and Tracy tools. Callers own download limits and integrity
//! verification; this module owns archive path/type/expanded-size policy.

use flate2::read::GzDecoder;
use std::collections::HashSet;
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufReader, Read, Write};
use std::path::{Component, Path, PathBuf};
use tar::{Archive, EntryType};
use xz_native::XzReader;

const MAX_ENTRY_COUNT: usize = 500_000;
const MAX_EXPANDED_TAR_BYTES: u64 = 16 * 1024 * 1024 * 1024;
const MAX_PAX_GLOBAL_HEADER_BYTES: u64 = 64 * 1024;

#[derive(Debug, Clone, Copy)]
pub(crate) struct TarExtractionPolicy {
    pub(crate) strip_components: usize,
    pub(crate) max_entries: usize,
    pub(crate) max_unpacked_bytes: u64,
    pub(crate) allow_internal_symlinks: bool,
    pub(crate) require_single_root: bool,
    pub(crate) allow_dot_prefix: bool,
}

impl TarExtractionPolicy {
    pub(crate) const fn toolchain(strip_components: usize) -> Self {
        Self {
            strip_components,
            max_entries: MAX_ENTRY_COUNT,
            max_unpacked_bytes: MAX_EXPANDED_TAR_BYTES,
            allow_internal_symlinks: true,
            require_single_root: true,
            allow_dot_prefix: false,
        }
    }

    pub(crate) const fn source_tree() -> Self {
        Self {
            strip_components: 0,
            max_entries: 100_000,
            max_unpacked_bytes: 2 * 1024 * 1024 * 1024,
            allow_internal_symlinks: true,
            require_single_root: true,
            allow_dot_prefix: false,
        }
    }

    /// Keep a provider-owned flat payload layout while accepting distinct
    /// top-level paths such as `config.sh`, `bin/`, and `externals/`. Some
    /// upstream tar producers prefix every entry with the harmless `./`.
    pub(crate) const fn flat_tool() -> Self {
        Self {
            strip_components: 0,
            max_entries: 20_000,
            max_unpacked_bytes: 2 * 1024 * 1024 * 1024,
            allow_internal_symlinks: true,
            require_single_root: false,
            allow_dot_prefix: true,
        }
    }
}

#[derive(Debug)]
pub(crate) struct ArchiveExtractError(String);

impl ArchiveExtractError {
    fn new(message: impl Into<String>) -> Self {
        Self(message.into())
    }
}

impl fmt::Display for ArchiveExtractError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl std::error::Error for ArchiveExtractError {}

pub(crate) fn extract_tar_gz(
    archive_path: &Path,
    destination: &Path,
    policy: TarExtractionPolicy,
) -> Result<(), ArchiveExtractError> {
    let file = File::open(archive_path).map_err(|error| {
        ArchiveExtractError::new(format!(
            "could not open archive `{}`: {error}",
            archive_path.display()
        ))
    })?;
    extract_tar(GzDecoder::new(file), destination, policy)
}

/// Extract a digest-verified, flat managed-tool tarball into an empty staging directory.
///
/// The caller owns acquisition and digest verification. This boundary owns
/// path, link, entry-count, and expanded-size validation.
pub fn extract_managed_tool_tar_gz(archive_path: &Path, destination: &Path) -> Result<(), String> {
    extract_tar_gz(archive_path, destination, TarExtractionPolicy::flat_tool())
        .map_err(|error| error.to_string())
}

pub(crate) fn extract_tar_xz(
    archive_path: &Path,
    destination: &Path,
    policy: TarExtractionPolicy,
) -> Result<(), ArchiveExtractError> {
    let file = File::open(archive_path).map_err(|error| {
        ArchiveExtractError::new(format!(
            "could not open archive `{}`: {error}",
            archive_path.display()
        ))
    })?;
    extract_tar(XzReader::new(BufReader::new(file)), destination, policy)
}

fn extract_tar<R: Read>(
    reader: R,
    destination: &Path,
    policy: TarExtractionPolicy,
) -> Result<(), ArchiveExtractError> {
    if policy.max_entries == 0 || policy.max_entries > MAX_ENTRY_COUNT {
        return Err(ArchiveExtractError::new("invalid archive entry limit"));
    }
    if policy.max_unpacked_bytes == 0 || policy.max_unpacked_bytes > MAX_EXPANDED_TAR_BYTES {
        return Err(ArchiveExtractError::new("invalid archive expansion limit"));
    }
    let root_metadata = fs::symlink_metadata(destination).map_err(|error| {
        ArchiveExtractError::new(format!("could not inspect extraction root: {error}"))
    })?;
    if root_metadata.file_type().is_symlink() || !root_metadata.is_dir() {
        return Err(ArchiveExtractError::new(
            "extraction root must be a real directory",
        ));
    }
    let root = fs::canonicalize(destination).map_err(|error| {
        ArchiveExtractError::new(format!("could not resolve extraction root: {error}"))
    })?;

    // One extra decompressed byte distinguishes an archive exactly at the cap
    // from one that attempts to expand beyond it. File payloads have their own
    // aggregate cap below as well.
    let mut archive = Archive::new(reader.take(policy.max_unpacked_bytes + 1));
    let entries = archive.entries().map_err(|error| {
        ArchiveExtractError::new(format!("could not read tar entries: {error}"))
    })?;
    let mut seen = HashSet::new();
    let mut symlinks = Vec::new();
    let mut root_component: Option<String> = None;
    let mut unpacked_bytes = 0_u64;
    let mut entry_count = 0_usize;

    for entry in entries {
        let mut entry = entry.map_err(|error| {
            ArchiveExtractError::new(format!("could not read tar entry: {error}"))
        })?;
        entry_count += 1;
        if entry_count > policy.max_entries {
            return Err(ArchiveExtractError::new("archive has too many entries"));
        }

        let kind = entry.header().entry_type();
        if kind.is_pax_global_extensions() {
            let size = entry.header().size().map_err(|error| {
                ArchiveExtractError::new(format!(
                    "global PAX header has an invalid size: {error}"
                ))
            })?;
            if size > MAX_PAX_GLOBAL_HEADER_BYTES {
                return Err(ArchiveExtractError::new(
                    "global PAX header exceeds its 64 KiB limit",
                ));
            }
            let extensions = entry
                .pax_extensions()
                .map_err(|error| {
                    ArchiveExtractError::new(format!(
                        "could not read global PAX header: {error}"
                    ))
                })?
                .ok_or_else(|| ArchiveExtractError::new("global PAX header has no fields"))?;
            for extension in extensions {
                let extension = extension.map_err(|error| {
                    ArchiveExtractError::new(format!(
                        "global PAX header contains an invalid field: {error}"
                    ))
                })?;
                if extension.key_bytes() != b"comment" {
                    return Err(ArchiveExtractError::new(format!(
                        "global PAX field `{}` is not permitted",
                        String::from_utf8_lossy(extension.key_bytes())
                    )));
                }
            }
            continue;
        }

        let archive_path = entry.path().map_err(|error| {
            ArchiveExtractError::new(format!("archive entry has an invalid path: {error}"))
        })?;
        let (root_name, relative) = strip_archive_root(
            &archive_path,
            policy.strip_components,
            policy.allow_dot_prefix,
        )?;
        if policy.require_single_root {
            if let Some(existing) = &root_component {
                if existing != &root_name {
                    return Err(ArchiveExtractError::new(
                        "archive entries do not share one expected top-level directory",
                    ));
                }
            } else {
                root_component = Some(root_name);
            }
        }

        if relative.as_os_str().is_empty() {
            if kind == EntryType::Directory {
                continue;
            }
            return Err(ArchiveExtractError::new(
                "archive root must be a directory, not a file or link",
            ));
        }
        let key = relative.to_string_lossy().to_ascii_lowercase();
        if !seen.insert(key) {
            return Err(ArchiveExtractError::new("archive contains duplicate paths"));
        }

        match kind {
            EntryType::Directory => ensure_archive_directory(&root, &relative)?,
            EntryType::Regular => {
                let declared_size = entry.header().size().map_err(|error| {
                    ArchiveExtractError::new(format!("archive entry has an invalid size: {error}"))
                })?;
                unpacked_bytes = unpacked_bytes
                    .checked_add(declared_size)
                    .filter(|size| *size <= policy.max_unpacked_bytes)
                    .ok_or_else(|| {
                        ArchiveExtractError::new("archive payload exceeds its size limit")
                    })?;
                let target = ensure_archive_file_parent(&root, &relative)?;
                let mut output = OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&target)
                    .map_err(|error| {
                        ArchiveExtractError::new(format!(
                            "could not create archive file `{}`: {error}",
                            target.display()
                        ))
                    })?;
                copy_exact(&mut entry, &mut output, declared_size)?;
                set_file_mode(&target, entry.header().mode().unwrap_or(0))?;
            }
            EntryType::Symlink if policy.allow_internal_symlinks => {
                let link_target = entry
                    .link_name()
                    .map_err(|error| {
                        ArchiveExtractError::new(format!("archive link target is invalid: {error}"))
                    })?
                    .ok_or_else(|| ArchiveExtractError::new("archive symlink has no target"))?;
                validate_internal_link(&relative, &link_target)?;
                let target = ensure_archive_file_parent(&root, &relative)?;
                if fs::symlink_metadata(&target).is_ok() {
                    return Err(ArchiveExtractError::new(
                        "archive symlink collides with an existing path",
                    ));
                }
                create_symlink(&link_target, &target)?;
                symlinks.push(target);
            }
            _ => {
                return Err(ArchiveExtractError::new(format!(
                    "archive contains unsupported entry type 0x{:02x} for `{}`",
                    kind.as_byte(),
                    archive_path.display(),
                )));
            }
        }
    }

    if entry_count == 0 {
        return Err(ArchiveExtractError::new("archive is empty"));
    }
    // Validate symlinks after every entry exists. Lexical `..` checks alone
    // are insufficient when a target traverses an earlier or later symlink.
    // Canonicalization follows the complete chain and rejects dangling links,
    // loops, and any target that resolves beyond the extraction root.
    for link in symlinks {
        let resolved = fs::canonicalize(&link).map_err(|error| {
            ArchiveExtractError::new(format!(
                "archive symlink `{}` does not resolve inside its extraction root: {error}",
                link.display()
            ))
        })?;
        if !resolved.starts_with(&root) {
            return Err(ArchiveExtractError::new(format!(
                "archive symlink `{}` resolves outside its extraction root",
                link.display()
            )));
        }
    }
    // Drain trailing tar padding/data too: entry iteration stops at the tar
    // terminator, which otherwise would leave a decompression bomb after it
    // outside the expanded-stream budget.
    let mut remaining = archive.into_inner();
    io::copy(&mut remaining, &mut io::sink()).map_err(|error| {
        ArchiveExtractError::new(format!("could not finish reading archive: {error}"))
    })?;
    if remaining.limit() == 0 {
        return Err(ArchiveExtractError::new(
            "archive exceeds its decompressed-size limit",
        ));
    }
    Ok(())
}

fn strip_archive_root(
    path: &Path,
    strip_components: usize,
    allow_dot_prefix: bool,
) -> Result<(String, PathBuf), ArchiveExtractError> {
    if path.as_os_str().is_empty() || path.is_absolute() {
        return Err(ArchiveExtractError::new(format!(
            "archive contains an unsafe path `{}`",
            path.display()
        )));
    }
    let mut components = Vec::new();
    let mut leading_dot_prefix = true;
    let mut saw_dot_prefix = false;
    for component in path.components() {
        let part = match component {
            Component::CurDir if allow_dot_prefix && leading_dot_prefix => {
                saw_dot_prefix = true;
                continue;
            }
            Component::Normal(part) => {
                leading_dot_prefix = false;
                part
            }
            _ => {
                return Err(ArchiveExtractError::new(format!(
                    "archive contains an unsafe path `{}`",
                    path.display()
                )));
            }
        };
        let text = part
            .to_str()
            .ok_or_else(|| ArchiveExtractError::new("archive path is not UTF-8"))?;
        if text.is_empty()
            || text.chars().any(|character| {
                matches!(character, '\\' | ':' | '<' | '>' | '"' | '|' | '?' | '*')
                    || character.is_control()
            })
            || matches!(text.chars().last(), Some('.' | ' '))
        {
            return Err(ArchiveExtractError::new(format!(
                "archive contains an unsafe path `{}`",
                path.display()
            )));
        }
        components.push(part.to_os_string());
    }
    if components.is_empty() && saw_dot_prefix {
        return Ok((String::new(), PathBuf::new()));
    }
    if components.len() < strip_components {
        return Err(ArchiveExtractError::new(
            "archive path is shorter than the configured root stripping",
        ));
    }
    let root_name = components[0]
        .to_str()
        .ok_or_else(|| ArchiveExtractError::new("archive root is not UTF-8"))?
        .to_owned();
    let mut relative = PathBuf::new();
    for part in components.into_iter().skip(strip_components) {
        relative.push(part);
    }
    Ok((root_name, relative))
}

fn ensure_archive_directory(root: &Path, relative: &Path) -> Result<(), ArchiveExtractError> {
    let target = ensure_archive_file_parent(root, relative)?;
    match fs::symlink_metadata(&target) {
        Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_dir() => Err(
            ArchiveExtractError::new("archive directory collides with a non-directory"),
        ),
        Ok(_) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            fs::create_dir(&target).map_err(|source| {
                ArchiveExtractError::new(format!("could not create archive directory: {source}"))
            })
        }
        Err(error) => Err(ArchiveExtractError::new(format!(
            "could not inspect archive directory: {error}"
        ))),
    }
}

fn ensure_archive_file_parent(
    root: &Path,
    relative: &Path,
) -> Result<PathBuf, ArchiveExtractError> {
    let mut current = root.to_path_buf();
    if let Some(parent) = relative.parent() {
        for component in parent.components() {
            let Component::Normal(part) = component else {
                return Err(ArchiveExtractError::new(
                    "archive contains an unsafe parent path",
                ));
            };
            current.push(part);
            match fs::symlink_metadata(&current) {
                Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_dir() => {
                    return Err(ArchiveExtractError::new(
                        "archive path traverses a non-directory or symlink",
                    ));
                }
                Ok(_) => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    fs::create_dir(&current).map_err(|source| {
                        ArchiveExtractError::new(format!(
                            "could not create archive parent directory: {source}"
                        ))
                    })?;
                }
                Err(error) => {
                    return Err(ArchiveExtractError::new(format!(
                        "could not inspect archive parent directory: {error}"
                    )));
                }
            }
        }
    }
    let target = root.join(relative);
    let parent = target
        .parent()
        .ok_or_else(|| ArchiveExtractError::new("archive path has no parent"))?;
    if !parent.starts_with(root) {
        return Err(ArchiveExtractError::new(
            "archive path escapes its extraction root",
        ));
    }
    Ok(target)
}

fn validate_internal_link(link_path: &Path, link_target: &Path) -> Result<(), ArchiveExtractError> {
    if link_target.as_os_str().is_empty() || link_target.is_absolute() {
        return Err(ArchiveExtractError::new(
            "archive symlink target is not relative",
        ));
    }
    let mut resolved = link_path
        .parent()
        .ok_or_else(|| ArchiveExtractError::new("archive symlink has no parent"))?
        .components()
        .filter_map(|component| match component {
            Component::Normal(part) => Some(part.to_os_string()),
            _ => None,
        })
        .collect::<Vec<_>>();
    for component in link_target.components() {
        match component {
            Component::Normal(part) => {
                let text = part.to_str().ok_or_else(|| {
                    ArchiveExtractError::new("archive symlink target is not UTF-8")
                })?;
                if text.chars().any(|character| {
                    matches!(character, '\\' | ':' | '<' | '>' | '"' | '|' | '?' | '*')
                        || character.is_control()
                }) {
                    return Err(ArchiveExtractError::new("archive symlink target is unsafe"));
                }
                resolved.push(part.to_os_string());
            }
            Component::CurDir => {}
            Component::ParentDir if resolved.pop().is_some() => {}
            _ => return Err(ArchiveExtractError::new("archive symlink escapes its root")),
        }
    }
    Ok(())
}

fn copy_exact(
    input: &mut impl Read,
    output: &mut impl Write,
    expected_size: u64,
) -> Result<(), ArchiveExtractError> {
    let copied = io::copy(&mut (&mut *input).take(expected_size), output).map_err(|error| {
        ArchiveExtractError::new(format!("could not extract archive file: {error}"))
    })?;
    if copied != expected_size {
        return Err(ArchiveExtractError::new(
            "archive entry is shorter than its declared size",
        ));
    }
    let mut extra = [0_u8; 1];
    if input.read(&mut extra).map_err(|error| {
        ArchiveExtractError::new(format!("could not verify archive file: {error}"))
    })? != 0
    {
        return Err(ArchiveExtractError::new(
            "archive entry exceeds its declared size",
        ));
    }
    Ok(())
}

fn set_file_mode(path: &Path, source_mode: u32) -> Result<(), ArchiveExtractError> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = if source_mode & 0o111 != 0 {
            0o755
        } else {
            0o644
        };
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).map_err(|error| {
            ArchiveExtractError::new(format!("could not set extracted file permissions: {error}"))
        })?;
    }
    #[cfg(not(unix))]
    let _ = (path, source_mode);
    Ok(())
}

#[cfg(unix)]
fn create_symlink(target: &Path, destination: &Path) -> Result<(), ArchiveExtractError> {
    std::os::unix::fs::symlink(target, destination).map_err(|error| {
        ArchiveExtractError::new(format!("could not create archive symlink: {error}"))
    })
}

#[cfg(not(unix))]
fn create_symlink(_: &Path, _: &Path) -> Result<(), ArchiveExtractError> {
    Err(ArchiveExtractError::new(
        "internal archive symlinks are only supported on Unix hosts",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::{Compression, write::GzEncoder};
    use std::io::Cursor;
    use tar::{Builder, Header};
    use xz_native::XzWriter;

    fn tar_bytes(entries: &[(&str, EntryType, &[u8], Option<&str>)]) -> Vec<u8> {
        let mut builder = Builder::new(Vec::new());
        for (path, kind, contents, target) in entries {
            let mut header = Header::new_gnu();
            header.set_entry_type(*kind);
            header.set_size(contents.len() as u64);
            header.set_mode(if *kind == EntryType::Regular {
                0o755
            } else {
                0o777
            });
            header.set_path(path).unwrap();
            if let Some(target) = target {
                header.set_link_name(target).unwrap();
            }
            header.set_cksum();
            builder.append(&header, *contents).unwrap();
        }
        builder.into_inner().unwrap()
    }

    fn pax_record(key: &str, value: &str) -> Vec<u8> {
        let body = format!("{key}={value}\n");
        let mut length = body.len() + 2;
        loop {
            let updated = body.len() + length.to_string().len() + 1;
            if updated == length {
                return format!("{length} {body}").into_bytes();
            }
            length = updated;
        }
    }

    fn tar_with_global_pax_header(key: &str, value: &str) -> Vec<u8> {
        let mut archive = GzEncoder::new(Vec::new(), Compression::default());
        let mut builder = Builder::new(&mut archive);
        let metadata = pax_record(key, value);
        let mut header = Header::new_gnu();
        header.set_entry_type(EntryType::XGlobalHeader);
        header.set_size(metadata.len() as u64);
        header.set_mode(0o644);
        header.set_path("pax_global_header").unwrap();
        header.set_cksum();
        builder.append(&header, metadata.as_slice()).unwrap();
        let mut file = Header::new_gnu();
        file.set_entry_type(EntryType::Regular);
        file.set_size(4);
        file.set_mode(0o644);
        file.set_path("tracy/source.txt").unwrap();
        file.set_cksum();
        builder.append(&file, &b"data"[..]).unwrap();
        drop(builder);
        archive.finish().unwrap()
    }

    fn xz_bytes(bytes: &[u8]) -> Vec<u8> {
        let mut encoder = XzWriter::new(Vec::new(), 0).unwrap();
        encoder.write_all(bytes).unwrap();
        encoder.finish().unwrap()
    }

    #[test]
    fn extracts_xz_tar_with_one_root_component_stripped() {
        let archive = xz_bytes(&tar_bytes(&[
            ("zig-root", EntryType::Directory, b"", None),
            ("zig-root/bin/zig", EntryType::Regular, b"binary", None),
            ("zig-root/lib", EntryType::Directory, b"", None),
        ]));
        let temp = tempfile::tempdir().unwrap();
        let archive_path = temp.path().join("tools.tar.xz");
        fs::write(&archive_path, archive).unwrap();
        let destination = temp.path().join("unpacked");
        fs::create_dir(&destination).unwrap();

        extract_tar_xz(
            &archive_path,
            &destination,
            TarExtractionPolicy::toolchain(1),
        )
        .unwrap();

        assert_eq!(fs::read(destination.join("bin/zig")).unwrap(), b"binary");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(destination.join("bin/zig"))
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o755
            );
        }
        assert!(destination.join("lib").is_dir());
    }

    #[test]
    fn extracts_flat_tool_archives_without_inventing_a_single_archive_root() {
        let archive = xz_bytes(&tar_bytes(&[
            ("config.sh", EntryType::Regular, b"setup", None),
            ("bin/Runner.Listener", EntryType::Regular, b"runner", None),
            (
                "externals/node20/bin/node",
                EntryType::Regular,
                b"node",
                None,
            ),
        ]));
        let temp = tempfile::tempdir().unwrap();
        let archive_path = temp.path().join("runner.tar.xz");
        fs::write(&archive_path, archive).unwrap();
        let destination = temp.path().join("unpacked");
        fs::create_dir(&destination).unwrap();

        extract_tar_xz(
            &archive_path,
            &destination,
            TarExtractionPolicy::flat_tool(),
        )
        .unwrap();

        assert_eq!(fs::read(destination.join("config.sh")).unwrap(), b"setup");
        assert_eq!(
            fs::read(destination.join("bin/Runner.Listener")).unwrap(),
            b"runner"
        );
        assert_eq!(
            fs::read(destination.join("externals/node20/bin/node")).unwrap(),
            b"node"
        );
    }

    #[test]
    fn unsupported_archive_entry_error_identifies_path_and_tar_type() {
        let archive = GzEncoder::new(Vec::new(), Compression::default());
        let mut builder = Builder::new(archive);
        let mut header = Header::new_gnu();
        header.set_entry_type(EntryType::Fifo);
        header.set_size(0);
        header.set_mode(0o644);
        header.set_path("tracy/special").unwrap();
        header.set_cksum();
        builder.append(&header, &b""[..]).unwrap();
        let compressed = builder.into_inner().unwrap().finish().unwrap();
        let temp = tempfile::tempdir().unwrap();
        let archive_path = temp.path().join("source.tar.gz");
        fs::write(&archive_path, compressed).unwrap();
        let destination = temp.path().join("unpacked");
        fs::create_dir(&destination).unwrap();

        let error = extract_tar_gz(
            &archive_path,
            &destination,
            TarExtractionPolicy::source_tree(),
        )
        .unwrap_err()
        .to_string();

        assert!(error.contains("tracy/special"), "{error}");
        assert!(error.contains("type 0x36"), "{error}");
    }

    #[test]
    fn source_archive_accepts_pax_global_comment_header() {
        let archive = tar_with_global_pax_header("comment", "commit abc123");
        let temp = tempfile::tempdir().unwrap();
        let archive_path = temp.path().join("source.tar.gz");
        fs::write(&archive_path, archive).unwrap();
        let destination = temp.path().join("unpacked");
        fs::create_dir(&destination).unwrap();

        extract_tar_gz(
            &archive_path,
            &destination,
            TarExtractionPolicy::source_tree(),
        )
        .unwrap();

        assert_eq!(fs::read(destination.join("tracy/source.txt")).unwrap(), b"data");
    }

    #[test]
    fn source_archive_rejects_global_pax_path_override() {
        let archive = tar_with_global_pax_header("path", "../../outside");
        let temp = tempfile::tempdir().unwrap();
        let archive_path = temp.path().join("source.tar.gz");
        fs::write(&archive_path, archive).unwrap();
        let destination = temp.path().join("unpacked");
        fs::create_dir(&destination).unwrap();

        let error = extract_tar_gz(
            &archive_path,
            &destination,
            TarExtractionPolicy::source_tree(),
        )
        .unwrap_err()
        .to_string();

        assert!(error.contains("global PAX field `path`"), "{error}");
        assert!(!temp.path().join("outside").exists());
    }

    #[test]
    fn extracts_github_runner_tar_layout_with_leading_dot_components() {
        let archive = GzEncoder::new(Vec::new(), Compression::default());
        let mut builder = Builder::new(archive);
        for (path, kind, contents) in [
            ("./", EntryType::Directory, &b""[..]),
            ("./config.sh", EntryType::Regular, &b"setup"[..]),
            ("./bin/Runner.Listener", EntryType::Regular, &b"runner"[..]),
        ] {
            let mut header = Header::new_gnu();
            header.set_entry_type(kind);
            header.set_size(contents.len() as u64);
            header.set_mode(0o755);
            header.set_path(path).unwrap();
            header.set_cksum();
            builder.append(&header, contents).unwrap();
        }
        let compressed = builder.into_inner().unwrap().finish().unwrap();
        let temp = tempfile::tempdir().unwrap();
        let archive_path = temp.path().join("runner.tar.gz");
        fs::write(&archive_path, compressed).unwrap();
        let destination = temp.path().join("unpacked");
        fs::create_dir(&destination).unwrap();

        extract_managed_tool_tar_gz(&archive_path, &destination).unwrap();

        assert_eq!(fs::read(destination.join("config.sh")).unwrap(), b"setup");
        assert_eq!(
            fs::read(destination.join("bin/Runner.Listener")).unwrap(),
            b"runner"
        );
    }

    #[test]
    fn unsafe_archive_path_error_identifies_the_rejected_entry() {
        let error = strip_archive_root(Path::new("../outside"), 0, false).unwrap_err();
        assert!(error.to_string().contains("../outside"));
    }

    #[cfg(unix)]
    #[test]
    fn permits_internal_tool_alias_symlinks_and_rejects_escape_targets() {
        let internal = xz_bytes(&tar_bytes(&[
            ("llvm-root/bin/clang", EntryType::Regular, b"compiler", None),
            (
                "llvm-root/bin/clang++",
                EntryType::Symlink,
                b"",
                Some("clang"),
            ),
        ]));
        let temp = tempfile::tempdir().unwrap();
        let archive_path = temp.path().join("tools.tar.xz");
        let destination = temp.path().join("unpacked");
        fs::write(&archive_path, internal).unwrap();
        fs::create_dir(&destination).unwrap();
        extract_tar_xz(
            &archive_path,
            &destination,
            TarExtractionPolicy::toolchain(1),
        )
        .unwrap();
        assert!(
            fs::symlink_metadata(destination.join("bin/clang++"))
                .unwrap()
                .file_type()
                .is_symlink()
        );

        let escaping = xz_bytes(&tar_bytes(&[(
            "llvm-root/bin/escape",
            EntryType::Symlink,
            b"",
            Some("../../outside"),
        )]));
        fs::write(&archive_path, escaping).unwrap();
        let destination = temp.path().join("second-unpacked");
        fs::create_dir(&destination).unwrap();
        assert!(
            extract_tar_xz(
                &archive_path,
                &destination,
                TarExtractionPolicy::toolchain(1)
            )
            .is_err()
        );
        assert!(!temp.path().join("outside").exists());
    }

    #[cfg(unix)]
    #[test]
    fn rejects_symlink_chains_that_escape_the_extraction_root() {
        let archive = xz_bytes(&tar_bytes(&[
            ("llvm-root/dir", EntryType::Directory, b"", None),
            ("llvm-root/dir/a", EntryType::Symlink, b"", Some("..")),
            (
                "llvm-root/dir/x",
                EntryType::Symlink,
                b"",
                Some("a/../../outside"),
            ),
        ]));
        let temp = tempfile::tempdir().unwrap();
        let archive_path = temp.path().join("tools.tar.xz");
        let destination = temp.path().join("unpacked");
        fs::write(&archive_path, archive).unwrap();
        fs::create_dir(&destination).unwrap();
        fs::write(temp.path().join("outside"), b"outside sentinel").unwrap();

        assert!(
            extract_tar_xz(
                &archive_path,
                &destination,
                TarExtractionPolicy::toolchain(1),
            )
            .is_err()
        );
        assert_eq!(
            fs::read(temp.path().join("outside")).unwrap(),
            b"outside sentinel"
        );
    }

    #[test]
    fn rejects_tar_paths_that_escape_and_expansion_over_limit() {
        let traversal = GzEncoder::new(Vec::new(), Compression::default());
        let mut builder = Builder::new(traversal);
        let mut header = Header::new_gnu();
        header.set_entry_type(EntryType::Regular);
        header.set_size(1);
        header.as_mut_bytes()[..100].fill(0);
        header.as_mut_bytes()[..10].copy_from_slice(b"../outside");
        header.set_cksum();
        builder.append(&header, Cursor::new(b"x")).unwrap();
        let compressed = builder.into_inner().unwrap().finish().unwrap();
        let temp = tempfile::tempdir().unwrap();
        let archive_path = temp.path().join("source.tar.gz");
        fs::write(&archive_path, compressed).unwrap();
        let destination = temp.path().join("unpacked");
        fs::create_dir(&destination).unwrap();
        assert!(
            extract_tar_gz(
                &archive_path,
                &destination,
                TarExtractionPolicy::source_tree()
            )
            .is_err()
        );
        assert!(!temp.path().join("outside").exists());

        let bounded = tar_bytes(&[("source/large", EntryType::Regular, b"1234", None)]);
        let compressed = GzEncoder::new(Vec::new(), Compression::default());
        let mut encoder = compressed;
        encoder.write_all(&bounded).unwrap();
        let compressed = encoder.finish().unwrap();
        fs::write(&archive_path, compressed).unwrap();
        let destination = temp.path().join("bounded");
        fs::create_dir(&destination).unwrap();
        let policy = TarExtractionPolicy {
            strip_components: 1,
            max_entries: 5,
            max_unpacked_bytes: 3,
            allow_internal_symlinks: false,
            require_single_root: true,
            allow_dot_prefix: false,
        };
        assert!(extract_tar_gz(&archive_path, &destination, policy).is_err());
    }
}
