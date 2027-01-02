use crate::{
    ActionProfile, AuthorityRequirement, CanonicalRustModuleKind, ContentKind, LocalCapability,
    ProfileAnalysisOptions, WorkflowTier,
};
pub use crate::{CompositionAction, LibraryAction};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "family", content = "action", rename_all = "kebab-case")]
pub enum ClientAction {
    Catalog(CatalogAction),
    Composition(CompositionAction),
    Library(LibraryAction),
    Workspace(WorkspaceAction),
    LanguageServer(LanguageServerAction),
    Authoring(AuthoringAction),
    Workshop(WorkshopAction),
    Publishing(PublishingAction),
    Developer(DeveloperAction),
    Session(SessionAction),
}

/// An operation on the Vapor-managed language server attached to this client.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "kebab-case")]
pub enum LanguageServerAction {
    /// Start the installation's pinned Rust Analyzer for the opened workspace.
    Start { workspace_root: String },
    /// Stop the language server owned by this connected client.
    Stop,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "kebab-case")]
pub enum SessionAction {
    CheckpointLocalState {
        editor_drafts: Option<String>,
        operation_history: Option<String>,
    },
    CancelOperation {
        operation_id: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "kebab-case")]
pub enum CatalogAction {
    Refresh,
    DiscoverContentProjects,
    Search {
        query: String,
    },
    Inspect {
        content_id: String,
        version: Option<String>,
    },
    AdoptWorkspaceProject {
        path: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "kebab-case")]
