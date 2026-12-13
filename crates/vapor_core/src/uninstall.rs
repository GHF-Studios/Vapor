//! Vapor installation teardown and explicit purge operations.
//!
//! Ordinary uninstall removes machine integration only. Vapor-owned OS user
//! data and authored source survive unless explicitly purged.

use crate::git_provider::{self, GitProvider};
use crate::installation::{
    InstallationError, VAPOR_HOME_ENV, VAPOR_HOME_MANIFEST_FILE_NAME, VaporInstallation,
};
use crate::source::{SourceError, SourceState, source_state, source_state_at_user_data_root};
use crate::superworkspace::{
    SUPERWORKSPACE_MANIFEST_FILE_NAME, SuperworkspaceError, VaporSuperworkspace,
};
use std::collections::{BTreeMap, BTreeSet};
use std::env;
use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

const PROFILE_BLOCK_START: &str = "# >>> Vapor managed PATH >>>";
const PROFILE_BLOCK_END: &str = "# <<< Vapor managed PATH <<<";
#[cfg(windows)]
const WINDOWS_LAUNCHER_OWNERSHIP_MARKER: &str = ".vapor-path-owned";
#[cfg(windows)]
const WINDOWS_LAUNCHER_OWNERSHIP: &str = "Vapor owns this PATH entry.";
const MANAGED_SUPERWORKSPACE_REPOSITORIES: &[&str] =
    &["Loo-Cast", "Vapor-Client", "Vapor-Platform-Server"];
const LEGACY_STEAM_VAPOR_ENTRIES: &[&str] = &[
    ".vapor",
    "bin",
    "cargo-home",
    "content",
    "docs",
    "examples",
    "metadata",
    "output",
    "resources",
    "rustup",
    "rustup-home",
    "tools",
    "App.vapor.toml",
];

#[derive(Debug, Clone, Copy, Default)]
pub struct UninstallOptions {
    pub purge_user_data: bool,
    pub purge_superworkspace: bool,
    /// Permanently erase the selected Vapor root and registered source checkouts.
    /// Unknown neighboring files in a shared Superworkspace are preserved.
    pub erase_all: bool,
}

#[derive(Debug, Clone)]
pub struct UninstallReport {
    pub installation_root: PathBuf,
    pub user_data_root: PathBuf,
    pub superworkspace_root: Option<PathBuf>,
    pub integration: Vec<String>,
    pub user_data_purged: bool,
    pub superworkspace_purged: bool,
    pub preserved_superworkspace_entries: Vec<PathBuf>,
}

/// Read-only preview of every Vapor-owned path the full wipe will remove.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VaporDataErasurePlan {
    /// Effective managed-data root from the shared product-layout resolver,
    /// including an absolute `VAPOR_USER_DATA_ROOT` override.
    pub user_data_root: PathBuf,
    /// External path-only launcher locator, when it points to this root and
    /// will be removed as part of the confirmed erase.
    pub root_locator_to_remove: Option<PathBuf>,
    /// Existing roots from older Vapor path policies, removed only when a
    /// valid Vapor home manifest proves ownership.
    pub legacy_vapor_roots: Vec<PathBuf>,
    /// Historical Vapor-named locations without a valid ownership manifest.
    /// Full erasure reports but preserves them.
    pub preserved_legacy_vapor_roots: Vec<PathBuf>,
    pub superworkspace_root: Option<PathBuf>,
    pub source_repositories: Vec<PathBuf>,
    pub superworkspace_data: Vec<PathBuf>,
    pub preserved_superworkspace_entries: Vec<PathBuf>,
}

#[derive(Debug, Clone)]
pub struct VaporDataErasureReport {
    pub user_data_root: PathBuf,
    pub legacy_vapor_roots_removed: Vec<PathBuf>,
    pub preserved_legacy_vapor_roots: Vec<PathBuf>,
    pub superworkspace_root: Option<PathBuf>,
    pub integration: Vec<String>,
    pub preserved_superworkspace_entries: Vec<PathBuf>,
}

/// Preview a full Vapor wipe from the selected root without requiring an installed App Instance.
///
/// This is the path used by the website bootstrap after a normal app removal,
/// when only Vapor User Data and the registered Superworkspace remain.
pub fn plan_vapor_data_erasure() -> Result<VaporDataErasurePlan, UninstallError> {
    let user_data_root =
        vapor_product_layout::user_data_root().ok_or_else(|| UninstallError::Io {
            path: PathBuf::from("Vapor root"),
            source: io::Error::new(
                io::ErrorKind::NotFound,
                "canonical user-data root is unavailable",
            ),
        })?;
    plan_vapor_data_erasure_at(user_data_root)
}

fn plan_vapor_data_erasure_at(
    user_data_root: PathBuf,
) -> Result<VaporDataErasurePlan, UninstallError> {
    if !vapor_product_layout::has_valid_vapor_root_marker(&user_data_root) {
        return Err(UninstallError::UnsafePurgeRoot {
            path: user_data_root,
        });
    }
    let user_data_to_remove = preflight_owned_tree(&user_data_root, &[])?;
    let user_data_root = user_data_to_remove
        .clone()
        .unwrap_or_else(|| user_data_root.clone());
    let root_locator_to_remove = vapor_product_layout::user_home_directory().and_then(|home| {
        vapor_product_layout::registered_vapor_root_pointer_for_at(&home, &user_data_root)
    });
    let (legacy_vapor_roots, preserved_legacy_vapor_roots) =
        existing_legacy_vapor_roots(&user_data_root)?;
    let state = source_state_at_user_data_root(&user_data_root).map_err(UninstallError::Source)?;
    let registered = registered_superworkspace_for_erasure(&state)?;
    let superworkspace_root = match registered {
        Some(root) => preflight_superworkspace_root(&root, &user_data_root, None)?,
        None => None,
    };
    let shared_home = superworkspace_root
        .as_deref()
        .is_some_and(|root| is_shared_vapor_home(root, &user_data_root));
    let (source_repositories, superworkspace_data, preserved_superworkspace_entries) =
        match &superworkspace_root {
            Some(root) => preview_superworkspace_erasure(
                root,
                shared_home.then_some(user_data_root.as_path()),
            )?,
            None => (Vec::new(), Vec::new(), Vec::new()),
        };

    Ok(VaporDataErasurePlan {
        user_data_root,
        root_locator_to_remove,
        legacy_vapor_roots,
        preserved_legacy_vapor_roots,
        superworkspace_root,
        source_repositories,
        superworkspace_data,
        preserved_superworkspace_entries,
    })
}

/// Build the same full-erasure preview for an explicitly selected root.
pub fn plan_vapor_data_erasure_for_root(
    root: &Path,
) -> Result<VaporDataErasurePlan, UninstallError> {
    let root =
        vapor_product_layout::vapor_root_for(cfg!(windows), None, None, None, None, Some(root))
            .ok_or_else(|| UninstallError::Io {
                path: root.to_path_buf(),
                source: io::Error::new(io::ErrorKind::InvalidInput, "Vapor root must be absolute"),
            })?;
    plan_vapor_data_erasure_at(root)
}

fn existing_legacy_vapor_roots(
    canonical_user_data_root: &Path,
) -> Result<(Vec<PathBuf>, Vec<PathBuf>), UninstallError> {
    let candidates = legacy_vapor_root_candidates(
        cfg!(windows),
        env::var_os("XDG_DATA_HOME").map(PathBuf::from).as_deref(),
        env::var_os("XDG_CONFIG_HOME").map(PathBuf::from).as_deref(),
        env::var_os("HOME").map(PathBuf::from).as_deref(),
        env::var_os("LOCALAPPDATA").map(PathBuf::from).as_deref(),
        env::var_os("APPDATA").map(PathBuf::from).as_deref(),
        env::var_os("USERPROFILE").map(PathBuf::from).as_deref(),
    );
    classify_legacy_vapor_roots_from(canonical_user_data_root, &candidates)
}

fn classify_legacy_vapor_roots_from(
    canonical_user_data_root: &Path,
    candidates: &[PathBuf],
) -> Result<(Vec<PathBuf>, Vec<PathBuf>), UninstallError> {
    let canonical_user_data_root = fs::canonicalize(canonical_user_data_root)
        .unwrap_or_else(|_| canonical_user_data_root.to_path_buf());
    let mut roots = Vec::new();
    let mut preserved = Vec::new();
    for candidate in candidates {
        if candidate == &canonical_user_data_root
            || candidate.starts_with(&canonical_user_data_root)
        {
            continue;
        }
        match fs::symlink_metadata(&candidate) {
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(source) => {
                return Err(UninstallError::Io {
                    path: candidate.clone(),
                    source,
                });
            }
        }
        let Some(root) = preflight_owned_tree(candidate, &[])? else {
            continue;
        };
        let marker = root.join(VAPOR_HOME_MANIFEST_FILE_NAME);
        let owns_root = match fs::symlink_metadata(&marker) {
            Ok(metadata) if metadata.file_type().is_file() => {
                let source = fs::read_to_string(&marker).map_err(|source| UninstallError::Io {
                    path: marker.clone(),
                    source,
                })?;
                toml::from_str::<toml::Value>(&source)
                    .ok()
                    .is_some_and(|manifest| {
                        manifest.get("schema").and_then(toml::Value::as_integer) == Some(1)
                            && manifest
                                .get("vapor")
                                .and_then(|vapor| vapor.get("id"))
                                .and_then(toml::Value::as_str)
                                == Some("ghf-studios/vapor")
                    })
            }
            Ok(_) => false,
            Err(error) if error.kind() == io::ErrorKind::NotFound => false,
            Err(source) => {
                return Err(UninstallError::Io {
                    path: marker,
                    source,
                });
            }
        };
        let destination = if owns_root {
            &mut roots
        } else {
            &mut preserved
        };
        if !destination.iter().any(|existing| existing == &root) {
            destination.push(root);
        }
    }
    Ok((roots, preserved))
}

fn legacy_vapor_root_candidates(
    windows: bool,
    xdg_data_home: Option<&Path>,
    xdg_config_home: Option<&Path>,
    home: Option<&Path>,
    local_app_data: Option<&Path>,
    roaming_app_data: Option<&Path>,
    user_profile: Option<&Path>,
) -> Vec<PathBuf> {
    if windows {
        let local = local_app_data
            .map(Path::to_path_buf)
            .or_else(|| user_profile.map(|profile| profile.join("AppData/Local")));
        let roaming = roaming_app_data
            .map(Path::to_path_buf)
            .or_else(|| user_profile.map(|profile| profile.join("AppData/Roaming")));
        return [local, roaming]
            .into_iter()
            .flatten()
            .map(|root| root.join("Vapor"))
            .collect();
    }

    let data_home = xdg_data_home
        .filter(|path| path.is_absolute())
        .map(Path::to_path_buf)
        .or_else(|| home.map(|path| path.join(".local/share")));
    let config_home = xdg_config_home
        .filter(|path| path.is_absolute())
        .map(Path::to_path_buf)
        .or_else(|| home.map(|path| path.join(".config")));
    [
        data_home.map(|root| root.join("vapor")),
        config_home.map(|root| root.join("Vapor")),
    ]
    .into_iter()
    .flatten()
    .collect()
}

/// Permanently erase the selected Vapor root and registered source checkouts.
///
/// All roots and machine-integration files are validated before the first
/// deletion. Unrecognized neighbors in the shared Superworkspace are kept.
pub fn erase_all_vapor_data() -> Result<VaporDataErasureReport, UninstallError> {
    let plan = plan_vapor_data_erasure()?;
    erase_all_vapor_data_from_plan(&plan)
}

