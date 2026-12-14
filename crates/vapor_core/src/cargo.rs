//! Cargo inspection and realization of Rust-backed Vapor Content.
//!
//! Vapor decides semantic Content identity and dependency structure.
//! Cargo describes and executes the physical Rust package/build graph.

use crate::{
    ContentKind, ContentVersionId, LocalCatalog, LocalContent, ManagedToolchain,
    ResolvedComposition, ToolchainError, VaporWorkspace,
};
use ring::digest::{self, SHA256};
use semver::Version;
use serde::Deserialize;
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};
use std::process::ExitStatus;

const APP_PACKAGE: &str = "vapor-generated-app";
const APP_BINARY: &str = "vapor-app";

/// Return the stable, opaque cache identity for a Cargo workspace declared by
/// a Vapor Workspace. The identifier is independent of checkout location and
/// project display name.
pub fn stable_workspace_project_id(
    workspace_identity: &str,
    relative_manifest_path: &Path,
) -> Result<String, WorkspaceCargoPathError> {
    if workspace_identity.trim().is_empty() {
        return Err(WorkspaceCargoPathError::EmptyWorkspaceIdentity);
    }

    let relative_path = normalized_relative_manifest(relative_manifest_path)?;
    let mut identity = b"vapor-cargo-workspace-v1\0".to_vec();
    append_identity_field(&mut identity, workspace_identity.as_bytes());
    append_identity_field(&mut identity, relative_path.as_bytes());

    let digest = digest::digest(&SHA256, &identity);
    Ok(digest
        .as_ref()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect())
}

/// Resolve the shared Cargo target parent for one supported build host.
/// `runtime_target` is validated but deliberately does not add another Vapor
/// directory: the workspace target root is shared, and Cargo owns its
/// explicit target-triple/profile layout beneath it.
pub fn cargo_snapshot_parent(
    vapor_root: &Path,
    build_host: &str,
    runtime_target: &str,
) -> Result<PathBuf, WorkspaceCargoPathError> {
    let build_host_component = crate::target::cargo_host_component(build_host)
        .ok_or_else(|| WorkspaceCargoPathError::InvalidTarget(build_host.to_owned()))?;
    crate::target::cargo_cache_component(runtime_target)
        .ok_or_else(|| WorkspaceCargoPathError::InvalidTarget(runtime_target.to_owned()))?;
    Ok(
        vapor_product_layout::VaporRootLayout::from_root(vapor_root.to_path_buf())
            .cargo_targets()
            .join(build_host_component),
    )
}

/// Return the operating-system directory containing this host's Cargo target
/// trees. Only explicitly supported Vapor toolchain hosts are accepted.
pub fn cargo_host_targets_root(
    vapor_root: &Path,
    build_host: &str,
) -> Result<PathBuf, WorkspaceCargoPathError> {
    let component = crate::target::cargo_host_component(build_host)
        .ok_or_else(|| WorkspaceCargoPathError::InvalidTarget(build_host.to_owned()))?;
    Ok(
        vapor_product_layout::VaporRootLayout::from_root(vapor_root.to_path_buf())
            .cargo_targets()
            .join(component),
    )
}

/// Hold a workspace's Cargo targets against concurrent workspace builds,
/// cache cleanup, or whole-snapshot replacement.
///
/// The host lock is shared so unrelated Cargo workspaces remain concurrent;
/// the workspace lock is exclusive so two operations cannot mutate the same
/// workspace's target trees at once. Whole-snapshot restore/activation must
/// acquire the exclusive host lock from [`lock_cargo_snapshot_host`].
pub fn lock_cargo_workspace(
    vapor_root: &Path,
    build_host: &str,
    project_id: &str,
) -> io::Result<CargoWorkspaceLock> {
    validate_target_segment(build_host).map_err(invalid_lock_path)?;
    if project_id != "core"
        && (project_id.len() != 64 || !project_id.bytes().all(|byte| byte.is_ascii_hexdigit()))
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("invalid Cargo workspace project id `{project_id}`"),
        ));
    }

    let lock_root = crate::VaporRootLayout::from_root(vapor_root.to_path_buf())
        .build_locks()
        .join(build_host);
    ensure_lock_directory_chain(vapor_root, &lock_root)?;
    ensure_lock_directory_chain(vapor_root, &lock_root.join("projects"))?;

    loop {
        let host_lock = open_lock_file(&lock_root.join("host.lock"))?;
        host_lock.lock_shared()?;
        let workspace_lock = open_lock_file(
            &lock_root
                .join("projects")
                .join(format!("{project_id}.lock")),
        )?;
        workspace_lock.lock()?;

        match crate::build_snapshot::has_pending_snapshot_activation(vapor_root, build_host) {
            Ok(false) => {
                return Ok(CargoWorkspaceLock {
                    _host: host_lock,
                    _workspace: workspace_lock,
                });
            }
            Ok(true) => {
                drop(workspace_lock);
                drop(host_lock);
                let _exclusive = lock_cargo_snapshot_host(vapor_root, build_host)?;
                crate::build_snapshot::recover_snapshot_activations_under_lock(
                    vapor_root, build_host,
                )
                .map_err(|error| io::Error::new(io::ErrorKind::Other, error))?;
            }
            Err(error) => {
                return Err(io::Error::new(io::ErrorKind::Other, error));
            }
        }
    }
}

