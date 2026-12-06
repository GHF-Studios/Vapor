//! Shared portable Developer setup restore lifecycle.

use crate::{
    PortableDeveloperSetupProfile, PortableRepositoryPin, VaporInstallation,
    git_provider::GitProvider,
};
use std::{
    fs,
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

/// Summary of the state established by a portable Developer setup restore.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PortableDeveloperRestoreReport {
    pub superworkspace_root: PathBuf,
    pub restored_source_roots: Vec<PathBuf>,
    pub preserved_source_roots: Vec<PreservedSourceRoot>,
    pub registered_source_roots: Vec<PathBuf>,
    pub active_source: Option<PathBuf>,
    pub developer_tools_configured: bool,
    pub ide_reconciled: bool,
    /// Differences between export-time non-toolchain version observations and
    /// the current setup after restore. Rust toolchain pins are checked before
    /// restore begins and must match this Vapor installation.
    pub version_observation_notes: Vec<String>,
    pub staging_cleanup_warnings: Vec<PathBuf>,
}

/// An existing repository tree that matched the profile and was left in place.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreservedSourceRoot {
    pub root: PathBuf,
    pub has_local_changes: bool,
}

/// Restore failure with enough state for callers to explain partial completion.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PortableDeveloperRestoreError {
    pub message: String,
    pub restored_source_roots: Vec<PathBuf>,
    pub staging_leftovers: Vec<PathBuf>,
    pub developer_tools_configured: bool,
    pub sources_registered: bool,
}

impl std::fmt::Display for PortableDeveloperRestoreError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{}", self.message)?;
        if self.developer_tools_configured {
            write!(formatter, " Developer tools were configured.")?;
        }
        if !self.restored_source_roots.is_empty() {
            write!(
                formatter,
                " Newly activated source trees remain at: {}.",
                display_paths(&self.restored_source_roots)
            )?;
        }
        if self.sources_registered {
            write!(formatter, " Restored sources were registered.")?;
        }
        if !self.staging_leftovers.is_empty() {
            write!(
                formatter,
                " Restore staging may remain at: {}.",
                display_paths(&self.staging_leftovers)
            )?;
        }
        Ok(())
    }
}

impl std::error::Error for PortableDeveloperRestoreError {}

fn display_paths(paths: &[PathBuf]) -> String {
    paths
        .iter()
        .map(|path| path.display().to_string())
        .collect::<Vec<_>>()
        .join(", ")
}

fn version_observation_notes(
    exported: &PortableDeveloperSetupProfile,
    current: &PortableDeveloperSetupProfile,
) -> Vec<String> {
    let mut notes = Vec::new();
    compare_observed_version(
        &mut notes,
        "Vapor release",
        exported.active_release.as_deref(),
        current.active_release.as_deref(),
    );

    if let Some(exported_pin) = exported.toolchain_pin.as_ref() {
        let current_pin = current.toolchain_pin.as_ref();
        let exported_version = format!(
            "{} {} ({})",
            exported_pin.channel, exported_pin.version, exported_pin.date
        );
        let current_version =
            current_pin.map(|pin| format!("{} {} ({})", pin.channel, pin.version, pin.date));
        compare_observed_version(
            &mut notes,
            "Rust toolchain",
            Some(&exported_version),
            current_version.as_deref(),
        );
    }

    for exported_tool in &exported.managed_tools {
        if exported_tool.provider == "rust-toolchain" {
            continue;
        }
        // Schema 3 historically stored system Git in `managed_tools`; compare
        // it to the current host observation rather than claiming Vapor owns it.
        if exported.schema == 3 && exported_tool.provider == "git" {
            let current_git = current
                .host_prerequisites
                .iter()
                .find(|prerequisite| prerequisite.provider == "git");
            if let Some(current_git) = current_git {
                if exported_tool.installed_on_export_host == Some(true)
                    && current_git.installed_on_export_host == Some(false)
                {
                    notes.push(
                        "system Git: recorded as available in the exported profile but is missing on this host"
                            .to_owned(),
                    );
                }
                compare_observed_version(
                    &mut notes,
                    "system Git",
                    exported_tool.version.as_deref(),
                    current_git.version.as_deref(),
                );
            }
            continue;
        }
        let Some(current_tool) = current
            .managed_tools
            .iter()
            .find(|tool| tool.provider == exported_tool.provider)
        else {
            if exported_tool.version.is_some()
                || exported_tool.installed_on_export_host == Some(true)
            {
                notes.push(format!(
                    "{} tool: provider is not present in the current inventory; current observation unavailable after restore",
                    exported_tool.provider
                ));
            }
            continue;
        };

        if exported_tool.installed_on_export_host == Some(true)
            && current_tool.installed_on_export_host == Some(false)
        {
            notes.push(format!(
                "{}: recorded as installed in the exported profile but is not installed after restore",
                exported_tool.provider
            ));
        }
        compare_observed_version(
            &mut notes,
            &format!("{} tool", exported_tool.provider),
            exported_tool.version.as_deref(),
            current_tool.version.as_deref(),
        );
    }

    for exported_prerequisite in &exported.host_prerequisites {
        let current_prerequisite = current
            .host_prerequisites
            .iter()
            .find(|prerequisite| prerequisite.provider == exported_prerequisite.provider);
        if let Some(current_prerequisite) = current_prerequisite {
            if exported_prerequisite.installed_on_export_host == Some(true)
                && current_prerequisite.installed_on_export_host == Some(false)
            {
                notes.push(format!(
                    "{}: recorded as available in the exported profile but is missing on this host",
                    exported_prerequisite.provider
                ));
            }
            compare_observed_version(
                &mut notes,
                &format!("{} host prerequisite", exported_prerequisite.provider),
                exported_prerequisite.version.as_deref(),
                current_prerequisite.version.as_deref(),
            );
        } else if exported_prerequisite.version.is_some()
            || exported_prerequisite.installed_on_export_host == Some(true)
        {
            notes.push(format!(
                "{} host prerequisite: current observation unavailable after restore",
                exported_prerequisite.provider
            ));
        }
    }

    notes
}

fn compare_observed_version(
    notes: &mut Vec<String>,
    component: &str,
    exported: Option<&str>,
    current: Option<&str>,
) {
    let Some(exported) = exported else {
        return;
    };
    if current == Some(exported) {
        return;
    }
    let current = current.unwrap_or("unavailable after restore");
    notes.push(format!(
        "{component}: profile observed {exported}; current setup reports {current}"
    ));
}

fn validate_toolchain_pin_matches_installation(
    installation: &VaporInstallation,
    exported: Option<&crate::ToolchainInventory>,
) -> Result<(), String> {
    let Some(exported) = exported else {
        return Ok(());
    };

    let current = crate::ManagedToolchain::installation_pin(installation)
        .map_err(|error| {
            format!("could not read this Vapor installation's Rust toolchain pin: {error}")
        })?
        .ok_or_else(|| {
            format!(
                "the profile requires Rust {} {} ({}), but this Vapor installation does not declare a Rust toolchain pin; install the matching Vapor release before restoring",
                exported.channel, exported.version, exported.date
            )
        })?;

    if current.channel != exported.channel
        || current.version != exported.version
        || current.date != exported.date
    {
        return Err(format!(
            "Rust toolchain pin mismatch: the profile requires {} {} ({}), but this Vapor installation provides {} {} ({}); install the matching Vapor release before restoring",
            exported.channel,
            exported.version,
            exported.date,
            current.channel,
            current.version,
            current.date,
        ));
    }

    Ok(())
}

/// Restore a portable Developer setup using host Git and the shared setup,
/// source-registration, and IDE lifecycle services.
///
/// Validation and Git discovery happen before filesystem or installation side
/// effects. Existing matching source trees are preserved, including edits.
pub fn restore_portable_developer_setup(
    installation: &VaporInstallation,
    profile: &PortableDeveloperSetupProfile,
    superworkspace_override: Option<&Path>,
) -> Result<PortableDeveloperRestoreReport, PortableDeveloperRestoreError> {
    restore_portable_developer_setup_with(
        installation,
        profile,
        superworkspace_override,
        |installation| {
            crate::ensure_developer_role(installation)
                .map(|_| ())
                .map_err(|error| error.to_string())
        },
        clone_repository,
        |installation, source_root| {
            crate::maintenance::reconcile_existing_development_environment_for(
                installation,
                source_root,
            )
            .map(|_| ())
            .map_err(|error| error.to_string())
        },
    )
}

