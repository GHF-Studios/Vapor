//! Vapor-managed source workspace build and validation operations.

use crate::{
    cross_toolchain,
    discovery::EnvironmentPaths,
    managed_cargo::ApplicationCargo,
    process_output,
    target::{host_runtime_target, host_rust_target, validate_runtime_target},
    workspace::{CargoProject, WorkspaceManifest},
};
use std::{fs, path::Path};
use vapor_client_domain::WorkspaceProjectSelection;
use vapor_core::{OperationOutputStream, StructuredDiagnostic};

const MAX_CARGO_JSON_LINE_BYTES: usize = 256 * 1024;

/// Build policy for an authored workspace.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BuildMode {
    /// Refresh Cargo lockfiles from the managed local registry cache.
    ResolveLockfile,
    /// Apply Rustfmt to all Cargo projects.
    Format,
    /// Type-check all workspace targets.
    Check,
    /// Run host tests or compile tests for a foreign target.
    Test,
    /// Build all Cargo projects using the development profile.
    Build,
    /// Build all Cargo projects using the optimized release profile.
    BuildRelease,
    /// Check formatting, compile, test, lint, and build documentation.
    Validate,
    /// Run formatting, checks, tests, lint, docs, then build using the development profile.
    ValidateAndBuild,
}

/// Summary of a managed source workspace build.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuildReport {
    /// Number of Cargo workspaces processed.
    pub projects: usize,
    /// Runtime targets built; an empty list means the host-default target.
    pub runtime_targets: Vec<String>,
}

/// Result of the optional signed-snapshot attempt that precedes a managed
/// workspace build.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SnapshotRestoreOutcome {
    /// This operation does not create Cargo target artifacts, so no snapshot
    /// was requested.
    NotApplicable,
    /// A result for each target passed to the restore adapter. Some targets
    /// may have been restored while others fall back to existing/local Cargo
    /// artifacts and ordinary managed compilation.
    Targets(Vec<SnapshotTargetRestoreOutcome>),
}

/// Snapshot availability and restore result for one requested runtime target.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SnapshotTargetRestoreOutcome {
    /// Runtime target triple attempted by the restore adapter.
    pub target: String,
    /// Outcome of looking up and restoring that target's candidate.
    pub result: SnapshotTargetRestoreResult,
}

/// Per-target result reported by the caller-owned snapshot transport adapter.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SnapshotTargetRestoreResult {
    /// The signed snapshot for this target was activated.
    Restored,
    /// The service has no currently usable candidate for this target.
    Unavailable {
        /// Why no candidate was available.
        reason: String,
    },
    /// The candidate does not match the active workspace or toolchain.
    Incompatible {
        /// Which expected input differed.
        reason: String,
    },
    /// Candidate verification or activation failed, so it was not used.
    Rejected {
        /// Why candidate verification or activation failed.
        reason: String,
    },
}

/// Result of composing a signed-snapshot restore attempt with a managed build.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SnapshotBuildReport {
    /// Outcome of the optional snapshot restore attempt.
    pub snapshot: SnapshotRestoreOutcome,
    /// Result of the requested operation using Vapor-managed Cargo.
    pub build: BuildReport,
}

/// Run an optional signed-snapshot restore followed by the requested managed
/// workspace operation.
///
/// The restore callback is the caller-owned transport/trust adapter. It must
/// only report `Restored` after calling Vapor Core's registered signed-archive
/// restore primitive successfully. An unavailable, incompatible, or rejected
/// target candidate falls back to existing/local Cargo artifacts or ordinary
/// managed compilation; another target may have restored successfully and can
/// still be reused. The requested build is run once in every case; a build
/// failure is returned as an error and is never retried.
///
/// The snapshot is attempted only for modes that produce Cargo target
/// artifacts. Formatting and lockfile resolution do not need one. Empty target
/// lists resolve to the host runtime target before calling the adapter.
pub fn run_selected_with_snapshot_restore(
    paths: &EnvironmentPaths,
    mode: BuildMode,
    selection: &WorkspaceProjectSelection,
    runtime_targets: &[String],
    report_progress: impl FnMut(usize, usize, &str),
    is_cancelled: impl FnMut() -> bool,
    report_output: impl FnMut(OperationOutputStream, &str, Option<StructuredDiagnostic>, Option<String>),
    attempt_restore: impl FnOnce(
        &EnvironmentPaths,
        &[String],
        &mut dyn FnMut() -> bool,
    ) -> SnapshotRestoreOutcome,
) -> Result<SnapshotBuildReport, String> {
    validate_targets(runtime_targets)?;

    let mut is_cancelled = is_cancelled;
    if is_cancelled() {
        return Err("operation cancelled".to_owned());
    }
    let restore_targets = snapshot_restore_targets(mode, runtime_targets);
    let (snapshot, build) = restore_then_run_build(
        &mut is_cancelled,
        |is_cancelled| {
            if let Some(targets) = restore_targets.as_deref() {
                attempt_restore(paths, targets, is_cancelled)
            } else {
                SnapshotRestoreOutcome::NotApplicable
            }
        },
        |is_cancelled| {
            run_selected_with_structured_events_cancellable(
                paths,
                mode,
                selection,
                runtime_targets,
                report_progress,
                || is_cancelled(),
                report_output,
            )
        },
    )?;
    Ok(SnapshotBuildReport { snapshot, build })
}

fn snapshot_restore_targets(mode: BuildMode, runtime_targets: &[String]) -> Option<Vec<String>> {
    if matches!(mode, BuildMode::ResolveLockfile | BuildMode::Format) {
        return None;
    }
    Some(if runtime_targets.is_empty() {
        vec![host_runtime_target()]
    } else {
        runtime_targets.to_vec()
    })
}

pub(crate) fn restore_then_run_build<T>(
    is_cancelled: &mut dyn FnMut() -> bool,
    attempt_restore: impl FnOnce(&mut dyn FnMut() -> bool) -> SnapshotRestoreOutcome,
    run_build: impl FnOnce(&mut dyn FnMut() -> bool) -> Result<T, String>,
) -> Result<(SnapshotRestoreOutcome, T), String> {
    if is_cancelled() {
        return Err("operation cancelled".to_owned());
    }
    let snapshot = attempt_restore(is_cancelled);
    if is_cancelled() {
        return Err("operation cancelled".to_owned());
    }
    let build = run_build(is_cancelled)?;
    Ok((snapshot, build))
}