/// Execute the reviewed preview only if the registered removal boundary is
/// still identical to what the caller showed the user.
pub fn erase_all_vapor_data_from_plan(
    reviewed_plan: &VaporDataErasurePlan,
) -> Result<VaporDataErasureReport, UninstallError> {
    let plan = revalidate_vapor_data_erasure_plan(reviewed_plan)?;
    preflight_machine_integration_removal()?;
    let user_data_root = preflight_owned_tree(&plan.user_data_root, &[])?;
    let legacy_vapor_roots = plan
        .legacy_vapor_roots
        .iter()
        .map(|path| preflight_owned_tree(path, &[]))
        .collect::<Result<Vec<_>, _>>()?
        .into_iter()
        .flatten()
        .collect::<Vec<_>>();
    let superworkspace_root = match &plan.superworkspace_root {
        Some(root) => {
            preflight_registered_superworkspace_paths(
                root,
                &[plan.user_data_root.as_path()],
                is_shared_vapor_home(root, &plan.user_data_root)
                    .then_some(plan.user_data_root.as_path()),
            )?;
            Some(root.clone())
        }
        None => None,
    };

    let mut integration = Vec::new();
    if remove_stable_launcher_integration_for_root(&plan.user_data_root)? {
        integration.push("removed Vapor stable launcher and its PATH registration".to_owned());
    }

    if let Some(locator) = &plan.root_locator_to_remove {
        let home = locator.parent().ok_or_else(|| UninstallError::Io {
            path: locator.clone(),
            source: io::Error::new(
                io::ErrorKind::InvalidInput,
                "Vapor root locator has no containing directory",
            ),
        })?;
        let removed = vapor_product_layout::remove_registered_vapor_root_pointer_for_at(
            home,
            &plan.user_data_root,
        )
        .map_err(|source| UninstallError::Io {
            path: locator.clone(),
            source,
        })?;
        if !removed {
            return Err(UninstallError::UnsafeSource {
                message: "the Vapor root locator changed after the erase preview; review the updated paths and confirm again".to_owned(),
            });
        }
    }

    let mut preserved_superworkspace_entries = Vec::new();
    let shared_home = superworkspace_root
        .as_deref()
        .is_some_and(|root| is_shared_vapor_home(root, &plan.user_data_root));
    if let Some(root) = &superworkspace_root {
        let (_, preserved) = erase_registered_superworkspace(
            root,
            shared_home.then_some(plan.user_data_root.as_path()),
        )?;
        preserved_superworkspace_entries = preserved
            .into_iter()
            .filter(|path| !shared_home || path != &plan.user_data_root)
            .collect();
    }
    if let Some(root) = user_data_root {
        remove_preflighted_tree(&root)?;
    }
    for root in &legacy_vapor_roots {
        remove_preflighted_tree(root)?;
    }
    if shared_home && preserved_superworkspace_entries.is_empty() {
        if let Some(root) = &superworkspace_root {
            remove_empty_directory(root)?;
        }
    }
    if let Some(locator) = &plan.root_locator_to_remove {
        integration.push(format!(
            "Removed external Vapor launcher locator {}",
            locator.display()
        ));
    }
    for root in std::iter::once(plan.user_data_root.as_path())
        .chain(plan.legacy_vapor_roots.iter().map(PathBuf::as_path))
    {
        integration.extend(remove_standalone_machine_integration_at(root)?);
    }

    Ok(VaporDataErasureReport {
        user_data_root: plan.user_data_root,
        legacy_vapor_roots_removed: legacy_vapor_roots,
        preserved_legacy_vapor_roots: plan.preserved_legacy_vapor_roots,
        superworkspace_root,
        integration,
        preserved_superworkspace_entries,
    })
}

fn revalidate_vapor_data_erasure_plan(
    reviewed_plan: &VaporDataErasurePlan,
) -> Result<VaporDataErasurePlan, UninstallError> {
    let plan = plan_vapor_data_erasure_at(reviewed_plan.user_data_root.clone())?;
    if &plan != reviewed_plan {
        return Err(UninstallError::UnsafeSource {
            message: "registered Vapor paths changed after the erase preview; review the updated paths and confirm again".to_owned(),
        });
    }
    Ok(plan)
}

/// Remove shell/environment integration owned by the standalone product while
/// preserving the Vapor root and registered source checkouts.
pub fn remove_standalone_machine_integration() -> Result<Vec<String>, UninstallError> {
    let user_data_root =
        vapor_product_layout::user_data_root().ok_or_else(|| UninstallError::Io {
            path: PathBuf::from("Vapor root"),
            source: io::Error::new(
                io::ErrorKind::NotFound,
                "canonical user-data root is unavailable",
            ),
        })?;
    remove_standalone_machine_integration_at(&user_data_root)
}

/// Remove shell/environment integration belonging to the explicitly selected
/// Vapor root. Bootstrap installers use this because their own executable is
/// outside the selected root and cannot discover it from its location.
pub fn remove_standalone_machine_integration_at(
    user_data_root: &Path,
) -> Result<Vec<String>, UninstallError> {
    preflight_machine_integration_removal()?;
    let mut removed = Vec::new();
    if remove_stable_launcher_integration_for_root(user_data_root)? {
        removed.push("removed Vapor stable launcher and its PATH registration".to_owned());
    }
    if cfg!(windows) {
        if remove_windows_user_vapor_integration(&user_data_root)? {
            removed.push("removed Vapor user PATH entries and environment roots".to_owned());
        }
    } else {
        for profile in shell_profiles() {
            if remove_managed_profile_blocks_under_root(&profile, user_data_root)? {
                removed.push(format!(
                    "removed managed Vapor PATH block from {}",
                    profile.display()
                ));
            }
        }
    }
    Ok(removed)
}

pub fn uninstall_installation(
    options: UninstallOptions,
) -> Result<UninstallReport, UninstallError> {
    let installation = VaporInstallation::discover().map_err(UninstallError::Installation)?;
    uninstall_installation_for(&installation, options)
}

/// Uninstall integration for a specific Vapor Installation.
pub fn uninstall_installation_for(
    installation: &VaporInstallation,
    options: UninstallOptions,
) -> Result<UninstallReport, UninstallError> {
    let user_data_root = installation.user_data_root();

    let erase_all = options.erase_all;
    let purge_superworkspace = options.purge_superworkspace || erase_all;
    let purge_user_data = options.purge_user_data || erase_all;
    let superworkspace_root = if erase_all {
        match registered_superworkspace(installation) {
            Ok(root) => root,
            Err(UninstallError::NoActiveSuperworkspace { .. }) => None,
            Err(error) => return Err(error),
        }
    } else if purge_superworkspace {
        Some(active_superworkspace(installation)?)
    } else {
        None
    };

    // Phase 1: resolve and validate every safety-sensitive operation before
    // mutating integration, user data, or authored source.
    let preflight = preflight_uninstall(
        installation,
        &user_data_root,
        superworkspace_root.as_deref(),
        purge_user_data,
        erase_all,
    )?;

    if !purge_user_data && installation.legacy_state_root().exists() {
        installation
            .ensure_state_root()
            .map_err(UninstallError::Installation)?;
    }

    let mut superworkspace_purged = false;
    let mut preserved_superworkspace_entries = Vec::new();

    if let Some(superworkspace) = &preflight.superworkspace_purge_root {
        let separately_owned_child = is_shared_vapor_home(superworkspace, &user_data_root)
            .then_some(user_data_root.as_path());
        if erase_all || separately_owned_child.is_some() {
            let (removed, preserved) =
                erase_registered_superworkspace(superworkspace, separately_owned_child)?;
            superworkspace_purged = removed;
            preserved_superworkspace_entries = preserved;
        } else {
            superworkspace_purged = remove_preflighted_tree(superworkspace)?;
        }
    }

    // Remove machine integration only after all safety-sensitive paths pass
    // preflight. Then remove the runtime payload while retaining user-owned
    // content by default.
    let integration = remove_machine_integration(installation)?;
    let user_data_purged = if let Some(user_data) = &preflight.user_data_purge_root {
        remove_preflighted_tree(user_data)?
    } else {
        false
    };
    remove_runtime_payload(installation)?;

    Ok(UninstallReport {
        installation_root: installation.root.clone(),
        user_data_root,
        superworkspace_root,
        integration,
        user_data_purged,
        superworkspace_purged,
        preserved_superworkspace_entries,
    })
}

/// Verify that first-party source under the active Superworkspace is clean
/// and fully published before a full Vapor Home erasure.
pub fn validate_superworkspace_for_erasure(
    installation: &VaporInstallation,
) -> Result<PathBuf, UninstallError> {
    // A Vapor Home marked by the installation itself is the explicit scope of
    // `erase all`; it must remain erasable even if source-state bookkeeping was
    // erased or left pointing at a previous workspace during a clean rebuild.
    let home_marker = installation.root.join("Vapor-Home.toml");
    if fs::read_to_string(&home_marker)
        .is_ok_and(|contents| contents.contains("id = \"ghf-studios/vapor\""))
    {
        return Ok(installation.root.clone());
    }

    let root = active_superworkspace(installation)?;
    ensure_superworkspace_purge_safe(&root, installation)?;
    Ok(root)
}

#[derive(Debug)]
struct UninstallPreflight {
    superworkspace_purge_root: Option<PathBuf>,
    user_data_purge_root: Option<PathBuf>,
}

fn preflight_uninstall(
    installation: &VaporInstallation,
    user_data_root: &Path,
    superworkspace_root: Option<&Path>,
    purge_user_data: bool,
    erase_all: bool,
) -> Result<UninstallPreflight, UninstallError> {
    preflight_machine_integration_removal()?;

    let superworkspace_purge_root = if let Some(superworkspace) = superworkspace_root {
        let root = preflight_superworkspace_root(
            superworkspace,
            user_data_root,
            Some(&installation.root),
        )?
        .ok_or_else(|| UninstallError::UnsafePurgeRoot {
            path: superworkspace.to_path_buf(),
        })?;

        let separately_owned_child =
            is_shared_vapor_home(&root, user_data_root).then_some(user_data_root);
        if erase_all {
            preflight_registered_superworkspace(
                &root,
                installation,
                user_data_root,
                separately_owned_child,
            )?;
        } else {
            ensure_superworkspace_purge_safe(&root, installation)?;
        }
        Some(root)
    } else {
        None
    };

    let user_data_purge_root = if purge_user_data {
        preflight_owned_tree(user_data_root, &[installation.root.as_path()])?
    } else {
        None
    };

    Ok(UninstallPreflight {
        superworkspace_purge_root,
        user_data_purge_root,
    })
}

fn preflight_registered_superworkspace(
    root: &Path,
    installation: &VaporInstallation,
    user_data_root: &Path,
    separately_owned_child: Option<&Path>,
) -> Result<(), UninstallError> {
    for name in [".idea", ".run"] {
        preflight_owned_tree(
            &root.join(name),
            &[installation.root.as_path(), user_data_root],
        )?;
    }
    let workspace =
        VaporSuperworkspace::discover_from(root).map_err(UninstallError::Superworkspace)?;
    for repository in workspace.repositories {
        if separately_owned_child.is_some_and(|child| path_is_within(&repository.root, child)) {
            continue;
        }
        let repository_root =
            fs::canonicalize(&repository.root).map_err(|source| UninstallError::Io {
                path: repository.root.clone(),
                source,
            })?;
        if repository_root == root || !repository_root.starts_with(root) {
            return Err(UninstallError::UnsafePurgeRoot {
                path: repository_root,
            });
        }
        preflight_owned_tree(
            &repository_root,
            &[installation.root.as_path(), user_data_root],
        )?;
    }
    Ok(())
}

