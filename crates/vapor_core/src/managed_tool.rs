//! Installation-owned external development tools.
//!
//! Managed tools are Vapor-owned realizations of explicit tool/version
//! requirements. A host PATH executable never satisfies a managed-tool
//! requirement; external providers must be selected deliberately by a
//! tool-specific API and cannot satisfy clean setup, release, or CI readiness.

use crate::{HostCapability, HostEnvironment, VaporRootLayout};
use reqwest::StatusCode;
use reqwest::blocking::Client;
use serde::Deserialize;
use std::fmt;
use std::fs::{self, OpenOptions};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

static NEXT_STAGE: AtomicU64 = AtomicU64::new(0);

const GITHUB_API_ACCEPT: &str = "application/vnd.github+json";
const GITHUB_API_VERSION: &str = "2022-11-28";

#[derive(Debug, Clone)]
pub struct ManagedToolRequest {
    pub name: String,
    pub version: String,
    pub executable_names: Vec<String>,
    pub required_capabilities: Vec<HostCapability>,
}

/// Policy for activating a validated provider payload at its managed path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ManagedToolActivationPolicy {
    /// Install only when the managed destination is absent.
    PreserveExisting,
    /// Replace the previous managed destination and restore it if validation fails.
    ReplaceVerified,
}

/// A provider's typed validation failure retained by the shared lifecycle.
pub type ManagedToolValidationError = Box<dyn std::error::Error + Send + Sync>;

/// A provider-owned staging transaction beneath Vapor root.
///
/// Acquisition and trust remain with the provider. This type only owns safe
/// staging, validation gates, activation, and rollback of a managed directory.
#[derive(Debug)]
pub struct ManagedToolStage {
    path: PathBuf,
    payload: PathBuf,
    tools_root: PathBuf,
    provider_root: PathBuf,
    _activation_lock: fs::File,
    cleanup_on_drop: bool,
}

impl ManagedToolStage {
    pub fn create(vapor_root: &Path, provider_id: &str) -> Result<Self, ManagedToolError> {
        if provider_id.is_empty()
            || provider_id == "."
            || provider_id == ".."
            || provider_id == ".staging"
            || !provider_id
                .bytes()
                .next()
                .is_some_and(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit())
            || !provider_id.bytes().all(|byte| {
                byte.is_ascii_lowercase()
                    || byte.is_ascii_digit()
                    || matches!(byte, b'-' | b'_' | b'.')
            })
        {
            return Err(ManagedToolError::InvalidProviderId(provider_id.to_owned()));
        }

        fs::create_dir_all(vapor_root).map_err(|source| ManagedToolError::Io {
            path: vapor_root.to_path_buf(),
            source,
        })?;
        let canonical_vapor_root =
            fs::canonicalize(vapor_root).map_err(|source| ManagedToolError::Io {
                path: vapor_root.to_path_buf(),
                source,
            })?;
        let tools_root = crate::VaporRootLayout::from_root(canonical_vapor_root.clone()).tools();
        ensure_managed_directory(&canonical_vapor_root, &tools_root)?;
        let staging_root = tools_root.join(".staging");
        ensure_managed_directory(&canonical_vapor_root, &staging_root)?;
        let provider_root = staging_root.join(provider_id);
        ensure_managed_directory(&canonical_vapor_root, &provider_root)?;
        let lock_path = provider_root.join("activation.lock");
        ensure_no_symlink_entry(&canonical_vapor_root, &lock_path)?;
        let activation_lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&lock_path)
            .map_err(|source| ManagedToolError::Io {
                path: lock_path,
                source,
            })?;
        activation_lock
            .lock()
            .map_err(|source| ManagedToolError::Io {
                path: provider_root.join("activation.lock"),
                source,
            })?;

        for _ in 0..16 {
            let sequence = NEXT_STAGE.fetch_add(1, Ordering::Relaxed);
            let path = provider_root.join(format!("stage-{}-{sequence}", std::process::id()));
            match fs::create_dir(&path) {
                Ok(()) => {
                    return Ok(Self {
                        payload: path.join("payload"),
                        path,
                        tools_root,
                        provider_root,
                        _activation_lock: activation_lock,
                        cleanup_on_drop: true,
                    });
                }
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(source) => return Err(ManagedToolError::Io { path, source }),
            }
        }
        Err(ManagedToolError::StageCollision(provider_id.to_owned()))
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn payload_path(&self) -> &Path {
        &self.payload
    }