/// Run a managed build or a complete publication validation/build sequence.
///
/// Debug artifacts remain in `output/debug`, release builds in
/// `output/release`; no operation promotes binaries into the installed app
/// root. Empty target lists select the host runtime target; staged artifacts
/// always include the selected target triple.
///
/// # Errors
///
/// Returns an error if the source workspace is invalid, the managed toolchain
/// is incomplete, a target is invalid, or any Cargo step fails.
pub fn run(
    paths: &EnvironmentPaths,
    mode: BuildMode,
    runtime_targets: &[String],
) -> Result<BuildReport, String> {
    run_selected(
        paths,
        mode,
        &WorkspaceProjectSelection::All,
        runtime_targets,
    )
}

/// Run a managed workspace operation for a declared subset of Cargo projects.
pub fn run_selected(
    paths: &EnvironmentPaths,
    mode: BuildMode,
    selection: &WorkspaceProjectSelection,
    runtime_targets: &[String],
) -> Result<BuildReport, String> {
    run_selected_with_progress(paths, mode, selection, runtime_targets, |_, _, _| {})
}

/// Run a selected managed workspace operation and report completed Cargo steps.
pub fn run_selected_with_progress(
    paths: &EnvironmentPaths,
    mode: BuildMode,
    selection: &WorkspaceProjectSelection,
    runtime_targets: &[String],
    report_progress: impl FnMut(usize, usize, &str),
) -> Result<BuildReport, String> {
    run_selected_with_events(
        paths,
        mode,
        selection,
        runtime_targets,
        report_progress,
        process_output::write_to_terminal,
    )
}

/// Run a selected managed workspace operation and forward its child output.
pub fn run_selected_with_events(
    paths: &EnvironmentPaths,
    mode: BuildMode,
    selection: &WorkspaceProjectSelection,
    runtime_targets: &[String],
    report_progress: impl FnMut(usize, usize, &str),
    report_output: impl FnMut(OperationOutputStream, &str),
) -> Result<BuildReport, String> {
    run_selected_with_events_cancellable(
        paths,
        mode,
        selection,
        runtime_targets,
        report_progress,
        || false,
        report_output,
    )
}

/// Run a selected managed workspace operation with cooperative cancellation.
pub fn run_selected_with_events_cancellable(
    paths: &EnvironmentPaths,
    mode: BuildMode,
    selection: &WorkspaceProjectSelection,
    runtime_targets: &[String],
    report_progress: impl FnMut(usize, usize, &str),
    is_cancelled: impl FnMut() -> bool,
    mut report_output: impl FnMut(OperationOutputStream, &str),
) -> Result<BuildReport, String> {
    run_selected_with_structured_events_cancellable(
        paths,
        mode,
        selection,
        runtime_targets,
        report_progress,
        is_cancelled,
        |stream, text, _, _| report_output(stream, text),
    )
}

/// Run managed workspace tools and forward Cargo diagnostics as structured records.
pub fn run_selected_with_structured_events_cancellable(
    paths: &EnvironmentPaths,
    mode: BuildMode,
    selection: &WorkspaceProjectSelection,
    runtime_targets: &[String],
    report_progress: impl FnMut(usize, usize, &str),
    mut is_cancelled: impl FnMut() -> bool,
    mut report_output: impl FnMut(
        OperationOutputStream,
        &str,
        Option<StructuredDiagnostic>,
        Option<String>,
    ),
) -> Result<BuildReport, String> {
    validate_targets(runtime_targets)?;
    if is_cancelled() {
        return Err("operation cancelled".to_owned());
    }
    let manifest = WorkspaceManifest::load(paths)?;
    let projects = match selection {
        WorkspaceProjectSelection::All => manifest.cargo_projects().iter().collect::<Vec<_>>(),
        WorkspaceProjectSelection::Installable => manifest
            .cargo_projects()
            .iter()
            .filter(|project| !project.binaries().is_empty())
            .collect::<Vec<_>>(),
        WorkspaceProjectSelection::Named(name) => manifest
            .cargo_projects()
            .iter()
            .filter(|project| project.name() == name)
            .collect::<Vec<_>>(),
    };
    if projects.is_empty() {
        return Err(format!(
            "source root '{}' has no Cargo workspaces matching the selected project scope",
            manifest.id(),
        ));
    }
    let targets = if runtime_targets.is_empty() || mode == BuildMode::ResolveLockfile {
        vec![None]
    } else {
        runtime_targets
            .iter()
            .map(|target| Some(target.as_str().to_owned()))
            .collect()
    };
    let steps = match mode {
        BuildMode::ResolveLockfile => vec![CargoStep::ResolveLockfile],
        BuildMode::Format => vec![CargoStep::Format],
        BuildMode::Check => vec![CargoStep::Check],
        BuildMode::Test => vec![CargoStep::Test],
        BuildMode::Build => vec![CargoStep::Build],
        BuildMode::BuildRelease => vec![CargoStep::BuildRelease],
        BuildMode::Validate => validation_steps().to_vec(),
        BuildMode::ValidateAndBuild => validation_steps_with_build().to_vec(),
    };
    let cargo = ApplicationCargo::discover(paths)?;
    run_plan_steps(
        projects.len(),
        targets.len(),
        steps.len(),
        |project, target, step| {
            if is_cancelled() {
                return Err("operation cancelled".to_owned());
            }
            let project = projects[project];
            let step = steps[step];
            run_step(
                paths,
                &cargo,
                project,
                step,
                targets[target].as_deref(),
                &mut is_cancelled,
                &mut report_output,
            )?;
            let target = targets[target]
                .as_deref()
                .map(|target| format!(" for {target}"))
                .unwrap_or_default();
            Ok(format!(
                "Finished {} for {}{target}",
                step.label(),
                project.name()
            ))
        },
        report_progress,
    )?;
    Ok(BuildReport {
        projects: projects.len(),
        runtime_targets: runtime_targets.to_vec(),
    })
}

