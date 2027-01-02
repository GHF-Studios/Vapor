use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};

use super::error::SteamCommandError;
use super::status::steam_status_for;
use super::types::{
    SteamLoginReport, SteamLoginRequest, SteamRunAppBuildReport, SteamRunAppBuildRequest,
    SteamStatusReport,
};

/// Run SteamCMD login and let SteamCMD handle password and Steam Guard prompts.
pub fn steam_login(request: &SteamLoginRequest) -> Result<SteamLoginReport, SteamCommandError> {
    validate_account(&request.account)?;

    let status = steam_status_for(request.steamcmd.as_deref())?;
    let steamcmd = status
        .resolved_steamcmd
        .clone()
        .ok_or_else(|| SteamCommandError::SteamCmdUnavailable(request.steamcmd.clone()))?;
    let steam_args = login_args(&request.account);
    let exit_status = run_steamcmd(&steamcmd, &steam_args)?;

    Ok(SteamLoginReport {
        status,
        account: request.account.clone(),
        steam_args,
        exit_status,
    })
}

/// Run a SteamPipe app build through SteamCMD.
pub fn steam_run_app_build(
    request: &SteamRunAppBuildRequest,
) -> Result<SteamRunAppBuildReport, SteamCommandError> {
    vapor_core::distribution::require_steam_publication_job("SteamPipe uploads")
        .map_err(SteamCommandError::DistributionJobRequired)?;
    validate_account(&request.account)?;

    let status = steam_status_for(request.steamcmd.as_deref())?;
    let steamcmd = status
        .resolved_steamcmd
        .clone()
        .ok_or_else(|| SteamCommandError::SteamCmdUnavailable(request.steamcmd.clone()))?;
    let app_build_script = absolute_path_from_current_dir(&request.app_build_script)
        .map_err(SteamCommandError::SteamCmdIo)?;
    let steam_args = run_app_build_args(&request.account, &app_build_script);
    let exit_status = run_steamcmd_captured(&steamcmd, &steam_args)?;

    Ok(SteamRunAppBuildReport {
        status,
        account: request.account.clone(),
        steam_args,
        exit_status,
    })
}

/// Build the SteamCMD command line without executing it.
pub fn steam_run_app_build_plan(
    request: &SteamRunAppBuildRequest,
) -> Result<(SteamStatusReport, Vec<String>), SteamCommandError> {
    validate_account(&request.account)?;

    let status = steam_status_for(request.steamcmd.as_deref())?;
    let app_build_script = absolute_path_from_current_dir(&request.app_build_script)
        .map_err(SteamCommandError::SteamCmdIo)?;
    let steam_args = run_app_build_args(&request.account, &app_build_script);
    Ok((status, steam_args))
}

fn validate_account(account: &str) -> Result<(), SteamCommandError> {
    if account.trim().is_empty() {
        return Err(SteamCommandError::MissingAccount);
    }

    Ok(())
}

fn login_args(account: &str) -> Vec<String> {
    vec!["+login".to_owned(), account.to_owned(), "+quit".to_owned()]
}

fn run_app_build_args(account: &str, app_build_script: &Path) -> Vec<String> {
    vec![
        "+login".to_owned(),
        account.to_owned(),
        "+run_app_build".to_owned(),
        app_build_script.display().to_string(),
        "+quit".to_owned(),
    ]
}

fn run_steamcmd(steamcmd: &Path, steam_args: &[String]) -> Result<ExitStatus, SteamCommandError> {
    let vapor_root = vapor_root().map_err(SteamCommandError::SteamCmdIo)?;
    steamcmd_command(steamcmd, &vapor_root)
        .map_err(SteamCommandError::SteamCmdIo)?
        .args(steam_args)
        .status()
        .map_err(SteamCommandError::SteamCmdIo)
}

fn run_steamcmd_captured(
    steamcmd: &Path,
    steam_args: &[String],
) -> Result<ExitStatus, SteamCommandError> {
    use std::io::Write;

    let vapor_root = vapor_root().map_err(SteamCommandError::SteamCmdIo)?;
    let output = steamcmd_command(steamcmd, &vapor_root)
        .map_err(SteamCommandError::SteamCmdIo)?
        .args(steam_args)
        .stdin(Stdio::inherit())
        .output()
        .map_err(SteamCommandError::SteamCmdIo)?;
    let mut stderr = std::io::stderr().lock();
    // The Client service reserves stdout for framed protocol messages.
    for stream in [&output.stdout, &output.stderr] {
        if !stream.is_empty() {
            let _ = stderr.write_all(stream);
            if !stream.ends_with(b"\n") {
                let _ = stderr.write_all(b"\n");
            }
        }
    }
    let _ = stderr.flush();
    Ok(output.status)
}

fn vapor_root() -> std::io::Result<PathBuf> {
    vapor_core::product_layout::vapor_root().ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::NotFound,
            "Vapor's selected root is unavailable; refusing to run SteamCMD with host temporary paths",
        )
    })
}

fn steamcmd_command(steamcmd: &Path, vapor_root: &Path) -> std::io::Result<Command> {
    let executable = absolute_path_from_current_dir(steamcmd)?;
    let working_directory = executable
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| Path::new(".").to_path_buf());
    let mut command = vapor_core::managed_process::background_command(executable);
    command.current_dir(&working_directory);
    vapor_core::managed_process::configure_vapor_temp_directory(&mut command, vapor_root)?;
    Ok(command)
}

fn absolute_path_from_current_dir(path: &Path) -> std::io::Result<PathBuf> {
    if path.is_absolute() {
        Ok(path.to_path_buf())
    } else {
        Ok(std::env::current_dir()?.join(path))
    }
}

#[cfg(test)]
mod tests {
    use super::{absolute_path_from_current_dir, steamcmd_command};
    use std::{fs, path::Path};

    #[test]
    fn steamcmd_runs_from_its_own_installation_directory() {
        let temporary = std::env::temp_dir().join(format!(
            "vapor-steamcmd-cwd-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock after epoch")
                .as_nanos()
        ));
        let root = temporary.join("Vapor Root");
        let steamcmd_directory = root.join("tools/steamcmd");
        fs::create_dir_all(&steamcmd_directory).expect("create temporary SteamCMD installation");
        let executable = steamcmd_directory.join(if cfg!(windows) {
            "steamcmd.exe"
        } else {
            "steamcmd"
        });
        fs::write(&executable, b"test payload").expect("write fixture executable");

        let command = steamcmd_command(&executable, &root).expect("construct SteamCMD command");

        assert_eq!(
            command.get_current_dir(),
            Some(steamcmd_directory.as_path())
        );
        assert_eq!(command.get_program(), executable.as_os_str());
        assert!(root.join("tmp").is_dir());
        for variable in ["TMPDIR", "TEMP", "TMP"] {
            assert_eq!(
                command.get_envs().find(|(name, _)| *name == variable),
                Some((
                    std::ffi::OsStr::new(variable),
                    Some(root.join("tmp").as_os_str())
                ))
            );
        }
        fs::remove_dir_all(temporary).expect("remove temporary fixture");
    }

    #[test]
    fn relative_paths_are_resolved_before_child_working_directory_changes() {
        let path = Path::new("depot/app_build.vdf");
        let resolved = absolute_path_from_current_dir(path).expect("resolve relative script path");

        assert!(resolved.is_absolute());
        assert!(resolved.ends_with(path));
    }
}
