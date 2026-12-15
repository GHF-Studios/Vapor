//! Parsing for identity-bearing Vapor manifest files.
//!
//! Vapor manifest filenames are role-specific. The filename selects the role,
//! and the TOML table inside the file must match that role. This keeps source
//! roots, installed app roots, registries, workspaces, and content artifacts
//! visibly distinct at the filesystem level.

use serde::Deserialize;
use std::{
    fs,
    path::{Path, PathBuf},
};
pub use vapor_content::ContentKind;

/// Canonical filename for a source checkout identity.
pub const SOURCE_FILE_NAME: &str = "Source.vapor.toml";
/// Canonical filename for an installable product identity.
pub const PRODUCT_FILE_NAME: &str = "Product.vapor.toml";
/// Existing standalone template still consumed by packaging until Task 2
/// replaces it with release policy and an installed-instance receipt.
pub const STANDALONE_APP_TEMPLATE_FILE_NAME: &str = "Standalone-App.vapor.toml";
/// Canonical filename for the installed Vapor application runtime manifest.
pub const APP_FILE_NAME: &str = "App.vapor.toml";
/// Canonical filename for a normal source workspace.
pub const WORKSPACE_FILE_NAME: &str = "Workspace.vapor.toml";
/// Canonical filename for a Vapor Registry checkout.
pub const REGISTRY_FILE_NAME: &str = "Registry.vapor.toml";
/// Canonical filename for an engine content root.
pub const ENGINE_FILE_NAME: &str = ContentKind::Engine.manifest_file_name();
/// Canonical filename for a game content root.
pub const GAME_FILE_NAME: &str = ContentKind::Game.manifest_file_name();
/// Canonical filename for a packagepack content root.
pub const PACKAGEPACK_FILE_NAME: &str = ContentKind::Packagepack.manifest_file_name();
/// Canonical filename for an enginepack content root.
pub const ENGINEPACK_FILE_NAME: &str = ContentKind::Enginepack.manifest_file_name();
/// Canonical filename for a gamepack content root.
pub const GAMEPACK_FILE_NAME: &str = ContentKind::Gamepack.manifest_file_name();
/// Canonical filename for a modpack content root.
pub const MODPACK_FILE_NAME: &str = ContentKind::Modpack.manifest_file_name();
/// Canonical filename for an engine-mod content root.
pub const ENGINE_MOD_FILE_NAME: &str = ContentKind::EngineMod.manifest_file_name();
/// Canonical filename for a game-mod content root.
pub const GAME_MOD_FILE_NAME: &str = ContentKind::GameMod.manifest_file_name();
/// Canonical filename for an extension-mod content root.
pub const EXTENSION_MOD_FILE_NAME: &str = ContentKind::ExtensionMod.manifest_file_name();
/// Canonical filename for a Rust Crate content root.
pub const CRATE_FILE_NAME: &str = ContentKind::Crate.manifest_file_name();

/// The single identity declared by one marker file.
#[derive(Debug, Clone)]
pub enum VaporEntity {
    /// One source checkout identity.
    Source {
        /// Inferred identifier, `organization/name`.
        id: String,
        /// Local source name.
        name: String,
        /// Owning organization namespace.
        organization: String,
    },
    /// One installable product identity.
    Product {
        /// Inferred identifier, `organization/name`.
        id: String,
        /// Local product name.
        name: String,
        /// Owning organization namespace.
        organization: String,
    },
    /// An application/depot root, distinct from its source checkout.
    Root {
        /// Inferred identifier, `organization/name`.
        id: String,
        /// Local source-root name.
        name: String,
        /// Owning organization namespace.
        organization: String,
    },
    /// Registry authority root.
    Registry {
        /// Inferred identifier, `organization/name`.
        id: String,
        /// Local registry name.
        name: String,
        /// Owning organization namespace.
        organization: String,
    },
    /// A normal source workspace.
    Workspace {
        /// Inferred identifier, `organization/name`.
        id: String,
        /// Local workspace name.
        name: String,
        /// Owning organization namespace.
        organization: String,
    },
    /// One source-authored content project inside a workspace.
    Content {
        /// Canonical content category.
        kind: ContentKind,
        /// Inferred identifier, `organization/workspace/content`.
        id: String,
        /// Local content name.
        name: String,
    },
}