/// Remove the managed development build outputs for every Cargo project in a
/// source workspace while leaving release outputs and app data intact.
///
/// # Errors
///
/// Returns an error if the workspace is invalid, cleanup is cancelled, or a
/// project cache cannot be removed.
pub fn clean_development_cache(
    paths: &EnvironmentPaths,
    mut is_cancelled: impl FnMut() -> bool,
    mut report_progress: impl FnMut(usize, usize, &str),
) -> Result<(), String> {
    let manifest = WorkspaceManifest::load(paths)?;
    let projects = manifest.cargo_projects();
    if projects.is_empty() {
        return Err(format!(
            "source root '{}' has no Cargo workspaces to clean",
            manifest.id(),
        ));
    }

    let output_root = paths.installation().output_root();
    let vapor_root = paths.installation().vapor_root();
    let build_host = host_rust_target();
    let host_cache_root = vapor_core::cargo::cargo_host_targets_root(&vapor_root, &build_host)
        .map_err(|error| error.to_string())?;
    let root_layout = vapor_core::VaporRootLayout::from_root(vapor_root.to_path_buf());
    let legacy_abbreviated_host_cache_root = root_layout.cargo_targets().join(
        vapor_core::target::cargo_cache_component(&build_host)
            .ok_or_else(|| format!("unsupported Cargo build host `{build_host}`"))?,
    );
    let legacy_host_cache_root = root_layout.build_cache().join(&build_host);
    ensure_real_directory_chain(&vapor_root, &host_cache_root)?;
    let total = projects.len();
    for (index, project) in projects.iter().enumerate() {
        if is_cancelled() {
            return Err("operation cancelled".to_owned());
        }
        let cache_ids = cargo_cache_ids_for_cleanup(
            project.cargo_target_id(),
            project.legacy_cargo_target_id(),
        );
        let _cache_locks = cache_ids
            .iter()
            .map(|project_id| {
                vapor_core::cargo::lock_cargo_workspace(&vapor_root, &build_host, project_id)
                    .map_err(|error| format!("could not lock Cargo workspace cache: {error}"))
            })
            .collect::<Result<Vec<_>, _>>()?;

        // Read targets only after taking the workspace lock. A build that was
        // creating its first target tree must finish before this enumeration,
        // so clean cannot miss the directory and leave the cache behind.
        for profile in ["debug", "dev"] {
            let profile_root = output_root.join(profile);
            let project_output = profile_root.join(project.name());
            if let Some(parent) = project_output.parent() {
                ensure_real_directory_chain(&vapor_root, parent)?;
            }
            remove_named_build_cache(&profile_root, project.name())?;
        }
        remove_build_target_caches(&host_cache_root, &cache_ids)?;
        for (host_root, is_legacy) in [
            (legacy_abbreviated_host_cache_root.as_path(), false),
            (legacy_host_cache_root.as_path(), true),
        ] {
            for target in read_cache_target_directories(host_root, &vapor_root)? {
                let parent = if is_legacy {
                    host_root.join(&target)
                } else {
                    let runtime_target =
                        vapor_core::target::runtime_target_for_cargo_cache_component(&target)
                            .ok_or_else(|| {
                                format!("unsupported Cargo cache target directory `{target}`")
                            })?;
                    vapor_core::cargo::cargo_snapshot_parent(
                        &vapor_root,
                        &build_host,
                        runtime_target,
                    )
                    .map_err(|error| error.to_string())?
                };
                if is_legacy {
                    remove_legacy_build_target_caches(&parent, &cache_ids)?;
                } else {
                    remove_build_target_caches(&parent, &cache_ids)?;
                }
            }
        }
        report_progress(index + 1, total, project.name());
    }
    Ok(())
}

fn cargo_cache_ids_for_cleanup<'a>(canonical: &'a str, legacy: &'a str) -> Vec<&'a str> {
    let mut ids = vec![canonical, legacy];
    ids.sort_unstable();
    ids.dedup();
    ids
}

fn remove_build_target_caches(cache_root: &Path, project_ids: &[&str]) -> Result<(), String> {
    for project_id in project_ids {
        remove_build_target_cache(cache_root, project_id)?;
    }
    Ok(())
}

fn remove_legacy_build_target_caches(
    cache_root: &Path,
    project_ids: &[&str],
) -> Result<(), String> {
    for project_id in project_ids {
        remove_legacy_build_target_cache(cache_root, project_id)?;
    }
    Ok(())
}

fn remove_named_build_cache(cache_root: &Path, entry_name: &str) -> Result<(), String> {
    let path = Path::new(entry_name);
    let mut components = path.components();
    if !matches!(components.next(), Some(std::path::Component::Normal(_)))
        || components.next().is_some()
    {
        return Err(format!(
            "build cache entry must be a single directory name: {entry_name}"
        ));
    }

    match fs::symlink_metadata(cache_root) {
        Ok(metadata) if metadata.is_dir() && !metadata.file_type().is_symlink() => {}
        Ok(_) => {
            return Err(format!(
                "build cache parent is not a real directory: {}",
                cache_root.display()
            ));
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => {
            return Err(format!(
                "could not inspect build cache parent '{}': {error}",
                cache_root.display()
            ));
        }
    }
    let target = cache_root.join(path);
    let metadata = match fs::symlink_metadata(&target) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => {
            return Err(format!(
                "could not inspect development build cache '{}': {error}",
                target.display()
            ));
        }
    };
    let result = if metadata.file_type().is_symlink() {
        fs::remove_file(&target)
    } else if metadata.is_dir() {
        fs::remove_dir_all(&target)
    } else {
        return Err(format!(
            "development build cache path is not a directory: {}",
            target.display()
        ));
    };
    result.map_err(|error| {
        format!(
            "could not remove development build cache '{}': {error}",
            target.display()
        )
    })
}

