//! Vapor app and User Data shell environment reporting.
//!
//! The SDK executes Rust/Cargo through explicit paths and process-local
//! environment variables. This module reports the equivalent app-root shell
//! setup for humans and future GUI frontends.

use std::path::PathBuf;

use crate::toolchain::{RUSTUP_BIN_DIR, RUSTUP_DIR, ToolchainStatusError, toolchain_status};

const BIN_DIR: &str = "bin";

/// Environment commands for app-root shell/tool discovery.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EnvironmentCommand {
    /// Show the app-root shell environment Vapor expects humans to activate.
    Status,
}

/// Report for Vapor's app-root shell environment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnvironmentReport {
    pub installation_root: PathBuf,
    pub vapor_root: PathBuf,
    pub activation_script: PathBuf,
    pub cargo_home: PathBuf,
    pub rustup_home: PathBuf,
    pub steam_home: PathBuf,
    pub path_entries: Vec<PathBuf>,
}

/// Inspect the app-root shell environment without mutating local state.
pub fn environment_status() -> Result<EnvironmentReport, ToolchainStatusError> {
    let toolchain = toolchain_status()?;
    let installation_root = toolchain.installation_root;
    let vapor_root = toolchain.vapor_root;
    let cargo_bin = toolchain.cargo_home.join(BIN_DIR);
    let toolchain_bin = toolchain.toolchain_root.join(BIN_DIR);
    let rustup_bin = vapor_root.join(RUSTUP_DIR).join(RUSTUP_BIN_DIR);
    let steamcmd = vapor_core::VaporRootLayout::from_root(vapor_root.clone()).steamcmd();

    Ok(EnvironmentReport {
        activation_script: installation_root.join(activation_script_name()),
        vapor_root,
        cargo_home: toolchain.cargo_home,
        rustup_home: toolchain.rustup_home,
        steam_home: steamcmd.clone(),
        path_entries: vec![
            installation_root.clone(),
            installation_root.join(BIN_DIR),
            toolchain_bin,
            cargo_bin,
            rustup_bin,
            steamcmd,
        ],
        installation_root,
    })
}

fn activation_script_name() -> &'static str {
    if cfg!(windows) {
        "vapor_env.cmd"
    } else {
        "vapor_env.sh"
    }
}
