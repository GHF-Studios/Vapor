//! Vapor-managed installation and per-user lifecycle for the Actions listener.
//!
//! The runner is only a GitHub dispatch bridge. It is installed beside the
//! bridge authorization under Vapor User Data and never owns Cargo outputs or
//! source checkouts.

use super::{GitHubActionsBridge, GitHubActionsError};
use reqwest::blocking::Client;
use serde::{Deserialize, Serialize};
use std::{
    env,
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    path::{Component, Path, PathBuf},
    process::{Command, Stdio},
    time::Duration,
};
use vapor_core::{
    DeveloperEnvironment, ManagedToolActivationPolicy, ManagedToolStage, VaporInstallation,
};

const RUNNER_VERSION: &str = "2.338.2";
const MAX_ARCHIVE_BYTES: u64 = 1024 * 1024 * 1024;
const MAX_ZIP_ENTRIES: usize = 50_000;
const MAX_ZIP_UNPACKED_BYTES: u64 = 2 * 1024 * 1024 * 1024;
const RUNNER_URL: &str = "https://github.com/GHF-Studios/Vapor-Client";
const RUNNER_LABEL: &str = "vapor-build";
const STATE_FILE: &str = "runner.json";
const SERVICE_FILE: &str = "vapor-actions-runner.service";
const TASK_NAME: &str = "Vapor Actions Runner";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum RunnerPlatform {
    LinuxX64,
    WindowsX64,
}

pub(super) struct RunnerReleaseAsset {
    pub(super) name: &'static str,
    pub(super) sha256: &'static str,
    pub(super) url: String,
}

pub(super) struct RunnerPaths {
    pub(super) installation: PathBuf,
    pub(super) state: PathBuf,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunnerLifecycleState {
    NotInstalled,
    Installed,
    Configured,
    Enabled,
    Disabled,
}

#[derive(Debug, Clone)]
pub struct ActionsRunnerStatus {
    pub lifecycle: RunnerLifecycleState,
    pub name: Option<String>,
    pub runner_id: Option<u64>,
    pub github_status: Option<String>,
    pub busy: bool,
    pub installation_root: PathBuf,
    /// Local inspection problems that prevent a definitive lifecycle reading.
    pub diagnostics: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct ActionsRunner {
    user_data_root: PathBuf,
    platform: RunnerPlatform,
}

#[derive(Debug, Serialize, Deserialize)]
pub(super) struct RunnerState {
    version: u32,
    name: String,
    #[serde(default)]
    pub(super) runner_id: Option<u64>,
    platform: String,
}

impl ActionsRunner {
    /// Discover the runner beneath the active Vapor User Data root.
    pub fn discover() -> Result<Self, String> {
        let installation =
            vapor_core::VaporInstallation::discover().map_err(|error| error.to_string())?;
        Self::new(&installation.user_data_root())
    }

    /// Resolve the local runner provider for the current host.
    pub fn new(user_data_root: &Path) -> Result<Self, String> {
        Ok(Self {
            user_data_root: user_data_root.to_path_buf(),
            platform: RunnerPlatform::current()?,
        })
    }

    /// Install or verify the pinned upstream runner payload without registering it.
    pub fn install(&self) -> Result<PathBuf, String> {
        let paths = runner_paths(&self.user_data_root);
        if validate_runner(&paths.installation, self.platform).is_ok() {
            return Ok(paths.installation);
        }
        let mut stage = ManagedToolStage::create(
            &self.user_data_root.join("integrations/github-actions"),
            "runner",
        )
        .map_err(|error| error.to_string())?;
        let asset = runner_release_asset(self.platform);
        let archive = stage.path().join(asset.name);
        download_and_verify(&asset.url, asset.sha256, &archive)?;
        let payload = stage.payload_path();
        fs::create_dir(payload)
            .map_err(|error| format!("create runner staging directory: {error}"))?;
        match self.platform {
            RunnerPlatform::LinuxX64 => vapor_core::extract_managed_tool_tar_gz(&archive, payload)?,
            RunnerPlatform::WindowsX64 => extract_runner_zip(&archive, payload)?,
        }
        stage
            .activate_directory(
                Path::new("runner"),
                ManagedToolActivationPolicy::ReplaceVerified,
                |root| {
                    validate_runner(root, self.platform).map_err(|error| {
                        Box::new(io::Error::new(io::ErrorKind::InvalidData, error))
                            as vapor_core::ManagedToolValidationError
                    })
                },
                |root| {
                    validate_runner(root, self.platform).map_err(|error| {
                        Box::new(io::Error::new(io::ErrorKind::InvalidData, error))
                            as vapor_core::ManagedToolValidationError
                    })
                },
            )
            .map_err(|error| error.to_string())?;
        Ok(paths.installation)
    }

