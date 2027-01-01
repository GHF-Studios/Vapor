//! Vapor-managed development operations.
//!
//! Development happens against external authored source while build outputs
//! and managed tooling belong operationally to the active Vapor Installation.

use crate::{
    ManagedToolchain, OperationContext, OperationPhase, Progress, ToolchainError,
    VaporInstallation, VaporProject, VaporSuperworkspace, VaporWorkspace,
    install_ecosystem_bootstrap, reconcile_existing_development_environment,
    resolve_source_context,
};
use serde::Deserialize;
use std::env;
use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::ExitStatus;
#[cfg(windows)]
use std::process::Stdio;

const DEV_PROFILE_DIR: &str = "debug";
const BIN_DIR: &str = "bin";
const CLIENT_SOURCE_MANIFEST_FILE_NAME: &str = "Source.vapor.toml";
const CLIENT_WORKSPACE_REPOSITORY: &str = "sources/Vapor-Client/Vapor";
const CLIENT_WORKSPACE_ORGANIZATION: &str = "ghf-studios";
const CLIENT_WORKSPACE_NAME: &str = "vapor";
const LOCAL_DEPLOYMENT_AUTHORITY_ENV: &str = "VAPOR_LOCAL_DEPLOYMENT_AUTHORITY";

const DISTRIBUTION_BINARIES: &[&str] = &[
    "vapor",
    "vapor-installer",
    "vapor-entrypoint",
    "vapor-gui",
    "vapor-launcher",
    "vapor-studio",
    "vapor-ide",
    "vapor-installer-gui",
    "vapor-ide-host",
    "vapor-client-service",
    "vapor-steam-provider",
    "vapor-linux-cc",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DevelopmentOperation {
    Fmt,
    Check,
    Build,
    Test,
    Clean,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DevelopmentBuildProfile {
    Debug,
    Release,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CargoLockPolicy {
    AllowUpdates,
    RequireLocked,
}

fn managed_build_arguments<'a>(
    runtime_target: &'a str,
    profile: DevelopmentBuildProfile,
    lock_policy: CargoLockPolicy,
) -> Vec<&'a str> {
    let mut arguments = vec!["build", "--workspace", "--target", runtime_target];
    if profile == DevelopmentBuildProfile::Release {
        arguments.push("--release");
    }
    if lock_policy == CargoLockPolicy::RequireLocked {
        arguments.push("--locked");
    }
    arguments
}

impl DevelopmentOperation {
    fn cargo_subcommand(self) -> &'static str {
        match self {
            Self::Fmt => "fmt",
            Self::Check => "check",
            Self::Build => "build",
            Self::Test => "test",
            Self::Clean => "clean",
        }
    }
}

impl fmt::Display for DevelopmentOperation {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.cargo_subcommand())
    }
}

#[derive(Debug, Clone)]
pub struct BuiltBinary {
    pub name: String,
    pub source: PathBuf,
}

#[derive(Debug, Clone)]
pub struct EcosystemBuildReport {
    pub installation_root: PathBuf,
    pub data_root: PathBuf,
    pub binaries: Vec<BuiltBinary>,
    pub launch_script: PathBuf,
    pub activation_script: PathBuf,
    pub toolchain_metadata: PathBuf,
    // Keep Cargo targets protected while consumers promote the reported
    // binaries into the active App Instance.
    _cache_locks: Vec<std::sync::Arc<crate::cargo::CargoWorkspaceLock>>,
}

#[derive(Debug, Clone)]
pub struct DeployedBinary {
    pub name: String,
    pub source: PathBuf,
    pub destination: PathBuf,
}

#[derive(Debug, Clone)]
pub struct EcosystemDeploymentReport {
    pub installation_root: PathBuf,
    pub binaries: Vec<DeployedBinary>,
    pub launch_script: PathBuf,
    pub activation_script: PathBuf,
}

#[derive(Debug, Clone)]
pub struct LocalDeploymentAuthority {
    pub executable: PathBuf,
    pub installation_root: PathBuf,
    pub vapor_root: PathBuf,
}

#[derive(Debug, Clone)]
pub enum LocalClientDeploymentOutcome {
    AuthorityDelegated {
        executable: PathBuf,
        installation_root: PathBuf,
        completion_log: Option<PathBuf>,
    },
    Deployed {
        report: EcosystemDeploymentReport,
        source_bootstrap: PathBuf,
        synchronization_warning: Option<String>,
    },
}

/// Deploy the active Vapor Client workspace into the local Vapor App Instance.
///
/// The first invocation builds a source authority in Vapor's managed cache,
/// promotes it to a temporary executable inside Vapor Home, and delegates the
/// promotion. On Windows, an external coordinator waits for this CLI to exit
/// before running the authority, because the CLI executable is one of the files
/// being replaced. Cargo output is never used as a live executable path.
pub fn deploy_client_locally() -> Result<LocalClientDeploymentOutcome, DevelopmentError> {
    let workspace = client_workspace()?;

    if !local_deployment_authority_active()? {
        let authority = build_workspace_deployment_authority(&workspace)?;
        let completion_log = run_workspace_deployment_authority(&workspace, &authority)?;
        let deployed_executable = authority
            .installation_root
            .join(BIN_DIR)
            .join(current_host_target()?)
            .join(executable_name("vapor"));
        return Ok(LocalClientDeploymentOutcome::AuthorityDelegated {
            executable: deployed_executable,
            installation_root: authority.installation_root,
            completion_log,
        });
    }

    let installation = VaporInstallation::discover()
        .map_err(|error| DevelopmentError::Workspace(error.to_string()))?;
    let authority_executable = env::current_exe().map_err(DevelopmentError::CurrentExecutable)?;
    let report = deploy_workspace_from_authority(&workspace, &authority_executable)?;
    let source_bootstrap = install_ecosystem_bootstrap(&installation, &workspace.root)
        .map_err(|error| DevelopmentError::Workspace(error.to_string()))?;
    let synchronization_warning = reconcile_existing_development_environment(&workspace.root)
        .err()
        .map(|error| error.to_string());

    Ok(LocalClientDeploymentOutcome::Deployed {
        report,
        source_bootstrap,
        synchronization_warning,
    })
}

fn client_workspace() -> Result<VaporWorkspace, DevelopmentError> {
    // An explicitly opened source is the user's current work context. Prefer
    // it over a Superworkspace marker found beside the installed app, which
    // may describe an older layout or a different checkout.
    if let Ok(installation) = VaporInstallation::discover()
        && let Ok(source) = resolve_source_context(&installation, None)
        && let Ok(Some(workspace)) = client_workspace_candidate(&source.root)
    {
        return Ok(workspace);
    }

    if let Ok(workspace) = VaporWorkspace::discover()
        && is_vapor_client_workspace(&workspace)
    {
        return Ok(workspace);
    }

    let superworkspace = first_party_superworkspace()?;
    let root = superworkspace
        .repositories
        .iter()
        .find(|repository| repository.name == CLIENT_WORKSPACE_REPOSITORY)
        .map(|repository| repository.root.clone())
        .ok_or_else(|| {
            DevelopmentError::Workspace(format!(
                "first-party Vapor source `{CLIENT_WORKSPACE_REPOSITORY}` is not present in Superworkspace `{}`",
                superworkspace.root.display()
            ))
        })?;

    VaporWorkspace::load(&root).map_err(|error| {
        DevelopmentError::Workspace(format!(
            "failed to load first-party Vapor Client Workspace `{}`: {error}",
            root.display()
        ))
    })
}

fn client_workspace_candidate(root: &Path) -> Result<Option<VaporWorkspace>, DevelopmentError> {
    let workspace = VaporWorkspace::load(root)
        .map_err(|error| DevelopmentError::Workspace(error.to_string()))?;
    Ok(is_vapor_client_workspace(&workspace).then_some(workspace))
}

