//! Managed Tracy profiler integration.
//!
//! Tracy's wire protocol is version-sensitive. This provider therefore pins an
//! explicit compatible profiler version; it never floats to "latest".
//!
//! Vapor prefers a verified GHF-built artifact. On Linux, if that artifact has
//! not been published yet, Vapor may perform one disposable source build into
//! Installation-owned tool state. The source/build tree is removed afterwards.

use crate::{
    DisplayServer, HostCapability, HostEnvironment, HostOperatingSystem, HostTarget,
    ManagedToolActivationPolicy, ManagedToolError, ManagedToolRequest, ManagedToolStage,
    ManagedToolValidationError, ReleaseAssetStatus, VaporInstallation,
    download_verified_github_release_asset, github_release_client,
};
use reqwest::blocking::Client;
use std::fmt;
use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::Command;

pub const TRACY_PROFILER_VERSION: &str = "0.14.0";

const TRACY_UPSTREAM_COMMIT: &str = "099df3de3dc37eca4712c06b8320fb9c53596edd";
const TRACY_SOURCE_ARCHIVE: &str =
    "https://github.com/wolfpld/tracy/archive/099df3de3dc37eca4712c06b8320fb9c53596edd.tar.gz";
const MAX_TRACY_SOURCE_ARCHIVE_BYTES: u64 = 512 * 1024 * 1024;

const MANAGED_RELEASE_REPOSITORY: &str = "GHF-Studios/Vapor";
const MANAGED_RELEASE_TAG_PREFIX: &str = "managed-tracy-v";

const TRACY_ANALYSIS_DIR: &str = "tools/tracy-analysis";

const TRACY_CSVEXPORT_NAMES: &[&str] = &["tracy-csvexport", "tracy-csvexport.exe"];

const TRACY_EXECUTABLE_NAMES: &[&str] = &[
    "tracy-profiler",
    "tracy-profiler.exe",
    "Tracy",
    "Tracy.exe",
    "Tracy-release",
    "Tracy-release.exe",
];

#[derive(Debug, Clone)]
struct ResolvedTracyProfiler {
    executable: PathBuf,
}

#[derive(Debug, Clone)]
pub struct ManagedTracyToolset {
    user_data_root: PathBuf,
    environment: HostEnvironment,
    request: ManagedToolRequest,
    pub profiler: PathBuf,
    pub csvexport: PathBuf,
}

#[derive(Debug, Clone)]
pub struct ManagedTracyRepair {
    pub profiler_installed: bool,
    pub analysis_installed: bool,
}

impl ManagedTracyToolset {
    /// Discover the Tracy tools for the User Data tree owned by an installation.
    pub fn discover_for_installation(installation: &VaporInstallation) -> Result<Self, TracyError> {
        Self::discover(&installation.user_data_root())
    }

    pub fn discover(user_data_root: &Path) -> Result<Self, TracyError> {
        let environment =
            HostEnvironment::current().map_err(|error| TracyError::message(error.to_string()))?;
        let request = tracy_request(&environment)?;
        let root = request.install_root(user_data_root, &environment);
        let profiler = request
            .installed_executable(&root)
            .unwrap_or_else(|| root.join(profiler_executable_name(&environment)));
        let csvexport =
            tracy_analysis_root(user_data_root, &environment).join(csvexport_executable_name());
        Ok(Self {
            user_data_root: user_data_root.to_path_buf(),
            environment,
            request,
            profiler,
            csvexport,
        })
    }

    pub fn profiler_installed(&self) -> bool {
        installed_tracy_executable(
            &self.request,
            &self
                .request
                .install_root(&self.user_data_root, &self.environment),
        )
        .is_some()
    }

    pub fn analysis_installed(&self) -> bool {
        csvexport_payload_is_installed(&self.csvexport)
    }

    pub fn is_installed(&self) -> bool {
        self.profiler_installed() && self.analysis_installed()
    }