/// Preflight a Superworkspace root that may be the canonical Vapor source home.
/// Managed data may live outside it; the exact legacy `user-data` child is
/// retained for compatibility. Any other overlapping ownership root is unsafe.
fn preflight_superworkspace_root(
    path: &Path,
    user_data_root: &Path,
    installation_root: Option<&Path>,
) -> Result<Option<PathBuf>, UninstallError> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(source) => {
            return Err(UninstallError::Io {
                path: path.to_path_buf(),
                source,
            });
        }
    };
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Err(UninstallError::UnsafePurgeRoot {
            path: path.to_path_buf(),
        });
    }
    let root = fs::canonicalize(path).map_err(|source| UninstallError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    if is_shared_vapor_home(&root, user_data_root) {
        if let Some(installation) = installation_root {
            let installation =
                fs::canonicalize(installation).unwrap_or_else(|_| installation.to_path_buf());
            let data =
                fs::canonicalize(user_data_root).unwrap_or_else(|_| user_data_root.to_path_buf());
            if !installation.starts_with(&data) {
                return Err(UninstallError::UnsafePurgeRoot { path: root });
            }
        }
        return Ok(Some(root));
    }

    let mut protected = vec![user_data_root];
    if let Some(installation) = installation_root {
        protected.push(installation);
    }
    preflight_owned_tree(&root, &protected)
}

fn is_shared_vapor_home(root: &Path, user_data_root: &Path) -> bool {
    let canonical_home = vapor_product_layout::canonical_vapor_home_root()
        .map(|home| fs::canonicalize(&home).unwrap_or(home));
    is_shared_vapor_home_for(root, user_data_root, canonical_home.as_deref())
}

fn is_shared_vapor_home_for(
    root: &Path,
    user_data_root: &Path,
    canonical_home: Option<&Path>,
) -> bool {
    let data_root =
        fs::canonicalize(user_data_root).unwrap_or_else(|_| user_data_root.to_path_buf());
    let legacy_data_child = root.join(vapor_product_layout::USER_DATA_DIRECTORY);
    let data_is_separate = !data_root.starts_with(root) && !root.starts_with(&data_root);
    canonical_home == Some(root)
        && (data_root == root || data_root == legacy_data_child || data_is_separate)
}

fn path_is_within(path: &Path, parent: &Path) -> bool {
    let path = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let parent = fs::canonicalize(parent).unwrap_or_else(|_| parent.to_path_buf());
    path == parent || path.starts_with(parent)
}

/// Remove all repositories Vapor recognizes in this registered Superworkspace,
/// while preserving unrelated files and directories beside them.
fn erase_registered_superworkspace(
    root: &Path,
    separately_owned_child: Option<&Path>,
) -> Result<(bool, Vec<PathBuf>), UninstallError> {
    let root = fs::canonicalize(root).map_err(|source| UninstallError::Io {
        path: root.to_path_buf(),
        source,
    })?;
    let workspace =
        VaporSuperworkspace::discover_from(&root).map_err(UninstallError::Superworkspace)?;
    let mut repositories = workspace
        .repositories
        .into_iter()
        .filter(|repository| {
            !separately_owned_child.is_some_and(|child| path_is_within(&repository.root, child))
        })
        .collect::<Vec<_>>();
    // Container repositories can contain registered source repositories as
    // submodules. Remove deepest roots first so deleting the container cannot
    // invalidate paths that the same transaction still needs to process.
    repositories.sort_by_key(|repository| std::cmp::Reverse(repository.root.components().count()));
    let owned_metadata = [SUPERWORKSPACE_MANIFEST_FILE_NAME, ".vaporignore"];
    let mut removed = false;
    for repository in repositories {
        let repo = fs::canonicalize(&repository.root).map_err(|source| UninstallError::Io {
            path: repository.root.clone(),
            source,
        })?;
        if repo == root || !repo.starts_with(&root) {
            return Err(UninstallError::UnsafePurgeRoot { path: repo });
        }
        remove_preflighted_tree(&repo)?;
        removed = true;
    }
    for name in owned_metadata {
        let path = root.join(name);
        if path.is_file() {
            fs::remove_file(&path).map_err(|source| UninstallError::Io {
                path: path.clone(),
                source,
            })?;
            removed = true;
        }
    }
    for name in [".idea", ".run"] {
        let path = root.join(name);
        if path.is_dir() {
            let owned_directory = fs::canonicalize(&path).map_err(|source| UninstallError::Io {
                path: path.clone(),
                source,
            })?;
            if owned_directory != root && owned_directory.starts_with(&root) {
                remove_preflighted_tree(&owned_directory)?;
                removed = true;
            }
        }
    }
    for name in ["sources"] {
        let path = root.join(name);
        if path.is_dir() && fs::read_dir(&path).is_ok_and(|mut entries| entries.next().is_none()) {
            fs::remove_dir(&path).map_err(|source| UninstallError::Io {
                path: path.clone(),
                source,
            })?;
        }
    }
    let preserved = fs::read_dir(&root)
        .map_err(|source| UninstallError::Io {
            path: root.clone(),
            source,
        })?
        .map(|entry| {
            entry
                .map(|entry| entry.path())
                .map_err(|source| UninstallError::Io {
                    path: root.clone(),
                    source,
                })
        })
        .collect::<Result<Vec<_>, _>>()?;
    Ok((removed, preserved))
}

fn preflight_owned_tree(
    path: &Path,
    protected: &[&Path],
) -> Result<Option<PathBuf>, UninstallError> {
    preflight_owned_tree_with_managed_child(path, protected, None)
}

fn preflight_owned_tree_with_managed_child(
    path: &Path,
    protected: &[&Path],
    allowed_managed_child: Option<&Path>,
) -> Result<Option<PathBuf>, UninstallError> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(source) => {
            return Err(UninstallError::Io {
                path: path.to_path_buf(),
                source,
            });
        }
    };
    if metadata.file_type().is_symlink() {
        return Err(UninstallError::UnsafePurgeRoot {
            path: path.to_path_buf(),
        });
    }

    let path = fs::canonicalize(path).map_err(|source| UninstallError::Io {
        path: path.to_path_buf(),
        source,
    })?;

    if path.parent().is_none() || home_dir().is_some_and(|home| same_path(&path, &home)) {
        return Err(UninstallError::UnsafePurgeRoot { path });
    }

    let is_allowed_managed_child = allowed_managed_child
        .and_then(|allowed| fs::canonicalize(allowed).ok())
        .is_some_and(|allowed| same_path(&path, &allowed));

    for protected in protected {
        let protected = fs::canonicalize(protected).unwrap_or_else(|_| (*protected).to_path_buf());
        if path.starts_with(&protected) || protected.starts_with(&path) {
            if is_allowed_managed_child
                && path
                    .parent()
                    .is_some_and(|parent| same_path(parent, &protected))
            {
                continue;
            }
            return Err(UninstallError::UnsafePurgeRoot { path });
        }
    }

    Ok(Some(path))
}

fn preflight_machine_integration_removal() -> Result<(), UninstallError> {
    if cfg!(windows) {
        return Ok(());
    }

    for profile in shell_profiles() {
        validate_managed_profile_block(&profile)?;
    }

    Ok(())
}

fn validate_managed_profile_block(path: &Path) -> Result<(), UninstallError> {
    let source = match fs::read_to_string(path) {
        Ok(source) => source,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(source) => {
            return Err(UninstallError::Io {
                path: path.to_path_buf(),
                source,
            });
        }
    };

    let mut inside = false;
    for line in source.lines() {
        if line == PROFILE_BLOCK_START {
            inside = true;
            continue;
        }

        if inside && line == PROFILE_BLOCK_END {
            inside = false;
        }
    }

    if inside {
        return Err(UninstallError::MalformedProfileBlock {
            path: path.to_path_buf(),
        });
    }

    Ok(())
}

fn active_superworkspace(installation: &VaporInstallation) -> Result<PathBuf, UninstallError> {
    if let Some(root) = registered_superworkspace(installation)? {
        return Ok(root);
    }
    let state = source_state(installation).map_err(UninstallError::Source)?;

    if let Ok(current) = env::current_dir()
        && let Ok(superworkspace) = VaporSuperworkspace::discover_from(&current)
    {
        return Ok(superworkspace.root);
    }

    Err(UninstallError::NoActiveSuperworkspace {
        state_path: state.state_path,
    })
}

fn registered_superworkspace(
    installation: &VaporInstallation,
) -> Result<Option<PathBuf>, UninstallError> {
    let state = source_state(installation).map_err(UninstallError::Source)?;

    registered_superworkspace_from_state(&state)
}

fn registered_superworkspace_from_state(
    state: &SourceState,
) -> Result<Option<PathBuf>, UninstallError> {
    if let Some(configured) = state.superworkspace.as_deref()
        && let Ok(superworkspace) = VaporSuperworkspace::discover_from(configured)
    {
        return Ok(Some(superworkspace.root));
    }

    if let Some(active) = state.active.as_deref()
        && let Ok(superworkspace) = VaporSuperworkspace::discover_from(active)
    {
        return Ok(Some(superworkspace.root));
    }

    let mut known = BTreeSet::new();
    for source in &state.known {
        if let Ok(superworkspace) = VaporSuperworkspace::discover_from(source) {
            known.insert(superworkspace.root);
        }
    }

    if known.len() == 1 {
        return Ok(known.into_iter().next());
    }

    if known.len() > 1 {
        return Err(UninstallError::NoActiveSuperworkspace {
            state_path: state.state_path.clone(),
        });
    }
    Ok(None)
}

/// Resolve every still-present registered source path before a permanent wipe.
/// A stale missing registration is harmless; an existing path that cannot be
/// mapped to the registered Superworkspace blocks the wipe for explicit review.
fn registered_superworkspace_for_erasure(
    state: &SourceState,
) -> Result<Option<PathBuf>, UninstallError> {
    let mut roots = BTreeSet::new();
    let mut registered_paths = Vec::new();
    if let Some(path) = &state.superworkspace {
        registered_paths.push(path);
    }
    if let Some(path) = &state.active {
        registered_paths.push(path);
    }
    registered_paths.extend(state.known.iter());

    for registered in registered_paths {
        if !registered.exists() {
            continue;
        }
        match VaporSuperworkspace::discover_from(registered) {
            Ok(workspace) => {
                roots.insert(workspace.root);
            }
            Err(error) => {
                return Err(UninstallError::UnsafeSource {
                    message: format!(
                        "registered source path `{}` could not be assigned to a Superworkspace: {error}",
                        registered.display()
                    ),
                });
            }
        }
    }
    if roots.len() > 1 {
        return Err(UninstallError::NoActiveSuperworkspace {
            state_path: state.state_path.clone(),
        });
    }
    Ok(roots.into_iter().next())
}

fn preview_superworkspace_erasure(
    root: &Path,
    separately_owned_child: Option<&Path>,
) -> Result<(Vec<PathBuf>, Vec<PathBuf>, Vec<PathBuf>), UninstallError> {
    let workspace =
        VaporSuperworkspace::discover_from(root).map_err(UninstallError::Superworkspace)?;
    let mut repositories = Vec::new();
    for repository in workspace.repositories {
        if separately_owned_child.is_some_and(|child| path_is_within(&repository.root, child)) {
            continue;
        }
        let canonical =
            fs::canonicalize(&repository.root).map_err(|source| UninstallError::Io {
                path: repository.root.clone(),
                source,
            })?;
        if canonical == root || !canonical.starts_with(root) {
            return Err(UninstallError::UnsafePurgeRoot { path: canonical });
        }
        repositories.push(canonical);
    }
    repositories.sort();

    let mut owned_data = Vec::new();
    for name in [
        SUPERWORKSPACE_MANIFEST_FILE_NAME,
        ".vaporignore",
        ".idea",
        ".run",
    ] {
        let path = root.join(name);
        let metadata = match fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(source) => return Err(UninstallError::Io { path, source }),
        };
        let valid_type = if matches!(name, ".idea" | ".run") {
            metadata.is_dir()
        } else {
            metadata.is_file()
        };
        if metadata.file_type().is_symlink() || !valid_type {
            return Err(UninstallError::UnsafeSuperworkspaceEntry { path });
        }
        preflight_owned_tree(&path, &[])?;
        owned_data.push(path);
    }
    let mut preserved = Vec::new();
    for entry in fs::read_dir(root).map_err(|source| UninstallError::Io {
        path: root.to_path_buf(),
        source,
    })? {
        let entry = entry.map_err(|source| UninstallError::Io {
            path: root.to_path_buf(),
            source,
        })?;
        let path = entry.path();
        let name = entry.file_name();
        if matches!(
            name.to_str(),
            Some(SUPERWORKSPACE_MANIFEST_FILE_NAME | ".vaporignore" | ".idea" | ".run")
        ) || repositories.iter().any(|repository| repository == &path)
            || separately_owned_child.is_some_and(|child| path_is_within(child, &path))
        {
            continue;
        }
        if name == "sources" {
            let metadata = fs::symlink_metadata(&path).map_err(|source| UninstallError::Io {
                path: path.clone(),
                source,
            })?;
            if metadata.is_dir() && !metadata.file_type().is_symlink() {
                let entries = fs::read_dir(&path).map_err(|source| UninstallError::Io {
                    path: path.clone(),
                    source,
                })?;
                let mut all_entries_removed = true;
                for entry in entries {
                    let entry = entry.map_err(|source| UninstallError::Io {
                        path: path.clone(),
                        source,
                    })?;
                    let entry_path = entry.path();
                    let entry_type = entry.file_type().map_err(|source| UninstallError::Io {
                        path: entry_path.clone(),
                        source,
                    })?;
                    let canonical = fs::canonicalize(&entry_path).ok();
                    if entry_type.is_symlink()
                        || !canonical
                            .as_ref()
                            .is_some_and(|canonical| repositories.contains(canonical))
                    {
                        all_entries_removed = false;
                        break;
                    }
                }
                if all_entries_removed {
                    continue;
                }
            }
        }
        preserved.push(path);
    }
    Ok((repositories, owned_data, preserved))
}

