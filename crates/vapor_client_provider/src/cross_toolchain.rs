use crate::target::{host_runtime_target, validate_runtime_target};
use std::{
    env, fs,
    path::{Path, PathBuf},
    process::Command,
};

/// Linux target supported by Vapor's bundled Zig cross linker.
pub const LINUX_GNU_TARGET: &str = "x86_64-unknown-linux-gnu";
/// Windows target supported by the bundled LLVM-MinGW toolchain.
pub const WINDOWS_GNU_TARGET: &str = "x86_64-pc-windows-gnullvm";
const WINDOWS_RUNTIME_DLLS: &[&str] = &["libunwind.dll"];

/// Availability of Vapor's managed cross-compilation tools.
#[derive(Debug, Clone)]
pub struct CrossToolchainStatus {
    /// Whether every managed cross tool and linker wrapper is available.
    pub installed: bool,
    /// The Zig executable used by the Linux cross-linker wrapper.
    pub path: PathBuf,
    /// Missing tools, reported with their expected Vapor User Data paths.
    pub missing: Vec<String>,
}

/// Inspect cross-compilation toolchains in Vapor User Data.
pub fn inspect(root: &Path) -> CrossToolchainStatus {
    let zig = zig_executable(root);
    let mut missing = Vec::new();
    if !is_executable(&zig) {
        missing.push(format!("zig (expected at {})", zig.display()));
    }
    let clang = llvm_mingw_clang(root);
    if !is_executable(&clang) {
        missing.push(format!(
            "llvm-mingw clang (expected at {})",
            clang.display()
        ));
    }
    for tool in [
        "x86_64-w64-mingw32-dlltool",
        "llvm-dlltool",
        "x86_64-w64-mingw32-ar",
    ] {
        let path = llvm_mingw_bin(root).join(executable(tool));
        if !is_executable(&path) {
            missing.push(format!(
                "llvm-mingw tool {} (expected at {})",
                tool,
                path.display()
            ));
        }
    }
    let linker = zig_linker_path(root, LINUX_GNU_TARGET);
    if !is_executable(&linker) {
        missing.push(format!(
            "{LINUX_GNU_TARGET} linker wrapper (expected at {})",
            linker.display()
        ));
    }
    CrossToolchainStatus {
        installed: missing.is_empty(),
        path: zig,
        missing,
    }
}

/// Configure the Vapor-owned linker, compiler, and archiver for a Cargo target.
///
/// Host targets need no cross toolchain. Unsupported cross targets retain
/// Cargo's normal lookup rules so installed target providers can be used.
pub fn configure_linker_env(
    command: &mut Command,
    root: &Path,
    target: &str,
) -> Result<(), String> {
    validate_runtime_target(target)?;
    if target == WINDOWS_GNU_TARGET {
        let compiler = llvm_mingw_clang(root);
        let archiver = llvm_mingw_bin(root).join(executable("x86_64-w64-mingw32-ar"));
        require_target_tools(target, &[&compiler, &archiver])?;
        #[cfg(windows)]
        let c_compiler = {
            let wrapper = ensure_native_cc_wrapper(root, command)?;
            command.env("VAPOR_NATIVE_C_COMPILER", &compiler);
            wrapper
        };
        #[cfg(not(windows))]
        let c_compiler = compiler.clone();
        command
            .env(cargo_linker_env(target), &compiler)
            .env(cargo_compiler_env(target), c_compiler)
            .env(cargo_archiver_env(target), archiver);
    } else if target == LINUX_GNU_TARGET && target != host_runtime_target() {
        let linker = zig_linker_path(root, target);
        require_target_tools(target, &[&zig_executable(root), &linker])?;
        command.env(cargo_linker_env(target), linker);
    }
    Ok(())
}