    /// Configure and start the per-user listener, registering only this host.
    pub fn enable(&self, bridge: &GitHubActionsBridge) -> Result<ActionsRunnerStatus, String> {
        self.require_developer_readiness()?;
        require_authorized(bridge)?;
        let root = self.install()?;
        let paths = runner_paths(&self.user_data_root);
        let state = read_state(&paths.state)?;
        let state = if let Some(mut state) = state {
            if state.runner_id.is_none() {
                let remote = bridge.runners().map_err(display_bridge)?;
                if let Some(runner) = remote.into_iter().find(|runner| runner.name == state.name) {
                    state.runner_id = Some(runner.id);
                    write_state(&paths.state, &state)?;
                } else {
                    return Err(format!(
                        "runner registration `{}` is pending reconciliation; GitHub does not currently list it. Retry after the repository runner list refreshes, or remove the local runner to clean it up.",
                        state.name
                    ));
                }
            }
            state
        } else {
            let name = runner_name(self.platform)?;
            if bridge
                .runners()
                .map_err(display_bridge)?
                .iter()
                .any(|runner| runner.name == name)
            {
                return Err(format!(
                    "GitHub already has a runner named `{name}`; refusing to replace or claim another machine's runner"
                ));
            }
            let token = bridge.registration_token().map_err(display_bridge)?;
            // Persist an identifiable pending registration before contacting the runner.
            // If configuration succeeds but GitHub's list API is temporarily unavailable,
            // the next enable/remove can recover it by this unique per-host name.
            let mut state = RunnerState {
                version: 1,
                name: name.clone(),
                runner_id: None,
                platform: platform_name(self.platform).to_owned(),
            };
            write_state(&paths.state, &state)?;
            if let Err(error) = configure_runner(
                &root,
                self.platform,
                &name,
                token.expose_for_runner_configuration(),
            ) {
                remove_file_if_present(&paths.state)?;
                return Err(error);
            }
            let runner = bridge.runners().map_err(display_bridge)?.into_iter().find(|runner| runner.name == name)
                .ok_or_else(|| "GitHub accepted runner configuration but did not return this runner in its repository list".to_owned())?;
            state.runner_id = Some(runner.id);
            write_state(&paths.state, &state)?;
            state
        };
        start_background_runner(&root, self.platform)?;
        let status = self.status(bridge)?;
        if status.github_status.as_deref() != Some("online") {
            return Err(format!(
                "runner `{}` is configured and its per-user background task was started, but GitHub has not reported it online yet",
                state.name
            ));
        }
        Ok(status)
    }

    /// Stop the runner listener but preserve its local configuration for later restart.
    pub fn disable(&self) -> Result<ActionsRunnerStatus, String> {
        stop_background_runner(self.platform)?;
        self.local_status()
    }

    /// Remove this exact runner registration and only its Vapor-owned payload/state.
    pub fn remove(&self, bridge: &GitHubActionsBridge) -> Result<(), String> {
        let paths = runner_paths(&self.user_data_root);
        stop_background_runner(self.platform)?;
        let state = read_state(&paths.state);
        let remote_removal = match &state {
            Ok(Some(state)) => self.remove_remote_registration(bridge, state),
            Ok(None) => Ok(()),
            Err(error) => Err(format!(
                "the local registration state is unreadable, so its GitHub runner could not be identified: {error}"
            )),
        };
        remove_background_runner(self.platform)?;
        remove_managed_directory(&paths.installation, &self.user_data_root)?;
        match remote_removal {
            Ok(()) => {
                remove_file_if_present(&paths.state)?;
                Ok(())
            }
            Err(error) => Err(format!(
                "local runner service and payload were removed, but GitHub deregistration failed; the local registration state was retained so removal can be retried: {error}"
            )),
        }
    }

