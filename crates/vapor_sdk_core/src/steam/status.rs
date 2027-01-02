use std::path::{Path, PathBuf};

use crate::toolchain::toolchain_status;

use super::error::SteamCommandError;
use super::types::{LOO_CAST_STEAM_APP_ID, SteamCmdSource, SteamStatusReport, SteamStatusRequest};

const STEAMCMD_STATE_DIR: &str = "steamcmd";

/// Inspect SteamCMD availability and Vapor's Steam state root.
pub fn steam_status(request: &SteamStatusRequest) -> Result<SteamStatusReport, SteamCommandError> {
    steam_status_for(request.steamcmd.as_deref())
}

pub(super) fn steam_status_for(
    steamcmd_override: Option<&Path>,
) -> Result<SteamStatusReport, SteamCommandError> {
    let toolchain = toolchain_status()?;
    let managed_steamcmd_root =
        vapor_core::VaporRootLayout::from_root(toolchain.vapor_root.clone()).steamcmd();
    let (resolved_steamcmd, steamcmd_source) =
        resolve_steamcmd(steamcmd_override, &managed_steamcmd_root);
    let (steam_home, steamcmd_state_root) = steam_state_roots(&toolchain.vapor_root);

    Ok(SteamStatusReport {
        app_id: LOO_CAST_STEAM_APP_ID,
        vapor_root: toolchain.vapor_root,
        steam_home,
        steamcmd_state_root,
        requested_steamcmd: steamcmd_override.map(Path::to_path_buf),
        resolved_steamcmd,
        steamcmd_source,
        auth_model: "SteamCMD owns password prompts, Steam Guard, and saved login tokens.",
    })
}

fn steam_state_roots(vapor_root: &Path) -> (PathBuf, PathBuf) {
    let steam_home = vapor_core::VaporRootLayout::from_root(vapor_root.to_path_buf()).steam_home();
    let steamcmd_state_root = steam_home.join(STEAMCMD_STATE_DIR);
    (steam_home, steamcmd_state_root)
}

fn resolve_steamcmd(
    explicit_path: Option<&Path>,
    managed_root: &Path,
) -> (Option<PathBuf>, SteamCmdSource) {
    if let Some(path) = explicit_path {
        return if is_executable_file(path) {
            (Some(path.to_path_buf()), SteamCmdSource::ExplicitPath)
        } else {
            (None, SteamCmdSource::Unavailable)
        };
    }

    let names = if cfg!(windows) {
        vec!["steamcmd.exe".to_owned()]
    } else {
        vec!["steamcmd".to_owned(), "steamcmd.sh".to_owned()]
    };
    match vapor_core::managed_tool::find_executable_in_roots([managed_root], &names) {
        Some(path) => (Some(path), SteamCmdSource::VaporManaged),
        None => (None, SteamCmdSource::Unavailable),
    }
}

fn is_executable_file(path: &Path) -> bool {
    path.is_file()
}

#[cfg(test)]
mod tests {
    use super::{SteamCmdSource, resolve_steamcmd, steam_state_roots};
    use std::{
        fs,
        path::PathBuf,
        time::{SystemTime, UNIX_EPOCH},
    };

    fn temporary_root() -> PathBuf {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock is after unix epoch")
            .as_nanos();
        std::env::temp_dir().join(format!("vapor-steamcmd-test-{unique}"))
    }

    #[test]
    fn default_resolution_uses_only_the_managed_tool_root() {
        let root = temporary_root();
        fs::create_dir_all(&root).expect("create managed tool root");
        let executable = root.join(if cfg!(windows) {
            "steamcmd.exe"
        } else {
            "steamcmd"
        });
        fs::write(&executable, b"test executable").expect("write test executable");

        let resolved = resolve_steamcmd(None, &root);
        let _ = fs::remove_dir_all(&root);

        assert_eq!(resolved, (Some(executable), SteamCmdSource::VaporManaged));
    }

    #[test]
    fn explicit_path_is_reported_as_an_override() {
        let root = temporary_root();
        fs::create_dir_all(&root).expect("create managed tool root");
        let managed = root.join(if cfg!(windows) {
            "steamcmd.exe"
        } else {
            "steamcmd"
        });
        let explicit = root.join("operator-steamcmd");
        fs::write(&managed, b"managed executable").expect("write managed executable");
        fs::write(&explicit, b"explicit executable").expect("write explicit executable");

        let resolved = resolve_steamcmd(Some(&explicit), &root);
        let _ = fs::remove_dir_all(&root);

        assert_eq!(resolved, (Some(explicit), SteamCmdSource::ExplicitPath));
    }

    #[test]
    fn steam_state_roots_are_derived_from_the_selected_vapor_root() {
        let root = PathBuf::from("/mnt/Vapor");

        let (steam_home, steamcmd_state_root) = steam_state_roots(&root);

        assert_eq!(steam_home, root.join("steam"));
        assert_eq!(steamcmd_state_root, root.join("steam/steamcmd"));
    }
}
