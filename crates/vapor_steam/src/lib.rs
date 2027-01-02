//! Steamworks operations through the optional-on-demand managed provider.
//!
//! Ordinary Vapor processes do not link or load Steamworks. These functions
//! invoke the adjacent `vapor-steam-provider` executable only for a Steam-backed
//! operation; all returned values and staged paths are Vapor-owned data.

use std::{
    fs,
    path::{Component, Path, PathBuf},
    process::Stdio,
    sync::atomic::{AtomicU64, Ordering},
    time::{SystemTime, UNIX_EPOCH},
};
use vapor_core::VaporInstallation;

mod protocol;

pub use protocol::{
    DownloadedWorkshopItem, DownloadedWorkshopItems, MAX_MESSAGE_BYTES, PROTOCOL_VERSION,
    ProviderOperation, ProviderRequest, ProviderResponse, ProviderResult, decode_request,
    decode_response, encode_request, encode_response,
};

pub const MAX_SUBSCRIPTION_BATCH_SIZE: usize = 50;

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct WorkshopItem {
    pub published_file_id: String,
    pub title: String,
    pub description: String,
    pub preview_url: Option<String>,
    pub updated_at_unix: u32,
    pub tags: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct WorkshopPage {
    pub items: Vec<WorkshopItem>,
    pub page: u32,
    pub total_results: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct WorkshopSubscription {
    pub published_file_id: String,
    pub title: String,
    pub description: String,
    pub preview_url: Option<String>,
    pub updated_at_unix: u32,
    pub tags: Vec<String>,
    /// Steam UGC state; this is not Vapor Library availability.
    pub steam_installed: bool,
    pub steam_needs_update: bool,
    pub steam_downloading: bool,
    pub steam_download_progress: Option<(u64, u64)>,
}

pub fn search_workshop(
    app_id: u32,
    search_text: &str,
    page: u32,
    content_kind: Option<&str>,
    required_tags: &[String],
) -> Result<WorkshopPage, String> {
    let response = invoke(ProviderOperation::SearchWorkshop {
        app_id,
        query: search_text.to_owned(),
        page,
        content_kind: content_kind.map(str::to_owned),
        required_tags: required_tags.to_vec(),
    })?;
    match response {
        ProviderResult::Search(page) => Ok(page),
        other => Err(unexpected_response("search_workshop", other)),
    }
}

pub fn subscribed_items(app_id: u32) -> Result<Vec<WorkshopSubscription>, String> {
    match invoke(ProviderOperation::ListSubscriptions { app_id })? {
        ProviderResult::Subscriptions(items) => Ok(items),
        other => Err(unexpected_response("subscribed_items", other)),
    }
}

pub fn subscribe_item(app_id: u32, published_file_id: u64) -> Result<(), String> {
    subscribe_items(app_id, &[published_file_id])
}

pub fn unsubscribe_item(app_id: u32, published_file_id: u64) -> Result<(), String> {
    unsubscribe_items(app_id, &[published_file_id])
}

pub fn subscribe_items(app_id: u32, published_file_ids: &[u64]) -> Result<(), String> {
    expect_unit(
        "subscribe_items",
        invoke(ProviderOperation::Subscribe {
            app_id,
            published_file_ids: published_file_ids.to_vec(),
        })?,
    )
}

pub fn unsubscribe_items(app_id: u32, published_file_ids: &[u64]) -> Result<(), String> {
    expect_unit(
        "unsubscribe_items",
        invoke(ProviderOperation::Unsubscribe {
            app_id,
            published_file_ids: published_file_ids.to_vec(),
        })?,
    )
}

pub fn delete_item(app_id: u32, published_file_id: u64) -> Result<(), String> {
    expect_unit(
        "delete_item",
        invoke(ProviderOperation::DeleteItem {
            app_id,
            published_file_id,
        })?,
    )
}

pub fn with_downloaded_workshop_items<T>(
    app_id: u32,
    published_file_ids: &[u64],
    consume: impl FnMut(u64, &Path) -> Result<T, String>,
) -> Result<Vec<T>, String> {
    with_workshop_items(app_id, published_file_ids, false, consume)
}

pub fn with_refreshed_workshop_items<T>(
    app_id: u32,
    published_file_ids: &[u64],
    consume: impl FnMut(u64, &Path) -> Result<T, String>,
) -> Result<Vec<T>, String> {
    with_workshop_items(app_id, published_file_ids, true, consume)
}

fn with_workshop_items<T>(
    app_id: u32,
    published_file_ids: &[u64],
    refresh: bool,
    mut consume: impl FnMut(u64, &Path) -> Result<T, String>,
) -> Result<Vec<T>, String> {
    if app_id == 0 {
        return Err("Steam Workshop download needs a nonzero application ID".to_owned());
    }
    if published_file_ids.is_empty() {
        return Err("at least one Workshop item is required".to_owned());
    }
    if published_file_ids.contains(&0) {
        return Err("Workshop item IDs must be nonzero".to_owned());
    }

    let stage_id = new_stage_id();
    let stage_root = VaporInstallation::discover()
        .map_err(|error| error.to_string())?
        .vapor_root()
        .join("cache/steam-workshop")
        .join(&stage_id);
    let _cleanup = StagingCleanup(stage_root.clone());
    let response = invoke(ProviderOperation::DownloadWorkshopItems {
        app_id,
        published_file_ids: published_file_ids.to_vec(),
        refresh,
        stage_id: stage_id.clone(),
    })?;
    let ProviderResult::Downloaded(downloaded) = response else {
        return Err(unexpected_response("download_workshop_items", response));
    };
    if downloaded.stage_id != stage_id {
        return Err("Steam provider returned a different Workshop staging ID".to_owned());
    }

    let canonical_root = fs::canonicalize(&stage_root).map_err(|error| {
        format!("Steam provider did not create its Vapor staging directory: {error}")
    })?;
    let mut results = Vec::with_capacity(downloaded.items.len());
    for item in downloaded.items {
        let relative = validate_relative_item_path(&item.relative_path)?;
        let candidate = canonical_root.join(relative);
        let canonical_item = fs::canonicalize(&candidate).map_err(|error| {
            format!("Steam provider staged an unavailable Workshop item: {error}")
        })?;
        if !canonical_item.starts_with(&canonical_root) {
            return Err("Steam provider returned a Workshop path outside Vapor staging".to_owned());
        }
        results.push(consume(item.published_file_id, &canonical_item)?);
    }
    Ok(results)
}

fn invoke(operation: ProviderOperation) -> Result<ProviderResult, String> {
    let installation = VaporInstallation::discover().map_err(|error| error.to_string())?;
    let executable = provider_executable()?;
    let request = ProviderRequest {
        version: PROTOCOL_VERSION,
        operation,
    };
    let encoded = encode_request(&request)?;
    let vapor_root = installation.vapor_root();
    let mut command = vapor_core::managed_process::background_command(&executable);
    configure_vapor_identity_environment(&mut command, &installation.root, &vapor_root);
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    vapor_core::managed_process::configure_vapor_temp_directory(&mut command, &vapor_root)
        .map_err(|error| format!("could not use Vapor's managed temp directory: {error}"))?;
    let mut child = command.spawn().map_err(|error| {
        format!(
            "could not start Vapor Steam provider {}: {error}",
            executable.display()
        )
    })?;
    use std::io::Write as _;
    child
        .stdin
        .take()
        .ok_or_else(|| "Vapor Steam provider request pipe is unavailable".to_owned())?
        .write_all(&encoded)
        .map_err(|error| format!("could not send a request to Vapor Steam provider: {error}"))?;
    let output = child
        .wait_with_output()
        .map_err(|error| format!("could not collect Vapor Steam provider response: {error}"))?;
    if !output.status.success() {
        let message = String::from_utf8_lossy(&output.stderr);
        let message = message.trim();
        return Err(if message.is_empty() {
            format!("Vapor Steam provider exited with {}", output.status)
        } else {
            message.chars().take(4096).collect()
        });
    }
    let response = decode_response(&output.stdout)?;
    response.result
}

fn configure_vapor_identity_environment(
    command: &mut std::process::Command,
    installation_root: &Path,
    vapor_root: &Path,
) {
    command
        .env_remove("VAPOR_HOME")
        .env(vapor_core::VAPOR_INSTALL_ROOT_ENV, installation_root)
        .env("VAPOR_ROOT", vapor_root);
}

fn provider_executable() -> Result<PathBuf, String> {
    let current = std::env::current_exe()
        .map_err(|error| format!("could not locate the running Vapor executable: {error}"))?;
    let parent = current
        .parent()
        .ok_or_else(|| "running Vapor executable has no containing directory".to_owned())?;
    let provider = parent.join(format!(
        "vapor-steam-provider{}",
        std::env::consts::EXE_SUFFIX
    ));
    if !provider.is_file() {
        return Err(format!(
            "Vapor Steam provider is not installed beside this app instance: {}",
            provider.display()
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = fs::metadata(&provider)
            .map_err(|error| format!("could not inspect Vapor Steam provider: {error}"))?
            .permissions()
            .mode();
        if mode & 0o111 == 0 {
            return Err(format!(
                "Vapor Steam provider is not executable: {}",
                provider.display()
            ));
        }
    }
    Ok(provider)
}

fn validate_relative_item_path(value: &str) -> Result<PathBuf, String> {
    let path = Path::new(value);
    if path.as_os_str().is_empty()
        || path.is_absolute()
        || path
            .components()
            .any(|component| !matches!(component, Component::Normal(_)))
    {
        return Err("Steam provider returned an unsafe Workshop relative path".to_owned());
    }
    Ok(path.to_path_buf())
}

fn expect_unit(operation: &str, response: ProviderResult) -> Result<(), String> {
    match response {
        ProviderResult::Unit => Ok(()),
        other => Err(unexpected_response(operation, other)),
    }
}

fn unexpected_response(operation: &str, response: ProviderResult) -> String {
    format!("Steam provider returned an unexpected response for {operation}: {response:?}")
}

fn new_stage_id() -> String {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let time = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    format!(
        "{}-{time}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    )
}

struct StagingCleanup(PathBuf);

impl Drop for StagingCleanup {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[cfg(test)]
mod tests {
    use super::{configure_vapor_identity_environment, new_stage_id, validate_relative_item_path};
    use std::{ffi::OsStr, path::Path, process::Command};

    #[test]
    fn provider_receives_distinct_installation_and_selected_roots() {
        let mut command = Command::new("provider");
        command.env("VAPOR_HOME", "/ambient/legacy");
        configure_vapor_identity_environment(
            &mut command,
            Path::new("/vapor/app"),
            Path::new("/vapor/data-root"),
        );

        let environment = command
            .get_envs()
            .map(|(key, value)| (key.to_owned(), value.map(OsStr::to_owned)))
            .collect::<std::collections::BTreeMap<_, _>>();
        assert_eq!(
            environment.get(OsStr::new("VAPOR_INSTALL_ROOT")),
            Some(&Some("/vapor/app".into()))
        );
        assert_eq!(
            environment.get(OsStr::new("VAPOR_ROOT")),
            Some(&Some("/vapor/data-root".into()))
        );
        assert_eq!(environment.get(OsStr::new("VAPOR_HOME")), Some(&None));
    }

    #[test]
    fn generated_stage_ids_are_safe_provider_names() {
        let id = new_stage_id();
        assert!(
            id.bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
        );
        assert!(!id.is_empty());
    }

    #[test]
    fn provider_paths_cannot_escape_the_owned_staging_root() {
        assert!(validate_relative_item_path("123/data.pak").is_ok());
        assert!(validate_relative_item_path("../outside").is_err());
        assert!(validate_relative_item_path("/outside").is_err());
    }
}