pub enum WorkspaceAction {
    InitializeSuperworkspace,
    SetSuperworkspaceLocation {
        root: String,
    },
    DiscoverSuperworkspaceRepositories,
    AcquireSuperworkspaceRepositories {
        repository_names: Vec<String>,
    },
    /// Refresh local branch and working-tree facts for registered repositories.
    RefreshSuperworkspaceGitState,
    /// Preview a staged or unstaged local patch from one registered repository.
    InspectGitDiff {
        repository_name: String,
        staged: bool,
        #[serde(default)]
        paths: Vec<String>,
    },
    /// Stage only explicitly selected paths in one registered repository.
    StageGitPaths {
        repository_name: String,
        paths: Vec<String>,
    },
    /// Unstage only explicitly selected paths without changing worktree files.
    UnstageGitPaths {
        repository_name: String,
        paths: Vec<String>,
    },
    /// Commit only explicitly selected, staged paths in one repository.
    CommitGitPaths {
        repository_name: String,
        message: String,
        paths: Vec<String>,
    },
    /// Preview a one-ref remote branch push; this contacts the selected remote.
    PreviewBranchPush {
        repository_name: String,
        remote: String,
        destination_branch: String,
    },
    /// Push only the previously previewed branch update after explicit confirmation.
    ConfirmBranchPush {
        repository_name: String,
        remote: String,
        destination_branch: String,
        confirmation_token: String,
    },
    /// Create a branch in a named repository from the registered Vapor
    /// Superworkspace without switching the repository's current checkout.
    CreateLocalBranch {
        repository_name: String,
        branch: String,
        from: Option<String>,
    },
    /// Switch a named Superworkspace repository to an existing local branch.
    CheckoutLocalBranch {
        repository_name: String,
        branch: String,
    },
    /// Resolve exactly one path from an active merge using an explicit side.
    /// This stages the chosen side but never commits or continues the merge.
    ResolveGitMergeConflict {
        repository_name: String,
        path: String,
        choice: GitConflictChoice,
    },
    /// Finish the merge that integrates one registered Vapor branch task.
    /// The service verifies the saved task provenance before committing.
    ContinueBranchTaskMerge {
        task_id: String,
        repository_name: String,
    },
    /// Abort the in-progress merge only when it matches the saved task link.
    AbortBranchTaskMerge {
        task_id: String,
        repository_name: String,
    },
    Discover {
        root: String,
    },
    DiscoverWorkspace {
        root: String,
    },
    Open {
        root: String,
    },
    Validate,
    BuildDocumentation,
    PublishDocumentation,
    RunTool {
        operation: WorkspaceToolOperation,
        #[serde(default)]
        project_selection: WorkspaceProjectSelection,
        #[serde(default)]
        target_triples: Vec<String>,
    },
    /// Execute a repository-authored task through Vapor's shared task engine.
    RunTask {
        name: String,
        #[serde(default)]
        preview: bool,
    },
    /// Run an authored workspace configuration through the shared Client service.
    RunConfiguration {
        workspace_root: String,
        configuration: String,
        #[serde(default)]
        profiling: bool,
    },
    /// Promote already-built application outputs into the local Vapor installation.
    DeployApplication {
        #[serde(default)]
        target_triples: Vec<String>,
        #[serde(default)]
        skip_documentation: bool,
        /// Promote release-profile build outputs instead of debug-profile outputs.
        #[serde(default)]
        release: bool,
    },
    /// Build release outputs and stage the local first-party application package.
    PackageApplication {
        #[serde(default)]
        target_triples: Vec<String>,
    },
    Clean {
        confirmed_workspace_root: String,
    },
    Remember,
    Create {
        root: String,
        name: String,
    },
    AdoptProject {
        path: String,
    },
    UnregisterProject {
        project_id: String,
    },
    ListFiles {
        path: String,
    },
    OpenFile {
        path: String,
    },
    SaveFile {
        path: String,
        expected_fingerprint: String,
        contents: String,
    },
    CreateFile {
        path: String,
        contents: String,
    },
    /// Create a canonical Rust module and add its declaration to the current parent.
    CreateCanonicalRustModule {
        parent_path: String,
        expected_parent_fingerprint: String,
        module_kind: CanonicalRustModuleKind,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum GitConflictChoice {
    Ours,
    Theirs,
}

/// Managed development action for an opened workspace.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum WorkspaceToolOperation {
    /// Refresh Cargo.lock from the Vapor-managed local registry cache.
    ResolveLockfile,
    /// Format workspace Rust source.
    Format,
    /// Type-check the workspace.
    Check,
    /// Run workspace tests.
    Test,
    /// Build the workspace.
    Build,
    /// Build optimized release artifacts.
    BuildRelease,
    /// Check formatting, compile, test, lint, and build documentation.
    Validate,
}

/// Selects Cargo projects for a managed workspace tool operation.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "selection", content = "name", rename_all = "kebab-case")]
pub enum WorkspaceProjectSelection {
    /// Every Cargo project declared by the workspace.
    #[default]
    All,
    /// Projects that declare runtime binaries for local deployment.
    Installable,
    /// One project selected by its declared workspace name.
    Named(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "kebab-case")]
pub enum AuthoringAction {
    ListRegisteredSources,
    RememberSource {
        root: String,
    },
    OpenSource {
        root: String,
    },
    ForgetSource {
        root: String,
    },
    CloseSource,
    LoadComposition {
        project_id: String,
    },
    SaveComposition {
        project_id: String,
        expected_fingerprint: String,
        dependencies: Vec<CompositionDependency>,
    },
    LoadWorkshopMetadata {
        project_id: String,
    },
    SaveWorkshopMetadata {
        project_id: String,
        expected_fingerprint: String,
        app_id: Option<u32>,
        published_file_id: Option<String>,
        visibility: Option<String>,
        title: Option<String>,
        description: Option<String>,
        tags: Vec<String>,
        change_note: Option<String>,
    },
    LoadRuntimeOutputs {
        project_id: String,
    },
    ValidateContent {
        project_id: String,
    },
    PackageContent {
        selector: String,
        #[serde(default)]
        target_triples: Vec<String>,
        #[serde(default)]
        dry_run: bool,
    },
    SaveRuntimeOutputs {
        project_id: String,
        expected_fingerprint: String,
        binaries: Vec<String>,
        libraries: Vec<String>,
    },
    CreateContent {
        workspace_root: String,
        kind: String,
        id: String,
        version: String,
        dependencies: Vec<String>,
        #[serde(default)]
        optional_dependencies: Vec<String>,
        workshop: WorkshopMetadataDraft,
    },
    ForkContent {
        workspace_root: String,
        content_id: String,
        name: String,
    },
    CreateWorkspace {
        parent: String,
        organization: String,
        name: String,
    },
    InitializeSourceWorkspace {
        path: String,
        organization: String,
        name: String,
        app_id: Option<u32>,
    },
    RepairSourceMetadata {
        workspace_root: String,
        write_changes: bool,
    },
}

/// Editable Workshop publication metadata supplied with authored content.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkshopMetadataDraft {
    pub app_id: Option<u32>,
    pub published_file_id: Option<String>,
    pub visibility: Option<String>,
    pub title: Option<String>,
    pub description: Option<String>,
    pub tags: Vec<String>,
    pub change_note: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompositionDependency {
    pub project_id: String,
    pub relationship: String,
    pub version_requirement: Option<String>,
    pub workshop_id: Option<String>,
    pub optional: bool,
    pub reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "kebab-case")]
