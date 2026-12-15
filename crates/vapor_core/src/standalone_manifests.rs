//! Typed manifests for the standalone Vapor product, release, home, and
//! versioned installed-instance receipt.

use serde::{Deserialize, Serialize};
use std::{fs, path::Path};

pub const PRODUCT_FILE_NAME: &str = "Product.vapor.toml";
pub const RELEASE_FILE_NAME: &str = "Standalone-Release.vapor.toml";
pub const HOME_FILE_NAME: &str = "Vapor-Home.toml";
pub const INSTANCE_FILE_NAME: &str = "Vapor-Instance.vapor.toml";
pub const VAPOR_PRODUCT_ID: &str = "ghf-studios/vapor";
pub const RELEASE_DIRECTORIES: &[&str] = &["bin", "docs", "examples", "metadata", "resources"];

const SUPPORTED_TARGETS: &[&str] = &["x86_64-unknown-linux-gnu", "x86_64-pc-windows-gnullvm"];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StandaloneReleaseInputs {
    pub product: String,
    pub ecosystem: String,
    pub registry_endpoint: String,
    pub targets: Vec<String>,
    pub directories: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StandaloneBundleManifests {
    pub product: String,
    pub ecosystem: String,
    pub registry_endpoint: String,
    pub targets: Vec<String>,
    pub directories: Vec<String>,
    pub version: String,
    pub target: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VaporInstanceReceipt {
    pub product: String,
    pub version: String,
    pub target: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ProductDocument {
    schema: u32,
    product: ProductIdentity,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ProductIdentity {
    name: String,
    organization: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ReleaseDocument {
    schema: u32,
    release: ProductReference,
    ecosystem: EcosystemReference,
    registry: RegistryEndpoint,
    payload: PayloadPolicy,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ProductReference {
    product: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct EcosystemReference {
    reference: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RegistryEndpoint {
    endpoint: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct PayloadPolicy {
    targets: Vec<String>,
    directories: Vec<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct HomeDocument {
    schema: u32,
    home: ProductReference,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct InstanceDocument {
    schema: u32,
    instance: InstanceReceipt,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct InstanceReceipt {
    product: String,
    version: String,
    target: String,
}

#[derive(Debug, Serialize)]
struct GeneratedInstanceDocument<'a> {
    schema: u32,
    instance: GeneratedInstanceReceipt<'a>,
}

#[derive(Debug, Serialize)]
struct GeneratedInstanceReceipt<'a> {
    product: &'a str,
    version: &'a str,
    target: &'a str,
}

/// Read and validate the source product, standalone release policy, and home
/// marker. This does not require the generated instance receipt, so it can be
/// used while assembling a release package.
pub fn read_release_inputs(root: &Path) -> Result<StandaloneReleaseInputs, String> {
    read_release_inputs_with_home(root, &root.join(HOME_FILE_NAME))
}

/// Read standalone release policy from a Vapor-Client source checkout.
///
/// Source checkouts keep their home marker under `release/`; staged archives
/// carry that same marker at their root and use [`read_release_inputs`].
pub fn read_source_release_inputs(root: &Path) -> Result<StandaloneReleaseInputs, String> {
    read_release_inputs_with_home(root, &root.join("release").join(HOME_FILE_NAME))
}

fn read_release_inputs_with_home(
    root: &Path,
    home_path: &Path,
) -> Result<StandaloneReleaseInputs, String> {
    let product_path = root.join(PRODUCT_FILE_NAME);
    let product: ProductDocument = read_toml(&product_path, "product identity")?;
    if product.schema != 1 {
        return Err(format!("unsupported schema in {}", product_path.display()));
    }
    validate_component(
        &product.product.organization,
        "product organization",
        &product_path,
    )?;
    validate_component(&product.product.name, "product name", &product_path)?;
    let product_id = format!("{}/{}", product.product.organization, product.product.name);
    if product_id != VAPOR_PRODUCT_ID {
        return Err(format!(
            "{} declares unsupported product '{product_id}'",
            product_path.display()
        ));
    }

    let release_path = root.join(RELEASE_FILE_NAME);
    let release: ReleaseDocument = read_toml(&release_path, "standalone release policy")?;
    if release.schema != 1 || release.release.product != product_id {
        return Err(format!(
            "{} must reference product '{product_id}' with schema 1",
            release_path.display()
        ));
    }
    validate_reference(
        &release.ecosystem.reference,
        "ecosystem reference",
        &release_path,
    )?;
    if release.registry.endpoint.trim().is_empty() {
        return Err(format!(
            "{} has an empty registry endpoint",
            release_path.display()
        ));
    }
    if release.payload.targets.is_empty()
        || release
            .payload
            .targets
            .iter()
            .any(|target| !SUPPORTED_TARGETS.contains(&target.as_str()))
        || has_duplicates(&release.payload.targets)
    {
        return Err(format!(
            "{} has an invalid target list",
            release_path.display()
        ));
    }
    let mut directories = release.payload.directories.clone();
    directories.sort();
    let mut expected_directories = RELEASE_DIRECTORIES
        .iter()
        .map(|directory| (*directory).to_owned())
        .collect::<Vec<_>>();
    expected_directories.sort();
    if directories != expected_directories {
        return Err(format!(
            "{} must declare exactly the standalone release directories",
            release_path.display()
        ));
    }

    let home: HomeDocument = read_toml(home_path, "Vapor home marker")?;
    if home.schema != 1 || home.home.product != product_id {
        return Err(format!(
            "{} must reference product '{product_id}' with schema 1",
            home_path.display(),
        ));
    }

    Ok(StandaloneReleaseInputs {
        product: product_id,
        ecosystem: release.ecosystem.reference,
        registry_endpoint: release.registry.endpoint,
        targets: release.payload.targets,
        directories: release.payload.directories,
    })
}

/// Render the one product-instance receipt carried by a standalone archive.
pub fn render_instance_receipt(
    inputs: &StandaloneReleaseInputs,
    version: &str,
    target: &str,
) -> Result<String, String> {
    if inputs.product != VAPOR_PRODUCT_ID {
        return Err("standalone release inputs do not identify Vapor".to_owned());
    }
    if !version.starts_with("0.5.0-pre-alpha-") || semver::Version::parse(version).is_err() {
        return Err("invalid Vapor standalone release version".to_owned());
    }
    if !inputs.targets.iter().any(|supported| supported == target) {
        return Err(format!("unsupported Vapor standalone target '{target}'"));
    }
    toml::to_string_pretty(&GeneratedInstanceDocument {
        schema: 1,
        instance: GeneratedInstanceReceipt {
            product: &inputs.product,
            version,
            target,
        },
    })
    .map_err(|error| format!("serialize Vapor instance receipt: {error}"))
}

/// Read and validate all four standalone bundle manifest roles from a root.
pub fn read_bundle_manifests(root: &Path) -> Result<StandaloneBundleManifests, String> {
    let inputs = read_release_inputs(root)?;
    let instance = read_instance_receipt(root)?;
    if instance.product != inputs.product {
        return Err(format!(
            "{} references product '{}' instead of '{}'",
            root.join(INSTANCE_FILE_NAME).display(),
            instance.product,
            inputs.product
        ));
    }
    if !inputs.targets.contains(&instance.target) {
        return Err(format!(
            "{} target '{}' is not declared by {}",
            root.join(INSTANCE_FILE_NAME).display(),
            instance.target,
            root.join(RELEASE_FILE_NAME).display()
        ));
    }

    Ok(StandaloneBundleManifests {
        product: inputs.product,
        ecosystem: inputs.ecosystem,
        registry_endpoint: inputs.registry_endpoint,
        targets: inputs.targets,
        directories: inputs.directories,
        version: instance.version,
        target: instance.target,
    })
}

/// Read a generated Vapor instance receipt from a signed release payload.
pub fn read_instance_receipt(root: &Path) -> Result<VaporInstanceReceipt, String> {
    let instance_path = root.join(INSTANCE_FILE_NAME);
    let instance: InstanceDocument = read_toml(&instance_path, "Vapor instance receipt")?;
    if instance.schema != 1 || instance.instance.product != VAPOR_PRODUCT_ID {
        return Err(format!(
            "{} must identify product '{}' with schema 1",
            instance_path.display(),
            VAPOR_PRODUCT_ID
        ));
    }
    if !instance.instance.version.starts_with("0.5.0-pre-alpha-")
        || semver::Version::parse(&instance.instance.version).is_err()
    {
        return Err(format!(
            "{} has an invalid Vapor release version",
            instance_path.display()
        ));
    }
    if !SUPPORTED_TARGETS.contains(&instance.instance.target.as_str()) {
        return Err(format!(
            "{} declares an unsupported runtime target",
            instance_path.display()
        ));
    }
    Ok(VaporInstanceReceipt {
        product: instance.instance.product,
        version: instance.instance.version,
        target: instance.instance.target,
    })
}

/// Parse the release's ecosystem and registry references for local bootstrap.
pub fn read_release_bootstrap(root: &Path) -> Result<(String, String), String> {
    let inputs = read_release_inputs(root)?;
    Ok((inputs.ecosystem, inputs.registry_endpoint))
}

fn read_toml<T: serde::de::DeserializeOwned>(path: &Path, label: &str) -> Result<T, String> {
    let source = fs::read_to_string(path)
        .map_err(|error| format!("failed to read {label} '{}': {error}", path.display()))?;
    toml::from_str(&source)
        .map_err(|error| format!("failed to parse {label} '{}': {error}", path.display()))
}

fn validate_reference(value: &str, label: &str, path: &Path) -> Result<(), String> {
    let Some((organization, name)) = value.split_once('/') else {
        return Err(format!(
            "{} has an invalid {label} '{value}'",
            path.display()
        ));
    };
    if organization.is_empty()
        || name.is_empty()
        || name.contains('/')
        || !organization.chars().all(|character| {
            character.is_ascii_lowercase()
                || character.is_ascii_digit()
                || matches!(character, '-' | '_')
        })
        || !name.chars().all(|character| {
            character.is_ascii_lowercase()
                || character.is_ascii_digit()
                || matches!(character, '-' | '_')
        })
    {
        return Err(format!(
            "{} has an invalid {label} '{value}'",
            path.display()
        ));
    }
    Ok(())
}

fn validate_component(value: &str, label: &str, path: &Path) -> Result<(), String> {
    if value.is_empty()
        || !value.chars().all(|character| {
            character.is_ascii_lowercase()
                || character.is_ascii_digit()
                || matches!(character, '-' | '_')
        })
    {
        return Err(format!(
            "{} has an invalid {label} '{value}'",
            path.display()
        ));
    }
    Ok(())
}

fn has_duplicates(values: &[String]) -> bool {
    values
        .iter()
        .enumerate()
        .any(|(index, value)| values[..index].contains(value))
}
