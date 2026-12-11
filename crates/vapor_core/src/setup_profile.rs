//! Read-only, secret-free inventory of a local Vapor Developer setup.
//!
//! The inventory describes observed local state and reports local drift. It
//! never copies source or build data, reads credential contents, or runs a
//! mutating provider operation. Git inspection is performed only through the
//! host-installed Git provider.

use crate::{
    BuildToolchainStatus, ManagedToolchain, VaporInstallation, VaporRole,
    product_layout::{StandaloneProductLayout, VaporUserDataLayout},
    source::{self, SourceState},
    superworkspace::{SuperworkspaceRepositoryKind, VaporSuperworkspace},
};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    env, fs,
    path::{Path, PathBuf},
};

const PROFILE_SCHEMA: u32 = 4;
const PORTABLE_PROFILE_SCHEMA: u32 = 4;
const LEGACY_PORTABLE_PROFILE_SCHEMA: u32 = 3;

/// A point-in-time, non-secret description of the current Vapor setup.
#[derive(Debug, Clone, Serialize)]
pub struct DeveloperSetupInventory {
    pub schema: u32,
    pub host: HostIdentity,
    pub roots: SetupRoots,
    pub installation: InstallationInventory,
    pub role: RoleInventory,
    pub sources: SourceInventory,
    pub host_prerequisites: Vec<HostPrerequisiteInventory>,
    pub managed_tools: Vec<ManagedToolInventory>,
    pub integrations: IntegrationInventory,
    pub derived_data: Vec<DerivedDataInventory>,
    /// Human-readable reasons why part of the inventory could not be resolved.
    /// Messages intentionally omit command output, credentials, and source
    /// file contents.
    pub diagnostics: Vec<String>,
}