pub enum WorkshopAction {
    Search {
        query: String,
        page: u32,
        #[serde(default)]
        content_kind: Option<ContentKind>,
        #[serde(default)]
        required_tags: Vec<String>,
    },
    LoadSubscriptions,
    Subscribe {
        item_ids: Vec<String>,
    },
    Unsubscribe {
        item_ids: Vec<String>,
    },
    Acquire {
        item_ids: Vec<String>,
    },
    Stage {
        #[serde(alias = "project_id")]
        selector: String,
        #[serde(default)]
        target_triples: Vec<String>,
    },
    StageBatch {
        selectors: Vec<String>,
        #[serde(default)]
        target_triples: Vec<String>,
    },
    Publish {
        review_id: String,
        #[serde(default)]
        account: String,
        confirmation: String,
        #[serde(default)]
        change_note: String,
    },
    PublishBatch {
        review_id: String,
        #[serde(default)]
        account: String,
        confirmation: String,
        #[serde(default)]
        change_note: String,
    },
    DiscardReview,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "kebab-case")]
pub enum PublishingAction {
    StageApplication {
        account: String,
        branch: Option<String>,
        description: String,
        runtime_targets: Vec<String>,
    },
    PublishApplication {
        review_id: String,
        confirmation: String,
    },
    DiscardApplicationReview,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "kebab-case")]
pub enum DeveloperAction {
    RefreshInstallationRole,
    PromoteInstallationRole {
        target: String,
    },
    DemoteInstallationRole {
        target: String,
    },
    SubscribeTelemetry {
        enabled: bool,
    },
    OpenProfiler,
    RefreshProfileTraces,
    ImportProfileTrace {
        path: String,
    },
    AnalyzeProfileTrace {
        trace_id: String,
        options: ProfileAnalysisOptions,
    },
}

