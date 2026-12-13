//! Small path contract shared by Vapor's standalone installer and Steam handoff.
//!
//! The Steam entrypoint intentionally depends on this crate instead of the full
//! Vapor Core, keeping the depot bootstrap small while resolving the same
//! OS-owned user-data root and active standalone application.

use semver::Version;
use std::{
    env, fmt, fs, io,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

pub const APPLICATION_DIRECTORY: &str = "apps/vapor";
pub const RELEASES_DIRECTORY: &str = "releases";
pub const ACTIVE_VERSION_FILE: &str = "active.version";
pub const USER_DATA_DIRECTORY: &str = "user-data";
/// Environment variable set by setup and inherited by Vapor-managed children.
pub const VAPOR_ROOT_ENV: &str = "VAPOR_ROOT";
/// Marker identifying the movable parent that owns all Vapor-managed files.
pub const VAPOR_ROOT_MARKER_FILE_NAME: &str = "Vapor-Root.toml";
/// Exact schema-1 marker content written by setup after the owner selects a root.
pub const VAPOR_ROOT_MARKER_CONTENT: &str =
    "schema = 1\n\n[vapor]\nid = \"ghf-studios/vapor-root\"\n";
/// A small external locator for launchers that do not live under the selected
/// root (notably a Steam depot on a different drive). It contains a path only;
/// all Vapor data stays below the selected root.
pub const VAPOR_ROOT_POINTER_FILE_NAME: &str = ".vapor-root";
pub const VAPOR_USER_DATA_ROOT_ENV: &str = "VAPOR_USER_DATA_ROOT";
static NEXT_POINTER_TEMP: AtomicU64 = AtomicU64::new(0);

#[derive(Debug)]
pub enum ProductLayoutError {
    InvalidVersion(String),
    InvalidProductPath(PathBuf),
    ReadActiveVersion { path: PathBuf, source: io::Error },
    ActiveEntrypointMissing(PathBuf),
    InvalidActivePointer(PathBuf),
    CreateDirectory { path: PathBuf, source: io::Error },
    WriteActiveVersion { path: PathBuf, source: io::Error },
    ListReleases { path: PathBuf, source: io::Error },
    InitializeVaporRoot { path: PathBuf, source: io::Error },
    InspectStateRoot { path: PathBuf, source: io::Error },
    UnsafeStateRoot(PathBuf),
}

impl fmt::Display for ProductLayoutError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidVersion(version) => write!(
                formatter,
                "the active Vapor version pointer contains an unsafe version segment: {version:?}"
            ),
            Self::InvalidProductPath(path) => write!(
                formatter,
                "Vapor product path must not traverse a symbolic link or non-directory: {}",
                path.display()
            ),
            Self::ReadActiveVersion { path, source } => write!(
                formatter,
                "could not read active Vapor version pointer {}: {source}",
                path.display()
            ),
            Self::ActiveEntrypointMissing(path) => write!(
                formatter,
                "the active Vapor release is incomplete; its entrypoint is missing: {}",
                path.display()
            ),
            Self::InvalidActivePointer(path) => write!(
                formatter,
                "the active Vapor version pointer must be a regular file: {}",
                path.display()
            ),
            Self::CreateDirectory { path, source } => write!(
                formatter,
                "could not create Vapor release directory {}: {source}",
                path.display()
            ),
            Self::WriteActiveVersion { path, source } => write!(
                formatter,
                "could not safely update the active Vapor version pointer {}: {source}",
                path.display()
            ),
            Self::ListReleases { path, source } => write!(
                formatter,
                "could not list installed Vapor releases in {}: {source}",
                path.display()
            ),
            Self::InitializeVaporRoot { path, source } => write!(
                formatter,
                "could not initialize selected Vapor root {}: {source}",
                path.display()
            ),
            Self::InspectStateRoot { path, source } => write!(
                formatter,
                "could not inspect Vapor state path {}: {source}",
                path.display()
            ),
            Self::UnsafeStateRoot(path) => write!(
                formatter,
                "Vapor state path must not traverse a symbolic link or non-directory: {}",
                path.display()
            ),
        }
    }
}

impl std::error::Error for ProductLayoutError {}

/// Return the selected Vapor root, when process context or a root marker can
/// identify one.
pub fn canonical_vapor_home_root() -> Option<PathBuf> {
    vapor_root()
}

/// Resolve the one explicitly selected Vapor root from process context, the
/// running executable, or the per-user locator used by external launchers. The
/// locator only points to a root previously selected by the owner; it is not a
/// default location for Vapor data.
pub fn vapor_root() -> Option<PathBuf> {
    let root = env::var_os(VAPOR_ROOT_ENV).or_else(|| env::var_os(VAPOR_USER_DATA_ROOT_ENV));
    if let Some(root) = root {
        return validated_explicit_vapor_root(Path::new(&root));
    }
    if let Ok(executable) = env::current_exe()
        && let Some(root) = vapor_root_from_executable(&executable)
    {
        return Some(root);
    }
    current_user_home().and_then(|home| read_registered_vapor_root_at(&home))
}

fn validated_explicit_vapor_root(root: &Path) -> Option<PathBuf> {
    let root = vapor_root_for(
        env::consts::OS == "windows",
        None,
        None,
        None,
        None,
        Some(root),
    )?;
    has_valid_vapor_root_marker(&root)
        .then(|| fs::canonicalize(root).ok())
        .flatten()
}

/// Read the external launcher locator from a supplied home directory. A
/// relative path, symlink, malformed root marker, or missing root is ignored.
pub fn read_registered_vapor_root_at(home: &Path) -> Option<PathBuf> {
    let pointer = home.join(VAPOR_ROOT_POINTER_FILE_NAME);
    let metadata = fs::symlink_metadata(&pointer).ok()?;
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return None;
    }
    let contents = fs::read_to_string(pointer).ok()?;
    let value = contents.strip_suffix('\n').unwrap_or(&contents);
    if value.is_empty() || value.contains(['\n', '\r']) {
        return None;
    }
    let root = Path::new(value);
    if !is_absolute_for(env::consts::OS == "windows", root) {
        return None;
    }
    let root_metadata = fs::symlink_metadata(root).ok()?;
    if root_metadata.file_type().is_symlink()
        || !root_metadata.is_dir()
        || is_reparse_point(&root_metadata)
    {
        return None;
    }
    let root = fs::canonicalize(root).ok()?;
    if !valid_root_marker(&root) {
        return None;
    }
    Some(root)
}

#[cfg(unix)]
fn is_reparse_point(_metadata: &fs::Metadata) -> bool {
    false
}

#[cfg(windows)]
fn is_reparse_point(metadata: &fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;

    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
    metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
}

/// Return the per-user locator only when it currently resolves to `root`.
/// This lets erase previews disclose the external launcher pointer that a
/// confirmed erase will remove.
pub fn registered_vapor_root_pointer_for_at(home: &Path, root: &Path) -> Option<PathBuf> {
    let root = fs::canonicalize(root).ok()?;
    (read_registered_vapor_root_at(home).as_deref() == Some(root.as_path()))
        .then(|| home.join(VAPOR_ROOT_POINTER_FILE_NAME))
}

/// Remove the external launcher locator only when it still points at the
/// explicitly erased root. A locator for a different root is preserved.
pub fn remove_registered_vapor_root_pointer_for_at(home: &Path, root: &Path) -> io::Result<bool> {
    let Some(pointer) = registered_vapor_root_pointer_for_at(home, root) else {
        return Ok(false);
    };
    let metadata = fs::symlink_metadata(&pointer)?;
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Vapor root locator must be a regular file",
        ));
    }
    if registered_vapor_root_pointer_for_at(home, root).as_deref() != Some(pointer.as_path()) {
        return Ok(false);
    }
    fs::remove_file(pointer)?;
    #[cfg(unix)]
    FileSync::sync_directory(home)?;
    Ok(true)
}

