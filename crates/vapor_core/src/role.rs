//! Vapor installed-role model.
//!
//! A Vapor Role describes the kinds of work for which the local Vapor
//! Installation is equipped.
//!
//! Role is deliberately distinct from external authorization and from USF
//! Capabilities.

use crate::{DeveloperEnvironment, DeveloperEnvironmentError, VaporInstallation};
use serde::{Deserialize, Serialize};
use std::fmt;
use std::fs;
use std::io;
use std::path::PathBuf;
use std::str::FromStr;

const ROLE_STATE_SCHEMA: u32 = 2;
const ROLE_STATE_FILE_NAME: &str = "role.toml";

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum VaporRole {
    Player,
    Developer,
}

impl VaporRole {
    /// Whether this role promises the complete locally managed authoring and
    /// development toolset is installed.
    ///
    /// Keep this policy centralized so promotion, diagnosis, and repair cannot
    /// disagree about which roles own developer tools.
    pub const fn requires_developer_environment(self) -> bool {
        matches!(self, Self::Developer)
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Player => "player",
            Self::Developer => "developer",
        }
    }

    pub const fn display_name(self) -> &'static str {
        match self {
            Self::Player => "Player",
            Self::Developer => "Developer",
        }
    }
}

impl fmt::Display for VaporRole {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.display_name())
    }
}

impl FromStr for VaporRole {
    type Err = ParseVaporRoleError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "player" => Ok(Self::Player),
            "developer" => Ok(Self::Developer),

            _ => Err(ParseVaporRoleError {
                value: value.to_owned(),
            }),
        }
    }
}

#[derive(Debug, Clone)]
pub struct RoleStatus {
    pub installed_role: VaporRole,
    pub state_path: PathBuf,
}

#[derive(Debug, Clone)]
pub struct RoleTransitionReport {
    pub previous_role: VaporRole,
    pub installed_role: VaporRole,
    pub developer_environment_changed: bool,
}

pub fn role_status(installation: &VaporInstallation) -> Result<RoleStatus, RoleError> {
    Ok(RoleStatus {
        installed_role: installed_role(installation)?,
        state_path: role_state_path(installation)?,
    })
}

pub fn installed_role(installation: &VaporInstallation) -> Result<VaporRole, RoleError> {
    let path = installation
        .ensure_state_root()
        .map_err(RoleError::Installation)?
        .join(ROLE_STATE_FILE_NAME);

    if !path.exists() {
        return Ok(VaporRole::Player);
    }

    let source = fs::read_to_string(&path).map_err(|source| RoleError::Io {
        path: path.clone(),
        source,
    })?;

    let state: PersistedRoleState = toml::from_str(&source).map_err(|error| RoleError::State {
        path: path.clone(),
        message: error.to_string(),
    })?;

    decode_persisted_role(state).map_err(|error| match error {
        PersistedRoleError::UnsupportedSchema(found) => RoleError::UnsupportedSchema {
            path,
            found,
            supported: ROLE_STATE_SCHEMA,
        },
        PersistedRoleError::UnknownRole { schema, role } => RoleError::State {
            path,
            message: format!("unknown role `{role}` in schema {schema}"),
        },
    })
}

/// Read a persisted role for the legacy-state migration path. Migration uses
/// the same schema interpretation as normal role loading so equivalent old
/// and new records can be reconciled without weakening byte-level conflict
/// handling for other state files.
pub(crate) fn read_persisted_role(path: &std::path::Path) -> Result<VaporRole, String> {
    let source = fs::read_to_string(path).map_err(|error| error.to_string())?;
    let state: PersistedRoleState = toml::from_str(&source).map_err(|error| error.to_string())?;
    decode_persisted_role(state).map_err(|error| error.to_string())
}

fn decode_persisted_role(state: PersistedRoleState) -> Result<VaporRole, PersistedRoleError> {
    match state.schema {
        ROLE_STATE_SCHEMA => match state.role.as_str() {
            "player" => Ok(VaporRole::Player),
            "developer" => Ok(VaporRole::Developer),
            _ => Err(PersistedRoleError::UnknownRole {
                schema: state.schema,
                role: state.role,
            }),
        },
        // Schema 1's three creator roles all owned the complete toolchain;
        // schema 2 consolidates them into the single Developer role.
        1 => match state.role.as_str() {
            "player" => Ok(VaporRole::Player),
            "composer" | "content-developer" | "ecosystem-developer" => Ok(VaporRole::Developer),
            _ => Err(PersistedRoleError::UnknownRole {
                schema: state.schema,
                role: state.role,
            }),
        },
        found => Err(PersistedRoleError::UnsupportedSchema(found)),
    }
}

