//! Bounded transport for the current signed Build Cache snapshot.
//!
//! This module does not enable snapshot use by ordinary builds. Callers must
//! explicitly provide trusted signing keys and measured resource ceilings.
//! The production route is fixed; the URL-taking fetch helper is private to
//! this crate so a test fixture can exercise the HTTP contract without adding
//! endpoint configuration to Vapor.

use crate::workspace_build::{
    BuildMode, SnapshotBuildReport, SnapshotRestoreOutcome, SnapshotTargetRestoreOutcome,
    SnapshotTargetRestoreResult,
};
use crate::{discovery::EnvironmentPaths, target::validate_runtime_target};
use reqwest::{
    StatusCode,
    blocking::{Client, Response},
};
use ring::digest;
use std::{
    io::{self, Read},
    time::Duration,
};
use vapor_core::{
    VaporInstallation,
    build_snapshot::{
        self, BuildCachePublicKey, BuildSnapshotError, SnapshotArchiveLimits,
        SnapshotCompatibility, SnapshotIndexLimits,
    },
};

const BUILD_CACHE_CURRENT_PREFIX: &str =
    "https://vapor.ghf-studios.site/api/build-cache/v1/targets";
const BUILD_CACHE_LINUX_TARGET: &str = "x86_64-unknown-linux-gnu";
const BUILD_CACHE_KEY_ID: &str = "vapor-build-cache-2027-01-02";
const BUILD_CACHE_PUBLIC_KEY: [u8; 32] = [
    0x9f, 0xa8, 0x94, 0x4a, 0x0a, 0x53, 0x54, 0x2b, 0x21, 0xe4, 0x97, 0xdf, 0x03, 0xe8, 0xad, 0x87,
    0x6c, 0xfb, 0x5b, 0x20, 0x28, 0x67, 0x73, 0x58, 0xb0, 0xc3, 0xec, 0x7c, 0x37, 0x80, 0x7b, 0x5d,
];
const MAX_COMPRESSED_SNAPSHOT_BYTES: u64 = 12 * 1024 * 1024 * 1024;
const MAX_EXPANDED_SNAPSHOT_BYTES: u64 = 24 * 1024 * 1024 * 1024;
const MAX_SNAPSHOT_INDEX_BYTES: usize = 64 * 1024 * 1024;
const MAX_SNAPSHOT_ENTRIES: u64 = 1_000_000;
const MAX_SNAPSHOT_FILE_BYTES: u64 = 64 * 1024 * 1024 * 1024;
const MAX_SNAPSHOT_PATH_BYTES: usize = 4096;
const MAX_ZSTD_WINDOW_BYTES: u64 = 128 * 1024;
const SNAPSHOT_REQUEST_TIMEOUT: Duration = Duration::from_secs(600);
const MAX_SIGNED_MANIFEST_BYTES: usize = 64 * 1024;
const MAX_SIGNATURE_RESPONSE_BYTES: usize = 256;
const MAX_CURRENT_READ_ATTEMPTS: usize = 2;
const ETAG_HEADER: &str = "ETag";
const IF_MATCH_HEADER: &str = "If-Match";

/// Resource ceilings that must be based on measurements for the supported
/// baseline. This type deliberately has no defaults.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CurrentSnapshotLimits {
    /// Maximum duration of each HTTP request, including archive streaming.
    pub request_timeout: Duration,
    /// Maximum compressed response accepted from the endpoint.
    pub max_archive_bytes: u64,
    /// Maximum decoded Cargo index size and entry/path ceilings.
    pub index: SnapshotIndexLimits,
    /// Maximum expanded archive and zstd window sizes.
    pub archive: SnapshotArchiveLimits,
}

/// Attempt the production-pinned Linux snapshot restore before one managed
/// build. The key and resource ceilings are tied to the measured Ubuntu 22.04
/// baseline; other targets continue with the normal managed build path.
#[allow(clippy::too_many_arguments)]
pub fn run_selected_with_production_current_snapshot_restore(
    paths: &EnvironmentPaths,
    mode: BuildMode,
    selection: &vapor_client_domain::WorkspaceProjectSelection,
    runtime_targets: &[String],
    report_progress: impl FnMut(usize, usize, &str),
    is_cancelled: impl FnMut() -> bool,
    report_output: impl FnMut(
        vapor_core::OperationOutputStream,
        &str,
        Option<vapor_core::StructuredDiagnostic>,
        Option<String>,
    ),
) -> Result<SnapshotBuildReport, String> {
    let trusted_keys = [BuildCachePublicKey {
        key_id: BUILD_CACHE_KEY_ID.to_owned(),
        public_key: BUILD_CACHE_PUBLIC_KEY,
    }];
    let limits = CurrentSnapshotLimits {
        request_timeout: SNAPSHOT_REQUEST_TIMEOUT,
        max_archive_bytes: MAX_COMPRESSED_SNAPSHOT_BYTES,
        index: SnapshotIndexLimits {
            max_index_bytes: MAX_SNAPSHOT_INDEX_BYTES,
            max_entry_count: MAX_SNAPSHOT_ENTRIES,
            max_total_file_bytes: MAX_SNAPSHOT_FILE_BYTES,
            max_path_bytes: MAX_SNAPSHOT_PATH_BYTES,
        },
        archive: SnapshotArchiveLimits {
            max_decompressed_bytes: MAX_EXPANDED_SNAPSHOT_BYTES,
            max_zstd_window_bytes: MAX_ZSTD_WINDOW_BYTES,
        },
    };
    run_selected_with_current_snapshot_restore(
        paths,
        mode,
        selection,
        runtime_targets,
        &trusted_keys,
        &limits,
        report_progress,
        is_cancelled,
        report_output,
    )
}

