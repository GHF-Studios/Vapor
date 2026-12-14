use crate::target::validate_runtime_target;
use std::{
    env, fs,
    path::{Path, PathBuf},
    process::Command,
};

pub use crate::target::{LINUX_GNU_TARGET, WINDOWS_GNU_TARGET};
const WINDOWS_RUNTIME_DLLS: &[&str] = &["libunwind.dll"];

/// Availability of Vapor's managed cross-compilation tools.
#[derive(Debug, Clone)]
pub struct CrossToolchainStatus {
    /// Whether every managed cross tool and linker wrapper is available.
    pub installed: bool,
    /// The Zig executable used by the Linux cross-linker wrapper.
    pub path: PathBuf,
    /// Missing tools, reported with their expected Vapor root paths.
    pub missing: Vec<String>,
}

/// Inspect cross-compilation toolchains in Vapor root.
pub fn inspect(root: &Path) -> CrossToolchainStatus {
    let zig = zig_executable(root);
    let mut missing = Vec::new();
    if !vapor_core::cross_target_toolchain::linux_gnu_linker_installed_in(root) {
        missing.push(format!(
            "pinned Zig Linux compiler, wrappers, or archive identity is incomplete under {}",
            root.join("tools").display()
        ));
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
    if !llvm_mingw_bin(root).parent().is_some_and(|bundle| {
        bundle
            .join("x86_64-w64-mingw32/bin/libunwind.dll")
            .is_file()
    }) {
        missing.push("llvm-mingw runtime DLL (libunwind.dll)".to_owned());
    }
    CrossToolchainStatus {
        installed: missing.is_empty(),
        path: zig,
        missing,
    }
}

/// Configure the Vapor-owned linker, compiler, and archiver for a Cargo target.
///
/// Selects the Vapor-managed toolchain from the requested target, even when it
/// matches the host. This keeps host and cross builds on the same ABI/tool path.
/// Unsupported targets are rejected before Cargo is invoked.
pub fn configure_linker_env(
    command: &mut Command,
    vapor_home: &Path,
    target: &str,
) -> Result<(), String> {
    validate_runtime_target(target)?;
    let layout = vapor_product_layout::VaporRootLayout::from_root(vapor_home.to_path_buf());
    if target == WINDOWS_GNU_TARGET {
        let compiler = llvm_mingw_clang(vapor_home);
        let archiver = llvm_mingw_bin(vapor_home).join(executable("x86_64-w64-mingw32-ar"));
        let runtime = layout.llvm_mingw().join("x86_64-w64-mingw32/bin");
        let runtime_dll = runtime.join("libunwind.dll");
        require_target_tools(target, &[&compiler, &archiver])?;
        if !runtime_dll.is_file() {
            return Err(format!(
                "cannot build target {target}: required LLVM-MinGW runtime is missing at {}\nhelp: complete or repair Developer setup in Vapor Installer",
                runtime_dll.display()
            ));
        }
        let inherited = env::var_os("PATH").unwrap_or_default();
        let mut path_entries = vec![PathBuf::from(
            vapor_core::managed_process::external_process_path(&runtime),
        )];
        path_entries.extend(
            env::split_paths(&inherited).map(|path| {
                PathBuf::from(vapor_core::managed_process::external_process_path(&path))
            }),
        );
        let path = env::join_paths(path_entries).map_err(|error| {
            format!("failed to prepare the Windows cross-linker runtime path: {error}")
        })?;
        let compiler = PathBuf::from(vapor_core::managed_process::external_process_path(
            &compiler,
        ));
        let archiver = PathBuf::from(vapor_core::managed_process::external_process_path(
            &archiver,
        ));
        #[cfg(windows)]
        let c_compiler = {
            let wrapper = ensure_native_cc_wrapper(vapor_home, command)?;
            command.env("VAPOR_NATIVE_C_COMPILER", &compiler);
            PathBuf::from(vapor_core::managed_process::external_process_path(&wrapper))
        };
        #[cfg(not(windows))]
        let c_compiler = compiler.clone();
        command
            .env(cargo_linker_env(target), &compiler)
            .env(cargo_compiler_env(target), c_compiler)
            .env(cargo_archiver_env(target), archiver)
            .env("PATH", path);
    } else if target == LINUX_GNU_TARGET {
        // Core owns the Linux Zig provider contract for both native Linux and
        // Windows-hosted cross builds. Keep the Client provider on that same
        // path so Cargo fingerprints, compiler selection, and snapshot output
        // do not diverge between these build entry points.
        vapor_core::cross_target_toolchain::configure_runtime_target_linker_env(
            command, vapor_home, target,
        )
        .map_err(|error| error.to_string())?;
    }
    Ok(())
}

/// Copy runtime DLLs required by a Windows GNU binary into its deploy directory.
pub fn copy_windows_runtime_dlls(
    vapor_home: &Path,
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

    let source_directory =
        vapor_product_layout::VaporRootLayout::from_root(vapor_home.to_path_buf())
            .llvm_mingw()
            .join("x86_64-w64-mingw32/bin");
    let mut copied = 0;
    for dll in WINDOWS_RUNTIME_DLLS {
        let source = source_directory.join(dll);
        if !source.is_file() {
            return Err(format!(
                "cannot stage Windows runtime DLL '{dll}': missing {}\nhelp: run `vapor-installer dev-env install` to install Vapor-owned llvm-mingw",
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
fn ensure_native_cc_wrapper(vapor_home: &Path, command: &Command) -> Result<PathBuf, String> {
    let rustc = command
        .get_envs()
        .find_map(|(name, value)| (name == "RUSTC").then_some(value).flatten())
        .ok_or_else(|| {
            "Vapor's managed Cargo command has no RUSTC path for its native compiler wrapper"
                .to_owned()
        })?;
    let directory =
        vapor_product_layout::VaporRootLayout::from_root(vapor_home.to_path_buf()).cross_bin();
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
            "cannot build target {target}: Vapor root cross toolchain is incomplete\nmissing entries:\n  - {}\nhelp: run `vapor-installer dev-env install`",
            missing.join("\n  - ")
        ))
    }
}

fn zig_executable(vapor_home: &Path) -> PathBuf {
    vapor_product_layout::VaporRootLayout::from_root(vapor_home.to_path_buf())
        .zig()
        .join(executable("zig"))
}

fn llvm_mingw_bin(vapor_home: &Path) -> PathBuf {
    vapor_product_layout::VaporRootLayout::from_root(vapor_home.to_path_buf())
        .llvm_mingw()
        .join("bin")
}

fn llvm_mingw_clang(vapor_home: &Path) -> PathBuf {
    llvm_mingw_bin(vapor_home).join(executable("x86_64-w64-mingw32-clang"))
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
    use super::{LINUX_GNU_TARGET, WINDOWS_GNU_TARGET, configure_linker_env};
    use std::{
        fs,
        path::{Path, PathBuf},
    };

    struct TestRoot(PathBuf);

    impl TestRoot {
        fn new() -> Self {
            let thread = std::thread::current()
                .name()
                .unwrap_or("test")
                .chars()
                .map(|character| {
                    if character.is_ascii_alphanumeric() || character == '-' {
                        character
                    } else {
                        '-'
                    }
                })
                .collect::<String>();
            let root = std::env::temp_dir().join(format!(
                "vapor-cross-toolchain-test-{}-{}",
                std::process::id(),
                thread
            ));
            let _ = fs::remove_dir_all(&root);
            fs::create_dir_all(root.join("tools/llvm-mingw/bin")).unwrap();
            Self(root)
        }

        fn executable(&self, relative: &str) -> PathBuf {
            let path = self.0.join(relative);
            fs::create_dir_all(path.parent().expect("test executable has a parent")).unwrap();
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

    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    #[test]
    fn native_linux_build_uses_core_managed_provider_with_path_stable_commands() {
        let root = TestRoot::new();
        root.executable("tools/zig/zig");
        fs::write(
            root.0.join("tools/zig/vapor-toolchain.toml"),
            concat!(
                "schema = 1\nversion = \"0.16.0\"\ntarget = \"x86_64-unknown-linux-gnu\"\n",
                "sha256 = \"70e49664a74374b48b51e6f3fdfbf437f6395d42509050588bd49abe52ba3d00\"\n",
                "wrapper_contract = \"x86_64-linux-gnu-glibc-2.35-v2\"\n"
            ),
        )
        .unwrap();
        let compiler = root.executable("tools/cross/bin/x86_64-unknown-linux-gnu-zig-cc");
        fs::write(
            compiler,
            "#!/usr/bin/env bash\nset -e\nargs=()\nskip=0\nfor arg in \"$@\"; do\n  if (( skip )); then skip=0; continue; fi\n  case \"$arg\" in\n    --target=*) ;;\n    --target) skip=1 ;;\n    *) args+=(\"$arg\") ;;\n  esac\ndone\nscript_dir=\"$(cd -- \"$(dirname -- \"$0\")\" && pwd)\"\nexec \"$script_dir/../../zig/zig\" cc -target x86_64-linux-gnu.2.35 \"${args[@]}\"\n",
        )
        .unwrap();
        let archiver = root.executable("tools/cross/bin/zig-ar");
        fs::write(
            archiver,
            "#!/usr/bin/env sh\nscript_dir=\"$(CDPATH= cd -- \"$(dirname -- \"$0\")\" && pwd)\"\nexec \"$script_dir/../../zig/zig\" ar \"$@\"\n",
        )
        .unwrap();
        let mut command = vapor_core::managed_process::background_command("cargo");

        configure_linker_env(&mut command, &root.0, LINUX_GNU_TARGET).unwrap();

        let environment = command
            .get_envs()
            .filter_map(|(name, value)| {
                Some((
                    name.to_string_lossy().into_owned(),
                    value?.to_string_lossy().into_owned(),
                ))
            })
            .collect::<std::collections::BTreeMap<_, _>>();
        assert_eq!(
            environment.get("CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_LINKER"),
            Some(&"x86_64-unknown-linux-gnu-zig-cc".to_owned())
        );
        assert_eq!(
            environment.get("CC_x86_64_unknown_linux_gnu"),
            Some(&"x86_64-unknown-linux-gnu-zig-cc".to_owned())
        );
        assert_eq!(
            environment.get("AR_x86_64_unknown_linux_gnu"),
            Some(&"zig-ar".to_owned())
        );
        assert_eq!(
            std::env::split_paths(environment.get("PATH").unwrap()).next(),
            Some(root.0.join("tools/cross/bin"))
        );
    }

    #[test]
    fn windows_gnu_target_uses_the_same_mingw_compiler_and_archiver() {
        let root = TestRoot::new();
        let compiler = root.executable(&format!(
            "tools/llvm-mingw/bin/x86_64-w64-mingw32-clang{}",
            std::env::consts::EXE_SUFFIX
        ));
        let archiver = root.executable(&format!(
            "tools/llvm-mingw/bin/x86_64-w64-mingw32-ar{}",
            std::env::consts::EXE_SUFFIX
        ));
        let runtime = root.0.join("tools/llvm-mingw/x86_64-w64-mingw32/bin");
        fs::create_dir_all(&runtime).unwrap();
        fs::write(runtime.join("libunwind.dll"), b"test runtime").unwrap();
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
        let expected_c_compiler = if cfg!(windows) {
            root.0.join("tools/cross/bin/vapor-cc.exe")
        } else {
            compiler.clone()
        };
        assert_eq!(
            environment.get(&format!("CC_{WINDOWS_GNU_TARGET}")),
            Some(&expected_c_compiler)
        );
        #[cfg(windows)]
        assert_eq!(environment.get("VAPOR_NATIVE_C_COMPILER"), Some(&compiler));
        assert_eq!(
            environment.get(&format!("AR_{WINDOWS_GNU_TARGET}")),
            Some(&archiver)
        );
    }
}

#[cfg(test)]
#[path = "native_cc_wrapper.rs"]
mod native_cc_wrapper_tests;
