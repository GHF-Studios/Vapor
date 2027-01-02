//! Vapor-managed Rust toolchain.
//!
//! Installation and execution use Vapor-owned Rustup/Cargo state rather than
//! the user's ambient Rust toolchain.
//!
//! The toolchain belongs operationally to a Vapor Installation.
//!
//! A deployed/installed Vapor carries its toolchain pin in installation-owned
//! metadata so the installed command can recover its exact managed toolchain
//! without depending on authored source, a remembered source selection, or the
//! process working directory.
//!
//! During source bootstrap, before installation metadata exists, the enclosing
//! Vapor Workspace remains the source of the pin.

use crate::{
    InstallationRootSource, OperationOutputStream, ToolchainPin, VaporInstallation, VaporWorkspace,
    WorkspaceError,
};
use serde::{Deserialize, Serialize};
use std::env;
use std::ffi::OsStr;
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use reqwest::blocking::{Client, Response};

const LOCAL_RUSTUP_DIR: &str = "tools/rustup/bin";

const INSTALLATION_METADATA_DIR: &str = "metadata";
const TOOLCHAIN_METADATA_FILE: &str = "toolchain.toml";
const TOOLCHAIN_METADATA_SCHEMA: u32 = 1;
const RUSTUP_INIT_LINUX_X86_64: &str =
    "https://static.rust-lang.org/rustup/dist/x86_64-unknown-linux-gnu/rustup-init";
const RUSTUP_INIT_WINDOWS_X86_64: &str =
    "https://static.rust-lang.org/rustup/dist/x86_64-pc-windows-gnu/rustup-init.exe";
const MAX_RUSTUP_INIT_BYTES: u64 = 32 * 1024 * 1024;
const MAX_RUSTUP_FAILURE_OUTPUT_BYTES: usize = 8 * 1024;
static NEXT_RUSTUP_STAGE: AtomicU64 = AtomicU64::new(0);
pub const WINDOWS_GNU_TARGET: &str = "x86_64-pc-windows-gnullvm";
pub const LINUX_GNU_TARGET: &str = "x86_64-unknown-linux-gnu";
pub const DEVELOPER_TARGETS: &[&str] = &[LINUX_GNU_TARGET, WINDOWS_GNU_TARGET];

fn rustup_command_with_root(
    rustup: &Path,
    arguments: &[&str],
    data_root: &Path,
    rustup_home: &Path,
    cargo_home: &Path,
) -> Result<Command, ToolchainError> {
    let mut command = crate::managed_process::background_command(
        crate::managed_process::external_process_path(rustup),
    );
    command
        .args(arguments)
        .env(
            "RUSTUP_HOME",
            crate::managed_process::external_process_path(rustup_home),
        )
        .env(
            "CARGO_HOME",
            crate::managed_process::external_process_path(cargo_home),
        );
    let temporary = crate::VaporRootLayout::from_root(data_root.to_path_buf()).temporary();
    crate::managed_process::configure_vapor_temp_directory(&mut command, data_root).map_err(
        |source| ToolchainError::Io {
            path: temporary,
            source,
        },
    )?;
    Ok(command)
}

/// Rust toolchain identity and roots applied to a Vapor-managed child process.
///
/// Discovery and cache ownership stay with the caller. This type keeps the
/// executable-selection environment consistent across Cargo operations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RustToolchainCommandEnvironment {
    vapor_home: PathBuf,
    data_root: PathBuf,
    cargo_home: PathBuf,
    rustup_home: PathBuf,
    toolchain: std::ffi::OsString,
    rustc: PathBuf,
    rustdoc: PathBuf,
}

impl RustToolchainCommandEnvironment {
    pub fn new(
        vapor_home: impl Into<PathBuf>,
        data_root: impl Into<PathBuf>,
        cargo_home: impl Into<PathBuf>,
        rustup_home: impl Into<PathBuf>,
        toolchain: impl Into<std::ffi::OsString>,
        rustc: impl Into<PathBuf>,
        rustdoc: impl Into<PathBuf>,
    ) -> Self {
        Self {
            vapor_home: vapor_home.into(),
            data_root: data_root.into(),
            cargo_home: cargo_home.into(),
            rustup_home: rustup_home.into(),
            toolchain: toolchain.into(),
            rustc: rustc.into(),
            rustdoc: rustdoc.into(),
        }
    }

    fn temporary_directory(&self) -> PathBuf {
        crate::VaporRootLayout::from_root(self.data_root.clone()).temporary()
    }

