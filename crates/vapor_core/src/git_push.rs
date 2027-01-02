//! Preview and explicitly confirm one fast-forward branch push.
//!
//! The preview is a factual plan, not an authorization token. Confirmation
//! rebuilds the plan and compares its fingerprint before issuing one exact
//! refspec with an expected-old-value lease. Remote URLs are held only in the
//! private plan state and are never included in the public preview or errors.

use crate::git_provider::GitProvider;
use ring::digest::{SHA256, digest};
use std::{
    ffi::{OsStr, OsString},
    path::{Path, PathBuf},
};

/// Safe presentation data for one planned branch push.
///
/// `confirmation_token` only detects that a plan changed. It is not a secret,
/// credential, or capability; callers must still require an explicit confirm
/// action. The repository path and remote URLs remain private to this value.
#[derive(Clone, PartialEq, Eq)]
pub struct GitPushPreview {
    pub repository_name: String,
    pub source_branch: String,
    pub source_commit: String,
    pub remote: String,
    pub destination_branch: String,
    pub destination_ref: String,
    pub remote_commit: Option<String>,
    pub commits_to_send: Vec<String>,
    pub has_local_changes: bool,
    pub confirmation_token: String,
    repository_root: PathBuf,
    fetch_url: String,
    push_url: String,
}

impl GitPushPreview {
    /// Local repository identity captured when the user requested the preview.
    pub fn repository_root(&self) -> &Path {
        &self.repository_root
    }
}

impl std::fmt::Debug for GitPushPreview {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Never allow accidental diagnostic logging to disclose a URL that
        // may contain embedded credentials.
        formatter
            .debug_struct("GitPushPreview")
            .field("repository_name", &self.repository_name)
            .field("source_branch", &self.source_branch)
            .field("source_commit", &self.source_commit)
            .field("remote", &self.remote)
            .field("destination_branch", &self.destination_branch)
            .field("destination_ref", &self.destination_ref)
            .field("remote_commit", &self.remote_commit)
            .field("commits_to_send", &self.commits_to_send)
            .field("has_local_changes", &self.has_local_changes)
            .field("confirmation_token", &self.confirmation_token)
            .finish_non_exhaustive()
    }
}

/// Inspect the current local branch and one configured remote branch.
///
/// The function rejects multiple or distinct fetch/push destinations,
/// configured custom receive/upload commands, push options, mirror remotes,
/// detached HEADs, and non-fast-forward updates. A Git dry-run is used to ask
/// the remote transport to validate the selected update; hooks are suppressed
/// for that dry-run and no refs are changed.
pub fn preview_push(
    git: &GitProvider,
    repository_name: impl Into<String>,
    repository_root: &Path,
    remote: &str,
    destination_branch: &str,
) -> Result<GitPushPreview, String> {
    build_preview(
        git,
        repository_name.into(),
        repository_root.to_path_buf(),
        remote,
        destination_branch,
    )
}

