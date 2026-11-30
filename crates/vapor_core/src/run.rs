//! Vapor Run Configurations and local Development Sessions.

use crate::{
    InstallationError, ManagedToolchain, RunConfiguration, RunConfigurationError, ToolchainError,
    VaporInstallation, VaporProject, VaporWorkspace, WorkspaceError, development_target_dir,
    managed_process,
};
use crate::{OperationContext, OperationOutput, OperationOutputStream, OperationPhase};
use serde::{Deserialize, Serialize};
use std::fmt;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::ExitStatus;
use vapor_telemetry::{
    TELEMETRY_ADDR_ENV, TELEMETRY_SESSION_ENV, TelemetryBroker, TelemetryPayload,
};

const SESSION_ROOT: &str = "development/sessions";
const ACTIVE_SESSION_FILE: &str = "active.json";
const SESSION_FILE: &str = "session.json";
const EVENTS_FILE: &str = "events.ndjson";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ActiveDevelopmentSession {
    pub schema: u32,
    pub id: String,
    pub configuration: String,
    pub workspace: PathBuf,
    pub started_unix_ms: u64,
    pub address: String,
    pub process_id: Option<u32>,
    pub state: String,

    /// True only when the caller explicitly selected Vapor's profiling workflow.
    #[serde(default)]
    pub profiling: bool,
}

struct DevelopmentSession {
    info: ActiveDevelopmentSession,
    session_path: PathBuf,
    active_path: PathBuf,
    broker: TelemetryBroker,
}

impl DevelopmentSession {
    fn start(
        toolchain: &ManagedToolchain,
        workspace: &VaporWorkspace,
        configuration: &str,
        profiling: bool,
    ) -> Result<Self, DevelopmentRunError> {
        let root = toolchain.data_root.join(SESSION_ROOT);
        fs::create_dir_all(&root).map_err(|source| DevelopmentRunError::Io {
            path: root.clone(),
            source,
        })?;

        let started_unix_ms = vapor_telemetry::unix_time_ms();
        let id = format!("{started_unix_ms}-{}", std::process::id());
        let session_root = root.join(&id);
        fs::create_dir_all(&session_root).map_err(|source| DevelopmentRunError::Io {
            path: session_root.clone(),
            source,
        })?;

        let broker = TelemetryBroker::start(session_root.join(EVENTS_FILE))
            .map_err(DevelopmentRunError::Telemetry)?;
        let info = ActiveDevelopmentSession {
            schema: 1,
            id,
            configuration: configuration.to_owned(),
            workspace: workspace.root.clone(),
            started_unix_ms,
            address: broker.address().to_string(),
            process_id: None,
            state: "starting".to_owned(),
            profiling,
        };
        let session_path = session_root.join(SESSION_FILE);
        let active_path = root.join(ACTIVE_SESSION_FILE);

        write_json(&session_path, &info)?;
        write_json(&active_path, &info)?;
        broker.publisher().payload(
            "vapor",
            TelemetryPayload::Lifecycle {
                state: "starting".to_owned(),
                detail: Some(configuration.to_owned()),
            },
        );

        Ok(Self {
            info,
            session_path,
            active_path,
            broker,
        })
    }

    fn mark_running(&mut self, process_id: u32) -> Result<(), DevelopmentRunError> {
        self.info.process_id = Some(process_id);
        self.info.state = "running".to_owned();
        write_json(&self.session_path, &self.info)?;
        write_json(&self.active_path, &self.info)?;
        self.broker.publisher().payload(
            "vapor",
            TelemetryPayload::Lifecycle {
                state: "running".to_owned(),
                detail: Some(process_id.to_string()),
            },
        );
        Ok(())
    }

    fn finish(mut self, success: bool) -> Result<(), DevelopmentRunError> {
        self.info.state = if success { "finished" } else { "failed" }.to_owned();
        write_json(&self.session_path, &self.info)?;
        self.broker.publisher().payload(
            "vapor",
            TelemetryPayload::Lifecycle {
                state: self.info.state.clone(),
                detail: None,
            },
        );

        if let Ok(source) = fs::read_to_string(&self.active_path)
            && let Ok(active) = serde_json::from_str::<ActiveDevelopmentSession>(&source)
            && active.id == self.info.id
        {
            let _ = fs::remove_file(&self.active_path);
        }

        Ok(())
    }
}

