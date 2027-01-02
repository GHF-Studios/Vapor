use crate::discovery::EnvironmentPaths;
use std::{
    env,
    ffi::{OsStr, OsString},
    path::{Path, PathBuf},
    process::Command,
};
use vapor_core::RustToolchainCommandEnvironment;

/// Cargo from persistent Vapor root, with the app's pinned Rust environment.
///
/// Its output directory remains operation-owned: callers select the target
/// directory that matches the workspace and build purpose.
pub struct ApplicationCargo {
    cargo: PathBuf,
    environment: RustToolchainCommandEnvironment,
    path: OsString,
}

impl ApplicationCargo {
    /// Discover the installed app's Cargo toolchain for this operation.
    pub fn discover(paths: &EnvironmentPaths) -> Result<Self, String> {
        let installation = paths.installation();
        let cargo = installation.try_bundled_cargo()?.ok_or_else(|| {
            format!(
                "Vapor root at '{}' has no managed Cargo executable for app instance '{}'",
                installation.vapor_root().display(),
                installation.root().display(),
            )
        })?;
        let toolchain_bin = cargo
            .parent()
            .ok_or_else(|| format!("managed Cargo has no parent: {}", cargo.display()))?;
        let rustc = toolchain_bin.join(executable("rustc"));
        let rustdoc = toolchain_bin.join(executable("rustdoc"));
        if !rustc.is_file() || !rustdoc.is_file() {
            return Err(format!(
                "managed Rust toolchain is incomplete beside {}",
                cargo.display()
            ));
        }
        let toolchain = toolchain_bin
            .parent()
            .and_then(Path::file_name)
            .ok_or_else(|| "managed Rust toolchain has no stable directory name".to_owned())?
            .to_os_string();
        let root = installation.root();
        let tools_root = installation.vapor_root();
        let root_layout = vapor_core::VaporRootLayout::from_root(tools_root.to_path_buf());
        let environment = RustToolchainCommandEnvironment::new(
            root,
            tools_root,
            root_layout.cargo_home(),
            root_layout.rustup_home(),
            toolchain,
            rustc,
            rustdoc,
        );
        environment
            .ensure_temporary_directory()
            .map_err(|error| format!("could not prepare Vapor temporary directory: {error}"))?;
        let path = application_path(
            root,
            &root_layout,
            installation.binaries(),
            toolchain_bin,
            env::var_os("PATH").as_deref(),
        )?;

        Ok(Self {
            cargo,
            environment,
            path,
        })
    }

    /// The selected Vapor-managed Cargo executable.
    pub fn cargo_path(&self) -> &Path {
        &self.cargo
    }

    /// Create a child command with Vapor's selected managed toolchain.
    pub fn command(&self) -> Command {
        let mut command = vapor_core::managed_process::background_command(&self.cargo);
        self.environment.apply_to(&mut command);
        command.env("PATH", &self.path);
        command
    }
}

fn application_path(
    root: &Path,
    vapor_root: &vapor_core::VaporRootLayout,
    binaries: &Path,
    toolchain_bin: &Path,
    inherited: Option<&OsStr>,
) -> Result<OsString, String> {
    let mut entries = vec![
        toolchain_bin.to_path_buf(),
        binaries.to_path_buf(),
        root.join("bin"),
        vapor_root.llvm_mingw().join("bin"),
    ];
    if let Some(inherited) = inherited {
        entries.extend(
            env::split_paths(inherited).filter(|entry| !is_raw_tool_path(vapor_root, entry)),
        );
    }
    #[cfg(unix)]
    for host_tools in [
        "/usr/local/sbin",
        "/usr/local/bin",
        "/usr/sbin",
        "/usr/bin",
        "/sbin",
        "/bin",
    ] {
        let host_tools = Path::new(host_tools);
        if !entries.iter().any(|entry| entry == host_tools) {
            entries.push(host_tools.to_path_buf());
        }
    }
    entries = entries
        .iter()
        .map(|entry| PathBuf::from(vapor_core::managed_process::external_process_path(entry)))
        .collect();
    env::join_paths(entries).map_err(|error| format!("failed to construct managed PATH: {error}"))
}

fn is_raw_tool_path(vapor_root: &vapor_core::VaporRootLayout, entry: &Path) -> bool {
    [
        vapor_root.cargo_bin(),
        vapor_root.rustup_bin(),
        vapor_root.steamcmd(),
        vapor_root.zig(),
        vapor_root.cross_bin(),
        vapor_root.llvm_mingw().join("bin"),
    ]
    .iter()
    .any(|path| entry == path)
        || (entry.starts_with(vapor_root.rust_toolchains())
            && entry.file_name().is_some_and(|name| name == "bin"))
}

fn executable(name: &str) -> String {
    format!("{name}{}", env::consts::EXE_SUFFIX)
}

#[cfg(test)]
mod tests {
    use std::{env, path::Path, path::PathBuf};

    #[cfg(unix)]
    #[test]
    fn application_path_keeps_host_linker_dirs_when_service_path_is_missing() {
        let path = super::application_path(
            Path::new("/app"),
            &vapor_core::VaporRootLayout::from_root(PathBuf::from("/vapor-data")),
            Path::new("/app/bin/x86_64-linux"),
            Path::new("/vapor-data/tools/rustup/home/toolchains/1.97.0/bin"),
            None,
        )
        .expect("construct app-managed path");
        let entries = env::split_paths(&path).collect::<Vec<_>>();

        assert!(entries.iter().any(|entry| entry == Path::new("/usr/bin")));
        assert!(entries.iter().any(|entry| entry == Path::new("/bin")));
    }

    #[test]
    fn application_path_keeps_managed_tools_ahead_and_filters_raw_tool_dirs() {
        let inherited = env::join_paths([
            Path::new("/vapor-data/tools/zig"),
            Path::new("/usr/bin"),
            Path::new("/vapor-data/tools/rustup/home/toolchains/old/bin"),
            Path::new("/vapor-data/tools/steamcmd"),
        ])
        .expect("compose inherited path");

        let path = super::application_path(
            Path::new("/app"),
            &vapor_core::VaporRootLayout::from_root(PathBuf::from("/vapor-data")),
            Path::new("/app/bin/x86_64-linux"),
            Path::new("/vapor-data/tools/rustup/home/toolchains/1.97.0/bin"),
            Some(&inherited),
        )
        .expect("construct app-managed path");
        let entries = env::split_paths(&path).collect::<Vec<_>>();

        assert_eq!(
            entries[0],
            Path::new("/vapor-data/tools/rustup/home/toolchains/1.97.0/bin")
        );
        assert_eq!(entries[1], Path::new("/app/bin/x86_64-linux"));
        assert_eq!(entries[2], Path::new("/app/bin"));
        assert_eq!(entries[3], Path::new("/vapor-data/tools/llvm-mingw/bin"));
        assert!(entries.iter().any(|entry| entry == Path::new("/usr/bin")));
        assert!(
            !entries
                .iter()
                .any(|entry| entry == Path::new("/vapor-data/tools/zig"))
        );
    }
}
