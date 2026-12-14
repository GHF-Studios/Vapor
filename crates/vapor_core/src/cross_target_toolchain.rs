//! Vapor root-owned native tools required to build foreign targets.

use crate::{
    ManagedToolActivationPolicy, ManagedToolError, ManagedToolStage, ManagedToolValidationError,
    VaporInstallation, managed_tool::verify_sha256_file,
};
use reqwest::blocking::Client;
use std::{
    env,
    ffi::OsStr,
    fs,
    io::{self, Read},
    path::{Path, PathBuf},
    process::Command,
};

pub const WINDOWS_GNU_LINKER_VERSION: &str = "20260616";
pub const LINUX_GNU_LINKER_VERSION: &str = "0.16.0";
pub const LINUX_GNU_LINKER_SHA256: &str =
    "70e49664a74374b48b51e6f3fdfbf437f6395d42509050588bd49abe52ba3d00";
/// The wrapper pins the GNU ABI floor to Ubuntu 22.04's glibc 2.35 so binaries
/// built on newer hosts remain runnable on the declared minimum Linux baseline.
const LINUX_WRAPPER_CONTRACT: &str = "x86_64-linux-gnu-glibc-2.35-v2";
pub const LINUX_SNAPSHOT_PROVIDER_IDENTITY: &str = concat!(
    "zig-",
    "0.16.0",
    "-linux-x86_64-sha256-",
    "70e49664a74374b48b51e6f3fdfbf437f6395d42509050588bd49abe52ba3d00",
    "-glibc-2.35-wrapper-",
    "x86_64-linux-gnu-glibc-2.35-v2"
);

const ZIG_LINUX_ARCHIVE_URL: &str =
    "https://ziglang.org/download/0.16.0/zig-x86_64-linux-0.16.0.tar.xz";
const ZIG_LINUX_ARCHIVE_SHA256: &str = LINUX_GNU_LINKER_SHA256;
const ZIG_WINDOWS_ARCHIVE_URL: &str =
    "https://ziglang.org/download/0.16.0/zig-x86_64-windows-0.16.0.zip";
const ZIG_WINDOWS_ARCHIVE_SHA256: &str =
    "68659eb5f1e4eb1437a722f1dd889c5a322c9954607f5edcf337bc3684a75a7e";

const LINUX_ARCHIVE_URL: &str = "https://github.com/mstorsjo/llvm-mingw/releases/download/20260616/llvm-mingw-20260616-ucrt-ubuntu-22.04-x86_64.tar.xz";
const LINUX_ARCHIVE_SHA256: &str =
    "534b92e067b22a6b4441f48ae9240a3341b17825d04d577eab0cf85c44b4deda";
const WINDOWS_ARCHIVE_URL: &str = "https://github.com/mstorsjo/llvm-mingw/releases/download/20260616/llvm-mingw-20260616-ucrt-x86_64.zip";
const WINDOWS_ARCHIVE_SHA256: &str =
    "b9b68a4d276e16fa25802aaba458e4638f64b3884c290aaccdc2d87083b6ca35";
const MAX_TOOLCHAIN_ARCHIVE_BYTES: u64 = 2 * 1024 * 1024 * 1024;
const TOOLCHAIN_MARKER: &str = "vapor-toolchain.toml";
const LINUX_ZIG_AR_WRAPPER: &str = "#!/usr/bin/env sh\nscript_dir=\"$(CDPATH= cd -- \"$(dirname -- \"$0\")\" && pwd)\"\nexec \"$script_dir/../../zig/zig\" ar \"$@\"\n";

/// Configure the pinned Vapor-managed native compiler, archiver, and linker
/// for runtime targets supported by the managed providers. Linux GNU uses Zig
/// on both Linux and Windows hosts so native builds and Linux snapshot builds
/// share the same Cargo provider contract.
pub fn configure_runtime_target_linker_env(
    command: &mut Command,
    vapor_root: &Path,
    target: &str,
) -> Result<(), CrossTargetToolchainError> {
    let tools = crate::VaporRootLayout::from_root(vapor_root.to_path_buf()).tools();
    if target == "x86_64-unknown-linux-gnu" && cfg!(target_os = "linux") {
        if !cfg!(target_arch = "x86_64") || !linux_gnu_linker_installed_in(vapor_root) {
            return Err(CrossTargetToolchainError::IncompleteArchive {
                tool: "Vapor-managed Zig Linux compiler",
                path: tools.join("zig"),
            });
        }
        let bin = tools.join("cross/bin");
        let linker = "x86_64-unknown-linux-gnu-zig-cc";
        let archiver = "zig-ar";
        prepend_managed_path(command, &bin)?;
        command
            .env("CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_LINKER", linker)
            .env("CC_x86_64_unknown_linux_gnu", linker)
            .env("AR_x86_64_unknown_linux_gnu", archiver);
        return Ok(());
    }
    let (linker, cc, ar) = match target {
        "x86_64-pc-windows-gnullvm" => {
            let bin = tools.join("llvm-mingw/bin");
            if !is_supported_ucrt_bundle(&tools.join("llvm-mingw")) {
                return Err(CrossTargetToolchainError::IncompleteArchive {
                    tool: "LLVM-MinGW",
                    path: bin,
                });
            }
            (
                executable_path(&bin, "x86_64-w64-mingw32-clang"),
                executable_path(&bin, "x86_64-w64-mingw32-clang"),
                executable_path(&bin, "x86_64-w64-mingw32-ar"),
            )
        }
        "x86_64-unknown-linux-gnu"
            if cfg!(target_arch = "x86_64")
                && cfg!(any(target_os = "linux", target_os = "windows")) =>
        {
            if !linux_gnu_linker_installed_in(vapor_root) {
                return Err(CrossTargetToolchainError::IncompleteArchive {
                    tool: "Vapor-managed Zig Linux compiler",
                    path: tools.join("zig"),
                });
            }
            let bin = tools.join("cross/bin");
            (
                linux_wrapper_executable_path(&bin, "x86_64-unknown-linux-gnu-zig-cc"),
                linux_wrapper_executable_path(&bin, "x86_64-unknown-linux-gnu-zig-cc"),
                linux_wrapper_executable_path(&bin, "zig-ar"),
            )
        }
        "x86_64-unknown-linux-gnu" => {
            return Err(CrossTargetToolchainError::UnsupportedHost);
        }
        _ => return Ok(()),
    };

    for path in [&linker, &cc, &ar] {
        if !path.is_file() {
            return Err(CrossTargetToolchainError::IncompleteArchive {
                tool: "Vapor-managed runtime linker",
                path: path.clone(),
            });
        }
    }
    let target_key = target.replace('-', "_").to_ascii_uppercase();
    let cc_key = format!("CC_{}", target.replace('-', "_"));
    let ar_key = format!("AR_{}", target.replace('-', "_"));
    command
        .env(
            format!("CARGO_TARGET_{target_key}_LINKER"),
            crate::managed_process::external_process_path(&linker),
        )
        .env(cc_key, crate::managed_process::external_process_path(&cc))
        .env(ar_key, crate::managed_process::external_process_path(&ar));
    Ok(())
}