    /// Ensure the selected root's temporary directory exists and is not a
    /// symlink that redirects compiler output outside Vapor.
    pub fn ensure_temporary_directory(&self) -> io::Result<PathBuf> {
        let path = self.temporary_directory();
        match fs::symlink_metadata(&path) {
            Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_dir() => {
                Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!(
                        "Vapor temporary path is not a real directory: {}",
                        path.display()
                    ),
                ))
            }
            Ok(_) => Ok(path),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                fs::create_dir_all(&path)?;
                Ok(path)
            }
            Err(error) => Err(error),
        }
    }

    /// Apply Vapor's chosen Rust tools and remove ambient compiler wrappers.
    pub fn apply_to(&self, command: &mut Command) {
        let configured_environment = command
            .get_envs()
            .filter(|(name, _)| {
                name.to_str()
                    .is_some_and(is_managed_build_environment_variable)
            })
            .map(|(name, _)| name.to_owned())
            .collect::<Vec<_>>();
        for name in configured_environment {
            command.env_remove(name);
        }
        for (name, _) in env::vars_os() {
            if name
                .to_str()
                .is_some_and(is_managed_build_environment_variable)
            {
                command.env_remove(name);
            }
        }
        let host = crate::HostTarget::current().ok();
        let host_target = host
            .and_then(|target| target.rustup_host_triple())
            .unwrap_or("unsupported-host");
        let runtime_target = host
            .map(|target| target.triple())
            .unwrap_or("unsupported-host");
        if let Some(current_dir) = command.get_current_dir() {
            command.current_dir(crate::managed_process::external_process_path(current_dir));
        }
        let target_directory =
            crate::cargo::core_cargo_target_dir(&self.data_root, host_target, runtime_target)
                .expect("managed Cargo host and runtime target form a safe build-cache path");
        let temporary = self.temporary_directory();
        command
            .env(
                crate::VAPOR_INSTALL_ROOT_ENV,
                crate::managed_process::external_process_path(&self.vapor_home),
            )
            .env(
                "CARGO_HOME",
                crate::managed_process::external_process_path(&self.cargo_home),
            )
            .env(
                "RUSTUP_HOME",
                crate::managed_process::external_process_path(&self.rustup_home),
            )
            .env("RUSTUP_TOOLCHAIN", &self.toolchain)
            .env(
                "RUSTC",
                crate::managed_process::external_process_path(&self.rustc),
            )
            .env(
                "RUSTDOC",
                crate::managed_process::external_process_path(&self.rustdoc),
            )
            .env(
                "CARGO_TARGET_DIR",
                crate::managed_process::external_process_path(&target_directory),
            )
            .env(
                vapor_product_layout::VAPOR_ROOT_ENV,
                crate::managed_process::external_process_path(&self.data_root),
            )
            .env_remove("RUSTC_WRAPPER")
            .env_remove("RUSTC_WORKSPACE_WRAPPER");

        // Compiler/build-script temp files can be large and are part of the
        // selected Vapor root just like Cargo's target directory. Keep child
        // tools from silently spilling them into the host's default temp area.
        let process_temporary = crate::managed_process::external_process_path(&temporary);
        command
            .env("TMPDIR", &process_temporary)
            .env("TEMP", &process_temporary)
            .env("TMP", &process_temporary);
    }
}