/// Attempt current-snapshot restoration and then perform exactly one Vapor-
/// managed workspace operation through the shared composition seam.
///
/// This is an explicit bootstrap/build API; existing ordinary build paths do
/// not call it or poll the Build Cache. Trust keys and resource limits remain
/// call-site inputs until measured production values are approved.
#[allow(clippy::too_many_arguments)]
pub fn run_selected_with_current_snapshot_restore(
    paths: &EnvironmentPaths,
    mode: BuildMode,
    selection: &vapor_client_domain::WorkspaceProjectSelection,
    runtime_targets: &[String],
    trusted_keys: &[BuildCachePublicKey],
    limits: &CurrentSnapshotLimits,
    report_progress: impl FnMut(usize, usize, &str),
    is_cancelled: impl FnMut() -> bool,
    report_output: impl FnMut(
        vapor_core::OperationOutputStream,
        &str,
        Option<vapor_core::StructuredDiagnostic>,
        Option<String>,
    ),
) -> Result<SnapshotBuildReport, String> {
    crate::workspace_build::run_selected_with_snapshot_restore(
        paths,
        mode,
        selection,
        runtime_targets,
        report_progress,
        is_cancelled,
        report_output,
        |paths, targets, is_cancelled| {
            let mut outcomes = Vec::with_capacity(targets.len());
            for target in targets {
                if is_cancelled() {
                    break;
                }
                outcomes.push(SnapshotTargetRestoreOutcome {
                    target: target.clone(),
                    result: restore_registered_current_snapshot(
                        paths,
                        target,
                        trusted_keys,
                        limits,
                        is_cancelled,
                    ),
                });
            }
            SnapshotRestoreOutcome::Targets(outcomes)
        },
    )
}

impl CurrentSnapshotLimits {
    fn validate(&self) -> Result<(), String> {
        let hard_limit = build_snapshot::MAX_BUILD_SNAPSHOT_ARCHIVE_BYTES;
        if self.max_archive_bytes == 0 || self.max_archive_bytes > hard_limit {
            return Err(format!(
                "compressed snapshot ceiling must be between 1 byte and {hard_limit} bytes"
            ));
        }
        if self.request_timeout.is_zero() {
            return Err("Build Cache request timeout must be nonzero".to_owned());
        }
        if self.archive.max_decompressed_bytes == 0 || self.archive.max_zstd_window_bytes == 0 {
            return Err("snapshot decompression ceilings must be nonzero".to_owned());
        }
        if self.index.max_index_bytes == 0
            || self.index.max_entry_count == 0
            || self.index.max_total_file_bytes == 0
            || self.index.max_path_bytes == 0
        {
            return Err("snapshot index ceilings must be nonzero".to_owned());
        }
        Ok(())
    }
}