    /// Validate the extracted provider payload, promote it, then validate the
    /// active path. Any failed active-path check restores the previous usable
    /// destination before returning.
    pub fn activate_directory<S, A>(
        &mut self,
        relative_destination: &Path,
        policy: ManagedToolActivationPolicy,
        validate_staged: S,
        validate_active: A,
    ) -> Result<(), ManagedToolError>
    where
        S: FnOnce(&Path) -> Result<(), ManagedToolValidationError>,
        A: FnOnce(&Path) -> Result<(), ManagedToolValidationError>,
    {
        validate_managed_relative_path(relative_destination)?;
        let canonical_payload =
            fs::canonicalize(&self.payload).map_err(|source| ManagedToolError::Io {
                path: self.payload.clone(),
                source,
            })?;
        let canonical_stage =
            fs::canonicalize(&self.path).map_err(|source| ManagedToolError::Io {
                path: self.path.clone(),
                source,
            })?;
        let expected_stage_parent = self
            .path
            .parent()
            .ok_or_else(|| ManagedToolError::UnsafeManagedPath(self.path.clone()))?;
        let canonical_stage_parent =
            fs::canonicalize(expected_stage_parent).map_err(|source| ManagedToolError::Io {
                path: expected_stage_parent.to_path_buf(),
                source,
            })?;
        let vapor_root = self
            .tools_root
            .parent()
            .ok_or_else(|| ManagedToolError::UnsafeManagedPath(self.tools_root.clone()))?;
        ensure_managed_directory(vapor_root, &self.provider_root)?;
        if fs::symlink_metadata(&self.path)
            .map_err(|source| ManagedToolError::Io {
                path: self.path.clone(),
                source,
            })?
            .file_type()
            .is_symlink()
            || !canonical_stage.starts_with(&canonical_stage_parent)
            || !canonical_payload.starts_with(&canonical_stage)
            || !fs::metadata(&canonical_payload)
                .map_err(|source| ManagedToolError::Io {
                    path: canonical_payload.clone(),
                    source,
                })?
                .is_dir()
        {
            return Err(ManagedToolError::UnsafeManagedPath(self.payload.clone()));
        }
        validate_staged(&canonical_payload).map_err(ManagedToolError::StagedValidation)?;

        let destination = self.tools_root.join(relative_destination);
        let parent_relative = relative_destination
            .parent()
            .unwrap_or_else(|| Path::new(""));
        if !parent_relative.as_os_str().is_empty() {
            let parent = self.tools_root.join(parent_relative);
            let vapor_root = self
                .tools_root
                .parent()
                .ok_or_else(|| ManagedToolError::UnsafeManagedPath(self.tools_root.clone()))?;
            ensure_managed_directory(vapor_root, &parent)?;
        }
        ensure_no_symlink_entry(&self.tools_root, &destination)?;

        let backup = self.path.join("previous");
        let destination_exists = match fs::symlink_metadata(&destination) {
            Ok(_) => true,
            Err(error) if error.kind() == io::ErrorKind::NotFound => false,
            Err(source) => {
                return Err(ManagedToolError::Io {
                    path: destination,
                    source,
                });
            }
        };
        if destination_exists && policy == ManagedToolActivationPolicy::PreserveExisting {
            return Err(ManagedToolError::DestinationExists(destination));
        }
        if destination_exists {
            let metadata =
                fs::symlink_metadata(&destination).map_err(|source| ManagedToolError::Io {
                    path: destination.clone(),
                    source,
                })?;
            if !metadata.is_dir() {
                return Err(ManagedToolError::UnsafeManagedPath(destination));
            }
            fs::rename(&destination, &backup).map_err(|source| ManagedToolError::Io {
                path: destination.clone(),
                source,
            })?;
        }

        if let Err(source) = fs::rename(&self.payload, &destination) {
            if destination_exists {
                if let Err(restore_source) = fs::rename(&backup, &destination) {
                    self.cleanup_on_drop = false;
                    return Err(ManagedToolError::RollbackFailed {
                        destination,
                        backup,
                        source: restore_source,
                    });
                }
            }
            return Err(ManagedToolError::Io {
                path: destination,
                source,
            });
        }

        if let Err(detail) = validate_active(&destination) {
            if let Err(cleanup_source) = fs::remove_dir_all(&destination) {
                if !destination_exists {
                    return Err(ManagedToolError::ActiveCleanupFailed {
                        destination,
                        source: cleanup_source,
                    });
                }
            }
            if destination_exists {
                if let Err(source) = fs::rename(&backup, &destination) {
                    self.cleanup_on_drop = false;
                    return Err(ManagedToolError::RollbackFailed {
                        destination,
                        backup,
                        source,
                    });
                }
            }
            return Err(ManagedToolError::ActiveValidation(detail));
        }

        if destination_exists {
            fs::remove_dir_all(&backup).map_err(|source| ManagedToolError::Io {
                path: backup,
                source,
            })?;
        }
        Ok(())
    }
}

