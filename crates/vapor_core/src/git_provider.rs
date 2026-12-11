//! Discovery and invocation of the host-installed Git required by Developer setup.
//!
//! Git is a system prerequisite, not a Vapor-managed tool. Vapor detects it on
//! `PATH`, validates its version, and never downloads, activates, or removes it.

use semver::Version;
use std::{
    env,
    ffi::OsStr,
    fs,
    io::Read,
    path::{Path, PathBuf},
    process::{Command, ExitStatus, Stdio},
};

const MINIMUM_GIT_VERSION: &str = "2.30.0";

#[derive(Debug, Clone)]
pub struct GitProvider {
    path: PathBuf,
    version: String,
    temporary_root: Option<PathBuf>,
}

#[derive(Debug)]
pub struct BoundedGitOutput {
    pub status: ExitStatus,
    pub stdout: Vec<u8>,
    pub truncated: bool,
}

#[derive(Debug)]
struct GitVerificationFailure {
    message: String,
    outdated: bool,
}

impl GitProvider {
    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn version(&self) -> &str {
        &self.version
    }

    /// Run system Git with the host's normal environment.
    pub fn run<I, S>(&self, arguments: I) -> Result<ExitStatus, String>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<std::ffi::OsStr>,
    {
        let mut command = command_for_arguments(&self.path, arguments, cfg!(windows));
        self.configure_command(&mut command)?;
        command.status().map_err(|error| {
            format!(
                "failed to start system Git '{}': {error}",
                self.path.display()
            )
        })
    }

    /// Run Git when the caller needs to inspect its output.
    pub fn run_output<I, S>(&self, arguments: I) -> Result<std::process::Output, std::io::Error>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<std::ffi::OsStr>,
    {
        let mut command = command_for_arguments(&self.path, arguments, cfg!(windows));
        self.configure_command(&mut command)
            .map_err(|message| std::io::Error::new(std::io::ErrorKind::InvalidInput, message))?;
        command.output()
    }

    /// Run a read-only identity inspection without inherited Git variables
    /// redirecting repository discovery, the index, or object storage.
    pub fn run_output_for_identity<I, S>(
        &self,
        arguments: I,
    ) -> Result<std::process::Output, std::io::Error>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<std::ffi::OsStr>,
    {
        self.run_for_identity(arguments)
    }

    /// Run Git with inherited repository/configuration selectors removed.
    ///
    /// Callers must pass an explicit repository location (normally `-C`) and
    /// remain responsible for choosing appropriate read-only or mutating
    /// operations. This is the identity-safe provider path for both.
    pub fn run_for_identity<I, S>(
        &self,
        arguments: I,
    ) -> Result<std::process::Output, std::io::Error>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<std::ffi::OsStr>,
    {
        let mut command = command_for_arguments(&self.path, arguments, cfg!(windows));
        self.configure_command(&mut command)
            .map_err(|message| std::io::Error::new(std::io::ErrorKind::InvalidInput, message))?;

        configure_identity_environment(&mut command);
        command.output()
    }

    /// Run Git with repository identity selectors removed while retaining at
    /// most `max_bytes` of stdout. A command that exceeds the limit is stopped.
    /// Stderr is discarded because callers receive only a bounded display
    /// preview and must not expose arbitrary provider diagnostics to a UI.
    pub fn run_output_bounded_for_identity<I, S>(
        &self,
        arguments: I,
        max_bytes: usize,
    ) -> Result<BoundedGitOutput, std::io::Error>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        let mut command = command_for_arguments(&self.path, arguments, cfg!(windows));
        self.configure_command(&mut command)
            .map_err(|message| std::io::Error::new(std::io::ErrorKind::InvalidInput, message))?;
        configure_identity_environment(&mut command);
        command.stdout(Stdio::piped()).stderr(Stdio::null());