pub fn active_development_session() -> Result<Option<ActiveDevelopmentSession>, DevelopmentRunError>
{
    let installation = VaporInstallation::discover().map_err(DevelopmentRunError::Installation)?;
    let path = installation
        .user_data_root()
        .join(SESSION_ROOT)
        .join(ACTIVE_SESSION_FILE);

    let source = match fs::read_to_string(&path) {
        Ok(source) => source,
        Err(source) if source.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(source) => {
            return Err(DevelopmentRunError::Io { path, source });
        }
    };

    serde_json::from_str(&source)
        .map(Some)
        .map_err(|source| DevelopmentRunError::SessionMetadata { path, source })
}

/// Persistent Development Session history, newest first.
pub fn development_sessions() -> Result<Vec<ActiveDevelopmentSession>, DevelopmentRunError> {
    let installation = VaporInstallation::discover().map_err(DevelopmentRunError::Installation)?;
    let root = installation.user_data_root().join(SESSION_ROOT);

    let entries = match fs::read_dir(&root) {
        Ok(entries) => entries,
        Err(source) if source.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(source) => return Err(DevelopmentRunError::Io { path: root, source }),
    };

    let mut sessions = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path().join(SESSION_FILE);
        if !path.is_file() {
            continue;
        }
        let Ok(source) = fs::read_to_string(&path) else {
            continue;
        };
        if let Ok(session) = serde_json::from_str::<ActiveDevelopmentSession>(&source) {
            sessions.push(session);
        }
    }

    sessions.sort_by_key(|session| std::cmp::Reverse(session.started_unix_ms));
    Ok(sessions)
}

pub fn run_workspace_configuration(
    workspace: &VaporWorkspace,
    name: &str,
) -> Result<(), DevelopmentRunError> {
    run_workspace_configuration_with_profile_hint(workspace, name, false)
}

/// Run a configuration while annotating whether it was selected through
/// Vapor's explicit profiling workflow. This metadata path never resolves,
/// builds or launches Tracy.
pub fn run_workspace_configuration_with_profile_hint(
    workspace: &VaporWorkspace,
    name: &str,
    profiling: bool,
) -> Result<(), DevelopmentRunError> {
    run_workspace_configuration_with_callbacks(
        workspace,
        name,
        profiling,
        || false,
        write_run_output,
    )
}

/// Run a workspace configuration through a shared service operation context.
/// Output is forwarded to every connected frontend, and cancellation stops the
/// complete Cargo process tree.
pub fn run_workspace_configuration_with_context(
    workspace: &VaporWorkspace,
    name: &str,
    profiling: bool,
    context: &OperationContext,
) -> Result<(), DevelopmentRunError> {
    context.set_phase(OperationPhase::Running);
    run_workspace_configuration_with_callbacks(
        workspace,
        name,
        profiling,
        || context.is_cancelled(),
        |stream, text| {
            context.report_output(OperationOutput {
                stream,
                level: crate::ConsoleLevel::Info,
                process: None,
                diagnostic: None,
                raw_payload: None,
                text: text.to_owned(),
            });
        },
    )
}