impl Drop for ManagedToolStage {
    fn drop(&mut self) {
        if self.cleanup_on_drop {
            let _ = fs::remove_dir_all(&self.path);
        }
    }
}

fn validate_managed_relative_path(path: &Path) -> Result<(), ManagedToolError> {
    if path.as_os_str().is_empty()
        || path.is_absolute()
        || path
            .components()
            .any(|component| !matches!(component, std::path::Component::Normal(_)))
        || path.components().next().is_some_and(|component| {
            component
                .as_os_str()
                .to_string_lossy()
                .eq_ignore_ascii_case(".staging")
        })
    {
        return Err(ManagedToolError::InvalidManagedPath(path.to_path_buf()));
    }
    Ok(())
}

fn ensure_managed_directory(root: &Path, path: &Path) -> Result<(), ManagedToolError> {
    let relative = path
        .strip_prefix(root)
        .map_err(|_| ManagedToolError::UnsafeManagedPath(path.to_path_buf()))?;
    let mut current = root.to_path_buf();
    for component in relative.components() {
        let std::path::Component::Normal(name) = component else {
            return Err(ManagedToolError::UnsafeManagedPath(path.to_path_buf()));
        };
        current.push(name);
        match fs::symlink_metadata(&current) {
            Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_dir() => {
                return Err(ManagedToolError::UnsafeManagedPath(current));
            }
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                match fs::create_dir(&current) {
                    Ok(()) => {}
                    // Another setup process may have created this directory
                    // between our metadata check and mkdir. Re-read it below
                    // and still reject a link or non-directory entry.
                    Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                    Err(source) => {
                        return Err(ManagedToolError::Io {
                            path: current,
                            source,
                        });
                    }
                }
                let metadata =
                    fs::symlink_metadata(&current).map_err(|source| ManagedToolError::Io {
                        path: current.clone(),
                        source,
                    })?;
                if metadata.file_type().is_symlink() || !metadata.is_dir() {
                    return Err(ManagedToolError::UnsafeManagedPath(current));
                }
            }
            Err(source) => {
                return Err(ManagedToolError::Io {
                    path: current,
                    source,
                });
            }
        }
        let canonical = fs::canonicalize(&current).map_err(|source| ManagedToolError::Io {
            path: current.clone(),
            source,
        })?;
        if !canonical.starts_with(root) {
            return Err(ManagedToolError::UnsafeManagedPath(current));
        }
    }
    Ok(())
}

fn ensure_no_symlink_entry(root: &Path, path: &Path) -> Result<(), ManagedToolError> {
    let relative = path
        .strip_prefix(root)
        .map_err(|_| ManagedToolError::UnsafeManagedPath(path.to_path_buf()))?;
    let mut current = root.to_path_buf();
    for component in relative.components() {
        let std::path::Component::Normal(name) = component else {
            return Err(ManagedToolError::UnsafeManagedPath(path.to_path_buf()));
        };
        current.push(name);
        match fs::symlink_metadata(&current) {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                return Err(ManagedToolError::UnsafeManagedPath(current));
            }
            Ok(_) if current != path => {
                let metadata = fs::metadata(&current).map_err(|source| ManagedToolError::Io {
                    path: current.clone(),
                    source,
                })?;
                if !metadata.is_dir() {
                    return Err(ManagedToolError::UnsafeManagedPath(current));
                }
            }
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => break,
            Err(source) => {
                return Err(ManagedToolError::Io {
                    path: current,
                    source,
                });
            }
        }
    }
    Ok(())
}

impl ManagedToolRequest {
    pub fn new<I, S, C>(
        name: impl Into<String>,
        version: impl Into<String>,
        executable_names: I,
        required_capabilities: C,
    ) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
        C: IntoIterator<Item = HostCapability>,
    {
        Self {
            name: name.into(),
            version: version.into(),
            executable_names: executable_names.into_iter().map(Into::into).collect(),
            required_capabilities: required_capabilities.into_iter().collect(),
        }
    }

    pub fn matches_environment(&self, environment: &HostEnvironment) -> bool {
        self.required_capabilities
            .iter()
            .all(|capability| environment.has(*capability))
    }

    pub fn environment_key(&self) -> String {
        if self.required_capabilities.is_empty() {
            return "native".to_owned();
        }

        self.required_capabilities
            .iter()
            .map(|capability| capability.key())
            .collect::<Vec<_>>()
            .join("+")
    }

