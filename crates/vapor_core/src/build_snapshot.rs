//! Signed Cargo target-snapshot verification and inactive staging extraction.
//!
//! This module verifies signed snapshot identity and bytes, exposes a bounded
//! zstd frame reader, and extracts an indexed archive only into a fresh,
//! inactive staging directory. Fetching and activation remain separate.

use ring::{digest, signature};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

const MANIFEST_SCHEMA_VERSION: u32 = 2;
const MAX_MANIFEST_BYTES: usize = 64 * 1024;
/// Hard compressed-size ceiling enforced by the Core snapshot verifier.
/// Callers must still provide a lower, evidence-based per-target limit.
pub const MAX_BUILD_SNAPSHOT_ARCHIVE_BYTES: u64 = 16 * 1024 * 1024 * 1024;
const SHA256_HEX_LENGTH: usize = 64;
const ED25519_SIGNATURE_HEX_LENGTH: usize = 128;
const SNAPSHOT_RECIPE_FILE: &str = "Vapor-Build-Snapshot.toml";
const SNAPSHOT_RECIPE_SCHEMA: u32 = 1;

/// The exact schema-v2 manifest signed by Build Cache Server.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct BuildSnapshotManifest {
    pub schema_version: u32,
    pub key_id: String,
    pub vapor_version: String,
    pub vapor_lock_sha256: String,
    pub toolchain_lock_sha256: String,
    pub build_host_triple: String,
    pub target_triple: String,
    pub build_recipe_sha256: String,
    pub builder_environment_digest: String,
    pub source_manifest_sha256: String,
    pub archive_sha256: String,
    pub archive_size: u64,
    pub created_at_utc: String,
}

/// A validated logical snapshot archive path. The original spelling is kept
/// byte-for-byte; the collision key supports future cross-platform checks.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CanonicalArchivePath {
    path: String,
    windows_collision_key: String,
}

impl CanonicalArchivePath {
    pub fn as_str(&self) -> &str {
        &self.path
    }

    pub fn windows_collision_key(&self) -> &str {
        &self.windows_collision_key
    }
}

/// Validate an already slash-separated logical path from a snapshot archive.
///
/// The original UTF-8 spelling is preserved. The collision key uses Rust's
/// Unicode uppercase mapping, which is stable for the pinned Vapor toolchain;
/// no normalization or host filesystem lookup is performed. Directory member
/// suffixes (`/`) must be removed by the archive parser before calling.
///
/// This validates path syntax only. An index parser must additionally enforce
/// the declared `core/` or full stable workspace-id root and reject duplicate
/// `windows_collision_key` values across entries.
pub fn canonicalize_archive_path(path: &str) -> Result<CanonicalArchivePath, BuildSnapshotError> {
    let reject = |reason| BuildSnapshotError::InvalidArchivePath {
        path: path.to_owned(),
        reason,
    };

    if path.is_empty() {
        return Err(reject("path is empty"));
    }
    if path.starts_with('/') || path.ends_with('/') || path.contains('\\') {
        return Err(reject(
            "path must use canonical relative slash-separated form",
        ));
    }

    for component in path.split('/') {
        if component.is_empty() || component == "." || component == ".." {
            return Err(reject("path contains an empty or traversal component"));
        }
        if component.ends_with('.') || component.ends_with(' ') {
            return Err(reject(
                "Windows path components cannot end in a dot or space",
            ));
        }
        if component.chars().any(|character| {
            character.is_control() || matches!(character, '<' | '>' | ':' | '"' | '|' | '?' | '*')
        }) {
            return Err(reject(
                "path contains a control or Windows-reserved character",
            ));
        }

        let device_basename = component.split('.').next().unwrap_or_default();
        let uppercase = device_basename.to_ascii_uppercase();
        if matches!(
            uppercase.as_str(),
            "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
        ) || ["COM", "LPT"].iter().any(|prefix| {
            uppercase.strip_prefix(prefix).is_some_and(|suffix| {
                matches!(
                    suffix,
                    "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
                )
            })
        }) {
            return Err(reject("path contains a reserved Windows device name"));
        }
    }

    Ok(CanonicalArchivePath {
        path: path.to_owned(),
        windows_collision_key: path.chars().flat_map(char::to_uppercase).collect(),
    })
}

/// Measured limits supplied by the caller; this module does not guess quotas.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SnapshotIndexLimits {
    pub max_index_bytes: usize,
    pub max_entry_count: u64,
    pub max_total_file_bytes: u64,
    pub max_path_bytes: usize,
}

fn validate_snapshot_index_limits(limits: &SnapshotIndexLimits) -> Result<(), BuildSnapshotError> {
    if limits.max_index_bytes == 0
        || limits.max_entry_count == 0
        || limits.max_total_file_bytes == 0
        || limits.max_path_bytes == 0
    {
        return Err(BuildSnapshotError::InvalidSnapshotIndex(
            "all target limits must be nonzero".to_owned(),
        ));
    }
    Ok(())
}

fn validate_snapshot_compressed_limit(max_compressed_bytes: u64) -> Result<(), BuildSnapshotError> {
    if max_compressed_bytes == 0 || max_compressed_bytes > MAX_BUILD_SNAPSHOT_ARCHIVE_BYTES {
        return Err(BuildSnapshotError::InvalidSnapshotLimits);
    }
    Ok(())
}

fn validate_snapshot_capture_limits(
    index_limits: &SnapshotIndexLimits,
    max_compressed_bytes: u64,
) -> Result<(), BuildSnapshotError> {
    validate_snapshot_index_limits(index_limits)?;
    validate_snapshot_compressed_limit(max_compressed_bytes)
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct SnapshotCaptureRecipeDocument {
    schema: u32,
    source_container_repository_id: String,
    workspace_paths: Vec<String>,
    profiles: Vec<SnapshotBuildProfile>,
    runtime_targets: Vec<String>,
    snapshot_baselines: Vec<SnapshotHostBaseline>,
    build_operation: String,
    target_policy: String,
    root_policy: String,
    environment_policy: String,
    output_layout: String,
}

/// The build recipe digest intentionally excludes target OS/ABI and native
/// tool-provider pins. Those belong to the environment and toolchain locks.
#[derive(Clone, Debug, Serialize)]
struct SnapshotBuildRecipeIdentityDocument<'a> {
    schema: u32,
    workspace_paths: &'a [String],
    profiles: &'a [SnapshotBuildProfile],
    runtime_targets: &'a [String],
    build_operation: &'a str,
    target_policy: &'a str,
    root_policy: &'a str,
    environment_policy: &'a str,
    output_layout: &'a str,
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
struct SnapshotWorkspaceLockEntry {
    // Match Vapor's durable workspace identity. Repository URLs describe
    // source acquisition and do not belong in dependency compatibility.
    organization: String,
    name: String,
    cargo_lock_sha256: String,
}

#[derive(Clone, Debug, Serialize)]
struct SnapshotVaporLockDocument {
    schema: u32,
    workspaces: Vec<SnapshotWorkspaceLockEntry>,
}

#[derive(Clone, Debug, Serialize)]
struct SnapshotNativeProviderPin {
    target_triple: String,
    identity: String,
}

#[derive(Clone, Debug, Serialize)]
struct SnapshotEnvironmentIdentityDocument<'a> {
    builder_os: &'a str,
    builder_os_version: &'a str,
    abi: &'a str,
    abi_version: &'a str,
}

#[derive(Clone, Debug, Serialize)]
struct SnapshotToolchainLockDocument {
    schema: u32,
    rust: SnapshotRustToolchainPin,
    cargo: String,
    native_providers: Vec<SnapshotNativeProviderPin>,
}

#[derive(Clone, Debug, Serialize)]
struct SnapshotRustToolchainPin {
    channel: String,
    version: String,
    date: String,
}

/// Deterministic lock documents and digests used by the shared Developer/CI
/// snapshot contract. These are derived from registered source and managed
/// toolchain inputs; local paths and source revisions are excluded.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SnapshotLockDocuments {
    pub vapor_lock: Vec<u8>,
    pub vapor_lock_sha256: String,
    pub toolchain_lock: Vec<u8>,
    pub toolchain_lock_sha256: String,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct SnapshotHostBaseline {
    target_triple: String,
    builder_os: String,
    builder_os_version: String,
    abi: String,
    abi_version: String,
    native_provider_identity: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct SnapshotHostIdentity {
    os: String,
    os_version: String,
    abi: String,
    abi_version: String,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "lowercase")]
enum SnapshotBuildProfile {
    Debug,
    Release,
}

/// Core-resolved candidate scope from the registered Vapor Client checkout.
/// The recipe digest covers canonical workspace paths, profiles, the semantic
/// managed build operation, target/environment policy, and target layout.
#[derive(Clone, Debug)]
pub struct SnapshotCaptureContext {
    source_container_root: PathBuf,
    source_container_repository_id: String,
    workspaces: Vec<crate::VaporWorkspace>,
    profiles: Vec<SnapshotBuildProfile>,
    runtime_targets: Vec<String>,
    snapshot_baselines: Vec<SnapshotHostBaseline>,
    recipe_sha256: String,
}

impl SnapshotCaptureContext {
    pub fn recipe_sha256(&self) -> &str {
        &self.recipe_sha256
    }

    pub fn workspace_roots(&self) -> impl ExactSizeIterator<Item = &Path> {
        self.workspaces
            .iter()
            .map(|workspace| workspace.root.as_path())
    }

    pub fn source_container_root(&self) -> &Path {
        &self.source_container_root
    }

    pub fn source_manifest(
        &self,
        installation: &crate::VaporInstallation,
    ) -> Result<SnapshotSourceManifestReport, BuildSnapshotError> {
        let provider = crate::git_provider::resolve_managed(&installation.user_data_root())
            .map_err(BuildSnapshotError::ManagedBuild)?;
        let container_commit = snapshot_git_commit(&provider, &self.source_container_root)?;
        let (container_clean, _) =
            snapshot_git_cleanliness(&provider, &self.source_container_root)?;
        let mut workspaces = Vec::with_capacity(self.workspaces.len());
        for workspace in &self.workspaces {
            let relative = workspace
                .root
                .strip_prefix(&self.source_container_root)
                .map_err(|_| {
                    BuildSnapshotError::InvalidSnapshotIndex(
                        "snapshot workspace is outside its source container".to_owned(),
                    )
                })?;
            let relative = relative
                .to_str()
                .ok_or_else(|| {
                    BuildSnapshotError::InvalidSnapshotIndex(
                        "snapshot workspace path is not UTF-8".to_owned(),
                    )
                })?
                .replace('\\', "/");
            let expected_gitlink =
                snapshot_gitlink_commit(&provider, &self.source_container_root, &relative)?;
            let commit = snapshot_git_commit(&provider, &workspace.root)?;
            if commit != expected_gitlink {
                return Err(BuildSnapshotError::InvalidSnapshotIndex(format!(
                    "submodule `{relative}` is checked out at {commit}, but its parent Git link pins {expected_gitlink}"
                )));
            }
            let (clean, _) = snapshot_git_cleanliness(&provider, &workspace.root)?;
            workspaces.push(SnapshotSourcePin {
                repository_id: snapshot_workspace_repository_id(workspace)?,
                path: relative,
                gitlink_commit: Some(expected_gitlink),
                commit,
                clean,
            });
        }
        workspaces.sort_by(|left, right| left.path.cmp(&right.path));
        let document = SnapshotSourceManifestDocument {
            schema: 1,
            container: SnapshotSourcePin {
                repository_id: self.source_container_repository_id.clone(),
                path: ".".to_owned(),
                gitlink_commit: None,
                commit: container_commit,
                clean: container_clean,
            },
            workspaces,
        };
        canonical_snapshot_source_manifest(document)
    }

    pub fn profiles(&self) -> impl ExactSizeIterator<Item = &'static str> + '_ {
        self.profiles.iter().map(|profile| match profile {
            SnapshotBuildProfile::Debug => "debug",
            SnapshotBuildProfile::Release => "release",
        })
    }

    pub fn runtime_targets(&self) -> impl ExactSizeIterator<Item = &str> {
        self.runtime_targets.iter().map(String::as_str)
    }

    /// Stable target environment identity for the signed snapshot manifest.
    /// The identity intentionally excludes usernames, runner IDs, and paths.
    pub fn builder_environment_digest(
        &self,
        installation: &crate::VaporInstallation,
        target_triple: &str,
    ) -> Result<String, BuildSnapshotError> {
        if target_triple == "x86_64-unknown-linux-gnu"
            && !crate::linux_gnu_linker_installed(installation)
        {
            return Err(BuildSnapshotError::ManagedBuild(
                "the pinned Vapor-managed Zig Linux compiler is not installed".to_owned(),
            ));
        }
        resolve_snapshot_environment_digest(
            &self.snapshot_baselines,
            target_triple,
            &inspect_snapshot_host_identity()?,
        )
    }

    /// Derive the exact reusable dependency and managed-toolchain locks for
    /// this registered snapshot target. Workspace paths and Git revisions are
    /// deliberately omitted; source revisions are separate signed provenance.
    fn lock_documents(
        &self,
        target_triple: &str,
        toolchain: &crate::ManagedToolchain,
    ) -> Result<SnapshotLockDocuments, BuildSnapshotError> {
        let first = self.workspaces.first().ok_or_else(|| {
            BuildSnapshotError::InvalidSnapshotIndex("snapshot recipe has no workspaces".to_owned())
        })?;
        let pin = &first.manifest.toolchain;
        if self
            .workspaces
            .iter()
            .any(|workspace| workspace.manifest.toolchain != *pin)
        {
            return Err(BuildSnapshotError::InvalidSnapshotIndex(
                "all snapshot workspaces must use the same Vapor-managed toolchain pin".to_owned(),
            ));
        }
        if toolchain.pin != *pin {
            return Err(BuildSnapshotError::InvalidSnapshotIndex(
                "snapshot workspaces do not match the Vapor-managed toolchain used for the build"
                    .to_owned(),
            ));
        }
        let baseline = snapshot_baseline_for_target(&self.snapshot_baselines, target_triple)?;
        let workspace_entries = snapshot_workspace_lock_entries(&self.workspaces)?;
        let cargo_identity = managed_cargo_identity(toolchain)?;
        canonical_snapshot_lock_documents(
            workspace_entries,
            pin,
            &cargo_identity,
            &baseline.target_triple,
            &baseline.native_provider_identity,
        )
    }
}

/// Result of the Vapor-owned candidate-preparation build matrix. Counts
/// describe completed workspace/target/profile jobs; this is still a build,
/// not a candidate archive or publication result.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SnapshotBuildReport {
    pub workspace_count: usize,
    pub runtime_target_count: usize,
    pub profile_count: usize,
    pub completed_workspace_builds: usize,
    pub build_host_triple: String,
    pub runtime_target_triple: String,
    pub build_recipe_sha256: String,
    pub builder_environment_digest: String,
    pub vapor_lock_sha256: String,
    pub toolchain_lock_sha256: String,
    pub source_manifest_sha256: String,
    pub source_clean: bool,
    pub source_manifest: Vec<u8>,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
struct SnapshotSourceManifestDocument {
    schema: u32,
    container: SnapshotSourcePin,
    workspaces: Vec<SnapshotSourcePin>,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
struct SnapshotSourcePin {
    repository_id: String,
    path: String,
    gitlink_commit: Option<String>,
    commit: String,
    clean: bool,
}

/// Immutable source pins used to audit a locally captured candidate. A dirty
/// source manifest is diagnostic only and cannot be published.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SnapshotSourceManifestReport {
    pub sha256: String,
    pub source_clean: bool,
    pub manifest: Vec<u8>,
}

fn snapshot_workspace_repository_id(
    workspace: &crate::VaporWorkspace,
) -> Result<String, BuildSnapshotError> {
    let organization = workspace.manifest.workspace.organization.trim();
    let name = workspace.manifest.workspace.name.trim();
    if !valid_repository_component(organization) || !valid_repository_component(name) {
        return Err(BuildSnapshotError::InvalidSnapshotIndex(format!(
            "workspace `{}` has an invalid canonical repository identity",
            workspace.root.display()
        )));
    }
    Ok(format!(
        "{}/{}",
        organization.to_ascii_lowercase(),
        name.to_ascii_lowercase()
    ))
}

fn valid_repository_component(value: &str) -> bool {
    !value.is_empty()
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
}

fn snapshot_git_output(
    provider: &crate::git_provider::GitProvider,
    repository: &Path,
    arguments: &[&str],
) -> Result<std::process::Output, BuildSnapshotError> {
    let repository = repository.to_str().ok_or_else(|| {
        BuildSnapshotError::InvalidSnapshotIndex("Git repository path is not UTF-8".to_owned())
    })?;
    let mut command_arguments = vec![
        "-C",
        repository,
        "--no-optional-locks",
        "-c",
        "core.fsmonitor=false",
    ];
    command_arguments.extend_from_slice(arguments);
    provider
        .run_output_for_identity(command_arguments)
        .map_err(|error| BuildSnapshotError::ManagedBuild(error.to_string()))
}

fn snapshot_git_commit(
    provider: &crate::git_provider::GitProvider,
    repository: &Path,
) -> Result<String, BuildSnapshotError> {
    let top_level = snapshot_git_output(provider, repository, &["rev-parse", "--show-toplevel"])?;
    if !top_level.status.success() {
        return Err(BuildSnapshotError::InvalidSnapshotIndex(format!(
            "managed Git could not identify the repository root for `{}`",
            repository.display()
        )));
    }
    let top_level = std::str::from_utf8(&top_level.stdout)
        .map_err(|_| {
            BuildSnapshotError::InvalidSnapshotIndex(
                "managed Git returned a non-UTF-8 repository root".to_owned(),
            )
        })?
        .trim();
    let actual_root = fs::canonicalize(top_level).map_err(BuildSnapshotError::Io)?;
    let expected_root = fs::canonicalize(repository).map_err(BuildSnapshotError::Io)?;
    if actual_root != expected_root {
        return Err(BuildSnapshotError::InvalidSnapshotIndex(format!(
            "managed Git resolved `{}` to a different repository root",
            repository.display()
        )));
    }
    let output = snapshot_git_output(
        provider,
        repository,
        &["rev-parse", "--verify", "HEAD^{commit}"],
    )?;
    if !output.status.success() {
        return Err(BuildSnapshotError::InvalidSnapshotIndex(format!(
            "managed Git could not resolve the checked-out commit in `{}`",
            repository.display()
        )));
    }
    let commit = std::str::from_utf8(&output.stdout)
        .map_err(|_| {
            BuildSnapshotError::InvalidSnapshotIndex(
                "managed Git returned a non-UTF-8 commit ID".to_owned(),
            )
        })?
        .trim()
        .to_owned();
    if !valid_git_object_id(&commit) {
        return Err(BuildSnapshotError::InvalidSnapshotIndex(format!(
            "managed Git returned an invalid commit ID for `{}`",
            repository.display()
        )));
    }
    Ok(commit)
}

fn snapshot_gitlink_commit(
    provider: &crate::git_provider::GitProvider,
    container: &Path,
    relative_path: &str,
) -> Result<String, BuildSnapshotError> {
    let output = snapshot_git_output(
        provider,
        container,
        &["ls-tree", "-z", "HEAD", "--", relative_path],
    )?;
    if !output.status.success() {
        return Err(BuildSnapshotError::InvalidSnapshotIndex(format!(
            "managed Git could not resolve the parent Git link for `{relative_path}`"
        )));
    }
    parse_snapshot_gitlink_record(&output.stdout, relative_path)
}

fn parse_snapshot_gitlink_record(
    output: &[u8],
    relative_path: &str,
) -> Result<String, BuildSnapshotError> {
    let record = output.strip_suffix(&[0]).ok_or_else(|| {
        BuildSnapshotError::InvalidSnapshotIndex(format!(
            "parent Git link for `{relative_path}` is missing"
        ))
    })?;
    if record.contains(&0) {
        return Err(BuildSnapshotError::InvalidSnapshotIndex(format!(
            "parent Git link for `{relative_path}` is ambiguous"
        )));
    }
    let record = std::str::from_utf8(record).map_err(|_| {
        BuildSnapshotError::InvalidSnapshotIndex(
            "managed Git returned a non-UTF-8 parent Git link".to_owned(),
        )
    })?;
    let (metadata, path) = record.split_once('\t').ok_or_else(|| {
        BuildSnapshotError::InvalidSnapshotIndex(format!(
            "parent Git link for `{relative_path}` has invalid output"
        ))
    })?;
    let mut fields = metadata.split_ascii_whitespace();
    let mode = fields.next();
    let kind = fields.next();
    let commit = fields.next();
    if mode != Some("160000")
        || kind != Some("commit")
        || path != relative_path
        || fields.next().is_some()
        || !commit.is_some_and(valid_git_object_id)
    {
        return Err(BuildSnapshotError::InvalidSnapshotIndex(format!(
            "parent entry for `{relative_path}` is not one exact submodule Git link"
        )));
    }
    Ok(commit.expect("validated commit field").to_owned())
}

fn snapshot_git_cleanliness(
    provider: &crate::git_provider::GitProvider,
    repository: &Path,
) -> Result<(bool, usize), BuildSnapshotError> {
    let output = snapshot_git_output(
        provider,
        repository,
        &[
            "status",
            "--porcelain=v1",
            "-z",
            "--untracked-files=all",
            "--ignored=matching",
        ],
    )?;
    if !output.status.success() {
        return Err(BuildSnapshotError::InvalidSnapshotIndex(format!(
            "managed Git could not inspect source cleanliness in `{}`",
            repository.display()
        )));
    }
    let changed_entries = output
        .stdout
        .split(|byte| *byte == 0)
        .filter(|entry| !entry.is_empty())
        .count();
    Ok((changed_entries == 0, changed_entries))
}