/// Attempt a signed current-snapshot restore for one registered target.
///
/// The current product version is read from Vapor's active immutable release
/// pointer. Compatibility headers come from Core's registered source,
/// toolchain, recipe, and host identity. Only a 404 is reported as unavailable;
/// a stale-identity 426 is incompatible, while all other transport failures
/// are rejected. The Core restore primitive remains the authority for
/// signature re-verification, archive integrity, extraction, and activation.
fn restore_registered_current_snapshot(
    paths: &EnvironmentPaths,
    target: &str,
    trusted_keys: &[BuildCachePublicKey],
    limits: &CurrentSnapshotLimits,
    is_cancelled: &mut dyn FnMut() -> bool,
) -> SnapshotTargetRestoreResult {
    let rejected = |reason: String| SnapshotTargetRestoreResult::Rejected { reason };
    if is_cancelled() {
        return rejected("snapshot restore was cancelled".to_owned());
    }
    if let Err(error) = limits.validate() {
        return rejected(error);
    }
    if let Err(error) = validate_runtime_target(target) {
        return rejected(error);
    }
    if target != BUILD_CACHE_LINUX_TARGET {
        return SnapshotTargetRestoreResult::Unavailable {
            reason: "no measured Build Cache snapshot is published for this target".to_owned(),
        };
    }
    let installation =
        match VaporInstallation::from_explicit_root(paths.installation().root().to_path_buf()) {
            Ok(installation) => installation,
            Err(error) => {
                return rejected(format!("could not resolve registered Vapor home: {error}"));
            }
        };
    let compatibility =
        match build_snapshot::resolve_registered_snapshot_compatibility(&installation, target) {
            Ok(compatibility) => compatibility,
            Err(error) => return rejected(error.to_string()),
        };
    let product = match vapor_product_layout::StandaloneProductLayout::discover() {
        Some(product) => product,
        None => {
            return rejected("could not resolve canonical Vapor root release layout".to_owned());
        }
    };
    let client_version = match product.active_version() {
        Ok(Some(version)) => version,
        Ok(None) => {
            return SnapshotTargetRestoreResult::Unavailable {
                reason: "no active standalone Vapor release is recorded".to_owned(),
            };
        }
        Err(error) => return rejected(format!("could not read the active Vapor release: {error}")),
    };

    let mut candidate = match fetch_and_verify_candidate_cancellable(
        BUILD_CACHE_CURRENT_PREFIX,
        target,
        &client_version,
        &compatibility,
        trusted_keys,
        limits.max_archive_bytes,
        limits.request_timeout,
        is_cancelled,
    ) {
        Ok(candidate) => candidate,
        Err(outcome) => return outcome,
    };

    for attempt in 0..MAX_CURRENT_READ_ATTEMPTS {
        let restored = build_snapshot::restore_registered_snapshot_from_signed_archive(
            &installation,
            target,
            &candidate.manifest,
            &candidate.signature,
            trusted_keys,
            CancellableReader::new(
                candidate
                    .archive
                    .take(limits.max_archive_bytes.saturating_add(1)),
                &mut *is_cancelled,
            ),
            &limits.index,
            limits.archive.clone(),
        );
        match restored {
            Ok(_) => return SnapshotTargetRestoreResult::Restored,
            Err(
                BuildSnapshotError::ArchiveDigest { .. } | BuildSnapshotError::ArchiveSize { .. },
            ) if attempt + 1 < MAX_CURRENT_READ_ATTEMPTS => {
                if is_cancelled() {
                    return rejected("snapshot restore was cancelled".to_owned());
                }
                let refreshed = match fetch_and_verify_candidate_cancellable(
                    BUILD_CACHE_CURRENT_PREFIX,
                    target,
                    &client_version,
                    &compatibility,
                    trusted_keys,
                    limits.max_archive_bytes,
                    limits.request_timeout,
                    is_cancelled,
                ) {
                    Ok(candidate) => candidate,
                    Err(outcome) => return outcome,
                };
                candidate = refreshed;
            }
            Err(BuildSnapshotError::Incompatible { .. }) => {
                return SnapshotTargetRestoreResult::Incompatible {
                    reason: "signed snapshot identity does not match the registered workspace and toolchain".to_owned(),
                };
            }
            Err(error) => return rejected(error.to_string()),
        }
    }
    rejected("snapshot archive did not match its signed manifest after a bounded retry".to_owned())
}

struct CurrentCandidate {
    manifest: Vec<u8>,
    signature: String,
    archive: Response,
}

#[cfg(test)]
fn fetch_and_verify_candidate(
    base_url: &str,
    target: &str,
    client_version: &str,
    compatibility: &SnapshotCompatibility,
    trusted_keys: &[BuildCachePublicKey],
    max_archive_bytes: u64,
    request_timeout: Duration,
) -> Result<CurrentCandidate, SnapshotTargetRestoreResult> {
    fetch_and_verify_candidate_cancellable(
        base_url,
        target,
        client_version,
        compatibility,
        trusted_keys,
        max_archive_bytes,
        request_timeout,
        &mut || false,
    )
}

fn fetch_and_verify_candidate_cancellable(
    base_url: &str,
    target: &str,
    client_version: &str,
    compatibility: &SnapshotCompatibility,
    trusted_keys: &[BuildCachePublicKey],
    max_archive_bytes: u64,
    request_timeout: Duration,
    is_cancelled: &mut dyn FnMut() -> bool,
) -> Result<CurrentCandidate, SnapshotTargetRestoreResult> {
    for attempt in 0..MAX_CURRENT_READ_ATTEMPTS {
        match fetch_candidate_once_cancellable(
            base_url,
            target,
            client_version,
            compatibility,
            trusted_keys,
            max_archive_bytes,
            request_timeout,
            is_cancelled,
        ) {
            Ok(candidate) => return Ok(candidate),
            Err(CandidateFetchError::GenerationChanged(_reason))
                if attempt + 1 < MAX_CURRENT_READ_ATTEMPTS =>
            {
                if is_cancelled() {
                    return Err(SnapshotTargetRestoreResult::Rejected {
                        reason: "snapshot restore was cancelled".to_owned(),
                    });
                }
            }
            Err(CandidateFetchError::GenerationChanged(reason)) => {
                return Err(SnapshotTargetRestoreResult::Rejected {
                    reason: format!(
                        "current snapshot changed during both bounded read attempts: {reason}"
                    ),
                });
            }
            Err(CandidateFetchError::Final(outcome)) => return Err(outcome),
        }
    }
    unreachable!("bounded snapshot read loop always returns")
}

enum CandidateFetchError {
    GenerationChanged(String),
    Final(SnapshotTargetRestoreResult),
}