    pub fn install_root(&self, vapor_root: &Path, environment: &HostEnvironment) -> PathBuf {
        VaporRootLayout::from_root(vapor_root.to_path_buf())
            .tools()
            .join(&self.name)
            .join(&self.version)
            .join(environment.target.triple())
            .join(self.environment_key())
    }

    pub fn installed_executable(&self, root: &Path) -> Option<PathBuf> {
        find_executable(root, &self.executable_names)
    }
}

pub fn find_executable(path: &Path, executable_names: &[String]) -> Option<PathBuf> {
    if path.is_file() {
        return Some(path.to_path_buf());
    }

    if !path.is_dir() {
        return None;
    }

    for name in executable_names {
        let candidate = path.join(name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }

    None
}

/// Find a managed executable by checking its provider-owned locations in order.
///
/// This helper never consults the host `PATH`; callers must supply the roots
/// that their provider owns and trusts.
pub fn find_executable_in_roots<I, P>(roots: I, executable_names: &[String]) -> Option<PathBuf>
where
    I: IntoIterator<Item = P>,
    P: AsRef<Path>,
{
    roots
        .into_iter()
        .find_map(|root| find_executable(root.as_ref(), executable_names))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReleaseAssetStatus {
    Downloaded,
    Missing,
}

pub fn github_release_client() -> Result<Client, ManagedToolError> {
    Client::builder()
        .user_agent("Vapor managed external tools")
        .build()
        .map_err(ManagedToolError::Http)
}

/// Download one exact release asset and verify GitHub's SHA-256 digest before
/// promoting it into managed state.
///
/// `Missing` is intentionally distinct from an HTTP/integrity failure so a
/// provider may choose a principled fallback only when the artifact genuinely
/// has not been published.
pub fn download_verified_github_release_asset(
    client: &Client,
    repository: &str,
    tag: &str,
    asset_name: &str,
    destination: &Path,
    executable: bool,
) -> Result<ReleaseAssetStatus, ManagedToolError> {
    #[cfg(not(unix))]
    let _ = executable;

    let release_url = format!("https://api.github.com/repos/{repository}/releases/tags/{tag}");

    let response = client
        .get(&release_url)
        .header(reqwest::header::ACCEPT, GITHUB_API_ACCEPT)
        .header("X-GitHub-Api-Version", GITHUB_API_VERSION)
        .send()
        .map_err(ManagedToolError::Http)?;

    if response.status() == StatusCode::NOT_FOUND {
        return Ok(ReleaseAssetStatus::Missing);
    }

    let response = response
        .error_for_status()
        .map_err(ManagedToolError::Http)?;
    let body = response.text().map_err(ManagedToolError::Http)?;
    let release: GitHubRelease = serde_json::from_str(&body).map_err(ManagedToolError::Json)?;

    let Some(asset) = release
        .assets
        .into_iter()
        .find(|asset| asset.name == asset_name)
    else {
        return Ok(ReleaseAssetStatus::Missing);
    };

    let Some(expected_digest) = asset
        .digest
        .as_deref()
        .and_then(|digest| digest.strip_prefix("sha256:"))
    else {
        return Err(ManagedToolError::MissingDigest {
            repository: repository.to_owned(),
            tag: tag.to_owned(),
            asset: asset_name.to_owned(),
        });
    };

    let parent = destination
        .parent()
        .ok_or_else(|| ManagedToolError::InvalidDestination(destination.to_path_buf()))?;

    fs::create_dir_all(parent).map_err(|source| ManagedToolError::Io {
        path: parent.to_path_buf(),
        source,
    })?;

    let temporary = parent.join(format!(".{}.download-{}", asset_name, std::process::id()));

    let result = (|| {
        let bytes = client
            .get(&asset.browser_download_url)
            .send()
            .map_err(ManagedToolError::Http)?
            .error_for_status()
            .map_err(ManagedToolError::Http)?
            .bytes()
            .map_err(ManagedToolError::Http)?;

        fs::write(&temporary, &bytes).map_err(|source| ManagedToolError::Io {
            path: temporary.clone(),
            source,
        })?;

        let actual_digest = sha256_file(&temporary)?;
        if !actual_digest.eq_ignore_ascii_case(expected_digest) {
            return Err(ManagedToolError::DigestMismatch {
                asset: asset_name.to_owned(),
                expected: expected_digest.to_owned(),
                actual: actual_digest,
            });
        }

        #[cfg(unix)]
        if executable {
            use std::os::unix::fs::PermissionsExt;
            let mut permissions = fs::metadata(&temporary)
                .map_err(|source| ManagedToolError::Io {
                    path: temporary.clone(),
                    source,
                })?
                .permissions();
            permissions.set_mode(0o755);
            fs::set_permissions(&temporary, permissions).map_err(|source| {
                ManagedToolError::Io {
                    path: temporary.clone(),
                    source,
                }
            })?;
        }

        if destination.exists() {
            fs::remove_file(destination).map_err(|source| ManagedToolError::Io {
                path: destination.to_path_buf(),
                source,
            })?;
        }

        fs::rename(&temporary, destination).map_err(|source| ManagedToolError::Io {
            path: destination.to_path_buf(),
            source,
        })?;

        Ok(ReleaseAssetStatus::Downloaded)
    })();

    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }

    result
}

fn sha256_file(path: &Path) -> Result<String, ManagedToolError> {
    let mut file = fs::File::open(path).map_err(|source| ManagedToolError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    let mut context = ring::digest::Context::new(&ring::digest::SHA256);
    let mut buffer = [0_u8; 64 * 1024];

    loop {
        let count = file
            .read(&mut buffer)
            .map_err(|source| ManagedToolError::Io {
                path: path.to_path_buf(),
                source,
            })?;
        if count == 0 {
            break;
        }
        context.update(&buffer[..count]);
    }

    Ok(context
        .finish()
        .as_ref()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect())
}

/// Verify an installed tool archive against a pinned SHA-256 checksum.
pub fn verify_sha256_file(
    path: &Path,
    expected: &str,
    asset: &str,
) -> Result<(), ManagedToolError> {
    let actual = sha256_file(path)?;
    if actual.eq_ignore_ascii_case(expected) {
        Ok(())
    } else {
        Err(ManagedToolError::DigestMismatch {
            asset: asset.to_owned(),
            expected: expected.to_owned(),
            actual,
        })
    }
}

#[derive(Debug, Deserialize)]
struct GitHubRelease {
    assets: Vec<GitHubReleaseAsset>,
}

#[derive(Debug, Deserialize)]
struct GitHubReleaseAsset {
    name: String,
    browser_download_url: String,
    digest: Option<String>,
}

#[derive(Debug)]
pub enum ManagedToolError {
    Http(reqwest::Error),
    Json(serde_json::Error),
    Io {
        path: PathBuf,
        source: io::Error,
    },
    InvalidDestination(PathBuf),
    InvalidProviderId(String),
    InvalidManagedPath(PathBuf),
    UnsafeManagedPath(PathBuf),
    DestinationExists(PathBuf),
    StageCollision(String),
    StagedValidation(ManagedToolValidationError),
    ActiveValidation(ManagedToolValidationError),
    ActiveCleanupFailed {
        destination: PathBuf,
        source: io::Error,
    },
    RollbackFailed {
        destination: PathBuf,
        backup: PathBuf,
        source: io::Error,
    },
    MissingDigest {
        repository: String,
        tag: String,
        asset: String,
    },
    DigestTool {
        tool: &'static str,
        source: io::Error,
    },
    DigestToolFailed {
        tool: &'static str,
        status: String,
    },
    DigestOutput {
        tool: &'static str,
    },
    DigestMismatch {
        asset: String,
        expected: String,
        actual: String,
    },
}

impl fmt::Display for ManagedToolError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Http(error) => write!(formatter, "managed-tool HTTP request failed: {error}"),
            Self::Json(error) => write!(
                formatter,
                "managed-tool GitHub release metadata was invalid JSON: {error}"
            ),
            Self::Io { path, source } => {
                write!(formatter, "failed to access `{}`: {source}", path.display())
            }
            Self::InvalidDestination(path) => {
                write!(
                    formatter,
                    "managed-tool destination `{}` has no parent",
                    path.display()
                )
            }
            Self::InvalidProviderId(id) => write!(
                formatter,
                "managed-tool provider ID `{id}` must be a single safe path component"
            ),
            Self::InvalidManagedPath(path) => write!(
                formatter,
                "managed-tool destination `{}` must be a confined relative path",
                path.display()
            ),
            Self::UnsafeManagedPath(path) => write!(
                formatter,
                "managed-tool path `{}` crosses an unsafe filesystem entry",
                path.display()
            ),
            Self::DestinationExists(path) => write!(
                formatter,
                "managed-tool destination `{}` already exists and is preserved",
                path.display()
            ),
            Self::StageCollision(id) => write!(
                formatter,
                "could not allocate a unique staging directory for managed tool `{id}`"
            ),
            Self::StagedValidation(detail) => {
                write!(
                    formatter,
                    "managed-tool staged payload validation failed: {detail}"
                )
            }
            Self::ActiveValidation(detail) => {
                write!(
                    formatter,
                    "managed-tool active payload validation failed: {detail}"
                )
            }
            Self::ActiveCleanupFailed {
                destination,
                source,
            } => write!(
                formatter,
                "managed-tool validation failed and the unverified payload at `{}` could not be removed: {source}",
                destination.display()
            ),
            Self::RollbackFailed {
                destination,
                backup,
                source,
            } => write!(
                formatter,
                "managed-tool activation failed and the prior payload at `{}` could not be restored from `{}`: {source}",
                destination.display(),
                backup.display()
            ),
            Self::MissingDigest {
                repository,
                tag,
                asset,
            } => write!(
                formatter,
                "release asset `{repository}` / `{tag}` / `{asset}` has no SHA-256 digest"
            ),
            Self::DigestTool { tool, source } => {
                write!(
                    formatter,
                    "failed to start `{tool}` for artifact verification: {source}"
                )
            }
            Self::DigestToolFailed { tool, status } => {
                write!(
                    formatter,
                    "`{tool}` failed while verifying an artifact ({status})"
                )
            }
            Self::DigestOutput { tool } => {
                write!(
                    formatter,
                    "`{tool}` returned no recognizable SHA-256 digest"
                )
            }
            Self::DigestMismatch {
                asset,
                expected,
                actual,
            } => write!(
                formatter,
                "SHA-256 mismatch for `{asset}`: expected {expected}, got {actual}"
            ),
        }
    }
}