impl VaporEntity {
    /// Inferred fully-qualified identifier.
    pub fn id(&self) -> &str {
        match self {
            Self::Source { id, .. }
            | Self::Product { id, .. }
            | Self::Root { id, .. }
            | Self::Registry { id, .. }
            | Self::Workspace { id, .. }
            | Self::Content { id, .. } => id,
        }
    }
}

/// Read one role-specific Vapor manifest while rejecting symlinks that escape
/// `source_root`.
///
/// # Errors
///
/// Fails when the marker cannot be resolved, escapes `source_root`, uses an
/// unknown filename, contains invalid TOML, declares the wrong section for its
/// filename, declares multiple identity sections, or uses removed
/// declaration-side `id` fields.
pub fn read(path: &Path, source_root: &Path) -> Result<VaporEntity, String> {
    let canonical_path = fs::canonicalize(path)
        .map_err(|error| format!("failed to resolve '{}': {error}", path.display()))?;
    let canonical_path = shell_safe_path(canonical_path);
    let source_root = shell_safe_path(source_root.to_path_buf());

    if !canonical_path.starts_with(&source_root) {
        return Err(format!(
            "Vapor source boundary violation: '{}' is outside '{}'",
            canonical_path.display(),
            source_root.display()
        ));
    }
    if !canonical_path.is_file() {
        return Err(format!(
            "metadata path is not a file: {}",
            canonical_path.display()
        ));
    }

    let role = ManifestRole::from_path(&canonical_path)?;
    let is_root_marker = root_marker_candidates(&source_root)
        .into_iter()
        .filter_map(|marker| fs::canonicalize(marker).ok())
        .map(shell_safe_path)
        .any(|root_marker| root_marker == canonical_path);
    let prefix = if is_root_marker || !role.requires_source_prefix() {
        None
    } else {
        Some(read_source_prefix(&source_root)?)
    };

    let source = fs::read_to_string(&canonical_path)
        .map_err(|error| format!("failed to read '{}': {error}", canonical_path.display()))?;
    let document: VaporToml = toml::from_str(&source)
        .map_err(|error| format!("failed to parse '{}': {error}", canonical_path.display()))?;

    document.into_entity(role, path, prefix.as_deref())
}

fn read_source_prefix(source_root: &Path) -> Result<String, String> {
    let path = source_root_marker(source_root)?;
    let source = fs::read_to_string(&path).map_err(|error| {
        format!(
            "failed to read source root manifest '{}': {error}",
            path.display()
        )
    })?;
    let role = ManifestRole::from_path(&path)?;
    let document: VaporToml = toml::from_str(&source).map_err(|error| {
        format!(
            "failed to parse source root manifest '{}': {error}",
            path.display()
        )
    })?;
    document.source_identity(role, &path)
}

/// Resolve the manifest that identifies a source root.
///
/// Source-only roots use [`SOURCE_FILE_NAME`], ordinary workspaces use
/// [`WORKSPACE_FILE_NAME`], and registry roots use [`REGISTRY_FILE_NAME`].
/// Product identities and delivery policy files do not declare source identity.
/// App/depot roots use [`APP_FILE_NAME`] and are not source roots.
///
/// # Errors
///
/// Fails when no recognized source-root marker exists at `root`.
pub fn source_root_marker(root: &Path) -> Result<PathBuf, String> {
    source_root_marker_candidates(root)
        .into_iter()
        .find(|marker| marker.is_file())
        .ok_or_else(|| {
            format!(
                "no Vapor source-root manifest found in '{}'; expected {}, {}, or {}",
                root.display(),
                SOURCE_FILE_NAME,
                WORKSPACE_FILE_NAME,
                REGISTRY_FILE_NAME
            )
        })
}

/// Recognized source-root manifest paths in precedence order.
pub fn source_root_marker_candidates(root: &Path) -> Vec<PathBuf> {
    [SOURCE_FILE_NAME, WORKSPACE_FILE_NAME, REGISTRY_FILE_NAME]
        .into_iter()
        .map(|name| root.join(name))
        .collect()
}