fn restore_portable_developer_setup_with(
    installation: &VaporInstallation,
    profile: &PortableDeveloperSetupProfile,
    superworkspace_override: Option<&Path>,
    mut ensure_developer_role: impl FnMut(&VaporInstallation) -> Result<(), String>,
    mut clone_checkout: impl FnMut(
        &GitProvider,
        &str,
        &str,
        &Path,
        &PortableRepositoryPin,
    ) -> Result<(), String>,
    mut reconcile_ide: impl FnMut(&VaporInstallation, &Path) -> Result<(), String>,
) -> Result<PortableDeveloperRestoreReport, PortableDeveloperRestoreError> {
    crate::validate_portable_developer_setup_profile(profile).map_err(|error| {
        restore_error(format!("portable setup profile is not restorable: {error}"))
    })?;
    if profile.role != "developer" {
        return Err(restore_error(
            "setup restore currently restores Developer profiles only; export a Developer setup profile",
        ));
    }

    validate_toolchain_pin_matches_installation(installation, profile.toolchain_pin.as_ref())
        .map_err(restore_error)?;

    let requested_root = match superworkspace_override {
        Some(root) => root.to_path_buf(),
        None => installation.superworkspace_root().map_err(|error| {
            restore_error(format!(
                "could not resolve canonical Superworkspace: {error}"
            ))
        })?,
    };
    reject_symlink_root_if_present(&requested_root).map_err(restore_error)?;
    crate::source::validate_superworkspace_location(installation, &requested_root)
        .map_err(|error| restore_error(error.to_string()))?;

    // Resolve the host prerequisite before creating directories or provisioning
    // tools. Git is not part of Vapor's managed Developer toolchain.
    let git = crate::git_provider::resolve().map_err(|error| {
        restore_error(format!(
            "portable setup restore requires system Git: {error}"
        ))
    })?;

    let workspace_profile = profile
        .superworkspace
        .as_ref()
        .expect("validated profile has Superworkspace");

    // Preflight every pre-existing destination before making any changes.
    if requested_root.is_dir() {
        let existing_root = fs::canonicalize(&requested_root).map_err(|error| {
            restore_error(format!(
                "could not resolve existing Superworkspace '{}': {error}",
                requested_root.display()
            ))
        })?;
        for repository in &workspace_profile.repositories {
            let destination = existing_root.join(&repository.relative_path);
            ensure_destination_parent_is_real(&existing_root, &destination)
                .map_err(restore_error)?;
            validate_existing_repository(&git, &destination, repository).map_err(restore_error)?;
        }
    }

    fs::create_dir_all(&requested_root).map_err(|error| {
        restore_error(format!(
            "could not create Superworkspace '{}': {error}",
            requested_root.display()
        ))
    })?;
    let superworkspace_root = fs::canonicalize(&requested_root).map_err(|error| {
        restore_error(format!(
            "could not resolve Superworkspace '{}': {error}",
            requested_root.display()
        ))
    })?;

    let mut pending = Vec::<(PathBuf, PathBuf, PathBuf)>::new();
    let mut preserved = Vec::<PreservedSourceRoot>::new();
    for repository in &workspace_profile.repositories {
        let mut reserved_stage_container = None;
        let result = (|| {
            let destination = superworkspace_root.join(&repository.relative_path);
            ensure_destination_parent_is_real(&superworkspace_root, &destination)?;
            match fs::symlink_metadata(&destination) {
                Ok(_) => {
                    let has_local_changes =
                        validate_existing_repository(&git, &destination, repository)?;
                    preserved.push(PreservedSourceRoot {
                        root: destination,
                        has_local_changes,
                    });
                    return Ok(None);
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => {
                    return Err(format!(
                        "could not inspect source destination '{}': {error}",
                        destination.display()
                    ));
                }
            }
            if let Some(parent) = destination.parent() {
                fs::create_dir_all(parent).map_err(|error| {
                    format!(
                        "could not prepare source parent '{}': {error}",
                        parent.display()
                    )
                })?;
            }
            let stage_container = staging_sibling(&destination);
            fs::create_dir(&stage_container).map_err(|error| {
                format!(
                    "could not reserve restore staging directory '{}': {error}",
                    stage_container.display()
                )
            })?;
            reserved_stage_container = Some(stage_container.clone());
            let stage = stage_container.join("checkout");
            let remote = repository
                .remote_url
                .as_deref()
                .expect("validated repository has remote");
            let commit = repository
                .commit
                .as_deref()
                .expect("validated repository has commit");
            clone_checkout(&git, remote, commit, &stage, repository)?;
            Ok(Some((destination, stage, stage_container)))
        })();
        match result {
            Ok(Some(staged)) => pending.push(staged),
            Ok(None) => {}
            Err(error) => {
                let mut staging = pending
                    .iter()
                    .map(|(_, _, container)| container.clone())
                    .collect::<Vec<_>>();
                if let Some(container) = reserved_stage_container {
                    staging.push(container);
                }
                return Err(error_with_cleanup(error, &staging, &[], false, false));
            }
        }
    }

    // Acquire and verify every missing checkout before provisioning tools. A
    // clone failure must not leave a partially installed Developer role.
    if let Err(error) = ensure_developer_role(installation) {
        let staging = pending
            .iter()
            .map(|(_, _, container)| container.clone())
            .collect::<Vec<_>>();
        return Err(error_with_cleanup(
            format!(
                "all source checkouts were staged, but Developer tool setup did not complete: {error}"
            ),
            &staging,
            &[],
            false,
            false,
        ));
    }

    let mut activated = Vec::new();
    for (destination, stage, _) in &pending {
        match fs::symlink_metadata(destination) {
            Ok(_) => {
                let staging = pending
                    .iter()
                    .map(|(_, _, container)| container.clone())
                    .collect::<Vec<_>>();
                return Err(error_with_cleanup(
                    format!(
                        "source destination '{}' appeared during restore; refusing to overwrite it",
                        destination.display()
                    ),
                    &staging,
                    &activated,
                    true,
                    false,
                ));
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                let staging = pending
                    .iter()
                    .map(|(_, _, container)| container.clone())
                    .collect::<Vec<_>>();
                return Err(error_with_cleanup(
                    format!(
                        "could not inspect source destination '{}' during restore: {error}",
                        destination.display()
                    ),
                    &staging,
                    &activated,
                    true,
                    false,
                ));
            }
        }
        if let Err(error) = activate_without_replacing(stage, destination) {
            let staging = pending
                .iter()
                .map(|(_, _, container)| container.clone())
                .collect::<Vec<_>>();
            return Err(error_with_cleanup(
                format!(
                    "could not activate restored source '{}' from '{}': {error}",
                    destination.display(),
                    stage.display()
                ),
                &staging,
                &activated,
                true,
                false,
            ));
        }
        activated.push(destination.clone());
    }

    let staging = pending
        .iter()
        .map(|(_, _, container)| container.clone())
        .collect::<Vec<_>>();
    let staging_cleanup_warnings = match cleanup_staging(&staging) {
        Ok(()) => Vec::new(),
        Err(failures) => failures.iter().map(|(path, _)| path.clone()).collect(),
    };

    let registered_source_paths = workspace_profile
        .registered_sources
        .iter()
        .map(PathBuf::from)
        .collect::<Vec<_>>();
    let registered_source_roots = registered_source_paths
        .iter()
        .map(|relative| superworkspace_root.join(relative))
        .collect::<Vec<_>>();
    let active_source = workspace_profile.active_source.as_deref().map(Path::new);
    let restored_source_state = crate::register_restored_sources(
        installation,
        &superworkspace_root,
        &registered_source_paths,
        active_source,
    )
    .map_err(|error| {
        let mut restore_error = error_with_cleanup(
            format!("could not register restored source snapshot: {error}"),
            &[],
            &activated,
            true,
            false,
        );
        include_staging_warnings(&mut restore_error, &staging_cleanup_warnings);
        restore_error
    })?;
    let restored_superworkspace = restored_source_state
        .superworkspace
        .as_deref()
        .expect("restored source registration records its Superworkspace");

    reconcile_ide(installation, restored_superworkspace).map_err(|error| {
        PortableDeveloperRestoreError {
            message: format!(
                "source checkouts are restored and registered, but RustRover workspace setup did not complete: {error}"
            ),
            restored_source_roots: activated.clone(),
            staging_leftovers: staging_cleanup_warnings.clone(),
            developer_tools_configured: true,
            sources_registered: true,
        }
    })?;

    let version_observation_notes = match crate::inspect_developer_setup(installation) {
        Ok(inventory) => version_observation_notes(
            profile,
            &crate::portable_developer_setup_profile(&inventory),
        ),
        Err(_) => vec![
            "version observations could not be compared; restore used the current Vapor policy"
                .to_owned(),
        ],
    };

    Ok(PortableDeveloperRestoreReport {
        superworkspace_root: restored_superworkspace.to_path_buf(),
        restored_source_roots: activated,
        preserved_source_roots: preserved,
        registered_source_roots,
        active_source: workspace_profile
            .active_source
            .as_deref()
            .map(|relative| restored_superworkspace.join(relative)),
        developer_tools_configured: true,
        ide_reconciled: true,
        version_observation_notes,
        staging_cleanup_warnings,
    })
}

/// Atomically activate a staged checkout without replacing a path created by
/// another process after the caller's preflight check.
fn activate_without_replacing(stage: &Path, destination: &Path) -> std::io::Result<()> {
    vapor_atomic_fs::rename_directory_noreplace(stage, destination)
}

fn restore_error(message: impl Into<String>) -> PortableDeveloperRestoreError {
    PortableDeveloperRestoreError {
        message: message.into(),
        restored_source_roots: Vec::new(),
        staging_leftovers: Vec::new(),
        developer_tools_configured: false,
        sources_registered: false,
    }
}

fn error_with_cleanup(
    message: String,
    staging: &[PathBuf],
    activated: &[PathBuf],
    developer_tools_configured: bool,
    sources_registered: bool,
) -> PortableDeveloperRestoreError {
    let (message, staging_leftovers) = match cleanup_staging(staging) {
        Ok(()) => (message, Vec::new()),
        Err(failures) => {
            let descriptions = failures
                .iter()
                .map(|(_, description)| description.as_str())
                .collect::<Vec<_>>()
                .join(", ");
            let paths = failures
                .into_iter()
                .map(|(path, _)| path)
                .collect::<Vec<_>>();
            (
                format!(
                    "{message}. Restore staging cleanup failed; paths may remain: {descriptions}"
                ),
                paths,
            )
        }
    };
    PortableDeveloperRestoreError {
        message,
        restored_source_roots: activated.to_vec(),
        staging_leftovers,
        developer_tools_configured,
        sources_registered,
    }
}

fn include_staging_warnings(error: &mut PortableDeveloperRestoreError, warnings: &[PathBuf]) {
    for path in warnings {
        if !error.staging_leftovers.contains(path) {
            error.staging_leftovers.push(path.clone());
        }
    }
}

#[cfg(test)]
fn partial_restore_note(activated: &[PathBuf]) -> String {
    if activated.is_empty() {
        return " Developer tools were configured; no new source trees were activated, and existing trees were preserved.".to_owned();
    }
    let paths = activated
        .iter()
        .map(|path| path.display().to_string())
        .collect::<Vec<_>>()
        .join(", ");
    format!(" Developer tools were configured; newly activated trees remain at: {paths}.")
}

fn cleanup_staging(paths: &[PathBuf]) -> Result<(), Vec<(PathBuf, String)>> {
    cleanup_staging_with(paths, |path| fs::remove_dir_all(path))
}

fn cleanup_staging_with(
    paths: &[PathBuf],
    mut remove: impl FnMut(&Path) -> std::io::Result<()>,
) -> Result<(), Vec<(PathBuf, String)>> {
    let mut seen = Vec::new();
    let mut failures = Vec::new();
    for path in paths {
        if seen.contains(path) {
            continue;
        }
        seen.push(path.clone());
        match remove(path) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                failures.push((path.to_path_buf(), format!("'{}': {error}", path.display())))
            }
        }
    }
    if failures.is_empty() {
        Ok(())
    } else {
        Err(failures)
    }
}