impl std::error::Error for ManagedToolError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Http(error) => Some(error),
            Self::Json(error) => Some(error),
            Self::Io { source, .. } => Some(source),
            Self::StagedValidation(source) | Self::ActiveValidation(source) => {
                Some(source.as_ref())
            }
            Self::ActiveCleanupFailed { source, .. } | Self::RollbackFailed { source, .. } => {
                Some(source)
            }
            Self::DigestTool { source, .. } => Some(source),
            _ => None,
        }
    }
}

#[cfg(test)]
mod lifecycle_tests {
    use super::{
        ManagedToolActivationPolicy, ManagedToolError, ManagedToolStage, ManagedToolValidationError,
    };
    use std::{fs, path::Path};

    fn stage(root: &Path) -> ManagedToolStage {
        ManagedToolStage::create(root, "unit-test-tool").unwrap()
    }

    fn payload(stage: &ManagedToolStage, contents: &str) {
        fs::create_dir(stage.payload_path()).unwrap();
        fs::write(stage.payload_path().join("tool.txt"), contents).unwrap();
    }

    #[test]
    fn stage_is_cleaned_up_after_drop() {
        let temporary = tempfile::tempdir().unwrap();
        let stage_path = {
            let stage = stage(temporary.path());
            let path = stage.path().to_path_buf();
            assert!(path.starts_with(temporary.path().join("tools/.staging/unit-test-tool")));
            path
        };
        assert!(!stage_path.exists());
    }

