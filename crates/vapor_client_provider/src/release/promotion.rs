//! Promotion of built artifacts into the Vapor installation.

use crate::{
    cross_toolchain,
    discovery::{EnvironmentPaths, ensure_contained},
    target::host_runtime_target,
    workspace::WorkspaceManifest,
};
use std::{
    fs,
    io::Read,
    path::{Path, PathBuf},
};

/// Promote configured artifacts for the host target.
pub fn promote(paths: &EnvironmentPaths, manifest: &WorkspaceManifest) -> Result<usize, String> {
    promote_for_targets(paths, manifest, &[])
}

/// Promote configured artifacts for one or more runtime targets.
///
/// An empty target list selects the host runtime triple. Cargo places native
/// host artifacts directly under the profile directory; foreign targets use
/// a triple-specific subdirectory.
pub fn promote_for_targets(
    paths: &EnvironmentPaths,
    manifest: &WorkspaceManifest,
    target_triples: &[String],
) -> Result<usize, String> {
    promote_for_targets_in_profile(
        &paths.installation().output_root(),
        manifest,
        paths.installation().user_data_root(),
        target_triples,
        "dev",
        paths.installation().root(),
        BuildOutputLayout::HostDefault,
        true,
    )
}

/// Promote configured release-profile artifacts for one or more targets.
pub fn promote_release_for_targets(
    paths: &EnvironmentPaths,
    manifest: &WorkspaceManifest,
    target_triples: &[String],
) -> Result<usize, String> {
    promote_for_targets_in_profile(
        &paths.installation().output_root(),
        manifest,
        paths.installation().user_data_root(),
        target_triples,
        "release",
        paths.installation().root(),
        BuildOutputLayout::HostDefault,
        true,
    )
}

/// Copy release-profile artifacts into an explicit staged app root.
///
/// Unlike deployment, staging never writes into the active installation and
/// does not remove retired files from it.
pub fn stage_release_for_targets(
    manifest: &WorkspaceManifest,
    target_triples: &[String],
    staged_root: &Path,
) -> Result<usize, String> {
    let user_data_root = vapor_core::product_layout::user_data_root()
        .ok_or_else(|| "could not resolve the canonical Vapor User Data location".to_owned())?;
    let output_root = user_data_root.join("output");
    promote_for_targets_in_profile(
        &output_root,
        manifest,
        &user_data_root,
        target_triples,
        "release",
        staged_root,
        BuildOutputLayout::ExplicitTarget,
        false,
    )
}

fn promote_for_targets_in_profile(
    output_root: &Path,
    manifest: &WorkspaceManifest,
    user_data_root: &Path,
    target_triples: &[String],
    profile: &str,
    destination_root: &Path,
    build_output_layout: BuildOutputLayout,
    remove_legacy: bool,
) -> Result<usize, String> {
    let targets = RuntimeTarget::many(target_triples)?;
    let installation = destination_root;
    let mut promoted = 0;
    for project in manifest.cargo_projects() {
        for binary in project.binaries() {
            for target in &targets {
                let filename = target.binary_file_name(binary);
                let source = target.build_output_file(
                    output_root,
                    project.name(),
                    profile,
                    &filename,
                    build_output_layout,
                );
                ensure_contained(output_root, &source)?;
                if !source.is_file() {
                    return Err(format!(
                        "built binary is missing for project '{}' target '{}': {}",
                        project.name(),
                        target.triple(),
                        source.display()
                    ));
                }
                let destination = installation
                    .join("bin")
                    .join(target.triple())
                    .join(&filename);
                ensure_contained(installation, &destination)?;
                promote_file(&source, &destination)?;
                let destination_root = destination.parent().ok_or_else(|| {
                    format!(
                        "promoted binary destination has no parent: {}",
                        destination.display()
                    )
                })?;
                cross_toolchain::copy_windows_runtime_dlls(
                    user_data_root,
                    target.triple(),
                    destination_root,
                )?;
                promoted += 1;
            }
        }
        for target in &targets {
            for library in project.libraries(target.triple()) {
                let source = target.build_output_file(
                    output_root,
                    project.name(),
                    profile,
                    library,
                    build_output_layout,
                );
                ensure_contained(output_root, &source)?;
                if !source.is_file() {
                    return Err(format!(
                        "built runtime library is missing for project '{}' target '{}': {}",
                        project.name(),
                        target.triple(),
                        source.display()
                    ));
                }
                let destination = installation.join("bin").join(target.triple()).join(library);
                ensure_contained(installation, &destination)?;
                promote_file(&source, &destination)?;
                promoted += 1;
            }
        }
    }
    if remove_legacy {
        for target in &targets {
            let bin_root = installation.join("bin").join(target.triple());
            for legacy in [
                "vapor-devtools",
                "vapor-studio-service",
                "vapor-monitor",
                "vapor-profile",
            ] {
                let path = bin_root.join(target.binary_file_name(legacy));
                if path.is_file() {
                    fs::remove_file(&path).map_err(|error| {
                        format!(
                            "failed to remove retired binary '{}': {error}",
                            path.display()
                        )
                    })?;
                }
            }
        }
    }
    Ok(promoted)
}