/// Persist the owner's explicit root choice for out-of-root launchers. The
/// locator is a single path string and is atomically replaced in the user's
/// home directory; managed payload and state are never stored there.
pub fn write_registered_vapor_root_at(home: &Path, root: &Path) -> io::Result<()> {
    if !is_absolute_for(env::consts::OS == "windows", root) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "selected Vapor root must be absolute",
        ));
    }
    let root = fs::canonicalize(root)?;
    if !valid_root_marker(&root) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "selected Vapor root has no valid root marker",
        ));
    }
    let metadata = fs::symlink_metadata(home)?;
    if !metadata.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "user home for the Vapor root locator must be a directory",
        ));
    }

    let pointer = home.join(VAPOR_ROOT_POINTER_FILE_NAME);
    match fs::symlink_metadata(&pointer) {
        Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_file() => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Vapor root locator must not be a symlink or non-file",
            ));
        }
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }

    for _ in 0..16 {
        let sequence = NEXT_POINTER_TEMP.fetch_add(1, Ordering::Relaxed);
        let temporary = home.join(format!(
            ".{VAPOR_ROOT_POINTER_FILE_NAME}.{}.{}.tmp",
            std::process::id(),
            sequence
        ));
        let mut file = match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temporary)
        {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        };
        let result = (|| {
            use io::Write;
            writeln!(file, "{}", root.display())?;
            file.sync_all()?;
            replace_pointer(&temporary, &pointer)?;
            #[cfg(unix)]
            FileSync::sync_directory(home)?;
            Ok(())
        })();
        if result.is_err() {
            let _ = fs::remove_file(&temporary);
        }
        return result;
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "could not allocate a unique temporary Vapor root locator file",
    ))
}

fn current_user_home() -> Option<PathBuf> {
    user_home_directory()
}

/// Return the current user's platform-native home directory, preferring
/// `USERPROFILE` on Windows and `HOME` on Unix-like systems.
pub fn user_home_directory() -> Option<PathBuf> {
    user_home_for(
        env::consts::OS == "windows",
        env::var_os("USERPROFILE").as_deref(),
        env::var_os("HOME").as_deref(),
    )
}

fn user_home_for(
    windows: bool,
    user_profile: Option<&std::ffi::OsStr>,
    home: Option<&std::ffi::OsStr>,
) -> Option<PathBuf> {
    let selected = if windows {
        user_profile.or(home)
    } else {
        home.or(user_profile)
    }?;
    Some(PathBuf::from(selected))
}

fn valid_root_marker(root: &Path) -> bool {
    let marker = root.join(VAPOR_ROOT_MARKER_FILE_NAME);
    fs::symlink_metadata(&marker)
        .is_ok_and(|metadata| !metadata.file_type().is_symlink() && metadata.is_file())
        && fs::read_to_string(marker).is_ok_and(|contents| contents == VAPOR_ROOT_MARKER_CONTENT)
}

/// Confirm that `root` is an existing directory owned by a selected Vapor
/// installation. This never initializes or adopts the directory.
pub fn has_valid_vapor_root_marker(root: &Path) -> bool {
    let Ok(metadata) = fs::symlink_metadata(root) else {
        return false;
    };
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return false;
    }
    fs::canonicalize(root)
        .ok()
        .is_some_and(|canonical| valid_root_marker(&canonical))
}

/// Return Vapor's selected managed root. The historic function name remains
/// as a source-compatible adapter while callers move to [`VaporRootLayout`].
pub fn user_data_root() -> Option<PathBuf> {
    vapor_root()
}

/// Resolve the shared state location for a selected Vapor root. New roots use
/// `data/state`; an existing top-level `state` directory is retained as a
/// compatibility location until an explicit migration is performed.
pub fn state_root_for(root: &Path) -> Result<PathBuf, ProductLayoutError> {
    match fs::symlink_metadata(root) {
        Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_dir() => {
            return Err(ProductLayoutError::UnsafeStateRoot(root.to_path_buf()));
        }
        Ok(_) => {}
        Err(source) if source.kind() == io::ErrorKind::NotFound => {}
        Err(source) => {
            return Err(ProductLayoutError::InspectStateRoot {
                path: root.to_path_buf(),
                source,
            });
        }
    }
    let canonical = VaporRootLayout::from_root(root.to_path_buf())
        .data()
        .join("state");
    let legacy = root.join("state");
    let data = root.join("data");
    for path in [&data, &canonical, &legacy] {
        match fs::symlink_metadata(path) {
            Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_dir() => {
                return Err(ProductLayoutError::UnsafeStateRoot(path.to_path_buf()));
            }
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(source) => {
                return Err(ProductLayoutError::InspectStateRoot {
                    path: path.to_path_buf(),
                    source,
                });
            }
        }
    }
    let canonical_exists = fs::symlink_metadata(&canonical).is_ok();
    if !canonical_exists && fs::symlink_metadata(&legacy).is_ok() {
        Ok(legacy)
    } else {
        Ok(canonical)
    }
}

/// Resolve Platform SSH state only beneath the selected Vapor root.
pub fn platform_ssh_access_root(user_data_root: &Path) -> PathBuf {
    VaporRootLayout::from_root(user_data_root.to_path_buf())
        .platform()
        .join("ssh-access")
}

/// Resolve a root from an explicit override, or discover the nearest valid
/// root marker above an executable. A relative override is rejected.
pub fn vapor_root_for(
    windows: bool,
    user_profile: Option<&std::ffi::OsStr>,
    home: Option<&std::ffi::OsStr>,
    local_app_data: Option<&std::ffi::OsStr>,
    xdg_data_home: Option<&std::ffi::OsStr>,
    override_root: Option<&Path>,
) -> Option<PathBuf> {
    let _ = (user_profile, home, local_app_data, xdg_data_home);
    override_root
        .filter(|root| is_absolute_for(windows, root))
        .map(Path::to_path_buf)
}

/// Find the closest marked Vapor root above `executable`.
pub fn vapor_root_from_executable(executable: &Path) -> Option<PathBuf> {
    let executable = fs::canonicalize(executable).ok()?;
    vapor_root_from_directory(executable.parent()?)
}

/// Find the closest marked Vapor root at or above `directory`.
pub fn vapor_root_from_directory(directory: &Path) -> Option<PathBuf> {
    let mut directory = fs::canonicalize(directory).ok()?;
    loop {
        if valid_root_marker(&directory) {
            return Some(directory.to_path_buf());
        }
        directory = directory.parent()?.to_path_buf();
    }
}

fn user_data_root_for(
    windows: bool,
    user_profile: Option<&std::ffi::OsStr>,
    home: Option<&std::ffi::OsStr>,
    local_app_data: Option<&std::ffi::OsStr>,
    xdg_data_home: Option<&std::ffi::OsStr>,
    override_root: Option<&Path>,
) -> Option<PathBuf> {
    vapor_root_for(
        windows,
        user_profile,
        home,
        local_app_data,
        xdg_data_home,
        override_root,
    )
}

fn is_absolute_for(windows: bool, path: &Path) -> bool {
    if path.is_absolute() {
        return true;
    }
    if !windows {
        return false;
    }

    let value = path.to_string_lossy();
    let bytes = value.as_bytes();
    bytes.starts_with(b"\\\\")
        || bytes.starts_with(b"//")
        || (bytes.len() >= 3
            && bytes[0].is_ascii_alphabetic()
            && bytes[1] == b':'
            && matches!(bytes[2], b'\\' | b'/'))
}

/// Relative Vapor-managed paths beneath the user-selected root.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VaporRootLayout {
    root: PathBuf,
}

impl VaporRootLayout {
    /// Discover a selected root from process context or the executable marker.
    pub fn discover() -> Option<Self> {
        vapor_root().map(Self::from_root)
    }