fn prepend_managed_path(
    command: &mut Command,
    managed_bin: &Path,
) -> Result<(), CrossTargetToolchainError> {
    let mut entries = vec![PathBuf::from(
        crate::managed_process::external_process_path(managed_bin),
    )];
    let inherited = command
        .get_envs()
        .find_map(|(name, value)| {
            (name == OsStr::new("PATH"))
                .then_some(value)
                .flatten()
                .map(OsStr::to_os_string)
        })
        .or_else(|| env::var_os("PATH"));
    if let Some(inherited) = inherited {
        entries.extend(
            env::split_paths(&inherited)
                .filter(|entry| entry.as_path() != managed_bin)
                .map(|entry| PathBuf::from(crate::managed_process::external_process_path(&entry))),
        );
    }
    let path = env::join_paths(entries).map_err(|error| CrossTargetToolchainError::Io {
        path: managed_bin.to_path_buf(),
        message: format!("failed to prepare Vapor-managed tool PATH: {error}"),
    })?;
    command.env("PATH", path);
    Ok(())
}

fn executable_path(directory: &Path, stem: &str) -> PathBuf {
    directory.join(format!("{stem}{}", env::consts::EXE_SUFFIX))
}

fn linux_wrapper_executable_path(directory: &Path, stem: &str) -> PathBuf {
    #[cfg(windows)]
    let suffix = ".cmd";
    #[cfg(not(windows))]
    let suffix = "";
    directory.join(format!("{stem}{suffix}"))
}

/// Whether the selected installation has the pinned Zig compiler and Linux
/// cross-target wrapper required for `x86_64-unknown-linux-gnu` builds.
pub fn linux_gnu_linker_installed(installation: &VaporInstallation) -> bool {
    linux_gnu_linker_installed_in(&installation.vapor_root())
}

/// Check the pinned Linux Zig provider and its wrappers under Vapor root.
pub fn linux_gnu_linker_installed_in(vapor_root: &Path) -> bool {
    let expected_checksum = if cfg!(target_os = "linux") {
        ZIG_LINUX_ARCHIVE_SHA256
    } else if cfg!(target_os = "windows") {
        ZIG_WINDOWS_ARCHIVE_SHA256
    } else {
        return false;
    };
    let root = crate::VaporRootLayout::from_root(vapor_root.to_path_buf())
        .tools()
        .join("zig");
    let marker = match fs::read_to_string(root.join(TOOLCHAIN_MARKER)) {
        Ok(marker) => marker,
        Err(_) => return false,
    };
    marker.lines().any(|line| line.trim() == "schema = 1")
        && marker
            .lines()
            .any(|line| line.trim() == format!("version = \"{LINUX_GNU_LINKER_VERSION}\""))
        && marker
            .lines()
            .any(|line| line.trim() == "target = \"x86_64-unknown-linux-gnu\"")
        && marker
            .lines()
            .any(|line| line.trim() == format!("sha256 = \"{expected_checksum}\""))
        && marker
            .lines()
            .any(|line| line.trim() == format!("wrapper_contract = \"{LINUX_WRAPPER_CONTRACT}\""))
        && is_executable_tool(&zig_executable(&root))
        && linux_wrapper_installed_at(vapor_root)
}

fn is_executable_tool(path: &Path) -> bool {
    if !path.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::metadata(path).is_ok_and(|metadata| metadata.permissions().mode() & 0o111 != 0)
    }
    #[cfg(not(unix))]
    {
        true
    }
}