impl ClientAction {
    /// Classify this operation and list its local and external prerequisites.
    ///
    /// The workflow tier is used for progressive product navigation only.
    /// Service handlers must still validate the declared prerequisites and
    /// operation-specific policy before performing effects.
    pub const fn profile(&self) -> ActionProfile {
        const RUST: &[LocalCapability] = &[LocalCapability::ManagedRustToolchain];
        const RUST_ANALYZER: &[LocalCapability] = &[LocalCapability::RustAnalyzer];
        const TRACY: &[LocalCapability] = &[LocalCapability::TracyProfiler];
        const WORKSHOP_PUBLISHER: &[AuthorityRequirement] =
            &[AuthorityRequirement::WorkshopPublisher];
        const APPLICATION_PUBLISHER: &[AuthorityRequirement] =
            &[AuthorityRequirement::ApplicationPublisher];

        match self {
            Self::Catalog(action) => match action {
                CatalogAction::Refresh
                | CatalogAction::Search { .. }
                | CatalogAction::Inspect { .. } => ActionProfile::new(WorkflowTier::Player),
                CatalogAction::DiscoverContentProjects
                | CatalogAction::AdoptWorkspaceProject { .. } => ActionProfile::developer(),
            },
            Self::Composition(action) => match action {
                CompositionAction::Create { .. }
                | CompositionAction::CreateFromContent { .. }
                | CompositionAction::Duplicate { .. }
                | CompositionAction::Rename { .. }
                | CompositionAction::Remove { .. }
                | CompositionAction::SetRoot { .. }
                | CompositionAction::ResolveDefaultRoot { .. }
                | CompositionAction::SetLaunchArguments { .. }
                | CompositionAction::AdoptVerifiedGraph { .. }
                | CompositionAction::InvalidateContent { .. }
                | CompositionAction::Preview { .. } => ActionProfile::developer(),
                CompositionAction::RunSource { .. } => ActionProfile::developer(),
                CompositionAction::Select { .. }
                | CompositionAction::Install { .. }
                | CompositionAction::Verify { .. }
                | CompositionAction::Repair { .. }
                | CompositionAction::Update { .. }
                | CompositionAction::Launch { .. } => ActionProfile::new(WorkflowTier::Player),
            },
            Self::Library(_) => ActionProfile::new(WorkflowTier::Player),
            Self::Workspace(action) => {
                let profile = ActionProfile::developer();
                match action {
                    // Opening a workspace only selects source context. The
                    // action itself does not mutate workspace files or invoke
                    // developer tooling; those actions enforce their own
                    // capabilities when dispatched.
                    WorkspaceAction::Open { .. }
                    | WorkspaceAction::RefreshSuperworkspaceGitState => {
                        ActionProfile::new(WorkflowTier::Developer)
                    }
                    WorkspaceAction::RunTool {
                        operation: WorkspaceToolOperation::BuildRelease,
                        ..
                    } => ActionProfile::new(WorkflowTier::Developer).with_local_capabilities(RUST),
                    WorkspaceAction::RunTask { preview: true, .. } => profile,
                    WorkspaceAction::RunTask { preview: false, .. } => {
                        profile.with_local_capabilities(RUST)
                    }
                    WorkspaceAction::RunTool { .. }
                    | WorkspaceAction::BuildDocumentation
                    | WorkspaceAction::RunConfiguration { .. }
                    | WorkspaceAction::DeployApplication { .. }
                    | WorkspaceAction::PackageApplication { .. }
                    | WorkspaceAction::Validate => profile.with_local_capabilities(RUST),
                    _ => profile,
                }
            }
            Self::LanguageServer(action) => {
                let profile = ActionProfile::developer();
                match action {
                    LanguageServerAction::Start { .. } => {
                        profile.with_local_capabilities(RUST_ANALYZER)
                    }
                    LanguageServerAction::Stop => profile,
                }
            }
            Self::Authoring(action) => match action {
                AuthoringAction::LoadComposition { .. }
                | AuthoringAction::SaveComposition { .. } => ActionProfile::developer(),
                AuthoringAction::PackageContent { .. } => {
                    ActionProfile::developer().with_local_capabilities(RUST)
                }
                AuthoringAction::ValidateContent { .. } => {
                    ActionProfile::developer().with_local_capabilities(RUST)
                }
                _ => ActionProfile::developer(),
            },
            Self::Workshop(action) => match action {
                WorkshopAction::Search { .. }
                | WorkshopAction::LoadSubscriptions
                | WorkshopAction::Subscribe { .. }
                | WorkshopAction::Unsubscribe { .. }
                | WorkshopAction::Acquire { .. } => ActionProfile::new(WorkflowTier::Player),
                WorkshopAction::Stage { .. } | WorkshopAction::StageBatch { .. } => {
                    ActionProfile::developer().with_local_capabilities(RUST)
                }
                WorkshopAction::Publish { .. } | WorkshopAction::PublishBatch { .. } => {
                    ActionProfile::developer().with_authority(WORKSHOP_PUBLISHER)
                }
                WorkshopAction::DiscardReview => ActionProfile::developer(),
            },
            Self::Publishing(action) => match action {
                PublishingAction::StageApplication { .. } => ActionProfile::developer(),
                PublishingAction::PublishApplication { .. } => {
                    ActionProfile::developer().with_authority(APPLICATION_PUBLISHER)
                }
                PublishingAction::DiscardApplicationReview => ActionProfile::developer(),
            },
            Self::Developer(action) => {
                let profile = ActionProfile::developer();
                match action {
                    DeveloperAction::OpenProfiler => profile.with_local_capabilities(TRACY),
                    _ => profile,
                }
            }
            Self::Session(_) => ActionProfile::new(WorkflowTier::Player),
        }
    }

    /// The minimum product workflow that contains this action.
    pub const fn workflow_tier(&self) -> WorkflowTier {
        self.profile().workflow_tier
    }