    /// Construct a layout from an already selected root.
    pub fn from_root(root: PathBuf) -> Self {
        Self { root }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn applications(&self) -> PathBuf {
        self.root.join("apps")
    }

    pub fn bin(&self) -> PathBuf {
        self.root.join("bin")
    }

    pub fn sources(&self) -> PathBuf {
        self.root.join("sources")
    }

    pub fn cache(&self) -> PathBuf {
        self.root.join("cache")
    }

    pub fn data(&self) -> PathBuf {
        self.root.join("data")
    }

    pub fn keys(&self) -> PathBuf {
        self.root.join("keys")
    }

    pub fn platform(&self) -> PathBuf {
        self.root.join("platform")
    }

    pub fn tools(&self) -> PathBuf {
        self.root.join("tools")
    }

    /// Compatibility spelling used by tool providers.
    pub fn tools_root(&self) -> PathBuf {
        self.tools()
    }

    pub fn cargo_home(&self) -> PathBuf {
        self.root.join("tools/cargo/home")
    }

    pub fn cargo_bin(&self) -> PathBuf {
        self.cargo_home().join("bin")
    }

    pub fn rustup_home(&self) -> PathBuf {
        self.root.join("tools/rustup/home")
    }

    pub fn rustup_bin(&self) -> PathBuf {
        self.root.join("tools/rustup/bin")
    }

    pub fn rust_toolchains(&self) -> PathBuf {
        self.rustup_home().join("toolchains")
    }

    pub fn build_cache(&self) -> PathBuf {
        self.cache().join("build")
    }

    pub fn cargo_targets(&self) -> PathBuf {
        self.root.join("targets")
    }

    pub fn output(&self) -> PathBuf {
        self.root.join("output")
    }

    /// Compatibility spelling used by setup and release flows.
    pub fn output_root(&self) -> PathBuf {
        self.output()
    }

    pub fn logs(&self) -> PathBuf {
        self.root.join("logs")
    }

    pub fn temporary(&self) -> PathBuf {
        self.root.join("tmp")
    }

    pub fn config(&self) -> PathBuf {
        self.root.join("config")
    }

    pub fn content(&self) -> PathBuf {
        self.root.join("content")
    }

    pub fn state(&self) -> Result<PathBuf, ProductLayoutError> {
        state_root_for(&self.root)
    }

    /// Validate or initialize this explicitly selected root without adopting
    /// an unrelated nonempty directory.
    pub fn initialize(&self) -> Result<PathBuf, ProductLayoutError> {
        initialize_vapor_root(&self.root)
    }
}

/// Create a root marker in a new or empty selected folder and return its
/// canonical path. Existing valid Vapor roots are accepted; unrelated
/// nonempty directories and unsafe markers are preserved and rejected.
pub fn initialize_vapor_root(root: &Path) -> Result<PathBuf, ProductLayoutError> {
    if !is_absolute_for(env::consts::OS == "windows", root) {
        return Err(ProductLayoutError::InitializeVaporRoot {
            path: root.to_path_buf(),
            source: io::Error::new(
                io::ErrorKind::InvalidInput,
                "selected root must be absolute",
            ),
        });
    }

    match fs::symlink_metadata(root) {
        Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_dir() => {
            return Err(ProductLayoutError::InitializeVaporRoot {
                path: root.to_path_buf(),
                source: io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "selected root must be a real directory, not a symlink or file",
                ),
            });
        }
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            fs::create_dir_all(root).map_err(|source| ProductLayoutError::InitializeVaporRoot {
                path: root.to_path_buf(),
                source,
            })?;
        }
        Err(source) => {
            return Err(ProductLayoutError::InitializeVaporRoot {
                path: root.to_path_buf(),
                source,
            });
        }
    }

    let canonical_root =
        fs::canonicalize(root).map_err(|source| ProductLayoutError::InitializeVaporRoot {
            path: root.to_path_buf(),
            source,
        })?;
    let marker = canonical_root.join(VAPOR_ROOT_MARKER_FILE_NAME);
    match fs::symlink_metadata(&marker) {
        Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_file() => {
            return Err(ProductLayoutError::InitializeVaporRoot {
                path: marker,
                source: io::Error::new(
                    io::ErrorKind::InvalidData,
                    "root marker is not a regular file",
                ),
            });
        }
        Ok(_) => {
            let contents = fs::read_to_string(&marker).map_err(|source| {
                ProductLayoutError::InitializeVaporRoot {
                    path: marker.clone(),
                    source,
                }
            })?;
            if contents != VAPOR_ROOT_MARKER_CONTENT {
                return Err(ProductLayoutError::InitializeVaporRoot {
                    path: marker,
                    source: io::Error::new(
                        io::ErrorKind::InvalidData,
                        "root marker contents are unsupported",
                    ),
                });
            }
            initialize_root_skeleton(&canonical_root)?;
            return Ok(canonical_root);
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(source) => {
            return Err(ProductLayoutError::InitializeVaporRoot {
                path: marker,
                source,
            });
        }
    }

    let mut entries = fs::read_dir(&canonical_root).map_err(|source| {
        ProductLayoutError::InitializeVaporRoot {
            path: canonical_root.clone(),
            source,
        }
    })?;
    if entries.next().is_some() {
        return Err(ProductLayoutError::InitializeVaporRoot {
            path: canonical_root,
            source: io::Error::new(
                io::ErrorKind::AlreadyExists,
                "selected directory is not empty and has no Vapor root marker",
            ),
        });
    }

    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&marker)
        .map_err(|source| ProductLayoutError::InitializeVaporRoot {
            path: marker.clone(),
            source,
        })?;
    if let Err(source) = (|| {
        use io::Write;
        file.write_all(VAPOR_ROOT_MARKER_CONTENT.as_bytes())?;
        file.sync_all()
    })() {
        let _ = fs::remove_file(&marker);
        return Err(ProductLayoutError::InitializeVaporRoot {
            path: marker,
            source,
        });
    }
    initialize_root_skeleton(&canonical_root)?;
    Ok(canonical_root)
}

fn initialize_root_skeleton(root: &Path) -> Result<(), ProductLayoutError> {
    for relative in [
        "apps",
        "bin",
        "sources",
        "tools",
        "tools/cargo/home",
        "tools/rustup/home",
        "cache/build",
        "targets",
        "output",
        "config",
        "content",
        "logs",
        "tmp",
    ] {
        ensure_managed_directory(root, Path::new(relative))?;
    }
    let state_root = state_root_for(root)?;
    let state_relative =
        state_root
            .strip_prefix(root)
            .map_err(|_| ProductLayoutError::InitializeVaporRoot {
                path: state_root.clone(),
                source: io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "resolved state directory is outside the selected Vapor root",
                ),
            })?;
    ensure_managed_directory(root, state_relative)?;
    Ok(())
}

fn ensure_managed_directory(root: &Path, relative: &Path) -> Result<(), ProductLayoutError> {
    let mut current = root.to_path_buf();
    for component in relative.components() {
        let std::path::Component::Normal(component) = component else {
            return Err(ProductLayoutError::InitializeVaporRoot {
                path: root.join(relative),
                source: io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "managed path must be a normal relative path",
                ),
            });
        };
        current.push(component);
        match fs::symlink_metadata(&current) {
            Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_dir() => {
                return Err(ProductLayoutError::InitializeVaporRoot {
                    path: current,
                    source: io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "managed directory must not be a symlink or non-directory",
                    ),
                });
            }
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                fs::create_dir(&current).map_err(|source| {
                    ProductLayoutError::InitializeVaporRoot {
                        path: current.clone(),
                        source,
                    }
                })?;
                let metadata = fs::symlink_metadata(&current).map_err(|source| {
                    ProductLayoutError::InitializeVaporRoot {
                        path: current.clone(),
                        source,
                    }
                })?;
                if metadata.file_type().is_symlink() || !metadata.is_dir() {
                    return Err(ProductLayoutError::InitializeVaporRoot {
                        path: current,
                        source: io::Error::new(
                            io::ErrorKind::InvalidInput,
                            "managed directory was replaced by a symlink or non-directory",
                        ),
                    });
                }
            }
            Err(source) => {
                return Err(ProductLayoutError::InitializeVaporRoot {
                    path: current,
                    source,
                });
            }
        }
    }
    Ok(())
}

/// Source-compatible adapter for callers that historically used the name
/// `VaporUserDataLayout`. All path construction is delegated to the one
/// [`VaporRootLayout`] authority; this type does not identify a second root.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VaporUserDataLayout {
    layout: VaporRootLayout,
}

impl VaporUserDataLayout {
    pub fn discover() -> Option<Self> {
        user_data_root().map(Self::from_root)
    }

    pub fn from_root(root: PathBuf) -> Self {
        Self {
            layout: VaporRootLayout::from_root(root),
        }
    }

    pub fn root(&self) -> &Path {
        self.layout.root()
    }

    pub fn tools_root(&self) -> PathBuf {
        self.layout.tools_root()
    }

    pub fn cargo_home(&self) -> PathBuf {
        self.layout.cargo_home()
    }