fn read_cache_target_directories(
    cache_root: &Path,
    vapor_root: &Path,
) -> Result<Vec<String>, String> {
    ensure_real_directory_chain(vapor_root, cache_root)?;
    match fs::symlink_metadata(cache_root) {
        Ok(metadata) if metadata.is_dir() && !metadata.file_type().is_symlink() => {}
        Ok(_) => {
            return Err(format!(
                "Cargo cache host root is not a real directory: {}",
                cache_root.display()
            ));
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => {
            return Err(format!(
                "could not inspect Cargo cache host root '{}': {error}",
                cache_root.display()
            ));
        }
    }
    let mut targets = Vec::new();
    for entry in fs::read_dir(cache_root).map_err(|error| {
        format!(
            "could not enumerate Cargo target caches '{}': {error}",
            cache_root.display()
        )
    })? {
        let entry = entry.map_err(|error| {
            format!(
                "could not read Cargo target cache entry '{}': {error}",
                cache_root.display()
            )
        })?;
        let file_type = entry.file_type().map_err(|error| {
            format!(
                "could not inspect Cargo target cache entry '{}': {error}",
                entry.path().display()
            )
        })?;
        if file_type.is_symlink() || !file_type.is_dir() {
            continue;
        }
        let Some(target) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        if vapor_core::target::runtime_target_for_cargo_cache_component(&target).is_none() {
            // Older Core installs placed `debug/` and `release/` directly
            // below this host directory. They are legacy profile roots, not
            // target-specific workspace caches, and remain untouched here.
            continue;
        }
        targets.push(target);
    }
    targets.sort();
    Ok(targets)
}

fn ensure_real_directory_chain(root: &Path, directory: &Path) -> Result<(), String> {
    let relative = directory.strip_prefix(root).map_err(|_| {
        format!(
            "Vapor build-cache path '{}' is outside Vapor root '{}'",
            directory.display(),
            root.display()
        )
    })?;
    let canonical_root = match fs::canonicalize(root) {
        Ok(path) => path,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => {
            return Err(format!(
                "could not resolve Vapor root '{}': {error}",
                root.display()
            ));
        }
    };
    let mut current = canonical_root;
    for component in relative.components() {
        let std::path::Component::Normal(name) = component else {
            return Err(format!(
                "Vapor build-cache directory contains an unsafe path component: {}",
                directory.display()
            ));
        };
        current.push(name);
        let metadata = match fs::symlink_metadata(&current) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(error) => {
                return Err(format!(
                    "could not inspect Vapor build-cache directory '{}': {error}",
                    current.display()
                ));
            }
        };
        if metadata.file_type().is_symlink() || !metadata.is_dir() {
            return Err(format!(
                "Vapor build-cache parent must be a real directory: {}",
                current.display()
            ));
        }
    }
    Ok(())
}

fn remove_build_target_cache(cache_root: &Path, project_id: &str) -> Result<(), String> {
    if project_id.len() != 64 || !project_id.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(format!(
            "build cache project ID must be a 64-character hexadecimal identity: {project_id}"
        ));
    }
    remove_named_build_cache(cache_root, project_id)
}

fn remove_legacy_build_target_cache(cache_root: &Path, project_id: &str) -> Result<(), String> {
    if project_id.len() != 64 || !project_id.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(format!(
            "build cache project ID must be a 64-character hexadecimal identity: {project_id}"
        ));
    }
    remove_named_build_cache(&cache_root.join("projects"), project_id)
}

pub(crate) fn cargo_target_directory(
    paths: &EnvironmentPaths,
    project: &CargoProject,
    runtime_target: &str,
) -> Result<std::path::PathBuf, String> {
    vapor_core::cargo::workspace_cargo_target_dir(
        &paths.installation().vapor_root(),
        &host_rust_target(),
        runtime_target,
        project.cargo_target_id(),
    )
    .map_err(|error| error.to_string())
}

pub(crate) fn lock_project_cargo_targets(
    paths: &EnvironmentPaths,
    project: &CargoProject,
) -> Result<vapor_core::cargo::CargoWorkspaceLock, String> {
    vapor_core::cargo::lock_cargo_workspace(
        &paths.installation().vapor_root(),
        &host_rust_target(),
        project.cargo_target_id(),
    )
    .map_err(|error| format!("could not lock Cargo workspace cache: {error}"))
}

pub(crate) fn materialize_project_outputs(
    paths: &EnvironmentPaths,
    project: &CargoProject,
    runtime_target: &str,
    profile: &str,
) -> Result<(), String> {
    let target_root = cargo_target_directory(paths, project, runtime_target)?;
    let cargo_profile = cargo_profile_name(profile);
    let source_root = cargo_artifact_profile_root(&target_root, runtime_target, cargo_profile);
    let output_root = staged_project_profile_root(
        &paths.installation().output_root(),
        project.name(),
        runtime_target,
        profile,
    );
    for binary in project.binaries() {
        let name = if runtime_target.contains("windows") && !binary.ends_with(".exe") {
            format!("{binary}.exe")
        } else {
            binary.clone()
        };
        copy_declared_artifact(&source_root, &output_root, &name)?;
    }
    for library in project.libraries(runtime_target) {
        copy_declared_artifact(&source_root, &output_root, library)?;
    }
    Ok(())
}

fn cargo_artifact_profile_root(
    target_root: &Path,
    runtime_target: &str,
    cargo_profile: &str,
) -> std::path::PathBuf {
    target_root.join(runtime_target).join(cargo_profile)
}

pub(crate) fn staged_project_profile_root(
    output_root: &Path,
    project: &str,
    runtime_target: &str,
    profile: &str,
) -> std::path::PathBuf {
    output_root
        .join(cargo_profile_name(profile))
        .join(project)
        .join(runtime_target)
}

fn cargo_profile_name(profile: &str) -> &str {
    match profile {
        "dev" => "debug",
        profile => profile,
    }
}

fn copy_declared_artifact(
    source_root: &Path,
    output_root: &Path,
    filename: &str,
) -> Result<(), String> {
    let path = Path::new(filename);
    if path.components().count() != 1
        || !matches!(
            path.components().next(),
            Some(std::path::Component::Normal(_))
        )
    {
        return Err(format!(
            "declared Cargo artifact must be a single filename: {filename}"
        ));
    }
    let source = source_root.join(path);
    let destination = output_root.join(path);
    if !source.is_file() {
        return Err(format!(
            "expected Cargo artifact is missing: {}",
            source.display()
        ));
    }
    fs::create_dir_all(output_root)
        .map_err(|error| format!("could not create '{}': {error}", output_root.display()))?;
    fs::copy(&source, &destination).map_err(|error| {
        format!(
            "could not stage Cargo artifact '{}' at '{}': {error}",
            source.display(),
            destination.display()
        )
    })?;
    Ok(())
}