/// Recognized root-level manifest paths in precedence order.
pub fn root_marker_candidates(root: &Path) -> Vec<PathBuf> {
    [
        SOURCE_FILE_NAME,
        APP_FILE_NAME,
        WORKSPACE_FILE_NAME,
        REGISTRY_FILE_NAME,
    ]
    .into_iter()
    .map(|name| root.join(name))
    .collect()
}

/// Role-specific content manifest paths in deterministic order.
pub fn content_marker_candidates(root: &Path) -> Vec<PathBuf> {
    ContentKind::ALL
        .into_iter()
        .map(|kind| root.join(kind.manifest_file_name()))
        .collect()
}

/// Locate a role-specific content manifest in one directory.
pub fn content_marker_at(root: &Path) -> Option<PathBuf> {
    content_marker_candidates(root)
        .into_iter()
        .find(|marker| marker.is_file())
}

#[cfg(windows)]
fn shell_safe_path(path: PathBuf) -> PathBuf {
    let text = path.as_os_str().to_string_lossy();
    if let Some(path) = text.strip_prefix(r"\\?\UNC\") {
        return PathBuf::from(format!(r"\\{path}"));
    }
    if let Some(path) = text.strip_prefix(r"\\?\") {
        return PathBuf::from(path);
    }
    path
}

#[cfg(not(windows))]
fn shell_safe_path(path: PathBuf) -> PathBuf {
    path
}

#[derive(Debug, Clone, Copy)]
enum ManifestRole {
    Source,
    Product,
    App,
    Registry,
    Workspace,
    Content(ContentKind),
}

impl ManifestRole {
    fn from_path(path: &Path) -> Result<Self, String> {
        let Some(file_name) = path.file_name().and_then(|name| name.to_str()) else {
            return Err(format!("manifest path has no filename: {}", path.display()));
        };
        match file_name {
            SOURCE_FILE_NAME => Ok(Self::Source),
            PRODUCT_FILE_NAME => Ok(Self::Product),
            APP_FILE_NAME => Ok(Self::App),
            REGISTRY_FILE_NAME => Ok(Self::Registry),
            WORKSPACE_FILE_NAME => Ok(Self::Workspace),
            ENGINE_FILE_NAME => Ok(Self::Content(ContentKind::Engine)),
            GAME_FILE_NAME => Ok(Self::Content(ContentKind::Game)),
            PACKAGEPACK_FILE_NAME => Ok(Self::Content(ContentKind::Packagepack)),
            ENGINEPACK_FILE_NAME => Ok(Self::Content(ContentKind::Enginepack)),
            GAMEPACK_FILE_NAME => Ok(Self::Content(ContentKind::Gamepack)),
            MODPACK_FILE_NAME => Ok(Self::Content(ContentKind::Modpack)),
            ENGINE_MOD_FILE_NAME => Ok(Self::Content(ContentKind::EngineMod)),
            GAME_MOD_FILE_NAME => Ok(Self::Content(ContentKind::GameMod)),
            EXTENSION_MOD_FILE_NAME => Ok(Self::Content(ContentKind::ExtensionMod)),
            CRATE_FILE_NAME => Ok(Self::Content(ContentKind::Crate)),
            other => Err(format!(
                "unknown Vapor manifest filename '{}' at '{}'; use role-specific *.vapor.toml filenames",
                other,
                path.display()
            )),
        }
    }

    fn expected_section(self) -> &'static str {
        match self {
            Self::Source => "source",
            Self::Product => "product",
            Self::App => "root",
            Self::Registry => "registry",
            Self::Workspace => "workspace",
            Self::Content(kind) => kind.as_str(),
        }
    }

    fn requires_source_prefix(self) -> bool {
        matches!(self, Self::Content(_))
    }
}