fn remove_empty_directory(path: &Path) -> Result<bool, UninstallError> {
    match fs::remove_dir(path) {
        Ok(()) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) if error.kind() == io::ErrorKind::DirectoryNotEmpty => Ok(false),
        Err(source) => Err(UninstallError::Io {
            path: path.to_path_buf(),
            source,
        }),
    }
}

fn preflight_registered_superworkspace_paths(
    root: &Path,
    protected: &[&Path],
    separately_owned_child: Option<&Path>,
) -> Result<(), UninstallError> {
    for name in [".idea", ".run"] {
        preflight_owned_tree(&root.join(name), protected)?;
    }
    let workspace =
        VaporSuperworkspace::discover_from(root).map_err(UninstallError::Superworkspace)?;
    for repository in workspace.repositories {
        if separately_owned_child.is_some_and(|child| path_is_within(&repository.root, child)) {
            continue;
        }
        let repository_root =
            fs::canonicalize(&repository.root).map_err(|source| UninstallError::Io {
                path: repository.root.clone(),
                source,
            })?;
        if repository_root == root || !repository_root.starts_with(root) {
            return Err(UninstallError::UnsafePurgeRoot {
                path: repository_root,
            });
        }
        preflight_owned_tree(&repository_root, protected)?;
    }
    Ok(())
}

fn remove_runtime_payload(installation: &VaporInstallation) -> Result<(), UninstallError> {
    for name in ["bin", "docs", "examples", "metadata", "resources", "tools"] {
        let path = installation.root.join(name);
        match fs::symlink_metadata(&path) {
            Ok(metadata) if metadata.file_type().is_symlink() || metadata.is_file() => {
                fs::remove_file(&path).map_err(|source| UninstallError::Io {
                    path: path.clone(),
                    source,
                })?;
            }
            Ok(_) => fs::remove_dir_all(&path).map_err(|source| UninstallError::Io {
                path: path.clone(),
                source,
            })?,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(source) => {
                return Err(UninstallError::Io {
                    path: path.clone(),
                    source,
                });
            }
        }
    }
    let marker = installation.root.join(VAPOR_HOME_MANIFEST_FILE_NAME);
    if marker.is_file() {
        fs::remove_file(&marker).map_err(|source| UninstallError::Io {
            path: marker.clone(),
            source,
        })?;
    }
    Ok(())
}

fn remove_machine_integration(
    installation: &VaporInstallation,
) -> Result<Vec<String>, UninstallError> {
    let mut removed = Vec::new();
    if remove_stable_launcher_integration_for_root(&installation.root)? {
        removed.push("removed Vapor stable launcher and its PATH registration".to_owned());
    }

    if cfg!(windows) {
        if remove_windows_user_path(installation)? {
            removed.push("removed Vapor host binary directory from user PATH".to_owned());
        }

        if remove_windows_user_environment(VAPOR_HOME_ENV, &installation.root)? {
            removed.push(format!(
                "removed user environment variable {VAPOR_HOME_ENV}"
            ));
        }
    } else {
        for profile in shell_profiles() {
            if remove_managed_profile_block(&profile, &installation.root)? {
                removed.push(format!(
                    "removed managed Vapor PATH block from {}",
                    profile.display()
                ));
            }
        }
    }

    Ok(removed)
}

fn remove_stable_launcher_integration_for_root(root: &Path) -> Result<bool, UninstallError> {
    let Some(home) = vapor_product_layout::user_home_directory() else {
        return Ok(false);
    };
    if vapor_product_layout::registered_vapor_root_pointer_for_at(&home, root).is_none() {
        return Ok(false);
    }

    let mut changed = false;
    if cfg!(windows) {
        changed |= remove_windows_stable_launcher_path(root, &home)?;
    } else {
        for profile in shell_profiles() {
            changed |= remove_stable_launcher_profile_block(&profile)?;
        }
    }

    let launcher = if cfg!(windows) {
        home.join(".local/bin/vapor.cmd")
    } else {
        home.join(".local/bin/vapor")
    };
    changed |= remove_vapor_managed_launcher(&launcher)?;
    Ok(changed)
}

#[cfg(not(windows))]
fn remove_windows_stable_launcher_path(_root: &Path, _home: &Path) -> Result<bool, UninstallError> {
    Ok(false)
}

#[cfg(windows)]
fn remove_windows_stable_launcher_path(_root: &Path, home: &Path) -> Result<bool, UninstallError> {
    let registration = home
        .join(".local/bin")
        .join(WINDOWS_LAUNCHER_OWNERSHIP_MARKER);
    let ownership = match fs::symlink_metadata(&registration) {
        Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_file() => false,
        Ok(_) => match fs::read_to_string(&registration) {
            Ok(contents) => contents.trim() == WINDOWS_LAUNCHER_OWNERSHIP,
            Err(source) => {
                return Err(UninstallError::Io {
                    path: registration,
                    source,
                });
            }
        },
        Err(error) if error.kind() == io::ErrorKind::NotFound => false,
        Err(source) => {
            return Err(UninstallError::Io {
                path: registration,
                source,
            });
        }
    };
    if !ownership {
        return Ok(false);
    }
    let bin = home.join(".local/bin");
    let script = r#"
$ErrorActionPreference = 'Stop'
$bin = [IO.Path]::GetFullPath($env:VAPOR_USER_BIN).TrimEnd([char[]]@([IO.Path]::DirectorySeparatorChar, [IO.Path]::AltDirectorySeparatorChar))
$path = [Environment]::GetEnvironmentVariable('Path', 'User')
$entries = @($path -split ';' | Where-Object { -not [string]::IsNullOrWhiteSpace($_) })
$kept = @($entries | Where-Object {
    $entry = $_
    try { $entry = [IO.Path]::GetFullPath($_).TrimEnd([char[]]@([IO.Path]::DirectorySeparatorChar, [IO.Path]::AltDirectorySeparatorChar)) } catch { }
    -not [string]::Equals($entry, $bin, [StringComparison]::OrdinalIgnoreCase)
})
if ($kept.Count -ne $entries.Count) {
    [Environment]::SetEnvironmentVariable('Path', ($kept -join ';'), 'User')
    Write-Output 'removed'
} else { Write-Output 'unchanged' }
"#;
    let output = crate::managed_process::background_command(
        crate::managed_process::windows_powershell_executable(),
    )
    .args(["-NoProfile", "-NonInteractive", "-Command"])
    .arg(script)
    .env("VAPOR_USER_BIN", &bin)
    .output()
    .map_err(|source| UninstallError::CommandStart {
        command: "PowerShell Vapor stable launcher PATH cleanup".to_owned(),
        source,
    })?;
    if !output.status.success() {
        return Err(UninstallError::CommandFailed {
            command: "PowerShell Vapor stable launcher PATH cleanup".to_owned(),
            status: output.status.to_string(),
        });
    }
    fs::remove_file(&registration).map_err(|source| UninstallError::Io {
        path: registration,
        source,
    })?;
    Ok(true)
}

