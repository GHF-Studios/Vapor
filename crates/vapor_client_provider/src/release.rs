//! Managed validation, release builds, and installation promotion.

/// Promotion of already-built application artifacts into the local installation.
pub mod promotion;

use crate::{
    cross_toolchain,
    discovery::{EnvironmentPaths, ensure_contained},
    managed_cargo::ApplicationCargo,
    process_output,
    target::host_rust_target,
    workspace::{CargoProject, WorkspaceManifest},
};
use std::{
    fs,
    path::{Path, PathBuf},
};
use vapor_core::{OperationOutputStream, StructuredDiagnostic};

const MAX_CARGO_JSON_LINE_BYTES: usize = 256 * 1024;

/// Summary of the Rust work completed before an application release is staged.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReleaseBuildReport {
    /// Number of installable Cargo workspaces validated and built.
    pub projects: usize,
    /// Number of target-specific binaries and libraries promoted into the app root.
    pub promoted_files: usize,
}

/// Validate, build, and promote the complete managed application target matrix.
///
/// Cargo, Rustc, Rustdoc, and cross-linkers are resolved from the Vapor
/// installation. Cargo subprocess output is forwarded to stderr so a caller
/// using stdout as an IPC transport remains protocol-safe.
pub fn build_application_release(
    paths: &EnvironmentPaths,
    runtime_targets: &[String],
) -> Result<ReleaseBuildReport, String> {
    build_application_release_with_events(
        paths,
        runtime_targets,
        |_, _, _| {},
        |_, text| {
            eprintln!("{text}");
        },
    )
}

/// Build a release while reporting completed steps and bounded child output.
pub fn build_application_release_with_events(
    paths: &EnvironmentPaths,
    runtime_targets: &[String],
    report_progress: impl FnMut(usize, usize, &str),
    mut report_output: impl FnMut(OperationOutputStream, &str),
) -> Result<ReleaseBuildReport, String> {
    build_application_release_with_structured_events(
        paths,
        runtime_targets,
        report_progress,
        |stream, text, _, _| report_output(stream, text),
    )
}

/// Build an application release and preserve Cargo diagnostics as structured events.
pub fn build_application_release_with_structured_events(
    paths: &EnvironmentPaths,
    runtime_targets: &[String],
    mut report_progress: impl FnMut(usize, usize, &str),
    mut report_output: impl FnMut(
        OperationOutputStream,
        &str,
        Option<StructuredDiagnostic>,
        Option<String>,
    ),
) -> Result<ReleaseBuildReport, String> {
    if runtime_targets.is_empty() {
        return Err("application release needs at least one runtime target".to_owned());
    }
    let mut seen = std::collections::BTreeSet::new();
    for target in runtime_targets {
        crate::target::validate_runtime_target(target)?;
        if !seen.insert(target) {
            return Err(format!("duplicate runtime target: {target}"));
        }
    }

    let manifest = WorkspaceManifest::load(paths)?;
    let projects = manifest
        .cargo_projects()
        .iter()
        .filter(|project| !project.binaries().is_empty())
        .collect::<Vec<_>>();
    if projects.is_empty() {
        return Err(format!(
            "source root '{}' declares no installable Cargo workspaces",
            manifest.id()
        ));
    }

    let toolchain = ApplicationCargo::discover(paths)?;

    const STEPS: [BuildStep; 6] = [
        BuildStep::Fmt,
        BuildStep::Check,
        BuildStep::Test,
        BuildStep::Clippy,
        BuildStep::Doc,
        BuildStep::Release,
    ];
    let total_steps = projects.len() * runtime_targets.len() * STEPS.len();
    let mut completed_steps = 0;
    for project in &projects {
        for target in runtime_targets {
            for step in STEPS {
                run_step(paths, &toolchain, project, target, step, &mut report_output)?;
                completed_steps += 1;
                report_progress(
                    completed_steps,
                    total_steps,
                    &format!("{} {} for {target}", project.name(), step.label(target)),
                );
            }
        }
    }

    let promoted_files = promote_release_outputs(paths, &projects, runtime_targets)?;
    Ok(ReleaseBuildReport {
        projects: projects.len(),
        promoted_files,
    })
}

#[derive(Clone, Copy)]
enum BuildStep {
    Fmt,
    Check,
    Test,
    Clippy,
    Doc,
    Release,
}

impl BuildStep {
    fn label(self, target: &str) -> &'static str {
        match self {
            Self::Fmt => "fmt --check",
            Self::Check => "check",
            Self::Test if target == host_rust_target() => "test",
            Self::Test => "test --no-run",
            Self::Clippy => "clippy",
            Self::Doc => "doc",
            Self::Release => "build --release",
        }
    }

    fn cargo_args(self, target: &str) -> Vec<&'static str> {
        match self {
            Self::Fmt => vec!["fmt", "--all"],
            Self::Check => vec!["check", "--workspace", "--all-targets", "--locked"],
            Self::Test if target == host_rust_target() => {
                vec!["test", "--workspace", "--all-targets", "--locked"]
            }
            Self::Test => vec![
                "test",
                "--profile",
                "dev",
                "--workspace",
                "--all-targets",
                "--locked",
                "--no-run",
            ],
            Self::Clippy => vec!["clippy", "--workspace", "--all-targets", "--locked"],
            Self::Doc => vec!["doc", "--workspace", "--no-deps", "--locked"],
            Self::Release => vec!["build", "--workspace", "--locked", "--release"],
        }
    }
}