/// Promote the active Vapor Installation.
///
/// Player and Developer are the only locally attainable setup roles.
///
/// External authorization is evaluated separately when a particular operation
/// targets a protected official resource.
///
/// Developer promotion reconciles tools against the selected Vapor Installation.
/// Source workspaces may provide the toolchain pin during local development,
/// while installed releases use their packaged pin metadata.
pub fn promote_role(
    installation: &VaporInstallation,
    target: VaporRole,
) -> Result<RoleTransitionReport, RoleError> {
    promote_role_inner(installation, target, None)
}

/// Promote the active installation while publishing developer-tool setup to
/// the operation stream consumed by Studio, IDE, Launcher and CLI.
pub fn promote_role_with_context(
    installation: &VaporInstallation,
    target: VaporRole,
    context: &crate::OperationContext,
) -> Result<RoleTransitionReport, RoleError> {
    promote_role_inner(installation, target, Some(context))
}

/// Reconcile the complete Developer environment and persist the Developer
/// role only after every required capability is ready. Unlike
/// [`promote_role`], this operation is idempotent and repairs an installation
/// that is already marked Developer.
pub fn ensure_developer_role(
    installation: &VaporInstallation,
) -> Result<RoleTransitionReport, RoleError> {
    ensure_developer_role_with(installation, || {
        let mut environment = DeveloperEnvironment::discover_for_installation(installation)
            .map_err(RoleError::DeveloperEnvironment)?;
        environment
            .reconcile()
            .map_err(RoleError::DeveloperEnvironment)
    })
}

/// Reconcile the complete Developer environment while reporting progress to
/// the owning operation, then persist Developer only after readiness succeeds.
pub fn ensure_developer_role_with_context(
    installation: &VaporInstallation,
    context: &crate::OperationContext,
) -> Result<RoleTransitionReport, RoleError> {
    ensure_developer_role_with(installation, || {
        let mut environment = DeveloperEnvironment::discover_for_installation(installation)
            .map_err(RoleError::DeveloperEnvironment)?;
        environment
            .reconcile_with_context(context)
            .map_err(RoleError::DeveloperEnvironment)
    })
}

fn ensure_developer_role_with(
    installation: &VaporInstallation,
    reconcile: impl FnOnce() -> Result<crate::DeveloperEnvironmentRepair, RoleError>,
) -> Result<RoleTransitionReport, RoleError> {
    let current = installed_role(installation)?;
    // Keep the persisted role truthful while repair is in progress. If setup
    // fails, the installation remains a usable Player instead of claiming a
    // Developer toolset that may be only partially present.
    persist_role(installation, VaporRole::Player)?;
    let repair = reconcile()?;
    if !repair.status.is_ready() {
        return Err(RoleError::DeveloperEnvironmentIncomplete);
    }
    persist_role(installation, VaporRole::Developer)?;

    Ok(RoleTransitionReport {
        previous_role: current,
        installed_role: VaporRole::Developer,
        developer_environment_changed: repair.changed(),
    })
}

/// Ensure the installation is marked Player. This is safe to retry and is
/// used before Developer tool teardown so a failed teardown leaves a usable,
/// accurately labeled Player installation.
pub fn ensure_player_role(
    installation: &VaporInstallation,
) -> Result<RoleTransitionReport, RoleError> {
    let current = installed_role(installation)?;
    persist_role(installation, VaporRole::Player)?;

    Ok(RoleTransitionReport {
        previous_role: current,
        installed_role: VaporRole::Player,
        developer_environment_changed: false,
    })
}

fn promote_role_inner(
    installation: &VaporInstallation,
    target: VaporRole,
    context: Option<&crate::OperationContext>,
) -> Result<RoleTransitionReport, RoleError> {
    let current = installed_role(installation)?;

    if target <= current {
        return Err(RoleError::InvalidPromotion {
            current,
            requested: target,
        });
    }

    let mut developer_environment_changed = false;

    if target.requires_developer_environment() {
        let mut environment = DeveloperEnvironment::discover_for_installation(installation)
            .map_err(RoleError::DeveloperEnvironment)?;
        let report = match context {
            Some(context) => environment.reconcile_with_context(context),
            None => environment.reconcile(),
        }
        .map_err(RoleError::DeveloperEnvironment)?;
        developer_environment_changed = report.changed();
    }

    persist_role(installation, target)?;

    Ok(RoleTransitionReport {
        previous_role: current,
        installed_role: target,
        developer_environment_changed,
    })
}