fn valid_git_object_id(value: &str) -> bool {
    matches!(value.len(), 40 | 64)
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn canonical_snapshot_source_manifest(
    mut document: SnapshotSourceManifestDocument,
) -> Result<SnapshotSourceManifestReport, BuildSnapshotError> {
    document
        .workspaces
        .sort_by(|left, right| left.path.cmp(&right.path));
    if document.schema != 1
        || document.container.path != "."
        || document.container.gitlink_commit.is_some()
        || !valid_repository_id(&document.container.repository_id)
        || !valid_git_object_id(&document.container.commit)
    {
        return Err(BuildSnapshotError::InvalidSnapshotIndex(
            "source manifest has an invalid container identity".to_owned(),
        ));
    }
    for workspace in &document.workspaces {
        if !valid_repository_id(&workspace.repository_id)
            || !valid_git_object_id(&workspace.commit)
            || workspace.gitlink_commit.as_deref() != Some(workspace.commit.as_str())
            || !matches!(
                normalized_recipe_workspace_path(Path::new(&workspace.path)),
                Ok(path) if path == workspace.path
            )
        {
            return Err(BuildSnapshotError::InvalidSnapshotIndex(format!(
                "source manifest has an invalid submodule pin for `{}`",
                workspace.path
            )));
        }
    }
    if document
        .workspaces
        .windows(2)
        .any(|pair| pair[0].path == pair[1].path)
    {
        return Err(BuildSnapshotError::InvalidSnapshotIndex(
            "source manifest repeats a submodule path".to_owned(),
        ));
    }
    let manifest = serde_json::to_vec(&document).map_err(|error| {
        BuildSnapshotError::InvalidSnapshotIndex(format!(
            "failed to encode canonical source manifest: {error}"
        ))
    })?;
    let source_clean =
        document.container.clean && document.workspaces.iter().all(|workspace| workspace.clean);
    Ok(SnapshotSourceManifestReport {
        sha256: hex_digest(&manifest),
        source_clean,
        manifest,
    })
}

fn ensure_snapshot_source_manifest_stable(
    before: &SnapshotSourceManifestReport,
    after: &SnapshotSourceManifestReport,
) -> Result<(), BuildSnapshotError> {
    if before.sha256 != after.sha256 {
        return Err(BuildSnapshotError::InvalidSnapshotIndex(
            "source provenance changed during the snapshot build; candidate preparation was rejected"
                .to_owned(),
        ));
    }
    Ok(())
}

fn valid_repository_id(value: &str) -> bool {
    let Some((organization, name)) = value.split_once('/') else {
        return false;
    };
    !name.contains('/')
        && valid_repository_component(organization)
        && valid_repository_component(name)
}

/// Resolve the recipe for the registered Vapor Client source containing the
/// current registered source context. Generic Superworkspace discovery stays
/// a local-view API; snapshot membership comes from this versioned recipe and
/// its declared container submodules, not `.vaporignore` or directory scans.
pub fn resolve_registered_snapshot_capture_context(
    installation: &crate::VaporInstallation,
) -> Result<SnapshotCaptureContext, BuildSnapshotError> {
    let superworkspace_root = installation
        .superworkspace_root()
        .map_err(|error| BuildSnapshotError::InvalidSnapshotIndex(error.to_string()))?;
    let source_context = crate::resolve_source_context(installation, None)
        .map_err(|error| BuildSnapshotError::InvalidSnapshotIndex(error.to_string()))?;
    resolve_snapshot_capture_context_from_roots(&superworkspace_root, &source_context.root)
}

/// Resolve the compatibility identity that a remote snapshot request must use
/// for one registered runtime target. Request callers use the returned lock
/// digests and target with the fixed Build Cache route; they must not rebuild
/// identity from Cargo files or caller-selected paths.
pub fn resolve_registered_snapshot_compatibility(
    installation: &crate::VaporInstallation,
    target_triple: &str,
) -> Result<SnapshotCompatibility, BuildSnapshotError> {
    registered_snapshot_restore_inputs(installation, target_triple)
        .map(|inputs| inputs.compatibility)
}

/// Core primitive to verify, stage, and activate a signed snapshot for the
/// registered Vapor Client recipe. Compatibility, archive roots, host identity,
/// User Data, and activation paths are derived from the active installation;
/// callers still own transport, pinned Build Cache trust configuration, and
/// measured resource ceilings. This is not yet the shared Developer/CI
/// restore-build workflow or a remote fetch API.
#[allow(clippy::too_many_arguments)]
pub fn restore_registered_snapshot_from_signed_archive<R: Read>(
    installation: &crate::VaporInstallation,
    target_triple: &str,
    manifest_bytes: &[u8],
    signature_hex: &str,
    trusted_keys: &[BuildCachePublicKey],
    archive_reader: R,
    index_limits: &SnapshotIndexLimits,
    archive_limits: SnapshotArchiveLimits,
) -> Result<BuildSnapshotManifest, BuildSnapshotError> {
    let initial_inputs = registered_snapshot_restore_inputs(installation, target_triple)?;

    let prepared = prepare_snapshot_from_signed_archive(
        &initial_inputs.user_data_root,
        manifest_bytes,
        signature_hex,
        trusted_keys,
        &initial_inputs.compatibility,
        archive_reader,
        &initial_inputs.roots,
        index_limits,
        archive_limits,
    )?;

    // Verification and extraction can process multi-gigabyte archives. Do not
    // hold Cargo's host lock while doing that work. Re-resolve all registered
    // inputs before activation so a concurrent toolchain/source/config change
    // cannot promote a candidate prepared for stale compatibility data.
    let manifest = prepared.manifest().clone();
    let host_lock = crate::cargo::lock_cargo_snapshot_host(
        &initial_inputs.user_data_root,
        &initial_inputs.compatibility.build_host_triple,
    )
    .map_err(BuildSnapshotError::Io)?;
    let current_inputs = registered_snapshot_restore_inputs(installation, target_triple)?;
    ensure_registered_snapshot_restore_inputs_unchanged(&initial_inputs, &current_inputs)?;

    activate_prepared_snapshot(
        &initial_inputs.user_data_root,
        &initial_inputs.compatibility.build_host_triple,
        target_triple,
        prepared,
        &host_lock,
    )?;
    Ok(manifest)
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct RegisteredSnapshotRestoreInputs {
    compatibility: SnapshotCompatibility,
    roots: Vec<String>,
    user_data_root: PathBuf,
}

fn registered_snapshot_restore_inputs(
    installation: &crate::VaporInstallation,
    target_triple: &str,
) -> Result<RegisteredSnapshotRestoreInputs, BuildSnapshotError> {
    let context = resolve_registered_snapshot_capture_context(installation)?;
    ensure_registered_snapshot_target(&context, target_triple)?;

    let toolchain = crate::ManagedToolchain::discover_for_installation(installation)
        .map_err(|error| BuildSnapshotError::ManagedBuild(error.to_string()))?;
    if !toolchain.is_installed() {
        return Err(BuildSnapshotError::ManagedBuild(
            "the Vapor-managed Rust toolchain is not installed for this Vapor home".to_owned(),
        ));
    }
    if !toolchain.target_is_installed(target_triple) {
        return Err(BuildSnapshotError::ManagedBuild(format!(
            "runtime target `{target_triple}` is not installed in Vapor's pinned toolchain"
        )));
    }
    let native_target = native_snapshot_target(&context.runtime_targets, toolchain.build_target)?;
    validate_snapshot_inventory_target(target_triple, native_target)?;

    let lock_documents = context.lock_documents(target_triple, &toolchain)?;
    let expected = snapshot_compatibility_from_registered_inputs(
        lock_documents,
        toolchain.host_triple,
        target_triple,
        context.recipe_sha256.clone(),
        context.builder_environment_digest(installation, target_triple)?,
    );
    Ok(RegisteredSnapshotRestoreInputs {
        compatibility: expected,
        roots: registered_snapshot_roots(&context)?,
        user_data_root: installation.user_data_root(),
    })
}

fn ensure_registered_snapshot_target(
    context: &SnapshotCaptureContext,
    target_triple: &str,
) -> Result<(), BuildSnapshotError> {
    if context
        .runtime_targets
        .iter()
        .any(|target| target == target_triple)
    {
        return Ok(());
    }
    Err(BuildSnapshotError::InvalidSnapshotIndex(format!(
        "runtime target `{target_triple}` is not declared by the checked-in snapshot recipe"
    )))
}

fn snapshot_compatibility_from_registered_inputs(
    lock_documents: SnapshotLockDocuments,
    build_host_triple: &str,
    target_triple: &str,
    build_recipe_sha256: String,
    builder_environment_digest: String,
) -> SnapshotCompatibility {
    SnapshotCompatibility {
        vapor_lock_sha256: lock_documents.vapor_lock_sha256,
        toolchain_lock_sha256: lock_documents.toolchain_lock_sha256,
        build_host_triple: build_host_triple.to_owned(),
        target_triple: target_triple.to_owned(),
        build_recipe_sha256,
        builder_environment_digest,
    }
}

fn ensure_registered_snapshot_restore_inputs_unchanged(
    initial: &RegisteredSnapshotRestoreInputs,
    current: &RegisteredSnapshotRestoreInputs,
) -> Result<(), BuildSnapshotError> {
    if initial != current {
        return Err(BuildSnapshotError::Activation(
            "registered snapshot inputs changed during archive preparation; candidate was discarded"
                .to_owned(),
        ));
    }
    Ok(())
}

fn registered_snapshot_roots(
    context: &SnapshotCaptureContext,
) -> Result<Vec<String>, BuildSnapshotError> {
    let mut roots = context
        .workspaces
        .iter()
        .flat_map(|workspace| workspace.projects.iter())
        .map(|project| project.cargo_target_id.clone())
        .collect::<Vec<_>>();
    roots.sort();
    validate_snapshot_roots(&roots)?;
    Ok(roots)
}

/// Build every recipe-declared workspace and Cargo profile for the runtime
/// target matching this installation's native target, using Vapor's pinned
/// toolchain, stable per-project target roots, and managed linker providers.
/// Run the operation on each supported host to prepare its target-native
/// snapshot. The registered source is read only; no active-source selection or
/// checkout state is changed.
///
/// This populates the complete declared matrix for a target-native candidate
/// builder. It is not the consumer bootstrap operation for Developer setup or
/// ordinary ephemeral CI builds, and it does not capture, sign, publish, or
/// restore an archive. Those consumers need a shared restore/build entrypoint
/// that attempts an optional snapshot restore, then runs the requested managed
/// build with a cold-build fallback.
pub fn build_registered_snapshot_workspaces(
    installation: &crate::VaporInstallation,
) -> Result<SnapshotBuildReport, BuildSnapshotError> {
    let context = resolve_registered_snapshot_capture_context(installation)?;
    let first = context.workspaces.first().ok_or_else(|| {
        BuildSnapshotError::InvalidSnapshotIndex("snapshot recipe has no workspaces".to_owned())
    })?;
    let pin = &first.manifest.toolchain;
    if context
        .workspaces
        .iter()
        .any(|workspace| workspace.manifest.toolchain != *pin)
    {
        return Err(BuildSnapshotError::InvalidSnapshotIndex(
            "all snapshot workspaces must use the same Vapor-managed toolchain pin".to_owned(),
        ));
    }

    let toolchain =
        crate::ManagedToolchain::for_installation(installation, first.root.clone(), pin.clone())
            .map_err(|error| BuildSnapshotError::ManagedBuild(error.to_string()))?;
    if !toolchain.is_installed() {
        return Err(BuildSnapshotError::ManagedBuild(
            "the Vapor-managed Rust toolchain is not installed".to_owned(),
        ));
    }
    let target = native_snapshot_target(&context.runtime_targets, toolchain.build_target)?;
    // This operation prepares snapshot-eligible Cargo outputs. Ordinary
    // Vapor-managed builds remain available on unsupported hosts; they must
    // not produce candidate outputs under a borrowed baseline identity.
    let builder_environment_digest = context.builder_environment_digest(installation, target)?;
    let lock_documents = context.lock_documents(target, &toolchain)?;
    let source_manifest = context.source_manifest(installation)?;
    if !toolchain.target_is_installed(target) {
        return Err(BuildSnapshotError::ManagedBuild(format!(
            "runtime target `{target}` is not installed in Vapor's pinned toolchain"
        )));
    }

    let mut completed_workspace_builds = 0;
    for profile in &context.profiles {
        let profile = match profile {
            SnapshotBuildProfile::Debug => crate::DevelopmentBuildProfile::Debug,
            SnapshotBuildProfile::Release => crate::DevelopmentBuildProfile::Release,
        };
        for workspace in &context.workspaces {
            let workspace_toolchain = crate::ManagedToolchain::for_installation(
                installation,
                workspace.root.clone(),
                workspace.manifest.toolchain.clone(),
            )
            .map_err(|error| BuildSnapshotError::ManagedBuild(error.to_string()))?;
            crate::development::run_workspace_snapshot_build(
                workspace,
                &workspace_toolchain,
                target,
                profile,
            )
            .map_err(|error| BuildSnapshotError::ManagedBuild(error.to_string()))?;
            completed_workspace_builds += 1;
        }
    }

    let source_manifest_after = context.source_manifest(installation)?;
    ensure_snapshot_source_manifest_stable(&source_manifest, &source_manifest_after)?;

    Ok(SnapshotBuildReport {
        workspace_count: context.workspaces.len(),
        runtime_target_count: 1,
        profile_count: context.profiles.len(),
        completed_workspace_builds,
        build_host_triple: toolchain.host_triple.to_owned(),
        runtime_target_triple: target.to_owned(),
        build_recipe_sha256: context.recipe_sha256.clone(),
        builder_environment_digest,
        vapor_lock_sha256: lock_documents.vapor_lock_sha256,
        toolchain_lock_sha256: lock_documents.toolchain_lock_sha256,
        source_manifest_sha256: source_manifest.sha256,
        source_clean: source_manifest.source_clean,
        source_manifest: source_manifest.manifest,
    })
}

fn snapshot_workspace_lock_entries(
    workspaces: &[crate::VaporWorkspace],
) -> Result<Vec<SnapshotWorkspaceLockEntry>, BuildSnapshotError> {
    let mut entries = Vec::with_capacity(workspaces.len());
    for workspace in workspaces {
        let lock_path = workspace.root.join("Cargo.lock");
        let metadata = fs::symlink_metadata(&lock_path).map_err(BuildSnapshotError::Io)?;
        if !metadata.is_file() || metadata.file_type().is_symlink() {
            return Err(BuildSnapshotError::InvalidSnapshotIndex(format!(
                "registered workspace `{}` has no regular Cargo.lock",
                workspace.manifest.workspace.name
            )));
        }
        let lock_bytes = fs::read(&lock_path).map_err(BuildSnapshotError::Io)?;
        if lock_bytes.is_empty() {
            return Err(BuildSnapshotError::InvalidSnapshotIndex(format!(
                "registered workspace `{}` has an empty Cargo.lock",
                workspace.manifest.workspace.name
            )));
        }
        entries.push(SnapshotWorkspaceLockEntry {
            organization: workspace.manifest.workspace.organization.clone(),
            name: workspace.manifest.workspace.name.clone(),
            cargo_lock_sha256: hex_digest(&lock_bytes),
        });
    }
    Ok(entries)
}

fn canonical_snapshot_lock_documents(
    mut workspaces: Vec<SnapshotWorkspaceLockEntry>,
    rust: &crate::ToolchainPin,
    cargo_identity: &str,
    target_triple: &str,
    native_provider_identity: &str,
) -> Result<SnapshotLockDocuments, BuildSnapshotError> {
    if workspaces.is_empty() {
        return Err(BuildSnapshotError::InvalidSnapshotIndex(
            "Vapor.lock must contain at least one registered workspace".to_owned(),
        ));
    }
    if workspaces.iter().any(|workspace| {
        workspace.organization.trim().is_empty()
            || workspace.name.trim().is_empty()
            || !is_sha256_hex(&workspace.cargo_lock_sha256)
    }) {
        return Err(BuildSnapshotError::InvalidSnapshotIndex(
            "Vapor.lock workspace identity or Cargo.lock digest is invalid".to_owned(),
        ));
    }
    workspaces.sort_by(|left, right| {
        (&left.organization, &left.name).cmp(&(&right.organization, &right.name))
    });
    if workspaces
        .windows(2)
        .any(|pair| pair[0].organization == pair[1].organization && pair[0].name == pair[1].name)
    {
        return Err(BuildSnapshotError::InvalidSnapshotIndex(
            "Vapor.lock contains duplicate registered workspace identities".to_owned(),
        ));
    }
    if rust.channel.trim().is_empty()
        || rust.version.trim().is_empty()
        || rust.date.trim().is_empty()
        || cargo_identity.trim().is_empty()
        || native_provider_identity.trim().is_empty()
    {
        return Err(BuildSnapshotError::InvalidSnapshotIndex(
            "toolchain lock is missing a pinned Rust or native-provider identity".to_owned(),
        ));
    }
    crate::target::validate_runtime_target(target_triple)
        .map_err(BuildSnapshotError::InvalidSnapshotIndex)?;

    let vapor_lock = serde_json::to_vec(&SnapshotVaporLockDocument {
        schema: 1,
        workspaces,
    })
    .map_err(|error| BuildSnapshotError::InvalidSnapshotIndex(error.to_string()))?;
    let toolchain_lock = serde_json::to_vec(&SnapshotToolchainLockDocument {
        schema: 1,
        rust: SnapshotRustToolchainPin {
            channel: rust.channel.clone(),
            version: rust.version.clone(),
            date: rust.date.clone(),
        },
        cargo: cargo_identity.trim().to_owned(),
        native_providers: vec![SnapshotNativeProviderPin {
            target_triple: target_triple.to_owned(),
            identity: native_provider_identity.to_owned(),
        }],
    })
    .map_err(|error| BuildSnapshotError::InvalidSnapshotIndex(error.to_string()))?;
    Ok(SnapshotLockDocuments {
        vapor_lock_sha256: hex_digest(&vapor_lock),
        toolchain_lock_sha256: hex_digest(&toolchain_lock),
        vapor_lock,
        toolchain_lock,
    })
}

fn managed_cargo_identity(
    toolchain: &crate::ManagedToolchain,
) -> Result<String, BuildSnapshotError> {
    let output = toolchain
        .cargo_command()
        .map_err(|error| BuildSnapshotError::ManagedBuild(error.to_string()))?
        .arg("--version")
        .arg("--verbose")
        .output()
        .map_err(BuildSnapshotError::Io)?;
    if !output.status.success() {
        return Err(BuildSnapshotError::ManagedBuild(format!(
            "Vapor-managed Cargo identity probe failed with {}",
            output.status
        )));
    }
    let version = String::from_utf8(output.stdout)
        .map_err(|error| BuildSnapshotError::ManagedBuild(error.to_string()))?;
    let version = version.trim();
    if version.is_empty() {
        return Err(BuildSnapshotError::ManagedBuild(
            "Vapor-managed Cargo returned an empty version identity".to_owned(),
        ));
    }
    Ok(version.to_owned())
}

fn is_sha256_hex(value: &str) -> bool {
    value.len() == SHA256_HEX_LENGTH
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn native_snapshot_target<'a>(
    recipe_targets: &'a [String],
    native_target: &str,
) -> Result<&'a str, BuildSnapshotError> {
    recipe_targets
        .iter()
        .find(|target| target.as_str() == native_target)
        .map(String::as_str)
        .ok_or_else(|| {
            BuildSnapshotError::ManagedBuild(format!(
                "snapshot recipe has no target-native baseline for `{native_target}`"
            ))
        })
}

fn validate_snapshot_inventory_target(
    requested_target: &str,
    native_target: &str,
) -> Result<(), BuildSnapshotError> {
    if requested_target != native_target {
        return Err(BuildSnapshotError::InvalidSnapshotIndex(format!(
            "snapshot inventory target `{requested_target}` differs from this host's native runtime target `{native_target}`"
        )));
    }
    Ok(())
}

fn resolve_snapshot_capture_context_from_roots(
    superworkspace_root: &Path,
    source_context_root: &Path,
) -> Result<SnapshotCaptureContext, BuildSnapshotError> {
    let source_root = fs::canonicalize(source_context_root).map_err(BuildSnapshotError::Io)?;
    let sources_root =
        fs::canonicalize(superworkspace_root.join("sources")).map_err(BuildSnapshotError::Io)?;
    if !source_root.starts_with(&sources_root) {
        return Err(BuildSnapshotError::InvalidSnapshotIndex(
            "registered source context is outside the canonical Superworkspace sources root"
                .to_owned(),
        ));
    }

    let container_root = source_root
        .ancestors()
        .find(|ancestor| ancestor.join(SNAPSHOT_RECIPE_FILE).is_file())
        .ok_or_else(|| {
            BuildSnapshotError::InvalidSnapshotIndex(format!(
                "registered source has no {SNAPSHOT_RECIPE_FILE} in its owning container"
            ))
        })?;
    let canonical_container = fs::canonicalize(container_root).map_err(BuildSnapshotError::Io)?;
    if canonical_container.parent() != Some(sources_root.as_path())
        || canonical_container
            .file_name()
            .is_none_or(|name| name != "Vapor-Client")
    {
        return Err(BuildSnapshotError::InvalidSnapshotIndex(
            "snapshot recipe must belong to the direct registered Vapor-Client source".to_owned(),
        ));
    }

    let recipe_path = canonical_container.join(SNAPSHOT_RECIPE_FILE);
    let source = fs::read_to_string(&recipe_path).map_err(BuildSnapshotError::Io)?;
    let mut recipe: SnapshotCaptureRecipeDocument = toml::from_str(&source)
        .map_err(|error| BuildSnapshotError::InvalidSnapshotIndex(error.to_string()))?;
    validate_snapshot_recipe(&mut recipe)?;

    let declared_submodules =
        crate::superworkspace::container_submodule_paths(&canonical_container)
            .map_err(|error| BuildSnapshotError::InvalidSnapshotIndex(error.to_string()))?
            .into_iter()
            .map(|path| normalized_recipe_workspace_path(&path))
            .collect::<Result<BTreeSet<_>, _>>()
            .map_err(BuildSnapshotError::InvalidSnapshotIndex)?;
    let recipe_workspaces = recipe
        .workspace_paths
        .iter()
        .cloned()
        .collect::<BTreeSet<_>>();
    if declared_submodules != recipe_workspaces {
        return Err(BuildSnapshotError::InvalidSnapshotIndex(
            "snapshot recipe must account for every declared Vapor-Client submodule exactly once"
                .to_owned(),
        ));
    }
    let mut workspaces = Vec::with_capacity(recipe.workspace_paths.len());
    for relative in &recipe.workspace_paths {
        if !declared_submodules.contains(relative) {
            return Err(BuildSnapshotError::InvalidSnapshotIndex(format!(
                "snapshot workspace `{relative}` is not a declared Vapor-Client submodule"
            )));
        }
        let workspace_root = canonical_container.join(relative);
        let metadata = fs::symlink_metadata(&workspace_root).map_err(BuildSnapshotError::Io)?;
        if !metadata.is_dir() || metadata.file_type().is_symlink() {
            return Err(BuildSnapshotError::InvalidSnapshotIndex(format!(
                "declared snapshot workspace is missing or not a real directory: {relative}"
            )));
        }
        let canonical_workspace =
            fs::canonicalize(&workspace_root).map_err(BuildSnapshotError::Io)?;
        if !canonical_workspace.starts_with(&canonical_container) {
            return Err(BuildSnapshotError::InvalidSnapshotIndex(format!(
                "snapshot workspace escapes its Vapor-Client container: {relative}"
            )));
        }
        workspaces.push(
            crate::VaporWorkspace::load(&canonical_workspace).map_err(|error| {
                BuildSnapshotError::InvalidSnapshotIndex(format!(
                    "failed to load declared Vapor workspace `{relative}`: {error}"
                ))
            })?,
        );
    }

    let recipe_sha256 = snapshot_recipe_digest(&recipe)?;

    Ok(SnapshotCaptureContext {
        source_container_root: canonical_container,
        source_container_repository_id: recipe.source_container_repository_id,
        workspaces,
        profiles: recipe.profiles,
        runtime_targets: recipe.runtime_targets,
        snapshot_baselines: recipe.snapshot_baselines,
        recipe_sha256,
    })
}

fn validate_snapshot_recipe(
    recipe: &mut SnapshotCaptureRecipeDocument,
) -> Result<(), BuildSnapshotError> {
    if recipe.schema != SNAPSHOT_RECIPE_SCHEMA {
        return Err(BuildSnapshotError::InvalidSnapshotIndex(format!(
            "unsupported snapshot recipe schema {}; expected {SNAPSHOT_RECIPE_SCHEMA}",
            recipe.schema
        )));
    }
    if recipe.workspace_paths.is_empty() || recipe.profiles.is_empty() {
        return Err(BuildSnapshotError::InvalidSnapshotIndex(
            "snapshot recipe must declare workspaces and build profiles".to_owned(),
        ));
    }
    let container_repository_id = recipe.source_container_repository_id.trim();
    if container_repository_id != "GHF-Studios/Vapor-Client" {
        return Err(BuildSnapshotError::InvalidSnapshotIndex(
            "snapshot source container must identify the canonical GHF-Studios/Vapor-Client repository"
                .to_owned(),
        ));
    }
    for path in &recipe.workspace_paths {
        if !matches!(normalized_recipe_workspace_path(Path::new(path)), Ok(normalized) if normalized == *path)
        {
            return Err(BuildSnapshotError::InvalidSnapshotIndex(format!(
                "snapshot workspace path is not canonical and relative: {path}"
            )));
        }
    }
    recipe.workspace_paths.sort();
    if recipe
        .workspace_paths
        .windows(2)
        .any(|pair| pair[0] == pair[1])
    {
        return Err(BuildSnapshotError::InvalidSnapshotIndex(
            "snapshot recipe repeats a workspace path".to_owned(),
        ));
    }
    recipe.profiles.sort();
    if recipe.profiles.windows(2).any(|pair| pair[0] == pair[1]) {
        return Err(BuildSnapshotError::InvalidSnapshotIndex(
            "snapshot recipe repeats a profile".to_owned(),
        ));
    }
    if recipe.profiles != [SnapshotBuildProfile::Debug, SnapshotBuildProfile::Release] {
        return Err(BuildSnapshotError::InvalidSnapshotIndex(
            "the shared bootstrap recipe must explicitly cover debug and release profiles"
                .to_owned(),
        ));
    }
    if recipe.runtime_targets.is_empty() {
        return Err(BuildSnapshotError::InvalidSnapshotIndex(
            "snapshot recipe must declare supported runtime targets".to_owned(),
        ));
    }
    recipe.runtime_targets.sort();
    if recipe
        .runtime_targets
        .windows(2)
        .any(|pair| pair[0] == pair[1])
    {
        return Err(BuildSnapshotError::InvalidSnapshotIndex(
            "snapshot recipe repeats a runtime target".to_owned(),
        ));
    }
    for target in &recipe.runtime_targets {
        crate::target::validate_runtime_target(target)
            .map_err(BuildSnapshotError::InvalidSnapshotIndex)?;
    }
    recipe
        .snapshot_baselines
        .sort_by(|left, right| left.target_triple.cmp(&right.target_triple));
    for baseline in &recipe.snapshot_baselines {
        crate::target::validate_runtime_target(&baseline.target_triple)
            .map_err(BuildSnapshotError::InvalidSnapshotIndex)?;
        if !recipe
            .runtime_targets
            .iter()
            .any(|target| target == &baseline.target_triple)
            || baseline.builder_os.is_empty()
            || baseline.builder_os_version.is_empty()
            || baseline.abi.is_empty()
            || baseline.abi_version.is_empty()
            || baseline.native_provider_identity.is_empty()
        {
            return Err(BuildSnapshotError::InvalidSnapshotIndex(
                "snapshot host baselines must identify a declared runtime target and complete OS/ABI versions"
                    .to_owned(),
            ));
        }
        let expected_provider = snapshot_native_provider_identity(&baseline.target_triple)
            .ok_or_else(|| {
                BuildSnapshotError::InvalidSnapshotIndex(format!(
                    "snapshot target `{}` has no supported Vapor-managed native compiler/linker provider",
                    baseline.target_triple
                ))
            })?;
        if baseline.native_provider_identity != expected_provider {
            return Err(BuildSnapshotError::InvalidSnapshotIndex(format!(
                "snapshot target `{}` declares native provider `{}`, but Vapor pins `{expected_provider}`",
                baseline.target_triple, baseline.native_provider_identity
            )));
        }
    }
    if recipe
        .snapshot_baselines
        .windows(2)
        .any(|pair| pair[0].target_triple == pair[1].target_triple)
    {
        return Err(BuildSnapshotError::InvalidSnapshotIndex(
            "snapshot recipe repeats a host baseline target".to_owned(),
        ));
    }
    if recipe.build_operation != "vapor-managed-registered-workspace-build"
        || recipe.target_policy != "recipe-declared-native-target-per-host"
        || recipe.root_policy != "registered-workspace-projects-only"
        || recipe.environment_policy != "vapor-managed-rust-and-native-provider-v1"
        || recipe.output_layout != "cargo-target-roots-v1"
    {
        return Err(BuildSnapshotError::InvalidSnapshotIndex(
            "snapshot recipe commands or build policies differ from the supported managed contract"
                .to_owned(),
        ));
    }
    Ok(())
}

fn snapshot_baseline_for_target<'a>(
    baselines: &'a [SnapshotHostBaseline],
    target_triple: &str,
) -> Result<&'a SnapshotHostBaseline, BuildSnapshotError> {
    baselines
        .iter()
        .find(|baseline| baseline.target_triple == target_triple)
        .ok_or_else(|| {
            BuildSnapshotError::InvalidSnapshotIndex(format!(
                "no verified snapshot host baseline is declared for `{target_triple}`"
            ))
        })
}

fn snapshot_baseline_digest(baseline: &SnapshotHostBaseline) -> Result<String, BuildSnapshotError> {
    let mut identity = b"vapor-cargo-snapshot-environment-v2\0".to_vec();
    identity.extend_from_slice(
        &serde_json::to_vec(&SnapshotEnvironmentIdentityDocument {
            builder_os: &baseline.builder_os,
            builder_os_version: &baseline.builder_os_version,
            abi: &baseline.abi,
            abi_version: &baseline.abi_version,
        })
        .map_err(|error| BuildSnapshotError::InvalidSnapshotIndex(error.to_string()))?,
    );
    Ok(hex_digest(&identity))
}

fn snapshot_recipe_digest(
    recipe: &SnapshotCaptureRecipeDocument,
) -> Result<String, BuildSnapshotError> {
    let descriptor = SnapshotBuildRecipeIdentityDocument {
        schema: recipe.schema,
        workspace_paths: &recipe.workspace_paths,
        profiles: &recipe.profiles,
        runtime_targets: &recipe.runtime_targets,
        build_operation: &recipe.build_operation,
        target_policy: &recipe.target_policy,
        root_policy: &recipe.root_policy,
        environment_policy: &recipe.environment_policy,
        output_layout: &recipe.output_layout,
    };
    let mut identity = b"vapor-cargo-snapshot-recipe-v2\0".to_vec();
    identity.extend_from_slice(
        &serde_json::to_vec(&descriptor)
            .map_err(|error| BuildSnapshotError::InvalidSnapshotIndex(error.to_string()))?,
    );
    Ok(hex_digest(&identity))
}

fn resolve_snapshot_environment_digest(
    baselines: &[SnapshotHostBaseline],
    target_triple: &str,
    host: &SnapshotHostIdentity,
) -> Result<String, BuildSnapshotError> {
    let baseline = snapshot_baseline_for_target(baselines, target_triple)?;
    validate_snapshot_host_identity(baseline, host)?;
    let expected_provider = snapshot_native_provider_identity(target_triple).ok_or_else(|| {
        BuildSnapshotError::InvalidSnapshotIndex(format!(
            "snapshot target `{target_triple}` has no supported Vapor-managed native compiler/linker provider"
        ))
    })?;
    if baseline.native_provider_identity != expected_provider {
        return Err(BuildSnapshotError::InvalidSnapshotIndex(format!(
            "snapshot target `{target_triple}` declares native provider `{}`, but Vapor pins `{expected_provider}`",
            baseline.native_provider_identity
        )));
    }
    snapshot_baseline_digest(baseline)
}

fn snapshot_native_provider_identity(target_triple: &str) -> Option<&'static str> {
    match target_triple {
        "x86_64-unknown-linux-gnu" => {
            Some(crate::cross_target_toolchain::LINUX_SNAPSHOT_PROVIDER_IDENTITY)
        }
        _ => None,
    }
}

fn validate_snapshot_host_identity(
    baseline: &SnapshotHostBaseline,
    host: &SnapshotHostIdentity,
) -> Result<(), BuildSnapshotError> {
    if baseline.builder_os != host.os
        || baseline.builder_os_version != host.os_version
        || baseline.abi != host.abi
        || baseline.abi_version != host.abi_version
    {
        return Err(BuildSnapshotError::InvalidSnapshotIndex(format!(
            "snapshot target `{}` requires builder {} {} with {} {}; this host is {} {} with {} {}",
            baseline.target_triple,
            baseline.builder_os,
            baseline.builder_os_version,
            baseline.abi,
            baseline.abi_version,
            host.os,
            host.os_version,
            host.abi,
            host.abi_version
        )));
    }
    Ok(())
}

fn inspect_snapshot_host_identity() -> Result<SnapshotHostIdentity, BuildSnapshotError> {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    {
        let release = fs::read_to_string("/etc/os-release").map_err(BuildSnapshotError::Io)?;
        let mut os = None;
        let mut os_version = None;
        for line in release.lines() {
            if let Some(value) = line.strip_prefix("ID=") {
                os = Some(value.trim_matches('"').to_owned());
            } else if let Some(value) = line.strip_prefix("VERSION_ID=") {
                os_version = Some(value.trim_matches('"').to_owned());
            }
        }
        let Some(os) = os else {
            return Err(BuildSnapshotError::InvalidSnapshotIndex(
                "host /etc/os-release does not declare ID".to_owned(),
            ));
        };
        let os_version = os_version.unwrap_or_else(|| "unspecified".to_owned());
        let version = inspect_glibc_version()?;
        return Ok(SnapshotHostIdentity {
            os,
            os_version,
            abi: "glibc".to_owned(),
            abi_version: version,
        });
    }

    #[cfg(not(all(target_os = "linux", target_env = "gnu")))]
    {
        Err(BuildSnapshotError::InvalidSnapshotIndex(
            "this host has no verified snapshot baseline identity provider".to_owned(),
        ))
    }
}

#[cfg(all(target_os = "linux", target_env = "gnu"))]
fn inspect_glibc_version() -> Result<String, BuildSnapshotError> {
    let maps = fs::read_to_string("/proc/self/maps").map_err(BuildSnapshotError::Io)?;
    let libc_path = maps
        .lines()
        .map(|line| line.split_whitespace().skip(5))
        .map(|parts| parts.collect::<Vec<_>>().join(" "))
        .map(|path| path.trim_end_matches(" (deleted)").to_owned())
        .find(|path| path.ends_with("/libc.so.6"))
        .ok_or_else(|| {
            BuildSnapshotError::InvalidSnapshotIndex(
                "could not locate the GNU libc image mapped into this process".to_owned(),
            )
        })?;
    let bytes = fs::read(libc_path).map_err(BuildSnapshotError::Io)?;
    parse_glibc_release_version(&bytes).ok_or_else(|| {
        BuildSnapshotError::InvalidSnapshotIndex(
            "mapped GNU libc image does not declare a parseable release version".to_owned(),
        )
    })
}

fn parse_glibc_release_version(bytes: &[u8]) -> Option<String> {
    let marker = b"release version ";
    let offset = bytes
        .windows(marker.len())
        .position(|window| window == marker)?;
    let mut version = bytes[offset + marker.len()..]
        .iter()
        .take_while(|byte| byte.is_ascii_digit() || **byte == b'.')
        .copied()
        .collect::<Vec<_>>();
    while version.last() == Some(&b'.') {
        version.pop();
    }
    if version.iter().filter(|byte| **byte == b'.').count() == 0
        || version.first() == Some(&b'.')
        || version.windows(2).any(|pair| pair == b"..")
        || version
            .iter()
            .any(|byte| !byte.is_ascii_digit() && *byte != b'.')
    {
        return None;
    }
    String::from_utf8(version).ok()
}

fn hex_digest(bytes: &[u8]) -> String {
    digest::digest(&digest::SHA256, bytes)
        .as_ref()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn normalized_recipe_workspace_path(path: &Path) -> Result<String, String> {
    if path.as_os_str().is_empty()
        || path.is_absolute()
        || path
            .components()
            .any(|component| !matches!(component, Component::Normal(_)))
    {
        return Err("workspace path must contain only normal relative components".to_owned());
    }
    Ok(path.to_string_lossy().replace('\\', "/"))
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct SnapshotIndexDocument {
    schema_version: u32,
    build_host_triple: String,
    target_triple: String,
    roots: Vec<String>,
    entries: Vec<SnapshotIndexEntry>,
    total_file_bytes: u64,
    total_entry_count: u64,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct SnapshotIndexEntry {
    path: String,
    kind: SnapshotIndexEntryKind,
    size: u64,
    mode: u32,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
enum SnapshotIndexEntryKind {
    File,
    Directory,
}

/// An inventory whose schema, identity, ordering, roots, paths, and totals
/// passed validation against explicit limits. This does not validate archive
/// bytes or authorize extraction by itself.
#[derive(Clone, Debug)]
pub struct VerifiedSnapshotIndex {
    build_host_triple: String,
    target_triple: String,
    roots: Vec<String>,
    entries: Vec<SnapshotIndexEntry>,
    total_file_bytes: u64,
    total_entry_count: u64,
}

impl VerifiedSnapshotIndex {
    pub fn build_host_triple(&self) -> &str {
        &self.build_host_triple
    }

    pub fn target_triple(&self) -> &str {
        &self.target_triple
    }

    pub fn roots(&self) -> &[String] {
        &self.roots
    }

    pub fn entries(&self) -> impl ExactSizeIterator<Item = SnapshotIndexEntryView<'_>> {
        self.entries.iter().map(|entry| SnapshotIndexEntryView {
            path: &entry.path,
            kind: match entry.kind {
                SnapshotIndexEntryKind::File => SnapshotIndexEntryKindView::File,
                SnapshotIndexEntryKind::Directory => SnapshotIndexEntryKindView::Directory,
            },
            size: entry.size,
            mode: entry.mode,
        })
    }

    pub fn entry_count(&self) -> usize {
        self.entries.len()
    }

    pub fn total_file_bytes(&self) -> u64 {
        self.total_file_bytes
    }

    pub fn total_entry_count(&self) -> u64 {
        self.total_entry_count
    }
}

/// Public, read-only view of one validated inventory entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SnapshotIndexEntryView<'a> {
    pub path: &'a str,
    pub kind: SnapshotIndexEntryKindView,
    pub size: u64,
    pub mode: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SnapshotIndexEntryKindView {
    File,
    Directory,
}

/// Read-only inventory of registered workspace Cargo target roots for one
/// compiler-host/runtime-target identity. Source paths stay local and out of
/// the serialized index. The supplied exclusive host lock is validated and
/// retained so Cargo cannot mutate the inventoried files before capture ends.
#[derive(Debug)]
pub struct LocalSnapshotInventory {
    _host_lock: crate::cargo::CargoSnapshotHostLock,
    user_data_root: PathBuf,
    source_roots: Vec<(String, PathBuf)>,
    roots: Vec<String>,
    entries: Vec<SnapshotIndexEntry>,
    total_file_bytes: u64,
    index_bytes: Vec<u8>,
    builder_environment_digest: String,
}

/// Inventory the snapshot scope selected by registered Vapor state. This is
/// the production-facing local candidate entry point: it resolves the
/// registered source and Superworkspace, loads the checked-in snapshot recipe,
/// derives the installed managed compiler host and User Data itself, verifies
/// a recipe-declared runtime target and both project build profiles, and holds
/// the exclusive Cargo host lock until the returned inventory is dropped.
pub fn inspect_registered_snapshot_inventory(
    installation: &crate::VaporInstallation,
    target_triple: &str,
    limits: &SnapshotIndexLimits,
) -> Result<LocalSnapshotInventory, BuildSnapshotError> {
    let context = resolve_registered_snapshot_capture_context(installation)?;
    if !context
        .runtime_targets
        .iter()
        .any(|declared| declared == target_triple)
    {
        return Err(BuildSnapshotError::InvalidSnapshotIndex(format!(
            "runtime target `{target_triple}` is not declared by the checked-in snapshot recipe"
        )));
    }
    let builder_environment_digest =
        context.builder_environment_digest(installation, target_triple)?;
    let toolchain = crate::ManagedToolchain::discover_for_installation(installation)
        .map_err(|error| BuildSnapshotError::InvalidSnapshotIndex(error.to_string()))?;
    if !toolchain.is_installed() {
        return Err(BuildSnapshotError::InvalidSnapshotIndex(
            "the Vapor-managed Rust toolchain is not installed for this Vapor home".to_owned(),
        ));
    }
    let native_target = native_snapshot_target(&context.runtime_targets, toolchain.build_target)?;
    validate_snapshot_inventory_target(target_triple, native_target)?;
    if !toolchain.target_is_installed(target_triple) {
        return Err(BuildSnapshotError::InvalidSnapshotIndex(format!(
            "runtime target `{target_triple}` is not installed in Vapor's pinned toolchain"
        )));
    }
    let build_host_triple = toolchain.host_triple;
    let user_data_root = installation.user_data_root();
    let host_lock = crate::cargo::lock_cargo_snapshot_host(&user_data_root, build_host_triple)
        .map_err(BuildSnapshotError::Io)?;
    let mut workspaces = context.workspaces.iter();
    let first = workspaces.next().ok_or_else(|| {
        BuildSnapshotError::InvalidSnapshotIndex("snapshot recipe has no workspaces".to_owned())
    })?;
    let mut projects = first.projects.clone();
    for workspace in workspaces {
        projects.extend(workspace.projects.clone());
    }
    inspect_local_snapshot_inventory_for_projects(
        &projects,
        &context.profiles,
        false,
        &user_data_root,
        host_lock,
        build_host_triple,
        target_triple,
        builder_environment_digest,
        limits,
    )
}

impl LocalSnapshotInventory {
    pub fn roots(&self) -> &[String] {
        &self.roots
    }

    pub fn entry_count(&self) -> usize {
        self.entries.len()
    }

    pub fn total_file_bytes(&self) -> u64 {
        self.total_file_bytes
    }

    pub fn index_bytes(&self) -> &[u8] {
        &self.index_bytes
    }

    pub fn builder_environment_digest(&self) -> &str {
        &self.builder_environment_digest
    }

    /// Stream the complete indexed inventory into one deterministic tar.zst
    /// frame while retaining the exclusive Cargo host lock. The destination
    /// is caller-owned; callers must discard it on any error. `max_compressed_bytes`
    /// is an explicit measured policy ceiling, not inferred from the inventory.
    pub fn write_compressed_archive<W: Write>(
        &self,
        destination: &mut W,
        max_compressed_bytes: u64,
    ) -> Result<SnapshotArchiveReport, BuildSnapshotError> {
        validate_snapshot_compressed_limit(max_compressed_bytes)?;

        let (sender, receiver) = std::sync::mpsc::sync_channel(4);
        let mut compressed = BoundedDigestWriter::new(destination, max_compressed_bytes);
        let compressed_result = std::thread::scope(|scope| {
            let producer = scope.spawn(move || {
                let mut counted = CountingWriter {
                    inner: SnapshotChannelWriter { sender },
                    bytes_written: 0,
                };
                let result = write_snapshot_tar(self, &mut counted);
                (result, counted.bytes_written)
            });

            let compression =
                compress_snapshot_frame(SnapshotChannelReader::new(receiver), &mut compressed);
            let produced = producer.join().map_err(|_| {
                BuildSnapshotError::InvalidSnapshotIndex(
                    "snapshot archive writer thread panicked".to_owned(),
                )
            })?;

            if let Some(actual_at_least) = compressed.limit_exceeded_at_least {
                return Err(BuildSnapshotError::ArchiveTooLarge(actual_at_least));
            }
            produced.0?;
            compression?;
            Ok::<u64, BuildSnapshotError>(produced.1)
        })?;

        let (compressed_size, archive_sha256) = compressed.finish();
        Ok(SnapshotArchiveReport {
            expanded_tar_size: compressed_result,
            compressed_size,
            archive_sha256,
        })
    }
}

/// Factual output metadata for one compressed local capture. This is not a
/// signed Build Cache manifest or a publication result.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SnapshotArchiveReport {
    pub expanded_tar_size: u64,
    pub compressed_size: u64,
    pub archive_sha256: String,
}

/// Output of a Vapor-managed local candidate capture. The archive is unsigned
/// and remains in Vapor User Data; it is for measurement and local proof only.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LocalSnapshotCaptureReport {
    pub build: SnapshotBuildReport,
    pub archive_path: PathBuf,
    pub source_manifest_path: PathBuf,
    pub roots: Vec<String>,
    pub entry_count: usize,
    pub total_file_bytes: u64,
    pub index_bytes: usize,
    pub archive: SnapshotArchiveReport,
}

/// Build the complete recipe-declared snapshot and write a deterministic,
/// unsigned local archive beneath the installation's canonical Vapor User
/// Data. Callers must supply explicit measured inventory and compressed-size
/// ceilings; this operation never selects arbitrary roots or output paths.
/// Only the newest completed local archive is retained for each host/target;
/// replacement happens after the new archive has been fully written and synced.
pub fn capture_registered_snapshot_archive(
    installation: &crate::VaporInstallation,
    index_limits: &SnapshotIndexLimits,
    max_compressed_bytes: u64,
) -> Result<LocalSnapshotCaptureReport, BuildSnapshotError> {
    validate_snapshot_capture_limits(index_limits, max_compressed_bytes)?;
    let build = build_registered_snapshot_workspaces(installation)?;
    let inventory = inspect_registered_snapshot_inventory(
        installation,
        &build.runtime_target_triple,
        index_limits,
    )?;
    let user_data_root = installation.user_data_root();
    let output_directory = local_snapshot_candidate_directory(
        &user_data_root,
        &build.build_host_triple,
        &build.runtime_target_triple,
    )?;
    ensure_snapshot_directory(&user_data_root, &output_directory)?;

    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|error| BuildSnapshotError::InvalidSnapshotIndex(error.to_string()))?
        .as_nanos();
    let file_stem = format!("local-{timestamp}-{}", std::process::id());
    let temporary_path = output_directory.join(format!("{file_stem}.tar.zst.partial"));
    let archive_path = output_directory.join(format!("{file_stem}.tar.zst"));
    let temporary_source_manifest_path =
        output_directory.join(format!("{file_stem}.source-manifest.json.partial"));
    let source_manifest_path = output_directory.join(format!("{file_stem}.source-manifest.json"));

    let capture = (|| {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temporary_path)
            .map_err(BuildSnapshotError::Io)?;
        let archive = inventory.write_compressed_archive(&mut file, max_compressed_bytes)?;
        file.sync_all().map_err(BuildSnapshotError::Io)?;
        drop(file);
        let mut source_manifest = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temporary_source_manifest_path)
            .map_err(BuildSnapshotError::Io)?;
        source_manifest
            .write_all(&build.source_manifest)
            .map_err(BuildSnapshotError::Io)?;
        source_manifest.sync_all().map_err(BuildSnapshotError::Io)?;
        drop(source_manifest);
        fs::rename(&temporary_source_manifest_path, &source_manifest_path)
            .map_err(BuildSnapshotError::Io)?;
        fs::rename(&temporary_path, &archive_path).map_err(BuildSnapshotError::Io)?;
        sync_directory(&output_directory)?;
        Ok::<_, BuildSnapshotError>(archive)
    })();

    let archive = match capture {
        Ok(archive) => archive,
        Err(error) => {
            let _ = fs::remove_file(&temporary_path);
            let _ = fs::remove_file(&archive_path);
            let _ = fs::remove_file(&temporary_source_manifest_path);
            let _ = fs::remove_file(&source_manifest_path);
            return Err(error);
        }
    };

    retain_only_local_snapshot_candidate(&output_directory, &archive_path, &source_manifest_path)?;

    Ok(LocalSnapshotCaptureReport {
        build,
        archive_path,
        source_manifest_path,
        roots: inventory.roots().to_vec(),
        entry_count: inventory.entry_count(),
        total_file_bytes: inventory.total_file_bytes(),
        index_bytes: inventory.index_bytes().len(),
        archive,
    })
}