fn remove_vapor_managed_launcher(path: &Path) -> Result<bool, UninstallError> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(source) => {
            return Err(UninstallError::Io {
                path: path.to_path_buf(),
                source,
            });
        }
    };
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return Ok(false);
    }
    let contents = fs::read_to_string(path).map_err(|source| UninstallError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    if !vapor_managed_launcher_contents(&contents, cfg!(windows)) {
        return Ok(false);
    }
    fs::remove_file(path).map_err(|source| UninstallError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    Ok(true)
}

#[cfg(not(windows))]
fn remove_managed_profile_blocks_under_root(
    path: &Path,
    user_data_root: &Path,
) -> Result<bool, UninstallError> {
    let source = match fs::read_to_string(path) {
        Ok(source) => source,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(source) => {
            return Err(UninstallError::Io {
                path: path.to_path_buf(),
                source,
            });
        }
    };
    let canonical_root =
        fs::canonicalize(user_data_root).unwrap_or_else(|_| user_data_root.to_path_buf());
    let mut output = String::new();
    let mut block = Vec::new();
    let mut inside = false;
    let mut changed = false;
    for line in source.lines() {
        if line == PROFILE_BLOCK_START {
            if inside {
                return Err(UninstallError::MalformedProfileBlock {
                    path: path.to_path_buf(),
                });
            }
            inside = true;
            block.clear();
            block.push(line.to_owned());
            continue;
        }
        if inside {
            block.push(line.to_owned());
            if line == PROFILE_BLOCK_END {
                let targets_product = block.iter().any(|entry| {
                    entry
                        .strip_prefix(&format!("export {VAPOR_HOME_ENV}="))
                        .is_some_and(|value| vapor_home_is_within(value, &canonical_root))
                });
                if targets_product {
                    changed = true;
                } else {
                    for entry in &block {
                        output.push_str(entry);
                        output.push('\n');
                    }
                }
                block.clear();
                inside = false;
            }
            continue;
        }
        output.push_str(line);
        output.push('\n');
    }
    if inside {
        return Err(UninstallError::MalformedProfileBlock {
            path: path.to_path_buf(),
        });
    }
    if changed {
        fs::write(path, output).map_err(|source| UninstallError::Io {
            path: path.to_path_buf(),
            source,
        })?;
    }
    Ok(changed)
}

#[cfg(not(windows))]
fn vapor_home_is_within(value: &str, user_data_root: &Path) -> bool {
    let value = value
        .strip_prefix('\'')
        .and_then(|value| value.strip_suffix('\''))
        .unwrap_or(value)
        .replace("'\\''", "'");
    let path = PathBuf::from(value);
    let path = fs::canonicalize(&path).unwrap_or(path);
    path.starts_with(user_data_root)
}

#[cfg(windows)]
fn remove_managed_profile_blocks_under_root(
    _path: &Path,
    _user_data_root: &Path,
) -> Result<bool, UninstallError> {
    Ok(false)
}

#[cfg(windows)]
fn remove_windows_user_vapor_integration(user_data_root: &Path) -> Result<bool, UninstallError> {
    let script = r#"
$root = [IO.Path]::GetFullPath($env:VAPOR_UNINSTALL_USER_DATA_ROOT).TrimEnd([IO.Path]::DirectorySeparatorChar)
function Test-InVaporRoot($value) {
    if ([string]::IsNullOrWhiteSpace($value)) { return $false }
    try { $path = [IO.Path]::GetFullPath([Environment]::ExpandEnvironmentVariables($value)) } catch { return $false }
    return [string]::Equals($path, $root, [StringComparison]::OrdinalIgnoreCase) -or
        $path.StartsWith($root + [IO.Path]::DirectorySeparatorChar, [StringComparison]::OrdinalIgnoreCase)
}
$changed = $false
$current = [Environment]::GetEnvironmentVariable('Path', 'User')
if ($null -ne $current) {
    $entries = @($current -split ';' | Where-Object { -not [string]::IsNullOrWhiteSpace($_) })
    $kept = @($entries | Where-Object { -not (Test-InVaporRoot $_) })
    if ($kept.Count -ne $entries.Count) {
        [Environment]::SetEnvironmentVariable('Path', ($kept -join ';'), 'User')
        $changed = $true
    }
}
foreach ($name in @('VAPOR_HOME', 'LOO_CAST_APP_ROOT')) {
    $value = [Environment]::GetEnvironmentVariable($name, 'User')
    if (Test-InVaporRoot $value) {
        [Environment]::SetEnvironmentVariable($name, $null, 'User')
        $changed = $true
    }
}
if ($changed) { Write-Output 'removed' }
"#;
    let output = crate::managed_process::background_command("powershell")
        .args(["-NoProfile", "-NonInteractive", "-Command", script])
        .env("VAPOR_UNINSTALL_USER_DATA_ROOT", user_data_root)
        .output()
        .map_err(|source| UninstallError::CommandStart {
            command: "PowerShell Vapor user integration cleanup".to_owned(),
            source,
        })?;
    if !output.status.success() {
        return Err(UninstallError::CommandFailed {
            command: "PowerShell Vapor user integration cleanup".to_owned(),
            status: output.status.to_string(),
        });
    }
    Ok(String::from_utf8_lossy(&output.stdout).contains("removed"))
}

#[cfg(not(windows))]
fn remove_windows_user_vapor_integration(_user_data_root: &Path) -> Result<bool, UninstallError> {
    Ok(false)
}

fn legacy_anchor_file() -> Option<PathBuf> {
    if cfg!(windows) {
        env::var_os("APPDATA")
            .map(PathBuf::from)
            .or_else(|| {
                env::var_os("USERPROFILE").map(|home| PathBuf::from(home).join("AppData/Roaming"))
            })
            .map(|root| root.join("loo_cast/app_root.path"))
    } else {
        env::var_os("XDG_CONFIG_HOME")
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
            .or_else(|| env::var_os("HOME").map(|home| PathBuf::from(home).join(".config")))
            .map(|root| root.join("loo_cast/app_root.path"))
    }
}

fn shell_profiles() -> Vec<PathBuf> {
    let Some(home) = env::var_os("HOME").map(PathBuf::from) else {
        return Vec::new();
    };

    [".profile", ".bash_profile", ".bashrc", ".zshrc"]
        .into_iter()
        .map(|name| home.join(name))
        .collect()
}

fn remove_managed_profile_block(
    path: &Path,
    installation_root: &Path,
) -> Result<bool, UninstallError> {
    remove_profile_block_matching(path, |source| {
        managed_profile_block_targets(source, installation_root)
    })
}

fn remove_stable_launcher_profile_block(path: &Path) -> Result<bool, UninstallError> {
    remove_profile_block_matching(path, stable_launcher_profile_block_targets)
}

fn remove_profile_block_matching(
    path: &Path,
    matches: impl FnOnce(&str) -> bool,
) -> Result<bool, UninstallError> {
    let source = match fs::read_to_string(path) {
        Ok(source) => source,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(source) => {
            return Err(UninstallError::Io {
                path: path.to_path_buf(),
                source,
            });
        }
    };

    if !matches(&source) {
        return Ok(false);
    }

    let mut changed = false;
    let mut inside = false;
    let mut output = String::new();

    for line in source.lines() {
        if line == PROFILE_BLOCK_START {
            changed = true;
            inside = true;
            continue;
        }

        if inside {
            if line == PROFILE_BLOCK_END {
                inside = false;
            }
            continue;
        }

        output.push_str(line);
        output.push('\n');
    }

    if inside {
        return Err(UninstallError::MalformedProfileBlock {
            path: path.to_path_buf(),
        });
    }

    if changed {
        fs::write(path, output).map_err(|source| UninstallError::Io {
            path: path.to_path_buf(),
            source,
        })?;
    }

    Ok(changed)
}

fn remove_windows_user_path(installation: &VaporInstallation) -> Result<bool, UninstallError> {
    let target = crate::HostTarget::current()
        .map_err(|error| UninstallError::Io {
            path: installation.root.clone(),
            source: io::Error::other(error),
        })?
        .triple();

    let bin = installation.root.join("bin").join(target);
    let bins = bin.to_string_lossy().into_owned();
    let legacy = format!(r"%VAPOR_HOME%\bin\{target}");
    let script = r#"
param([string]$binsEncoded, [string]$legacyEncoded)
$ErrorActionPreference = 'Stop'
$path = [Environment]::GetEnvironmentVariable('Path', 'User')
if ($null -eq $path) { exit 0 }
$entries = @($path -split ';' | Where-Object { -not [string]::IsNullOrWhiteSpace($_) })
$managed = @($binsEncoded -split '\|') + @($legacyEncoded -split '\|')
$filtered = @($entries | Where-Object {
    $entry = $_
    try { $entry = [IO.Path]::GetFullPath($_).TrimEnd([char[]]@([IO.Path]::DirectorySeparatorChar, [IO.Path]::AltDirectorySeparatorChar)) } catch { }
    $match = $false
    foreach ($candidate in $managed) {
        $normalized = $candidate
        try { $normalized = [IO.Path]::GetFullPath($candidate).TrimEnd([char[]]@([IO.Path]::DirectorySeparatorChar, [IO.Path]::AltDirectorySeparatorChar)) } catch { }
        if ([string]::Equals($entry, $normalized, [StringComparison]::OrdinalIgnoreCase) -or
            [string]::Equals($_, $candidate, [StringComparison]::OrdinalIgnoreCase)) { $match = $true; break }
    }
    -not $match
})
if ($filtered.Count -ne $entries.Count) {
    [Environment]::SetEnvironmentVariable('Path', ($filtered -join ';'), 'User')
    try {
        Add-Type -TypeDefinition @'
using System;
using System.Runtime.InteropServices;
public static class VaporEnvironmentBroadcast {
    [DllImport("user32.dll", CharSet = CharSet.Auto)]
    public static extern IntPtr SendMessageTimeout(IntPtr hWnd, UInt32 message, IntPtr wParam, string lParam, UInt32 flags, UInt32 timeout, out IntPtr result);
}
'@
        $result = [IntPtr]::Zero
        $sent = [VaporEnvironmentBroadcast]::SendMessageTimeout([IntPtr](-1), 0x001A, [IntPtr]::Zero, 'Environment', 0x0002, 5000, [ref]$result)
        if ($sent -eq [IntPtr]::Zero) { Write-Warning 'PATH was removed, but Windows did not notify open applications.' }
    } catch { Write-Warning "PATH was removed, but Windows did not notify open applications: $_" }
    Write-Output 'removed'
} else {
    Write-Output 'unchanged'
}
"#;

    let command = format!(
        "& {{ {script} }} {} {}",
        powershell_literal(&bins),
        powershell_literal(&legacy),
    );
    let output = crate::managed_process::background_command(
        crate::managed_process::windows_powershell_executable(),
    )
    .args(["-NoProfile", "-NonInteractive", "-Command"])
    .arg(command)
    .output()
    .map_err(|source| UninstallError::CommandStart {
        command: "PowerShell user PATH cleanup".to_owned(),
        source,
    })?;

    if !output.status.success() {
        return Err(UninstallError::CommandFailed {
            command: "PowerShell user PATH cleanup".to_owned(),
            status: output.status.to_string(),
        });
    }

    Ok(String::from_utf8_lossy(&output.stdout).contains("removed"))
}

fn powershell_literal(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}

fn remove_windows_user_environment(
    variable: &str,
    installation_root: &Path,
) -> Result<bool, UninstallError> {
    let script = r#"
param([string]$name, [string]$installationRoot)
$expected = [IO.Path]::GetFullPath($installationRoot)
$current = [Environment]::GetEnvironmentVariable($name, 'User')
if ([string]::IsNullOrWhiteSpace($current)) { exit 0 }
try { $actual = [IO.Path]::GetFullPath($current) } catch { exit 0 }
if ([string]::Equals($actual, $expected, [StringComparison]::OrdinalIgnoreCase)) {
    [Environment]::SetEnvironmentVariable($name, $null, 'User')
    Write-Output 'removed'
}
"#;
    let command = format!(
        "& {{ {script} }} {} {}",
        powershell_literal(variable),
        powershell_literal(&crate::install::windows_environment_path(installation_root)),
    );
    let output = crate::managed_process::background_command(
        crate::managed_process::windows_powershell_executable(),
    )
    .args(["-NoProfile", "-NonInteractive", "-Command"])
    .arg(command)
    .output()
    .map_err(|source| UninstallError::CommandStart {
        command: format!("PowerShell user environment cleanup for {variable}"),
        source,
    })?;

    if !output.status.success() {
        return Err(UninstallError::CommandFailed {
            command: format!("PowerShell user environment cleanup for {variable}"),
            status: output.status.to_string(),
        });
    }

    Ok(String::from_utf8_lossy(&output.stdout).contains("removed"))
}

fn managed_profile_block_targets(source: &str, installation_root: &Path) -> bool {
    let expected = format!(
        "export {VAPOR_HOME_ENV}={}",
        shell_single_quote(&installation_root.to_string_lossy())
    );
    let mut inside = false;
    for line in source.lines() {
        if line == PROFILE_BLOCK_START {
            inside = true;
            continue;
        }
        if inside && line == PROFILE_BLOCK_END {
            break;
        }
        if inside && line == expected {
            return true;
        }
    }
    false
}

fn stable_launcher_profile_block_targets(source: &str) -> bool {
    let mut inside = false;
    for line in source.lines() {
        if line == PROFILE_BLOCK_START {
            inside = true;
            continue;
        }
        if inside && line == PROFILE_BLOCK_END {
            break;
        }
        if inside
            && line
                == "case \":$PATH:\" in *\":$HOME/.local/bin:\"*) ;; *) export PATH=\"$HOME/.local/bin:$PATH\" ;; esac"
        {
            return true;
        }
    }
    false
}

fn vapor_managed_launcher_contents(contents: &str, windows: bool) -> bool {
    if windows {
        contents.starts_with("@echo off\r\nREM Vapor managed launcher")
            || contents.starts_with("@echo off\nREM Vapor managed launcher")
    } else {
        contents.starts_with("#!/bin/sh\n# Vapor managed launcher")
    }
}

fn shell_single_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

fn ensure_superworkspace_purge_safe(
    root: &Path,
    installation: &VaporInstallation,
) -> Result<(), UninstallError> {
    let root = fs::canonicalize(root).map_err(|source| UninstallError::Io {
        path: root.to_path_buf(),
        source,
    })?;
    let mut git: Option<GitProvider> = None;

    for entry in fs::read_dir(&root).map_err(|source| UninstallError::Io {
        path: root.clone(),
        source,
    })? {
        let entry = entry.map_err(|source| UninstallError::Io {
            path: root.clone(),
            source,
        })?;
        let path = entry.path();
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            return Err(UninstallError::UnsafeSuperworkspaceEntry { path });
        };

        if matches!(name, SUPERWORKSPACE_MANIFEST_FILE_NAME | ".vaporignore") {
            continue;
        }

        let file_type = entry.file_type().map_err(|source| UninstallError::Io {
            path: path.clone(),
            source,
        })?;

        if name == vapor_product_layout::USER_DATA_DIRECTORY
            && is_shared_vapor_home(&root, &installation.user_data_root())
        {
            if !file_type.is_dir() || file_type.is_symlink() {
                return Err(UninstallError::UnsafeSuperworkspaceEntry { path });
            }
            continue;
        }

        if matches!(name, ".idea" | ".run") {
            if !file_type.is_dir() || file_type.is_symlink() {
                return Err(UninstallError::UnsafeSuperworkspaceEntry { path });
            }
            continue;
        }

        if name == "sources" {
            if !file_type.is_dir() || file_type.is_symlink() {
                return Err(UninstallError::UnsafeSuperworkspaceEntry { path });
            }
            for source_entry in fs::read_dir(&path).map_err(|source| UninstallError::Io {
                path: path.clone(),
                source,
            })? {
                let source_entry = source_entry.map_err(|source| UninstallError::Io {
                    path: path.clone(),
                    source,
                })?;
                let repository_path = source_entry.path();
                let repository_name = source_entry.file_name();
                let Some(repository_name) = repository_name.to_str() else {
                    return Err(UninstallError::UnsafeSuperworkspaceEntry {
                        path: repository_path,
                    });
                };
                let repository_type =
                    source_entry
                        .file_type()
                        .map_err(|source| UninstallError::Io {
                            path: repository_path.clone(),
                            source,
                        })?;
                if !MANAGED_SUPERWORKSPACE_REPOSITORIES.contains(&repository_name)
                    || !repository_type.is_dir()
                    || repository_type.is_symlink()
                {
                    return Err(UninstallError::UnsafeSuperworkspaceEntry {
                        path: repository_path,
                    });
                }
                verify_managed_superworkspace_checkout(
                    repository_name,
                    &repository_path,
                    &mut git,
                )?;
            }
            continue;
        }

        if !MANAGED_SUPERWORKSPACE_REPOSITORIES.contains(&name)
            || !file_type.is_dir()
            || file_type.is_symlink()
        {
            return Err(UninstallError::UnsafeSuperworkspaceEntry { path });
        }

        verify_managed_superworkspace_checkout(name, &path, &mut git)?;
    }

    Ok(())
}

