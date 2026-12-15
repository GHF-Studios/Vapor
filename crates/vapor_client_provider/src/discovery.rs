//! Discovery of the standalone Vapor home and external source root.
//!
//! # Two-root model
//!
//! Vapor deliberately separates app-owned machinery from authored source:
//!
//! - [`InstallationPaths`](crate::discovery::InstallationPaths) is anchored to the running executable. It contains
//!   bundled setup tools, binaries, libraries, and installed content.
//! - [`SourceWorkspace`](crate::discovery::SourceWorkspace) is anchored to an explicitly selected external source
//!   path. It contains critical authored source and must be outside the
//!   installation.
//!
//! [`EnvironmentPaths`](crate::discovery::EnvironmentPaths) pairs both roots and rejects overlapping layouts.
//! User navigation is confined to the source root; installation paths are
//! resources that commands may inspect or execute explicitly.

use crate::manifest::{self, VaporEntity};
use std::{
    env, fs,
    path::{Path, PathBuf},
};
use vapor_core::{ManagedToolchain, VAPOR_PRODUCT_ROOT_ENV, VaporInstallation};

/// Conventional installation directory containing runtime libraries.
pub const LIBRARY_DIR: &str = "lib";

/// Both independent roots required by one local Vapor session.
#[derive(Debug, Clone)]
pub struct EnvironmentPaths {
    installation: InstallationPaths,
    source: SourceWorkspace,
}

impl EnvironmentPaths {
    /// Discover only the Vapor home from the running binary.
    ///
    /// # Errors
    ///
    /// Fails when the executable is not laid out beneath a valid Vapor Home.
    pub fn discover_installation() -> Result<InstallationPaths, String> {
        let executable = env::current_exe()
            .map_err(|error| format!("failed to locate the running Vapor application: {error}"))?;
        if env::var_os(vapor_product_layout::VAPOR_ROOT_ENV).is_some_and(|value| !value.is_empty())
            || vapor_product_layout::vapor_root_from_executable(&executable).is_some()
        {
            return InstallationPaths::from_application_executable(&executable);
        }
        InstallationPaths::from_executable(&executable)
    }

    /// Discover the installation from the executable and source from the caller.
    ///
    /// # Errors
    ///
    /// Fails when either root lacks a valid workspace marker or when the source
    /// workspace overlaps the Vapor home.
    pub fn discover() -> Result<Self, String> {
        let installation = Self::discover_installation()?;
        let source = if let Some(configured) = configured_source(&installation)? {
            SourceWorkspace::from_source_path(&configured, &installation)?
        } else {
            let invocation = env::current_dir()
                .map_err(|error| format!("failed to read the invocation directory: {error}"))?;
            SourceWorkspace::from_invocation(&invocation, &installation)?
        };
        Ok(Self {
            installation,
            source,
        })
    }

    /// Discover both roots from explicit paths.
    ///
    /// This is useful to launch Vapor from another host process and to test an
    /// installation layout without changing process-global state.
    ///
    /// # Errors
    ///
    /// Returns the same validation errors as [`Self::discover`].
    pub fn from_paths(executable: &Path, invocation: &Path) -> Result<Self, String> {
        let installation = InstallationPaths::from_executable(executable)?;
        Self::from_installation_and_invocation(installation, invocation)
    }

    /// Build an active environment from an already-discovered installation and
    /// selected source invocation path.
    ///
    /// # Errors
    ///
    /// Fails when the selected source is invalid or overlaps the installation.
    pub fn from_installation_and_invocation(
        installation: InstallationPaths,
        invocation: &Path,
    ) -> Result<Self, String> {
        let source = SourceWorkspace::from_invocation(invocation, &installation)?;
        Ok(Self {
            installation,
            source,
        })
    }

    /// Build an active environment from an explicitly selected source path.
    ///
    /// Unlike ambient invocation discovery, this honors an exact nested
    /// `[workspace]` or `[root]` marker at the selected path. That lets
    /// `source open /path/to/workspace` select an intentional nested workspace
    /// without changing the default super-root behavior for ordinary invocation
    /// from inside root-owned submodules.
    ///
    /// # Errors
    ///
    /// Fails when the selected source is invalid or overlaps the installation.
    pub fn from_installation_and_source_path(
        installation: InstallationPaths,
        source_path: &Path,
    ) -> Result<Self, String> {
        let source = SourceWorkspace::from_source_path(source_path, &installation)?;
        Ok(Self {
            installation,
            source,
        })
    }