/// Retire prior completed captures and crash-left partials after a replacement
/// is durable. The caller holds the exclusive Cargo host lock, so another
/// capture for this host cannot still be writing into this directory.
fn retain_only_local_snapshot_candidate(
    directory: &Path,
    current_archive: &Path,
    current_source_manifest: &Path,
) -> Result<(), BuildSnapshotError> {
    for entry in fs::read_dir(directory).map_err(BuildSnapshotError::Io)? {
        let entry = entry.map_err(BuildSnapshotError::Io)?;
        let path = entry.path();
        if path == current_archive || path == current_source_manifest {
            continue;
        }
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        if !name.starts_with("local-")
            || !(name.ends_with(".tar.zst")
                || name.ends_with(".tar.zst.partial")
                || name.ends_with(".source-manifest.json")
                || name.ends_with(".source-manifest.json.partial"))
        {
            continue;
        }
        if entry.file_type().map_err(BuildSnapshotError::Io)?.is_file() {
            fs::remove_file(path).map_err(BuildSnapshotError::Io)?;
        }
    }
    sync_directory(directory)
}

fn local_snapshot_candidate_directory(
    user_data_root: &Path,
    build_host: &str,
    target: &str,
) -> Result<PathBuf, BuildSnapshotError> {
    for (label, value) in [("build host", build_host), ("runtime target", target)] {
        if value.is_empty()
            || value == "."
            || value == ".."
            || !value
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
        {
            return Err(BuildSnapshotError::InvalidSnapshotIndex(format!(
                "invalid {label} path component `{value}`"
            )));
        }
    }
    Ok(user_data_root
        .join("cache/build-snapshots/candidates/local")
        .join(build_host)
        .join(target))
}

struct SnapshotChannelWriter {
    sender: std::sync::mpsc::SyncSender<Vec<u8>>,
}

impl Write for SnapshotChannelWriter {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        for chunk in buffer.chunks(64 * 1024) {
            self.sender.send(chunk.to_vec()).map_err(|_| {
                io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    "snapshot compressor stopped reading",
                )
            })?;
        }
        Ok(buffer.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

struct SnapshotChannelReader {
    receiver: std::sync::mpsc::Receiver<Vec<u8>>,
    current: Vec<u8>,
    offset: usize,
    closed: bool,
}

impl SnapshotChannelReader {
    fn new(receiver: std::sync::mpsc::Receiver<Vec<u8>>) -> Self {
        Self {
            receiver,
            current: Vec::new(),
            offset: 0,
            closed: false,
        }
    }
}

impl Read for SnapshotChannelReader {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        if buffer.is_empty() || self.closed {
            return Ok(0);
        }
        if self.offset == self.current.len() {
            match self.receiver.recv() {
                Ok(chunk) => {
                    self.current = chunk;
                    self.offset = 0;
                }
                Err(_) => {
                    self.closed = true;
                    return Ok(0);
                }
            }
        }
        let count = buffer.len().min(self.current.len() - self.offset);
        buffer[..count].copy_from_slice(&self.current[self.offset..self.offset + count]);
        self.offset += count;
        Ok(count)
    }
}

struct CountingWriter<W> {
    inner: W,
    bytes_written: u64,
}

impl<W: Write> Write for CountingWriter<W> {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        let written = self.inner.write(buffer)?;
        self.bytes_written = self
            .bytes_written
            .checked_add(written as u64)
            .ok_or_else(|| io::Error::other("expanded snapshot size overflowed"))?;
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

struct BoundedDigestWriter<'a, W> {
    inner: &'a mut W,
    maximum: u64,
    bytes_written: u64,
    digest: digest::Context,
    limit_exceeded_at_least: Option<u64>,
}

impl<'a, W: Write> BoundedDigestWriter<'a, W> {
    fn new(inner: &'a mut W, maximum: u64) -> Self {
        Self {
            inner,
            maximum,
            bytes_written: 0,
            digest: digest::Context::new(&digest::SHA256),
            limit_exceeded_at_least: None,
        }
    }

    fn finish(self) -> (u64, String) {
        (
            self.bytes_written,
            encode_hex(self.digest.finish().as_ref()),
        )
    }
}

impl<W: Write> Write for BoundedDigestWriter<'_, W> {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        let requested_end = self.bytes_written.saturating_add(buffer.len() as u64);
        if requested_end > self.maximum {
            self.limit_exceeded_at_least = Some(requested_end);
            return Err(io::Error::other(
                "compressed snapshot exceeds its byte limit",
            ));
        }
        let written = self.inner.write(buffer)?;
        self.digest.update(&buffer[..written]);
        self.bytes_written += written as u64;
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

fn write_snapshot_tar<W: Write>(
    inventory: &LocalSnapshotInventory,
    output: &mut W,
) -> Result<(), BuildSnapshotError> {
    write_tar_member(
        output,
        "snapshot.json",
        TarMemberKind::File,
        0o644,
        inventory.index_bytes.len() as u64,
    )?;
    output
        .write_all(&inventory.index_bytes)
        .map_err(BuildSnapshotError::Io)?;
    write_tar_padding(output, inventory.index_bytes.len() as u64)?;

    for entry in &inventory.entries {
        let kind = match entry.kind {
            SnapshotIndexEntryKind::File => TarMemberKind::File,
            SnapshotIndexEntryKind::Directory => TarMemberKind::Directory,
        };
        let member_path = match kind {
            TarMemberKind::File => entry.path.clone(),
            TarMemberKind::Directory => format!("{}/", entry.path),
        };
        write_tar_member(output, &member_path, kind, entry.mode, entry.size)?;
        match kind {
            TarMemberKind::Directory => {
                let source = snapshot_source_path(inventory, &entry.path)?;
                validate_snapshot_source_directory(inventory, &source, entry)?;
            }
            TarMemberKind::File => {
                let source = snapshot_source_path(inventory, &entry.path)?;
                copy_snapshot_source_file(inventory, &source, entry, output)?;
                write_tar_padding(output, entry.size)?;
            }
        }
    }
    output
        .write_all(&[0; 1024])
        .map_err(BuildSnapshotError::Io)?;
    output.flush().map_err(BuildSnapshotError::Io)
}

fn validate_snapshot_source_directory(
    inventory: &LocalSnapshotInventory,
    source: &Path,
    entry: &SnapshotIndexEntry,
) -> Result<(), BuildSnapshotError> {
    let metadata = fs::symlink_metadata(source).map_err(BuildSnapshotError::Io)?;
    if !metadata.is_dir()
        || metadata.file_type().is_symlink()
        || local_snapshot_mode(&metadata, &entry.kind) != entry.mode
    {
        return Err(BuildSnapshotError::InvalidSnapshotIndex(format!(
            "Cargo target directory changed after inventory: {}",
            entry.path
        )));
    }
    let canonical = fs::canonicalize(source).map_err(BuildSnapshotError::Io)?;
    let canonical_user_data =
        fs::canonicalize(&inventory.user_data_root).map_err(BuildSnapshotError::Io)?;
    if !canonical.starts_with(&canonical_user_data) || canonical != source {
        return Err(BuildSnapshotError::InvalidSnapshotIndex(format!(
            "Cargo target directory resolved through a link or escaped User Data: {}",
            entry.path
        )));
    }
    Ok(())
}

fn snapshot_source_path(
    inventory: &LocalSnapshotInventory,
    logical_path: &str,
) -> Result<PathBuf, BuildSnapshotError> {
    let (logical_root, source_root) = inventory
        .source_roots
        .iter()
        .find(|(root, _)| logical_path == root || logical_path.starts_with(&format!("{root}/")))
        .ok_or_else(|| {
            BuildSnapshotError::InvalidSnapshotIndex(format!(
                "archive entry is outside captured roots: {logical_path}"
            ))
        })?;
    let relative = logical_path
        .strip_prefix(logical_root)
        .and_then(|suffix| suffix.strip_prefix('/'))
        .unwrap_or("");
    let source = if relative.is_empty() {
        source_root.clone()
    } else {
        source_root.join(relative)
    };
    if !source.starts_with(&inventory.user_data_root) {
        return Err(BuildSnapshotError::InvalidSnapshotIndex(
            "captured source path escaped Vapor User Data".to_owned(),
        ));
    }
    Ok(source)
}

fn copy_snapshot_source_file<W: Write>(
    inventory: &LocalSnapshotInventory,
    source: &Path,
    entry: &SnapshotIndexEntry,
    output: &mut W,
) -> Result<(), BuildSnapshotError> {
    let before = fs::symlink_metadata(source).map_err(BuildSnapshotError::Io)?;
    if !before.is_file()
        || before.file_type().is_symlink()
        || before.len() != entry.size
        || local_snapshot_mode(&before, &entry.kind) != entry.mode
    {
        return Err(BuildSnapshotError::InvalidSnapshotIndex(format!(
            "Cargo target file changed after inventory: {}",
            entry.path
        )));
    }
    let canonical = fs::canonicalize(source).map_err(BuildSnapshotError::Io)?;
    let canonical_user_data =
        fs::canonicalize(&inventory.user_data_root).map_err(BuildSnapshotError::Io)?;
    if !canonical.starts_with(&canonical_user_data) || canonical != source {
        return Err(BuildSnapshotError::InvalidSnapshotIndex(format!(
            "Cargo target file resolved through a link or escaped User Data: {}",
            entry.path
        )));
    }

    let mut file = fs::File::open(source).map_err(BuildSnapshotError::Io)?;
    let opened = file.metadata().map_err(BuildSnapshotError::Io)?;
    if !opened.is_file() || opened.len() != entry.size || !same_file_identity(&before, &opened) {
        return Err(BuildSnapshotError::InvalidSnapshotIndex(format!(
            "Cargo target file changed while opening archive entry: {}",
            entry.path
        )));
    }
    let mut remaining = entry.size;
    let mut buffer = [0_u8; 64 * 1024];
    while remaining > 0 {
        let wanted = remaining.min(buffer.len() as u64) as usize;
        let count = file
            .read(&mut buffer[..wanted])
            .map_err(BuildSnapshotError::Io)?;
        if count == 0 {
            return Err(BuildSnapshotError::InvalidSnapshotIndex(format!(
                "Cargo target file became shorter during archive capture: {}",
                entry.path
            )));
        }
        output
            .write_all(&buffer[..count])
            .map_err(BuildSnapshotError::Io)?;
        remaining -= count as u64;
    }
    let mut extra = [0_u8; 1];
    if file.read(&mut extra).map_err(BuildSnapshotError::Io)? != 0 {
        return Err(BuildSnapshotError::InvalidSnapshotIndex(format!(
            "Cargo target file became longer during archive capture: {}",
            entry.path
        )));
    }
    let after = file.metadata().map_err(BuildSnapshotError::Io)?;
    if after.len() != entry.size || !same_file_identity(&opened, &after) {
        return Err(BuildSnapshotError::InvalidSnapshotIndex(format!(
            "Cargo target file changed during archive capture: {}",
            entry.path
        )));
    }
    Ok(())
}

#[cfg(unix)]
fn same_file_identity(left: &fs::Metadata, right: &fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    left.dev() == right.dev() && left.ino() == right.ino()
}

#[cfg(not(unix))]
fn same_file_identity(left: &fs::Metadata, right: &fs::Metadata) -> bool {
    left.len() == right.len() && left.is_file() == right.is_file()
}

fn write_tar_member<W: Write>(
    output: &mut W,
    path: &str,
    kind: TarMemberKind,
    mode: u32,
    size: u64,
) -> Result<(), BuildSnapshotError> {
    let (ustar_path, pax_path) = match ustar_path(path) {
        Some(path) => (path, None),
        None => ("VaporPayload/0".to_owned(), Some(path.to_owned())),
    };
    if let Some(pax_path) = pax_path {
        let record = pax_path_record(&pax_path);
        let pax_header = build_ustar_header("VaporPax/0", 0, record.len() as u64, b'x')?;
        output
            .write_all(&pax_header)
            .map_err(BuildSnapshotError::Io)?;
        output.write_all(&record).map_err(BuildSnapshotError::Io)?;
        write_tar_padding(output, record.len() as u64)?;
    }
    let type_flag = match kind {
        TarMemberKind::File => b'0',
        TarMemberKind::Directory => b'5',
    };
    let header = build_ustar_header(&ustar_path, mode, size, type_flag)?;
    output.write_all(&header).map_err(BuildSnapshotError::Io)
}

fn ustar_path(path: &str) -> Option<String> {
    split_ustar_path(path).map(|_| path.to_owned())
}

fn pax_path_record(path: &str) -> Vec<u8> {
    let mut length = 0_usize;
    loop {
        let record = format!("{length} path={path}\n");
        if record.len() == length {
            return record.into_bytes();
        }
        length = record.len();
    }
}

fn build_ustar_header(
    path: &str,
    mode: u32,
    size: u64,
    type_flag: u8,
) -> Result<[u8; 512], BuildSnapshotError> {
    let mut header = [0_u8; 512];
    let (name, prefix) = split_ustar_path(path).ok_or_else(|| {
        BuildSnapshotError::InvalidSnapshotTar("path does not fit USTAR header fields".to_owned())
    })?;
    header[..name.len()].copy_from_slice(name.as_bytes());
    if let Some(prefix) = prefix {
        header[345..345 + prefix.len()].copy_from_slice(prefix.as_bytes());
    }
    write_tar_octal_field(&mut header[100..108], mode as u64)?;
    write_tar_octal_field(&mut header[108..116], 0)?;
    write_tar_octal_field(&mut header[116..124], 0)?;
    write_tar_octal_field(&mut header[124..136], size)?;
    write_tar_octal_field(&mut header[136..148], 0)?;
    header[156] = type_flag;
    header[257..263].copy_from_slice(b"ustar\0");
    header[263..265].copy_from_slice(b"00");
    header[148..156].fill(b' ');
    let checksum: u64 = header.iter().map(|byte| *byte as u64).sum();
    if checksum > 0o777777 {
        return Err(BuildSnapshotError::InvalidSnapshotTar(
            "USTAR checksum exceeds its canonical field".to_owned(),
        ));
    }
    let digits = format!("{checksum:06o}");
    header[148..154].copy_from_slice(digits.as_bytes());
    header[154] = 0;
    header[155] = b' ';
    Ok(header)
}

fn split_ustar_path(path: &str) -> Option<(&str, Option<&str>)> {
    if path.as_bytes().len() <= 100 {
        return Some((path, None));
    }
    path.match_indices('/').rev().find_map(|(separator, _)| {
        let prefix = &path[..separator];
        let name = &path[separator + 1..];
        (!name.is_empty() && prefix.as_bytes().len() <= 155 && name.as_bytes().len() <= 100)
            .then_some((name, Some(prefix)))
    })
}

fn write_tar_octal_field(field: &mut [u8], value: u64) -> Result<(), BuildSnapshotError> {
    let width = field.len().saturating_sub(1);
    let digits = format!("{value:o}");
    if digits.len() > width {
        return Err(BuildSnapshotError::InvalidSnapshotTar(
            "numeric field exceeds canonical USTAR capacity".to_owned(),
        ));
    }
    field.fill(b'0');
    let start = width - digits.len();
    field[start..width].copy_from_slice(digits.as_bytes());
    field[width] = 0;
    Ok(())
}

fn write_tar_padding<W: Write>(output: &mut W, size: u64) -> Result<(), BuildSnapshotError> {
    let padding = (512 - size % 512) % 512;
    if padding != 0 {
        let zeros = [0_u8; 512];
        output
            .write_all(&zeros[..padding as usize])
            .map_err(BuildSnapshotError::Io)?;
    }
    Ok(())
}

/// Inventory the complete current Vapor Core and registered-workspace target
/// roots. It infers every path from Vapor's workspace and User Data layout,
/// rejects links and special files, and performs no writes. The lock must cover
/// the same User Data root and compiler host as this inventory. Ownership of
/// the lock transfers to the returned inventory, keeping the target trees
/// stable while the caller reads and archives them.
#[cfg(test)]
fn inspect_local_snapshot_inventory(
    workspace: &crate::VaporWorkspace,
    user_data_root: &Path,
    host_lock: crate::cargo::CargoSnapshotHostLock,
    build_host_triple: &str,
    target_triple: &str,
    limits: &SnapshotIndexLimits,
) -> Result<LocalSnapshotInventory, BuildSnapshotError> {
    inspect_local_snapshot_inventory_for_projects(
        &workspace.projects,
        &[],
        true,
        user_data_root,
        host_lock,
        build_host_triple,
        target_triple,
        hex_digest(
            format!("test-snapshot-environment-v1:{build_host_triple}:{target_triple}").as_bytes(),
        ),
        limits,
    )
}

fn inspect_local_snapshot_inventory_for_projects(
    projects: &[crate::VaporProject],
    profiles: &[SnapshotBuildProfile],
    include_core: bool,
    user_data_root: &Path,
    host_lock: crate::cargo::CargoSnapshotHostLock,
    build_host_triple: &str,
    target_triple: &str,
    builder_environment_digest: String,
    limits: &SnapshotIndexLimits,
) -> Result<LocalSnapshotInventory, BuildSnapshotError> {
    if !host_lock.covers(user_data_root, build_host_triple) {
        return Err(BuildSnapshotError::InvalidSnapshotIndex(
            "exclusive Cargo host lock does not cover this User Data root and compiler host"
                .to_owned(),
        ));
    }
    validate_snapshot_index_limits(limits)?;

    let mut root_sources = Vec::new();
    if include_core {
        root_sources.push((
            "core".to_owned(),
            crate::cargo::core_cargo_target_dir(user_data_root, build_host_triple, target_triple)
                .map_err(|error| BuildSnapshotError::InvalidSnapshotIndex(error.to_string()))?,
        ));
    }
    for project in projects {
        let logical_root = project.cargo_target_id.clone();
        let source_root = crate::cargo::workspace_cargo_target_dir(
            user_data_root,
            build_host_triple,
            target_triple,
            &project.cargo_target_id,
        )
        .map_err(|error| BuildSnapshotError::InvalidSnapshotIndex(error.to_string()))?;
        root_sources.push((logical_root, source_root));
    }
    root_sources.sort_by(|left, right| left.0.cmp(&right.0));

    let roots: Vec<_> = root_sources
        .iter()
        .map(|(logical_root, _)| logical_root.clone())
        .collect();
    validate_snapshot_roots(&roots)?;

    if !profiles.is_empty() {
        for (logical_root, source_root) in &root_sources {
            for profile in profiles {
                let profile_root = source_root.join(match profile {
                    SnapshotBuildProfile::Debug => "debug",
                    SnapshotBuildProfile::Release => "release",
                });
                let metadata = fs::symlink_metadata(&profile_root).map_err(|error| {
                    if error.kind() == io::ErrorKind::NotFound {
                        BuildSnapshotError::InvalidSnapshotIndex(format!(
                            "declared {} profile output is missing for {logical_root}",
                            match profile {
                                SnapshotBuildProfile::Debug => "debug",
                                SnapshotBuildProfile::Release => "release",
                            }
                        ))
                    } else {
                        BuildSnapshotError::Io(error)
                    }
                })?;
                if !metadata.is_dir() || metadata.file_type().is_symlink() {
                    return Err(BuildSnapshotError::InvalidSnapshotIndex(format!(
                        "declared profile output is not a real directory for {logical_root}"
                    )));
                }
                if !snapshot_profile_has_regular_output(&profile_root)? {
                    return Err(BuildSnapshotError::InvalidSnapshotIndex(format!(
                        "declared profile output contains no regular Cargo artifacts for {logical_root}"
                    )));
                }
            }
        }
    }

    let mut entries = Vec::new();
    let mut total_file_bytes = 0_u64;
    let mut windows_paths = BTreeSet::new();
    for (logical_root, source_root) in &root_sources {
        if !snapshot_directory_chain_exists(user_data_root, source_root)? {
            return Err(BuildSnapshotError::InvalidSnapshotIndex(format!(
                "declared Cargo target root is missing: {logical_root}"
            )));
        }
        collect_local_snapshot_entries(
            source_root,
            logical_root,
            limits,
            &mut windows_paths,
            &mut entries,
            &mut total_file_bytes,
        )?;
    }
    entries.sort_by(|left, right| left.path.cmp(&right.path));

    let index_document = SnapshotIndexDocument {
        schema_version: 2,
        build_host_triple: build_host_triple.to_owned(),
        target_triple: target_triple.to_owned(),
        roots: roots.clone(),
        entries: entries.clone(),
        total_file_bytes,
        total_entry_count: entries.len() as u64,
    };
    let index_bytes = serde_json::to_vec(&index_document)
        .map_err(|error| BuildSnapshotError::InvalidSnapshotIndex(error.to_string()))?;
    if index_bytes.len() > limits.max_index_bytes {
        return Err(BuildSnapshotError::SnapshotIndexTooLarge {
            actual: index_bytes.len(),
            maximum: limits.max_index_bytes,
        });
    }

    Ok(LocalSnapshotInventory {
        _host_lock: host_lock,
        user_data_root: user_data_root.to_path_buf(),
        source_roots: root_sources,
        roots,
        entries,
        total_file_bytes,
        index_bytes,
        builder_environment_digest,
    })
}

fn snapshot_profile_has_regular_output(root: &Path) -> Result<bool, BuildSnapshotError> {
    let mut pending = vec![root.to_path_buf()];
    while let Some(directory) = pending.pop() {
        for entry in fs::read_dir(&directory).map_err(BuildSnapshotError::Io)? {
            let entry = entry.map_err(BuildSnapshotError::Io)?;
            let metadata = fs::symlink_metadata(entry.path()).map_err(BuildSnapshotError::Io)?;
            if metadata.file_type().is_symlink() {
                return Err(BuildSnapshotError::InvalidSnapshotIndex(format!(
                    "Cargo profile output contains a symlink: {}",
                    entry.path().display()
                )));
            }
            if metadata.is_file() {
                return Ok(true);
            }
            if metadata.is_dir() {
                pending.push(entry.path());
            } else {
                return Err(BuildSnapshotError::InvalidSnapshotIndex(format!(
                    "Cargo profile output contains a special file: {}",
                    entry.path().display()
                )));
            }
        }
    }
    Ok(false)
}

fn collect_local_snapshot_entries(
    source_root: &Path,
    logical_root: &str,
    limits: &SnapshotIndexLimits,
    windows_paths: &mut BTreeSet<String>,
    entries: &mut Vec<SnapshotIndexEntry>,
    total_file_bytes: &mut u64,
) -> Result<(), BuildSnapshotError> {
    let mut pending = vec![(source_root.to_path_buf(), logical_root.to_owned())];
    while let Some((source_path, logical_path)) = pending.pop() {
        if logical_path.as_bytes().len() > limits.max_path_bytes {
            return Err(BuildSnapshotError::InvalidSnapshotIndex(format!(
                "path exceeds the configured byte limit: {logical_path}"
            )));
        }
        let canonical_path = canonicalize_archive_path(&logical_path)?;
        if !windows_paths.insert(canonical_path.windows_collision_key().to_owned()) {
            return Err(BuildSnapshotError::InvalidSnapshotIndex(format!(
                "duplicate or Windows-colliding path: {logical_path}"
            )));
        }

        let metadata = fs::symlink_metadata(&source_path).map_err(BuildSnapshotError::Io)?;
        let file_type = metadata.file_type();
        let (kind, size) = if file_type.is_dir() {
            (SnapshotIndexEntryKind::Directory, 0)
        } else if file_type.is_file() {
            (SnapshotIndexEntryKind::File, metadata.len())
        } else {
            return Err(BuildSnapshotError::InvalidSnapshotIndex(format!(
                "Cargo target contains a symlink or special file: {logical_path}"
            )));
        };
        let mode = local_snapshot_mode(&metadata, &kind);
        let required_mode = match &kind {
            SnapshotIndexEntryKind::File => 0o600,
            SnapshotIndexEntryKind::Directory => 0o700,
        };
        if mode > 0o777 || mode & required_mode != required_mode {
            return Err(BuildSnapshotError::InvalidSnapshotIndex(format!(
                "Cargo target entry has non-portable or insufficient permissions: {logical_path}"
            )));
        }
        if kind == SnapshotIndexEntryKind::File {
            *total_file_bytes = total_file_bytes.checked_add(size).ok_or_else(|| {
                BuildSnapshotError::InvalidSnapshotIndex(
                    "regular-file byte total overflowed".to_owned(),
                )
            })?;
            if *total_file_bytes > limits.max_total_file_bytes {
                return Err(BuildSnapshotError::InvalidSnapshotIndex(
                    "Cargo target file bytes exceed the configured snapshot limit".to_owned(),
                ));
            }
        }
        entries.push(SnapshotIndexEntry {
            path: logical_path.clone(),
            kind: kind.clone(),
            size,
            mode,
        });
        if entries.len() as u64 > limits.max_entry_count {
            return Err(BuildSnapshotError::InvalidSnapshotIndex(
                "Cargo target entry count exceeds the configured snapshot limit".to_owned(),
            ));
        }

        if kind == SnapshotIndexEntryKind::Directory {
            let mut children = fs::read_dir(&source_path)
                .map_err(BuildSnapshotError::Io)?
                .map(|entry| entry.map_err(BuildSnapshotError::Io))
                .collect::<Result<Vec<_>, _>>()?;
            children.sort_by_key(|entry| entry.file_name());
            for child in children.into_iter().rev() {
                let name = child.file_name().into_string().map_err(|_| {
                    BuildSnapshotError::InvalidSnapshotIndex(format!(
                        "Cargo target path is not valid UTF-8 beneath {logical_path}"
                    ))
                })?;
                let child_logical_path = format!("{logical_path}/{name}");
                pending.push((child.path(), child_logical_path));
            }
        }
    }
    Ok(())
}

#[cfg(unix)]
fn local_snapshot_mode(metadata: &fs::Metadata, _kind: &SnapshotIndexEntryKind) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    metadata.permissions().mode() & 0o777
}

#[cfg(windows)]
fn local_snapshot_mode(_metadata: &fs::Metadata, kind: &SnapshotIndexEntryKind) -> u32 {
    match kind {
        SnapshotIndexEntryKind::File => 0o644,
        SnapshotIndexEntryKind::Directory => 0o755,
    }
}

#[cfg(not(any(unix, windows)))]
fn local_snapshot_mode(_metadata: &fs::Metadata, kind: &SnapshotIndexEntryKind) -> u32 {
    match kind {
        SnapshotIndexEntryKind::File => 0o644,
        SnapshotIndexEntryKind::Directory => 0o755,
    }
}

/// Parse and validate the schema-v2 inventory using explicit target policy.
/// The caller must still compare it with a verified signed manifest and must
/// validate the decompressed archive stream before extracting any member.
pub fn parse_snapshot_index(
    index_bytes: &[u8],
    verified_manifest: &VerifiedBuildSnapshotManifest,
    expected_roots: &[String],
    limits: &SnapshotIndexLimits,
) -> Result<VerifiedSnapshotIndex, BuildSnapshotError> {
    validate_snapshot_index_limits(limits)?;
    if index_bytes.len() > limits.max_index_bytes {
        return Err(BuildSnapshotError::SnapshotIndexTooLarge {
            actual: index_bytes.len(),
            maximum: limits.max_index_bytes,
        });
    }

    let document: SnapshotIndexDocument = serde_json::from_slice(index_bytes)
        .map_err(|error| BuildSnapshotError::InvalidSnapshotIndex(error.to_string()))?;
    if document.schema_version != 2 {
        return Err(BuildSnapshotError::InvalidSnapshotIndex(format!(
            "unsupported snapshot index schema {}",
            document.schema_version
        )));
    }
    let manifest = verified_manifest.manifest();
    if document.build_host_triple != manifest.build_host_triple
        || document.target_triple != manifest.target_triple
    {
        return Err(BuildSnapshotError::InvalidSnapshotIndex(
            "build host or target does not match the verified manifest".to_owned(),
        ));
    }
    validate_snapshot_roots(&document.roots)?;
    validate_snapshot_roots(expected_roots)?;
    if document.roots != expected_roots {
        return Err(BuildSnapshotError::InvalidSnapshotIndex(
            "declared roots do not match the canonical recipe inventory".to_owned(),
        ));
    }
    if document.entries.is_empty()
        || document.entries.len() as u64 > limits.max_entry_count
        || document.total_entry_count != document.entries.len() as u64
        || document.total_file_bytes > limits.max_total_file_bytes
    {
        return Err(BuildSnapshotError::InvalidSnapshotIndex(
            "entry count or declared resource totals exceed policy or disagree".to_owned(),
        ));
    }

    let mut observed_file_bytes = 0_u64;
    let mut previous_path: Option<&str> = None;
    let mut windows_paths = BTreeSet::new();
    let mut entry_kinds = BTreeMap::<String, SnapshotIndexEntryKind>::new();
    for entry in &document.entries {
        if previous_path.is_some_and(|previous| previous >= entry.path.as_str()) {
            return Err(BuildSnapshotError::InvalidSnapshotIndex(
                "entries must be strictly sorted by path".to_owned(),
            ));
        }
        previous_path = Some(&entry.path);

        let canonical_path = canonicalize_archive_path(&entry.path)?;
        if entry.path.as_bytes().len() > limits.max_path_bytes {
            return Err(BuildSnapshotError::InvalidSnapshotIndex(format!(
                "path exceeds the configured byte limit: {}",
                entry.path
            )));
        }
        if entry.path == "snapshot.json" {
            return Err(BuildSnapshotError::InvalidSnapshotIndex(
                "snapshot.json is reserved for the index member".to_owned(),
            ));
        }
        if !windows_paths.insert(canonical_path.windows_collision_key().to_owned()) {
            return Err(BuildSnapshotError::InvalidSnapshotIndex(format!(
                "duplicate or Windows-colliding path: {}",
                entry.path
            )));
        }
        if entry.mode > 0o777 {
            return Err(BuildSnapshotError::InvalidSnapshotIndex(format!(
                "path has non-portable permission bits: {}",
                entry.path
            )));
        }
        let required_owner_mode = match &entry.kind {
            SnapshotIndexEntryKind::File => 0o600,
            SnapshotIndexEntryKind::Directory => 0o700,
        };
        if entry.mode & required_owner_mode != required_owner_mode {
            return Err(BuildSnapshotError::InvalidSnapshotIndex(format!(
                "path lacks owner permissions required for a managed Cargo cache: {}",
                entry.path
            )));
        }
        match &entry.kind {
            SnapshotIndexEntryKind::File => {
                observed_file_bytes =
                    observed_file_bytes.checked_add(entry.size).ok_or_else(|| {
                        BuildSnapshotError::InvalidSnapshotIndex(
                            "regular-file byte total overflowed".to_owned(),
                        )
                    })?;
            }
            SnapshotIndexEntryKind::Directory if entry.size != 0 => {
                return Err(BuildSnapshotError::InvalidSnapshotIndex(format!(
                    "directory entry has nonzero size: {}",
                    entry.path
                )));
            }
            SnapshotIndexEntryKind::Directory => {}
        }

        let root = document
            .roots
            .iter()
            .find(|root| entry.path == root.as_str() || entry.path.starts_with(&format!("{root}/")))
            .ok_or_else(|| {
                BuildSnapshotError::InvalidSnapshotIndex(format!(
                    "entry lies outside the declared roots: {}",
                    entry.path
                ))
            })?;
        if entry.path == *root && entry.kind != SnapshotIndexEntryKind::Directory {
            return Err(BuildSnapshotError::InvalidSnapshotIndex(format!(
                "declared root is not a directory: {}",
                entry.path
            )));
        }

        if let Some((parent, _)) = entry.path.rsplit_once('/') {
            if parent == root || parent.starts_with(&format!("{root}/")) {
                if entry_kinds.get(parent) != Some(&SnapshotIndexEntryKind::Directory) {
                    return Err(BuildSnapshotError::InvalidSnapshotIndex(format!(
                        "parent directory is absent or appears after its child: {parent}"
                    )));
                }
            }
        }
        entry_kinds.insert(entry.path.clone(), entry.kind.clone());
    }

    if observed_file_bytes != document.total_file_bytes {
        return Err(BuildSnapshotError::InvalidSnapshotIndex(
            "declared regular-file byte total does not match the inventory".to_owned(),
        ));
    }
    for root in &document.roots {
        if entry_kinds.get(root) != Some(&SnapshotIndexEntryKind::Directory) {
            return Err(BuildSnapshotError::InvalidSnapshotIndex(format!(
                "declared root directory is absent: {root}"
            )));
        }
    }

    Ok(VerifiedSnapshotIndex {
        build_host_triple: document.build_host_triple,
        target_triple: document.target_triple,
        roots: document.roots,
        entries: document.entries,
        total_file_bytes: document.total_file_bytes,
        total_entry_count: document.total_entry_count,
    })
}