fn verify_managed_superworkspace_checkout(
    name: &str,
    path: &Path,
    git: &mut Option<GitProvider>,
) -> Result<(), UninstallError> {
    if git.is_none() {
        *git = Some(git_provider::resolve().map_err(UninstallError::GitProviderUnavailable)?);
    }
    let provider = git.as_ref().ok_or_else(|| UninstallError::UnsafeSource {
        message: "system Git resolution produced no provider".to_owned(),
    })?;
    ensure_expected_origin(name, path, provider)?;
    ensure_source_checkout_safe(name, path, provider)
}

fn ensure_expected_origin(
    name: &str,
    root: &Path,
    git: &GitProvider,
) -> Result<(), UninstallError> {
    let origin = git_output(git, root, &["remote", "get-url", "origin"])?;
    let normalized = origin.trim().trim_end_matches('/').trim_end_matches(".git");
    let expected = format!("GHF-Studios/{name}");

    if !normalized.ends_with(&expected) {
        return Err(UninstallError::UnsafeSource {
            message: format!(
                "refusing to purge `{}` because origin `{}` does not match expected first-party repository `{expected}`",
                root.display(),
                origin.trim(),
            ),
        });
    }

    Ok(())
}

fn ensure_source_checkout_safe(
    name: &str,
    root: &Path,
    git: &GitProvider,
) -> Result<(), UninstallError> {
    ensure_git_checkout_safe(name, root, git)?;

    let submodules = git_output(git, root, &["submodule", "status"])?;
    for line in submodules.lines() {
        let Some(prefix) = line.chars().next() else {
            continue;
        };

        if prefix == '-' {
            continue;
        }

        if matches!(prefix, '+' | 'U') {
            return Err(UninstallError::UnsafeSource {
                message: format!(
                    "refusing to purge source `{name}` because direct submodule state is not clean: {line}"
                ),
            });
        }

        let mut fields = line[1..].split_whitespace();
        let _commit = fields.next();
        let Some(path) = fields.next() else {
            continue;
        };
        let submodule = root.join(path);
        if submodule.is_dir() {
            ensure_git_checkout_safe(&format!("{name}/{path}"), &submodule, git)?;
        }
    }

    Ok(())
}

fn ensure_git_checkout_safe(
    name: &str,
    root: &Path,
    git: &GitProvider,
) -> Result<(), UninstallError> {
    let inside = git_output(git, root, &["rev-parse", "--is-inside-work-tree"])?;
    if inside != "true" {
        return Err(UninstallError::UnsafeSource {
            message: format!(
                "source `{name}` is not a Git work tree: `{}`",
                root.display()
            ),
        });
    }

    let dirty = git_output(
        git,
        root,
        &[
            "status",
            "--porcelain=v1",
            "--untracked-files=all",
            "--ignore-submodules=none",
        ],
    )?;
    if !dirty.is_empty() {
        return Err(UninstallError::UnsafeSource {
            message: format!(
                "refusing to purge source `{name}` because it has uncommitted/untracked changes:\n{dirty}"
            ),
        });
    }

    git_output(git, root, &["fetch", "--quiet", "--prune", "origin"])?;

    let local_only = git_output(
        git,
        root,
        &["rev-list", "--branches", "--not", "--remotes=origin"],
    )?;
    if !local_only.is_empty() {
        return Err(UninstallError::UnsafeSource {
            message: format!(
                "refusing to purge source `{name}` because local branches contain commits not present on origin"
            ),
        });
    }

    let remote_contains_head = git_output(git, root, &["branch", "-r", "--contains", "HEAD"])?;
    if remote_contains_head.is_empty() {
        return Err(UninstallError::UnsafeSource {
            message: format!(
                "refusing to purge source `{name}` because HEAD is not reachable from an origin branch"
            ),
        });
    }

    let local_tags = git_output(
        git,
        root,
        &[
            "for-each-ref",
            "--format=%(refname:strip=2) %(objectname)",
            "refs/tags",
        ],
    )?;
    let remote_tags = git_output(git, root, &["ls-remote", "--tags", "--refs", "origin"])?;

    let remote_tags = remote_tags
        .lines()
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            let object = fields.next()?;
            let reference = fields.next()?;
            Some((
                reference.trim_start_matches("refs/tags/").to_owned(),
                object.to_owned(),
            ))
        })
        .collect::<BTreeMap<_, _>>();

    for line in local_tags.lines() {
        let Some((tag, object)) = line.split_once(' ') else {
            continue;
        };
        if remote_tags.get(tag).map(String::as_str) != Some(object) {
            return Err(UninstallError::UnsafeSource {
                message: format!(
                    "refusing to purge source `{name}` because local tag `{tag}` is not identically published on origin"
                ),
            });
        }
    }

    Ok(())
}

fn git_output(git: &GitProvider, root: &Path, args: &[&str]) -> Result<String, UninstallError> {
    let command = format!("git -C {} {}", root.display(), args.join(" "));
    let arguments = std::iter::once(std::ffi::OsString::from("-C"))
        .chain(std::iter::once(root.as_os_str().to_owned()))
        .chain(args.iter().map(std::ffi::OsString::from));
    let output = git
        .run_output(arguments)
        .map_err(|source| UninstallError::CommandStart {
            command: command.clone(),
            source,
        })?;

    if !output.status.success() {
        return Err(UninstallError::CommandFailed {
            command,
            status: output.status.to_string(),
        });
    }

    Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

fn remove_preflighted_tree(path: &Path) -> Result<bool, UninstallError> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(source) => {
            return Err(UninstallError::Io {
                path: path.to_path_buf(),
                source,
            });
        }
    };
    if metadata.file_type().is_symlink() {
        return Err(UninstallError::UnsafePurgeRoot {
            path: path.to_path_buf(),
        });
    }

    let result = if metadata.is_dir() {
        fs::remove_dir_all(path)
    } else if metadata.is_file() {
        fs::remove_file(path)
    } else {
        return Err(UninstallError::UnsafePurgeRoot {
            path: path.to_path_buf(),
        });
    };
    result.map_err(|source| UninstallError::Io {
        path: path.to_path_buf(),
        source,
    })?;

    Ok(true)
}

#[cfg(windows)]
struct PendingFullNuke {
    commit_file: PathBuf,
    cancel_file: PathBuf,
    committed: bool,
}

#[cfg(windows)]
impl PendingFullNuke {
    fn commit(mut self) -> Result<(), UninstallError> {
        fs::write(&self.commit_file, b"commit").map_err(|source| UninstallError::Io {
            path: self.commit_file.clone(),
            source,
        })?;
        self.committed = true;
        Ok(())
    }
}

#[cfg(windows)]
impl Drop for PendingFullNuke {
    fn drop(&mut self) {
        if !self.committed {
            let _ = fs::write(&self.cancel_file, b"cancel");
        }
    }
}

#[cfg(windows)]
fn stage_full_nuke_after_process_exit(
    roots: &[PathBuf],
) -> Result<PendingFullNuke, UninstallError> {
    // The target root is scheduled for deletion, so the detached self-removal
    // worker and its commit/cancel handshake must outlive that root. These
    // unique, short-lived OS-temp files are an intentional uninstall-only
    // exception to the Vapor-rooted operational-temp rule; no app payload or
    // persistent Vapor state is stored here.
    let temp = env::temp_dir();
    let suffix = format!("{}-{}", std::process::id(), now_nonce());
    let roots_file = temp.join(format!("vapor-full-nuke-{suffix}.json"));
    let script_file = temp.join(format!("vapor-full-nuke-{suffix}.ps1"));
    let commit_file = temp.join(format!("vapor-full-nuke-{suffix}.commit"));
    let cancel_file = temp.join(format!("vapor-full-nuke-{suffix}.cancel"));
    let roots_json = serde_json::to_vec(roots).map_err(|error| UninstallError::Io {
        path: roots_file.clone(),
        source: io::Error::other(error),
    })?;
    fs::write(&roots_file, roots_json).map_err(|source| UninstallError::Io {
        path: roots_file.clone(),
        source,
    })?;
    let script = deferred_full_nuke_script();
    if let Err(source) = fs::write(&script_file, script) {
        let _ = fs::remove_file(&roots_file);
        let _ = fs::remove_file(&cancel_file);
        return Err(UninstallError::Io {
            path: script_file,
            source,
        });
    }
    let mut command = crate::managed_process::background_command("powershell");
    command
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-ExecutionPolicy",
            "Bypass",
            "-File",
        ])
        .arg(&script_file)
        .arg(std::process::id().to_string())
        .arg(&roots_file)
        .arg(&commit_file)
        .arg(&cancel_file)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    if let Err(source) = command.spawn() {
        let _ = fs::remove_file(&roots_file);
        let _ = fs::remove_file(&script_file);
        let _ = fs::remove_file(&cancel_file);
        return Err(UninstallError::CommandStart {
            command: "deferred full Vapor removal".to_owned(),
            source,
        });
    }
    Ok(PendingFullNuke {
        commit_file,
        cancel_file,
        committed: false,
    })
}

#[cfg(windows)]
fn deferred_full_nuke_script() -> &'static str {
    r#"
param([int]$ParentProcessId, [string]$RootsFile, [string]$CommitFile, [string]$CancelFile)
$ErrorActionPreference = 'Stop'
$committed = $false
try {
    while (Get-Process -Id $ParentProcessId -ErrorAction SilentlyContinue) { Start-Sleep -Milliseconds 500 }
    for ($attempt = 0; $attempt -lt 40; $attempt++) {
        if (Test-Path -LiteralPath $CancelFile) { return }
        if (Test-Path -LiteralPath $CommitFile) {
            if ((Get-Content -LiteralPath $CommitFile -Raw) -ceq 'commit') { $committed = $true; break }
            return
        }
        Start-Sleep -Milliseconds 250
    }
    if (-not $committed) { return }
    $roots = Get-Content -LiteralPath $RootsFile -Raw | ConvertFrom-Json
    foreach ($root in $roots) {
        if (Test-Path -LiteralPath $root) { Remove-Item -LiteralPath $root -Recurse -Force }
    }
} finally {
    Remove-Item -LiteralPath $RootsFile -Force -ErrorAction SilentlyContinue
    Remove-Item -LiteralPath $CommitFile -Force -ErrorAction SilentlyContinue
    Remove-Item -LiteralPath $CancelFile -Force -ErrorAction SilentlyContinue
    Remove-Item -LiteralPath $PSCommandPath -Force -ErrorAction SilentlyContinue
}
"#
}