fn run_plan_steps(
    project_count: usize,
    target_count: usize,
    step_count: usize,
    mut run_step: impl FnMut(usize, usize, usize) -> Result<String, String>,
    mut report_progress: impl FnMut(usize, usize, &str),
) -> Result<(), String> {
    let total = project_count * target_count * step_count;
    let mut completed = 0;
    for project in 0..project_count {
        for target in 0..target_count {
            for step in 0..step_count {
                let message = run_step(project, target, step)?;
                completed += 1;
                report_progress(completed, total, &message);
            }
        }
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CargoStep {
    ResolveLockfile,
    Format,
    FmtCheck,
    Check,
    Test,
    Clippy,
    Doc,
    Build,
    BuildRelease,
}

impl CargoStep {
    fn label(self) -> &'static str {
        match self {
            Self::ResolveLockfile => "lockfile refresh",
            Self::Format => "formatting",
            Self::FmtCheck => "format check",
            Self::Check => "check",
            Self::Test => "tests",
            Self::Clippy => "Clippy",
            Self::Doc => "documentation",
            Self::Build => "development build",
            Self::BuildRelease => "release build",
        }
    }
}

fn validation_steps() -> &'static [CargoStep] {
    &[
        CargoStep::FmtCheck,
        CargoStep::Check,
        CargoStep::Test,
        CargoStep::Clippy,
        CargoStep::Doc,
    ]
}

fn validation_steps_with_build() -> &'static [CargoStep] {
    &[
        CargoStep::FmtCheck,
        CargoStep::Check,
        CargoStep::Test,
        CargoStep::Clippy,
        CargoStep::Doc,
        CargoStep::Build,
    ]
}

fn cargo_args(step: CargoStep, target: Option<&str>) -> Vec<String> {
    let mut args = match step {
        CargoStep::ResolveLockfile => vec!["update", "--workspace", "--offline"],
        CargoStep::Format | CargoStep::FmtCheck => vec!["fmt", "--all"],
        CargoStep::Check => vec!["check", "--workspace", "--all-targets", "--locked"],
        CargoStep::Test => {
            let mut args = vec!["test", "--workspace", "--all-targets", "--locked"];
            if target.is_some_and(|target| target != host_rust_target()) {
                args.push("--no-run");
            }
            args
        }
        CargoStep::Clippy => vec!["clippy", "--workspace", "--all-targets", "--locked"],
        CargoStep::Doc => vec!["doc", "--workspace", "--no-deps", "--locked"],
        CargoStep::Build => vec!["build", "--workspace", "--locked"],
        CargoStep::BuildRelease => vec!["build", "--workspace", "--locked", "--release"],
    }
    .into_iter()
    .map(str::to_owned)
    .collect::<Vec<_>>();
    if !matches!(
        step,
        CargoStep::Format | CargoStep::FmtCheck | CargoStep::ResolveLockfile
    ) {
        args.extend(["--message-format".to_owned(), "json".to_owned()]);
    }
    if !matches!(
        step,
        CargoStep::Format | CargoStep::FmtCheck | CargoStep::ResolveLockfile
    ) && let Some(target) = target
    {
        args.extend(["--target".to_owned(), target.to_owned()]);
    }
    args
}

fn cargo_invocation_args(
    step: CargoStep,
    target: Option<&str>,
    manifest: &std::path::Path,
) -> Vec<std::ffi::OsString> {
    let mut args = cargo_args(step, target)
        .into_iter()
        .map(std::ffi::OsString::from)
        .collect::<Vec<_>>();
    args.push("--manifest-path".into());
    args.push(vapor_core::managed_process::external_process_path(manifest));
    match step {
        CargoStep::FmtCheck => args.extend(["--".into(), "--check".into()]),
        CargoStep::Clippy => args.extend(["--".into(), "-D".into(), "warnings".into()]),
        _ => {}
    }
    args
}

fn run_step(
    paths: &EnvironmentPaths,
    cargo: &ApplicationCargo,
    project: &CargoProject,
    step: CargoStep,
    target: Option<&str>,
    is_cancelled: &mut impl FnMut() -> bool,
    report_output: &mut impl FnMut(
        OperationOutputStream,
        &str,
        Option<StructuredDiagnostic>,
        Option<String>,
    ),
) -> Result<(), String> {
    let source_manifest = paths.source().root().join(project.manifest());
    let working_directory = source_manifest.parent().ok_or_else(|| {
        format!(
            "Cargo manifest has no parent: {}",
            source_manifest.display()
        )
    })?;
    let runtime_target = target
        .map(str::to_owned)
        .unwrap_or_else(host_runtime_target);
    let _cache_lock = lock_project_cargo_targets(paths, project)?;
    let target_directory = cargo_target_directory(paths, project, &runtime_target)?;
    let mut command = cargo.command();
    command
        .args(cargo_invocation_args(
            step,
            (!matches!(
                step,
                CargoStep::Format | CargoStep::FmtCheck | CargoStep::ResolveLockfile
            ))
            .then_some(runtime_target.as_str()),
            &source_manifest,
        ))
        .current_dir(vapor_core::managed_process::external_process_path(
            working_directory,
        ))
        .env(
            "CARGO_TARGET_DIR",
            vapor_core::managed_process::external_process_path(&target_directory),
        );
    if is_foreign_target(Some(&runtime_target)) {
        // Cross-target outputs are build/package products rather than the
        // interactive host edit/run loop. Avoid retaining a second large
        // incremental compiler database for each foreign target.
        command.env("CARGO_INCREMENTAL", "0");
    }
    if !matches!(
        step,
        CargoStep::Format | CargoStep::FmtCheck | CargoStep::ResolveLockfile
    ) {
        cross_toolchain::configure_linker_env(
            &mut command,
            paths.installation().vapor_root(),
            &runtime_target,
        )?;
    }
    if step == CargoStep::Doc {
        command.env("RUSTDOCFLAGS", "-D warnings");
    }
    eprintln!("==> {}: {}", project.name(), step_label(step, target));
    let status = process_output::run_cancellable_with_line_limit(
        &mut command,
        is_cancelled,
        MAX_CARGO_JSON_LINE_BYTES,
        |stream, line| {
            let parsed = if stream == OperationOutputStream::Stdout
                && !matches!(
                    step,
                    CargoStep::Format | CargoStep::FmtCheck | CargoStep::ResolveLockfile
                ) {
                super::cargo_output::parse_cargo_output_line(line)
            } else {
                super::cargo_output::CargoOutputLine {
                    display_text: line.to_owned(),
                    diagnostic: None,
                    raw_payload: None,
                }
            };
            report_output(
                stream,
                &parsed.display_text,
                parsed.diagnostic,
                parsed.raw_payload,
            );
        },
    )
    .map_err(|error| {
        format!(
            "failed to run {} for '{}': {error}",
            step_label(step, target),
            project.name()
        )
    })?;
    if status.success() {
        match step {
            CargoStep::Build => {
                materialize_project_outputs(paths, project, &runtime_target, "dev")?;
            }
            CargoStep::BuildRelease => {
                materialize_project_outputs(paths, project, &runtime_target, "release")?;
            }
            _ => {}
        }
        Ok(())
    } else {
        Err(format!(
            "{} failed for project '{}' with {status}",
            step_label(step, target),
            project.name()
        ))
    }
}