#[cfg(test)]
fn with_staging_cleanup(error: String, paths: &[PathBuf]) -> String {
    match cleanup_staging(paths) {
        Ok(()) => format!("{error} Restore staging was removed."),
        Err(leftovers) => format!(
            "{error} Restore staging cleanup failed; paths may remain: {}",
            leftovers
                .iter()
                .map(|(_, description)| description.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        ),
    }
}

#[cfg(test)]
fn cleanup_pending_staging(
    error: String,
    pending: &[(PathBuf, PathBuf, PathBuf)],
    reserved_stage_container: Option<&Path>,
) -> String {
    let mut paths = pending
        .iter()
        .map(|(_, _, container)| container.clone())
        .collect::<Vec<_>>();
    if let Some(container) = reserved_stage_container {
        paths.push(container.to_path_buf());
    }
    with_staging_cleanup(error, &paths)
}

fn reject_symlink_root_if_present(root: &Path) -> Result<(), String> {
    match fs::symlink_metadata(root) {
        Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_dir() => Err(format!(
            "Superworkspace destination '{}' must be a real directory, not a symlink or file",
            root.display()
        )),
        Ok(_) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(format!(
            "could not inspect Superworkspace destination '{}': {error}",
            root.display()
        )),
    }
}

fn ensure_no_symlink_path(root: &Path, path: &Path) -> Result<(), String> {
    let relative = path.strip_prefix(root).map_err(|_| {
        format!(
            "restore staging path '{}' escapes Superworkspace '{}'",
            path.display(),
            root.display()
        )
    })?;
    let mut current = root.to_path_buf();
    for component in relative.components() {
        current.push(component);
        match fs::symlink_metadata(&current) {
            Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_dir() => {
                return Err(format!(
                    "restore path component '{}' is not a real directory",
                    current.display()
                ));
            }
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(format!(
                    "could not inspect restore path component '{}': {error}",
                    current.display()
                ));
            }
        }
    }
    Ok(())
}

fn ensure_destination_parent_is_real(root: &Path, destination: &Path) -> Result<(), String> {
    let parent = destination.parent().ok_or_else(|| {
        format!(
            "source destination '{}' has no parent directory",
            destination.display()
        )
    })?;
    ensure_no_symlink_path(root, parent)
}

fn staging_sibling(destination: &Path) -> PathBuf {
    static NEXT_STAGE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or_default();
    let suffix = NEXT_STAGE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    destination.with_file_name(format!(
        ".vapor-restore-{}-{nonce}-{suffix}",
        std::process::id()
    ))
}

fn clone_repository(
    git: &GitProvider,
    remote: &str,
    commit: &str,
    stage: &Path,
    repository: &PortableRepositoryPin,
) -> Result<(), String> {
    let stage_path = stage.to_string_lossy().into_owned();
    run_git(
        git,
        ["clone", "--no-checkout", "--", remote, stage_path.as_str()],
    )?;
    run_git(
        git,
        ["-C", stage_path.as_str(), "checkout", "--detach", commit],
    )?;
    run_git(
        git,
        [
            "-C",
            stage_path.as_str(),
            "submodule",
            "update",
            "--init",
            "--recursive",
        ],
    )?;
    restore_nested_repository_commits(git, stage, repository)?;
    verify_repository_pins(git, stage, repository, Path::new(""), None)
}

fn restore_nested_repository_commits(
    git: &GitProvider,
    staged_root: &Path,
    repository: &PortableRepositoryPin,
) -> Result<(), String> {
    let overrides = observed_submodule_commits(repository)?;
    for (relative, observed) in overrides {
        let child_path = staged_root.join(relative).to_string_lossy().into_owned();
        run_git(git, ["-C", child_path.as_str(), "fetch", "--all", "--tags"])?;
        run_git(
            git,
            [
                "-C",
                child_path.as_str(),
                "checkout",
                "--detach",
                observed.as_str(),
            ],
        )?;
        run_git(
            git,
            [
                "-C",
                child_path.as_str(),
                "submodule",
                "update",
                "--init",
                "--recursive",
            ],
        )?;
    }
    Ok(())
}

fn observed_submodule_commits(
    repository: &PortableRepositoryPin,
) -> Result<Vec<(PathBuf, String)>, String> {
    fn collect(
        repository: &PortableRepositoryPin,
        parent_relative: &Path,
        output: &mut Vec<(PathBuf, String)>,
    ) -> Result<(), String> {
        for submodule in &repository.submodules {
            let child = Path::new(&submodule.relative_path)
                .strip_prefix(&repository.relative_path)
                .map_err(|_| {
                    "portable submodule path is outside its parent repository".to_owned()
                })?;
            let relative = parent_relative.join(child);
            let observed = submodule.commit.as_deref().expect("validated commit");
            if submodule.expected_commit.as_deref() != Some(observed) {
                output.push((relative.clone(), observed.to_owned()));
            }
            collect(submodule, &relative, output)?;
        }
        Ok(())
    }

    let mut output = Vec::new();
    collect(repository, Path::new(""), &mut output)?;
    Ok(output)
}

fn verify_repository_pins(
    git: &GitProvider,
    staged_root: &Path,
    repository: &PortableRepositoryPin,
    relative: &Path,
    parent_remote: Option<&str>,
) -> Result<(), String> {
    let checkout = staged_root.join(relative);
    let metadata = fs::symlink_metadata(&checkout).map_err(|error| {
        format!(
            "could not inspect repository path '{}': {error}",
            checkout.display()
        )
    })?;
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Err(format!(
            "repository path '{}' must be a real directory, not a symlink or file",
            checkout.display()
        ));
    }
    let output = git
        .run_output_for_identity(["-C", &checkout.to_string_lossy(), "rev-parse", "HEAD"])
        .map_err(|error| format!("could not verify repository pin: {error}"))?;
    if !output.status.success() {
        return Err(format!(
            "repository '{}' has no readable commit identity",
            checkout.display()
        ));
    }
    let actual = String::from_utf8_lossy(&output.stdout)
        .trim()
        .to_ascii_lowercase();
    let expected = repository
        .commit
        .as_deref()
        .expect("validated commit")
        .to_ascii_lowercase();
    if actual != expected {
        return Err(format!(
            "repository '{}' is at {actual}, expected {expected}",
            checkout.display()
        ));
    }
    let remote = repository
        .remote_url
        .as_deref()
        .expect("validated repository has remote");
    let expected_remote = match parent_remote {
        Some(parent) => resolve_repository_remote(parent, remote).ok_or_else(|| {
            format!(
                "could not resolve repository origin '{}' for '{}' against its parent origin",
                remote,
                checkout.display()
            )
        })?,
        None => remote.to_owned(),
    };
    verify_repository_origin(git, &checkout, &expected_remote)?;
    for submodule in &repository.submodules {
        let child = Path::new(&submodule.relative_path)
            .strip_prefix(&repository.relative_path)
            .map_err(|_| "portable submodule path is outside its parent repository".to_owned())?;
        verify_repository_pins(
            git,
            staged_root,
            submodule,
            &relative.join(child),
            Some(&expected_remote),
        )?;
    }
    Ok(())
}