#[derive(Debug, Deserialize)]
struct VaporToml {
    source: Option<GlobalMetadata>,
    product: Option<GlobalMetadata>,
    root: Option<GlobalMetadata>,
    registry: Option<GlobalMetadata>,
    workspace: Option<GlobalMetadata>,
    engine: Option<LocalMetadata>,
    game: Option<LocalMetadata>,
    packagepack: Option<LocalMetadata>,
    enginepack: Option<LocalMetadata>,
    gamepack: Option<LocalMetadata>,
    modpack: Option<LocalMetadata>,
    #[serde(rename = "engine-mod")]
    engine_mod: Option<LocalMetadata>,
    #[serde(rename = "game-mod")]
    game_mod: Option<LocalMetadata>,
    #[serde(rename = "extension-mod")]
    extension_mod: Option<LocalMetadata>,
    #[serde(rename = "crate")]
    crate_content: Option<LocalMetadata>,
}

impl VaporToml {
    fn source_identity(&self, role: ManifestRole, path: &Path) -> Result<String, String> {
        self.reject_extra_sections(role, path)?;
        match role {
            ManifestRole::Source => {
                let metadata = self.required_global("source", path)?;
                let (name, organization) = validate_global(metadata, "[source]", path)?;
                Ok(format!("{organization}/{name}"))
            }
            ManifestRole::Registry => {
                let metadata = self.required_global("registry", path)?;
                let (name, organization) = validate_global(metadata, "[registry]", path)?;
                Ok(format!("{organization}/{name}"))
            }
            ManifestRole::Workspace => {
                let metadata = self.required_global("workspace", path)?;
                let (name, organization) = validate_global(metadata, "[workspace]", path)?;
                Ok(format!("{organization}/{name}"))
            }
            ManifestRole::Product | ManifestRole::App | ManifestRole::Content(_) => Err(format!(
                "'{}' cannot identify a source root; expected {}, {}, or {}",
                path.display(),
                SOURCE_FILE_NAME,
                WORKSPACE_FILE_NAME,
                REGISTRY_FILE_NAME
            )),
        }
    }

    fn into_entity(
        self,
        role: ManifestRole,
        path: &Path,
        prefix: Option<&str>,
    ) -> Result<VaporEntity, String> {
        self.reject_extra_sections(role, path)?;
        match role {
            ManifestRole::Source => {
                let metadata = self.required_global("source", path)?;
                let (name, organization) = validate_global(metadata, "[source]", path)?;
                Ok(VaporEntity::Source {
                    id: format!("{organization}/{name}"),
                    name,
                    organization,
                })
            }
            ManifestRole::Product => {
                let metadata = self.required_global("product", path)?;
                let (name, organization) = validate_global(metadata, "[product]", path)?;
                Ok(VaporEntity::Product {
                    id: format!("{organization}/{name}"),
                    name,
                    organization,
                })
            }
            ManifestRole::App => {
                let metadata = self.required_global("root", path)?;
                let (name, organization) = validate_global(metadata, "[root]", path)?;
                Ok(VaporEntity::Root {
                    id: format!("{organization}/{name}"),
                    name,
                    organization,
                })
            }
            ManifestRole::Registry => {
                let metadata = self.required_global("registry", path)?;
                let (name, organization) = validate_global(metadata, "[registry]", path)?;
                Ok(VaporEntity::Registry {
                    id: format!("{organization}/{name}"),
                    name,
                    organization,
                })
            }
            ManifestRole::Workspace => {
                let metadata = self.required_global("workspace", path)?;
                let (name, organization) = validate_global(metadata, "[workspace]", path)?;
                Ok(VaporEntity::Workspace {
                    id: format!("{organization}/{name}"),
                    name,
                    organization,
                })
            }
            ManifestRole::Content(kind) => {
                let section = format!("[{kind}]");
                let metadata = self
                    .content_metadata(kind)
                    .ok_or_else(|| missing_section(role, path))?;
                let name = validate_local(metadata, &section, path)?;
                let prefix = require_prefix(prefix, &section, path)?;
                Ok(VaporEntity::Content {
                    kind,
                    id: format!("{prefix}/{name}"),
                    name,
                })
            }
        }
    }

    fn required_global(&self, section: &str, path: &Path) -> Result<&GlobalMetadata, String> {
        match section {
            "source" => self.source.as_ref(),
            "product" => self.product.as_ref(),
            "root" => self.root.as_ref(),
            "registry" => self.registry.as_ref(),
            "workspace" => self.workspace.as_ref(),
            _ => None,
        }
        .ok_or_else(|| missing_section_for_name(section, path))
    }