fn fetch_candidate_once_cancellable(
    base_url: &str,
    target: &str,
    client_version: &str,
    compatibility: &SnapshotCompatibility,
    trusted_keys: &[BuildCachePublicKey],
    max_archive_bytes: u64,
    request_timeout: Duration,
    is_cancelled: &mut dyn FnMut() -> bool,
) -> Result<CurrentCandidate, CandidateFetchError> {
    let rejected = |reason: String| SnapshotTargetRestoreResult::Rejected { reason };
    let client = Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(request_timeout.min(Duration::from_secs(15)))
        .timeout(request_timeout)
        .build()
        .map_err(|error| {
            CandidateFetchError::Final(rejected(format!(
                "could not create Build Cache HTTP client: {error}"
            )))
        })?;
    let target_url = format!("{}/{target}/current", base_url.trim_end_matches('/'));
    let request = |name: &str, generation: Option<&str>| {
        let request = client
            .get(format!("{target_url}/{name}"))
            .header("X-Vapor-Client-Version", client_version)
            .header("X-Vapor-Lock-SHA256", &compatibility.vapor_lock_sha256)
            .header(
                "X-Vapor-Toolchain-Lock-SHA256",
                &compatibility.toolchain_lock_sha256,
            );
        if let Some(generation) = generation {
            request.header(IF_MATCH_HEADER, generation)
        } else {
            request
        }
    };

    if is_cancelled() {
        return Err(CandidateFetchError::Final(rejected(
            "snapshot restore was cancelled".to_owned(),
        )));
    }
    let manifest_response = match request("manifest.json", None).send() {
        Ok(response) => response,
        Err(error) => {
            return Err(CandidateFetchError::Final(rejected(format!(
                "snapshot manifest request failed: {error}"
            ))));
        }
    };
    if is_cancelled() {
        return Err(CandidateFetchError::Final(rejected(
            "snapshot restore was cancelled".to_owned(),
        )));
    }
    if manifest_response.status() == StatusCode::PRECONDITION_FAILED {
        return Err(CandidateFetchError::GenerationChanged(
            "manifest generation was unavailable".to_owned(),
        ));
    }
    match classify_status(manifest_response.status(), "current snapshot manifest") {
        Ok(()) => {}
        Err(outcome) => return Err(CandidateFetchError::Final(outcome)),
    }
    let generation = manifest_response
        .headers()
        .get(ETAG_HEADER)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned)
        .filter(|value| valid_snapshot_etag(value))
        .ok_or_else(|| {
            CandidateFetchError::Final(rejected(
                "Build Cache manifest omitted its valid generation ETag".to_owned(),
            ))
        })?;
    let manifest =
        read_bounded_cancellable(manifest_response, MAX_SIGNED_MANIFEST_BYTES, is_cancelled)
            .map_err(|error| {
                CandidateFetchError::Final(rejected(format!(
                    "could not read signed snapshot manifest: {error}"
                )))
            })?;
    if !snapshot_etag_matches_manifest(&generation, &manifest) {
        return Err(CandidateFetchError::GenerationChanged(
            "manifest ETag did not match the exact manifest bytes".to_owned(),
        ));
    }

    if is_cancelled() {
        return Err(CandidateFetchError::Final(rejected(
            "snapshot restore was cancelled".to_owned(),
        )));
    }
    let signature_response = match request("manifest.json.sig", Some(&generation)).send() {
        Ok(response) => response,
        Err(error) => {
            return Err(CandidateFetchError::Final(rejected(format!(
                "snapshot signature request failed: {error}"
            ))));
        }
    };
    if is_cancelled() {
        return Err(CandidateFetchError::Final(rejected(
            "snapshot restore was cancelled".to_owned(),
        )));
    }
    if signature_response.status() == StatusCode::PRECONDITION_FAILED
        || signature_response.status() == StatusCode::NOT_FOUND
    {
        return Err(CandidateFetchError::GenerationChanged(
            "signature generation changed after manifest read".to_owned(),
        ));
    }
    match classify_status(signature_response.status(), "current snapshot signature") {
        Ok(()) => {}
        Err(outcome) => return Err(CandidateFetchError::Final(outcome)),
    }
    if signature_response
        .headers()
        .get(ETAG_HEADER)
        .and_then(|value| value.to_str().ok())
        != Some(generation.as_str())
    {
        return Err(CandidateFetchError::GenerationChanged(
            "signature response ETag differed from the manifest generation".to_owned(),
        ));
    }
    let signature_bytes = read_bounded_cancellable(
        signature_response,
        MAX_SIGNATURE_RESPONSE_BYTES,
        is_cancelled,
    )
    .map_err(|error| {
        CandidateFetchError::GenerationChanged(format!(
            "could not read snapshot signature consistently: {error}"
        ))
    })?;
    let signature = std::str::from_utf8(&signature_bytes)
        .map_err(|error| {
            CandidateFetchError::GenerationChanged(format!(
                "snapshot signature was not valid UTF-8: {error}"
            ))
        })?
        .trim()
        .to_owned();

    // Authenticate and compare identity before requesting a potentially large
    // archive. Core repeats this validation at the activation boundary.
    let verified =
        match build_snapshot::verify_manifest(&manifest, &signature, trusted_keys, compatibility) {
            Ok(verified) => verified,
            Err(BuildSnapshotError::Signature | BuildSnapshotError::SignatureEncoding) => {
                return Err(CandidateFetchError::GenerationChanged(
                    "manifest and signature did not verify as one current generation".to_owned(),
                ));
            }
            Err(error) => return Err(CandidateFetchError::Final(classify_core_error(error))),
        };
    if verified.manifest().archive_size > max_archive_bytes {
        return Err(CandidateFetchError::Final(rejected(format!(
            "signed snapshot archive size {} exceeds configured ceiling {max_archive_bytes}",
            verified.manifest().archive_size
        ))));
    }

    if is_cancelled() {
        return Err(CandidateFetchError::Final(rejected(
            "snapshot restore was cancelled".to_owned(),
        )));
    }
    let archive = match request("snapshot.tar.zst", Some(&generation)).send() {
        Ok(response) => response,
        Err(error) => {
            return Err(CandidateFetchError::Final(rejected(format!(
                "snapshot archive request failed: {error}"
            ))));
        }
    };
    if archive.status() == StatusCode::PRECONDITION_FAILED
        || archive.status() == StatusCode::NOT_FOUND
    {
        return Err(CandidateFetchError::GenerationChanged(
            "archive generation changed after manifest read".to_owned(),
        ));
    }
    match classify_status(archive.status(), "current snapshot archive") {
        Ok(()) => {}
        Err(outcome) => return Err(CandidateFetchError::Final(outcome)),
    }
    if archive
        .headers()
        .get(ETAG_HEADER)
        .and_then(|value| value.to_str().ok())
        != Some(generation.as_str())
    {
        return Err(CandidateFetchError::GenerationChanged(
            "archive response ETag differed from the manifest generation".to_owned(),
        ));
    }
    if is_cancelled() {
        return Err(CandidateFetchError::Final(rejected(
            "snapshot restore was cancelled".to_owned(),
        )));
    }
    if archive
        .content_length()
        .is_some_and(|size| size != verified.manifest().archive_size)
    {
        return Err(CandidateFetchError::GenerationChanged(
            "archive Content-Length differed from the signed generation size".to_owned(),
        ));
    }
    if verified.manifest().archive_size > max_archive_bytes {
        return Err(CandidateFetchError::Final(rejected(format!(
            "signed snapshot archive exceeds configured ceiling {max_archive_bytes}"
        ))));
    }
    Ok(CurrentCandidate {
        manifest,
        signature,
        archive,
    })
}