fn cargo_target_args(target: &str) -> Vec<&str> {
    vec!["--target", target]
}

fn run_step(
    paths: &EnvironmentPaths,
    toolchain: &ApplicationCargo,
    project: &CargoProject,
    target: &str,
    step: BuildStep,
    report_output: &mut impl FnMut(
        OperationOutputStream,
        &str,
        Option<StructuredDiagnostic>,
        Option<String>,
    ),
) -> Result<(), String> {
    let source_manifest = paths.source().root().join(project.manifest());
    let working_directory = source_manifest.parent().ok_or_else(|| {
        format!(
            "Cargo manifest has no parent: {}",
            source_manifest.display()
        )
    })?;
    let _cache_lock = crate::workspace_build::lock_project_cargo_targets(paths, project)?;
    let target_directory = crate::workspace_build::cargo_target_directory(paths, project, target)?;
    let mut command = toolchain.command();
    command.args(step.cargo_args(target));
    if !matches!(step, BuildStep::Fmt) {
        command.args(["--message-format", "json"]);
    }
    command
        .arg("--manifest-path")
        .arg(vapor_core::managed_process::external_process_path(
            &source_manifest,
        ))
        .current_dir(vapor_core::managed_process::external_process_path(
            working_directory,
        ))
        .env(
            "CARGO_TARGET_DIR",
            vapor_core::managed_process::external_process_path(&target_directory),
        );
    if matches!(step, BuildStep::Fmt) {
        command.args(["--", "--check"]);
    } else {
        cross_toolchain::configure_linker_env(
            &mut command,
            paths.installation().user_data_root(),
            target,
        )?;
        command.args(cargo_target_args(target));
    }
    if matches!(step, BuildStep::Clippy) {
        command.args(["--", "-D", "warnings"]);
    }
    if matches!(step, BuildStep::Doc) {
        command.env("RUSTDOCFLAGS", "-D warnings");
    }
    eprintln!("==> {}: {}", project.name(), step.label(target));
    let status = process_output::run_with_line_limit(
        &mut command,
        MAX_CARGO_JSON_LINE_BYTES,
        |stream, line| {
            let parsed =
                if stream == OperationOutputStream::Stdout && !matches!(step, BuildStep::Fmt) {
                    super::cargo_output::parse_cargo_output_line(line)
                } else {
                    super::cargo_output::CargoOutputLine {
                        display_text: line.to_owned(),
                        diagnostic: None,
                        raw_payload: None,
                    }
                };
            report_output(
                stream,
                &parsed.display_text,
                parsed.diagnostic,
                parsed.raw_payload,
            );
        },
    )
    .map_err(|error| {
        format!(
            "failed to run {} for '{}': {error}",
            step.label(target),
            project.name()
        )
    })?;
    if status.success() {
        if matches!(step, BuildStep::Release) {
            crate::workspace_build::materialize_project_outputs(paths, project, target, "release")?;
        }
        Ok(())
    } else {
        Err(format!(
            "{} failed for project '{}' target '{target}' with {}",
            step.label(target),
            project.name(),
            status
        ))
    }
}

fn promote_release_outputs(
    paths: &EnvironmentPaths,
    projects: &[&CargoProject],
    runtime_targets: &[String],
) -> Result<usize, String> {
    let installation = paths.installation().root();
    let output = paths.installation().output_root();
    let mut promoted = 0;
    for project in projects {
        for target in runtime_targets {
            let output_root = release_output_root(&output, project.name(), target);
            for binary in project.binaries() {
                let name = if target.contains("windows") && !binary.ends_with(".exe") {
                    format!("{binary}.exe")
                } else {
                    binary.clone()
                };
                let source = output_root.join(&name);
                ensure_contained(&output, &source)?;
                if !source.is_file() {
                    return Err(format!(
                        "release binary for '{}' target '{target}' is missing: {}",
                        project.name(),
                        source.display()
                    ));
                }
                let destination = installation.join("bin").join(target).join(&name);
                promote_file(&source, &destination)?;
                let parent = destination.parent().ok_or_else(|| {
                    format!("promoted binary has no parent: {}", destination.display())
                })?;
                promoted += cross_toolchain::copy_windows_runtime_dlls(
                    paths.installation().user_data_root(),
                    target,
                    parent,
                )?;
                promoted += 1;
            }
            for library in project.libraries(target) {
                let source = output_root.join(library);
                ensure_contained(&output, &source)?;
                if !source.is_file() {
                    return Err(format!(
                        "release runtime library for '{}' target '{target}' is missing: {}",
                        project.name(),
                        source.display()
                    ));
                }
                promote_file(
                    &source,
                    &installation.join("bin").join(target).join(library),
                )?;
                promoted += 1;
            }
        }
    }
    Ok(promoted)
}