fn now_nonce() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or_default()
}

fn same_path(left: &Path, right: &Path) -> bool {
    fs::canonicalize(left).unwrap_or_else(|_| left.to_path_buf())
        == fs::canonicalize(right).unwrap_or_else(|_| right.to_path_buf())
}

fn home_dir() -> Option<PathBuf> {
    env::var_os("HOME")
        .or_else(|| env::var_os("USERPROFILE"))
        .map(PathBuf::from)
}

fn legacy_steam_vapor_paths(product_root: &Path) -> Vec<PathBuf> {
    LEGACY_STEAM_VAPOR_ENTRIES
        .iter()
        .map(|entry| product_root.join(entry))
        .collect()
}

fn parse_steam_library_paths(source: &str) -> Vec<PathBuf> {
    let tokens = tokenize_vdf(source);
    let mut paths = Vec::new();
    for pair in tokens.windows(2) {
        if pair[0] == "path" && !pair[1].is_empty() {
            let path = PathBuf::from(&pair[1]);
            if !paths.contains(&path) {
                paths.push(path);
            }
        }
    }
    paths
}

fn steam_roots_with_libraries(roots: Vec<PathBuf>) -> Result<Vec<PathBuf>, UninstallError> {
    let mut resolved = BTreeSet::new();
    let mut pending = roots;
    while let Some(root) = pending.pop() {
        if !resolved.insert(root.clone()) {
            continue;
        }
        let index = root.join("steamapps/libraryfolders.vdf");
        match fs::read_to_string(&index) {
            Ok(contents) => {
                for library in parse_steam_library_paths(&contents) {
                    if !resolved.contains(&library) {
                        pending.push(library);
                    }
                }
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(source) => {
                return Err(UninstallError::Io {
                    path: index,
                    source,
                });
            }
        }
    }
    Ok(resolved.into_iter().collect())
}

fn tokenize_vdf(source: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut chars = source.chars().peekable();
    while let Some(character) = chars.next() {
        if character.is_whitespace() || matches!(character, '{' | '}') {
            continue;
        }
        if character != '"' {
            continue;
        }
        let mut token = String::new();
        while let Some(character) = chars.next() {
            match character {
                '"' => break,
                '\\' => match chars.next() {
                    Some(escaped @ ('\\' | '"')) => token.push(escaped),
                    Some(other) => {
                        token.push('\\');
                        token.push(other);
                    }
                    None => token.push('\\'),
                },
                other => token.push(other),
            }
        }
        tokens.push(token);
    }
    tokens
}

#[derive(Debug)]
pub enum UninstallError {
    Installation(InstallationError),
    Source(SourceError),
    Superworkspace(SuperworkspaceError),
    NoActiveSuperworkspace { state_path: PathBuf },
    UnsafePurgeRoot { path: PathBuf },
    UnsafeSuperworkspaceEntry { path: PathBuf },
    UnsafeSource { message: String },
    GitProviderUnavailable(String),
    MalformedProfileBlock { path: PathBuf },
    CommandStart { command: String, source: io::Error },
    CommandFailed { command: String, status: String },
    Io { path: PathBuf, source: io::Error },
}

impl fmt::Display for UninstallError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Installation(error) => error.fmt(formatter),
            Self::Source(error) => error.fmt(formatter),
            Self::Superworkspace(error) => error.fmt(formatter),
            Self::NoActiveSuperworkspace { state_path } => write!(
                formatter,
                "--purge-superworkspace could not resolve the canonical Superworkspace (source state: `{}`)",
                state_path.display(),
            ),
            Self::UnsafePurgeRoot { path } => {
                write!(formatter, "refusing unsafe purge root `{}`", path.display())
            }
            Self::UnsafeSuperworkspaceEntry { path } => write!(
                formatter,
                "refusing to purge Superworkspace because it contains unrecognized entry `{}`",
                path.display()
            ),
            Self::UnsafeSource { message } => formatter.write_str(message),
            Self::GitProviderUnavailable(message) => write!(
                formatter,
                "cannot verify source safety without compatible system Git: {message}"
            ),
            Self::MalformedProfileBlock { path } => write!(
                formatter,
                "managed Vapor PATH block in `{}` has no closing marker; refusing to rewrite it",
                path.display()
            ),
            Self::CommandStart { command, source } => {
                write!(formatter, "failed to start `{command}`: {source}")
            }
            Self::CommandFailed { command, status } => {
                write!(formatter, "`{command}` failed with {status}")
            }
            Self::Io { path, source } => {
                write!(formatter, "failed to modify `{}`: {source}", path.display())
            }
        }
    }
}