fn classify_status(status: StatusCode, resource: &str) -> Result<(), SnapshotTargetRestoreResult> {
    match status {
        StatusCode::OK => Ok(()),
        StatusCode::NOT_FOUND => Err(SnapshotTargetRestoreResult::Unavailable {
            reason: format!("no current {resource} is published"),
        }),
        status if status.as_u16() == 426 => Err(SnapshotTargetRestoreResult::Incompatible {
            reason: format!("Build Cache rejected the current identity for {resource}"),
        }),
        status => Err(SnapshotTargetRestoreResult::Rejected {
            reason: format!("Build Cache returned HTTP {status} for {resource}"),
        }),
    }
}

fn valid_snapshot_etag(value: &str) -> bool {
    let Some(digest) = value
        .strip_prefix('"')
        .and_then(|value| value.strip_suffix('"'))
    else {
        return false;
    };
    digest.len() == 64
        && digest
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn snapshot_etag_matches_manifest(value: &str, manifest: &[u8]) -> bool {
    let digest = sha256_hex(manifest);
    value == format!("\"{digest}\"")
}

fn sha256_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let digest = digest::digest(&digest::SHA256, bytes);
    let mut encoded = String::with_capacity(digest.as_ref().len() * 2);
    for byte in digest.as_ref() {
        encoded.push(HEX[(byte >> 4) as usize] as char);
        encoded.push(HEX[(byte & 0x0f) as usize] as char);
    }
    encoded
}

fn classify_core_error(error: BuildSnapshotError) -> SnapshotTargetRestoreResult {
    match error {
        BuildSnapshotError::Incompatible { .. } => SnapshotTargetRestoreResult::Incompatible {
            reason:
                "signed snapshot identity does not match the registered workspace and toolchain"
                    .to_owned(),
        },
        error => SnapshotTargetRestoreResult::Rejected {
            reason: error.to_string(),
        },
    }
}

fn read_bounded_cancellable(
    mut response: Response,
    maximum: usize,
    is_cancelled: &mut dyn FnMut() -> bool,
) -> io::Result<Vec<u8>> {
    if response
        .content_length()
        .is_some_and(|size| size > maximum as u64)
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "response exceeds configured size ceiling",
        ));
    }
    let mut bytes =
        Vec::with_capacity(response.content_length().unwrap_or(0).min(maximum as u64) as usize);
    CancellableReader::new(&mut response, is_cancelled)
        .take(maximum as u64 + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() > maximum {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "response exceeds configured size ceiling",
        ));
    }
    Ok(bytes)
}