fn release_output_root(output: &Path, project: &str, target: &str) -> PathBuf {
    output
        .join("release")
        .join(project)
        .join(target)
        .join("release")
}

fn promote_file(source: &Path, destination: &Path) -> Result<(), String> {
    let parent = destination
        .parent()
        .ok_or_else(|| format!("destination has no parent: {}", destination.display()))?;
    fs::create_dir_all(parent).map_err(|error| format!("{}: {error}", parent.display()))?;
    let temporary = destination.with_extension(format!("tmp-{}", std::process::id()));
    if temporary.exists() {
        fs::remove_file(&temporary).map_err(|error| format!("{}: {error}", temporary.display()))?;
    }
    fs::copy(source, &temporary).map_err(|error| {
        format!(
            "failed to copy '{}' to '{}': {error}",
            source.display(),
            temporary.display()
        )
    })?;
    let previous = destination.with_extension(format!("previous-{}", std::process::id()));
    if previous.exists() {
        fs::remove_file(&previous).map_err(|error| format!("{}: {error}", previous.display()))?;
    }
    let had_previous = destination.exists();
    if had_previous {
        fs::rename(destination, &previous).map_err(|error| {
            format!(
                "failed to preserve current '{}': {error}",
                destination.display()
            )
        })?;
    }
    if let Err(error) = fs::rename(&temporary, destination) {
        if had_previous {
            let _ = fs::rename(&previous, destination);
        }
        let _ = fs::remove_file(&temporary);
        return Err(format!(
            "failed to promote '{}' to '{}': {error}",
            source.display(),
            destination.display()
        ));
    }
    if had_previous {
        fs::remove_file(&previous).map_err(|error| {
            format!(
                "promoted '{}', but could not remove backup '{}': {error}",
                destination.display(),
                previous.display()
            )
        })?;
    }
    Ok(())
}

#[cfg(test)]
mod target_tests {
    use super::{cargo_target_args, release_output_root};
    use std::path::Path;

    #[test]
    fn local_release_build_is_not_restricted_to_the_distribution_job() {
        let temporary = std::env::temp_dir().join(format!(
            "vapor-release-build-policy-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&temporary);
        std::fs::create_dir_all(&temporary).expect("temporary directory");
        let home = temporary.join("vapor");
        let binary_dir = home.join("bin");
        let source = temporary.join("source");
        std::fs::create_dir_all(&binary_dir).expect("Vapor bin directory");
        std::fs::create_dir_all(&source).expect("source directory");
        std::fs::write(
            home.join(vapor_core::VAPOR_HOME_MANIFEST_FILE_NAME),
            "schema = 1\n\n[vapor]\nid = \"ghf-studios/vapor\"\n",
        )
        .expect("Vapor home marker");
        let executable = binary_dir.join(format!("vapor{}", std::env::consts::EXE_SUFFIX));
        std::fs::write(&executable, "test executable").expect("Vapor executable");
        std::fs::write(
            source.join(crate::manifest::WORKSPACE_FILE_NAME),
            "schema = 1\n\n[workspace]\nname = \"fixture\"\norganization = \"ghf-studios\"\nversion = \"0.1.0\"\nrepository = \"https://example.invalid/fixture\"\n",
        )
        .expect("source workspace marker");

        let paths = crate::discovery::EnvironmentPaths::from_paths(&executable, &source)
            .expect("valid Vapor and source paths");
        let error = super::build_application_release_with_structured_events(
            &paths,
            &[],
            |_, _, _| {},
            |_, _, _, _| {},
        )
        .expect_err("empty target list should fail before attempting any build");

        assert_eq!(
            error,
            "application release needs at least one runtime target"
        );
        std::fs::remove_dir_all(temporary).expect("remove temporary directory");
    }

    #[test]
    fn release_build_selects_the_runtime_triple_explicitly() {
        let host = crate::host_runtime_target();
        assert_eq!(cargo_target_args(&host), ["--target", host.as_str()]);
    }

    #[test]
    fn release_build_keeps_foreign_target_selection() {
        assert_eq!(
            cargo_target_args("x86_64-pc-windows-gnullvm"),
            ["--target", "x86_64-pc-windows-gnullvm"]
        );
    }

    #[test]
    fn release_promotion_uses_explicit_target_layout_for_all_runtime_targets() {
        let installation = Path::new("/vapor");
        let host = crate::host_runtime_target();
        assert_eq!(
            release_output_root(installation, "vapor", &host),
            Path::new("/vapor/release/vapor/x86_64-unknown-linux-gnu/release")
        );
        assert_eq!(
            release_output_root(installation, "vapor", "x86_64-pc-windows-gnullvm"),
            Path::new("/vapor/release/vapor/x86_64-pc-windows-gnullvm/release")
        );
    }
}