        let mut child = command.spawn()?;
        let stdout = child.stdout.take().ok_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::Other, "Git stdout pipe was not created")
        })?;
        let read_limit = max_bytes.saturating_add(1).min(u64::MAX as usize) as u64;
        let mut bytes = Vec::with_capacity(max_bytes.min(64 * 1024));
        stdout.take(read_limit).read_to_end(&mut bytes)?;
        let truncated = bytes.len() > max_bytes;
        if truncated {
            let _ = child.kill();
        }
        let status = child.wait()?;
        bytes.truncate(max_bytes);
        Ok(BoundedGitOutput {
            status,
            stdout: bytes,
            truncated,
        })
    }

    fn configure_command(&self, command: &mut Command) -> Result<(), String> {
        if let Some(root) = &self.temporary_root {
            crate::managed_process::configure_vapor_temp_directory(command, root).map_err(
                |error| format!("could not use Vapor's managed temp directory: {error}"),
            )?;
        }
        #[cfg(windows)]
        {
            // Git for Windows' cmd/git.exe expects its sibling runtime folders
            // to be discoverable even when Vapor was launched outside Git Bash.
            let Some(cmd_directory) = self.path.parent() else {
                return Ok(());
            };
            let Some(root) = cmd_directory.parent() else {
                return Ok(());
            };
            let mut paths = vec![
                cmd_directory.to_path_buf(),
                root.join("usr/bin"),
                root.join("ucrt64/bin"),
                root.join("mingw64/bin"),
            ];
            paths.extend(env::split_paths(&env::var_os("PATH").unwrap_or_default()));
            let joined = env::join_paths(paths)
                .map_err(|error| format!("could not prepare system Git environment: {error}"))?;
            command.env("PATH", joined);
        }
        #[cfg(not(windows))]
        let _ = command;
        Ok(())
    }
}

fn configure_identity_environment(command: &mut Command) {
    for name in [
        "GIT_DIR",
        "GIT_COMMON_DIR",
        "GIT_WORK_TREE",
        "GIT_INDEX_FILE",
        "GIT_OBJECT_DIRECTORY",
        "GIT_ALTERNATE_OBJECT_DIRECTORIES",
        "GIT_CEILING_DIRECTORIES",
        "GIT_DISCOVERY_ACROSS_FILESYSTEM",
        "GIT_PREFIX",
        "GIT_CONFIG",
        "GIT_CONFIG_COUNT",
        "GIT_CONFIG_PARAMETERS",
    ] {
        command.env_remove(name);
    }
    for (name, _) in env::vars_os() {
        let normalized_name = name.to_string_lossy().to_ascii_uppercase();
        if normalized_name.starts_with("GIT_CONFIG_KEY_")
            || normalized_name.starts_with("GIT_CONFIG_VALUE_")
        {
            command.env_remove(name);
        }
    }
    command.env("GIT_OPTIONAL_LOCKS", "0");
}

fn command_for_arguments<I, S>(path: &Path, arguments: I, enable_long_paths: bool) -> Command
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    let mut command = Command::new(path);
    if enable_long_paths {
        command.args(["-c", "core.longpaths=true"]);
    }
    command.args(arguments);
    command
}

/// Resolve the first compatible system Git found on the current process PATH.
pub fn resolve() -> Result<GitProvider, String> {
    let vapor_root = vapor_product_layout::vapor_root().ok_or_else(|| {
        "Vapor's selected root is unavailable; refusing to run Git with host temporary paths"
            .to_owned()
    })?;
    resolve_from_path_and_root(env::var_os("PATH").as_deref(), Some(vapor_root))
}

#[cfg(test)]
fn resolve_from_path(path: Option<&OsStr>) -> Result<GitProvider, String> {
    resolve_from_path_and_root(path, None)
}

fn resolve_from_path_and_root(
    path: Option<&OsStr>,
    temporary_root: Option<PathBuf>,
) -> Result<GitProvider, String> {
    let Some(path) = path.filter(|value| !value.is_empty()) else {
        return Err(missing_git_message());
    };

    let mut rejected = Vec::new();
    for directory in env::split_paths(path) {
        let candidate = directory.join(executable("git"));
        if !is_executable(&candidate) {
            continue;
        }
        match verify(candidate, temporary_root.as_deref()) {
            Ok(provider) => return Ok(provider),
            Err(error) => rejected.push(error),
        }
    }

    if rejected.is_empty() {
        Err(missing_git_message())
    } else {
        let guidance = if rejected.iter().any(|error| error.outdated) {
            upgrade_git_message()
        } else {
            repair_git_message()
        };
        Err(format!(
            "No compatible system Git was found on PATH. {}\n{}",
            rejected
                .iter()
                .map(|error| error.message.as_str())
                .collect::<Vec<_>>()
                .join("; "),
            guidance
        ))
    }
}