    /// Inspect local lifecycle and (when authorized) matching GitHub runner state.
    pub fn status(&self, bridge: &GitHubActionsBridge) -> Result<ActionsRunnerStatus, String> {
        let mut status = self.local_status()?;
        let paths = runner_paths(&self.user_data_root);
        let state = read_state(&paths.state).ok().flatten();
        if let Some(state) = state {
            let authorized = matches!(
                bridge.authorization_status(),
                Ok(super::GitHubAuthorizationStatus::Authorized)
            );
            if authorized {
                if let Ok(runners) = bridge.runners() {
                    if let Some(runner) = runners.into_iter().find(|runner| {
                        Some(runner.id) == state.runner_id
                            || (state.runner_id.is_none() && runner.name == state.name)
                    }) {
                        status.github_status = Some(runner.status.to_ascii_lowercase());
                        status.busy = runner.busy;
                        if status.runner_id.is_none() {
                            status.runner_id = Some(runner.id);
                        }
                    }
                }
            }
            status.name = Some(state.name);
            status.runner_id = state.runner_id.or(status.runner_id);
        }
        Ok(status)
    }

    /// Inspect local files and the per-user service/task without contacting GitHub.
    pub fn local_status(&self) -> Result<ActionsRunnerStatus, String> {
        let paths = runner_paths(&self.user_data_root);
        let mut diagnostics = Vec::new();
        let state = match read_state(&paths.state) {
            Ok(state) => state,
            Err(error) => {
                diagnostics.push(error);
                None
            }
        };
        let installed = validate_runner(&paths.installation, self.platform).is_ok();
        let service_running = match background_runner_running(self.platform) {
            Ok(running) => Some(running),
            Err(error) => {
                diagnostics.push(error);
                None
            }
        };
        let lifecycle = if service_running == Some(true) {
            RunnerLifecycleState::Enabled
        } else if state.is_some() {
            if service_running.is_none() {
                RunnerLifecycleState::Configured
            } else {
                RunnerLifecycleState::Disabled
            }
        } else if installed {
            RunnerLifecycleState::Installed
        } else {
            RunnerLifecycleState::NotInstalled
        };
        Ok(ActionsRunnerStatus {
            lifecycle,
            name: state.as_ref().map(|value| value.name.clone()),
            runner_id: state.as_ref().and_then(|value| value.runner_id),
            github_status: None,
            busy: false,
            installation_root: paths.installation,
            diagnostics,
        })
    }

    fn require_developer_readiness(&self) -> Result<(), String> {
        let installation = VaporInstallation::discover().map_err(|error| error.to_string())?;
        if installation.user_data_root() != self.user_data_root {
            return Err(
                "the Actions runner must use the active Vapor installation's User Data root"
                    .to_owned(),
            );
        }
        let environment = DeveloperEnvironment::discover_for_installation(&installation)
            .map_err(|error| format!("inspect Vapor Developer readiness: {error}"))?;
        if !environment.status().is_ready() {
            return Err("Vapor Developer setup is incomplete; repair Developer setup before enabling the Actions runner".to_owned());
        }
        Ok(())
    }

