//! Vapor setup foundations and machine integration.
//!
//! This module establishes the Player workspace foundation and, separately,
//! registers the installed app's command launcher with the host.

use crate::{
    SourceError, SuperworkspaceError, VaporInstallation, VaporSuperworkspace,
    repair_canonical_superworkspace,
};
use std::env;
use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

const PROFILE_BLOCK_START: &str = "# >>> Vapor managed PATH >>>";
const PROFILE_BLOCK_END: &str = "# <<< Vapor managed PATH <<<";

#[derive(Debug, Clone)]
pub struct PlayerSetupReport {
    pub installation_root: PathBuf,
    pub data_root: PathBuf,
    pub superworkspace_root: PathBuf,
    pub integration: Vec<String>,
}

pub fn prepare_player_setup() -> Result<PlayerSetupReport, InstallError> {
    let installation = VaporInstallation::discover().map_err(InstallError::Installation)?;
    prepare_player_setup_for(&installation)
}

/// Prepare the Player workspace foundation for a specific Vapor home.
/// App installation and launcher registration are separate lifecycle steps.
pub fn prepare_player_setup_for(
    installation: &VaporInstallation,
) -> Result<PlayerSetupReport, InstallError> {
    let data_root = installation.vapor_root();

    let target = crate::HostTarget::current()
        .map_err(|_| InstallError::UnsupportedHost)?
        .triple();
    let bin = installation.root.join("bin").join(target);
    if !bin.is_dir() {
        return Err(InstallError::MissingBinaryDirectory { path: bin });
    }

    installation
        .ensure_state_root()
        .map_err(InstallError::Installation)?;

    let superworkspace = ensure_canonical_superworkspace(installation)?;
    Ok(PlayerSetupReport {
        installation_root: installation.root.clone(),
        data_root,
        superworkspace_root: superworkspace.root,
        integration: vec![
            "Player setup is ready; Vapor command registration remains part of the app installation lifecycle."
                .to_owned(),
        ],
    })
}

/// Register the command launcher for an installed Vapor root. This is owned by
/// Vapor's installation lifecycle and is independent of Player/Developer setup.
pub fn register_standalone_machine_integration_at(
    vapor_root: &Path,
) -> Result<Vec<String>, InstallError> {
    let root = fs::canonicalize(vapor_root).map_err(|source| InstallError::Io {
        path: vapor_root.to_path_buf(),
        source,
    })?;
    if !vapor_product_layout::has_valid_vapor_root_marker(&root) {
        return Err(InstallError::InvalidVaporRoot { path: root });
    }

    #[cfg(windows)]
    let launcher = root.join("bin/vapor.cmd");
    #[cfg(not(windows))]
    let launcher = root.join("bin/vapor");
    if !launcher.is_file() {
        return Err(InstallError::MissingLauncher { path: launcher });
    }

    #[cfg(windows)]
    register_windows_command(&root)?;
    #[cfg(not(windows))]
    register_unix_command(&root)?;

    Ok(vec![
        "registered the selected Vapor root so new terminals can run `vapor`".to_owned(),
    ])
}

#[cfg(not(windows))]
fn register_unix_command(root: &Path) -> Result<(), InstallError> {
    let home = vapor_product_layout::user_home_directory()
        .or_else(|| env::var_os("HOME").map(PathBuf::from))
        .ok_or(InstallError::HomeUnavailable)?;
    register_unix_command_for_home(root, &home)
}

#[cfg(not(windows))]
fn register_unix_command_for_home(root: &Path, home: &Path) -> Result<(), InstallError> {
    let candidates = [".profile", ".bash_profile", ".bashrc", ".zshrc"]
        .into_iter()
        .map(|name| home.join(name))
        .collect::<Vec<_>>();
    let mut profiles = Vec::new();
    for path in candidates {
        match fs::symlink_metadata(&path) {
            Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_file() => {
                return Err(InstallError::UnsafeProfile { path });
            }
            Ok(_) => profiles.push(path),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(source) => return Err(InstallError::Io { path, source }),
        }
    }
    if profiles.is_empty() {
        profiles.push(home.join(".profile"));
    }

    let block = render_vapor_path_profile_block(root)?;
    let mut updates = Vec::new();
    for path in profiles {
        let contents = match fs::read_to_string(&path) {
            Ok(contents) => contents,
            Err(error) if error.kind() == io::ErrorKind::NotFound => String::new(),
            Err(source) => return Err(InstallError::Io { path, source }),
        };
        let updated = replace_managed_profile_blocks(&contents, &block)
            .map_err(|()| InstallError::MalformedProfileBlock { path: path.clone() })?;
        if updated != contents {
            updates.push((path, updated));
        }
    }
    for (path, contents) in updates {
        fs::write(&path, contents).map_err(|source| InstallError::Io { path, source })?;
    }
    Ok(())
}