    /// Vapor-home paths and optional product context.
    pub fn installation(&self) -> &InstallationPaths {
        &self.installation
    }

    /// External authored-source workspace.
    pub fn source(&self) -> &SourceWorkspace {
        &self.source
    }
}

fn configured_source(installation: &InstallationPaths) -> Result<Option<PathBuf>, String> {
    if let Some(path) = env::var_os("VAPOR_WORKSPACE").filter(|value| !value.is_empty()) {
        return Ok(Some(PathBuf::from(path)));
    }
    let state = installation.state_dir().join("source-workspace");
    if !state.is_file() {
        return Ok(None);
    }
    let value = fs::read_to_string(&state)
        .map_err(|error| format!("failed to read '{}': {error}", state.display()))?;
    let value = value.trim();
    if value.is_empty() {
        Ok(None)
    } else {
        Ok(Some(PathBuf::from(value)))
    }
}

/// Paths owned by the standalone Vapor home.
#[derive(Debug, Clone)]
pub struct InstallationPaths {
    executable: PathBuf,
    root: PathBuf,
    vapor_root: PathBuf,
    state_directory: PathBuf,
    binaries: PathBuf,
    libraries: Option<PathBuf>,
    cargo: Option<PathBuf>,
    identity_id: String,
    product_root: Option<PathBuf>,
}

impl InstallationPaths {
    #[cfg(test)]
    pub(crate) fn with_test_vapor_root(mut self, root: PathBuf) -> Self {
        self.vapor_root = root;
        self.state_directory = vapor_product_layout::state_root_for(&self.vapor_root)
            .expect("test Vapor state root is safe");
        self
    }

    /// Discover an installation from any packaged application executable that
    /// shares a directory with the app-owned `vapor` command.
    ///
    /// This lets GUI facades use the same installation-owned providers without
    /// guessing app-data locations or duplicating Vapor-home discovery.
    pub fn from_application_executable(executable: &Path) -> Result<Self, String> {
        let executable = canonical_file(executable, "Vapor application executable")?;
        let selected_root = env::var_os(vapor_product_layout::VAPOR_ROOT_ENV)
            .filter(|value| !value.is_empty())
            .map(PathBuf::from);
        let selected_root = selected_vapor_root_for_application(&executable, selected_root);
        let root = application_home_for(&executable, selected_root.as_deref())?;
        Self::from_home(root, executable)
    }

    /// Discover the standalone Vapor home from the canonical executable location.
    ///
    /// The executable must be laid out as `<vapor-home>/bin/vapor[.exe]` or
    /// `<vapor-home>/bin/<target>/vapor[.exe]` and the home must carry
    /// `Vapor-Home.toml`.
    ///
    /// # Errors
    ///
    /// Fails for a missing executable, missing Vapor-home marker, invalid marker,
    /// or a marker that describes anything except this Vapor home.
    pub fn from_executable(executable: &Path) -> Result<Self, String> {
        let executable = canonical_file(executable, "Vapor application executable")?;
        let binaries = executable
            .parent()
            .ok_or_else(|| format!("executable has no parent: {}", executable.display()))?
            .to_path_buf();
        let expected_name = format!("vapor{}", env::consts::EXE_SUFFIX);
        let candidate_root = if binaries.file_name().is_some_and(|name| name == "bin") {
            binaries
                .parent()
                .ok_or_else(|| format!("binary directory has no parent: {}", binaries.display()))?
                .to_path_buf()
        } else if binaries
            .parent()
            .and_then(Path::file_name)
            .is_some_and(|name| name == "bin")
        {
            binaries
                .parent()
                .and_then(Path::parent)
                .ok_or_else(|| {
                    format!(
                        "target binary directory has no Vapor-home parent: {}",
                        binaries.display()
                    )
                })?
                .to_path_buf()
        } else {
            binaries.clone()
        };
        let flat_command = candidate_root.join("bin").join(&expected_name);
        let target_command = binaries
            .parent()
            .and_then(Path::file_name)
            .is_some_and(|name| name == "bin")
            .then(|| binaries.join(&expected_name));
        let expected = executable == flat_command
            || target_command
                .as_ref()
                .is_some_and(|expected| executable == *expected);
        if !expected {
            return Err(format!(
                "the running executable is not laid out as an installed Vapor application\n  executable: {}\n  candidate Vapor home: {}\n  expected command: {}\n  expected target command: {}\nnote: this usually means a source-built target/debug/vapor was run directly\nhelp: install Vapor separately, then run a packaged Vapor command",
                executable.display(),
                candidate_root.display(),
                flat_command.display(),
                candidate_root
                    .join("bin")
                    .join("<target>")
                    .join(&expected_name)
                    .display()
            ));
        }
        let _ = binaries;
        Self::from_home(candidate_root, executable)
    }