    pub fn install_missing(&mut self) -> Result<ManagedTracyRepair, TracyError> {
        let mut profiler_installed = false;
        let mut analysis_installed = false;

        if !self.profiler_installed() {
            let resolved =
                acquire_managed_tracy(&self.user_data_root, &self.environment, &self.request)?;
            self.profiler = resolved.executable;
            profiler_installed = true;
        }

        if !self.analysis_installed() {
            self.csvexport =
                install_managed_tracy_csvexport(&self.user_data_root, &self.environment)?;
            analysis_installed = true;
        }

        Ok(ManagedTracyRepair {
            profiler_installed,
            analysis_installed,
        })
    }

    pub fn launch(&self) -> Result<(), TracyError> {
        if !self.profiler_installed() {
            return Err(TracyError::message(
                "Vapor's managed Tracy profiler is missing; repair the developer environment with `vapor toolchain repair`"
                    .to_owned(),
            ));
        }

        crate::managed_process::background_command(&self.profiler)
            .spawn()
            .map_err(|source| TracyError::io(self.profiler.clone(), source))?;
        Ok(())
    }

    pub fn csvexport_executable(&self) -> Result<&Path, TracyError> {
        if self.analysis_installed() {
            Ok(&self.csvexport)
        } else {
            Err(TracyError::message(
                "Vapor's managed Tracy analysis tooling is missing; repair the developer environment with `vapor toolchain repair`"
                    .to_owned(),
            ))
        }
    }
}

fn install_managed_tracy_csvexport(
    user_data_root: &Path,
    environment: &HostEnvironment,
) -> Result<PathBuf, TracyError> {
    let destination_root = tracy_analysis_root(user_data_root, environment);
    let destination = destination_root.join(csvexport_executable_name());
    let tools_root = user_data_root.join("tools");
    let relative_root = destination_root.strip_prefix(&tools_root).map_err(|_| {
        TracyError::message(format!(
            "Tracy analysis path `{}` is outside Vapor tools root `{}`",
            destination_root.display(),
            tools_root.display()
        ))
    })?;
    let mut stage =
        ManagedToolStage::create(user_data_root, "tracy-csvexport").map_err(TracyError::managed)?;
    if validate_csvexport_payload(&destination_root).is_ok() {
        return Ok(destination);
    }

    let payload = stage.payload_path();
    fs::create_dir(payload).map_err(|source| TracyError::io(payload.to_path_buf(), source))?;
    let staged_executable = payload.join(csvexport_executable_name());

    if environment.target.operating_system == HostOperatingSystem::Windows {
        let asset_target = tracy_release_target(environment)?;
        let asset = format!("tracy-csvexport-{TRACY_PROFILER_VERSION}-{asset_target}.exe");
        let client = github_release_client().map_err(TracyError::managed)?;
        match download_verified_github_release_asset(
            &client,
            MANAGED_RELEASE_REPOSITORY,
            &format!("{MANAGED_RELEASE_TAG_PREFIX}{TRACY_PROFILER_VERSION}"),
            &asset,
            &staged_executable,
            true,
        )
        .map_err(TracyError::managed)?
        {
            ReleaseAssetStatus::Downloaded => {}
            ReleaseAssetStatus::Missing => {
                return Err(TracyError::message(format!(
                    "no managed Tracy analysis artifact is available for {}; Vapor developer-environment provisioning for this target is incomplete",
                    environment.target.triple(),
                )));
            }
        }
    } else if environment.target != HostTarget::LINUX_X86_64_GNU {
        return Err(TracyError::message(format!(
            "no managed Tracy analysis artifact is available for {}; Vapor developer-environment provisioning for this target is incomplete",
            environment.target.triple(),
        )));
    } else {
        let client = github_release_client().map_err(TracyError::managed)?;
        ensure_command_available("cmake")?;

        let archive_path = stage.path().join("tracy-source.tar.gz");
        let unpack_root = stage.path().join("source");
        let build_root = stage.path().join("build");
        fs::create_dir_all(&unpack_root)
            .map_err(|source| TracyError::io(unpack_root.clone(), source))?;

        download_bounded_tracy_source(&client, &archive_path)?;
        crate::archive_extract::extract_tar_gz(
            &archive_path,
            &unpack_root,
            crate::archive_extract::TarExtractionPolicy::source_tree(),
        )
        .map_err(|error| {
            TracyError::message(format!("could not extract Tracy source archive: {error}"))
        })?;

        let source_root = fs::read_dir(&unpack_root)
            .map_err(|source| TracyError::io(unpack_root.clone(), source))?
            .flatten()
            .map(|entry| entry.path())
            .find(|path| path.join("csvexport/CMakeLists.txt").is_file())
            .ok_or_else(|| {
                TracyError::message(
                    "downloaded Tracy source has no csvexport/CMakeLists.txt".to_owned(),
                )
            })?;

        run_command(
            crate::managed_process::background_command("cmake")
                .arg("-B")
                .arg(&build_root)
                .arg("-S")
                .arg(source_root.join("csvexport"))
                .arg("-DCMAKE_BUILD_TYPE=Release")
                .arg(format!("-DGIT_REV={TRACY_UPSTREAM_COMMIT}")),
            "configure Tracy csvexport",
        )?;
        run_command(
            crate::managed_process::background_command("cmake")
                .arg("--build")
                .arg(&build_root)
                .arg("--parallel"),
            "build Tracy csvexport",
        )?;

        let built = find_named_executable_recursive(&build_root, TRACY_CSVEXPORT_NAMES, 0)
            .ok_or_else(|| {
                TracyError::message(format!(
                    "Tracy csvexport build completed but no executable was found under `{}`",
                    build_root.display()
                ))
            })?;

        fs::copy(&built, &staged_executable)
            .map_err(|source| TracyError::io(staged_executable.clone(), source))?;

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut permissions = fs::metadata(&staged_executable)
                .map_err(|source| TracyError::io(staged_executable.clone(), source))?
                .permissions();
            permissions.set_mode(0o755);
            fs::set_permissions(&staged_executable, permissions)
                .map_err(|source| TracyError::io(staged_executable.clone(), source))?;
        }
    }

    stage
        .activate_directory(
            relative_root,
            ManagedToolActivationPolicy::ReplaceVerified,
            |staged| {
                validate_csvexport_payload(staged)
                    .map_err(|error| Box::new(error) as ManagedToolValidationError)
            },
            |active| {
                validate_csvexport_payload(active)
                    .map_err(|error| Box::new(error) as ManagedToolValidationError)
            },
        )
        .map_err(TracyError::managed)?;
    Ok(destination)
}

