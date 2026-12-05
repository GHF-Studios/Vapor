//! Discovery and invocation of the host-installed Git required by Developer setup.
//!
//! Git is a system prerequisite, not a Vapor-managed tool. Vapor detects it on
//! `PATH`, validates its version, and never downloads, activates, or removes it.

use semver::Version;
use std::{
    env, fs,
    ffi::OsStr,
    path::{Path, PathBuf},
    process::{Command, ExitStatus},
};

const MINIMUM_GIT_VERSION: &str = "2.30.0";

#[derive(Debug, Clone)]
pub struct GitProvider {
    path: PathBuf,
    version: String,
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
        let mut command = Command::new(&self.path);
        command.args(arguments);
        self.configure_command(&mut command)?;
        command.status().map_err(|error| {
            format!("failed to start system Git '{}': {error}", self.path.display())
        })
    }

    /// Run Git when the caller needs to inspect its output.
    pub fn run_output<I, S>(&self, arguments: I) -> Result<std::process::Output, std::io::Error>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<std::ffi::OsStr>,
    {
        let mut command = Command::new(&self.path);
        command.args(arguments);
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
        let mut command = Command::new(&self.path);
        command.args(arguments);
        self.configure_command(&mut command)
            .map_err(|message| std::io::Error::new(std::io::ErrorKind::InvalidInput, message))?;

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
        command.output()
    }

    fn configure_command(&self, command: &mut Command) -> Result<(), String> {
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

/// Resolve the first compatible system Git found on the current process PATH.
pub fn resolve() -> Result<GitProvider, String> {
    resolve_from_path(env::var_os("PATH").as_deref())
}

fn resolve_from_path(path: Option<&OsStr>) -> Result<GitProvider, String> {
    let Some(path) = path.filter(|value| !value.is_empty()) else {
        return Err(missing_git_message());
    };

    let mut rejected = Vec::new();
    for directory in env::split_paths(path) {
        let candidate = directory.join(executable("git"));
        if !is_executable(&candidate) {
            continue;
        }
        match verify(candidate) {
            Ok(provider) => return Ok(provider),
            Err(error) => rejected.push(error),
        }
    }

    if rejected.is_empty() {
        Err(missing_git_message())
    } else {
        Err(format!(
            "No compatible system Git was found on PATH. {}\n{}",
            rejected.join("; "),
            install_git_message()
        ))
    }
}

fn verify(path: PathBuf) -> Result<GitProvider, String> {
    let output = Command::new(&path)
        .arg("--version")
        .output()
        .map_err(|error| format!("could not run Git '{}': {error}", path.display()))?;
    if !output.status.success() {
        return Err(format!(
            "Git '{}' failed its version check with {}",
            path.display(),
            output.status
        ));
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let version = text
        .trim()
        .strip_prefix("git version ")
        .ok_or_else(|| format!("Git '{}' returned an unrecognized version", path.display()))?;
    let parsed = parse_git_version(version)
        .ok_or_else(|| format!("Git '{}' returned an invalid version: {version}", path.display()))?;
    let minimum = Version::parse(MINIMUM_GIT_VERSION).expect("minimum Git version is valid");
    if parsed < minimum {
        return Err(format!(
            "Git '{}' is {parsed}; Vapor requires Git {MINIMUM_GIT_VERSION} or newer",
            path.display()
        ));
    }
    Ok(GitProvider {
        path,
        version: version.to_owned(),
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
    use std::{ffi::OsStr, path::PathBuf};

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
        fs::write(
            path,
            format!("#!/bin/sh\necho 'git version {version}'\n"),
        )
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
        assert!(error.contains("Install Git"));
        assert!(error.contains("system-wide"));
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
        };

        let output = provider
            .run_output(["-c", "printf provider-output; exit 7"])
            .expect("start provider process");

        assert_eq!(output.stdout, b"provider-output");
        assert_eq!(output.status.code(), Some(7));
    }

}