    fn remove_remote_registration(
        &self,
        bridge: &GitHubActionsBridge,
        state: &RunnerState,
    ) -> Result<(), String> {
        if state.runner_id.is_none() {
            let matching = bridge
                .runners()
                .map_err(display_bridge)?
                .into_iter()
                .find(|runner| runner.name == state.name);
            if let Some(runner) = matching {
                return match bridge.remove_runner(runner.id) {
                    Ok(()) | Err(GitHubActionsError::HttpStatus { status: 404, .. }) => Ok(()),
                    Err(error) => Err(display_bridge(error)),
                };
            }
            let removal = bridge.removal_token().map_err(display_bridge)?;
            return match remove_runner_configuration(
                &runner_paths(&self.user_data_root).installation,
                self.platform,
                removal.expose_for_runner_configuration(),
            ) {
                Ok(()) => Ok(()),
                // Keep state for retry: the list may be briefly stale after registration.
                Err(error) => Err(error),
            };
        }
        let removal = bridge.removal_token().map_err(display_bridge)?;
        match remove_runner_configuration(
            &runner_paths(&self.user_data_root).installation,
            self.platform,
            removal.expose_for_runner_configuration(),
        ) {
            Ok(()) => Ok(()),
            Err(local_error) => match state
                .runner_id
                .map(|runner_id| bridge.remove_runner(runner_id))
                .unwrap_or_else(|| Ok(()))
            {
                Ok(()) => Ok(()),
                Err(GitHubActionsError::HttpStatus { status: 404, .. }) => Ok(()),
                Err(remote_error) => Err(format!(
                    "runner configuration removal failed ({local_error}); repository API removal failed ({})",
                    display_bridge(remote_error)
                )),
            },
        }
    }
}

impl RunnerPlatform {
    fn current() -> Result<Self, String> {
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        {
            return Ok(Self::LinuxX64);
        }
        #[cfg(all(target_os = "windows", target_arch = "x86_64"))]
        {
            return Ok(Self::WindowsX64);
        }
        #[allow(unreachable_code)]
        Err("Vapor Actions runner currently supports Linux x64 and Windows x64 hosts".to_owned())
    }
}

pub(super) fn runner_release_asset(platform: RunnerPlatform) -> RunnerReleaseAsset {
    let (name, sha256) = match platform {
        RunnerPlatform::LinuxX64 => (
            "actions-runner-linux-x64-2.338.2.tar.gz",
            "baebf204307bac6193480852732f0aba2ae97b6c5597c244f4d5558390147c40",
        ),
        RunnerPlatform::WindowsX64 => (
            "actions-runner-win-x64-2.338.2.zip",
            "a1f17aa987fc8158bc7521d284912267a0d01b7c2c4684b33c86783b5e8221cc",
        ),
    };
    RunnerReleaseAsset {
        name,
        sha256,
        url: format!(
            "https://github.com/actions/runner/releases/download/v{RUNNER_VERSION}/{name}"
        ),
    }
}

pub(super) fn runner_paths(user_data_root: &Path) -> RunnerPaths {
    let root = user_data_root.join("integrations/github-actions");
    RunnerPaths {
        installation: root.join("tools/runner"),
        state: root.join(STATE_FILE),
    }
}

fn platform_name(platform: RunnerPlatform) -> &'static str {
    match platform {
        RunnerPlatform::LinuxX64 => "linux-x64",
        RunnerPlatform::WindowsX64 => "windows-x64",
    }
}

fn validate_runner(root: &Path, platform: RunnerPlatform) -> Result<(), String> {
    let executable = root.join(match platform {
        RunnerPlatform::LinuxX64 => "run.sh",
        RunnerPlatform::WindowsX64 => "run.cmd",
    });
    if executable.is_file() {
        Ok(())
    } else {
        Err(format!(
            "pinned Actions runner payload is incomplete: {} is missing",
            executable.display()
        ))
    }
}

fn download_and_verify(url: &str, expected_sha256: &str, destination: &Path) -> Result<(), String> {
    let client = Client::builder()
        .connect_timeout(Duration::from_secs(15))
        .timeout(Duration::from_secs(600))
        .redirect(reqwest::redirect::Policy::limited(5))
        .build()
        .map_err(|error| error.to_string())?;
    let mut response = client
        .get(url)
        .send()
        .map_err(|error| error.to_string())?
        .error_for_status()
        .map_err(|error| error.to_string())?;
    let mut output = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(destination)
        .map_err(|error| format!("create runner archive: {error}"))?;
    let mut digest = ring::digest::Context::new(&ring::digest::SHA256);
    let mut total = 0_u64;
    let mut buffer = [0_u8; 64 * 1024];
    loop {
        let count = response
            .read(&mut buffer)
            .map_err(|error| format!("download runner archive: {error}"))?;
        if count == 0 {
            break;
        }
        total = total
            .checked_add(count as u64)
            .filter(|size| *size <= MAX_ARCHIVE_BYTES)
            .ok_or_else(|| "runner archive exceeds the 1 GiB download limit".to_owned())?;
        digest.update(&buffer[..count]);
        output
            .write_all(&buffer[..count])
            .map_err(|error| format!("write runner archive: {error}"))?;
    }
    output
        .sync_all()
        .map_err(|error| format!("flush runner archive: {error}"))?;
    let actual = digest
        .finish()
        .as_ref()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    if !actual.eq_ignore_ascii_case(expected_sha256) {
        return Err(format!(
            "runner archive SHA-256 mismatch: expected {expected_sha256}, got {actual}"
        ));
    }
    Ok(())
}

fn extract_runner_zip(archive_path: &Path, destination: &Path) -> Result<(), String> {
    let file = File::open(archive_path).map_err(|error| format!("open runner ZIP: {error}"))?;
    let mut archive =
        zip::ZipArchive::new(file).map_err(|error| format!("read runner ZIP: {error}"))?;
    if archive.len() > MAX_ZIP_ENTRIES {
        return Err("runner ZIP exceeds the entry limit".to_owned());
    }
    let mut total = 0_u64;
    for index in 0..archive.len() {
        let mut entry = archive
            .by_index(index)
            .map_err(|error| format!("read runner ZIP entry: {error}"))?;
        let relative = safe_zip_path(entry.name())?;
        let mode = entry.unix_mode().unwrap_or(0);
        let kind = mode & 0o170000;
        if kind != 0 && kind != 0o100000 && kind != 0o040000 {
            return Err("runner ZIP contains a link or unsupported file type".to_owned());
        }
        let target = destination.join(relative);
        if entry.is_dir() {
            fs::create_dir_all(&target)
                .map_err(|error| format!("create runner directory: {error}"))?;
            continue;
        }
        total = total
            .checked_add(entry.size())
            .filter(|size| *size <= MAX_ZIP_UNPACKED_BYTES)
            .ok_or_else(|| "runner ZIP exceeds the expanded-size limit".to_owned())?;
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent)
                .map_err(|error| format!("create runner directory: {error}"))?;
        }
        let mut out = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&target)
            .map_err(|error| format!("create runner file: {error}"))?;
        io::copy(&mut entry, &mut out).map_err(|error| format!("extract runner file: {error}"))?;
    }
    Ok(())
}