/// Recompute a previously reviewed plan and push exactly its one branch ref.
///
/// Returns `false` when the selected remote branch already equals the source
/// commit. Confirmation rejects a changed fingerprint, and the final push
/// uses `--force-with-lease` with the exact observed remote tip (including an
/// empty expected tip for branch creation) to prevent overwriting a concurrent
/// update. The user's normal pre-push hook is allowed to run once.
pub fn confirm_push(
    git: &GitProvider,
    preview: &GitPushPreview,
    confirmation_token: &str,
) -> Result<bool, String> {
    let current = build_preview(
        git,
        preview.repository_name.clone(),
        preview.repository_root.clone(),
        &preview.remote,
        &preview.destination_branch,
    )?;
    if confirmation_token != preview.confirmation_token
        || current.confirmation_token != preview.confirmation_token
        // The public plan fingerprint deliberately excludes URL credentials.
        // The in-memory plan can additionally require exact endpoint equality
        // so a query-only endpoint change cannot silently alter the target.
        || current.fetch_url != preview.fetch_url
        || current.push_url != preview.push_url
    {
        return Err(
            "push preview changed; nothing was pushed. Review the current plan and preview again to get a new token"
                .to_owned(),
        );
    }
    if current.remote_commit.as_deref() == Some(current.source_commit.as_str()) {
        return Ok(false);
    }

    let expected = current.remote_commit.as_deref().unwrap_or("");
    let lease = format!(
        "--force-with-lease={}:{}",
        current.destination_ref, expected
    );
    let refspec = format!("{}:{}", current.source_commit, current.destination_ref);
    let output = run_git_os_args(
        git,
        &current.repository_root,
        [
            OsString::from("push"),
            OsString::from("--porcelain"),
            OsString::from("--no-follow-tags"),
            OsString::from("--recurse-submodules=no"),
            OsString::from(lease),
            OsString::from("--"),
            OsString::from(current.remote.as_str()),
            OsString::from(refspec),
        ],
    )?;
    if !output.status.success() {
        return Err(remote_command_failure(
            "push failed; no success was reported",
            &output,
        ));
    }
    Ok(true)
}