fn verify(
    path: PathBuf,
    temporary_root: Option<&Path>,
) -> Result<GitProvider, GitVerificationFailure> {
    let mut command = Command::new(&path);
    command.arg("--version");
    if let Some(root) = temporary_root {
        crate::managed_process::configure_vapor_temp_directory(&mut command, root).map_err(
            |error| GitVerificationFailure {
                message: format!("could not use Vapor's managed temp directory: {error}"),
                outdated: false,
            },
        )?;
    }
    let output = command.output().map_err(|error| GitVerificationFailure {
        message: format!("could not run Git '{}': {error}", path.display()),
        outdated: false,
    })?;
    if !output.status.success() {
        return Err(GitVerificationFailure {
            message: format!(
                "Git '{}' failed its version check with {}",
                path.display(),
                output.status
            ),
            outdated: false,
        });
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let version =
        text.trim()
            .strip_prefix("git version ")
            .ok_or_else(|| GitVerificationFailure {
                message: format!("Git '{}' returned an unrecognized version", path.display()),
                outdated: false,
            })?;
    let parsed = parse_git_version(version).ok_or_else(|| GitVerificationFailure {
        message: format!(
            "Git '{}' returned an invalid version: {version}",
            path.display()
        ),
        outdated: false,
    })?;
    let minimum = Version::parse(MINIMUM_GIT_VERSION).expect("minimum Git version is valid");
    if parsed < minimum {
        return Err(GitVerificationFailure {
            message: format!(
                "Git '{}' is {parsed}; Vapor requires Git {MINIMUM_GIT_VERSION} or newer",
                path.display()
            ),
            outdated: true,
        });
    }
    Ok(GitProvider {
        path,
        version: version.to_owned(),
        temporary_root: temporary_root.map(Path::to_path_buf),
    })
}

fn parse_git_version(value: &str) -> Option<Version> {
    if let Ok(version) = Version::parse(value) {
        return Some(version);
    }

    // Git for Windows uses a dotted vendor suffix rather than SemVer syntax,
    // for example `2.56.1.windows.1`. Treat it as build metadata for version
    // comparison while preserving the exact string in status output.
    let mut components = value.split('.');
    let major = components.next()?.parse::<u64>().ok()?;
    let minor = components.next()?.parse::<u64>().ok()?;
    let patch = components.next()?.parse::<u64>().ok()?;
    let vendor = components.collect::<Vec<_>>();
    if vendor.len() < 2
        || vendor[0] != "windows"
        || !vendor[1..].iter().all(|component| {
            !component.is_empty() && component.bytes().all(|byte| byte.is_ascii_digit())
        })
    {
        return None;
    }
    Version::parse(&format!("{major}.{minor}.{patch}+{}", vendor.join("."))).ok()
}

fn missing_git_message() -> String {
    format!(
        "Git {MINIMUM_GIT_VERSION} or newer is required for Developer setup.\n{}\nAfter installing Git system-wide, run Developer setup again. Vapor does not install or remove system packages.",
        install_git_message()
    )
}

fn install_git_message() -> String {
    if let Some(command) = system_git_install_command() {
        return format!(
            "Git is missing. Install it system-wide with `{command}`. Vapor will not install or remove system packages; run the command yourself, then retry Developer setup."
        );
    }

    #[cfg(windows)]
    {
        "Install Git for Windows system-wide (for example, with `winget install --id Git.Git --exact --scope machine`).".to_owned()
    }
    #[cfg(target_os = "linux")]
    {
        "Install Git (`git`) with your Linux distribution's package manager (for example, `sudo apt install git`, `sudo dnf install git`, or `sudo pacman -S git`).".to_owned()
    }
    #[cfg(not(any(windows, target_os = "linux")))]
    {
        "Install Git system-wide with the host operating system's package manager.".to_owned()
    }
}

fn upgrade_git_message() -> String {
    if let Some(command) = system_git_upgrade_command() {
        return format!(
            "Git is installed but older than the supported minimum. Upgrade it system-wide with `{command}` yourself, then retry Developer setup. Vapor will not install or remove system packages."
        );
    }

    "Git is installed but older than the supported minimum. Update the existing Git package using your distribution's package manager, then retry Developer setup. Vapor will not install or remove system packages.".to_owned()
}

fn repair_git_message() -> String {
    if let Some(command) = system_git_install_command() {
        return format!(
            "A Git executable was found but could not be used. Repair the existing system Git installation, or install a compatible system Git with `{command}` if the detected copy is unintended. Vapor will not install or remove system packages."
        );
    }

    "A Git executable was found but could not be used. Repair the existing system Git installation or replace it with a compatible Git version. Vapor will not install or remove system packages.".to_owned()
}

/// Return a suggested, host-owned Git installation command for the current OS.
/// Vapor may display or copy this command, but never executes it.
pub fn system_git_install_command() -> Option<String> {
    #[cfg(windows)]
    {
        return Some("winget install --id Git.Git --exact --scope machine".to_owned());
    }

    #[cfg(target_os = "linux")]
    {
        let release = fs::read_to_string("/etc/os-release").ok()?;
        let id = release
            .lines()
            .find_map(|line| line.strip_prefix("ID="))
            .map(|value| value.trim().trim_matches('"').trim_matches('\''))
            .unwrap_or_default();
        let id_like = release
            .lines()
            .find_map(|line| line.strip_prefix("ID_LIKE="))
            .map(|value| value.trim().trim_matches('"').trim_matches('\''))
            .unwrap_or_default();
        return linux_install_command_for_distribution(id, id_like).map(str::to_owned);
    }

    #[cfg(not(any(windows, target_os = "linux")))]
    {
        None
    }
}

/// Return a suggested host-owned Git upgrade command when the platform exposes
/// a stable package-manager command for upgrading an existing installation.
pub fn system_git_upgrade_command() -> Option<String> {
    #[cfg(windows)]
    {
        return Some("winget upgrade --id Git.Git --exact".to_owned());
    }

    #[cfg(not(windows))]
    {
        None
    }
}

#[cfg(any(target_os = "linux", test))]
fn linux_install_command_for_id(id: &str) -> Option<&'static str> {
    match id.to_ascii_lowercase().as_str() {
        "debian" | "ubuntu" | "linuxmint" | "pop" | "raspbian" => Some("sudo apt-get install git"),
        "fedora" | "rhel" | "centos" | "rocky" | "almalinux" => Some("sudo dnf install git"),
        "arch" | "manjaro" | "endeavouros" => Some("sudo pacman -S git"),
        "opensuse-leap" | "opensuse-tumbleweed" | "sles" => Some("sudo zypper install git"),
        "alpine" => Some("sudo apk add git"),
        _ => None,
    }
}