    /// Stable diagnostic identifier for the semantic action.
    pub fn id(&self) -> &'static str {
        match self {
            Self::Catalog(action) => match action {
                CatalogAction::Refresh => "catalog.refresh",
                CatalogAction::DiscoverContentProjects => "catalog.discover-content-projects",
                CatalogAction::Search { .. } => "catalog.search",
                CatalogAction::Inspect { .. } => "catalog.inspect",
                CatalogAction::AdoptWorkspaceProject { .. } => "catalog.adopt-workspace-project",
            },
            Self::Library(action) => match action {
                LibraryAction::SetAutoInstall { .. } => "library.set-auto-install",
                LibraryAction::Install { .. } => "library.install",
                LibraryAction::Acquire { .. } => "library.acquire",
                LibraryAction::ValidateArtifacts { .. } => "library.validate-artifacts",
                LibraryAction::Update { .. } => "library.update",
                LibraryAction::Verify { .. } => "library.verify",
                LibraryAction::Repair { .. } => "library.repair",
                LibraryAction::Disable { .. } => "library.disable",
                LibraryAction::Enable { .. } => "library.enable",
                LibraryAction::Uninstall { .. } => "library.uninstall",
            },
            Self::Composition(action) => match action {
                CompositionAction::Create { .. } => "composition.create",
                CompositionAction::CreateFromContent { .. } => "composition.create-from-content",
                CompositionAction::Duplicate { .. } => "composition.duplicate",
                CompositionAction::Rename { .. } => "composition.rename",
                CompositionAction::Remove { .. } => "composition.remove",
                CompositionAction::Select { .. } => "composition.select",
                CompositionAction::SetRoot { .. } => "composition.set-root",
                CompositionAction::ResolveDefaultRoot { .. } => "composition.resolve-default-root",
                CompositionAction::SetLaunchArguments { .. } => "composition.set-launch-arguments",
                CompositionAction::AdoptVerifiedGraph { .. } => "composition.adopt-verified-graph",
                CompositionAction::InvalidateContent { .. } => "composition.invalidate-content",
                CompositionAction::Preview { .. } => "composition.preview",
                CompositionAction::Install { .. } => "composition.install",
                CompositionAction::Verify { .. } => "composition.verify",
                CompositionAction::Repair { .. } => "composition.repair",
                CompositionAction::Update { .. } => "composition.update",
                CompositionAction::Launch { .. } => "composition.launch",
                CompositionAction::RunSource { .. } => "composition.run-source",
            },
            Self::Workspace(action) => match action {
                WorkspaceAction::InitializeSuperworkspace => "workspace.initialize-superworkspace",
                WorkspaceAction::SetSuperworkspaceLocation { .. } => {
                    "workspace.set-superworkspace-location"
                }
                WorkspaceAction::DiscoverSuperworkspaceRepositories => {
                    "workspace.discover-superworkspace-repositories"
                }
                WorkspaceAction::AcquireSuperworkspaceRepositories { .. } => {
                    "workspace.acquire-superworkspace-repositories"
                }
                WorkspaceAction::RefreshSuperworkspaceGitState => {
                    "workspace.refresh-superworkspace-git-state"
                }
                WorkspaceAction::InspectGitDiff { .. } => "workspace.inspect-git-diff",
                WorkspaceAction::StageGitPaths { .. } => "workspace.stage-git-paths",
                WorkspaceAction::UnstageGitPaths { .. } => "workspace.unstage-git-paths",
                WorkspaceAction::CommitGitPaths { .. } => "workspace.commit-git-paths",
                WorkspaceAction::PreviewBranchPush { .. } => "workspace.preview-branch-push",
                WorkspaceAction::ConfirmBranchPush { .. } => "workspace.confirm-branch-push",
                WorkspaceAction::CreateLocalBranch { .. } => "workspace.create-local-branch",
                WorkspaceAction::CheckoutLocalBranch { .. } => "workspace.checkout-local-branch",
                WorkspaceAction::ResolveGitMergeConflict { .. } => {
                    "workspace.resolve-git-merge-conflict"
                }
                WorkspaceAction::ContinueBranchTaskMerge { .. } => {
                    "workspace.continue-branch-task-merge"
                }
                WorkspaceAction::AbortBranchTaskMerge { .. } => "workspace.abort-branch-task-merge",
                WorkspaceAction::Discover { .. } => "workspace.discover",
                WorkspaceAction::DiscoverWorkspace { .. } => "workspace.discover-workspace",
                WorkspaceAction::Open { .. } => "workspace.open",
                WorkspaceAction::Validate => "workspace.validate",
                WorkspaceAction::BuildDocumentation => "workspace.build-documentation",
                WorkspaceAction::PublishDocumentation => "workspace.publish-documentation",
                WorkspaceAction::RunTool { operation, .. } => match operation {
                    WorkspaceToolOperation::Format => "workspace.fmt",
                    WorkspaceToolOperation::ResolveLockfile => "workspace.resolve-lockfile",
                    WorkspaceToolOperation::Check => "workspace.check",
                    WorkspaceToolOperation::Test => "workspace.test",
                    WorkspaceToolOperation::Build => "workspace.build",
                    WorkspaceToolOperation::BuildRelease => "workspace.build-release",
                    WorkspaceToolOperation::Validate => "workspace.validate",
                },
                WorkspaceAction::RunTask { preview: true, .. } => "workspace.preview-task",
                WorkspaceAction::RunTask { preview: false, .. } => "workspace.run-task",
                WorkspaceAction::RunConfiguration { .. } => "workspace.run-configuration",
                WorkspaceAction::DeployApplication { .. } => "workspace.deploy-application",
                WorkspaceAction::PackageApplication { .. } => "workspace.package-application",
                WorkspaceAction::Clean { .. } => "workspace.clean",
                WorkspaceAction::Remember => "workspace.remember",
                WorkspaceAction::Create { .. } => "workspace.create",
                WorkspaceAction::AdoptProject { .. } => "workspace.adopt-project",
                WorkspaceAction::UnregisterProject { .. } => "workspace.unregister-project",
                WorkspaceAction::ListFiles { .. } => "workspace.list-files",
                WorkspaceAction::OpenFile { .. } => "workspace.open-file",
                WorkspaceAction::SaveFile { .. } => "workspace.save-file",
                WorkspaceAction::CreateFile { .. } => "workspace.create-file",
                WorkspaceAction::CreateCanonicalRustModule { .. } => {
                    "workspace.create-canonical-rust-module"
                }
            },
            Self::LanguageServer(action) => match action {
                LanguageServerAction::Start { .. } => "language-server.start",
                LanguageServerAction::Stop => "language-server.stop",
            },
            Self::Authoring(action) => match action {
                AuthoringAction::ListRegisteredSources => "authoring.list-registered-sources",
                AuthoringAction::RememberSource { .. } => "authoring.remember-source",
                AuthoringAction::OpenSource { .. } => "authoring.open-source",
                AuthoringAction::ForgetSource { .. } => "authoring.forget-source",
                AuthoringAction::CloseSource => "authoring.close-source",
                AuthoringAction::LoadComposition { .. } => "authoring.load-composition",
                AuthoringAction::SaveComposition { .. } => "authoring.save-composition",
                AuthoringAction::LoadWorkshopMetadata { .. } => "authoring.load-workshop-metadata",
                AuthoringAction::SaveWorkshopMetadata { .. } => "authoring.save-workshop-metadata",
                AuthoringAction::LoadRuntimeOutputs { .. } => "authoring.load-runtime-outputs",
                AuthoringAction::ValidateContent { .. } => "authoring.validate-content",
                AuthoringAction::PackageContent { .. } => "authoring.package-content",
                AuthoringAction::SaveRuntimeOutputs { .. } => "authoring.save-runtime-outputs",
                AuthoringAction::CreateContent { .. } => "authoring.create-content",
                AuthoringAction::ForkContent { .. } => "authoring.fork-content",
                AuthoringAction::CreateWorkspace { .. } => "authoring.create-workspace",
                AuthoringAction::InitializeSourceWorkspace { .. } => {
                    "authoring.initialize-source-workspace"
                }
                AuthoringAction::RepairSourceMetadata { .. } => "authoring.repair-source-metadata",
            },
            Self::Workshop(action) => match action {
                WorkshopAction::Search { .. } => "workshop.search",
                WorkshopAction::LoadSubscriptions => "workshop.load-subscriptions",
                WorkshopAction::Subscribe { .. } => "workshop.subscribe",
                WorkshopAction::Unsubscribe { .. } => "workshop.unsubscribe",
                WorkshopAction::Acquire { .. } => "workshop.acquire",
                WorkshopAction::Stage { .. } => "workshop.stage",
                WorkshopAction::StageBatch { .. } => "workshop.stage-batch",
                WorkshopAction::Publish { .. } => "workshop.publish",
                WorkshopAction::PublishBatch { .. } => "workshop.publish-batch",
                WorkshopAction::DiscardReview => "workshop.discard-review",
            },
            Self::Publishing(action) => match action {
                PublishingAction::StageApplication { .. } => "publishing.stage-application",
                PublishingAction::PublishApplication { .. } => "publishing.publish-application",
                PublishingAction::DiscardApplicationReview => {
                    "publishing.discard-application-review"
                }
            },
            Self::Developer(action) => match action {
                DeveloperAction::RefreshInstallationRole => "developer.refresh-installation-role",
                DeveloperAction::PromoteInstallationRole { .. } => {
                    "developer.promote-installation-role"
                }
                DeveloperAction::DemoteInstallationRole { .. } => {
                    "developer.demote-installation-role"
                }
                DeveloperAction::SubscribeTelemetry { .. } => "developer.subscribe-telemetry",
                DeveloperAction::OpenProfiler => "developer.open-profiler",
                DeveloperAction::RefreshProfileTraces => "developer.refresh-profile-traces",
                DeveloperAction::ImportProfileTrace { .. } => "developer.import-profile-trace",
                DeveloperAction::AnalyzeProfileTrace { .. } => "developer.analyze-profile-trace",
            },
            Self::Session(SessionAction::CheckpointLocalState { .. }) => {
                "session.checkpoint-local-state"
            }
            Self::Session(SessionAction::CancelOperation { .. }) => "session.cancel-operation",
        }
    }
}

