//! Capture compiler link inputs for the exact Git ELF images staged by Vapor.

use super::{GitNativeBuildError, io_error, sha256_bytes};
use serde::Serialize;
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
};

#[derive(Debug, Clone, Serialize)]
pub(super) struct LinkEvidence {
    pub(super) binary_sha256: String,
    pub(super) invocation_sha256: String,
    pub(super) requested_static_libraries: Vec<String>,
    pub(super) unresolved_explicit_search_libraries: Vec<String>,
    pub(super) resolved_static_archives: Vec<ResolvedStaticArchive>,
    pub(super) archive_search_paths: Vec<String>,
    pub(super) link_flags: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub(super) struct ResolvedStaticArchive {
    pub(super) selector: String,
    pub(super) path: String,
    pub(super) bytes: u64,
    pub(super) sha256: String,
}

pub(super) fn collect_link_evidence(
    source_root: &Path,
    install_root: &Path,
) -> Result<Vec<LinkEvidence>, GitNativeBuildError> {
    let mut payload_hashes = BTreeSet::new();
    collect_elf_hashes(install_root, &mut payload_hashes)?;
    let mut evidence = BTreeMap::<String, LinkEvidence>::new();
    collect_invocations(source_root, &payload_hashes, &mut evidence)?;

    let missing = payload_hashes
        .iter()
        .filter(|digest| !evidence.contains_key(*digest))
        .cloned()
        .collect::<Vec<_>>();
    if !missing.is_empty() {
        return Err(GitNativeBuildError::Metadata(format!(
            "compiler link-input evidence is missing for {} staged ELF image(s): {}",
            missing.len(),
            missing
                .iter()
                .take(5)
                .cloned()
                .collect::<Vec<_>>()
                .join(", ")
        )));
    }
    Ok(evidence.into_values().collect())
}

fn collect_elf_hashes(
    root: &Path,
    hashes: &mut BTreeSet<String>,
) -> Result<(), GitNativeBuildError> {
    let entries = fs::read_dir(root)
        .map_err(|error| io_error("read Git payload for link attribution", root, error))?;
    for entry in entries {
        let path = entry
            .map_err(|error| io_error("read Git payload entry for link attribution", root, error))?
            .path();
        let metadata = fs::symlink_metadata(&path)
            .map_err(|error| io_error("inspect Git payload for link attribution", &path, error))?;
        if metadata.is_dir() {
            collect_elf_hashes(&path, hashes)?;
        } else if metadata.is_file() && is_elf(&path)? {
            hashes
                .insert(super::sha256_file(&path).map_err(|error| {
                    io_error("hash Git ELF for link attribution", &path, error)
                })?);
        }
    }
    Ok(())
}

fn collect_invocations(
    root: &Path,
    payload_hashes: &BTreeSet<String>,
    evidence: &mut BTreeMap<String, LinkEvidence>,
) -> Result<(), GitNativeBuildError> {
    let entries = fs::read_dir(root)
        .map_err(|error| io_error("read Git build tree for compiler link inputs", root, error))?;
    for entry in entries {
        let path = entry
            .map_err(|error| {
                io_error(
                    "read Git build-tree entry for compiler link inputs",
                    root,
                    error,
                )
            })?
            .path();
        let metadata = fs::symlink_metadata(&path).map_err(|error| {
            io_error(
                "inspect Git build-tree entry for compiler link inputs",
                &path,
                error,
            )
        })?;
        if metadata.is_dir() {
            collect_invocations(&path, payload_hashes, evidence)?;
            continue;
        }
        if !metadata.is_file() || !path.to_string_lossy().ends_with(".vapor.args") {
            continue;
        }
        let binary_path = PathBuf::from(path.to_string_lossy().trim_end_matches(".vapor.args"));
        if !binary_path.is_file() || !is_elf(&binary_path)? {
            continue;
        }
        let binary_sha256 = super::sha256_file(&binary_path)
            .map_err(|error| io_error("hash linked Git executable", &binary_path, error))?;
        if !payload_hashes.contains(&binary_sha256) {
            continue;
        }
        let arguments = fs::read(&path)
            .map_err(|error| io_error("read Git compiler link arguments", &path, error))?;
        let record = LinkEvidence {
            binary_sha256: binary_sha256.clone(),
            invocation_sha256: sha256_bytes(&arguments),
            requested_static_libraries: requested_libraries(&arguments),
            unresolved_explicit_search_libraries: unresolved_explicit_search_libraries(&arguments),
            resolved_static_archives: resolved_static_archives(&arguments)?,
            archive_search_paths: archive_search_paths(&arguments),
            link_flags: link_flags(&arguments),
        };
        if let Some(previous) = evidence.insert(binary_sha256.clone(), record.clone())
            && previous.invocation_sha256 != record.invocation_sha256
        {
            return Err(GitNativeBuildError::Metadata(format!(
                "identical Git ELF bytes have conflicting compiler link invocations: {binary_sha256}"
            )));
        }
    }
    Ok(())
}

fn arguments(bytes: &[u8]) -> impl Iterator<Item = String> + '_ {
    bytes
        .split(|byte| *byte == 0)
        .filter(|argument| !argument.is_empty())
        .map(|argument| String::from_utf8_lossy(argument).into_owned())
}

