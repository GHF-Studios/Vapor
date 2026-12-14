//! Vapor-managed SteamCMD distribution provider.
//!
//! Valve publishes mutable platform archives without a signed manifest,
//! version identifier, or digest. This provider verifies HTTPS transport,
//! bounded archive size, and safe archive structure only. It does not claim
//! immutable or cryptographically authenticated provenance.

use crate::{ManagedToolActivationPolicy, ManagedToolError, ManagedToolStage, VaporInstallation};
use flate2::read::GzDecoder;
use reqwest::blocking::{Client, Response};
use std::collections::HashSet;
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::time::Duration;
use tar::{Archive, EntryType};
use zip::ZipArchive;

const WINDOWS_ARCHIVE: &str = "https://steamcdn-a.akamaihd.net/client/installer/steamcmd.zip";
const LINUX_ARCHIVE: &str =
    "https://steamcdn-a.akamaihd.net/client/installer/steamcmd_linux.tar.gz";
const INSTALL_RELATIVE: &str = "steamcmd";
const MAX_ARCHIVE_BYTES: u64 = 1024 * 1024 * 1024;
const MAX_UNPACKED_BYTES: u64 = 2 * 1024 * 1024 * 1024;
const MAX_ARCHIVE_ENTRIES: usize = 20_000;

#[derive(Debug, Clone)]
pub struct ManagedSteamCmd {
    vapor_root: PathBuf,
    install_root: PathBuf,
    executable: PathBuf,
    windows: bool,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct ManagedSteamCmdRepair {
    pub installed: bool,
}

impl ManagedSteamCmd {
    pub fn discover(installation: &VaporInstallation) -> Self {
        Self::discover_for_vapor_root(&installation.vapor_root())
    }

    pub fn discover_for_vapor_root(vapor_root: &Path) -> Self {
        let windows = cfg!(target_os = "windows");
        let install_root = crate::VaporRootLayout::from_root(vapor_root.to_path_buf())
            .tools()
            .join(INSTALL_RELATIVE);
        let executable = if windows {
            install_root.join("steamcmd.exe")
        } else {
            ["steamcmd", "steamcmd.sh"]
                .into_iter()
                .map(|name| install_root.join(name))
                .find(|path| is_executable(path))
                .unwrap_or_else(|| install_root.join("steamcmd"))
        };
        Self {
            vapor_root: vapor_root.to_path_buf(),
            install_root,
            executable,
            windows,
        }
    }

    pub fn install_root(&self) -> &Path {
        &self.install_root
    }

    pub fn executable(&self) -> &Path {
        &self.executable
    }

    /// Presence of the platform entry point is the available local readiness
    /// evidence. SteamCMD's mutable payload exposes no pinned version receipt.
    pub fn is_installed(&self) -> bool {
        if self.windows {
            self.install_root.join("steamcmd.exe").is_file()
        } else {
            is_executable(&self.install_root.join("steamcmd"))
                || is_executable(&self.install_root.join("steamcmd.sh"))
        }
    }