fn validate_existing_repository(
    git: &GitProvider,
    destination: &Path,
    repository: &PortableRepositoryPin,
) -> Result<bool, String> {
    match fs::symlink_metadata(destination) {
        Ok(metadata) if metadata.file_type().is_symlink() => Err(format!(
            "existing source destination '{}' is a symlink; refusing to treat it as a restored checkout",
            destination.display()
        )),
        Ok(metadata) if !metadata.is_dir() => Err(format!(
            "existing source destination '{}' is not a directory",
            destination.display()
        )),
        Ok(_) => {
            verify_repository_pins(git, destination, repository, Path::new(""), None)?;
            let checkout = destination.to_string_lossy().into_owned();
            let output = git
                .run_output_for_identity([
                    "-C",
                    checkout.as_str(),
                    "status",
                    "--porcelain",
                    "--untracked-files=all",
                    "--ignore-submodules=none",
                ])
                .map_err(|error| {
                    format!(
                        "could not inspect existing checkout '{}': {error}",
                        destination.display()
                    )
                })?;
            if !output.status.success() {
                return Err(format!(
                    "could not inspect existing checkout '{}' status",
                    destination.display()
                ));
            }
            Ok(!output.stdout.is_empty())
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(format!(
            "could not inspect existing source destination '{}': {error}",
            destination.display()
        )),
    }
}

fn verify_repository_origin(
    git: &GitProvider,
    checkout: &Path,
    expected: &str,
) -> Result<(), String> {
    let checkout_text = checkout.to_string_lossy().into_owned();
    let output = git
        .run_output_for_identity(["-C", checkout_text.as_str(), "remote", "get-url", "origin"])
        .map_err(|error| format!("could not inspect repository origin: {error}"))?;
    let actual = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    if !output.status.success()
        || normalize_repository_remote(&actual) != normalize_repository_remote(expected)
    {
        return Err(format!(
            "repository '{}' has origin '{}', expected '{}'",
            checkout.display(),
            if actual.is_empty() {
                "<missing>"
            } else {
                &actual
            },
            expected
        ));
    }
    Ok(())
}

/// Resolve Git's relative submodule URL form against the immediate parent's
/// repository URL. Git treats the parent repository URL as a directory for
/// this purpose (so `../Sibling.git` is next to `Parent.git`). Portable
/// profiles accept only public HTTP(S) remotes, keeping this resolver's
/// input grammar deliberately narrow.
fn resolve_repository_remote(parent: &str, child: &str) -> Option<String> {
    if !child.starts_with("./") && !child.starts_with("../") {
        return Some(child.to_owned());
    }

    let parent = normalize_repository_remote(parent);
    let (scheme, rest) = parent.split_once("://")?;
    if scheme != "https" && scheme != "http" {
        return None;
    }
    let (authority, path) = rest.split_once('/')?;
    if authority.is_empty() || authority.contains('@') {
        return None;
    }
    let mut segments = path.split('/').map(str::to_owned).collect::<Vec<_>>();
    if segments.is_empty() || segments.iter().any(String::is_empty) {
        return None;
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

fn normalize_repository_remote(remote: &str) -> String {
    let remote = remote.trim();
    let remote = remote
        .strip_prefix("git@github.com:")
        .map(|path| format!("https://github.com/{path}"))
        .or_else(|| {
            remote
                .strip_prefix("ssh://git@github.com/")
                .map(|path| format!("https://github.com/{path}"))
        })
        .unwrap_or_else(|| remote.to_owned());
    let remote = remote.trim_end_matches('/');
    let remote = remote.strip_suffix(".git").unwrap_or(remote);
    remote.to_ascii_lowercase()
}

fn run_git<I, S>(git: &GitProvider, arguments: I) -> Result<(), String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<std::ffi::OsStr>,
{
    let output = git
        .run_for_identity(arguments)
        .map_err(|error| format!("could not run system Git: {error}"))?;
    if output.status.success() {
        return Ok(());
    }
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
    Err(if stderr.is_empty() {
        format!("system Git exited with {}", output.status)
    } else {
        format!("system Git failed: {stderr}")
    })
}

#[cfg(test)]
mod tests {
    use super::{
        PortableDeveloperRestoreError, activate_without_replacing, cleanup_pending_staging,
        cleanup_staging_with, ensure_destination_parent_is_real, observed_submodule_commits,
        partial_restore_note, resolve_repository_remote, restore_portable_developer_setup,
        restore_portable_developer_setup_with, validate_existing_repository,
        verify_repository_pins, version_observation_notes,
    };
    use crate::{
        PortableDeveloperSetupProfile, PortableHostPrerequisite, PortableManagedTool,
        PortableRepositoryPin, PortableSuperworkspaceProfile, ToolchainInventory,
        VaporInstallation,
    };
    use std::fs;
    use std::net::{TcpListener, TcpStream};
    use std::path::{Path, PathBuf};
    use std::process::{Child, Command, Stdio};
    use std::time::Duration;

    struct GitDaemon {
        child: Child,
        address: String,
    }

    impl GitDaemon {
        fn start(git: &crate::git_provider::GitProvider, base_path: &Path) -> Self {
            let listener = TcpListener::bind(("127.0.0.1", 0)).expect("reserve a local port");
            let port = listener.local_addr().expect("read reserved port").port();
            drop(listener);

            let mut child = Command::new(git.path())
                .arg("daemon")
                .arg("--reuseaddr")
                .arg("--export-all")
                .arg("--listen=127.0.0.1")
                .arg(format!("--port={port}"))
                .arg(format!("--base-path={}", base_path.display()))
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .expect("start local Git daemon");
            let address = format!("127.0.0.1:{port}");

            for _ in 0..100 {
                if TcpStream::connect(&address).is_ok() {
                    return Self { child, address };
                }
                assert!(
                    child.try_wait().expect("check Git daemon").is_none(),
                    "Git daemon exited before accepting connections"
                );
                std::thread::sleep(Duration::from_millis(10));
            }
            let _ = child.kill();
            let _ = child.wait();
            panic!("Git daemon did not accept loopback connections");
        }

        fn remote(&self, repository: &str) -> String {
            format!("git://{}/{repository}.git", self.address)
        }
    }

    impl Drop for GitDaemon {
        fn drop(&mut self) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }

    fn pin(path: &str, commit: char, expected_commit: Option<char>) -> PortableRepositoryPin {
        PortableRepositoryPin {
            relative_path: path.to_owned(),
            remote_url: Some(format!("https://github.com/GHF-Studios/{path}")),
            commit: Some(commit.to_string().repeat(40)),
            expected_commit: expected_commit.map(|value| value.to_string().repeat(40)),
            local_changes_excluded: false,
            submodules: Vec::new(),
        }
    }

    fn profile(role: &str) -> PortableDeveloperSetupProfile {
        PortableDeveloperSetupProfile {
            schema: 3,
            role: role.to_owned(),
            active_release: None,
            toolchain_pin: None,
            sources_complete: true,
            superworkspace: Some(PortableSuperworkspaceProfile {
                repositories: vec![pin("sources/client", 'a', None)],
                registered_sources: Vec::new(),
                active_source: None,
            }),
            host_prerequisites: Vec::<PortableHostPrerequisite>::new(),
            managed_tools: Vec::new(),
            derived_data: Vec::new(),
            diagnostics: Vec::new(),
        }
    }

    #[test]
    fn version_notes_report_exported_observations_that_differ_from_current_state() {
        let mut exported = profile("developer");
        exported.active_release = Some("0.5.0-pre-alpha-0.1.1".to_owned());
        exported.toolchain_pin = Some(ToolchainInventory {
            schema: Some(1),
            channel: "stable".to_owned(),
            version: "1.97.0".to_owned(),
            date: "2026-07-09".to_owned(),
        });
        exported.managed_tools.push(PortableManagedTool {
            provider: "tracy-profiler".to_owned(),
            version: Some("0.11.1".to_owned()),
            installed_on_export_host: Some(true),
        });

        let mut current = exported.clone();
        current.active_release = Some("0.5.0-pre-alpha-0.1.2".to_owned());
        current.toolchain_pin.as_mut().unwrap().version = "1.98.0".to_owned();
        current.managed_tools[0].version = Some("0.12.0".to_owned());

        let notes = version_observation_notes(&exported, &current);

        assert_eq!(notes.len(), 3);
        assert!(notes.iter().any(|note| note.contains("Vapor release")));
        assert!(notes.iter().any(|note| note.contains("Rust toolchain")));
        assert!(
            notes
                .iter()
                .any(|note| note.contains("tracy-profiler tool"))
        );
        assert!(version_observation_notes(&exported, &exported).is_empty());
    }

    #[test]
    fn restore_version_notes_mark_unavailable_comparisons_as_unknown() {
        let mut exported = profile("developer");
        exported.active_release = Some("0.5.0-pre-alpha-0.1.1".to_owned());
        let current = profile("developer");

        let notes = version_observation_notes(&exported, &current);

        assert_eq!(notes.len(), 1);
        assert!(notes[0].contains("unavailable after restore"));
    }

    #[test]
    fn restore_version_notes_report_exported_tools_missing_from_current_inventory() {
        let mut exported = profile("developer");
        exported.managed_tools.push(PortableManagedTool {
            provider: "steamcmd".to_owned(),
            version: Some("1.0.0".to_owned()),
            installed_on_export_host: Some(true),
        });
        let current = profile("developer");

        let notes = version_observation_notes(&exported, &current);

        assert_eq!(notes.len(), 1);
        assert!(notes[0].contains("steamcmd"));
        assert!(notes[0].contains("provider is not present in the current inventory"));
        assert!(notes[0].contains("unavailable after restore"));
    }

    #[test]
    fn restore_version_notes_treat_git_from_legacy_profiles_as_a_host_prerequisite() {
        let mut exported = profile("developer");
        exported.managed_tools.push(PortableManagedTool {
            provider: "git".to_owned(),
            version: Some("2.55.0".to_owned()),
            installed_on_export_host: Some(true),
        });
        let mut current = profile("developer");
        current.host_prerequisites.push(PortableHostPrerequisite {
            provider: "git".to_owned(),
            version: Some("2.56.0".to_owned()),
            installed_on_export_host: Some(true),
        });

        let notes = version_observation_notes(&exported, &current);

        assert_eq!(notes.len(), 1);
        assert!(notes[0].starts_with("system Git:"));
        assert!(notes[0].contains("2.55.0"));
        assert!(notes[0].contains("2.56.0"));
    }

    #[test]
    fn restore_version_notes_compare_new_host_prerequisite_observations() {
        let mut exported = profile("developer");
        exported.schema = 4;
        exported.host_prerequisites.push(PortableHostPrerequisite {
            provider: "git".to_owned(),
            version: Some("2.56.0".to_owned()),
            installed_on_export_host: Some(true),
        });
        let mut current = exported.clone();
        current.host_prerequisites[0].version = Some("2.57.0".to_owned());

        let notes = version_observation_notes(&exported, &current);

        assert_eq!(notes.len(), 1);
        assert!(notes[0].contains("git host prerequisite"));
        assert!(notes[0].contains("2.56.0"));
        assert!(notes[0].contains("2.57.0"));
    }

    #[test]
    fn restore_rejects_non_developer_profile_before_creating_destination() {
        let temporary = tempfile::tempdir().expect("temporary Vapor home");
        let installation = VaporInstallation::initialize_home(&temporary.path().join("vapor-home"))
            .expect("initialize test Vapor home")
            .with_test_user_data_root(temporary.path().join("vapor-user-data"));
        let destination = temporary.path().join("restored-workspace");

        let error =
            restore_portable_developer_setup(&installation, &profile("player"), Some(&destination))
                .expect_err("Player profile cannot be restored as a Developer setup");

        assert!(error.message.contains("Developer profiles only"));
        assert!(
            !destination.exists(),
            "invalid role must have no side effects"
        );
        assert!(!error.developer_tools_configured);
        assert!(error.restored_source_roots.is_empty());
    }

    #[test]
    fn restore_rejects_a_toolchain_pin_that_does_not_match_the_installed_vapor_release() {
        use std::cell::Cell;

        let temporary = tempfile::tempdir().expect("temporary Vapor home");
        let installation = VaporInstallation::initialize_home(&temporary.path().join("vapor-home"))
            .expect("initialize test Vapor home")
            .with_test_user_data_root(temporary.path().join("vapor-user-data"));
        fs::create_dir_all(installation.root.join("metadata")).expect("create metadata directory");
        fs::write(
            installation.root.join("metadata/toolchain.toml"),
            "schema = 1\nchannel = \"stable\"\nversion = \"1.98.0\"\ndate = \"2026-08-06\"\n",
        )
        .expect("write installed toolchain pin");

        let mut exported = profile("developer");
        exported.toolchain_pin = Some(ToolchainInventory {
            schema: Some(1),
            channel: "stable".to_owned(),
            version: "1.97.0".to_owned(),
            date: "2026-07-09".to_owned(),
        });
        let destination = temporary.path().join("restored-workspace");
        let setup_called = Cell::new(false);
        let clone_called = Cell::new(false);

        let error = restore_portable_developer_setup_with(
            &installation,
            &exported,
            Some(&destination),
            |_| {
                setup_called.set(true);
                Ok(())
            },
            |_, _, _, _, _| {
                clone_called.set(true);
                Ok(())
            },
            |_, _| Ok(()),
        )
        .expect_err("restore must not silently use a different pinned compiler");

        assert!(error.message.contains("Rust toolchain pin mismatch"));
        assert!(error.message.contains("1.97.0"));
        assert!(error.message.contains("1.98.0"));
        assert!(!setup_called.get(), "tool setup must not begin on mismatch");
        assert!(
            !clone_called.get(),
            "source restore must not begin on mismatch"
        );
        assert!(
            !destination.exists(),
            "mismatch preflight must not create source paths"
        );
    }

    #[test]
    fn restore_rejects_managed_data_destination_before_clone_or_tool_setup() {
        use std::cell::Cell;

        let temporary = tempfile::tempdir().expect("temporary Vapor home");
        let installation = VaporInstallation::initialize_home(&temporary.path().join("vapor-home"))
            .expect("initialize test Vapor home")
            .with_test_user_data_root(temporary.path().join("vapor-user-data"));
        let destination = installation.user_data_root().join("tools/restore-test");
        let clone_called = Cell::new(false);
        let tool_setup_called = Cell::new(false);
        let ide_reconcile_called = Cell::new(false);

        let error = restore_portable_developer_setup_with(
            &installation,
            &profile("developer"),
            Some(&destination),
            |_| {
                tool_setup_called.set(true);
                Ok(())
            },
            |_, _, _, _, _| {
                clone_called.set(true);
                Ok(())
            },
            |_, _| {
                ide_reconcile_called.set(true);
                Ok(())
            },
        )
        .expect_err("restore must reject a destination inside managed User Data");

        assert!(error.message.contains("must be separate"));
        assert!(!destination.exists(), "invalid path must not be created");
        assert!(
            !clone_called.get(),
            "invalid path must be rejected before cloning"
        );
        assert!(
            !tool_setup_called.get(),
            "invalid path must be rejected before tool setup"
        );
        assert!(
            !ide_reconcile_called.get(),
            "invalid path must be rejected before IDE changes"
        );
    }

    struct RestoreFixture {
        git: crate::git_provider::GitProvider,
        bare_remote: PathBuf,
        destination_root: PathBuf,
        installation: VaporInstallation,
        profile: PortableDeveloperSetupProfile,
        expected_remote: String,
        commit: String,
    }

    fn restore_fixture(temporary: &tempfile::TempDir) -> RestoreFixture {
        let git = crate::git_provider::resolve().expect("system Git is available for tests");
        let repository = temporary.path().join("repository");
        let bare_remote = temporary.path().join("remote.git");
        let destination_root = temporary.path().join("restored-workspace");
        let installation_root = temporary.path().join("vapor-home");
        let user_data_root = temporary.path().join("vapor-user-data");

        fs::create_dir(&repository).expect("create source repository");
        super::run_git(
            &git,
            [
                "init",
                "--initial-branch=main",
                repository.to_str().unwrap(),
            ],
        )
        .expect("initialize source repository");
        super::run_git(
            &git,
            [
                "-C",
                repository.to_str().unwrap(),
                "config",
                "user.name",
                "Vapor test",
            ],
        )
        .expect("set test Git author");
        super::run_git(
            &git,
            [
                "-C",
                repository.to_str().unwrap(),
                "config",
                "user.email",
                "vapor-test@example.invalid",
            ],
        )
        .expect("set test Git email");
        fs::write(
            repository.join("README.md"),
            "restored from a pinned commit\n",
        )
        .expect("write fixture file");
        fs::write(
            repository.join(crate::WORKSPACE_MANIFEST_FILE_NAME),
            "schema = 1\n\n[workspace]\nname = \"fixture\"\norganization = \"example\"\nversion = \"0.1.0\"\nrepository = \"https://example.invalid/fixture\"\n\n[toolchain]\nchannel = \"stable\"\nversion = \"1.97.0\"\ndate = \"2026-07-09\"\n\n[[project]]\nname = \"fixture\"\npath = \".\"\n",
        )
        .expect("write Vapor workspace manifest");
        fs::write(
            repository.join("Cargo.toml"),
            "[package]\nname = \"fixture\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        )
        .expect("write Cargo manifest");
        super::run_git(&git, ["-C", repository.to_str().unwrap(), "add", "."])
            .expect("stage fixture workspace");
        super::run_git(
            &git,
            [
                "-C",
                repository.to_str().unwrap(),
                "commit",
                "-m",
                "fixture",
            ],
        )
        .expect("commit fixture file");
        let commit_output = git
            .run_output_for_identity(["-C", repository.to_str().unwrap(), "rev-parse", "HEAD"])
            .expect("read fixture commit");
        assert!(commit_output.status.success());
        let commit = String::from_utf8(commit_output.stdout)
            .expect("commit id is UTF-8")
            .trim()
            .to_owned();
        super::run_git(
            &git,
            [
                "clone",
                "--bare",
                "--",
                repository.to_str().unwrap(),
                bare_remote.to_str().unwrap(),
            ],
        )
        .expect("create local bare remote");

        let mut profile = profile("developer");
        let workspace_profile = profile.superworkspace.as_mut().unwrap();
        workspace_profile.registered_sources = vec!["sources/client".to_owned()];
        workspace_profile.active_source = Some("sources/client".to_owned());
        let pin = &mut profile.superworkspace.as_mut().unwrap().repositories[0];
        pin.commit = Some(commit.clone());
        let expected_remote = pin.remote_url.clone().unwrap();
        let installation = VaporInstallation::initialize_home(&installation_root)
            .expect("initialize isolated Vapor home")
            .with_test_user_data_root(user_data_root);

        RestoreFixture {
            git,
            bare_remote,
            destination_root,
            installation,
            profile,
            expected_remote,
            commit,
        }
    }

    fn clone_fixture_checkout(
        fixture: &RestoreFixture,
        git: &crate::git_provider::GitProvider,
        remote: &str,
        commit: &str,
        stage: &Path,
        repository: &PortableRepositoryPin,
    ) -> Result<(), String> {
        assert_eq!(remote, fixture.expected_remote);
        let stage_text = stage.to_string_lossy().into_owned();
        let bare_text = fixture.bare_remote.to_string_lossy().into_owned();
        super::run_git(
            git,
            [
                "clone",
                "--no-checkout",
                "--",
                bare_text.as_str(),
                stage_text.as_str(),
            ],
        )?;
        super::run_git(
            git,
            [
                "-C",
                stage_text.as_str(),
                "remote",
                "set-url",
                "origin",
                remote,
            ],
        )?;
        super::run_git(
            git,
            ["-C", stage_text.as_str(), "checkout", "--detach", commit],
        )?;
        super::run_git(
            git,
            [
                "-C",
                stage_text.as_str(),
                "submodule",
                "update",
                "--init",
                "--recursive",
            ],
        )?;
        super::verify_repository_pins(git, stage, repository, Path::new(""), None)
    }

    #[test]
    fn successful_restore_activates_and_registers_a_real_pinned_checkout() {
        let temporary = tempfile::tempdir().expect("temporary restore root");
        let mut fixture = restore_fixture(&temporary);
        fixture.profile.active_release = Some("0.5.0-pre-alpha-0.1.1".to_owned());
        let destination_root = fixture.destination_root.clone();
        let mut clone_count = 0;
        let mut ensure_count = 0;
        let mut reconcile_count = 0;

        let report = restore_portable_developer_setup_with(
            &fixture.installation,
            &fixture.profile,
            Some(&destination_root),
            |_| {
                ensure_count += 1;
                Ok(())
            },
            |git, remote, commit, stage, repository| {
                clone_count += 1;
                clone_fixture_checkout(&fixture, git, remote, commit, stage, repository)
            },
            |_, source_root| {
                reconcile_count += 1;
                assert_eq!(source_root, destination_root);
                Ok(())
            },
        )
        .expect("restore local fixture repository");

        let restored_root = destination_root.join("sources/client");
        assert_eq!(report.restored_source_roots, vec![restored_root.clone()]);
        assert_eq!(report.superworkspace_root, destination_root);
        assert!(report.developer_tools_configured);
        assert!(report.ide_reconciled);
        assert!(report.version_observation_notes.iter().any(|note| {
            note.contains("Vapor release") && note.contains("unavailable after restore")
        }));
        assert_eq!(clone_count, 1);
        assert_eq!(ensure_count, 1);
        assert_eq!(reconcile_count, 1);
        let restored_head = fixture
            .git
            .run_output_for_identity(["-C", restored_root.to_str().unwrap(), "rev-parse", "HEAD"])
            .expect("inspect restored checkout");
        assert!(restored_head.status.success());
        assert_eq!(
            String::from_utf8_lossy(&restored_head.stdout).trim(),
            fixture.commit
        );
        assert!(restored_root.join("README.md").is_file());
        assert!(
            fs::read_dir(restored_root.parent().unwrap())
                .unwrap()
                .all(|entry| !entry
                    .unwrap()
                    .file_name()
                    .to_string_lossy()
                    .starts_with(".vapor-restore-"))
        );
        let registered =
            crate::source::source_state(&fixture.installation).expect("read registered sources");
        assert_eq!(registered.superworkspace, Some(destination_root.clone()));
        assert_eq!(registered.known, vec![restored_root.clone()]);
        assert_eq!(registered.active, Some(restored_root.clone()));

        let repeated = restore_portable_developer_setup_with(
            &fixture.installation,
            &fixture.profile,
            Some(&destination_root),
            |_| Ok(()),
            |_, _, _, _, _| panic!("a matching existing checkout must be preserved"),
            |_, _| Ok(()),
        )
        .expect("repeated restore preserves the matching checkout");
        assert!(repeated.restored_source_roots.is_empty());
        assert_eq!(repeated.preserved_source_roots.len(), 1);
        assert!(!repeated.preserved_source_roots[0].has_local_changes);
    }

    #[test]
    fn production_clone_restores_observed_submodule_commit_over_parent_gitlink() {
        let temporary = tempfile::tempdir().expect("temporary restore root");
        let git = crate::git_provider::resolve().expect("system Git is available for tests");
        let child_source = temporary.path().join("child-source");
        let child_remote = temporary.path().join("child.git");
        let parent_source = temporary.path().join("parent-source");
        let parent_remote = temporary.path().join("parent.git");
        let restored = temporary.path().join("restored-client");

        let child_source_text = child_source.to_string_lossy().into_owned();
        super::run_git(
            &git,
            ["init", "--initial-branch=main", child_source_text.as_str()],
        )
        .expect("initialize child repository");
        for (key, value) in [
            ("user.name", "Vapor Test"),
            ("user.email", "vapor-test@example.invalid"),
        ] {
            super::run_git(
                &git,
                ["-C", child_source_text.as_str(), "config", key, value],
            )
            .expect("configure child repository identity");
        }
        fs::write(child_source.join("README.md"), "parent-declared commit\n")
            .expect("write parent-declared child content");
        super::run_git(&git, ["-C", child_source_text.as_str(), "add", "README.md"])
            .expect("stage parent-declared child content");
        super::run_git(
            &git,
            [
                "-C",
                child_source_text.as_str(),
                "commit",
                "-m",
                "child baseline",
            ],
        )
        .expect("commit parent-declared child content");
        let expected_child_commit = git
            .run_output_for_identity(["-C", child_source_text.as_str(), "rev-parse", "HEAD"])
            .expect("read parent-declared child commit");
        assert!(expected_child_commit.status.success());
        let expected_child_commit = String::from_utf8_lossy(&expected_child_commit.stdout)
            .trim()
            .to_owned();

        fs::write(child_source.join("README.md"), "exported observed commit\n")
            .expect("write exported child content");
        super::run_git(&git, ["-C", child_source_text.as_str(), "add", "README.md"])
            .expect("stage exported child content");
        super::run_git(
            &git,
            [
                "-C",
                child_source_text.as_str(),
                "commit",
                "-m",
                "child observed",
            ],
        )
        .expect("commit exported child content");
        let observed_child_commit = git
            .run_output_for_identity(["-C", child_source_text.as_str(), "rev-parse", "HEAD"])
            .expect("read exported child commit");
        assert!(observed_child_commit.status.success());
        let observed_child_commit = String::from_utf8_lossy(&observed_child_commit.stdout)
            .trim()
            .to_owned();

        let child_remote_path = child_remote.to_string_lossy().into_owned();
        super::run_git(
            &git,
            [
                "clone",
                "--bare",
                "--",
                child_source_text.as_str(),
                child_remote_path.as_str(),
            ],
        )
        .expect("create child bare remote");
        let git_daemon = GitDaemon::start(&git, temporary.path());
        let child_remote_text = git_daemon.remote("child");

        let parent_source_text = parent_source.to_string_lossy().into_owned();
        super::run_git(
            &git,
            ["init", "--initial-branch=main", parent_source_text.as_str()],
        )
        .expect("initialize parent repository");
        for (key, value) in [
            ("user.name", "Vapor Test"),
            ("user.email", "vapor-test@example.invalid"),
        ] {
            super::run_git(
                &git,
                ["-C", parent_source_text.as_str(), "config", key, value],
            )
            .expect("configure parent repository identity");
        }
        super::run_git(
            &git,
            [
                "-C",
                parent_source_text.as_str(),
                "submodule",
                "add",
                "--",
                child_remote_text.as_str(),
                "Child",
            ],
        )
        .expect("add child submodule");
        let child_checkout = parent_source.join("Child").to_string_lossy().into_owned();
        super::run_git(
            &git,
            [
                "-C",
                child_checkout.as_str(),
                "checkout",
                "--detach",
                expected_child_commit.as_str(),
            ],
        )
        .expect("set the parent-declared child commit");
        super::run_git(
            &git,
            [
                "-C",
                parent_source_text.as_str(),
                "add",
                ".gitmodules",
                "Child",
            ],
        )
        .expect("stage parent submodule declaration");
        super::run_git(
            &git,
            [
                "-C",
                parent_source_text.as_str(),
                "commit",
                "-m",
                "parent baseline",
            ],
        )
        .expect("commit parent repository");
        let parent_commit = git
            .run_output_for_identity(["-C", parent_source_text.as_str(), "rev-parse", "HEAD"])
            .expect("read parent commit");
        assert!(parent_commit.status.success());
        let parent_commit = String::from_utf8_lossy(&parent_commit.stdout)
            .trim()
            .to_owned();
        let parent_remote_path = parent_remote.to_string_lossy().into_owned();
        super::run_git(
            &git,
            [
                "clone",
                "--bare",
                "--",
                parent_source_text.as_str(),
                parent_remote_path.as_str(),
            ],
        )
        .expect("create parent bare remote");
        let parent_remote_text = git_daemon.remote("parent");

        let mut repository = pin("sources/client", 'a', None);
        repository.remote_url = Some(parent_remote_text);
        repository.commit = Some(parent_commit);
        repository.submodules.push(PortableRepositoryPin {
            relative_path: "sources/client/Child".to_owned(),
            remote_url: Some(child_remote_text),
            commit: Some(observed_child_commit.clone()),
            expected_commit: Some(expected_child_commit),
            local_changes_excluded: false,
            submodules: Vec::new(),
        });

        super::clone_repository(
            &git,
            repository.remote_url.as_deref().unwrap(),
            repository.commit.as_deref().unwrap(),
            &restored,
            &repository,
        )
        .expect("production clone must restore the observed child commit");

        let parent_head = git
            .run_output_for_identity(["-C", restored.to_str().unwrap(), "rev-parse", "HEAD"])
            .expect("inspect restored parent commit");
        assert!(parent_head.status.success());
        assert_eq!(
            String::from_utf8_lossy(&parent_head.stdout).trim(),
            repository.commit.as_deref().unwrap()
        );

        let restored_child = restored.join("Child");
        let child_head = git
            .run_output_for_identity(["-C", restored_child.to_str().unwrap(), "rev-parse", "HEAD"])
            .expect("inspect restored child commit");
        assert!(child_head.status.success());
        assert_eq!(
            String::from_utf8_lossy(&child_head.stdout).trim(),
            observed_child_commit
        );
        assert_eq!(
            fs::read_to_string(restored_child.join("README.md")).unwrap(),
            "exported observed commit\n"
        );
        let parent_status = git
            .run_output_for_identity([
                "-C",
                restored.to_str().unwrap(),
                "status",
                "--porcelain",
                "--ignore-submodules=none",
            ])
            .expect("read restored parent status");
        assert!(parent_status.status.success());
        assert!(String::from_utf8_lossy(&parent_status.stdout).contains("Child"));
    }

    #[test]
    fn activation_race_preserves_the_competing_tree_and_reports_partial_setup() {
        let temporary = tempfile::tempdir().expect("temporary restore root");
        let fixture = restore_fixture(&temporary);
        let appeared_destination = fixture.destination_root.join("sources/client");
        let sentinel = appeared_destination.join("user-owned.txt");

        let error = restore_portable_developer_setup_with(
            &fixture.installation,
            &fixture.profile,
            Some(&fixture.destination_root),
            |_| {
                fs::create_dir_all(&appeared_destination).expect("create competing destination");
                fs::write(&sentinel, "preserve me").expect("write competing user file");
                Ok(())
            },
            |git, remote, commit, stage, repository| {
                clone_fixture_checkout(&fixture, git, remote, commit, stage, repository)
            },
            |_, _| panic!("IDE setup must not run when activation fails"),
        )
        .expect_err("a destination appearing during restore must be preserved");

        assert!(error.message.contains("appeared during restore"));
        assert!(error.developer_tools_configured);
        assert!(!error.sources_registered);
        assert!(error.restored_source_roots.is_empty());
        assert!(error.staging_leftovers.is_empty());
        assert_eq!(fs::read_to_string(&sentinel).unwrap(), "preserve me");
        assert!(
            fs::read_dir(fixture.destination_root.join("sources"))
                .unwrap()
                .all(|entry| !entry
                    .unwrap()
                    .file_name()
                    .to_string_lossy()
                    .starts_with(".vapor-restore-"))
        );
        let registered = crate::source::source_state(&fixture.installation)
            .expect("read source state after failed activation");
        assert!(registered.superworkspace.is_none());
        assert!(registered.known.is_empty());
        assert!(registered.active.is_none());
    }

    #[test]
    fn ide_failure_reports_that_restored_sources_remain_registered() {
        let temporary = tempfile::tempdir().expect("temporary restore root");
        let fixture = restore_fixture(&temporary);

        let error = restore_portable_developer_setup_with(
            &fixture.installation,
            &fixture.profile,
            Some(&fixture.destination_root),
            |_| Ok(()),
            |git, remote, commit, stage, repository| {
                clone_fixture_checkout(&fixture, git, remote, commit, stage, repository)
            },
            |_, _| Err("injected RustRover failure".to_owned()),
        )
        .expect_err("IDE failure must be reported after source registration");

        let restored_root = fixture.destination_root.join("sources/client");
        assert!(error.message.contains("injected RustRover failure"));
        assert!(error.developer_tools_configured);
        assert!(error.sources_registered);
        assert_eq!(error.restored_source_roots, vec![restored_root.clone()]);
        assert!(error.staging_leftovers.is_empty());
        assert!(restored_root.join("README.md").is_file());
        let registered = crate::source::source_state(&fixture.installation)
            .expect("read source state after IDE failure");
        assert_eq!(registered.superworkspace, Some(fixture.destination_root));
        assert_eq!(registered.known, vec![restored_root.clone()]);
        assert_eq!(registered.active, Some(restored_root));
    }

    #[test]
    fn restore_error_displays_partial_activation_and_staging_leftovers() {
        let error = PortableDeveloperRestoreError {
            message: "activation stopped".to_owned(),
            restored_source_roots: vec![PathBuf::from("/workspace/sources/client")],
            staging_leftovers: vec![PathBuf::from("/workspace/sources/.vapor-restore-1")],
            developer_tools_configured: true,
            sources_registered: false,
        };

        let rendered = error.to_string();

        assert!(rendered.contains("Developer tools were configured"));
        assert!(rendered.contains("/workspace/sources/client"));
        assert!(rendered.contains(".vapor-restore-1"));
    }

    #[test]
    fn restore_activation_never_replaces_a_destination_that_appeared() {
        let temporary = tempfile::tempdir().expect("temporary restore root");
        let stage = temporary.path().join("staged-checkout");
        let destination = temporary.path().join("checkout");
        fs::create_dir(&stage).expect("create staged checkout");
        fs::write(stage.join("staged.txt"), "staged").expect("write staged marker");
        fs::create_dir(&destination).expect("create raced-in destination");
        fs::write(destination.join("user.txt"), "keep").expect("write user marker");

        let error = activate_without_replacing(&stage, &destination)
            .expect_err("activation must not replace an existing destination");

        assert_eq!(error.kind(), std::io::ErrorKind::AlreadyExists);
        assert!(stage.join("staged.txt").is_file());
        assert_eq!(
            fs::read_to_string(destination.join("user.txt")).unwrap(),
            "keep"
        );
    }

    #[cfg(windows)]
    #[test]
    fn restore_activation_never_replaces_an_empty_windows_destination() {
        let temporary = tempfile::tempdir().expect("temporary restore root");
        let stage = temporary.path().join("staged-checkout");
        let destination = temporary.path().join("checkout");
        fs::create_dir(&stage).expect("create staged checkout");
        fs::write(stage.join("staged.txt"), "staged").expect("write staged marker");
        fs::create_dir(&destination).expect("create empty raced-in destination");

        let error = activate_without_replacing(&stage, &destination)
            .expect_err("activation must not replace an empty existing destination");

        assert_eq!(error.kind(), std::io::ErrorKind::AlreadyExists);
        assert!(stage.join("staged.txt").is_file());
        assert_eq!(fs::read_dir(destination).unwrap().count(), 0);
    }

    #[test]
    fn setup_restore_plans_clean_observed_submodule_commits_in_parent_first_order() {
        let mut root = pin("sources/platform", 'a', None);
        let mut child = pin("sources/platform/Atlas", 'c', Some('b'));
        child
            .submodules
            .push(pin("sources/platform/Atlas/Docs", 'f', Some('e')));
        root.submodules.push(child);
        root.submodules
            .push(pin("sources/platform/Artifact", 'd', Some('d')));

        let overrides = observed_submodule_commits(&root).expect("valid profile paths");

        assert_eq!(
            overrides,
            vec![
                (PathBuf::from("Atlas"), "c".repeat(40)),
                (PathBuf::from("Atlas/Docs"), "f".repeat(40)),
            ]
        );
    }

    #[test]
    fn setup_restore_resolves_nested_relative_origins_using_git_path_rules() {
        let parent = "https://github.com/GHF-Studios/Vapor-Client.git";
        assert_eq!(
            resolve_repository_remote(parent, "../Vapor.git").as_deref(),
            Some("https://github.com/ghf-studios/Vapor.git")
        );
        assert_eq!(
            resolve_repository_remote(parent, "./nested/Atlas.git").as_deref(),
            Some("https://github.com/ghf-studios/vapor-client/nested/Atlas.git")
        );
        assert_eq!(
            resolve_repository_remote(
                "https://github.com/GHF-Studios/Vapor-Client/Vapor.git",
                "../Atlas.git"
            )
            .as_deref(),
            Some("https://github.com/ghf-studios/vapor-client/Atlas.git")
        );
        assert_eq!(
            resolve_repository_remote(parent, "../../../outside.git"),
            None
        );
    }

    #[test]
    fn restore_cleanup_reports_failures_and_ignores_already_removed_paths() {
        let first = PathBuf::from("/tmp/restore-one");
        let second = PathBuf::from("/tmp/restore-two");
        let result =
            cleanup_staging_with(&[first.clone(), first.clone(), second.clone()], |path| {
                if path == first {
                    Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied))
                } else {
                    Err(std::io::Error::from(std::io::ErrorKind::NotFound))
                }
            });
        let failures = result.expect_err("permission-denied cleanup must be reported");
        assert_eq!(
            failures.len(),
            1,
            "duplicate paths and missing paths are ignored"
        );
        assert_eq!(failures[0].0, first);
    }

    #[test]
    fn restore_cleanup_attributes_prefixing_sibling_paths_exactly() {
        let first = PathBuf::from("/tmp/.vapor-restore-1");
        let second = PathBuf::from("/tmp/.vapor-restore-10");
        let failures = cleanup_staging_with(&[first.clone(), second.clone()], |path| {
            if path == second {
                Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied))
            } else {
                Ok(())
            }
        })
        .expect_err("second sibling cleanup must fail");

        assert_eq!(failures.len(), 1);
        assert_eq!(failures[0].0, second);
        assert!(!failures.iter().any(|(path, _)| path == &first));
    }

    #[test]
    fn later_restore_error_retains_staging_cleanup_warnings() {
        let staging = PathBuf::from("/workspace/sources/.vapor-restore-1");
        let mut error = PortableDeveloperRestoreError {
            message: "source registration failed".to_owned(),
            restored_source_roots: Vec::new(),
            staging_leftovers: Vec::new(),
            developer_tools_configured: true,
            sources_registered: false,
        };

        super::include_staging_warnings(&mut error, std::slice::from_ref(&staging));

        assert_eq!(error.staging_leftovers, vec![staging.clone()]);
        assert!(error.to_string().contains(&staging.display().to_string()));
    }

    #[test]
    fn restore_error_cleans_prior_staging_but_preserves_unreserved_collisions() {
        let temporary = tempfile::tempdir().expect("temporary restore root");
        let prior_container = temporary.path().join(".vapor-restore-prior");
        let collision = temporary.path().join(".vapor-restore-collision");
        fs::create_dir(&prior_container).expect("create prior staging container");
        fs::create_dir(&collision).expect("create colliding user directory");
        let pending = vec![(
            PathBuf::from("destination"),
            PathBuf::from("stage"),
            prior_container.clone(),
        )];

        let error = cleanup_pending_staging("later checkout failed".to_owned(), &pending, None);

        assert!(error.contains("later checkout failed"));
        assert!(error.contains("Restore staging was removed"));
        assert!(!prior_container.exists());
        assert!(
            collision.exists(),
            "unreserved collisions must not be deleted"
        );
    }

    #[cfg(unix)]
    #[test]
    fn existing_source_parent_rejects_symlink_ancestors() {
        let temporary = tempfile::tempdir().expect("temporary restore root");
        let root = temporary.path().join("workspace");
        let outside = temporary.path().join("outside");
        fs::create_dir_all(&root).expect("create workspace");
        fs::create_dir_all(&outside).expect("create outside directory");
        std::os::unix::fs::symlink(&outside, root.join("sources")).expect("create symlink");
        let destination = root.join("sources/client");

        let error = ensure_destination_parent_is_real(&root, &destination)
            .expect_err("symlinked parent must be rejected before checkout inspection");

        assert!(error.contains("not a real directory"));
    }

    #[test]
    fn partial_restore_note_reports_developer_tools_already_configured() {
        let note = partial_restore_note(&[]);
        assert!(note.contains("Developer tools were configured"));
        assert!(note.contains("no new source trees were activated"));
    }

    #[test]
    fn existing_nested_checkout_must_match_resolved_origin_even_at_pinned_commit() {
        let temporary = tempfile::tempdir().expect("temporary checkout root");
        let checkout = temporary.path().join("client");
        let child = checkout.join("child");
        fs::create_dir_all(&child).expect("create nested repository directory");
        let git = crate::git_provider::resolve().expect("system Git is available");
        let checkout_text = checkout.to_string_lossy().into_owned();
        let child_text = child.to_string_lossy().into_owned();

        for root in [&checkout_text, &child_text] {
            super::run_git(&git, ["init", "--quiet", root]).expect("initialize fixture repo");
            super::run_git(&git, ["-C", root, "config", "user.name", "Vapor Test"])
                .expect("configure fixture author");
            super::run_git(
                &git,
                [
                    "-C",
                    root,
                    "config",
                    "user.email",
                    "vapor-test@example.invalid",
                ],
            )
            .expect("configure fixture email");
            fs::write(PathBuf::from(root).join("README.md"), "fixture\n")
                .expect("write fixture file");
            super::run_git(&git, ["-C", root, "add", "--", "README.md"])
                .expect("stage fixture file");
            super::run_git(&git, ["-C", root, "commit", "--quiet", "-m", "fixture"])
                .expect("commit fixture file");
        }
        super::run_git(
            &git,
            [
                "-C",
                checkout_text.as_str(),
                "remote",
                "add",
                "origin",
                "https://github.com/GHF-Studios/client.git",
            ],
        )
        .expect("configure parent origin");
        super::run_git(
            &git,
            [
                "-C",
                child_text.as_str(),
                "remote",
                "add",
                "origin",
                "https://github.com/GHF-Studios/elsewhere.git",
            ],
        )
        .expect("configure incorrect nested origin");

        let root_commit = git
            .run_output_for_identity(["-C", checkout_text.as_str(), "rev-parse", "HEAD"])
            .expect("read parent commit");
        let child_commit = git
            .run_output_for_identity(["-C", child_text.as_str(), "rev-parse", "HEAD"])
            .expect("read nested commit");
        let mut root_pin = pin("sources/client", '0', None);
        root_pin.remote_url = Some("https://github.com/GHF-Studios/client.git".to_owned());
        root_pin.commit = Some(
            String::from_utf8_lossy(&root_commit.stdout)
                .trim()
                .to_owned(),
        );
        let mut child_pin = pin("sources/client/child", '0', Some('0'));
        child_pin.remote_url = Some("../child.git".to_owned());
        child_pin.commit = Some(
            String::from_utf8_lossy(&child_commit.stdout)
                .trim()
                .to_owned(),
        );
        root_pin.submodules.push(child_pin);

        let error =
            verify_repository_pins(&git, &checkout, &root_pin, PathBuf::new().as_path(), None)
                .expect_err("nested remote mismatch must fail even with matching commit");
        assert!(error.contains("elsewhere.git"));
        assert!(error.contains("expected 'https://github.com/ghf-studios/child.git'"));
        assert!(child.join("README.md").is_file(), "validation is read-only");
    }

    #[test]
    fn existing_checkout_must_match_the_portable_profile_commit() {
        let temporary = tempfile::tempdir().expect("temporary checkout root");
        let checkout = temporary.path().join("client");
        fs::create_dir(&checkout).expect("create repository directory");
        let git = crate::git_provider::resolve().expect("system Git is available");
        let checkout_text = checkout.to_string_lossy().into_owned();
        super::run_git(&git, ["init", "--quiet", checkout_text.as_str()])
            .expect("initialize scratch repository");
        super::run_git(
            &git,
            [
                "-C",
                checkout_text.as_str(),
                "config",
                "user.name",
                "Vapor Test",
            ],
        )
        .expect("configure scratch repository author");
        super::run_git(
            &git,
            [
                "-C",
                checkout_text.as_str(),
                "config",
                "user.email",
                "vapor-test@example.invalid",
            ],
        )
        .expect("configure scratch repository email");
        super::run_git(
            &git,
            [
                "-C",
                checkout_text.as_str(),
                "remote",
                "add",
                "origin",
                "https://github.com/GHF-Studios/sources/client.git",
            ],
        )
        .expect("configure scratch repository origin");
        fs::write(checkout.join("README.md"), "fixture\n").expect("write fixture file");
        super::run_git(
            &git,
            ["-C", checkout_text.as_str(), "add", "--", "README.md"],
        )
        .expect("stage fixture file");
        super::run_git(
            &git,
            [
                "-C",
                checkout_text.as_str(),
                "commit",
                "--quiet",
                "-m",
                "fixture",
            ],
        )
        .expect("commit fixture file");

        let output = git
            .run_output_for_identity(["-C", checkout_text.as_str(), "rev-parse", "HEAD"])
            .expect("read scratch repository commit");
        let commit = String::from_utf8_lossy(&output.stdout)
            .trim()
            .to_ascii_uppercase();
        let mut matching_pin = pin("sources/client", '0', None);
        matching_pin.commit = Some(commit);
        assert!(
            !validate_existing_repository(&git, &checkout, &matching_pin)
                .expect("matching clean checkout should validate")
        );

        fs::write(checkout.join("README.md"), "local edits are preserved\n")
            .expect("add local edit to existing checkout");
        assert!(
            validate_existing_repository(&git, &checkout, &matching_pin)
                .expect("matching dirty checkout should be preserved")
        );

        let profile_pin = pin("sources/client", '0', None);
        let error = validate_existing_repository(&git, &checkout, &profile_pin)
            .expect_err("unrelated existing checkout must not be accepted");

        assert!(error.contains("expected"));
        assert!(
            checkout.join("README.md").is_file(),
            "checkout is preserved"
        );
        assert!(checkout.is_dir());
    }
}