fn is_vapor_client_workspace(workspace: &VaporWorkspace) -> bool {
    workspace.manifest.workspace.organization == CLIENT_WORKSPACE_ORGANIZATION
        && workspace.manifest.workspace.name == CLIENT_WORKSPACE_NAME
}

fn first_party_superworkspace() -> Result<VaporSuperworkspace, DevelopmentError> {
    let installation = VaporInstallation::discover()
        .map_err(|error| DevelopmentError::Workspace(error.to_string()))?;

    // The launcher runs CLI commands from the installed app directory, which
    // may itself contain a Superworkspace marker but not the source checkouts.
    // Prefer the selected root's canonical `sources/` tree so local deploy
    // remains independent of the launcher's working directory.
    let canonical_sources = installation.vapor_root().join("sources");
    if canonical_sources.is_dir()
        && let Ok(superworkspace) = VaporSuperworkspace::discover_from(&canonical_sources)
        && superworkspace
            .repositories
            .iter()
            .any(|repository| repository.name == CLIENT_WORKSPACE_REPOSITORY)
    {
        return Ok(superworkspace);
    }

    let source = resolve_source_context(&installation, None)
        .map_err(|error| DevelopmentError::Workspace(error.to_string()))?;
    if let Ok(superworkspace) = VaporSuperworkspace::discover_from(&source.root)
        && superworkspace
            .repositories
            .iter()
            .any(|repository| repository.name == CLIENT_WORKSPACE_REPOSITORY)
    {
        return Ok(superworkspace);
    }

    if let Ok(current_directory) = env::current_dir()
        && let Ok(superworkspace) = VaporSuperworkspace::discover_from(&current_directory)
        && superworkspace
            .repositories
            .iter()
            .any(|repository| repository.name == CLIENT_WORKSPACE_REPOSITORY)
    {
        return Ok(superworkspace);
    }

    Err(DevelopmentError::Workspace(format!(
        "Vapor Client source `{CLIENT_WORKSPACE_REPOSITORY}` is not registered under the selected Vapor root or active source context"
    )))
}

pub fn run_workspace_operation(
    workspace: &VaporWorkspace,
    operation: DevelopmentOperation,
) -> Result<(), DevelopmentError> {
    run_workspace_operation_inner(workspace, operation, None)
}

/// Run one workspace operation while reporting resolution and per-project
/// progress through the shared frontend operation context.
pub fn run_workspace_operation_with_context(
    workspace: &VaporWorkspace,
    operation: DevelopmentOperation,
    context: &OperationContext,
) -> Result<(), DevelopmentError> {
    run_workspace_operation_inner(workspace, operation, Some(context))
}

fn run_workspace_operation_inner(
    workspace: &VaporWorkspace,
    operation: DevelopmentOperation,
    context: Option<&OperationContext>,
) -> Result<(), DevelopmentError> {
    let toolchain =
        ManagedToolchain::for_workspace(workspace).map_err(DevelopmentError::Toolchain)?;

    let total = workspace.projects.len() as u64;
    for (index, project) in workspace.projects.iter().enumerate() {
        if let Some(context) = context {
            context.set_phase(OperationPhase::Building);
        }
        run_project_operation(&toolchain, project, operation)?;
        if let Some(context) = context {
            context.report_progress(Progress {
                completed: index as u64 + 1,
                total: Some(total),
                unit: "projects".to_owned(),
                message: None,
            });
        }
    }

    Ok(())
}

/// Run one Vapor-managed development operation for the workspace containing
/// `workspace_root`. GUI and CLI callers use the same implementation; callers
/// that have an explicit project selection should pass that root instead of
/// changing process-wide current-directory state.
pub fn run_workspace_operation_at(
    workspace_root: &Path,
    operation: DevelopmentOperation,
) -> Result<VaporWorkspace, DevelopmentError> {
    let workspace = VaporWorkspace::discover_from(workspace_root)
        .map_err(|error| DevelopmentError::Workspace(error.to_string()))?;
    run_workspace_operation(&workspace, operation)?;
    Ok(workspace)
}

/// Context-reporting form of [`run_workspace_operation_at`].
pub fn run_workspace_operation_at_with_context(
    workspace_root: &Path,
    operation: DevelopmentOperation,
    context: &OperationContext,
) -> Result<VaporWorkspace, DevelopmentError> {
    context.set_phase(OperationPhase::Resolving);
    let workspace = VaporWorkspace::discover_from(workspace_root)
        .map_err(|error| DevelopmentError::Workspace(error.to_string()))?;
    context.set_phase(OperationPhase::Building);
    run_workspace_operation_with_context(&workspace, operation, context)?;
    Ok(workspace)
}

/// Build the distributable Vapor command surfaces without choosing a
/// deployment target.
///
/// Build output belongs to Installation-managed development state. The
/// resulting binaries may subsequently be deployed locally or consumed by the
/// independent Vapor release packager.
///
/// This operation deliberately does not promote the binaries into
/// `<installation>/bin`.
pub fn build_workspace_deployment_inputs(
    workspace: &VaporWorkspace,
) -> Result<EcosystemBuildReport, DevelopmentError> {
    build_workspace_deployment_inputs_with_authority(workspace, None)
}

fn build_workspace_deployment_inputs_with_authority(
    workspace: &VaporWorkspace,
    authority_executable: Option<&Path>,
) -> Result<EcosystemBuildReport, DevelopmentError> {
    let toolchain =
        ManagedToolchain::for_workspace(workspace).map_err(DevelopmentError::Toolchain)?;

    let toolchain_metadata = toolchain
        .persist_installation_metadata()
        .map_err(DevelopmentError::Toolchain)?;

    let installation_root = toolchain.vapor_home.clone();
    let data_root = toolchain.data_root.clone();

    let mut binaries = Vec::new();
    let projects = deployment_projects(workspace);
    let cache_locks = projects
        .iter()
        .map(|project| {
            crate::cargo::lock_cargo_workspace(
                &toolchain.data_root,
                toolchain.host_triple,
                &project.cargo_target_id,
            )
            .map_err(|source| DevelopmentError::Io {
                path: crate::VaporRootLayout::from_root(toolchain.data_root.clone()).build_locks(),
                source,
            })
        })
        .map(|lock| lock.map(std::sync::Arc::new))
        .collect::<Result<Vec<_>, _>>()?;

    for &binary in DISTRIBUTION_BINARIES {
        let source = if binary == "vapor" {
            match authority_executable {
                Some(authority) => {
                    if !authority.is_file() {
                        return Err(DevelopmentError::MissingBuiltExecutable {
                            binary: binary.to_owned(),
                            path: authority.to_path_buf(),
                        });
                    }
                    authority.to_path_buf()
                }
                None => build_distribution_binary(&toolchain, &projects, binary)?,
            }
        } else {
            build_distribution_binary(&toolchain, &projects, binary)?
        };

        binaries.push(BuiltBinary {
            name: binary.to_owned(),
            source,
        });
    }

    let launch_script = client_launch_script(workspace)?;
    let activation_script = write_activation_script(&installation_root, &toolchain)?;

    Ok(EcosystemBuildReport {
        installation_root,
        data_root,
        binaries,
        launch_script,
        activation_script,
        toolchain_metadata,
        _cache_locks: cache_locks,
    })
}

/// Build the current Vapor command surfaces and promote them into the active
/// local Vapor App Instance.
pub fn deploy_workspace(
    workspace: &VaporWorkspace,
) -> Result<EcosystemDeploymentReport, DevelopmentError> {
    let build = build_workspace_deployment_inputs(workspace)?;
    promote_workspace_build(build)
}