#[cfg(any(target_os = "linux", test))]
fn linux_install_command_for_distribution(id: &str, id_like: &str) -> Option<&'static str> {
    linux_install_command_for_id(id).or_else(|| {
        id_like
            .split_ascii_whitespace()
            .find_map(linux_install_command_for_id)
    })
}

fn executable(name: &str) -> String {
    format!("{name}{}", env::consts::EXE_SUFFIX)
}

fn is_executable(path: &Path) -> bool {
    if !path.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::metadata(path)
            .map(|metadata| metadata.permissions().mode() & 0o111 != 0)
            .unwrap_or(false)
    }
    #[cfg(not(unix))]
    {
        true
    }
}

#[cfg(test)]
mod tests {
    use super::GitProvider;
    use std::{
        ffi::OsStr,
        path::{Path, PathBuf},
    };

    #[test]
    fn windows_git_long_paths_are_scoped_before_the_requested_operation() {
        let command = super::command_for_arguments(Path::new("git"), ["clone", "repo"], true);
        let arguments = command
            .get_args()
            .map(|argument| argument.to_string_lossy().into_owned())
            .collect::<Vec<_>>();
        assert_eq!(arguments, ["-c", "core.longpaths=true", "clone", "repo"]);

        let linux_command =
            super::command_for_arguments(Path::new("git"), ["clone", "repo"], false);
        let linux_arguments = linux_command
            .get_args()
            .map(|argument| argument.to_string_lossy().into_owned())
            .collect::<Vec<_>>();
        assert_eq!(linux_arguments, ["clone", "repo"]);
    }

    #[cfg(unix)]
    use std::{
        fs,
        sync::atomic::{AtomicU64, Ordering},
    };

    #[cfg(unix)]
    static NEXT_FIXTURE: AtomicU64 = AtomicU64::new(0);

    #[cfg(unix)]
    fn fixture_path() -> std::path::PathBuf {
        std::env::temp_dir().join(format!(
            "vapor-system-git-{}-{}",
            std::process::id(),
            NEXT_FIXTURE.fetch_add(1, Ordering::Relaxed)
        ))
    }

    #[cfg(unix)]
    fn write_fake_git(path: &std::path::Path, version: &str) {
        use std::os::unix::fs::PermissionsExt;

        fs::create_dir_all(path.parent().expect("fake Git has a parent"))
            .expect("create fake Git directory");
        fs::write(path, format!("#!/bin/sh\necho 'git version {version}'\n"))
            .expect("write fake Git executable");
        fs::set_permissions(path, fs::Permissions::from_mode(0o755))
            .expect("mark fake Git executable");
    }