    fn content_metadata(&self, kind: ContentKind) -> Option<&LocalMetadata> {
        match kind {
            ContentKind::Engine => self.engine.as_ref(),
            ContentKind::Game => self.game.as_ref(),
            ContentKind::Packagepack => self.packagepack.as_ref(),
            ContentKind::Enginepack => self.enginepack.as_ref(),
            ContentKind::Gamepack => self.gamepack.as_ref(),
            ContentKind::Modpack => self.modpack.as_ref(),
            ContentKind::EngineMod => self.engine_mod.as_ref(),
            ContentKind::GameMod => self.game_mod.as_ref(),
            ContentKind::ExtensionMod => self.extension_mod.as_ref(),
            ContentKind::Crate => self.crate_content.as_ref(),
        }
    }

    fn reject_extra_sections(&self, role: ManifestRole, path: &Path) -> Result<(), String> {
        let expected = role.expected_section();
        let present = self.present_identity_sections();
        if present.is_empty() {
            return Err(missing_section(role, path));
        }
        if present.len() > 1 {
            return Err(format!(
                "'{}' declares multiple Vapor identity sections; {} must contain exactly [{}]",
                path.display(),
                path.file_name()
                    .and_then(|name| name.to_str())
                    .unwrap_or("manifest"),
                expected
            ));
        }
        if present[0] != expected {
            return Err(format!(
                "'{}' declares [{}], but {} requires [{}]",
                path.display(),
                present[0],
                path.file_name()
                    .and_then(|name| name.to_str())
                    .unwrap_or("manifest"),
                expected
            ));
        }
        Ok(())
    }

    fn present_identity_sections(&self) -> Vec<&'static str> {
        let mut sections = Vec::new();
        if self.source.is_some() {
            sections.push("source");
        }
        if self.product.is_some() {
            sections.push("product");
        }
        if self.root.is_some() {
            sections.push("root");
        }
        if self.registry.is_some() {
            sections.push("registry");
        }
        if self.workspace.is_some() {
            sections.push("workspace");
        }
        if self.engine.is_some() {
            sections.push("engine");
        }
        if self.game.is_some() {
            sections.push("game");
        }
        if self.packagepack.is_some() {
            sections.push("packagepack");
        }
        if self.enginepack.is_some() {
            sections.push("enginepack");
        }
        if self.gamepack.is_some() {
            sections.push("gamepack");
        }
        if self.modpack.is_some() {
            sections.push("modpack");
        }
        if self.engine_mod.is_some() {
            sections.push("engine-mod");
        }
        if self.game_mod.is_some() {
            sections.push("game-mod");
        }
        if self.extension_mod.is_some() {
            sections.push("extension-mod");
        }
        if self.crate_content.is_some() {
            sections.push("crate");
        }
        sections
    }
}

fn missing_section(role: ManifestRole, path: &Path) -> String {
    missing_section_for_name(role.expected_section(), path)
}

fn missing_section_for_name(section: &str, path: &Path) -> String {
    format!(
        "'{}' must declare [{}] because of its role-specific filename",
        path.display(),
        section
    )
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "kebab-case")]
struct GlobalMetadata {
    name: String,
    organization: String,
    id: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "kebab-case")]
struct LocalMetadata {
    name: String,
    id: Option<String>,
    kind: Option<String>,
}

fn require_prefix<'a>(
    prefix: Option<&'a str>,
    section: &str,
    path: &Path,
) -> Result<&'a str, String> {
    prefix.ok_or_else(|| {
        format!(
            "{section} in '{}' cannot be the source root identity; declare [source] in {}, or [workspace] in {}, and move {section} into a Cargo package directory",
            path.display(),
            SOURCE_FILE_NAME,
            WORKSPACE_FILE_NAME
        )
    })
}

