//! Deterministic assembly of standalone Vapor release archives.

use flate2::{Compression, GzBuilder};
use ring::digest::{Context, SHA256};
use std::{
    error::Error,
    fmt,
    fs::{self, File, Metadata},
    io::{self, Read},
    path::{Component, Path, PathBuf},
};
use tar::{Builder, EntryType, Header};

const MAX_VERSION_LENGTH: usize = 128;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StandalonePlatform {
    LinuxX86_64,
    WindowsX86_64,
}

impl StandalonePlatform {
    pub fn target(self) -> &'static str {
        match self {
            Self::LinuxX86_64 => "x86_64-unknown-linux-gnu",
            Self::WindowsX86_64 => "x86_64-pc-windows-gnullvm",
        }
    }

    pub fn launcher(self) -> &'static str {
        match self {
            Self::LinuxX86_64 => "vapor-launch.sh",
            Self::WindowsX86_64 => "vapor-launch.cmd",
        }
    }

    pub fn archive_name(self) -> &'static str {
        match self {
            Self::LinuxX86_64 => "vapor-linux.tar.gz",
            Self::WindowsX86_64 => "vapor-windows.tar.gz",
        }
    }

    pub fn required_runtime_files(self) -> &'static [&'static str] {
        match self {
            Self::LinuxX86_64 => &[
                "vapor-entrypoint",
                "vapor",
                "vapor-installer",
                "vapor-gui",
                "vapor-setup",
                "vapor-client-service",
                "vapor-ide-host",
                "vapor-steam-provider",
                "libsteam_api.so",
            ],
            Self::WindowsX86_64 => &[
                "vapor-entrypoint.exe",
                "vapor.exe",
                "vapor-installer.exe",
                "vapor-gui.exe",
                "vapor-setup.exe",
                "vapor-client-service.exe",
                "vapor-ide-host.exe",
                "vapor-steam-provider.exe",
                "steam_api64.dll",
                "libunwind.dll",
            ],
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StandaloneArchive {
    pub path: PathBuf,
    pub size: u64,
    pub sha256: String,
}

#[derive(Debug)]
pub struct StandalonePackageError(String);

impl fmt::Display for StandalonePackageError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl Error for StandalonePackageError {}

/// Package an already-staged Vapor application for either supported target.
/// This function does not build, sign, publish, activate, or deploy the stage.
pub fn package_standalone_archive(
    stage_root: &Path,
    app_manifest_template: &Path,
    vapor_home_marker: &Path,
    platform: StandalonePlatform,
    version: &str,
    output: &Path,
) -> Result<StandaloneArchive, StandalonePackageError> {
    validate_version(version)?;
    let stage_root = canonical_real_directory(stage_root, "staged app root")?;
    if output.file_name().and_then(|name| name.to_str()) != Some(platform.archive_name()) {
        return Err(package_error(format!(
            "{} archive output must be named {}",
            platform.target(),
            platform.archive_name()
        )));
    }
    let template = read_regular_file(app_manifest_template, "standalone app manifest template")?;
    let home_marker = read_regular_file(vapor_home_marker, "Vapor home marker")?;
    let template = std::str::from_utf8(&template)
        .map_err(|error| package_error(format!("standalone app manifest is not UTF-8: {error}")))?;
    let app_manifest = versioned_app_manifest(template, version)?;
    validate_vapor_home_marker(&home_marker)?;
    validate_stage(&stage_root, platform)?;

    let output_parent = output
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(output_parent)
        .map_err(|error| error_at("create archive output directory", output_parent, error))?;
    match fs::symlink_metadata(output) {
        Ok(_) => {
            return Err(package_error(format!(
                "archive output already exists: {}",
                output.display()
            )));
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error_at("inspect archive output", output, error)),
    }

    let parent = tempfile::Builder::new()
        .prefix(".vapor-package-")
        .tempfile_in(output_parent)
        .map_err(|error| error_at("create temporary archive", output_parent, error))?;
    let file = parent
        .reopen()
        .map_err(|error| error_at("open temporary archive", output_parent, error))?;
    let gzip = GzBuilder::new()
        .mtime(0)
        .operating_system(255)
        .write(file, Compression::default());
    let mut archive = Builder::new(gzip);
    append_archive_root(&mut archive)?;

    let mut entries = Vec::new();
    for relative in [
        PathBuf::from("bin").join(platform.target()),
        PathBuf::from("bin").join(platform.launcher()),
        PathBuf::from("resources/vapor/tools"),
        PathBuf::from("metadata/toolchain.toml"),
    ] {
        collect_entries(&stage_root, &relative, &mut entries)?;
    }
    for path in [
        Path::new("bin"),
        Path::new("resources"),
        Path::new("resources/vapor"),
        Path::new("metadata"),
    ] {
        let metadata = fs::symlink_metadata(stage_root.join(path))
            .map_err(|error| error_at("inspect stage directory", &stage_root.join(path), error))?;
        if !metadata.is_dir() || metadata.file_type().is_symlink() {
            return Err(package_error(format!(
                "stage path must be a real directory: {}",
                path.display()
            )));
        }
        entries.push(ArchiveEntry::Directory(path.to_path_buf(), metadata));
    }
    entries.push(ArchiveEntry::Bytes(
        PathBuf::from("App.vapor.toml"),
        app_manifest.into_bytes(),
    ));
    entries.push(ArchiveEntry::Bytes(
        PathBuf::from("Vapor-Home.toml"),
        home_marker,
    ));
    entries.sort_by(|left, right| left.path().cmp(right.path()));
    for entry in entries {
        append_entry(&mut archive, &stage_root, entry, platform)?;
    }

    let gzip = archive
        .into_inner()
        .map_err(|error| package_error(format!("finish archive entries: {error}")))?;
    let file = gzip
        .finish()
        .map_err(|error| package_error(format!("finish compressed archive: {error}")))?;
    file.sync_all()
        .map_err(|error| error_at("flush archive", output, error))?;
    let mut permissions = file
        .metadata()
        .map_err(|error| error_at("inspect completed archive", output, error))?
        .permissions();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        permissions.set_mode(0o644);
    }
    file.set_permissions(permissions)
        .map_err(|error| error_at("set archive permissions", output, error))?;
    let temporary_path = parent.into_temp_path();
    temporary_path.persist_noclobber(output).map_err(|error| {
        package_error(format!("promote archive to {}: {error}", output.display()))
    })?;
    let (size, sha256) = digest_file(output)?;
    Ok(StandaloneArchive {
        path: output.to_path_buf(),
        size,
        sha256,
    })
}

#[derive(Debug)]
enum ArchiveEntry {
    Directory(PathBuf, Metadata),
    File(PathBuf, Metadata),
    Bytes(PathBuf, Vec<u8>),
}

impl ArchiveEntry {
    fn path(&self) -> &Path {
        match self {
            Self::Directory(path, _) | Self::File(path, _) | Self::Bytes(path, _) => path,
        }
    }
}

fn validate_stage(root: &Path, platform: StandalonePlatform) -> Result<(), StandalonePackageError> {
    for relative in [
        PathBuf::from("bin").join(platform.target()),
        PathBuf::from("bin").join(platform.launcher()),
        PathBuf::from("resources/vapor/tools"),
        PathBuf::from("metadata/toolchain.toml"),
    ] {
        let path = root.join(&relative);
        let metadata = fs::symlink_metadata(&path)
            .map_err(|error| error_at("inspect required release input", &path, error))?;
        if metadata.file_type().is_symlink() {
            return Err(package_error(format!(
                "release input must not be a symbolic link: {}",
                relative.display()
            )));
        }
        let expected_directory = relative == Path::new("resources/vapor/tools")
            || relative == Path::new("bin").join(platform.target());
        if metadata.is_dir() != expected_directory {
            return Err(package_error(format!(
                "release input has the wrong file type: {}",
                relative.display()
            )));
        }
    }
    for filename in platform.required_runtime_files() {
        let path = root.join("bin").join(platform.target()).join(filename);
        let metadata = fs::symlink_metadata(&path)
            .map_err(|error| error_at("inspect required runtime file", &path, error))?;
        if !metadata.is_file() || metadata.file_type().is_symlink() {
            return Err(package_error(format!(
                "required runtime file is not a regular file: bin/{}/{filename}",
                platform.target()
            )));
        }
        validate_tree(
            root,
            &PathBuf::from("bin").join(platform.target()).join(filename),
        )?;
    }
    for relative in [
        PathBuf::from("bin").join(platform.target()),
        PathBuf::from("resources/vapor/tools"),
        PathBuf::from("metadata/toolchain.toml"),
    ] {
        validate_tree(root, &relative)?;
    }
    let pin = fs::read_to_string(root.join("metadata/toolchain.toml")).map_err(|error| {
        error_at(
            "read staged toolchain metadata",
            &root.join("metadata/toolchain.toml"),
            error,
        )
    })?;
    let pin: toml::Value = toml::from_str(&pin).map_err(|error| {
        package_error(format!(
            "staged toolchain metadata is invalid TOML: {error}"
        ))
    })?;
    if pin.get("schema").and_then(toml::Value::as_integer) != Some(1)
        || pin.get("channel").and_then(toml::Value::as_str) != Some("stable")
        || pin
            .get("version")
            .and_then(toml::Value::as_str)
            .is_none_or(str::is_empty)
        || pin
            .get("date")
            .and_then(toml::Value::as_str)
            .is_none_or(str::is_empty)
    {
        return Err(package_error(
            "staged toolchain metadata must declare schema 1 and a pinned stable toolchain".into(),
        ));
    }
    Ok(())
}

fn validate_tree(root: &Path, relative: &Path) -> Result<(), StandalonePackageError> {
    let path = root.join(relative);
    let metadata = fs::symlink_metadata(&path)
        .map_err(|error| error_at("inspect release input", &path, error))?;
    if metadata.file_type().is_symlink() {
        return Err(package_error(format!(
            "release input must not contain a symbolic link: {}",
            relative.display()
        )));
    }
    if metadata.is_dir() {
        let mut children = fs::read_dir(&path)
            .map_err(|error| error_at("read release directory", &path, error))?
            .map(|entry| entry.map(|entry| entry.path()))
            .collect::<Result<Vec<_>, _>>()
            .map_err(|error| error_at("read release directory", &path, error))?;
        children.sort();
        for child in children {
            let child_relative = child.strip_prefix(root).expect("descendant of stage root");
            validate_tree(root, child_relative)?;
        }
        Ok(())
    } else if metadata.is_file() {
        Ok(())
    } else {
        Err(package_error(format!(
            "release input contains an unsupported filesystem entry: {}",
            relative.display()
        )))
    }
}

fn collect_entries(
    root: &Path,
    relative: &Path,
    entries: &mut Vec<ArchiveEntry>,
) -> Result<(), StandalonePackageError> {
    let path = root.join(relative);
    let metadata = fs::symlink_metadata(&path)
        .map_err(|error| error_at("inspect release input", &path, error))?;
    if metadata.file_type().is_symlink() {
        return Err(package_error(format!(
            "release input must not contain a symbolic link: {}",
            relative.display()
        )));
    }
    if metadata.is_dir() {
        entries.push(ArchiveEntry::Directory(relative.to_path_buf(), metadata));
        let mut children = fs::read_dir(&path)
            .map_err(|error| error_at("read release directory", &path, error))?
            .map(|entry| entry.map(|entry| entry.path()))
            .collect::<Result<Vec<_>, _>>()
            .map_err(|error| error_at("read release directory", &path, error))?;
        children.sort();
        for child in children {
            let child_relative = child.strip_prefix(root).expect("descendant of stage root");
            collect_entries(root, child_relative, entries)?;
        }
    } else if metadata.is_file() {
        ensure_portable_archive_path(relative)?;
        entries.push(ArchiveEntry::File(relative.to_path_buf(), metadata));
    } else {
        return Err(package_error(format!(
            "release input contains an unsupported filesystem entry: {}",
            relative.display()
        )));
    }
    Ok(())
}

fn append_archive_root(
    archive: &mut Builder<impl io::Write>,
) -> Result<(), StandalonePackageError> {
    let mut header = normalized_header(EntryType::Directory, 0, 0o755);
    archive
        .append_data(&mut header, ".", io::empty())
        .map_err(|error| package_error(format!("write archive root: {error}")))
}

fn append_entry(
    archive: &mut Builder<impl io::Write>,
    root: &Path,
    entry: ArchiveEntry,
    platform: StandalonePlatform,
) -> Result<(), StandalonePackageError> {
    let relative = entry.path().to_path_buf();
    ensure_portable_archive_path(&relative)?;
    match entry {
        ArchiveEntry::Directory(path, metadata) => {
            let mode = portable_mode(&path, &metadata, platform, true);
            let mut header = normalized_header(EntryType::Directory, 0, mode);
            archive
                .append_data(&mut header, archive_path(&path)?, io::empty())
                .map_err(|error| package_error(format!("write archive directory: {error}")))
        }
        ArchiveEntry::File(path, metadata) => {
            let source = root.join(&path);
            let mut file = File::open(&source)
                .map_err(|error| error_at("open release input", &source, error))?;
            let mode = portable_mode(&path, &metadata, platform, false);
            let mut header = normalized_header(EntryType::Regular, metadata.len(), mode);
            archive
                .append_data(&mut header, archive_path(&path)?, &mut file)
                .map_err(|error| package_error(format!("write archive file: {error}")))
        }
        ArchiveEntry::Bytes(path, bytes) => {
            let mut header = normalized_header(EntryType::Regular, bytes.len() as u64, 0o644);
            archive
                .append_data(&mut header, archive_path(&path)?, bytes.as_slice())
                .map_err(|error| package_error(format!("write generated archive file: {error}")))
        }
    }
}

fn portable_mode(
    path: &Path,
    metadata: &Metadata,
    platform: StandalonePlatform,
    directory: bool,
) -> u32 {
    if directory {
        return 0o755;
    }
    if platform == StandalonePlatform::LinuxX86_64 {
        if path == Path::new("bin/vapor-launch.sh")
            || (path.starts_with(Path::new("bin").join(platform.target()))
                && !path.extension().is_some_and(|extension| extension == "so"))
            || (path.starts_with("resources/vapor/tools") && is_executable(metadata))
        {
            return 0o755;
        }
    }
    if platform == StandalonePlatform::WindowsX86_64
        && path.starts_with("resources/vapor/tools")
        && is_executable(metadata)
    {
        return 0o755;
    }
    0o644
}

#[cfg(unix)]
fn is_executable(metadata: &Metadata) -> bool {
    use std::os::unix::fs::PermissionsExt;
    metadata.permissions().mode() & 0o111 != 0
}

#[cfg(not(unix))]
fn is_executable(_metadata: &Metadata) -> bool {
    false
}

fn normalized_header(entry_type: EntryType, size: u64, mode: u32) -> Header {
    let mut header = Header::new_gnu();
    header.set_entry_type(entry_type);
    header.set_size(size);
    header.set_mode(mode);
    header.set_uid(0);
    header.set_gid(0);
    header.set_mtime(0);
    header.set_cksum();
    header
}

fn archive_path(path: &Path) -> Result<PathBuf, StandalonePackageError> {
    ensure_portable_archive_path(path)?;
    let components = path
        .components()
        .map(|component| {
            component
                .as_os_str()
                .to_str()
                .ok_or_else(|| package_error("release path is not valid UTF-8".into()))
        })
        .collect::<Result<Vec<_>, _>>()?;
    Ok(PathBuf::from(format!("./{}", components.join("/"))))
}

fn ensure_portable_archive_path(path: &Path) -> Result<(), StandalonePackageError> {
    if path.as_os_str().is_empty()
        || path.components().any(|component| match component {
            Component::Normal(name) => name
                .to_str()
                .is_none_or(|name| name.contains('\\') || name.contains(':')),
            _ => true,
        })
    {
        return Err(package_error(format!(
            "release path is not a portable archive path: {}",
            path.display()
        )));
    }
    Ok(())
}

fn versioned_app_manifest(template: &str, version: &str) -> Result<String, StandalonePackageError> {
    let mut manifest: toml::Value = toml::from_str(template).map_err(|error| {
        package_error(format!("standalone app manifest is invalid TOML: {error}"))
    })?;
    if manifest.get("content").is_some() {
        return Err(package_error(
            "standalone app manifest template has the wrong Vapor-only product identity".into(),
        ));
    }
    let root = manifest
        .get_mut("root")
        .and_then(toml::Value::as_table_mut)
        .ok_or_else(|| package_error("standalone app manifest has no [root] table".into()))?;
    let supported_schema = root
        .get("schema")
        .is_none_or(|schema| schema.as_integer() == Some(1));
    if root.get("name").and_then(toml::Value::as_str) != Some("vapor-client")
        || root.get("organization").and_then(toml::Value::as_str) != Some("ghf-studios")
        || !supported_schema
        || root.contains_key("steam")
    {
        return Err(package_error(
            "standalone app manifest template has the wrong Vapor-only product identity".into(),
        ));
    }
    root.insert("version".into(), toml::Value::String(version.into()));
    toml::to_string_pretty(&manifest)
        .map_err(|error| package_error(format!("write versioned standalone app manifest: {error}")))
}

fn validate_vapor_home_marker(bytes: &[u8]) -> Result<(), StandalonePackageError> {
    let marker: toml::Value = toml::from_str(
        std::str::from_utf8(bytes)
            .map_err(|error| package_error(format!("Vapor home marker is not UTF-8: {error}")))?,
    )
    .map_err(|error| package_error(format!("Vapor home marker is invalid TOML: {error}")))?;
    if marker.get("schema").and_then(toml::Value::as_integer) != Some(1)
        || marker
            .get("vapor")
            .and_then(|vapor| vapor.get("id"))
            .and_then(toml::Value::as_str)
            != Some("ghf-studios/vapor")
    {
        return Err(package_error(
            "Vapor home marker does not identify the supported Vapor home".into(),
        ));
    }
    Ok(())
}

fn validate_version(version: &str) -> Result<(), StandalonePackageError> {
    if version.len() > MAX_VERSION_LENGTH
        || !version.starts_with("0.5.0-pre-alpha-")
        || semver::Version::parse(version).is_err()
    {
        return Err(package_error(
            "version must follow the pinned Vapor pre-alpha SemVer policy".into(),
        ));
    }
    Ok(())
}

fn canonical_real_directory(path: &Path, label: &str) -> Result<PathBuf, StandalonePackageError> {
    let metadata = fs::symlink_metadata(path)
        .map_err(|error| error_at(&format!("inspect {label}"), path, error))?;
    if !metadata.is_dir() || metadata.file_type().is_symlink() {
        return Err(package_error(format!("{label} must be a real directory")));
    }
    fs::canonicalize(path).map_err(|error| error_at(&format!("resolve {label}"), path, error))
}

fn read_regular_file(path: &Path, label: &str) -> Result<Vec<u8>, StandalonePackageError> {
    let metadata = fs::symlink_metadata(path)
        .map_err(|error| error_at(&format!("inspect {label}"), path, error))?;
    if !metadata.is_file() || metadata.file_type().is_symlink() {
        return Err(package_error(format!(
            "{label} must be a regular, non-symlink file"
        )));
    }
    fs::read(path).map_err(|error| error_at(&format!("read {label}"), path, error))
}

fn digest_file(path: &Path) -> Result<(u64, String), StandalonePackageError> {
    let mut file =
        File::open(path).map_err(|error| error_at("open completed archive", path, error))?;
    let mut context = Context::new(&SHA256);
    let mut size = 0u64;
    let mut buffer = [0u8; 128 * 1024];
    loop {
        let count = file
            .read(&mut buffer)
            .map_err(|error| error_at("hash completed archive", path, error))?;
        if count == 0 {
            break;
        }
        size = size
            .checked_add(count as u64)
            .ok_or_else(|| package_error("archive size overflow".into()))?;
        context.update(&buffer[..count]);
    }
    let digest = context.finish();
    Ok((
        size,
        digest
            .as_ref()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect(),
    ))
}

fn error_at(action: &str, path: &Path, error: impl fmt::Display) -> StandalonePackageError {
    package_error(format!("{action} '{}': {error}", path.display()))
}

fn package_error(message: String) -> StandalonePackageError {
    StandalonePackageError(message)
}

#[cfg(test)]
mod tests {
    use super::{StandalonePlatform, archive_path, package_standalone_archive};
    use flate2::read::GzDecoder;
    use std::{
        fs,
        path::{Path, PathBuf},
    };
    use tar::Archive;
    use tempfile::tempdir;

    const APP_TEMPLATE: &str = "[root]\nname = \"vapor-client\"\norganization = \"ghf-studios\"\nversion = \"0.5.0\"\nrepository = \"https://github.com/GHF-Studios/Vapor-Client\"\n";
    const HOME: &str = "schema = 1\n\n[vapor]\nid = \"ghf-studios/vapor\"\n";
    const TOOLCHAIN: &str =
        "schema = 1\nchannel = \"stable\"\nversion = \"1.97.0\"\ndate = \"2026-12-01\"\n";

    fn stage(root: &Path, platform: StandalonePlatform) {
        let target = root.join("bin").join(platform.target());
        fs::create_dir_all(&target).unwrap();
        for file in platform.required_runtime_files() {
            fs::write(target.join(file), format!("runtime:{file}")).unwrap();
        }
        fs::create_dir_all(root.join("resources/vapor/tools/compiler")).unwrap();
        fs::write(
            root.join("resources/vapor/tools/compiler/tool"),
            "managed tool",
        )
        .unwrap();
        fs::create_dir_all(root.join("metadata")).unwrap();
        fs::write(root.join("metadata/toolchain.toml"), TOOLCHAIN).unwrap();
        fs::write(root.join("bin").join(platform.launcher()), "launcher\n").unwrap();
    }

    fn package(root: &Path, output: &Path, platform: StandalonePlatform) -> Result<(), String> {
        let template = root.join("template.toml");
        let home = root.join("Vapor-Home.toml");
        if !template.exists() {
            fs::write(&template, APP_TEMPLATE).unwrap();
        }
        if !home.exists() {
            fs::write(&home, HOME).unwrap();
        }
        package_standalone_archive(
            root,
            &template,
            &home,
            platform,
            "0.5.0-pre-alpha-0.1.9",
            output,
        )
        .map(|_| ())
        .map_err(|error| error.to_string())
    }

    fn archive_entries(path: &Path) -> Vec<(String, Vec<u8>)> {
        let file = fs::File::open(path).unwrap();
        Archive::new(GzDecoder::new(file))
            .entries()
            .unwrap()
            .map(|entry| {
                let mut entry = entry.unwrap();
                let name = entry.path().unwrap().to_string_lossy().into_owned();
                let mut bytes = Vec::new();
                std::io::Read::read_to_end(&mut entry, &mut bytes).unwrap();
                (name, bytes)
            })
            .collect()
    }

    #[test]
    fn package_contains_platform_files_and_versioned_vapor_manifest() {
        let temp = tempdir().unwrap();
        let stage_root = temp.path().join("stage");
        fs::create_dir(&stage_root).unwrap();
        stage(&stage_root, StandalonePlatform::LinuxX86_64);
        let output = temp.path().join("vapor-linux.tar.gz");

        package(&stage_root, &output, StandalonePlatform::LinuxX86_64).unwrap();

        let entries = archive_entries(&output);
        let paths = entries
            .iter()
            .map(|(name, _)| name.as_str())
            .collect::<Vec<_>>();
        assert!(
            paths.contains(&"bin/x86_64-unknown-linux-gnu/vapor-steam-provider"),
            "archive paths were {paths:?}"
        );
        assert!(paths.contains(&"bin/vapor-launch.sh"));
        assert!(paths.contains(&"resources/vapor/tools/compiler/tool"));
        let app = entries
            .iter()
            .find(|(name, _)| name == "App.vapor.toml")
            .map(|(_, bytes)| String::from_utf8(bytes.clone()).unwrap())
            .unwrap();
        assert!(app.contains("version = \"0.5.0-pre-alpha-0.1.9\""));
        assert!(!paths.iter().any(|path| path.contains("x86_64-pc-windows")));
    }

    #[test]
    fn package_refuses_a_linux_stage_missing_the_steam_provider() {
        let temp = tempdir().unwrap();
        let stage_root = temp.path().join("stage");
        fs::create_dir(&stage_root).unwrap();
        stage(&stage_root, StandalonePlatform::LinuxX86_64);
        fs::remove_file(stage_root.join("bin/x86_64-unknown-linux-gnu/vapor-steam-provider"))
            .unwrap();
        let output = temp.path().join("vapor-linux.tar.gz");

        let error = package(&stage_root, &output, StandalonePlatform::LinuxX86_64).unwrap_err();

        assert!(error.contains("vapor-steam-provider"));
        assert!(!output.exists());
    }

    #[test]
    fn package_refuses_symlinks_in_managed_tool_payload() {
        let temp = tempdir().unwrap();
        let stage_root = temp.path().join("stage");
        fs::create_dir(&stage_root).unwrap();
        stage(&stage_root, StandalonePlatform::LinuxX86_64);
        #[cfg(unix)]
        std::os::unix::fs::symlink(
            "/etc/passwd",
            stage_root.join("resources/vapor/tools/compiler/escape"),
        )
        .unwrap();
        let output = temp.path().join("vapor-linux.tar.gz");

        #[cfg(unix)]
        {
            let error = package(&stage_root, &output, StandalonePlatform::LinuxX86_64).unwrap_err();
            assert!(error.contains("symbolic link"));
            assert!(!output.exists());
        }
    }

    #[test]
    fn package_rejects_another_products_home_marker() {
        let temp = tempdir().unwrap();
        let stage_root = temp.path().join("stage");
        fs::create_dir(&stage_root).unwrap();
        stage(&stage_root, StandalonePlatform::LinuxX86_64);
        fs::write(
            stage_root.join("Vapor-Home.toml"),
            "[root]\nschema = 1\n\n[vapor]\nid = \"other/product\"\n",
        )
        .unwrap();
        let output = temp.path().join("vapor-linux.tar.gz");

        let error = package(&stage_root, &output, StandalonePlatform::LinuxX86_64).unwrap_err();

        assert!(error.contains("Vapor home marker"));
        assert!(!output.exists());
    }

    #[test]
    fn package_refuses_a_non_vapor_app_manifest_template() {
        let temp = tempdir().unwrap();
        let stage_root = temp.path().join("stage");
        fs::create_dir(&stage_root).unwrap();
        stage(&stage_root, StandalonePlatform::LinuxX86_64);
        fs::write(
            stage_root.join("template.toml"),
            APP_TEMPLATE.replace("vapor-client", "another-app"),
        )
        .unwrap();
        let output = temp.path().join("vapor-linux.tar.gz");

        let error = package(&stage_root, &output, StandalonePlatform::LinuxX86_64).unwrap_err();

        assert!(error.contains("Vapor-only product identity"));
        assert!(!output.exists());
    }

    #[test]
    fn windows_archive_contains_its_provider_and_launcher_without_linux_files() {
        let temp = tempdir().unwrap();
        let stage_root = temp.path().join("stage");
        fs::create_dir(&stage_root).unwrap();
        stage(&stage_root, StandalonePlatform::WindowsX86_64);
        let output = temp.path().join("vapor-windows.tar.gz");

        package(&stage_root, &output, StandalonePlatform::WindowsX86_64).unwrap();

        let entries = archive_entries(&output);
        let paths = entries
            .iter()
            .map(|(name, _)| name.as_str())
            .collect::<Vec<_>>();
        assert!(paths.contains(&"bin/x86_64-pc-windows-gnullvm/vapor-steam-provider.exe"));
        assert!(paths.contains(&"bin/vapor-launch.cmd"));
        assert!(
            !paths
                .iter()
                .any(|path| path.contains("x86_64-unknown-linux"))
        );
    }

    #[test]
    fn unchanged_stage_produces_identical_archive_bytes() {
        let temp = tempdir().unwrap();
        let stage_root = temp.path().join("stage");
        fs::create_dir(&stage_root).unwrap();
        stage(&stage_root, StandalonePlatform::WindowsX86_64);
        let first_dir = temp.path().join("first");
        let second_dir = temp.path().join("second");
        fs::create_dir(&first_dir).unwrap();
        fs::create_dir(&second_dir).unwrap();
        let first = first_dir.join("vapor-windows.tar.gz");
        let second = second_dir.join("vapor-windows.tar.gz");

        package(&stage_root, &first, StandalonePlatform::WindowsX86_64).unwrap();
        package(&stage_root, &second, StandalonePlatform::WindowsX86_64).unwrap();

        assert_eq!(fs::read(first).unwrap(), fs::read(second).unwrap());
    }

    #[test]
    fn archive_entry_names_use_forward_slashes() {
        assert_eq!(
            archive_path(Path::new("resources/vapor/tools/git/readme.txt")).unwrap(),
            PathBuf::from("./resources/vapor/tools/git/readme.txt")
        );
    }
}