fn tracy_analysis_root(user_data_root: &Path, environment: &HostEnvironment) -> PathBuf {
    user_data_root
        .join(TRACY_ANALYSIS_DIR)
        .join(TRACY_PROFILER_VERSION)
        .join(environment.target.triple())
}

fn csvexport_executable_name() -> &'static str {
    if cfg!(windows) {
        "tracy-csvexport.exe"
    } else {
        "tracy-csvexport"
    }
}

fn find_named_executable_recursive(root: &Path, names: &[&str], depth: usize) -> Option<PathBuf> {
    if depth > 4 {
        return None;
    }

    for entry in fs::read_dir(root).ok()?.flatten() {
        let path = entry.path();
        if path.is_file() {
            let name = path.file_name()?.to_str()?;
            if names.contains(&name) {
                return Some(path);
            }
        } else if path.is_dir()
            && let Some(found) = find_named_executable_recursive(&path, names, depth + 1)
        {
            return Some(found);
        }
    }

    None
}

fn profiler_executable_name(environment: &HostEnvironment) -> &'static str {
    match environment.target.operating_system {
        HostOperatingSystem::Windows => "tracy-profiler.exe",
        HostOperatingSystem::Linux => "tracy-profiler",
    }
}

/// Tracy is a separate host process, so its release asset follows the native
/// host toolchain ABI rather than Vapor's application ABI. Windows gnullvm and
/// MSVC Vapor installations both run the published native MSVC Tracy tools.
fn tracy_release_target(environment: &HostEnvironment) -> Result<&'static str, TracyError> {
    environment.target.rustup_host_triple().ok_or_else(|| {
        TracyError::message(format!(
            "no native Tracy release target is defined for {}",
            environment.target.triple(),
        ))
    })
}