/// Exclusively lock a build host while preparing or atomically activating a
/// replacement snapshot. This blocks all Cargo work on that host until the
/// transition is complete, including operations for a newly introduced target.
pub fn lock_cargo_snapshot_host(
    vapor_root: &Path,
    build_host: &str,
) -> io::Result<CargoSnapshotHostLock> {
    validate_target_segment(build_host).map_err(invalid_lock_path)?;
    let lock_root = crate::VaporRootLayout::from_root(vapor_root.to_path_buf())
        .build_locks()
        .join(build_host);
    ensure_lock_directory_chain(vapor_root, &lock_root)?;
    let lock = open_lock_file(&lock_root.join("host.lock"))?;
    lock.lock()?;
    Ok(CargoSnapshotHostLock {
        _host: lock,
        vapor_root: vapor_root.to_path_buf(),
        build_host: build_host.to_owned(),
    })
}

/// RAII guard for a workspace's shared snapshot-parent and exclusive target
/// locks. Dropping it releases both locks.
#[derive(Debug)]
pub struct CargoWorkspaceLock {
    _host: File,
    _workspace: File,
}

/// Exclusive cross-process guard for replacing or recovering Cargo snapshots
/// on one compiler host. Keep it alive through the complete transition.
#[derive(Debug)]
pub struct CargoSnapshotHostLock {
    _host: File,
    vapor_root: PathBuf,
    build_host: String,
}

impl CargoSnapshotHostLock {
    pub(crate) fn covers(&self, vapor_root: &Path, build_host: &str) -> bool {
        self.vapor_root == vapor_root && self.build_host == build_host
    }
}

fn invalid_lock_path(error: WorkspaceCargoPathError) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, error)
}

fn ensure_lock_directory_chain(root: &Path, leaf: &Path) -> io::Result<()> {
    let relative = leaf.strip_prefix(root).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "Cargo lock directory escaped Vapor root",
        )
    })?;
    let root_metadata = fs::symlink_metadata(root)?;
    if !root_metadata.is_dir() || root_metadata.file_type().is_symlink() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("Vapor root is not a real directory: {}", root.display()),
        ));
    }

    let mut current = root.to_path_buf();
    for component in relative.components() {
        let std::path::Component::Normal(name) = component else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Cargo lock directory contains an unsafe path component",
            ));
        };
        current.push(name);
        match fs::create_dir(&current) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
        let metadata = fs::symlink_metadata(&current)?;
        if !metadata.is_dir() || metadata.file_type().is_symlink() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "Cargo lock path is not a real directory: {}",
                    current.display()
                ),
            ));
        }
    }
    Ok(())
}

fn open_lock_file(path: &Path) -> io::Result<File> {
    if let Ok(metadata) = fs::symlink_metadata(path) {
        if !metadata.is_file() || metadata.file_type().is_symlink() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("Cargo lock path is not a regular file: {}", path.display()),
            ));
        }
    }
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(path)?;
    let metadata = fs::symlink_metadata(path)?;
    if !metadata.is_file() || metadata.file_type().is_symlink() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("Cargo lock path is not a regular file: {}", path.display()),
        ));
    }
    Ok(file)
}

/// Resolve a Cargo target root reserved for Vapor Core's own native work.
pub fn core_cargo_target_dir(
    vapor_root: &Path,
    build_host: &str,
    runtime_target: &str,
) -> Result<PathBuf, WorkspaceCargoPathError> {
    Ok(cargo_snapshot_parent(vapor_root, build_host, runtime_target)?.join("core"))
}

/// Resolve one isolated workspace Cargo target root within the shared snapshot
/// parent. The root is shared across runtime targets and Cargo profiles; Cargo
/// owns those dimensions beneath it.
pub fn workspace_cargo_target_dir(
    vapor_root: &Path,
    build_host: &str,
    runtime_target: &str,
    project_id: &str,
) -> Result<PathBuf, WorkspaceCargoPathError> {
    if project_id.len() != 64 || !project_id.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(WorkspaceCargoPathError::InvalidProjectId(
            project_id.to_owned(),
        ));
    }
    Ok(cargo_snapshot_parent(vapor_root, build_host, runtime_target)?.join(project_id))
}