    fn from_home(root: PathBuf, executable: PathBuf) -> Result<Self, String> {
        let root = canonical_directory(&root, "Vapor Home")?;
        let binaries = executable
            .parent()
            .ok_or_else(|| format!("executable has no parent: {}", executable.display()))?
            .to_path_buf();
        let marker = root.join(vapor_core::VAPOR_HOME_MANIFEST_FILE_NAME);
        if !marker.is_file() {
            return Err(format!(
                "the standalone Vapor home is missing its home marker\n  executable: {}\n  Vapor home: {}\n  expected:   {}\nhelp: install Vapor with its standalone installer",
                executable.display(),
                root.display(),
                marker.display(),
            ));
        }
        let identity_id = require_vapor_home_marker(&marker, &root)?;
        let vapor_root = VaporInstallation::from_explicit_root(root.clone())
            .map_err(|error| error.to_string())?
            .vapor_root();
        let state_directory =
            vapor_product_layout::state_root_for(&vapor_root).map_err(|error| error.to_string())?;
        let libraries = optional_directory(&root, LIBRARY_DIR)?;
        let cargo = bundled_cargo_candidates(&root, &vapor_root)?
            .into_iter()
            .find(|candidate| candidate.is_file());
        let product_root = explicit_product_root()?;

        Ok(Self {
            executable,
            root,
            vapor_root,
            state_directory,
            binaries,
            libraries,
            cargo,
            identity_id,
            product_root,
        })
    }

    /// Canonical running executable.
    pub fn executable(&self) -> &Path {
        &self.executable
    }

    /// Standalone Vapor installation root.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Disposable build, package, documentation, and Steam staging output.
    /// The App Instance remains the source of shipped files, not a cache root.
    pub fn output_root(&self) -> PathBuf {
        vapor_core::VaporRootLayout::from_root(self.vapor_root.clone()).output()
    }

    /// Persistent Vapor data, independent of the replaceable Steam App Instance.
    pub fn vapor_root(&self) -> &Path {
        &self.vapor_root
    }

    /// Directory containing the running Vapor executable.
    pub fn binaries(&self) -> &Path {
        &self.binaries
    }

    /// Canonical mutable data directory.
    pub fn data_dir(&self) -> PathBuf {
        self.root.join("data")
    }

    /// Persistent Vapor state directory.
    pub fn state_dir(&self) -> PathBuf {
        self.state_directory.clone()
    }

    /// Conventional `lib` directory, when installed.
    pub fn libraries(&self) -> Option<&Path> {
        self.libraries.as_deref()
    }

    /// Bundled Cargo executable, when present in a supported installation path.
    pub fn cargo(&self) -> Option<&Path> {
        self.cargo.as_deref()
    }

    /// Rescan the installation for Cargo after script-managed tools change.
    pub fn bundled_cargo(&self) -> Option<PathBuf> {
        self.try_bundled_cargo().ok().flatten()
    }

    /// Rescan the app instance for Cargo and report an invalid installed pin.
    pub fn try_bundled_cargo(&self) -> Result<Option<PathBuf>, String> {
        bundled_cargo_candidates(&self.root, &self.vapor_root)
            .map(|candidates| candidates.into_iter().find(|candidate| candidate.is_file()))
    }

    /// Stable identity declared by the installation marker.
    pub fn identity_id(&self) -> &str {
        &self.identity_id
    }

    /// Steam-owned local product context supplied by its launch handoff.
    /// Product files remain outside the Vapor installation and are never
    /// inferred by treating the Steam directory as Vapor home.
    pub fn product_root(&self) -> Option<&Path> {
        self.product_root.as_deref()
    }
}

