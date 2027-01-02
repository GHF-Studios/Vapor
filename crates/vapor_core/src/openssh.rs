//! Signed, Vapor-managed OpenSSH client installation and invocation.
//!
//! The provider installs only `ssh`, `ssh-keygen`, and declared runtime
//! sidecars under Vapor root. It never searches the host PATH.

use crate::{
    ManagedToolActivationPolicy, ManagedToolError, ManagedToolStage, VaporInstallation,
    VaporRootLayout, release,
};
use flate2::read::GzDecoder;
use reqwest::blocking::{Client, Response};
use ring::rand::{SecureRandom, SystemRandom};
use semver::Version;
use std::{
    collections::HashSet,
    env,
    ffi::OsStr,
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    path::{Component, Path, PathBuf},
    process::{Child, Command, Output, Stdio},
    time::Duration,
};
use tar::{Archive, EntryType};

const CHANNEL: &str = "stable";
const MAX_MANIFEST_BYTES: u64 = 64 * 1024;
const MAX_SIGNATURE_BYTES: u64 = 128;
const MAX_ARCHIVE_ENTRIES: usize = 2_000;
const MAX_UNPACKED_BYTES: u64 = 512 * 1024 * 1024;
const INSTALL_PATH: &str = "openssh";

/// A verified OpenSSH provider under Vapor root.
#[derive(Debug, Clone)]
pub struct OpenSshProvider {
    vapor_root: PathBuf,
    windows: bool,
}

/// Explicit executable paths for the installed OpenSSH tools.
#[derive(Debug, Clone)]
pub struct OpenSshTools {
    root: PathBuf,
    vapor_root: PathBuf,
    ssh: PathBuf,
    ssh_keygen: PathBuf,
    windows: bool,
}

/// Result of ensuring the signed OpenSSH release is installed.
#[derive(Debug, Clone)]
pub struct OpenSshInstallReport {
    /// Exact upstream version label from the signed app manifest.
    pub version: String,
    /// Explicit paths to OpenSSH executables.
    pub tools: OpenSshTools,
    /// Whether this call installed or repaired the tool payload.
    pub changed: bool,
}

impl OpenSshProvider {
    /// Discover OpenSSH using the active Vapor installation's Vapor root.
    pub fn discover() -> Result<Self, OpenSshError> {
        let installation = VaporInstallation::discover().map_err(OpenSshError::Installation)?;
        Ok(Self::discover_for_vapor_root(&installation.vapor_root()))
    }

    /// Construct a provider for an already resolved Vapor root root.
    pub fn discover_for_vapor_root(vapor_root: &Path) -> Self {
        Self {
            vapor_root: vapor_root.to_path_buf(),
            windows: cfg!(target_os = "windows"),
        }
    }

    /// Return the signed active installation or download, verify, and stage it.
    pub fn ensure_installed(&self) -> Result<OpenSshInstallReport, OpenSshError> {
        let mut stage = ManagedToolStage::create(&self.vapor_root, "openssh")
            .map_err(OpenSshError::ManagedTool)?;
        let tools = self.tools();
        if tools.validate().is_ok() {
            return Ok(OpenSshInstallReport {
                version: tools.version()?,
                tools,
                changed: false,
            });
        }

        let client = release_client()?;
        let platform = platform_id(self.windows).ok_or(OpenSshError::UnsupportedPlatform)?;
        let manifest = fetch_manifest(&client, platform)?;
        let openssh = manifest
            .managed_openssh
            .as_ref()
            .ok_or(OpenSshError::ReleaseHasNoOpenSsh)?;
        let archive_path = stage.path().join("openssh.tar.gz");
        download_verified(&client, openssh, &archive_path)?;
        let payload = stage.payload_path();
        fs::create_dir(&payload)
            .map_err(|source| io_error("create OpenSSH staging directory", payload, source))?;
        extract_payload(&archive_path, payload)?;
        stage
            .activate_directory(
                Path::new("openssh"),
                ManagedToolActivationPolicy::ReplaceVerified,
                |root| {
                    validate_tools(root, self.windows, &self.vapor_root)
                        .map_err(|error| Box::new(error) as crate::ManagedToolValidationError)
                },
                |root| {
                    validate_tools(root, self.windows, &self.vapor_root)
                        .map_err(|error| Box::new(error) as crate::ManagedToolValidationError)
                },
            )
            .map_err(OpenSshError::ManagedTool)?;
        let tools = self.tools();
        tools.validate()?;
        Ok(OpenSshInstallReport {
            version: openssh.version.clone(),
            tools,
            changed: true,
        })
    }