pub fn deploy_workspace_from_authority(
    workspace: &VaporWorkspace,
    authority_executable: &Path,
) -> Result<EcosystemDeploymentReport, DevelopmentError> {
    let build =
        build_workspace_deployment_inputs_with_authority(workspace, Some(authority_executable))?;
    promote_workspace_build(build)
}

fn promote_workspace_build(
    build: EcosystemBuildReport,
) -> Result<EcosystemDeploymentReport, DevelopmentError> {
    let bin_root = build
        .installation_root
        .join(BIN_DIR)
        .join(current_host_target()?);

    fs::create_dir_all(&bin_root).map_err(|source| DevelopmentError::Io {
        path: bin_root.clone(),
        source,
    })?;

    let mut binaries = Vec::new();

    for binary in &build.binaries {
        let destination = bin_root.join(executable_name(&binary.name));

        promote_file(&binary.source, &destination)?;

        binaries.push(DeployedBinary {
            name: binary.name.clone(),
            source: binary.source.clone(),
            destination,
        });
    }

    // Remove retired executables so the app root contains only current launch surfaces.
    for legacy in [
        "vapor-devtools",
        "vapor-studio-service",
        "vapor-monitor",
        "vapor-profile",
    ] {
        let path = bin_root.join(executable_name(legacy));
        if path.is_file() {
            fs::remove_file(&path).map_err(|source| DevelopmentError::Io { path, source })?;
        }
    }

    let launch_script =
        build
            .installation_root
            .join(BIN_DIR)
            .join(build.launch_script.file_name().ok_or_else(|| {
                DevelopmentError::InvalidDeploymentPath {
                    path: build.launch_script.clone(),
                }
            })?);
    promote_file(&build.launch_script, &launch_script)?;

    crate::standalone_manifests::advance_local_instance_receipt(&build.installation_root)
        .map_err(DevelopmentError::Workspace)?;

    Ok(EcosystemDeploymentReport {
        installation_root: build.installation_root,
        binaries,
        launch_script,
        activation_script: build.activation_script,
    })
}

pub fn development_target_dir(toolchain: &ManagedToolchain, project: &VaporProject) -> PathBuf {
    crate::cargo::workspace_cargo_target_dir(
        &toolchain.data_root,
        toolchain.host_triple,
        toolchain.build_target,
        &project.cargo_target_id,
    )
    .expect("workspace identity and managed target form a safe Vapor build-cache path")
}

fn run_project_operation(
    toolchain: &ManagedToolchain,
    project: &VaporProject,
    operation: DevelopmentOperation,
) -> Result<(), DevelopmentError> {
    run_project_operation_for_target(
        toolchain,
        project,
        operation,
        toolchain.build_target,
        DevelopmentBuildProfile::Debug,
        CargoLockPolicy::AllowUpdates,
    )
}

/// Build every project in one resolved workspace using the supplied managed
/// toolchain, runtime target, and Cargo profile. Snapshot bootstrap uses this
/// same path for local Developer setup and ephemeral CI.
pub(crate) fn run_workspace_snapshot_build(
    workspace: &VaporWorkspace,
    toolchain: &ManagedToolchain,
    runtime_target: &str,
    profile: DevelopmentBuildProfile,
) -> Result<(), DevelopmentError> {
    crate::target::validate_runtime_target(runtime_target).map_err(DevelopmentError::Workspace)?;
    if !toolchain.is_installed() {
        return Err(DevelopmentError::Workspace(
            "the Vapor-managed Rust toolchain is not installed".to_owned(),
        ));
    }
    if !toolchain.target_is_installed(runtime_target) {
        return Err(DevelopmentError::Workspace(format!(
            "runtime target `{runtime_target}` is not installed in Vapor's pinned toolchain"
        )));
    }
    for project in &workspace.projects {
        run_project_operation_for_target(
            toolchain,
            project,
            DevelopmentOperation::Build,
            runtime_target,
            profile,
            CargoLockPolicy::RequireLocked,
        )?;
    }
    Ok(())
}

fn development_target_dir_for_target(
    toolchain: &ManagedToolchain,
    project: &VaporProject,
    runtime_target: &str,
) -> PathBuf {
    crate::cargo::workspace_cargo_target_dir(
        &toolchain.data_root,
        toolchain.host_triple,
        runtime_target,
        &project.cargo_target_id,
    )
    .expect("workspace identity and managed target form a safe Vapor build-cache path")
}

fn run_project_operation_for_target(
    toolchain: &ManagedToolchain,
    project: &VaporProject,
    operation: DevelopmentOperation,
    runtime_target: &str,
    profile: DevelopmentBuildProfile,
    lock_policy: CargoLockPolicy,
) -> Result<(), DevelopmentError> {
    let target_dir = development_target_dir_for_target(toolchain, project, runtime_target);
    let _cache_lock = crate::cargo::lock_cargo_workspace(
        &toolchain.data_root,
        toolchain.host_triple,
        &project.cargo_target_id,
    )
    .map_err(|source| DevelopmentError::Io {
        path: crate::VaporRootLayout::from_root(toolchain.data_root.clone()).build_locks(),
        source,
    })?;

    // Development targets are Vapor-owned disposable state. Clean them
    // directly rather than asking Cargo to infer a target directory from the
    // authored Workspace. This is both cheaper and exactly matches `vapor run`.
    if operation == DevelopmentOperation::Clean {
        return match fs::remove_dir_all(&target_dir) {
            Ok(()) => Ok(()),
            Err(source) if source.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(source) => Err(DevelopmentError::Io {
                path: target_dir,
                source,
            }),
        };
    }

    let mut command = toolchain
        .cargo_command()
        .map_err(DevelopmentError::Toolchain)?;
    if operation == DevelopmentOperation::Fmt {
        command.arg(operation.cargo_subcommand());
        command.arg("--all");
    } else {
        if operation == DevelopmentOperation::Build {
            command.args(managed_build_arguments(
                runtime_target,
                profile,
                lock_policy,
            ));
        } else {
            command
                .arg(operation.cargo_subcommand())
                .arg("--workspace")
                .arg("--target")
                .arg(runtime_target);
        }
        crate::cross_target_toolchain::configure_runtime_target_linker_env(
            &mut command,
            &toolchain.data_root,
            runtime_target,
        )
        .map_err(|error| DevelopmentError::CrossToolchain(error.to_string()))?;
    }
    let status = command
        .arg("--manifest-path")
        .arg("Cargo.toml")
        .env("CARGO_TARGET_DIR", target_dir)
        .current_dir(&project.root)
        .status()
        .map_err(|source| DevelopmentError::CargoStart {
            project: project.name.clone(),
            operation,
            source,
        })?;

    if !status.success() {
        return Err(DevelopmentError::CargoFailed {
            project: project.name.clone(),
            operation,
            status,
        });
    }

    Ok(())
}

fn deployment_projects(workspace: &VaporWorkspace) -> Vec<VaporProject> {
    // First-party executables are split across the Client checkout's sibling
    // workspaces (CLI, GUI, Installer, Studio, and the Steam entrypoint). The
    // selected workspace is usually the `Vapor` subdirectory, so filtering to
    // that directory omits the actual `vapor` binary and makes local deploy
    // fail. Resolve the owning Client root and include only projects beneath
    // it; this still excludes duplicate or unrelated checkouts elsewhere in
    // the superworkspace.
    let client_root = workspace
        .root
        .ancestors()
        .find(|root| root.join(CLIENT_SOURCE_MANIFEST_FILE_NAME).is_file());
    let owning_root = client_root.as_deref().unwrap_or(&workspace.root);

    let mut projects = VaporSuperworkspace::discover_from(&workspace.root)
        .map(|superworkspace| {
            superworkspace
                .projects
                .into_iter()
                // A user's checkout directory may sit beside older or
                // experimental copies of the same repositories. Deployment
                // must resolve binaries from the selected Client checkout,
                // not from sibling Superworkspace entries.
                .filter(|project| project.project.root.starts_with(owning_root))
                .map(|project| project.project)
                .collect::<Vec<_>>()
        })
        .unwrap_or_else(|_| workspace.projects.clone());

    projects.sort_by(|left, right| left.cargo_manifest_path.cmp(&right.cargo_manifest_path));
    projects.dedup_by(|left, right| left.cargo_manifest_path == right.cargo_manifest_path);
    projects
}