/// Resolve the immutable application instance for a GUI/provider executable.
///
/// `VAPOR_ROOT` is authoritative when present and selects its active release.
/// Otherwise, the selected root comes from the marker above the executable.
/// No prior home variable or home-directory guess participates in discovery.
fn application_home_for(
    executable: &Path,
    selected_root: Option<&Path>,
) -> Result<PathBuf, String> {
    let root = if let Some(root) = selected_root {
        let root = canonical_directory(root, "selected Vapor root")?;
        let marker = root.join(vapor_product_layout::VAPOR_ROOT_MARKER_FILE_NAME);
        let marker_contents = fs::read_to_string(&marker).map_err(|error| {
            format!(
                "could not read the selected Vapor root marker: {error}\n  Vapor root: {}\n  expected:   {}\nhelp: select an initialized Vapor root with VAPOR_ROOT",
                root.display(),
                marker.display(),
            )
        })?;
        if marker_contents != vapor_product_layout::VAPOR_ROOT_MARKER_CONTENT {
            return Err(format!(
                "the selected Vapor root marker is invalid: {}",
                marker.display()
            ));
        }
        root
    } else {
        vapor_product_layout::vapor_root_from_executable(executable).ok_or_else(|| {
            "could not identify the selected Vapor root; set VAPOR_ROOT or run Vapor from a marked installation".to_owned()
        })?
    };

    let product = vapor_product_layout::StandaloneProductLayout::from_vapor_root(root.clone());
    let version = product
        .active_version()
        .map_err(|error| format!("could not resolve the active Vapor release: {error}"))?
        .ok_or_else(|| {
            format!(
                "the selected Vapor root has no active application release: {}",
                root.display()
            )
        })?;
    product
        .release_root(&version)
        .map_err(|error| format!("could not resolve the active Vapor release: {error}"))
}

fn selected_vapor_root_for_application(
    executable: &Path,
    explicit_root: Option<PathBuf>,
) -> Option<PathBuf> {
    explicit_root.or_else(|| vapor_product_layout::vapor_root_from_executable(executable))
}

fn explicit_product_root() -> Result<Option<PathBuf>, String> {
    let Some(root) = env::var_os(VAPOR_PRODUCT_ROOT_ENV).filter(|value| !value.is_empty()) else {
        return Ok(None);
    };
    let root = canonical_directory(&PathBuf::from(root), "Vapor product root")?;
    let marker = root.join(manifest::APP_FILE_NAME);
    if !marker.is_file() {
        return Err(format!(
            "Vapor product root is missing {}: {}",
            manifest::APP_FILE_NAME,
            root.display()
        ));
    }
    match manifest::read(&marker, &root)? {
        VaporEntity::Root { .. } => Ok(Some(root)),
        _ => Err(format!(
            "Vapor product root marker must declare [root]: {}",
            marker.display()
        )),
    }
}

/// Critical authored source that is managed separately from the installation.
#[derive(Debug, Clone)]
pub struct SourceWorkspace {
    invocation: PathBuf,
    root: PathBuf,
    identity_id: String,
}

impl SourceWorkspace {
    /// Discover the highest source marker above `invocation`.
    ///
    /// # Errors
    ///
    /// Fails when the invocation directory is invalid, no marker exists, the
    /// highest marker is not a source root, or the source root overlaps Vapor
    /// Home outside its managed `sources/` subtree.
    pub fn from_invocation(
        invocation: &Path,
        installation: &InstallationPaths,
    ) -> Result<Self, String> {
        let invocation = canonical_directory(invocation, "invocation directory")?;
        let marker = highest_marker(&invocation).ok_or_else(|| {
            format!(
                "'{}' is not inside a Vapor source root: no {} or {} exists in any ancestor\nhelp: select a source under Vapor Home/sources or invoke Vapor from an authored repository",
                invocation.display(),
                manifest::SOURCE_FILE_NAME,
                manifest::WORKSPACE_FILE_NAME
            )
        })?;
        Self::from_marker(invocation, marker, installation)
    }

    /// Discover a source root from an explicit source selection.
    ///
    /// If the selected directory itself contains a top-level `[source]` or
    /// `[workspace]` source marker, that directory is the source root. Otherwise this
    /// falls back to ambient invocation discovery so selecting a content child
    /// still resolves to its owning source root.
    ///
    /// # Errors
    ///
    /// Fails with the same diagnostics as [`Self::from_invocation`].
    pub fn from_source_path(
        source_path: &Path,
        installation: &InstallationPaths,
    ) -> Result<Self, String> {
        let invocation = canonical_directory(source_path, "source path")?;
        if let Some(marker) = exact_source_marker(&invocation)? {
            return Self::from_marker(invocation, marker, installation);
        }
        Self::from_invocation(&invocation, installation)
    }