#[cfg(test)]
mod workflow_tests {
    use super::{
        AuthoringAction, AuthorityRequirement, ClientAction, CompositionAction, GitConflictChoice,
        LanguageServerAction, LocalCapability, SessionAction, WorkflowTier, WorkshopAction,
        WorkspaceAction,
    };

    #[test]
    fn actions_are_classified_by_their_user_workflow() {
        assert_eq!(
            ClientAction::Workshop(WorkshopAction::LoadSubscriptions).workflow_tier(),
            WorkflowTier::Player
        );
        assert_eq!(
            ClientAction::Composition(CompositionAction::Create {
                name: "My composition".to_owned(),
            })
            .workflow_tier(),
            WorkflowTier::Developer
        );
        assert_eq!(
            ClientAction::Workspace(WorkspaceAction::OpenFile {
                path: "src/lib.rs".to_owned(),
            })
            .workflow_tier(),
            WorkflowTier::Developer
        );
        assert_eq!(
            ClientAction::Authoring(AuthoringAction::CreateWorkspace {
                parent: "/tmp".to_owned(),
                organization: "example".to_owned(),
                name: "demo".to_owned(),
            })
            .workflow_tier(),
            WorkflowTier::Developer
        );
        assert_eq!(
            ClientAction::Session(SessionAction::CheckpointLocalState {
                editor_drafts: None,
                operation_history: None,
            })
            .workflow_tier(),
            WorkflowTier::Player
        );
        assert_eq!(
            ClientAction::LanguageServer(LanguageServerAction::Start {
                workspace_root: "/workspace".to_owned(),
            })
            .profile()
            .local_capabilities,
            &[LocalCapability::RustAnalyzer]
        );
        assert_eq!(
            ClientAction::Workshop(WorkshopAction::Publish {
                review_id: "review".to_owned(),
                account: "publisher".to_owned(),
                confirmation: "PUBLISH".to_owned(),
                change_note: String::new(),
            })
            .profile()
            .authority,
            &[AuthorityRequirement::WorkshopPublisher]
        );
    }

