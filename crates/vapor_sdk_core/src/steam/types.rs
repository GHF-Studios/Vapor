use std::path::PathBuf;
use std::process::ExitStatus;

/// Steam AppID for the locally shipped Loo-Cast product.
pub const LOO_CAST_STEAM_APP_ID: u32 = 2_122_620;

/// SDK Steam workflows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SteamCommand {
    /// Inspect SteamCMD availability and Vapor Steam state paths.
    Status(SteamStatusRequest),
    /// Run SteamCMD login without Vapor seeing the password or Steam Guard code.
    Login(SteamLoginRequest),
}

/// Parameters for Steam status.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SteamStatusRequest {
    /// Explicit SteamCMD path override. When absent, use Vapor User Data.
    pub steamcmd: Option<PathBuf>,
}

/// Parameters for SteamCMD login.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SteamLoginRequest {
    /// Steam account used by SteamCMD.
    pub account: String,
    /// Explicit SteamCMD path override. When absent, use Vapor User Data.
    pub steamcmd: Option<PathBuf>,
}

/// Parameters for running one SteamPipe app build through SteamCMD.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SteamRunAppBuildRequest {
    pub account: String,
    /// Explicit SteamCMD path override. When absent, use Vapor User Data.
    pub steamcmd: Option<PathBuf>,
    pub app_build_script: PathBuf,
}

/// Resolved SteamCMD and Vapor Steam state paths.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SteamStatusReport {
    pub app_id: u32,
    pub vapor_home: PathBuf,
    pub steam_home: PathBuf,
    pub steamcmd_state_root: PathBuf,
    pub requested_steamcmd: Option<PathBuf>,
    pub resolved_steamcmd: Option<PathBuf>,
    pub steamcmd_source: SteamCmdSource,
    pub auth_model: &'static str,
}

/// Report for SteamCMD login.
#[derive(Debug, Clone)]
pub struct SteamLoginReport {
    pub status: SteamStatusReport,
    pub account: String,
    pub steam_args: Vec<String>,
    pub exit_status: ExitStatus,
}

/// Report for SteamCMD app build upload.
#[derive(Debug, Clone)]
pub struct SteamRunAppBuildReport {
    pub status: SteamStatusReport,
    pub account: String,
    pub steam_args: Vec<String>,
    pub exit_status: ExitStatus,
}

/// How a SteamCMD path was resolved.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SteamCmdSource {
    VaporManaged,
    ExplicitPath,
    Unavailable,
}

impl SteamCmdSource {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::VaporManaged => "vapor_managed",
            Self::ExplicitPath => "explicit_path",
            Self::Unavailable => "unavailable",
        }
    }
}