    pub fn cargo_bin(&self) -> PathBuf {
        self.layout.cargo_bin()
    }

    pub fn rustup_home(&self) -> PathBuf {
        self.layout.rustup_home()
    }

    pub fn rustup_bin(&self) -> PathBuf {
        self.layout.rustup_bin()
    }

    pub fn rust_toolchains(&self) -> PathBuf {
        self.layout.rust_toolchains()
    }

    pub fn build_cache(&self) -> PathBuf {
        self.layout.build_cache()
    }

    /// Dedicated Cargo target roots, kept close to the User Data root so
    /// Windows build tools do not inherit redundant cache/project path layers.
    pub fn cargo_targets(&self) -> PathBuf {
        self.layout.cargo_targets()
    }

    pub fn output_root(&self) -> PathBuf {
        self.layout.output_root()
    }
}

/// Locations for immutable standalone Vapor releases below the selected root.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StandaloneProductLayout {
    root: PathBuf,
}

impl StandaloneProductLayout {
    pub fn discover() -> Option<Self> {
        user_data_root().map(Self::from_vapor_root)
    }

    /// Construct the standalone product layout beneath an explicitly selected
    /// Vapor root.
    pub fn from_vapor_root(vapor_root: PathBuf) -> Self {
        Self {
            root: vapor_root.join(APPLICATION_DIRECTORY),
        }
    }

    /// Compatibility constructor; the argument now denotes the whole Vapor
    /// root, not a separate User Data directory.
    pub fn from_user_data_root(user_data_root: PathBuf) -> Self {
        Self::from_vapor_root(user_data_root)
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn vapor_root(&self) -> &Path {
        self.root
            .parent()
            .and_then(Path::parent)
            .unwrap_or(self.root.as_path())
    }

    pub fn releases_root(&self) -> PathBuf {
        self.root.join(RELEASES_DIRECTORY)
    }

    pub fn active_version_path(&self) -> PathBuf {
        self.root.join(ACTIVE_VERSION_FILE)
    }

    pub fn release_root(&self, version: &str) -> Result<PathBuf, ProductLayoutError> {
        if !valid_version_segment(version) {
            return Err(ProductLayoutError::InvalidVersion(version.to_owned()));
        }
        Ok(self.releases_root().join(version))
    }

    /// Resolve the platform-specific entrypoint in one immutable release.
    pub fn entrypoint_path(&self, version: &str) -> Result<PathBuf, ProductLayoutError> {
        let release_root = self.release_root(version)?;
        let target = current_target_triple()
            .ok_or_else(|| ProductLayoutError::ActiveEntrypointMissing(release_root.join("bin")))?;
        Ok(release_root
            .join("bin")
            .join(target)
            .join(format!("vapor-entrypoint{}", env::consts::EXE_SUFFIX)))
    }

    /// Read the active release key, validating it as a single safe directory
    /// segment before returning it.
    pub fn active_version(&self) -> Result<Option<String>, ProductLayoutError> {
        let apps_root = self
            .root
            .parent()
            .ok_or_else(|| ProductLayoutError::InvalidProductPath(self.root.clone()))?;
        for directory in [apps_root, self.root.as_path()] {
            match fs::symlink_metadata(directory) {
                Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_dir() => {
                    return Err(ProductLayoutError::InvalidProductPath(
                        directory.to_path_buf(),
                    ));
                }
                Ok(_) => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
                Err(source) => {
                    return Err(ProductLayoutError::ReadActiveVersion {
                        path: self.active_version_path(),
                        source,
                    });
                }
            }
        }
        let pointer = self.active_version_path();
        match fs::symlink_metadata(&pointer) {
            Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_file() => {
                return Err(ProductLayoutError::InvalidActivePointer(pointer));
            }
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(source) => {
                return Err(ProductLayoutError::ReadActiveVersion {
                    path: pointer,
                    source,
                });
            }
        }
        let version = match fs::read_to_string(&pointer) {
            Ok(version) => version,
            Err(source) => {
                return Err(ProductLayoutError::ReadActiveVersion {
                    path: pointer,
                    source,
                });
            }
        };
        let version = version.trim();
        if !valid_version_segment(version) {
            return Err(ProductLayoutError::InvalidVersion(version.to_owned()));
        }
        Ok(Some(version.to_owned()))
    }

    /// Atomically point Steam's creator handoff at a complete installed release.
    /// The pointer is replaced only after its new contents have been flushed.
    pub fn activate_version(&self, version: &str) -> Result<(), ProductLayoutError> {
        self.validated_entrypoint_path(version)?;
        let apps_root = self
            .root
            .parent()
            .ok_or_else(|| ProductLayoutError::CreateDirectory {
                path: self.root.clone(),
                source: io::Error::new(io::ErrorKind::InvalidInput, "product root has no parent"),
            })?;
        for directory in [apps_root, self.root.as_path()] {
            let metadata = fs::symlink_metadata(directory).map_err(|source| {
                ProductLayoutError::CreateDirectory {
                    path: directory.to_path_buf(),
                    source,
                }
            })?;
            if metadata.file_type().is_symlink() || !metadata.is_dir() {
                return Err(ProductLayoutError::CreateDirectory {
                    path: directory.to_path_buf(),
                    source: io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "Vapor product path must not traverse a symbolic link",
                    ),
                });
            }
        }
        fs::create_dir_all(&self.root).map_err(|source| ProductLayoutError::CreateDirectory {
            path: self.root.clone(),
            source,
        })?;

        let pointer = self.active_version_path();
        for _ in 0..16 {
            let sequence = NEXT_POINTER_TEMP.fetch_add(1, Ordering::Relaxed);
            let temporary = self.root.join(format!(
                ".{ACTIVE_VERSION_FILE}.{}.{}.tmp",
                std::process::id(),
                sequence
            ));
            let mut file = match fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&temporary)
            {
                Ok(file) => file,
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(source) => {
                    return Err(ProductLayoutError::WriteActiveVersion {
                        path: temporary,
                        source,
                    });
                }
            };
            let result = (|| {
                use io::Write;
                writeln!(file, "{version}")?;
                file.sync_all()?;
                replace_pointer(&temporary, &pointer)?;
                #[cfg(unix)]
                FileSync::sync_directory(&self.root)?;
                Ok(())
            })();
            if result.is_err() {
                let _ = fs::remove_file(&temporary);
            }
            return result.map_err(|source| ProductLayoutError::WriteActiveVersion {
                path: pointer,
                source,
            });
        }
        Err(ProductLayoutError::WriteActiveVersion {
            path: pointer,
            source: io::Error::new(
                io::ErrorKind::AlreadyExists,
                "could not allocate a unique temporary pointer file",
            ),
        })
    }

    /// List complete releases available for this machine, newest SemVer first.
    pub fn installed_versions(&self) -> Result<Vec<String>, ProductLayoutError> {
        let releases = self.releases_root();
        match fs::symlink_metadata(&releases) {
            Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_dir() => {
                return Err(ProductLayoutError::ListReleases {
                    path: releases,
                    source: io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "Vapor releases path must be a real directory",
                    ),
                });
            }
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(source) => {
                return Err(ProductLayoutError::ListReleases {
                    path: releases,
                    source,
                });
            }
        }
        let entries = match fs::read_dir(&releases) {
            Ok(entries) => entries,
            Err(source) => {
                return Err(ProductLayoutError::ListReleases {
                    path: releases,
                    source,
                });
            }
        };
        let mut versions = Vec::new();
        for entry in entries {
            let entry = entry.map_err(|source| ProductLayoutError::ListReleases {
                path: releases.clone(),
                source,
            })?;
            let name = entry.file_name();
            let Some(name) = name.to_str() else {
                continue;
            };
            if !valid_version_segment(name)
                || !entry
                    .file_type()
                    .map_err(|source| ProductLayoutError::ListReleases {
                        path: entry.path(),
                        source,
                    })?
                    .is_dir()
            {
                continue;
            }
            if self.validated_entrypoint_path(name).is_ok() {
                versions.push(name.to_owned());
            }
        }
        versions.sort_by(|left, right| compare_release_versions(left, right));
        Ok(versions)
    }

    /// Resolve the active release's Steam entrypoint, if one is installed.
    ///
    /// The pointer is local state, not a source of trust: it can select only a
    /// single safe child directory under the registered Vapor release root.
    pub fn active_entrypoint(&self) -> Result<Option<PathBuf>, ProductLayoutError> {
        if current_platform_id().is_none() {
            return Ok(None);
        }
        let Some(version) = self.active_version()? else {
            return Ok(None);
        };
        self.validated_entrypoint_path(&version).map(Some)
    }

    fn validated_entrypoint_path(&self, version: &str) -> Result<PathBuf, ProductLayoutError> {
        let path = self.entrypoint_path(version)?;
        let apps_root = self
            .root
            .parent()
            .ok_or_else(|| ProductLayoutError::ActiveEntrypointMissing(path.clone()))?;
        let releases_root = self.releases_root();
        for directory in [apps_root, self.root.as_path(), releases_root.as_path()] {
            let metadata = fs::symlink_metadata(directory)
                .map_err(|_| ProductLayoutError::ActiveEntrypointMissing(path.clone()))?;
            if metadata.file_type().is_symlink() || !metadata.is_dir() {
                return Err(ProductLayoutError::ActiveEntrypointMissing(path));
            }
        }
        let version_root = self
            .release_root(version)
            .map_err(|_| ProductLayoutError::ActiveEntrypointMissing(path.clone()))?;
        let bin_root = version_root.join("bin");
        let target_root = bin_root.join(current_target_triple().unwrap_or_default());
        for directory in [
            version_root.as_path(),
            bin_root.as_path(),
            target_root.as_path(),
        ] {
            let metadata = fs::symlink_metadata(directory)
                .map_err(|_| ProductLayoutError::ActiveEntrypointMissing(path.clone()))?;
            if metadata.file_type().is_symlink() || !metadata.is_dir() {
                return Err(ProductLayoutError::ActiveEntrypointMissing(path));
            }
        }
        let canonical_releases = releases_root
            .canonicalize()
            .map_err(|_| ProductLayoutError::ActiveEntrypointMissing(path.clone()))?;
        let canonical_release = version_root
            .canonicalize()
            .ok()
            .filter(|root| root.starts_with(&canonical_releases))
            .ok_or_else(|| ProductLayoutError::ActiveEntrypointMissing(path.clone()))?;
        let metadata = fs::symlink_metadata(&path)
            .map_err(|_| ProductLayoutError::ActiveEntrypointMissing(path.clone()))?;
        let canonical_entrypoint = path
            .canonicalize()
            .map_err(|_| ProductLayoutError::ActiveEntrypointMissing(path.clone()))?;
        if metadata.file_type().is_symlink()
            || !metadata.is_file()
            || !canonical_entrypoint.starts_with(&canonical_release)
        {
            return Err(ProductLayoutError::ActiveEntrypointMissing(path));
        }
        Ok(path)
    }
}