/// Lower the locally installed Vapor Role.
///
/// This operation is intentionally non-destructive. It changes installed Role
/// state but does not remove toolchains, caches, or authored source.
///
/// Explicit capability cleanup belongs to a later Installer operation.
pub fn demote_role(
    installation: &VaporInstallation,
    target: VaporRole,
) -> Result<RoleTransitionReport, RoleError> {
    let current = installed_role(installation)?;

    if target >= current {
        return Err(RoleError::InvalidDemotion {
            current,
            requested: target,
        });
    }

    persist_role(installation, target)?;

    Ok(RoleTransitionReport {
        previous_role: current,
        installed_role: target,
        developer_environment_changed: false,
    })
}

fn persist_role(installation: &VaporInstallation, role: VaporRole) -> Result<(), RoleError> {
    let state_root = installation
        .ensure_state_root()
        .map_err(RoleError::Installation)?;

    let path = state_root.join(ROLE_STATE_FILE_NAME);

    let state = PersistedRoleState {
        schema: ROLE_STATE_SCHEMA,
        role: role.as_str().to_owned(),
    };

    let source = toml::to_string_pretty(&state).map_err(|error| RoleError::State {
        path: path.clone(),
        message: error.to_string(),
    })?;

    fs::write(&path, source).map_err(|source| RoleError::Io { path, source })
}

fn role_state_path(installation: &VaporInstallation) -> Result<PathBuf, RoleError> {
    installation
        .state_root()
        .map(|root| root.join(ROLE_STATE_FILE_NAME))
        .map_err(RoleError::Installation)
}

#[derive(Debug, Serialize, Deserialize)]
struct PersistedRoleState {
    schema: u32,
    role: String,
}

#[derive(Debug)]
enum PersistedRoleError {
    UnknownRole { schema: u32, role: String },
    UnsupportedSchema(u32),
}

impl fmt::Display for PersistedRoleError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnknownRole { schema, role } => {
                write!(formatter, "unknown role `{role}` in schema {schema}")
            }
            Self::UnsupportedSchema(found) => {
                write!(
                    formatter,
                    "unsupported schema {found}; supported schema is {ROLE_STATE_SCHEMA}"
                )
            }
        }
    }
}

#[derive(Debug, Clone)]
pub struct ParseVaporRoleError {
    value: String,
}

impl fmt::Display for ParseVaporRoleError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "unknown Vapor role `{}`; expected player or developer",
            self.value
        )
    }
}

impl std::error::Error for ParseVaporRoleError {}

#[derive(Debug)]
pub enum RoleError {
    Installation(crate::InstallationError),

    DeveloperEnvironment(DeveloperEnvironmentError),

    DeveloperEnvironmentIncomplete,

    Io {
        path: PathBuf,
        source: io::Error,
    },

    State {
        path: PathBuf,
        message: String,
    },

    UnsupportedSchema {
        path: PathBuf,
        found: u32,
        supported: u32,
    },

    InvalidPromotion {
        current: VaporRole,
        requested: VaporRole,
    },

    InvalidDemotion {
        current: VaporRole,
        requested: VaporRole,
    },
}

impl fmt::Display for RoleError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Installation(error) => error.fmt(formatter),

            Self::DeveloperEnvironment(error) => error.fmt(formatter),

            Self::DeveloperEnvironmentIncomplete => formatter.write_str(
                "Vapor Developer setup did not produce a complete ready toolset; the installed role was not changed",
            ),

            Self::Io { path, source } => {
                write!(
                    formatter,
                    "failed to access Vapor role state `{}`: {source}",
                    path.display()
                )
            }

            Self::State { path, message } => {
                write!(
                    formatter,
                    "invalid Vapor role state `{}`: {message}",
                    path.display()
                )
            }

            Self::UnsupportedSchema {
                path,
                found,
                supported,
            } => {
                write!(
                    formatter,
                    "unsupported Vapor role-state schema {found} in `{}`; this Vapor supports schema {supported}",
                    path.display()
                )
            }

            Self::InvalidPromotion { current, requested } => {
                write!(
                    formatter,
                    "cannot promote from {current} to {requested}; promotion must move to a higher role"
                )
            }

            Self::InvalidDemotion { current, requested } => {
                write!(
                    formatter,
                    "cannot demote from {current} to {requested}; demotion must move to a lower role"
                )
            }
        }
    }
}

