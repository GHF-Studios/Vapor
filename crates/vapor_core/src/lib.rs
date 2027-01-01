//! Core semantic model and orchestration primitives for Vapor.

#![forbid(unsafe_code)]

pub(crate) mod archive_extract;
pub mod authored_manifest;
pub mod build_snapshot;
pub mod build_toolchain;
pub mod cargo;
pub mod cargo_reconciliation;
pub mod content;
pub mod cross_target_toolchain;
pub mod developer_environment;
pub mod development;
pub mod distribution;
pub mod ecosystem;
pub mod git_provider;
pub mod git_push;
pub mod git_workspace;
pub mod host;
pub mod ide;
pub mod ide_host;
pub mod identity;
pub mod install;
pub mod installation;
pub mod local;
pub mod maintenance;
pub mod managed_process;
pub mod managed_tool;
pub mod manifest;
pub mod openssh;
pub mod operation;
pub mod product_layout;
pub mod profiling;
pub mod registry;
pub mod release;
pub mod resolution;
pub mod role;
pub mod root_relocation;
pub mod run;
pub mod setup_profile;
pub mod setup_restore;
pub mod source;
pub mod standalone_manifests;
pub mod standalone_package;
pub mod steamcmd;
pub mod storage;
pub mod superworkspace;
pub mod target;
pub mod toolchain;
pub mod tracy;
pub mod uninstall;
pub mod workspace;

pub use cargo::{
    CargoInspectionError, CargoPackageInspection, CargoRealization, CargoRealizationError,
    CargoTargetInspection, build_cargo_realization, generate_local_cargo_realization,
    inspect_local_cargo_package, run_cargo_realization,
};

pub use cargo_reconciliation::{
    CargoDependencyReconciliation, CargoDependencyState, CargoReconciliationError,
    CargoRepairReport, CrateCargoReconciliation, repair_local_crate_cargo_dependencies,
    verify_local_crate_cargo_dependencies,
};

pub use cross_target_toolchain::{
    CrossTargetToolchainError, LINUX_GNU_LINKER_VERSION, WINDOWS_GNU_LINKER_VERSION,
    install_linux_gnu_linker, install_windows_gnu_linker, linux_gnu_linker_installed,
    windows_gnu_linker_installed,
};

pub use content::{
    ChildContentRef, ContentKind, ContentSource, ContentType, DependencySpec,
    ParseContentSourceError, allowed_pack_children, dependency_kind_allowed,
};

pub use development::{
    BuiltBinary, DeployedBinary, DevelopmentBuildProfile, DevelopmentError, DevelopmentOperation,
    EcosystemBuildReport, EcosystemDeploymentReport, LocalClientDeploymentOutcome,
    LocalDeploymentAuthority, build_workspace_deployment_authority,
    build_workspace_deployment_inputs, deploy_client_locally, deploy_workspace,
    deploy_workspace_from_authority, development_target_dir, local_deployment_authority_active,
    run_workspace_deployment_authority, run_workspace_operation, run_workspace_operation_at,
    run_workspace_operation_at_with_context, run_workspace_operation_with_context,
};

pub use developer_environment::{
    DeveloperEnvironment, DeveloperEnvironmentError, DeveloperEnvironmentRepair,
    DeveloperEnvironmentStatus,
};

pub use build_toolchain::{
    BuildToolchain, BuildToolchainError, BuildToolchainRepair, BuildToolchainStatus,
};

pub use archive_extract::extract_managed_tool_tar_gz;

pub use openssh::{OpenSshError, OpenSshInstallReport, OpenSshProvider, OpenSshTools};
pub use steamcmd::{ManagedSteamCmd, ManagedSteamCmdRepair, SteamCmdError};

pub use ecosystem::{
    AcquiredRepository, EcosystemAcquisitionReport, EcosystemBootstrap, EcosystemError,
    acquire_ecosystem, acquire_ecosystem_repositories, discover_ecosystem_repositories,
    install_ecosystem_bootstrap,
};

pub use ide::{
    IdeError, IdeFileState, IdeFileStatus, IdeRepairReport, IdeStatus, inspect_ide, repair_ide,
};

pub use identity::{ContentVersionId, ParseVaporIdError, VaporId};

pub use host::{
    DisplayServer, HostAbi, HostArchitecture, HostCapability, HostEnvironment,
    HostEnvironmentError, HostOperatingSystem, HostTarget,
};

pub use install::{
    InstallError, PlayerSetupReport, ensure_canonical_superworkspace, prepare_player_setup,
    prepare_player_setup_for, register_standalone_machine_integration_at,
};

pub use installation::{
    InstallationError, InstallationRootSource, LegacyHomeMigrationReport, VAPOR_HOME_ENV,
    VAPOR_HOME_MANIFEST_FILE_NAME, VAPOR_INSTALL_ROOT_ENV, VAPOR_PRODUCT_ROOT_ENV,
    VaporInstallation,
};

pub use local::{
    CONTENT_MANIFEST_FILE_NAME, LocalCatalog, LocalContent, LocalDiscoveryError,
    discover_local_content,
};