    fn from_marker(
        invocation: PathBuf,
        marker: PathBuf,
        installation: &InstallationPaths,
    ) -> Result<Self, String> {
        let root = marker
            .parent()
            .expect("an ancestor marker always has a parent")
            .to_path_buf();
        let identity_id = require_source_marker(&marker, &root)?;

        let managed_sources = installation.root().join("sources");
        let is_managed_source = root.starts_with(&managed_sources);
        if roots_overlap(&root, installation.root()) && !is_managed_source {
            if root == installation.root() {
                return Err(format!(
                    "no source root is selected: invocation resolved the Vapor home itself\n  Vapor home: {}\nhelp: invoke Vapor from a repository under its managed sources directory, or select a source root in Vapor",
                    root.display()
                ));
            }
            return Err(format!(
                "the selected source root overlaps a runtime-owned Vapor path\n  source root: {}\n  Vapor home: {}\nhelp: keep authored repositories outside runtime paths or under Vapor home\\sources",
                root.display(),
                installation.root().display()
            ));
        }

        Ok(Self {
            invocation,
            root,
            identity_id,
        })
    }

    /// Directory from which Vapor was invoked.
    pub fn invocation(&self) -> &Path {
        &self.invocation
    }

    /// Highest external Vapor source root containing authored source.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Stable identity declared by the source marker.
    pub fn identity_id(&self) -> &str {
        &self.identity_id
    }

    /// Whether a canonical path belongs to this source workspace.
    pub fn contains(&self, path: &Path) -> bool {
        path.starts_with(&self.root)
    }
}

/// Reject a canonical path outside the given boundary.
///
/// # Errors
///
/// Returns an error containing both paths when `candidate` is not below `root`.
pub fn ensure_contained(root: &Path, candidate: &Path) -> Result<(), String> {
    let root = shell_safe_path(root.to_path_buf());
    let candidate = shell_safe_path(candidate.to_path_buf());
    if candidate.starts_with(&root) {
        Ok(())
    } else {
        Err(format!(
            "Vapor source boundary violation: '{}' is outside '{}'",
            candidate.display(),
            root.display()
        ))
    }
}

fn highest_marker(start: &Path) -> Option<PathBuf> {
    start.ancestors().filter_map(source_marker_at).last()
}

fn exact_source_marker(start: &Path) -> Result<Option<PathBuf>, String> {
    let Some(marker) = source_marker_at(start) else {
        return Ok(None);
    };
    let source = fs::read_to_string(&marker)
        .map_err(|error| format!("failed to read '{}': {error}", marker.display()))?;
    if has_top_level_table(&source, "source") || has_top_level_table(&source, "workspace") {
        Ok(Some(marker))
    } else {
        Ok(None)
    }
}

fn source_marker_at(directory: &Path) -> Option<PathBuf> {
    manifest::source_root_marker_candidates(directory)
        .into_iter()
        .find(|marker| marker.is_file())
}

fn has_top_level_table(source: &str, expected: &str) -> bool {
    source.lines().any(|line| {
        let line = line.trim();
        let Some(table) = line
            .strip_prefix('[')
            .and_then(|line| line.strip_suffix(']'))
        else {
            return false;
        };
        !table.starts_with('[') && table.trim() == expected
    })
}

fn require_vapor_home_marker(marker: &Path, root: &Path) -> Result<String, String> {
    VaporInstallation::from_explicit_root(root.to_path_buf())
        .map_err(|error| format!("invalid Vapor home marker '{}': {error}", marker.display()))?;
    let source = fs::read_to_string(marker)
        .map_err(|error| format!("failed to read '{}': {error}", marker.display()))?;
    let manifest: toml::Value = toml::from_str(&source)
        .map_err(|error| format!("invalid Vapor home marker '{}': {error}", marker.display()))?;
    manifest
        .get("home")
        .and_then(|home| home.get("product"))
        .and_then(toml::Value::as_str)
        .map(ToOwned::to_owned)
        .ok_or_else(|| {
            format!(
                "Vapor home marker '{}' has no product reference",
                marker.display()
            )
        })
}

