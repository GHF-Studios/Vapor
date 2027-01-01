use crate::GlobalOptions;
use crate::toolchain::{ToolchainStatus, toolchain_status};
use std::env;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use vapor_core::{
    RustToolchainCommandEnvironment,
    cargo::{lock_cargo_workspace, stable_workspace_project_id, workspace_cargo_target_dir},
};

use super::error::WorkspaceCommandError;
use super::identity::{WorkspaceIdentity, discover_workspace_identity};
use super::report::WorkspaceCargoReport;

#[derive(Debug, Clone)]
pub(super) struct VaporCargo {
    pub(super) toolchain: ToolchainStatus,
    pub(super) target_dir: PathBuf,
    pub(super) identity: WorkspaceIdentity,
    pub(super) runtime_target: &'static str,
    project_id: String,
    cargo_home: PathBuf,
}

impl VaporCargo {
    pub(super) fn new(globals: &GlobalOptions) -> Result<Self, WorkspaceCommandError> {
        let toolchain = checked_toolchain_status()?;
        let identity = discover_workspace_identity(globals)?;
        let cargo_home = toolchain.cargo_home.clone();
        let target = vapor_core::HostTarget::current()
            .map_err(|error| WorkspaceCommandError::UnsupportedHost(error.to_string()))?
            .triple();
        let project_id = stable_workspace_project_id(&identity.id, Path::new("Cargo.toml"))
            .map_err(|error| WorkspaceCommandError::InvalidWorkspaceManifest(error.to_string()))?;
        let target_dir = workspace_cargo_target_dir(
            &toolchain.vapor_root,
            toolchain.host_triple,
            target,
            &project_id,
        )
        .map_err(|error| WorkspaceCommandError::InvalidWorkspaceManifest(error.to_string()))?;

        Ok(Self {
            toolchain,
            identity,
            runtime_target: target,
            project_id,
            cargo_home,
            target_dir,
        })
    }

    pub(super) fn run(&self, args: &[&str]) -> Result<WorkspaceCargoReport, WorkspaceCommandError> {
        let _cache_lock = lock_cargo_workspace(
            &self.toolchain.vapor_root,
            self.toolchain.host_triple,
            &self.project_id,
        )?;
        let mut command =
            vapor_core::managed_process::background_command(&self.toolchain.cargo_path);
        let environment = RustToolchainCommandEnvironment::new(
            &self.toolchain.installation_root,
            &self.toolchain.vapor_root,
            &self.cargo_home,
            &self.toolchain.rustup_home,
            self.toolchain.toolchain.identifier(),
            &self.toolchain.rustc_path,
            self.toolchain
                .cargo_path
                .with_file_name(format!("rustdoc{}", env::consts::EXE_SUFFIX)),
        );
        environment.ensure_temporary_directory()?;
        environment.apply_to(&mut command);
        command
            .args(targeted_cargo_args(args, self.runtime_target))
            .current_dir(&self.identity.workspace_root)
            .env(
                "CARGO_TARGET_DIR",
                vapor_core::managed_process::external_process_path(&self.target_dir),
            )
            .env("PATH", vapor_path_prefix(&self.toolchain)?);

        let status = command.status()?;

        Ok(WorkspaceCargoReport {
            invocation_directory: self.identity.invocation_directory.clone(),
            workspace_root: self.identity.workspace_root.clone(),
            workspace_name: self.identity.name.clone(),
            workspace_id: self.identity.id.clone(),
            working_directory: self.identity.workspace_root.clone(),
            cargo_path: self.toolchain.cargo_path.clone(),
            rustc_path: self.toolchain.rustc_path.clone(),
            cargo_home: self.cargo_home.clone(),
            target_dir: self.target_dir.clone(),
            cargo_args: args.iter().map(|arg| (*arg).to_owned()).collect(),
            status,
        })
    }
}