    #[cfg(unix)]
    #[test]
    fn discovers_compatible_system_git_from_path() {
        let root = fixture_path();
        let system_git = root.join("bin/git");
        write_fake_git(&system_git, "2.56.1");

        let search_path = root.join("bin");
        let selected = super::resolve_from_path(Some(OsStr::new(
            search_path.to_str().expect("fixture path is UTF-8"),
        )))
        .expect("resolve system Git");
        assert_eq!(selected.path(), system_git);
        assert_eq!(selected.version(), "2.56.1");

        fs::remove_dir_all(root).expect("remove Git fixture");
    }

    #[cfg(unix)]
    #[test]
    fn accepts_git_for_windows_dotted_vendor_version() {
        let root = fixture_path();
        let system_git = root.join("bin/git");
        write_fake_git(&system_git, "2.56.1.windows.1");

        let selected = super::resolve_from_path(Some(OsStr::new(
            root.join("bin").to_str().expect("fixture path is UTF-8"),
        )))
        .expect("resolve Git for Windows");
        assert_eq!(selected.path(), system_git);
        assert_eq!(selected.version(), "2.56.1.windows.1");

        fs::remove_dir_all(root).expect("remove Git fixture");
    }

    #[cfg(unix)]
    #[test]
    fn reports_system_package_install_when_git_is_absent() {
        let error = super::resolve_from_path(None).expect_err("empty PATH must not find Git");
        assert!(error.contains("Git is missing. Install it system-wide"));
        assert!(error.contains("system-wide"));
        assert!(!error.contains("upgrade"));
    }

    #[test]
    fn linux_install_command_uses_the_detected_distribution_family() {
        assert_eq!(
            super::linux_install_command_for_id("ubuntu"),
            Some("sudo apt-get install git")
        );
        assert_eq!(
            super::linux_install_command_for_id("fedora"),
            Some("sudo dnf install git")
        );
        assert_eq!(
            super::linux_install_command_for_id("arch"),
            Some("sudo pacman -S git")
        );
        assert_eq!(
            super::linux_install_command_for_distribution("elementary", "ubuntu debian"),
            Some("sudo apt-get install git")
        );
        assert_eq!(super::linux_install_command_for_id("unknown-linux"), None);
    }

    #[cfg(unix)]
    #[test]
    fn rejects_system_git_below_supported_minimum() {
        let root = fixture_path();
        let system_git = root.join("bin/git");
        write_fake_git(&system_git, "2.20.0");

        let search_path = root.join("bin");
        let error = super::resolve_from_path(Some(OsStr::new(
            search_path.to_str().expect("fixture path is UTF-8"),
        )))
        .expect_err("old Git must be rejected");
        assert!(error.contains("2.30.0"));
        assert!(error.contains("Git is installed but older than the supported minimum"));
        assert!(error.contains("your distribution's package manager"));

        fs::remove_dir_all(root).expect("remove Git fixture");
    }

    #[cfg(unix)]
    #[test]
    fn reports_repair_guidance_when_git_exists_but_has_an_unrecognized_version() {
        let root = fixture_path();
        let system_git = root.join("bin/git");
        write_fake_git(&system_git, "not-a-version");

        let search_path = root.join("bin");
        let error = super::resolve_from_path(Some(OsStr::new(
            search_path.to_str().expect("fixture path is UTF-8"),
        )))
        .expect_err("unrecognized Git version must be rejected");

        assert!(error.contains("returned an invalid version"), "{error}");
        assert!(error.contains("Repair the existing system Git installation"));
        assert!(!error.contains("Git is missing"));

        fs::remove_dir_all(root).expect("remove Git fixture");
    }

    #[cfg(unix)]
    #[test]
    fn skips_incompatible_git_and_uses_next_path_candidate() {
        let root = fixture_path();
        let old_bin = root.join("old");
        let new_bin = root.join("new");
        let old_git = old_bin.join("git");
        let new_git = new_bin.join("git");
        write_fake_git(&old_git, "2.20.0");
        write_fake_git(&new_git, "2.56.1");
        let path = std::env::join_paths([old_bin, new_bin]).expect("join fixture PATH");

        let selected = super::resolve_from_path(Some(&path)).expect("resolve later Git");
        assert_eq!(selected.path(), new_git);

        fs::remove_dir_all(root).expect("remove Git fixture");
    }

    #[cfg(unix)]
    #[test]
    fn provider_output_captures_stdout_and_exit_status() {
        let provider = GitProvider {
            path: PathBuf::from("/bin/sh"),
            version: "2.56.1".to_owned(),
            temporary_root: None,
        };

        let output = provider
            .run_output(["-c", "printf provider-output; exit 7"])
            .expect("start provider process");

        assert_eq!(output.stdout, b"provider-output");
        assert_eq!(output.status.code(), Some(7));
    }
}