fn require_source_marker(marker: &Path, root: &Path) -> Result<String, String> {
    match manifest::read(marker, root)? {
        VaporEntity::Source { id, .. } | VaporEntity::Workspace { id, .. } => Ok(id),
        VaporEntity::Root { id, .. } => Err(format!(
            "highest Vapor manifest '{}' describes app/depot root '{id}', not a source checkout; open a [source] or [workspace] repository",
            marker.display()
        )),
        VaporEntity::Product { id, .. } => Err(format!(
            "highest Vapor manifest '{}' describes product '{id}', not a source checkout; open a [source] or [workspace] repository",
            marker.display()
        )),
        VaporEntity::Registry { id, .. } => Err(format!(
            "highest Vapor manifest '{}' describes registry '{id}', not a source checkout; open a [source] or [workspace] repository",
            marker.display()
        )),
        VaporEntity::Content { kind, id, .. } => Err(format!(
            "highest Vapor manifest '{}' describes {kind} '{id}', not a source root; content must live inside a [workspace] repository",
            marker.display()
        )),
    }
}

fn roots_overlap(left: &Path, right: &Path) -> bool {
    left.starts_with(right) || right.starts_with(left)
}

fn canonical_file(path: &Path, label: &str) -> Result<PathBuf, String> {
    let canonical = fs::canonicalize(path)
        .map_err(|error| format!("failed to resolve {label} '{}': {error}", path.display()))?;
    let canonical = shell_safe_path(canonical);
    if canonical.is_file() {
        Ok(canonical)
    } else {
        Err(format!("{label} is not a file: {}", canonical.display()))
    }
}

fn canonical_directory(path: &Path, label: &str) -> Result<PathBuf, String> {
    let canonical = fs::canonicalize(path)
        .map_err(|error| format!("failed to resolve {label} '{}': {error}", path.display()))?;
    let canonical = shell_safe_path(canonical);
    if canonical.is_dir() {
        Ok(canonical)
    } else {
        Err(format!(
            "{label} is not a directory: {}",
            canonical.display()
        ))
    }
}

#[cfg(windows)]
fn shell_safe_path(path: PathBuf) -> PathBuf {
    let text = path.as_os_str().to_string_lossy();
    if let Some(path) = text.strip_prefix(r"\\?\UNC\") {
        return PathBuf::from(format!(r"\\{path}"));
    }
    if let Some(path) = text.strip_prefix(r"\\?\") {
        return PathBuf::from(path);
    }
    path
}

#[cfg(not(windows))]
fn shell_safe_path(path: PathBuf) -> PathBuf {
    path
}

fn optional_directory(root: &Path, name: &str) -> Result<Option<PathBuf>, String> {
    let candidate = root.join(name);
    if !candidate.exists() {
        return Ok(None);
    }
    let canonical = canonical_directory(&candidate, name)?;
    ensure_contained(root, &canonical)?;
    Ok(Some(canonical))
}

fn bundled_cargo_candidates(root: &Path, tools_root: &Path) -> Result<Vec<PathBuf>, String> {
    let executable = format!("cargo{}", env::consts::EXE_SUFFIX);
    let installation = VaporInstallation::from_explicit_root(root.to_path_buf())
        .map_err(|error| error.to_string())?;
    let root_layout = vapor_core::VaporRootLayout::from_root(tools_root.to_path_buf());
    let toolchains_root = root_layout.rust_toolchains();
    let pin =
        ManagedToolchain::installation_pin(&installation).map_err(|error| error.to_string())?;
    let mut toolchains = fs::read_dir(&toolchains_root)
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
        .collect::<Vec<_>>();

    let host = crate::target::host_rust_target();
    let host_suffix = format!("-{host}");
    if let Some(pin) = pin {
        let toolchain = format!("{}-{host}", pin.identifier());
        return Ok(vec![
            toolchains_root.join(toolchain).join("bin").join(executable),
        ]);
    }

    toolchains.retain(|entry| entry.file_name().to_string_lossy().ends_with(&host_suffix));
    toolchains.sort_by(|left, right| {
        let left_name = left.file_name().to_string_lossy().into_owned();
        let right_name = right.file_name().to_string_lossy().into_owned();
        toolchain_version_key(&right_name)
            .cmp(&toolchain_version_key(&left_name))
            .then_with(|| right_name.cmp(&left_name))
    });

    let mut candidates = toolchains
        .into_iter()
        .map(|entry| entry.path().join("bin").join(&executable))
        .collect::<Vec<_>>();
    candidates.push(root_layout.cargo_bin().join(&executable));
    candidates.push(root.join("bin").join(executable));
    Ok(candidates)
}