fn normalized_relative_manifest(path: &Path) -> Result<String, WorkspaceCargoPathError> {
    if path.is_absolute() {
        return Err(WorkspaceCargoPathError::InvalidManifestPath(
            path.to_path_buf(),
        ));
    }
    let mut parts = Vec::new();
    for component in path.components() {
        let std::path::Component::Normal(part) = component else {
            return Err(WorkspaceCargoPathError::InvalidManifestPath(
                path.to_path_buf(),
            ));
        };
        let part = part
            .to_str()
            .ok_or_else(|| WorkspaceCargoPathError::InvalidManifestPath(path.to_path_buf()))?;
        parts.push(part);
    }
    if parts.is_empty() || parts.last() != Some(&"Cargo.toml") {
        return Err(WorkspaceCargoPathError::InvalidManifestPath(
            path.to_path_buf(),
        ));
    }
    Ok(parts.join("/"))
}

fn append_identity_field(identity: &mut Vec<u8>, field: &[u8]) {
    identity.extend_from_slice(&(field.len() as u64).to_be_bytes());
    identity.extend_from_slice(field);
}

pub(crate) fn validate_target_segment(target: &str) -> Result<(), WorkspaceCargoPathError> {
    if target.is_empty()
        || !target
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.'))
    {
        return Err(WorkspaceCargoPathError::InvalidTarget(target.to_owned()));
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorkspaceCargoPathError {
    EmptyWorkspaceIdentity,
    InvalidManifestPath(PathBuf),
    InvalidTarget(String),
    InvalidProjectId(String),
}

impl fmt::Display for WorkspaceCargoPathError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptyWorkspaceIdentity => formatter.write_str("workspace identity is empty"),
            Self::InvalidManifestPath(path) => write!(
                formatter,
                "expected a relative Cargo manifest path within the Vapor Workspace, got `{}`",
                path.display()
            ),
            Self::InvalidTarget(target) => write!(
                formatter,
                "invalid build-host or runtime-target path segment `{target}`"
            ),
            Self::InvalidProjectId(project_id) => write!(
                formatter,
                "invalid opaque Cargo workspace project id `{project_id}`"
            ),
        }
    }
}

impl std::error::Error for WorkspaceCargoPathError {}

/// Cargo-native description of the package physically associated with one
/// locally available Vapor Content artifact.
///
/// Cargo identifiers here are realization-domain information. They are not
/// Vapor semantic identity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CargoPackageInspection {
    /// Opaque Cargo package identifier as reported by Cargo metadata.
    pub id: String,

    pub name: String,
    pub version: Version,
    pub manifest_path: PathBuf,
    pub workspace_root: PathBuf,
    pub targets: Vec<CargoTargetInspection>,
}

impl CargoPackageInspection {
    pub fn library_targets(&self) -> impl Iterator<Item = &CargoTargetInspection> {
        self.targets
            .iter()
            .filter(|target| target.is_rust_library())
    }

    pub fn has_library_target(&self) -> bool {
        self.library_targets().next().is_some()
    }
}

/// One Rust target reported by Cargo metadata.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CargoTargetInspection {
    pub name: String,
    pub kind: Vec<String>,
    pub crate_types: Vec<String>,
    pub src_path: PathBuf,
}

impl CargoTargetInspection {
    /// Whether this target provides a Rust-linkable library-style interface.
    pub fn is_rust_library(&self) -> bool {
        self.kind
            .iter()
            .any(|kind| matches!(kind.as_str(), "lib" | "proc-macro"))
    }
}