impl std::error::Error for RoleError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Installation(error) => Some(error),
            Self::DeveloperEnvironment(error) => Some(error),
            Self::Io { source, .. } => Some(source),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        RoleError, VaporRole, ensure_developer_role_with, ensure_player_role, installed_role,
        promote_role,
    };
    use crate::VaporInstallation;

    #[test]
    fn developer_environment_is_owned_by_the_developer_role() {
        assert!(!VaporRole::Player.requires_developer_environment());
        assert!(VaporRole::Developer.requires_developer_environment());
    }

    fn installation() -> (tempfile::TempDir, VaporInstallation) {
        let root = tempfile::tempdir().expect("temporary Vapor home");
        let installation = VaporInstallation::initialize_home(root.path())
            .expect("initialize Vapor home")
            .with_test_user_data_root(root.path().join("vapor-user-data"));
        (root, installation)
    }

    #[test]
    fn developer_install_persists_role_only_after_successful_reconciliation() {
        let (_root, installation) = installation();
        let result = ensure_developer_role_with(&installation, || {
            Err(RoleError::State {
                path: installation.root.clone(),
                message: "test reconciliation failure".to_owned(),
            })
        });

        assert!(result.is_err());
        assert_eq!(installed_role(&installation).unwrap(), VaporRole::Player);
    }

    #[test]
    fn developer_install_does_not_persist_role_when_reconciliation_is_incomplete() {
        let (_root, installation) = installation();
        super::persist_role(&installation, VaporRole::Developer).unwrap();
        let result = ensure_developer_role_with(&installation, || Ok(repair(false, false)));

        assert!(matches!(
            result,
            Err(RoleError::DeveloperEnvironmentIncomplete)
        ));
        assert_eq!(installed_role(&installation).unwrap(), VaporRole::Player);
    }

    #[test]
    fn developer_install_repairs_an_existing_developer_role() {
        let (_root, installation) = installation();
        super::persist_role(&installation, VaporRole::Developer).unwrap();
        let mut reconciliations = 0;

        let report = ensure_developer_role_with(&installation, || {
            reconciliations += 1;
            Ok(repair(true, true))
        })
        .unwrap();

        assert_eq!(reconciliations, 1);
        assert_eq!(report.previous_role, VaporRole::Developer);
        assert_eq!(report.installed_role, VaporRole::Developer);
        assert!(report.developer_environment_changed);
        assert_eq!(installed_role(&installation).unwrap(), VaporRole::Developer);
    }

    #[test]
    fn developer_install_persists_role_after_successful_reconciliation() {
        let (_root, installation) = installation();
        let report = ensure_developer_role_with(&installation, || Ok(repair(false, true))).unwrap();

        assert_eq!(report.previous_role, VaporRole::Player);
        assert_eq!(report.installed_role, VaporRole::Developer);
        assert_eq!(installed_role(&installation).unwrap(), VaporRole::Developer);
    }

    #[test]
    fn player_install_is_idempotent_and_demotes_developer_before_teardown() {
        let (_root, installation) = installation();
        let first = ensure_player_role(&installation).unwrap();
        assert_eq!(first.previous_role, VaporRole::Player);
        assert_eq!(first.installed_role, VaporRole::Player);

        super::persist_role(&installation, VaporRole::Developer).unwrap();
        let demoted = ensure_player_role(&installation).unwrap();
        assert_eq!(demoted.previous_role, VaporRole::Developer);
        assert_eq!(demoted.installed_role, VaporRole::Player);
        assert_eq!(installed_role(&installation).unwrap(), VaporRole::Player);

        let retry = ensure_player_role(&installation).unwrap();
        assert_eq!(retry.previous_role, VaporRole::Player);
        assert_eq!(retry.installed_role, VaporRole::Player);
    }

    #[test]
    fn strict_promote_still_rejects_an_already_developer_role() {
        let (_root, installation) = installation();
        super::persist_role(&installation, VaporRole::Developer).unwrap();

        assert!(matches!(
            promote_role(&installation, VaporRole::Developer),
            Err(RoleError::InvalidPromotion { .. })
        ));
    }

    fn repair(changed: bool, ready: bool) -> crate::DeveloperEnvironmentRepair {
        crate::DeveloperEnvironmentRepair {
            git_installed: changed,
            steamcmd_installed: false,
            rust_installed: false,
            rust_analyzer_installed: false,
            linux_gnu_target_installed: false,
            linux_gnu_linker_installed: false,
            windows_gnu_target_installed: false,
            windows_gnu_linker_installed: false,
            tracy_profiler_installed: false,
            tracy_analysis_installed: false,
            status: crate::DeveloperEnvironmentStatus {
                git_installed: ready,
                git_error: None,
                steamcmd_installed: ready,
                rust_installed: ready,
                rust_analyzer_installed: ready,
                linux_gnu_target_installed: ready,
                linux_gnu_linker_installed: ready,
                windows_gnu_target_installed: ready,
                windows_gnu_linker_installed: ready,
                tracy_profiler_installed: ready,
                tracy_analysis_installed: ready,
            },
        }
    }
}
