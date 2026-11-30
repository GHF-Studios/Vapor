//! Vapor-managed Rust and native linker providers needed to build release targets.
//!
//! This is intentionally narrower than a Developer role. CI and other build
//! hosts can prepare the compilers they need without acquiring Git, SteamCMD,
//! profiling tools, or changing the installation's user-facing role.

use crate::{
    CrossTargetToolchainError, ManagedToolchain, OperationContext, OperationOutput,
    OperationPhase, Progress, ToolchainError, VaporInstallation,
};
use std::fmt;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BuildToolchainStatus {
    pub rust_installed: bool,
    pub rust_analyzer_installed: bool,
    pub linux_gnu_target_installed: bool,
    pub linux_gnu_linker_installed: bool,
    pub windows_gnu_target_installed: bool,
    pub windows_gnu_linker_installed: bool,
}

impl BuildToolchainStatus {
    pub const fn is_ready(self) -> bool {
        self.rust_installed
            && self.linux_gnu_target_installed
            && self.linux_gnu_linker_installed
            && self.windows_gnu_target_installed
            && self.windows_gnu_linker_installed
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BuildToolchainRepair {
    pub rust_installed: bool,
    pub rust_analyzer_installed: bool,
    pub linux_gnu_target_installed: bool,
    pub linux_gnu_linker_installed: bool,
    pub windows_gnu_target_installed: bool,
    pub windows_gnu_linker_installed: bool,
    pub status: BuildToolchainStatus,
}

impl BuildToolchainRepair {
    pub const fn changed(self) -> bool {
        self.rust_installed
            || self.rust_analyzer_installed
            || self.linux_gnu_target_installed
            || self.linux_gnu_linker_installed
            || self.windows_gnu_target_installed
            || self.windows_gnu_linker_installed
    }
}

#[derive(Debug, Clone)]
pub struct BuildToolchain {
    pub installation: VaporInstallation,
    pub rust: ManagedToolchain,
}

impl BuildToolchain {
    pub fn discover() -> Result<Self, BuildToolchainError> {
        let installation =
            VaporInstallation::discover().map_err(BuildToolchainError::Installation)?;
        let rust = ManagedToolchain::discover().map_err(BuildToolchainError::Toolchain)?;
        Ok(Self { installation, rust })
    }

    pub fn discover_for_installation(
        installation: &VaporInstallation,
    ) -> Result<Self, BuildToolchainError> {
        let rust = ManagedToolchain::discover_for_installation(installation)
            .map_err(BuildToolchainError::Toolchain)?;
        Ok(Self {
            installation: installation.clone(),
            rust,
        })
    }

    pub fn status(&self) -> BuildToolchainStatus {
        BuildToolchainStatus {
            rust_installed: self.rust.is_installed(),
            rust_analyzer_installed: self.rust.rust_analyzer_path.is_file(),
            linux_gnu_target_installed: self
                .rust
                .target_is_installed(crate::toolchain::LINUX_GNU_TARGET),
            linux_gnu_linker_installed: crate::linux_gnu_linker_installed(&self.installation),
            windows_gnu_target_installed: self
                .rust
                .target_is_installed(crate::toolchain::WINDOWS_GNU_TARGET),
            windows_gnu_linker_installed: crate::windows_gnu_linker_installed(&self.installation),
        }
    }

    pub fn reconcile(&mut self) -> Result<BuildToolchainRepair, BuildToolchainError> {
        self.reconcile_inner(None, 0, 3)
    }

    pub fn reconcile_with_context(
        &mut self,
        context: &OperationContext,
    ) -> Result<BuildToolchainRepair, BuildToolchainError> {
        context.set_phase(OperationPhase::Installing);
        self.reconcile_inner(Some(context), 0, 3)
    }

    pub(crate) fn reconcile_with_context_range(
        &mut self,
        context: &OperationContext,
        completed_offset: u64,
        total: u64,
    ) -> Result<BuildToolchainRepair, BuildToolchainError> {
        context.set_phase(OperationPhase::Installing);
        self.reconcile_inner(Some(context), completed_offset, total)
    }

    fn reconcile_inner(
        &mut self,
        context: Option<&OperationContext>,
        completed_offset: u64,
        total: u64,
    ) -> Result<BuildToolchainRepair, BuildToolchainError> {
        let before = self.status();
        let rust_installed = !before.rust_installed;
        let rust_analyzer_installed = !before.rust_analyzer_installed;
        let linux_gnu_target_installed = !before.linux_gnu_target_installed;
        let linux_gnu_linker_installed = !before.linux_gnu_linker_installed;
        let windows_gnu_target_installed = !before.windows_gnu_target_installed;
        let windows_gnu_linker_installed = !before.windows_gnu_linker_installed;

        if rust_installed
            || rust_analyzer_installed
            || linux_gnu_target_installed
            || windows_gnu_target_installed
        {
            report_stage(
                context,
                completed_offset,
                total,
                "Installing Vapor-managed Rust and target components",
            );
            self.rust
                .install_with_output(|stream, process, text| {
                    if let Some(context) = context {
                        context.report_output(OperationOutput {
                            stream,
                            level: crate::ConsoleLevel::Info,
                            process: Some(process.to_owned()),
                            diagnostic: None,
                            raw_payload: None,
                            text: text.to_owned(),
                        });
                    }
                })
                .map_err(BuildToolchainError::Toolchain)?;
        }

        if linux_gnu_linker_installed {
            report_stage(
                context,
                completed_offset + 1,
                total,
                "Installing the Vapor-managed Linux target linker",
            );
            crate::install_linux_gnu_linker(&self.installation)
                .map_err(BuildToolchainError::CrossTargetToolchain)?;
        }

        if windows_gnu_linker_installed {
            report_stage(
                context,
                completed_offset + 2,
                total,
                "Installing the Vapor-managed Windows target linker",
            );
            crate::install_windows_gnu_linker(&self.installation)
                .map_err(BuildToolchainError::CrossTargetToolchain)?;
        }

        report_stage(
            context,
            completed_offset + 3,
            total,
            "Vapor build toolchain ready",
        );
        Ok(BuildToolchainRepair {
            rust_installed,
            rust_analyzer_installed,
            linux_gnu_target_installed,
            linux_gnu_linker_installed,
            windows_gnu_target_installed,
            windows_gnu_linker_installed,
            status: self.status(),
        })
    }
}

fn report_stage(
    context: Option<&OperationContext>,
    completed: u64,
    total: u64,
    message: &str,
) {
    let Some(context) = context else { return };
    context.report_progress(Progress {
        completed,
        total: Some(total),
        unit: "build toolchain stage".to_owned(),
        message: Some(message.to_owned()),
    });
}

#[derive(Debug)]
pub enum BuildToolchainError {
    Installation(crate::InstallationError),
    CrossTargetToolchain(CrossTargetToolchainError),
    Toolchain(ToolchainError),
}

impl fmt::Display for BuildToolchainError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Installation(error) => error.fmt(formatter),
            Self::CrossTargetToolchain(error) => error.fmt(formatter),
            Self::Toolchain(error) => error.fmt(formatter),
        }
    }
}

impl std::error::Error for BuildToolchainError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Installation(error) => Some(error),
            Self::CrossTargetToolchain(error) => Some(error),
            Self::Toolchain(error) => Some(error),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::BuildToolchainStatus;

    fn ready() -> BuildToolchainStatus {
        BuildToolchainStatus {
            rust_installed: true,
            rust_analyzer_installed: true,
            linux_gnu_target_installed: true,
            linux_gnu_linker_installed: true,
            windows_gnu_target_installed: true,
            windows_gnu_linker_installed: true,
        }
    }

    #[test]
    fn build_toolchain_requires_both_declared_targets_and_linkers() {
        assert!(ready().is_ready());

        let mut missing_target = ready();
        missing_target.windows_gnu_target_installed = false;
        assert!(!missing_target.is_ready());

        let mut missing_linker = ready();
        missing_linker.linux_gnu_linker_installed = false;
        assert!(!missing_linker.is_ready());

        let mut missing_editor_component = ready();
        missing_editor_component.rust_analyzer_installed = false;
        assert!(missing_editor_component.is_ready());
    }
}