pub(crate) fn is_managed_build_environment_variable(name: &str) -> bool {
    let name = name.to_ascii_uppercase();
    matches!(
        name.as_str(),
        "VAPOR_HOME"
            | "VAPOR_INSTALL_ROOT"
            | "VAPOR_ROOT"
            | "CARGO_HOME"
            | "RUSTUP_HOME"
            | "RUSTUP_TOOLCHAIN"
            | "RUSTC"
            | "RUSTDOC"
            | "PATH"
            | "RUSTFLAGS"
            | "RUSTDOCFLAGS"
            | "CARGO_ENCODED_RUSTFLAGS"
            | "CARGO_ENCODED_RUSTDOCFLAGS"
            | "CARGO_BUILD_TARGET"
            | "CARGO_TARGET_DIR"
            | "CARGO_INCREMENTAL"
            | "RUSTC_BOOTSTRAP"
            | "RUSTC_WRAPPER"
            | "RUSTC_WORKSPACE_WRAPPER"
            | "CC"
            | "CXX"
            | "AR"
            | "CFLAGS"
            | "CXXFLAGS"
            | "ARFLAGS"
            | "CARGO_BUILD_RUSTC"
            | "CARGO_BUILD_RUSTDOC"
            | "TMPDIR"
            | "TEMP"
            | "TMP"
    ) || name.starts_with("CARGO_PROFILE_")
        || (name.starts_with("CARGO_TARGET_")
            && ["_RUSTFLAGS", "_LINKER", "_AR", "_RUNNER"]
                .iter()
                .any(|suffix| name.ends_with(suffix)))
        || ["CC_", "CXX_", "AR_", "CFLAGS_", "CXXFLAGS_", "ARFLAGS_"]
            .iter()
            .any(|prefix| name.starts_with(prefix))
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct InstallationToolchainMetadata {
    schema: u32,
    channel: String,
    version: String,
    date: String,
}

#[derive(Debug, Clone)]
pub struct ManagedToolchain {
    /// Source Workspace associated with this toolchain construction.
    ///
    /// For source-driven development this is the actual Vapor Workspace.
    ///
    /// When an installed Vapor reconstructs its toolchain solely from packaged
    /// Installation metadata, no source Workspace is required; the Installation
    /// root is used as the neutral operational anchor for this legacy field.
    pub workspace_root: PathBuf,

    pub vapor_home: PathBuf,
    pub data_root: PathBuf,
    pub installation_source: InstallationRootSource,

    pub rustup_home: PathBuf,
    pub cargo_home: PathBuf,
    /// Rust compiler host triple selected by the pinned toolchain (for example
    /// Windows MSVC even when Vapor itself uses the GNU/LLVM ABI).
    pub host_triple: &'static str,
    /// Runtime target used by this Vapor installation's native operations.
    pub build_target: &'static str,

    pub pin: ToolchainPin,

    pub cargo_path: PathBuf,
    pub rustc_path: PathBuf,
    pub rust_analyzer_path: PathBuf,
}

impl ManagedToolchain {
    /// Read the toolchain pin owned by an installed Vapor App Instance.
    ///
    /// This is shared by operations that execute installation-bundled tools
    /// directly and therefore must honor the same metadata as the managed
    /// developer toolchain without inheriting its separate Vapor roots.
    pub fn installation_pin(
        installation: &VaporInstallation,
    ) -> Result<Option<ToolchainPin>, ToolchainError> {
        read_installation_toolchain_metadata(installation)
    }

    /// Discover the managed toolchain for the current source or installed context.
    ///
    /// The active Installation always owns physical Rust/Cargo state.
    ///
    /// When packaged Installation metadata is available, it supplies the pin.
    /// During source development, an authored Vapor Workspace may still supply
    /// the pin, but never the Installation root.
    pub fn discover() -> Result<Self, ToolchainError> {
        let installation = VaporInstallation::discover().map_err(ToolchainError::Installation)?;

        if let Some(pin) = read_installation_toolchain_metadata(&installation)? {
            return Self::for_installation(&installation, installation.root.clone(), pin);
        }

        // This is the source-oriented entry point. Keep workspace discovery
        // here, where the caller's source context is intentional, rather than
        // allowing installation-scoped operations to inherit ambient CWD.
        let workspace = VaporWorkspace::discover().map_err(ToolchainError::Workspace)?;
        Self::for_installation(
            &installation,
            workspace.root.clone(),
            workspace.manifest.toolchain.clone(),
        )
    }

    /// Discover the toolchain using a caller-selected installation root.
    pub fn discover_for_installation(
        installation: &VaporInstallation,
    ) -> Result<Self, ToolchainError> {
        let metadata_path = installation
            .root
            .join(INSTALLATION_METADATA_DIR)
            .join(TOOLCHAIN_METADATA_FILE);
        let pin = read_installation_toolchain_metadata(installation)?.ok_or(
            ToolchainError::MissingInstallationMetadata {
                path: metadata_path,
            },
        )?;
        Self::for_installation(installation, installation.root.clone(), pin)
    }

    /// Construct the managed toolchain for a known authored Workspace.
    ///
    /// The Workspace supplies authored toolchain intent. The active Vapor
    /// Installation supplies all physical managed-tool storage.
    pub fn for_workspace(workspace: &VaporWorkspace) -> Result<Self, ToolchainError> {
        let installation = VaporInstallation::discover().map_err(ToolchainError::Installation)?;

        Self::for_installation(
            &installation,
            workspace.root.clone(),
            workspace.manifest.toolchain.clone(),
        )
    }

    pub fn for_installation(
        installation: &VaporInstallation,
        workspace_root: PathBuf,
        pin: ToolchainPin,
    ) -> Result<Self, ToolchainError> {
        let vapor_home = installation.root.clone();
        let data_root = installation.vapor_root();

        let root_layout = crate::product_layout::VaporRootLayout::from_root(data_root.clone());
        let rustup_home = root_layout.rustup_home();
        let cargo_home = root_layout.cargo_home();

        let host = current_host_triple()?;
        let build_target = crate::HostTarget::current()
            .map_err(|_| ToolchainError::UnsupportedHost)?
            .triple();

        let toolchain_root = rustup_home
            .join("toolchains")
            .join(format!("{}-{host}", pin.identifier()));

        let bin = toolchain_root.join("bin");

        Ok(Self {
            workspace_root,
            vapor_home,
            data_root,
            installation_source: installation.root_source,
            rustup_home,
            cargo_home,
            host_triple: host,
            build_target,
            pin,
            cargo_path: bin.join(executable_name("cargo")),
            rustc_path: bin.join(executable_name("rustc")),
            rust_analyzer_path: bin.join(executable_name("rust-analyzer")),
        })
    }

    pub fn is_installed(&self) -> bool {
        self.cargo_path.is_file()
            && self.rustc_path.is_file()
            && self.rustup_honors_managed_home(&self.local_rustup_path())
    }

    /// Check whether Rustup has installed the Windows GNU ABI target into this
    /// installation's pinned toolchain.
    pub fn target_is_installed(&self, target: &str) -> bool {
        let Some(toolchain_root) = self.rustc_path.parent().and_then(Path::parent) else {
            return false;
        };
        toolchain_root
            .join("lib/rustlib")
            .join(target)
            .join("lib")
            .is_dir()
    }

    /// Install or repair the pinned toolchain using Rustup as bootstrap.
    ///
    /// Vapor only accepts a Rustup executable that demonstrably honors the
    /// Installation's managed `RUSTUP_HOME`.
    ///
    /// Successful installation also refreshes the Installation's packaged
    /// toolchain metadata so installed Vapor can subsequently recover this pin
    /// without source discovery.
    pub fn install(&self) -> Result<(), ToolchainError> {
        self.install_with_output(|_, _, _| {})
    }

    /// Install or repair the pinned toolchain while forwarding Rustup output.
    ///
    /// Output is line-bounded by the shared managed-process runner and tagged
    /// with the executable name before it reaches the operation stream.
    pub fn install_with_output(
        &self,
        mut report_output: impl FnMut(OperationOutputStream, &str, &str),
    ) -> Result<(), ToolchainError> {
        fs::create_dir_all(&self.rustup_home).map_err(|source| ToolchainError::Io {
            path: self.rustup_home.clone(),
            source,
        })?;

        fs::create_dir_all(&self.cargo_home).map_err(|source| ToolchainError::Io {
            path: self.cargo_home.clone(),
            source,
        })?;

        let rustup = self.ensure_local_rustup(&mut report_output)?;

        let mut install = rustup_command_with_root(
            &rustup,
            &[
                "toolchain",
                "install",
                self.pin.identifier(),
                "--profile",
                "minimal",
                "--no-self-update",
                "--component",
                "rustfmt",
                "--component",
                "clippy",
                "--component",
                "rust-src",
                "--component",
                "rust-analyzer",
            ],
            &self.data_root,
            &self.rustup_home,
            &self.cargo_home,
        )?;
        let status = crate::managed_process::run(&mut install, |stream, text| {
            report_output(stream, "rustup toolchain install", text)
        })
        .map_err(|message| ToolchainError::Process {
            path: rustup.clone(),
            message,
        })?;

        if !status.success() {
            return Err(ToolchainError::RustupFailed {
                path: rustup,
                status,
            });
        }

        for target_name in DEVELOPER_TARGETS {
            let mut target = rustup_command_with_root(
                &rustup,
                &[
                    "target",
                    "add",
                    target_name,
                    "--toolchain",
                    self.pin.identifier(),
                ],
                &self.data_root,
                &self.rustup_home,
                &self.cargo_home,
            )?;
            let status = crate::managed_process::run(&mut target, |stream, text| {
                report_output(stream, "rustup target add", text)
            })
            .map_err(|message| ToolchainError::Process {
                path: rustup.clone(),
                message,
            })?;
            if !status.success() {
                return Err(ToolchainError::RustupFailed {
                    path: rustup.clone(),
                    status,
                });
            }
        }

        if !self.is_installed() {
            return Err(ToolchainError::ToolchainIncomplete {
                cargo: self.cargo_path.clone(),
                rustc: self.rustc_path.clone(),
            });
        }

        for target_name in DEVELOPER_TARGETS {
            if !self.target_is_installed(target_name) {
                return Err(ToolchainError::TargetIncomplete {
                    target: target_name,
                    toolchain: self.pin.version.clone(),
                });
            }
        }

        self.persist_installation_metadata()?;

        Ok(())
    }

    /// Persist the exact managed toolchain pin as Installation metadata.
    ///
    /// This file belongs to the replaceable installation payload, not mutable
    /// local state. Steam/root deployment should package this metadata alongside
    /// the Vapor binaries.
    pub fn persist_installation_metadata(&self) -> Result<PathBuf, ToolchainError> {
        let metadata_root = self.vapor_home.join(INSTALLATION_METADATA_DIR);

        fs::create_dir_all(&metadata_root).map_err(|source| ToolchainError::Io {
            path: metadata_root.clone(),
            source,
        })?;

        let path = metadata_root.join(TOOLCHAIN_METADATA_FILE);

        let metadata = InstallationToolchainMetadata {
            schema: TOOLCHAIN_METADATA_SCHEMA,
            channel: self.pin.channel.clone(),
            version: self.pin.version.clone(),
            date: self.pin.date.clone(),
        };

        let source = toml::to_string_pretty(&metadata).map_err(|error| {
            ToolchainError::InstallationMetadata {
                path: path.clone(),
                message: error.to_string(),
            }
        })?;

        fs::write(&path, source).map_err(|source| ToolchainError::Io {
            path: path.clone(),
            source,
        })?;

        Ok(path)
    }

    /// Construct any child process with the Vapor-managed Rust toolchain environment.
    ///
    /// This is used when an operation is authored by another subsystem (for example,
    /// a Platform Server repository script) but every Cargo/Rust process spawned by
    /// that operation must still use Vapor's managed toolchain.
    pub fn command(&self, program: impl AsRef<OsStr>) -> Result<Command, ToolchainError> {
        if !self.is_installed() {
            return Err(ToolchainError::ToolchainNotInstalled {
                version: self.pin.version.clone(),
                expected: self.cargo_path.clone(),
            });
        }

        let bin = self
            .cargo_path
            .parent()
            .ok_or_else(|| ToolchainError::BinaryHasNoParent {
                path: self.cargo_path.clone(),
            })?;

        let mut paths = vec![bin.to_path_buf()];

        if let Some(existing) = env::var_os("PATH") {
            paths.extend(env::split_paths(&existing));
        }

        let path = env::join_paths(paths).map_err(ToolchainError::JoinPaths)?;

        let mut command = crate::managed_process::background_command(program);
        let environment = RustToolchainCommandEnvironment::new(
            &self.vapor_home,
            &self.data_root,
            &self.cargo_home,
            &self.rustup_home,
            self.pin.identifier(),
            &self.rustc_path,
            self.rustc_path.with_file_name(executable_name("rustdoc")),
        );
        let temporary =
            environment
                .ensure_temporary_directory()
                .map_err(|source| ToolchainError::Io {
                    path: crate::VaporRootLayout::from_root(self.data_root.clone()).temporary(),
                    source,
                })?;
        environment.apply_to(&mut command);
        command
            .env("TMPDIR", &temporary)
            .env("TEMP", &temporary)
            .env("TMP", &temporary);
        command.env("PATH", path);

        Ok(command)
    }

    /// Construct Cargo with the Vapor-managed toolchain environment.
    pub fn cargo_command(&self) -> Result<Command, ToolchainError> {
        self.command(&self.cargo_path)
    }

    fn local_rustup_path(&self) -> PathBuf {
        self.data_root
            .join(LOCAL_RUSTUP_DIR)
            .join(executable_name("rustup"))
    }

    fn ensure_local_rustup(
        &self,
        report_output: &mut impl FnMut(OperationOutputStream, &str, &str),
    ) -> Result<PathBuf, ToolchainError> {
        let local = self.local_rustup_path();
        if self.rustup_honors_managed_home(&local) {
            return Ok(local);
        }

        let host = current_host_triple()?;
        let url = rustup_init_url(host).ok_or(ToolchainError::UnsupportedHost)?;
        report_output(
            OperationOutputStream::Stdout,
            "rustup-init",
            "Downloading the Vapor-managed Rustup bootstrap",
        );

        fs::create_dir_all(&self.rustup_home).map_err(|source| ToolchainError::Io {
            path: self.rustup_home.clone(),
            source,
        })?;
        fs::create_dir_all(&self.cargo_home).map_err(|source| ToolchainError::Io {
            path: self.cargo_home.clone(),
            source,
        })?;

        let downloads = crate::VaporRootLayout::from_root(self.data_root.clone())
            .download_cache()
            .join("toolchains");
        fs::create_dir_all(&downloads).map_err(|source| ToolchainError::Io {
            path: downloads.clone(),
            source,
        })?;
        // Rustup dispatches by argv[0]. Keep the downloaded bootstrap's
        // canonical executable name even while it is staged privately.
        let initializer_directory = unique_stage_directory(&downloads, "rustup-init")?;
        let initializer = initializer_directory.join(executable_name("rustup-init"));

        let result = (|| {
            download_rustup_initializer(url, &initializer)?;
            make_executable(&initializer)?;

            let mut install = crate::managed_process::background_command(&initializer);
            install
                .args([
                    "-y",
                    "--no-modify-path",
                    "--profile",
                    "minimal",
                    "--default-toolchain",
                    self.pin.identifier(),
                    "--default-host",
                    host,
                ])
                .env("RUSTUP_HOME", &self.rustup_home)
                .env("CARGO_HOME", &self.cargo_home);
            crate::managed_process::configure_vapor_temp_directory(&mut install, &self.data_root)
                .map_err(|source| ToolchainError::Io {
                path: crate::VaporRootLayout::from_root(self.data_root.clone()).temporary(),
                source,
            })?;
            let mut failure_output = String::new();
            let status = crate::managed_process::run(&mut install, |stream, text| {
                if failure_output.len() < MAX_RUSTUP_FAILURE_OUTPUT_BYTES {
                    let stream_name = match &stream {
                        OperationOutputStream::Stdout => "stdout",
                        OperationOutputStream::Stderr => "stderr",
                    };
                    let entry = format!("[{stream_name}] {text}\n");
                    let remaining = MAX_RUSTUP_FAILURE_OUTPUT_BYTES - failure_output.len();
                    let end = entry
                        .char_indices()
                        .take_while(|(index, character)| *index + character.len_utf8() <= remaining)
                        .map(|(index, character)| index + character.len_utf8())
                        .last()
                        .unwrap_or(0);
                    failure_output.push_str(&entry[..end]);
                }
                report_output(stream, "rustup-init", text)
            })
            .map_err(|message| ToolchainError::Process {
                path: initializer.clone(),
                message,
            })?;
            if !status.success() {
                let detail = if failure_output.is_empty() {
                    "no output was captured".to_owned()
                } else {
                    format!("output:\n{}", failure_output.trim_end())
                };
                return Err(ToolchainError::RustupBootstrap(format!(
                    "initializer `{}` exited with {status}; {detail}",
                    initializer.display()
                )));
            }

            let cargo_rustup = self.cargo_home.join("bin").join(executable_name("rustup"));
            if !fs::symlink_metadata(&cargo_rustup)
                .is_ok_and(|metadata| metadata.file_type().is_file())
            {
                return Err(ToolchainError::RustupBootstrap(format!(
                    "rustup-init succeeded but did not create `{}`",
                    cargo_rustup.display()
                )));
            }
            install_managed_executable(&cargo_rustup, &local)?;

            if !self.rustup_honors_managed_home(&local) {
                return Err(ToolchainError::RustupUnavailable { expected: local });
            }
            Ok(self.local_rustup_path())
        })();

        let _ = fs::remove_dir_all(&initializer_directory);
        result
    }

    fn rustup_honors_managed_home(&self, rustup: &Path) -> bool {
        let Ok(output) = crate::managed_process::background_command(rustup)
            .args(["show", "home"])
            .env("RUSTUP_HOME", &self.rustup_home)
            .env("CARGO_HOME", &self.cargo_home)
            .output()
        else {
            return false;
        };

        if !output.status.success() {
            return false;
        }

        let reported_home = PathBuf::from(String::from_utf8_lossy(&output.stdout).trim());

        reported_home == self.rustup_home
    }
}

fn rustup_init_url(host: &str) -> Option<&'static str> {
    match host {
        "x86_64-unknown-linux-gnu" => Some(RUSTUP_INIT_LINUX_X86_64),
        // The Windows bootstrap executable is built for GNU, while it installs
        // the selected MSVC Rust host toolchain using --default-host.
        "x86_64-pc-windows-msvc" => Some(RUSTUP_INIT_WINDOWS_X86_64),
        _ => None,
    }
}

