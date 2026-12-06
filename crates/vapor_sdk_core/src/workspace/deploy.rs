use std::env;
use std::fs;
use std::path::{Path, PathBuf};

use crate::GlobalOptions;
use crate::toolchain::ToolchainStatus;

use super::cargo::VaporCargo;
use super::error::WorkspaceCommandError;
use super::identity::{WorkspaceIdentity, discover_workspace_identity};
use super::report::WorkspaceDeployReport;

const DEV_ARTIFACT_DIR: &str = "debug";

pub(super) fn workspace_deploy(
    globals: &GlobalOptions,
) -> Result<WorkspaceDeployReport, WorkspaceCommandError> {
    let identity = discover_workspace_identity(globals)?;
    let target = deploy_target(&identity)?;

    let cargo = VaporCargo::new(globals)?;
    let build = cargo.run(&["build", "-p", target.package])?;

    if !build.status.success() {
        return Err(WorkspaceCommandError::BuildFailedBeforeDeploy(build.status));
    }

    let executable_name = executable_name(target.executable);
    let source_executable = built_executable_path(
        &cargo.target_dir,
        cargo.runtime_target,
        &executable_name,
    );
    let deployed_executable = cargo.toolchain.vapor_home.join("bin").join(executable_name);
    let alias_executable = cargo.toolchain.vapor_home.join(alias_name(target.alias));
    let activation_script = cargo.toolchain.vapor_home.join(activation_script_name());

    promote_file(&source_executable, &deployed_executable)?;
    promote_alias(&deployed_executable, &alias_executable)?;
    write_activation_script(&cargo.toolchain, &activation_script)?;

    Ok(WorkspaceDeployReport {
        build,
        source_executable,
        deployed_executable,
        alias_executable,
        activation_script,
    })
}

fn built_executable_path(
    target_dir: &Path,
    runtime_target: &str,
    executable_name: &str,
) -> PathBuf {
    target_dir
        .join(runtime_target)
        .join(DEV_ARTIFACT_DIR)
        .join(executable_name)
}

#[derive(Debug, Clone, Copy)]
struct DeployTarget {
    package: &'static str,
    executable: &'static str,
    alias: &'static str,
}

fn deploy_target(identity: &WorkspaceIdentity) -> Result<DeployTarget, WorkspaceCommandError> {
    match identity.name.as_str() {
        "vapor-cli" => Ok(DeployTarget {
            package: "vapor_cli",
            executable: "vapor",
            alias: "vapor",
        }),
        _ => Err(WorkspaceCommandError::WrongWorkspaceName {
            expected: "vapor-cli".to_owned(),
            actual: identity.name.clone(),
        }),
    }
}

fn promote_file(source: &Path, destination: &Path) -> Result<(), WorkspaceCommandError> {
    if !source.is_file() {
        return Err(WorkspaceCommandError::MissingBuiltExecutable(
            source.to_path_buf(),
        ));
    }

    if let Some(parent) = destination.parent() {
        fs::create_dir_all(parent)?;
    }

    let temporary = temporary_destination(destination)?;
    if temporary.exists() {
        fs::remove_file(&temporary)?;
    }

    fs::copy(source, &temporary)?;

    if destination.exists() {
        fs::remove_file(destination)?;
    }

    fs::rename(temporary, destination)?;
    Ok(())
}

fn temporary_destination(destination: &Path) -> Result<PathBuf, WorkspaceCommandError> {
    let file_name = destination
        .file_name()
        .and_then(|value| value.to_str())
        .ok_or_else(|| WorkspaceCommandError::ExecutableHasNoFileName(destination.to_path_buf()))?;

    Ok(destination.with_file_name(format!("{file_name}.tmp-{}", std::process::id())))
}

fn promote_alias(target: &Path, alias: &Path) -> Result<(), WorkspaceCommandError> {
    if let Some(parent) = alias.parent() {
        fs::create_dir_all(parent)?;
    }

    if fs::symlink_metadata(alias).is_ok() {
        fs::remove_file(alias)?;
    }

    remove_legacy_bin_alias(target, alias)?;
    create_platform_alias(target, alias)
}