fn client_launch_script(workspace: &VaporWorkspace) -> Result<PathBuf, DevelopmentError> {
    let client_root = workspace
        .root
        .ancestors()
        .find(|root| root.join(CLIENT_SOURCE_MANIFEST_FILE_NAME).is_file())
        .ok_or_else(|| DevelopmentError::ClientDistributionNotFound {
            start: workspace.root.clone(),
        })?;

    let relative = if cfg!(windows) {
        Path::new("resources/vapor/shell-scripts/windows/vapor-launch.cmd")
    } else {
        Path::new("resources/vapor/shell-scripts/linux/vapor-launch.sh")
    };
    let path = client_root.join(relative);

    if !path.is_file() {
        return Err(DevelopmentError::MissingLaunchScript { path });
    }

    Ok(path)
}

#[derive(Debug, Clone)]
struct BinaryTarget {
    project: VaporProject,
    package: String,
}

fn find_binary_target(
    toolchain: &ManagedToolchain,
    projects: &[VaporProject],
    binary: &str,
) -> Result<BinaryTarget, DevelopmentError> {
    let mut matches = Vec::new();

    for project in projects {
        let metadata = cargo_metadata(toolchain, project)?;

        for package in metadata.packages {
            if package
                .targets
                .iter()
                .any(|target| target.name == binary && target.kind.iter().any(|kind| kind == "bin"))
            {
                matches.push(BinaryTarget {
                    project: project.clone(),
                    package: package.name,
                });
            }
        }
    }

    match matches.len() {
        0 => Err(DevelopmentError::BinaryTargetNotFound {
            binary: binary.to_owned(),
        }),

        1 => Ok(matches.remove(0)),

        _ => Err(DevelopmentError::BinaryTargetAmbiguous {
            binary: binary.to_owned(),
            matches: matches
                .into_iter()
                .map(|target| format!("{}/{}", target.project.name, target.package,))
                .collect(),
        }),
    }
}

fn build_distribution_binary(
    toolchain: &ManagedToolchain,
    projects: &[VaporProject],
    binary: &str,
) -> Result<PathBuf, DevelopmentError> {
    let target = find_binary_target(toolchain, projects, binary)?;

    build_binary(toolchain, &target, binary)?;

    let source = development_target_dir(toolchain, &target.project)
        .join(toolchain.build_target)
        .join(DEV_PROFILE_DIR)
        .join(executable_name(binary));

    if !source.is_file() {
        return Err(DevelopmentError::MissingBuiltExecutable {
            binary: binary.to_owned(),
            path: source,
        });
    }

    Ok(source)
}

pub fn build_workspace_deployment_authority(
    workspace: &VaporWorkspace,
) -> Result<LocalDeploymentAuthority, DevelopmentError> {
    let toolchain =
        ManagedToolchain::for_workspace(workspace).map_err(DevelopmentError::Toolchain)?;

    let projects = deployment_projects(workspace);
    let compiler_wrapper_target = find_binary_target(&toolchain, &projects, "vapor-cc")?;
    let _compiler_wrapper_lock = crate::cargo::lock_cargo_workspace(
        &toolchain.data_root,
        toolchain.host_triple,
        &compiler_wrapper_target.project.cargo_target_id,
    )
    .map_err(|source| DevelopmentError::Io {
        path: crate::VaporRootLayout::from_root(toolchain.data_root.clone()).build_locks(),
        source,
    })?;
    build_binary(&toolchain, &compiler_wrapper_target, "vapor-cc")?;
    let compiler_wrapper_output =
        development_target_dir(&toolchain, &compiler_wrapper_target.project)
            .join(toolchain.build_target)
            .join(DEV_PROFILE_DIR)
            .join(executable_name("vapor-cc"));
    let compiler_wrapper = toolchain
        .vapor_home
        .join("tools/cc-wrapper")
        .join(current_host_target()?)
        .join(executable_name("vapor-cc"));
    promote_file(&compiler_wrapper_output, &compiler_wrapper)?;
    if cfg!(windows) {
        let runtime = toolchain
            .vapor_home
            .join("tools/llvm-mingw/bin/libunwind.dll");
        if !runtime.is_file() {
            return Err(DevelopmentError::CrossToolchain(format!(
                "managed compiler runtime is missing: {}",
                runtime.display()
            )));
        }
        promote_file(&runtime, &compiler_wrapper.with_file_name("libunwind.dll"))?;
    }
    drop(_compiler_wrapper_lock);

    let vapor_target = find_binary_target(&toolchain, &projects, "vapor")?;
    let _vapor_target_lock = crate::cargo::lock_cargo_workspace(
        &toolchain.data_root,
        toolchain.host_triple,
        &vapor_target.project.cargo_target_id,
    )
    .map_err(|source| DevelopmentError::Io {
        path: crate::VaporRootLayout::from_root(toolchain.data_root.clone()).build_locks(),
        source,
    })?;
    build_binary(&toolchain, &vapor_target, "vapor")?;
    let build_output = development_target_dir(&toolchain, &vapor_target.project)
        .join(toolchain.build_target)
        .join(DEV_PROFILE_DIR)
        .join(executable_name("vapor"));
    let executable = toolchain
        .vapor_home
        .join(BIN_DIR)
        .join(toolchain.build_target)
        .join(format!(
            "vapor-deploy-authority-{}{}",
            std::process::id(),
            env::consts::EXE_SUFFIX
        ));
    promote_file(&build_output, &executable)?;

    Ok(LocalDeploymentAuthority {
        executable,
        installation_root: toolchain.vapor_home,
        vapor_root: toolchain.data_root,
    })
}

pub fn local_deployment_authority_active() -> Result<bool, DevelopmentError> {
    let Some(expected) = env::var_os(LOCAL_DEPLOYMENT_AUTHORITY_ENV) else {
        return Ok(false);
    };

    let expected_path = PathBuf::from(expected);
    let expected = fs::canonicalize(&expected_path).map_err(|source| DevelopmentError::Io {
        path: expected_path,
        source,
    })?;

    let current_path = env::current_exe().map_err(DevelopmentError::CurrentExecutable)?;
    let current = fs::canonicalize(&current_path).map_err(|source| DevelopmentError::Io {
        path: current_path,
        source,
    })?;

    if current != expected {
        return Err(DevelopmentError::DeploymentAuthorityMismatch { expected, current });
    }

    Ok(true)
}