    /// Install SteamCMD only when its managed destination is absent. Existing
    /// data is never removed or replaced; an incomplete existing destination
    /// requires an explicit future repair policy.
    pub fn install_missing(&mut self) -> Result<ManagedSteamCmdRepair, SteamCmdError> {
        // Serialize readiness inspection with acquisition/promotion. A second
        // setup waits for the first, then sees the completed managed install.
        let mut stage = ManagedToolStage::create(&self.vapor_root, "steamcmd")
            .map_err(SteamCmdError::ManagedTool)?;
        if self.is_installed() {
            return Ok(ManagedSteamCmdRepair::default());
        }
        ensure_directory(&self.vapor_root, &self.vapor_root)?;
        let tools_root = crate::VaporRootLayout::from_root(self.vapor_root.clone()).tools();
        ensure_directory(&self.vapor_root, &tools_root)?;
        match fs::symlink_metadata(&self.install_root) {
            Ok(_) => return Err(SteamCmdError::IncompleteExisting(self.install_root.clone())),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(source) => {
                return Err(io_error(
                    "inspect SteamCMD destination",
                    &self.install_root,
                    source,
                ));
            }
        }

        let archive_path = stage.path().join(if self.windows {
            "steamcmd.zip"
        } else {
            "steamcmd.tar.gz"
        });
        let client = release_client()?;
        let url = if self.windows {
            WINDOWS_ARCHIVE
        } else {
            LINUX_ARCHIVE
        };
        download_archive(&client, url, &archive_path)?;
        let payload = stage.payload_path();
        fs::create_dir(&payload)
            .map_err(|source| io_error("create SteamCMD staging directory", &payload, source))?;
        if self.windows {
            extract_zip(&archive_path, payload)?;
        } else {
            extract_tar_gz(&archive_path, payload)?;
        }
        stage
            .activate_directory(
                Path::new("steamcmd"),
                ManagedToolActivationPolicy::PreserveExisting,
                |staged| {
                    validate_payload(staged, self.windows)
                        .map_err(|error| Box::new(error) as crate::ManagedToolValidationError)
                },
                |active| {
                    validate_payload(active, self.windows)
                        .map_err(|error| Box::new(error) as crate::ManagedToolValidationError)
                },
            )
            .map_err(|error| match error {
                ManagedToolError::DestinationExists(path) => {
                    SteamCmdError::IncompleteExisting(path)
                }
                other => SteamCmdError::ManagedTool(other),
            })?;
        Ok(ManagedSteamCmdRepair { installed: true })
    }
}

fn release_client() -> Result<Client, SteamCmdError> {
    Client::builder()
        .connect_timeout(Duration::from_secs(15))
        .timeout(Duration::from_secs(10 * 60))
        .build()
        .map_err(SteamCmdError::Network)
}

fn download_archive(client: &Client, url: &str, destination: &Path) -> Result<(), SteamCmdError> {
    let response = client.get(url).send().map_err(SteamCmdError::Network)?;
    let response = successful_https_response(response, url)?;
    if response
        .content_length()
        .is_some_and(|length| length > MAX_ARCHIVE_BYTES)
    {
        return Err(SteamCmdError::ArchiveLimit);
    }
    let mut output = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(destination)
        .map_err(|source| io_error("create staged SteamCMD archive", destination, source))?;
    let copied = io::copy(&mut response.take(MAX_ARCHIVE_BYTES + 1), &mut output)
        .map_err(|source| io_error("download SteamCMD archive", destination, source))?;
    output
        .flush()
        .and_then(|_| output.sync_all())
        .map_err(|source| io_error("flush SteamCMD archive", destination, source))?;
    if copied > MAX_ARCHIVE_BYTES {
        return Err(SteamCmdError::ArchiveLimit);
    }
    if copied == 0 {
        return Err(SteamCmdError::InvalidPayload("downloaded archive is empty"));
    }
    Ok(())
}

fn successful_https_response(
    response: Response,
    requested_url: &str,
) -> Result<Response, SteamCmdError> {
    let response = response
        .error_for_status()
        .map_err(SteamCmdError::Network)?;
    if !is_trusted_steam_url(response.url())
        || (requested_url != WINDOWS_ARCHIVE && requested_url != LINUX_ARCHIVE)
    {
        return Err(SteamCmdError::UntrustedOrigin);
    }
    Ok(response)
}

fn is_trusted_steam_url(url: &reqwest::Url) -> bool {
    url.scheme() == "https" && url.host_str() == Some("steamcdn-a.akamaihd.net")
}

fn extract_zip(archive_path: &Path, destination: &Path) -> Result<(), SteamCmdError> {
    let file = File::open(archive_path)
        .map_err(|source| io_error("open SteamCMD ZIP", archive_path, source))?;
    let mut archive = ZipArchive::new(file).map_err(SteamCmdError::Zip)?;
    if archive.len() > MAX_ARCHIVE_ENTRIES {
        return Err(SteamCmdError::ArchiveLimit);
    }
    let mut seen = HashSet::new();
    let mut total = 0_u64;
    for index in 0..archive.len() {
        let mut entry = archive.by_index(index).map_err(SteamCmdError::Zip)?;
        let relative = safe_relative_path(Path::new(entry.name()))?;
        let key = relative.to_string_lossy().to_lowercase();
        if !seen.insert(key) {
            return Err(SteamCmdError::DuplicateArchivePath);
        }
        let mode = entry.unix_mode().unwrap_or(0);
        let file_type = mode & 0o170000;
        let is_dir = entry.is_dir();
        if file_type != 0 && file_type != 0o100000 && file_type != 0o040000 {
            return Err(SteamCmdError::UnsupportedArchiveEntry);
        }
        let target = destination.join(relative);
        if is_dir {
            fs::create_dir_all(&target)
                .map_err(|source| io_error("create SteamCMD directory", &target, source))?;
            continue;
        }
        total = total
            .checked_add(entry.size())
            .filter(|size| *size <= MAX_UNPACKED_BYTES)
            .ok_or(SteamCmdError::ArchiveLimit)?;
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent)
                .map_err(|source| io_error("create SteamCMD directory", parent, source))?;
        }
        let mut output = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&target)
            .map_err(|source| io_error("create SteamCMD file", &target, source))?;
        let declared_size = entry.size();
        copy_exact_bounded(&mut entry, &mut output, declared_size, &target)?;
        #[cfg(unix)]
        if mode & 0o111 != 0 {
            use std::os::unix::fs::PermissionsExt;
            let mut permissions = output
                .metadata()
                .map_err(|source| io_error("inspect SteamCMD file", &target, source))?
                .permissions();
            permissions.set_mode(0o755);
            fs::set_permissions(&target, permissions)
                .map_err(|source| io_error("set SteamCMD executable mode", &target, source))?;
        }
    }
    Ok(())
}