fn remove_legacy_bin_alias(target: &Path, alias: &Path) -> Result<(), WorkspaceCommandError> {
    let Some(target_parent) = target.parent() else {
        return Ok(());
    };
    let Some(alias_name) = alias.file_name() else {
        return Ok(());
    };
    let legacy_alias = target_parent.join(alias_name);

    if legacy_alias != alias
        && legacy_alias != target
        && fs::symlink_metadata(&legacy_alias).is_ok()
    {
        fs::remove_file(legacy_alias)?;
    }

    Ok(())
}

#[cfg(windows)]
fn create_platform_alias(target: &Path, alias: &Path) -> Result<(), WorkspaceCommandError> {
    let target_path = relative_alias_target(target, alias)?;
    let target_path = target_path.display().to_string().replace('/', "\\");
    let content = format!("@echo off\r\n\"%~dp0{target_path}\" %*\r\n");
    fs::write(alias, content)?;
    Ok(())
}

#[cfg(not(windows))]
fn create_platform_alias(target: &Path, alias: &Path) -> Result<(), WorkspaceCommandError> {
    let target_path = relative_alias_target(target, alias)?;
    let content = format!(
        "#!/usr/bin/env sh\nSCRIPT_DIR=$(CDPATH= cd -- \"$(dirname -- \"$0\")\" && pwd)\nexec \"$SCRIPT_DIR/{}\" \"$@\"\n",
        target_path.display()
    );
    fs::write(alias, content)?;

    let mut permissions = fs::metadata(alias)?.permissions();
    std::os::unix::fs::PermissionsExt::set_mode(&mut permissions, 0o755);
    fs::set_permissions(alias, permissions)?;
    Ok(())
}

fn relative_alias_target(target: &Path, alias: &Path) -> Result<PathBuf, WorkspaceCommandError> {
    let alias_parent = alias
        .parent()
        .ok_or_else(|| WorkspaceCommandError::ExecutableHasNoFileName(alias.to_path_buf()))?;

    target
        .strip_prefix(alias_parent)
        .map(Path::to_path_buf)
        .map_err(|_| WorkspaceCommandError::ExecutableHasNoFileName(target.to_path_buf()))
}

fn alias_name(stem: &str) -> String {
    if cfg!(windows) {
        format!("{stem}.cmd")
    } else {
        stem.to_owned()
    }
}

fn executable_name(stem: &str) -> String {
    format!("{stem}{}", env::consts::EXE_SUFFIX)
}

fn activation_script_name() -> &'static str {
    if cfg!(windows) {
        "vapor_env.cmd"
    } else {
        "vapor_env.sh"
    }
}

#[cfg(test)]
mod tests {
    use super::{built_executable_path, remove_legacy_bin_alias};
    use std::fs;
    use std::path::Path;

    #[test]
    fn built_executable_path_includes_cargo_target_triple_directory() {
        assert_eq!(
            built_executable_path(
                Path::new("/vapor/targets/linux/project-id"),
                "x86_64-unknown-linux-gnu",
                "vapor",
            ),
            Path::new("/vapor/targets/linux/project-id/x86_64-unknown-linux-gnu/debug/vapor")
        );
    }

    #[test]
    fn alias_cleanup_preserves_the_promoted_executable() {
        let test_root = std::env::temp_dir().join(format!(
            "vapor-sdk-deploy-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("system clock is after unix epoch")
                .as_nanos()
        ));
        let bin_dir = test_root.join("bin");
        fs::create_dir_all(&bin_dir).expect("create test bin directory");
        let executable = bin_dir.join("vapor");
        let alias = test_root.join("vapor");
        fs::write(&executable, b"promoted executable").expect("write test executable");

        remove_legacy_bin_alias(&executable, &alias).expect("clean legacy alias");

        assert_eq!(
            fs::read(&executable).expect("promoted executable must remain"),
            b"promoted executable"
        );
        fs::remove_dir_all(test_root).expect("remove test directory");
    }
}