fn toolchain_version_key(name: &str) -> Vec<u32> {
    name.split('-')
        .next()
        .unwrap_or(name)
        .split('.')
        .map(|part| part.parse::<u32>().unwrap_or(0))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::{
        InstallationPaths, SourceWorkspace, application_home_for, bundled_cargo_candidates,
        selected_vapor_root_for_application,
    };
    use std::{env, fs, path::Path};

    fn test_root(label: &str) -> std::path::PathBuf {
        let temporary = env::temp_dir();
        let base = env::current_exe()
            .ok()
            .and_then(|executable| vapor_product_layout::vapor_root_from_executable(&executable))
            .filter(|root| temporary.starts_with(root))
            .and_then(|root| root.parent().map(Path::to_path_buf))
            .unwrap_or(temporary);
        base.join(format!(
            "vapor-provider-{label}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("system clock after epoch")
                .as_nanos()
        ))
    }

    fn create_marked_application(root: &Path) -> (std::path::PathBuf, std::path::PathBuf) {
        let version = "1.2.3";
        let release = root.join("apps/vapor/releases").join(version);
        let executable = release.join("bin/target/vapor-gui");
        fs::create_dir_all(executable.parent().expect("executable parent"))
            .expect("create application directories");
        fs::write(&executable, "test executable").expect("write executable");
        fs::write(
            root.join(vapor_product_layout::VAPOR_ROOT_MARKER_FILE_NAME),
            vapor_product_layout::VAPOR_ROOT_MARKER_CONTENT,
        )
        .expect("write Vapor root marker");
        fs::write(
            root.join("apps/vapor/active.version"),
            format!("{version}\n"),
        )
        .expect("write active release pointer");
        fs::write(
            release.join(vapor_core::VAPOR_HOME_MANIFEST_FILE_NAME),
            "schema = 1\n\n[home]\nproduct = \"ghf-studios/vapor\"\n",
        )
        .expect("write app instance marker");
        (executable, release)
    }

    #[test]
    fn application_discovery_uses_explicit_vapor_root_active_release() {
        let root = test_root("explicit-root");
        let (executable, release) = create_marked_application(&root);

        let resolved =
            application_home_for(&executable, Some(&root)).expect("resolve explicit selected root");

        assert_eq!(resolved, release);
        fs::remove_dir_all(root).expect("remove test root");
    }

    #[test]
    fn application_discovery_prefers_explicit_root_over_executable_root() {
        let selected_root = test_root("explicit-root-over-executable-root");
        let (_selected_executable, selected_release) = create_marked_application(&selected_root);
        let executable_root = test_root("other-executable-root");
        let (_other_executable, executable_release) = create_marked_application(&executable_root);

        let resolved = application_home_for(
            &executable_release.join("bin/target/vapor-gui"),
            Some(&selected_root),
        )
        .expect("explicit selected root must win over the executable root");

        assert_eq!(resolved, selected_release);
        fs::remove_dir_all(selected_root).expect("remove selected root");
        fs::remove_dir_all(executable_root).expect("remove other executable root");
    }

    #[test]
    fn application_discovery_rejects_unmarked_executable_without_selected_root() {
        let executable = test_root("unmarked-executable-without-root").join("vapor-gui");
        fs::create_dir_all(executable.parent().expect("executable parent"))
            .expect("create executable parent");
        fs::write(&executable, "test executable").expect("write executable");

        let error = application_home_for(&executable, None)
            .expect_err("an unmarked executable without a selected root must not be adopted");

        assert!(error.contains("could not identify the selected Vapor root"));
        fs::remove_dir_all(executable.parent().expect("executable directory"))
            .expect("remove executable directory");
    }

    #[test]
    fn application_discovery_uses_root_marker_above_executable() {
        let root = test_root("marker-root");
        let (executable, release) = create_marked_application(&root);

        let resolved =
            application_home_for(&executable, None).expect("resolve root from executable marker");

        assert_eq!(resolved, release);
        fs::remove_dir_all(root).expect("remove test root");
    }

    #[test]
    fn application_discovery_does_not_guess_a_home_based_vapor_root() {
        let executable = test_root("unmarked-executable").join("vapor-gui");
        fs::create_dir_all(executable.parent().expect("executable parent"))
            .expect("create executable parent");
        fs::write(&executable, "test executable").expect("write executable");

        if let Some(selected_root) = selected_vapor_root_for_application(&executable, None) {
            let resolved = application_home_for(&executable, Some(&selected_root))
                .expect("a marked ancestor is a valid selected Vapor root");
            assert!(resolved.starts_with(selected_root));
        } else {
            let error = application_home_for(&executable, None)
                .expect_err("unmarked executable has no selected root");
            assert!(error.contains("set VAPOR_ROOT"));
        }
        fs::remove_dir_all(executable.parent().expect("executable parent"))
            .expect("remove test directory");
    }

    #[test]
    fn standalone_application_marker_is_discoverable_as_a_source_root() {
        let fixture = test_root("standalone-source-root");
        let (executable, _) = create_marked_application(&fixture.join("installation"));
        let installation = InstallationPaths::from_application_executable(&executable)
            .expect("discover marked test installation");
        let source_root = fixture.join("sources/Vapor-Client");
        fs::create_dir_all(source_root.join("Vapor")).expect("create nested workspace");
        fs::write(
            source_root.join(crate::manifest::SOURCE_FILE_NAME),
            "schema = 1\n\n[source]\nname = \"vapor-client\"\norganization = \"ghf-studios\"\nrepository = \"https://example.invalid/Vapor-Client\"\n",
        )
        .expect("write standalone source identity");

        let from_root = SourceWorkspace::from_source_path(&source_root, &installation)
            .expect("open standalone source root explicitly");
        let from_nested_workspace =
            SourceWorkspace::from_invocation(&source_root.join("Vapor"), &installation)
                .expect("discover standalone source root from nested workspace");

        assert_eq!(from_root.identity_id(), "ghf-studios/vapor-client");
        assert_eq!(from_root.root(), source_root);
        assert_eq!(
            from_nested_workspace.identity_id(),
            "ghf-studios/vapor-client"
        );
        assert_eq!(from_nested_workspace.root(), from_root.root());
        fs::remove_dir_all(fixture).expect("remove test fixture");
    }

    #[test]
    fn installed_toolchain_metadata_selects_exact_cargo_independent_of_ambient_override() {
        let root = env::temp_dir().join(format!(
            "vapor-pinned-cargo-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("system clock after epoch")
                .as_nanos()
        ));
        let tools_root = root.join("user-data");
        let toolchains = tools_root.join("tools/rustup/home/toolchains");
        let pinned = toolchains.join("1.97.0-x86_64-unknown-linux-gnu/bin/cargo");
        let ambient = toolchains.join("1.83.0-x86_64-unknown-linux-gnu/bin/cargo");
        fs::create_dir_all(pinned.parent().expect("pinned cargo parent"))
            .expect("create pinned toolchain");
        fs::create_dir_all(ambient.parent().expect("ambient cargo parent"))
            .expect("create other toolchain");
        fs::write(&pinned, "").expect("write pinned cargo marker");
        fs::write(&ambient, "").expect("write other cargo marker");
        let metadata = root.join("metadata/toolchain.toml");
        fs::create_dir_all(metadata.parent().expect("metadata parent"))
            .expect("create metadata directory");
        fs::write(
            &metadata,
            "schema = 1\nchannel = \"stable\"\nversion = \"1.97.0\"\ndate = \"2026-07-09\"\n",
        )
        .expect("write installed pin");
        fs::write(
            root.join(vapor_core::VAPOR_HOME_MANIFEST_FILE_NAME),
            "schema = 1\n\n[home]\nproduct = \"ghf-studios/vapor\"\n",
        )
        .expect("write Vapor home marker");

        let candidates =
            bundled_cargo_candidates(&root, &tools_root).expect("discover bundled Cargo");

        assert_eq!(candidates.first(), Some(&pinned));
        assert!(!candidates.iter().any(|candidate| candidate == &ambient));
        assert!(
            candidates
                .iter()
                .all(|candidate| candidate.starts_with(Path::new(&root)))
        );

        fs::remove_dir_all(root).expect("remove fixture");
    }
}