fn extract_tar_gz(archive_path: &Path, destination: &Path) -> Result<(), SteamCmdError> {
    let file = File::open(archive_path)
        .map_err(|source| io_error("open SteamCMD tar archive", archive_path, source))?;
    let mut archive = Archive::new(GzDecoder::new(file));
    let entries = archive.entries().map_err(SteamCmdError::Tar)?;
    let mut seen = HashSet::new();
    let mut total = 0_u64;
    let mut count = 0_usize;
    for entry in entries {
        let mut entry = entry.map_err(SteamCmdError::Tar)?;
        count += 1;
        if count > MAX_ARCHIVE_ENTRIES {
            return Err(SteamCmdError::ArchiveLimit);
        }
        let kind = entry.header().entry_type();
        if kind != EntryType::Regular && kind != EntryType::Directory {
            return Err(SteamCmdError::UnsupportedArchiveEntry);
        }
        let path = entry.path().map_err(SteamCmdError::Tar)?;
        let relative = safe_relative_path(&path)?;
        let key = relative.to_string_lossy().to_lowercase();
        if !seen.insert(key) {
            return Err(SteamCmdError::DuplicateArchivePath);
        }
        let target = destination.join(relative);
        if kind == EntryType::Directory {
            fs::create_dir_all(&target)
                .map_err(|source| io_error("create SteamCMD directory", &target, source))?;
            continue;
        }
        let declared_size = entry.header().size().map_err(SteamCmdError::Tar)?;
        total = total
            .checked_add(declared_size)
            .filter(|size| *size <= MAX_UNPACKED_BYTES)
            .ok_or(SteamCmdError::ArchiveLimit)?;
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent)
                .map_err(|source| io_error("create SteamCMD directory", parent, source))?;
        }
        let mut output = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&target)
            .map_err(|source| io_error("create SteamCMD file", &target, source))?;
        copy_exact_bounded(&mut entry, &mut output, declared_size, &target)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = entry.header().mode().map_err(SteamCmdError::Tar)?;
            let mut permissions = output
                .metadata()
                .map_err(|source| io_error("inspect SteamCMD file", &target, source))?
                .permissions();
            permissions.set_mode(if mode & 0o111 != 0 { 0o755 } else { 0o644 });
            fs::set_permissions(&target, permissions)
                .map_err(|source| io_error("set SteamCMD file mode", &target, source))?;
        }
    }
    Ok(())
}

fn safe_relative_path(path: &Path) -> Result<PathBuf, SteamCmdError> {
    if path.as_os_str().is_empty() {
        return Err(SteamCmdError::UnsafeArchivePath);
    }
    let mut result = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Normal(part) => result.push(part),
            _ => return Err(SteamCmdError::UnsafeArchivePath),
        }
    }
    Ok(result)
}