    #[test]
    fn release_build_uses_build_toolchain_without_requiring_developer_role() {
        let open_workspace = ClientAction::Workspace(WorkspaceAction::Open {
            root: "/workspace".to_owned(),
        })
        .profile();
        assert_eq!(open_workspace.workflow_tier, WorkflowTier::Developer);
        assert!(!open_workspace.requires_developer_role);
        assert!(open_workspace.local_capabilities.is_empty());

        let profile = ClientAction::Workspace(WorkspaceAction::RunTool {
            operation: super::WorkspaceToolOperation::BuildRelease,
            project_selection: Default::default(),
            target_triples: Vec::new(),
        })
        .profile();

        assert_eq!(profile.workflow_tier, WorkflowTier::Developer);
        assert!(!profile.requires_developer_role);
        assert_eq!(
            profile.local_capabilities,
            &[LocalCapability::ManagedRustToolchain]
        );

        let full_developer_profile = ClientAction::Workspace(WorkspaceAction::RunConfiguration {
            workspace_root: "/workspace".to_owned(),
            configuration: "default".to_owned(),
            profiling: false,
        })
        .profile();
        assert!(full_developer_profile.requires_developer_role);
    }

    #[test]
    fn task_execution_requires_managed_rust_but_preview_does_not() {
        let preview = ClientAction::Workspace(WorkspaceAction::RunTask {
            name: "check".to_owned(),
            preview: true,
        })
        .profile();
        assert!(preview.requires_developer_role);
        assert!(preview.local_capabilities.is_empty());

        let execution = ClientAction::Workspace(WorkspaceAction::RunTask {
            name: "check".to_owned(),
            preview: false,
        })
        .profile();
        assert!(execution.requires_developer_role);
        assert_eq!(
            execution.local_capabilities,
            &[LocalCapability::ManagedRustToolchain]
        );
    }