fn build_preview(
    git: &GitProvider,
    repository_name: String,
    repository_root: PathBuf,
    remote: &str,
    destination_branch: &str,
) -> Result<GitPushPreview, String> {
    if remote.trim().is_empty() || remote.len() > 1024 || remote.chars().any(char::is_control) {
        return Err("remote name must be a non-empty control-free Git remote name".to_owned());
    }
    validate_branch_name(git, &repository_root, destination_branch)?;

    let source_branch_output = run_git_args(
        git,
        &repository_root,
        ["symbolic-ref", "--quiet", "--short", "HEAD"],
    )?;
    if !source_branch_output.status.success() {
        return Err("push requires a checked-out local branch; HEAD is detached".to_owned());
    }
    let source_branch = String::from_utf8_lossy(&source_branch_output.stdout)
        .trim()
        .to_owned();
    validate_branch_name(git, &repository_root, &source_branch)?;
    let source_commit = branch_tip(git, &repository_root, &source_branch)?;

    let remotes = run_git_args(git, &repository_root, ["remote"])?;
    if !remotes.status.success() {
        return Err(local_command_failure(
            "could not list configured remotes",
            &remotes,
        ));
    }
    if !String::from_utf8_lossy(&remotes.stdout)
        .lines()
        .any(|configured| configured == remote)
    {
        return Err(format!(
            "remote '{remote}' is not configured in {repository_name}"
        ));
    }

    let push_urls = remote_urls(git, &repository_root, remote, true)?;
    if push_urls.len() != 1 {
        return Err(format!(
            "remote '{remote}' resolves to {} push URLs; Vapor only permits one explicit destination per push",
            push_urls.len()
        ));
    }
    let push_url = push_urls[0].clone();
    let fetch_urls = remote_urls(git, &repository_root, remote, false)?;
    if fetch_urls.len() != 1 {
        return Err(format!(
            "remote '{remote}' resolves to {} fetch URLs; Vapor only permits one observed destination per push",
            fetch_urls.len()
        ));
    }
    let fetch_url = fetch_urls[0].clone();
    if fetch_url != push_url {
        return Err(format!(
            "remote '{remote}' has different fetch and push URLs; Vapor requires one shared endpoint for preview and confirmation"
        ));
    }

    reject_custom_transport_command(git, &repository_root, remote, "uploadpack", "upload-pack")?;
    reject_custom_transport_command(git, &repository_root, remote, "receivepack", "receive-pack")?;

    let push_options = run_git_args(
        git,
        &repository_root,
        ["config", "--get-all", "push.pushOption"],
    )?;
    match push_options.status.code() {
        Some(0) if !push_options.stdout.is_empty() => {
            return Err(
                "Git has configured push options; remove them before using Vapor's explicit push flow"
                    .to_owned(),
            );
        }
        Some(0) | Some(1) => {}
        _ => {
            return Err(local_command_failure(
                "could not inspect Git push options",
                &push_options,
            ));
        }
    }

    let mirror_key = remote_config_key(remote, "mirror");
    let mirror = run_git_os_args(
        git,
        &repository_root,
        [
            OsString::from("config"),
            OsString::from("--bool"),
            OsString::from("--get"),
            mirror_key,
        ],
    )?;
    match mirror.status.code() {
        Some(0) if String::from_utf8_lossy(&mirror.stdout).trim() == "true" => {
            return Err(format!(
                "remote '{remote}' is configured as a mirror; mirror pushes are not supported"
            ));
        }
        Some(0) | Some(1) => {}
        _ => {
            return Err(local_command_failure(
                "could not inspect remote mirror policy",
                &mirror,
            ));
        }
    }

    let destination_ref = format!("refs/heads/{destination_branch}");
    let remote_refs = run_git_os_args(
        git,
        &repository_root,
        [
            OsString::from("ls-remote"),
            OsString::from("--heads"),
            OsString::from("--"),
            OsString::from(remote),
            OsString::from(&destination_ref),
        ],
    )?;
    if !remote_refs.status.success() {
        return Err(remote_command_failure(
            "could not read the selected remote branch",
            &remote_refs,
        ));
    }
    let mut remote_commit = None;
    for line in String::from_utf8_lossy(&remote_refs.stdout).lines() {
        let Some((commit, reference)) = line.split_once('\t') else {
            return Err("Git returned an invalid remote branch response".to_owned());
        };
        if reference == destination_ref {
            if !valid_object_id(commit) {
                return Err(
                    "Git returned an invalid object ID for the selected remote branch".to_owned(),
                );
            }
            if remote_commit.replace(commit.to_owned()).is_some() {
                return Err("remote returned the selected branch more than once".to_owned());
            }
        }
    }

    if let Some(remote_commit) = &remote_commit {
        if remote_commit != &source_commit {
            let ancestor = run_git_args(
                git,
                &repository_root,
                ["merge-base", "--is-ancestor", remote_commit, &source_commit],
            )?;
            match ancestor.status.code() {
                Some(0) => {}
                Some(1) => {
                    return Err(format!(
                        "remote {destination_ref} is not an ancestor of local {source_branch}; non-fast-forward pushes are blocked"
                    ));
                }
                _ => {
                    return Err(local_command_failure(
                        "could not compare local and remote branch history",
                        &ancestor,
                    ));
                }
            }
        }
    }

    let commit_range = match &remote_commit {
        Some(remote_commit) if remote_commit == &source_commit => None,
        Some(remote_commit) => Some(format!("{remote_commit}..{source_commit}")),
        None => Some(source_commit.clone()),
    };
    let commits_to_send = if let Some(range) = commit_range {
        let commits = run_git_os_args(
            git,
            &repository_root,
            [
                OsString::from("log"),
                OsString::from("--reverse"),
                OsString::from("--format=%h %s"),
                OsString::from(range),
            ],
        )?;
        if !commits.status.success() {
            return Err(local_command_failure(
                "could not list commits to send",
                &commits,
            ));
        }
        String::from_utf8_lossy(&commits.stdout)
            .lines()
            .map(str::to_owned)
            .collect()
    } else {
        Vec::new()
    };

    let status = run_git_args(
        git,
        &repository_root,
        ["status", "--porcelain=v1", "-z", "--untracked-files=all"],
    )?;
    if !status.status.success() {
        return Err(local_command_failure(
            "could not inspect local changes",
            &status,
        ));
    }
    let has_local_changes = !status.stdout.is_empty();

    if !commits_to_send.is_empty() {
        let refspec = format!("{source_commit}:{destination_ref}");
        let dry_run = run_git_os_args(
            git,
            &repository_root,
            [
                OsString::from("push"),
                OsString::from("--dry-run"),
                OsString::from("--porcelain"),
                OsString::from("--no-follow-tags"),
                OsString::from("--recurse-submodules=no"),
                // Preview must not execute a local pre-push hook.
                OsString::from("--no-verify"),
                OsString::from("--"),
                OsString::from(remote),
                OsString::from(refspec),
            ],
        )?;
        if !dry_run.status.success() {
            return Err(remote_command_failure(
                "remote push dry-run failed; no ref was changed",
                &dry_run,
            ));
        }
    }

    let mut plan = GitPushPreview {
        repository_name,
        source_branch,
        source_commit,
        remote: remote.to_owned(),
        destination_branch: destination_branch.to_owned(),
        destination_ref,
        remote_commit,
        commits_to_send,
        has_local_changes,
        confirmation_token: String::new(),
        repository_root,
        fetch_url,
        push_url,
    };
    plan.confirmation_token = preview_token(&plan);
    Ok(plan)
}