fn download_rustup_initializer(url: &str, destination: &Path) -> Result<(), ToolchainError> {
    let client = Client::builder()
        .user_agent("Vapor managed Rust toolchain")
        .connect_timeout(Duration::from_secs(15))
        .timeout(Duration::from_secs(5 * 60))
        .redirect(reqwest::redirect::Policy::limited(5))
        .build()
        .map_err(|error| ToolchainError::RustupBootstrap(error.to_string()))?;
    let mut response = client
        .get(url)
        .send()
        .and_then(Response::error_for_status)
        .map_err(|error| ToolchainError::RustupBootstrap(error.to_string()))?;
    if response.url().scheme() != "https"
        || response.url().host_str() != Some("static.rust-lang.org")
    {
        return Err(ToolchainError::RustupBootstrap(
            "Rustup bootstrap resolved outside the pinned HTTPS origin".to_owned(),
        ));
    }
    if response
        .content_length()
        .is_some_and(|length| length > MAX_RUSTUP_INIT_BYTES)
    {
        return Err(ToolchainError::RustupBootstrap(format!(
            "Rustup bootstrap exceeds the {}-byte download limit",
            MAX_RUSTUP_INIT_BYTES
        )));
    }

    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(destination)
        .map_err(|source| ToolchainError::Io {
            path: destination.to_path_buf(),
            source,
        })?;
    let bytes = io::copy(
        &mut response.by_ref().take(MAX_RUSTUP_INIT_BYTES + 1),
        &mut file,
    )
    .map_err(|source| ToolchainError::Io {
        path: destination.to_path_buf(),
        source,
    })?;
    if bytes == 0 || bytes > MAX_RUSTUP_INIT_BYTES {
        return Err(ToolchainError::RustupBootstrap(format!(
            "Rustup bootstrap download has an invalid size ({bytes} bytes)"
        )));
    }
    file.sync_all().map_err(|source| ToolchainError::Io {
        path: destination.to_path_buf(),
        source,
    })
}