fn resolved(executable: PathBuf) -> ResolvedTracyProfiler {
    ResolvedTracyProfiler { executable }
}

fn tracy_executable_names() -> Vec<String> {
    TRACY_EXECUTABLE_NAMES
        .iter()
        .map(|name| (*name).to_owned())
        .collect()
}

fn tracy_request(environment: &HostEnvironment) -> Result<ManagedToolRequest, TracyError> {
    let required_capabilities = match environment.target.operating_system {
        HostOperatingSystem::Linux => {
            let display = environment.display_server().ok_or_else(|| {
                TracyError::message(
                    "Vapor cannot choose a Linux Tracy artifact because no X11/Wayland \
                     display capability was detected; use `--tracy PATH` to override"
                        .to_owned(),
                )
            })?;
            vec![HostCapability::Display(display)]
        }
        HostOperatingSystem::Windows => Vec::new(),
    };

    let request = ManagedToolRequest::new(
        "tracy",
        TRACY_PROFILER_VERSION,
        tracy_executable_names(),
        required_capabilities,
    );

    if !request.matches_environment(environment) {
        return Err(TracyError::message(format!(
            "the current host environment does not satisfy Tracy's required capabilities: {}",
            request.environment_key()
        )));
    }

    Ok(request)
}

fn acquire_managed_tracy(
    user_data_root: &Path,
    environment: &HostEnvironment,
    request: &ManagedToolRequest,
) -> Result<ResolvedTracyProfiler, TracyError> {
    let root = request.install_root(user_data_root, environment);
    let tools_root = user_data_root.join("tools");
    let relative_root = root.strip_prefix(&tools_root).map_err(|_| {
        TracyError::message(format!(
            "Tracy managed path `{}` is outside Vapor tools root `{}`",
            root.display(),
            tools_root.display()
        ))
    })?;
    let mut stage =
        ManagedToolStage::create(user_data_root, "tracy").map_err(TracyError::managed)?;
    if let Some(executable) = installed_tracy_executable(request, &root) {
        return Ok(resolved(executable));
    }

    let variant = tracy_variant(environment)?;
    let executable_name = match environment.target.operating_system {
        HostOperatingSystem::Windows => "tracy-profiler.exe",
        HostOperatingSystem::Linux => "tracy-profiler",
    };

    let binary_asset = format!(
        "tracy-profiler-{}-{}-{}{}",
        TRACY_PROFILER_VERSION,
        tracy_release_target(environment)?,
        variant,
        if environment.target.operating_system == HostOperatingSystem::Windows {
            ".exe"
        } else {
            ""
        }
    );

    let license_asset = format!("tracy-license-{TRACY_PROFILER_VERSION}.txt");
    let release_tag = format!("{MANAGED_RELEASE_TAG_PREFIX}{TRACY_PROFILER_VERSION}");
    let client = github_release_client().map_err(TracyError::managed)?;

    let payload = stage.payload_path();
    fs::create_dir(payload).map_err(|source| TracyError::io(payload.to_path_buf(), source))?;
    let license_destination = payload.join("LICENSE.tracy");
    let executable_destination = payload.join(executable_name);

    let release_payload = match download_verified_github_release_asset(
        &client,
        MANAGED_RELEASE_REPOSITORY,
        &release_tag,
        &license_asset,
        &license_destination,
        false,
    )
    .map_err(TracyError::managed)?
    {
        ReleaseAssetStatus::Downloaded => {
            match download_verified_github_release_asset(
                &client,
                MANAGED_RELEASE_REPOSITORY,
                &release_tag,
                &binary_asset,
                &executable_destination,
                true,
            )
            .map_err(TracyError::managed)?
            {
                ReleaseAssetStatus::Downloaded => true,
                ReleaseAssetStatus::Missing => false,
            }
        }
        ReleaseAssetStatus::Missing => false,
    };

    if !release_payload {
        let _ = fs::remove_file(&license_destination);
        let _ = fs::remove_file(&executable_destination);
    }

    if !release_payload && environment.target != HostTarget::LINUX_X86_64_GNU {
        return Err(TracyError::message(format!(
            "no managed Tracy {} artifact is published for {} / {}; \
             Vapor developer-environment provisioning for this target is incomplete",
            TRACY_PROFILER_VERSION,
            environment.target.triple(),
            variant
        )));
    }

    if !release_payload {
        build_tracy_from_source(
            &client,
            stage.path(),
            payload,
            environment.display_server().ok_or_else(|| {
                TracyError::message("Linux Tracy source build requires X11 or Wayland".to_owned())
            })?,
        )?;
    }

    let validate = |directory: &Path| {
        validate_tracy_payload(directory, executable_name)
            .map_err(|error| Box::new(error) as ManagedToolValidationError)
    };
    stage
        .activate_directory(
            relative_root,
            ManagedToolActivationPolicy::ReplaceVerified,
            validate,
            |active| {
                validate_tracy_payload(active, executable_name)
                    .map_err(|error| Box::new(error) as ManagedToolValidationError)
            },
        )
        .map_err(TracyError::managed)?;

    Ok(resolved(root.join(executable_name)))
}