fn requested_libraries(bytes: &[u8]) -> Vec<String> {
    arguments(bytes)
        .filter(|argument| argument.starts_with("-l") || *argument == "-pthread")
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

fn archive_search_paths(bytes: &[u8]) -> Vec<String> {
    let mut paths = BTreeSet::new();
    let mut next_is_path = false;
    for argument in arguments(bytes) {
        if next_is_path {
            paths.insert(normalize_search_path(&argument));
            next_is_path = false;
        } else if argument == "-L" {
            next_is_path = true;
        } else if let Some(path) = argument.strip_prefix("-L") {
            paths.insert(normalize_search_path(path));
        }
    }
    paths.into_iter().collect()
}

fn static_library_selectors(args: &[String]) -> Vec<String> {
    args.iter()
        .filter_map(|argument| {
            (argument.starts_with("-l") && argument.len() > 2).then(|| argument[2..].to_owned())
        })
        .collect()
}

fn explicit_search_paths(args: &[String]) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    let mut next_is_path = false;
    for argument in args {
        if next_is_path {
            paths.push(PathBuf::from(argument));
            next_is_path = false;
        } else if argument == "-L" {
            next_is_path = true;
        } else if let Some(path) = argument.strip_prefix("-L") {
            paths.push(PathBuf::from(path));
        }
    }
    paths
}

fn archive_name(selector: &str) -> String {
    selector
        .strip_prefix(':')
        .map(str::to_owned)
        .unwrap_or_else(|| format!("lib{selector}.a"))
}

fn resolve_archive(selector: &str, search_paths: &[PathBuf]) -> Option<PathBuf> {
    let name = archive_name(selector);
    search_paths
        .iter()
        .map(|directory| directory.join(&name))
        .find(|candidate| candidate.is_file())
}