#[cfg(not(windows))]
fn render_vapor_path_profile_block(root: &Path) -> Result<String, InstallError> {
    let root_text = root.to_str().ok_or_else(|| InstallError::NonUtf8Root {
        path: root.to_path_buf(),
    })?;
    Ok(format!(
        "{PROFILE_BLOCK_START}\nexport VAPOR_ROOT={}\ncase \":$PATH:\" in *\":$VAPOR_ROOT/bin:\"*) ;; *) export PATH=\"$VAPOR_ROOT/bin:$PATH\" ;; esac\n{PROFILE_BLOCK_END}\n",
        shell_single_quote(root_text),
    ))
}

#[cfg(not(windows))]
fn replace_managed_profile_blocks(source: &str, block: &str) -> Result<String, ()> {
    let mut output = String::new();
    let mut inside = false;
    let mut inserted = false;
    for raw_line in source.split_inclusive('\n') {
        let line = raw_line.strip_suffix('\n').unwrap_or(raw_line);
        let line = line.strip_suffix('\r').unwrap_or(line);
        if line == PROFILE_BLOCK_START {
            if inside {
                return Err(());
            }
            if !inserted {
                output.push_str(block);
                inserted = true;
            }
            inside = true;
        } else if inside {
            if line == PROFILE_BLOCK_END {
                inside = false;
            }
        } else {
            output.push_str(raw_line);
        }
    }
    if inside {
        return Err(());
    }
    if !inserted {
        if !output.is_empty() && !output.ends_with('\n') {
            output.push('\n');
        }
        output.push_str(block);
    }
    Ok(output)
}

#[cfg(not(windows))]
fn shell_single_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

#[cfg(windows)]
fn register_windows_command(root: &Path) -> Result<(), InstallError> {
    let script = r#"
$ErrorActionPreference = 'Stop'
$root = [IO.Path]::GetFullPath($env:VAPOR_ROOT_TO_REGISTER)
$bin = [IO.Path]::GetFullPath((Join-Path $root 'bin')).TrimEnd([char[]]@([IO.Path]::DirectorySeparatorChar, [IO.Path]::AltDirectorySeparatorChar))
$previous = [Environment]::GetEnvironmentVariable('VAPOR_ROOT', 'User')
$managed = @($bin)
if (-not [string]::IsNullOrWhiteSpace($previous)) {
    try { $managed += [IO.Path]::GetFullPath((Join-Path $previous 'bin')).TrimEnd([char[]]@([IO.Path]::DirectorySeparatorChar, [IO.Path]::AltDirectorySeparatorChar)) } catch { }
}
$path = [Environment]::GetEnvironmentVariable('Path', 'User')
$entries = @($path -split ';' | Where-Object { -not [string]::IsNullOrWhiteSpace($_) })
$kept = @($entries | Where-Object {
    $entry = $_
    try { $entry = [IO.Path]::GetFullPath($_).TrimEnd([char[]]@([IO.Path]::DirectorySeparatorChar, [IO.Path]::AltDirectorySeparatorChar)) } catch { }
    $match = $false
    foreach ($candidate in $managed) { if ([string]::Equals($entry, $candidate, [StringComparison]::OrdinalIgnoreCase)) { $match = $true; break } }
    -not $match
})
[Environment]::SetEnvironmentVariable('Path', (@($bin) + $kept -join ';'), 'User')
[Environment]::SetEnvironmentVariable('VAPOR_ROOT', $root, 'User')
try {
    Add-Type -TypeDefinition @'
using System;
using System.Runtime.InteropServices;
public static class VaporEnvironmentBroadcast {
    [DllImport("user32.dll", CharSet = CharSet.Auto)]
    public static extern IntPtr SendMessageTimeout(IntPtr hWnd, UInt32 message, IntPtr wParam, string lParam, UInt32 flags, UInt32 timeout, out IntPtr result);
}
'@
    $result = [IntPtr]::Zero
    $sent = [VaporEnvironmentBroadcast]::SendMessageTimeout([IntPtr](-1), 0x001A, [IntPtr]::Zero, 'Environment', 0x0002, 5000, [ref]$result)
    if ($sent -eq [IntPtr]::Zero) { Write-Warning 'Vapor was registered, but Windows did not notify open applications.' }
} catch { Write-Warning "Vapor was registered, but Windows did not notify open applications: $_" }
Write-Output 'registered'
"#;
    let output = crate::managed_process::background_command(
        crate::managed_process::windows_powershell_executable(),
    )
    .args(["-NoProfile", "-NonInteractive", "-Command"])
    .arg(script)
    .env("VAPOR_ROOT_TO_REGISTER", windows_environment_path(root))
    .output()
    .map_err(|source| InstallError::CommandStart {
        command: "PowerShell Vapor command registration".to_owned(),
        source,
    })?;
    if !output.status.success() {
        return Err(InstallError::CommandFailed {
            command: "PowerShell Vapor command registration".to_owned(),
            status: output.status.to_string(),
        });
    }
    Ok(())
}