fn targeted_cargo_args(args: &[&str], runtime_target: &str) -> Vec<String> {
    let Some((subcommand, remaining)) = args.split_first() else {
        return Vec::new();
    };
    let has_target = args
        .iter()
        .any(|argument| *argument == "--target" || argument.starts_with("--target="));
    let needs_target = !matches!(*subcommand, "fmt" | "update") && !has_target;

    let mut targeted_args = Vec::with_capacity(args.len() + if needs_target { 2 } else { 0 });
    targeted_args.push((*subcommand).to_owned());
    if needs_target {
        targeted_args.push("--target".to_owned());
        targeted_args.push(runtime_target.to_owned());
    }
    targeted_args.extend(remaining.iter().map(|argument| (*argument).to_owned()));
    targeted_args
}

fn checked_toolchain_status() -> Result<ToolchainStatus, WorkspaceCommandError> {
    let toolchain = toolchain_status()?;

    if !toolchain.host_supported {
        return Err(WorkspaceCommandError::UnsupportedHost(
            toolchain.host_triple.to_owned(),
        ));
    }

    // Rustup manages toolchain installation and targets, but Cargo and rustc
    // remain usable from Vapor's pinned toolchain when the Rustup executable
    // is absent. Keep workspace commands working without requiring system Rust.
    if !toolchain.cargo_path.is_file() || !toolchain.rustc_path.is_file() {
        return Err(WorkspaceCommandError::ToolchainNotInstalled(
            toolchain.install_state,
        ));
    }

    Ok(toolchain)
}

fn vapor_path_prefix(toolchain: &ToolchainStatus) -> Result<OsString, WorkspaceCommandError> {
    let cargo_bin_dir = toolchain
        .cargo_path
        .parent()
        .ok_or_else(|| WorkspaceCommandError::CargoPathHasNoParent(toolchain.cargo_path.clone()))?;
    let mut paths = vec![cargo_bin_dir.to_path_buf()];

    if let Some(rustup_bin_dir) = toolchain
        .rustup_path
        .as_ref()
        .and_then(|path| path.parent())
    {
        paths.push(rustup_bin_dir.to_path_buf());
    }

    if let Some(existing) = env::var_os("PATH") {
        paths.extend(env::split_paths(&existing));
    }
    for host_tools in host_tool_paths() {
        if !paths.contains(&host_tools) {
            paths.push(host_tools);
        }
    }

    Ok(env::join_paths(paths)?)
}

#[cfg(unix)]
fn host_tool_paths() -> Vec<PathBuf> {
    [
        "/usr/local/sbin",
        "/usr/local/bin",
        "/usr/sbin",
        "/usr/bin",
        "/sbin",
        "/bin",
    ]
    .into_iter()
    .map(PathBuf::from)
    .filter(|path| path.is_dir())
    .collect()
}

#[cfg(not(unix))]
fn host_tool_paths() -> Vec<PathBuf> {
    Vec::new()
}

#[cfg(all(test, unix))]
mod tests {
    use super::{host_tool_paths, targeted_cargo_args};
    use std::path::Path;

    #[test]
    fn target_option_follows_the_cargo_subcommand() {
        assert_eq!(
            targeted_cargo_args(&["test", "--workspace", "--locked"], "host-triple"),
            ["test", "--target", "host-triple", "--workspace", "--locked"]
        );
    }

    #[test]
    fn existing_target_option_is_preserved_without_a_duplicate() {
        assert_eq!(
            targeted_cargo_args(&["check", "--target", "custom-triple"], "host-triple"),
            ["check", "--target", "custom-triple"]
        );
    }

    #[test]
    fn target_is_not_added_to_lockfile_refresh_or_formatting() {
        assert_eq!(
            targeted_cargo_args(&["update", "--workspace", "--offline"], "host-triple"),
            ["update", "--workspace", "--offline"]
        );
        assert_eq!(targeted_cargo_args(&["fmt"], "host-triple"), ["fmt"]);
    }

    #[test]
    fn managed_cargo_path_includes_host_tool_directories() {
        let paths = host_tool_paths();

        for directory in ["/usr/bin", "/bin"] {
            let directory = Path::new(directory);
            if directory.is_dir() {
                assert!(paths.iter().any(|path| path == directory));
            }
        }
    }
}
