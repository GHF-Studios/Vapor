//! Canonical runtime target matrix shared by Vapor build and install code.

/// Supported Linux runtime target.
pub const LINUX_GNU_TARGET: &str = "x86_64-unknown-linux-gnu";
/// Supported Windows runtime target.
pub const WINDOWS_GNU_TARGET: &str = "x86_64-pc-windows-gnullvm";
/// The only runtime targets supported by Vapor's current build matrix.
pub const SUPPORTED_RUNTIME_TARGETS: &[&str] = &[LINUX_GNU_TARGET, WINDOWS_GNU_TARGET];

/// Legacy directory labels used by earlier Cargo cache layouts and retained
/// only for recognizing and cleaning those paths. Canonical target roots use
/// [`cargo_host_component`] and Cargo's own target-triple subdirectories.
pub fn cargo_cache_component(triple: &str) -> Option<&'static str> {
    match triple {
        LINUX_GNU_TARGET => Some("linux-gnu"),
        WINDOWS_GNU_TARGET => Some("win-gnu"),
        // Windows Cargo runs under MSVC while producing the GNU-compatible
        // runtime payload. Keep both identities in the path, in abbreviated
        // form, because Cargo host build scripts and target artifacts differ.
        "x86_64-pc-windows-msvc" => Some("win-msvc"),
        _ => None,
    }
}

/// Short host operating-system directory name for Vapor-managed Cargo roots.
/// Rust triples remain in Cargo metadata and its target-specific output path;
/// this component keeps machine-local roots compact without merging OS hosts.
pub fn cargo_host_component(triple: &str) -> Option<&'static str> {
    match triple {
        "x86_64-unknown-linux-gnu" => Some("linux"),
        "x86_64-pc-windows-msvc" => Some("windows"),
        _ => None,
    }
}

/// Resolve a short runtime-target directory label back to its canonical Rust
/// triple. Full triples are accepted to clean up caches created by earlier
/// Vapor versions.
pub fn runtime_target_for_cargo_cache_component(component: &str) -> Option<&'static str> {
    match component {
        "linux-gnu" | LINUX_GNU_TARGET => Some(LINUX_GNU_TARGET),
        "win-gnu" | WINDOWS_GNU_TARGET => Some(WINDOWS_GNU_TARGET),
        _ => None,
    }
}

#[cfg(test)]
mod cargo_cache_component_tests {
    use super::*;

    #[test]
    fn abbreviated_cache_components_preserve_host_and_runtime_abis() {
        assert_eq!(
            cargo_cache_component("x86_64-pc-windows-msvc"),
            Some("win-msvc")
        );
        assert_eq!(cargo_cache_component(WINDOWS_GNU_TARGET), Some("win-gnu"));
        assert_eq!(cargo_cache_component(LINUX_GNU_TARGET), Some("linux-gnu"));
        assert_eq!(
            runtime_target_for_cargo_cache_component("win-gnu"),
            Some(WINDOWS_GNU_TARGET)
        );
        assert_eq!(
            runtime_target_for_cargo_cache_component(WINDOWS_GNU_TARGET),
            Some(WINDOWS_GNU_TARGET),
            "pre-alias target directories remain resolvable for cleanup"
        );
        assert_eq!(cargo_cache_component("unknown-target"), None);
        assert_eq!(
            cargo_host_component("x86_64-pc-windows-msvc"),
            Some("windows")
        );
        assert_eq!(cargo_host_component(LINUX_GNU_TARGET), Some("linux"));
        assert_eq!(cargo_host_component("unknown-host"), None);
    }
}

/// Validate a Rust runtime triple against Vapor's supported platform matrix.
pub fn validate_runtime_target(target: &str) -> Result<(), String> {
    if SUPPORTED_RUNTIME_TARGETS.contains(&target) {
        Ok(())
    } else {
        Err(format!(
            "unsupported Vapor runtime target `{target}`; supported targets are: {}",
            SUPPORTED_RUNTIME_TARGETS.join(", ")
        ))
    }
}