/// Install pinned Zig plus a wrapper that normalizes rustc/cc-rs target flags
/// to the target spelling accepted by Zig 0.16.
pub fn install_linux_gnu_linker(
    installation: &VaporInstallation,
) -> Result<bool, CrossTargetToolchainError> {
    if linux_gnu_linker_installed(installation) {
        return Ok(false);
    }
    if !cfg!(target_arch = "x86_64") || !cfg!(any(target_os = "linux", target_os = "windows")) {
        return Err(CrossTargetToolchainError::UnsupportedHost);
    }

    let (url, checksum, archive_name) = if cfg!(target_os = "linux") {
        (
            ZIG_LINUX_ARCHIVE_URL,
            ZIG_LINUX_ARCHIVE_SHA256,
            "zig-x86_64-linux-0.16.0.tar.xz",
        )
    } else {
        (
            ZIG_WINDOWS_ARCHIVE_URL,
            ZIG_WINDOWS_ARCHIVE_SHA256,
            "zig-x86_64-windows-0.16.0.zip",
        )
    };
    let vapor_home = installation.vapor_root();
    let layout = crate::VaporRootLayout::from_root(vapor_home.clone());
    let tools_root = layout.tools();
    let downloads = layout.download_cache().join("toolchains");
    fs::create_dir_all(&tools_root).map_err(|error| CrossTargetToolchainError::Io {
        path: tools_root.clone(),
        message: error.to_string(),
    })?;
    fs::create_dir_all(&downloads).map_err(|error| CrossTargetToolchainError::Io {
        path: downloads.clone(),
        message: error.to_string(),
    })?;
    let archive = downloads.join(archive_name);
    let temporary = downloads.join(format!(".zig-{}.download", std::process::id()));
    let staging = tools_root.join(format!(".zig-{}.extracting", std::process::id()));
    let final_root = tools_root.join("zig");
    let result = (|| {
        let mut response = Client::builder()
            .user_agent("Vapor managed cross-target toolchain")
            .build()
            .map_err(|error| CrossTargetToolchainError::Download(error.to_string()))?
            .get(url)
            .send()
            .and_then(reqwest::blocking::Response::error_for_status)
            .map_err(|error| CrossTargetToolchainError::Download(error.to_string()))?;
        if response
            .content_length()
            .is_some_and(|length| length > MAX_TOOLCHAIN_ARCHIVE_BYTES)
        {
            return Err(CrossTargetToolchainError::ArchiveTooLarge(
                MAX_TOOLCHAIN_ARCHIVE_BYTES,
            ));
        }
        let mut file =
            fs::File::create(&temporary).map_err(|error| CrossTargetToolchainError::Io {
                path: temporary.clone(),
                message: error.to_string(),
            })?;
        let bytes = io::copy(
            &mut response.by_ref().take(MAX_TOOLCHAIN_ARCHIVE_BYTES + 1),
            &mut file,
        )
        .map_err(|error| CrossTargetToolchainError::Download(error.to_string()))?;
        if bytes > MAX_TOOLCHAIN_ARCHIVE_BYTES {
            return Err(CrossTargetToolchainError::ArchiveTooLarge(
                MAX_TOOLCHAIN_ARCHIVE_BYTES,
            ));
        }
        file.sync_all()
            .map_err(|error| CrossTargetToolchainError::Io {
                path: temporary.clone(),
                message: error.to_string(),
            })?;
        drop(file);
        verify_sha256_file(&temporary, checksum, url)
            .map_err(CrossTargetToolchainError::Integrity)?;
        fs::rename(&temporary, &archive).map_err(|error| CrossTargetToolchainError::Io {
            path: archive.clone(),
            message: error.to_string(),
        })?;
        fs::create_dir(&staging).map_err(|error| CrossTargetToolchainError::Io {
            path: staging.clone(),
            message: error.to_string(),
        })?;
        extract_archive(&archive, &staging)?;
        flatten_single_root(&staging)?;
        if !zig_executable(&staging).is_file() {
            return Err(CrossTargetToolchainError::IncompleteArchive {
                tool: "Zig",
                path: staging.clone(),
            });
        }
        write_zig_toolchain_marker(&staging, checksum)?;
        write_linux_wrapper(installation)?;
        promote_staged_bundle(&staging, &final_root, &tools_root)?;
        let _ = fs::remove_file(&archive);
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
        let _ = fs::remove_dir_all(&staging);
    }
    result.map(|()| true)
}

fn zig_executable(root: &Path) -> PathBuf {
    root.join(format!("zig{}", env::consts::EXE_SUFFIX))
}

fn linux_wrapper_installed_at(vapor_root: &Path) -> bool {
    let bin = crate::VaporRootLayout::from_root(vapor_root.to_path_buf())
        .tools()
        .join("cross/bin");
    #[cfg(windows)]
    {
        return wrapper_matches(
            &bin.join("x86_64-unknown-linux-gnu-zig-cc.cmd"),
            "@echo off\r\npowershell.exe -NoProfile -ExecutionPolicy Bypass -File \"%~dp0zig-cc.ps1\" %*\r\nexit /b %ERRORLEVEL%\r\n",
        ) && wrapper_matches(&bin.join("zig-cc.ps1"), WINDOWS_ZIG_CC_WRAPPER)
            && wrapper_matches(
                &bin.join("zig-ar.cmd"),
                "@echo off\r\n\"%~dp0\\..\\..\\zig\\zig.exe\" ar %*\r\nexit /b %ERRORLEVEL%\r\n",
            );
    }
    #[cfg(target_os = "linux")]
    {
        wrapper_matches(
            &bin.join("x86_64-unknown-linux-gnu-zig-cc"),
            LINUX_ZIG_CC_WRAPPER,
        ) && wrapper_matches(&bin.join("zig-ar"), LINUX_ZIG_AR_WRAPPER)
            && is_executable_tool(&bin.join("x86_64-unknown-linux-gnu-zig-cc"))
            && is_executable_tool(&bin.join("zig-ar"))
    }
    #[cfg(not(any(target_os = "linux", windows)))]
    {
        let _ = bin;
        false
    }
}

fn wrapper_matches(path: &Path, expected: &str) -> bool {
    fs::read_to_string(path).is_ok_and(|actual| actual == expected)
}

fn write_linux_wrapper(installation: &VaporInstallation) -> Result<(), CrossTargetToolchainError> {
    let bin = installation.vapor_root().join("tools/cross/bin");
    fs::create_dir_all(&bin).map_err(|error| CrossTargetToolchainError::Io {
        path: bin.clone(),
        message: error.to_string(),
    })?;
    #[cfg(windows)]
    {
        let command = bin.join("x86_64-unknown-linux-gnu-zig-cc.cmd");
        let script = bin.join("zig-cc.ps1");
        fs::write(
            &command,
            "@echo off\r\npowershell.exe -NoProfile -ExecutionPolicy Bypass -File \"%~dp0zig-cc.ps1\" %*\r\nexit /b %ERRORLEVEL%\r\n",
        )
        .map_err(|error| CrossTargetToolchainError::Io {
            path: command,
            message: error.to_string(),
        })?;
        fs::write(&script, WINDOWS_ZIG_CC_WRAPPER).map_err(|error| {
            CrossTargetToolchainError::Io {
                path: script,
                message: error.to_string(),
            }
        })?;
        let archiver = bin.join("zig-ar.cmd");
        fs::write(
            &archiver,
            "@echo off\r\n\"%~dp0\\..\\..\\zig\\zig.exe\" ar %*\r\nexit /b %ERRORLEVEL%\r\n",
        )
        .map_err(|error| CrossTargetToolchainError::Io {
            path: archiver,
            message: error.to_string(),
        })?;
    }
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::PermissionsExt;
        let wrapper = bin.join("x86_64-unknown-linux-gnu-zig-cc");
        fs::write(&wrapper, LINUX_ZIG_CC_WRAPPER).map_err(|error| {
            CrossTargetToolchainError::Io {
                path: wrapper.clone(),
                message: error.to_string(),
            }
        })?;
        let mut permissions = fs::metadata(&wrapper)
            .map_err(|error| CrossTargetToolchainError::Io {
                path: wrapper.clone(),
                message: error.to_string(),
            })?
            .permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(&wrapper, permissions).map_err(|error| {
            CrossTargetToolchainError::Io {
                path: wrapper,
                message: error.to_string(),
            }
        })?;
        let archiver = bin.join("zig-ar");
        fs::write(&archiver, LINUX_ZIG_AR_WRAPPER).map_err(|error| {
            CrossTargetToolchainError::Io {
                path: archiver.clone(),
                message: error.to_string(),
            }
        })?;
        let mut permissions = fs::metadata(&archiver)
            .map_err(|error| CrossTargetToolchainError::Io {
                path: archiver.clone(),
                message: error.to_string(),
            })?
            .permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(&archiver, permissions).map_err(|error| {
            CrossTargetToolchainError::Io {
                path: archiver,
                message: error.to_string(),
            }
        })?;
    }
    Ok(())
}