struct CancellableReader<R, C> {
    reader: R,
    is_cancelled: C,
}

impl<R, C> CancellableReader<R, C> {
    fn new(reader: R, is_cancelled: C) -> Self {
        Self {
            reader,
            is_cancelled,
        }
    }
}

impl<R: Read, C: FnMut() -> bool> Read for CancellableReader<R, C> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        if (self.is_cancelled)() {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "snapshot restore was cancelled",
            ));
        }
        self.reader.read(buffer)
    }
}

#[cfg(test)]
mod tests {
    use super::{
        CancellableReader, classify_status, fetch_and_verify_candidate,
        snapshot_etag_matches_manifest,
    };
    use crate::workspace_build::{
        SnapshotRestoreOutcome, SnapshotTargetRestoreOutcome, SnapshotTargetRestoreResult,
    };
    use ring::{
        digest,
        signature::{self, KeyPair},
    };
    use std::{
        io::{Read, Write},
        net::{TcpListener, TcpStream},
        thread,
        time::Duration,
    };
    use vapor_core::build_snapshot::{
        BuildCachePublicKey, BuildSnapshotManifest, SnapshotCompatibility,
    };

    fn compatibility() -> SnapshotCompatibility {
        SnapshotCompatibility {
            vapor_lock_sha256: "1".repeat(64),
            toolchain_lock_sha256: "2".repeat(64),
            build_host_triple: "x86_64-unknown-linux-gnu".to_owned(),
            target_triple: "x86_64-unknown-linux-gnu".to_owned(),
            build_recipe_sha256: "3".repeat(64),
            builder_environment_digest: "4".repeat(64),
        }
    }

    #[test]
    fn generation_etag_is_bound_to_exact_manifest_bytes() {
        let (manifest, _, _, _) = signed_manifest();
        let matching = format!(
            "\"{}\"",
            hex(digest::digest(&digest::SHA256, &manifest).as_ref())
        );
        assert!(snapshot_etag_matches_manifest(&matching, &manifest));

        let stale = format!("\"{}\"", "0".repeat(64));
        assert!(!snapshot_etag_matches_manifest(&stale, &manifest));
    }

    fn signed_manifest() -> (Vec<u8>, String, Vec<BuildCachePublicKey>, Vec<u8>) {
        let seed = [7_u8; 32];
        let key_pair =
            signature::Ed25519KeyPair::from_seed_unchecked(&seed).expect("fixture Ed25519 seed");
        let archive = b"fixture archive".to_vec();
        let archive_hash = digest::digest(&digest::SHA256, &archive);
        let manifest = BuildSnapshotManifest {
            schema_version: 2,
            key_id: "fixture-key".to_owned(),
            vapor_version: "0.5.0-pre-alpha-0.1.1".to_owned(),
            vapor_lock_sha256: "1".repeat(64),
            toolchain_lock_sha256: "2".repeat(64),
            build_host_triple: "x86_64-unknown-linux-gnu".to_owned(),
            target_triple: "x86_64-unknown-linux-gnu".to_owned(),
            build_recipe_sha256: "3".repeat(64),
            builder_environment_digest: "4".repeat(64),
            source_manifest_sha256: "5".repeat(64),
            archive_sha256: hex(archive_hash.as_ref()),
            archive_size: archive.len() as u64,
            created_at_utc: "2026-11-30T00:00:00Z".to_owned(),
        };
        let bytes = serde_json::to_vec(&manifest).expect("serialize fixture manifest");
        let signature = hex(key_pair.sign(&bytes).as_ref());
        let public_key: [u8; 32] = key_pair
            .public_key()
            .as_ref()
            .try_into()
            .expect("Ed25519 public key size");
        (
            bytes,
            signature,
            vec![BuildCachePublicKey {
                key_id: "fixture-key".to_owned(),
                public_key,
            }],
            archive,
        )
    }

    fn hex(bytes: &[u8]) -> String {
        const DIGITS: &[u8; 16] = b"0123456789abcdef";
        let mut text = String::with_capacity(bytes.len() * 2);
        for byte in bytes {
            text.push(DIGITS[(byte >> 4) as usize] as char);
            text.push(DIGITS[(byte & 0xf) as usize] as char);
        }
        text
    }

    fn fixture_server(responses: Vec<(u16, Vec<u8>)>) -> (String, thread::JoinHandle<Vec<String>>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("fixture listener");
        let address = listener.local_addr().expect("fixture address");
        let etag = format!(
            "\"{}\"",
            hex(digest::digest(&digest::SHA256, &responses[0].1).as_ref())
        );
        let thread = thread::spawn(move || {
            let mut requests = Vec::new();
            for (status, body) in responses {
                let (mut stream, _) = listener.accept().expect("fixture request");
                let request = read_request(&mut stream);
                requests.push(request);
                write_response(&mut stream, status, &body, &etag);
            }
            requests
        });
        (format!("http://{address}"), thread)
    }