/// Cargo omits the target directory only when it builds the host implicitly.
/// Managed root builds pass `--target` for every selected runtime, including
/// the host, so standalone staging must always resolve the explicit layout.
#[derive(Debug, Clone, Copy)]
enum BuildOutputLayout {
    HostDefault,
    ExplicitTarget,
}

#[derive(Debug, Clone)]
struct RuntimeTarget {
    triple: String,
}

impl RuntimeTarget {
    fn many(target_triples: &[String]) -> Result<Vec<Self>, String> {
        if target_triples.is_empty() {
            return Ok(vec![Self {
                triple: host_runtime_target(),
            }]);
        }
        let mut seen = std::collections::BTreeSet::new();
        target_triples
            .iter()
            .map(|target| {
                crate::validate_runtime_target(target)?;
                if !seen.insert(target.clone()) {
                    return Err(format!("duplicate runtime target: {target}"));
                }
                Ok(Self {
                    triple: target.clone(),
                })
            })
            .collect()
    }

    fn triple(&self) -> &str {
        &self.triple
    }

    fn build_output_root(
        &self,
        output: &Path,
        project: &str,
        profile: &str,
        layout: BuildOutputLayout,
    ) -> PathBuf {
        let cargo_profile = if profile == "dev" { "debug" } else { profile };
        let root = output.join(profile).join(project);
        match layout {
            BuildOutputLayout::HostDefault if self.triple() == host_runtime_target() => {
                root.join(cargo_profile)
            }
            BuildOutputLayout::HostDefault | BuildOutputLayout::ExplicitTarget => {
                root.join(self.triple()).join(cargo_profile)
            }
        }
    }

    fn build_output_file(
        &self,
        output: &Path,
        project: &str,
        profile: &str,
        filename: &str,
        layout: BuildOutputLayout,
    ) -> PathBuf {
        let explicit = self
            .build_output_root(output, project, profile, BuildOutputLayout::ExplicitTarget)
            .join(filename);
        if matches!(layout, BuildOutputLayout::ExplicitTarget) || explicit.is_file() {
            return explicit;
        }

        let implicit = self
            .build_output_root(output, project, profile, BuildOutputLayout::HostDefault)
            .join(filename);
        if implicit.is_file() {
            implicit
        } else {
            // Report the root-managed layout when neither candidate exists.
            explicit
        }
    }

    fn binary_file_name(&self, binary: &str) -> String {
        if self.triple.contains("windows") && !binary.ends_with(".exe") {
            format!("{binary}.exe")
        } else {
            binary.to_owned()
        }
    }
}

fn promote_file(source: &Path, destination: &Path) -> Result<(), String> {
    if destination.is_file() && files_are_identical(source, destination)? {
        return Ok(());
    }
    let parent = destination.parent().ok_or_else(|| {
        format!(
            "binary destination has no parent: {}",
            destination.display()
        )
    })?;
    fs::create_dir_all(parent)
        .map_err(|error| format!("failed to create '{}': {error}", parent.display()))?;
    let temporary = destination.with_extension(format!("tmp-{}", std::process::id()));
    if temporary.exists() {
        fs::remove_file(&temporary)
            .map_err(|error| format!("failed to clear '{}': {error}", temporary.display()))?;
    }
    fs::copy(source, &temporary).map_err(|error| {
        format!(
            "failed to copy '{}' to '{}': {error}",
            source.display(),
            temporary.display()
        )
    })?;
    if destination.exists() {
        fs::remove_file(destination).map_err(|error| {
            format!(
                "failed to replace installed binary '{}': {error}",
                destination.display()
            )
        })?;
    }
    fs::rename(&temporary, destination).map_err(|error| {
        format!(
            "failed to promote '{}' to '{}': {error}",
            source.display(),
            destination.display()
        )
    })
}