/// Inspect the physical Cargo package associated with one locally discovered
/// Vapor Content project.
///
/// This intentionally asks Cargo rather than manually reconstructing Cargo's
/// workspace/package model.
///
/// Current mapping rule:
///
/// 1. Prefer the package whose manifest is exactly the Content project's
///    `Cargo.toml`.
/// 2. If the supplied Cargo manifest describes a workspace containing exactly
///    one package, use that package.
/// 3. Otherwise report ambiguity.
///
/// Explicit multi-package Vapor-to-Cargo mapping remains future pressure.
pub fn inspect_local_cargo_package(
    content: &LocalContent,
) -> Result<CargoPackageInspection, CargoInspectionError> {
    let manifest_path = content.root.join("Cargo.toml");

    if !manifest_path.is_file() {
        return Err(CargoInspectionError::MissingCargoManifest {
            identity: content.version_id(),
            path: manifest_path,
        });
    }

    let manifest_path =
        fs::canonicalize(&manifest_path).map_err(|source| CargoInspectionError::Io {
            path: manifest_path.clone(),
            source,
        })?;

    let workspace =
        VaporWorkspace::discover_from(&content.root).map_err(ToolchainError::Workspace)?;
    let toolchain = ManagedToolchain::for_workspace(&workspace)?;

    let output = toolchain
        .cargo_command()?
        .arg("metadata")
        .args(["--format-version", "1", "--no-deps"])
        .arg("--manifest-path")
        .arg(&manifest_path)
        .current_dir(&content.root)
        .output()
        .map_err(|source| CargoInspectionError::Io {
            path: manifest_path.clone(),
            source,
        })?;

    if !output.status.success() {
        return Err(CargoInspectionError::CargoMetadataFailed {
            manifest_path,
            status: output.status,
            stderr: String::from_utf8_lossy(&output.stderr).trim().to_owned(),
        });
    }

    let metadata: CargoMetadataDocument =
        serde_json::from_slice(&output.stdout).map_err(|source| {
            CargoInspectionError::InvalidCargoMetadata {
                manifest_path: manifest_path.clone(),
                source,
            }
        })?;
    let workspace_root = metadata.workspace_root.clone();

    let package = select_content_package(content, &manifest_path, &metadata)?;

    Ok(CargoPackageInspection {
        id: package.id.clone(),
        name: package.name.clone(),
        version: package.version.clone(),
        manifest_path: package.manifest_path.clone(),
        workspace_root,
        targets: package
            .targets
            .iter()
            .map(|target| CargoTargetInspection {
                name: target.name.clone(),
                kind: target.kind.clone(),
                crate_types: target.crate_types.clone(),
                src_path: target.src_path.clone(),
            })
            .collect(),
    })
}

fn select_content_package<'a>(
    content: &LocalContent,
    manifest_path: &Path,
    metadata: &'a CargoMetadataDocument,
) -> Result<&'a CargoMetadataPackage, CargoInspectionError> {
    let exact: Vec<_> = metadata
        .packages
        .iter()
        .filter(|package| cargo_paths_match(&package.manifest_path, manifest_path))
        .collect();

    if let [package] = exact.as_slice() {
        return Ok(*package);
    }

    if exact.is_empty()
        && let [package] = metadata.packages.as_slice()
    {
        return Ok(package);
    }

    Err(CargoInspectionError::AmbiguousCargoPackage {
        identity: content.version_id(),
        manifest_path: manifest_path.to_path_buf(),
        packages: metadata
            .packages
            .iter()
            .map(|package| {
                format!(
                    "{} {} ({})",
                    package.name,
                    package.version,
                    package.manifest_path.display()
                )
            })
            .collect(),
    })
}

fn cargo_paths_match(left: &Path, right: &Path) -> bool {
    let left = fs::canonicalize(left).unwrap_or_else(|_| left.to_path_buf());
    let right = fs::canonicalize(right).unwrap_or_else(|_| right.to_path_buf());

    left == right
}

#[derive(Clone, Debug, Deserialize)]
struct CargoMetadataDocument {
    packages: Vec<CargoMetadataPackage>,
    workspace_root: PathBuf,
}

#[derive(Clone, Debug, Deserialize)]
struct CargoMetadataPackage {
    id: String,
    name: String,
    version: Version,
    manifest_path: PathBuf,
    targets: Vec<CargoMetadataTarget>,
}

#[derive(Clone, Debug, Deserialize)]
struct CargoMetadataTarget {
    name: String,
    kind: Vec<String>,
    crate_types: Vec<String>,
    src_path: PathBuf,
}

#[derive(Debug)]
pub enum CargoInspectionError {
    MissingCargoManifest {
        identity: ContentVersionId,
        path: PathBuf,
    },

    AmbiguousCargoPackage {
        identity: ContentVersionId,
        manifest_path: PathBuf,
        packages: Vec<String>,
    },

    InvalidCargoMetadata {
        manifest_path: PathBuf,
        source: serde_json::Error,
    },

    Toolchain(ToolchainError),

    Io {
        path: PathBuf,
        source: io::Error,
    },

    CargoMetadataFailed {
        manifest_path: PathBuf,
        status: ExitStatus,
        stderr: String,
    },
}

impl From<ToolchainError> for CargoInspectionError {
    fn from(error: ToolchainError) -> Self {
        Self::Toolchain(error)
    }
}