/// Validate the canonical tar stream against its embedded schema-v2 index.
/// The tar member order is `snapshot.json` first, followed by the index's
/// strictly sorted entries. Directories use one trailing slash in their tar
/// header path. Only USTAR regular files/directories and a single local PAX
/// header containing `path` and/or `size` overrides are accepted.
///
/// This pass validates every member and drains the stream without creating
/// filesystem entries.
pub fn validate_snapshot_tar<R: Read>(
    reader: VerifiedSnapshotFrame<R>,
    manifest: &VerifiedBuildSnapshotManifest,
    expected_roots: &[String],
    limits: &SnapshotIndexLimits,
) -> Result<VerifiedSnapshotIndex, BuildSnapshotError> {
    process_snapshot_tar(reader, manifest, expected_roots, limits, |entry, reader| {
        skip_tar_payload(reader, entry.size)
    })
}

/// Extract a verified snapshot into a new, inactive staging directory.
///
/// The destination must not exist and its parent must already exist. Archive
/// bytes are checked against the signed index while they are written, and any
/// error removes the staging tree. The caller owns the destination and must
/// select it beneath canonical Vapor User Data; this parser does not choose a
/// storage root. This function never activates the result.
pub fn extract_snapshot_tar<R: Read>(
    reader: VerifiedSnapshotFrame<R>,
    manifest: &VerifiedBuildSnapshotManifest,
    expected_roots: &[String],
    limits: &SnapshotIndexLimits,
    staging_root: &Path,
) -> Result<VerifiedSnapshotIndex, BuildSnapshotError> {
    ensure_snapshot_durability_support()?;
    fs::create_dir(staging_root).map_err(BuildSnapshotError::Io)?;
    let mut permissions = Vec::<(PathBuf, u32, SnapshotIndexEntryKind)>::new();
    let result = process_snapshot_tar(reader, manifest, expected_roots, limits, |entry, reader| {
        let destination = snapshot_destination(staging_root, &entry.path);
        match &entry.kind {
            SnapshotIndexEntryKind::Directory => {
                fs::create_dir(&destination).map_err(BuildSnapshotError::Io)?;
            }
            SnapshotIndexEntryKind::File => {
                let mut output = OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&destination)
                    .map_err(BuildSnapshotError::Io)?;
                copy_tar_payload(reader, &mut output, entry.size)?;
                output.flush().map_err(BuildSnapshotError::Io)?;
                // Keep the writable handle for the durability flush. On
                // Windows, FlushFileBuffers requires GENERIC_WRITE.
                output.sync_all().map_err(BuildSnapshotError::Io)?;
            }
        }
        permissions.push((destination, entry.mode, entry.kind.clone()));
        Ok(())
    });

    let index = match result {
        Ok(index) => index,
        Err(error) => {
            return Err(cleanup_failed_staging(staging_root, error));
        }
    };

    // Apply directory modes last, from leaves to roots, so restrictive modes
    // cannot prevent creation of later indexed descendants.
    for (path, mode, _kind) in permissions
        .iter()
        .filter(|(_, _, kind)| *kind == SnapshotIndexEntryKind::File)
    {
        if let Err(error) = set_snapshot_mode(path, *mode) {
            return Err(cleanup_failed_staging(
                staging_root,
                BuildSnapshotError::Io(error),
            ));
        }
    }
    for (path, mode, _kind) in permissions
        .iter()
        .rev()
        .filter(|(_, _, kind)| *kind == SnapshotIndexEntryKind::Directory)
    {
        if let Err(error) = set_snapshot_mode(path, *mode) {
            return Err(cleanup_failed_staging(
                staging_root,
                BuildSnapshotError::Io(error),
            ));
        }
    }

    // File contents are flushed through writable extraction handles. On Unix,
    // sync directory entries too; Windows currently fails closed because a
    // supported directory namespace flush strategy has not been established.
    for (path, _, _) in permissions
        .iter()
        .rev()
        .filter(|(_, _, kind)| *kind == SnapshotIndexEntryKind::Directory)
    {
        if let Err(error) = sync_directory(path) {
            return Err(cleanup_failed_staging(staging_root, error));
        }
    }
    if let Err(error) = sync_directory(staging_root) {
        return Err(cleanup_failed_staging(staging_root, error));
    }
    if let Some(parent) = staging_root.parent() {
        if let Err(error) = sync_directory(parent) {
            return Err(cleanup_failed_staging(staging_root, error));
        }
    }

    Ok(index)
}

/// Encode one snapshot archive as a streaming Zstandard frame.
///
/// `ruzstd`'s encoder currently unwraps read and write failures internally.
/// These adapters capture such failures and present EOF/consumption to the
/// encoder, then return the original error after it exits. If this returns an
/// error, the destination may contain a partial frame and must be discarded.
pub fn compress_snapshot_frame<R: Read, W: Write>(
    source: R,
    destination: W,
) -> Result<(), BuildSnapshotError> {
    let cancelled = Arc::new(AtomicBool::new(false));
    let mut compressor =
        ruzstd::encoding::FrameCompressor::new(ruzstd::encoding::CompressionLevel::Fastest);
    compressor.set_source(CapturedReadError {
        inner: source,
        error: None,
        cancelled: Arc::clone(&cancelled),
    });
    compressor.set_drain(CapturedWriteError {
        inner: destination,
        error: None,
        cancelled,
    });
    compressor.compress();

    if let Some(writer) = compressor.drain_mut() {
        let _ = writer.flush();
    }
    let source_error = compressor.take_source().and_then(|source| source.error);
    let destination_error = compressor
        .take_drain()
        .and_then(|destination| destination.error);

    if let Some(error) = source_error.or(destination_error) {
        return Err(BuildSnapshotError::Io(error));
    }
    Ok(())
}

struct CapturedReadError<R> {
    inner: R,
    error: Option<io::Error>,
    cancelled: Arc<AtomicBool>,
}

impl<R: Read> Read for CapturedReadError<R> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        if self.error.is_some() || self.cancelled.load(Ordering::Relaxed) {
            return Ok(0);
        }
        match self.inner.read(buffer) {
            Ok(read) => Ok(read),
            Err(error) => {
                self.cancelled.store(true, Ordering::Relaxed);
                self.error = Some(error);
                Ok(0)
            }
        }
    }
}

struct CapturedWriteError<W> {
    inner: W,
    error: Option<io::Error>,
    cancelled: Arc<AtomicBool>,
}

impl<W: Write> Write for CapturedWriteError<W> {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        if self.error.is_some() {
            return Ok(buffer.len());
        }
        match self.inner.write(buffer) {
            Ok(0) if !buffer.is_empty() => {
                self.cancelled.store(true, Ordering::Relaxed);
                self.error = Some(io::Error::new(
                    io::ErrorKind::WriteZero,
                    "snapshot frame destination accepted no bytes",
                ));
                Ok(buffer.len())
            }
            Ok(written) => Ok(written),
            Err(error) => {
                self.cancelled.store(true, Ordering::Relaxed);
                self.error = Some(error);
                Ok(buffer.len())
            }
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        if self.error.is_some() {
            return Ok(());
        }
        if let Err(error) = self.inner.flush() {
            self.cancelled.store(true, Ordering::Relaxed);
            self.error = Some(error);
        }
        Ok(())
    }
}

/// A fully verified and extracted snapshot that is still inactive.
///
/// Only [`prepare_snapshot_from_signed_archive`] constructs this value, so an
/// activation caller cannot accidentally promote a partially parsed archive.
pub struct PreparedBuildSnapshot {
    manifest: VerifiedBuildSnapshotManifest,
    index: VerifiedSnapshotIndex,
    staging_root: PathBuf,
    activation_journal_owns_staging: bool,
}

impl PreparedBuildSnapshot {
    pub fn manifest(&self) -> &BuildSnapshotManifest {
        self.manifest.manifest()
    }

    pub fn index(&self) -> &VerifiedSnapshotIndex {
        &self.index
    }

    pub fn staging_root(&self) -> &Path {
        &self.staging_root
    }
}

/// Verify a signed archive and extract it to an inactive sibling of the
/// canonical Cargo target parent under Vapor User Data.
///
/// The host/target parent is derived from the signed compatibility identity;
/// callers cannot choose a staging root. Resource ceilings remain explicit
/// because no production candidate has yet established target limits.
#[allow(clippy::too_many_arguments)]
pub fn prepare_snapshot_from_signed_archive<R: Read>(
    user_data_root: &Path,
    manifest_bytes: &[u8],
    signature_hex: &str,
    trusted_keys: &[BuildCachePublicKey],
    expected: &SnapshotCompatibility,
    archive_reader: R,
    expected_roots: &[String],
    index_limits: &SnapshotIndexLimits,
    archive_limits: SnapshotArchiveLimits,
) -> Result<PreparedBuildSnapshot, BuildSnapshotError> {
    let manifest = verify_manifest(manifest_bytes, signature_hex, trusted_keys, expected)?;
    ensure_snapshot_directory(user_data_root, user_data_root)?;
    let parent = crate::cargo::cargo_snapshot_parent(
        user_data_root,
        &expected.build_host_triple,
        &expected.target_triple,
    )
    .map_err(|error| BuildSnapshotError::Activation(error.to_string()))?;
    ensure_snapshot_directory(user_data_root, &parent)?;

    let transaction_id = snapshot_transaction_id();
    let staging_root = parent.with_file_name(format!(
        "{}.vapor-staging-{transaction_id}",
        parent
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or_else(|| BuildSnapshotError::Activation(
                "canonical target directory name is not valid UTF-8".to_owned(),
            ))?
    ));
    let spool_path = parent.with_file_name(format!(".vapor-snapshot-spool-{transaction_id}"));
    let spool = create_private_spool(&spool_path)?;
    let spool_guard = SnapshotSpoolGuard(spool_path);
    let verified_archive = verify_snapshot_archive(archive_reader, spool, &manifest)?;
    let frame = verified_archive.open_zstd_frame(archive_limits)?;
    let index = extract_snapshot_tar(
        frame,
        &manifest,
        expected_roots,
        index_limits,
        &staging_root,
    )?;
    drop(spool_guard);

    Ok(PreparedBuildSnapshot {
        manifest,
        index,
        staging_root,
        activation_journal_owns_staging: false,
    })
}

impl Drop for PreparedBuildSnapshot {
    fn drop(&mut self) {
        if !self.activation_journal_owns_staging {
            let _ = remove_staging_tree(&self.staging_root);
        }
    }
}

/// Atomically promote a prepared snapshot while the caller holds Vapor's
/// exclusive host lock. A durable journal lets the next Cargo operation
/// deterministically finish or roll back a process interrupted between the
/// two same-volume directory renames.
pub fn activate_prepared_snapshot(
    user_data_root: &Path,
    build_host: &str,
    target_triple: &str,
    mut prepared: PreparedBuildSnapshot,
    host_lock: &crate::cargo::CargoSnapshotHostLock,
) -> Result<(), BuildSnapshotError> {
    if !host_lock.covers(user_data_root, build_host) {
        return Err(BuildSnapshotError::Activation(
            "exclusive Cargo host lock does not cover this User Data root and build host"
                .to_owned(),
        ));
    }
    recover_snapshot_activations_under_lock(user_data_root, build_host)?;
    let manifest = prepared.manifest.manifest();
    if manifest.build_host_triple != build_host || manifest.target_triple != target_triple {
        return Err(BuildSnapshotError::Activation(
            "prepared snapshot identity does not match the canonical host/target".to_owned(),
        ));
    }
    let destination =
        crate::cargo::cargo_snapshot_parent(user_data_root, build_host, target_triple)
            .map_err(|error| BuildSnapshotError::Activation(error.to_string()))?;
    let target_component = destination
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| {
            BuildSnapshotError::Activation(
                "canonical target directory name is not valid UTF-8".to_owned(),
            )
        })?;
    let build_parent = destination.parent().ok_or_else(|| {
        BuildSnapshotError::Activation("canonical target parent has no parent".to_owned())
    })?;
    let staging_root = prepared.staging_root.clone();
    if staging_root.parent() != Some(build_parent)
        || !staging_root
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.starts_with(&format!("{target_component}.vapor-staging-")))
    {
        return Err(BuildSnapshotError::Activation(
            "prepared snapshot staging path is outside its canonical sibling location".to_owned(),
        ));
    }
    require_real_directory(&staging_root)?;
    ensure_snapshot_directory(user_data_root, build_parent)?;

    let transaction_id = staging_root
        .file_name()
        .and_then(|name| name.to_str())
        .and_then(|name| name.strip_prefix(&format!("{target_component}.vapor-staging-")));
    let transaction_id = transaction_id.ok_or_else(|| {
        BuildSnapshotError::Activation("invalid staging transaction identifier".to_owned())
    })?;
    validate_transaction_id(transaction_id)?;
    let backup_name = format!("{target_component}.vapor-backup-{transaction_id}");
    let backup_root = build_parent.join(&backup_name);
    match fs::symlink_metadata(&backup_root) {
        Ok(_) => {
            return Err(BuildSnapshotError::Activation(
                "snapshot backup path already exists".to_owned(),
            ));
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(BuildSnapshotError::Io(error)),
    }
    let had_previous = match fs::symlink_metadata(&destination) {
        Ok(metadata) if metadata.is_dir() && !metadata.file_type().is_symlink() => true,
        Ok(_) => {
            return Err(BuildSnapshotError::Activation(
                "active Cargo snapshot path is not a real directory".to_owned(),
            ));
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => false,
        Err(error) => return Err(BuildSnapshotError::Io(error)),
    };

    let journal = SnapshotActivationJournal {
        schema_version: 1,
        target_triple: target_triple.to_owned(),
        staging_name: staging_root
            .file_name()
            .expect("validated staging root has a file name")
            .to_string_lossy()
            .into_owned(),
        backup_name,
        had_previous,
    };
    let journal_path = snapshot_activation_directory(user_data_root, build_host)
        .join(format!("{target_triple}.json"));
    if let Err(error) =
        persist_activation_journal(user_data_root, build_host, &journal_path, &journal)
    {
        // The journal can be linked successfully even when the final directory
        // sync reports an error. If it exists, preserve the stage so recovery
        // has both sides of its transaction available.
        if fs::symlink_metadata(&journal_path).is_ok() {
            prepared.activation_journal_owns_staging = true;
        }
        return Err(error);
    }
    // From this point the durable journal is the recovery owner. Keep both the
    // candidate and any backup if a later rename/sync fails.
    prepared.activation_journal_owns_staging = true;

    if had_previous {
        fs::rename(&destination, &backup_root).map_err(BuildSnapshotError::Io)?;
        sync_directory(build_parent)?;
    }
    fs::rename(&staging_root, &destination).map_err(BuildSnapshotError::Io)?;
    sync_directory(build_parent)?;

    if had_previous {
        remove_staging_tree(&backup_root).map_err(BuildSnapshotError::Io)?;
        sync_directory(build_parent)?;
    }
    fs::remove_file(&journal_path).map_err(BuildSnapshotError::Io)?;
    sync_directory(&snapshot_activation_directory(user_data_root, build_host))?;
    Ok(())
}

/// Recover every interrupted target activation for this build host. This is
/// intended for preflight before Cargo use and takes the exclusive host lock.
pub fn recover_snapshot_activations(
    user_data_root: &Path,
    build_host: &str,
) -> Result<(), BuildSnapshotError> {
    let _host_lock = crate::cargo::lock_cargo_snapshot_host(user_data_root, build_host)
        .map_err(BuildSnapshotError::Io)?;
    recover_snapshot_activations_under_lock(user_data_root, build_host)
}

pub(crate) fn has_pending_snapshot_activation(
    user_data_root: &Path,
    build_host: &str,
) -> Result<bool, BuildSnapshotError> {
    let directory = snapshot_activation_directory(user_data_root, build_host);
    if !snapshot_directory_chain_exists(user_data_root, &directory)? {
        return Ok(false);
    }
    let entries = match fs::read_dir(&directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(BuildSnapshotError::Io(error)),
    };
    for entry in entries {
        entry.map_err(BuildSnapshotError::Io)?;
        // Any entry requires exclusive inspection. Unknown files are rejected
        // by recovery, so a malformed journal directory can never be ignored.
        return Ok(true);
    }
    Ok(false)
}

pub(crate) fn recover_snapshot_activations_under_lock(
    user_data_root: &Path,
    build_host: &str,
) -> Result<(), BuildSnapshotError> {
    let directory = snapshot_activation_directory(user_data_root, build_host);
    if !snapshot_directory_chain_exists(user_data_root, &directory)? {
        return Ok(());
    }
    let entries = match fs::read_dir(&directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(BuildSnapshotError::Io(error)),
    };
    for entry in entries {
        let entry = entry.map_err(BuildSnapshotError::Io)?;
        let path = entry.path();
        if path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.ends_with(".json.tmp"))
        {
            // A temporary journal is written before any destructive rename.
            // It is safe to remove only if it is a regular file we created.
            let metadata = fs::symlink_metadata(&path).map_err(BuildSnapshotError::Io)?;
            if metadata.is_file() && !metadata.file_type().is_symlink() {
                fs::remove_file(path).map_err(BuildSnapshotError::Io)?;
            } else {
                return Err(BuildSnapshotError::ActivationRecovery(
                    "temporary journal path is not a regular file".to_owned(),
                ));
            }
            continue;
        }
        if path.extension().is_none_or(|extension| extension != "json") {
            return Err(BuildSnapshotError::ActivationRecovery(format!(
                "unexpected entry in activation journal directory: {}",
                path.display()
            )));
        }
        let metadata = fs::symlink_metadata(&path).map_err(BuildSnapshotError::Io)?;
        if !metadata.is_file() || metadata.file_type().is_symlink() {
            return Err(BuildSnapshotError::ActivationRecovery(
                "activation journal is not a regular file".to_owned(),
            ));
        }
        let journal_bytes = fs::read(&path).map_err(BuildSnapshotError::Io)?;
        let journal: SnapshotActivationJournal = serde_json::from_slice(&journal_bytes)
            .map_err(|error| BuildSnapshotError::ActivationRecovery(error.to_string()))?;
        validate_activation_journal(user_data_root, &path, build_host, &journal)?;
        recover_activation_journal(user_data_root, build_host, &path, &journal)?;
    }
    sync_directory(&directory)?;
    Ok(())
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct SnapshotActivationJournal {
    schema_version: u32,
    target_triple: String,
    staging_name: String,
    backup_name: String,
    had_previous: bool,
}

/// Private temporary-spool cleanup; the archive bytes never leave User Data.
struct SnapshotSpoolGuard(PathBuf);

impl Drop for SnapshotSpoolGuard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

fn snapshot_activation_directory(user_data_root: &Path, build_host: &str) -> PathBuf {
    user_data_root
        .join("cache/build-locks")
        .join(build_host)
        .join("activations")
}

fn snapshot_transaction_id() -> String {
    static NEXT_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_nanos());
    format!(
        "{}-{}-{}",
        std::process::id(),
        timestamp,
        NEXT_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    )
}

fn validate_transaction_id(transaction_id: &str) -> Result<(), BuildSnapshotError> {
    if transaction_id.is_empty()
        || !transaction_id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
    {
        return Err(BuildSnapshotError::Activation(
            "invalid snapshot transaction identifier".to_owned(),
        ));
    }
    Ok(())
}

fn validate_activation_journal(
    user_data_root: &Path,
    journal_path: &Path,
    build_host: &str,
    journal: &SnapshotActivationJournal,
) -> Result<(), BuildSnapshotError> {
    if journal.schema_version != 1 {
        return Err(BuildSnapshotError::ActivationRecovery(format!(
            "unsupported activation journal schema {}",
            journal.schema_version
        )));
    }
    crate::cargo::validate_target_segment(&journal.target_triple)
        .map_err(|error| BuildSnapshotError::ActivationRecovery(error.to_string()))?;
    if journal_path.file_name().and_then(|name| name.to_str())
        != Some(format!("{}.json", journal.target_triple).as_str())
    {
        return Err(BuildSnapshotError::ActivationRecovery(
            "activation journal filename does not match its target".to_owned(),
        ));
    }
    let target_component = crate::target::cargo_host_component(build_host)
        .ok_or_else(|| {
            BuildSnapshotError::ActivationRecovery(format!(
                "unsupported build host in activation journal: {build_host}"
            ))
        })?;
    let stage_prefix = format!("{target_component}.vapor-staging-");
    let backup_prefix = format!("{target_component}.vapor-backup-");
    let stage_id = journal
        .staging_name
        .strip_prefix(&stage_prefix)
        .ok_or_else(|| {
            BuildSnapshotError::ActivationRecovery("invalid staging sibling name".to_owned())
        })?;
    let backup_id = journal
        .backup_name
        .strip_prefix(&backup_prefix)
        .ok_or_else(|| {
            BuildSnapshotError::ActivationRecovery("invalid backup sibling name".to_owned())
        })?;
    validate_transaction_id(stage_id)?;
    validate_transaction_id(backup_id)?;
    if stage_id != backup_id {
        return Err(BuildSnapshotError::ActivationRecovery(
            "staging and backup transaction ids differ".to_owned(),
        ));
    }
    let expected_directory = snapshot_activation_directory(user_data_root, build_host);
    if journal_path.parent() != Some(expected_directory.as_path()) {
        return Err(BuildSnapshotError::ActivationRecovery(
            "activation journal is outside the canonical User Data lock directory".to_owned(),
        ));
    }
    Ok(())
}

fn recover_activation_journal(
    user_data_root: &Path,
    build_host: &str,
    journal_path: &Path,
    journal: &SnapshotActivationJournal,
) -> Result<(), BuildSnapshotError> {
    let destination =
        crate::cargo::cargo_snapshot_parent(user_data_root, build_host, &journal.target_triple)
            .map_err(|error| BuildSnapshotError::ActivationRecovery(error.to_string()))?;
    let parent = destination.parent().ok_or_else(|| {
        BuildSnapshotError::ActivationRecovery("target parent has no parent".to_owned())
    })?;
    ensure_snapshot_directory(user_data_root, parent)?;
    let staging = parent.join(&journal.staging_name);
    let backup = parent.join(&journal.backup_name);
    let destination_exists = real_directory_exists(&destination)?;
    let staging_exists = real_directory_exists(&staging)?;
    let backup_exists = real_directory_exists(&backup)?;

    match (
        journal.had_previous,
        destination_exists,
        staging_exists,
        backup_exists,
    ) {
        (true, true, true, false) => {
            remove_staging_tree(&staging).map_err(BuildSnapshotError::Io)?;
        }
        (true, false, true, true) => {
            fs::rename(&backup, &destination).map_err(BuildSnapshotError::Io)?;
            remove_staging_tree(&staging).map_err(BuildSnapshotError::Io)?;
        }
        (true, true, false, true) => {
            remove_staging_tree(&backup).map_err(BuildSnapshotError::Io)?;
        }
        (true, true, false, false) => {}
        (false, false, true, false) => {
            remove_staging_tree(&staging).map_err(BuildSnapshotError::Io)?;
        }
        (false, true, false, false) => {}
        _ => {
            return Err(BuildSnapshotError::ActivationRecovery(format!(
                "ambiguous activation state for target {} (previous={}, destination={}, staging={}, backup={})",
                journal.target_triple,
                journal.had_previous,
                destination_exists,
                staging_exists,
                backup_exists
            )));
        }
    }
    sync_directory(parent)?;
    fs::remove_file(journal_path).map_err(BuildSnapshotError::Io)?;
    sync_directory(&snapshot_activation_directory(user_data_root, build_host))?;
    Ok(())
}

fn real_directory_exists(path: &Path) -> Result<bool, BuildSnapshotError> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_dir() && !metadata.file_type().is_symlink() => Ok(true),
        Ok(_) => Err(BuildSnapshotError::ActivationRecovery(format!(
            "transaction path is not a real directory: {}",
            path.display()
        ))),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(BuildSnapshotError::Io(error)),
    }
}

fn require_real_directory(path: &Path) -> Result<(), BuildSnapshotError> {
    if real_directory_exists(path)? {
        Ok(())
    } else {
        Err(BuildSnapshotError::Activation(format!(
            "snapshot staging directory is missing: {}",
            path.display()
        )))
    }
}

fn ensure_snapshot_directory(root: &Path, directory: &Path) -> Result<(), BuildSnapshotError> {
    if !root.is_absolute() || !directory.starts_with(root) {
        return Err(BuildSnapshotError::Activation(
            "snapshot path is outside absolute Vapor User Data".to_owned(),
        ));
    }
    let root_metadata = fs::symlink_metadata(root).map_err(BuildSnapshotError::Io)?;
    if !root_metadata.is_dir() || root_metadata.file_type().is_symlink() {
        return Err(BuildSnapshotError::Activation(
            "Vapor User Data root is not a real directory".to_owned(),
        ));
    }
    let relative = directory.strip_prefix(root).map_err(|_| {
        BuildSnapshotError::Activation("snapshot path escaped Vapor User Data".to_owned())
    })?;
    let mut current = root.to_path_buf();
    for component in relative.components() {
        let std::path::Component::Normal(name) = component else {
            return Err(BuildSnapshotError::Activation(
                "snapshot path contains an unsafe component".to_owned(),
            ));
        };
        current.push(name);
        match fs::create_dir(&current) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(BuildSnapshotError::Io(error)),
        }
        require_real_directory(&current)?;
    }
    Ok(())
}

fn snapshot_directory_chain_exists(
    root: &Path,
    directory: &Path,
) -> Result<bool, BuildSnapshotError> {
    if !root.is_absolute() || !directory.starts_with(root) {
        return Err(BuildSnapshotError::ActivationRecovery(
            "activation journal path is outside Vapor User Data".to_owned(),
        ));
    }
    let root_metadata = fs::symlink_metadata(root).map_err(BuildSnapshotError::Io)?;
    if !root_metadata.is_dir() || root_metadata.file_type().is_symlink() {
        return Err(BuildSnapshotError::ActivationRecovery(
            "Vapor User Data root is not a real directory".to_owned(),
        ));
    }
    let relative = directory.strip_prefix(root).map_err(|_| {
        BuildSnapshotError::ActivationRecovery("journal path escaped Vapor User Data".to_owned())
    })?;
    let mut current = root.to_path_buf();
    for component in relative.components() {
        let std::path::Component::Normal(name) = component else {
            return Err(BuildSnapshotError::ActivationRecovery(
                "activation journal path contains an unsafe component".to_owned(),
            ));
        };
        current.push(name);
        match fs::symlink_metadata(&current) {
            Ok(metadata) if metadata.is_dir() && !metadata.file_type().is_symlink() => {}
            Ok(_) => {
                return Err(BuildSnapshotError::ActivationRecovery(format!(
                    "activation journal path is not a real directory: {}",
                    current.display()
                )));
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(error) => return Err(BuildSnapshotError::Io(error)),
        }
    }
    Ok(true)
}

fn create_private_spool(path: &Path) -> Result<fs::File, BuildSnapshotError> {
    let mut options = OpenOptions::new();
    options.create_new(true).read(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path).map_err(BuildSnapshotError::Io)
}

fn persist_activation_journal(
    user_data_root: &Path,
    build_host: &str,
    journal_path: &Path,
    journal: &SnapshotActivationJournal,
) -> Result<(), BuildSnapshotError> {
    let directory = snapshot_activation_directory(user_data_root, build_host);
    ensure_snapshot_directory(user_data_root, &directory)?;
    match fs::symlink_metadata(journal_path) {
        Ok(_) => {
            return Err(BuildSnapshotError::ActivationRecovery(
                "unrecovered activation journal already exists".to_owned(),
            ));
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(BuildSnapshotError::Io(error)),
    }
    let temp_path = journal_path.with_file_name(format!("{}.json.tmp", journal.target_triple));
    let bytes = serde_json::to_vec(journal)
        .map_err(|error| BuildSnapshotError::Activation(error.to_string()))?;
    let mut file = create_private_spool(&temp_path)?;
    file.write_all(&bytes).map_err(BuildSnapshotError::Io)?;
    file.sync_all().map_err(BuildSnapshotError::Io)?;
    drop(file);
    fs::hard_link(&temp_path, journal_path).map_err(BuildSnapshotError::Io)?;
    fs::remove_file(&temp_path).map_err(BuildSnapshotError::Io)?;
    sync_directory(&directory)
}

fn sync_directory(path: &Path) -> Result<(), BuildSnapshotError> {
    #[cfg(unix)]
    {
        fs::File::open(path)
            .and_then(|directory| directory.sync_all())
            .map_err(BuildSnapshotError::Io)
    }
    #[cfg(windows)]
    {
        let _ = path;
        Err(BuildSnapshotError::Io(io::Error::new(
            io::ErrorKind::Unsupported,
            "durable Cargo snapshot activation requires a verified Windows directory-sync strategy",
        )))
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = path;
        Ok(())
    }
}

fn ensure_snapshot_durability_support() -> Result<(), BuildSnapshotError> {
    #[cfg(windows)]
    {
        Err(BuildSnapshotError::Io(io::Error::new(
            io::ErrorKind::Unsupported,
            "Cargo snapshot restore is disabled until a verified Windows directory-sync strategy is available",
        )))
    }
    #[cfg(not(windows))]
    {
        Ok(())
    }
}

fn process_snapshot_tar<R: Read, F>(
    mut reader: VerifiedSnapshotFrame<R>,
    manifest: &VerifiedBuildSnapshotManifest,
    expected_roots: &[String],
    limits: &SnapshotIndexLimits,
    mut consume_payload: F,
) -> Result<VerifiedSnapshotIndex, BuildSnapshotError>
where
    F: FnMut(&SnapshotIndexEntry, &mut VerifiedSnapshotFrame<R>) -> Result<(), BuildSnapshotError>,
{
    let first = read_tar_member(&mut reader, limits.max_index_bytes)?
        .ok_or_else(|| invalid_tar("missing index member"))?;
    if first.path != "snapshot.json"
        || first.kind != TarMemberKind::File
        || first.mode != 0o644
        || first.size == 0
        || first.size > limits.max_index_bytes as u64
    {
        return Err(invalid_tar(
            "first member must be bounded regular snapshot.json",
        ));
    }
    let index_size = usize::try_from(first.size)
        .map_err(|_| invalid_tar("snapshot index size does not fit this host"))?;
    let mut index_bytes = vec![0_u8; index_size];
    reader
        .read_exact(&mut index_bytes)
        .map_err(BuildSnapshotError::Io)?;
    consume_tar_padding(&mut reader, first.size)?;
    let index = parse_snapshot_index(&index_bytes, manifest, expected_roots, limits)?;

    for entry in &index.entries {
        let member = read_tar_member(&mut reader, limits.max_path_bytes)?
            .ok_or_else(|| invalid_tar("archive ended before all indexed entries"))?;
        let (expected_kind, expected_path) = match entry.kind {
            SnapshotIndexEntryKind::File => (TarMemberKind::File, entry.path.as_str()),
            SnapshotIndexEntryKind::Directory => (TarMemberKind::Directory, entry.path.as_str()),
        };
        if member.path != expected_path
            || member.kind != expected_kind
            || member.mode != entry.mode
            || member.size != entry.size
        {
            return Err(invalid_tar(
                "member path, kind, mode, size, or order differs from index",
            ));
        }
        consume_payload(entry, &mut reader)?;
        consume_tar_padding(&mut reader, member.size)?;
    }

    consume_tar_end(&mut reader)?;
    Ok(index)
}

fn snapshot_destination(root: &Path, logical_path: &str) -> PathBuf {
    logical_path
        .split('/')
        .fold(root.to_path_buf(), |path, component| path.join(component))
}

fn copy_tar_payload<R: Read, W: Write>(
    reader: &mut R,
    writer: &mut W,
    size: u64,
) -> Result<(), BuildSnapshotError> {
    let mut remaining = size;
    let mut buffer = [0_u8; 64 * 1024];
    while remaining > 0 {
        let wanted = usize::try_from(remaining.min(buffer.len() as u64))
            .map_err(|_| invalid_tar("file payload chunk does not fit this host"))?;
        let count = reader
            .read(&mut buffer[..wanted])
            .map_err(BuildSnapshotError::Io)?;
        if count == 0 {
            return Err(invalid_tar("file payload ended before its indexed size"));
        }
        writer
            .write_all(&buffer[..count])
            .map_err(BuildSnapshotError::Io)?;
        remaining -= count as u64;
    }
    Ok(())
}

fn set_snapshot_mode(path: &Path, mode: u32) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(mode))
    }
    #[cfg(windows)]
    {
        let mut permissions = fs::metadata(path)?.permissions();
        permissions.set_readonly(mode & 0o222 == 0);
        fs::set_permissions(path, permissions)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (path, mode);
        Ok(())
    }
}