    #[test]
    fn provider_identity_and_destination_must_be_confined() {
        let temporary = tempfile::tempdir().unwrap();
        assert!(matches!(
            ManagedToolStage::create(temporary.path(), "../escape"),
            Err(ManagedToolError::InvalidProviderId(_))
        ));

        let mut stage = stage(temporary.path());
        payload(&stage, "new");
        assert!(matches!(
            stage.activate_directory(
                Path::new("../outside"),
                ManagedToolActivationPolicy::PreserveExisting,
                |_| Ok(()),
                |_| Ok(())
            ),
            Err(ManagedToolError::InvalidManagedPath(_))
        ));

        assert!(matches!(
            stage.activate_directory(
                Path::new(".STAGING/escape"),
                ManagedToolActivationPolicy::PreserveExisting,
                |_| Ok(()),
                |_| Ok(())
            ),
            Err(ManagedToolError::InvalidManagedPath(_))
        ));
    }

    #[test]
    fn preserve_existing_refuses_to_replace_any_entry() {
        let temporary = tempfile::tempdir().unwrap();
        let destination = temporary.path().join("tools/example");
        fs::create_dir_all(&destination).unwrap();
        fs::write(destination.join("keep.txt"), "existing").unwrap();
        let mut stage = stage(temporary.path());
        payload(&stage, "new");

        assert!(matches!(
            stage.activate_directory(
                Path::new("example"),
                ManagedToolActivationPolicy::PreserveExisting,
                |_| Ok(()),
                |_| Ok(())
            ),
            Err(ManagedToolError::DestinationExists(path)) if path == destination
        ));
        assert_eq!(
            fs::read_to_string(destination.join("keep.txt")).unwrap(),
            "existing"
        );
    }