pub use maintenance::{
    MaintenanceError, MaintenanceIssue, MaintenanceRepairReport, MaintenanceStatus,
    diagnose_managed_state, diagnose_managed_state_for, reconcile_existing_development_environment,
    reconcile_existing_development_environment_for, repair_managed_state, repair_managed_state_for,
};

pub use managed_tool::{
    ManagedToolActivationPolicy, ManagedToolError, ManagedToolRequest, ManagedToolStage,
    ManagedToolValidationError, ReleaseAssetStatus, download_verified_github_release_asset,
    find_executable, github_release_client,
};

pub use manifest::{ContentHeader, ContentManifest, ManifestError, parse_content_manifest};

pub use operation::{
    OperationCancellation, OperationContext, OperationEvent, OperationEventSink, OperationId,
    OperationOutput, OperationOutputStream, OperationPhase, OperationRequest, OperationService,
    OperationStatus, Progress,
};
pub use vapor_console_core::{
    ConsoleLevel, DiagnosticContext, DiagnosticOrigin, DiagnosticScope, DiagnosticSeverity,
    DiagnosticSpan, StructuredDiagnostic,
};

pub use registry::{RegisteredEcosystem, RegisteredRepository, RegistryClient, RegistryError};

pub use resolution::{
    ResolutionError, ResolvedComposition, ResolvedContentGraph, ResolvedContentNode,
    resolve_local_content, resolve_local_content_exact, resolve_local_content_kind,
    resolve_local_pack, resolve_local_packagepack, resolve_local_packagepack_exact,
    validate_resolved_content_graph,
};

pub use run::{
    ActiveDevelopmentSession, DevelopmentRunError, active_development_session,
    development_sessions, run_workspace_configuration, run_workspace_configuration_with_context,
    run_workspace_configuration_with_profile_hint,
};

pub use profiling::{
    ProfileError, ProfileReport, ProfileReportOptions, ProfileSort, ProfileTraceRecord,
    ProfileZoneSummary, analyze_profile_trace, import_profile_trace, list_profile_traces,
    profile_library_path, resolve_profile_trace,
};

pub use product_layout::{
    ACTIVE_VERSION_FILE, APPLICATION_DIRECTORY, ProductLayoutError, RELEASES_DIRECTORY,
    StandaloneProductLayout, VaporRootLayout, vapor_root,
};

pub use role::{
    ParseVaporRoleError, RoleError, RoleStatus, RoleTransitionReport, VaporRole, demote_role,
    ensure_developer_role, ensure_developer_role_with_context, ensure_player_role, installed_role,
    promote_role, promote_role_with_context, role_status,
};

pub use source::{
    CanonicalSuperworkspaceRepairReport, ResolvedSourceContext, SourceContextSource, SourceError,
    SourcePathRepair, SourcePathRepairReport, SourceState, active_source, close_source,
    configure_superworkspace, forget_source, open_source, register_restored_sources,
    remember_source, repair_canonical_superworkspace, repair_source_state_paths,
    resolve_source_context, source_state, source_state_at_vapor_root,
};

pub use setup_profile::{
    DerivedDataInventory, DeveloperSetupInventory, DirtyTreeSummary, HostIdentity,
    HostPrerequisiteInventory, InstallationInventory, IntegrationInventory, ManagedToolInventory,
    PortableDerivedData, PortableDeveloperSetupProfile, PortableHostPrerequisite,
    PortableManagedTool, PortableRepositoryPin, PortableSuperworkspaceProfile, RepositoryInventory,
    RoleInventory, SetupProfileError, SetupRoots, SourceInventory, SourceReference,
    ToolchainInventory, inspect_developer_setup, portable_developer_setup_profile,
    validate_portable_developer_setup_profile,
};

pub use setup_restore::{
    PortableDeveloperRestoreError, PortableDeveloperRestoreReport, PreservedSourceRoot,
    restore_portable_developer_setup,
};

pub use superworkspace::{
    SUPERWORKSPACE_MANIFEST_FILE_NAME, SuperworkspaceError, SuperworkspaceProject,
    SuperworkspaceRepository, SuperworkspaceRepositoryKind, VaporSuperworkspace,
};

pub use toolchain::{
    DEVELOPER_TARGETS, LINUX_GNU_TARGET, ManagedToolchain, RustToolchainCommandEnvironment,
    ToolchainError, WINDOWS_GNU_TARGET,
};

pub use tracy::{ManagedTracyRepair, ManagedTracyToolset, TRACY_PROFILER_VERSION, TracyError};

pub use uninstall::{
    UninstallError, UninstallOptions, UninstallReport, VaporDataErasurePlan,
    VaporDataErasureReport, erase_all_vapor_data, erase_all_vapor_data_from_plan,
    plan_vapor_data_erasure, plan_vapor_data_erasure_for_root,
    remove_standalone_machine_integration, remove_standalone_machine_integration_at,
    uninstall_installation, uninstall_installation_for,
};

pub use workspace::{
    RunConfiguration, RunConfigurationError, RunConfigurationSpec, ToolchainPin, VaporProject,
    VaporWorkspace, WORKSPACE_MANIFEST_FILE_NAME, WorkspaceError, WorkspaceHeader,
    WorkspaceManifest, WorkspaceProjectSpec,
};