#[cfg(unix)]
struct FileSync;

#[cfg(unix)]
impl FileSync {
    fn sync_directory(path: &Path) -> io::Result<()> {
        fs::File::open(path)?.sync_all()
    }
}

pub fn current_platform_id() -> Option<&'static str> {
    match (env::consts::OS, env::consts::ARCH) {
        ("windows", "x86_64") => Some("windows-x86_64"),
        ("linux", "x86_64") => Some("linux-x86_64"),
        _ => None,
    }
}

fn current_target_triple() -> Option<&'static str> {
    match (env::consts::OS, env::consts::ARCH) {
        ("windows", "x86_64") => Some("x86_64-pc-windows-gnullvm"),
        ("linux", "x86_64") => Some("x86_64-unknown-linux-gnu"),
        _ => None,
    }
}

fn replace_pointer(temporary: &Path, pointer: &Path) -> io::Result<()> {
    #[cfg(not(windows))]
    {
        fs::rename(temporary, pointer)
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::Storage::FileSystem::{
            MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MoveFileExW,
        };
        let temporary = temporary
            .as_os_str()
            .encode_wide()
            .chain(Some(0))
            .collect::<Vec<_>>();
        let pointer = pointer
            .as_os_str()
            .encode_wide()
            .chain(Some(0))
            .collect::<Vec<_>>();
        let result = unsafe {
            MoveFileExW(
                temporary.as_ptr(),
                pointer.as_ptr(),
                MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
            )
        };
        if result == 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    }
}

fn valid_version_segment(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && value.as_bytes()[0].is_ascii_alphanumeric()
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'+' | b'-'))
}

fn compare_release_versions(left: &str, right: &str) -> std::cmp::Ordering {
    fn key(value: &str) -> Option<(Version, bool, Option<Version>)> {
        if let Some(inner) = value.strip_prefix("0.5.0-pre-alpha-") {
            let inner = Version::parse(inner).ok()?;
            if !inner.pre.is_empty() || !inner.build.is_empty() {
                return None;
            }
            return Some((Version::parse("0.5.0").ok()?, false, Some(inner)));
        }
        let stable = Version::parse(value).ok()?;
        if !stable.pre.is_empty() {
            return None;
        }
        Some((stable, true, None))
    }

    match (key(left), key(right)) {
        (Some(left_key), Some(right_key)) => right_key.cmp(&left_key).then_with(|| right.cmp(left)),
        _ => right.cmp(left),
    }
}

#[cfg(test)]
mod version_order_tests {
    use super::compare_release_versions;
    use std::cmp::Ordering;

    #[test]
    fn installed_release_versions_use_semver_precedence() {
        assert_eq!(
            compare_release_versions("0.5.0-pre-alpha-0.1.10", "0.5.0-pre-alpha-0.1.9"),
            Ordering::Less
        );
        assert_eq!(
            compare_release_versions("0.5.0-pre-alpha-0.2.0", "0.5.0-pre-alpha-0.1.99"),
            Ordering::Less
        );
    }
}

#[cfg(test)]
mod user_data_path_tests {
    use super::{
        VaporRootLayout, VaporUserDataLayout, platform_ssh_access_root, user_data_root_for,
    };
    use std::{
        ffi::OsStr,
        path::{Path, PathBuf},
    };

    #[test]
    fn linux_home_and_xdg_values_do_not_select_a_root() {
        assert_eq!(
            user_data_root_for(
                false,
                None,
                Some(OsStr::new("/home/example")),
                None,
                Some(OsStr::new("/mnt/user-data")),
                None,
            ),
            None
        );
    }

    #[test]
    fn linux_home_is_not_a_implicit_root() {
        assert_eq!(
            user_data_root_for(
                false,
                None,
                Some(OsStr::new("/home/example")),
                None,
                Some(OsStr::new("relative/data")),
                None,
            ),
            None
        );
        assert_eq!(
            user_data_root_for(
                false,
                None,
                Some(OsStr::new("/home/example")),
                None,
                None,
                None,
            ),
            None
        );
    }

    #[test]
    fn windows_local_app_data_and_profile_do_not_select_a_root() {
        assert_eq!(
            user_data_root_for(
                true,
                Some(OsStr::new("C:\\Users\\leslie")),
                None,
                Some(OsStr::new("C:\\Users\\leslie\\AppData\\Local")),
                None,
                None,
            ),
            None
        );
        assert_eq!(
            user_data_root_for(
                true,
                Some(OsStr::new("C:\\Users\\leslie")),
                None,
                None,
                None,
                None,
            ),
            None
        );
    }

    #[test]
    fn absolute_user_data_override_is_preserved_for_isolated_runs() {
        let override_root = PathBuf::from("/tmp/vapor-test-data");
        assert_eq!(
            user_data_root_for(
                false,
                None,
                Some(OsStr::new("/home/example")),
                None,
                None,
                Some(&override_root),
            ),
            Some(override_root)
        );
    }

    #[test]
    fn absolute_user_data_override_wins_over_relative_xdg_data_home() {
        let override_root = PathBuf::from("/mnt/vapor-override");
        assert_eq!(
            user_data_root_for(
                false,
                None,
                Some(OsStr::new("/home/example")),
                None,
                Some(OsStr::new("relative/xdg")),
                Some(&override_root),
            ),
            Some(override_root)
        );
    }