    /// Resolve explicit paths without inspecting host search paths.
    pub fn tools(&self) -> OpenSshTools {
        OpenSshTools::from_root(
            VaporRootLayout::from_root(self.vapor_root.clone())
                .tools()
                .join(INSTALL_PATH),
            self.windows,
            self.vapor_root.clone(),
        )
    }
}

impl OpenSshTools {
    fn from_root(root: PathBuf, windows: bool, vapor_root: PathBuf) -> Self {
        let executable_root = root.join("bin");
        let suffix = if windows { ".exe" } else { "" };
        Self {
            root,
            vapor_root,
            ssh: executable_root.join(format!("ssh{suffix}")),
            ssh_keygen: executable_root.join(format!("ssh-keygen{suffix}")),
            windows,
        }
    }

    /// Path to the managed OpenSSH client.
    pub fn ssh(&self) -> &Path {
        &self.ssh
    }

    /// Path to the managed OpenSSH key generator.
    pub fn ssh_keygen(&self) -> &Path {
        &self.ssh_keygen
    }

    /// Validate both tools and their version-pinned runtime sidecars.
    pub fn validate(&self) -> Result<(), OpenSshError> {
        validate_tools(&self.root, self.windows, &self.vapor_root)
    }

    /// Report the exact version emitted by the managed client binary.
    pub fn version(&self) -> Result<String, OpenSshError> {
        self.validate()?;
        let mut command = self.command(&self.ssh);
        self.configure_temp_directory(&mut command)?;
        let output = command
            .arg("-V")
            .output()
            .map_err(|source| io_error("run managed ssh version check", &self.ssh, source))?;
        let text = String::from_utf8_lossy(&output.stderr).to_string()
            + &String::from_utf8_lossy(&output.stdout);
        text.split_whitespace()
            .find_map(|part| part.strip_prefix("OpenSSH_"))
            .map(str::to_owned)
            .ok_or(OpenSshError::InvalidPayload(
                "ssh did not report an OpenSSH version",
            ))
    }

    /// Run `ssh-keygen` with provider-owned runtime paths.
    pub fn keygen<I, S>(&self, arguments: I) -> Result<Output, OpenSshError>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        let mut command = self.command(&self.ssh_keygen);
        self.configure_temp_directory(&mut command)?;
        command
            .args(arguments)
            .output()
            .map_err(|source| io_error("run managed ssh-keygen", &self.ssh_keygen, source))
    }

    /// Start an SSH process with provider-owned runtime paths.
    pub fn ssh_command<I, S>(&self, arguments: I) -> Result<Command, OpenSshError>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        let mut command = self.command(&self.ssh);
        self.configure_temp_directory(&mut command)?;
        command.args(arguments);
        Ok(command)
    }

    /// Start a managed SSH process with explicit arguments and terminal streams.
    pub fn spawn_interactive<I, S>(&self, arguments: I) -> Result<Child, OpenSshError>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        let mut command = self.ssh_command(arguments)?;
        command
            .stdin(Stdio::inherit())
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit())
            .spawn()
            .map_err(|source| io_error("start managed ssh", &self.ssh, source))
    }

    fn command(&self, executable: &Path) -> Command {
        let mut command = Command::new(executable);
        if self.windows {
            let mut paths = vec![self.root.join("bin")];
            if let Some(existing) = env::var_os("PATH") {
                paths.extend(env::split_paths(&existing));
            }
            if let Ok(path) = env::join_paths(paths) {
                command.env("PATH", path);
            }
        } else {
            command.env("LD_LIBRARY_PATH", self.root.join("lib"));
        }
        command
    }

    fn configure_temp_directory(&self, command: &mut Command) -> Result<(), OpenSshError> {
        crate::managed_process::configure_vapor_temp_directory(command, &self.vapor_root)
            .map(|_| ())
            .map_err(|source| {
                io_error(
                    "prepare managed OpenSSH temp directory",
                    &VaporRootLayout::from_root(self.vapor_root.clone()).temporary(),
                    source,
                )
            })
    }
}