/// Copy runtime DLLs required by a Windows GNU binary into its deploy directory.
pub fn copy_windows_runtime_dlls(
    root: &Path,
    target: &str,
    target_directory: &Path,
) -> Result<usize, String> {
    if target != WINDOWS_GNU_TARGET {
        return Ok(0);
    }
    fs::create_dir_all(target_directory).map_err(|error| {
        format!(
            "failed to create Windows runtime DLL directory '{}': {error}",
            target_directory.display()
        )
    })?;

    let source_directory = root.join("tools/llvm-mingw/x86_64-w64-mingw32/bin");
    let mut copied = 0;
    for dll in WINDOWS_RUNTIME_DLLS {
        let source = source_directory.join(dll);
        if !source.is_file() {
            return Err(format!(
                "cannot stage Windows runtime DLL '{dll}': missing {}\nhelp: run vapor-installer dev-env install to install Vapor-owned llvm-mingw",
                source.display()
            ));
        }
        let target = target_directory.join(dll);
        fs::copy(&source, &target).map_err(|error| {
            format!(
                "failed to copy Windows runtime DLL '{}' to '{}': {error}",
                source.display(),
                target.display()
            )
        })?;
        copied += 1;
    }
    Ok(copied)
}

#[cfg(windows)]
fn ensure_native_cc_wrapper(root: &Path, command: &Command) -> Result<PathBuf, String> {
    let rustc = command
        .get_envs()
        .find_map(|(name, value)| (name == "RUSTC").then_some(value).flatten())
        .ok_or_else(|| {
            "Vapor's managed Cargo command has no RUSTC path for its native compiler wrapper"
                .to_owned()
        })?;
    let directory = root.join("tools/cross/bin");
    fs::create_dir_all(&directory).map_err(|error| {
        format!(
            "failed to create Vapor's native compiler directory '{}': {error}",
            directory.display()
        )
    })?;
    let source = directory.join("vapor-cc.rs");
    let wrapper = directory.join(executable("vapor-cc"));
    let contents = include_str!("native_cc_wrapper.rs");
    let source_changed = fs::read(&source).map_or(true, |current| current != contents.as_bytes());
    if !source_changed && wrapper.is_file() {
        return Ok(wrapper);
    }
    fs::write(&source, contents).map_err(|error| {
        format!(
            "failed to write Vapor's native compiler wrapper source '{}': {error}",
            source.display()
        )
    })?;
    let temporary = directory.join(format!("vapor-cc-{}.tmp.exe", std::process::id()));
    let output = Command::new(rustc)
        .arg("--edition=2021")
        .arg(&source)
        .arg("-o")
        .arg(&temporary)
        .output()
        .map_err(|error| format!("failed to compile Vapor's native compiler wrapper: {error}"))?;
    if !output.status.success() {
        let _ = fs::remove_file(&temporary);
        return Err(format!(
            "failed to compile Vapor's native compiler wrapper with managed rustc:\n{}",
            String::from_utf8_lossy(&output.stderr)
        ));
    }
    if wrapper.exists() {
        fs::remove_file(&wrapper).map_err(|error| {
            format!(
                "failed to replace Vapor's native compiler wrapper '{}': {error}",
                wrapper.display()
            )
        })?;
    }
    fs::rename(&temporary, &wrapper).map_err(|error| {
        format!(
            "failed to activate Vapor's native compiler wrapper '{}': {error}",
            wrapper.display()
        )
    })?;
    Ok(wrapper)
}

fn require_target_tools(target: &str, paths: &[&PathBuf]) -> Result<(), String> {
    let missing = paths
        .iter()
        .filter(|path| !is_executable(path))
        .map(|path| {
            format!(
                "{} (expected at {})",
                path.file_name().unwrap_or_default().to_string_lossy(),
                path.display()
            )
        })
        .collect::<Vec<_>>();
    if missing.is_empty() {
        Ok(())
    } else {
        Err(format!(
            "cannot build target {target}: Vapor User Data cross toolchain is incomplete\nmissing entries:\n  - {}\nhelp: run vapor-installer dev-env install",
            missing.join("\n  - ")
        ))
    }
}

fn zig_executable(root: &Path) -> PathBuf {
    root.join("tools/zig").join(executable("zig"))
}

fn llvm_mingw_bin(root: &Path) -> PathBuf {
    root.join("tools/llvm-mingw/bin")
}