fn validate_tracy_payload(root: &Path, executable_name: &str) -> io::Result<()> {
    validate_managed_executable(root, executable_name)?;
    if !root.join("LICENSE.tracy").is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Tracy payload is missing `LICENSE.tracy`",
        ));
    }
    Ok(())
}

fn installed_tracy_executable(request: &ManagedToolRequest, root: &Path) -> Option<PathBuf> {
    let executable = request.installed_executable(root)?;
    let name = executable.file_name()?.to_str()?;
    validate_tracy_payload(root, name).ok()?;
    Some(executable)
}

fn validate_csvexport_payload(root: &Path) -> io::Result<()> {
    validate_managed_executable(root, csvexport_executable_name())
}

fn csvexport_payload_is_installed(executable: &Path) -> bool {
    executable
        .parent()
        .is_some_and(|root| validate_csvexport_payload(root).is_ok())
}

fn validate_managed_executable(root: &Path, executable_name: &str) -> io::Result<()> {
    let executable = root.join(executable_name);
    if !executable.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("managed Tracy payload is missing `{executable_name}`"),
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(&executable)?.permissions().mode();
        if mode & 0o111 == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("managed Tracy payload `{executable_name}` is not executable"),
            ));
        }
    }
    Ok(())
}

fn tracy_variant(environment: &HostEnvironment) -> Result<&'static str, TracyError> {
    match environment.target.operating_system {
        HostOperatingSystem::Windows => Ok("native"),
        HostOperatingSystem::Linux => match environment.display_server() {
            Some(DisplayServer::X11) => Ok("x11"),
            Some(DisplayServer::Wayland) => Ok("wayland"),
            None => Err(TracyError::message(
                "Linux Tracy requires a detected X11 or Wayland display".to_owned(),
            )),
        },
    }
}