fn validate_tools(root: &Path, windows: bool, vapor_root: &Path) -> Result<(), OpenSshError> {
    let tools = OpenSshTools::from_root(root.to_path_buf(), windows, vapor_root.to_path_buf());
    for path in [&tools.ssh, &tools.ssh_keygen] {
        let metadata = fs::symlink_metadata(path)
            .map_err(|source| io_error("inspect managed OpenSSH executable", path, source))?;
        if !metadata.file_type().is_file() || (!windows && !is_executable(path)) {
            return Err(OpenSshError::InvalidPayload(
                "OpenSSH executable is absent or not executable",
            ));
        }
    }
    if windows && !root.join("bin/libcrypto.dll").is_file() {
        return Err(OpenSshError::InvalidPayload(
            "OpenSSH libcrypto.dll sidecar is missing",
        ));
    }
    let mut version_command = tools.command(&tools.ssh);
    tools.configure_temp_directory(&mut version_command)?;
    let version = version_command
        .arg("-V")
        .output()
        .map_err(|source| io_error("run managed ssh version check", &tools.ssh, source))?;
    if !version.status.success() {
        return Err(OpenSshError::InvalidPayload(
            "managed ssh could not load its runtime dependencies",
        ));
    }
    let temporary = VaporRootLayout::from_root(vapor_root.to_path_buf()).temporary();
    let check_dir = private_temp_dir(&temporary, "vapor-openssh-health")?;
    let key_path = check_dir.join("health-check-key");
    let mut keygen_command = tools.command(&tools.ssh_keygen);
    tools.configure_temp_directory(&mut keygen_command)?;
    let generated = keygen_command
        .args([
            OsStr::new("-q"),
            OsStr::new("-t"),
            OsStr::new("ed25519"),
            OsStr::new("-N"),
            OsStr::new(""),
            OsStr::new("-f"),
            key_path.as_os_str(),
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map_err(|source| {
            io_error(
                "run managed ssh-keygen health check",
                &tools.ssh_keygen,
                source,
            )
        });
    let _ = fs::remove_dir_all(&check_dir);
    let generated = generated?;
    if !generated.success() {
        return Err(OpenSshError::InvalidPayload(
            "managed ssh-keygen could not create an Ed25519 key",
        ));
    }
    Ok(())
}

fn private_temp_dir(base: &Path, prefix: &str) -> Result<PathBuf, OpenSshError> {
    match fs::symlink_metadata(base) {
        Ok(metadata) if metadata.file_type().is_dir() => {}
        Ok(_) => {
            return Err(OpenSshError::InvalidPayload(
                "Vapor temporary path is not a real directory",
            ));
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            fs::create_dir(base)
                .map_err(|source| io_error("create Vapor temporary directory", base, source))?;
            let metadata = fs::symlink_metadata(base)
                .map_err(|source| io_error("inspect Vapor temporary directory", base, source))?;
            if !metadata.file_type().is_dir() {
                return Err(OpenSshError::InvalidPayload(
                    "Vapor temporary path is not a real directory",
                ));
            }
        }
        Err(source) => {
            return Err(io_error("inspect Vapor temporary directory", base, source));
        }
    }
    for _ in 0..8 {
        let mut random = [0u8; 16];
        SystemRandom::new().fill(&mut random).map_err(|_| {
            OpenSshError::InvalidPayload("operating system randomness is unavailable")
        })?;
        let suffix = random
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>();
        let directory = base.join(format!("{prefix}-{}-{suffix}", std::process::id()));
        let mut builder = fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        match builder.create(&directory) {
            Ok(()) => return Ok(directory),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(source) => {
                return Err(io_error(
                    "create private OpenSSH health directory",
                    &directory,
                    source,
                ));
            }
        }
    }
    Err(OpenSshError::InvalidPayload(
        "could not allocate a unique OpenSSH health directory",
    ))
}

fn fetch_manifest(
    client: &Client,
    platform: &str,
) -> Result<release::VerifiedReleaseManifest, OpenSshError> {
    let feed = format!(
        "{}/api/updates/v1/vapor/{CHANNEL}/{platform}/latest.json",
        release::RELEASE_ORIGIN
    );
    let manifest = read_bounded(client, &feed, MAX_MANIFEST_BYTES)?;
    let signature = read_bounded(client, &format!("{feed}.sig"), MAX_SIGNATURE_BYTES)?;
    let signature =
        std::str::from_utf8(&signature).map_err(|_| OpenSshError::InvalidSignatureEncoding)?;
    release::verify_manifest(
        &manifest,
        signature,
        CHANNEL,
        platform,
        &Version::parse(env!("CARGO_PKG_VERSION")).expect("Vapor version is valid SemVer"),
    )
    .map_err(OpenSshError::ReleaseVerification)
}

fn release_client() -> Result<Client, OpenSshError> {
    Client::builder()
        .connect_timeout(Duration::from_secs(15))
        .timeout(Duration::from_secs(30 * 60))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(OpenSshError::Network)
}

fn successful_response(
    result: Result<Response, reqwest::Error>,
    url: &str,
) -> Result<Response, OpenSshError> {
    let response = result.map_err(OpenSshError::Network)?;
    if response.url().scheme() != "https"
        || response.url().host_str() != Some("vapor.ghf-studios.site")
    {
        return Err(OpenSshError::UntrustedOrigin);
    }
    if !response.status().is_success() {
        return Err(OpenSshError::HttpStatus {
            url: url.to_owned(),
            status: response.status().as_u16(),
        });
    }
    Ok(response)
}

fn read_bounded(client: &Client, url: &str, limit: u64) -> Result<Vec<u8>, OpenSshError> {
    let mut response = successful_response(client.get(url).send(), url)?;
    if response
        .content_length()
        .is_some_and(|length| length > limit)
    {
        return Err(OpenSshError::MetadataTooLarge);
    }
    let mut bytes = Vec::new();
    response
        .by_ref()
        .take(limit + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| {
            io_error(
                "read signed OpenSSH release metadata",
                Path::new(url),
                error,
            )
        })?;
    if bytes.len() as u64 > limit {
        return Err(OpenSshError::MetadataTooLarge);
    }
    Ok(bytes)
}

fn download_verified(
    client: &Client,
    openssh: &release::VerifiedManagedOpenSshRelease,
    destination: &Path,
) -> Result<(), OpenSshError> {
    let response = successful_response(
        client.get(&openssh.artifact.url).send(),
        &openssh.artifact.url,
    )?;
    if response
        .content_length()
        .is_some_and(|length| length != openssh.artifact.size)
    {
        return Err(OpenSshError::InvalidPayload(
            "Content-Length differs from signed size",
        ));
    }
    let mut output = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(destination)
        .map_err(|source| io_error("create staged OpenSSH archive", destination, source))?;
    let copied = io::copy(
        &mut response.take(openssh.artifact.size.saturating_add(1)),
        &mut output,
    )
    .map_err(|source| io_error("download signed OpenSSH archive", destination, source))?;
    output
        .flush()
        .and_then(|_| output.sync_all())
        .map_err(|source| io_error("flush OpenSSH archive", destination, source))?;
    if copied != openssh.artifact.size {
        return Err(OpenSshError::InvalidPayload(
            "downloaded size differs from signed size",
        ));
    }
    release::verify_artifact(
        File::open(destination)
            .map_err(|source| io_error("reopen OpenSSH archive", destination, source))?,
        &openssh.artifact,
    )
    .map_err(OpenSshError::ReleaseVerification)
}

fn extract_payload(archive_path: &Path, destination: &Path) -> Result<(), OpenSshError> {
    let file = File::open(archive_path)
        .map_err(|source| io_error("open verified OpenSSH archive", archive_path, source))?;
    let mut archive = Archive::new(GzDecoder::new(file));
    let entries = archive.entries().map_err(OpenSshError::Archive)?;
    let mut seen = HashSet::new();
    let mut total = 0u64;
    for entry in entries {
        let mut entry = entry.map_err(OpenSshError::Archive)?;
        if seen.len() >= MAX_ARCHIVE_ENTRIES {
            return Err(OpenSshError::ArchiveLimit);
        }
        let kind = entry.header().entry_type();
        if kind != EntryType::Regular && kind != EntryType::Directory {
            return Err(OpenSshError::UnsupportedArchiveEntry);
        }
        let relative = safe_archive_path(&entry.path().map_err(OpenSshError::Archive)?)?;
        let key = relative.to_string_lossy().to_lowercase();
        if !seen.insert(key) {
            return Err(OpenSshError::DuplicateArchivePath);
        }
        if kind == EntryType::Regular {
            total = total
                .checked_add(entry.header().size().map_err(OpenSshError::Archive)?)
                .filter(|size| *size <= MAX_UNPACKED_BYTES)
                .ok_or(OpenSshError::ArchiveLimit)?;
        }
        if !entry
            .unpack_in(destination)
            .map_err(OpenSshError::Archive)?
        {
            return Err(OpenSshError::UnsafeArchivePath);
        }
    }
    if seen.is_empty() {
        return Err(OpenSshError::EmptyArchive);
    }
    Ok(())
}

fn safe_archive_path(path: &Path) -> Result<PathBuf, OpenSshError> {
    if path.is_absolute() {
        return Err(OpenSshError::UnsafeArchivePath);
    }
    let mut safe = PathBuf::new();
    for component in path.components() {
        let Component::Normal(part) = component else {
            if matches!(component, Component::CurDir) {
                continue;
            }
            return Err(OpenSshError::UnsafeArchivePath);
        };
        let value = part.to_str().ok_or(OpenSshError::UnsafeArchivePath)?;
        if value.is_empty()
            || value.chars().any(|character| {
                character.is_control()
                    || matches!(character, '\\' | ':' | '<' | '>' | '"' | '|' | '?' | '*')
            })
            || matches!(value.chars().last(), Some('.' | ' '))
        {
            return Err(OpenSshError::UnsafeArchivePath);
        }
        safe.push(part);
    }
    Ok(safe)
}

fn platform_id(windows: bool) -> Option<&'static str> {
    match (windows, env::consts::ARCH) {
        (true, "x86_64") => Some("windows-x86_64"),
        (false, "x86_64") => Some("linux-x86_64"),
        _ => None,
    }
}

fn is_executable(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::metadata(path).is_ok_and(|metadata| metadata.permissions().mode() & 0o111 != 0)
    }
    #[cfg(not(unix))]
    {
        path.is_file()
    }
}