fn files_are_identical(source: &Path, destination: &Path) -> Result<bool, String> {
    let source_metadata = fs::metadata(source)
        .map_err(|error| format!("failed to inspect '{}': {error}", source.display()))?;
    let destination_metadata = fs::metadata(destination).map_err(|error| {
        format!(
            "failed to inspect existing binary '{}': {error}",
            destination.display()
        )
    })?;
    if source_metadata.len() != destination_metadata.len() {
        return Ok(false);
    }

    let mut source_file = fs::File::open(source)
        .map_err(|error| format!("failed to read '{}': {error}", source.display()))?;
    let mut destination_file = fs::File::open(destination).map_err(|error| {
        format!(
            "failed to inspect existing binary '{}': {error}",
            destination.display()
        )
    })?;
    let mut source_buffer = [0; 64 * 1024];
    let mut destination_buffer = [0; 64 * 1024];
    loop {
        let source_read = source_file
            .read(&mut source_buffer)
            .map_err(|error| format!("failed to read '{}': {error}", source.display()))?;
        let destination_read = destination_file
            .read(&mut destination_buffer)
            .map_err(|error| {
                format!(
                    "failed to inspect existing binary '{}': {error}",
                    destination.display()
                )
            })?;
        if source_read != destination_read
            || source_buffer[..source_read] != destination_buffer[..destination_read]
        {
            return Ok(false);
        }
        if source_read == 0 {
            return Ok(true);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::RuntimeTarget;
    use std::path::Path;

    #[test]
    fn foreign_target_profiles_resolve_to_distinct_artifact_roots() {
        let target = RuntimeTarget {
            triple: "x86_64-pc-windows-gnullvm".to_owned(),
        };
        let output = Path::new("/vapor/user/output");
        assert_eq!(
            target.build_output_root(
                output,
                "vapor",
                "dev",
                super::BuildOutputLayout::HostDefault,
            ),
            Path::new("/vapor/user/output/dev/vapor/x86_64-pc-windows-gnullvm/debug")
        );
        assert_eq!(
            target.build_output_root(
                output,
                "vapor",
                "release",
                super::BuildOutputLayout::HostDefault,
            ),
            Path::new("/vapor/user/output/release/vapor/x86_64-pc-windows-gnullvm/release")
        );
    }

    #[test]
    fn host_runtime_target_uses_cargo_host_artifact_root_without_a_triple_directory() {
        let target = RuntimeTarget::many(&[crate::host_runtime_target()])
            .expect("host target")
            .remove(0);
        assert_eq!(
            target.build_output_root(
                Path::new("/vapor/user/output"),
                "vapor",
                "dev",
                super::BuildOutputLayout::HostDefault,
            ),
            Path::new("/vapor/user/output/dev/vapor/debug")
        );
    }

    #[test]
    fn managed_host_artifact_is_preferred_over_implicit_cargo_layout() {
        let target = RuntimeTarget::many(&[crate::host_runtime_target()])
            .expect("host target")
            .remove(0);
        let output = std::env::temp_dir().join(format!(
            "vapor-promotion-layout-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock after epoch")
                .as_nanos()
        ));
        let explicit = target
            .build_output_root(
                &output,
                "vapor",
                "release",
                super::BuildOutputLayout::ExplicitTarget,
            )
            .join("vapor-ide-host");
        let implicit = target
            .build_output_root(
                &output,
                "vapor",
                "release",
                super::BuildOutputLayout::HostDefault,
            )
            .join("vapor-ide-host");
        std::fs::create_dir_all(explicit.parent().expect("explicit parent"))
            .expect("create explicit root");
        std::fs::create_dir_all(implicit.parent().expect("implicit parent"))
            .expect("create implicit root");
        std::fs::write(&explicit, b"managed").expect("write explicit artifact");
        std::fs::write(&implicit, b"implicit").expect("write implicit artifact");

        assert_eq!(
            target.build_output_file(
                &output,
                "vapor",
                "release",
                "vapor-ide-host",
                super::BuildOutputLayout::HostDefault,
            ),
            explicit
        );

        std::fs::remove_dir_all(output).expect("remove temporary artifact roots");
    }
}