    #[test]
    fn shared_branch_actions_are_developer_actions_with_stable_ids() {
        let create = ClientAction::Workspace(WorkspaceAction::CreateLocalBranch {
            repository_name: "Vapor-Client".to_owned(),
            branch: "feature/example".to_owned(),
            from: None,
        });
        assert_eq!(create.id(), "workspace.create-local-branch");
        assert!(create.profile().requires_developer_role);

        let checkout = ClientAction::Workspace(WorkspaceAction::CheckoutLocalBranch {
            repository_name: "Vapor-Client".to_owned(),
            branch: "dev".to_owned(),
        });
        assert_eq!(checkout.id(), "workspace.checkout-local-branch");
        assert!(checkout.profile().requires_developer_role);

        let diff = ClientAction::Workspace(WorkspaceAction::InspectGitDiff {
            repository_name: "Vapor".to_owned(),
            staged: true,
            paths: Vec::new(),
        });
        assert_eq!(diff.id(), "workspace.inspect-git-diff");
        assert!(diff.profile().requires_developer_role);

        let push_preview = ClientAction::Workspace(WorkspaceAction::PreviewBranchPush {
            repository_name: "Vapor-Client".to_owned(),
            remote: "origin".to_owned(),
            destination_branch: "dev".to_owned(),
        });
        assert_eq!(push_preview.id(), "workspace.preview-branch-push");
        assert!(push_preview.profile().requires_developer_role);

        let push_confirm = ClientAction::Workspace(WorkspaceAction::ConfirmBranchPush {
            repository_name: "Vapor-Client".to_owned(),
            remote: "origin".to_owned(),
            destination_branch: "dev".to_owned(),
            confirmation_token: "preview-token".to_owned(),
        });
        assert_eq!(push_confirm.id(), "workspace.confirm-branch-push");
        assert!(push_confirm.profile().requires_developer_role);

        let resolve = ClientAction::Workspace(WorkspaceAction::ResolveGitMergeConflict {
            repository_name: "Vapor".to_owned(),
            path: "src/lib.rs".to_owned(),
            choice: GitConflictChoice::Theirs,
        });
        assert_eq!(resolve.id(), "workspace.resolve-git-merge-conflict");
        assert!(resolve.profile().requires_developer_role);

        let continue_merge = ClientAction::Workspace(WorkspaceAction::ContinueBranchTaskMerge {
            task_id: "release-flow".to_owned(),
            repository_name: "Vapor-Client".to_owned(),
        });
        assert_eq!(continue_merge.id(), "workspace.continue-branch-task-merge");
        assert!(continue_merge.profile().requires_developer_role);

        let abort_merge = ClientAction::Workspace(WorkspaceAction::AbortBranchTaskMerge {
            task_id: "release-flow".to_owned(),
            repository_name: "Vapor-Client".to_owned(),
        });
        assert_eq!(abort_merge.id(), "workspace.abort-branch-task-merge");
        assert!(abort_merge.profile().requires_developer_role);
    }
}