    #[test]
    fn relative_user_data_override_is_rejected_without_a_default() {
        assert_eq!(
            user_data_root_for(
                false,
                None,
                Some(OsStr::new("/home/example")),
                None,
                None,
                Some(Path::new("relative/data")),
            ),
            None
        );
    }

    #[test]
    fn no_user_home_means_no_derived_user_data_root() {
        assert_eq!(
            user_data_root_for(false, None, None, None, None, None),
            None
        );
    }

    #[test]
    fn selected_root_never_falls_back_to_legacy_platform_ssh_state() {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let temp = std::env::temp_dir().join(format!(
            "vapor-platform-ssh-path-test-{}-{nonce}",
            std::process::id()
        ));
        let selected_root = temp.join("selected-root");
        let canonical = selected_root.join("platform/ssh-access");
        let preserved = temp.join("Vapor/user-data/platform/ssh-access");
        std::fs::create_dir_all(&preserved).unwrap();

        assert_eq!(platform_ssh_access_root(&selected_root), canonical);

        std::fs::create_dir_all(&canonical).unwrap();
        assert_eq!(platform_ssh_access_root(&selected_root), canonical);
        assert!(preserved.is_dir());

        std::fs::remove_dir_all(temp).unwrap();
    }

    #[test]
    fn cargo_targets_use_a_short_dedicated_user_data_root() {
        let layout =
            VaporUserDataLayout::from_root(PathBuf::from("/home/example/.local/share/vapor"));

        assert_eq!(
            layout.cargo_targets(),
            Path::new("/home/example/.local/share/vapor/targets")
        );
    }

    #[test]
    fn shared_layout_uses_explicit_root_for_all_managed_data() {
        let layout = VaporRootLayout::from_root(PathBuf::from("/mnt/Vapor"));
        let legacy_layout = VaporUserDataLayout::from_root(layout.root().to_path_buf());
        assert_eq!(
            legacy_layout.cargo_home(),
            PathBuf::from("/mnt/Vapor/tools/cargo/home")
        );
        assert_eq!(
            legacy_layout.rustup_home(),
            PathBuf::from("/mnt/Vapor/tools/rustup/home")
        );
        assert_eq!(
            legacy_layout.cargo_targets(),
            PathBuf::from("/mnt/Vapor/targets")
        );
    }

    #[test]
    fn canonical_root_layout_exposes_every_owned_root_directory() {
        let layout = VaporRootLayout::from_root(PathBuf::from("/mnt/Vapor"));

        assert_eq!(layout.applications(), PathBuf::from("/mnt/Vapor/apps"));
        assert_eq!(layout.bin(), PathBuf::from("/mnt/Vapor/bin"));
        assert_eq!(layout.cache(), PathBuf::from("/mnt/Vapor/cache"));
        assert_eq!(layout.config(), PathBuf::from("/mnt/Vapor/config"));
        assert_eq!(layout.content(), PathBuf::from("/mnt/Vapor/content"));
        assert_eq!(layout.data(), PathBuf::from("/mnt/Vapor/data"));
        assert_eq!(layout.keys(), PathBuf::from("/mnt/Vapor/keys"));
        assert_eq!(layout.logs(), PathBuf::from("/mnt/Vapor/logs"));
        assert_eq!(layout.output(), PathBuf::from("/mnt/Vapor/output"));
        assert_eq!(layout.platform(), PathBuf::from("/mnt/Vapor/platform"));
        assert_eq!(layout.sources(), PathBuf::from("/mnt/Vapor/sources"));
        assert_eq!(layout.cargo_targets(), PathBuf::from("/mnt/Vapor/targets"));
        assert_eq!(layout.temporary(), PathBuf::from("/mnt/Vapor/tmp"));
        assert_eq!(layout.tools(), PathBuf::from("/mnt/Vapor/tools"));
    }

    #[test]
    fn user_data_adapter_projects_paths_from_the_single_root_layout() {
        let root = VaporRootLayout::from_root(PathBuf::from("/mnt/Vapor"));
        let adapter = VaporUserDataLayout::from_root(root.root().to_path_buf());

        assert_eq!(adapter.root(), root.root());
        assert_eq!(adapter.tools_root(), root.tools_root());
        assert_eq!(adapter.cargo_home(), root.cargo_home());
        assert_eq!(adapter.cargo_bin(), root.cargo_bin());
        assert_eq!(adapter.rustup_home(), root.rustup_home());
        assert_eq!(adapter.rustup_bin(), root.rustup_bin());
        assert_eq!(adapter.rust_toolchains(), root.rust_toolchains());
        assert_eq!(adapter.build_cache(), root.build_cache());
        assert_eq!(adapter.cargo_targets(), root.cargo_targets());
        assert_eq!(adapter.output_root(), root.output());
    }

    #[test]
    fn windows_entrypoints_use_only_the_explicit_vapor_root() {
        let launcher =
            include_str!("../../../../resources/vapor/shell-scripts/windows/vapor-launch.cmd");
        let linux_launcher =
            include_str!("../../../../resources/vapor/shell-scripts/linux/vapor-launch.sh");
        let core_activation = include_str!("../../vapor_core/src/development.rs");
        let sdk_activation = include_str!("../../vapor_sdk_core/src/workspace/deploy.rs");

        assert!(launcher.contains("VAPOR_ROOT=%VAPOR_ROOT:/="));
        assert!(launcher.contains("chcp 65001"));
        assert!(launcher.contains("ReparsePoint"));
        assert!(!launcher.contains("if defined VAPOR_HOME"));
        assert!(launcher.contains("ACTIVE_VERSION_FILE=%VAPOR_ROOT%\\apps\\vapor\\active.version"));
        assert!(launcher.contains("set \"VAPOR_CHECK_PATH=%VAPOR_ROOT%\\logs\""));
        assert!(launcher.contains("call :vapor_root_child_chain_valid"));
        assert!(launcher.contains("set \"VAPOR_CHECK_PATH=%APP_ROOT%\""));
        assert!(launcher.contains("call :vapor_root_file_valid"));
        assert!(launcher.contains("call :vapor_root_optional_file_valid"));
        assert!(launcher.contains("Get-ChildItem -LiteralPath $parent -Force"));
        assert!(!launcher.contains("Test-Path -LiteralPath $current"));
        assert!(launcher.contains("[regex]::IsMatch($s"));
        assert!(launcher.contains("set \"VAPOR_CHECK_PATH=%VAPOR%\""));
        assert!(launcher.contains("set \"VAPOR_CHECK_PATH=%INSTALLER%\""));
        assert!(launcher.contains("set \"VAPOR_CHECK_PATH=%ENTRYPOINT%\""));
        assert!(
            !launcher
                .contains("if not defined APP_ROOT if exist \"%STEAM_ROOT%\\Vapor-Home.toml\"")
        );
        assert!(
            launcher
                .contains("if not \"%APP_ROOT_IS_SELECTED%\"==\"1\" if not exist \"%INSTALLER%\"")
        );
        assert!(launcher.contains(":vapor_root_release_invalid"));
        assert!(launcher.contains(":vapor_root_logs_invalid"));
        assert!(launcher.contains("set \"TMPDIR=%VAPOR_ROOT%\\tmp\""));
        assert!(launcher.contains("Get-Item -LiteralPath $r -Force"));
        assert!(launcher.contains("Join-Path $r 'tmp'"));
        assert!(launcher.contains("[string]::Equals($s, $expected, [StringComparison]::Ordinal)"));
        assert!(launcher.contains(
            "if /I \"%ROOT_MISSING_TARGET%\"==\"installer\" goto vapor_root_missing_installer"
        ));
        assert!(launcher.contains("goto vapor_root_missing_installer"));
        assert!(launcher.contains("\"%STEAM_ROOT%\\bin\\%TARGET%\\vapor-entrypoint.exe\" chooser"));
        assert!(launcher.contains("chooser\r\nexit /b %ERRORLEVEL%"));
        assert!(!linux_launcher.contains("if [ -f \"$steam_root/Vapor-Home.toml\" ]"));
        assert!(linux_launcher.contains("root_file_valid \"$executable\""));
        assert!(linux_launcher.contains("root_file_valid \"$launch_log\""));
        assert!(core_activation.contains("VAPOR_ROOT=%VAPOR_ROOT:/="));
        assert!(sdk_activation.contains("VAPOR_ROOT=%VAPOR_ROOT:/="));
        assert!(!launcher.contains("LOCALAPPDATA"));
        for script in [core_activation, sdk_activation] {
            assert!(!script.contains("LOCALAPPDATA"));
            assert!(!script.contains("USERPROFILE"));
        }
    }