fn copy_exact_bounded(
    input: &mut impl Read,
    output: &mut impl Write,
    expected_size: u64,
    path: &Path,
) -> Result<(), SteamCmdError> {
    let copied = io::copy(&mut (&mut *input).take(expected_size), output)
        .map_err(|source| io_error("extract SteamCMD file", path, source))?;
    if copied != expected_size {
        return Err(SteamCmdError::InvalidPayload(
            "archive entry size differs from its declared size",
        ));
    }
    let mut extra = [0_u8; 1];
    if input
        .read(&mut extra)
        .map_err(|source| io_error("verify SteamCMD file size", path, source))?
        != 0
    {
        return Err(SteamCmdError::InvalidPayload(
            "archive entry exceeds its declared size",
        ));
    }
    Ok(())
}

fn is_executable(path: &Path) -> bool {
    let Ok(metadata) = fs::metadata(path) else {
        return false;
    };
    if !metadata.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        metadata.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

fn validate_payload(root: &Path, windows: bool) -> Result<(), SteamCmdError> {
    let present = if windows {
        root.join("steamcmd.exe").is_file()
    } else {
        is_executable(&root.join("steamcmd")) || is_executable(&root.join("steamcmd.sh"))
    };
    if !present {
        return Err(SteamCmdError::InvalidPayload(
            "SteamCMD entry point is missing",
        ));
    }
    Ok(())
}

fn ensure_directory(root: &Path, path: &Path) -> Result<(), SteamCmdError> {
    if let Ok(metadata) = fs::symlink_metadata(path) {
        if metadata.file_type().is_symlink() || !metadata.is_dir() {
            return Err(SteamCmdError::UnsafeManagedPath(path.to_path_buf()));
        }
        let canonical_root = fs::canonicalize(root)
            .map_err(|source| io_error("resolve Vapor root", root, source))?;
        let canonical_path = fs::canonicalize(path)
            .map_err(|source| io_error("resolve SteamCMD parent", path, source))?;
        if !canonical_path.starts_with(canonical_root) {
            return Err(SteamCmdError::UnsafeManagedPath(path.to_path_buf()));
        }
        return Ok(());
    }
    fs::create_dir_all(path).map_err(|source| io_error("create SteamCMD parent", path, source))?;
    let canonical_root =
        fs::canonicalize(root).map_err(|source| io_error("resolve Vapor root", root, source))?;
    let canonical_path = fs::canonicalize(path)
        .map_err(|source| io_error("resolve SteamCMD parent", path, source))?;
    if !canonical_path.starts_with(canonical_root) {
        return Err(SteamCmdError::UnsafeManagedPath(path.to_path_buf()));
    }
    Ok(())
}

fn io_error(operation: &'static str, path: &Path, source: io::Error) -> SteamCmdError {
    SteamCmdError::Io {
        operation,
        path: path.to_path_buf(),
        source,
    }
}

#[derive(Debug)]
pub enum SteamCmdError {
    ManagedTool(ManagedToolError),
    Network(reqwest::Error),
    Tar(io::Error),
    Zip(zip::result::ZipError),
    Io {
        operation: &'static str,
        path: PathBuf,
        source: io::Error,
    },
    UntrustedOrigin,
    ArchiveLimit,
    InvalidPayload(&'static str),
    UnsupportedArchiveEntry,
    UnsafeArchivePath,
    UnsafeManagedPath(PathBuf),
    DuplicateArchivePath,
    IncompleteExisting(PathBuf),
}

impl fmt::Display for SteamCmdError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ManagedTool(error) => write!(f, "managed SteamCMD lifecycle failed: {error}"),
            Self::Network(error) => write!(f, "SteamCMD download failed: {error}"),
            Self::Tar(error) => write!(f, "SteamCMD tar archive is invalid: {error}"),
            Self::Zip(error) => write!(f, "SteamCMD ZIP archive is invalid: {error}"),
            Self::Io {
                operation,
                path,
                source,
            } => write!(f, "failed to {operation} at {}: {source}", path.display()),
            Self::UntrustedOrigin => f.write_str("SteamCMD download did not remain on HTTPS"),
            Self::ArchiveLimit => f.write_str("SteamCMD archive exceeds a configured safety limit"),
            Self::InvalidPayload(reason) => write!(f, "invalid SteamCMD payload: {reason}"),
            Self::UnsupportedArchiveEntry => {
                f.write_str("SteamCMD archive contains an unsupported entry type")
            }
            Self::UnsafeArchivePath => f.write_str("SteamCMD archive contains an unsafe path"),
            Self::UnsafeManagedPath(path) => {
                write!(f, "unsafe Vapor-managed SteamCMD path: {}", path.display())
            }
            Self::DuplicateArchivePath => f.write_str("SteamCMD archive contains duplicate paths"),
            Self::IncompleteExisting(path) => write!(
                f,
                "SteamCMD destination exists but is incomplete; preserving it at {}",
                path.display()
            ),
        }
    }
}
impl std::error::Error for SteamCmdError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::ManagedTool(error) => Some(error),
            Self::Network(error) => Some(error),
            Self::Tar(error) => Some(error),
            Self::Zip(error) => Some(error),
            Self::Io { source, .. } => Some(source),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn provider_uses_only_canonical_vapor_root_tool_path() {
        let root = Path::new("/canonical/user/data");
        let provider = ManagedSteamCmd::discover_for_vapor_root(root);
        assert_eq!(provider.install_root(), root.join("tools/steamcmd"));
        assert!(provider.executable().starts_with(root));
    }

    #[test]
    fn malformed_or_traversing_archive_paths_are_rejected() {
        assert_eq!(
            safe_relative_path(Path::new("steamcmd/steamcmd.sh")).unwrap(),
            PathBuf::from("steamcmd/steamcmd.sh")
        );
        for unsafe_path in ["../outside", "/absolute", "steamcmd/../../outside"] {
            assert!(matches!(
                safe_relative_path(Path::new(unsafe_path)),
                Err(SteamCmdError::UnsafeArchivePath)
            ));
        }
    }

    #[test]
    fn incomplete_existing_destination_is_never_replaced() {
        let temp = tempdir().unwrap();
        let vapor_root = temp.path().join("data");
        fs::create_dir_all(vapor_root.join("tools/steamcmd")).unwrap();
        let sentinel = vapor_root.join("tools/steamcmd/keep.txt");
        fs::write(&sentinel, "existing data").unwrap();
        let mut provider = ManagedSteamCmd::discover_for_vapor_root(&vapor_root);
        assert!(matches!(
            provider.install_missing(),
            Err(SteamCmdError::IncompleteExisting(_))
        ));
        assert_eq!(fs::read_to_string(sentinel).unwrap(), "existing data");
    }

    #[test]
    fn readiness_checks_expected_executable_not_host_path() {
        let temp = tempdir().unwrap();
        let vapor_root = temp.path().join("data");
        let provider = ManagedSteamCmd::discover_for_vapor_root(&vapor_root);
        assert!(!provider.is_installed());
        fs::create_dir_all(provider.install_root()).unwrap();
        fs::write(provider.executable(), b"fixture").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(provider.executable(), fs::Permissions::from_mode(0o755)).unwrap();
        }
        assert!(provider.is_installed());
    }

    #[test]
    fn steamcmd_download_redirects_must_remain_on_the_configured_cdn_origin() {
        assert!(is_trusted_steam_url(
            &reqwest::Url::parse(WINDOWS_ARCHIVE).unwrap()
        ));
        assert!(!is_trusted_steam_url(
            &reqwest::Url::parse("https://example.invalid/steamcmd.zip").unwrap()
        ));
        assert!(!is_trusted_steam_url(
            &reqwest::Url::parse("http://steamcdn-a.akamaihd.net/client/installer/steamcmd.zip")
                .unwrap()
        ));
    }

    #[test]
    fn zip_entry_copy_rejects_data_beyond_declared_size() {
        let temp = tempdir().unwrap();
        let path = temp.path().join("entry");
        let mut output = File::create(&path).unwrap();
        let result = copy_exact_bounded(&mut &b"expanded"[..], &mut output, 3, &path);
        assert!(matches!(result, Err(SteamCmdError::InvalidPayload(_))));
        assert_eq!(fs::read(path).unwrap(), b"exp");
    }
}