fn install_managed_executable(source: &Path, destination: &Path) -> Result<(), ToolchainError> {
    let parent = destination
        .parent()
        .ok_or_else(|| ToolchainError::RustupBootstrap("Rustup path has no parent".to_owned()))?;
    fs::create_dir_all(parent).map_err(|source| ToolchainError::Io {
        path: parent.to_path_buf(),
        source,
    })?;
    let staged = unique_stage_path(parent, "rustup");
    let result = (|| {
        let mut source_file = File::open(source).map_err(|error| ToolchainError::Io {
            path: source.to_path_buf(),
            source: error,
        })?;
        let mut staged_file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&staged)
            .map_err(|source| ToolchainError::Io {
                path: staged.clone(),
                source,
            })?;
        io::copy(&mut source_file, &mut staged_file).map_err(|source| ToolchainError::Io {
            path: staged.clone(),
            source,
        })?;
        staged_file
            .sync_all()
            .map_err(|source| ToolchainError::Io {
                path: staged.clone(),
                source,
            })?;
        drop(staged_file);
        make_executable(&staged)?;

        #[cfg(windows)]
        if fs::symlink_metadata(destination).is_ok() {
            fs::remove_file(destination).map_err(|source| ToolchainError::Io {
                path: destination.to_path_buf(),
                source,
            })?;
        }

        fs::rename(&staged, destination).map_err(|source| ToolchainError::Io {
            path: destination.to_path_buf(),
            source,
        })
    })();
    if result.is_err() {
        let _ = fs::remove_file(&staged);
    }
    result
}