impl fmt::Display for CargoInspectionError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingCargoManifest { identity, path } => {
                write!(
                    formatter,
                    "Rust-backed Vapor Content `{identity}` has no Cargo manifest at `{}`",
                    path.display()
                )
            }

            Self::AmbiguousCargoPackage {
                identity,
                manifest_path,
                packages,
            } => {
                write!(
                    formatter,
                    "cannot infer which Cargo package realizes `{identity}` from `{}`",
                    manifest_path.display()
                )?;

                if packages.is_empty() {
                    formatter.write_str(": Cargo reported no packages")
                } else {
                    formatter.write_str("; candidate packages: ")?;

                    for (index, package) in packages.iter().enumerate() {
                        if index > 0 {
                            formatter.write_str(", ")?;
                        }

                        formatter.write_str(package)?;
                    }

                    Ok(())
                }
            }

            Self::InvalidCargoMetadata {
                manifest_path,
                source,
            } => {
                write!(
                    formatter,
                    "Cargo returned invalid metadata for `{}`: {source}",
                    manifest_path.display()
                )
            }

            Self::Toolchain(error) => write!(formatter, "{error}"),

            Self::Io { path, source } => {
                write!(
                    formatter,
                    "failed to inspect `{}`: {source}",
                    path.display()
                )
            }

            Self::CargoMetadataFailed {
                manifest_path,
                status,
                stderr,
            } => {
                write!(
                    formatter,
                    "Cargo metadata failed for `{}` with {status}",
                    manifest_path.display()
                )?;

                if !stderr.is_empty() {
                    write!(formatter, ": {stderr}")?;
                }

                Ok(())
            }
        }
    }
}

impl std::error::Error for CargoInspectionError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::InvalidCargoMetadata { source, .. } => Some(source),
            Self::Toolchain(error) => Some(error),
            Self::Io { source, .. } => Some(source),
            _ => None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct CargoRealization {
    pub root: PathBuf,
    pub manifest_path: PathBuf,
    pub target_dir: PathBuf,
    toolchain: ManagedToolchain,
}

pub fn generate_local_cargo_realization(
    source_root: impl AsRef<Path>,
    catalog: &LocalCatalog,
    composition: &ResolvedComposition,
) -> Result<CargoRealization, CargoRealizationError> {
    let source_root = source_root.as_ref();
    let workspace =
        VaporWorkspace::discover_from(source_root).map_err(ToolchainError::Workspace)?;
    let toolchain = ManagedToolchain::for_workspace(&workspace)?;
    let packages = AppPackages::from_composition(catalog, composition)?;

    let root = crate::VaporRootLayout::from_root(toolchain.data_root.clone())
        .extraction_cache()
        .join("compositions")
        .join(filesystem_name(&composition.root));
    let target_dir = cargo_realization_target_dir(
        &toolchain.data_root,
        toolchain.host_triple,
        toolchain.build_target,
    );

    let source = root.join("src");

    fs::create_dir_all(&source).map_err(|error| io_error(&source, error))?;

    let manifest_path = root.join("Cargo.toml");

    write(&manifest_path, &packages.cargo_manifest())?;

    write(&source.join("lib.rs"), GENERATED_LIBRARY)?;

    write(&source.join("main.rs"), GENERATED_MAIN)?;

    packages.seed_shared_workspace_lockfile(&root)?;

    Ok(CargoRealization {
        root,
        manifest_path,
        target_dir,
        toolchain,
    })
}

pub fn build_cargo_realization(
    realization: &CargoRealization,
) -> Result<(), CargoRealizationError> {
    run_cargo(realization, "build", &[])
}

pub fn run_cargo_realization(realization: &CargoRealization) -> Result<(), CargoRealizationError> {
    run_cargo(realization, "run", &["--quiet", "--bin", APP_BINARY])
}

fn run_cargo(
    realization: &CargoRealization,
    operation: &'static str,
    arguments: &[&str],
) -> Result<(), CargoRealizationError> {
    let _cache_lock = lock_cargo_workspace(
        &realization.toolchain.data_root,
        realization.toolchain.host_triple,
        "core",
    )
    .map_err(|error| io_error(&realization.manifest_path, error))?;
    let mut command = realization.toolchain.cargo_command()?;
    crate::cross_target_toolchain::configure_runtime_target_linker_env(
        &mut command,
        &realization.toolchain.data_root,
        realization.toolchain.build_target,
    )
    .map_err(|error| CargoRealizationError::CrossToolchain(error.to_string()))?;
    let status = command
        .arg(operation)
        .args(arguments)
        .arg("--manifest-path")
        .arg("Cargo.toml")
        .env("CARGO_TARGET_DIR", &realization.target_dir)
        .current_dir(&realization.root)
        .status()
        .map_err(|error| io_error(&realization.manifest_path, error))?;

    if status.success() {
        Ok(())
    } else {
        Err(CargoRealizationError::CargoFailed { operation, status })
    }
}