    fn read_request(stream: &mut TcpStream) -> String {
        stream
            .set_read_timeout(Some(std::time::Duration::from_secs(5)))
            .unwrap();
        let mut request = Vec::new();
        let mut byte = [0_u8; 1];
        while !request.ends_with(b"\r\n\r\n") {
            stream.read_exact(&mut byte).expect("request headers");
            request.push(byte[0]);
        }
        String::from_utf8(request).expect("HTTP fixture request is ASCII")
    }

    fn write_response(stream: &mut TcpStream, status: u16, body: &[u8], etag: &str) {
        let reason = match status {
            200 => "OK",
            404 => "Not Found",
            412 => "Precondition Failed",
            426 => "Upgrade Required",
            _ => "Fixture Error",
        };
        write!(
            stream,
            "HTTP/1.1 {status} {reason}\r\nContent-Length: {}\r\nETag: {etag}\r\nConnection: close\r\n\r\n",
            body.len(),
        )
        .expect("fixture response headers");
        stream.write_all(body).expect("fixture response body");
    }

    #[test]
    fn current_route_sends_identity_headers_and_authenticates_before_archive_fetch() {
        let (manifest, signature, keys, archive) = signed_manifest();
        let responses = vec![
            (200, manifest),
            (200, format!("{signature}\n").into_bytes()),
            (200, archive.clone()),
        ];
        let (base, server) = fixture_server(responses);
        let candidate = fetch_and_verify_candidate(
            &base,
            "x86_64-unknown-linux-gnu",
            "0.5.0-pre-alpha-0.1.1",
            &compatibility(),
            &keys,
            1024,
            Duration::from_secs(5),
        )
        .expect("trusted compatible fixture candidate");
        let mut received = Vec::new();
        candidate
            .archive
            .take(1025)
            .read_to_end(&mut received)
            .unwrap();
        assert_eq!(received, archive);

        let requests = server.join().expect("fixture server completes");
        assert_eq!(requests.len(), 3);
        assert!(requests[0].starts_with("GET /x86_64-unknown-linux-gnu/current/manifest.json "));
        assert!(
            requests[1].starts_with("GET /x86_64-unknown-linux-gnu/current/manifest.json.sig ")
        );
        assert!(requests[2].starts_with("GET /x86_64-unknown-linux-gnu/current/snapshot.tar.zst "));
        let generation = format!(
            "\"{}\"",
            hex(digest::digest(&digest::SHA256, &candidate.manifest).as_ref())
        );
        for (index, request) in requests.into_iter().enumerate() {
            let normalized = request.to_ascii_lowercase();
            assert!(normalized.contains("x-vapor-client-version: 0.5.0-pre-alpha-0.1.1\r\n"));
            assert!(normalized.contains(&format!("x-vapor-lock-sha256: {}\r\n", "1".repeat(64))));
            assert!(normalized.contains(&format!(
                "x-vapor-toolchain-lock-sha256: {}\r\n",
                "2".repeat(64)
            )));
            if index > 0 {
                assert!(normalized.contains(&format!("if-match: {generation}\r\n")));
            }
        }
    }

    #[test]
    fn generation_change_restarts_the_complete_current_read_sequence() {
        let (manifest, signature, keys, archive) = signed_manifest();
        let responses = vec![
            (200, manifest.clone()),
            (412, Vec::new()),
            (200, manifest),
            (200, format!("{signature}\n").into_bytes()),
            (200, archive.clone()),
        ];
        let (base, server) = fixture_server(responses);
        let candidate = fetch_and_verify_candidate(
            &base,
            "x86_64-unknown-linux-gnu",
            "0.5.0-pre-alpha-0.1.1",
            &compatibility(),
            &keys,
            1024,
            Duration::from_secs(5),
        )
        .expect("a changed publication is retried from the manifest");
        let mut received = Vec::new();
        candidate
            .archive
            .take(1025)
            .read_to_end(&mut received)
            .unwrap();
        assert_eq!(received, archive);
        let requests = server.join().expect("fixture server completes");
        assert_eq!(requests.len(), 5);
        assert!(requests[0].starts_with("GET /x86_64-unknown-linux-gnu/current/manifest.json "));
        assert!(
            requests[1].starts_with("GET /x86_64-unknown-linux-gnu/current/manifest.json.sig ")
        );
        assert!(requests[2].starts_with("GET /x86_64-unknown-linux-gnu/current/manifest.json "));
        assert!(
            requests[3].starts_with("GET /x86_64-unknown-linux-gnu/current/manifest.json.sig ")
        );
        assert!(requests[4].starts_with("GET /x86_64-unknown-linux-gnu/current/snapshot.tar.zst "));
    }