fn remote_urls(
    git: &GitProvider,
    root: &Path,
    remote: &str,
    push: bool,
) -> Result<Vec<String>, String> {
    let mut args = vec![OsString::from("remote"), OsString::from("get-url")];
    if push {
        args.push(OsString::from("--push"));
    }
    args.extend([OsString::from("--all"), OsString::from(remote)]);
    let output = run_git_os_args(git, root, args)?;
    if !output.status.success() {
        return Err(local_command_failure(
            if push {
                "could not resolve the remote push URL"
            } else {
                "could not resolve the remote fetch URL"
            },
            &output,
        ));
    }
    Ok(String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(str::trim)
        .filter(|url| !url.is_empty())
        .map(str::to_owned)
        .collect())
}

fn reject_custom_transport_command(
    git: &GitProvider,
    root: &Path,
    remote: &str,
    setting: &str,
    label: &str,
) -> Result<(), String> {
    let key = remote_config_key(remote, setting);
    let output = run_git_os_args(
        git,
        root,
        [OsString::from("config"), OsString::from("--get-all"), key],
    )?;
    match output.status.code() {
        Some(0) if !output.stdout.is_empty() => Err(format!(
            "remote '{remote}' has a custom {label} command; Vapor's explicit push flow requires the standard transport"
        )),
        Some(0) | Some(1) => Ok(()),
        _ => Err(local_command_failure(
            "could not inspect Git remote transport settings",
            &output,
        )),
    }
}

fn validate_branch_name(git: &GitProvider, root: &Path, branch: &str) -> Result<(), String> {
    if branch.trim().is_empty() || branch.len() > 1024 {
        return Err("branch name must contain between 1 and 1024 bytes".to_owned());
    }
    let output = run_git_args(git, root, ["check-ref-format", "--branch", branch])?;
    if !output.status.success() {
        return Err(format!("'{branch}' is not a valid Git branch name"));
    }
    Ok(())
}

fn branch_tip(git: &GitProvider, root: &Path, branch: &str) -> Result<String, String> {
    let reference = format!("refs/heads/{branch}");
    let output = run_git_args(
        git,
        root,
        ["rev-parse", "--verify", "--end-of-options", &reference],
    )?;
    if !output.status.success() {
        return Err(local_command_failure(
            "could not resolve the local branch tip",
            &output,
        ));
    }
    let commit = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    if !valid_object_id(&commit) {
        Err("Git returned an invalid object ID for the local branch".to_owned())
    } else {
        Ok(commit)
    }
}