fn unresolved_explicit_search_libraries(bytes: &[u8]) -> Vec<String> {
    let args = arguments(bytes).collect::<Vec<_>>();
    let search_paths = explicit_search_paths(&args);
    static_library_selectors(&args)
        .into_iter()
        .filter(|selector| resolve_archive(selector, &search_paths).is_none())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

fn resolved_static_archives(
    bytes: &[u8],
) -> Result<Vec<ResolvedStaticArchive>, GitNativeBuildError> {
    let args = arguments(bytes).collect::<Vec<_>>();
    let search_paths = explicit_search_paths(&args);
    let mut resolved = BTreeMap::<String, ResolvedStaticArchive>::new();

    for selector in static_library_selectors(&args) {
        let Some(path) = resolve_archive(&selector, &search_paths) else {
            // Compiler sysroot libraries may be implicit rather than found
            // through a captured -L path. They remain listed as unresolved
            // above and are deliberately not assigned an archive identity.
            continue;
        };
        let digest = super::sha256_file(&path)
            .map_err(|error| io_error("hash resolved static link archive", &path, error))?;
        let bytes = fs::metadata(&path)
            .map_err(|error| io_error("inspect resolved static link archive", &path, error))?
            .len();
        let archive_name = archive_name(&selector);
        let stable_path = format!(
            "{}/{}",
            normalize_search_path(
                path.parent()
                    .unwrap_or_else(|| Path::new(""))
                    .to_string_lossy()
                    .as_ref()
            ),
            archive_name
        );
        resolved
            .entry(stable_path.clone())
            .or_insert(ResolvedStaticArchive {
                selector,
                path: stable_path,
                bytes,
                sha256: digest,
            });
    }

    Ok(resolved.into_values().collect())
}

fn normalize_search_path(path: &str) -> String {
    if path.contains("/dependencies/lib64") {
        "Vapor Git dependency prefix/lib64".to_owned()
    } else if path.contains("/dependencies/lib") {
        "Vapor Git dependency prefix/lib".to_owned()
    } else if path.contains("/tools/zig/") {
        "Vapor-managed Zig target sysroot".to_owned()
    } else {
        Path::new(path)
            .file_name()
            .and_then(|name| name.to_str())
            .map(|name| format!("unclassified search path/{name}"))
            .unwrap_or_else(|| "unclassified search path".to_owned())
    }
}

fn link_flags(bytes: &[u8]) -> Vec<String> {
    arguments(bytes)
        .filter(|argument| {
            matches!(
                argument.as_str(),
                "-static" | "-shared" | "-pie" | "-pthread"
            )
        })
        .collect()
}

fn is_elf(path: &Path) -> Result<bool, GitNativeBuildError> {
    use std::io::Read as _;
    let mut magic = [0_u8; 4];
    let mut file =
        fs::File::open(path).map_err(|error| io_error("inspect Git ELF signature", path, error))?;
    let count = file
        .read(&mut magic)
        .map_err(|error| io_error("read Git ELF signature", path, error))?;
    Ok(count == magic.len() && magic == *b"\x7fELF")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn nul_terminated_args(args: &[&str]) -> Vec<u8> {
        args.iter()
            .flat_map(|argument| argument.as_bytes().iter().copied().chain([0]))
            .collect()
    }

    #[test]
    fn resolves_and_hashes_first_static_archive_in_link_search_order() {
        let root = tempfile::tempdir().expect("temporary root");
        let first = root.path().join("first");
        let second = root.path().join("second");
        fs::create_dir_all(&first).expect("first search directory");
        fs::create_dir_all(&second).expect("second search directory");
        fs::write(first.join("libcurl.a"), b"first curl archive").expect("first archive");
        fs::write(second.join("libcurl.a"), b"second curl archive").expect("second archive");
        let args = nul_terminated_args(&[
            "-static",
            "-L",
            first.to_str().expect("UTF-8 path"),
            &format!("-L{}", second.display()),
            "-lcurl",
            "-ldl",
        ]);

        let resolved = resolved_static_archives(&args).expect("resolve archives");
        let unresolved = unresolved_explicit_search_libraries(&args);

        assert_eq!(resolved.len(), 1);
        assert_eq!(resolved[0].selector, "curl");
        assert!(resolved[0].path.ends_with("/first/libcurl.a"));
        assert_eq!(resolved[0].bytes, b"first curl archive".len() as u64);
        assert_eq!(resolved[0].sha256, sha256_bytes(b"first curl archive"));
        assert_eq!(unresolved, ["dl"]);
        assert!(
            !resolved[0]
                .path
                .contains(root.path().to_str().expect("UTF-8 root"))
        );
    }

    #[test]
    fn resolves_exact_archive_selector_without_claiming_implicit_libraries() {
        let root = tempfile::tempdir().expect("temporary root");
        let search = root.path().join("dependencies").join("lib64");
        fs::create_dir_all(&search).expect("dependency directory");
        fs::write(search.join("libcurl-custom.a"), b"custom archive").expect("archive");
        let args = nul_terminated_args(&[
            &format!("-L{}", search.display()),
            "-l:libcurl-custom.a",
            "-ldl",
        ]);

        let resolved = resolved_static_archives(&args).expect("resolve archives");
        let unresolved = unresolved_explicit_search_libraries(&args);

        assert_eq!(resolved.len(), 1);
        assert_eq!(resolved[0].selector, ":libcurl-custom.a");
        assert!(
            resolved[0]
                .path
                .ends_with("Vapor Git dependency prefix/lib64/libcurl-custom.a")
        );
        assert_eq!(resolved[0].sha256, sha256_bytes(b"custom archive"));
        assert_eq!(unresolved, ["dl"]);
    }
}