fn run_workspace_configuration_with_callbacks(
    workspace: &VaporWorkspace,
    name: &str,
    profiling: bool,
    mut is_cancelled: impl FnMut() -> bool,
    mut report_output: impl FnMut(OperationOutputStream, &str),
) -> Result<(), DevelopmentRunError> {
    let configuration = workspace
        .run_configuration(name)
        .map_err(DevelopmentRunError::Configuration)?;
    let profile = configuration.profile.as_deref().unwrap_or("dev");
    match profile {
        "dev" => {}
        "release" => crate::distribution::require_distribution_job("release-profile runs")
            .map_err(DevelopmentRunError::Process)?,
        other => {
            return Err(DevelopmentRunError::UnsupportedProfile {
                configuration: configuration.name.clone(),
                profile: other.to_owned(),
            });
        }
    }
    if let Some(variable) = configuration
        .environment
        .keys()
        .find(|name| crate::toolchain::is_managed_build_environment_variable(name))
    {
        return Err(DevelopmentRunError::ManagedEnvironmentOverride {
            configuration: configuration.name.clone(),
            variable: variable.clone(),
        });
    }
    let project = select_project(workspace, &configuration)?;
    let toolchain =
        ManagedToolchain::for_workspace(workspace).map_err(DevelopmentRunError::Toolchain)?;
    let _cache_lock = crate::cargo::lock_cargo_workspace(
        &toolchain.data_root,
        toolchain.host_triple,
        &project.cargo_target_id,
    )
    .map_err(|source| DevelopmentRunError::Io {
        path: toolchain.data_root.join("cache/build-locks"),
        source,
    })?;

    let mut command = toolchain
        .cargo_command()
        .map_err(DevelopmentRunError::Toolchain)?;
    crate::cross_target_toolchain::configure_runtime_target_linker_env(
        &mut command,
        &toolchain.data_root,
        toolchain.build_target,
    )
    .map_err(|error| DevelopmentRunError::Process(error.to_string()))?;
    command
        .arg("run")
        .arg("--target")
        .arg(toolchain.build_target)
        .args(["--manifest-path", "Cargo.toml"])
        .env(
            "CARGO_TARGET_DIR",
            development_target_dir(&toolchain, project),
        )
        .current_dir(&project.root)
        .envs(&configuration.environment);

    if let Some(package) = &configuration.package {
        command.args(["--package", package]);
    }
    if let Some(binary) = &configuration.binary {
        command.args(["--bin", binary]);
    }
    command.args(["--profile", profile]);
    if !configuration.features.is_empty() {
        command
            .arg("--features")
            .arg(configuration.features.join(","));
    }
    if !configuration.arguments.is_empty() {
        command.arg("--").args(&configuration.arguments);
    }

    let mut session = configuration
        .telemetry
        .then(|| DevelopmentSession::start(&toolchain, workspace, name, profiling))
        .transpose()?;
    let publisher = session.as_ref().map(|session| session.broker.publisher());
    if let Some(session) = session.as_ref() {
        command
            .env(TELEMETRY_ADDR_ENV, &session.info.address)
            .env(TELEMETRY_SESSION_ENV, &session.info.id);
        report_output(
            OperationOutputStream::Stderr,
            &format!(
                "Development Session {} · telemetry {} · {}",
                session.info.id,
                session.info.address,
                if profiling {
                    "profiling run · open `vapor profile` and Tracy when wanted"
                } else {
                    "telemetry run · open `vapor profile` to observe"
                },
            ),
        );
    }

    let mut session_start_error = None;
    let result = managed_process::run_cancellable_with_started(
        &mut command,
        &mut is_cancelled,
        |process_id| {
            if let Some(session) = session.as_mut()
                && let Err(error) = session.mark_running(process_id)
            {
                let message = error.to_string();
                session_start_error = Some(error);
                return Err(message);
            }
            Ok(())
        },
        |stream, text| {
            report_output(stream, text);
            if let Some(publisher) = publisher.as_ref() {
                publisher.payload(
                    "process",
                    TelemetryPayload::Log {
                        stream: match stream {
                            OperationOutputStream::Stdout => "stdout",
                            OperationOutputStream::Stderr => "stderr",
                        }
                        .to_owned(),
                        message: text.to_owned(),
                        level: None,
                        target: None,
                        fields: Vec::new(),
                    },
                );
            }
        },
    );
    if let Some(error) = session_start_error {
        if let Some(session) = session {
            let _ = session.finish(false);
        }
        return Err(error);
    }
    let status = match result {
        Ok(status) => status,
        Err(_) if is_cancelled() => {
            if let Some(session) = session {
                let _ = session.finish(false);
            }
            return Err(DevelopmentRunError::Cancelled {
                configuration: name.to_owned(),
            });
        }
        Err(error) => {
            if let Some(session) = session {
                let _ = session.finish(false);
            }
            return Err(DevelopmentRunError::Process(error));
        }
    };
    if let Some(session) = session {
        session.finish(status.success())?;
    }
    cargo_result(name, status)
}

fn select_project<'a>(
    workspace: &'a VaporWorkspace,
    configuration: &RunConfiguration,
) -> Result<&'a VaporProject, DevelopmentRunError> {
    if let Some(project) = configuration.project.as_deref() {
        return workspace
            .project(project)
            .ok_or_else(|| DevelopmentRunError::UnknownProject {
                configuration: configuration.name.clone(),
                project: project.to_owned(),
            });
    }

    match workspace.projects.as_slice() {
        [project] => Ok(project),
        projects => Err(DevelopmentRunError::AmbiguousProject {
            configuration: configuration.name.clone(),
            projects: projects
                .iter()
                .map(|project| project.name.clone())
                .collect(),
        }),
    }
}