impl std::error::Error for UninstallError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Installation(error) => Some(error),
            Self::Source(error) => Some(error),
            Self::Superworkspace(error) => Some(error),
            Self::CommandStart { source, .. } | Self::Io { source, .. } => Some(source),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        PROFILE_BLOCK_END, PROFILE_BLOCK_START, erase_registered_superworkspace,
        is_shared_vapor_home_for, legacy_steam_vapor_paths, managed_profile_block_targets,
        parse_steam_library_paths, preflight_owned_tree, remove_preflighted_tree,
        stable_launcher_profile_block_targets, steam_roots_with_libraries,
        vapor_managed_launcher_contents,
    };
    use crate::VAPOR_HOME_ENV;
    use std::fs;
    use std::path::{Path, PathBuf};

    #[test]
    fn managed_profile_cleanup_matches_only_the_selected_installation() {
        let primary = Path::new("/opt/vapor-primary");
        let other = Path::new("/opt/vapor-other");
        let profile = format!(
            "{PROFILE_BLOCK_START}\nexport {VAPOR_HOME_ENV}='{}'\nexport PATH=\"${{{VAPOR_HOME_ENV}}}/bin/x86_64-unknown-linux-gnu:$PATH\"\n{PROFILE_BLOCK_END}\n",
            primary.display()
        );

        assert!(managed_profile_block_targets(&profile, primary));
        assert!(!managed_profile_block_targets(&profile, other));
    }

    #[test]
    fn stable_launcher_cleanup_matches_only_vapors_marked_path_block() {
        let profile = format!(
            "{PROFILE_BLOCK_START}\ncase \":$PATH:\" in *\":$HOME/.local/bin:\"*) ;; *) export PATH=\"$HOME/.local/bin:$PATH\" ;; esac\n{PROFILE_BLOCK_END}\n"
        );
        let unrelated = format!(
            "{PROFILE_BLOCK_START}\nexport PATH=\"$HOME/custom-bin:$PATH\"\n{PROFILE_BLOCK_END}\n"
        );

        assert!(stable_launcher_profile_block_targets(&profile));
        assert!(!stable_launcher_profile_block_targets(&unrelated));
    }

    #[test]
    fn launcher_cleanup_recognizes_only_the_platform_specific_vapor_header() {
        assert!(vapor_managed_launcher_contents(
            "#!/bin/sh\n# Vapor managed launcher\nexec true\n",
            false
        ));
        assert!(!vapor_managed_launcher_contents(
            "#!/bin/sh\n# User launcher\n",
            false
        ));
        assert!(vapor_managed_launcher_contents(
            "@echo off\r\nREM Vapor managed launcher\r\n",
            true
        ));
        assert!(!vapor_managed_launcher_contents(
            "@echo off\r\nREM User launcher\r\n",
            true
        ));
    }

    #[test]
    fn stable_launcher_cleanup_removes_only_the_marked_profile_block() {
        let profile = std::env::temp_dir().join(format!(
            "vapor-uninstall-profile-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let original = format!(
            "# user's first setting\n{PROFILE_BLOCK_START}\ncase \":$PATH:\" in *\":$HOME/.local/bin:\"*) ;; *) export PATH=\"$HOME/.local/bin:$PATH\" ;; esac\n{PROFILE_BLOCK_END}\n# user's last setting\n"
        );
        fs::write(&profile, &original).unwrap();

        assert!(super::remove_stable_launcher_profile_block(&profile).unwrap());
        assert_eq!(
            fs::read_to_string(&profile).unwrap(),
            "# user's first setting\n# user's last setting\n"
        );
        fs::remove_file(profile).unwrap();
    }

    #[test]
    fn stable_launcher_cleanup_removes_only_vapor_owned_launcher_files() {
        let parent = std::env::temp_dir().join(format!(
            "vapor-uninstall-launcher-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&parent).unwrap();
        let launcher = parent.join("vapor");
        fs::write(
            &launcher,
            "#!/bin/sh\n# Vapor managed launcher\nexec true\n",
        )
        .unwrap();
        assert!(super::remove_vapor_managed_launcher(&launcher).unwrap());
        assert!(!launcher.exists());
        fs::write(&launcher, "#!/bin/sh\n# User launcher\n").unwrap();
        assert!(!super::remove_vapor_managed_launcher(&launcher).unwrap());
        assert!(launcher.exists());
        fs::remove_dir_all(parent).unwrap();
    }

    #[test]
    fn legacy_steam_cleanup_targets_vapor_entries_without_touching_packagepack() {
        let product_root = Path::new(r"C:\Program Files (x86)\Steam\steamapps\common\Loo Cast");
        let targets = legacy_steam_vapor_paths(product_root);
        for name in [
            ".vapor",
            "bin",
            "cargo-home",
            "content",
            "docs",
            "examples",
            "metadata",
            "output",
            "resources",
            "rustup",
            "rustup-home",
            "tools",
            "App.vapor.toml",
        ] {
            assert!(targets.contains(&product_root.join(name)), "missing {name}");
        }
        assert!(!targets.contains(&product_root.join("Packagepack.vapor.toml")));
        assert!(!targets.contains(&product_root.join("loo-cast-packagepack.exe")));
        assert!(!targets.contains(&product_root.join("loo-cast-packagepack")));
    }

    #[test]
    fn steam_library_discovery_reads_only_path_values_and_unescapes_windows_paths() {
        let source = r#"
            "libraryfolders"
            {
                "0"
                {
                    "path" "C:\\Program Files (x86)\\Steam"
                    "label" "not a library path"
                }
                "1"
                {
                    "path" "D:\\Games\\Steam Library"
                }
                "2"
                {
                    "apps" "C:\\not-a-library"
                }
            }
        "#;

        assert_eq!(
            parse_steam_library_paths(source),
            vec![
                PathBuf::from(r"C:\Program Files (x86)\Steam"),
                PathBuf::from(r"D:\Games\Steam Library"),
            ]
        );
    }

    #[test]
    fn steam_library_discovery_follows_the_default_install_library_index() {
        let root = std::env::temp_dir().join(format!(
            "vapor-steam-library-test-{}-{}",
            std::process::id(),
            super::now_nonce()
        ));
        let default_root = root.join("Steam");
        std::fs::create_dir_all(default_root.join("steamapps")).expect("create default Steam root");
        std::fs::write(
            default_root.join("steamapps/libraryfolders.vdf"),
            r#"
                "libraryfolders"
                {
                    "0"
                    {
                        "path" "C:\\Steam"
                    }
                    "1"
                    {
                        "path" "D:\\SteamLibrary"
                    }
                }
            "#,
        )
        .expect("write Steam library index");

        let roots = steam_roots_with_libraries(vec![default_root.clone()])
            .expect("resolve Steam library roots");

        assert!(roots.contains(&default_root));
        assert!(roots.contains(&PathBuf::from(r"C:\Steam")));
        assert!(roots.contains(&PathBuf::from(r"D:\SteamLibrary")));
        std::fs::remove_dir_all(root).expect("remove fixture");
    }

    #[test]
    fn full_nuke_removes_a_preflighted_legacy_manifest_file() {
        let root = std::env::temp_dir().join(format!(
            "vapor-full-nuke-file-test-{}-{}",
            std::process::id(),
            super::now_nonce()
        ));
        std::fs::create_dir_all(&root).expect("create disposable root");
        let target = root.join("App.vapor.toml");
        std::fs::write(&target, "legacy manifest").expect("write disposable manifest");

        assert!(remove_preflighted_tree(&target).expect("remove preflighted file"));
        assert!(!target.exists());
        std::fs::remove_dir_all(root).expect("remove disposable root");
    }

    #[cfg(windows)]
    #[test]
    fn deferred_full_nuke_requires_an_explicit_commit_marker() {
        use std::process::Command;

        let root = std::env::temp_dir().join(format!(
            "vapor-full-nuke-test-{}-{}",
            std::process::id(),
            super::now_nonce()
        ));
        let target = root.join("target");
        let plan = root.join("roots.json");
        let script = root.join("cleanup.ps1");
        let commit = root.join("commit");
        let cancel = root.join("cancel");
        std::fs::create_dir_all(&target).expect("create disposable target");
        std::fs::write(target.join("marker"), "test").expect("write disposable marker");
        std::fs::write(&plan, serde_json::to_vec(&[&target]).unwrap()).expect("write plan");
        std::fs::write(&script, deferred_full_nuke_script()).expect("write helper");
        std::fs::write(&cancel, "cancel").expect("write cancel marker");

        let run_helper = |script: &Path, plan: &Path, commit: &Path, cancel: &Path| {
            Command::new("powershell")
                .args([
                    "-NoProfile",
                    "-NonInteractive",
                    "-ExecutionPolicy",
                    "Bypass",
                    "-File",
                ])
                .arg(&script)
                .arg("2147483647")
                .arg(&plan)
                .arg(&commit)
                .arg(&cancel)
                .status()
                .expect("run cleanup helper")
        };

        let status = run_helper(&script, &plan, &commit, &cancel);
        assert!(status.success());
        assert!(target.exists(), "no commit marker must leave data intact");

        std::fs::write(&plan, serde_json::to_vec(&[&target]).unwrap()).expect("rewrite plan");
        std::fs::write(&script, deferred_full_nuke_script()).expect("rewrite helper");
        let _ = std::fs::remove_file(&cancel);
        std::fs::write(&commit, "partial").expect("write malformed commit marker");
        let status = run_helper(&script, &plan, &commit, &cancel);
        assert!(status.success());
        assert!(target.exists(), "a partial marker must leave data intact");

        std::fs::write(&plan, serde_json::to_vec(&[&target]).unwrap()).expect("rewrite plan");
        std::fs::write(&script, deferred_full_nuke_script()).expect("rewrite helper");
        std::fs::write(&commit, "commit").expect("write commit marker");
        let status = run_helper(&script, &plan, &commit, &cancel);
        assert!(status.success());
        assert!(!target.exists(), "commit marker permits the planned delete");
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn erase_all_removes_registered_sources_but_preserves_unrelated_neighbors() {
        let root = std::env::temp_dir().join(format!(
            "vapor-erase-all-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("system clock after epoch")
                .as_nanos()
        ));
        let sources = root.join("sources");
        let repo = sources.join("sample-source");
        let managed_data = root.join("user-data");
        std::fs::create_dir_all(&repo).expect("create source checkout");
        std::fs::create_dir_all(managed_data.join("state")).expect("create managed data child");
        std::fs::write(
            managed_data.join("Workspace.vapor.toml"),
            "schema = 1\n\n[workspace]\n",
        )
        .expect("managed data must not be discovered as a source workspace");
        std::fs::write(
            managed_data.join("state/keep"),
            "preserve during source erase",
        )
        .expect("write managed data marker");
        std::fs::create_dir_all(root.join(".aws")).expect("create unrelated neighbor");
        std::fs::write(
            root.join("Superworkspace.vapor.toml"),
            "schema = 1\n\n[superworkspace]\n",
        )
        .expect("write superworkspace manifest");
        std::fs::write(
            repo.join("Workspace.vapor.toml"),
            "schema = 1\n\n[workspace]\n",
        )
        .expect("mark source checkout");
        std::fs::write(root.join(".aws/credentials"), "preserve me").expect("write unrelated file");

        let (planned_repositories, _, preserved) =
            super::preview_superworkspace_erasure(&root, Some(&managed_data))
                .expect("preview registered sources");
        assert_eq!(
            planned_repositories,
            vec![std::fs::canonicalize(&repo).expect("canonical source checkout")]
        );
        assert!(!preserved.contains(&sources));
        assert!(!preserved.contains(&managed_data));
        assert!(preserved.contains(&root.join(".aws")));

        let (removed, preserved) = erase_registered_superworkspace(&root, Some(&managed_data))
            .expect("erase sources while preserving the separately owned data child");

        assert!(removed);
        assert!(!repo.exists());
        assert!(managed_data.join("state/keep").is_file());
        assert!(preserved.contains(&managed_data));
        assert!(root.join(".aws/credentials").is_file());
        assert!(preserved.contains(&root.join(".aws")));
        assert!(!sources.exists());
        assert!(!root.join("Superworkspace.vapor.toml").exists());
        std::fs::remove_dir_all(root).expect("clean fixture");
    }

    #[test]
    fn canonical_home_supports_separate_data_and_exact_legacy_child() {
        let root = Path::new("/users/example/Vapor");
        let legacy_data = root.join("user-data");
        let separate_data = Path::new("/users/example/.local/share/vapor");
        assert!(is_shared_vapor_home_for(root, root, Some(root)));
        assert!(is_shared_vapor_home_for(root, &legacy_data, Some(root)));
        assert!(is_shared_vapor_home_for(root, separate_data, Some(root)));
        assert!(!is_shared_vapor_home_for(
            &root.join("sources"),
            &legacy_data,
            Some(root)
        ));
        assert!(!is_shared_vapor_home_for(
            root,
            &root.join("other-data"),
            Some(root)
        ));
        assert!(!is_shared_vapor_home_for(
            root,
            root.parent().unwrap(),
            Some(root)
        ));
    }

    #[test]
    fn legacy_vapor_roots_are_scoped_to_the_historical_platform_locations() {
        let linux = super::legacy_vapor_root_candidates(
            false,
            Some(Path::new("relative-data")),
            Some(Path::new("relative-config")),
            Some(Path::new("/home/player")),
            None,
            None,
            None,
        );
        assert_eq!(
            linux,
            vec![
                PathBuf::from("/home/player/.local/share/vapor"),
                PathBuf::from("/home/player/.config/Vapor"),
            ]
        );

        let windows = super::legacy_vapor_root_candidates(
            true,
            None,
            None,
            None,
            Some(Path::new("C:/Users/player/AppData/Local")),
            Some(Path::new("C:/Users/player/AppData/Roaming")),
            Some(Path::new("C:/Users/player")),
        );
        assert_eq!(
            windows,
            vec![
                PathBuf::from("C:/Users/player/AppData/Local/Vapor"),
                PathBuf::from("C:/Users/player/AppData/Roaming/Vapor"),
            ]
        );
    }

    #[test]
    fn full_erase_preview_lists_the_effective_data_root_and_keeps_existing_legacy_roots() {
        let base = std::env::temp_dir().join(format!(
            "vapor-erase-preview-roots-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("system clock after epoch")
                .as_nanos()
        ));
        let effective_root = base.join("override-data");
        let home = base.join("home");
        let legacy_data = home.join(".local/share/vapor");
        let legacy_config = home.join(".config/Vapor");
        std::fs::create_dir_all(&effective_root).expect("create effective override root");
        std::fs::write(
            effective_root.join(vapor_product_layout::VAPOR_ROOT_MARKER_FILE_NAME),
            vapor_product_layout::VAPOR_ROOT_MARKER_CONTENT,
        )
        .expect("mark selected Vapor root");
        std::fs::create_dir_all(&legacy_data).expect("create legacy data root");
        std::fs::create_dir_all(&legacy_config).expect("create legacy config root");
        std::fs::write(legacy_data.join("unrelated.txt"), "preserve me")
            .expect("add unrecognized legacy data");
        std::fs::write(
            legacy_config.join("Vapor-Home.toml"),
            "schema = 1\n\n[vapor]\nid = \"ghf-studios/vapor\"\n",
        )
        .expect("mark verified Vapor home");

        let plan = super::plan_vapor_data_erasure_at(effective_root.clone())
            .expect("preview effective override root");
        assert_eq!(
            plan.user_data_root,
            std::fs::canonicalize(&effective_root).expect("canonical effective root")
        );

        let legacy_candidates = super::legacy_vapor_root_candidates(
            false,
            Some(Path::new("relative-xdg-data")),
            Some(Path::new("relative-xdg-config")),
            Some(&home),
            None,
            None,
            None,
        );
        let (existing_legacy, preserved_legacy) =
            super::classify_legacy_vapor_roots_from(&effective_root, &legacy_candidates)
                .expect("classify roots from the historical Linux layout");
        assert_eq!(
            existing_legacy,
            vec![std::fs::canonicalize(&legacy_config).expect("canonical marked legacy root")]
        );
        assert_eq!(
            preserved_legacy,
            vec![std::fs::canonicalize(&legacy_data).expect("canonical unmarked legacy root")]
        );
        let _ = std::fs::remove_dir_all(base);
    }

    #[test]
    fn erase_plan_revalidation_uses_the_root_shown_in_the_preview() {
        let root = std::env::temp_dir().join(format!(
            "vapor-erase-reviewed-root-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("system clock after epoch")
                .as_nanos()
        ));
        std::fs::create_dir_all(&root).expect("create explicit root");
        std::fs::write(
            root.join(vapor_product_layout::VAPOR_ROOT_MARKER_FILE_NAME),
            vapor_product_layout::VAPOR_ROOT_MARKER_CONTENT,
        )
        .expect("mark selected Vapor root");
        let preview =
            super::plan_vapor_data_erasure_at(root.clone()).expect("preview explicit root");

        let confirmed = super::revalidate_vapor_data_erasure_plan(&preview)
            .expect("confirmation rechecks the reviewed root");

        assert_eq!(confirmed, preview);
        std::fs::remove_dir_all(root).expect("clean fixture");
    }

    #[test]
    fn full_erase_plan_rejects_an_unmarked_directory() {
        let root = std::env::temp_dir().join(format!(
            "vapor-erase-unowned-root-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("system clock after epoch")
                .as_nanos()
        ));
        std::fs::create_dir_all(&root).expect("create unrelated directory");
        let protected = root.join("keep.txt");
        std::fs::write(&protected, "not Vapor data").expect("create unrelated data");

        assert!(matches!(
            super::plan_vapor_data_erasure_for_root(&root),
            Err(super::UninstallError::UnsafePurgeRoot { .. })
        ));
        assert_eq!(
            std::fs::read_to_string(&protected).unwrap(),
            "not Vapor data"
        );

        std::fs::remove_dir_all(root).expect("clean fixture");
    }

    #[cfg(unix)]
    #[test]
    fn destructive_preflight_refuses_a_symlink_root_without_following_it() {
        let base = std::env::temp_dir().join(format!(
            "vapor-erase-symlink-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("system clock after epoch")
                .as_nanos()
        ));
        let target = base.join("target");
        let link = base.join("registered-root");
        std::fs::create_dir_all(&target).expect("create target");
        std::fs::write(target.join("keep"), "data").expect("create protected data");
        std::os::unix::fs::symlink(&target, &link).expect("create root symlink");

        assert!(matches!(
            preflight_owned_tree(&link, &[]),
            Err(super::UninstallError::UnsafePurgeRoot { .. })
        ));
        assert!(target.join("keep").is_file());
        std::fs::remove_dir_all(base).expect("clean fixture");
    }
}