fn cargo_realization_target_dir(
    vapor_root: &Path,
    build_host: &str,
    runtime_target: &str,
) -> PathBuf {
    core_cargo_target_dir(vapor_root, build_host, runtime_target)
        .expect("managed Rust target is a safe path segment")
}

struct AppPackages {
    engine: RustPackage,
    game: RustPackage,
}

impl AppPackages {
    fn from_composition(
        catalog: &LocalCatalog,
        composition: &ResolvedComposition,
    ) -> Result<Self, CargoRealizationError> {
        let mod_count = composition
            .nodes
            .values()
            .filter(|node| {
                matches!(
                    node.kind,
                    ContentKind::EngineMod | ContentKind::GameMod | ContentKind::ExtensionMod
                )
            })
            .count();

        if mod_count != 0 {
            return Err(CargoRealizationError::UnsupportedModCount { count: mod_count });
        }

        Ok(Self {
            engine: RustPackage::load(local(catalog, &composition.effective_engine)?)?,
            game: RustPackage::load(local(catalog, &composition.effective_game)?)?,
        })
    }

    fn cargo_manifest(&self) -> String {
        format!(
            r#"[package]
name = "{APP_PACKAGE}"
version = "0.0.0"
edition = "2024"
publish = false

[lib]
name = "vapor_app"
path = "src/lib.rs"

[[bin]]
name = "{APP_BINARY}"
path = "src/main.rs"

[dependencies]
engine = {engine}
game = {game}

[workspace]
"#,
            engine = self.engine.dependency(),
            game = self.game.dependency(),
        )
    }

    fn seed_shared_workspace_lockfile(
        &self,
        realization_root: &Path,
    ) -> Result<(), CargoRealizationError> {
        if self.engine.workspace_root != self.game.workspace_root {
            return Ok(());
        }

        let source = self.engine.workspace_root.join("Cargo.lock");

        if !source.is_file() {
            return Ok(());
        }

        let destination = realization_root.join("Cargo.lock");

        fs::copy(&source, &destination).map_err(|error| io_error(&destination, error))?;

        Ok(())
    }
}

struct RustPackage {
    name: String,
    root: PathBuf,
    workspace_root: PathBuf,
    version: Version,
}

impl RustPackage {
    fn load(content: &LocalContent) -> Result<Self, CargoRealizationError> {
        let package = inspect_local_cargo_package(content)?;

        let root =
            fs::canonicalize(&content.root).map_err(|error| io_error(&content.root, error))?;

        let workspace_root = fs::canonicalize(&package.workspace_root)
            .map_err(|error| io_error(&package.workspace_root, error))?;

        Ok(Self {
            name: package.name,
            root,
            workspace_root,
            version: content.manifest.content.version.clone(),
        })
    }

    fn dependency(&self) -> String {
        format!(
            "{{ package = {}, path = {}, version = {} }}",
            toml_string(&self.name),
            toml_string(self.root.to_string_lossy()),
            toml_string(format!("={}", self.version)),
        )
    }
}

fn local<'a>(
    catalog: &'a LocalCatalog,
    identity: &ContentVersionId,
) -> Result<&'a LocalContent, CargoRealizationError> {
    catalog
        .get(identity)
        .ok_or_else(|| CargoRealizationError::MissingLocalContent {
            identity: identity.clone(),
        })
}

fn write(path: &Path, contents: &str) -> Result<(), CargoRealizationError> {
    fs::write(path, contents).map_err(|error| io_error(path, error))
}

fn io_error(path: &Path, source: io::Error) -> CargoRealizationError {
    CargoRealizationError::Io {
        path: path.to_path_buf(),
        source,
    }
}

fn toml_string(value: impl AsRef<str>) -> String {
    toml::Value::String(value.as_ref().to_owned()).to_string()
}

fn filesystem_name(identity: &ContentVersionId) -> String {
    identity
        .to_string()
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() || matches!(character, '-' | '_' | '.') {
                character
            } else {
                '-'
            }
        })
        .collect()
}

const GENERATED_LIBRARY: &str = r#"//! Generated static Vapor App Composition.

pub fn run() {
    engine::run(|app| {
        game::install(app);
    });
}
"#;

const GENERATED_MAIN: &str = r#"fn main() {
    vapor_app::run();
}
"#;

#[derive(Debug)]
pub enum CargoRealizationError {
    MissingLocalContent {
        identity: ContentVersionId,
    },

    UnsupportedModCount {
        count: usize,
    },

    CargoInspection(CargoInspectionError),

    Toolchain(ToolchainError),

    CrossToolchain(String),

    Io {
        path: PathBuf,
        source: io::Error,
    },

    CargoFailed {
        operation: &'static str,
        status: ExitStatus,
    },
}

impl From<CargoInspectionError> for CargoRealizationError {
    fn from(error: CargoInspectionError) -> Self {
        Self::CargoInspection(error)
    }
}