fn valid_object_id(value: &str) -> bool {
    matches!(value.len(), 40 | 64) && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn remote_config_key(remote: &str, setting: &str) -> OsString {
    let escaped = if remote.contains(['.', '"', '\\']) {
        format!("\"{}\"", remote.replace('\\', "\\\\").replace('"', "\\\""))
    } else {
        remote.to_owned()
    };
    OsString::from(format!("remote.{escaped}.{setting}"))
}

fn preview_token(plan: &GitPushPreview) -> String {
    // Hash only credential-redacted endpoint identities. The token is an
    // equality fingerprint, never an authorization secret.
    let root = plan.repository_root.to_string_lossy();
    let fetch_endpoint = safe_endpoint_identity(&plan.fetch_url);
    let push_endpoint = safe_endpoint_identity(&plan.push_url);
    let mut material = Vec::new();
    for field in [
        "vapor-git-push-preview-v2",
        plan.repository_name.as_str(),
        root.as_ref(),
        plan.source_branch.as_str(),
        plan.source_commit.as_str(),
        plan.remote.as_str(),
        fetch_endpoint.as_str(),
        push_endpoint.as_str(),
        plan.destination_branch.as_str(),
        plan.destination_ref.as_str(),
        plan.remote_commit.as_deref().unwrap_or("<absent>"),
    ] {
        material.extend_from_slice(&(field.len() as u64).to_be_bytes());
        material.extend_from_slice(field.as_bytes());
    }
    let hash = digest(&SHA256, &material);
    let mut token = String::from("p2-");
    for byte in hash.as_ref() {
        use std::fmt::Write as _;
        let _ = write!(token, "{byte:02x}");
    }
    token
}

fn safe_endpoint_identity(url: &str) -> String {
    if let Some((scheme, remainder)) = url.split_once("://") {
        let authority_end = remainder.find(['/', '?', '#']).unwrap_or(remainder.len());
        let authority = &remainder[..authority_end];
        let safe_authority = authority
            .rsplit_once('@')
            .map_or(authority, |(_, host)| host);
        // Query and fragment components are intentionally omitted because
        // they may carry access tokens. Scheme, host, and path still bind the
        // normal Git endpoint identity.
        let path_end = remainder.find(['?', '#']).unwrap_or(remainder.len());
        return format!(
            "{scheme}://{}{safe_path}",
            safe_authority,
            safe_path = &remainder[authority_end..path_end]
        );
    }
    // SCP-style Git endpoints commonly include an account name before `@`.
    if let Some((user, host_path)) = url.split_once('@') {
        if !user.is_empty() && !host_path.is_empty() {
            return host_path
                .split(['?', '#'])
                .next()
                .unwrap_or(host_path)
                .to_owned();
        }
    }
    url.split(['?', '#']).next().unwrap_or(url).to_owned()
}

fn run_git_args<const N: usize>(
    git: &GitProvider,
    root: &Path,
    args: [&str; N],
) -> Result<std::process::Output, String> {
    run_git_os_args(git, root, args.into_iter().map(OsString::from))
}

fn run_git_os_args<I, S>(
    git: &GitProvider,
    root: &Path,
    args: I,
) -> Result<std::process::Output, String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    let mut command = vec![OsString::from("-C"), root.as_os_str().to_owned()];
    command.extend(args.into_iter().map(|arg| arg.as_ref().to_owned()));
    git.run_for_identity(command)
        .map_err(|error| format!("failed to run Git in {}: {error}", root.display()))
}

fn local_command_failure(context: &str, output: &std::process::Output) -> String {
    // Provider stderr is deliberately not copied into errors. Some Git
    // failures include the remote URL and embedded credentials.
    format!("{context} (Git exited with {})", output.status)
}

fn remote_command_failure(context: &str, output: &std::process::Output) -> String {
    format!("{context} (Git exited with {})", output.status)
}

#[cfg(test)]
mod tests {
    use super::{confirm_push, preview_push};
    use crate::git_provider::{self, GitProvider};
    use std::{fs, path::Path, process::Output};
    use tempfile::TempDir;

    fn git() -> GitProvider {
        git_provider::resolve().expect("resolve system Git")
    }

    fn run(git: &GitProvider, root: &Path, args: &[&str]) -> Output {
        let mut command = vec!["-C".to_owned(), root.display().to_string()];
        command.extend(args.iter().map(|arg| (*arg).to_owned()));
        git.run_for_identity(command)
            .expect("run Git fixture command")
    }