pub fn run_workspace_deployment_authority(
    workspace: &VaporWorkspace,
    authority: &LocalDeploymentAuthority,
) -> Result<Option<PathBuf>, DevelopmentError> {
    let canonical_authority =
        fs::canonicalize(&authority.executable).map_err(|source| DevelopmentError::Io {
            path: authority.executable.clone(),
            source,
        })?;

    #[cfg(windows)]
    {
        return schedule_windows_local_deployment(workspace, authority, &canonical_authority)
            .map(Some);
    }

    #[cfg(not(windows))]
    {
        let mut command = crate::managed_process::background_command(&canonical_authority);
        command
            .args(["client", "deploy", "local"])
            .current_dir(&workspace.root)
            .env(crate::VAPOR_INSTALL_ROOT_ENV, &authority.installation_root)
            .env(LOCAL_DEPLOYMENT_AUTHORITY_ENV, &canonical_authority);

        #[cfg(target_os = "linux")]
        {
            // The authority is a source-built CLI staged beside the installed
            // app's native runtime libraries. Unlike the installed launcher,
            // it does not inherit Steam's library search path automatically.
            // Preserve any caller-provided loader path after the app-owned
            // directory so the authority resolves the same native runtime.
            let mut library_paths = vec![
                authority
                    .installation_root
                    .join(BIN_DIR)
                    .join(current_host_target()?),
            ];
            if let Some(existing) = env::var_os("LD_LIBRARY_PATH") {
                library_paths.extend(env::split_paths(&existing));
            }
            let library_path = env::join_paths(library_paths).map_err(|error| {
                DevelopmentError::Workspace(format!(
                    "could not prepare local deployment authority library path: {error}"
                ))
            })?;
            command.env("LD_LIBRARY_PATH", library_path);
        }

        let output = command.output();
        let cleanup = fs::remove_file(&canonical_authority);
        let output = output.map_err(|source| DevelopmentError::DeploymentAuthorityStart {
            executable: canonical_authority.clone(),
            source,
        })?;
        cleanup.map_err(|source| DevelopmentError::Io {
            path: canonical_authority.clone(),
            source,
        })?;

        if output.status.success() {
            Ok(None)
        } else {
            let diagnostic = String::from_utf8_lossy(&output.stderr).trim().to_owned();
            let diagnostic = if diagnostic.is_empty() {
                String::from_utf8_lossy(&output.stdout).trim().to_owned()
            } else {
                diagnostic
            };
            Err(DevelopmentError::DeploymentAuthorityFailed {
                executable: canonical_authority,
                status: output.status,
                diagnostic,
            })
        }
    }
}

#[cfg(windows)]
fn schedule_windows_local_deployment(
    workspace: &VaporWorkspace,
    authority: &LocalDeploymentAuthority,
    canonical_authority: &Path,
) -> Result<PathBuf, DevelopmentError> {
    use std::fs::OpenOptions;
    use std::io::Write;

    let process_id = std::process::id();
    let (script_path, log_path) = local_deployment_handoff_paths(&authority.vapor_root, process_id);
    let handoff_root = script_path
        .parent()
        .expect("handoff script path has a parent")
        .to_path_buf();
    let log_root = log_path
        .parent()
        .expect("handoff log path has a parent")
        .to_path_buf();
    fs::create_dir_all(&handoff_root).map_err(|source| DevelopmentError::Io {
        path: handoff_root.clone(),
        source,
    })?;
    fs::create_dir_all(&log_root).map_err(|source| DevelopmentError::Io {
        path: log_root.clone(),
        source,
    })?;

    let mut script_file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&script_path)
        .map_err(|source| DevelopmentError::Io {
            path: script_path.clone(),
            source,
        })?;
    let script = format!(
        r#"$ErrorActionPreference = 'Stop'
$parent = {parent}
$helper = {helper}
$vaporHome = {home}
$workspace = {workspace}
$log = {log}
$stdout = "$log.stdout"
$stderr = "$log.stderr"
$deadline = (Get-Date).AddMinutes(2)
try {{
    [IO.File]::WriteAllText($log, "Waiting for Vapor process $parent to exit before local deployment.`r`n")
    while (Get-Process -Id $parent -ErrorAction SilentlyContinue) {{
        if ((Get-Date) -ge $deadline) {{ throw 'Vapor did not exit within two minutes; no binaries were replaced.' }}
        Start-Sleep -Milliseconds 200
    }}
    $env:VAPOR_INSTALL_ROOT = $vaporHome
    $env:{authority_env} = $helper
    $process = Start-Process -FilePath $helper -ArgumentList @('client', 'deploy', 'local') -WorkingDirectory $workspace -WindowStyle Hidden -Wait -PassThru -RedirectStandardOutput $stdout -RedirectStandardError $stderr
    foreach ($output in @($stdout, $stderr)) {{
        if (Test-Path -LiteralPath $output) {{
            [IO.File]::AppendAllText($log, [IO.File]::ReadAllText($output))
            Remove-Item -LiteralPath $output -Force -ErrorAction SilentlyContinue
        }}
    }}
    $exitCode = $process.ExitCode
    [IO.File]::AppendAllText($log, "`r`nDeployment helper exit code: $exitCode`r`n")
    if ($exitCode -ne 0) {{ throw "Local deployment failed with exit code $exitCode; see the log." }}
}} catch {{
    [IO.File]::AppendAllText($log, "`r`nLocal deployment handoff failed: $($_.Exception.Message)`r`n")
}} finally {{
    Remove-Item -LiteralPath $helper -Force -ErrorAction SilentlyContinue
    Remove-Item -LiteralPath $stdout -Force -ErrorAction SilentlyContinue
    Remove-Item -LiteralPath $stderr -Force -ErrorAction SilentlyContinue
    Remove-Item -LiteralPath $PSCommandPath -Force -ErrorAction SilentlyContinue
}}
"#,
        parent = process_id,
        helper = powershell_literal(&windows_process_path(&authority.executable)),
        home = powershell_literal(&windows_process_path(&authority.installation_root)),
        workspace = powershell_literal(&windows_process_path(&workspace.root)),
        log = powershell_literal(&windows_process_path(&log_path)),
        authority_env = LOCAL_DEPLOYMENT_AUTHORITY_ENV,
    );
    script_file
        .write_all(script.as_bytes())
        .map_err(|source| DevelopmentError::Io {
            path: script_path.clone(),
            source,
        })?;
    drop(script_file);

    let mut command = crate::managed_process::background_command(
        crate::managed_process::windows_powershell_executable(),
    );
    command
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-ExecutionPolicy",
            "Bypass",
            "-File",
        ])
        .arg(&script_path)
        .current_dir(&workspace.root)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());

    if let Err(source) = command.spawn() {
        let _ = fs::remove_file(&script_path);
        let _ = fs::remove_file(canonical_authority);
        return Err(DevelopmentError::DeploymentAuthorityStart {
            executable: script_path,
            source,
        });
    }

    Ok(log_path)
}

#[cfg(any(windows, test))]
fn local_deployment_handoff_paths(vapor_root: &Path, process_id: u32) -> (PathBuf, PathBuf) {
    let layout = crate::VaporRootLayout::from_root(vapor_root.to_path_buf());
    (
        layout
            .temporary()
            .join("deployment-handoff")
            .join(format!("local-deploy-{process_id}.ps1")),
        layout.logs().join(format!("local-deploy-{process_id}.log")),
    )
}

#[cfg(windows)]
fn powershell_literal(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}

#[cfg(windows)]
fn windows_process_path(path: &Path) -> String {
    let path = path.to_string_lossy();
    if let Some(unc_path) = path.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{unc_path}")
    } else if let Some(drive_path) = path.strip_prefix(r"\\?\") {
        drive_path.to_owned()
    } else {
        path.into_owned()
    }
}