fn is_foreign_target(target: Option<&str>) -> bool {
    target.is_some_and(|target| target != host_rust_target())
}

fn step_label(step: CargoStep, target: Option<&str>) -> &'static str {
    match step {
        CargoStep::ResolveLockfile => "update --workspace --offline",
        CargoStep::Format => "fmt",
        CargoStep::FmtCheck => "fmt --check",
        CargoStep::Check => "check",
        CargoStep::Test if target.is_none_or(|target| target == host_rust_target()) => "test",
        CargoStep::Test => "test --no-run",
        CargoStep::Clippy => "clippy",
        CargoStep::Doc => "doc",
        CargoStep::Build => "build",
        CargoStep::BuildRelease => "build --release",
    }
}

fn validate_targets(targets: &[String]) -> Result<(), String> {
    let mut seen = std::collections::BTreeSet::new();
    for target in targets {
        validate_runtime_target(target)?;
        if !seen.insert(target) {
            return Err(format!("duplicate runtime target: {target}"));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{
        BuildMode, CargoStep, SnapshotRestoreOutcome, cargo_args, cargo_artifact_profile_root,
        cargo_cache_ids_for_cleanup, cargo_invocation_args, ensure_real_directory_chain,
        read_cache_target_directories, remove_build_target_cache, remove_legacy_build_target_cache,
        restore_then_run_build, run_plan_steps, snapshot_restore_targets,
        staged_project_profile_root, validation_steps, validation_steps_with_build,
    };
    use std::path::Path;

    #[test]
    fn snapshot_restore_targets_follow_build_modes_and_host_default() {
        assert_eq!(snapshot_restore_targets(BuildMode::Format, &[]), None);
        assert_eq!(
            snapshot_restore_targets(BuildMode::ResolveLockfile, &[]),
            None
        );
        assert_eq!(
            snapshot_restore_targets(BuildMode::Build, &[]),
            Some(vec![super::host_runtime_target()])
        );
        assert_eq!(
            snapshot_restore_targets(BuildMode::Test, &["x86_64-pc-windows-gnullvm".to_owned()]),
            Some(vec!["x86_64-pc-windows-gnullvm".to_owned()])
        );
    }

    #[test]
    fn snapshot_restore_precedes_exactly_one_managed_build_even_when_unavailable() {
        use super::SnapshotTargetRestoreOutcome as TargetOutcome;
        use super::SnapshotTargetRestoreResult as TargetResult;

        for outcome in [
            SnapshotRestoreOutcome::Targets(vec![TargetOutcome {
                target: "x86_64-unknown-linux-gnu".to_owned(),
                result: TargetResult::Restored,
            }]),
            SnapshotRestoreOutcome::Targets(vec![TargetOutcome {
                target: "x86_64-unknown-linux-gnu".to_owned(),
                result: TargetResult::Unavailable {
                    reason: "no published candidate".to_owned(),
                },
            }]),
            SnapshotRestoreOutcome::Targets(vec![TargetOutcome {
                target: "x86_64-unknown-linux-gnu".to_owned(),
                result: TargetResult::Incompatible {
                    reason: "toolchain identity differs".to_owned(),
                },
            }]),
            SnapshotRestoreOutcome::Targets(vec![TargetOutcome {
                target: "x86_64-unknown-linux-gnu".to_owned(),
                result: TargetResult::Rejected {
                    reason: "signature verification failed".to_owned(),
                },
            }]),
            SnapshotRestoreOutcome::Targets(vec![
                TargetOutcome {
                    target: "x86_64-unknown-linux-gnu".to_owned(),
                    result: TargetResult::Restored,
                },
                TargetOutcome {
                    target: "x86_64-pc-windows-gnullvm".to_owned(),
                    result: TargetResult::Unavailable {
                        reason: "no published candidate".to_owned(),
                    },
                },
            ]),
        ] {
            let calls = std::cell::RefCell::new(Vec::new());
            let mut cancelled = || false;
            let (actual_outcome, build_result) = restore_then_run_build(
                &mut cancelled,
                |_| {
                    calls.borrow_mut().push("restore");
                    outcome.clone()
                },
                |_| {
                    calls.borrow_mut().push("build");
                    Ok::<_, String>("managed-build")
                },
            )
            .expect("fallback always performs the requested build");

            assert_eq!(actual_outcome, outcome);
            assert_eq!(build_result, "managed-build");
            assert_eq!(*calls.borrow(), vec!["restore", "build"]);
        }
    }

    #[test]
    fn snapshot_restore_does_not_retry_a_failed_managed_build() {
        let mut build_calls = 0;
        let mut cancelled = || false;
        let result = restore_then_run_build(
            &mut cancelled,
            |_| SnapshotRestoreOutcome::Targets(vec![]),
            |_| {
                build_calls += 1;
                Err::<(), _>("requested cargo build failed".to_owned())
            },
        );

        assert_eq!(result, Err("requested cargo build failed".to_owned()));
        assert_eq!(build_calls, 1);
    }

    #[test]
    fn cancellation_before_restore_skips_restore_and_build() {
        let mut cancelled = || true;
        let mut restore_called = false;
        let mut build_called = false;
        let result = restore_then_run_build(
            &mut cancelled,
            |_| {
                restore_called = true;
                SnapshotRestoreOutcome::Targets(vec![super::SnapshotTargetRestoreOutcome {
                    target: "x86_64-unknown-linux-gnu".to_owned(),
                    result: super::SnapshotTargetRestoreResult::Unavailable {
                        reason: "no candidate".to_owned(),
                    },
                }])
            },
            |_| {
                build_called = true;
                Ok::<_, String>(())
            },
        );

        assert_eq!(result, Err("operation cancelled".to_owned()));
        assert!(!restore_called);
        assert!(!build_called);
    }

    #[test]
    fn cleaning_a_workspace_cache_preserves_other_generated_outputs() {
        let cache_root = std::env::temp_dir().join(format!(
            "vapor-workspace-build-clean-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("system clock after epoch")
                .as_nanos()
        ));
        let project_id = "a".repeat(64);
        let project_cache = cache_root.join(&project_id);
        let other_project = cache_root.join("b".repeat(64));
        let other_target = cache_root.join("x86_64-pc-windows-gnullvm");
        let smoke_output = cache_root.join("vapor-smoke-20261019");
        let release_output = cache_root.join("release");
        std::fs::create_dir_all(project_cache.join("x86_64-unknown-linux-gnu/debug/deps")).unwrap();
        std::fs::create_dir_all(&other_project).unwrap();
        std::fs::create_dir_all(&other_target).unwrap();
        std::fs::create_dir_all(&smoke_output).unwrap();
        std::fs::create_dir_all(&release_output).unwrap();
        std::fs::write(
            project_cache.join("x86_64-unknown-linux-gnu/debug/deps/cache-file"),
            b"build cache",
        )
        .unwrap();
        std::fs::write(smoke_output.join("preserve"), b"smoke output").unwrap();
        std::fs::write(release_output.join("preserve"), b"release output").unwrap();

        remove_build_target_cache(&cache_root, &project_id).unwrap();

        assert!(!project_cache.exists());
        assert!(other_project.is_dir());
        assert!(smoke_output.join("preserve").is_file());
        assert!(release_output.join("preserve").is_file());
        assert!(other_target.is_dir());
        std::fs::remove_dir_all(cache_root).unwrap();
    }

    #[test]
    fn cleaning_removes_legacy_and_canonical_cargo_caches_only_once_each() {
        let cache_root = std::env::temp_dir().join(format!(
            "vapor-workspace-build-clean-identities-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("system clock after epoch")
                .as_nanos()
        ));
        let canonical_id = "a".repeat(64);
        let legacy_id = "b".repeat(64);
        let unrelated_id = "c".repeat(64);
        let canonical_cache = cache_root.join(&canonical_id);
        let legacy_cache = cache_root.join("projects").join(&legacy_id);
        let unrelated_cache = cache_root.join(&unrelated_id);
        std::fs::create_dir_all(&canonical_cache).unwrap();
        std::fs::create_dir_all(&legacy_cache).unwrap();
        std::fs::create_dir_all(&unrelated_cache).unwrap();

        let cleanup_ids = cargo_cache_ids_for_cleanup(&canonical_id, &legacy_id);
        assert_eq!(cleanup_ids, vec![canonical_id.as_str(), legacy_id.as_str()]);
        remove_build_target_cache(&cache_root, &cleanup_ids[0]).unwrap();
        remove_legacy_build_target_cache(&cache_root, &cleanup_ids[1]).unwrap();

        assert!(!canonical_cache.exists());
        assert!(!legacy_cache.exists());
        assert!(unrelated_cache.is_dir());
        assert_eq!(
            cargo_cache_ids_for_cleanup(&canonical_id, &canonical_id),
            vec![canonical_id.as_str()]
        );
        std::fs::remove_dir_all(cache_root).unwrap();
    }

    #[test]
    fn cleaning_rejects_target_names_that_escape_the_cache_root() {
        let cache_root = std::env::temp_dir().join(format!(
            "vapor-workspace-build-clean-path-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("system clock after epoch")
                .as_nanos()
        ));
        let outside = cache_root.parent().unwrap().join(format!(
            "vapor-workspace-build-clean-outside-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&cache_root).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        let marker = outside.join("preserve");
        std::fs::write(&marker, b"keep").unwrap();
        assert!(remove_build_target_cache(&cache_root, "../outside").is_err());
        assert!(marker.is_file());

        std::fs::remove_dir_all(cache_root).unwrap();
        std::fs::remove_dir_all(outside).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn cache_parent_validation_rejects_symlinks_before_deletion() {
        use std::os::unix::fs::symlink;

        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("system clock after epoch")
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "vapor-cache-symlink-parent-{}-{stamp}",
            std::process::id()
        ));
        let vapor_root = root.join("user-data");
        let outside = root.join("outside");
        std::fs::create_dir_all(&vapor_root).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        symlink(&outside, vapor_root.join("targets")).unwrap();

        let error = ensure_real_directory_chain(&vapor_root, &vapor_root.join("targets/build"))
            .unwrap_err();
        assert!(error.contains("real directory"));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn cleanup_discovers_runtime_targets_and_ignores_legacy_profile_roots() {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("system clock after epoch")
            .as_nanos();
        let vapor_root = std::env::temp_dir().join(format!(
            "vapor-cache-target-discovery-{}-{stamp}",
            std::process::id()
        ));
        let host_root = vapor_root.join("targets/linux-gnu");
        std::fs::create_dir_all(host_root.join("win-gnu")).unwrap();
        std::fs::create_dir_all(host_root.join("linux-gnu")).unwrap();
        std::fs::create_dir_all(host_root.join("debug")).unwrap();
        std::fs::create_dir_all(host_root.join("release")).unwrap();

        let targets = read_cache_target_directories(&host_root, &vapor_root).unwrap();

        assert_eq!(targets, ["linux-gnu", "win-gnu"]);
        assert!(host_root.join("debug").is_dir());
        assert!(host_root.join("release").is_dir());
        std::fs::remove_dir_all(vapor_root).unwrap();
    }

    #[test]
    fn cleanup_removes_flat_os_workspace_cache_roots() {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("system clock after epoch")
            .as_nanos();
        let vapor_root = std::env::temp_dir().join(format!(
            "vapor-cache-flat-target-cleanup-{}-{stamp}",
            std::process::id()
        ));
        let workspace_id = "a".repeat(64);
        let host_root = vapor_root.join("targets/windows");
        std::fs::create_dir_all(host_root.join(&workspace_id)).unwrap();
        std::fs::write(host_root.join(&workspace_id).join("marker"), b"cache").unwrap();

        remove_build_target_cache(&host_root, &workspace_id).unwrap();

        assert!(!host_root.join(&workspace_id).exists());
        std::fs::remove_dir_all(vapor_root).unwrap();
    }

    #[test]
    fn cargo_outputs_use_the_explicit_target_and_staging_convention() {
        let target_root = Path::new("/vapor-user-data/targets/windows/id");
        assert_eq!(
            cargo_artifact_profile_root(target_root, "x86_64-unknown-linux-gnu", "release"),
            Path::new("/vapor-user-data/targets/windows/id/x86_64-unknown-linux-gnu/release")
        );
        assert_eq!(
            staged_project_profile_root(
                Path::new("/vapor-user-data/output"),
                "vapor",
                "x86_64-unknown-linux-gnu",
                "dev",
            ),
            Path::new("/vapor-user-data/output/debug/vapor/x86_64-unknown-linux-gnu")
        );
        assert_eq!(
            staged_project_profile_root(
                Path::new("/vapor-user-data/output"),
                "vapor",
                "x86_64-pc-windows-gnullvm",
                "release",
            ),
            Path::new("/vapor-user-data/output/release/vapor/x86_64-pc-windows-gnullvm")
        );
    }

    #[test]
    fn workspace_plan_reports_progress_after_each_successful_step() {
        let mut calls = Vec::new();
        let mut progress = Vec::new();

        run_plan_steps(
            2,
            2,
            3,
            |project, target, step| {
                calls.push((project, target, step));
                Ok(format!("step-{project}-{target}-{step}"))
            },
            |completed, total, label| progress.push((completed, total, label.to_owned())),
        )
        .unwrap();

        assert_eq!(calls.len(), 12);
        assert_eq!(calls[0], (0, 0, 0));
        assert_eq!(calls[11], (1, 1, 2));
        assert_eq!(progress.first(), Some(&(1, 12, "step-0-0-0".to_owned())));
        assert_eq!(progress.last(), Some(&(12, 12, "step-1-1-2".to_owned())));
        assert!(progress.windows(2).all(|pair| pair[0].0 < pair[1].0));
    }

    #[test]
    fn workspace_plan_stops_progress_when_a_step_fails() {
        let mut progress = Vec::new();

        let result = run_plan_steps(
            2,
            1,
            2,
            |project, _, step| {
                if project == 0 && step == 1 {
                    Err("step failed".to_owned())
                } else {
                    Ok(format!("step-{project}-{step}"))
                }
            },
            |completed, total, label| progress.push((completed, total, label.to_owned())),
        );

        assert_eq!(result.unwrap_err(), "step failed");
        assert_eq!(progress, [(1, 4, "step-0-0".to_owned())]);
    }

    #[test]
    fn format_check_keeps_manifest_selection_before_rustfmt_arguments() {
        assert_eq!(
            cargo_invocation_args(
                CargoStep::FmtCheck,
                None,
                std::path::Path::new("Cargo.toml")
            ),
            [
                "fmt",
                "--all",
                "--manifest-path",
                "Cargo.toml",
                "--",
                "--check"
            ]
            .map(std::ffi::OsString::from)
        );
    }

    #[test]
    fn clippy_keeps_manifest_selection_before_driver_arguments() {
        assert_eq!(
            cargo_invocation_args(CargoStep::Clippy, None, std::path::Path::new("Cargo.toml")),
            [
                "clippy",
                "--workspace",
                "--all-targets",
                "--locked",
                "--message-format",
                "json",
                "--manifest-path",
                "Cargo.toml",
                "--",
                "-D",
                "warnings"
            ]
            .map(std::ffi::OsString::from)
        );
    }

    #[test]
    fn workspace_format_action_runs_rustfmt_without_check_only_mode() {
        assert_eq!(cargo_args(CargoStep::Format, None), ["fmt", "--all"]);
    }

    #[test]
    fn build_does_not_select_release_or_cross_target_outputs_on_host() {
        assert_eq!(
            cargo_args(CargoStep::Build, None),
            [
                "build",
                "--workspace",
                "--locked",
                "--message-format",
                "json"
            ]
        );
    }

    #[test]
    fn explicitly_selected_host_target_is_passed_to_cargo() {
        let host = super::host_runtime_target();
        let args = cargo_args(CargoStep::Build, Some(&host));
        assert!(
            args.windows(2)
                .any(|arguments| { arguments[0] == "--target" && arguments[1] == host })
        );
    }

    #[test]
    fn compiler_host_and_runtime_target_are_classified_separately() {
        let rust_host = super::host_rust_target();
        let runtime_target = super::host_runtime_target();
        assert!(!super::is_foreign_target(Some(&rust_host)));
        assert_eq!(
            super::is_foreign_target(Some(&runtime_target)),
            runtime_target != rust_host
        );
        assert!(!super::is_foreign_target(None));
    }

    #[test]
    fn release_build_uses_cargo_release_profile() {
        assert_eq!(
            cargo_args(CargoStep::BuildRelease, None),
            [
                "build",
                "--workspace",
                "--locked",
                "--release",
                "--message-format",
                "json"
            ]
        );
    }

    #[test]
    fn cross_target_tests_compile_without_trying_to_run_foreign_binaries() {
        assert_eq!(
            cargo_args(CargoStep::Test, Some("x86_64-pc-windows-gnullvm")),
            [
                "test",
                "--workspace",
                "--all-targets",
                "--locked",
                "--no-run",
                "--message-format",
                "json",
                "--target",
                "x86_64-pc-windows-gnullvm"
            ]
        );
    }

    #[test]
    fn publication_validation_builds_in_order_without_promoting_outputs() {
        assert_eq!(
            validation_steps_with_build(),
            [
                CargoStep::FmtCheck,
                CargoStep::Check,
                CargoStep::Test,
                CargoStep::Clippy,
                CargoStep::Doc,
                CargoStep::Build
            ]
        );
    }

    #[test]
    fn validation_workflow_does_not_build_or_promote_outputs() {
        assert_eq!(
            validation_steps(),
            [
                CargoStep::FmtCheck,
                CargoStep::Check,
                CargoStep::Test,
                CargoStep::Clippy,
                CargoStep::Doc,
            ]
        );
    }
}