fn make_executable(path: &Path) -> Result<(), ToolchainError> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut permissions = fs::metadata(path)
            .map_err(|source| ToolchainError::Io {
                path: path.to_path_buf(),
                source,
            })?
            .permissions();
        permissions.set_mode(permissions.mode() | 0o755);
        fs::set_permissions(path, permissions).map_err(|source| ToolchainError::Io {
            path: path.to_path_buf(),
            source,
        })?;
    }
    Ok(())
}

fn unique_stage_path(parent: &Path, label: &str) -> PathBuf {
    let sequence = NEXT_RUSTUP_STAGE.fetch_add(1, Ordering::Relaxed);
    parent.join(format!(
        ".{label}-{}-{sequence}.staging{}",
        std::process::id(),
        env::consts::EXE_SUFFIX
    ))
}

fn unique_stage_directory(parent: &Path, label: &str) -> Result<PathBuf, ToolchainError> {
    loop {
        let sequence = NEXT_RUSTUP_STAGE.fetch_add(1, Ordering::Relaxed);
        let path = parent.join(format!(
            ".{label}-{}-{sequence}.staging",
            std::process::id()
        ));
        match fs::create_dir(&path) {
            Ok(()) => return Ok(path),
            Err(source) if source.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(source) => return Err(ToolchainError::Io { path, source }),
        }
    }
}

fn read_installation_toolchain_metadata(
    installation: &VaporInstallation,
) -> Result<Option<ToolchainPin>, ToolchainError> {
    let path = installation
        .root
        .join(INSTALLATION_METADATA_DIR)
        .join(TOOLCHAIN_METADATA_FILE);

    if !path.is_file() {
        return Ok(None);
    }

    let source = fs::read_to_string(&path).map_err(|source| ToolchainError::Io {
        path: path.clone(),
        source,
    })?;

    let metadata: InstallationToolchainMetadata =
        toml::from_str(&source).map_err(|error| ToolchainError::InstallationMetadata {
            path: path.clone(),
            message: error.to_string(),
        })?;

    if metadata.schema != TOOLCHAIN_METADATA_SCHEMA {
        return Err(ToolchainError::InstallationMetadata {
            path,
            message: format!(
                "unsupported toolchain metadata schema {}; this Vapor supports {}",
                metadata.schema, TOOLCHAIN_METADATA_SCHEMA,
            ),
        });
    }

    Ok(Some(ToolchainPin {
        channel: metadata.channel,
        version: metadata.version,
        date: metadata.date,
    }))
}

fn executable_name(stem: &str) -> String {
    format!("{stem}{}", env::consts::EXE_SUFFIX)
}

fn current_host_triple() -> Result<&'static str, ToolchainError> {
    crate::HostTarget::current()
        .map_err(|_| ToolchainError::UnsupportedHost)?
        .rustup_host_triple()
        .ok_or(ToolchainError::UnsupportedHost)
}

#[derive(Debug)]
pub enum ToolchainError {
    Installation(crate::InstallationError),

    Workspace(WorkspaceError),

    InstallationMetadata {
        path: PathBuf,
        message: String,
    },

    MissingInstallationMetadata {
        path: PathBuf,
    },

    Io {
        path: PathBuf,
        source: io::Error,
    },

    UnsupportedHost,

    RustupUnavailable {
        expected: PathBuf,
    },

    RustupBootstrap(String),

    RustupFailed {
        path: PathBuf,
        status: ExitStatus,
    },

    Process {
        path: PathBuf,
        message: String,
    },

    ToolchainNotInstalled {
        version: String,
        expected: PathBuf,
    },

    ToolchainIncomplete {
        cargo: PathBuf,
        rustc: PathBuf,
    },

    TargetIncomplete {
        target: &'static str,
        toolchain: String,
    },

    BinaryHasNoParent {
        path: PathBuf,
    },

    JoinPaths(env::JoinPathsError),
}