pub fn ensure_canonical_superworkspace(
    installation: &VaporInstallation,
) -> Result<VaporSuperworkspace, InstallError> {
    repair_canonical_superworkspace(installation, true).map_err(InstallError::Source)?;
    VaporSuperworkspace::setup(&installation.vapor_root()).map_err(InstallError::Superworkspace)
}

pub(crate) fn windows_environment_path(path: &Path) -> String {
    crate::managed_process::external_process_path(path)
        .to_string_lossy()
        .into_owned()
}

#[derive(Debug)]
pub enum InstallError {
    Installation(crate::InstallationError),
    Source(SourceError),
    Superworkspace(SuperworkspaceError),
    UnsupportedHost,
    UnsafeSuperworkspaceRoot {
        path: PathBuf,
        installation: PathBuf,
        vapor_root: PathBuf,
    },
    MissingBinaryDirectory {
        path: PathBuf,
    },
    InvalidVaporRoot {
        path: PathBuf,
    },
    MissingLauncher {
        path: PathBuf,
    },
    NonUtf8Root {
        path: PathBuf,
    },
    UnsafeProfile {
        path: PathBuf,
    },
    MalformedProfileBlock {
        path: PathBuf,
    },
    HomeUnavailable,
    CommandStart {
        command: String,
        source: io::Error,
    },
    CommandFailed {
        command: String,
        status: String,
    },
    Io {
        path: PathBuf,
        source: io::Error,
    },
}

impl fmt::Display for InstallError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Installation(error) => error.fmt(formatter),
            Self::Source(error) => error.fmt(formatter),
            Self::Superworkspace(error) => error.fmt(formatter),
            Self::UnsupportedHost => formatter.write_str("this host is not yet supported by Vapor"),
            Self::UnsafeSuperworkspaceRoot {
                path,
                installation,
                vapor_root,
            } => write!(
                formatter,
                "canonical Superworkspace `{}` must not overlap Vapor Installation `{}` or Vapor root `{}`; only the managed `sources` directory may live inside Vapor home",
                path.display(),
                installation.display(),
                vapor_root.display(),
            ),
            Self::MissingBinaryDirectory { path } => write!(
                formatter,
                "Vapor Installation is missing its host binary directory `{}`",
                path.display()
            ),
            Self::InvalidVaporRoot { path } => write!(
                formatter,
                "{} is not a valid selected Vapor root",
                path.display()
            ),
            Self::MissingLauncher { path } => write!(
                formatter,
                "Vapor's root launcher is missing at {}",
                path.display()
            ),
            Self::NonUtf8Root { path } => write!(
                formatter,
                "Vapor root `{}` cannot be registered in a shell profile because its path is not valid UTF-8",
                path.display()
            ),
            Self::UnsafeProfile { path } => write!(
                formatter,
                "refusing to modify non-regular shell profile {}",
                path.display()
            ),
            Self::MalformedProfileBlock { path } => write!(
                formatter,
                "Vapor's managed PATH block is malformed in {}",
                path.display()
            ),
            Self::HomeUnavailable => formatter.write_str(
                "could not find the current user's home directory for Vapor command registration",
            ),
            Self::CommandStart { command, source } => {
                write!(formatter, "could not start {command}: {source}")
            }
            Self::CommandFailed { command, status } => {
                write!(formatter, "{command} failed with {status}")
            }
            Self::Io { path, source } => {
                write!(formatter, "failed to modify `{}`: {source}", path.display())
            }
        }
    }
}