fn cleanup_failed_staging(path: &Path, cause: BuildSnapshotError) -> BuildSnapshotError {
    match remove_staging_tree(path) {
        Ok(()) => cause,
        Err(cleanup) => BuildSnapshotError::StagingRollback {
            cause: Box::new(cause),
            cleanup,
        },
    }
}

fn normalize_staging_entry_for_removal(path: &Path, directory: bool) -> io::Result<()> {
    set_snapshot_mode(path, if directory { 0o700 } else { 0o600 })
}

fn remove_staging_tree(path: &Path) -> io::Result<()> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return fs::remove_file(path);
    }

    // Normalize directories before traversing and files before removal. On
    // Windows the readonly bit otherwise prevents rollback of extracted files.
    let mut pending = vec![path.to_path_buf()];
    while let Some(directory) = pending.pop() {
        normalize_staging_entry_for_removal(&directory, true)?;
        for entry in fs::read_dir(&directory)? {
            let entry = entry?;
            let entry_path = entry.path();
            let kind = entry.file_type()?;
            if kind.is_dir() {
                pending.push(entry_path);
            } else if kind.is_file() {
                normalize_staging_entry_for_removal(&entry_path, false)?;
            }
        }
    }
    fs::remove_dir_all(path)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TarMemberKind {
    File,
    Directory,
}

#[derive(Debug)]
struct TarMember {
    path: String,
    kind: TarMemberKind,
    mode: u32,
    size: u64,
}

#[derive(Default)]
struct LocalPaxOverrides {
    path: Option<String>,
    size: Option<u64>,
}

fn read_tar_member<R: Read>(
    reader: &mut R,
    max_path_bytes: usize,
) -> Result<Option<TarMember>, BuildSnapshotError> {
    let mut pending_pax = None;
    loop {
        let Some(header) = read_tar_block(reader)? else {
            if pending_pax.is_some() {
                return Err(invalid_tar("local PAX header has no following member"));
            }
            return Ok(None);
        };
        if header.iter().all(|byte| *byte == 0) {
            if pending_pax.is_some() {
                return Err(invalid_tar(
                    "local PAX header is followed by the end marker",
                ));
            }
            return Ok(None);
        }
        let type_flag = header[156];
        validate_tar_header(&header, type_flag == b'x')?;
        let header_size = parse_tar_octal(&header[124..136], "size")?;
        if type_flag == b'x' {
            if pending_pax.is_some() {
                return Err(invalid_tar("stacked local PAX headers are not supported"));
            }
            let max_pax_bytes = max_path_bytes.saturating_add(128).min(64 * 1024);
            if header_size == 0 || header_size > max_pax_bytes as u64 {
                return Err(invalid_tar("local PAX header exceeds its structural limit"));
            }
            let pax_size = usize::try_from(header_size)
                .map_err(|_| invalid_tar("PAX header size does not fit this host"))?;
            let mut bytes = vec![0_u8; pax_size];
            reader
                .read_exact(&mut bytes)
                .map_err(BuildSnapshotError::Io)?;
            consume_tar_padding(reader, header_size)?;
            pending_pax = Some(parse_local_pax(&bytes, max_path_bytes)?);
            continue;
        }

        let (kind, header_path) = match type_flag {
            0 | b'0' => (TarMemberKind::File, tar_header_path(&header)?),
            b'5' => (TarMemberKind::Directory, tar_header_path(&header)?),
            _ => return Err(invalid_tar("unsupported tar member type")),
        };
        let path = pending_pax
            .as_ref()
            .and_then(|pax| pax.path.clone())
            .unwrap_or(header_path);
        let path = normalize_tar_member_path(path, kind, max_path_bytes)?;
        let size = pending_pax
            .as_ref()
            .and_then(|pax| pax.size)
            .unwrap_or(header_size);
        if kind == TarMemberKind::Directory && size != 0 {
            return Err(invalid_tar("directory members must have zero payload"));
        }
        let mode = parse_tar_octal(&header[100..108], "mode")?;
        if mode > 0o777 {
            return Err(invalid_tar("member contains non-portable permission bits"));
        }
        return Ok(Some(TarMember {
            path,
            kind,
            mode: mode as u32,
            size,
        }));
    }
}

fn validate_tar_header(
    header: &[u8; 512],
    local_pax_header: bool,
) -> Result<(), BuildSnapshotError> {
    if &header[257..263] != b"ustar\0" || &header[263..265] != b"00" {
        return Err(invalid_tar("only canonical USTAR headers are supported"));
    }
    let expected = parse_tar_checksum(&header[148..156])?;
    let actual: u64 = header
        .iter()
        .enumerate()
        .map(|(index, byte)| {
            if (148..156).contains(&index) {
                b' ' as u64
            } else {
                *byte as u64
            }
        })
        .sum();
    if expected != actual {
        return Err(invalid_tar("header checksum does not match"));
    }
    if local_pax_header {
        parse_tar_zero_field(&header[100..108], "mode", true)?;
    } else {
        parse_tar_octal(&header[100..108], "mode")?;
    }
    parse_tar_octal(&header[124..136], "size")?;
    for (field, label) in [
        (&header[108..116], "uid"),
        (&header[116..124], "gid"),
        (&header[136..148], "mtime"),
    ] {
        if parse_tar_zero_field(field, label, local_pax_header)? != 0 {
            return Err(invalid_tar(
                "uid, gid, mtime, and device fields must be zero",
            ));
        }
    }
    // The managed tar crate leaves device-number fields NUL-filled for
    // regular files and directories. The compact fixture uses explicit octal
    // zeroes, so accept either zero representation and no nonzero values.
    for field in [&header[329..337], &header[337..345]] {
        if field.iter().any(|byte| *byte != 0) && parse_tar_octal(field, "device number")? != 0 {
            return Err(invalid_tar(
                "uid, gid, mtime, and device fields must be zero",
            ));
        }
    }
    if header[157..257].iter().any(|byte| *byte != 0)
        || header[265..329].iter().any(|byte| *byte != 0)
        || header[500..512].iter().any(|byte| *byte != 0)
    {
        return Err(invalid_tar(
            "link, owner, or extended header fields are not canonical",
        ));
    }
    Ok(())
}

fn parse_tar_zero_field(
    field: &[u8],
    label: &'static str,
    allow_nul_zero: bool,
) -> Result<u64, BuildSnapshotError> {
    if allow_nul_zero && field.iter().all(|byte| *byte == 0) {
        return Ok(0);
    }
    parse_tar_octal(field, label)
}

fn parse_tar_checksum(field: &[u8]) -> Result<u64, BuildSnapshotError> {
    if field.len() != 8 {
        return Err(invalid_tar("checksum field is not canonical octal"));
    }
    match (field[6], field[7]) {
        // POSIX tar commonly stores six octal digits, NUL, then space.
        (0, b' ') => parse_octal_digits(&field[..6], "checksum"),
        // Rust's managed `tar` writer stores seven octal digits followed by NUL.
        (b'0'..=b'7', 0) => parse_octal_digits(&field[..7], "checksum"),
        _ => Err(invalid_tar("checksum field is not canonical octal")),
    }
}

fn parse_tar_octal(field: &[u8], label: &'static str) -> Result<u64, BuildSnapshotError> {
    if field.is_empty() || field[field.len() - 1] != 0 {
        return Err(invalid_tar("numeric field is not NUL-terminated octal"));
    }
    parse_octal_digits(&field[..field.len() - 1], label)
}

fn parse_octal_digits(digits: &[u8], label: &'static str) -> Result<u64, BuildSnapshotError> {
    if digits.is_empty() || digits.iter().any(|byte| !(b'0'..=b'7').contains(byte)) {
        return Err(BuildSnapshotError::InvalidSnapshotTar(format!(
            "{label} field is not octal"
        )));
    }
    digits.iter().try_fold(0_u64, |value, digit| {
        value
            .checked_mul(8)
            .and_then(|value| value.checked_add((digit - b'0') as u64))
            .ok_or_else(|| invalid_tar("numeric field overflows"))
    })
}

fn tar_header_path(header: &[u8; 512]) -> Result<String, BuildSnapshotError> {
    let name = parse_tar_text_field(&header[..100])?;
    let prefix = parse_tar_text_field(&header[345..500])?;
    let path = if prefix.is_empty() {
        name
    } else if name.is_empty() {
        return Err(invalid_tar("USTAR prefix is set while name is empty"));
    } else {
        format!("{prefix}/{name}")
    };
    Ok(path)
}

fn parse_tar_text_field(field: &[u8]) -> Result<String, BuildSnapshotError> {
    let end = field
        .iter()
        .position(|byte| *byte == 0)
        .unwrap_or(field.len());
    if field[end..].iter().any(|byte| *byte != 0) {
        return Err(invalid_tar("text field has nonzero bytes after terminator"));
    }
    std::str::from_utf8(&field[..end])
        .map(str::to_owned)
        .map_err(|_| invalid_tar("archive path is not UTF-8"))
}

fn normalize_tar_member_path(
    mut path: String,
    kind: TarMemberKind,
    max_path_bytes: usize,
) -> Result<String, BuildSnapshotError> {
    match kind {
        TarMemberKind::File if path.ends_with('/') => {
            return Err(invalid_tar("regular file path ends in slash"));
        }
        TarMemberKind::Directory => {
            let Some(without_slash) = path.strip_suffix('/') else {
                return Err(invalid_tar("directory path must end in one slash"));
            };
            if without_slash.ends_with('/') {
                return Err(invalid_tar("directory path has multiple trailing slashes"));
            }
            path = without_slash.to_owned();
        }
        TarMemberKind::File => {}
    }
    if path.as_bytes().len() > max_path_bytes {
        return Err(invalid_tar("member path exceeds the configured byte limit"));
    }
    canonicalize_archive_path(&path)?;
    Ok(path)
}

fn parse_local_pax(
    bytes: &[u8],
    max_path_bytes: usize,
) -> Result<LocalPaxOverrides, BuildSnapshotError> {
    let mut result = LocalPaxOverrides::default();
    let mut offset = 0;
    while offset < bytes.len() {
        let space = bytes[offset..]
            .iter()
            .position(|byte| *byte == b' ')
            .map(|relative| offset + relative)
            .ok_or_else(|| invalid_tar("PAX record is missing its length separator"))?;
        let length_text = &bytes[offset..space];
        if length_text.is_empty()
            || length_text.len() > 1 && length_text[0] == b'0'
            || !length_text.iter().all(u8::is_ascii_digit)
        {
            return Err(invalid_tar("PAX record length is not canonical decimal"));
        }
        let length = std::str::from_utf8(length_text)
            .ok()
            .and_then(|text| text.parse::<usize>().ok())
            .ok_or_else(|| invalid_tar("PAX record length is invalid"))?;
        let end = offset
            .checked_add(length)
            .filter(|end| *end <= bytes.len())
            .ok_or_else(|| invalid_tar("PAX record length exceeds its payload"))?;
        if end <= space + 1 || bytes[end - 1] != b'\n' {
            return Err(invalid_tar("PAX record has invalid framing"));
        }
        let record = &bytes[space + 1..end - 1];
        let separator = record
            .iter()
            .position(|byte| *byte == b'=')
            .ok_or_else(|| invalid_tar("PAX record has no key/value separator"))?;
        let (key, value) = (&record[..separator], &record[separator + 1..]);
        if key == b"path" && result.path.is_none() {
            let path =
                std::str::from_utf8(value).map_err(|_| invalid_tar("PAX path is not UTF-8"))?;
            if path.as_bytes().len() > max_path_bytes || path.chars().any(char::is_control) {
                return Err(invalid_tar("PAX path exceeds policy or contains controls"));
            }
            result.path = Some(path.to_owned());
        } else if key == b"size" && result.size.is_none() {
            if value.is_empty()
                || value.len() > 1 && value[0] == b'0'
                || !value.iter().all(u8::is_ascii_digit)
            {
                return Err(invalid_tar("PAX size is not canonical decimal"));
            }
            let text =
                std::str::from_utf8(value).map_err(|_| invalid_tar("PAX size is not ASCII"))?;
            result.size = Some(
                text.parse::<u64>()
                    .map_err(|_| invalid_tar("PAX size is invalid"))?,
            );
        } else if key == b"path" || key == b"size" {
            return Err(invalid_tar("duplicate PAX override"));
        } else {
            return Err(invalid_tar("unsupported PAX key"));
        }
        offset = end;
    }
    if result.path.is_none() && result.size.is_none() {
        return Err(invalid_tar("empty local PAX header"));
    }
    Ok(result)
}

fn read_tar_block<R: Read>(reader: &mut R) -> Result<Option<[u8; 512]>, BuildSnapshotError> {
    let mut block = [0_u8; 512];
    let first = reader
        .read(&mut block[..1])
        .map_err(BuildSnapshotError::Io)?;
    if first == 0 {
        return Ok(None);
    }
    reader
        .read_exact(&mut block[1..])
        .map_err(BuildSnapshotError::Io)?;
    Ok(Some(block))
}

fn consume_tar_padding<R: Read>(reader: &mut R, size: u64) -> Result<(), BuildSnapshotError> {
    let padding = (512 - size % 512) % 512;
    let mut remaining = padding as usize;
    let mut buffer = [0_u8; 512];
    while remaining != 0 {
        let count = remaining.min(buffer.len());
        reader
            .read_exact(&mut buffer[..count])
            .map_err(BuildSnapshotError::Io)?;
        if buffer[..count].iter().any(|byte| *byte != 0) {
            return Err(invalid_tar("member padding contains nonzero bytes"));
        }
        remaining -= count;
    }
    Ok(())
}

fn skip_tar_payload<R: Read>(reader: &mut R, mut size: u64) -> Result<(), BuildSnapshotError> {
    let mut buffer = [0_u8; 64 * 1024];
    while size != 0 {
        let count = size.min(buffer.len() as u64) as usize;
        reader
            .read_exact(&mut buffer[..count])
            .map_err(BuildSnapshotError::Io)?;
        size -= count as u64;
    }
    Ok(())
}

fn consume_tar_end<R: Read>(reader: &mut R) -> Result<(), BuildSnapshotError> {
    let first = read_tar_block(reader)?.ok_or_else(|| invalid_tar("missing tar end markers"))?;
    let second =
        read_tar_block(reader)?.ok_or_else(|| invalid_tar("missing second tar end marker"))?;
    if first.iter().any(|byte| *byte != 0) || second.iter().any(|byte| *byte != 0) {
        return Err(invalid_tar("tar end markers are not two zero blocks"));
    }
    while let Some(block) = read_tar_block(reader)? {
        if block.iter().any(|byte| *byte != 0) {
            return Err(invalid_tar("nonzero data follows tar end markers"));
        }
    }
    Ok(())
}

fn invalid_tar(reason: &'static str) -> BuildSnapshotError {
    BuildSnapshotError::InvalidSnapshotTar(reason.to_owned())
}

fn validate_snapshot_roots(roots: &[String]) -> Result<(), BuildSnapshotError> {
    if roots.is_empty() || roots.windows(2).any(|pair| pair[0] >= pair[1]) {
        return Err(BuildSnapshotError::InvalidSnapshotIndex(
            "roots must be non-empty, sorted, and unique".to_owned(),
        ));
    }
    for root in roots {
        if root == "core" {
            continue;
        }
        let id = root;
        if id.len() != 64
            || !id
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        {
            return Err(BuildSnapshotError::InvalidSnapshotIndex(format!(
                "invalid stable project root: {root}"
            )));
        }
    }
    Ok(())
}

/// A separately trusted Build Cache public key, never the app-release key.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BuildCachePublicKey {
    pub key_id: String,
    pub public_key: [u8; 32],
}

/// Reusable build inputs which must match before an archive can seed the
/// local Cargo tree. The signed `vapor_version` remains producer provenance;
/// the request itself is separately gated to the current supported release.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SnapshotCompatibility {
    pub vapor_lock_sha256: String,
    pub toolchain_lock_sha256: String,
    pub build_host_triple: String,
    pub target_triple: String,
    pub build_recipe_sha256: String,
    pub builder_environment_digest: String,
}

impl From<&BuildSnapshotManifest> for SnapshotCompatibility {
    fn from(manifest: &BuildSnapshotManifest) -> Self {
        Self {
            vapor_lock_sha256: manifest.vapor_lock_sha256.clone(),
            toolchain_lock_sha256: manifest.toolchain_lock_sha256.clone(),
            build_host_triple: manifest.build_host_triple.clone(),
            target_triple: manifest.target_triple.clone(),
            build_recipe_sha256: manifest.build_recipe_sha256.clone(),
            builder_environment_digest: manifest.builder_environment_digest.clone(),
        }
    }
}

/// A manifest whose exact response bytes have passed schema, trust, signature,
/// and compatibility checks.
#[derive(Clone, Debug)]
pub struct VerifiedBuildSnapshotManifest {
    manifest: BuildSnapshotManifest,
}

impl VerifiedBuildSnapshotManifest {
    pub fn manifest(&self) -> &BuildSnapshotManifest {
        &self.manifest
    }
}

/// Parse and verify the exact manifest response before any archive is used.
pub fn verify_manifest(
    manifest_bytes: &[u8],
    signature_hex: &str,
    trusted_keys: &[BuildCachePublicKey],
    expected: &SnapshotCompatibility,
) -> Result<VerifiedBuildSnapshotManifest, BuildSnapshotError> {
    if manifest_bytes.len() > MAX_MANIFEST_BYTES {
        return Err(BuildSnapshotError::ManifestTooLarge(manifest_bytes.len()));
    }

    let manifest: BuildSnapshotManifest = serde_json::from_slice(manifest_bytes)
        .map_err(|error| BuildSnapshotError::InvalidManifest(error.to_string()))?;
    validate_manifest(&manifest)?;

    let mut matching_keys = trusted_keys
        .iter()
        .filter(|key| key.key_id == manifest.key_id);
    let key = matching_keys
        .next()
        .ok_or_else(|| BuildSnapshotError::UntrustedKey(manifest.key_id.clone()))?;
    if matching_keys.next().is_some() {
        return Err(BuildSnapshotError::DuplicateTrustedKey(manifest.key_id));
    }

    let signature_bytes = decode_hex(signature_hex, ED25519_SIGNATURE_HEX_LENGTH)
        .ok_or(BuildSnapshotError::SignatureEncoding)?;
    signature::UnparsedPublicKey::new(&signature::ED25519, &key.public_key)
        .verify(manifest_bytes, &signature_bytes)
        .map_err(|_| BuildSnapshotError::Signature)?;

    if SnapshotCompatibility::from(&manifest) != *expected {
        return Err(BuildSnapshotError::Incompatible {
            expected: expected.clone(),
            actual: SnapshotCompatibility::from(&manifest),
        });
    }

    Ok(VerifiedBuildSnapshotManifest { manifest })
}

/// Stream-check an archive against its signed compressed size and digest.
/// Reads through EOF so appended bytes are detected and rejected.
pub fn verify_archive_bytes<R: Read>(
    reader: R,
    verified: &VerifiedBuildSnapshotManifest,
) -> Result<(), BuildSnapshotError> {
    verify_archive_stream(reader, verified, io::sink())
}

fn verify_archive_stream<R: Read, W: Write>(
    mut reader: R,
    verified: &VerifiedBuildSnapshotManifest,
    mut copy_to: W,
) -> Result<(), BuildSnapshotError> {
    let manifest = &verified.manifest;
    if manifest.archive_size == 0 {
        return Err(BuildSnapshotError::InvalidManifest(
            "archive_size must be nonzero".to_owned(),
        ));
    }
    if manifest.archive_size > MAX_BUILD_SNAPSHOT_ARCHIVE_BYTES {
        return Err(BuildSnapshotError::ArchiveTooLarge(manifest.archive_size));
    }

    let mut context = digest::Context::new(&digest::SHA256);
    let mut actual_size = 0_u64;
    let mut buffer = [0_u8; 64 * 1024];
    loop {
        let count = reader.read(&mut buffer).map_err(BuildSnapshotError::Io)?;
        if count == 0 {
            break;
        }
        actual_size += count as u64;
        if actual_size > manifest.archive_size {
            return Err(BuildSnapshotError::ArchiveSize {
                expected: manifest.archive_size,
                actual_at_least: actual_size,
            });
        }
        context.update(&buffer[..count]);
        copy_to
            .write_all(&buffer[..count])
            .map_err(BuildSnapshotError::Io)?;
    }

    let actual_sha256 = encode_hex(context.finish().as_ref());
    if actual_size != manifest.archive_size || actual_sha256 != manifest.archive_sha256 {
        return Err(BuildSnapshotError::ArchiveDigest {
            expected_size: manifest.archive_size,
            actual_size,
            expected_sha256: manifest.archive_sha256.clone(),
            actual_sha256,
        });
    }
    Ok(())
}

/// Caller-measured resource ceilings for decoding a signed snapshot frame.
/// No defaults are provided: a target cannot be restored until its candidate
/// has been measured against the supported host baseline.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SnapshotArchiveLimits {
    pub max_decompressed_bytes: u64,
    pub max_zstd_window_bytes: u64,
}

/// Compressed bytes whose exact signed length and digest have been verified.
pub struct VerifiedSnapshotArchive<R> {
    reader: R,
}

/// Verify while copying the exact source bytes into a fresh private spool,
/// then return that verified copy for streaming decode. The caller's reader
/// is consumed once; later source mutation cannot change decoded bytes. The
/// caller creates the spool under Vapor User Data so temporary archive bytes
/// stay inside the canonical managed data root.
pub fn verify_snapshot_archive<R: Read, S: Read + Write + Seek>(
    reader: R,
    mut spool: S,
    verified: &VerifiedBuildSnapshotManifest,
) -> Result<VerifiedSnapshotArchive<S>, BuildSnapshotError> {
    if spool
        .seek(SeekFrom::End(0))
        .map_err(BuildSnapshotError::Io)?
        != 0
    {
        return Err(BuildSnapshotError::InvalidSnapshotSpool);
    }
    spool
        .seek(SeekFrom::Start(0))
        .map_err(BuildSnapshotError::Io)?;
    verify_archive_stream(reader, verified, &mut spool)?;
    spool
        .seek(SeekFrom::Start(0))
        .map_err(BuildSnapshotError::Io)?;
    Ok(VerifiedSnapshotArchive { reader: spool })
}

impl<R: Read> VerifiedSnapshotArchive<R> {
    /// Open exactly one zstd frame with explicit memory/output ceilings.
    /// Trailing data and concatenated frames are rejected when the reader is
    /// drained to EOF.
    pub fn open_zstd_frame(
        self,
        limits: SnapshotArchiveLimits,
    ) -> Result<VerifiedSnapshotFrame<R>, BuildSnapshotError> {
        if limits.max_decompressed_bytes == 0 || limits.max_zstd_window_bytes == 0 {
            return Err(BuildSnapshotError::InvalidSnapshotLimits);
        }
        let decoder = ruzstd::decoding::StreamingDecoder::new_with_max_window_size(
            self.reader,
            limits.max_zstd_window_bytes,
        )
        .map_err(|error| BuildSnapshotError::InvalidZstdFrame(format!("{error:?}")))?;
        Ok(VerifiedSnapshotFrame {
            decoder: Some(decoder),
            decoded_bytes: 0,
            limits,
            finished: false,
        })
    }
}

/// A single zstd frame streaming reader. It never buffers the expanded archive
/// in memory and fails before returning bytes beyond the caller's ceiling.
pub struct VerifiedSnapshotFrame<R: Read> {
    decoder: Option<ruzstd::decoding::StreamingDecoder<R, ruzstd::decoding::FrameDecoder>>,
    decoded_bytes: u64,
    limits: SnapshotArchiveLimits,
    finished: bool,
}

impl<R: Read> Read for VerifiedSnapshotFrame<R> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        if buffer.is_empty() || self.finished {
            return Ok(0);
        }

        let remaining = self
            .limits
            .max_decompressed_bytes
            .saturating_sub(self.decoded_bytes);
        let read_limit = remaining.saturating_add(1).min(buffer.len() as u64) as usize;
        let decoder = self
            .decoder
            .as_mut()
            .expect("unfinished decoder is present");
        let count = decoder.read(&mut buffer[..read_limit])?;
        if count as u64 > remaining {
            self.finished = true;
            self.decoder = None;
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                BuildSnapshotError::SnapshotExpansionTooLarge {
                    maximum: self.limits.max_decompressed_bytes,
                    actual_at_least: self.decoded_bytes.saturating_add(count as u64),
                },
            ));
        }
        if count != 0 {
            self.decoded_bytes = self.decoded_bytes.saturating_add(count as u64);
            return Ok(count);
        }

        let decoder = self.decoder.take().expect("unfinished decoder is present");
        let mut source = decoder.into_inner();
        let mut trailing = [0_u8; 1];
        if source.read(&mut trailing)? != 0 {
            self.finished = true;
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                BuildSnapshotError::TrailingZstdData,
            ));
        }
        self.finished = true;
        Ok(0)
    }
}

fn validate_manifest(manifest: &BuildSnapshotManifest) -> Result<(), BuildSnapshotError> {
    if manifest.schema_version != MANIFEST_SCHEMA_VERSION {
        return Err(BuildSnapshotError::UnsupportedSchema(
            manifest.schema_version,
        ));
    }
    if manifest.key_id.trim().is_empty()
        || manifest.build_host_triple.is_empty()
        || manifest.target_triple.is_empty()
        || manifest.created_at_utc.is_empty()
    {
        return Err(BuildSnapshotError::InvalidManifest(
            "required identity or timestamp field is empty".to_owned(),
        ));
    }
    semver::Version::parse(&manifest.vapor_version)
        .map_err(|error| BuildSnapshotError::InvalidManifest(error.to_string()))?;
    for (field, value) in [
        ("vapor_lock_sha256", manifest.vapor_lock_sha256.as_str()),
        (
            "toolchain_lock_sha256",
            manifest.toolchain_lock_sha256.as_str(),
        ),
        ("build_recipe_sha256", manifest.build_recipe_sha256.as_str()),
        (
            "builder_environment_digest",
            manifest.builder_environment_digest.as_str(),
        ),
        (
            "source_manifest_sha256",
            manifest.source_manifest_sha256.as_str(),
        ),
        ("archive_sha256", manifest.archive_sha256.as_str()),
    ] {
        if !is_lowercase_sha256(value) {
            return Err(BuildSnapshotError::InvalidManifest(format!(
                "{field} must be a lowercase SHA-256 digest"
            )));
        }
    }
    if manifest.archive_size > MAX_BUILD_SNAPSHOT_ARCHIVE_BYTES {
        return Err(BuildSnapshotError::ArchiveTooLarge(manifest.archive_size));
    }
    Ok(())
}

fn is_lowercase_sha256(value: &str) -> bool {
    value.len() == SHA256_HEX_LENGTH
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn decode_hex(value: &str, expected_length: usize) -> Option<Vec<u8>> {
    if value.len() != expected_length || !value.is_ascii() {
        return None;
    }
    let bytes = value.as_bytes();
    let mut decoded = Vec::with_capacity(expected_length / 2);
    for pair in bytes.chunks_exact(2) {
        let high = hex_value(pair[0])?;
        let low = hex_value(pair[1])?;
        decoded.push((high << 4) | low);
    }
    Some(decoded)
}

fn hex_value(value: u8) -> Option<u8> {
    match value {
        b'0'..=b'9' => Some(value - b'0'),
        b'a'..=b'f' => Some(value - b'a' + 10),
        _ => None,
    }
}

fn encode_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut encoded = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        encoded.push(HEX[(byte >> 4) as usize] as char);
        encoded.push(HEX[(byte & 0x0f) as usize] as char);
    }
    encoded
}

#[cfg(test)]
fn sha256_hex(bytes: &[u8]) -> String {
    encode_hex(digest::digest(&digest::SHA256, bytes).as_ref())
}

#[derive(Debug)]
pub enum BuildSnapshotError {
    ManifestTooLarge(usize),
    InvalidManifest(String),
    SnapshotIndexTooLarge {
        actual: usize,
        maximum: usize,
    },
    InvalidSnapshotIndex(String),
    ManagedBuild(String),
    InvalidSnapshotTar(String),
    InvalidArchivePath {
        path: String,
        reason: &'static str,
    },
    UnsupportedSchema(u32),
    UntrustedKey(String),
    DuplicateTrustedKey(String),
    SignatureEncoding,
    Signature,
    Incompatible {
        expected: SnapshotCompatibility,
        actual: SnapshotCompatibility,
    },
    ArchiveTooLarge(u64),
    InvalidSnapshotLimits,
    InvalidSnapshotSpool,
    InvalidZstdFrame(String),
    SnapshotExpansionTooLarge {
        maximum: u64,
        actual_at_least: u64,
    },
    TrailingZstdData,
    ArchiveSize {
        expected: u64,
        actual_at_least: u64,
    },
    ArchiveDigest {
        expected_size: u64,
        actual_size: u64,
        expected_sha256: String,
        actual_sha256: String,
    },
    StagingRollback {
        cause: Box<BuildSnapshotError>,
        cleanup: io::Error,
    },
    Activation(String),
    ActivationRecovery(String),
    Io(io::Error),
}

impl std::fmt::Display for BuildSnapshotError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ManifestTooLarge(size) => {
                write!(
                    formatter,
                    "Build Cache manifest exceeds 64 KiB ({size} bytes)"
                )
            }
            Self::InvalidManifest(error) => {
                write!(formatter, "invalid Build Cache manifest: {error}")
            }
            Self::SnapshotIndexTooLarge { actual, maximum } => write!(
                formatter,
                "snapshot index exceeds configured limit ({actual} bytes > {maximum} bytes)"
            ),
            Self::InvalidSnapshotIndex(error) => {
                write!(formatter, "invalid Build Cache snapshot index: {error}")
            }
            Self::ManagedBuild(error) => {
                write!(formatter, "Vapor-managed snapshot build failed: {error}")
            }
            Self::InvalidSnapshotTar(error) => {
                write!(
                    formatter,
                    "invalid Build Cache snapshot tar archive: {error}"
                )
            }
            Self::InvalidArchivePath { path, reason } => {
                write!(
                    formatter,
                    "invalid snapshot archive path `{path}`: {reason}"
                )
            }
            Self::UnsupportedSchema(version) => {
                write!(
                    formatter,
                    "unsupported Build Cache manifest schema {version}"
                )
            }
            Self::UntrustedKey(key_id) => write!(formatter, "untrusted Build Cache key `{key_id}`"),
            Self::DuplicateTrustedKey(key_id) => {
                write!(
                    formatter,
                    "Build Cache key id `{key_id}` is pinned more than once"
                )
            }
            Self::SignatureEncoding => write!(formatter, "invalid Ed25519 signature encoding"),
            Self::Signature => write!(formatter, "Build Cache manifest signature is invalid"),
            Self::Incompatible { .. } => {
                write!(formatter, "Build Cache snapshot identity is incompatible")
            }
            Self::ArchiveTooLarge(size) => {
                write!(
                    formatter,
                    "Build Cache archive exceeds 16 GiB ({size} bytes)"
                )
            }
            Self::InvalidSnapshotLimits => write!(
                formatter,
                "snapshot byte limits must be nonzero and within the supported archive size"
            ),
            Self::InvalidSnapshotSpool => {
                write!(
                    formatter,
                    "snapshot verification requires an empty private spool"
                )
            }
            Self::InvalidZstdFrame(error) => {
                write!(formatter, "invalid snapshot zstd frame: {error}")
            }
            Self::SnapshotExpansionTooLarge {
                maximum,
                actual_at_least,
            } => write!(
                formatter,
                "snapshot expands beyond configured limit {maximum} bytes (at least {actual_at_least})"
            ),
            Self::TrailingZstdData => write!(
                formatter,
                "snapshot archive must contain exactly one zstd frame with no trailing data"
            ),
            Self::ArchiveSize {
                expected,
                actual_at_least,
            } => write!(
                formatter,
                "Build Cache archive exceeds signed size {expected} bytes (read at least {actual_at_least})"
            ),
            Self::ArchiveDigest {
                expected_size,
                actual_size,
                expected_sha256,
                actual_sha256,
            } => write!(
                formatter,
                "Build Cache archive mismatch: size {actual_size}/{expected_size}, SHA-256 {actual_sha256}/{expected_sha256}"
            ),
            Self::StagingRollback { cause, cleanup } => write!(
                formatter,
                "{cause}; failed to remove incomplete snapshot staging tree: {cleanup}"
            ),
            Self::Activation(error) => {
                write!(formatter, "could not activate Cargo snapshot: {error}")
            }
            Self::ActivationRecovery(error) => {
                write!(
                    formatter,
                    "Cargo snapshot activation needs recovery: {error}"
                )
            }
            Self::Io(error) => write!(formatter, "Build Cache snapshot I/O failed: {error}"),
        }
    }
}