fn build_tracy_from_source(
    client: &Client,
    staging_root: &Path,
    destination_root: &Path,
    display: DisplayServer,
) -> Result<(), TracyError> {
    let result = (|| {
        ensure_command_available("cmake")?;

        let archive_path = staging_root.join("tracy-source.tar.gz");
        let unpack_root = staging_root.join("source");
        let build_root = staging_root.join("build");

        fs::create_dir_all(&unpack_root)
            .map_err(|source| TracyError::io(unpack_root.clone(), source))?;

        download_bounded_tracy_source(client, &archive_path)?;
        crate::archive_extract::extract_tar_gz(
            &archive_path,
            &unpack_root,
            crate::archive_extract::TarExtractionPolicy::source_tree(),
        )
        .map_err(|error| {
            TracyError::message(format!("could not extract Tracy source archive: {error}"))
        })?;

        let source_root = fs::read_dir(&unpack_root)
            .map_err(|source| TracyError::io(unpack_root.clone(), source))?
            .flatten()
            .map(|entry| entry.path())
            .find(|path| path.join("profiler/CMakeLists.txt").is_file())
            .ok_or_else(|| {
                TracyError::message(
                    "downloaded Tracy source archive has no profiler/CMakeLists.txt".to_owned(),
                )
            })?;

        let mut configure = crate::managed_process::background_command("cmake");
        configure
            .arg("-B")
            .arg(&build_root)
            .arg("-S")
            .arg(source_root.join("profiler"))
            .arg("-DCMAKE_BUILD_TYPE=Release")
            .arg(format!("-DGIT_REV={TRACY_UPSTREAM_COMMIT}"));

        match display {
            DisplayServer::X11 => {
                configure.arg("-DLEGACY=ON");
            }
            DisplayServer::Wayland => {
                configure.arg("-DLEGACY=OFF");
            }
        }

        run_command(&mut configure, "configure Tracy profiler")?;

        run_command(
            crate::managed_process::background_command("cmake")
                .arg("--build")
                .arg(&build_root)
                .arg("--parallel"),
            "build Tracy profiler",
        )?;

        let built = find_built_profiler(&build_root).ok_or_else(|| {
            TracyError::message(format!(
                "Tracy build completed but no profiler executable was found under `{}`",
                build_root.display()
            ))
        })?;

        fs::create_dir_all(destination_root)
            .map_err(|source| TracyError::io(destination_root.to_path_buf(), source))?;

        let license_source = source_root.join("LICENSE");
        let license_destination = destination_root.join("LICENSE.tracy");
        fs::copy(&license_source, &license_destination)
            .map_err(|source| TracyError::io(license_destination.clone(), source))?;

        let executable_destination = destination_root.join("tracy-profiler");
        let temporary_executable = destination_root.join(".tracy-profiler.partial");

        fs::copy(&built, &temporary_executable)
            .map_err(|source| TracyError::io(temporary_executable.clone(), source))?;

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut permissions = fs::metadata(&temporary_executable)
                .map_err(|source| TracyError::io(temporary_executable.clone(), source))?
                .permissions();
            permissions.set_mode(0o755);
            fs::set_permissions(&temporary_executable, permissions)
                .map_err(|source| TracyError::io(temporary_executable.clone(), source))?;
        }

        if executable_destination.exists() {
            fs::remove_file(&executable_destination)
                .map_err(|source| TracyError::io(executable_destination.clone(), source))?;
        }

        fs::rename(&temporary_executable, &executable_destination)
            .map_err(|source| TracyError::io(executable_destination, source))?;

        Ok(())
    })();
    result
}

fn ensure_command_available(command: &'static str) -> Result<(), TracyError> {
    crate::managed_process::background_command(command)
        .arg("--version")
        .output()
        .map(|_| ())
        .map_err(|source| {
            TracyError::message(format!(
                "managed Tracy source fallback needs `{command}` but it could not be started: {source}"
            ))
        })
}

fn download_bounded_tracy_source(client: &Client, archive_path: &Path) -> Result<(), TracyError> {
    let mut response = client
        .get(TRACY_SOURCE_ARCHIVE)
        .send()
        .map_err(TracyError::http)?
        .error_for_status()
        .map_err(TracyError::http)?;
    if response
        .content_length()
        .is_some_and(|length| length > MAX_TRACY_SOURCE_ARCHIVE_BYTES)
    {
        return Err(TracyError::message(format!(
            "Tracy source archive exceeds the {} MiB download limit",
            MAX_TRACY_SOURCE_ARCHIVE_BYTES / (1024 * 1024)
        )));
    }
    let mut file = fs::File::create(archive_path)
        .map_err(|source| TracyError::io(archive_path.to_path_buf(), source))?;
    let copied = io::copy(
        &mut response.by_ref().take(MAX_TRACY_SOURCE_ARCHIVE_BYTES + 1),
        &mut file,
    )
    .map_err(|source| TracyError::io(archive_path.to_path_buf(), source))?;
    if copied > MAX_TRACY_SOURCE_ARCHIVE_BYTES {
        return Err(TracyError::message(format!(
            "Tracy source archive exceeds the {} MiB download limit",
            MAX_TRACY_SOURCE_ARCHIVE_BYTES / (1024 * 1024)
        )));
    }
    file.sync_all()
        .map_err(|source| TracyError::io(archive_path.to_path_buf(), source))
}