    #[test]
    fn invalid_signature_is_rejected_before_archive_request_and_composes_before_one_build() {
        let (manifest, _, keys, _) = signed_manifest();
        let (base, server) = fixture_server(vec![(200, manifest), (200, b"00".to_vec())]);
        let calls = std::cell::RefCell::new(Vec::new());
        let mut cancelled = || false;
        let (snapshot, build) = crate::workspace_build::restore_then_run_build(
            &mut cancelled,
            |_| {
                calls.borrow_mut().push("signed-restore-attempt");
                let result = fetch_and_verify_candidate(
                    &base,
                    "x86_64-unknown-linux-gnu",
                    "0.5.0-pre-alpha-0.1.1",
                    &compatibility(),
                    &keys,
                    1024,
                    Duration::from_secs(5),
                )
                .err()
                .expect("invalid fixture signature must be rejected");
                SnapshotRestoreOutcome::Targets(vec![SnapshotTargetRestoreOutcome {
                    target: "x86_64-unknown-linux-gnu".to_owned(),
                    result,
                }])
            },
            |_| {
                calls.borrow_mut().push("vapor-managed-build");
                Ok::<_, String>("build completed")
            },
        )
        .expect("rejected optional candidate falls back to one managed build");
        assert_eq!(
            *calls.borrow(),
            vec!["signed-restore-attempt", "vapor-managed-build"]
        );
        assert_eq!(build, "build completed");
        assert!(matches!(
            snapshot,
            SnapshotRestoreOutcome::Targets(ref outcomes)
                if matches!(outcomes[0].result, SnapshotTargetRestoreResult::Rejected { .. })
        ));
        assert_eq!(server.join().expect("fixture server completes").len(), 2);
    }

    #[test]
    fn signed_archive_over_the_explicit_ceiling_is_rejected_before_download() {
        let (manifest, signature, keys, _) = signed_manifest();
        let (base, server) = fixture_server(vec![(200, manifest), (200, signature.into_bytes())]);
        let outcome = fetch_and_verify_candidate(
            &base,
            "x86_64-unknown-linux-gnu",
            "0.5.0-pre-alpha-0.1.1",
            &compatibility(),
            &keys,
            4,
            Duration::from_secs(5),
        )
        .err()
        .expect("signed length exceeds explicit fixture ceiling");
        assert!(matches!(
            outcome,
            SnapshotTargetRestoreResult::Rejected { .. }
        ));
        assert_eq!(server.join().expect("fixture server completes").len(), 2);
    }

    #[test]
    fn only_missing_and_stale_identity_are_non_rejected_http_outcomes() {
        assert!(matches!(
            classify_status(reqwest::StatusCode::NOT_FOUND, "snapshot"),
            Err(SnapshotTargetRestoreResult::Unavailable { .. })
        ));
        assert!(matches!(
            classify_status(reqwest::StatusCode::from_u16(426).unwrap(), "snapshot"),
            Err(SnapshotTargetRestoreResult::Incompatible { .. })
        ));
        assert!(matches!(
            classify_status(reqwest::StatusCode::INTERNAL_SERVER_ERROR, "snapshot"),
            Err(SnapshotTargetRestoreResult::Rejected { .. })
        ));
    }

    #[test]
    fn cancellation_stops_the_next_snapshot_body_read() {
        let mut reader = CancellableReader::new(std::io::Cursor::new(b"snapshot"), || true);
        let mut byte = [0_u8; 1];
        let error = reader
            .read(&mut byte)
            .expect_err("cancelled read must stop");
        assert_eq!(error.kind(), std::io::ErrorKind::Interrupted);
    }

    #[test]
    fn unavailable_incompatible_and_rejected_candidates_each_fall_back_once() {
        for (status, expected) in [
            (404, "unavailable"),
            (426, "incompatible"),
            (503, "rejected"),
        ] {
            let (base, server) = fixture_server(vec![(status, Vec::new())]);
            let calls = std::cell::RefCell::new(Vec::new());
            let mut cancelled = || false;
            let (snapshot, build) = crate::workspace_build::restore_then_run_build(
                &mut cancelled,
                |_| {
                    calls.borrow_mut().push("restore");
                    let (_, _, keys, _) = signed_manifest();
                    let result = fetch_and_verify_candidate(
                        &base,
                        "x86_64-unknown-linux-gnu",
                        "0.5.0-pre-alpha-0.1.1",
                        &compatibility(),
                        &keys,
                        1024,
                        Duration::from_secs(5),
                    )
                    .err()
                    .expect("fixture response is a non-success status");
                    SnapshotRestoreOutcome::Targets(vec![SnapshotTargetRestoreOutcome {
                        target: "x86_64-unknown-linux-gnu".to_owned(),
                        result,
                    }])
                },
                |_| {
                    calls.borrow_mut().push("managed-build");
                    Ok::<_, String>("built")
                },
            )
            .expect("optional snapshot failure must not block build");
            assert_eq!(*calls.borrow(), vec!["restore", "managed-build"]);
            assert_eq!(build, "built");
            let result = match snapshot {
                SnapshotRestoreOutcome::Targets(outcomes) => {
                    outcomes
                        .into_iter()
                        .next()
                        .expect("one target outcome")
                        .result
                }
                SnapshotRestoreOutcome::NotApplicable => panic!("target build attempted restore"),
            };
            assert!(match (expected, result) {
                ("unavailable", SnapshotTargetRestoreResult::Unavailable { .. })
                | ("incompatible", SnapshotTargetRestoreResult::Incompatible { .. })
                | ("rejected", SnapshotTargetRestoreResult::Rejected { .. }) => true,
                _ => false,
            });
            assert_eq!(server.join().expect("fixture server completes").len(), 1);
        }
    }
}