    #[test]
    fn verified_replacement_rolls_back_if_post_activation_check_fails() {
        let temporary = tempfile::tempdir().unwrap();
        let destination = temporary.path().join("tools/example");
        fs::create_dir_all(&destination).unwrap();
        fs::write(destination.join("tool.txt"), "old").unwrap();
        let mut stage = stage(temporary.path());
        payload(&stage, "new");

        let result = stage.activate_directory(
            Path::new("example"),
            ManagedToolActivationPolicy::ReplaceVerified,
            |staged| {
                assert_eq!(fs::read_to_string(staged.join("tool.txt")).unwrap(), "new");
                Ok(())
            },
            |_| Err(Box::new(std::io::Error::other("health check failed"))),
        );
        assert!(matches!(result, Err(ManagedToolError::ActiveValidation(_))));
        assert_eq!(
            fs::read_to_string(destination.join("tool.txt")).unwrap(),
            "old"
        );
    }

    #[test]
    fn failed_rollback_keeps_the_previous_payload_for_recovery() {
        let temporary = tempfile::tempdir().unwrap();
        let destination = temporary.path().join("tools/example");
        fs::create_dir_all(&destination).unwrap();
        fs::write(destination.join("tool.txt"), "old").unwrap();
        let mut stage = stage(temporary.path());
        payload(&stage, "new");

        let result = stage.activate_directory(
            Path::new("example"),
            ManagedToolActivationPolicy::ReplaceVerified,
            |_| Ok(()),
            |active| {
                // Simulate an external filesystem change that prevents both
                // cleanup of the new payload and restoration to its path.
                fs::remove_dir_all(active).unwrap();
                fs::write(active, "occupying the destination").unwrap();
                Err(Box::new(std::io::Error::other("health check failed")))
            },
        );

        let ManagedToolError::RollbackFailed { backup, .. } = result.unwrap_err() else {
            panic!("expected a surfaced rollback failure");
        };
        assert_eq!(fs::read_to_string(backup.join("tool.txt")).unwrap(), "old");
        drop(stage);
        assert!(
            backup.exists(),
            "failed rollback must retain the only good copy"
        );
    }

    #[test]
    fn verified_replacement_promotes_new_payload_after_validation() {
        let temporary = tempfile::tempdir().unwrap();
        let destination = temporary.path().join("tools/example");
        fs::create_dir_all(&destination).unwrap();
        fs::write(destination.join("tool.txt"), "old").unwrap();
        let mut stage = stage(temporary.path());
        payload(&stage, "new");

        stage
            .activate_directory(
                Path::new("example"),
                ManagedToolActivationPolicy::ReplaceVerified,
                |installed| {
                    (fs::read_to_string(installed.join("tool.txt")).unwrap() == "new")
                        .then_some(())
                        .ok_or_else(|| {
                            Box::new(std::io::Error::other("unexpected staged payload"))
                                as ManagedToolValidationError
                        })
                },
                |installed| {
                    (fs::read_to_string(installed.join("tool.txt")).unwrap() == "new")
                        .then_some(())
                        .ok_or_else(|| {
                            Box::new(std::io::Error::other("unexpected installed payload"))
                                as ManagedToolValidationError
                        })
                },
            )
            .unwrap();
        assert_eq!(
            fs::read_to_string(destination.join("tool.txt")).unwrap(),
            "new"
        );
    }

    #[cfg(unix)]
    #[test]
    fn refuses_symlinked_provider_staging_root() {
        use std::os::unix::fs::symlink;

        let temporary = tempfile::tempdir().unwrap();
        let vapor_root = temporary.path().join("data");
        let outside = temporary.path().join("outside");
        fs::create_dir_all(&outside).unwrap();
        fs::create_dir_all(vapor_root.join("tools")).unwrap();
        symlink(&outside, vapor_root.join("tools/.staging")).unwrap();

        assert!(matches!(
            ManagedToolStage::create(&vapor_root, "example-tool"),
            Err(ManagedToolError::UnsafeManagedPath(_))
        ));
        assert_eq!(fs::read_dir(outside).unwrap().count(), 0);
    }

    #[cfg(unix)]
    #[test]
    fn refuses_symlinked_provider_activation_lock() {
        use std::os::unix::fs::symlink;

        let temporary = tempfile::tempdir().unwrap();
        let vapor_root = temporary.path().join("data");
        let outside = temporary.path().join("outside-lock");
        fs::write(&outside, "untouched").unwrap();
        let provider_root = vapor_root.join("tools/.staging/example-tool");
        fs::create_dir_all(&provider_root).unwrap();
        symlink(&outside, provider_root.join("activation.lock")).unwrap();

        assert!(matches!(
            ManagedToolStage::create(&vapor_root, "example-tool"),
            Err(ManagedToolError::UnsafeManagedPath(_))
        ));
        assert_eq!(fs::read_to_string(outside).unwrap(), "untouched");
    }