    #[test]
    fn external_launchers_read_the_explicit_per_user_root_locator() {
        let linux_launcher =
            include_str!("../../../../resources/vapor/shell-scripts/linux/vapor-launch.sh");
        let windows_launcher =
            include_str!("../../../../resources/vapor/shell-scripts/windows/vapor-launch.cmd");

        assert!(linux_launcher.contains("$HOME/.vapor-root"));
        assert!(linux_launcher.contains("export TMPDIR=\"$vapor_root/tmp\""));
        assert!(!linux_launcher.contains("${VAPOR_HOME:-}"));
        assert!(linux_launcher.contains("$vapor_data_home/apps/vapor/active.version"));
        assert!(linux_launcher.contains("[ ! -L \"$root_to_check\" ]"));
        assert!(linux_launcher.contains("root_directory_chain_valid \"$active_release\""));
        assert!(linux_launcher.contains("root_directory_chain_valid \"$log_dir\""));
        assert!(windows_launcher.contains("%USERPROFILE%\\.vapor-root"));
    }
}

#[cfg(test)]
mod explicit_vapor_root_tests {
    use super::{
        ProductLayoutError, VAPOR_ROOT_MARKER_CONTENT, VAPOR_ROOT_MARKER_FILE_NAME,
        VAPOR_ROOT_POINTER_FILE_NAME, VaporRootLayout, initialize_vapor_root,
        read_registered_vapor_root_at, registered_vapor_root_pointer_for_at,
        remove_registered_vapor_root_pointer_for_at, state_root_for, validated_explicit_vapor_root,
        vapor_root_for, vapor_root_from_directory, vapor_root_from_executable,
        write_registered_vapor_root_at,
    };
    use std::{ffi::OsStr, fs, path::PathBuf};

    #[test]
    fn no_os_home_or_xdg_value_is_used_as_an_implicit_root() {
        assert_eq!(
            vapor_root_for(
                false,
                None,
                Some(OsStr::new("/home/example")),
                None,
                Some(OsStr::new("/mnt/data")),
                None,
            ),
            None
        );
        assert_eq!(
            vapor_root_for(
                true,
                Some(OsStr::new("C:\\Users\\example")),
                None,
                None,
                None,
                None
            ),
            None
        );
    }

    #[test]
    fn only_an_absolute_explicit_root_is_accepted() {
        let linux = PathBuf::from("/mnt/Big Fat 1TB Storage/Vapor");
        assert_eq!(
            vapor_root_for(false, None, None, None, None, Some(&linux)),
            Some(linux.clone())
        );
        assert_eq!(
            vapor_root_for(
                false,
                None,
                None,
                None,
                None,
                Some(&PathBuf::from("relative/Vapor"))
            ),
            None
        );
        let windows = PathBuf::from(r"E:\Big Fat 1TB Storage\Vapor");
        assert_eq!(
            vapor_root_for(true, None, None, None, None, Some(&windows)),
            Some(windows)
        );
    }

