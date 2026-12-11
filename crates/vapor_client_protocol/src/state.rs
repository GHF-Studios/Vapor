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
    /// Most recently requested local patch preview. Kept out of durable state.
    #[serde(default)]
    pub git_diff_preview: Option<GitDiffPreviewSnapshot>,
    /// One explicitly requested remote branch push plan. Credentials and remote
    /// URLs are intentionally excluded; the opaque token is session-scoped.
    #[serde(default)]
    pub git_push_preview: Option<GitPushPreviewSnapshot>,
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitDiffPreviewSnapshot {
    pub repository_name: String,
    pub staged: bool,
    /// Exact selected Git paths. Empty means the preview covers all paths.
    #[serde(default)]
    pub paths: Vec<String>,
    pub patch: String,
    pub truncated: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitPushPreviewSnapshot {
    pub repository_name: String,
    pub source_branch: String,
    pub source_commit: String,
    pub remote: String,
    pub destination_branch: String,
    pub destination_ref: String,
    #[serde(default)]
    pub remote_commit: Option<String>,
    #[serde(default)]
    pub commits_to_send: Vec<String>,
    pub has_local_changes: bool,
    pub confirmation_token: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SuperworkspaceRepositorySnapshot {
    pub name: String,
    pub root: String,
    pub kind: String,
    /// Current branch and local/cached branch refs, inspected by the Client service.
    #[serde(default)]
    pub current_branch: Option<String>,
    #[serde(default)]
    pub local_branches: Vec<String>,
    #[serde(default)]
    pub remote_tracking_branches: Vec<String>,
    #[serde(default)]
    pub git_error: Option<String>,
    #[serde(default)]
    pub local_changes: GitLocalChangesSnapshot,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitLocalChangesSnapshot {
    #[serde(default)]
    pub staged: Vec<String>,
    #[serde(default)]
    pub unstaged: Vec<String>,
    #[serde(default)]
    pub untracked: Vec<String>,
    #[serde(default)]
    pub conflicted: Vec<String>,
    /// Bounded merge-side data for the current unmerged paths, when the
    /// provider can identify the operation as an ordinary merge.
    #[serde(default)]
    pub conflict_details: Vec<GitMergeConflictSnapshot>,
    #[serde(default)]
    pub conflict_inspection_error: Option<String>,
    #[serde(default)]
    pub paths: Vec<GitChangePathSnapshot>,
    /// Present only when this in-progress merge matches a saved Vapor branch task.
    #[serde(default)]
    pub branch_task_merge: Option<SavedBranchTaskMergeSnapshot>,
    #[serde(default)]
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedBranchTaskMergeSnapshot {
    pub task_id: String,
    pub branch: String,
    #[serde(default)]
    pub base_branch: Option<String>,
    pub base_commit: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum GitConflictSideKindSnapshot {
    Blob,
    SubmoduleCommit,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitConflictSideSnapshot {
    pub kind: GitConflictSideKindSnapshot,
    /// Text is present only for small UTF-8 blob sides. Submodule IDs are
    /// provided separately and binary/oversized blobs are summarized.
    #[serde(default)]
    pub text: Option<String>,
    pub byte_len: usize,
    pub binary: bool,
    pub too_large: bool,
    #[serde(default)]
    pub object_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitMergeConflictSnapshot {
    pub path: String,
    /// `None` represents a deleted side, distinct from an empty file blob.
    pub base: Option<GitConflictSideSnapshot>,
    pub ours: Option<GitConflictSideSnapshot>,
    pub theirs: Option<GitConflictSideSnapshot>,
}

/// A UI-safe label paired with the exact pathspec identity used by Git.
/// Non-UTF-8 Git paths remain visible but are not selectable through the
/// current cross-platform string action protocol.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitChangePathSnapshot {
    pub id: String,
    pub display: String,
    #[serde(default)]
    pub pathspecs: Vec<String>,
    pub selectable: bool,
    #[serde(default)]
    pub staged: bool,
    #[serde(default)]
    pub unstaged: bool,
    #[serde(default)]
    pub untracked: bool,
    #[serde(default)]
    pub conflicted: bool,
}

#[cfg(test)]
mod superworkspace_repository_snapshot_tests {
    use super::SuperworkspaceRepositorySnapshot;

    #[test]
    fn older_repository_snapshots_decode_without_git_inventory() {
        let repository: SuperworkspaceRepositorySnapshot = serde_json::from_str(
            r#"{"name":"Vapor","root":"/home/example/Vapor","kind":"source"}"#,
        )
        .expect("decode an older repository snapshot");

        assert!(repository.current_branch.is_none());
        assert!(repository.local_branches.is_empty());
        assert!(repository.remote_tracking_branches.is_empty());
        assert!(repository.git_error.is_none());
        assert!(repository.local_changes.staged.is_empty());
        assert!(repository.local_changes.conflict_details.is_empty());
        assert!(repository.local_changes.conflict_inspection_error.is_none());
        assert!(repository.local_changes.branch_task_merge.is_none());
        assert!(repository.local_changes.error.is_none());
    }

    #[test]
    fn local_git_change_snapshot_round_trips_all_change_categories() {
        let repository = SuperworkspaceRepositorySnapshot {
            name: "Vapor".to_owned(),
            root: "/workspace/Vapor".to_owned(),
            kind: "source".to_owned(),
            local_changes: super::GitLocalChangesSnapshot {
                staged: vec!["staged.rs".to_owned()],
                unstaged: vec!["modified.rs".to_owned()],
                untracked: vec!["new.rs".to_owned()],
                conflicted: vec!["conflict.rs".to_owned()],
                conflict_details: vec![super::GitMergeConflictSnapshot {
                    path: "conflict.rs".to_owned(),
                    base: Some(super::GitConflictSideSnapshot {
                        kind: super::GitConflictSideKindSnapshot::Blob,
                        text: Some("base\n".to_owned()),
                        byte_len: 5,
                        binary: false,
                        too_large: false,
                        object_id: None,
                    }),
                    ours: None,
                    theirs: Some(super::GitConflictSideSnapshot {
                        kind: super::GitConflictSideKindSnapshot::SubmoduleCommit,
                        text: None,
                        byte_len: 0,
                        binary: false,
                        too_large: false,
                        object_id: Some("0123456789abcdef".to_owned()),
                    }),
                }],
                conflict_inspection_error: None,
                branch_task_merge: Some(super::SavedBranchTaskMergeSnapshot {
                    task_id: "release-flow".to_owned(),
                    branch: "task/release-flow".to_owned(),
                    base_branch: Some("dev".to_owned()),
                    base_commit: "abcdef0123456789".to_owned(),
                }),
                paths: vec![super::GitChangePathSnapshot {
                    id: "git-path-01".to_owned(),
                    display: "staged.rs".to_owned(),
                    pathspecs: vec!["staged.rs".to_owned()],
                    selectable: true,
                    staged: true,
                    unstaged: false,
                    untracked: false,
                    conflicted: false,
                }],
                error: None,
            },
            current_branch: None,
            local_branches: Vec::new(),
            remote_tracking_branches: Vec::new(),
            git_error: None,
        };

        let encoded = serde_json::to_string(&repository).expect("serialize Git snapshot");
        let decoded: SuperworkspaceRepositorySnapshot =
            serde_json::from_str(&encoded).expect("decode Git snapshot");

        assert_eq!(decoded, repository);
    }

    #[test]
    fn older_superworkspace_snapshots_decode_without_a_diff_preview() {
        let snapshot: super::SuperworkspaceSnapshot = serde_json::from_str(
            r#"{"status":"ready","root":"/home/example/Vapor","repositories":[],"error":null}"#,
        )
        .expect("decode an older Superworkspace snapshot");

        assert!(snapshot.git_diff_preview.is_none());
        assert!(snapshot.git_push_preview.is_none());
    }

    #[test]
    fn git_diff_preview_round_trips_as_transient_superworkspace_state() {
        let snapshot = super::SuperworkspaceSnapshot {
            git_diff_preview: Some(super::GitDiffPreviewSnapshot {
                repository_name: "Vapor".to_owned(),
                staged: true,
                paths: vec!["Vapor.toml".to_owned()],
                patch: "+change\n".to_owned(),
                truncated: true,
            }),
            ..super::SuperworkspaceSnapshot::default()
        };

        let encoded = serde_json::to_string(&snapshot).expect("serialize diff preview");
        let decoded: super::SuperworkspaceSnapshot =
            serde_json::from_str(&encoded).expect("deserialize diff preview");

        assert_eq!(decoded, snapshot);
    }

    #[test]
    fn older_git_diff_previews_decode_without_selected_paths() {
        let preview: super::GitDiffPreviewSnapshot = serde_json::from_str(
            r#"{"repository_name":"Vapor","staged":false,"patch":"+old\n","truncated":false}"#,
        )
        .expect("decode previous diff preview shape");

        assert!(preview.paths.is_empty());
    }

    #[test]
    fn git_push_preview_round_trips_without_remote_credentials() {
        let snapshot = super::SuperworkspaceSnapshot {
            git_push_preview: Some(super::GitPushPreviewSnapshot {
                repository_name: "Vapor-Client".to_owned(),
                source_branch: "dev".to_owned(),
                source_commit: "0123456789abcdef".to_owned(),
                remote: "origin".to_owned(),
                destination_branch: "dev".to_owned(),
                destination_ref: "refs/heads/dev".to_owned(),
                remote_commit: Some("abcdef0123456789".to_owned()),
                commits_to_send: vec!["0123456 feat: add change".to_owned()],
                has_local_changes: true,
                confirmation_token: "session-preview-token".to_owned(),
            }),
            ..super::SuperworkspaceSnapshot::default()
        };

        let encoded = serde_json::to_string(&snapshot).expect("serialize push preview");
        let decoded: super::SuperworkspaceSnapshot =
            serde_json::from_str(&encoded).expect("deserialize push preview");

        assert_eq!(decoded, snapshot);
        assert!(!encoded.contains("remote_url"));
    }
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