fn validate_global(
    metadata: &GlobalMetadata,
    section: &str,
    path: &Path,
) -> Result<(String, String), String> {
    reject_id(metadata.id.as_deref(), section, path)?;
    Ok((
        validate_name(&metadata.name, &format!("{section} name"), path)?,
        validate_name(
            &metadata.organization,
            &format!("{section} organization"),
            path,
        )?,
    ))
}

fn validate_local(metadata: &LocalMetadata, section: &str, path: &Path) -> Result<String, String> {
    reject_id(metadata.id.as_deref(), section, path)?;
    if metadata.kind.is_some() {
        return Err(format!(
            "{section} in '{}' uses removed field `kind`; content role is selected by the manifest filename",
            path.display()
        ));
    }
    validate_name(&metadata.name, &format!("{section} name"), path)
}

fn reject_id(id: Option<&str>, section: &str, path: &Path) -> Result<(), String> {
    if id.is_some() {
        Err(format!(
            "{section} in '{}' uses removed field `id`; declarations use `name`, and full IDs are inferred",
            path.display()
        ))
    } else {
        Ok(())
    }
}

fn validate_name(value: &str, label: &str, path: &Path) -> Result<String, String> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Err(format!("{label} in '{}' must not be empty", path.display()));
    }
    let valid = trimmed.chars().all(|character| {
        character.is_ascii_lowercase()
            || character.is_ascii_digit()
            || matches!(character, '-' | '_')
    });
    if !valid {
        return Err(format!(
            "{label} in '{}' must use lowercase ASCII letters, digits, '-' or '_'",
            path.display()
        ));
    }
    Ok(trimmed.to_owned())
}

#[cfg(test)]
mod tests {
    use super::{WORKSPACE_FILE_NAME, read, source_root_marker};
    use std::{fs, path::PathBuf, time::SystemTime};

    fn temporary_root(label: &str) -> PathBuf {
        let nonce = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .expect("system clock after epoch")
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "vapor-manifest-role-{label}-{}-{nonce}",
            std::process::id()
        ));
        fs::create_dir_all(&root).expect("create manifest fixture");
        root
    }

    #[test]
    fn source_manifest_declares_the_checkout_identity() {
        let root = temporary_root("source");
        let marker = root.join("Source.vapor.toml");
        fs::write(
            &marker,
            "schema = 1\n\n[source]\nname = \"vapor-client\"\norganization = \"ghf-studios\"\nrepository = \"https://github.com/GHF-Studios/Vapor-Client\"\n",
        )
        .unwrap();

        let entity = read(&marker, &root).expect("read source identity");

        assert_eq!(entity.id(), "ghf-studios/vapor-client");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn product_manifest_declares_a_separate_product_identity() {
        let root = temporary_root("product");
        let marker = root.join("Product.vapor.toml");
        fs::write(
            &marker,
            "schema = 1\n\n[product]\nname = \"vapor\"\norganization = \"ghf-studios\"\n",
        )
        .unwrap();

        let entity = read(&marker, &root).expect("read product identity");

        assert_eq!(entity.id(), "ghf-studios/vapor");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn retired_standalone_app_filename_is_not_a_source_marker() {
        let root = temporary_root("retired-source");
        fs::write(
            root.join("Standalone-App.vapor.toml"),
            "schema = 1\n\n[root]\nname = \"vapor-client\"\norganization = \"ghf-studios\"\n",
        )
        .unwrap();

        assert!(source_root_marker(&root).is_err());

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn product_identity_is_not_a_source_root_marker() {
        let root = temporary_root("product-not-source");
        fs::write(
            root.join("Product.vapor.toml"),
            "schema = 1\n\n[product]\nname = \"vapor\"\norganization = \"ghf-studios\"\n",
        )
        .unwrap();

        assert!(source_root_marker(&root).is_err());

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn ordinary_workspace_remains_a_source_marker_without_source_manifest() {
        let root = temporary_root("workspace-only");
        let marker = root.join(WORKSPACE_FILE_NAME);
        fs::write(
            &marker,
            "schema = 1\n\n[workspace]\nname = \"loo-cast\"\norganization = \"ghf-studios\"\n",
        )
        .unwrap();

        assert_eq!(source_root_marker(&root).unwrap(), marker);

        fs::remove_dir_all(root).unwrap();
    }
}