impl fmt::Display for ToolchainError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Installation(error) => error.fmt(formatter),

            Self::Workspace(error) => error.fmt(formatter),

            Self::InstallationMetadata { path, message } => {
                write!(
                    formatter,
                    "invalid Vapor Installation toolchain metadata `{}`: {message}",
                    path.display()
                )
            }

            Self::MissingInstallationMetadata { path } => write!(
                formatter,
                "this Vapor installation is missing its packaged Rust toolchain pin (`{}`); verify or reinstall the Vapor app files",
                path.display()
            ),

            Self::Io { path, source } => {
                write!(formatter, "failed to access `{}`: {source}", path.display())
            }

            Self::UnsupportedHost => {
                write!(
                    formatter,
                    "this host is not yet supported by the Vapor-managed toolchain"
                )
            }

            Self::RustupUnavailable { expected } => {
                write!(
                    formatter,
                    "Vapor could not provision a usable managed Rustup at `{}`",
                    expected.display()
                )
            }

            Self::RustupBootstrap(message) => {
                write!(formatter, "Vapor Rustup bootstrap failed: {message}")
            }

            Self::RustupFailed { path, status } => {
                write!(
                    formatter,
                    "Rustup `{}` failed with {status}",
                    path.display()
                )
            }

            Self::Process { path, message } => {
                write!(
                    formatter,
                    "managed process `{}` failed: {message}",
                    path.display()
                )
            }

            Self::ToolchainNotInstalled { version, expected } => {
                write!(
                    formatter,
                    "Vapor-managed Rust {version} is not installed; expected Cargo \
                     at `{}`; use the Vapor Installer to complete Developer setup",
                    expected.display()
                )
            }

            Self::ToolchainIncomplete { cargo, rustc } => {
                write!(
                    formatter,
                    "toolchain installation completed but Cargo/Rustc are missing (`{}`, `{}`)",
                    cargo.display(),
                    rustc.display()
                )
            }

            Self::TargetIncomplete { target, toolchain } => {
                write!(
                    formatter,
                    "Rust {toolchain} was installed but target {target} is missing"
                )
            }

            Self::BinaryHasNoParent { path } => {
                write!(
                    formatter,
                    "toolchain binary `{}` has no parent directory",
                    path.display()
                )
            }

            Self::JoinPaths(error) => {
                write!(
                    formatter,
                    "failed to construct Vapor toolchain PATH: {error}"
                )
            }
        }
    }
}