fn llvm_mingw_clang(root: &Path) -> PathBuf {
    llvm_mingw_bin(root).join(executable("x86_64-w64-mingw32-clang"))
}

fn zig_linker_path(root: &Path, target: &str) -> PathBuf {
    root.join("tools/cross/bin")
        .join(format!("{target}-zig-cc{}", env::consts::EXE_SUFFIX))
}

fn cargo_linker_env(target: &str) -> String {
    format!(
        "CARGO_TARGET_{}_LINKER",
        target.replace('-', "_").to_ascii_uppercase()
    )
}

fn cargo_compiler_env(target: &str) -> String {
    format!("CC_{target}")
}

fn cargo_archiver_env(target: &str) -> String {
    format!("AR_{target}")
}

fn executable(name: &str) -> String {
    format!("{name}{}", env::consts::EXE_SUFFIX)
}

fn is_executable(path: &Path) -> bool {
    if !path.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::metadata(path).is_ok_and(|metadata| metadata.permissions().mode() & 0o111 != 0)
    }
    #[cfg(not(unix))]
    {
        true
    }
}

#[cfg(test)]
mod tests {
    use super::{WINDOWS_GNU_TARGET, configure_linker_env};
    use std::{
        fs,
        path::{Path, PathBuf},
    };

    struct TestRoot(PathBuf);

    impl TestRoot {
        fn new() -> Self {
            let root = std::env::temp_dir().join(format!(
                "vapor-cross-toolchain-test-{}-{}",
                std::process::id(),
                std::thread::current().name().unwrap_or("test")
            ));
            let _ = fs::remove_dir_all(&root);
            fs::create_dir_all(root.join("tools/llvm-mingw/bin")).unwrap();
            Self(root)
        }

        fn executable(&self, relative: &str) -> PathBuf {
            let path = self
                .0
                .join(format!("{relative}{}", std::env::consts::EXE_SUFFIX));
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, b"test tool").unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let mut permissions = fs::metadata(&path).unwrap().permissions();
                permissions.set_mode(0o755);
                fs::set_permissions(&path, permissions).unwrap();
            }
            path
        }
    }

    impl Drop for TestRoot {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn windows_gnu_target_uses_managed_mingw_compiler_and_archiver() {
        let root = TestRoot::new();
        let compiler = root.executable("tools/llvm-mingw/bin/x86_64-w64-mingw32-clang");
        let archiver = root.executable("tools/llvm-mingw/bin/x86_64-w64-mingw32-ar");
        let mut command = vapor_core::managed_process::background_command("cargo");
        #[cfg(windows)]
        command.env("RUSTC", "rustc");

        configure_linker_env(&mut command, &root.0, WINDOWS_GNU_TARGET).unwrap();

        let environment = command
            .get_envs()
            .filter_map(|(name, value)| {
                Some((
                    name.to_string_lossy().into_owned(),
                    Path::new(value?).to_path_buf(),
                ))
            })
            .collect::<std::collections::BTreeMap<_, _>>();
        assert_eq!(
            environment.get(&format!(
                "CARGO_TARGET_{}_LINKER",
                WINDOWS_GNU_TARGET.replace('-', "_").to_ascii_uppercase()
            )),
            Some(&compiler)
        );
        #[cfg(not(windows))]
        assert_eq!(
            environment.get(&format!("CC_{WINDOWS_GNU_TARGET}")),
            Some(&compiler)
        );
        #[cfg(windows)]
        {
            assert_eq!(
                environment.get(&format!("CC_{WINDOWS_GNU_TARGET}")),
                Some(&root.0.join("tools/cross/bin/vapor-cc.exe"))
            );
            assert_eq!(environment.get("VAPOR_NATIVE_C_COMPILER"), Some(&compiler));
        }
        assert_eq!(
            environment.get(&format!("AR_{WINDOWS_GNU_TARGET}")),
            Some(&archiver)
        );
    }
}

#[cfg(test)]
#[path = "native_cc_wrapper.rs"]
mod native_cc_wrapper_tests;