fn run_command(command: &mut Command, description: &'static str) -> Result<(), TracyError> {
    let status = command
        .status()
        .map_err(|source| TracyError::message(format!("failed to {description}: {source}")))?;

    if status.success() {
        Ok(())
    } else {
        Err(TracyError::message(format!(
            "failed to {description}: process exited with {status}"
        )))
    }
}

fn find_built_profiler(root: &Path) -> Option<PathBuf> {
    let direct = [
        root.join("tracy-profiler"),
        root.join("tracy-profiler.exe"),
        root.join("Release/tracy-profiler.exe"),
    ];

    if let Some(found) = direct.into_iter().find(|path| path.is_file()) {
        return Some(found);
    }

    find_built_profiler_recursive(root, 0)
}

fn find_built_profiler_recursive(root: &Path, depth: usize) -> Option<PathBuf> {
    if depth > 3 {
        return None;
    }

    for entry in fs::read_dir(root).ok()?.flatten() {
        let path = entry.path();
        if path.is_file() {
            let name = path.file_name()?.to_str()?;
            if name == "tracy-profiler" || name == "tracy-profiler.exe" {
                return Some(path);
            }
        } else if path.is_dir()
            && let Some(found) = find_built_profiler_recursive(&path, depth + 1)
        {
            return Some(found);
        }
    }

    None
}

#[derive(Debug)]
pub struct TracyError {
    message: String,
    managed: Option<ManagedToolError>,
    io: Option<io::Error>,
    http: Option<reqwest::Error>,
}

impl TracyError {
    fn message(message: String) -> Self {
        Self {
            message,
            managed: None,
            io: None,
            http: None,
        }
    }

    fn managed(error: ManagedToolError) -> Self {
        Self {
            message: error.to_string(),
            managed: Some(error),
            io: None,
            http: None,
        }
    }

    fn io(path: PathBuf, source: io::Error) -> Self {
        let message = format!("failed to access `{}`: {source}", path.display());
        Self {
            message,
            managed: None,
            io: Some(source),
            http: None,
        }
    }

    fn http(error: reqwest::Error) -> Self {
        Self {
            message: format!("failed to acquire Tracy source: {error}"),
            managed: None,
            io: None,
            http: Some(error),
        }
    }
}

