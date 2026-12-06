use serde::{Deserialize, Serialize};
use std::path::PathBuf;
pub use vapor_client_domain::CatalogDependency;
pub use vapor_client_domain::ClientStateDocument as DurableStateSnapshot;
use vapor_client_domain::{ActionProfile, ClientAction, WorkshopMetadataDraft};
pub use vapor_client_domain::{
    InstallPlanDependency as CompositionPreviewDependency,
    InstallPlanNode as CompositionPreviewNode, InstallPlanSource as CompositionPreviewSource,
};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ClientRevision(pub u64);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostSummary {
    pub app_root: Option<String>,
    pub workspace: Option<String>,
    pub mode: String,
    #[serde(default)]
    pub platform: String,
    #[serde(default)]
    pub steam_client_available: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AvailableAction {
    pub id: String,
    pub enabled: bool,
    /// The request is valid but currently conflicts with a running operation;
    /// a frontend may accept it into its bounded operation queue.
    #[serde(default)]
    pub queueable: bool,
    pub reason: Option<String>,
    #[serde(default)]
    pub profile: ActionProfileSnapshot,
}

impl AvailableAction {
    pub fn from_action(action: &ClientAction, enabled: bool, reason: Option<String>) -> Self {
        Self {
            id: action.id().to_owned(),
            enabled,
            queueable: false,
            reason,
            profile: ActionProfileSnapshot::from(action.profile()),
        }
    }

    pub fn from_profile(
        id: impl Into<String>,
        enabled: bool,
        reason: Option<String>,
        profile: ActionProfile,
    ) -> Self {
        Self {
            id: id.into(),
            enabled,
            queueable: false,
            reason,
            profile: ActionProfileSnapshot::from(profile),
        }
    }

    pub fn with_queueable(mut self, queueable: bool) -> Self {
        self.queueable = queueable;
        self
    }
}

/// Frontend-ready workflow and prerequisite metadata for one available action.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActionProfileSnapshot {
    pub workflow_tier: vapor_client_domain::WorkflowTier,
    #[serde(default)]
    pub requires_developer_role: bool,
    #[serde(default)]
    pub local_capabilities: Vec<vapor_client_domain::LocalCapability>,
    #[serde(default)]
    pub authority_requirements: Vec<vapor_client_domain::AuthorityRequirement>,
}