/// Portable desired-state summary, intentionally separate from the
/// host-specific observation inventory. It contains repository pins and
/// provider identities, never local roots, credentials, or build-cache paths.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PortableDeveloperSetupProfile {
    pub schema: u32,
    pub role: String,
    pub active_release: Option<String>,
    pub toolchain_pin: Option<ToolchainInventory>,
    pub sources_complete: bool,
    pub superworkspace: Option<PortableSuperworkspaceProfile>,
    #[serde(default)]
    pub host_prerequisites: Vec<PortableHostPrerequisite>,
    pub managed_tools: Vec<PortableManagedTool>,
    pub derived_data: Vec<PortableDerivedData>,
    pub diagnostics: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PortableSuperworkspaceProfile {
    pub repositories: Vec<PortableRepositoryPin>,
    pub registered_sources: Vec<String>,
    pub active_source: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PortableRepositoryPin {
    pub relative_path: String,
    pub remote_url: Option<String>,
    /// The clean commit actually checked out on the export machine. This is
    /// the commit restore checks out, even when a submodule differs from its
    /// parent's gitlink.
    pub commit: Option<String>,
    /// Parent-declared gitlink for nested repositories. A mismatch with
    /// `commit` is preserved as source-state drift rather than discarded.
    #[serde(default)]
    pub expected_commit: Option<String>,
    /// Dirty file contents are never captured; restore checks out this commit.
    pub local_changes_excluded: bool,
    pub submodules: Vec<PortableRepositoryPin>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PortableManagedTool {
    pub provider: String,
    pub version: Option<String>,
    pub installed_on_export_host: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PortableHostPrerequisite {
    pub provider: String,
    pub version: Option<String>,
    pub installed_on_export_host: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PortableDerivedData {
    pub kind: String,
    pub present_on_export_host: bool,
    /// Cargo targets/caches are host-local and restored separately.
    pub transferable: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct HostIdentity {
    pub operating_system: String,
    pub architecture: String,
    pub abi: String,
    pub target_triple: String,
}

/// Effective locations as resolved by the running installation. Source
/// repository paths inside the source tree are represented relative to the
/// Superworkspace; root paths are included because they are the setup contract.
#[derive(Debug, Clone, Serialize)]
pub struct SetupRoots {
    /// Root of the active immutable Vapor App Instance, not the Superworkspace.
    pub app_instance_root: PathBuf,
    pub user_data: PathBuf,
    pub state: PathBuf,
    pub superworkspace: Option<PathBuf>,
    pub sources: Option<PathBuf>,
    pub cargo_home: PathBuf,
    pub rustup_home: PathBuf,
    pub cargo_targets: PathBuf,
    pub build_cache: PathBuf,
    pub output: PathBuf,
    pub app_releases: PathBuf,
}

#[derive(Debug, Clone, Serialize)]
pub struct InstallationInventory {
    pub resolution_source: String,
    pub active_release: Option<String>,
    pub active_release_present: bool,
    pub toolchain_pin: Option<ToolchainInventory>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolchainInventory {
    pub schema: Option<u32>,
    pub channel: String,
    pub version: String,
    pub date: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct RoleInventory {
    pub role: String,
    pub state_present: bool,
    pub valid: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct SourceInventory {
    pub registered_superworkspace: Option<PathBuf>,
    pub active_source: Option<SourceReference>,
    pub known_source_count: usize,
    pub registered_sources: Vec<RegisteredSourceInventory>,
    pub repositories: Vec<RepositoryInventory>,
    pub complete: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct RegisteredSourceInventory {
    /// Path relative to the registered Superworkspace. External absolute paths
    /// are deliberately omitted from exported profiles.
    pub relative_path: Option<String>,
    pub external: bool,
    pub present: bool,
    pub matches_source_graph: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct SourceReference {
    /// Path relative to the registered Superworkspace, when inside it.
    pub relative_path: Option<String>,
    /// True when the local registration points outside the Superworkspace.
    /// The external absolute path is deliberately not exported.
    pub external: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct RepositoryInventory {
    /// Repository path relative to the Superworkspace; never an absolute path.
    pub relative_path: String,
    pub availability: String,
    /// Sanitized effective Git origin, falling back to the parent-declared
    /// submodule URL when the checkout has no initialized origin. Userinfo,
    /// query, and fragment components are removed; local and unknown URL forms are omitted.
    pub remote_url: Option<String>,
    /// The submodule gitlink expected by the committed parent, if applicable.
    pub expected_commit: Option<String>,
    pub observed_commit: Option<String>,
    pub commit_matches_expected: Option<bool>,
    pub dirty: Option<DirtyTreeSummary>,
    pub submodules: Vec<RepositoryInventory>,
}

#[derive(Debug, Clone, Serialize)]
pub struct DirtyTreeSummary {
    pub dirty: bool,
    pub changed_entries: usize,
    pub untracked_entries: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct HostPrerequisiteInventory {
    pub provider: String,
    pub installed: Option<bool>,
    pub version: Option<String>,
    pub detail: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ManagedToolInventory {
    pub provider: String,
    pub installed: Option<bool>,
    pub version: Option<String>,
    /// Provider-relative location, not an arbitrary host executable path.
    pub managed_path: Option<String>,
    pub detail: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct IntegrationInventory {
    pub platform_ssh_state_root: PathBuf,
    pub platform_ssh_private_key_present: bool,
    pub platform_ssh_public_key_present: bool,
    pub platform_known_hosts_present: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct DerivedDataInventory {
    pub kind: String,
    pub path: PathBuf,
    pub present: bool,
    /// The local provider can recreate this data on the same host. This does
    /// not imply cross-machine Cargo artifact portability.
    pub regenerable_locally: bool,
}

#[derive(Debug)]
pub struct SetupProfileError {
    message: String,
}

impl std::fmt::Display for SetupProfileError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for SetupProfileError {}

impl SetupProfileError {
    fn new(message: String) -> Self {
        Self { message }
    }
}

/// Inspect the setup without changing it. The resulting DTO can be rendered as
/// human-readable output or serialized as JSON by a frontend.
pub fn inspect_developer_setup(
    installation: &VaporInstallation,
) -> Result<DeveloperSetupInventory, SetupProfileError> {
    let user_data = installation.user_data_root();
    let state_root = vapor_product_layout::state_root_for(&user_data)
        .map_err(|error| SetupProfileError::new(error.to_string()))?;
    let data_layout = VaporUserDataLayout::from_root(user_data.clone());
    let mut diagnostics = Vec::new();

    let source_state = match source::source_state_at_user_data_root(&user_data) {
        Ok(state) => state,
        Err(_) => {
            diagnostics.push("source registration is invalid or unreadable".to_owned());
            SourceState {
                superworkspace: None,
                active: None,
                known: Vec::new(),
                state_path: state_root.join("sources.toml"),
            }
        }
    };

    let superworkspace_root = source_state
        .superworkspace
        .clone()
        .or_else(|| installation.superworkspace_root().ok());
    let sources_root = superworkspace_root
        .as_ref()
        .map(|root| root.join("sources"));

    let repositories = match superworkspace_root.as_deref() {
        Some(root) => match VaporSuperworkspace::discover_from(root) {
            Ok(superworkspace) => inspect_source_tree(&superworkspace, &mut diagnostics),
            Err(_) => {
                diagnostics.push("registered source tree could not be inventoried".to_owned());
                Vec::new()
            }
        },
        None => {
            diagnostics.push("no Vapor Superworkspace is registered or discoverable".to_owned());
            Vec::new()
        }
    };
    append_repository_pin_diagnostics(&repositories, &mut diagnostics);

    let active_source = source_state.active.as_ref().map(|path| SourceReference {
        relative_path: superworkspace_root
            .as_deref()
            .and_then(|root| path.strip_prefix(root).ok())
            .map(path_to_profile_string),
        external: superworkspace_root
            .as_deref()
            .is_some_and(|root| !path.starts_with(root)),
    });

    let toolchain_path = installation.root.join("metadata/toolchain.toml");
    let toolchain_pin = read_toolchain_pin(&toolchain_path, &mut diagnostics);
    let role = read_role(&state_root.join("role.toml"), &mut diagnostics);

    let product = StandaloneProductLayout::from_user_data_root(user_data.clone());
    let active_release = match product.active_version() {
        Ok(version) => version,
        Err(_) => {
            diagnostics.push("active Vapor release pointer is invalid or unreadable".to_owned());
            None
        }
    };
    let active_release_present = active_release
        .as_deref()
        .and_then(|version| product.release_root(version).ok())
        .is_some_and(|root| root.is_dir());

    let host_prerequisites = inspect_host_prerequisites();
    let tools = inspect_managed_tools(installation, &data_layout, toolchain_pin.as_ref());
    let integrations = inspect_integrations(&user_data);
    let derived_data = vec![
        derived("cargo-targets", data_layout.cargo_targets()),
        derived("cargo-build-cache", data_layout.build_cache()),
        derived("generated-output", data_layout.output_root()),
        derived("cargo-home", data_layout.cargo_home()),
        derived("rustup-home", data_layout.rustup_home()),
    ];

    let (registered_sources, registered_sources_complete) = registered_source_inventory(
        &source_state.known,
        superworkspace_root.as_deref(),
        &repositories,
    );
    if registered_sources.iter().any(|source| source.external) {
        diagnostics.push(
            "one or more registered source roots are external; their absolute paths are not exported"
                .to_owned(),
        );
    }
    if registered_sources
        .iter()
        .any(|source| !source.present || !source.matches_source_graph)
    {
        diagnostics.push(
            "one or more registered source roots are missing from the discovered source graph"
                .to_owned(),
        );
    }
    let source_complete = superworkspace_root.is_some()
        && !repositories.is_empty()
        && repositories.iter().all(repository_complete)
        && registered_sources_complete;
    Ok(DeveloperSetupInventory {
        schema: PROFILE_SCHEMA,
        host: host_identity(),
        roots: SetupRoots {
            app_instance_root: installation.root.clone(),
            user_data: user_data.clone(),
            state: vapor_product_layout::state_root_for(&user_data)
                .map_err(|error| SetupProfileError::new(error.to_string()))?,
            superworkspace: superworkspace_root.clone(),
            sources: sources_root,
            cargo_home: data_layout.cargo_home(),
            rustup_home: data_layout.rustup_home(),
            cargo_targets: data_layout.cargo_targets(),
            build_cache: data_layout.build_cache(),
            output: data_layout.output_root(),
            app_releases: product.releases_root(),
        },
        installation: InstallationInventory {
            resolution_source: installation.root_source.to_string(),
            active_release,
            active_release_present,
            toolchain_pin,
        },
        role,
        sources: SourceInventory {
            registered_superworkspace: source_state.superworkspace,
            active_source,
            known_source_count: source_state.known.len(),
            registered_sources,
            repositories,
            complete: source_complete,
        },
        host_prerequisites,
        managed_tools: tools,
        integrations,
        derived_data,
        diagnostics,
    })
}

/// Convert observed local state into a host-independent, secret-free profile.
/// Incomplete repository pins remain visible, but `sources_complete` prevents
/// a restore operation from treating them as a reproducible snapshot. Dirty
/// file contents are excluded; their committed HEAD remains the restore pin.
pub fn portable_developer_setup_profile(
    inventory: &DeveloperSetupInventory,
) -> PortableDeveloperSetupProfile {
    let repositories = inventory
        .sources
        .repositories
        .iter()
        .map(|repository| portable_repository(repository, true))
        .collect::<Result<Vec<_>, _>>();
    let repository_count = inventory.sources.repositories.len();
    let repositories = repositories.unwrap_or_default();
    let repository_pins_complete = inventory
        .sources
        .repositories
        .iter()
        .all(|repository| portable_repository_complete(repository, true));
    let registered_sources = inventory
        .sources
        .registered_sources
        .iter()
        .filter_map(|source| source.relative_path.clone())
        .collect::<Vec<_>>();
    let registrations_complete = inventory.sources.registered_sources.iter().all(|source| {
        !source.external
            && source.relative_path.is_some()
            && source.present
            && source.matches_source_graph
    });
    let sources_complete = repository_pins_complete
        && registrations_complete
        && repositories.len() == repository_count;
    let mut diagnostics = inventory.diagnostics.clone();
    append_gitlink_diagnostics(&repositories, &mut diagnostics);
    let active_source = inventory
        .sources
        .active_source
        .as_ref()
        .filter(|source| !source.external)
        .and_then(|source| source.relative_path.clone());
    let superworkspace =
        inventory
            .roots
            .superworkspace
            .as_ref()
            .map(|_| PortableSuperworkspaceProfile {
                repositories,
                registered_sources,
                active_source,
            });

    PortableDeveloperSetupProfile {
        schema: PORTABLE_PROFILE_SCHEMA,
        role: inventory.role.role.clone(),
        active_release: inventory.installation.active_release.clone(),
        toolchain_pin: inventory.installation.toolchain_pin.clone(),
        sources_complete,
        superworkspace,
        host_prerequisites: inventory
            .host_prerequisites
            .iter()
            .map(|requirement| PortableHostPrerequisite {
                provider: requirement.provider.clone(),
                version: requirement.version.clone(),
                installed_on_export_host: requirement.installed,
            })
            .collect(),
        managed_tools: inventory
            .managed_tools
            .iter()
            .map(|tool| PortableManagedTool {
                provider: tool.provider.clone(),
                version: tool.version.clone(),
                installed_on_export_host: tool.installed,
            })
            .collect(),
        derived_data: inventory
            .derived_data
            .iter()
            .map(|data| PortableDerivedData {
                kind: data.kind.clone(),
                present_on_export_host: data.present,
                transferable: false,
            })
            .collect(),
        diagnostics,
    }
}

/// Validate the host-independent parts of a portable setup before a restore
/// executor performs any filesystem or provider operation.
pub fn validate_portable_developer_setup_profile(
    profile: &PortableDeveloperSetupProfile,
) -> Result<(), SetupProfileError> {
    if !matches!(
        profile.schema,
        LEGACY_PORTABLE_PROFILE_SCHEMA | PORTABLE_PROFILE_SCHEMA
    ) {
        return Err(SetupProfileError::new(format!(
            "unsupported portable setup profile schema {}; expected {LEGACY_PORTABLE_PROFILE_SCHEMA} or {PORTABLE_PROFILE_SCHEMA}",
            profile.schema
        )));
    }
    if !matches!(profile.role.as_str(), "player" | "developer") {
        return Err(SetupProfileError::new(format!(
            "unsupported Vapor setup role '{}'",
            profile.role
        )));
    }
    if !profile.sources_complete {
        return Err(SetupProfileError::new(
            "portable setup profile has an incomplete source inventory".to_owned(),
        ));
    }

    let workspace = profile.superworkspace.as_ref().ok_or_else(|| {
        SetupProfileError::new("portable setup profile has no Superworkspace".to_owned())
    })?;
    if workspace.repositories.is_empty() {
        return Err(SetupProfileError::new(
            "portable setup profile contains no repository pins".to_owned(),
        ));
    }

    let mut repository_paths = BTreeMap::<String, String>::new();
    let mut path_spellings = BTreeMap::<String, String>::new();
    for repository in &workspace.repositories {
        validate_repository_pin(repository, true, &mut repository_paths, &mut path_spellings)?;
    }
    let root_paths = workspace
        .repositories
        .iter()
        .map(|repository| {
            portable_path_key(&repository.relative_path)
                .expect("repository paths were validated above")
        })
        .collect::<Vec<_>>();
    for (index, path) in root_paths.iter().enumerate() {
        if root_paths
            .iter()
            .skip(index + 1)
            .any(|other| portable_paths_overlap(path, other))
        {
            return Err(SetupProfileError::new(
                "portable setup profile has overlapping root repository paths or case-insensitive aliases".to_owned(),
            ));
        }
    }
    let mut registered = BTreeSet::new();
    for source in &workspace.registered_sources {
        safe_relative_path(source).ok_or_else(|| {
            SetupProfileError::new(format!(
                "portable setup profile contains an unsafe source path '{source}'"
            ))
        })?;
        validate_path_spelling(source, &mut path_spellings)?;
        let source_key = portable_path_key(source).expect("source path was validated above");
        if !registered.insert(source_key.clone()) {
            return Err(SetupProfileError::new(
                "portable setup profile repeats or case-aliases a registered source path"
                    .to_owned(),
            ));
        }
        if !root_paths
            .iter()
            .any(|repository_path| portable_path_is_within(&source_key, repository_path))
        {
            return Err(SetupProfileError::new(format!(
                "registered source '{source}' is not inside a pinned repository"
            )));
        }
    }
    let active_source = workspace
        .active_source
        .as_deref()
        .map(|active| {
            safe_relative_path(active).ok_or_else(|| {
                SetupProfileError::new(format!(
                    "portable setup profile contains an unsafe active source path '{active}'"
                ))
            })?;
            validate_path_spelling(active, &mut path_spellings)?;
            Ok(portable_path_key(active).expect("active source path was validated above"))
        })
        .transpose()?;
    if active_source.is_some_and(|active| !registered.contains(&active)) {
        return Err(SetupProfileError::new(
            "portable setup profile's active source is not registered".to_owned(),
        ));
    }
    Ok(())
}

fn validate_repository_pin(
    repository: &PortableRepositoryPin,
    root_repository: bool,
    seen_paths: &mut BTreeMap<String, String>,
    path_spellings: &mut BTreeMap<String, String>,
) -> Result<(), SetupProfileError> {
    if safe_relative_path(&repository.relative_path).is_none() {
        return Err(SetupProfileError::new(format!(
            "portable setup profile contains an unsafe repository path '{}'",
            repository.relative_path
        )));
    }
    validate_path_spelling(&repository.relative_path, path_spellings)?;
    let path_key =
        portable_path_key(&repository.relative_path).expect("repository path was validated above");
    if let Some(previous) = seen_paths.insert(path_key, repository.relative_path.clone()) {
        if previous != repository.relative_path {
            return Err(SetupProfileError::new(format!(
                "portable setup profile has case-insensitive repository path aliases '{}' and '{}'",
                previous, repository.relative_path
            )));
        }
        return Err(SetupProfileError::new(format!(
            "portable setup profile repeats repository path '{}'",
            repository.relative_path
        )));
    }
    let commit_is_valid = repository.commit.as_deref().is_some_and(|commit| {
        matches!(commit.len(), 40 | 64) && commit.bytes().all(|byte| byte.is_ascii_hexdigit())
    });
    if !commit_is_valid {
        return Err(SetupProfileError::new(format!(
            "portable setup profile has no valid commit for '{}'",
            repository.relative_path
        )));
    }
    if repository.expected_commit.as_deref().is_some_and(|commit| {
        !matches!(commit.len(), 40 | 64) || !commit.bytes().all(|byte| byte.is_ascii_hexdigit())
    }) {
        return Err(SetupProfileError::new(format!(
            "portable setup profile has an invalid parent gitlink for '{}'",
            repository.relative_path
        )));
    }
    if !root_repository && repository.expected_commit.is_none() {
        return Err(SetupProfileError::new(format!(
            "portable setup profile has no parent gitlink for '{}'",
            repository.relative_path
        )));
    }
    let Some(remote) = repository.remote_url.as_deref() else {
        return Err(SetupProfileError::new(format!(
            "portable setup profile has no portable remote for '{}'",
            repository.relative_path
        )));
    };
    let remote_is_supported = if remote.starts_with("./") || remote.starts_with("../") {
        !root_repository
    } else {
        remote.split_once("://").is_some_and(|(scheme, rest)| {
            matches!(scheme, "https" | "http")
                && rest.split_once('/').is_some_and(|(authority, path)| {
                    !authority.is_empty()
                        && !authority.contains('@')
                        && !authority.starts_with('.')
                        && !path.is_empty()
                })
        })
    };
    if !remote_is_supported {
        return Err(SetupProfileError::new(format!(
            "portable setup profile has an unsupported remote for '{}'",
            repository.relative_path
        )));
    }
    for submodule in &repository.submodules {
        validate_repository_pin(submodule, false, seen_paths, path_spellings)?;
    }
    Ok(())
}

fn portable_repository(
    repository: &RepositoryInventory,
    root_repository: bool,
) -> Result<PortableRepositoryPin, ()> {
    portable_repository_with_parent(repository, root_repository, None)
}

fn portable_repository_with_parent(
    repository: &RepositoryInventory,
    root_repository: bool,
    parent_remote: Option<&str>,
) -> Result<PortableRepositoryPin, ()> {
    if safe_relative_path(&repository.relative_path).is_none() {
        return Err(());
    }
    let remote_url = repository
        .remote_url
        .as_deref()
        .and_then(|remote| portable_repository_remote(remote, root_repository, parent_remote));
    let commit = repository
        .observed_commit
        .as_deref()
        .filter(|commit| {
            matches!(commit.len(), 40 | 64) && commit.bytes().all(|b| b.is_ascii_hexdigit())
        })
        .map(str::to_ascii_lowercase);
    let submodules = repository
        .submodules
        .iter()
        .map(|submodule| portable_repository_with_parent(submodule, false, remote_url.as_deref()))
        .collect::<Result<Vec<_>, _>>()?;
    Ok(PortableRepositoryPin {
        relative_path: repository.relative_path.clone(),
        remote_url,
        commit,
        expected_commit: (!root_repository)
            .then(|| repository.expected_commit.as_deref())
            .flatten()
            .filter(|commit| {
                matches!(commit.len(), 40 | 64)
                    && commit.bytes().all(|byte| byte.is_ascii_hexdigit())
            })
            .map(str::to_ascii_lowercase),
        local_changes_excluded: repository.dirty.as_ref().is_some_and(|dirty| dirty.dirty),
        submodules,
    })
}

fn portable_remote_url(value: &str, root_repository: bool) -> Option<String> {
    let sanitized = sanitize_remote_url(value)?;
    if sanitized.starts_with("./") || sanitized.starts_with("../") {
        return (!root_repository).then_some(sanitized);
    }
    if let Some((scheme, rest)) = sanitized.split_once("://") {
        let (authority, path) = rest.split_once('/')?;
        if scheme == "https" || scheme == "http" {
            return Some(sanitized);
        }
        if matches!(scheme, "ssh" | "git") && authority == "github.com" {
            return Some(format!("https://github.com/{path}"));
        }
        return None;
    }
    let (host, path) = sanitized.split_once(':')?;
    if host == "github.com" && !path.is_empty() && !path.starts_with('/') {
        return Some(format!("https://github.com/{path}"));
    }
    None
}

fn portable_repository_complete(repository: &RepositoryInventory, root_repository: bool) -> bool {
    portable_repository_complete_with_parent(repository, root_repository, None)
}

fn portable_repository_complete_with_parent(
    repository: &RepositoryInventory,
    root_repository: bool,
    parent_remote: Option<&str>,
) -> bool {
    let remote_url = repository
        .remote_url
        .as_deref()
        .and_then(|remote| portable_repository_remote(remote, root_repository, parent_remote));
    repository.availability == "available"
        && repository.observed_commit.as_ref().is_some_and(|commit| {
            matches!(commit.len(), 40 | 64) && commit.bytes().all(|b| b.is_ascii_hexdigit())
        })
        && remote_url.is_some()
        && repository.dirty.is_some()
        && (root_repository || repository.expected_commit.is_some())
        && repository.submodules.iter().all(|submodule| {
            portable_repository_complete_with_parent(submodule, false, remote_url.as_deref())
        })
}

fn portable_repository_remote(
    remote: &str,
    root_repository: bool,
    parent_remote: Option<&str>,
) -> Option<String> {
    let portable = portable_remote_url(remote, root_repository)?;
    if portable.starts_with("./") || portable.starts_with("../") {
        resolve_portable_submodule_remote(parent_remote?, &portable)
    } else {
        Some(portable)
    }
}

/// Resolve Git's relative submodule URL form against the immediate parent's
/// portable URL. The profile stores the resulting absolute URL so restoring
/// the same repository graph does not depend on the destination layout.
fn resolve_portable_submodule_remote(parent: &str, child: &str) -> Option<String> {
    let parent = portable_remote_url(parent, true)?;
    let (scheme, rest) = parent.split_once("://")?;
    if !matches!(scheme, "http" | "https") {
        return None;
    }
    let (authority, path) = rest.split_once('/')?;
    if authority.is_empty() || authority.contains('@') {
        return None;
    }
    let mut segments = path.split('/').map(str::to_owned).collect::<Vec<_>>();
    if segments.is_empty() || segments.iter().any(|segment| segment.is_empty()) {
        return None;
    }
    if let Some(last) = segments.last_mut() {
        if let Some(without_git) = last.strip_suffix(".git") {
            *last = without_git.to_owned();
        }
    }
    for segment in child.split('/') {
        match segment {
            "" => return None,
            "." => {}
            ".." => {
                if segments.is_empty() {
                    return None;
                }
                segments.pop();
            }
            value if value.contains(['?', '#', '\\']) => return None,
            value => segments.push(value.to_owned()),
        }
    }
    (!segments.is_empty()).then(|| format!("{scheme}://{authority}/{}", segments.join("/")))
}

fn append_gitlink_diagnostics(
    repositories: &[PortableRepositoryPin],
    diagnostics: &mut Vec<String>,
) {
    for repository in repositories {
        if let Some(expected) = repository.expected_commit.as_deref() {
            if repository.commit.as_deref() != Some(expected) {
                diagnostics.push(format!(
                    "source '{}' is checked out at {}, while its parent gitlink expects {expected}",
                    repository.relative_path,
                    repository.commit.as_deref().unwrap_or("an unknown commit")
                ));
            }
        }
        append_gitlink_diagnostics(&repository.submodules, diagnostics);
    }
}

fn host_identity() -> HostIdentity {
    let abi = if cfg!(target_env = "gnu") {
        "gnu"
    } else if cfg!(target_env = "msvc") {
        "msvc"
    } else {
        "unknown"
    };
    HostIdentity {
        operating_system: env::consts::OS.to_owned(),
        architecture: env::consts::ARCH.to_owned(),
        abi: abi.to_owned(),
        target_triple: crate::HostTarget::current()
            .map(|target| target.triple().to_owned())
            .unwrap_or_else(|_| format!("{}-{}-{abi}", env::consts::ARCH, env::consts::OS)),
    }
}

fn read_toolchain_pin(path: &Path, diagnostics: &mut Vec<String>) -> Option<ToolchainInventory> {
    if !path.is_file() {
        diagnostics.push("installed Rust toolchain pin is missing".to_owned());
        return None;
    }
    match fs::read_to_string(path)
        .map_err(|_| ())
        .and_then(|text| toml::from_str::<ToolchainInventory>(&text).map_err(|_| ()))
    {
        Ok(pin) => Some(pin),
        Err(()) => {
            diagnostics.push("installed Rust toolchain pin is invalid or unreadable".to_owned());
            None
        }
    }
}

#[derive(Deserialize)]
struct PersistedRole {
    schema: u32,
    role: String,
}

fn read_role(path: &Path, diagnostics: &mut Vec<String>) -> RoleInventory {
    if !path.is_file() {
        return RoleInventory {
            role: VaporRole::Player.as_str().to_owned(),
            state_present: false,
            valid: true,
        };
    }
    match fs::read_to_string(path)
        .map_err(|_| ())
        .and_then(|text| toml::from_str::<PersistedRole>(&text).map_err(|_| ()))
    {
        Ok(state) if state.schema == 2 && matches!(state.role.as_str(), "player" | "developer") => {
            RoleInventory {
                role: state.role,
                state_present: true,
                valid: true,
            }
        }
        Ok(_) | Err(()) => {
            diagnostics
                .push("Vapor role state is invalid or uses an unsupported schema".to_owned());
            RoleInventory {
                role: "unknown".to_owned(),
                state_present: true,
                valid: false,
            }
        }
    }
}

fn inspect_managed_tools(
    installation: &VaporInstallation,
    layout: &VaporUserDataLayout,
    toolchain_pin: Option<&ToolchainInventory>,
) -> Vec<ManagedToolInventory> {
    let mut result = Vec::new();
    let steamcmd = crate::ManagedSteamCmd::discover_for_user_data(layout.root());
    result.push(ManagedToolInventory {
        provider: "steamcmd".to_owned(),
        installed: Some(steamcmd.is_installed()),
        version: None,
        managed_path: Some("tools/steamcmd".to_owned()),
        detail: Some("provider does not expose a stable version receipt".to_owned()),
    });

    let rustup_path = layout.rustup_home().join("toolchains");
    let rust = ManagedToolchain::discover_for_installation(installation);
    let (rust_installed, rust_version, rust_detail) = match rust {
        Ok(toolchain) => (
            toolchain.is_installed(),
            Some(toolchain.pin.version.clone()),
            None,
        ),
        Err(_) => (
            rustup_path.is_dir(),
            toolchain_pin.map(|pin| pin.version.clone()),
            Some("managed Rust readiness could not be resolved".to_owned()),
        ),
    };
    result.push(ManagedToolInventory {
        provider: "rust-toolchain".to_owned(),
        installed: Some(rust_installed),
        version: rust_version,
        managed_path: Some("tools/rustup/home/toolchains".to_owned()),
        detail: rust_detail,
    });

    let build_toolchain_status = crate::BuildToolchain::discover_for_installation(installation)
        .ok()
        .map(|toolchain| toolchain.status());
    result.extend(build_toolchain_readiness(
        build_toolchain_status,
        toolchain_pin,
    ));

    let tracy = crate::ManagedTracyToolset::discover(layout.root());
    match tracy {
        Ok(tracy) => {
            result.push(ManagedToolInventory {
                provider: "tracy-profiler".to_owned(),
                installed: Some(tracy.profiler_installed()),
                version: Some(crate::tracy::TRACY_PROFILER_VERSION.to_owned()),
                managed_path: Some("tools/tracy".to_owned()),
                detail: None,
            });
            result.push(ManagedToolInventory {
                provider: "tracy-analysis".to_owned(),
                installed: Some(tracy.analysis_installed()),
                version: None,
                managed_path: Some("tools/tracy-analysis".to_owned()),
                detail: None,
            });
        }
        Err(_) => result.push(ManagedToolInventory {
            provider: "tracy".to_owned(),
            installed: None,
            version: Some(crate::tracy::TRACY_PROFILER_VERSION.to_owned()),
            managed_path: Some("tools/tracy".to_owned()),
            detail: Some("provider status is unavailable on this host".to_owned()),
        }),
    }

    let openssh = crate::OpenSshProvider::discover_for_user_data(layout.root());
    let ssh_tools = openssh.tools();
    let openssh_version = ssh_tools.version().ok();
    let openssh_installed = openssh_version.is_some();
    result.push(ManagedToolInventory {
        provider: "openssh".to_owned(),
        installed: Some(openssh_installed),
        version: openssh_version,
        managed_path: Some("tools/openssh".to_owned()),
        detail: (!openssh_installed)
            .then(|| "managed OpenSSH is missing or not runnable".to_owned()),
    });

    for (provider, relative, version, installed) in [
        (
            "linux-gnu-linker",
            "tools/zig",
            crate::LINUX_GNU_LINKER_VERSION,
            crate::linux_gnu_linker_installed(installation),
        ),
        (
            "windows-gnu-linker",
            "tools/llvm-mingw",
            crate::WINDOWS_GNU_LINKER_VERSION,
            crate::windows_gnu_linker_installed(installation),
        ),
    ] {
        result.push(ManagedToolInventory {
            provider: provider.to_owned(),
            installed: Some(installed),
            version: Some(version.to_owned()),
            managed_path: Some(relative.to_owned()),
            detail: None,
        });
    }
    result
}

fn inspect_host_prerequisites() -> Vec<HostPrerequisiteInventory> {
    let (installed, version, detail) = match crate::git_provider::resolve() {
        Ok(provider) => (Some(true), Some(provider.version().to_owned()), None),
        Err(error) => (Some(false), None, Some(error)),
    };
    vec![HostPrerequisiteInventory {
        provider: "git".to_owned(),
        installed,
        version,
        detail,
    }]
}

fn inspect_integrations(user_data: &Path) -> IntegrationInventory {
    let ssh_root = crate::product_layout::platform_ssh_access_root(user_data);

    IntegrationInventory {
        platform_ssh_state_root: ssh_root.clone(),
        platform_ssh_private_key_present: ssh_root.join("id_ed25519").is_file(),
        platform_ssh_public_key_present: ssh_root.join("id_ed25519.pub").is_file(),
        platform_known_hosts_present: ssh_root.join("known_hosts").is_file(),
    }
}

fn registered_source_inventory(
    known: &[PathBuf],
    superworkspace_root: Option<&Path>,
    repositories: &[RepositoryInventory],
) -> (Vec<RegisteredSourceInventory>, bool) {
    let registered = known
        .iter()
        .map(|path| {
            let relative_path = superworkspace_root
                .and_then(|root| path.strip_prefix(root).ok())
                .map(path_to_profile_string);
            let external = superworkspace_root.is_some_and(|root| !path.starts_with(root));
            let present = path.is_dir();
            let matches_source_graph = relative_path
                .as_deref()
                .is_some_and(|relative| repository_graph_contains(repositories, relative));
            RegisteredSourceInventory {
                relative_path,
                external,
                present,
                matches_source_graph,
            }
        })
        .collect::<Vec<_>>();
    let complete = registered
        .iter()
        .all(|source| source.present && !source.external && source.matches_source_graph);
    (registered, complete)
}

fn repository_graph_contains(repositories: &[RepositoryInventory], relative_path: &str) -> bool {
    repositories.iter().any(|repository| {
        repository.relative_path == relative_path
            || repository_graph_contains(&repository.submodules, relative_path)
    })
}

fn inspect_source_tree(
    superworkspace: &VaporSuperworkspace,
    diagnostics: &mut Vec<String>,
) -> Vec<RepositoryInventory> {
    let roots = superworkspace
        .repositories
        .iter()
        .filter(|repository| {
            matches!(
                &repository.kind,
                SuperworkspaceRepositoryKind::ContainerRepo
            )
        })
        .map(|repository| repository.root.clone())
        .chain(
            superworkspace
                .repositories
                .iter()
                .filter(|repository| {
                    matches!(
                        &repository.kind,
                        SuperworkspaceRepositoryKind::VaporWorkspace
                            | SuperworkspaceRepositoryKind::IncompatibleVaporWorkspace { .. }
                    ) && !superworkspace.repositories.iter().any(|container| {
                        matches!(&container.kind, SuperworkspaceRepositoryKind::ContainerRepo)
                            && repository.root.starts_with(&container.root)
                    })
                })
                .map(|repository| repository.root.clone()),
        )
        .collect::<Vec<_>>();
    let git = match crate::git_provider::resolve() {
        Ok(provider) => provider,
        Err(_) => {
            diagnostics.push("Compatible system Git is unavailable; repository pins and dirty state could not be inspected".to_owned());
            return roots
                .iter()
                .map(|root| RepositoryInventory {
                    relative_path: relative_path_string(&superworkspace.root, root),
                    availability: "git-unavailable".to_owned(),
                    remote_url: None,
                    expected_commit: None,
                    observed_commit: None,
                    commit_matches_expected: None,
                    dirty: None,
                    submodules: Vec::new(),
                })
                .collect();
        }
    };
    roots
        .iter()
        .map(|root| {
            let relative = relative_path_string(&superworkspace.root, root);
            inspect_repository(&git, root, &relative, None, None, 0, diagnostics)
        })
        .collect()
}

fn inspect_repository(
    git: &crate::git_provider::GitProvider,
    repository_root: &Path,
    relative_path: &str,
    expected_commit: Option<String>,
    declared_url: Option<String>,
    depth: usize,
    diagnostics: &mut Vec<String>,
) -> RepositoryInventory {
    let mut inventory = RepositoryInventory {
        relative_path: relative_path.to_owned(),
        availability: "unavailable".to_owned(),
        remote_url: declared_url.as_deref().and_then(sanitize_remote_url),
        expected_commit: expected_commit.clone(),
        observed_commit: None,
        commit_matches_expected: None,
        dirty: None,
        submodules: Vec::new(),
    };
    if depth > 32 {
        inventory.availability = "depth-limit".to_owned();
        diagnostics.push(format!(
            "source graph exceeds the supported nesting depth at {relative_path}"
        ));
        return inventory;
    }
    if !repository_root.is_dir() {
        inventory.availability = "missing-checkout".to_owned();
        return inventory;
    }

    let observed = git_text(git, repository_root, &["rev-parse", "--verify", "HEAD"]);
    let Ok(observed) = observed else {
        inventory.availability = "not-a-repository".to_owned();
        return inventory;
    };
    let observed = observed.trim().to_owned();
    inventory.observed_commit = Some(observed.clone());
    inventory.commit_matches_expected = expected_commit
        .as_ref()
        .map(|expected| expected.eq_ignore_ascii_case(&observed));
    inventory.availability = "available".to_owned();

    inventory.remote_url = git_text(git, repository_root, &["remote", "get-url", "origin"])
        .ok()
        .and_then(|url| sanitize_remote_url(url.trim()))
        .or_else(|| declared_url.as_deref().and_then(sanitize_remote_url));
    inventory.dirty = git_dirty_summary(git, repository_root).ok();
    if inventory.dirty.is_none() {
        diagnostics.push(format!(
            "dirty-tree status could not be read for {relative_path}"
        ));
    }

    let tree_commit = expected_commit.as_deref().unwrap_or(&observed);
    let submodules = match committed_submodules(git, repository_root, tree_commit) {
        Ok(submodules) => submodules,
        Err(()) => {
            diagnostics.push(format!(
                "committed submodule metadata could not be read for {relative_path}"
            ));
            return inventory;
        }
    };
    for submodule in submodules {
        let Some(child_relative) = safe_relative_path(&submodule.path) else {
            diagnostics.push(format!("submodule path is unsafe in {relative_path}"));
            inventory.submodules.push(RepositoryInventory {
                relative_path: join_profile_path(relative_path, "<invalid-path>"),
                availability: "invalid-path".to_owned(),
                remote_url: submodule.url.as_deref().and_then(sanitize_remote_url),
                expected_commit: None,
                observed_commit: None,
                commit_matches_expected: None,
                dirty: None,
                submodules: Vec::new(),
            });
            continue;
        };
        let safe_path = path_to_profile_string(&child_relative);
        let Some(pin) = gitlink_commit(git, repository_root, tree_commit, &safe_path) else {
            diagnostics.push(format!(
                "committed submodule gitlink is missing in {relative_path}"
            ));
            inventory.submodules.push(RepositoryInventory {
                relative_path: join_profile_path(relative_path, &safe_path),
                availability: "missing-gitlink".to_owned(),
                remote_url: submodule.url.as_deref().and_then(sanitize_remote_url),
                expected_commit: None,
                observed_commit: None,
                commit_matches_expected: None,
                dirty: None,
                submodules: Vec::new(),
            });
            continue;
        };
        let child_root = repository_root.join(&child_relative);
        let joined = join_profile_path(relative_path, &safe_path);
        let child = inspect_repository(
            git,
            &child_root,
            &joined,
            Some(pin),
            submodule.url,
            depth + 1,
            diagnostics,
        );
        inventory.submodules.push(child);
    }
    inventory
}

#[derive(Debug)]
struct DeclaredSubmodule {
    path: String,
    url: Option<String>,
}

fn committed_submodules(
    git: &crate::git_provider::GitProvider,
    root: &Path,
    commit: &str,
) -> Result<Vec<DeclaredSubmodule>, ()> {
    let tree_entry = git_bytes(git, root, &["ls-tree", "-z", commit, "--", ".gitmodules"])?;
    if tree_entry.is_empty() {
        return Ok(Vec::new());
    }
    let source = git_bytes(git, root, &["show", &format!("{commit}:.gitmodules")])?;
    let text = String::from_utf8(source).map_err(|_| ())?;
    Ok(parse_gitmodules(&text))
}

fn parse_gitmodules(source: &str) -> Vec<DeclaredSubmodule> {
    #[derive(Default)]
    struct Fields {
        path: Option<String>,
        url: Option<String>,
    }
    let mut sections: BTreeMap<String, Fields> = BTreeMap::new();
    let mut current: Option<String> = None;
    for line in source.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            current = parse_submodule_section(line);
            continue;
        }
        let Some(name) = current.as_deref() else {
            continue;
        };
        let Some((key, raw_value)) = line.split_once('=') else {
            continue;
        };
        let value = parse_config_value(raw_value.trim());
        let fields = sections.entry(name.to_owned()).or_default();
        match key.trim().to_ascii_lowercase().as_str() {
            "path" => fields.path = Some(value),
            "url" => fields.url = Some(value),
            _ => {}
        }
    }
    let mut result = sections
        .into_values()
        .filter_map(|fields| {
            fields.path.map(|path| DeclaredSubmodule {
                path,
                url: fields.url,
            })
        })
        .collect::<Vec<_>>();
    result.sort_by(|left, right| left.path.cmp(&right.path));
    result
}

fn parse_submodule_section(line: &str) -> Option<String> {
    let body = line.strip_prefix('[')?.strip_suffix(']')?.trim();
    let body = body.strip_prefix("submodule")?.trim();
    Some(parse_config_value(body))
}

fn parse_config_value(value: &str) -> String {
    let value = value.trim();
    if let Some(quoted) = value.strip_prefix('"') {
        let mut output = String::new();
        let mut escaped = false;
        for character in quoted.chars() {
            if escaped {
                output.push(match character {
                    'n' => '\n',
                    't' => '\t',
                    'b' => '\u{8}',
                    other => other,
                });
                escaped = false;
            } else if character == '\\' {
                escaped = true;
            } else if character == '"' {
                break;
            } else {
                output.push(character);
            }
        }
        output
    } else {
        value
            .split(['#', ';'])
            .next()
            .unwrap_or_default()
            .trim()
            .to_owned()
    }
}

fn gitlink_commit(
    git: &crate::git_provider::GitProvider,
    root: &Path,
    commit: &str,
    relative_path: &str,
) -> Option<String> {
    let pathspec = format!(":(literal){relative_path}");
    let output = git_bytes(
        git,
        root,
        &["ls-tree", "-z", commit, "--", pathspec.as_str()],
    )
    .ok()?;
    let entry = output
        .split(|byte| *byte == 0)
        .find(|entry| !entry.is_empty())?;
    let metadata = entry.split(|byte| *byte == b'\t').next()?;
    let metadata = std::str::from_utf8(metadata).ok()?;
    let mut fields = metadata.split_whitespace();
    (fields.next()? == "160000").then(|| ())?;
    (fields.next()? == "commit").then(|| ())?;
    let hash = fields.next()?;
    (hash.len() == 40 && hash.bytes().all(|byte| byte.is_ascii_hexdigit())).then(|| hash.to_owned())
}

fn git_dirty_summary(
    git: &crate::git_provider::GitProvider,
    root: &Path,
) -> Result<DirtyTreeSummary, ()> {
    let bytes = git_bytes(
        git,
        root,
        &[
            "status",
            "--porcelain=v1",
            "-z",
            "--untracked-files=normal",
            "--no-renames",
        ],
    )?;
    let mut changed = 0;
    let mut untracked = 0;
    for record in bytes
        .split(|byte| *byte == 0)
        .filter(|record| !record.is_empty())
    {
        if record.starts_with(b"??") {
            untracked += 1;
        } else {
            changed += 1;
        }
    }
    Ok(DirtyTreeSummary {
        dirty: changed + untracked > 0,
        changed_entries: changed,
        untracked_entries: untracked,
    })
}

fn git_text(
    git: &crate::git_provider::GitProvider,
    root: &Path,
    args: &[&str],
) -> Result<String, ()> {
    String::from_utf8(git_bytes(git, root, args)?).map_err(|_| ())
}

fn git_bytes(
    git: &crate::git_provider::GitProvider,
    root: &Path,
    args: &[&str],
) -> Result<Vec<u8>, ()> {
    let mut command = vec![std::ffi::OsString::from("-C"), root.as_os_str().to_owned()];
    command.extend(
        args.iter()
            .map(|argument| std::ffi::OsString::from(*argument)),
    );
    let output = git.run_output_for_identity(command).map_err(|_| ())?;
    if output.status.success() {
        Ok(output.stdout)
    } else {
        Err(())
    }
}

fn sanitize_remote_url(value: &str) -> Option<String> {
    let value = value.trim();
    let value = value.split(['?', '#']).next().unwrap_or(value);
    if value.is_empty() || value.chars().any(char::is_whitespace) {
        return None;
    }
    if value.starts_with("./") || value.starts_with("../") {
        return (!value.contains('\\')).then(|| value.to_owned());
    }
    if let Some((scheme, rest)) = value.split_once("://") {
        if !matches!(
            scheme.to_ascii_lowercase().as_str(),
            "http" | "https" | "ssh" | "git"
        ) {
            return None;
        }
        let (authority, path) = rest.split_once('/')?;
        let host = authority
            .rsplit_once('@')
            .map(|(_, host)| host)
            .unwrap_or(authority);
        if !valid_remote_host(host) || path.is_empty() || path.contains('\\') {
            return None;
        }
        return Some(format!("{}://{host}/{path}", scheme.to_ascii_lowercase()));
    }
    if let Some((authority, path)) = value.split_once(':') {
        let host = authority
            .rsplit_once('@')
            .map(|(_, host)| host)
            .unwrap_or(authority);
        if !valid_remote_host(host)
            || path.is_empty()
            || path.starts_with('/')
            || path.starts_with('\\')
            || path.contains('\\')
        {
            return None;
        }
        return Some(format!("{host}:{path}"));
    }
    None
}

fn valid_remote_host(host: &str) -> bool {
    !host.is_empty()
        && host
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || ".-:[]".contains(character))
}

/// Parse the host-independent path grammar used in portable profiles.
///
/// Profiles use `/` separators on every platform. Windows-invalid names and
/// DOS device stems are rejected here even when the profile is validated on
/// Linux, so a Linux export cannot produce an unusable Windows destination.
fn safe_relative_path(value: &str) -> Option<PathBuf> {
    let components = portable_path_components(value)?;
    Some(
        components
            .into_iter()
            .fold(PathBuf::new(), |mut path, part| {
                path.push(part);
                path
            }),
    )
}

fn portable_path_components(value: &str) -> Option<Vec<&str>> {
    if value.is_empty() || value.starts_with('/') || value.contains('\\') {
        return None;
    }
    let components = value.split('/').collect::<Vec<_>>();
    if components.iter().any(|component| {
        component.is_empty()
            || *component == "."
            || *component == ".."
            || component.ends_with('.')
            || component.ends_with(' ')
            || component.len() > 255
            || component.encode_utf16().count() > 255
            || component.chars().any(|character| {
                character <= '\u{001f}'
                    || matches!(character, '<' | '>' | ':' | '"' | '|' | '?' | '*')
            })
            || is_windows_device_name(component)
    }) {
        return None;
    }
    Some(components)
}

fn is_windows_device_name(component: &str) -> bool {
    let basename = component
        .split('.')
        .next()
        .unwrap_or_default()
        .trim_end_matches([' ', '.'])
        .to_ascii_uppercase();
    if matches!(
        basename.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) {
        return true;
    }
    ["COM", "LPT"].iter().any(|prefix| {
        basename.strip_prefix(prefix).is_some_and(|suffix| {
            matches!(
                suffix,
                "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
            )
        })
    })
}

fn portable_path_key(value: &str) -> Option<String> {
    Some(
        portable_path_components(value)?
            .into_iter()
            // Uppercasing is deliberately conservative: rare Unicode names
            // may compare equal here even where a particular Windows volume
            // distinguishes them, but the profile will never alias a common
            // case-insensitive destination silently.
            .map(str::to_uppercase)
            .collect::<Vec<_>>()
            .join("/"),
    )
}

fn validate_path_spelling(
    value: &str,
    spellings: &mut BTreeMap<String, String>,
) -> Result<(), SetupProfileError> {
    let components = portable_path_components(value).ok_or_else(|| {
        SetupProfileError::new(format!("portable path '{value}' is not Windows-safe"))
    })?;
    let mut original_prefix = String::new();
    let mut key_prefix = String::new();
    for component in components {
        if !original_prefix.is_empty() {
            original_prefix.push('/');
            key_prefix.push('/');
        }
        original_prefix.push_str(component);
        key_prefix.push_str(&component.to_uppercase());
        match spellings.get(&key_prefix) {
            Some(existing) if existing != &original_prefix => {
                return Err(SetupProfileError::new(format!(
                    "portable setup profile contains case-insensitive path aliases '{existing}' and '{original_prefix}'"
                )));
            }
            Some(_) => {}
            None => {
                spellings.insert(key_prefix.clone(), original_prefix.clone());
            }
        }
    }
    Ok(())
}

fn portable_paths_overlap(left: &str, right: &str) -> bool {
    portable_path_is_within(left, right) || portable_path_is_within(right, left)
}

fn portable_path_is_within(path: &str, parent: &str) -> bool {
    path == parent
        || path
            .strip_prefix(parent)
            .is_some_and(|suffix| suffix.starts_with('/'))
}

fn path_to_profile_string(path: &Path) -> String {
    path.components()
        .map(|component| component.as_os_str().to_string_lossy())
        .collect::<Vec<_>>()
        .join("/")
}

fn relative_path_string(root: &Path, path: &Path) -> String {
    path.strip_prefix(root)
        .map(path_to_profile_string)
        .unwrap_or_else(|_| "<outside-superworkspace>".to_owned())
}

fn join_profile_path(parent: &str, child: &str) -> String {
    if parent.is_empty() || parent == "." {
        child.to_owned()
    } else {
        format!("{parent}/{child}")
    }
}

fn repository_complete(repository: &RepositoryInventory) -> bool {
    repository.availability == "available"
        && repository.commit_matches_expected != Some(false)
        && repository.remote_url.is_some()
        && repository.dirty.is_some()
        && repository.submodules.iter().all(repository_complete)
}

fn append_repository_pin_diagnostics(
    repositories: &[RepositoryInventory],
    diagnostics: &mut Vec<String>,
) {
    for repository in repositories {
        if repository.commit_matches_expected == Some(false) {
            if let Some(expected) = repository.expected_commit.as_deref() {
                diagnostics.push(format!(
                    "source '{}' is checked out at {}, while its parent gitlink expects {expected}",
                    repository.relative_path,
                    repository
                        .observed_commit
                        .as_deref()
                        .unwrap_or("an unknown commit")
                ));
            }
        }
        append_repository_pin_diagnostics(&repository.submodules, diagnostics);
    }
}

fn derived(kind: &str, path: PathBuf) -> DerivedDataInventory {
    DerivedDataInventory {
        present: path.is_dir(),
        path,
        kind: kind.to_owned(),
        regenerable_locally: true,
    }
}

fn build_toolchain_readiness(
    status: Option<BuildToolchainStatus>,
    toolchain_pin: Option<&ToolchainInventory>,
) -> [ManagedToolInventory; 5] {
    let rust_toolchain_root = toolchain_pin.map(|pin| {
        format!(
            "tools/rustup/home/toolchains/{}-{}/",
            pin.version,
            host_identity().target_triple
        )
    });
    let entries = [
        (
            "rust-analyzer",
            status.map(|status| status.rust_analyzer_installed),
            rust_toolchain_root
                .as_ref()
                .map(|root| format!("{root}bin/rust-analyzer")),
        ),
        (
            "linux-gnu-target",
            status.map(|status| status.linux_gnu_target_installed),
            rust_toolchain_root
                .as_ref()
                .map(|root| format!("{root}lib/rustlib/{}/", crate::toolchain::LINUX_GNU_TARGET)),
        ),
        (
            "linux-gnu-linker",
            status.map(|status| status.linux_gnu_linker_installed),
            Some("tools/zig".to_owned()),
        ),
        (
            "windows-gnu-target",
            status.map(|status| status.windows_gnu_target_installed),
            rust_toolchain_root.as_ref().map(|root| {
                format!(
                    "{root}lib/rustlib/{}/",
                    crate::toolchain::WINDOWS_GNU_TARGET
                )
            }),
        ),
        (
            "windows-gnu-linker",
            status.map(|status| status.windows_gnu_linker_installed),
            Some("tools/llvm-mingw".to_owned()),
        ),
    ];
    entries.map(|(provider, installed, managed_path)| ManagedToolInventory {
        provider: provider.to_owned(),
        installed,
        version: None,
        managed_path,
        detail: match installed {
            Some(false) => Some("missing from the Vapor-managed toolset".to_owned()),
            None => Some("Vapor-managed tool readiness status is unavailable".to_owned()),
            Some(true) => None,
        },
    })
}

#[cfg(test)]
mod tests {
    use super::{
        PortableDeveloperSetupProfile, PortableRepositoryPin, PortableSuperworkspaceProfile,
        RepositoryInventory, SetupRoots, ToolchainInventory, append_repository_pin_diagnostics,
        build_toolchain_readiness, derived, read_role, registered_source_inventory,
        safe_relative_path, sanitize_remote_url, validate_portable_developer_setup_profile,
    };
    use crate::BuildToolchainStatus;
    use std::{
        fs,
        path::{Path, PathBuf},
    };

    fn repository(relative_path: &str) -> RepositoryInventory {
        RepositoryInventory {
            relative_path: relative_path.to_owned(),
            availability: "available".to_owned(),
            remote_url: None,
            expected_commit: None,
            observed_commit: None,
            commit_matches_expected: None,
            dirty: None,
            submodules: Vec::new(),
        }
    }

    #[test]
    fn setup_profile_labels_app_instance_and_local_regeneration_precisely() {
        let roots = SetupRoots {
            app_instance_root: PathBuf::from(
                "/home/leslie/.local/share/vapor/apps/vapor/releases/0.5.0",
            ),
            user_data: PathBuf::from("/home/leslie/.local/share/vapor"),
            state: PathBuf::from("/home/leslie/.local/share/vapor/state"),
            superworkspace: Some(PathBuf::from("/home/leslie/Vapor")),
            sources: Some(PathBuf::from("/home/leslie/Vapor/sources")),
            cargo_home: PathBuf::from("/home/leslie/.local/share/vapor/tools/cargo"),
            rustup_home: PathBuf::from("/home/leslie/.local/share/vapor/tools/rustup"),
            cargo_targets: PathBuf::from("/home/leslie/.local/share/vapor/targets"),
            build_cache: PathBuf::from("/home/leslie/.local/share/vapor/cache/build"),
            output: PathBuf::from("/home/leslie/.local/share/vapor/output"),
            app_releases: PathBuf::from("/home/leslie/.local/share/vapor/apps/vapor/releases"),
        };
        let root_json = serde_json::to_value(roots).expect("roots serialize");
        let derived_json = serde_json::to_value(derived(
            "cargo-targets",
            PathBuf::from("/home/leslie/.local/share/vapor/targets"),
        ))
        .expect("derived data serializes");

        assert!(root_json.get("app_instance_root").is_some());
        assert!(root_json.get("vapor_home").is_none());
        assert_eq!(derived_json["regenerable_locally"], true);
        assert!(derived_json.get("reproducible").is_none());
    }

    #[test]
    fn setup_profile_reads_role_from_fresh_root_data_state_directory() {
        let root = std::env::temp_dir().join(format!(
            "vapor-setup-profile-state-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("system clock after epoch")
                .as_nanos()
        ));
        let state_root = vapor_product_layout::state_root_for(&root).unwrap();
        fs::create_dir_all(&state_root).expect("create fresh root state directory");
        fs::write(
            state_root.join("role.toml"),
            "schema = 2\nrole = \"developer\"\n",
        )
        .expect("write Developer role");

        let role = read_role(&state_root.join("role.toml"), &mut Vec::new());

        assert_eq!(role.role, "developer");
        assert!(role.state_present);
        assert!(role.valid);
        fs::remove_dir_all(root).expect("remove test root");
    }

    fn portable_profile() -> PortableDeveloperSetupProfile {
        PortableDeveloperSetupProfile {
            schema: super::PORTABLE_PROFILE_SCHEMA,
            role: "developer".to_owned(),
            active_release: None,
            toolchain_pin: None,
            sources_complete: true,
            superworkspace: Some(PortableSuperworkspaceProfile {
                repositories: vec![PortableRepositoryPin {
                    relative_path: "sources/Vapor-Client".to_owned(),
                    remote_url: Some("https://github.com/GHF-Studios/Vapor-Client".to_owned()),
                    commit: Some("a".repeat(40)),
                    expected_commit: None,
                    local_changes_excluded: false,
                    submodules: Vec::new(),
                }],
                registered_sources: vec!["sources/Vapor-Client".to_owned()],
                active_source: Some("sources/Vapor-Client".to_owned()),
            }),
            host_prerequisites: Vec::new(),
            managed_tools: Vec::new(),
            derived_data: Vec::new(),
            diagnostics: Vec::new(),
        }
    }

    #[test]
    fn portable_profile_does_not_export_host_git_as_a_managed_tool() {
        let inventory = super::DeveloperSetupInventory {
            schema: super::PROFILE_SCHEMA,
            host: super::HostIdentity {
                operating_system: "linux".to_owned(),
                architecture: "x86_64".to_owned(),
                abi: "gnu".to_owned(),
                target_triple: "x86_64-unknown-linux-gnu".to_owned(),
            },
            roots: SetupRoots {
                app_instance_root: PathBuf::from("/tmp/app"),
                user_data: PathBuf::from("/tmp/vapor"),
                state: PathBuf::from("/tmp/vapor/state"),
                superworkspace: Some(PathBuf::from("/tmp/workspace")),
                sources: Some(PathBuf::from("/tmp/workspace/sources")),
                cargo_home: PathBuf::from("/tmp/vapor/tools/cargo"),
                rustup_home: PathBuf::from("/tmp/vapor/tools/rustup"),
                cargo_targets: PathBuf::from("/tmp/vapor/targets"),
                build_cache: PathBuf::from("/tmp/vapor/cache/build"),
                output: PathBuf::from("/tmp/vapor/output"),
                app_releases: PathBuf::from("/tmp/vapor/apps/vapor/releases"),
            },
            installation: super::InstallationInventory {
                resolution_source: "test".to_owned(),
                active_release: None,
                active_release_present: false,
                toolchain_pin: None,
            },
            role: super::RoleInventory {
                role: "developer".to_owned(),
                state_present: true,
                valid: true,
            },
            sources: super::SourceInventory {
                registered_superworkspace: Some(PathBuf::from("/tmp/workspace")),
                active_source: None,
                known_source_count: 0,
                registered_sources: Vec::new(),
                repositories: Vec::new(),
                complete: true,
            },
            host_prerequisites: vec![super::HostPrerequisiteInventory {
                provider: "git".to_owned(),
                installed: Some(true),
                version: Some("2.56.0".to_owned()),
                detail: None,
            }],
            managed_tools: vec![super::ManagedToolInventory {
                provider: "steamcmd".to_owned(),
                installed: Some(true),
                version: None,
                managed_path: Some("tools/steamcmd".to_owned()),
                detail: None,
            }],
            integrations: super::IntegrationInventory {
                platform_ssh_state_root: PathBuf::from("/tmp/vapor/ssh"),
                platform_ssh_private_key_present: false,
                platform_ssh_public_key_present: false,
                platform_known_hosts_present: false,
            },
            derived_data: Vec::new(),
            diagnostics: Vec::new(),
        };

        let profile = super::portable_developer_setup_profile(&inventory);

        assert_eq!(
            profile
                .managed_tools
                .iter()
                .map(|tool| tool.provider.as_str())
                .collect::<Vec<_>>(),
            ["steamcmd"]
        );
        assert_eq!(profile.host_prerequisites[0].provider, "git");
    }

    #[test]
    fn portable_setup_restore_validation_accepts_complete_relative_pins() {
        validate_portable_developer_setup_profile(&portable_profile())
            .expect("complete portable profile is restorable");
    }

    #[test]
    fn portable_setup_restore_accepts_schema_three_profiles_without_host_prerequisites() {
        let mut legacy_json = serde_json::to_value(portable_profile()).unwrap();
        legacy_json["schema"] = serde_json::json!(3);
        legacy_json
            .as_object_mut()
            .unwrap()
            .remove("host_prerequisites");

        let legacy: PortableDeveloperSetupProfile =
            serde_json::from_value(legacy_json).expect("schema 3 profile remains readable");

        assert!(legacy.host_prerequisites.is_empty());
        validate_portable_developer_setup_profile(&legacy)
            .expect("legacy complete profile remains restorable");
    }

    #[test]
    fn portable_setup_restore_validation_accepts_observed_submodule_drift() {
        let mut profile = portable_profile();
        profile.superworkspace.as_mut().unwrap().repositories[0]
            .submodules
            .push(PortableRepositoryPin {
                relative_path: "sources/Vapor-Client/Vapor".to_owned(),
                remote_url: Some("https://github.com/GHF-Studios/Vapor.git".to_owned()),
                commit: Some("c".repeat(40)),
                expected_commit: Some("b".repeat(40)),
                local_changes_excluded: false,
                submodules: Vec::new(),
            });

        validate_portable_developer_setup_profile(&profile)
            .expect("clean observed submodule commit remains restorable despite gitlink drift");
    }

    #[test]
    fn portable_setup_restore_validation_rejects_unsafe_repository_paths() {
        let mut profile = portable_profile();
        profile.superworkspace.as_mut().unwrap().repositories[0].relative_path =
            "../../outside".to_owned();

        let error = validate_portable_developer_setup_profile(&profile)
            .expect_err("unsafe relative path must be rejected");
        assert!(error.to_string().contains("unsafe repository path"));
    }

    #[test]
    fn portable_setup_restore_paths_use_a_canonical_windows_safe_grammar() {
        for unsafe_path in [
            "",
            "/sources/client",
            "C:client",
            "C:/client",
            "//server/share",
            "sources\\client",
            "sources//client",
            "sources/./client",
            "sources/../client",
            "sources/name:stream",
            "sources/NUL.txt",
            "sources/COM¹.log",
            "sources/trailing.",
            "sources/trailing ",
            "sources/control\u{0001}char",
        ] {
            assert!(
                safe_relative_path(unsafe_path).is_none(),
                "expected non-portable path to be rejected: {unsafe_path:?}"
            );
        }

        assert_eq!(
            safe_relative_path("sources/Loo-Cast").as_deref(),
            Some(Path::new("sources/Loo-Cast"))
        );
        assert!(safe_relative_path("sources/project name").is_some());
        assert!(safe_relative_path(&format!("sources/{}", "🧑".repeat(64))).is_none());
        assert!(safe_relative_path("sources/\u{0085}name").is_some());
    }

    #[test]
    fn portable_setup_restore_validation_rejects_case_aliasing_repository_roots() {
        let mut profile = portable_profile();
        profile
            .superworkspace
            .as_mut()
            .unwrap()
            .repositories
            .push(PortableRepositoryPin {
                relative_path: "Sources/vapor-client/child".to_owned(),
                remote_url: Some("https://github.com/GHF-Studios/child".to_owned()),
                commit: Some("b".repeat(40)),
                expected_commit: None,
                local_changes_excluded: false,
                submodules: Vec::new(),
            });

        let error = validate_portable_developer_setup_profile(&profile)
            .expect_err("case-insensitive root overlap must be rejected before restore");
        assert!(error.to_string().contains("case-insensitive"));
    }

    #[test]
    fn portable_setup_restore_validation_rejects_registered_source_case_aliases() {
        let mut profile = portable_profile();
        let workspace = profile.superworkspace.as_mut().unwrap();
        workspace.registered_sources[0] = "sources/vapor-client".to_owned();
        workspace.active_source = Some("sources/vapor-client".to_owned());

        let error = validate_portable_developer_setup_profile(&profile)
            .expect_err("registered source casing must match the pinned path spelling");
        assert!(error.to_string().contains("case-insensitive"));
    }

    #[test]
    fn portable_setup_restore_validation_rejects_incomplete_source_inventory() {
        let mut profile = portable_profile();
        profile.sources_complete = false;

        let error = validate_portable_developer_setup_profile(&profile)
            .expect_err("incomplete inventory must be rejected before restore");
        assert!(error.to_string().contains("incomplete source inventory"));
    }

    #[test]
    fn portable_setup_restore_validation_requires_sources_to_belong_to_pinned_repositories() {
        let mut profile = portable_profile();
        profile.superworkspace.as_mut().unwrap().registered_sources[0] =
            "untracked-tree".to_owned();
        profile.superworkspace.as_mut().unwrap().active_source = Some("untracked-tree".to_owned());

        let error = validate_portable_developer_setup_profile(&profile)
            .expect_err("untracked source identity must be rejected");
        assert!(error.to_string().contains("not inside a pinned repository"));
    }

    #[test]
    fn portable_setup_restore_validation_rejects_overlapping_root_repository_paths() {
        let mut profile = portable_profile();
        profile
            .superworkspace
            .as_mut()
            .unwrap()
            .repositories
            .push(PortableRepositoryPin {
                relative_path: "sources/Vapor-Client/child".to_owned(),
                remote_url: Some("https://github.com/GHF-Studios/child".to_owned()),
                commit: Some("b".repeat(40)),
                expected_commit: None,
                local_changes_excluded: false,
                submodules: Vec::new(),
            });

        let error = validate_portable_developer_setup_profile(&profile)
            .expect_err("overlapping roots must be rejected before staging");
        assert!(
            error
                .to_string()
                .contains("overlapping root repository paths")
        );
    }

    #[test]
    fn setup_profile_records_registered_source_roots_and_flags_external_roots() {
        let superworkspace = Path::new("/home/leslie/Vapor");
        let known = [
            PathBuf::from("/home/leslie/Vapor/sources/client"),
            PathBuf::from("/srv/private-project"),
        ];
        let repositories = [repository("sources/client")];

        let (registered, complete) =
            registered_source_inventory(&known, Some(superworkspace), &repositories);

        assert_eq!(registered.len(), 2);
        assert_eq!(
            registered[0].relative_path.as_deref(),
            Some("sources/client")
        );
        assert!(!registered[0].external);
        assert!(!registered[0].present);
        assert!(registered[0].matches_source_graph);
        assert_eq!(registered[1].relative_path, None);
        assert!(registered[1].external);
        assert!(!registered[1].matches_source_graph);
        assert!(!complete);
    }

    #[test]
    fn setup_profile_matches_registered_submodules_recursively() {
        let superworkspace = Path::new("/tmp/vapor-profile-tests");
        let known = [PathBuf::from(
            "/tmp/vapor-profile-tests/sources/client/crates/engine",
        )];
        let mut parent = repository("sources/client");
        parent
            .submodules
            .push(repository("sources/client/crates/engine"));

        let (registered, complete) =
            registered_source_inventory(&known, Some(superworkspace), &[parent]);

        assert!(registered[0].matches_source_graph);
        assert!(!registered[0].present);
        assert!(!complete);
    }

    #[test]
    fn setup_profile_explains_parent_gitlink_mismatches() {
        let mut platform = repository("sources/Vapor-Platform-Server");
        let mut atlas = repository("sources/Vapor-Platform-Server/Atlas");
        atlas.expected_commit = Some("a".repeat(40));
        atlas.observed_commit = Some("b".repeat(40));
        atlas.commit_matches_expected = Some(false);
        platform.submodules.push(atlas);

        let mut diagnostics = Vec::new();
        append_repository_pin_diagnostics(&[platform], &mut diagnostics);

        assert_eq!(
            diagnostics,
            [format!(
                "source 'sources/Vapor-Platform-Server/Atlas' is checked out at {}, while its parent gitlink expects {}",
                "b".repeat(40),
                "a".repeat(40)
            )]
        );
    }

    #[test]
    fn setup_profile_sanitizes_remote_urls_without_exporting_local_paths() {
        assert_eq!(
            sanitize_remote_url("https://user:secret@github.com/org/repo.git?token=secret"),
            Some("https://github.com/org/repo.git".to_owned())
        );
        assert_eq!(
            sanitize_remote_url("git@github.com:org/repo.git"),
            Some("github.com:org/repo.git".to_owned())
        );
        assert_eq!(
            sanitize_remote_url("../sibling.git"),
            Some("../sibling.git".to_owned())
        );
        assert_eq!(
            sanitize_remote_url("file:///home/leslie/private/repo"),
            None
        );
        assert_eq!(sanitize_remote_url("/home/leslie/private/repo"), None);
        assert_eq!(
            super::portable_remote_url("github.com:GHF-Studios/Vapor.git", true),
            Some("https://github.com/GHF-Studios/Vapor.git".to_owned())
        );
        assert_eq!(
            super::portable_remote_url("../sibling.git", false),
            Some("../sibling.git".to_owned())
        );
        assert_eq!(super::portable_remote_url("../sibling.git", true), None);
    }

    #[test]
    fn portable_repository_profile_keeps_pins_and_excludes_host_paths() {
        let mut parent = repository("sources/Vapor-Client");
        parent.remote_url = Some("https://github.com/GHF-Studios/Vapor-Client.git".to_owned());
        parent.observed_commit = Some("a".repeat(40));
        parent.dirty = Some(super::DirtyTreeSummary {
            dirty: true,
            changed_entries: 2,
            untracked_entries: 1,
        });
        let mut child = repository("sources/Vapor-Client/Vapor");
        child.remote_url = Some("https://github.com/GHF-Studios/Vapor.git".to_owned());
        child.expected_commit = Some("b".repeat(40));
        child.observed_commit = Some("b".repeat(40));
        child.commit_matches_expected = Some(true);
        parent.submodules.push(child);

        let portable = super::portable_repository(&parent, true).expect("portable repo");
        let json = serde_json::to_value(&portable).expect("portable repo serializes");

        assert_eq!(portable.relative_path, "sources/Vapor-Client");
        assert_eq!(portable.commit, Some("a".repeat(40)));
        assert_eq!(portable.submodules[0].commit, Some("b".repeat(40)));
        assert_eq!(portable.submodules[0].expected_commit, Some("b".repeat(40)));
        assert!(portable.local_changes_excluded);
        assert!(json.get("observed_commit").is_none());
        assert!(
            json.to_string()
                .contains("github.com/GHF-Studios/Vapor-Client.git")
        );
        assert!(!json.to_string().contains("/home/"));
    }

    #[test]
    fn portable_profile_resolves_relative_submodule_remotes_and_stays_complete() {
        let mut parent = repository("sources/Vapor-Client");
        parent.remote_url = Some("https://github.com/GHF-Studios/Vapor-Client.git".to_owned());
        parent.observed_commit = Some("a".repeat(40));
        parent.dirty = Some(super::DirtyTreeSummary {
            dirty: false,
            changed_entries: 0,
            untracked_entries: 0,
        });
        let mut child = repository("sources/Vapor-Client/Vapor");
        child.remote_url = Some("../Vapor.git".to_owned());
        child.expected_commit = Some("b".repeat(40));
        child.observed_commit = Some("b".repeat(40));
        child.dirty = Some(super::DirtyTreeSummary {
            dirty: false,
            changed_entries: 0,
            untracked_entries: 0,
        });
        let mut nested = repository("sources/Vapor-Client/Vapor/Atlas");
        nested.remote_url = Some("./nested/Atlas.git".to_owned());
        nested.expected_commit = Some("c".repeat(40));
        nested.observed_commit = Some("c".repeat(40));
        nested.dirty = Some(super::DirtyTreeSummary {
            dirty: false,
            changed_entries: 0,
            untracked_entries: 0,
        });
        child.submodules.push(nested);
        parent.submodules.push(child);

        let portable = super::portable_repository(&parent, true).expect("portable repo");
        assert_eq!(
            portable.submodules[0].remote_url.as_deref(),
            Some("https://github.com/GHF-Studios/Vapor.git")
        );
        assert_eq!(
            portable.submodules[0].submodules[0].remote_url.as_deref(),
            Some("https://github.com/GHF-Studios/Vapor/nested/Atlas.git")
        );
        assert!(super::portable_repository_complete(&parent, true));
        assert_eq!(
            super::resolve_portable_submodule_remote(
                "https://github.com/GHF-Studios/Vapor-Client.git",
                "../../../outside.git"
            ),
            None
        );
    }

    #[test]
    fn portable_repository_profile_preserves_observed_commit_and_parent_gitlink() {
        let mut parent = repository("sources/Vapor-Platform-Server");
        parent.remote_url =
            Some("https://github.com/GHF-Studios/Vapor-Platform-Server.git".to_owned());
        parent.observed_commit = Some("a".repeat(40));
        parent.dirty = Some(super::DirtyTreeSummary {
            dirty: false,
            changed_entries: 0,
            untracked_entries: 0,
        });
        let mut child = repository("sources/Vapor-Platform-Server/Atlas");
        child.remote_url = Some("https://github.com/GHF-Studios/Atlas.git".to_owned());
        child.expected_commit = Some("b".repeat(40));
        child.observed_commit = Some("c".repeat(40));
        child.commit_matches_expected = Some(false);
        child.dirty = Some(super::DirtyTreeSummary {
            dirty: false,
            changed_entries: 0,
            untracked_entries: 0,
        });
        parent.submodules.push(child);

        let portable = super::portable_repository(&parent, true).expect("portable repo");
        let child_json = serde_json::to_value(&portable.submodules[0]).expect("child serializes");

        assert_eq!(portable.submodules[0].commit, Some("c".repeat(40)));
        assert_eq!(child_json["expected_commit"], "b".repeat(40));
        assert!(super::portable_repository_complete(
            &parent.submodules[0],
            false
        ));
    }

    #[test]
    fn portable_repository_profile_refuses_incomplete_or_unsafe_pins() {
        let mut missing_pin = repository("sources/client");
        missing_pin.remote_url = Some("https://github.com/org/client.git".to_owned());
        missing_pin.observed_commit = None;
        assert_eq!(
            super::portable_repository(&missing_pin, true)
                .expect("incomplete pin remains reportable")
                .commit,
            None
        );

        let mut unsafe_path = repository("../outside");
        unsafe_path.remote_url = Some("https://github.com/org/client.git".to_owned());
        unsafe_path.observed_commit = Some("c".repeat(40));
        assert!(super::portable_repository(&unsafe_path, true).is_err());

        let mut relative_remote = repository("sources/client");
        relative_remote.remote_url = Some("../private/client.git".to_owned());
        relative_remote.observed_commit = Some("d".repeat(40));
        assert_eq!(
            super::portable_repository(&relative_remote, true)
                .expect("root pin remains reportable")
                .remote_url,
            None
        );
    }

    #[test]
    fn setup_profile_reports_analyzer_and_cross_target_readiness() {
        let pin = ToolchainInventory {
            schema: Some(1),
            channel: "stable".to_owned(),
            version: "1.90.0".to_owned(),
            date: "2026-09-10".to_owned(),
        };
        let readiness = build_toolchain_readiness(
            Some(BuildToolchainStatus {
                rust_installed: true,
                rust_analyzer_installed: false,
                linux_gnu_target_installed: true,
                linux_gnu_linker_installed: true,
                windows_gnu_target_installed: false,
                windows_gnu_linker_installed: true,
            }),
            Some(&pin),
        );

        assert_eq!(readiness.len(), 5);
        assert_eq!(readiness[0].provider, "rust-analyzer");
        assert_eq!(readiness[0].installed, Some(false));
        assert_eq!(readiness[1].provider, "linux-gnu-target");
        assert_eq!(readiness[1].installed, Some(true));
        assert_eq!(readiness[2].provider, "linux-gnu-linker");
        assert_eq!(readiness[2].installed, Some(true));
        assert_eq!(readiness[3].provider, "windows-gnu-target");
        assert_eq!(readiness[3].installed, Some(false));
        assert_eq!(readiness[4].provider, "windows-gnu-linker");
        assert_eq!(readiness[4].installed, Some(true));
        assert_eq!(
            readiness[0].managed_path.as_deref(),
            Some("tools/rustup/home/toolchains/1.90.0-x86_64-unknown-linux-gnu/bin/rust-analyzer")
        );
        assert_eq!(readiness[2].managed_path.as_deref(), Some("tools/zig"));
        assert_eq!(
            readiness[4].managed_path.as_deref(),
            Some("tools/llvm-mingw")
        );
        assert!(readiness.iter().all(|tool| tool.version.is_none()));
    }

    #[test]
    fn setup_profile_marks_build_toolchain_status_unavailable_explicitly() {
        let readiness = build_toolchain_readiness(None, None);

        assert_eq!(readiness.len(), 5);
        assert!(readiness.iter().all(|tool| tool.installed.is_none()));
        assert!(readiness.iter().all(|tool| tool.detail.is_some()));
        assert!(readiness.iter().all(|tool| tool.managed_path.is_none()
            || tool.managed_path.as_deref() == Some("tools/zig")
            || tool.managed_path.as_deref() == Some("tools/llvm-mingw")));
    }
}
