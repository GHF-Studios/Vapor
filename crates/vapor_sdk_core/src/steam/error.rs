use std::error::Error;
use std::fmt;
use std::path::PathBuf;

use crate::toolchain::ToolchainStatusError;

/// Error returned by SteamCMD tooling workflows.
#[derive(Debug)]
pub enum SteamCommandError {
    ToolchainStatus(ToolchainStatusError),
    SteamCmdIo(std::io::Error),
    SteamCmdUnavailable(Option<PathBuf>),
    DistributionJobRequired(String),
    MissingAccount,
}

impl From<ToolchainStatusError> for SteamCommandError {
    fn from(error: ToolchainStatusError) -> Self {
        Self::ToolchainStatus(error)
    }
}

impl fmt::Display for SteamCommandError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ToolchainStatus(error) => write!(formatter, "{error}"),
            Self::SteamCmdIo(error) => write!(formatter, "failed to run SteamCMD: {error}"),
            Self::SteamCmdUnavailable(Some(path)) => write!(
                formatter,
                "SteamCMD is not available at the explicit path `{}`",
                path.display()
            ),
            Self::SteamCmdUnavailable(None) => write!(
                formatter,
                "Vapor-managed SteamCMD is not installed in Vapor User Data"
            ),
            Self::DistributionJobRequired(operation) => write!(formatter, "{operation}"),
            Self::MissingAccount => write!(formatter, "Steam account must not be empty"),
        }
    }
}

impl Error for SteamCommandError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::ToolchainStatus(error) => Some(error),
            Self::SteamCmdIo(error) => Some(error),
            Self::SteamCmdUnavailable(_)
            | Self::DistributionJobRequired(_)
            | Self::MissingAccount => None,
        }
    }
}