impl From<ActionProfile> for ActionProfileSnapshot {
    fn from(profile: ActionProfile) -> Self {
        Self {
            workflow_tier: profile.workflow_tier,
            requires_developer_role: profile.requires_developer_role,
            local_capabilities: profile.local_capabilities.to_vec(),
            authority_requirements: profile.authority.to_vec(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ClientSnapshot {
    pub revision: ClientRevision,
    pub host: HostSummary,
    pub active_composition_id: Option<String>,
    #[serde(default)]
    pub durable_state: DurableStateSnapshot,
    pub active_operation: Option<OperationSummary>,
    /// All currently running operations in start order.
    #[serde(default)]
    pub active_operations: Vec<OperationSummary>,
    /// Bounded terminal operation history, newest last.
    #[serde(default)]
    pub operation_history: Vec<OperationSummary>,
    #[serde(default)]
    pub composition_preview: Option<CompositionPreviewSnapshot>,
    /// Complete retained catalog facts; a search never narrows this collection.
    pub catalog: Vec<CatalogEntry>,
    #[serde(default)]
    pub catalog_status: crate::CatalogStatus,
    #[serde(default)]
    pub catalog_search: crate::CatalogSearchSnapshot,
    #[serde(default)]
    pub workspace_content: WorkspaceContentSnapshot,
    #[serde(default)]
    pub superworkspace: SuperworkspaceSnapshot,
    #[serde(default)]
    pub workshop: WorkshopSnapshot,
    #[serde(default)]
    pub application_release: Option<ApplicationReleaseSnapshot>,
    #[serde(default)]
    pub profile_traces: Vec<ProfileTraceSnapshot>,
    #[serde(default)]
    pub profile_trace_error: Option<String>,
    #[serde(default)]
    pub installation_role: InstallationRoleSnapshot,
    pub selected_content_id: Option<String>,
    pub available_actions: Vec<AvailableAction>,
}

/// Installed role and readiness of its app-managed developer tools.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct InstallationRoleSnapshot {
    pub role: String,
    #[serde(default)]
    pub git_ready: bool,
    /// Host-owned Git detection failure and install/repair guidance, when unavailable.
    #[serde(default)]
    pub git_error: Option<String>,
    #[serde(default)]
    pub steamcmd_ready: bool,
    pub rust_ready: bool,
    #[serde(default)]
    pub rust_analyzer_ready: bool,
    #[serde(default)]
    pub linux_gnu_target_ready: bool,
    #[serde(default)]
    pub linux_gnu_linker_ready: bool,
    pub windows_gnu_target_ready: bool,
    pub windows_gnu_linker_ready: bool,
    pub tracy_profiler_ready: bool,
    pub tracy_analysis_ready: bool,
    pub error: Option<String>,
}

impl InstallationRoleSnapshot {
    /// Whether the complete tool set promised by the Developer role is ready.
    pub fn developer_tools_ready(&self) -> bool {
        self.error.is_none()
            && self.git_ready
            && self.steamcmd_ready
            && self.rust_ready
            && self.rust_analyzer_ready
            && self.linux_gnu_target_ready
            && self.linux_gnu_linker_ready
            && self.windows_gnu_target_ready
            && self.windows_gnu_linker_ready
            && self.tracy_profiler_ready
            && self.tracy_analysis_ready
    }
}

#[cfg(test)]
mod installation_role_snapshot_tests {
    use super::InstallationRoleSnapshot;

    fn ready_snapshot() -> InstallationRoleSnapshot {
        InstallationRoleSnapshot {
            role: "developer".to_owned(),
            git_ready: true,
            git_error: None,
            steamcmd_ready: true,
            rust_ready: true,
            rust_analyzer_ready: true,
            linux_gnu_target_ready: true,
            linux_gnu_linker_ready: true,
            windows_gnu_target_ready: true,
            windows_gnu_linker_ready: true,
            tracy_profiler_ready: true,
            tracy_analysis_ready: true,
            error: None,
        }
    }

    #[test]
    fn developer_readiness_requires_system_git_and_managed_steamcmd() {
        let mut snapshot = ready_snapshot();
        assert!(snapshot.developer_tools_ready());

        snapshot.git_ready = false;
        assert!(!snapshot.developer_tools_ready());

        snapshot.git_ready = true;
        snapshot.steamcmd_ready = false;
        assert!(!snapshot.developer_tools_ready());
    }

    #[test]
    fn older_role_snapshots_decode_without_claiming_git_or_steamcmd_readiness() {
        let snapshot: InstallationRoleSnapshot = serde_json::from_str(
            r#"{"role":"developer","rust_ready":true,"rust_analyzer_ready":true,"linux_gnu_target_ready":true,"linux_gnu_linker_ready":true,"windows_gnu_target_ready":true,"windows_gnu_linker_ready":true,"tracy_profiler_ready":true,"tracy_analysis_ready":true,"error":null}"#,
        )
        .expect("decode a snapshot from an older client");

        assert!(!snapshot.git_ready);
        assert!(snapshot.git_error.is_none());
        assert!(!snapshot.steamcmd_ready);
        assert!(!snapshot.developer_tools_ready());
    }

    #[test]
    fn role_snapshot_carries_system_git_readiness_guidance() {
        let snapshot = InstallationRoleSnapshot {
            git_ready: false,
            git_error: Some("Git is missing; install it with the host package manager.".into()),
            ..ready_snapshot()
        };

        let encoded = serde_json::to_string(&snapshot).expect("serialize role snapshot");
        let decoded: InstallationRoleSnapshot =
            serde_json::from_str(&encoded).expect("decode role snapshot");

        assert!(!decoded.git_ready);
        assert_eq!(
            decoded.git_error.as_deref(),
            Some("Git is missing; install it with the host package manager.")
        );
    }
}

/// A saved Tracy capture projected from the Client service's managed library.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProfileTraceSnapshot {
    pub id: String,
    pub path: PathBuf,
    pub available: bool,
    pub added_unix_ms: u64,
    pub workspace: Option<PathBuf>,
    pub session_id: Option<String>,
    pub configuration: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProfileReportSnapshot {
    pub trace: PathBuf,
    pub self_time: bool,
    pub occurrence_count: usize,
    pub zone_count: usize,
    pub zones: Vec<ProfileZoneSnapshot>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProfileZoneSnapshot {
    pub name: String,
    pub source: String,
    pub line: u32,
    pub threads: Vec<u64>,
    pub count: usize,
    pub total_ns: u64,
    pub mean_ns: u64,
    pub median_ns: u64,
    pub p90_ns: u64,
    pub p95_ns: u64,
    pub p99_ns: u64,
    pub max_ns: u64,
}

impl ProfileTraceSnapshot {
    pub fn display_name(&self) -> String {
        self.path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or(&self.id)
            .to_owned()
    }
}

/// Service-owned view of the canonical source container. This is independent
/// of the active authoring workspace and the selected playable composition.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SuperworkspaceSnapshot {
    pub status: String,
    pub root: Option<String>,
    pub repositories: Vec<SuperworkspaceRepositorySnapshot>,
    #[serde(default)]
    pub available_repositories: Vec<AvailableSuperworkspaceRepositorySnapshot>,
    #[serde(default)]
    pub available_repositories_loaded: bool,
    #[serde(default)]
    pub available_repositories_error: Option<String>,
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SuperworkspaceRepositorySnapshot {
    pub name: String,
    pub root: String,
    pub kind: String,
}

/// A source repository offered by the configured Vapor registry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AvailableSuperworkspaceRepositorySnapshot {
    pub id: String,
    pub name: String,
    pub kind: String,
    pub checkout_path: String,
    pub acquired: bool,
}

/// Service-owned review or outcome for the split-depot application release.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApplicationReleaseSnapshot {
    pub review_id: String,
    pub planned: bool,
    pub app_id: u32,
    pub depot_ids: Vec<u32>,
    pub runtime_targets: Vec<String>,
    pub branch: String,
    pub account: String,
    pub description: String,
    #[serde(default)]
    pub payload_reviewed: bool,
    pub package_root: String,
    pub build_script: String,
    pub files: usize,
    pub fingerprint: String,
    pub succeeded: bool,
    pub status: Option<String>,
}

/// Read-only view of the latest Workshop query and the account's subscriptions.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkshopSnapshot {
    #[serde(default)]
    pub search: Option<WorkshopSearchSnapshot>,
    #[serde(default)]
    pub subscriptions: Vec<WorkshopSubscriptionSnapshot>,
    #[serde(default)]
    pub subscriptions_loaded: bool,
    #[serde(default)]
    pub subscriptions_revision: u64,
    #[serde(default)]
    pub acquisition: Option<WorkshopAcquisitionBatchSnapshot>,
    #[serde(default)]
    pub review: Option<WorkshopReviewSnapshot>,
    #[serde(default)]
    pub batch_review: Option<WorkshopBatchReviewSnapshot>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkshopBatchReviewSnapshot {
    pub review_id: String,
    pub items: Vec<WorkshopReviewItemSnapshot>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkshopReviewItemSnapshot {
    pub selector: String,
    pub preview: WorkshopPackagePreviewSnapshot,
}

/// Service-issued review token paired with the exact staged artifact facts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkshopReviewSnapshot {
    pub review_id: String,
    pub selector: String,
    pub preview: WorkshopPackagePreviewSnapshot,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkshopPackagePreviewSnapshot {
    pub id: String,
    pub version: Option<String>,
    pub app_id: Option<u32>,
    pub published_file_id: Option<String>,
    pub title: Option<String>,
    pub visibility: Option<String>,
    pub dependencies: Vec<String>,
    pub root: String,
    pub target: String,
    pub fingerprint: String,
    pub files: u64,
    pub bytes: u64,
    pub file_paths: Vec<String>,
    pub omitted_file_paths: usize,
}

/// Result of the latest successful import batch from Steam Workshop.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkshopAcquisitionBatchSnapshot {
    pub revision: u64,
    pub requested: usize,
    #[serde(default)]
    pub dependencies_acquired: usize,
    pub items: Vec<WorkshopAcquisitionSnapshot>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkshopAcquisitionSnapshot {
    pub id: String,
    pub version: Option<String>,
    pub kind: String,
    pub cache_root: String,
    pub fingerprint: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkshopSearchSnapshot {
    #[serde(default)]
    pub revision: u64,
    pub query: String,
    pub page: u32,
    pub total_results: u32,
    #[serde(default)]
    pub content_kind: Option<crate::ContentKind>,
    #[serde(default)]
    pub required_tags: Vec<String>,
    pub items: Vec<WorkshopItemSnapshot>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkshopItemSnapshot {
    pub published_file_id: String,
    pub title: String,
    pub description: String,
    pub preview_url: Option<String>,
    pub updated_at_unix: u32,
    #[serde(default)]
    pub tags: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkshopSubscriptionSnapshot {
    pub published_file_id: String,
    pub title: String,
    pub description: String,
    pub preview_url: Option<String>,
    pub updated_at_unix: u32,
    #[serde(default)]
    pub tags: Vec<String>,
    /// Steam UGC facts, distinct from Vapor Library acquisition state.
    #[serde(rename = "installed")]
    pub steam_installed: bool,
    #[serde(rename = "needs_update")]
    pub steam_needs_update: bool,
    #[serde(rename = "downloading")]
    pub steam_downloading: bool,
    #[serde(rename = "download_progress")]
    pub steam_download_progress: Option<(u64, u64)>,
}

/// Authoritative discovery state for source projects in the active workspace.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceContentSnapshot {
    pub source_projects: Vec<WorkspaceSourceProject>,
    pub source_projects_loaded: bool,
    pub source_projects_error: Option<String>,
    pub unregistered_projects: Vec<WorkspaceProjectCandidate>,
    pub unregistered_diagnostics: Vec<String>,
    pub unregistered_projects_loaded: bool,
    pub unregistered_projects_error: Option<String>,
    pub workspace_validation_error: Option<String>,
}

/// A content project declared by the active workspace.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceSourceProject {
    pub id: String,
    pub version: Option<String>,
    pub kind: String,
    pub root: String,
    pub manifest: String,
    pub binaries: Vec<String>,
    pub libraries: Vec<String>,
    pub dependencies: Vec<String>,
    pub workshop: WorkspaceWorkshopPolicy,
}

/// Workshop publication intent attached to a workspace source project.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceWorkshopPolicy {
    pub app_id: Option<u32>,
    pub published_file_id: Option<String>,
    pub visibility: Option<String>,
    pub title: Option<String>,
    pub description: Option<String>,
    pub tags: Vec<String>,
    pub change_note: Option<String>,
}

/// A valid content project that can be explicitly adopted into the workspace.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceProjectCandidate {
    pub path: String,
    pub id: String,
    pub kind: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CatalogEntry {
    pub id: String,
    /// Human-readable content name, when declared by its publisher.
    #[serde(default)]
    pub name: Option<String>,
    pub version: Option<String>,
    pub kind: String,
    pub published_file_id: Option<String>,
    /// Human-readable dependency labels retained for older frontends.
    #[serde(default)]
    pub dependencies: Vec<String>,
    /// Structured dependency facts for lifecycle and compatibility decisions.
    /// This additive wire field keeps older running frontends compatible.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub dependency_details: Vec<CatalogDependency>,
    pub conflicts: Vec<CatalogConflict>,
    pub locations: Vec<CatalogLocation>,
    /// Product role used by every frontend to route this item through the
    /// correct lifecycle. This is projected by the service from Vapor's
    /// Rust-defined content vocabulary.
    #[serde(default)]
    pub role: CatalogItemRole,
    /// Service-derived lifecycle choices for the current catalog snapshot.
    #[serde(default)]
    pub actions: Vec<CatalogItemAction>,
}

/// Player/creator role of a catalog item, distinct from its Rust-defined kind.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum CatalogItemRole {
    /// A complete Packagepack that can become a playable composition.
    PlayableComposition,
    /// Runtime content that may be installed into a composition.
    RuntimeContent,
    /// Rust-only code, available only through creator workflows.
    CreatorCrate,
    /// A recognized Vapor artifact that is not yet routed to a player action.
    #[default]
    Other,
}

/// Lifecycle action surfaced from service-owned catalog and composition facts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum CatalogItemAction {
    Install,
    Review,
    Play,
    SelectComposition,
    CreateComposition,
    AddToComposition,
    OpenForAuthoring,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CatalogConflict {
    pub field: String,
    pub first_value: String,
    pub first_location: String,
    pub conflicting_value: String,
    pub conflicting_location: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CatalogLocation {
    pub kind: CatalogLocationKind,
    pub root: String,
    pub enabled: bool,
    pub fingerprint: Option<String>,
    pub install_source: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum CatalogLocationKind {
    Workspace,
    Cache,
    Installed,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OperationSummary {
    pub id: String,
    #[serde(default)]
    pub composition_id: Option<String>,
    pub action: String,
    pub phase: OperationPhase,
    pub status: OperationStatus,
    pub progress: Option<f32>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OperationEvent {
    pub revision: ClientRevision,
    pub id: String,
    #[serde(default)]
    pub composition_id: Option<String>,
    pub action: String,
    pub phase: OperationPhase,
    pub status: OperationStatus,
    pub progress: Option<f32>,
    pub message: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum OperationOutputStream {
    Stdout,
    Stderr,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OperationOutputEvent {
    pub id: String,
    #[serde(default)]
    pub origin: super::ClientOrigin,
    /// Composition associated with this operation, when it has one.
    #[serde(default)]
    pub composition_id: Option<String>,
    pub stream: OperationOutputStream,
    #[serde(default)]
    pub timestamp_unix_ms: u64,
    #[serde(default = "default_operation_output_level")]
    pub level: vapor_console_core::ConsoleLevel,
    #[serde(default)]
    pub source: String,
    #[serde(default)]
    pub action: String,
    #[serde(default)]
    pub process: Option<String>,
    #[serde(default)]
    pub diagnostic: Option<vapor_console_core::StructuredDiagnostic>,
    /// Original machine-readable process record behind a summarized line.
    #[serde(default)]
    pub raw_payload: Option<String>,
    pub text: String,
}

fn default_operation_output_level() -> vapor_console_core::ConsoleLevel {
    vapor_console_core::ConsoleLevel::Info
}

/// Result of a service-owned workspace editor operation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "result", content = "payload", rename_all = "kebab-case")]
pub enum WorkspaceFileResult {
    Listed {
        operation_id: String,
        files: Vec<String>,
    },
    Opened {
        operation_id: String,
        path: String,
        contents: String,
        fingerprint: String,
    },
    Saved {
        operation_id: String,
        path: String,
        fingerprint: String,
    },
    Created {
        operation_id: String,
        path: String,
    },
    CanonicalRustModuleCreated {
        operation_id: String,
        module_path: String,
        module_contents: String,
        module_fingerprint: String,
        parent_path: String,
        parent_contents: String,
        parent_fingerprint: String,
    },
    Completed {
        operation_id: String,
    },
    RememberedSources {
        operation_id: String,
        roots: Vec<String>,
    },
    UnregisteredContent {
        operation_id: String,
        content_id: String,
        version: Option<String>,
    },
}

/// Result payload for an authoring operation executed by the Studio service.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuthoringResult {
    pub operation_id: String,
    pub result: AuthoringResultKind,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "result", content = "payload", rename_all = "kebab-case")]
pub enum AuthoringResultKind {
    RegisteredSources {
        roots: Vec<String>,
        active: Option<String>,
    },
    Composition {
        id: String,
        version: Option<String>,
        kind: String,
        manifest: String,
        source: String,
        links: Vec<AuthoringCompositionLink>,
    },
    WorkshopMetadata {
        id: String,
        version: Option<String>,
        kind: String,
        manifest: String,
        source: String,
        policy: WorkshopMetadataDraft,
    },
    RuntimeOutputs {
        id: String,
        version: Option<String>,
        kind: String,
        manifest: String,
        source: String,
        binaries: Vec<String>,
        libraries: Vec<String>,
    },
    ContentValidated {
        id: String,
        #[serde(default)]
        summary: String,
    },
    ContentPackaged {
        id: String,
        selector: String,
        root: String,
        target: String,
        fingerprint: String,
        files: u64,
        bytes: u64,
        dry_run: bool,
        receipt: Option<String>,
    },
    ContentCreated {
        workspace_root: String,
        manifest: String,
        manifest_contents: String,
        files: Vec<String>,
    },
    WorkspaceCreated {
        root: String,
        files: Vec<String>,
    },
    SourceWorkspaceCreated {
        root: String,
        workspace_id: String,
        packagepack_id: String,
        files: Vec<String>,
    },
    SourceMetadataRepaired {
        write_changes: bool,
        actions: Vec<SourceMetadataRepairAction>,
    },
}

/// A single authored dependency Workshop ID repair.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceMetadataRepairAction {
    pub manifest: String,
    pub section: String,
    pub reference_id: String,
    pub workshop_id: String,
}

/// Development run currently observed by the shared Client service.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DevelopmentSessionSnapshot {
    pub id: String,
    pub configuration: String,
    pub workspace: String,
    pub address: String,
    pub state: String,
    pub profiling: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuthoringCompositionLink {
    pub id: String,
    pub relationship: String,
    pub optional: bool,
    pub version: Option<String>,
    pub workshop_id: Option<String>,
    pub reason: Option<String>,
}

/// Resolved composition plan produced by the service for a playable composition.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompositionPreviewSnapshot {
    pub composition_id: String,
    pub selector: String,
    pub nodes: Vec<CompositionPreviewNode>,
    pub blockers: Vec<String>,
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum OperationPhase {
    Queued,
    Resolving,
    Acquiring,
    Installing,
    Verifying,
    Building,
    Staging,
    Publishing,
    Running,
    Finalizing,
    Complete,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", content = "detail", rename_all = "kebab-case")]
pub enum OperationStatus {
    Running,
    Cancelling,
    Succeeded,
    Failed { message: String },
    Cancelled,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "event", content = "payload", rename_all = "kebab-case")]
pub enum ClientEvent {
    ServiceReady {
        protocol_version: u16,
    },
    Snapshot(Box<ClientSnapshot>),
    OperationChanged(OperationEvent),
    OperationOutput(Box<OperationOutputEvent>),
    WorkspaceFileResult(Box<WorkspaceFileResult>),
    LanguageServerMessage(serde_json::Value),
    LanguageServerDiagnostics(Box<crate::LanguageServerDiagnostics>),
    LanguageServerStatus {
        status: LanguageServerStatus,
        message: Option<String>,
    },
    AuthoringResult(Box<AuthoringResult>),
    DevelopmentSessionChanged {
        session: Option<DevelopmentSessionSnapshot>,
        status: String,
    },
    Telemetry(vapor_telemetry::TelemetryEvent),
    ProfileAnalysis(Result<ProfileReportSnapshot, String>),
    ServiceStopping,
    ProtocolError(crate::ServiceError),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum LanguageServerStatus {
    Ready,
    Stopped,
    Failed,
}
