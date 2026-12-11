//! Vapor Installation bootstrap and machine integration.
//!
//! This is the ordinary post-acquisition setup path. It establishes persistent
//! local state and global command discovery without installing developer-role
//! tooling or authored source.

use crate::{
    SourceError, SuperworkspaceError, VaporInstallation, VaporSuperworkspace,
    configure_superworkspace,
};
use std::fmt;
use std::io;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone)]
pub struct InstallReport {
    pub installation_root: PathBuf,
    pub data_root: PathBuf,
    pub superworkspace_root: PathBuf,
    pub integration: Vec<String>,
}

pub fn install_installation() -> Result<InstallReport, InstallError> {
    let installation = VaporInstallation::discover().map_err(InstallError::Installation)?;
    install_installation_for(&installation)
}

/// Install Vapor's machine integration for a specific Vapor home.
pub fn install_installation_for(
    installation: &VaporInstallation,
) -> Result<InstallReport, InstallError> {
    let data_root = installation.user_data_root();

    let target = crate::HostTarget::current()
        .map_err(|_| InstallError::UnsupportedHost)?
        .triple();
    let bin = installation.root.join("bin").join(target);
    if !bin.is_dir() {
        return Err(InstallError::MissingBinaryDirectory { path: bin });
    }

    installation
        .ensure_state_root()
        .map_err(InstallError::Installation)?;

    let superworkspace = ensure_canonical_superworkspace(installation)?;
    Ok(InstallReport {
        installation_root: installation.root.clone(),
        data_root,
        superworkspace_root: superworkspace.root,
        integration: vec![
            "Vapor commands are available inside the selected root; no machine-wide PATH or profile changes were made."
                .to_owned(),
        ],
    })
}

pub fn ensure_canonical_superworkspace(
    installation: &VaporInstallation,
) -> Result<VaporSuperworkspace, InstallError> {
    let root = installation
        .superworkspace_root()
        .map_err(InstallError::Source)?;
    configure_superworkspace(installation, &root).map_err(InstallError::Source)
}

pub(crate) fn windows_environment_path(path: &Path) -> String {
    let path = path.to_string_lossy();
    if let Some(unc_path) = path.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{unc_path}")
    } else {
        path.strip_prefix(r"\\?\").unwrap_or(&path).to_owned()
    }
}

#[derive(Debug)]
pub enum InstallError {
    Installation(crate::InstallationError),
    Source(SourceError),
    Superworkspace(SuperworkspaceError),
    UnsupportedHost,
    UnsafeSuperworkspaceRoot {
        path: PathBuf,
        installation: PathBuf,
        user_data: PathBuf,
    },
    MissingBinaryDirectory {
        path: PathBuf,
    },
    Io {
        path: PathBuf,
        source: io::Error,
    },
}

impl fmt::Display for InstallError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Installation(error) => error.fmt(formatter),
            Self::Source(error) => error.fmt(formatter),
            Self::Superworkspace(error) => error.fmt(formatter),
            Self::UnsupportedHost => formatter.write_str("this host is not yet supported by Vapor"),
            Self::UnsafeSuperworkspaceRoot {
                path,
                installation,
                user_data,
            } => write!(
                formatter,
                "canonical Superworkspace `{}` must not overlap Vapor Installation `{}` or Vapor User Data `{}`; only the managed `sources` directory may live inside Vapor home",
                path.display(),
                installation.display(),
                user_data.display(),
            ),
            Self::MissingBinaryDirectory { path } => write!(
                formatter,
                "Vapor Installation is missing its host binary directory `{}`",
                path.display()
            ),
            Self::Io { path, source } => {
                write!(formatter, "failed to modify `{}`: {source}", path.display())
            }
        }
    }
}

impl std::error::Error for InstallError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Installation(error) => Some(error),
            Self::Source(error) => Some(error),
            Self::Superworkspace(error) => Some(error),
            Self::Io { source, .. } => Some(source),
            _ => None,
        }
    }
}