fn build_binary(
    toolchain: &ManagedToolchain,
    target: &BinaryTarget,
    binary: &str,
) -> Result<(), DevelopmentError> {
    let target_dir = development_target_dir(toolchain, &target.project);

    let mut command = toolchain
        .cargo_command()
        .map_err(DevelopmentError::Toolchain)?;
    command
        .arg("build")
        .arg("--target")
        .arg(toolchain.build_target)
        .arg("--package")
        .arg(&target.package)
        .arg("--bin")
        .arg(binary)
        .arg("--manifest-path")
        .arg(&target.project.cargo_manifest_path)
        .env("CARGO_TARGET_DIR", target_dir)
        .current_dir(&target.project.root);
    crate::cross_target_toolchain::configure_runtime_target_linker_env(
        &mut command,
        &toolchain.data_root,
        toolchain.build_target,
    )
    .map_err(|error| DevelopmentError::CrossToolchain(error.to_string()))?;
    let status = command
        .status()
        .map_err(|source| DevelopmentError::BinaryBuildStart {
            binary: binary.to_owned(),
            source,
        })?;

    if !status.success() {
        return Err(DevelopmentError::BinaryBuildFailed {
            binary: binary.to_owned(),
            status,
        });
    }

    Ok(())
}

fn cargo_metadata(
    toolchain: &ManagedToolchain,
    project: &VaporProject,
) -> Result<CargoMetadataDocument, DevelopmentError> {
    let output = toolchain
        .cargo_command()
        .map_err(DevelopmentError::Toolchain)?
        .arg("metadata")
        .args(["--format-version", "1", "--no-deps"])
        .arg("--manifest-path")
        .arg(&project.cargo_manifest_path)
        .current_dir(&project.root)
        .output()
        .map_err(|source| DevelopmentError::CargoMetadataStart {
            project: project.name.clone(),
            source,
        })?;

    if !output.status.success() {
        return Err(DevelopmentError::CargoMetadataFailed {
            project: project.name.clone(),
            status: output.status,
            stderr: String::from_utf8_lossy(&output.stderr).trim().to_owned(),
        });
    }

    serde_json::from_slice(&output.stdout).map_err(|source| {
        DevelopmentError::InvalidCargoMetadata {
            project: project.name.clone(),
            source,
        }
    })
}

#[derive(Debug, Deserialize)]
struct CargoMetadataDocument {
    packages: Vec<CargoMetadataPackage>,
}

#[derive(Debug, Deserialize)]
struct CargoMetadataPackage {
    name: String,

    #[serde(default)]
    targets: Vec<CargoMetadataTarget>,
}

#[derive(Debug, Deserialize)]
struct CargoMetadataTarget {
    name: String,

    #[serde(default)]
    kind: Vec<String>,
}

fn promote_file(source: &Path, destination: &Path) -> Result<(), DevelopmentError> {
    let parent = destination
        .parent()
        .ok_or_else(|| DevelopmentError::InvalidDeploymentPath {
            path: destination.to_path_buf(),
        })?;

    fs::create_dir_all(parent).map_err(|source| DevelopmentError::Io {
        path: parent.to_path_buf(),
        source,
    })?;

    let temporary = destination.with_file_name(format!(
        ".{}.tmp-{}",
        destination
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("vapor"),
        std::process::id(),
    ));

    if temporary.exists() {
        fs::remove_file(&temporary).map_err(|source| DevelopmentError::Io {
            path: temporary.clone(),
            source,
        })?;
    }

    fs::copy(source, &temporary).map_err(|source| DevelopmentError::Io {
        path: temporary.clone(),
        source,
    })?;

    if destination.exists() {
        fs::remove_file(destination).map_err(|source| DevelopmentError::Io {
            path: destination.to_path_buf(),
            source,
        })?;
    }

    fs::rename(&temporary, destination).map_err(|source| DevelopmentError::Io {
        path: destination.to_path_buf(),
        source,
    })?;

    Ok(())
}

fn activation_script_name() -> &'static str {
    if cfg!(windows) {
        "vapor-env.cmd"
    } else {
        "vapor-env.sh"
    }
}