impl std::error::Error for InstallError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Installation(error) => Some(error),
            Self::Source(error) => Some(error),
            Self::Superworkspace(error) => Some(error),
            Self::Io { source, .. } => Some(source),
            Self::CommandStart { source, .. } => Some(source),
            _ => None,
        }
    }
}

#[cfg(all(test, not(windows)))]
mod tests {
    use super::{
        InstallError, PROFILE_BLOCK_END, PROFILE_BLOCK_START, register_unix_command_for_home,
        render_vapor_path_profile_block, replace_managed_profile_blocks,
    };
    use std::fs;
    use std::path::Path;
    use tempfile::tempdir;

    #[test]
    fn root_path_profile_block_exports_selected_root_and_adds_its_bin() {
        let block = render_vapor_path_profile_block(Path::new("/mnt/Big Fat/Vapor")).unwrap();
        assert!(block.contains("export VAPOR_ROOT='/mnt/Big Fat/Vapor'"));
        assert!(block.contains("export PATH=\"$VAPOR_ROOT/bin:$PATH\""));
    }

    #[test]
    fn root_path_profile_block_quotes_shell_metacharacters() {
        let block = render_vapor_path_profile_block(Path::new("/mnt/Leslie's Vapor")).unwrap();
        assert!(block.contains("'/mnt/Leslie'\\''s Vapor'"));
    }

    #[test]
    fn replacing_managed_profile_block_preserves_user_lines_and_is_idempotent() {
        let existing = "user setting\n# >>> Vapor managed PATH >>>\nold Vapor lines\n# <<< Vapor managed PATH <<<\n";
        let block = render_vapor_path_profile_block(Path::new("/mnt/Big Fat/Vapor")).unwrap();
        let updated = replace_managed_profile_blocks(existing, &block).unwrap();
        assert!(updated.starts_with("user setting\n"));
        assert!(updated.contains("export VAPOR_ROOT='/mnt/Big Fat/Vapor'"));
        assert_eq!(
            replace_managed_profile_blocks(&updated, &block).unwrap(),
            updated
        );
    }

    #[cfg(unix)]
    #[test]
    fn root_path_profile_block_rejects_non_utf8_roots_without_lossy_rewriting() {
        use std::os::unix::ffi::OsStrExt;

        let root = Path::new(std::ffi::OsStr::from_bytes(b"/mnt/vapor-\xff"));
        assert!(matches!(
            render_vapor_path_profile_block(root),
            Err(InstallError::NonUtf8Root { path }) if path == root
        ));
    }

    #[test]
    fn command_registration_updates_existing_shell_profile_idempotently() {
        let home = tempdir().unwrap();
        let root = tempdir().unwrap();
        let profile = home.path().join(".bashrc");
        fs::write(&profile, "# user shell settings\n").unwrap();

        register_unix_command_for_home(root.path(), home.path()).unwrap();
        register_unix_command_for_home(root.path(), home.path()).unwrap();

        let contents = fs::read_to_string(profile).unwrap();
        assert!(contents.starts_with("# user shell settings\n"));
        assert_eq!(contents.matches(PROFILE_BLOCK_START).count(), 1);
        assert_eq!(contents.matches(PROFILE_BLOCK_END).count(), 1);
        assert!(contents.contains(&format!("export VAPOR_ROOT='{}'", root.path().display())));
    }
}