    #[test]
    fn implicit_environment_root_discovery_rejects_unmarked_directories() {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "vapor-unmarked-env-root-{}-{nonce}",
            std::process::id()
        ));
        fs::create_dir_all(root.join("apps/vapor/releases/0.5.0")).unwrap();

        assert_eq!(validated_explicit_vapor_root(&root), None);
        assert!(root.join("apps/vapor/releases/0.5.0").is_dir());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn executable_discovers_nearest_marked_vapor_root_after_a_move() {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root =
            std::env::temp_dir().join(format!("vapor-root-test-{}-{nonce}", std::process::id()));
        let executable = root.join("apps/vapor/releases/0.5.0/bin/linux/vapor-entrypoint");
        fs::create_dir_all(executable.parent().unwrap()).unwrap();
        fs::write(&executable, "test executable").unwrap();
        fs::write(
            root.join(VAPOR_ROOT_MARKER_FILE_NAME),
            "schema = 1\n\n[vapor]\nid = \"ghf-studios/vapor-root\"\n",
        )
        .unwrap();
        fs::write(
            root.join("apps/vapor/releases/0.5.0/Vapor-Home.toml"),
            "not the root marker",
        )
        .unwrap();

        assert_eq!(vapor_root_from_executable(&executable), Some(root.clone()));
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn executable_discovery_rejects_a_symlinked_root_marker() {
        use std::os::unix::fs::symlink;

        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let parent = std::env::temp_dir().join(format!("vapor-root-symlink-test-{nonce}"));
        let root = parent.join("root");
        fs::create_dir_all(&root).unwrap();
        let target = parent.join("marker-target");
        fs::write(&target, VAPOR_ROOT_MARKER_CONTENT).unwrap();
        symlink(&target, root.join(VAPOR_ROOT_MARKER_FILE_NAME)).unwrap();

        assert_ne!(
            vapor_root_from_directory(&root).as_deref(),
            Some(root.as_path())
        );
        fs::remove_dir_all(parent).unwrap();
    }

    #[test]
    fn registered_root_pointer_accepts_only_absolute_roots_with_a_valid_marker() {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let home = std::env::temp_dir().join(format!(
            "vapor-root-registration-{}-{nonce}",
            std::process::id()
        ));
        let root = home.join("external-drive/Vapor");
        fs::create_dir_all(&root).unwrap();
        fs::write(
            root.join(VAPOR_ROOT_MARKER_FILE_NAME),
            VAPOR_ROOT_MARKER_CONTENT,
        )
        .unwrap();

        write_registered_vapor_root_at(&home, &root).unwrap();
        assert_eq!(read_registered_vapor_root_at(&home), Some(root.clone()));

        fs::write(home.join(".vapor-root"), "relative/Vapor\n").unwrap();
        assert_eq!(read_registered_vapor_root_at(&home), None);

        fs::write(home.join(".vapor-root"), "missing-marker\n").unwrap();
        assert_eq!(read_registered_vapor_root_at(&home), None);
        fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn erasure_removes_only_a_locator_that_points_to_the_erased_root() {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let home = std::env::temp_dir().join(format!(
            "vapor-root-locator-erase-{}-{nonce}",
            std::process::id()
        ));
        let root = home.join("external-drive/Vapor");
        let other_root = home.join("other-drive/Vapor");
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(&other_root).unwrap();
        for path in [&root, &other_root] {
            fs::write(
                path.join(VAPOR_ROOT_MARKER_FILE_NAME),
                VAPOR_ROOT_MARKER_CONTENT,
            )
            .unwrap();
        }

        write_registered_vapor_root_at(&home, &root).unwrap();
        assert_eq!(
            registered_vapor_root_pointer_for_at(&home, &root),
            Some(home.join(".vapor-root"))
        );
        assert!(remove_registered_vapor_root_pointer_for_at(&home, &root).unwrap());
        assert!(read_registered_vapor_root_at(&home).is_none());

        write_registered_vapor_root_at(&home, &other_root).unwrap();
        assert_eq!(registered_vapor_root_pointer_for_at(&home, &root), None);
        assert!(!remove_registered_vapor_root_pointer_for_at(&home, &root).unwrap());
        assert_eq!(
            read_registered_vapor_root_at(&home),
            Some(other_root.clone())
        );
        fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn windows_root_locator_uses_user_profile_before_home() {
        use super::user_home_for;
        use std::ffi::OsStr;

        assert_eq!(
            user_home_for(
                true,
                Some(OsStr::new("C:\\Users\\owner")),
                Some(OsStr::new("C:\\msys64\\home\\owner")),
            ),
            Some(PathBuf::from("C:\\Users\\owner"))
        );
        assert_eq!(
            user_home_for(false, Some(OsStr::new("profile")), Some(OsStr::new("home"))),
            Some(PathBuf::from("home"))
        );
    }

    #[test]
    fn registered_root_pointer_refuses_a_symlink_pointer_file() {
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;

            let nonce = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let home = std::env::temp_dir().join(format!(
                "vapor-root-registration-symlink-{}-{nonce}",
                std::process::id()
            ));
            fs::create_dir_all(&home).unwrap();
            let target = home.join("target");
            fs::write(&target, "/mnt/vapor\n").unwrap();
            symlink(&target, home.join(".vapor-root")).unwrap();

            assert_eq!(read_registered_vapor_root_at(&home), None);
            fs::remove_dir_all(home).unwrap();
        }
    }

    #[test]
    #[cfg(unix)]
    fn registered_root_pointer_refuses_a_symlinked_root_target() {
        use std::os::unix::fs::symlink;

        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let temporary = std::env::temp_dir().join(format!(
            "vapor-root-linked-target-{}-{nonce}",
            std::process::id()
        ));
        let home = temporary.join("home");
        let real_root = temporary.join("actual-root");
        let linked_root = temporary.join("linked-root");
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&real_root).unwrap();
        fs::write(
            real_root.join(VAPOR_ROOT_MARKER_FILE_NAME),
            VAPOR_ROOT_MARKER_CONTENT,
        )
        .unwrap();
        symlink(&real_root, &linked_root).unwrap();
        fs::write(
            home.join(VAPOR_ROOT_POINTER_FILE_NAME),
            format!("{}\n", linked_root.display()),
        )
        .unwrap();

        assert_eq!(read_registered_vapor_root_at(&home), None);
        fs::remove_dir_all(temporary).unwrap();
    }

    #[test]
    fn existing_root_initialization_creates_every_managed_top_level_area() {
        let temp = std::env::temp_dir().join(format!("vapor-root-skeleton-{}", std::process::id()));
        let _ = fs::remove_dir_all(&temp);
        fs::create_dir_all(&temp).unwrap();
        fs::write(
            temp.join(VAPOR_ROOT_MARKER_FILE_NAME),
            VAPOR_ROOT_MARKER_CONTENT,
        )
        .unwrap();
        let root = initialize_vapor_root(&temp).unwrap();
        for relative in [
            "apps",
            "bin",
            "sources",
            "tools",
            "cache/build",
            "targets",
            "output",
            "config",
            "content",
            "data/state",
            "logs",
            "tmp",
        ] {
            assert!(root.join(relative).is_dir(), "missing {relative}");
        }
        fs::remove_dir_all(temp).unwrap();
    }

    #[test]
    fn all_managed_paths_use_the_same_platform_neutral_children() {
        let layout = VaporRootLayout::from_root(PathBuf::from("/mnt/Big Fat Storage/Vapor"));
        assert_eq!(
            layout.sources(),
            PathBuf::from("/mnt/Big Fat Storage/Vapor/sources")
        );
        assert_eq!(
            layout.cargo_home(),
            PathBuf::from("/mnt/Big Fat Storage/Vapor/tools/cargo/home")
        );
        assert_eq!(
            layout.rustup_home(),
            PathBuf::from("/mnt/Big Fat Storage/Vapor/tools/rustup/home")
        );
        assert_eq!(
            layout.cargo_targets(),
            PathBuf::from("/mnt/Big Fat Storage/Vapor/targets")
        );
        assert_eq!(
            layout.build_cache(),
            PathBuf::from("/mnt/Big Fat Storage/Vapor/cache/build")
        );
        assert_eq!(
            layout.output(),
            PathBuf::from("/mnt/Big Fat Storage/Vapor/output")
        );
        assert_eq!(
            layout.applications(),
            PathBuf::from("/mnt/Big Fat Storage/Vapor/apps")
        );
    }

    #[test]
    fn new_state_uses_data_directory_and_existing_legacy_state_is_kept() {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root =
            std::env::temp_dir().join(format!("vapor-state-layout-{}-{nonce}", std::process::id()));
        fs::create_dir_all(&root).unwrap();

        assert_eq!(state_root_for(&root).unwrap(), root.join("data/state"));
        fs::create_dir_all(root.join("state")).unwrap();
        assert_eq!(state_root_for(&root).unwrap(), root.join("state"));
        fs::create_dir_all(root.join("data/state")).unwrap();
        assert_eq!(state_root_for(&root).unwrap(), root.join("data/state"));

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn initializing_marked_root_does_not_mask_existing_legacy_state() {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "vapor-state-init-legacy-{}-{nonce}",
            std::process::id()
        ));
        fs::create_dir_all(root.join("state")).unwrap();
        fs::write(
            root.join(VAPOR_ROOT_MARKER_FILE_NAME),
            VAPOR_ROOT_MARKER_CONTENT,
        )
        .unwrap();
        fs::write(root.join("state/role.json"), "{\"role\":\"developer\"}").unwrap();

        initialize_vapor_root(&root).unwrap();

        assert_eq!(state_root_for(&root).unwrap(), root.join("state"));
        assert!(!root.join("data/state").exists());
        assert_eq!(
            fs::read_to_string(root.join("state/role.json")).unwrap(),
            "{\"role\":\"developer\"}"
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn state_root_rejects_symlinked_canonical_and_legacy_directories() {
        use std::os::unix::fs::symlink;

        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let temporary = std::env::temp_dir().join(format!(
            "vapor-state-symlink-test-{}-{nonce}",
            std::process::id()
        ));
        let root = temporary.join("root");
        let outside = temporary.join("outside");
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(&outside).unwrap();

        fs::create_dir(root.join("data")).unwrap();
        symlink(&outside, root.join("data/state")).unwrap();
        assert!(matches!(
            state_root_for(&root),
            Err(ProductLayoutError::UnsafeStateRoot(_))
        ));
        assert!(!outside.join("created-by-vapor").exists());
        fs::remove_file(root.join("data/state")).unwrap();
        fs::remove_dir(root.join("data")).unwrap();
        symlink(&outside, root.join("state")).unwrap();
        assert!(matches!(
            state_root_for(&root),
            Err(ProductLayoutError::UnsafeStateRoot(_))
        ));
        assert!(!outside.join("created-by-vapor").exists());
        fs::remove_dir_all(temporary).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn state_root_rejects_a_symlinked_selected_root() {
        use std::os::unix::fs::symlink;

        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let temporary = std::env::temp_dir().join(format!(
            "vapor-state-root-symlink-test-{}-{nonce}",
            std::process::id()
        ));
        let actual_root = temporary.join("actual-root");
        let selected_root = temporary.join("selected-root");
        fs::create_dir_all(&actual_root).unwrap();
        symlink(&actual_root, &selected_root).unwrap();

        assert!(matches!(
            state_root_for(&selected_root),
            Err(ProductLayoutError::UnsafeStateRoot(path)) if path == selected_root
        ));
        assert!(!actual_root.join("data/state").exists());
        fs::remove_dir_all(temporary).unwrap();
    }

    #[test]
    fn selected_empty_folder_is_marked_but_unrelated_nonempty_folder_is_rejected() {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root =
            std::env::temp_dir().join(format!("vapor-root-init-{}-{nonce}", std::process::id()));
        initialize_vapor_root(&root).unwrap();
        assert_eq!(
            fs::read_to_string(root.join(VAPOR_ROOT_MARKER_FILE_NAME)).unwrap(),
            VAPOR_ROOT_MARKER_CONTENT
        );

        let unrelated = root.join("unrelated");
        fs::create_dir(&unrelated).unwrap();
        fs::write(unrelated.join("keep.txt"), "preserve me").unwrap();
        assert!(initialize_vapor_root(&unrelated).is_err());
        assert_eq!(
            fs::read_to_string(unrelated.join("keep.txt")).unwrap(),
            "preserve me"
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn root_initialization_rejects_symlinked_managed_directory() {
        use std::os::unix::fs::symlink;

        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let parent = std::env::temp_dir().join(format!(
            "vapor-root-symlink-test-{}-{nonce}",
            std::process::id()
        ));
        let root = parent.join("root");
        let outside = parent.join("outside");
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(&outside).unwrap();
        fs::write(
            root.join(VAPOR_ROOT_MARKER_FILE_NAME),
            VAPOR_ROOT_MARKER_CONTENT,
        )
        .unwrap();
        symlink(&outside, root.join("tools")).unwrap();

        assert!(initialize_vapor_root(&root).is_err());
        assert!(!outside.join("cargo/home").exists());

        fs::remove_dir_all(parent).unwrap();
    }
}