#[cfg(not(windows))]
fn write_activation_script(
    installation_root: &Path,
    toolchain: &ManagedToolchain,
) -> Result<PathBuf, DevelopmentError> {
    let path = installation_root.join(activation_script_name());

    let host = current_host_target()?;
    let toolchain_id = toolchain.pin.identifier();

    let source = format!(
        r#"#!/usr/bin/env bash
# Generated by Vapor.
#
# Source this file to expose this App Instance's installed Vapor commands and
# managed pinned Rust toolchain.
#
# The script is intentionally relocatable with the standalone Vapor home.

VAPOR_INSTALL_ROOT="$(
    CDPATH= cd -- "$(dirname -- "${{BASH_SOURCE[0]}}")" &&
    pwd
)"

export VAPOR_INSTALL_ROOT
if [ -n "${{VAPOR_ROOT:-}}" ]; then
    case "$VAPOR_ROOT" in
        /*) ;;
        *) echo "VAPOR_ROOT must be an absolute path." >&2; return 1 2>/dev/null || exit 1 ;;
    esac
    if [ ! -f "$VAPOR_ROOT/Vapor-Root.toml" ]; then
        echo "VAPOR_ROOT does not identify a Vapor root: $VAPOR_ROOT" >&2
        return 1 2>/dev/null || exit 1
    fi
else
    VAPOR_ROOT_CANDIDATE="$VAPOR_INSTALL_ROOT"
    while [ "$VAPOR_ROOT_CANDIDATE" != "/" ]; do
        if [ -f "$VAPOR_ROOT_CANDIDATE/Vapor-Root.toml" ]; then
            export VAPOR_ROOT="$VAPOR_ROOT_CANDIDATE"
            break
        fi
        VAPOR_ROOT_CANDIDATE=$(dirname -- "$VAPOR_ROOT_CANDIDATE")
    done
fi
case "${{VAPOR_ROOT:-}}" in
    /*) ;;
    *) echo "Vapor root is not selected; set VAPOR_ROOT or run Vapor setup." >&2; return 1 2>/dev/null || exit 1 ;;
esac
export CARGO_HOME="$VAPOR_ROOT/tools/cargo/home"
export RUSTUP_HOME="$VAPOR_ROOT/tools/rustup/home"
export TMPDIR="$VAPOR_ROOT/tmp"
export TEMP="$VAPOR_ROOT/tmp"
export TMP="$VAPOR_ROOT/tmp"
mkdir -p "$TMPDIR" || {{ echo "Could not create Vapor temp directory: $TMPDIR" >&2; return 1 2>/dev/null || exit 1; }}
export RUSTUP_TOOLCHAIN="{toolchain_id}"

VAPOR_BIN="$VAPOR_INSTALL_ROOT/bin/{host}"
VAPOR_RUST_BIN="$RUSTUP_HOME/toolchains/{toolchain_id}-{host}/bin"
VAPOR_CARGO_BIN="$CARGO_HOME/bin"
VAPOR_RUSTUP_BIN="$VAPOR_ROOT/tools/rustup/bin"

for VAPOR_PATH in "$VAPOR_RUST_BIN" "$VAPOR_CARGO_BIN" "$VAPOR_RUSTUP_BIN" "$VAPOR_BIN"; do
    case ":$PATH:" in
        *":$VAPOR_PATH:"*) ;;
        *) export PATH="$VAPOR_PATH${{PATH:+:$PATH}}" ;;
    esac
done

unset VAPOR_PATH
unset VAPOR_BIN
unset VAPOR_RUST_BIN
unset VAPOR_CARGO_BIN
unset VAPOR_RUSTUP_BIN
unset VAPOR_ROOT_CANDIDATE
"#
    );

    fs::write(&path, source).map_err(|source| DevelopmentError::Io {
        path: path.clone(),
        source,
    })?;

    use std::os::unix::fs::PermissionsExt;

    let mut permissions = fs::metadata(&path)
        .map_err(|source| DevelopmentError::Io {
            path: path.clone(),
            source,
        })?
        .permissions();

    permissions.set_mode(0o755);

    fs::set_permissions(&path, permissions).map_err(|source| DevelopmentError::Io {
        path: path.clone(),
        source,
    })?;

    Ok(path)
}

#[cfg(windows)]
fn write_activation_script(
    installation_root: &Path,
    toolchain: &ManagedToolchain,
) -> Result<PathBuf, DevelopmentError> {
    let path = installation_root.join(activation_script_name());

    let host = current_host_target()?;
    let toolchain_id = toolchain.pin.identifier();

    let source = format!(
        "@echo off\r\n\
             rem Generated by Vapor; all managed tools resolve under the selected root.\r\n\
             set \"VAPOR_INSTALL_ROOT=%~dp0\"\r\n\
             if \"%VAPOR_INSTALL_ROOT:~-1%\"==\"\\\" set \"VAPOR_INSTALL_ROOT=%VAPOR_INSTALL_ROOT:~0,-1%\"\r\n\
             if defined VAPOR_ROOT goto vapor_root_validate\r\n\
             set \"VAPOR_ROOT=%VAPOR_INSTALL_ROOT%\"\r\n\
             :vapor_root_search\r\n\
             if exist \"%VAPOR_ROOT%\\Vapor-Root.toml\" goto vapor_root_ready\r\n\
             for %%I in (\"%VAPOR_ROOT%\\..\") do set \"VAPOR_ROOT_PARENT=%%~fI\"\r\n\
             if /I \"%VAPOR_ROOT_PARENT%\"==\"%VAPOR_ROOT%\" goto vapor_root_missing\r\n\
             set \"VAPOR_ROOT=%VAPOR_ROOT_PARENT%\"\r\n\
             goto vapor_root_search\r\n\
             :vapor_root_validate\r\n\
             if not exist \"%VAPOR_ROOT%\\Vapor-Root.toml\" goto vapor_root_missing\r\n\
             :vapor_root_ready\r\n\
             set \"VAPOR_ROOT=%VAPOR_ROOT:/=\\%\"\r\n\
             set \"CARGO_HOME=%VAPOR_ROOT%\\tools\\cargo\\home\"\r\n\
             set \"RUSTUP_HOME=%VAPOR_ROOT%\\tools\\rustup\\home\"\r\n\
             set \"TMPDIR=%VAPOR_ROOT%\\tmp\"\r\n\
             set \"TEMP=%VAPOR_ROOT%\\tmp\"\r\n\
             set \"TMP=%VAPOR_ROOT%\\tmp\"\r\n\
             if not exist \"%VAPOR_ROOT%\\tmp\\\" mkdir \"%VAPOR_ROOT%\\tmp\" || exit /b 1\r\n\
             set \"RUSTUP_TOOLCHAIN={toolchain_id}\"\r\n\
             set \"PATH=%VAPOR_INSTALL_ROOT%\\bin\\{host};%RUSTUP_HOME%\\toolchains\\{toolchain_id}-{host}\\bin;%CARGO_HOME%\\bin;%VAPOR_ROOT%\\tools\\rustup\\bin;%PATH%\"\r\n\
             set \"VAPOR_ROOT_PARENT=\"\r\n\
             goto :eof\r\n\
             :vapor_root_missing\r\n\
             echo Vapor root is not selected; set VAPOR_ROOT or run Vapor setup. 1>&2\r\n\
             exit /b 1\r\n"
    );

    fs::write(&path, source).map_err(|source| DevelopmentError::Io {
        path: path.clone(),
        source,
    })?;

    Ok(path)
}

fn executable_name(stem: &str) -> String {
    format!("{stem}{}", env::consts::EXE_SUFFIX,)
}

fn current_host_target() -> Result<&'static str, DevelopmentError> {
    crate::HostTarget::current()
        .map(|target| target.triple())
        .map_err(|_| DevelopmentError::UnsupportedHost)
}

#[derive(Debug)]
pub enum DevelopmentError {
    Toolchain(ToolchainError),

    CrossToolchain(String),

    Workspace(String),

    CurrentExecutable(io::Error),

    DeploymentAuthorityMismatch {
        expected: PathBuf,
        current: PathBuf,
    },

    DeploymentAuthorityStart {
        executable: PathBuf,
        source: io::Error,
    },

    DeploymentAuthorityFailed {
        executable: PathBuf,
        status: ExitStatus,
        diagnostic: String,
    },

    UnsupportedHost,

    BinaryTargetNotFound {
        binary: String,
    },

    BinaryTargetAmbiguous {
        binary: String,
        matches: Vec<String>,
    },

    CargoStart {
        project: String,
        operation: DevelopmentOperation,
        source: io::Error,
    },

    CargoFailed {
        project: String,
        operation: DevelopmentOperation,
        status: ExitStatus,
    },

    CargoMetadataStart {
        project: String,
        source: io::Error,
    },

    CargoMetadataFailed {
        project: String,
        status: ExitStatus,
        stderr: String,
    },

    InvalidCargoMetadata {
        project: String,
        source: serde_json::Error,
    },

    BinaryBuildStart {
        binary: String,
        source: io::Error,
    },

    BinaryBuildFailed {
        binary: String,
        status: ExitStatus,
    },

    MissingBuiltExecutable {
        binary: String,
        path: PathBuf,
    },

    ClientDistributionNotFound {
        start: PathBuf,
    },

    MissingLaunchScript {
        path: PathBuf,
    },

    InvalidDeploymentPath {
        path: PathBuf,
    },

    Io {
        path: PathBuf,
        source: io::Error,
    },
}

impl fmt::Display for DevelopmentError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Toolchain(error) => error.fmt(formatter),

            Self::CrossToolchain(error) => formatter.write_str(error),

            Self::Workspace(error) => formatter.write_str(error),

            Self::CurrentExecutable(error) => {
                write!(
                    formatter,
                    "failed to resolve the running Vapor executable: {error}"
                )
            }

            Self::DeploymentAuthorityMismatch { expected, current } => {
                write!(
                    formatter,
                    "local deployment authority mismatch: expected `{}`, running `{}`",
                    expected.display(),
                    current.display(),
                )
            }

            Self::DeploymentAuthorityStart { executable, source } => {
                write!(
                    formatter,
                    "failed to start source deployment authority `{}`: {source}",
                    executable.display(),
                )
            }

            Self::DeploymentAuthorityFailed {
                executable,
                status,
                diagnostic,
            } => {
                write!(
                    formatter,
                    "source deployment authority `{}` failed with {status}{}",
                    executable.display(),
                    if diagnostic.is_empty() {
                        String::new()
                    } else {
                        format!(": {diagnostic}")
                    },
                )
            }

            Self::UnsupportedHost => {
                formatter.write_str("this host is not yet supported by Vapor Client deployment")
            }

            Self::BinaryTargetNotFound { binary } => {
                write!(
                    formatter,
                    "no Cargo binary target named `{binary}` exists in this Vapor Workspace"
                )
            }

            Self::BinaryTargetAmbiguous { binary, matches } => {
                write!(
                    formatter,
                    "Cargo binary target `{binary}` is ambiguous across Vapor Projects: {}",
                    matches.join(", ")
                )
            }

            Self::CargoStart {
                project,
                operation,
                source,
            } => {
                write!(
                    formatter,
                    "failed to start Cargo {operation} for Vapor Project `{project}`: {source}"
                )
            }

            Self::CargoFailed {
                project,
                operation,
                status,
            } => {
                write!(
                    formatter,
                    "Cargo {operation} failed for Vapor Project `{project}` with {status}"
                )
            }

            Self::CargoMetadataStart { project, source } => {
                write!(
                    formatter,
                    "failed to inspect Cargo Project `{project}`: {source}"
                )
            }

            Self::CargoMetadataFailed {
                project,
                status,
                stderr,
            } => {
                write!(
                    formatter,
                    "Cargo metadata failed for Vapor Project `{project}` with {status}"
                )?;

                if !stderr.is_empty() {
                    write!(formatter, ": {stderr}")?;
                }

                Ok(())
            }

            Self::InvalidCargoMetadata { project, source } => {
                write!(
                    formatter,
                    "Cargo returned invalid metadata for Vapor Project `{project}`: {source}"
                )
            }

            Self::BinaryBuildStart { binary, source } => {
                write!(
                    formatter,
                    "failed to start Cargo while building `{binary}`: {source}"
                )
            }

            Self::BinaryBuildFailed { binary, status } => {
                write!(formatter, "Cargo build for `{binary}` failed with {status}")
            }

            Self::MissingBuiltExecutable { binary, path } => {
                write!(
                    formatter,
                    "Cargo reported success for `{binary}` but no executable exists at `{}`",
                    path.display()
                )
            }

            Self::ClientDistributionNotFound { start } => write!(
                formatter,
                "could not find Vapor Client marker `{CLIENT_SOURCE_MANIFEST_FILE_NAME}` above Vapor Workspace `{}`",
                start.display(),
            ),

            Self::MissingLaunchScript { path } => write!(
                formatter,
                "required Vapor Client launch wrapper is missing at `{}`",
                path.display(),
            ),

            Self::InvalidDeploymentPath { path } => {
                write!(
                    formatter,
                    "invalid Vapor deployment path `{}`",
                    path.display()
                )
            }

            Self::Io { path, source } => {
                write!(formatter, "failed to access `{}`: {source}", path.display())
            }
        }
    }
}

impl std::error::Error for DevelopmentError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Toolchain(error) => Some(error),

            Self::CurrentExecutable(error) => Some(error),

            Self::DeploymentAuthorityStart { source, .. } => Some(source),

            Self::CargoStart { source, .. } => Some(source),

            Self::CargoMetadataStart { source, .. } => Some(source),

            Self::InvalidCargoMetadata { source, .. } => Some(source),

            Self::BinaryBuildStart { source, .. } => Some(source),

            Self::Io { source, .. } => Some(source),

            _ => None,
        }
    }
}

#[cfg(test)]
mod operation_tests {
    use super::{
        CargoLockPolicy, DevelopmentBuildProfile, DevelopmentError, DevelopmentOperation,
        client_workspace_candidate, local_deployment_handoff_paths, managed_build_arguments,
        run_workspace_operation_at, write_activation_script,
    };
    use crate::{InstallationRootSource, ManagedToolchain, ToolchainPin};
    use std::fs;
    use std::path::Path;

    #[test]
    fn active_client_workspace_is_a_valid_deploy_candidate() {
        let client_root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let workspace = client_workspace_candidate(&client_root)
            .expect("the active Client workspace should load")
            .expect("the active Client workspace should be selected");

        assert_eq!(
            workspace.manifest.workspace.organization,
            super::CLIENT_WORKSPACE_ORGANIZATION
        );
        assert_eq!(
            workspace.manifest.workspace.name,
            super::CLIENT_WORKSPACE_NAME
        );
    }

    #[test]
    fn explicit_workspace_root_is_used_for_discovery() {
        let root = Path::new("/definitely-not-a-vapor-workspace");

        let result = run_workspace_operation_at(root, DevelopmentOperation::Check);

        assert!(
            matches!(result, Err(DevelopmentError::Workspace(message)) if message.contains("workspace"))
        );
    }

    #[test]
    fn managed_build_command_carries_explicit_target_and_profile() {
        let debug = managed_build_arguments(
            "x86_64-unknown-linux-gnu",
            DevelopmentBuildProfile::Debug,
            CargoLockPolicy::AllowUpdates,
        );
        assert_eq!(
            debug,
            [
                "build",
                "--workspace",
                "--target",
                "x86_64-unknown-linux-gnu"
            ]
        );

        let release = managed_build_arguments(
            "x86_64-pc-windows-gnullvm",
            DevelopmentBuildProfile::Release,
            CargoLockPolicy::AllowUpdates,
        );
        assert_eq!(
            release,
            [
                "build",
                "--workspace",
                "--target",
                "x86_64-pc-windows-gnullvm",
                "--release"
            ]
        );
    }

    #[test]
    fn snapshot_build_command_requires_the_existing_lockfile() {
        let arguments = managed_build_arguments(
            "x86_64-unknown-linux-gnu",
            DevelopmentBuildProfile::Debug,
            CargoLockPolicy::RequireLocked,
        );

        assert_eq!(
            arguments,
            [
                "build",
                "--workspace",
                "--target",
                "x86_64-unknown-linux-gnu",
                "--locked"
            ]
        );
    }

    #[test]
    fn local_deployment_handoff_files_live_under_the_selected_vapor_root() {
        let vapor_root = Path::new("/selected/Vapor");
        let app_instance = vapor_root.join("apps/vapor/releases/current");

        let (script, log) = local_deployment_handoff_paths(vapor_root, 42);

        assert_eq!(
            script,
            vapor_root.join("tmp/deployment-handoff/local-deploy-42.ps1")
        );
        assert_eq!(log, vapor_root.join("logs/local-deploy-42.log"));
        assert!(!script.starts_with(&app_instance));
        assert!(!log.starts_with(&app_instance));
    }

    #[test]
    fn activation_script_routes_temporary_files_through_the_selected_vapor_root() {
        let temporary = tempfile::tempdir().expect("temporary installation root");
        let app_root = temporary.path().join("apps/vapor/releases/test");
        fs::create_dir_all(&app_root).expect("create app root");
        let vapor_root = temporary.path().to_path_buf();
        let toolchain = ManagedToolchain {
            workspace_root: app_root.clone(),
            vapor_home: app_root.clone(),
            data_root: vapor_root.clone(),
            installation_source: InstallationRootSource::Explicit,
            rustup_home: vapor_root.join("tools/rustup/home"),
            cargo_home: vapor_root.join("tools/cargo/home"),
            host_triple: "x86_64-unknown-linux-gnu",
            build_target: "x86_64-unknown-linux-gnu",
            pin: ToolchainPin {
                channel: "stable".to_owned(),
                version: "1.97.0".to_owned(),
                date: "2026-01-01".to_owned(),
            },
            cargo_path: vapor_root.join("tools/cargo/home/bin/cargo"),
            rustc_path: vapor_root.join("tools/rustup/home/toolchains/1.97.0/bin/rustc"),
            rust_analyzer_path: vapor_root
                .join("tools/rustup/home/toolchains/1.97.0/bin/rust-analyzer"),
        };

        let script =
            write_activation_script(&app_root, &toolchain).expect("write activation script");
        let script = fs::read_to_string(script).expect("read activation script");
        assert!(script.contains("VAPOR_INSTALL_ROOT"));
        assert!(script.contains("VAPOR_ROOT"));
        assert!(!script.contains("VAPOR_HOME"));
        #[cfg(unix)]
        for line in [
            "export TMPDIR=\"$VAPOR_ROOT/tmp\"",
            "export TEMP=\"$VAPOR_ROOT/tmp\"",
            "export TMP=\"$VAPOR_ROOT/tmp\"",
            "mkdir -p \"$TMPDIR\"",
        ] {
            assert!(script.contains(line), "activation script missing {line}");
        }
        #[cfg(windows)]
        for line in [
            "set \"TMPDIR=%VAPOR_ROOT%\\tmp\"",
            "set \"TEMP=%VAPOR_ROOT%\\tmp\"",
            "set \"TMP=%VAPOR_ROOT%\\tmp\"",
            "if not exist \"%VAPOR_ROOT%\\tmp\\\" mkdir",
        ] {
            assert!(script.contains(line), "activation script missing {line}");
        }
    }
}