fn io_error(action: &'static str, path: &Path, source: io::Error) -> OpenSshError {
    OpenSshError::Io {
        action,
        path: path.to_path_buf(),
        source,
    }
}

/// OpenSSH provider failure.
#[derive(Debug)]
pub enum OpenSshError {
    /// Active Vapor installation could not be discovered.
    Installation(crate::InstallationError),
    /// Managed tool staging or activation failed.
    ManagedTool(ManagedToolError),
    /// Signed release manifest validation failed.
    ReleaseVerification(release::ReleaseVerificationError),
    /// HTTP client failed.
    Network(reqwest::Error),
    /// HTTP response was not successful.
    HttpStatus { url: String, status: u16 },
    /// Response came from an untrusted origin.
    UntrustedOrigin,
    /// Signed metadata exceeded the allowed size.
    MetadataTooLarge,
    /// Signature bytes were not UTF-8.
    InvalidSignatureEncoding,
    /// Stable release does not yet include OpenSSH.
    ReleaseHasNoOpenSsh,
    /// Current host architecture has no published provider payload.
    UnsupportedPlatform,
    /// Tar archive failed to parse.
    Archive(io::Error),
    /// Tar payload exceeds safety bounds.
    ArchiveLimit,
    /// Tar archive contains unsupported filesystem entries.
    UnsupportedArchiveEntry,
    /// Tar archive repeats a path.
    DuplicateArchivePath,
    /// Tar archive path is unsafe.
    UnsafeArchivePath,
    /// Tar archive is empty.
    EmptyArchive,
    /// Installed tools or runtime sidecars failed validation.
    InvalidPayload(&'static str),
    /// Local filesystem operation failed.
    Io {
        action: &'static str,
        path: PathBuf,
        source: io::Error,
    },
}

impl std::fmt::Display for OpenSshError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "OpenSSH provider error: {self:?}")
    }
}
impl std::error::Error for OpenSshError {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tools_use_explicit_managed_paths_and_platform_suffixes() {
        let linux = OpenSshTools::from_root(
            PathBuf::from("/vapor/tools/openssh"),
            false,
            PathBuf::from("/vapor"),
        );
        assert_eq!(linux.ssh(), Path::new("/vapor/tools/openssh/bin/ssh"));
        assert_eq!(
            linux.ssh_keygen(),
            Path::new("/vapor/tools/openssh/bin/ssh-keygen")
        );
        let windows = OpenSshTools::from_root(
            PathBuf::from("C:/Vapor/tools/openssh"),
            true,
            PathBuf::from("C:/Vapor"),
        );
        assert_eq!(
            windows.ssh(),
            Path::new("C:/Vapor/tools/openssh/bin/ssh.exe")
        );
        assert_eq!(
            windows.ssh_keygen(),
            Path::new("C:/Vapor/tools/openssh/bin/ssh-keygen.exe")
        );
    }