pub(super) fn safe_zip_path(name: &str) -> Result<PathBuf, String> {
    let path = Path::new(name);
    if name.is_empty()
        || name.contains('\\')
        // A colon is not special to `Path` on Unix, but a drive prefix or
        // alternate data stream is meaningful to Windows extraction tools.
        // Runner bundles must be safe to inspect/extract on either platform.
        || name.contains(':')
        || path.is_absolute()
        || path
            .components()
            .any(|part| !matches!(part, Component::Normal(_)))
    {
        return Err(format!("runner ZIP contains unsafe path `{name}`"));
    }
    Ok(path.to_path_buf())
}

fn runner_name(platform: RunnerPlatform) -> Result<String, String> {
    let host = env::var("COMPUTERNAME")
        .or_else(|_| env::var("HOSTNAME"))
        .unwrap_or_else(|_| "host".to_owned());
    let slug = host
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect::<String>();
    let slug = slug.trim_matches('-');
    if slug.is_empty() {
        return Err("could not derive a safe runner name from the host name".to_owned());
    }
    Ok(format!("vapor-{}-{slug}", platform_name(platform)))
}

fn configure_runner(
    root: &Path,
    platform: RunnerPlatform,
    name: &str,
    token: &str,
) -> Result<(), String> {
    let executable = match platform {
        RunnerPlatform::LinuxX64 => root.join("config.sh"),
        RunnerPlatform::WindowsX64 => root.join("config.cmd"),
    };
    let mut command = command_for_script(platform, &executable);
    let output = command
        .args([
            "--unattended",
            "--url",
            RUNNER_URL,
            "--name",
            name,
            "--labels",
            RUNNER_LABEL,
            "--work",
            "_work",
        ])
        // The pinned upstream runner accepts ACTIONS_RUNNER_INPUT_TOKEN and consumes/removes
        // it during command parsing. This avoids argv exposure; the short-lived token is still
        // in the wrapper/runner process environment until upstream removes it.
        .env("ACTIONS_RUNNER_INPUT_TOKEN", token)
        .stdin(Stdio::null())
        .output()
        .map_err(|error| format!("start GitHub runner configuration: {error}"))?;
    if !output.status.success() {
        return Err(format!(
            "GitHub runner configuration failed ({}): {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    Ok(())
}

fn remove_runner_configuration(
    root: &Path,
    platform: RunnerPlatform,
    token: &str,
) -> Result<(), String> {
    let executable = match platform {
        RunnerPlatform::LinuxX64 => root.join("config.sh"),
        RunnerPlatform::WindowsX64 => root.join("config.cmd"),
    };
    let mut command = command_for_script(platform, &executable);
    let output = command
        .args(["remove", "--unattended"])
        // Upstream CommandSettings maps this environment input to the secret token option.
        .env("ACTIONS_RUNNER_INPUT_TOKEN", token)
        .stdin(Stdio::null())
        .output()
        .map_err(|error| format!("start GitHub runner removal: {error}"))?;
    if !output.status.success() {
        return Err(format!(
            "GitHub runner removal failed ({}): {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    Ok(())
}

fn command_for_script(platform: RunnerPlatform, script: &Path) -> Command {
    match platform {
        RunnerPlatform::LinuxX64 => {
            let mut command = Command::new("bash");
            command.arg(script);
            command
        }
        RunnerPlatform::WindowsX64 => {
            let mut command = Command::new("cmd.exe");
            command.args(["/d", "/c"]).arg(script);
            command
        }
    }
}

fn start_background_runner(root: &Path, platform: RunnerPlatform) -> Result<(), String> {
    match platform {
        RunnerPlatform::LinuxX64 => {
            let service = user_service_path()?;
            if let Some(parent) = service.parent() {
                fs::create_dir_all(parent)
                    .map_err(|error| format!("create Vapor user service directory: {error}"))?;
            }
            let run = root.join("run.sh");
            let working_directory = systemd_escape_path_value(root)?;
            let run_command = systemd_quote_argument(&run)?;
            let vapor_bins = systemd_quote_argument(&vapor_binary_directory()?)?;
            let text = format!(
                "[Unit]\nDescription=Vapor GitHub Actions runner\nAfter=network-online.target\nWants=network-online.target\n\n[Service]\nType=simple\nWorkingDirectory={working_directory}\nExecStart={run_command}\nRestart=always\nRestartSec=10\nKillSignal=SIGINT\nEnvironment=PATH={vapor_bins}:/usr/local/bin:/usr/bin:/bin\n\n[Install]\nWantedBy=default.target\n"
            );
            fs::write(&service, text)
                .map_err(|error| format!("write Vapor user service: {error}"))?;
            run_user_systemctl(&["daemon-reload"])?;
            run_user_systemctl(&["enable", "--now", SERVICE_FILE])
        }
        RunnerPlatform::WindowsX64 => {
            let task = format!("\"{}\"", root.join("run.cmd").display());
            run_schtasks(&[
                "/Create", "/SC", "ONLOGON", "/TN", TASK_NAME, "/TR", &task, "/F", "/IT",
            ])?;
            run_schtasks(&["/Run", "/TN", TASK_NAME])
        }
    }
}

fn stop_background_runner(platform: RunnerPlatform) -> Result<(), String> {
    match platform {
        RunnerPlatform::LinuxX64 => match run_user_systemctl(&["disable", "--now", SERVICE_FILE]) {
            Ok(()) => Ok(()),
            Err(error) if is_missing_systemd_unit(&error) => Ok(()),
            Err(error) => Err(error),
        },
        RunnerPlatform::WindowsX64 => {
            match run_schtasks(&["/End", "/TN", TASK_NAME]) {
                Ok(()) => {}
                Err(error) if is_missing_scheduled_task(&error) => return Ok(()),
                Err(error) if is_task_not_running(&error) => {}
                Err(error) => return Err(error),
            }
            match run_schtasks(&["/Change", "/TN", TASK_NAME, "/DISABLE"]) {
                Ok(()) => Ok(()),
                Err(error) if is_missing_scheduled_task(&error) => Ok(()),
                Err(error) => Err(error),
            }
        }
    }
}

fn remove_background_runner(platform: RunnerPlatform) -> Result<(), String> {
    match platform {
        RunnerPlatform::LinuxX64 => {
            let service = user_service_path()?;
            remove_file_if_present(&service)?;
            match run_user_systemctl(&["daemon-reload"]) {
                Ok(()) => Ok(()),
                Err(error) if is_missing_systemd_unit(&error) => Ok(()),
                Err(error) => Err(error),
            }
        }
        RunnerPlatform::WindowsX64 => match run_schtasks(&["/Delete", "/TN", TASK_NAME, "/F"]) {
            Ok(()) => Ok(()),
            Err(error) if is_missing_scheduled_task(&error) => Ok(()),
            Err(error) => Err(error),
        },
    }
}

pub(super) fn is_missing_systemd_unit(error: &str) -> bool {
    let error = error.to_ascii_lowercase();
    (error.contains(SERVICE_FILE) && error.contains("not loaded"))
        || error.contains("unit not loaded")
        || error.contains("unit could not be found")
        || error.contains("unit file") && error.contains("does not exist")
        || error.contains("not found") && error.contains(SERVICE_FILE)
}

pub(super) fn is_missing_scheduled_task(error: &str) -> bool {
    let error = error.to_ascii_lowercase();
    error.contains("cannot find")
        || error.contains("does not exist")
        || error.contains("no scheduled task")
}

pub(super) fn is_task_not_running(error: &str) -> bool {
    error.to_ascii_lowercase().contains("not currently running")
}

fn background_runner_running(platform: RunnerPlatform) -> Result<bool, String> {
    match platform {
        RunnerPlatform::LinuxX64 => {
            let output = Command::new("systemctl")
                .args([
                    "--user",
                    "show",
                    SERVICE_FILE,
                    "--property=LoadState",
                    "--property=ActiveState",
                    "--value",
                ])
                .stdin(Stdio::null())
                .output()
                .map_err(|error| format!("query Vapor user service: {error}"))?;
            if !output.status.success() {
                let detail = String::from_utf8_lossy(&output.stderr).trim().to_owned();
                if is_missing_systemd_unit(&detail) {
                    return Ok(false);
                }
                return Err(format!(
                    "query Vapor user service failed ({}): {detail}",
                    output.status
                ));
            }
            let values = String::from_utf8_lossy(&output.stdout);
            parse_systemd_service_state(
                values.lines().next().unwrap_or_default(),
                values.lines().nth(1).unwrap_or_default(),
            )
        }
        RunnerPlatform::WindowsX64 => {
            let output = Command::new("schtasks")
                .args(["/Query", "/TN", TASK_NAME, "/FO", "LIST"])
                .stdin(Stdio::null())
                .output()
                .map_err(|error| format!("query Vapor scheduled task: {error}"))?;
            if !output.status.success() {
                let detail = format!(
                    "{} {}",
                    String::from_utf8_lossy(&output.stdout),
                    String::from_utf8_lossy(&output.stderr)
                );
                if is_missing_scheduled_task(&detail) {
                    return Ok(false);
                }
                return Err(format!(
                    "query Vapor scheduled task failed ({}): {}",
                    output.status,
                    detail.trim()
                ));
            }
            parse_scheduled_task_state(&String::from_utf8_lossy(&output.stdout))
        }
    }
}

fn user_service_path() -> Result<PathBuf, String> {
    let config = match env::var_os("XDG_CONFIG_HOME") {
        Some(value) => PathBuf::from(value),
        None => env::var_os("HOME")
            .map(|home| PathBuf::from(home).join(".config"))
            .ok_or_else(|| "cannot resolve the user's XDG config directory".to_owned())?,
    };
    user_service_path_at(&config)
}

pub(super) fn user_service_path_at(config: &Path) -> Result<PathBuf, String> {
    if !config.is_absolute() {
        return Err("the user's systemd config directory must be an absolute path".to_owned());
    }
    Ok(config.join("systemd/user").join(SERVICE_FILE))
}

pub(super) fn parse_systemd_service_state(
    load_state: &str,
    active_state: &str,
) -> Result<bool, String> {
    match load_state {
        "not-found" => Ok(false),
        "loaded" if active_state == "active" => Ok(true),
        "loaded"
            if matches!(
                active_state,
                "inactive"
                    | "failed"
                    | "activating"
                    | "deactivating"
                    | "reloading"
                    | "refreshing"
                    | "maintenance"
            ) =>
        {
            Ok(false)
        }
        "loaded" => Err(format!(
            "systemd returned an unexpected active state `{active_state}` for {SERVICE_FILE}"
        )),
        value => Err(format!(
            "systemd returned an unexpected load state `{value}` for {SERVICE_FILE}"
        )),
    }
}

pub(super) fn parse_scheduled_task_state(output: &str) -> Result<bool, String> {
    let status = output.lines().find_map(|line| {
        line.split_once(':')
            .filter(|(label, _)| label.trim().eq_ignore_ascii_case("status"))
            .map(|(_, value)| value.trim())
    });
    match status {
        Some(value) if value.eq_ignore_ascii_case("running") => Ok(true),
        Some(_) => Ok(false),
        None => Err("Task Scheduler did not report the Vapor runner task status".to_owned()),
    }
}

pub(super) fn systemd_escape_path_value(path: &Path) -> Result<String, String> {
    let value = path
        .to_str()
        .ok_or_else(|| "systemd runner paths must be valid UTF-8".to_owned())?;
    if value.contains('\n') || value.contains('\r') {
        return Err("systemd runner paths cannot contain line breaks".to_owned());
    }

    let mut escaped = String::new();
    for character in value.chars() {
        match character {
            '\\' => escaped.push_str("\\\\"),
            '%' => escaped.push_str("%%"),
            character if character.is_ascii_control() || character == ' ' => {
                use std::fmt::Write as _;
                write!(escaped, "\\x{:02x}", character as u32)
                    .expect("writing to String cannot fail");
            }
            _ => escaped.push(character),
        }
    }
    Ok(escaped)
}

pub(super) fn systemd_quote_argument(path: &Path) -> Result<String, String> {
    let value = path
        .to_str()
        .ok_or_else(|| "systemd runner paths must be valid UTF-8".to_owned())?;
    if value.contains('\n') || value.contains('\r') {
        return Err("systemd runner paths cannot contain line breaks".to_owned());
    }
    let mut quoted = String::from("\"");
    for character in value.chars() {
        match character {
            '\\' => quoted.push_str("\\\\"),
            '"' => quoted.push_str("\\\""),
            '%' => quoted.push_str("%%"),
            _ => quoted.push(character),
        }
    }
    quoted.push('"');
    Ok(quoted)
}

fn vapor_binary_directory() -> Result<PathBuf, String> {
    let installation =
        vapor_core::VaporInstallation::discover().map_err(|error| error.to_string())?;
    Ok(installation.root.join("bin"))
}

fn run_user_systemctl(args: &[&str]) -> Result<(), String> {
    run_command(
        "systemctl",
        &["--user"]
            .iter()
            .copied()
            .chain(args.iter().copied())
            .collect::<Vec<_>>()
            .as_slice(),
    )
}
fn run_schtasks(args: &[&str]) -> Result<(), String> {
    run_command("schtasks", args)
}

fn run_command(program: &str, args: &[&str]) -> Result<(), String> {
    let output = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .output()
        .map_err(|error| format!("run {program}: {error}"))?;
    if output.status.success() {
        Ok(())
    } else {
        Err(format!(
            "{program} {} failed ({}): {}",
            args.join(" "),
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        ))
    }
}

fn require_authorized(bridge: &GitHubActionsBridge) -> Result<(), String> {
    match bridge.authorization_status().map_err(display_bridge)? {
        super::GitHubAuthorizationStatus::Authorized => Ok(()),
        super::GitHubAuthorizationStatus::NotAuthorized => {
            Err("authorize the Vapor Actions bridge first (`vapor actions authorize`)".to_owned())
        }
        super::GitHubAuthorizationStatus::Expired => {
            Err("GitHub authorization expired; authorize the Vapor Actions bridge again".to_owned())
        }
    }
}

fn read_state(path: &Path) -> Result<Option<RunnerState>, String> {
    match fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map(Some)
            .map_err(|error| format!("parse Vapor runner state: {error}")),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(format!("read Vapor runner state: {error}")),
    }
}

fn write_state(path: &Path, state: &RunnerState) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|error| format!("create runner state directory: {error}"))?;
    }
    let temp = path.with_extension(format!("json.tmp-{}", std::process::id()));
    let bytes = serde_json::to_vec_pretty(state).map_err(|error| error.to_string())?;
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut output = options
        .open(&temp)
        .map_err(|error| format!("create runner state: {error}"))?;
    output
        .write_all(&bytes)
        .and_then(|()| output.sync_all())
        .map_err(|error| format!("write runner state: {error}"))?;
    fs::rename(&temp, path).map_err(|error| format!("activate runner state: {error}"))
}

fn remove_managed_directory(path: &Path, user_data_root: &Path) -> Result<(), String> {
    match fs::symlink_metadata(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(format!("inspect runner directory: {error}")),
        Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_dir() => {
            return Err(
                "runner installation path is not a plain directory; refusing removal".to_owned(),
            );
        }
        Ok(_) => {}
    }
    let expected =
        fs::canonicalize(user_data_root.join("integrations/github-actions/tools/runner"))
            .map_err(|error| format!("resolve managed runner directory: {error}"))?;
    let actual =
        fs::canonicalize(path).map_err(|error| format!("resolve runner directory: {error}"))?;
    if expected != actual {
        return Err(
            "runner directory does not match the exact Vapor-managed location; refusing removal"
                .to_owned(),
        );
    }
    fs::remove_dir_all(&actual)
        .map_err(|error| format!("remove Vapor-managed runner directory: {error}"))
}

fn remove_file_if_present(path: &Path) -> Result<(), String> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(format!("remove {}: {error}", path.display())),
    }
}

fn display_bridge(error: GitHubActionsError) -> String {
    error.to_string()
}