    #[test]
    fn provider_stages_serialize_until_the_first_transaction_finishes() {
        use std::{sync::mpsc, thread, time::Duration};

        let temporary = tempfile::tempdir().unwrap();
        let vapor_root = temporary.path().to_path_buf();
        let (first_created_tx, first_created_rx) = mpsc::channel();
        let (release_first_tx, release_first_rx) = mpsc::channel();
        let first_root = vapor_root.clone();
        let first = thread::spawn(move || {
            let stage = ManagedToolStage::create(&first_root, "unit-test-tool").unwrap();
            first_created_tx.send(()).unwrap();
            release_first_rx.recv().unwrap();
            drop(stage);
        });
        first_created_rx.recv().unwrap();

        let (second_created_tx, second_created_rx) = mpsc::channel();
        let second_root = vapor_root;
        let second = thread::spawn(move || {
            let stage = ManagedToolStage::create(&second_root, "unit-test-tool").unwrap();
            second_created_tx.send(()).unwrap();
            drop(stage);
        });

        assert!(
            second_created_rx
                .recv_timeout(Duration::from_millis(100))
                .is_err()
        );
        release_first_tx.send(()).unwrap();
        first.join().unwrap();
        second_created_rx
            .recv_timeout(Duration::from_secs(2))
            .unwrap();
        second.join().unwrap();
    }

    #[test]
    fn provider_stages_serialize_across_processes() {
        use std::{
            io::{BufRead, BufReader, Write},
            process::{Command, Stdio},
            sync::mpsc,
            thread,
            time::Duration,
        };

        const CHILD_ROOT: &str = "VAPOR_PROVIDER_LOCK_CHILD_ROOT";

        if let Some(root) = std::env::var_os(CHILD_ROOT) {
            println!("VAPOR_PROVIDER_LOCK_ATTEMPTING");
            std::io::stdout().flush().unwrap();
            let _stage = stage(Path::new(&root));
            println!("VAPOR_PROVIDER_LOCK_ACQUIRED");
            std::io::stdout().flush().unwrap();
            return;
        }

        let temporary = tempfile::tempdir().unwrap();
        let first = stage(temporary.path());
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "managed_tool::lifecycle_tests::provider_stages_serialize_across_processes",
                "--nocapture",
            ])
            .env(CHILD_ROOT, temporary.path())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let stdout = child.stdout.take().unwrap();
        let (line_tx, line_rx) = mpsc::channel();
        let reader = thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let Ok(line) = line else { break };
                if line_tx.send(line).is_err() {
                    break;
                }
            }
        });

        let receive_marker = |expected: &str| {
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            loop {
                let remaining = deadline.saturating_duration_since(std::time::Instant::now());
                let line = line_rx
                    .recv_timeout(remaining)
                    .expect("child process should report provider-lock progress before timeout");
                if line == expected {
                    return;
                }
            }
        };

        receive_marker("VAPOR_PROVIDER_LOCK_ATTEMPTING");
        assert!(
            line_rx.recv_timeout(Duration::from_millis(500)).is_err(),
            "a second process acquired the provider lock before the first transaction ended"
        );
        assert!(
            child.try_wait().unwrap().is_none(),
            "the child should remain blocked until the first transaction ends"
        );
        drop(first);
        receive_marker("VAPOR_PROVIDER_LOCK_ACQUIRED");

        let status = child.wait().unwrap();
        reader.join().unwrap();
        assert!(status.success(), "child provider-lock process failed");
    }

    #[test]
    fn simultaneous_first_use_creates_managed_roots_without_losing_a_race() {
        use std::{sync::Barrier, thread};

        let temporary = tempfile::tempdir().unwrap();
        let vapor_root = temporary.path().join("brand-new-user-data");
        let start = std::sync::Arc::new(Barrier::new(8));
        let workers: Vec<_> = (0..8)
            .map(|_| {
                let start = start.clone();
                let vapor_root = vapor_root.clone();
                thread::spawn(move || {
                    start.wait();
                    let stage = ManagedToolStage::create(&vapor_root, "cold-start-tool").unwrap();
                    drop(stage);
                })
            })
            .collect();

        for worker in workers {
            worker.join().unwrap();
        }
        assert!(vapor_root.join("tools/.staging/cold-start-tool").is_dir());
    }
}