    #[test]
    fn archive_paths_reject_escape_and_windows_aliases() {
        assert!(safe_archive_path(Path::new("../../outside")).is_err());
        assert!(safe_archive_path(Path::new("bin\\ssh.exe")).is_err());
        assert_eq!(
            safe_archive_path(Path::new("bin/ssh")).unwrap(),
            PathBuf::from("bin/ssh")
        );
    }

    #[test]
    fn health_check_directories_are_unique_and_private() {
        let base =
            std::env::temp_dir().join(format!("vapor-openssh-temp-test-{}", std::process::id()));
        let first = private_temp_dir(&base, "vapor-openssh-test").unwrap();
        let second = private_temp_dir(&base, "vapor-openssh-test").unwrap();
        assert_ne!(first, second);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(&first).unwrap().permissions().mode() & 0o777,
                0o700
            );
        }
        fs::remove_dir_all(first).unwrap();
        fs::remove_dir_all(second).unwrap();
        fs::remove_dir_all(base).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn health_check_temp_base_rejects_symlinks() {
        use std::os::unix::fs::symlink;

        let parent =
            std::env::temp_dir().join(format!("vapor-openssh-symlink-test-{}", std::process::id()));
        let outside = parent.join("outside");
        let linked = parent.join("linked");
        fs::create_dir_all(&outside).unwrap();
        symlink(&outside, &linked).unwrap();

        assert!(private_temp_dir(&linked, "vapor-openssh-test").is_err());
        assert!(fs::read_dir(&outside).unwrap().next().is_none());

        fs::remove_file(linked).unwrap();
        fs::remove_dir_all(parent).unwrap();
    }
}
