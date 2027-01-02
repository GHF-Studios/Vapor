mod steam;

use std::{
    fs,
    path::{Component, Path, PathBuf},
};
use vapor_core::VaporInstallation;
use vapor_steam::{
    DownloadedWorkshopItem, DownloadedWorkshopItems, PROTOCOL_VERSION, ProviderOperation,
    ProviderRequest, ProviderResponse, ProviderResult,
};

pub fn handle_request(request: ProviderRequest) -> ProviderResponse {
    let result = match request.operation {
        ProviderOperation::SearchWorkshop {
            app_id,
            query,
            page,
            content_kind,
            required_tags,
        } => steam::search_workshop(
            app_id,
            &query,
            page,
            content_kind.as_deref(),
            &required_tags,
        )
        .map(ProviderResult::Search),
        ProviderOperation::ListSubscriptions { app_id } => {
            steam::subscribed_items(app_id).map(ProviderResult::Subscriptions)
        }
        ProviderOperation::Subscribe {
            app_id,
            published_file_ids,
        } => steam::subscribe_items(app_id, &published_file_ids).map(|()| ProviderResult::Unit),
        ProviderOperation::Unsubscribe {
            app_id,
            published_file_ids,
        } => steam::unsubscribe_items(app_id, &published_file_ids).map(|()| ProviderResult::Unit),
        ProviderOperation::DeleteItem {
            app_id,
            published_file_id,
        } => steam::delete_item(app_id, published_file_id).map(|()| ProviderResult::Unit),
        ProviderOperation::DownloadWorkshopItems {
            app_id,
            published_file_ids,
            refresh,
            stage_id,
        } => download_items(app_id, &published_file_ids, refresh, &stage_id)
            .map(ProviderResult::Downloaded),
    };

    ProviderResponse {
        version: PROTOCOL_VERSION,
        result,
    }
}

fn download_items(
    app_id: u32,
    ids: &[u64],
    refresh: bool,
    stage_id: &str,
) -> Result<DownloadedWorkshopItems, String> {
    if !valid_stage_id(stage_id) {
        return Err("Steam provider staging ID is invalid".to_owned());
    }
    let installation = VaporInstallation::discover().map_err(|error| error.to_string())?;
    let stage_root = vapor_core::VaporRootLayout::from_root(installation.vapor_root())
        .cache()
        .join("steam-workshop")
        .join(stage_id);
    fs::create_dir_all(stage_root.parent().expect("stage root has parent"))
        .map_err(|error| format!("could not create Vapor Workshop staging root: {error}"))?;
    fs::create_dir(&stage_root)
        .map_err(|error| format!("could not create Workshop staging directory: {error}"))?;

    let consume = |published_file_id: u64, source: &Path| {
        let relative = PathBuf::from(published_file_id.to_string());
        let target = stage_root.join(&relative);
        copy_tree_without_links(source, &target)?;
        Ok(DownloadedWorkshopItem {
            published_file_id,
            relative_path: relative.to_string_lossy().into_owned(),
        })
    };
    let downloaded = if refresh {
        steam::with_refreshed_workshop_items(app_id, ids, consume)
    } else {
        steam::with_downloaded_workshop_items(app_id, ids, consume)
    };
    match downloaded {
        Ok(items) => Ok(DownloadedWorkshopItems {
            stage_id: stage_id.to_owned(),
            items,
        }),
        Err(error) => {
            let _ = fs::remove_dir_all(&stage_root);
            Err(error)
        }
    }
}

fn valid_stage_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 80
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
}

fn copy_tree_without_links(source: &Path, destination: &Path) -> Result<(), String> {
    let metadata = fs::symlink_metadata(source)
        .map_err(|error| format!("could not inspect Steam Workshop content: {error}"))?;
    if !metadata.file_type().is_dir() {
        return Err("Steam Workshop content root is not a directory".to_owned());
    }
    fs::create_dir(destination)
        .map_err(|error| format!("could not create Vapor Workshop staging directory: {error}"))?;
    for entry in fs::read_dir(source)
        .map_err(|error| format!("could not read Steam Workshop content: {error}"))?
    {
        let entry = entry.map_err(|error| format!("could not read Workshop entry: {error}"))?;
        let file_type = entry
            .file_type()
            .map_err(|error| format!("could not inspect Workshop entry: {error}"))?;
        let target = destination.join(entry.file_name());
        if file_type.is_dir() {
            copy_tree_without_links(&entry.path(), &target)?;
        } else if file_type.is_file() {
            fs::copy(entry.path(), &target)
                .map_err(|error| format!("could not stage Workshop file: {error}"))?;
        } else {
            return Err("Steam Workshop content contains a link or special file".to_owned());
        }
    }
    Ok(())
}

pub fn validate_relative_item_path(value: &str) -> Result<PathBuf, String> {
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

#[cfg(test)]
mod tests {
    use super::{valid_stage_id, validate_relative_item_path};

    #[test]
    fn stage_ids_are_bounded_plain_names() {
        assert!(valid_stage_id("pid-12345-987654"));
        assert!(!valid_stage_id("../outside"));
        assert!(!valid_stage_id(&"x".repeat(81)));
    }

    #[test]
    fn rejects_absolute_and_parent_paths_from_provider_response() {
        assert!(validate_relative_item_path("123/data.pak").is_ok());
        assert!(validate_relative_item_path("../outside").is_err());
        assert!(validate_relative_item_path("/outside").is_err());
    }
}