impl fmt::Display for TracyError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for TracyError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        if let Some(error) = &self.managed {
            return Some(error);
        }
        if let Some(error) = &self.io {
            return Some(error);
        }
        if let Some(error) = &self.http {
            return Some(error);
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn installation_discovery_places_tracy_under_user_data_not_app_home() {
        let temporary = tempfile::tempdir().unwrap();
        let app_home = temporary.path().join("app-home");
        let user_data = temporary.path().join("user-data");
        let installation = VaporInstallation::initialize_home(&app_home)
            .unwrap()
            .with_test_user_data_root(user_data.clone());

        let tracy = ManagedTracyToolset::discover_for_installation(&installation).unwrap();

        assert!(tracy.profiler.starts_with(user_data.join("tools/tracy")));
        assert!(
            tracy
                .csvexport
                .starts_with(user_data.join("tools/tracy-analysis"))
        );
        assert!(!tracy.profiler.starts_with(app_home.join("tools/tracy")));
        assert!(
            !tracy
                .csvexport
                .starts_with(app_home.join("tools/tracy-analysis"))
        );
    }

    #[test]
    fn tracy_payload_requires_profiler_and_license() {
        let temporary = tempfile::tempdir().unwrap();
        let root = temporary.path();
        let profiler = root.join("tracy-profiler");
        fs::write(&profiler, b"profiler").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&profiler, fs::Permissions::from_mode(0o755)).unwrap();
        }
        fs::write(root.join("LICENSE.tracy"), b"license").unwrap();

        validate_tracy_payload(root, "tracy-profiler").expect("complete Tracy payload");
    }

    #[test]
    fn existing_tracy_is_ready_only_when_payload_and_license_are_valid() {
        let temporary = tempfile::tempdir().unwrap();
        let root = temporary.path();
        let profiler = root.join("tracy-profiler");
        fs::write(&profiler, b"profiler").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&profiler, fs::Permissions::from_mode(0o755)).unwrap();
        }
        let request =
            ManagedToolRequest::new("tracy", TRACY_PROFILER_VERSION, ["tracy-profiler"], []);

        assert!(installed_tracy_executable(&request, root).is_none());
        fs::write(root.join("LICENSE.tracy"), b"license").unwrap();
        assert_eq!(installed_tracy_executable(&request, root), Some(profiler));
    }

    #[test]
    fn tracy_payload_rejects_missing_license() {
        let temporary = tempfile::tempdir().unwrap();
        let profiler = temporary.path().join("tracy-profiler");
        fs::write(&profiler, b"profiler").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&profiler, fs::Permissions::from_mode(0o755)).unwrap();
        }

        let error = validate_tracy_payload(temporary.path(), "tracy-profiler")
            .expect_err("license is required");

        assert!(error.to_string().contains("LICENSE.tracy"));
    }

    #[test]
    fn tracy_payload_rejects_missing_profiler() {
        let temporary = tempfile::tempdir().unwrap();
        fs::write(temporary.path().join("LICENSE.tracy"), b"license").unwrap();

        let error = validate_tracy_payload(temporary.path(), "tracy-profiler")
            .expect_err("profiler is required");

        assert!(error.to_string().contains("tracy-profiler"));
    }

    #[cfg(unix)]
    #[test]
    fn tracy_payload_rejects_non_executable_profiler() {
        use std::os::unix::fs::PermissionsExt;

        let temporary = tempfile::tempdir().unwrap();
        let profiler = temporary.path().join("tracy-profiler");
        fs::write(&profiler, b"profiler").unwrap();
        fs::set_permissions(&profiler, fs::Permissions::from_mode(0o644)).unwrap();
        fs::write(temporary.path().join("LICENSE.tracy"), b"license").unwrap();

        let error = validate_tracy_payload(temporary.path(), "tracy-profiler")
            .expect_err("profiler must be executable");

        assert!(error.to_string().contains("not executable"));
    }

    #[test]
    fn csvexport_payload_requires_its_versioned_executable() {
        let temporary = tempfile::tempdir().unwrap();
        let executable = temporary.path().join(csvexport_executable_name());
        fs::write(&executable, b"csvexport").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&executable, fs::Permissions::from_mode(0o755)).unwrap();
        }

        validate_csvexport_payload(temporary.path()).expect("complete csvexport payload");
    }

    #[test]
    fn csvexport_payload_rejects_missing_executable() {
        let temporary = tempfile::tempdir().unwrap();

        let error =
            validate_csvexport_payload(temporary.path()).expect_err("csvexport binary is required");

        assert!(error.to_string().contains(csvexport_executable_name()));
    }

    #[cfg(unix)]
    #[test]
    fn csvexport_readiness_rejects_non_executable_existing_file() {
        use std::os::unix::fs::PermissionsExt;

        let temporary = tempfile::tempdir().unwrap();
        let executable = temporary.path().join(csvexport_executable_name());
        fs::write(&executable, b"not executable").unwrap();
        fs::set_permissions(&executable, fs::Permissions::from_mode(0o644)).unwrap();

        assert!(!csvexport_payload_is_installed(&executable));
    }
}