impl std::error::Error for BuildSnapshotError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            Self::StagingRollback { cause, .. } => Some(cause),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ToolchainPin;

    #[test]
    fn snapshot_lock_documents_are_stable_and_separate_dependency_and_toolchain_inputs() {
        let workspaces = vec![
            SnapshotWorkspaceLockEntry {
                organization: "GHF-Studios".to_owned(),
                name: "Vapor-CLI".to_owned(),
                cargo_lock_sha256: "a".repeat(64),
            },
            SnapshotWorkspaceLockEntry {
                organization: "GHF-Studios".to_owned(),
                name: "Vapor".to_owned(),
                cargo_lock_sha256: "b".repeat(64),
            },
        ];
        let first = canonical_snapshot_lock_documents(
            workspaces.clone(),
            &ToolchainPin {
                channel: "stable".to_owned(),
                version: "1.97.0".to_owned(),
                date: "2026-07-09".to_owned(),
            },
            "cargo 1.97.0 (pinned)",
            "x86_64-unknown-linux-gnu",
            "zig-0.16.0-linux-x86_64-sha256-pinned-wrapper-v1",
        )
        .expect("canonical snapshot lock documents");
        let reordered = canonical_snapshot_lock_documents(
            workspaces.into_iter().rev().collect(),
            &ToolchainPin {
                channel: "stable".to_owned(),
                version: "1.97.0".to_owned(),
                date: "2026-07-09".to_owned(),
            },
            "cargo 1.97.0 (pinned)",
            "x86_64-unknown-linux-gnu",
            "zig-0.16.0-linux-x86_64-sha256-pinned-wrapper-v1",
        )
        .expect("canonical snapshot lock documents ignore discovery order");

        assert_eq!(first.vapor_lock, reordered.vapor_lock);
        assert_eq!(first.toolchain_lock, reordered.toolchain_lock);
        assert_eq!(first.vapor_lock_sha256, reordered.vapor_lock_sha256);
        assert_eq!(first.toolchain_lock_sha256, reordered.toolchain_lock_sha256);
    }

    #[test]
    fn snapshot_dependency_lock_and_provider_changes_only_change_their_own_lock() {
        let workspace = SnapshotWorkspaceLockEntry {
            organization: "GHF-Studios".to_owned(),
            name: "Vapor".to_owned(),
            cargo_lock_sha256: "a".repeat(64),
        };
        let rust = ToolchainPin {
            channel: "stable".to_owned(),
            version: "1.97.0".to_owned(),
            date: "2026-07-09".to_owned(),
        };
        let baseline = canonical_snapshot_lock_documents(
            vec![workspace.clone()],
            &rust,
            "cargo 1.97.0 (pinned)",
            "x86_64-unknown-linux-gnu",
            "zig-0.16.0-linux-x86_64-sha256-pinned-wrapper-v1",
        )
        .expect("baseline locks");
        let changed_dependency = canonical_snapshot_lock_documents(
            vec![SnapshotWorkspaceLockEntry {
                cargo_lock_sha256: "c".repeat(64),
                ..workspace.clone()
            }],
            &rust,
            "cargo 1.97.0 (pinned)",
            "x86_64-unknown-linux-gnu",
            "zig-0.16.0-linux-x86_64-sha256-pinned-wrapper-v1",
        )
        .expect("changed dependency lock");
        let changed_provider = canonical_snapshot_lock_documents(
            vec![workspace.clone()],
            &rust,
            "cargo 1.97.0 (pinned)",
            "x86_64-unknown-linux-gnu",
            "zig-0.16.1-linux-x86_64-sha256-next-wrapper-v1",
        )
        .expect("changed toolchain provider");
        let changed_cargo = canonical_snapshot_lock_documents(
            vec![workspace.clone()],
            &rust,
            "cargo 1.97.1 (pinned)",
            "x86_64-unknown-linux-gnu",
            "zig-0.16.0-linux-x86_64-sha256-pinned-wrapper-v1",
        )
        .expect("changed managed Cargo identity");

        assert_ne!(
            baseline.vapor_lock_sha256,
            changed_dependency.vapor_lock_sha256
        );
        assert_eq!(
            baseline.toolchain_lock_sha256,
            changed_dependency.toolchain_lock_sha256
        );
        assert_eq!(
            baseline.vapor_lock_sha256,
            changed_provider.vapor_lock_sha256
        );
        assert_ne!(
            baseline.toolchain_lock_sha256,
            changed_provider.toolchain_lock_sha256
        );
        assert_eq!(baseline.vapor_lock_sha256, changed_cargo.vapor_lock_sha256);
        assert_ne!(
            baseline.toolchain_lock_sha256,
            changed_cargo.toolchain_lock_sha256
        );
    }

    #[test]
    fn local_capture_limits_are_rejected_before_expensive_capture() {
        let valid_index_limits = SnapshotIndexLimits {
            max_index_bytes: 1,
            max_entry_count: 1,
            max_total_file_bytes: 1,
            max_path_bytes: 1,
        };

        assert!(validate_snapshot_capture_limits(&valid_index_limits, 1).is_ok());
        assert!(validate_snapshot_capture_limits(&valid_index_limits, 0).is_err());
        assert!(
            validate_snapshot_capture_limits(
                &SnapshotIndexLimits {
                    max_entry_count: 0,
                    ..valid_index_limits.clone()
                },
                1,
            )
            .is_err()
        );
        assert!(
            validate_snapshot_capture_limits(
                &valid_index_limits,
                MAX_BUILD_SNAPSHOT_ARCHIVE_BYTES + 1,
            )
            .is_err()
        );
    }

    #[test]
    fn local_capture_retention_keeps_current_source_manifest_and_removes_older_candidates() {
        let temp = tempfile::tempdir().expect("candidate directory");
        let directory = temp.path();
        let previous = directory.join("local-1-10.tar.zst");
        let current = directory.join("local-2-10.tar.zst");
        let previous_manifest = directory.join("local-1-10.source-manifest.json");
        let current_manifest = directory.join("local-2-10.source-manifest.json");
        let unrelated = directory.join("notes.tar.zst");
        let partial = directory.join("local-3-10.tar.zst.partial");
        let unrelated_partial = directory.join("notes.tar.zst.partial");
        fs::write(&previous, b"old").expect("old candidate");
        fs::write(&current, b"new").expect("new candidate");
        fs::write(&previous_manifest, b"old manifest").expect("old source manifest");
        fs::write(&current_manifest, b"current manifest").expect("current source manifest");
        fs::write(&unrelated, b"unrelated").expect("unrelated file");
        fs::write(&partial, b"partial").expect("partial candidate");
        fs::write(&unrelated_partial, b"unrelated partial").expect("unrelated partial file");

        retain_only_local_snapshot_candidate(directory, &current, &current_manifest)
            .expect("retire previous candidates");

        assert!(!previous.exists());
        assert!(current.exists());
        assert!(!previous_manifest.exists());
        assert!(current_manifest.exists());
        assert!(unrelated.exists());
        assert!(!partial.exists());
        assert!(unrelated_partial.exists());
    }

    #[test]
    fn snapshot_builder_selects_only_the_recipe_target_matching_its_native_target() {
        let targets = vec![
            "x86_64-pc-windows-gnullvm".to_owned(),
            "x86_64-unknown-linux-gnu".to_owned(),
        ];

        assert_eq!(
            native_snapshot_target(&targets, "x86_64-unknown-linux-gnu")
                .expect("Linux builder has its native recipe target"),
            "x86_64-unknown-linux-gnu"
        );
        assert_eq!(
            native_snapshot_target(&targets, "x86_64-pc-windows-gnullvm")
                .expect("Windows builder has its native recipe target"),
            "x86_64-pc-windows-gnullvm"
        );
    }

    #[test]
    fn snapshot_builder_rejects_a_host_without_a_native_recipe_target() {
        let targets = vec!["x86_64-unknown-linux-gnu".to_owned()];

        assert!(native_snapshot_target(&targets, "x86_64-pc-windows-gnullvm").is_err());
    }

    #[test]
    fn snapshot_inventory_rejects_a_non_native_requested_target() {
        assert!(
            validate_snapshot_inventory_target(
                "x86_64-pc-windows-gnullvm",
                "x86_64-unknown-linux-gnu"
            )
            .is_err()
        );
        assert!(
            validate_snapshot_inventory_target(
                "x86_64-unknown-linux-gnu",
                "x86_64-unknown-linux-gnu"
            )
            .is_ok()
        );
    }

    #[test]
    fn local_candidate_directory_is_derived_from_user_data_and_validated_identity() {
        let user_data = Path::new("/vapor-data");
        assert_eq!(
            local_snapshot_candidate_directory(
                user_data,
                "x86_64-unknown-linux-gnu",
                "x86_64-unknown-linux-gnu",
            )
            .expect("canonical local candidate directory"),
            user_data
                .join("cache/build-snapshots/candidates/local")
                .join("x86_64-unknown-linux-gnu")
                .join("x86_64-unknown-linux-gnu")
        );
        assert!(local_snapshot_candidate_directory(user_data, "../escape", "target").is_err());
        assert!(local_snapshot_candidate_directory(user_data, "host", "../escape").is_err());
    }

    #[test]
    fn snapshot_baseline_requires_the_declared_os_and_abi_identity() {
        let baseline = SnapshotHostBaseline {
            target_triple: "x86_64-unknown-linux-gnu".to_owned(),
            builder_os: "ubuntu".to_owned(),
            builder_os_version: "22.04".to_owned(),
            abi: "glibc".to_owned(),
            abi_version: "2.35".to_owned(),
            native_provider_identity:
                crate::cross_target_toolchain::LINUX_SNAPSHOT_PROVIDER_IDENTITY.to_owned(),
        };
        let matching = SnapshotHostIdentity {
            os: "ubuntu".to_owned(),
            os_version: "22.04".to_owned(),
            abi: "glibc".to_owned(),
            abi_version: "2.35".to_owned(),
        };
        assert!(validate_snapshot_host_identity(&baseline, &matching).is_ok());

        for incompatible in [
            SnapshotHostIdentity {
                os: "arch".to_owned(),
                ..matching.clone()
            },
            SnapshotHostIdentity {
                os_version: "24.04".to_owned(),
                ..matching.clone()
            },
            SnapshotHostIdentity {
                abi_version: "2.44".to_owned(),
                ..matching.clone()
            },
            SnapshotHostIdentity {
                abi: "musl".to_owned(),
                ..matching.clone()
            },
        ] {
            assert!(validate_snapshot_host_identity(&baseline, &incompatible).is_err());
        }
    }

    #[test]
    fn snapshot_environment_digest_is_canonical_and_target_specific() {
        let linux = SnapshotHostBaseline {
            target_triple: "x86_64-unknown-linux-gnu".to_owned(),
            builder_os: "ubuntu".to_owned(),
            builder_os_version: "22.04".to_owned(),
            abi: "glibc".to_owned(),
            abi_version: "2.35".to_owned(),
            native_provider_identity:
                crate::cross_target_toolchain::LINUX_SNAPSHOT_PROVIDER_IDENTITY.to_owned(),
        };
        let same_linux = linux.clone();
        let windows = SnapshotHostBaseline {
            target_triple: "x86_64-pc-windows-gnullvm".to_owned(),
            builder_os: "windows".to_owned(),
            builder_os_version: "10".to_owned(),
            abi: "msvc".to_owned(),
            abi_version: "ucrt".to_owned(),
            native_provider_identity: "test-windows-provider".to_owned(),
        };

        let first = snapshot_baseline_digest(&linux).expect("canonical Linux baseline digest");
        let second = snapshot_baseline_digest(&same_linux).expect("repeat digest");
        let other = snapshot_baseline_digest(&windows).expect("Windows baseline digest");
        assert_eq!(first, second);
        assert_ne!(first, other);
        assert_eq!(first.len(), SHA256_HEX_LENGTH);
    }

    #[test]
    fn snapshot_environment_resolver_binds_digest_to_the_measured_host() {
        let baseline = SnapshotHostBaseline {
            target_triple: "x86_64-unknown-linux-gnu".to_owned(),
            builder_os: "ubuntu".to_owned(),
            builder_os_version: "22.04".to_owned(),
            abi: "glibc".to_owned(),
            abi_version: "2.35".to_owned(),
            native_provider_identity:
                crate::cross_target_toolchain::LINUX_SNAPSHOT_PROVIDER_IDENTITY.to_owned(),
        };
        let identity = SnapshotHostIdentity {
            os: "ubuntu".to_owned(),
            os_version: "22.04".to_owned(),
            abi: "glibc".to_owned(),
            abi_version: "2.35".to_owned(),
        };
        let resolved = resolve_snapshot_environment_digest(
            std::slice::from_ref(&baseline),
            &baseline.target_triple,
            &identity,
        )
        .expect("matching measured builder identity");
        assert_eq!(
            resolved,
            snapshot_baseline_digest(&baseline).expect("baseline digest")
        );

        let mut different_provider = baseline.clone();
        different_provider.native_provider_identity = "zig-different-archive".to_owned();
        assert_eq!(
            snapshot_baseline_digest(&baseline).expect("pinned provider digest"),
            snapshot_baseline_digest(&different_provider).expect("environment excludes provider")
        );
        assert!(
            resolve_snapshot_environment_digest(
                std::slice::from_ref(&different_provider),
                &different_provider.target_triple,
                &identity,
            )
            .is_err()
        );

        let unsupported = SnapshotHostIdentity {
            os: "arch".to_owned(),
            ..identity
        };
        assert!(
            resolve_snapshot_environment_digest(
                std::slice::from_ref(&baseline),
                &baseline.target_triple,
                &unsupported,
            )
            .is_err()
        );
    }

    #[test]
    fn glibc_identity_parser_reads_the_embedded_release_version() {
        assert_eq!(
            parse_glibc_release_version(b"GNU C Library stable release version 2.35.\0"),
            Some("2.35".to_owned())
        );
        assert_eq!(
            parse_glibc_release_version(b"not a GNU libc version string"),
            None
        );
    }

    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    #[test]
    fn live_snapshot_host_identity_reads_the_mapped_libc_without_external_tools() {
        let identity = inspect_snapshot_host_identity().expect("live Linux host identity");
        assert!(!identity.os.is_empty());
        assert!(!identity.os_version.is_empty());
        assert_eq!(identity.abi, "glibc");
        assert!(identity.abi_version.split('.').count() >= 2);
    }

    #[test]
    fn snapshot_recipe_may_build_a_target_without_declaring_snapshot_eligibility() {
        let recipe = SnapshotCaptureRecipeDocument {
            schema: SNAPSHOT_RECIPE_SCHEMA,
            source_container_repository_id: "GHF-Studios/Vapor-Client".to_owned(),
            workspace_paths: vec!["Vapor".to_owned()],
            profiles: vec![SnapshotBuildProfile::Debug, SnapshotBuildProfile::Release],
            runtime_targets: vec!["x86_64-pc-windows-gnullvm".to_owned()],
            snapshot_baselines: vec![],
            build_operation: "vapor-managed-registered-workspace-build".to_owned(),
            target_policy: "recipe-declared-native-target-per-host".to_owned(),
            root_policy: "registered-workspace-projects-only".to_owned(),
            environment_policy: "vapor-managed-rust-and-native-provider-v1".to_owned(),
            output_layout: "cargo-target-roots-v1".to_owned(),
        };

        assert!(validate_snapshot_recipe(&mut recipe.clone()).is_ok());
        assert!(
            snapshot_baseline_for_target(&recipe.snapshot_baselines, "x86_64-pc-windows-gnullvm")
                .is_err()
        );
    }

    #[test]
    fn snapshot_source_manifest_is_canonical_and_dirty_trees_are_ineligible() {
        let commit_a = "a".repeat(40);
        let commit_b = "b".repeat(40);
        let workspace = |path: &str, commit: &str| SnapshotSourcePin {
            repository_id: format!("ghf-studios/{}", path.to_ascii_lowercase()),
            path: path.to_owned(),
            gitlink_commit: Some(commit.to_owned()),
            commit: commit.to_owned(),
            clean: true,
        };
        let container = SnapshotSourcePin {
            repository_id: "GHF-Studios/Vapor-Client".to_owned(),
            path: ".".to_owned(),
            gitlink_commit: None,
            commit: commit_a.clone(),
            clean: true,
        };
        let first = canonical_snapshot_source_manifest(SnapshotSourceManifestDocument {
            schema: 1,
            container: container.clone(),
            workspaces: vec![
                workspace("Vapor-CLI", &commit_b),
                workspace("Vapor", &commit_a),
            ],
        })
        .expect("canonical source provenance");
        let reordered = canonical_snapshot_source_manifest(SnapshotSourceManifestDocument {
            schema: 1,
            container,
            workspaces: vec![
                workspace("Vapor", &commit_a),
                workspace("Vapor-CLI", &commit_b),
            ],
        })
        .expect("same sorted source provenance");
        assert_eq!(first.sha256, reordered.sha256);
        assert!(first.source_clean);

        let mut dirty = serde_json::from_slice::<SnapshotSourceManifestDocument>(&first.manifest)
            .expect("source manifest roundtrip");
        dirty.workspaces[0].clean = false;
        let dirty = canonical_snapshot_source_manifest(dirty).expect("diagnostic dirty manifest");
        assert!(!dirty.source_clean);
        assert_ne!(first.sha256, dirty.sha256);
        assert!(ensure_snapshot_source_manifest_stable(&first, &reordered).is_ok());
        assert!(ensure_snapshot_source_manifest_stable(&first, &dirty).is_err());
    }

    #[test]
    fn snapshot_source_manifest_rejects_a_submodule_that_disagrees_with_its_gitlink() {
        let error = canonical_snapshot_source_manifest(SnapshotSourceManifestDocument {
            schema: 1,
            container: SnapshotSourcePin {
                repository_id: "GHF-Studios/Vapor-Client".to_owned(),
                path: ".".to_owned(),
                gitlink_commit: None,
                commit: "a".repeat(40),
                clean: true,
            },
            workspaces: vec![SnapshotSourcePin {
                repository_id: "ghf-studios/vapor".to_owned(),
                path: "Vapor".to_owned(),
                gitlink_commit: Some("b".repeat(40)),
                commit: "c".repeat(40),
                clean: true,
            }],
        })
        .expect_err("mismatched parent and child pins");
        assert!(matches!(error, BuildSnapshotError::InvalidSnapshotIndex(_)));
    }

    #[test]
    fn snapshot_gitlink_parser_requires_one_exact_submodule_record() {
        let commit = "a".repeat(40);
        let valid = format!("160000 commit {commit}\tVapor\0");
        assert_eq!(
            parse_snapshot_gitlink_record(valid.as_bytes(), "Vapor").expect("valid gitlink"),
            commit
        );
        assert!(parse_snapshot_gitlink_record(valid.as_bytes(), "Vapor-CLI").is_err());
        assert!(parse_snapshot_gitlink_record(b"100644 blob data\tVapor\0", "Vapor").is_err());
        assert!(parse_snapshot_gitlink_record(b"", "Vapor").is_err());
    }

    #[test]
    fn snapshot_recipe_digest_excludes_native_provider_and_host_abi_inputs() {
        let recipe = SnapshotCaptureRecipeDocument {
            schema: SNAPSHOT_RECIPE_SCHEMA,
            source_container_repository_id: "GHF-Studios/Vapor-Client".to_owned(),
            workspace_paths: vec!["Vapor".to_owned()],
            profiles: vec![SnapshotBuildProfile::Debug, SnapshotBuildProfile::Release],
            runtime_targets: vec!["x86_64-unknown-linux-gnu".to_owned()],
            snapshot_baselines: vec![SnapshotHostBaseline {
                target_triple: "x86_64-unknown-linux-gnu".to_owned(),
                builder_os: "ubuntu".to_owned(),
                builder_os_version: "22.04".to_owned(),
                abi: "glibc".to_owned(),
                abi_version: "2.35".to_owned(),
                native_provider_identity: "zig-pinned-v1".to_owned(),
            }],
            build_operation: "vapor-managed-registered-workspace-build".to_owned(),
            target_policy: "recipe-declared-native-target-per-host".to_owned(),
            root_policy: "registered-workspace-projects-only".to_owned(),
            environment_policy: "vapor-managed-rust-and-native-provider-v1".to_owned(),
            output_layout: "cargo-target-roots-v1".to_owned(),
        };
        let mut changed_environment = recipe.clone();
        changed_environment.snapshot_baselines[0].builder_os_version = "24.04".to_owned();
        changed_environment.snapshot_baselines[0].native_provider_identity =
            "zig-next-v2".to_owned();

        assert_eq!(
            snapshot_recipe_digest(&recipe).expect("recipe digest"),
            snapshot_recipe_digest(&changed_environment).expect("same build recipe")
        );
        assert_ne!(
            snapshot_baseline_digest(&recipe.snapshot_baselines[0]).expect("baseline environment"),
            snapshot_baseline_digest(&changed_environment.snapshot_baselines[0])
                .expect("changed environment"),
        );
    }

    #[test]
    fn client_snapshot_recipe_declares_both_shared_profiles_and_managed_builds() {
        let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let client_root = manifest_dir
            .ancestors()
            .nth(3)
            .expect("Vapor-Client checkout root");
        let source = fs::read_to_string(client_root.join(SNAPSHOT_RECIPE_FILE))
            .expect("checked-in Vapor Client snapshot recipe");
        let mut recipe: SnapshotCaptureRecipeDocument =
            toml::from_str(&source).expect("well-formed snapshot recipe");

        validate_snapshot_recipe(&mut recipe).expect("supported shared bootstrap recipe");

        assert_eq!(
            recipe.profiles,
            [SnapshotBuildProfile::Debug, SnapshotBuildProfile::Release]
        );
        assert_eq!(recipe.workspace_paths.len(), 7);
        assert_eq!(
            recipe.runtime_targets,
            ["x86_64-pc-windows-gnullvm", "x86_64-unknown-linux-gnu",]
        );
        assert_eq!(recipe.snapshot_baselines.len(), 1);
        assert_eq!(
            recipe.snapshot_baselines[0].target_triple,
            "x86_64-unknown-linux-gnu"
        );
        assert_eq!(recipe.snapshot_baselines[0].builder_os, "ubuntu");
        assert_eq!(recipe.snapshot_baselines[0].builder_os_version, "22.04");
        assert_eq!(recipe.snapshot_baselines[0].abi, "glibc");
        assert_eq!(recipe.snapshot_baselines[0].abi_version, "2.35");
        assert_eq!(
            recipe.workspace_paths,
            [
                "Vapor",
                "Vapor-CLI",
                "Vapor-Examples",
                "Vapor-GUI",
                "Vapor-Installer",
                "Vapor-Steam-Entrypoint",
                "Vapor-Studio",
            ]
        );
    }

    #[test]
    fn snapshot_recipe_rejects_a_profile_gap_or_unmanaged_command() {
        let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let client_root = manifest_dir
            .ancestors()
            .nth(3)
            .expect("Vapor-Client checkout root");
        let source = fs::read_to_string(client_root.join(SNAPSHOT_RECIPE_FILE))
            .expect("checked-in Vapor Client snapshot recipe");
        let recipe: SnapshotCaptureRecipeDocument =
            toml::from_str(&source).expect("well-formed snapshot recipe");

        let mut missing_release = recipe.clone();
        missing_release
            .profiles
            .retain(|profile| *profile != SnapshotBuildProfile::Release);
        assert!(validate_snapshot_recipe(&mut missing_release).is_err());

        let mut raw_cargo = recipe.clone();
        raw_cargo.build_operation = "cargo build".to_owned();
        assert!(validate_snapshot_recipe(&mut raw_cargo).is_err());

        let mut active_workspace_build = recipe;
        active_workspace_build.build_operation = "root build".to_owned();
        assert!(validate_snapshot_recipe(&mut active_workspace_build).is_err());
    }

    #[test]
    fn snapshot_scope_uses_the_recipe_even_when_local_view_ignores_workspace() {
        let temp = tempfile::tempdir().expect("temporary registered Superworkspace");
        let superworkspace = temp.path();
        let container = superworkspace.join("sources/Vapor-Client");
        let workspace = container.join("Vapor");
        fs::create_dir_all(&workspace).expect("declared Vapor workspace");
        fs::write(
            superworkspace.join("Superworkspace.vapor.toml"),
            "schema = 1\n\n[superworkspace]\n",
        )
        .expect("Superworkspace marker");
        fs::write(superworkspace.join(".vaporignore"), "Vapor-Client/Vapor\n")
            .expect("local-only ignore rule");
        fs::write(
            container.join(".gitmodules"),
            r#"[submodule "Vapor"]
path = Vapor
url = https://example.invalid/Vapor.git
"#,
        )
        .expect("declared source topology");
        fs::write(
            container.join(SNAPSHOT_RECIPE_FILE),
            r#"schema = 1
source_container_repository_id = "GHF-Studios/Vapor-Client"
workspace_paths = ["Vapor"]
profiles = ["debug", "release"]
runtime_targets = ["x86_64-unknown-linux-gnu"]
snapshot_baselines = []
build_operation = "vapor-managed-registered-workspace-build"
target_policy = "recipe-declared-native-target-per-host"
root_policy = "registered-workspace-projects-only"
environment_policy = "vapor-managed-rust-and-native-provider-v1"
output_layout = "cargo-target-roots-v1"
"#,
        )
        .expect("versioned snapshot recipe");
        fs::write(
            workspace.join("Workspace.vapor.toml"),
            r#"schema = 1

[workspace]
name = "vapor"
organization = "ghf-studios"
version = "0.5.0"
repository = "https://example.invalid/vapor"

[toolchain]
channel = "stable"
version = "1.97.0"
date = "2026-07-09"

[[project]]
name = "vapor"
path = "."
"#,
        )
        .expect("declared Vapor workspace manifest");
        fs::write(
            workspace.join("Cargo.toml"),
            r#"[package]
name = "vapor"
version = "0.5.0"
"#,
        )
        .expect("Cargo project manifest");

        let context = resolve_snapshot_capture_context_from_roots(superworkspace, &workspace)
            .expect("explicit candidate scope ignores only the generic view's filter");

        assert_eq!(context.source_container_root(), container.as_path());
        assert_eq!(
            context.workspace_roots().collect::<Vec<_>>(),
            vec![workspace.as_path()]
        );
        assert_eq!(
            context.profiles().collect::<Vec<_>>(),
            vec!["debug", "release"]
        );
        assert_eq!(context.recipe_sha256().len(), 64);
        assert_eq!(
            context.runtime_targets().collect::<Vec<_>>(),
            ["x86_64-unknown-linux-gnu"]
        );
        assert_eq!(
            registered_snapshot_roots(&context).expect("registered roots"),
            vec![context.workspaces[0].projects[0].cargo_target_id.clone()]
        );
    }
    use crate::VaporWorkspace;
    use ring::signature::{Ed25519KeyPair, KeyPair};
    use std::io::{Cursor, Read};

    #[test]
    fn snapshot_frame_compression_round_trips_without_panicking_on_io_errors() {
        let input = b"one-time developer bootstrap snapshot".repeat(4096);
        let mut compressed = Vec::new();

        compress_snapshot_frame(Cursor::new(&input), &mut compressed)
            .expect("snapshot frame compression");

        let mut decoder = ruzstd::decoding::StreamingDecoder::new(Cursor::new(compressed))
            .expect("compressed snapshot frame");
        let mut decoded = Vec::new();
        decoder
            .read_to_end(&mut decoded)
            .expect("decode snapshot frame");
        assert_eq!(decoded, input);
    }

    #[test]
    fn snapshot_frame_compression_reports_source_errors_instead_of_panicking() {
        struct FailedReader;
        impl Read for FailedReader {
            fn read(&mut self, _buffer: &mut [u8]) -> io::Result<usize> {
                Err(io::Error::new(
                    io::ErrorKind::Other,
                    "injected source failure",
                ))
            }
        }

        let error = compress_snapshot_frame(FailedReader, Vec::new())
            .expect_err("source errors must be returned to the capture owner");
        assert!(matches!(error, BuildSnapshotError::Io(_)));
    }

    #[test]
    fn snapshot_frame_compression_reports_partial_sink_errors_instead_of_panicking() {
        struct PartialThenFailedWriter(bool);
        impl Write for PartialThenFailedWriter {
            fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
                if self.0 {
                    return Err(io::Error::new(
                        io::ErrorKind::Other,
                        "injected sink failure after partial write",
                    ));
                }
                self.0 = true;
                Ok(buffer.len().min(1))
            }

            fn flush(&mut self) -> io::Result<()> {
                Err(io::Error::new(
                    io::ErrorKind::Other,
                    "injected sink failure",
                ))
            }
        }

        let error =
            compress_snapshot_frame(Cursor::new(b"snapshot"), PartialThenFailedWriter(false))
                .expect_err("sink errors must be returned so the partial candidate is discarded");
        assert!(matches!(error, BuildSnapshotError::Io(_)));
    }

    #[test]
    fn snapshot_frame_compression_stops_reading_after_sink_failure() {
        struct CountingReader {
            remaining: usize,
            bytes_read: Arc<std::sync::atomic::AtomicUsize>,
        }

        impl Read for CountingReader {
            fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
                let count = buffer.len().min(self.remaining);
                buffer[..count].fill(0x5a);
                self.remaining -= count;
                self.bytes_read.fetch_add(count, Ordering::Relaxed);
                Ok(count)
            }
        }

        struct FailedWriter;
        impl Write for FailedWriter {
            fn write(&mut self, _buffer: &[u8]) -> io::Result<usize> {
                Err(io::Error::other("injected destination failure"))
            }

            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        let source_size = 8 * 1024 * 1024;
        let bytes_read = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let error = compress_snapshot_frame(
            CountingReader {
                remaining: source_size,
                bytes_read: Arc::clone(&bytes_read),
            },
            FailedWriter,
        )
        .expect_err("destination failure must be reported");

        assert!(matches!(error, BuildSnapshotError::Io(_)));
        assert!(
            bytes_read.load(Ordering::Relaxed) < source_size,
            "compression kept reading the source after the destination failed"
        );
    }

    #[test]
    fn local_snapshot_archive_is_deterministic_bounded_and_matches_the_signed_index_contract() {
        let temp = tempfile::tempdir().expect("temporary snapshot User Data");
        let user_data = temp.path().join("user-data");
        let host = "x86_64-unknown-linux-gnu";
        let target = host;
        let root = crate::cargo::core_cargo_target_dir(&user_data, host, target)
            .expect("canonical core snapshot root");
        let long_component = "cargo-artifact-path-component-that-exercises-the-pax-path-record-0123456789-0123456789-0123456789";
        let nested = root.join("debug").join(long_component);
        fs::create_dir_all(&nested).expect("Cargo artifact directory");
        let artifact = nested.join("vapor-artifact");
        fs::write(&artifact, b"deterministic snapshot payload").expect("Cargo artifact file");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&artifact, fs::Permissions::from_mode(0o755))
                .expect("executable Cargo artifact");
        }

        let limits = SnapshotIndexLimits {
            max_index_bytes: 64 * 1024,
            max_entry_count: 64,
            max_total_file_bytes: 1024,
            max_path_bytes: 512,
        };
        let lock =
            crate::cargo::lock_cargo_snapshot_host(&user_data, host).expect("exclusive host lock");
        let inventory = inspect_local_snapshot_inventory_for_projects(
            &[],
            &[],
            true,
            &user_data,
            lock,
            host,
            target,
            "test-builder-environment".to_owned(),
            &limits,
        )
        .expect("complete local inventory");

        let mut first = Vec::new();
        let report = inventory
            .write_compressed_archive(&mut first, 1024 * 1024)
            .expect("bounded deterministic archive");
        let mut second = Vec::new();
        let second_report = inventory
            .write_compressed_archive(&mut second, 1024 * 1024)
            .expect("repeat archive");

        assert_eq!(first, second);
        assert_eq!(report, second_report);
        assert_eq!(report.compressed_size, first.len() as u64);
        assert_eq!(report.archive_sha256, sha256_hex(&first));
        assert!(report.expanded_tar_size > report.compressed_size);

        let (manifest_bytes, signature, trusted_keys, compatibility) =
            signed_archive_fixture(first.clone());
        let manifest = verify_manifest(&manifest_bytes, &signature, &trusted_keys, &compatibility)
            .expect("fixture signature for generated candidate bytes");
        let verified_archive = verify_snapshot_archive(
            Cursor::new(first),
            tempfile::NamedTempFile::new().expect("private archive spool"),
            &manifest,
        )
        .expect("generated archive digest matches the signed fixture manifest");
        let frame = verified_archive
            .open_zstd_frame(SnapshotArchiveLimits {
                max_decompressed_bytes: report.expanded_tar_size,
                max_zstd_window_bytes: 131_072,
            })
            .expect("generated archive has a bounded zstd frame");
        let parsed = validate_snapshot_tar(frame, &manifest, &["core".to_owned()], &limits)
            .expect("generated tar matches its complete schema-v2 index");
        assert_eq!(
            parsed.total_file_bytes(),
            b"deterministic snapshot payload".len() as u64
        );

        let mut over_limit = Vec::new();
        let error = inventory
            .write_compressed_archive(&mut over_limit, report.compressed_size - 1)
            .expect_err("a too-small compressed-byte ceiling rejects the candidate");
        assert!(matches!(error, BuildSnapshotError::ArchiveTooLarge(_)));
    }

    #[test]
    fn local_snapshot_inventory_is_derived_from_workspace_and_user_data_roots() {
        let temp = tempfile::tempdir().expect("temporary snapshot workspace");
        let source_root = temp.path().join("sources/vapor");
        fs::create_dir_all(&source_root).expect("workspace root");
        fs::write(
            source_root.join("Workspace.vapor.toml"),
            "schema = 1\n\n[workspace]\nname = \"vapor\"\norganization = \"ghf-studios\"\nversion = \"0.5.0\"\nrepository = \"https://example.invalid/vapor\"\n\n[toolchain]\nchannel = \"stable\"\nversion = \"1.97.0\"\ndate = \"2026-07-09\"\n\n[[project]]\nname = \"vapor\"\npath = \".\"\n",
        )
        .expect("workspace declaration");
        fs::write(
            source_root.join("Cargo.toml"),
            "[package]\nname = \"vapor\"\nversion = \"0.5.0\"\n",
        )
        .expect("project manifest");
        let workspace = VaporWorkspace::load(&source_root).expect("declared Vapor workspace");
        let user_data = temp.path().join("user-data");
        let host = "x86_64-unknown-linux-gnu";
        let target = host;
        let core = crate::cargo::core_cargo_target_dir(&user_data, host, target)
            .expect("canonical core cache path");
        let project = crate::cargo::workspace_cargo_target_dir(
            &user_data,
            host,
            target,
            &workspace.projects[0].cargo_target_id,
        )
        .expect("canonical project cache path");
        fs::create_dir_all(core.join("deps")).expect("core target files");
        fs::write(core.join("deps/libcore.rmeta"), b"core-artifact").expect("core artifact");
        fs::create_dir_all(project.join("debug")).expect("project target files");
        fs::write(project.join("debug/vapor"), b"project-artifact").expect("project artifact");

        let limits = SnapshotIndexLimits {
            max_index_bytes: 64 * 1024,
            max_entry_count: 100,
            max_total_file_bytes: 1024,
            max_path_bytes: 512,
        };
        let host_lock = crate::cargo::lock_cargo_snapshot_host(&user_data, host)
            .expect("exclusive snapshot host lock");
        let inventory = inspect_local_snapshot_inventory(
            &workspace, &user_data, host_lock, host, target, &limits,
        )
        .expect("complete canonical target roots");
        assert_eq!(
            inventory.builder_environment_digest().len(),
            SHA256_HEX_LENGTH
        );
        let document: serde_json::Value =
            serde_json::from_slice(inventory.index_bytes()).expect("canonical inventory JSON");

        assert_eq!(
            inventory.roots(),
            &[
                "core".to_owned(),
                workspace.projects[0].cargo_target_id.clone(),
            ]
        );
        assert_eq!(inventory.total_file_bytes(), 29);
        let paths: Vec<_> = document["entries"]
            .as_array()
            .expect("inventory entries")
            .iter()
            .map(|entry| entry["path"].as_str().expect("entry path"))
            .collect();
        assert!(paths.windows(2).all(|pair| pair[0] < pair[1]));
    }

    #[cfg(unix)]
    #[test]
    fn local_snapshot_inventory_rejects_symlinked_target_entries() {
        let temp = tempfile::tempdir().expect("temporary snapshot workspace");
        let source_root = temp.path().join("sources/vapor");
        fs::create_dir_all(&source_root).expect("workspace root");
        fs::write(
            source_root.join("Workspace.vapor.toml"),
            "schema = 1\n\n[workspace]\nname = \"vapor\"\norganization = \"ghf-studios\"\nversion = \"0.5.0\"\nrepository = \"https://example.invalid/vapor\"\n\n[toolchain]\nchannel = \"stable\"\nversion = \"1.97.0\"\ndate = \"2026-07-09\"\n\n[[project]]\nname = \"vapor\"\npath = \".\"\n",
        )
        .expect("workspace declaration");
        fs::write(
            source_root.join("Cargo.toml"),
            "[package]\nname = \"vapor\"\nversion = \"0.5.0\"\n",
        )
        .expect("project manifest");
        let workspace = VaporWorkspace::load(&source_root).expect("declared Vapor workspace");
        let user_data = temp.path().join("user-data");
        let host = "x86_64-unknown-linux-gnu";
        let target = host;
        let core = crate::cargo::core_cargo_target_dir(&user_data, host, target)
            .expect("canonical core cache path");
        let project = crate::cargo::workspace_cargo_target_dir(
            &user_data,
            host,
            target,
            &workspace.projects[0].cargo_target_id,
        )
        .expect("canonical project cache path");
        fs::create_dir_all(&core).expect("core target root");
        fs::create_dir_all(project.join("debug")).expect("project target files");
        let outside = temp.path().join("outside");
        fs::write(&outside, b"must not be followed").expect("outside file");
        std::os::unix::fs::symlink(outside, project.join("debug/linked")).expect("target symlink");

        let limits = SnapshotIndexLimits {
            max_index_bytes: 64 * 1024,
            max_entry_count: 100,
            max_total_file_bytes: 1024,
            max_path_bytes: 512,
        };
        let host_lock = crate::cargo::lock_cargo_snapshot_host(&user_data, host)
            .expect("exclusive snapshot host lock");
        let error = inspect_local_snapshot_inventory(
            &workspace, &user_data, host_lock, host, target, &limits,
        )
        .expect_err("snapshot inventory must reject symlinks");

        assert!(matches!(error, BuildSnapshotError::InvalidSnapshotIndex(_)));
    }

    #[cfg(unix)]
    #[test]
    fn local_snapshot_archive_rejects_directory_replaced_by_symlink() {
        let temp = tempfile::tempdir().expect("temporary snapshot workspace");
        let source_root = temp.path().join("sources/vapor");
        fs::create_dir_all(&source_root).expect("workspace root");
        fs::write(
            source_root.join("Workspace.vapor.toml"),
            "schema = 1\n\n[workspace]\nname = \"vapor\"\norganization = \"ghf-studios\"\nversion = \"0.5.0\"\nrepository = \"https://example.invalid/vapor\"\n\n[toolchain]\nchannel = \"stable\"\nversion = \"1.97.0\"\ndate = \"2026-07-09\"\n\n[[project]]\nname = \"vapor\"\npath = \".\"\n",
        )
        .expect("workspace declaration");
        fs::write(
            source_root.join("Cargo.toml"),
            "[package]\nname = \"vapor\"\nversion = \"0.5.0\"\n",
        )
        .expect("project manifest");
        let workspace = VaporWorkspace::load(&source_root).expect("declared workspace");
        let user_data = temp.path().join("user-data");
        let host = "x86_64-unknown-linux-gnu";
        let target = host;
        let core = crate::cargo::core_cargo_target_dir(&user_data, host, target)
            .expect("canonical core cache path");
        let project = crate::cargo::workspace_cargo_target_dir(
            &user_data,
            host,
            target,
            &workspace.projects[0].cargo_target_id,
        )
        .expect("canonical project cache path");
        fs::create_dir_all(core).expect("core target root");
        fs::create_dir_all(project.join("debug")).expect("project target directory");

        let limits = SnapshotIndexLimits {
            max_index_bytes: 64 * 1024,
            max_entry_count: 100,
            max_total_file_bytes: 1024,
            max_path_bytes: 512,
        };
        let host_lock = crate::cargo::lock_cargo_snapshot_host(&user_data, host)
            .expect("exclusive snapshot host lock");
        let inventory = inspect_local_snapshot_inventory(
            &workspace, &user_data, host_lock, host, target, &limits,
        )
        .expect("complete canonical target roots");

        let replaced_directory = project.join("debug");
        fs::remove_dir(&replaced_directory).expect("remove inventoried empty directory");
        let outside = temp.path().join("outside");
        fs::create_dir(&outside).expect("outside directory");
        std::os::unix::fs::symlink(&outside, &replaced_directory)
            .expect("replace target directory with symlink");

        let error = inventory
            .write_compressed_archive(&mut Vec::new(), 1024 * 1024)
            .expect_err("archive capture must reject a directory replaced by a symlink");
        assert!(matches!(error, BuildSnapshotError::InvalidSnapshotIndex(_)));
    }

    #[test]
    fn local_snapshot_inventory_rejects_a_lock_for_another_host() {
        let temp = tempfile::tempdir().expect("temporary snapshot workspace");
        let source_root = temp.path().join("sources/vapor");
        fs::create_dir_all(&source_root).expect("workspace root");
        fs::write(
            source_root.join("Workspace.vapor.toml"),
            "schema = 1\n\n[workspace]\nname = \"vapor\"\norganization = \"ghf-studios\"\nversion = \"0.5.0\"\nrepository = \"https://example.invalid/vapor\"\n\n[toolchain]\nchannel = \"stable\"\nversion = \"1.97.0\"\ndate = \"2026-07-09\"\n\n[[project]]\nname = \"vapor\"\npath = \".\"\n",
        )
        .expect("workspace declaration");
        fs::write(
            source_root.join("Cargo.toml"),
            "[package]\nname = \"vapor\"\nversion = \"0.5.0\"\n",
        )
        .expect("project manifest");
        let workspace = VaporWorkspace::load(&source_root).expect("declared Vapor workspace");
        let user_data = temp.path().join("user-data");
        let host = "x86_64-unknown-linux-gnu";
        let target = host;
        let core = crate::cargo::core_cargo_target_dir(&user_data, host, target)
            .expect("canonical core cache path");
        let project = crate::cargo::workspace_cargo_target_dir(
            &user_data,
            host,
            target,
            &workspace.projects[0].cargo_target_id,
        )
        .expect("canonical project cache path");
        fs::create_dir_all(core).expect("core target root");
        fs::create_dir_all(project).expect("project target root");
        let limits = SnapshotIndexLimits {
            max_index_bytes: 64 * 1024,
            max_entry_count: 100,
            max_total_file_bytes: 1024,
            max_path_bytes: 512,
        };
        let wrong_host_lock =
            crate::cargo::lock_cargo_snapshot_host(&user_data, "aarch64-unknown-linux-gnu")
                .expect("lock for another compiler host");
        let error = inspect_local_snapshot_inventory(
            &workspace,
            &user_data,
            wrong_host_lock,
            host,
            target,
            &limits,
        )
        .expect_err("inventory must reject a lock for another host");

        assert!(matches!(error, BuildSnapshotError::InvalidSnapshotIndex(_)));
    }

    fn manifest() -> BuildSnapshotManifest {
        BuildSnapshotManifest {
            schema_version: 2,
            key_id: "build-cache-test-2026".to_owned(),
            vapor_version: "0.5.0-pre-alpha-0.1.2".to_owned(),
            vapor_lock_sha256: "1".repeat(64),
            toolchain_lock_sha256: "2".repeat(64),
            build_host_triple: "x86_64-unknown-linux-gnu".to_owned(),
            target_triple: "x86_64-unknown-linux-gnu".to_owned(),
            build_recipe_sha256: "3".repeat(64),
            builder_environment_digest: "4".repeat(64),
            source_manifest_sha256: "5".repeat(64),
            archive_sha256: "6".repeat(64),
            archive_size: 123,
            created_at_utc: "2026-11-29T00:00:00Z".to_owned(),
        }
    }

    fn expected(manifest: &BuildSnapshotManifest) -> SnapshotCompatibility {
        SnapshotCompatibility {
            vapor_lock_sha256: manifest.vapor_lock_sha256.clone(),
            toolchain_lock_sha256: manifest.toolchain_lock_sha256.clone(),
            build_host_triple: manifest.build_host_triple.clone(),
            target_triple: manifest.target_triple.clone(),
            build_recipe_sha256: manifest.build_recipe_sha256.clone(),
            builder_environment_digest: manifest.builder_environment_digest.clone(),
        }
    }

    #[test]
    fn rolling_release_version_is_signed_provenance_not_snapshot_compatibility() {
        let first_release = manifest();
        let mut later_release = first_release.clone();
        later_release.vapor_version = "0.5.0-pre-alpha-0.2.0".to_owned();

        assert_ne!(first_release.vapor_version, later_release.vapor_version);
        assert_eq!(expected(&first_release), expected(&later_release));
    }

    fn signed_fixture() -> (
        Vec<u8>,
        String,
        Vec<u8>,
        Vec<BuildCachePublicKey>,
        SnapshotCompatibility,
    ) {
        let seed = [17_u8; 32];
        let key = Ed25519KeyPair::from_seed_unchecked(&seed).expect("fixture key");
        let archive = b"verified snapshot fixture".to_vec();
        let mut manifest = manifest();
        manifest.archive_size = archive.len() as u64;
        manifest.archive_sha256 = sha256_hex(&archive);
        let bytes = serde_json::to_vec(&manifest).expect("serialize fixture manifest");
        let signature = encode_hex(key.sign(&bytes).as_ref());
        let public_key = BuildCachePublicKey {
            key_id: manifest.key_id.clone(),
            public_key: key.public_key().as_ref().try_into().expect("32-byte key"),
        };
        (
            bytes,
            signature,
            archive,
            vec![public_key],
            expected(&manifest),
        )
    }

    fn signed_archive_fixture(
        archive: Vec<u8>,
    ) -> (
        Vec<u8>,
        String,
        Vec<BuildCachePublicKey>,
        SnapshotCompatibility,
    ) {
        let seed = [23_u8; 32];
        let key = Ed25519KeyPair::from_seed_unchecked(&seed).expect("fixture key");
        let mut manifest = manifest();
        manifest.archive_size = archive.len() as u64;
        manifest.archive_sha256 = sha256_hex(&archive);
        let bytes = serde_json::to_vec(&manifest).expect("serialize fixture manifest");
        let signature = encode_hex(key.sign(&bytes).as_ref());
        let public_key = BuildCachePublicKey {
            key_id: manifest.key_id.clone(),
            public_key: key.public_key().as_ref().try_into().expect("32-byte key"),
        };
        (bytes, signature, vec![public_key], expected(&manifest))
    }

    fn raw_zstd_frame(payload: &[u8]) -> Vec<u8> {
        assert!(payload.len() < (1 << 17));
        let block_header = ((payload.len() as u32) << 3) | 1;
        let mut frame = vec![0x28, 0xb5, 0x2f, 0xfd];
        if payload.len() < 256 {
            frame.extend_from_slice(&[0x20, payload.len() as u8]);
        } else {
            assert!(payload.len() <= 65_791);
            frame.push(0x60);
            frame.extend_from_slice(&((payload.len() - 256) as u16).to_le_bytes());
        }
        frame.extend_from_slice(&block_header.to_le_bytes()[..3]);
        frame.extend_from_slice(payload);
        frame
    }

    fn verified_archive_fixture(
        archive: Vec<u8>,
    ) -> VerifiedSnapshotArchive<tempfile::NamedTempFile> {
        let (manifest_bytes, signature, keys, compatibility) =
            signed_archive_fixture(archive.clone());
        let manifest = verify_manifest(&manifest_bytes, &signature, &keys, &compatibility)
            .expect("trusted archive fixture manifest");
        let spool = tempfile::NamedTempFile::new().expect("snapshot archive spool");
        let verified = verify_snapshot_archive(Cursor::new(archive), spool, &manifest)
            .expect("signed archive size and digest");
        verified
    }

    #[test]
    fn opens_a_signed_single_zstd_frame_with_explicit_limits() {
        let payload = b"hello";
        let archive = verified_archive_fixture(raw_zstd_frame(payload));
        let mut frame = archive
            .open_zstd_frame(SnapshotArchiveLimits {
                max_decompressed_bytes: payload.len() as u64,
                max_zstd_window_bytes: 1024,
            })
            .expect("valid zstd frame within explicit limits");

        let mut decoded = Vec::new();
        frame.read_to_end(&mut decoded).expect("decode frame");
        assert_eq!(decoded, payload);
    }

    #[test]
    fn rejects_trailing_data_and_expansion_beyond_the_declared_limit() {
        let mut trailing = raw_zstd_frame(b"hello");
        trailing.extend_from_slice(&raw_zstd_frame(b"world"));
        let archive = verified_archive_fixture(trailing);
        let mut frame = archive
            .open_zstd_frame(SnapshotArchiveLimits {
                max_decompressed_bytes: 32,
                max_zstd_window_bytes: 1024,
            })
            .expect("frame header is valid");
        assert!(frame.read_to_end(&mut Vec::new()).is_err());

        let archive = verified_archive_fixture(raw_zstd_frame(b"hello"));
        let mut frame = archive
            .open_zstd_frame(SnapshotArchiveLimits {
                max_decompressed_bytes: 4,
                max_zstd_window_bytes: 1024,
            })
            .expect("frame header is valid");
        assert!(frame.read_to_end(&mut Vec::new()).is_err());

        let mut truncated = raw_zstd_frame(b"hello");
        truncated.pop();
        let archive = verified_archive_fixture(truncated);
        let mut frame = archive
            .open_zstd_frame(SnapshotArchiveLimits {
                max_decompressed_bytes: 32,
                max_zstd_window_bytes: 1024,
            })
            .expect("frame header is valid");
        assert!(frame.read_to_end(&mut Vec::new()).is_err());
    }

    #[test]
    fn rejects_a_frame_whose_window_exceeds_the_explicit_limit() {
        let mut frame = vec![0x28, 0xb5, 0x2f, 0xfd, 0x00, 0x08];
        frame.extend_from_slice(&(((5_u32) << 3) | 1).to_le_bytes()[..3]);
        frame.extend_from_slice(b"hello");
        let archive = verified_archive_fixture(frame);
        let result = archive.open_zstd_frame(SnapshotArchiveLimits {
            max_decompressed_bytes: 32,
            max_zstd_window_bytes: 1024,
        });
        let error = match result {
            Ok(_) => panic!("2048-byte frame window exceeds policy"),
            Err(error) => error,
        };
        assert!(matches!(error, BuildSnapshotError::InvalidZstdFrame(_)));
    }

    #[test]
    fn snapshot_archive_verification_rejects_changed_bytes_before_decoding() {
        let frame = raw_zstd_frame(b"hello");
        let (manifest_bytes, signature, keys, compatibility) =
            signed_archive_fixture(frame.clone());
        let manifest = verify_manifest(&manifest_bytes, &signature, &keys, &compatibility)
            .expect("trusted manifest");
        let mut changed = frame;
        changed[0] ^= 1;
        assert!(matches!(
            verify_snapshot_archive(
                Cursor::new(changed),
                tempfile::NamedTempFile::new().expect("snapshot archive spool"),
                &manifest,
            ),
            Err(BuildSnapshotError::ArchiveDigest { .. })
        ));
    }

    #[test]
    fn verified_archive_does_not_decode_source_bytes_changed_after_verification() {
        use std::{cell::RefCell, rc::Rc};

        struct SharedReader {
            bytes: Rc<RefCell<Vec<u8>>>,
            position: u64,
        }

        impl Read for SharedReader {
            fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
                let bytes = self.bytes.borrow();
                let start = usize::try_from(self.position).unwrap_or(usize::MAX);
                let count = output.len().min(bytes.len().saturating_sub(start));
                output[..count].copy_from_slice(&bytes[start..start + count]);
                self.position = self.position.saturating_add(count as u64);
                Ok(count)
            }
        }

        impl Seek for SharedReader {
            fn seek(&mut self, position: SeekFrom) -> io::Result<u64> {
                let next = match position {
                    SeekFrom::Start(value) => value,
                    SeekFrom::Current(delta) => self
                        .position
                        .checked_add_signed(delta)
                        .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))?,
                    SeekFrom::End(delta) => (self.bytes.borrow().len() as u64)
                        .checked_add_signed(delta)
                        .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))?,
                };
                self.position = next;
                Ok(next)
            }
        }

        let original = raw_zstd_frame(b"hello");
        let (manifest_bytes, signature, keys, compatibility) =
            signed_archive_fixture(original.clone());
        let manifest = verify_manifest(&manifest_bytes, &signature, &keys, &compatibility)
            .expect("trusted manifest");
        let shared = Rc::new(RefCell::new(original));
        let archive = verify_snapshot_archive(
            SharedReader {
                bytes: shared.clone(),
                position: 0,
            },
            tempfile::NamedTempFile::new().expect("snapshot archive spool"),
            &manifest,
        )
        .expect("signed bytes verified");

        shared.borrow_mut()[0] ^= 1;

        let mut frame = archive
            .open_zstd_frame(SnapshotArchiveLimits {
                max_decompressed_bytes: 5,
                max_zstd_window_bytes: 1024,
            })
            .expect("verified archive frame");
        let mut decoded = Vec::new();
        frame
            .read_to_end(&mut decoded)
            .expect("decoder must read the verified copy");
        assert_eq!(decoded, b"hello");
    }

    #[test]
    fn accepts_portable_canonical_snapshot_paths_and_returns_collision_key() {
        let path = canonicalize_archive_path(
            "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef/debug/deps/libvapor-abc.rlib",
        )
        .expect("portable snapshot path");

        assert_eq!(
            path.as_str(),
            "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef/debug/deps/libvapor-abc.rlib"
        );
        assert_eq!(
            path.windows_collision_key(),
            "0123456789ABCDEF0123456789ABCDEF0123456789ABCDEF0123456789ABCDEF/DEBUG/DEPS/LIBVAPOR-ABC.RLIB"
        );

        let mixed_case = canonicalize_archive_path("core/Debug/Deps/Library.Rlib")
            .expect("portable mixed-case path");
        assert_eq!(
            mixed_case.windows_collision_key(),
            "CORE/DEBUG/DEPS/LIBRARY.RLIB"
        );
    }

    #[test]
    fn snapshot_roots_use_flat_full_hash_workspace_directories() {
        let project_id = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

        validate_snapshot_roots(&[project_id.to_owned()])
            .expect("a full stable workspace hash is a canonical root");
        assert!(validate_snapshot_roots(&[format!("projects/{project_id}")]).is_err());
    }

    #[test]
    fn rejects_noncanonical_or_nonportable_snapshot_paths() {
        for path in [
            "",
            "/core/file",
            "core\\file",
            "core//file",
            "core/./file",
            "core/../file",
            "core/file/",
            "core/file:stream",
            "core/trailing.",
            "core/trailing ",
            "core/CON.txt",
            "core/com1.log",
            "core/CONIN$.txt",
            "core/CONOUT$.txt",
            "core/COM¹.log",
            "core/LPT²",
            "core/LPT9",
        ] {
            assert!(
                canonicalize_archive_path(path).is_err(),
                "path should be rejected: {path:?}"
            );
        }

        assert!(canonicalize_archive_path("core/non-ascii-λ").is_ok());
        let upper = canonicalize_archive_path("core/Δ").expect("valid UTF-8 component");
        let lower = canonicalize_archive_path("core/δ").expect("valid UTF-8 component");
        assert_eq!(upper.as_str(), "core/Δ", "retain exact UTF-8 spelling");
        assert_eq!(upper.windows_collision_key(), lower.windows_collision_key());

        let sigma = canonicalize_archive_path("core/Σ").expect("valid UTF-8 component");
        let final_sigma = canonicalize_archive_path("core/ς").expect("valid UTF-8 component");
        assert_eq!(
            sigma.windows_collision_key(),
            final_sigma.windows_collision_key()
        );
    }

    fn snapshot_index_fixture() -> serde_json::Value {
        serde_json::json!({
            "schema_version": 2,
            "build_host_triple": "x86_64-unknown-linux-gnu",
            "target_triple": "x86_64-unknown-linux-gnu",
            "roots": ["core"],
            "entries": [
                {"path": "core", "kind": "directory", "size": 0, "mode": 493},
                {"path": "core/bin", "kind": "directory", "size": 0, "mode": 493},
                {"path": "core/bin/vapor", "kind": "file", "size": 4, "mode": 493}
            ],
            "total_file_bytes": 4,
            "total_entry_count": 3
        })
    }

    fn verified_snapshot_manifest() -> VerifiedBuildSnapshotManifest {
        let (bytes, signature, _, keys, expected) = signed_fixture();
        verify_manifest(&bytes, &signature, &keys, &expected).expect("trusted fixture manifest")
    }

    fn snapshot_index_limits() -> SnapshotIndexLimits {
        SnapshotIndexLimits {
            max_index_bytes: 4096,
            max_entry_count: 8,
            max_total_file_bytes: 1024,
            max_path_bytes: 128,
        }
    }

    #[test]
    fn rejects_snapshot_modes_that_cannot_support_managed_incremental_builds() {
        for (entry_index, mode) in [(0, 0o555), (1, 0o555), (2, 0o444), (2, 0o555)] {
            let mut index = snapshot_index_fixture();
            index["entries"][entry_index]["mode"] = serde_json::json!(mode);
            let bytes = serde_json::to_vec(&index).expect("encode snapshot index fixture");

            assert!(
                parse_snapshot_index(
                    &bytes,
                    &verified_snapshot_manifest(),
                    &["core".to_owned()],
                    &snapshot_index_limits(),
                )
                .is_err(),
                "unusable mode {mode:o} for entry {entry_index} must be rejected"
            );
        }
    }

    #[test]
    fn normalizes_readonly_files_before_staging_rollback() {
        let temp = tempfile::tempdir().expect("create temporary root");
        let path = temp.path().join("readonly-file");
        std::fs::write(&path, b"snapshot").expect("create file");
        let mut permissions = std::fs::metadata(&path)
            .expect("read file metadata")
            .permissions();
        permissions.set_readonly(true);
        std::fs::set_permissions(&path, permissions).expect("make file readonly");

        normalize_staging_entry_for_removal(&path, false)
            .expect("make file removable during rollback");

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_ne!(
                std::fs::metadata(&path)
                    .expect("read normalized mode")
                    .permissions()
                    .mode()
                    & 0o200,
                0
            );
        }
        #[cfg(windows)]
        assert!(
            !std::fs::metadata(&path)
                .expect("read normalized attributes")
                .permissions()
                .readonly()
        );
    }

    fn write_tar_octal(field: &mut [u8], value: u64) {
        let digits = format!("{value:0width$o}", width = field.len() - 1);
        let digits_len = field.len() - 1;
        field[..digits_len].copy_from_slice(digits.as_bytes());
        field[digits_len] = 0;
    }

    fn append_tar_member(archive: &mut Vec<u8>, path: &str, kind: u8, mode: u32, data: &[u8]) {
        let mut header = [0_u8; 512];
        let path = path.as_bytes();
        assert!(path.len() <= 100);
        header[..path.len()].copy_from_slice(path);
        write_tar_octal(&mut header[100..108], mode as u64);
        write_tar_octal(&mut header[108..116], 0);
        write_tar_octal(&mut header[116..124], 0);
        write_tar_octal(&mut header[124..136], data.len() as u64);
        write_tar_octal(&mut header[136..148], 0);
        write_tar_octal(&mut header[329..337], 0);
        write_tar_octal(&mut header[337..345], 0);
        header[148..156].fill(b' ');
        header[156] = kind;
        header[257..263].copy_from_slice(b"ustar\0");
        header[263..265].copy_from_slice(b"00");
        let checksum: u64 = header.iter().map(|byte| *byte as u64).sum();
        let checksum = format!("{checksum:06o}");
        header[148..154].copy_from_slice(checksum.as_bytes());
        header[154] = 0;
        header[155] = b' ';
        archive.extend_from_slice(&header);
        archive.extend_from_slice(data);
        let padding = (512 - data.len() % 512) % 512;
        archive.resize(archive.len() + padding, 0);
    }

    fn valid_snapshot_tar() -> Vec<u8> {
        let mut archive = Vec::new();
        let index = serde_json::to_vec(&snapshot_index_fixture()).expect("serialize index");
        append_tar_member(&mut archive, "snapshot.json", b'0', 0o644, &index);
        append_tar_member(&mut archive, "core/", b'5', 0o755, &[]);
        append_tar_member(&mut archive, "core/bin/", b'5', 0o755, &[]);
        append_tar_member(&mut archive, "core/bin/vapor", b'0', 0o755, b"ELF!");
        archive.resize(archive.len() + 1024, 0);
        archive
    }

    fn tar_crate_snapshot_fixture() -> Vec<u8> {
        fn append(
            builder: &mut tar::Builder<Vec<u8>>,
            path: &str,
            kind: TarMemberKind,
            mode: u32,
            data: &[u8],
        ) {
            let mut header = tar::Header::new_ustar();
            header.set_size(data.len() as u64);
            header.set_mode(mode);
            header.set_uid(0);
            header.set_gid(0);
            header.set_mtime(0);
            header.set_entry_type(match kind {
                TarMemberKind::File => tar::EntryType::file(),
                TarMemberKind::Directory => tar::EntryType::dir(),
            });
            builder
                .append_data(&mut header, path, data)
                .expect("append canonical USTAR entry");
        }

        let mut builder = tar::Builder::new(Vec::new());
        let index = serde_json::to_vec(&snapshot_index_fixture()).expect("serialize index");
        append(
            &mut builder,
            "snapshot.json",
            TarMemberKind::File,
            0o644,
            &index,
        );
        append(&mut builder, "core/", TarMemberKind::Directory, 0o755, &[]);
        append(
            &mut builder,
            "core/bin/",
            TarMemberKind::Directory,
            0o755,
            &[],
        );
        append(
            &mut builder,
            "core/bin/vapor",
            TarMemberKind::File,
            0o755,
            b"ELF!",
        );
        builder
            .into_inner()
            .expect("finish canonical USTAR archive")
    }

    fn pax_record(key: &str, value: &str) -> Vec<u8> {
        let mut length = 0_usize;
        loop {
            let record = format!("{length} {key}={value}\n");
            if record.len() == length {
                return record.into_bytes();
            }
            length = record.len();
        }
    }

    fn validate_snapshot_tar_fixture(
        tar: Vec<u8>,
    ) -> Result<VerifiedSnapshotIndex, BuildSnapshotError> {
        let (frame, manifest) = verified_snapshot_tar_frame(tar)?;
        validate_snapshot_tar(
            frame,
            &manifest,
            &["core".to_owned()],
            &snapshot_index_limits(),
        )
    }

    fn verified_snapshot_tar_frame(
        tar: Vec<u8>,
    ) -> Result<
        (
            VerifiedSnapshotFrame<tempfile::NamedTempFile>,
            VerifiedBuildSnapshotManifest,
        ),
        BuildSnapshotError,
    > {
        let compressed = raw_zstd_frame(&tar);
        let (manifest_bytes, signature, keys, compatibility) =
            signed_archive_fixture(compressed.clone());
        let manifest = verify_manifest(&manifest_bytes, &signature, &keys, &compatibility)
            .expect("trusted fixture manifest");
        let archive = verify_snapshot_archive(
            Cursor::new(compressed),
            tempfile::NamedTempFile::new().expect("snapshot archive spool"),
            &manifest,
        )?;
        let frame = archive.open_zstd_frame(SnapshotArchiveLimits {
            max_decompressed_bytes: tar.len() as u64,
            max_zstd_window_bytes: 65_536,
        })?;
        Ok((frame, manifest))
    }

    #[test]
    fn validates_streamed_tar_members_against_the_signed_inventory() {
        let index = validate_snapshot_tar_fixture(valid_snapshot_tar())
            .expect("valid sorted archive matches complete index");
        assert_eq!(index.entry_count(), 3);
        assert_eq!(index.total_file_bytes(), 4);
    }

    #[cfg(unix)]
    #[test]
    fn extracts_only_indexed_files_into_a_fresh_staging_root() {
        let temp = tempfile::tempdir().expect("create staging parent");
        let staging = temp.path().join("candidate");
        let (frame, manifest) =
            verified_snapshot_tar_frame(valid_snapshot_tar()).expect("verified snapshot frame");

        let index = extract_snapshot_tar(
            frame,
            &manifest,
            &["core".to_owned()],
            &snapshot_index_limits(),
            &staging,
        )
        .expect("extract validated payload to fresh staging directory");

        assert_eq!(index.entry_count(), 3);
        assert_eq!(
            std::fs::read(staging.join("core/bin/vapor")).expect("read extracted file"),
            b"ELF!"
        );
        assert!(!staging.join("snapshot.json").exists());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(staging.join("core/bin/vapor"))
                    .expect("read extracted file mode")
                    .permissions()
                    .mode()
                    & 0o777,
                0o755
            );
        }
    }

    #[cfg(windows)]
    #[test]
    fn snapshot_restore_fails_closed_without_leaving_staging_when_directory_sync_is_unavailable() {
        let temp = tempfile::tempdir().expect("create staging parent");
        let staging = temp.path().join("candidate");
        let (frame, manifest) =
            verified_snapshot_tar_frame(valid_snapshot_tar()).expect("verified snapshot frame");

        let error = extract_snapshot_tar(
            frame,
            &manifest,
            &["core".to_owned()],
            &snapshot_index_limits(),
            &staging,
        )
        .expect_err("Windows restore remains disabled until durable directory sync is verified");

        assert!(matches!(
            error,
            BuildSnapshotError::Io(ref source)
                if source.kind() == io::ErrorKind::Unsupported
        ));
        assert!(
            !staging.exists(),
            "failed restore must remove its staging tree"
        );
    }

    #[test]
    fn removes_the_staging_root_if_archive_validation_fails_after_writes() {
        let temp = tempfile::tempdir().expect("create staging parent");
        let staging = temp.path().join("candidate");
        let mut corrupt = valid_snapshot_tar();
        corrupt.push(1);
        corrupt.resize(corrupt.len() + 511, 0);
        let (frame, manifest) =
            verified_snapshot_tar_frame(corrupt).expect("verified signed corrupt tar frame");

        assert!(
            extract_snapshot_tar(
                frame,
                &manifest,
                &["core".to_owned()],
                &snapshot_index_limits(),
                &staging,
            )
            .is_err()
        );
        assert!(!staging.exists(), "failed staged tree must be removed");
    }

    #[test]
    fn accepts_deterministic_ustar_from_the_managed_tar_library() {
        let index = validate_snapshot_tar_fixture(tar_crate_snapshot_fixture())
            .expect("managed tar library output matches the canonical USTAR subset");
        assert_eq!(index.entry_count(), 3);
        assert_eq!(index.total_file_bytes(), 4);
    }

    #[test]
    fn accepts_long_paths_from_the_managed_tar_library_pax_writer() {
        fn append(
            builder: &mut tar::Builder<Vec<u8>>,
            path: &str,
            kind: TarMemberKind,
            mode: u32,
            bytes: &[u8],
        ) {
            let mut header = tar::Header::new_ustar();
            header.set_size(bytes.len() as u64);
            header.set_mode(mode);
            header.set_uid(0);
            header.set_gid(0);
            header.set_mtime(0);
            header.set_entry_type(match kind {
                TarMemberKind::File => tar::EntryType::file(),
                TarMemberKind::Directory => tar::EntryType::dir(),
            });
            builder
                .append_data(&mut header, path, bytes)
                .expect("managed tar writer appends member");
        }

        let long_path = format!("core/{}", "artifact-".repeat(12));
        assert!(long_path.rsplit('/').next().unwrap().len() > 100);
        let index_json = serde_json::json!({
            "schema_version": 2,
            "build_host_triple": "x86_64-unknown-linux-gnu",
            "target_triple": "x86_64-unknown-linux-gnu",
            "roots": ["core"],
            "entries": [
                {"path": "core", "kind": "directory", "size": 0, "mode": 493},
                {"path": long_path, "kind": "file", "size": 4, "mode": 493}
            ],
            "total_file_bytes": 4,
            "total_entry_count": 2
        });
        let index_bytes = serde_json::to_vec(&index_json).expect("serialize long-path index");
        let mut builder = tar::Builder::new(Vec::new());
        append(
            &mut builder,
            "snapshot.json",
            TarMemberKind::File,
            0o644,
            &index_bytes,
        );
        append(&mut builder, "core/", TarMemberKind::Directory, 0o755, &[]);
        builder
            .append_pax_extensions([("path", long_path.as_bytes())])
            .expect("managed tar library emits the selected local PAX record");
        // The underlying USTAR header carries a harmless short fallback path;
        // the single local PAX record supplies the indexed logical path.
        append(&mut builder, "core/a", TarMemberKind::File, 0o755, b"ELF!");
        let archive = builder.into_inner().expect("finish PAX archive");

        let index = validate_snapshot_tar_fixture(archive)
            .expect("managed PAX writer output matches the archive contract");
        assert_eq!(index.entry_count(), 2);
        assert_eq!(index.total_file_bytes(), 4);
    }

    #[test]
    fn accepts_one_bounded_pax_path_override() {
        let mut archive = Vec::new();
        let index = serde_json::to_vec(&snapshot_index_fixture()).expect("serialize index");
        let mut pax = pax_record("path", "snapshot.json");
        pax.extend_from_slice(&pax_record("size", &index.len().to_string()));
        append_tar_member(&mut archive, "PaxHeaders/index", b'x', 0o644, &pax);
        append_tar_member(&mut archive, "index", b'0', 0o644, &index);
        append_tar_member(&mut archive, "core/", b'5', 0o755, &[]);
        append_tar_member(&mut archive, "core/bin/", b'5', 0o755, &[]);
        append_tar_member(&mut archive, "core/bin/vapor", b'0', 0o755, b"ELF!");
        archive.resize(archive.len() + 1024, 0);

        let index = validate_snapshot_tar_fixture(archive)
            .expect("PAX path and size overrides identify the signed index member");
        assert_eq!(index.entry_count(), 3);
    }

    #[test]
    fn rejects_pax_size_override_that_does_not_match_payload_layout() {
        let mut archive = Vec::new();
        let index = serde_json::to_vec(&snapshot_index_fixture()).expect("serialize index");
        let mut pax = pax_record("path", "snapshot.json");
        pax.extend_from_slice(&pax_record("size", &(index.len() - 1).to_string()));
        append_tar_member(&mut archive, "PaxHeaders/index", b'x', 0o644, &pax);
        append_tar_member(&mut archive, "index", b'0', 0o644, &index);
        append_tar_member(&mut archive, "core/", b'5', 0o755, &[]);
        append_tar_member(&mut archive, "core/bin/", b'5', 0o755, &[]);
        append_tar_member(&mut archive, "core/bin/vapor", b'0', 0o755, b"ELF!");
        archive.resize(archive.len() + 1024, 0);

        assert!(validate_snapshot_tar_fixture(archive).is_err());
    }

    #[test]
    fn rejects_a_local_pax_header_over_its_path_derived_bound() {
        let mut archive = Vec::new();
        let index = serde_json::to_vec(&snapshot_index_fixture()).expect("serialize index");
        append_tar_member(
            &mut archive,
            "PaxHeaders/index",
            b'x',
            0o644,
            &vec![b'x'; 257],
        );
        append_tar_member(&mut archive, "snapshot.json", b'0', 0o644, &index);
        append_tar_member(&mut archive, "core/", b'5', 0o755, &[]);
        append_tar_member(&mut archive, "core/bin/", b'5', 0o755, &[]);
        append_tar_member(&mut archive, "core/bin/vapor", b'0', 0o755, b"ELF!");
        archive.resize(archive.len() + 1024, 0);

        assert!(validate_snapshot_tar_fixture(archive).is_err());
    }

    #[test]
    fn rejects_truncated_tar_at_member_and_end_marker_boundaries() {
        let archive = valid_snapshot_tar();
        for cut in [1, 511, 512, 1023, archive.len() - 1024, archive.len() - 512] {
            assert!(
                validate_snapshot_tar_fixture(archive[..cut].to_vec()).is_err(),
                "accepted archive truncated at byte {cut}"
            );
        }
    }

    #[test]
    fn rejects_malformed_or_unrecognized_local_pax_records() {
        let mut duplicate_path = pax_record("path", "x");
        duplicate_path.extend_from_slice(&pax_record("path", "y"));
        for pax in [
            b"09 path=x\n".to_vec(),
            b"99 path=x\n".to_vec(),
            duplicate_path,
            pax_record("uid", "1000"),
        ] {
            assert!(parse_local_pax(&pax, 128).is_err(), "PAX accepted: {pax:?}");
        }
    }

    #[test]
    fn rejects_tar_inventory_mismatch_and_special_members() {
        let mut wrong_order = Vec::new();
        let index = serde_json::to_vec(&snapshot_index_fixture()).expect("serialize index");
        append_tar_member(&mut wrong_order, "snapshot.json", b'0', 0o644, &index);
        append_tar_member(&mut wrong_order, "core/", b'5', 0o755, &[]);
        append_tar_member(&mut wrong_order, "core/bin/vapor", b'0', 0o755, b"ELF!");
        append_tar_member(&mut wrong_order, "core/bin/", b'5', 0o755, &[]);
        wrong_order.resize(wrong_order.len() + 1024, 0);
        assert!(validate_snapshot_tar_fixture(wrong_order).is_err());

        let mut symlink = Vec::new();
        append_tar_member(&mut symlink, "snapshot.json", b'0', 0o644, &index);
        append_tar_member(&mut symlink, "core/", b'5', 0o755, &[]);
        append_tar_member(&mut symlink, "core/bin/", b'5', 0o755, &[]);
        append_tar_member(&mut symlink, "core/bin/vapor", b'2', 0o755, b"");
        symlink.resize(symlink.len() + 1024, 0);
        assert!(validate_snapshot_tar_fixture(symlink).is_err());

        let mut bad_checksum = valid_snapshot_tar();
        bad_checksum[0] ^= 1;
        assert!(validate_snapshot_tar_fixture(bad_checksum).is_err());

        let mut nonzero_padding = valid_snapshot_tar();
        let index_size = serde_json::to_vec(&snapshot_index_fixture())
            .expect("serialize index")
            .len();
        let padding = (512 - index_size % 512) % 512;
        if padding != 0 {
            nonzero_padding[512 + index_size] = 1;
        }
        assert!(validate_snapshot_tar_fixture(nonzero_padding).is_err());

        let mut trailing_member = valid_snapshot_tar();
        trailing_member.truncate(trailing_member.len() - 1024);
        append_tar_member(&mut trailing_member, "unexpected", b'0', 0o644, b"x");
        trailing_member.resize(trailing_member.len() + 1024, 0);
        assert!(validate_snapshot_tar_fixture(trailing_member).is_err());

        let mut missing_end_marker = valid_snapshot_tar();
        missing_end_marker.truncate(missing_end_marker.len() - 512);
        assert!(validate_snapshot_tar_fixture(missing_end_marker).is_err());

        let mut nonzero_end_tail = valid_snapshot_tar();
        nonzero_end_tail.push(1);
        nonzero_end_tail.resize(nonzero_end_tail.len() + 511, 0);
        assert!(validate_snapshot_tar_fixture(nonzero_end_tail).is_err());

        let mut huge_zero_tail = valid_snapshot_tar();
        huge_zero_tail.resize(huge_zero_tail.len() + 512 * 8, 0);
        let compressed = raw_zstd_frame(&huge_zero_tail);
        let (manifest_bytes, signature, keys, compatibility) =
            signed_archive_fixture(compressed.clone());
        let manifest = verify_manifest(&manifest_bytes, &signature, &keys, &compatibility)
            .expect("trusted archive fixture manifest");
        let archive = verify_snapshot_archive(
            Cursor::new(compressed),
            tempfile::NamedTempFile::new().expect("snapshot archive spool"),
            &manifest,
        )
        .expect("signed archive bytes");
        let frame = archive
            .open_zstd_frame(SnapshotArchiveLimits {
                max_decompressed_bytes: (huge_zero_tail.len() - 1) as u64,
                max_zstd_window_bytes: 65_536,
            })
            .expect("valid frame under window limit");
        assert!(
            validate_snapshot_tar(
                frame,
                &manifest,
                &["core".to_owned()],
                &snapshot_index_limits(),
            )
            .is_err()
        );
    }

    #[test]
    fn parses_complete_schema_two_snapshot_inventory_with_explicit_limits() {
        let bytes = serde_json::to_vec(&snapshot_index_fixture()).expect("serialize index");

        let roots = vec!["core".to_owned()];
        let index = parse_snapshot_index(
            &bytes,
            &verified_snapshot_manifest(),
            &roots,
            &snapshot_index_limits(),
        )
        .expect("valid complete snapshot index");

        assert_eq!(index.entries().len(), 3);
        assert_eq!(index.build_host_triple(), "x86_64-unknown-linux-gnu");
        assert_eq!(index.target_triple(), "x86_64-unknown-linux-gnu");
        assert_eq!(index.total_file_bytes(), 4);
        assert_eq!(index.total_entry_count(), 3);
        assert_eq!(index.roots(), &["core"]);
    }

    #[test]
    fn rejects_snapshot_index_identity_inventory_and_limit_violations() {
        let verified = verified_snapshot_manifest();
        let roots = vec!["core".to_owned()];
        let limits = snapshot_index_limits();

        let mut invalid = snapshot_index_fixture();
        invalid["entries"][1]["path"] = serde_json::json!("core/bin/vapor");
        assert!(
            parse_snapshot_index(
                &serde_json::to_vec(&invalid).expect("serialize index"),
                &verified,
                &roots,
                &limits,
            )
            .is_err(),
            "duplicate paths are rejected"
        );

        let mut invalid = snapshot_index_fixture();
        invalid["entries"][2]["path"] = serde_json::json!("core/BIN/vapor");
        assert!(
            parse_snapshot_index(
                &serde_json::to_vec(&invalid).expect("serialize index"),
                &verified,
                &roots,
                &limits,
            )
            .is_err(),
            "Windows case-colliding paths are rejected"
        );

        let mut invalid = snapshot_index_fixture();
        invalid["entries"][1]["kind"] = serde_json::json!("file");
        assert!(
            parse_snapshot_index(
                &serde_json::to_vec(&invalid).expect("serialize index"),
                &verified,
                &roots,
                &limits,
            )
            .is_err(),
            "children cannot be placed below files"
        );

        let mut invalid = snapshot_index_fixture();
        invalid["total_file_bytes"] = serde_json::json!(5);
        assert!(
            parse_snapshot_index(
                &serde_json::to_vec(&invalid).expect("serialize index"),
                &verified,
                &roots,
                &limits,
            )
            .is_err(),
            "declared byte totals must match the inventory"
        );

        let mut invalid = snapshot_index_fixture();
        invalid["target_triple"] = serde_json::json!("x86_64-pc-windows-gnullvm");
        assert!(
            parse_snapshot_index(
                &serde_json::to_vec(&invalid).expect("serialize index"),
                &verified,
                &roots,
                &limits,
            )
            .is_err(),
            "host and target identity must match the signed manifest"
        );

        let bytes = serde_json::to_vec(&snapshot_index_fixture()).expect("serialize index");
        let wrong_roots = vec![
            "projects/0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef".to_owned(),
        ];
        assert!(
            parse_snapshot_index(&bytes, &verified, &wrong_roots, &snapshot_index_limits())
                .is_err(),
            "inventory roots must equal the canonical recipe roots"
        );

        let too_few_entries = SnapshotIndexLimits {
            max_entry_count: 2,
            ..snapshot_index_limits()
        };
        assert!(
            parse_snapshot_index(&bytes, &verified, &roots, &too_few_entries).is_err(),
            "entry count policy is enforced"
        );

        let too_short_path = SnapshotIndexLimits {
            max_path_bytes: 3,
            ..snapshot_index_limits()
        };
        assert!(
            parse_snapshot_index(&bytes, &verified, &roots, &too_short_path).is_err(),
            "path byte policy is enforced"
        );

        let too_small = SnapshotIndexLimits {
            max_total_file_bytes: 3,
            ..limits.clone()
        };
        assert!(parse_snapshot_index(&bytes, &verified, &roots, &too_small).is_err());
        let too_small = SnapshotIndexLimits {
            max_index_bytes: bytes.len() - 1,
            ..limits
        };
        assert!(parse_snapshot_index(&bytes, &verified, &roots, &too_small).is_err());
    }

    #[test]
    fn rejects_unsupported_archive_members_and_incomplete_inventory_trees() {
        let verified = verified_snapshot_manifest();
        let roots = vec!["core".to_owned()];
        let limits = snapshot_index_limits();

        let cases: [(&str, fn(serde_json::Value) -> serde_json::Value); 5] = [
            ("unknown index fields", |mut index: serde_json::Value| {
                index["unexpected"] = serde_json::json!(true);
                index
            }),
            (
                "archive index self-reference",
                |mut index: serde_json::Value| {
                    index["entries"][2]["path"] = serde_json::json!("snapshot.json");
                    index
                },
            ),
            ("special file modes", |mut index: serde_json::Value| {
                index["entries"][2]["mode"] = serde_json::json!(0o4755);
                index
            }),
            (
                "non-regular archive members",
                |mut index: serde_json::Value| {
                    index["entries"][2]["kind"] = serde_json::json!("symlink");
                    index
                },
            ),
            (
                "missing parent directory",
                |mut index: serde_json::Value| {
                    index["entries"][1]["path"] = serde_json::json!("core/other");
                    index
                },
            ),
        ];

        for (description, mutate) in cases {
            let bytes = serde_json::to_vec(&mutate(snapshot_index_fixture()))
                .expect("serialize invalid index fixture");
            assert!(
                parse_snapshot_index(&bytes, &verified, &roots, &limits).is_err(),
                "parser should reject {description}"
            );
        }
    }

    #[test]
    fn verifies_exact_signed_manifest_and_archive_bytes() {
        let (manifest, signature, archive, keys, compatibility) = signed_fixture();

        let verified = verify_manifest(&manifest, &signature, &keys, &compatibility)
            .expect("matching signed manifest");
        verify_archive_bytes(archive.as_slice(), &verified)
            .expect("archive bytes match signed size and digest");
    }

    #[test]
    fn provenance_changes_do_not_change_compatibility_identity() {
        let (mut bytes, _, _, _, compatibility) = signed_fixture();
        let mut manifest: BuildSnapshotManifest =
            serde_json::from_slice(&bytes).expect("fixture manifest");
        manifest.source_manifest_sha256 = "a".repeat(64);
        bytes = serde_json::to_vec(&manifest).expect("serialize changed provenance");
        assert_eq!(compatibility, SnapshotCompatibility::from(&manifest));
        assert!(serde_json::from_slice::<BuildSnapshotManifest>(&bytes).is_ok());
    }

    #[test]
    fn rejects_manifest_signed_by_an_untrusted_key() {
        let (manifest, signature, _, _, compatibility) = signed_fixture();
        let error = verify_manifest(&manifest, &signature, &[], &compatibility)
            .expect_err("untrusted key must be rejected");

        assert!(matches!(error, BuildSnapshotError::UntrustedKey(_)));
    }

    #[test]
    fn rejects_exact_identity_mismatch_before_archive_activation() {
        let (manifest, signature, _, keys, mut compatibility) = signed_fixture();
        compatibility.target_triple = "x86_64-pc-windows-gnullvm".to_owned();
        let error = verify_manifest(&manifest, &signature, &keys, &compatibility)
            .expect_err("different host/target identity must be rejected");

        assert!(matches!(error, BuildSnapshotError::Incompatible { .. }));
    }

    #[test]
    fn registered_restore_rejects_inputs_changed_during_archive_preparation() {
        let (_, _, _, _, compatibility) = signed_fixture();
        let root = tempfile::tempdir().expect("Vapor User Data root");
        let initial = RegisteredSnapshotRestoreInputs {
            compatibility,
            roots: vec!["engine".to_owned()],
            user_data_root: root.path().to_owned(),
        };
        let mut current = initial.clone();
        current.compatibility.toolchain_lock_sha256 = "changed-toolchain-lock".to_owned();

        let error = ensure_registered_snapshot_restore_inputs_unchanged(&initial, &current)
            .expect_err("changed registered toolchain identity must reject activation");

        assert!(
            matches!(error, BuildSnapshotError::Activation(message) if message.contains("changed during archive preparation"))
        );
    }

    #[test]
    fn registered_request_identity_uses_core_resolved_compatibility_inputs() {
        let locks = SnapshotLockDocuments {
            vapor_lock: Vec::new(),
            vapor_lock_sha256: "v".repeat(64),
            toolchain_lock: Vec::new(),
            toolchain_lock_sha256: "t".repeat(64),
        };

        let identity = snapshot_compatibility_from_registered_inputs(
            locks,
            "x86_64-unknown-linux-gnu",
            "x86_64-unknown-linux-gnu",
            "r".repeat(64),
            "e".repeat(64),
        );

        assert_eq!(identity.vapor_lock_sha256, "v".repeat(64));
        assert_eq!(identity.toolchain_lock_sha256, "t".repeat(64));
        assert_eq!(identity.build_host_triple, "x86_64-unknown-linux-gnu");
        assert_eq!(identity.target_triple, "x86_64-unknown-linux-gnu");
        assert_eq!(identity.build_recipe_sha256, "r".repeat(64));
        assert_eq!(identity.builder_environment_digest, "e".repeat(64));
    }

    #[test]
    fn registered_request_target_must_be_declared_by_the_capture_recipe() {
        let root = tempfile::tempdir().expect("fixture root");
        let context = SnapshotCaptureContext {
            source_container_root: root.path().to_owned(),
            source_container_repository_id: "GHF-Studios/Vapor-Client".to_owned(),
            workspaces: Vec::new(),
            profiles: Vec::new(),
            runtime_targets: vec!["x86_64-unknown-linux-gnu".to_owned()],
            snapshot_baselines: Vec::new(),
            recipe_sha256: "r".repeat(64),
        };

        ensure_registered_snapshot_target(&context, "x86_64-unknown-linux-gnu")
            .expect("declared target is allowed");
        let error = ensure_registered_snapshot_target(&context, "aarch64-unknown-linux-gnu")
            .expect_err("undeclared target must be rejected");

        assert!(matches!(
            error,
            BuildSnapshotError::InvalidSnapshotIndex(message)
                if message.contains("not declared by the checked-in snapshot recipe")
        ));
    }

    #[test]
    fn rejects_signature_changes_to_manifest_bytes() {
        let (mut manifest, signature, _, keys, compatibility) = signed_fixture();
        manifest.push(b' ');
        let error = verify_manifest(&manifest, &signature, &keys, &compatibility)
            .expect_err("signature covers exact response bytes");

        assert!(matches!(error, BuildSnapshotError::Signature));
    }

    #[test]
    fn rejects_archive_digest_mismatch_at_the_signed_size() {
        let (manifest_bytes, signature, mut archive, keys, compatibility) = signed_fixture();
        let verified = verify_manifest(&manifest_bytes, &signature, &keys, &compatibility)
            .expect("matching signed manifest");
        archive[0] ^= 1;

        assert!(matches!(
            verify_archive_bytes(archive.as_slice(), &verified),
            Err(BuildSnapshotError::ArchiveDigest { .. })
        ));
    }

    #[test]
    fn rejects_archive_bytes_beyond_the_signed_size() {
        let (manifest_bytes, signature, mut archive, keys, compatibility) = signed_fixture();
        let verified = verify_manifest(&manifest_bytes, &signature, &keys, &compatibility)
            .expect("matching signed manifest");
        archive.push(b'!');

        assert!(matches!(
            verify_archive_bytes(archive.as_slice(), &verified),
            Err(BuildSnapshotError::ArchiveSize { .. })
        ));
    }

    #[cfg(unix)]
    #[test]
    fn failed_prejournal_activation_removes_unowned_staging_tree() {
        let data_root = tempfile::tempdir().expect("Vapor User Data root");
        let tar = valid_snapshot_tar();
        let compressed = raw_zstd_frame(&tar);
        let (manifest_bytes, signature, keys, compatibility) =
            signed_archive_fixture(compressed.clone());
        let prepared = prepare_snapshot_from_signed_archive(
            data_root.path(),
            &manifest_bytes,
            &signature,
            &keys,
            &compatibility,
            Cursor::new(compressed),
            &["core".to_owned()],
            &snapshot_index_limits(),
            SnapshotArchiveLimits {
                max_decompressed_bytes: tar.len() as u64,
                max_zstd_window_bytes: 65_536,
            },
        )
        .expect("verified snapshot is prepared beneath Vapor User Data");
        let staging_root = prepared.staging_root().to_owned();
        let wrong_host_lock =
            crate::cargo::lock_cargo_snapshot_host(data_root.path(), "aarch64-unknown-linux-gnu")
                .expect("lock for a different build host");

        let result = activate_prepared_snapshot(
            data_root.path(),
            &compatibility.build_host_triple,
            &compatibility.target_triple,
            prepared,
            &wrong_host_lock,
        );

        assert!(result.is_err(), "wrong host lock must reject activation");
        assert!(
            !staging_root.exists(),
            "a rejected, unjournaled candidate must not leak its staging tree"
        );
    }

    #[cfg(unix)]
    #[test]
    fn signed_snapshot_restore_stages_then_activates_at_the_canonical_parent() {
        let data_root = tempfile::tempdir().expect("Vapor User Data root");
        let tar = valid_snapshot_tar();
        let compressed = raw_zstd_frame(&tar);
        let (manifest_bytes, signature, keys, compatibility) =
            signed_archive_fixture(compressed.clone());
        let prepared = prepare_snapshot_from_signed_archive(
            data_root.path(),
            &manifest_bytes,
            &signature,
            &keys,
            &compatibility,
            Cursor::new(compressed),
            &["core".to_owned()],
            &snapshot_index_limits(),
            SnapshotArchiveLimits {
                max_decompressed_bytes: tar.len() as u64,
                max_zstd_window_bytes: 65_536,
            },
        )
        .expect("verified snapshot is prepared beneath Vapor User Data");

        assert_eq!(
            fs::read(prepared.staging_root().join("core/bin/vapor"))
                .expect("staged target artifact"),
            b"ELF!"
        );
        let destination = crate::cargo::cargo_snapshot_parent(
            data_root.path(),
            &compatibility.build_host_triple,
            &compatibility.target_triple,
        )
        .expect("canonical Cargo snapshot parent");
        fs::create_dir_all(&destination).expect("create existing target parent");
        fs::write(destination.join("old-cache-marker"), b"old").expect("old cache marker");

        let host_lock = crate::cargo::lock_cargo_snapshot_host(
            data_root.path(),
            &compatibility.build_host_triple,
        )
        .expect("exclusive host lock");
        activate_prepared_snapshot(
            data_root.path(),
            &compatibility.build_host_triple,
            &compatibility.target_triple,
            prepared,
            &host_lock,
        )
        .expect("activate fully verified candidate");

        assert!(!destination.join("old-cache-marker").exists());
        assert_eq!(
            fs::read(destination.join("core/bin/vapor")).expect("active target artifact"),
            b"ELF!"
        );
        assert!(
            !has_pending_snapshot_activation(data_root.path(), &compatibility.build_host_triple,)
                .expect("scan activation journal")
        );
    }

    #[cfg(unix)]
    #[test]
    fn activation_recovery_restores_previous_tree_before_candidate_rename() {
        let data_root = tempfile::tempdir().expect("Vapor User Data root");
        let host = "x86_64-unknown-linux-gnu";
        let target = "x86_64-unknown-linux-gnu";
        let destination = crate::cargo::cargo_snapshot_parent(data_root.path(), host, target)
            .expect("canonical snapshot parent");
        let build_parent = destination.parent().expect("target parent").to_path_buf();
        fs::create_dir_all(&build_parent).expect("create target parent");
        let target_component = destination.file_name().unwrap().to_str().unwrap();
        let backup_name = format!("{target_component}.vapor-backup-test");
        let staging_name = format!("{target_component}.vapor-staging-test");
        fs::create_dir(&destination).expect("initial active cache");
        fs::write(destination.join("old"), b"old").expect("initial artifact");
        fs::rename(&destination, build_parent.join(&backup_name))
            .expect("simulate old-tree rename");
        fs::create_dir(build_parent.join(&staging_name)).expect("verified candidate staging");

        write_test_activation_journal(
            data_root.path(),
            host,
            target,
            &staging_name,
            &backup_name,
            true,
        );

        let _cargo_lock =
            crate::cargo::lock_cargo_workspace(data_root.path(), host, &"a".repeat(64))
                .expect("Cargo lock recovers the old known-complete tree before use");

        assert_eq!(
            fs::read(destination.join("old")).expect("restored old artifact"),
            b"old"
        );
        assert!(!build_parent.join(&staging_name).exists());
        assert!(!build_parent.join(&backup_name).exists());
        assert!(
            !has_pending_snapshot_activation(data_root.path(), host).expect("no remaining journal")
        );
    }

    #[cfg(unix)]
    #[test]
    fn activation_recovery_finishes_candidate_after_candidate_rename() {
        let data_root = tempfile::tempdir().expect("Vapor User Data root");
        let host = "x86_64-unknown-linux-gnu";
        let target = "x86_64-unknown-linux-gnu";
        let destination = crate::cargo::cargo_snapshot_parent(data_root.path(), host, target)
            .expect("canonical snapshot parent");
        let build_parent = destination.parent().expect("target parent").to_path_buf();
        fs::create_dir_all(&build_parent).expect("create target parent");
        let target_component = destination.file_name().unwrap().to_str().unwrap();
        let backup_name = format!("{target_component}.vapor-backup-test");
        let staging_name = format!("{target_component}.vapor-staging-test");
        fs::create_dir(&destination).expect("candidate already active");
        fs::write(destination.join("new"), b"new").expect("candidate artifact");
        fs::create_dir(build_parent.join(&backup_name)).expect("previous tree backup");
        fs::write(build_parent.join(&backup_name).join("old"), b"old").expect("previous artifact");

        write_test_activation_journal(
            data_root.path(),
            host,
            target,
            &staging_name,
            &backup_name,
            true,
        );

        recover_snapshot_activations(data_root.path(), host)
            .expect("recovery commits the already-renamed candidate");

        assert_eq!(
            fs::read(destination.join("new")).expect("candidate remains active"),
            b"new"
        );
        assert!(!build_parent.join(&backup_name).exists());
        assert!(
            !has_pending_snapshot_activation(data_root.path(), host).expect("no remaining journal")
        );
    }

    #[cfg(unix)]
    #[test]
    fn ambiguous_activation_state_blocks_cargo_without_deleting_any_tree() {
        let data_root = tempfile::tempdir().expect("Vapor User Data root");
        let host = "x86_64-unknown-linux-gnu";
        let target = "x86_64-unknown-linux-gnu";
        let destination = crate::cargo::cargo_snapshot_parent(data_root.path(), host, target)
            .expect("canonical snapshot parent");
        let build_parent = destination.parent().expect("target parent").to_path_buf();
        let target_component = destination.file_name().unwrap().to_str().unwrap();
        let staging_name = format!("{target_component}.vapor-staging-test");
        let backup_name = format!("{target_component}.vapor-backup-test");
        fs::create_dir_all(&destination).expect("active path");
        fs::create_dir(build_parent.join(&staging_name)).expect("staged path");
        fs::create_dir(build_parent.join(&backup_name)).expect("backup path");
        fs::write(destination.join("active"), b"active").expect("active marker");
        fs::write(build_parent.join(&staging_name).join("staged"), b"staged")
            .expect("staged marker");
        fs::write(build_parent.join(&backup_name).join("backup"), b"backup")
            .expect("backup marker");
        write_test_activation_journal(
            data_root.path(),
            host,
            target,
            &staging_name,
            &backup_name,
            true,
        );

        let result = crate::cargo::lock_cargo_workspace(data_root.path(), host, &"b".repeat(64));
        assert!(result.is_err(), "ambiguous journal must block Cargo use");
        assert_eq!(fs::read(destination.join("active")).unwrap(), b"active");
        assert_eq!(
            fs::read(build_parent.join(&staging_name).join("staged")).unwrap(),
            b"staged"
        );
        assert_eq!(
            fs::read(build_parent.join(&backup_name).join("backup")).unwrap(),
            b"backup"
        );
        assert!(
            has_pending_snapshot_activation(data_root.path(), host)
                .expect("journal remains for explicit repair")
        );
    }

    #[cfg(unix)]
    #[test]
    fn recovery_handles_activation_with_no_previous_cache_on_both_sides_of_rename() {
        let host = "x86_64-unknown-linux-gnu";
        let target = "x86_64-unknown-linux-gnu";
        for candidate_is_active in [false, true] {
            let data_root = tempfile::tempdir().expect("Vapor User Data root");
            let destination = crate::cargo::cargo_snapshot_parent(data_root.path(), host, target)
                .expect("canonical snapshot parent");
            let build_parent = destination.parent().expect("target parent").to_path_buf();
            fs::create_dir_all(&build_parent).expect("create target parent");
            let target_component = destination.file_name().unwrap().to_str().unwrap();
            let staging_name = format!("{target_component}.vapor-staging-test");
            let backup_name = format!("{target_component}.vapor-backup-test");
            if candidate_is_active {
                fs::create_dir(&destination).expect("candidate active");
                fs::write(destination.join("new"), b"new").expect("candidate marker");
            } else {
                fs::create_dir(build_parent.join(&staging_name)).expect("candidate staged");
            }
            write_test_activation_journal(
                data_root.path(),
                host,
                target,
                &staging_name,
                &backup_name,
                false,
            );

            recover_snapshot_activations(data_root.path(), host)
                .expect("recovery handles the no-previous-cache state");

            assert_eq!(destination.is_dir(), candidate_is_active);
            assert!(!build_parent.join(&staging_name).exists());
        }
    }

    fn write_test_activation_journal(
        data_root: &Path,
        build_host: &str,
        target: &str,
        staging_name: &str,
        backup_name: &str,
        had_previous: bool,
    ) {
        let journal = SnapshotActivationJournal {
            schema_version: 1,
            target_triple: target.to_owned(),
            staging_name: staging_name.to_owned(),
            backup_name: backup_name.to_owned(),
            had_previous,
        };
        let directory = snapshot_activation_directory(data_root, build_host);
        fs::create_dir_all(&directory).expect("activation journal directory");
        fs::write(
            directory.join(format!("{target}.json")),
            serde_json::to_vec(&journal).expect("serialize recovery fixture"),
        )
        .expect("write recovery fixture");
    }
}