#[cfg(windows)]
fn write_activation_script(
    toolchain: &ToolchainStatus,
    destination: &Path,
) -> Result<(), WorkspaceCommandError> {
    let content = format!(
        "@echo off\r\nset \"VAPOR_HOME=%~dp0\"\r\nif \"%VAPOR_HOME:~-1%\"==\"\\\" set \"VAPOR_HOME=%VAPOR_HOME:~0,-1%\"\r\nif not defined LOCALAPPDATA set \"LOCALAPPDATA=%USERPROFILE%\\AppData\\Local\"\r\nif not \"%LOCALAPPDATA:~1,2%\"==\":\\\" if not \"%LOCALAPPDATA:~0,2%\"==\"\\\\\" set \"LOCALAPPDATA=%USERPROFILE%\\AppData\\Local\"\r\nif not defined VAPOR_USER_DATA_ROOT set \"VAPOR_USER_DATA_ROOT=%LOCALAPPDATA%\\Vapor\"\r\nset \"VAPOR_USER_DATA_ROOT=%VAPOR_USER_DATA_ROOT:/=\\%\"\r\nif not \"%VAPOR_USER_DATA_ROOT:~1,2%\"==\":\\\" if not \"%VAPOR_USER_DATA_ROOT:~0,2%\"==\"\\\\\" set \"VAPOR_USER_DATA_ROOT=%LOCALAPPDATA%\\Vapor\"\r\nset \"CARGO_HOME=%VAPOR_USER_DATA_ROOT%\\tools\\cargo\\home\"\r\nset \"RUSTUP_HOME=%VAPOR_USER_DATA_ROOT%\\tools\\rustup\\home\"\r\nset \"RUSTUP_TOOLCHAIN={}\"\r\nset \"VAPOR_STEAM_HOME=%VAPOR_USER_DATA_ROOT%\\tools\\steamcmd\"\r\nset \"PATH=%VAPOR_HOME%;%VAPOR_HOME%\\bin;%RUSTUP_HOME%\\toolchains\\{}-{}\\bin;%CARGO_HOME%\\bin;%VAPOR_USER_DATA_ROOT%\\tools\\rustup\\bin;%VAPOR_STEAM_HOME%;%PATH%\"\r\n",
        toolchain.toolchain.identifier(),
        toolchain.toolchain.identifier(),
        toolchain.host_triple
    );
    fs::write(destination, content)?;
    Ok(())
}

#[cfg(not(windows))]
fn write_activation_script(
    toolchain: &ToolchainStatus,
    destination: &Path,
) -> Result<(), WorkspaceCommandError> {
    let content = format!(
        r#"# Source this file from the Vapor app root: . ./vapor_env.sh
VAPOR_HOME=$(CDPATH= cd -- "$(dirname -- "${{BASH_SOURCE:-$0}}")" && pwd)
export VAPOR_HOME
case "${{VAPOR_USER_DATA_ROOT:-}}" in
    /*) ;;
    *)
        case "${{XDG_DATA_HOME:-}}" in
            /*) export VAPOR_USER_DATA_ROOT="$XDG_DATA_HOME/vapor" ;;
            *) export VAPOR_USER_DATA_ROOT="${{HOME:?HOME is required to locate Vapor User Data}}/.local/share/vapor" ;;
        esac
        ;;
esac
export CARGO_HOME="$VAPOR_USER_DATA_ROOT/tools/cargo/home"
export RUSTUP_HOME="$VAPOR_USER_DATA_ROOT/tools/rustup/home"
export RUSTUP_TOOLCHAIN="{}"
export VAPOR_STEAM_HOME="$VAPOR_USER_DATA_ROOT/tools/steamcmd"

vapor_prepend_path() {{
    case ":$PATH:" in
        *":$1:"*) ;;
        *) PATH="$1${{PATH:+:$PATH}}" ;;
    esac
}}

vapor_prepend_path "$VAPOR_STEAM_HOME"
vapor_prepend_path "$VAPOR_USER_DATA_ROOT/tools/rustup/bin"
vapor_prepend_path "$RUSTUP_HOME/toolchains/{}-{}/bin"
vapor_prepend_path "$CARGO_HOME/bin"
vapor_prepend_path "$VAPOR_HOME/bin"
vapor_prepend_path "$VAPOR_HOME"
export PATH
unset -f vapor_prepend_path
"#,
        toolchain.toolchain.identifier(),
        toolchain.toolchain.identifier(),
        toolchain.host_triple
    );
    fs::write(destination, content)?;

    let mut permissions = fs::metadata(destination)?.permissions();
    std::os::unix::fs::PermissionsExt::set_mode(&mut permissions, 0o755);
    fs::set_permissions(destination, permissions)?;
    Ok(())
}