fn write_run_output(stream: OperationOutputStream, text: &str) {
    match stream {
        OperationOutputStream::Stdout => {
            let _ = writeln!(io::stdout().lock(), "{text}");
        }
        OperationOutputStream::Stderr => {
            let _ = writeln!(io::stderr().lock(), "{text}");
        }
    }
}

fn cargo_result(name: &str, status: ExitStatus) -> Result<(), DevelopmentRunError> {
    if status.success() {
        Ok(())
    } else {
        Err(DevelopmentRunError::CargoFailed {
            configuration: name.to_owned(),
            status,
        })
    }
}

fn write_json(path: &Path, value: &impl Serialize) -> Result<(), DevelopmentRunError> {
    let source = serde_json::to_vec_pretty(value).map_err(DevelopmentRunError::SerializeSession)?;
    fs::write(path, source).map_err(|source| DevelopmentRunError::Io {
        path: path.to_path_buf(),
        source,
    })
}

#[derive(Debug)]
pub enum DevelopmentRunError {
    Workspace(WorkspaceError),
    Configuration(RunConfigurationError),
    Toolchain(ToolchainError),
    Installation(InstallationError),
    UnsupportedProfile {
        configuration: String,
        profile: String,
    },
    ManagedEnvironmentOverride {
        configuration: String,
        variable: String,
    },
    UnknownProject {
        configuration: String,
        project: String,
    },
    AmbiguousProject {
        configuration: String,
        projects: Vec<String>,
    },
    CargoStart {
        configuration: String,
        source: io::Error,
    },
    CargoFailed {
        configuration: String,
        status: ExitStatus,
    },
    Cancelled {
        configuration: String,
    },
    Process(String),
    Telemetry(io::Error),
    Io {
        path: PathBuf,
        source: io::Error,
    },
    SerializeSession(serde_json::Error),
    SessionMetadata {
        path: PathBuf,
        source: serde_json::Error,
    },
}

impl fmt::Display for DevelopmentRunError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Workspace(error) => error.fmt(formatter),
            Self::Configuration(error) => error.fmt(formatter),
            Self::Toolchain(error) => error.fmt(formatter),
            Self::Installation(error) => error.fmt(formatter),
            Self::UnsupportedProfile {
                configuration,
                profile,
            } => write!(
                formatter,
                "Run Configuration `{configuration}` selects unsupported Cargo profile `{profile}`; Vapor permits `dev` locally, `test` for tests, and `release` only in distribution CI"
            ),
            Self::ManagedEnvironmentOverride {
                configuration,
                variable,
            } => write!(
                formatter,
                "Run Configuration `{configuration}` cannot override Vapor-managed build variable `{variable}`"
            ),
            Self::UnknownProject {
                configuration,
                project,
            } => write!(
                formatter,
                "Run Configuration `{configuration}` selects unknown Vapor Project `{project}`"
            ),
            Self::AmbiguousProject {
                configuration,
                projects,
            } => write!(
                formatter,
                "Run Configuration `{configuration}` must select a Vapor Project; available Projects: {}",
                projects.join(", ")
            ),
            Self::CargoStart {
                configuration,
                source,
            } => write!(
                formatter,
                "failed to start Run Configuration `{configuration}`: {source}"
            ),
            Self::CargoFailed {
                configuration,
                status,
            } => write!(
                formatter,
                "Run Configuration `{configuration}` exited with {status}"
            ),
            Self::Cancelled { configuration } => {
                write!(
                    formatter,
                    "Run Configuration `{configuration}` was cancelled"
                )
            }
            Self::Process(error) => formatter.write_str(error),
            Self::Telemetry(error) => {
                write!(formatter, "failed to start telemetry broker: {error}")
            }
            Self::Io { path, source } => {
                write!(formatter, "failed to access `{}`: {source}", path.display())
            }
            Self::SerializeSession(error) => {
                write!(
                    formatter,
                    "failed to serialize Development Session metadata: {error}"
                )
            }
            Self::SessionMetadata { path, source } => write!(
                formatter,
                "invalid Development Session metadata `{}`: {source}",
                path.display()
            ),
        }
    }
}

impl std::error::Error for DevelopmentRunError {}