#[cfg(target_os = "linux")]
const LINUX_ZIG_CC_WRAPPER: &str = r##"#!/usr/bin/env bash
set -e
args=()
skip=0
for arg in "$@"; do
  if (( skip )); then skip=0; continue; fi
  case "$arg" in
    --target=*) ;;
    --target) skip=1 ;;
    *) args+=("$arg") ;;
  esac
done
script_dir="$(cd -- "$(dirname -- "$0")" && pwd)"
exec "$script_dir/../../zig/zig" cc -target x86_64-linux-gnu.2.35 "${args[@]}"
"##;

#[cfg(windows)]
const WINDOWS_ZIG_CC_WRAPPER: &str = r#"$ErrorActionPreference = 'Stop'
function Quote-Argument([string]$Value) {
    $builder = New-Object System.Text.StringBuilder
    [void]$builder.Append('"')
    $slashes = 0
    foreach ($character in $Value.ToCharArray()) {
        if ($character -eq '\') { $slashes++; continue }
        if ($character -eq '"') {
            [void]$builder.Append(('\' * (2 * $slashes + 1)))
            [void]$builder.Append('"')
            $slashes = 0
            continue
        }
        if ($slashes -gt 0) { [void]$builder.Append(('\' * $slashes)); $slashes = 0 }
        [void]$builder.Append($character)
    }
    if ($slashes -gt 0) { [void]$builder.Append(('\' * (2 * $slashes))) }
    [void]$builder.Append('"')
    return $builder.ToString()
}
$filtered = New-Object System.Collections.Generic.List[string]
$skip = $false
foreach ($argument in $args) {
    if ($skip) { $skip = $false; continue }
    if ($argument -eq '--target') { $skip = $true; continue }
    if ($argument.StartsWith('--target=')) { continue }
    $filtered.Add($argument)
}
$zig = [System.IO.Path]::GetFullPath((Join-Path $PSScriptRoot '..\..\zig\zig.exe'))
$arguments = @('cc', '-target', 'x86_64-linux-gnu.2.35') + @($filtered | ForEach-Object { Quote-Argument $_ })
$start = New-Object System.Diagnostics.ProcessStartInfo
$start.FileName = $zig
$start.Arguments = $arguments -join ' '
$start.UseShellExecute = $false
$process = [System.Diagnostics.Process]::Start($start)
$process.WaitForExit()
exit $process.ExitCode
"#;

fn write_zig_toolchain_marker(
    root: &Path,
    checksum: &str,
) -> Result<(), CrossTargetToolchainError> {
    let marker = root.join(TOOLCHAIN_MARKER);
    let source = format!(
        "schema = 1\nversion = \"{LINUX_GNU_LINKER_VERSION}\"\ntarget = \"x86_64-unknown-linux-gnu\"\nsha256 = \"{checksum}\"\nwrapper_contract = \"{LINUX_WRAPPER_CONTRACT}\"\n"
    );
    fs::write(&marker, source).map_err(|error| CrossTargetToolchainError::Io {
        path: marker,
        message: error.to_string(),
    })
}

/// Whether the selected installation has the linker and archiver Vapor uses
/// for `x86_64-pc-windows-gnullvm` builds.
pub fn windows_gnu_linker_installed(installation: &VaporInstallation) -> bool {
    is_supported_ucrt_bundle(&installation.vapor_root().join("tools/llvm-mingw"))
}

/// Install the pinned LLVM MinGW release into Vapor root.
///
/// A previous unmarked bundle is moved aside after the replacement has been
/// downloaded, verified, extracted, and checked. Failed installs leave the
/// active bundle untouched.
pub fn install_windows_gnu_linker(
    installation: &VaporInstallation,
) -> Result<bool, CrossTargetToolchainError> {
    if windows_gnu_linker_installed(installation) {
        return Ok(false);
    }

    if !cfg!(target_arch = "x86_64") {
        return Err(CrossTargetToolchainError::UnsupportedHost);
    }
    let (url, checksum, archive_name) = if cfg!(target_os = "linux") {
        (
            LINUX_ARCHIVE_URL,
            LINUX_ARCHIVE_SHA256,
            format!("llvm-mingw-{WINDOWS_GNU_LINKER_VERSION}-ucrt-ubuntu-22.04-x86_64.tar.xz"),
        )
    } else if cfg!(target_os = "windows") {
        (
            WINDOWS_ARCHIVE_URL,
            WINDOWS_ARCHIVE_SHA256,
            format!("llvm-mingw-{WINDOWS_GNU_LINKER_VERSION}-ucrt-x86_64.zip"),
        )
    } else {
        return Err(CrossTargetToolchainError::UnsupportedHost);
    };

    let data_root = installation.vapor_root();
    let mut stage = ManagedToolStage::create(&data_root, "llvm-mingw")
        .map_err(CrossTargetToolchainError::ManagedTool)?;
    if windows_gnu_linker_installed(installation) {
        return Ok(false);
    }
    let payload = stage.payload_path();
    fs::create_dir(payload).map_err(|error| CrossTargetToolchainError::Io {
        path: payload.to_path_buf(),
        message: error.to_string(),
    })?;
    let temporary = stage.path().join(archive_name);

    let mut response = Client::builder()
        .user_agent("Vapor managed cross-target toolchain")
        .build()
        .map_err(|error| CrossTargetToolchainError::Download(error.to_string()))?
        .get(url)
        .send()
        .and_then(reqwest::blocking::Response::error_for_status)
        .map_err(|error| CrossTargetToolchainError::Download(error.to_string()))?;
    if response
        .content_length()
        .is_some_and(|length| length > MAX_TOOLCHAIN_ARCHIVE_BYTES)
    {
        return Err(CrossTargetToolchainError::ArchiveTooLarge(
            MAX_TOOLCHAIN_ARCHIVE_BYTES,
        ));
    }
    let mut file = fs::File::create(&temporary).map_err(|error| CrossTargetToolchainError::Io {
        path: temporary.clone(),
        message: error.to_string(),
    })?;
    let bytes = io::copy(
        &mut response.by_ref().take(MAX_TOOLCHAIN_ARCHIVE_BYTES + 1),
        &mut file,
    )
    .map_err(|error| CrossTargetToolchainError::Download(error.to_string()))?;
    if bytes > MAX_TOOLCHAIN_ARCHIVE_BYTES {
        return Err(CrossTargetToolchainError::ArchiveTooLarge(
            MAX_TOOLCHAIN_ARCHIVE_BYTES,
        ));
    }
    file.sync_all()
        .map_err(|error| CrossTargetToolchainError::Io {
            path: temporary.clone(),
            message: error.to_string(),
        })?;
    drop(file);
    verify_sha256_file(&temporary, checksum, url).map_err(CrossTargetToolchainError::Integrity)?;
    extract_archive(&temporary, payload)?;
    flatten_single_root(payload)?;
    write_toolchain_marker(payload, checksum)?;

    activate_llvm_mingw(&mut stage)?;
    Ok(true)
}

fn activate_llvm_mingw(stage: &mut ManagedToolStage) -> Result<(), CrossTargetToolchainError> {
    stage
        .activate_directory(
            Path::new("llvm-mingw"),
            ManagedToolActivationPolicy::ReplaceVerified,
            |root| {
                validate_ucrt_bundle(root)
                    .map_err(|error| Box::new(error) as ManagedToolValidationError)
            },
            |root| {
                validate_ucrt_bundle(root)
                    .map_err(|error| Box::new(error) as ManagedToolValidationError)
            },
        )
        .map_err(CrossTargetToolchainError::ManagedTool)?;
    Ok(())
}

fn executable_in(directory: &Path, stem: &str) -> bool {
    let executable = format!("{stem}{}", env::consts::EXE_SUFFIX);
    directory.join(executable).is_file()
}

fn linker_files_installed(bin: &Path) -> bool {
    [
        "x86_64-w64-mingw32-clang",
        "x86_64-w64-mingw32-dlltool",
        "llvm-dlltool",
        "x86_64-w64-mingw32-ar",
    ]
    .into_iter()
    .all(|tool| executable_in(bin, tool))
        && bin
            .parent()
            .is_some_and(|root| root.join("x86_64-w64-mingw32/bin/libunwind.dll").is_file())
}

fn is_supported_ucrt_bundle(root: &Path) -> bool {
    let marker = match fs::read_to_string(root.join(TOOLCHAIN_MARKER)) {
        Ok(marker) => marker,
        Err(_) => return false,
    };
    [
        "schema = 1",
        &format!("version = \"{WINDOWS_GNU_LINKER_VERSION}\""),
        "runtime = \"ucrt\"",
        "target = \"x86_64-pc-windows-gnullvm\"",
    ]
    .into_iter()
    .all(|required| marker.lines().any(|line| line.trim() == required))
        && linker_files_installed(&root.join("bin"))
}

fn validate_ucrt_bundle(root: &Path) -> io::Result<()> {
    if is_supported_ucrt_bundle(root) {
        Ok(())
    } else {
        Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "LLVM-MinGW payload is missing its pinned UCRT marker or required tools",
        ))
    }
}

fn write_toolchain_marker(root: &Path, checksum: &str) -> Result<(), CrossTargetToolchainError> {
    let marker = root.join(TOOLCHAIN_MARKER);
    let source = format!(
        "schema = 1\nversion = \"{WINDOWS_GNU_LINKER_VERSION}\"\nruntime = \"ucrt\"\ntarget = \"x86_64-pc-windows-gnullvm\"\nsha256 = \"{checksum}\"\n"
    );
    fs::write(&marker, source).map_err(|error| CrossTargetToolchainError::Io {
        path: marker,
        message: error.to_string(),
    })
}

fn promote_staged_bundle(
    staging: &Path,
    final_root: &Path,
    tools_root: &Path,
) -> Result<(), CrossTargetToolchainError> {
    if !final_root.exists() {
        fs::rename(staging, final_root).map_err(|error| CrossTargetToolchainError::Io {
            path: final_root.to_path_buf(),
            message: error.to_string(),
        })?;
        prune_previous_bundles(tools_root, final_root, None);
        return Ok(());
    }

    let tool_name = final_root
        .file_name()
        .map(|name| name.to_string_lossy())
        .unwrap_or_else(|| "tool".into());
    let previous_root = tools_root.join(format!(
        "{tool_name}-previous-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    ));
    fs::rename(final_root, &previous_root).map_err(|error| CrossTargetToolchainError::Io {
        path: final_root.to_path_buf(),
        message: format!("could not preserve the previous toolchain: {error}"),
    })?;
    if let Err(error) = fs::rename(staging, final_root) {
        let restore = fs::rename(&previous_root, final_root);
        let restore_context = restore
            .err()
            .map(|restore| format!("; restoring the previous toolchain also failed: {restore}"))
            .unwrap_or_default();
        return Err(CrossTargetToolchainError::Io {
            path: final_root.to_path_buf(),
            message: format!("could not install the verified toolchain: {error}{restore_context}"),
        });
    }
    prune_previous_bundles(tools_root, final_root, Some(&previous_root));
    Ok(())
}

/// Keep one verified rollback after a successful replacement and prune older
/// copies for this tool only. A failed promotion returns before pruning, so the
/// previous active bundle remains available for rollback.
fn prune_previous_bundles(tools_root: &Path, active_root: &Path, retained: Option<&Path>) {
    let tool_name = active_root
        .file_name()
        .map(|name| name.to_string_lossy())
        .unwrap_or_else(|| "tool".into());
    let prefix = format!("{tool_name}-previous-");
    let Ok(entries) = fs::read_dir(tools_root) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if retained.is_some_and(|retained| retained == path)
            || !entry.file_type().is_ok_and(|kind| kind.is_dir())
            || !entry.file_name().to_string_lossy().starts_with(&prefix)
        {
            continue;
        }
        let _ = fs::remove_dir_all(path);
    }
}

fn extract_archive(archive: &Path, destination: &Path) -> Result<(), CrossTargetToolchainError> {
    #[cfg(target_os = "linux")]
    {
        return crate::archive_extract::extract_tar_xz(
            archive,
            destination,
            crate::archive_extract::TarExtractionPolicy::toolchain(1),
        )
        .map_err(|error| CrossTargetToolchainError::Extract {
            archive: archive.to_path_buf(),
            message: error.to_string(),
        });
    }

    #[cfg(target_os = "windows")]
    {
        let command = format!(
            "Add-Type -AssemblyName System.IO.Compression.FileSystem; [System.IO.Compression.ZipFile]::ExtractToDirectory('{}', '{}')",
            powershell_quote(&archive.to_string_lossy()),
            powershell_quote(&destination.to_string_lossy()),
        );
        let output = crate::managed_process::background_command("powershell")
            .args(["-NoProfile", "-Command"])
            .arg(command)
            .output()
            .map_err(|error| CrossTargetToolchainError::Extract {
                archive: archive.to_path_buf(),
                message: error.to_string(),
            })?;
        if !output.status.success() {
            return Err(CrossTargetToolchainError::Extract {
                archive: archive.to_path_buf(),
                message: String::from_utf8_lossy(&output.stderr).trim().to_owned(),
            });
        }
        return Ok(());
    }

    #[cfg(not(any(target_os = "linux", target_os = "windows")))]
    Err(CrossTargetToolchainError::Extract {
        archive: archive.to_path_buf(),
        message: "Windows GNU linker installation is unsupported on this host".to_owned(),
    })
}

fn flatten_single_root(staging: &Path) -> Result<(), CrossTargetToolchainError> {
    let mut entries = fs::read_dir(staging)
        .map_err(|error| CrossTargetToolchainError::Io {
            path: staging.to_path_buf(),
            message: error.to_string(),
        })?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| CrossTargetToolchainError::Io {
            path: staging.to_path_buf(),
            message: error.to_string(),
        })?;
    if entries.len() == 1 && entries[0].file_type().is_ok_and(|kind| kind.is_dir()) {
        let nested = entries.remove(0).path();
        for entry in fs::read_dir(&nested).map_err(|error| CrossTargetToolchainError::Io {
            path: nested.clone(),
            message: error.to_string(),
        })? {
            let entry = entry.map_err(|error| CrossTargetToolchainError::Io {
                path: nested.clone(),
                message: error.to_string(),
            })?;
            fs::rename(entry.path(), staging.join(entry.file_name())).map_err(|error| {
                CrossTargetToolchainError::Io {
                    path: staging.join(entry.file_name()),
                    message: error.to_string(),
                }
            })?;
        }
        fs::remove_dir(nested).map_err(|error| CrossTargetToolchainError::Io {
            path: staging.to_path_buf(),
            message: error.to_string(),
        })?;
    }
    Ok(())
}

#[cfg(target_os = "windows")]
fn powershell_quote(value: &str) -> String {
    let compatible = if let Some(unc_path) = value.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{unc_path}")
    } else {
        let bytes = value.as_bytes();
        if bytes.len() >= 7
            && value.starts_with(r"\\?\")
            && bytes[4].is_ascii_alphabetic()
            && bytes[5] == b':'
            && matches!(bytes[6], b'\\' | b'/')
        {
            value[4..].to_owned()
        } else {
            value.to_owned()
        }
    };
    compatible.replace('\'', "''")
}

#[derive(Debug)]
pub enum CrossTargetToolchainError {
    UnsupportedHost,
    ManagedTool(ManagedToolError),
    IncompleteArchive { tool: &'static str, path: PathBuf },
    ArchiveTooLarge(u64),
    Download(String),
    Integrity(ManagedToolError),
    Extract { archive: PathBuf, message: String },
    Io { path: PathBuf, message: String },
}

impl std::fmt::Display for CrossTargetToolchainError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::UnsupportedHost => write!(
                formatter,
                "cross-target build tools are available only on x86-64 Linux and Windows hosts"
            ),
            Self::ManagedTool(error) => error.fmt(formatter),
            Self::IncompleteArchive { tool, path } => write!(
                formatter,
                "the downloaded {tool} archive did not contain the expected tool files at '{}'",
                path.display()
            ),
            Self::ArchiveTooLarge(limit) => write!(
                formatter,
                "the cross-target tool archive exceeds the {} GiB safety limit",
                limit / (1024 * 1024 * 1024)
            ),
            Self::Download(message) => write!(
                formatter,
                "could not download the cross-target build tools: {message}"
            ),
            Self::Integrity(error) => error.fmt(formatter),
            Self::Extract { archive, message } => write!(
                formatter,
                "could not extract cross-target tools from '{}': {message}",
                archive.display()
            ),
            Self::Io { path, message } => write!(
                formatter,
                "could not update '{}': {message}",
                path.display()
            ),
        }
    }
}

impl std::error::Error for CrossTargetToolchainError {}

#[cfg(test)]
mod tests {
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    use super::{
        LINUX_GNU_LINKER_VERSION, LINUX_WRAPPER_CONTRACT, LINUX_ZIG_AR_WRAPPER,
        LINUX_ZIG_CC_WRAPPER, configure_runtime_target_linker_env, linux_gnu_linker_installed_in,
    };
    use super::{
        activate_llvm_mingw, is_supported_ucrt_bundle, linux_wrapper_executable_path,
        promote_staged_bundle,
    };
    use std::{env, fs};
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    use std::{ffi::OsStr, process::Command};

    #[test]
    fn linux_gnu_wrapper_command_path_uses_the_host_script_extension() {
        let directory = std::path::Path::new("/vapor-user-data/tools/cross/bin");
        #[cfg(windows)]
        assert_eq!(
            linux_wrapper_executable_path(directory, "zig-ar"),
            directory.join("zig-ar.cmd")
        );
        #[cfg(not(windows))]
        assert_eq!(
            linux_wrapper_executable_path(directory, "zig-ar"),
            directory.join("zig-ar")
        );
    }

    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    fn install_fake_linux_gnu_toolchain(vapor_root: &std::path::Path, checksum: &str) {
        let zig = vapor_root.join("tools/zig");
        let cross = vapor_root.join("tools/cross/bin");
        fs::create_dir_all(&zig).expect("create managed Zig root");
        fs::create_dir_all(&cross).expect("create managed wrapper root");
        let zig_executable = zig.join("zig");
        fs::write(&zig_executable, "managed zig").expect("write managed Zig executable");
        use std::os::unix::fs::PermissionsExt;
        let mut permissions = fs::metadata(&zig_executable)
            .expect("read fake Zig permissions")
            .permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(&zig_executable, permissions).expect("mark fake Zig executable");
        fs::write(
            zig.join("vapor-toolchain.toml"),
            format!(
                "schema = 1\nversion = \"{LINUX_GNU_LINKER_VERSION}\"\ntarget = \"x86_64-unknown-linux-gnu\"\nsha256 = \"{checksum}\"\nwrapper_contract = \"{LINUX_WRAPPER_CONTRACT}\"\n"
            ),
        )
        .expect("write managed Zig identity");
        for (wrapper, content) in [
            (
                cross.join("x86_64-unknown-linux-gnu-zig-cc"),
                LINUX_ZIG_CC_WRAPPER,
            ),
            (cross.join("zig-ar"), LINUX_ZIG_AR_WRAPPER),
        ] {
            fs::write(&wrapper, content).expect("write managed wrapper");
            let mut permissions = fs::metadata(&wrapper)
                .expect("read fake wrapper permissions")
                .permissions();
            permissions.set_mode(0o755);
            fs::set_permissions(&wrapper, permissions).expect("mark fake wrapper executable");
        }
    }

    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    #[test]
    fn native_linux_build_uses_the_pinned_vapor_managed_compiler_linker_and_archiver() {
        let vapor_root = tempfile::tempdir().expect("Vapor root root");
        install_fake_linux_gnu_toolchain(
            vapor_root.path(),
            "70e49664a74374b48b51e6f3fdfbf437f6395d42509050588bd49abe52ba3d00",
        );
        let mut command = Command::new("true");
        command.env(
            "PATH",
            env::join_paths(["/managed/rust/bin", "/usr/bin"]).unwrap(),
        );

        configure_runtime_target_linker_env(
            &mut command,
            vapor_root.path(),
            "x86_64-unknown-linux-gnu",
        )
        .expect("managed native Linux toolchain is configured");

        let expected = [
            (
                "CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_LINKER",
                "x86_64-unknown-linux-gnu-zig-cc",
            ),
            (
                "CC_x86_64_unknown_linux_gnu",
                "x86_64-unknown-linux-gnu-zig-cc",
            ),
            ("AR_x86_64_unknown_linux_gnu", "zig-ar"),
        ];
        for (name, expected) in expected {
            let value = command
                .get_envs()
                .find_map(|(key, value)| (key == OsStr::new(name)).then_some(value).flatten());
            assert_eq!(value, Some(OsStr::new(expected)), "{name} is path-stable");
        }
        let managed_bin = vapor_root.path().join("tools/cross/bin");
        let path = command
            .get_envs()
            .find_map(|(key, value)| (key == OsStr::new("PATH")).then_some(value).flatten())
            .expect("Cargo PATH includes Vapor's managed wrappers");
        let path_entries = env::split_paths(path).collect::<Vec<_>>();
        assert_eq!(
            path_entries,
            vec![managed_bin, "/managed/rust/bin".into(), "/usr/bin".into()]
        );
    }

    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    #[test]
    fn native_linux_build_rejects_a_zig_bundle_with_a_different_archive_identity() {
        let vapor_root = tempfile::tempdir().expect("Vapor root root");
        install_fake_linux_gnu_toolchain(vapor_root.path(), &"0".repeat(64));
        let mut command = Command::new("true");

        assert!(
            configure_runtime_target_linker_env(
                &mut command,
                vapor_root.path(),
                "x86_64-unknown-linux-gnu",
            )
            .is_err()
        );
    }

    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    #[test]
    fn linux_provider_readiness_requires_the_declared_wrapper_contract() {
        let vapor_root = tempfile::tempdir().expect("Vapor root root");
        install_fake_linux_gnu_toolchain(
            vapor_root.path(),
            "70e49664a74374b48b51e6f3fdfbf437f6395d42509050588bd49abe52ba3d00",
        );
        assert!(linux_gnu_linker_installed_in(vapor_root.path()));

        let marker = vapor_root.path().join("tools/zig/vapor-toolchain.toml");
        let marker_text = fs::read_to_string(&marker).expect("read toolchain marker");
        fs::write(
            &marker,
            marker_text.replace(LINUX_WRAPPER_CONTRACT, "obsolete-wrapper-v0"),
        )
        .expect("write stale wrapper contract");
        assert!(!linux_gnu_linker_installed_in(vapor_root.path()));

        fs::write(&marker, marker_text).expect("restore toolchain marker");
        fs::write(
            vapor_root
                .path()
                .join("tools/cross/bin/x86_64-unknown-linux-gnu-zig-cc"),
            "modified wrapper",
        )
        .expect("modify installed wrapper");
        assert!(!linux_gnu_linker_installed_in(vapor_root.path()));
    }

    #[test]
    fn windows_gnu_linker_readiness_requires_all_link_tools_runtime_and_ucrt_marker() {
        let root = env::temp_dir().join(format!(
            "vapor-windows-gnu-toolchain-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("tools/llvm-mingw/bin")).expect("create fake tool directory");
        let bundle = root.join("tools/llvm-mingw");
        assert!(!is_supported_ucrt_bundle(&bundle));
        let suffix = env::consts::EXE_SUFFIX;
        for tool in [
            "x86_64-w64-mingw32-clang",
            "x86_64-w64-mingw32-dlltool",
            "llvm-dlltool",
            "x86_64-w64-mingw32-ar",
        ] {
            fs::write(
                root.join(format!("tools/llvm-mingw/bin/{tool}{suffix}")),
                "tool",
            )
            .expect("write fake cross tool");
            assert!(!is_supported_ucrt_bundle(&bundle));
        }
        fs::create_dir_all(root.join("tools/llvm-mingw/x86_64-w64-mingw32/bin"))
            .expect("create target runtime directory");
        fs::write(
            root.join("tools/llvm-mingw/x86_64-w64-mingw32/bin/libunwind.dll"),
            "runtime",
        )
        .expect("write fake runtime");
        assert!(!is_supported_ucrt_bundle(&bundle));
        fs::write(
            root.join("tools/llvm-mingw/vapor-toolchain.toml"),
            "schema = 1\nversion = \"20260616\"\nruntime = \"ucrt\"\ntarget = \"x86_64-pc-windows-gnullvm\"\n",
        )
        .expect("write the managed target metadata");
        assert!(is_supported_ucrt_bundle(&bundle));
        assert!(!is_supported_ucrt_bundle(&root.join("tools")));

        fs::remove_dir_all(root).expect("remove fake tool directory");
    }

    #[test]
    fn verified_bundle_replaces_old_bundle_without_discarding_it() {
        let root = env::temp_dir().join(format!(
            "vapor-cross-toolchain-swap-{}-{}",
            std::process::id(),
            unique_suffix()
        ));
        let _ = fs::remove_dir_all(&root);
        let tools = root.join("tools");
        let current = tools.join("llvm-mingw");
        let previous_content = current.join("old-toolchain.txt");
        fs::create_dir_all(&current).expect("create the previous toolchain");
        fs::write(&previous_content, "previous").expect("write previous marker");
        let staging = tools.join(".llvm-mingw-staging");
        fs::create_dir_all(&staging).expect("create staged toolchain");
        fs::write(staging.join("new-toolchain.txt"), "verified").expect("write staged marker");

        promote_staged_bundle(&staging, &current, &tools).expect("promote staged toolchain");

        assert!(current.join("new-toolchain.txt").is_file());
        assert!(!current.join("old-toolchain.txt").exists());
        let preserved = fs::read_dir(&tools)
            .expect("read tools directory")
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .find(|path| {
                path.file_name()
                    .is_some_and(|name| name.to_string_lossy().starts_with("llvm-mingw-previous-"))
            })
            .expect("previous bundle is preserved");
        assert!(preserved.join("old-toolchain.txt").is_file());
        fs::remove_dir_all(root).expect("remove test toolchains");
    }

    #[test]
    fn successful_promotion_keeps_only_the_latest_rollback_for_that_tool() {
        let root = env::temp_dir().join(format!(
            "vapor-zig-toolchain-swap-{}-{}",
            std::process::id(),
            unique_suffix()
        ));
        let _ = fs::remove_dir_all(&root);
        let tools = root.join("tools");
        let current = tools.join("zig");
        fs::create_dir_all(&current).expect("create existing Zig toolchain");
        fs::write(current.join("current.txt"), "current").expect("write existing toolchain marker");
        let stale_previous = tools.join("zig-previous-old");
        fs::create_dir_all(&stale_previous).expect("create stale Zig rollback");
        fs::write(stale_previous.join("stale.txt"), "stale").expect("write stale rollback marker");
        let unrelated_previous = tools.join("llvm-mingw-previous-other");
        fs::create_dir_all(&unrelated_previous).expect("create another tool's rollback");
        let staging = tools.join(".zig-staging");
        fs::create_dir_all(&staging).expect("create staged Zig toolchain");
        fs::write(staging.join("new.txt"), "verified").expect("write staged marker");

        promote_staged_bundle(&staging, &current, &tools).expect("promote staged toolchain");

        assert!(current.join("new.txt").is_file());
        assert!(
            !stale_previous.exists(),
            "older Zig rollback should be pruned"
        );
        assert!(
            unrelated_previous.exists(),
            "promotion must preserve rollback copies belonging to another tool"
        );
        let zig_previous = fs::read_dir(&tools)
            .expect("read tools directory")
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .filter(|path| {
                path.file_name()
                    .is_some_and(|name| name.to_string_lossy().starts_with("zig-previous-"))
            })
            .collect::<Vec<_>>();
        assert_eq!(zig_previous.len(), 1, "retain one Zig rollback");
        assert!(zig_previous[0].join("current.txt").is_file());
        fs::remove_dir_all(root).expect("remove test toolchains");
    }

    #[test]
    fn failed_bundle_promotion_restores_the_previous_toolchain() {
        let root = env::temp_dir().join(format!(
            "vapor-cross-toolchain-restore-{}-{}",
            std::process::id(),
            unique_suffix()
        ));
        let _ = fs::remove_dir_all(&root);
        let tools = root.join("tools");
        let current = tools.join("llvm-mingw");
        fs::create_dir_all(&current).expect("create the previous toolchain");
        fs::write(current.join("old-toolchain.txt"), "previous").expect("write old marker");
        let staging = tools.join("missing-staging");

        assert!(promote_staged_bundle(&staging, &current, &tools).is_err());
        assert_eq!(
            fs::read_to_string(current.join("old-toolchain.txt"))
                .expect("previous toolchain is restored"),
            "previous"
        );
        fs::remove_dir_all(root).expect("remove test toolchains");
    }

    #[test]
    fn llvm_mingw_activation_uses_the_shared_verified_tool_lifecycle() {
        let temporary = tempfile::tempdir().expect("create temporary Vapor root");
        let vapor_root = temporary.path();
        let active = vapor_root.join("tools/llvm-mingw");
        fs::create_dir_all(&active).expect("create previous toolchain");
        fs::write(active.join("previous.txt"), "previous")
            .expect("write previous toolchain marker");

        let mut stage = crate::ManagedToolStage::create(vapor_root, "llvm-mingw")
            .expect("create shared provider stage");
        let payload = stage.payload_path();
        fs::create_dir(payload).expect("create staged payload");
        let bin = payload.join("bin");
        fs::create_dir_all(&bin).expect("create staged tools");
        for tool in [
            "x86_64-w64-mingw32-clang",
            "x86_64-w64-mingw32-dlltool",
            "llvm-dlltool",
            "x86_64-w64-mingw32-ar",
        ] {
            fs::write(
                bin.join(format!("{tool}{}", env::consts::EXE_SUFFIX)),
                "managed tool",
            )
            .expect("write staged executable");
        }
        let runtime = payload.join("x86_64-w64-mingw32/bin");
        fs::create_dir_all(&runtime).expect("create staged runtime");
        fs::write(runtime.join("libunwind.dll"), "runtime")
            .expect("write staged runtime dependency");
        fs::write(
            payload.join("vapor-toolchain.toml"),
            "schema = 1\nversion = \"20260616\"\nruntime = \"ucrt\"\ntarget = \"x86_64-pc-windows-gnullvm\"\n",
        )
        .expect("write staged provider marker");

        activate_llvm_mingw(&mut stage).expect("activate validated toolchain");

        assert!(is_supported_ucrt_bundle(&active));
        assert!(!active.join("previous.txt").exists());
    }

    fn unique_suffix() -> u128 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("system clock after UNIX epoch")
            .as_nanos()
    }
}