impl From<ToolchainError> for CargoRealizationError {
    fn from(error: ToolchainError) -> Self {
        Self::Toolchain(error)
    }
}

impl fmt::Display for CargoRealizationError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingLocalContent { identity } => {
                write!(
                    formatter,
                    "resolved Vapor Content `{identity}` is not locally available"
                )
            }

            Self::UnsupportedModCount { count } => {
                write!(
                    formatter,
                    "static Cargo realization does not support Mods yet, but the resolved composition contains {count}"
                )
            }

            Self::CargoInspection(error) => write!(formatter, "{error}"),

            Self::Toolchain(error) => {
                write!(formatter, "{error}")
            }

            Self::CrossToolchain(error) => write!(formatter, "{error}"),

            Self::Io { path, source } => {
                write!(formatter, "failed to access `{}`: {source}", path.display())
            }

            Self::CargoFailed { operation, status } => {
                write!(formatter, "Cargo `{operation}` failed with {status}")
            }
        }
    }
}

impl std::error::Error for CargoRealizationError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::CargoInspection(error) => Some(error),
            Self::Toolchain(error) => Some(error),
            Self::Io { source, .. } => Some(source),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn content_version_becomes_filesystem_name() {
        let identity = ContentVersionId {
            id: "ghf-studios/example/packagepack".parse().unwrap(),
            version: Version::parse("1.2.3").unwrap(),
        };

        assert_eq!(
            filesystem_name(&identity),
            "ghf-studios-example-packagepack-1.2.3"
        );
    }

    #[test]
    fn cargo_realization_target_uses_vapor_managed_cache() {
        let vapor_root = Path::new("/vapor-user-data");

        assert_eq!(
            cargo_realization_target_dir(
                vapor_root,
                "x86_64-unknown-linux-gnu",
                "x86_64-unknown-linux-gnu"
            ),
            Path::new("/vapor-user-data/targets/linux/core")
        );
    }

    #[test]
    fn cargo_roots_use_os_and_workspace_identity_while_preserving_triples() {
        let vapor_root = Path::new("/vapor-user-data");
        let windows_host = "x86_64-pc-windows-msvc";
        let windows_runtime = crate::target::WINDOWS_GNU_TARGET;
        let project_id = "a".repeat(64);

        assert_eq!(
            cargo_snapshot_parent(vapor_root, windows_host, windows_runtime).unwrap(),
            Path::new("/vapor-user-data/targets/windows")
        );
        assert_eq!(
            workspace_cargo_target_dir(vapor_root, windows_host, windows_runtime, &project_id)
                .unwrap(),
            Path::new(&format!("/vapor-user-data/targets/windows/{project_id}"))
        );
        assert_eq!(
            workspace_cargo_target_dir(
                vapor_root,
                windows_host,
                crate::target::LINUX_GNU_TARGET,
                &project_id
            )
            .unwrap(),
            Path::new(&format!("/vapor-user-data/targets/windows/{project_id}")),
            "cross-target builds reuse the workspace root; Cargo separates target triples"
        );
        assert_eq!(
            cargo_host_targets_root(vapor_root, windows_host).unwrap(),
            Path::new("/vapor-user-data/targets/windows")
        );
    }

    #[test]
    fn snapshot_host_lock_is_bound_to_its_vapor_root_and_host() {
        let first_root = tempfile::tempdir().expect("first Vapor root root");
        let other_root = tempfile::tempdir().expect("other Vapor root root");
        let host = "x86_64-unknown-linux-gnu";
        let lock = lock_cargo_snapshot_host(first_root.path(), host).expect("host lock");

        assert!(lock.covers(first_root.path(), host));
        assert!(!lock.covers(other_root.path(), host));
        assert!(!lock.covers(first_root.path(), "aarch64-unknown-linux-gnu"));
    }

    #[test]
    fn windows_gnullvm_cargo_outputs_use_the_managed_compiler_host() {
        let vapor_root = Path::new("/vapor-user-data");
        let host = crate::HostTarget::WINDOWS_X86_64_GNULLVM;
        let project_id = "a".repeat(64);
        let core_root = cargo_realization_target_dir(
            vapor_root,
            host.rustup_host_triple().unwrap(),
            host.triple(),
        );
        let project_root = workspace_cargo_target_dir(
            vapor_root,
            host.rustup_host_triple().unwrap(),
            host.triple(),
            &project_id,
        )
        .unwrap()
        .parent()
        .unwrap()
        .join("core");

        assert_eq!(core_root, project_root);
    }

    #[test]
    fn workspace_target_roots_are_stable_and_isolated_by_manifest_location() {
        let vapor_root = Path::new("/vapor-user-data");
        let first_id = stable_workspace_project_id(
            "ghf-studios/vapor-client",
            Path::new("crates/vapor_cli/Cargo.toml"),
        )
        .unwrap();
        let same_id = stable_workspace_project_id(
            "ghf-studios/vapor-client",
            Path::new("crates/vapor_cli/Cargo.toml"),
        )
        .unwrap();
        let sibling_id = stable_workspace_project_id(
            "ghf-studios/vapor-client",
            Path::new("crates/vapor_gui/Cargo.toml"),
        )
        .unwrap();
        let first = workspace_cargo_target_dir(
            vapor_root,
            "x86_64-unknown-linux-gnu",
            "x86_64-unknown-linux-gnu",
            &first_id,
        )
        .unwrap();
        let same_workspace = workspace_cargo_target_dir(
            vapor_root,
            "x86_64-unknown-linux-gnu",
            "x86_64-unknown-linux-gnu",
            &same_id,
        )
        .unwrap();
        let sibling_workspace = workspace_cargo_target_dir(
            vapor_root,
            "x86_64-unknown-linux-gnu",
            "x86_64-unknown-linux-gnu",
            &sibling_id,
        )
        .unwrap();

        assert_eq!(first, same_workspace);
        assert_ne!(first, sibling_workspace);
        assert_eq!(
            first,
            Path::new(&format!("/vapor-user-data/targets/linux/{first_id}"))
        );
    }

    #[test]
    fn canonical_shared_home_keeps_the_windows_linker_output_below_legacy_path_limit() {
        let vapor_root = Path::new(r"C:\Users\runneradmin\Vapor\user-data");
        let target_root = workspace_cargo_target_dir(
            vapor_root,
            "x86_64-pc-windows-msvc",
            "x86_64-pc-windows-gnullvm",
            "fe96664249db5832db6aa9cb994e7019c29bb489d3ab28a2cef37179defcdff5",
        )
        .unwrap();
        let linker_output = target_root.join(
            "debug/build/icu_normalizer_data-d35608bed61ed569/build_script_build-d35608bed61ed569.exe",
        );

        assert!(
            linker_output.to_string_lossy().len() < 240,
            "Cargo build-script output path is {} characters: {}",
            linker_output.to_string_lossy().len(),
            linker_output.display()
        );
        assert!(target_root.ends_with(format!(
            "targets/windows/{}",
            "fe96664249db5832db6aa9cb994e7019c29bb489d3ab28a2cef37179defcdff5"
        )));
    }

    #[test]
    fn workspace_target_root_rejects_absolute_manifest_paths() {
        let error =
            stable_workspace_project_id("ghf-studios/vapor-client", Path::new("/tmp/Cargo.toml"))
                .unwrap_err();

        assert!(error.to_string().contains("relative Cargo manifest"));
    }

    #[test]
    fn workspace_locks_allow_independent_work_and_block_host_replacement() {
        let vapor_root = temporary_lock_test_root();
        let first_id = "a".repeat(64);
        let second_id = "b".repeat(64);
        let first = lock_cargo_workspace(&vapor_root, "x86_64-unknown-linux-gnu", &first_id)
            .expect("first workspace lock");
        let second = lock_cargo_workspace(&vapor_root, "x86_64-unknown-linux-gnu", &second_id)
            .expect("independent workspace may build concurrently");

        let host_file = open_lock_file(
            &vapor_root.join("cache/build-locks/x86_64-unknown-linux-gnu/host.lock"),
        )
        .expect("host lock file");
        assert!(matches!(
            host_file.try_lock(),
            Err(std::fs::TryLockError::WouldBlock)
        ));

        let workspace_file = open_lock_file(&vapor_root.join(format!(
            "cache/build-locks/x86_64-unknown-linux-gnu/projects/{first_id}.lock"
        )))
        .expect("workspace lock file");
        assert!(matches!(
            workspace_file.try_lock(),
            Err(std::fs::TryLockError::WouldBlock)
        ));

        drop(first);
        assert!(workspace_file.try_lock().is_ok());
        drop(second);
        assert!(host_file.try_lock().is_ok());
        drop(workspace_file);
        drop(host_file);
        assert!(
            vapor_root
                .join("cache/build-locks/x86_64-unknown-linux-gnu")
                .exists()
        );
        fs::remove_dir_all(vapor_root).expect("remove lock test data");
    }

    fn temporary_lock_test_root() -> PathBuf {
        let unique = format!(
            "vapor-cargo-lock-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock after epoch")
                .as_nanos()
        );
        let path = std::env::temp_dir().join(unique);
        fs::create_dir_all(&path).expect("create lock test root");
        path
    }
}