impl std::error::Error for ToolchainError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Installation(error) => Some(error),

            Self::Workspace(error) => Some(error),

            Self::Io { source, .. } => Some(source),

            Self::JoinPaths(error) => Some(error),

            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        ManagedToolchain, RustToolchainCommandEnvironment, ToolchainError, rustup_command_with_root,
    };
    use crate::VaporInstallation;
    use std::{
        collections::BTreeMap,
        ffi::{OsStr, OsString},
        fs,
        process::Command,
    };

    #[test]
    fn temporary_directory_is_created_inside_the_selected_root_and_rejects_symlinks() {
        let temporary = tempfile::tempdir().expect("temporary root");
        let root = temporary.path().join("vapor");
        fs::create_dir_all(&root).expect("create Vapor root");
        let environment = RustToolchainCommandEnvironment::new(
            root.join("apps/vapor"),
            &root,
            root.join("tools/cargo/home"),
            root.join("tools/rustup/home"),
            "1.97.0",
            root.join("tools/rustup/home/bin/rustc"),
            root.join("tools/rustup/home/bin/rustdoc"),
        );

        let temporary_path = environment
            .ensure_temporary_directory()
            .expect("create managed temporary directory");
        assert_eq!(temporary_path, root.join("tmp"));
        assert!(temporary_path.is_dir());

        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            let external = temporary.path().join("external-temp");
            fs::create_dir_all(&external).expect("create external target");
            fs::remove_dir(&temporary_path).expect("remove managed temp directory");
            symlink(&external, &temporary_path).expect("replace with symlink");
            assert!(environment.ensure_temporary_directory().is_err());
        }
    }

    #[test]
    fn rustup_install_commands_create_and_use_selected_root_temp_directory() {
        let temporary = tempfile::tempdir().expect("temporary root");
        let root = temporary.path().join("Vapor Root");
        fs::create_dir_all(&root).expect("create selected Vapor root");
        let rustup_home = root.join("tools/rustup/home");
        let cargo_home = root.join("tools/cargo/home");

        let command = rustup_command_with_root(
            &root.join("tools/rustup/home/bin/rustup"),
            &["target", "add", "x86_64-pc-windows-gnu"],
            &root,
            &rustup_home,
            &cargo_home,
        )
        .expect("configure root-owned Rustup command");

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
        assert_eq!(
            command.get_envs().find(|(name, _)| *name == "RUSTUP_HOME"),
            Some((
                std::ffi::OsStr::new("RUSTUP_HOME"),
                Some(rustup_home.as_os_str())
            ))
        );
        assert_eq!(
            command.get_envs().find(|(name, _)| *name == "CARGO_HOME"),
            Some((
                std::ffi::OsStr::new("CARGO_HOME"),
                Some(cargo_home.as_os_str())
            ))
        );
    }

    #[test]
    fn rust_toolchain_environment_sets_pinned_paths_and_removes_wrappers() {
        let environment = RustToolchainCommandEnvironment::new(
            "/vapor/app",
            "/vapor/user-data",
            "/vapor/tools/cargo/home",
            "/vapor/tools/rustup/home",
            "1.97.0-x86_64-unknown-linux-gnu",
            "/vapor/tools/rustup/home/toolchains/1.97.0/bin/rustc",
            "/vapor/tools/rustup/home/toolchains/1.97.0/bin/rustdoc",
        );
        let mut command = Command::new("cargo");
        command
            .env("VAPOR_HOME", "/ambient/legacy-home")
            .env("RUSTC_WRAPPER", "/ambient/wrapper")
            .env("RUSTC_WORKSPACE_WRAPPER", "/ambient/workspace-wrapper");

        environment.apply_to(&mut command);

        let variables = command
            .get_envs()
            .map(|(key, value)| (key.to_owned(), value.map(OsStr::to_owned)))
            .collect::<BTreeMap<OsString, Option<OsString>>>();
        assert_eq!(
            variables.get(OsStr::new("VAPOR_INSTALL_ROOT")),
            Some(&Some("/vapor/app".into()))
        );
        assert_eq!(variables.get(OsStr::new("VAPOR_HOME")), Some(&None));
        assert_eq!(
            variables.get(OsStr::new("VAPOR_ROOT")),
            Some(&Some("/vapor/user-data".into()))
        );
        assert_eq!(
            variables.get(OsStr::new("CARGO_HOME")),
            Some(&Some("/vapor/tools/cargo/home".into()))
        );
        assert_eq!(
            variables.get(OsStr::new("RUSTUP_HOME")),
            Some(&Some("/vapor/tools/rustup/home".into()))
        );
        assert_eq!(
            variables.get(OsStr::new("RUSTUP_TOOLCHAIN")),
            Some(&Some("1.97.0-x86_64-unknown-linux-gnu".into()))
        );
        assert_eq!(
            variables.get(OsStr::new("RUSTC")),
            Some(&Some(
                "/vapor/tools/rustup/home/toolchains/1.97.0/bin/rustc".into()
            ))
        );
        assert_eq!(
            variables.get(OsStr::new("RUSTDOC")),
            Some(&Some(
                "/vapor/tools/rustup/home/toolchains/1.97.0/bin/rustdoc".into()
            ))
        );
        for variable in ["TMPDIR", "TEMP", "TMP"] {
            assert_eq!(
                variables.get(OsStr::new(variable)),
                Some(&Some("/vapor/user-data/tmp".into()))
            );
        }
        assert_eq!(variables.get(OsStr::new("RUSTC_WRAPPER")), Some(&None));
        assert_eq!(
            variables.get(OsStr::new("RUSTC_WORKSPACE_WRAPPER")),
            Some(&None)
        );
    }

    #[test]
    fn rust_toolchain_environment_normalizes_windows_paths_for_child_processes() {
        let environment = RustToolchainCommandEnvironment::new(
            r"\\?\D:\Vapor\apps\vapor",
            r"\\?\D:\Vapor\userdata",
            r"\\?\D:\Vapor\tools\cargo\home",
            r"\\?\D:\Vapor\tools\rustup\home",
            "1.97.0-x86_64-pc-windows-gnu",
            r"\\?\D:\Vapor\tools\rustup\home\toolchains\1.97.0\bin\rustc.exe",
            r"\\?\D:\Vapor\tools\rustup\home\toolchains\1.97.0\bin\rustdoc.exe",
        );
        let mut command = Command::new("cargo.exe");
        command.current_dir(r"\\?\D:\Vapor\sources\Vapor-Client");

        environment.apply_to(&mut command);

        assert_eq!(
            command.get_current_dir(),
            Some(std::path::Path::new(r"D:\Vapor\sources\Vapor-Client"))
        );
        for variable in [
            "VAPOR_INSTALL_ROOT",
            "VAPOR_ROOT",
            "CARGO_HOME",
            "RUSTUP_HOME",
            "RUSTC",
            "RUSTDOC",
            "CARGO_TARGET_DIR",
            "TMPDIR",
            "TEMP",
            "TMP",
        ] {
            let value = command
                .get_envs()
                .find(|(name, _)| *name == variable)
                .and_then(|(_, value)| value)
                .expect("managed path is configured")
                .to_string_lossy();
            assert!(
                !value.starts_with(r"\\?\"),
                "{variable} must use a child-process-compatible path, got {value}"
            );
        }
    }

    #[test]
    fn selected_installation_supplies_the_toolchain_root() {
        let root = std::env::temp_dir().join(format!(
            "vapor-explicit-installation-{}-{}",
            std::process::id(),
            unique_suffix()
        ));
        let metadata = root.join("metadata/toolchain.toml");
        fs::create_dir_all(metadata.parent().expect("metadata parent"))
            .expect("create installation metadata directory");
        fs::write(
            &metadata,
            "schema = 1\nchannel = \"stable\"\nversion = \"1.97.0\"\ndate = \"2026-01-01\"\n",
        )
        .expect("write installation toolchain metadata");
        fs::write(
            root.join("Vapor-Home.toml"),
            "schema = 1\n\n[home]\nproduct = \"ghf-studios/vapor\"\n",
        )
        .expect("write Vapor home marker");

        let installation = VaporInstallation::from_explicit_root(root.clone())
            .expect("construct explicit installation context");
        let toolchain = ManagedToolchain::discover_for_installation(&installation)
            .expect("discover toolchain for selected installation");

        assert_eq!(
            toolchain.vapor_home,
            fs::canonicalize(&root).expect("canonicalize test home")
        );
        assert_eq!(
            toolchain.installation_source,
            crate::InstallationRootSource::Explicit
        );

        fs::remove_dir_all(&installation.root).expect("remove test installation");
    }

    #[test]
    fn installed_toolchain_discovery_does_not_borrow_the_process_workspace() {
        let root = std::env::temp_dir().join(format!(
            "vapor-installation-without-pin-{}-{}",
            std::process::id(),
            unique_suffix()
        ));
        fs::create_dir_all(&root).expect("create app root");
        fs::write(
            root.join("Vapor-Home.toml"),
            "schema = 1\n\n[home]\nproduct = \"ghf-studios/vapor\"\n",
        )
        .expect("write Vapor home marker");

        let installation = VaporInstallation::from_explicit_root(root.clone())
            .expect("construct explicit installation context");
        let result = ManagedToolchain::discover_for_installation(&installation);

        assert!(matches!(
            result,
            Err(ToolchainError::MissingInstallationMetadata { .. })
        ));

        fs::remove_dir_all(&installation.root).expect("remove test installation");
    }

    fn unique_suffix() -> u128 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("system clock after UNIX epoch")
            .as_nanos()
    }
}