    fn successful(git: &GitProvider, root: &Path, args: &[&str]) {
        let output = run(git, root, args);
        assert!(
            output.status.success(),
            "Git fixture command {:?} failed with {}: {}",
            args,
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
    }

    fn fixture() -> (TempDir, TempDir, GitProvider) {
        let git = git();
        let remote_dir = tempfile::tempdir().expect("create bare remote");
        successful(
            &git,
            remote_dir.path(),
            &["init", "--bare", "--quiet", "remote.git"],
        );
        let remote = remote_dir.path().join("remote.git");
        let local_dir = tempfile::tempdir().expect("create local repo");
        successful(&git, local_dir.path(), &["init", "--quiet", "-b", "main"]);
        successful(
            &git,
            local_dir.path(),
            &["config", "user.name", "Vapor Test"],
        );
        successful(
            &git,
            local_dir.path(),
            &["config", "user.email", "vapor@example.invalid"],
        );
        fs::write(local_dir.path().join("tracked.txt"), "first\n").expect("write tracked file");
        successful(&git, local_dir.path(), &["add", "tracked.txt"]);
        successful(
            &git,
            local_dir.path(),
            &["commit", "--quiet", "-m", "initial"],
        );
        successful(
            &git,
            local_dir.path(),
            &[
                "remote",
                "add",
                "origin",
                remote.to_str().expect("UTF-8 remote"),
            ],
        );
        successful(
            &git,
            local_dir.path(),
            &["push", "--quiet", "origin", "main"],
        );
        (local_dir, remote_dir, git)
    }

    #[test]
    fn preview_is_read_only_and_confirm_pushes_only_selected_branch() {
        let (local, _remote, git) = fixture();
        successful(
            &git,
            local.path(),
            &["switch", "--create", "feature/push-test"],
        );
        fs::write(local.path().join("tracked.txt"), "second\n").expect("update fixture");
        successful(&git, local.path(), &["commit", "--quiet", "-am", "feature"]);
        let preview = preview_push(&git, "fixture", local.path(), "origin", "feature/push-test")
            .expect("preview push");
        // A newly created remote branch has no common remote tip, so it must
        // receive the complete ancestry needed to materialize the branch.
        assert_eq!(preview.commits_to_send.len(), 2);
        assert_eq!(preview.destination_ref, "refs/heads/feature/push-test");
        assert!(preview.remote_commit.is_none());
        let before = run(&git, local.path(), &["ls-remote", "--heads", "origin"]);
        assert!(before.status.success());
        assert!(!String::from_utf8_lossy(&before.stdout).contains("feature/push-test"));

        assert!(confirm_push(&git, &preview, &preview.confirmation_token).expect("confirm push"));
        let after = run(&git, local.path(), &["ls-remote", "--heads", "origin"]);
        assert!(after.status.success());
        let refs = String::from_utf8_lossy(&after.stdout);
        assert!(refs.contains("refs/heads/feature/push-test"));
        assert!(refs.contains("refs/heads/main"));
        assert_eq!(refs.lines().count(), 2);
    }

    #[cfg(unix)]
    #[test]
    fn preview_skips_pre_push_hook_but_confirm_runs_it_once() {
        let (local, _remote, git) = fixture();
        fs::write(local.path().join("tracked.txt"), "second\n").expect("update fixture");
        successful(&git, local.path(), &["commit", "--quiet", "-am", "next"]);
        let hook_dir = run(&git, local.path(), &["rev-parse", "--git-path", "hooks"]);
        assert!(hook_dir.status.success());
        let hook_dir = Path::new(String::from_utf8_lossy(&hook_dir.stdout).trim()).to_path_buf();
        let hook_dir = if hook_dir.is_absolute() {
            hook_dir
        } else {
            local.path().join(hook_dir)
        };
        fs::create_dir_all(&hook_dir).expect("create hook dir");
        let marker = local.path().join("hook-ran");
        let hook = hook_dir.join("pre-push");
        fs::write(
            &hook,
            format!("#!/bin/sh\nprintf x >> '{}'\n", marker.display()),
        )
        .expect("write hook");
        use std::os::unix::fs::PermissionsExt;
        let mut permissions = fs::metadata(&hook).expect("hook metadata").permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(&hook, permissions).expect("make hook executable");
        let preview =
            preview_push(&git, "fixture", local.path(), "origin", "main").expect("preview");
        assert!(!marker.exists());
        assert!(confirm_push(&git, &preview, &preview.confirmation_token).expect("confirm"));
        assert_eq!(fs::read_to_string(marker).expect("hook marker"), "x");
    }

    #[test]
    fn confirmation_rejects_stale_preview_after_local_branch_change() {
        let (local, _remote, git) = fixture();
        fs::write(local.path().join("tracked.txt"), "local\n").expect("local change");
        successful(&git, local.path(), &["commit", "--quiet", "-am", "local"]);
        let preview =
            preview_push(&git, "fixture", local.path(), "origin", "main").expect("preview");
        successful(&git, local.path(), &["switch", "--create", "other"]);
        let error = confirm_push(&git, &preview, &preview.confirmation_token)
            .expect_err("changed local plan must be rejected");
        assert!(error.contains("preview changed"));
    }

    #[test]
    fn token_and_errors_do_not_expose_embedded_remote_credentials() {
        let (local, _remote, git) = fixture();
        let secret = "vapor-test-secret";
        let credential_url = format!("https://user:{secret}@example.invalid/repo.git");
        successful(
            &git,
            local.path(),
            &["remote", "set-url", "origin", credential_url.as_str()],
        );
        let error = preview_push(&git, "fixture", local.path(), "origin", "main")
            .expect_err("inaccessible endpoint fails dry-run safely");
        assert!(!error.contains(secret));
    }

    #[test]
    fn confirmation_rejects_changed_private_endpoint_even_if_redacted_identity_matches() {
        let (local, _remote, git) = fixture();
        successful(
            &git,
            local.path(),
            &["switch", "--create", "feature/push-test"],
        );
        fs::write(local.path().join("tracked.txt"), "second\n").expect("update fixture");
        successful(&git, local.path(), &["commit", "--quiet", "-am", "feature"]);
        let mut preview =
            preview_push(&git, "fixture", local.path(), "origin", "feature/push-test")
                .expect("preview push");
        preview.fetch_url.push_str("?token=changed");

        let error = confirm_push(&git, &preview, &preview.confirmation_token)
            .expect_err("changed private endpoint must invalidate preview");
        assert!(error.contains("preview changed"));
    }

    #[test]
    fn refuses_non_fast_forward_and_policy_overrides() {
        let (local, remote_root, git) = fixture();
        // A remote-only commit makes the selected remote tip not an ancestor.
        let clone = tempfile::tempdir().expect("create remote clone");
        let remote_path = remote_root.path().join("remote.git");
        successful(
            &git,
            clone.path(),
            &[
                "clone",
                "--quiet",
                "--branch",
                "main",
                remote_path.to_str().expect("UTF-8 remote"),
                ".",
            ],
        );
        successful(&git, clone.path(), &["config", "user.name", "Vapor Test"]);
        successful(
            &git,
            clone.path(),
            &["config", "user.email", "vapor@example.invalid"],
        );
        fs::write(clone.path().join("tracked.txt"), "remote\n").expect("remote change");
        successful(&git, clone.path(), &["commit", "--quiet", "-am", "remote"]);
        successful(&git, clone.path(), &["push", "--quiet", "origin", "main"]);
        fs::write(local.path().join("tracked.txt"), "local\n").expect("local change");
        successful(&git, local.path(), &["commit", "--quiet", "-am", "local"]);
        assert!(preview_push(&git, "fixture", local.path(), "origin", "main").is_err());

        successful(
            &git,
            local.path(),
            &["config", "push.pushOption", "deploy=true"],
        );
        assert!(preview_push(&git, "fixture", local.path(), "origin", "main").is_err());
    }
}
