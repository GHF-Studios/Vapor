//! Shared read-only Git facts for Vapor's command-line and graphical clients.

use crate::git_provider::GitProvider;
use std::{
    ffi::OsString,
    fs::{self, File},
    io::Read,
    path::{Component, Path, PathBuf},
};

use serde::Deserialize;

pub const MAX_GIT_DIFF_PREVIEW_BYTES: usize = 256 * 1024;
pub const MAX_GIT_CONFLICT_SIDE_BYTES: usize = 64 * 1024;
pub const MAX_BRANCH_TASK_LEDGER_BYTES: usize = 1024 * 1024;
const BRANCH_TASK_LEDGER_FILENAME: &str = "branch-tasks.toml";

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GitBranchInventory {
    pub current: Option<String>,
    pub local: Vec<String>,
    pub remote_tracking: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GitLocalChanges {
    pub staged: Vec<String>,
    pub unstaged: Vec<String>,
    pub untracked: Vec<String>,
    pub conflicted: Vec<String>,
    /// Path identities for clients that need to mutate or review an exact
    /// file. `display` is presentation-only; `pathspecs` are valid UTF-8 Git
    /// pathspecs and may contain control characters that the UI must escape.
    pub paths: Vec<GitChangePath>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitChangePath {
    /// Stable identity derived from the exact NUL-delimited Git path bytes.
    pub id: String,
    pub display: String,
    /// A rename contains both old and new paths; ordinary changes contain one.
    pub pathspecs: Vec<String>,
    pub selectable: bool,
    pub staged: bool,
    pub unstaged: bool,
    pub untracked: bool,
    pub conflicted: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GitDiffScope {
    Staged,
    Unstaged,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GitDiffPreview {
    pub patch: String,
    pub truncated: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GitConflictChoice {
    Ours,
    Theirs,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GitConflictSideKind {
    Blob,
    SubmoduleCommit,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitConflictSidePreview {
    pub kind: GitConflictSideKind,
    /// Present for a gitlink side, whose commit may not exist in the
    /// superproject object database. Blob sides use the bounded text fields.
    pub object_id: Option<String>,
    /// Omitted for binary, non-UTF-8, or oversized blobs.
    pub text: Option<String>,
    /// Blob byte length; zero for a gitlink, which has no file contents.
    pub byte_len: usize,
    pub binary: bool,
    pub too_large: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitMergeConflict {
    pub path: String,
    /// `None` means this side deleted the path.
    pub base: Option<GitConflictSidePreview>,
    pub ours: Option<GitConflictSidePreview>,
    pub theirs: Option<GitConflictSidePreview>,
}

/// Path-free branch provenance for one repository in a saved Vapor task.
/// Paths are deliberately resolved by the caller from its registered workspace.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SavedTaskMergeLink {
    pub branch: String,
    pub base_branch: Option<String>,
    pub base_commit: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SavedTaskLedger {
    schema: u32,
    #[serde(default)]
    tasks: Vec<SavedTaskRecord>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SavedTaskRecord {
    id: String,
    title: Option<String>,
    lifetime: SavedTaskLifetime,
    started_at_unix_seconds: u64,
    repositories: Vec<SavedTaskRepository>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "kebab-case")]
enum SavedTaskLifetime {
    Persistent,
    Temporary,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SavedTaskRepository {
    name: String,
    branch: String,
    base_branch: Option<String>,
    base_commit: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct UnmergedIndexEntry {
    object: String,
    mode: String,
    stage: u8,
    path: String,
}

impl GitLocalChanges {
    pub fn is_empty(&self) -> bool {
        self.staged.is_empty()
            && self.unstaged.is_empty()
            && self.untracked.is_empty()
            && self.conflicted.is_empty()
    }
}

/// Read one exact task/repository link from the existing schema-1 Vapor task
/// ledger. A missing state directory or ledger is an empty ledger. Malformed,
/// oversized, symlinked, or unsupported state fails closed.
pub fn read_saved_task_merge_link(
    state_directory: &Path,
    task_id: &str,
    repository_name: &str,
) -> Result<Option<SavedTaskMergeLink>, String> {
    validate_saved_task_id(task_id)?;
    if repository_name.is_empty() || repository_name.contains('\0') {
        return Err("repository name must be a non-empty exact identity".to_owned());
    }
    let ledger = match read_saved_task_ledger(state_directory)? {
        Some(ledger) => ledger,
        None => return Ok(None),
    };
    let Some(task) = ledger.tasks.iter().find(|task| task.id == task_id) else {
        return Ok(None);
    };
    Ok(task
        .repositories
        .iter()
        .find(|repository| repository.name == repository_name)
        .map(saved_task_link))
}

/// Discover a saved task whose ordinary merge is currently active in this
/// repository. The task is matched by its exact repository identity, saved
/// base branch and commit, and the task branch commit recorded by MERGE_HEAD.
/// No remote is contacted.
pub fn find_matching_task_merge(
    git: &GitProvider,
    repository_root: &Path,
    state_directory: &Path,
    repository_name: &str,
) -> Result<Option<(String, SavedTaskMergeLink)>, String> {
    if repository_name.is_empty() || repository_name.contains('\0') {
        return Err("repository name must be a non-empty exact identity".to_owned());
    }
    if !ordinary_merge_in_progress(git, repository_root)? {
        return Ok(None);
    }
    let current_branch = current_branch_name(git, repository_root)?;
    let current_tip = resolve_local_branch_tip(git, repository_root, &current_branch)?;
    let merge_head = resolve_merge_head(git, repository_root)?;
    let Some(ledger) = read_saved_task_ledger(state_directory)? else {
        return Ok(None);
    };

    let mut matching = None;
    for task in &ledger.tasks {
        let Some(repository) = task
            .repositories
            .iter()
            .find(|repository| repository.name == repository_name)
        else {
            continue;
        };
        let link = saved_task_link(repository);
        if link.base_branch.as_deref() != Some(current_branch.as_str())
            || link.base_commit != current_tip
        {
            continue;
        }
        // A task can outlive its local branch. Treat that record as stale and
        // keep looking: an older task must not hide a later valid match.
        // Other Git/ref errors still fail closed.
        if !local_branch_exists(git, repository_root, &link.branch)? {
            continue;
        }
        if resolve_local_branch_tip(git, repository_root, &link.branch)? != merge_head {
            continue;
        }
        if matching.is_some() {
            return Err(
                "more than one saved task matches the active merge; choose the task explicitly"
                    .to_owned(),
            );
        }
        matching = Some((task.id.clone(), link));
    }
    Ok(matching)
}

/// Finish a merge only when Git's active operation still exactly matches the
/// saved task's base branch, base commit, and source branch. This does not
/// contact a remote or accept arbitrary merge state.
pub fn continue_saved_task_merge(
    git: &GitProvider,
    repository_root: &Path,
    task_id: &str,
    link: &SavedTaskMergeLink,
) -> Result<(), String> {
    validate_saved_task_id(task_id)?;
    let (base_commit, task_commit) = validate_saved_task_merge(git, repository_root, link)?;
    let unmerged = run_git_args(git, repository_root, ["ls-files", "--unmerged", "-z"])?;
    if !unmerged.status.success() {
        return Err(command_failure(
            "could not inspect unresolved merge paths",
            &unmerged,
        ));
    }
    if !unmerged.stdout.is_empty() {
        return Err(
            "unresolved paths remain; resolve or stage each path before continuing the saved task merge"
                .to_owned(),
        );
    }
    let commit = run_git_args(git, repository_root, ["commit", "--no-edit"])?;
    if !commit.status.success() {
        return Err(command_failure(
            "could not finish the saved task merge",
            &commit,
        ));
    }
    let parents = run_git_args(
        git,
        repository_root,
        ["rev-list", "--parents", "-n", "1", "HEAD"],
    )?;
    if !parents.status.success() {
        return Err(command_failure(
            "merge committed, but its parents could not be verified",
            &parents,
        ));
    }
    let parents = String::from_utf8_lossy(&parents.stdout)
        .split_ascii_whitespace()
        .map(str::to_owned)
        .collect::<Vec<_>>();
    if parents.len() != 3 || parents[1] != base_commit || parents[2] != task_commit {
        return Err(
            "merge commit was created, but its parents do not match the validated task plan"
                .to_owned(),
        );
    }
    Ok(())
}

/// Abort only an ordinary merge that still exactly matches the saved task's
/// branch provenance. Git restores the pre-merge checkout; no remote is used.
pub fn abort_saved_task_merge(
    git: &GitProvider,
    repository_root: &Path,
    task_id: &str,
    link: &SavedTaskMergeLink,
) -> Result<(), String> {
    validate_saved_task_id(task_id)?;
    validate_saved_task_merge(git, repository_root, link)?;
    let abort = run_git_args(git, repository_root, ["merge", "--abort"])?;
    if !abort.status.success() {
        return Err(command_failure(
            "could not abort the saved task merge",
            &abort,
        ));
    }
    Ok(())
}

fn saved_task_link(repository: &SavedTaskRepository) -> SavedTaskMergeLink {
    SavedTaskMergeLink {
        branch: repository.branch.clone(),
        base_branch: repository.base_branch.clone(),
        base_commit: repository.base_commit.clone(),
    }
}

fn read_saved_task_ledger(state_directory: &Path) -> Result<Option<SavedTaskLedger>, String> {
    match fs::symlink_metadata(state_directory) {
        Ok(metadata) if metadata.is_dir() && !metadata.file_type().is_symlink() => {}
        Ok(_) => return Err("Vapor state path must be a real directory".to_owned()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(format!("could not inspect Vapor state directory: {error}")),
    }
    let path = state_directory.join(BRANCH_TASK_LEDGER_FILENAME);
    let metadata = match fs::symlink_metadata(&path) {
        Ok(metadata) if metadata.is_file() && !metadata.file_type().is_symlink() => metadata,
        Ok(_) => return Err("branch task ledger must be a regular, non-symlink file".to_owned()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(format!("could not inspect branch task ledger: {error}")),
    };
    if metadata.len() > MAX_BRANCH_TASK_LEDGER_BYTES as u64 {
        return Err(format!(
            "branch task ledger exceeds the {} byte limit",
            MAX_BRANCH_TASK_LEDGER_BYTES
        ));
    }
    let mut file =
        File::open(&path).map_err(|error| format!("could not open branch task ledger: {error}"))?;
    let mut bytes = Vec::with_capacity(metadata.len() as usize);
    file.by_ref()
        .take((MAX_BRANCH_TASK_LEDGER_BYTES + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(|error| format!("could not read branch task ledger: {error}"))?;
    if bytes.len() > MAX_BRANCH_TASK_LEDGER_BYTES {
        return Err(format!(
            "branch task ledger exceeds the {} byte limit",
            MAX_BRANCH_TASK_LEDGER_BYTES
        ));
    }
    let source = std::str::from_utf8(&bytes)
        .map_err(|_| "branch task ledger is not valid UTF-8".to_owned())?;
    let ledger: SavedTaskLedger =
        toml::from_str(source).map_err(|error| format!("invalid branch task ledger: {error}"))?;
    if ledger.schema != 1 {
        return Err(format!(
            "unsupported branch task ledger schema {}",
            ledger.schema
        ));
    }
    validate_saved_task_ledger(&ledger)?;
    Ok(Some(ledger))
}

fn validate_saved_task_ledger(ledger: &SavedTaskLedger) -> Result<(), String> {
    let mut task_ids = std::collections::HashSet::new();
    for task in &ledger.tasks {
        validate_saved_task_id(&task.id)?;
        if !task_ids.insert(&task.id) {
            return Err("branch task ledger contains duplicate task IDs".to_owned());
        }
        let _ = (&task.title, &task.lifetime, task.started_at_unix_seconds);
        let mut repository_names = std::collections::HashSet::new();
        for repository in &task.repositories {
            if repository.name.is_empty()
                || repository.name.contains('\0')
                || repository.name.starts_with('/')
                || repository
                    .name
                    .split('/')
                    .any(|part| part.is_empty() || part == "." || part == "..")
                || repository.branch.is_empty()
                || repository.branch.contains('\0')
                || repository
                    .base_branch
                    .as_ref()
                    .is_some_and(|branch| branch.is_empty() || branch.contains('\0'))
                || !valid_commit_id(&repository.base_commit)
            {
                return Err("branch task ledger contains a malformed repository record".to_owned());
            }
            if !repository_names.insert(&repository.name) {
                return Err("branch task ledger contains duplicate repository links".to_owned());
            }
        }
    }
    Ok(())
}

fn validate_saved_task_id(task_id: &str) -> Result<(), String> {
    if task_id.is_empty()
        || task_id.len() > 64
        || task_id == "."
        || task_id == ".."
        || task_id.starts_with('-')
        || !task_id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
    {
        return Err("task ID is not a valid saved Vapor task identifier".to_owned());
    }
    Ok(())
}

fn valid_commit_id(value: &str) -> bool {
    matches!(value.len(), 40 | 64) && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn ordinary_merge_in_progress(git: &GitProvider, root: &Path) -> Result<bool, String> {
    let active = active_git_operations(git, root)?;
    if active.is_empty() {
        return Ok(false);
    }
    if active.as_slice() != ["MERGE_HEAD"] {
        return Err(format!(
            "Git operation '{}' is active; saved task merge actions require an ordinary merge",
            active[0]
        ));
    }
    Ok(true)
}

fn validate_saved_task_merge(
    git: &GitProvider,
    root: &Path,
    link: &SavedTaskMergeLink,
) -> Result<(String, String), String> {
    if !ordinary_merge_in_progress(git, root)? {
        return Err("no ordinary Git merge is in progress".to_owned());
    }
    let base_branch = link
        .base_branch
        .as_deref()
        .ok_or_else(|| "saved task has no recorded integration base".to_owned())?;
    let current_branch = current_branch_name(git, root)?;
    if current_branch != base_branch {
        return Err(
            "active merge is not on the saved task's exact base branch; no action was taken"
                .to_owned(),
        );
    }
    let base_commit = resolve_local_branch_tip(git, root, base_branch)?;
    if base_commit != link.base_commit {
        return Err(
            "saved task base commit no longer matches the current base branch; no action was taken"
                .to_owned(),
        );
    }
    let head = run_git_args(git, root, ["rev-parse", "--verify", "HEAD^{commit}"])?;
    if !head.status.success() || String::from_utf8_lossy(&head.stdout).trim() != base_commit {
        return Err(
            "active merge target does not equal the saved base branch tip; no action was taken"
                .to_owned(),
        );
    }
    let task_commit = resolve_local_branch_tip(git, root, &link.branch)?;
    if resolve_merge_head(git, root)? != task_commit {
        return Err(
            "active merge source does not match the saved task branch; no action was taken"
                .to_owned(),
        );
    }
    Ok((base_commit, task_commit))
}

fn current_branch_name(git: &GitProvider, root: &Path) -> Result<String, String> {
    let branch = run_git_args(git, root, ["symbolic-ref", "--quiet", "--short", "HEAD"])?;
    if !branch.status.success() {
        return Err("saved task merge requires a named current branch".to_owned());
    }
    Ok(String::from_utf8_lossy(&branch.stdout).trim().to_owned())
}

fn resolve_local_branch_tip(
    git: &GitProvider,
    root: &Path,
    branch: &str,
) -> Result<String, String> {
    if branch.is_empty() || branch.contains('\0') {
        return Err("saved task contains an invalid branch identity".to_owned());
    }
    let reference = format!("refs/heads/{branch}^{{commit}}");
    let tip = run_git_args(
        git,
        root,
        [
            "rev-parse",
            "--verify",
            "--end-of-options",
            reference.as_str(),
        ],
    )?;
    if !tip.status.success() {
        return Err(command_failure(
            "saved task branch does not resolve locally",
            &tip,
        ));
    }
    Ok(String::from_utf8_lossy(&tip.stdout).trim().to_owned())
}

fn local_branch_exists(git: &GitProvider, root: &Path, branch: &str) -> Result<bool, String> {
    if branch.is_empty() || branch.contains('\0') {
        return Err("saved task contains an invalid branch identity".to_owned());
    }
    let reference = format!("refs/heads/{branch}");
    let check = run_git_args(git, root, ["check-ref-format", reference.as_str()])?;
    if !check.status.success() {
        return Err("saved task contains an invalid local branch name".to_owned());
    }
    let exists = run_git_args(
        git,
        root,
        ["show-ref", "--quiet", "--verify", reference.as_str()],
    )?;
    match exists.status.code() {
        Some(0) => Ok(true),
        Some(1) => Ok(false),
        _ => Err(command_failure(
            "could not inspect saved task branch",
            &exists,
        )),
    }
}

fn resolve_merge_head(git: &GitProvider, root: &Path) -> Result<String, String> {
    let merge_head = run_git_args(
        git,
        root,
        ["rev-parse", "--verify", "--quiet", "MERGE_HEAD^{commit}"],
    )?;
    if !merge_head.status.success() {
        return Err("no Git merge is in progress in this repository".to_owned());
    }
    Ok(String::from_utf8_lossy(&merge_head.stdout)
        .trim()
        .to_owned())
}

/// Read a bounded staged or unstaged patch for an explicitly selected set of
/// repository-relative paths. Untracked files are reported by
/// [`inspect_local_changes`] and are intentionally not read into a diff.
pub fn inspect_diff(
    git: &GitProvider,
    repository_root: &Path,
    scope: GitDiffScope,
    paths: &[String],
) -> Result<GitDiffPreview, String> {
    validate_diff_paths(paths)?;

    let mut arguments = vec![
        OsString::from("-C"),
        repository_root.as_os_str().to_owned(),
        OsString::from("--no-pager"),
        OsString::from("--literal-pathspecs"),
        OsString::from("diff"),
        OsString::from("--no-ext-diff"),
        OsString::from("--no-textconv"),
        OsString::from("--no-color"),
    ];
    if scope == GitDiffScope::Staged {
        arguments.push(OsString::from("--cached"));
    }
    if !paths.is_empty() {
        arguments.push(OsString::from("--"));
        arguments.extend(paths.iter().map(OsString::from));
    }

    let output = git
        .run_output_bounded_for_identity(arguments, MAX_GIT_DIFF_PREVIEW_BYTES)
        .map_err(|error| {
            format!(
                "failed to run Git diff in {}: {error}",
                repository_root.display()
            )
        })?;
    if !output.status.success() && !output.truncated {
        return Err(format!(
            "could not read {} Git diff (Git exited with {})",
            match scope {
                GitDiffScope::Staged => "staged",
                GitDiffScope::Unstaged => "unstaged",
            },
            output.status
        ));
    }

    Ok(GitDiffPreview {
        patch: escape_diff_controls(&String::from_utf8_lossy(&output.stdout)),
        truncated: output.truncated,
    })
}

fn validate_diff_paths(paths: &[String]) -> Result<(), String> {
    if paths.len() > 256 {
        return Err("a diff preview can include at most 256 paths".to_owned());
    }
    let mut seen = std::collections::HashSet::new();
    for path in paths {
        let candidate = PathBuf::from(path);
        if path.is_empty()
            || path.len() > 4096
            || path.contains('\0')
            || path
                .split('/')
                .any(|component| component.is_empty() || component == "." || component == "..")
            || candidate.is_absolute()
            || candidate
                .components()
                .any(|component| !matches!(component, Component::Normal(_)))
        {
            return Err("diff paths must be normal repository-relative paths".to_owned());
        }
        if !seen.insert(path) {
            return Err("diff paths must not contain duplicates".to_owned());
        }
    }
    Ok(())
}

fn escape_diff_controls(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for character in text.chars() {
        if character == '\n' || character == '\t' {
            escaped.push(character);
        } else if character.is_control() {
            escaped.push_str(&format!("\\x{:02x}", character as u32));
        } else if matches!(
            character as u32,
            0x00ad | 0x061c | 0x180e | 0x200b..=0x200f | 0x202a..=0x202e
                | 0x2060..=0x2064 | 0x2066..=0x206f | 0xfeff
        ) {
            escaped.push_str(&format!("\\u{{{:x}}}", character as u32));
        } else {
            escaped.push(character);
        }
    }
    escaped
}

/// Inspect staged, unstaged, untracked, and conflicted paths without contacting
/// a remote or changing the index or worktree.
pub fn inspect_local_changes(
    git: &GitProvider,
    repository_root: &Path,
) -> Result<GitLocalChanges, String> {
    let output = run_git_args(
        git,
        repository_root,
        ["status", "--porcelain=v2", "-z", "--untracked-files=all"],
    )?;
    if !output.status.success() {
        return Err(command_failure("could not inspect Git changes", &output));
    }
    parse_local_changes(&output.stdout)
}

fn parse_local_changes(output: &[u8]) -> Result<GitLocalChanges, String> {
    let mut changes = GitLocalChanges::default();
    let mut records = output
        .split(|byte| *byte == 0)
        .filter(|record| !record.is_empty());

    while let Some(record) = records.next() {
        if record.starts_with(b"# ") {
            continue;
        }
        if let Some(path) = record.strip_prefix(b"? ") {
            let display = display_git_path(path);
            changes.untracked.push(display.clone());
            changes
                .paths
                .push(change_path(&[path], display, false, false, true, false));
            continue;
        }

        let (kind, field_count) = if record.starts_with(b"1 ") {
            (b'1', 9)
        } else if record.starts_with(b"2 ") {
            (b'2', 10)
        } else if record.starts_with(b"u ") {
            (b'u', 11)
        } else {
            return Err("Git returned an unrecognized porcelain v2 change record".to_owned());
        };
        let fields = record
            .splitn(field_count, |byte| *byte == b' ')
            .collect::<Vec<_>>();
        if fields.len() != field_count || fields[1].len() != 2 || fields[field_count - 1].is_empty()
        {
            return Err("Git returned a malformed porcelain v2 change record".to_owned());
        }
        let (display, identities) = if kind == b'2' {
            let original = records.next().ok_or_else(|| {
                "Git returned a rename record without its original path".to_owned()
            })?;
            let destination = fields[field_count - 1];
            if fields[field_count - 2].first() == Some(&b'C') {
                (
                    format!(
                        "{} (copied to) {}",
                        display_git_path(original),
                        display_git_path(destination)
                    ),
                    vec![destination],
                )
            } else {
                (
                    format!(
                        "{} -> {}",
                        display_git_path(original),
                        display_git_path(destination)
                    ),
                    vec![original, destination],
                )
            }
        } else {
            let path = fields[field_count - 1];
            (display_git_path(path), vec![path])
        };

        if kind == b'u' {
            changes.conflicted.push(display.clone());
            changes
                .paths
                .push(change_path(&identities, display, false, false, false, true));
            continue;
        }
        let staged = fields[1][0] != b'.';
        let unstaged = fields[1][1] != b'.';
        let untracked = false;
        if fields[1][0] != b'.' {
            changes.staged.push(display.clone());
        }
        if fields[1][1] != b'.' {
            changes.unstaged.push(display.clone());
        }
        changes.paths.push(change_path(
            &identities,
            display,
            staged,
            unstaged,
            untracked,
            false,
        ));
    }

    Ok(changes)
}

fn change_path(
    identities: &[&[u8]],
    display: String,
    staged: bool,
    unstaged: bool,
    untracked: bool,
    conflicted: bool,
) -> GitChangePath {
    let selectable = identities
        .iter()
        .all(|path| std::str::from_utf8(path).is_ok());
    let pathspecs = identities
        .iter()
        .filter_map(|path| std::str::from_utf8(path).ok().map(str::to_owned))
        .collect();
    let mut identity_bytes = Vec::new();
    for path in identities {
        identity_bytes.extend_from_slice(&(path.len() as u64).to_be_bytes());
        identity_bytes.extend_from_slice(path);
    }
    GitChangePath {
        id: format!("git-path-{}", hex_bytes(&identity_bytes)),
        display,
        pathspecs,
        selectable,
        staged,
        unstaged,
        untracked,
        conflicted,
    }
}

fn hex_bytes(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut output = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        output.push(HEX[(byte >> 4) as usize] as char);
        output.push(HEX[(byte & 0x0f) as usize] as char);
    }
    output
}

fn display_git_path(path: &[u8]) -> String {
    String::from_utf8_lossy(path)
        .chars()
        .flat_map(char::escape_default)
        .collect()
}

/// Inspect local and cached remote branch refs without contacting a remote or
/// changing repository state. Symbolic refs such as `origin/HEAD` are aliases,
/// not branches, and are omitted.
pub fn inspect_branch_refs(
    git: &GitProvider,
    repository_root: &Path,
) -> Result<GitBranchInventory, String> {
    let current = run_git(
        git,
        repository_root,
        ["symbolic-ref", "--quiet", "--short", "HEAD"],
    )?;
    let current = match current.status.code() {
        Some(0) => Some(String::from_utf8_lossy(&current.stdout).trim().to_owned()),
        Some(1) => None,
        _ => {
            return Err(command_failure(
                "could not inspect the current branch",
                &current,
            ));
        }
    };

    let refs = run_git(
        git,
        repository_root,
        [
            "for-each-ref",
            "--format=%(refname)%00%(symref)",
            "refs/heads",
            "refs/remotes",
        ],
    )?;
    if !refs.status.success() {
        return Err(command_failure(
            "could not list local and cached refs",
            &refs,
        ));
    }

    let mut inventory = GitBranchInventory {
        current,
        ..GitBranchInventory::default()
    };
    for record in String::from_utf8_lossy(&refs.stdout).lines() {
        let Some((reference, symbolic_target)) = record.split_once('\0') else {
            if !record.is_empty() {
                return Err("Git returned a malformed branch reference record".to_owned());
            }
            continue;
        };
        if !symbolic_target.is_empty() {
            continue;
        }
        if let Some(branch) = reference.strip_prefix("refs/heads/") {
            inventory.local.push(branch.to_owned());
        } else if let Some(branch) = reference.strip_prefix("refs/remotes/") {
            inventory.remote_tracking.push(branch.to_owned());
        } else if !reference.is_empty() {
            return Err(format!("Git returned an unexpected ref name: {reference}"));
        }
    }
    inventory.local.sort();
    inventory.remote_tracking.sort();
    Ok(inventory)
}

/// Create a local branch at `from` (or `HEAD`) without changing the checkout
/// or configuring an upstream. Branch names and start points are validated by
/// Git itself, and the start point is resolved to a commit before mutation.
pub fn create_local_branch(
    git: &GitProvider,
    repository_root: &Path,
    branch: &str,
    from: Option<&str>,
) -> Result<String, String> {
    validate_branch_name(git, repository_root, branch)?;
    let reference = format!("refs/heads/{branch}");
    let existing = run_git_args(
        git,
        repository_root,
        ["show-ref", "--verify", "--quiet", reference.as_str()],
    )?;
    if existing.status.success() {
        return Err(format!("local branch '{branch}' already exists"));
    }
    if existing.status.code() != Some(1) {
        return Err(command_failure(
            "could not inspect local branch refs",
            &existing,
        ));
    }

    let start_point = from.unwrap_or("HEAD");
    let revision = format!("{start_point}^{{commit}}");
    let resolved = run_git_args(
        git,
        repository_root,
        [
            "rev-parse",
            "--verify",
            "--end-of-options",
            revision.as_str(),
        ],
    )?;
    if !resolved.status.success() {
        return Err(command_failure(
            "start point must resolve to an existing commit",
            &resolved,
        ));
    }
    let commit = String::from_utf8_lossy(&resolved.stdout).trim().to_owned();
    if commit.is_empty() {
        return Err("Git returned an empty commit for the selected start point".to_owned());
    }
    let created = run_git_args(
        git,
        repository_root,
        ["branch", "--no-track", "--", branch, commit.as_str()],
    )?;
    if !created.status.success() {
        return Err(command_failure(
            "could not create the local branch",
            &created,
        ));
    }
    Ok(commit)
}

/// Switch to an existing local branch only when the worktree is clean and no
/// Git operation is in progress. Ignored files are protected from overwrite.
/// Returns `true` when the requested branch was already checked out.
pub fn checkout_local_branch(
    git: &GitProvider,
    repository_root: &Path,
    branch: &str,
) -> Result<bool, String> {
    validate_branch_name(git, repository_root, branch)?;
    ensure_no_git_operation_in_progress(git, repository_root)?;
    let reference = format!("refs/heads/{branch}");
    let exists = run_git_args(
        git,
        repository_root,
        ["show-ref", "--verify", "--quiet", reference.as_str()],
    )?;
    if !exists.status.success() {
        if exists.status.code() == Some(1) {
            return Err(format!("local branch '{branch}' does not exist"));
        }
        return Err(command_failure(
            "could not inspect local branch refs",
            &exists,
        ));
    }

    let status = run_git_args(
        git,
        repository_root,
        ["status", "--porcelain=v2", "-z", "--untracked-files=normal"],
    )?;
    if !status.status.success() {
        return Err(command_failure(
            "could not inspect worktree status",
            &status,
        ));
    }
    if !status.stdout.is_empty() {
        return Err(
            "worktree has uncommitted changes; commit or stash them before switching branches"
                .to_owned(),
        );
    }

    let current = run_git_args(
        git,
        repository_root,
        ["symbolic-ref", "--quiet", "--short", "HEAD"],
    )?;
    let current_branch = match current.status.code() {
        Some(0) => Some(String::from_utf8_lossy(&current.stdout).trim().to_owned()),
        Some(1) => None,
        _ => {
            return Err(command_failure(
                "could not inspect the current branch",
                &current,
            ));
        }
    };
    if current_branch.as_deref() == Some(branch) {
        return Ok(true);
    }

    let switched = run_git_args(
        git,
        repository_root,
        ["switch", "--no-overwrite-ignore", "--", branch],
    )?;
    if !switched.status.success() {
        return Err(command_failure(
            "could not switch to the existing local branch",
            &switched,
        ));
    }
    Ok(false)
}

/// Stage exactly the selected repository-relative paths. During a merge,
/// only currently conflicted paths may be staged, so unrelated work cannot be
/// pulled into the merge commit accidentally.
pub fn stage_paths(
    git: &GitProvider,
    repository_root: &Path,
    paths: &[String],
) -> Result<(), String> {
    validate_change_paths(paths)?;
    let active = active_git_operations(git, repository_root)?;
    if active.iter().any(|operation| *operation != "MERGE_HEAD") {
        return Err(format!(
            "Git operation '{}' is in progress; finish or abort it before staging paths",
            active
                .into_iter()
                .find(|operation| *operation != "MERGE_HEAD")
                .unwrap_or("unknown")
        ));
    }
    if active.contains(&"MERGE_HEAD") {
        let changes = inspect_local_changes(git, repository_root)?;
        for path in paths {
            if !changes.conflicted.iter().any(|conflict| conflict == path) {
                return Err(format!(
                    "during a merge, staging is limited to exact unresolved paths; '{path}' is not currently conflicted"
                ));
            }
        }
    }

    let mut arguments = vec![
        OsString::from("--literal-pathspecs"),
        OsString::from("add"),
        OsString::from("-A"),
        OsString::from("--"),
    ];
    arguments.extend(paths.iter().map(OsString::from));
    run_git_os_args(
        git,
        repository_root,
        arguments,
        "could not stage the selected paths",
    )
}

/// Unstage exactly the selected paths without changing worktree contents.
pub fn unstage_paths(
    git: &GitProvider,
    repository_root: &Path,
    paths: &[String],
) -> Result<(), String> {
    validate_change_paths(paths)?;
    ensure_no_git_operation_for_action(git, repository_root, "unstaging paths")?;
    run_git_with_paths(
        git,
        repository_root,
        ["reset", "--quiet", "HEAD"],
        paths,
        "could not unstage the selected paths",
    )
}

/// Commit only selected staged paths. Every selected path must have staged
/// content and no untracked or unstaged content; unrelated staged changes are
/// left in the index.
pub fn commit_paths(
    git: &GitProvider,
    repository_root: &Path,
    message: &str,
    paths: &[String],
) -> Result<(), String> {
    validate_change_paths(paths)?;
    if message.trim().is_empty() {
        return Err("commit message cannot be empty".to_owned());
    }
    ensure_no_git_operation_for_action(git, repository_root, "committing paths")?;

    let untracked = run_git_with_paths_output(
        git,
        repository_root,
        ["ls-files", "--others", "--exclude-standard", "-z"],
        paths,
    )?;
    if !untracked.status.success() {
        return Err(command_failure(
            "could not inspect untracked paths",
            &untracked,
        ));
    }
    if !untracked.stdout.is_empty() {
        return Err(
            "selected paths contain untracked files; stage every selected path before committing"
                .to_owned(),
        );
    }

    for path in paths {
        let staged = run_git_with_paths_output(
            git,
            repository_root,
            ["diff", "--cached", "--quiet"],
            std::slice::from_ref(path),
        )?;
        match staged.status.code() {
            Some(0) => {
                return Err(format!(
                    "selected path '{path}' has no staged changes; stage every selected path before committing"
                ));
            }
            Some(1) => {}
            _ => return Err(command_failure("could not inspect staged paths", &staged)),
        }
    }

    let unstaged = run_git_with_paths_output(
        git,
        repository_root,
        ["diff", "--quiet", "--ignore-submodules=dirty"],
        paths,
    )?;
    match unstaged.status.code() {
        Some(0) => {}
        Some(1) => {
            return Err(
                "selected paths have unstaged changes; stage the final contents before committing"
                    .to_owned(),
            );
        }
        _ => {
            return Err(command_failure(
                "could not inspect unstaged paths",
                &unstaged,
            ));
        }
    }

    let mut arguments = vec![
        OsString::from("--literal-pathspecs"),
        OsString::from("commit"),
        OsString::from("--only"),
        OsString::from("--message"),
        OsString::from(message),
        OsString::from("--"),
    ];
    arguments.extend(paths.iter().map(OsString::from));
    run_git_os_args(
        git,
        repository_root,
        arguments,
        "could not commit the selected paths",
    )
}

/// Read bounded base/ours/theirs conflict content for the current merge. This
/// does not contact a remote or mutate the index or worktree.
pub fn inspect_merge_conflicts(
    git: &GitProvider,
    repository_root: &Path,
) -> Result<Vec<GitMergeConflict>, String> {
    ensure_merge_only_operation(git, repository_root)?;
    let entries = unmerged_index_entries(git, repository_root)?;
    let mut paths = entries
        .iter()
        .map(|entry| entry.path.as_str())
        .collect::<Vec<_>>();
    paths.sort_unstable();
    paths.dedup();

    paths
        .into_iter()
        .map(|path| {
            let path_entries = entries
                .iter()
                .filter(|entry| entry.path == path)
                .collect::<Vec<_>>();
            let side = |stage| {
                path_entries
                    .iter()
                    .find(|entry| entry.stage == stage)
                    .map(|entry| read_conflict_side(git, repository_root, entry))
                    .transpose()
            };
            Ok(GitMergeConflict {
                path: path.to_owned(),
                base: side(1)?,
                ours: side(2)?,
                theirs: side(3)?,
            })
        })
        .collect()
}

/// Resolve one exact merge-conflict path by selecting ours or theirs, staging
/// only that path. It deliberately does not commit or continue the merge.
pub fn resolve_merge_conflict(
    git: &GitProvider,
    repository_root: &Path,
    path: &str,
    choice: GitConflictChoice,
) -> Result<(), String> {
    validate_change_paths(&[path.to_owned()])?;
    ensure_merge_only_operation(git, repository_root)?;
    let entries = unmerged_index_entries(git, repository_root)?;
    let path_entries = entries
        .iter()
        .filter(|entry| entry.path == path)
        .collect::<Vec<_>>();
    if path_entries.is_empty() {
        return Err(format!("'{path}' is not an unresolved merge path"));
    }

    let selected_stage = match choice {
        GitConflictChoice::Ours => 2,
        GitConflictChoice::Theirs => 3,
    };
    if path_entries
        .iter()
        .any(|entry| entry.stage == selected_stage)
    {
        let side = match choice {
            GitConflictChoice::Ours => "--ours",
            GitConflictChoice::Theirs => "--theirs",
        };
        run_git_with_paths(
            git,
            repository_root,
            ["checkout", side],
            &[path.to_owned()],
            "could not select the conflict side",
        )?;
        run_git_with_paths(
            git,
            repository_root,
            ["add", "-A"],
            &[path.to_owned()],
            "could not stage the selected resolution",
        )
    } else {
        run_git_with_paths(
            git,
            repository_root,
            ["rm", "--force"],
            &[path.to_owned()],
            "could not select the deleted side",
        )
    }
}

fn ensure_merge_only_operation(git: &GitProvider, repository_root: &Path) -> Result<(), String> {
    let active = active_git_operations(git, repository_root)?;
    if !active.iter().any(|operation| *operation == "MERGE_HEAD") {
        return Err("no Git merge is in progress in this repository".to_owned());
    }
    if let Some(operation) = active.iter().find(|operation| **operation != "MERGE_HEAD") {
        return Err(format!(
            "Git operation '{operation}' is also in progress; conflict resolution supports only a merge"
        ));
    }
    Ok(())
}

fn unmerged_index_entries(
    git: &GitProvider,
    repository_root: &Path,
) -> Result<Vec<UnmergedIndexEntry>, String> {
    let output = run_git(git, repository_root, ["ls-files", "--unmerged", "-z"])?;
    if !output.status.success() {
        return Err(command_failure(
            "could not inspect merge conflicts",
            &output,
        ));
    }

    let mut entries = Vec::new();
    for record in output
        .stdout
        .split(|byte| *byte == 0)
        .filter(|record| !record.is_empty())
    {
        let Some(separator) = record.iter().position(|byte| *byte == b'\t') else {
            return Err("Git returned a malformed unmerged-index record".to_owned());
        };
        let (metadata, path_with_separator) = record.split_at(separator);
        let path = &path_with_separator[1..];
        let metadata = std::str::from_utf8(metadata)
            .map_err(|_| "Git returned non-UTF-8 conflict metadata".to_owned())?;
        let mut fields = metadata.split_ascii_whitespace();
        let mode = fields
            .next()
            .ok_or_else(|| "Git returned a conflict without a file mode".to_owned())?;
        if !matches!(mode, "100644" | "100755" | "120000" | "160000") {
            return Err(format!("Git returned unsupported conflict mode '{mode}'"));
        }
        let object = fields
            .next()
            .ok_or_else(|| "Git returned a conflict without an object ID".to_owned())?;
        let stage = fields
            .next()
            .and_then(|stage| stage.parse::<u8>().ok())
            .filter(|stage| (1..=3).contains(stage))
            .ok_or_else(|| "Git returned an invalid conflict stage".to_owned())?;
        if fields.next().is_some() {
            return Err("Git returned a malformed conflict stage record".to_owned());
        }
        let path = std::str::from_utf8(path)
            .map_err(|_| "a merge conflict path is not UTF-8 and cannot be selected".to_owned())?
            .to_owned();
        validate_change_paths(std::slice::from_ref(&path))?;
        if entries
            .iter()
            .any(|entry: &UnmergedIndexEntry| entry.path == path && entry.stage == stage)
        {
            return Err("Git returned a duplicate conflict stage for one path".to_owned());
        }
        entries.push(UnmergedIndexEntry {
            object: object.to_owned(),
            mode: mode.to_owned(),
            stage,
            path,
        });
    }
    Ok(entries)
}

fn read_conflict_side(
    git: &GitProvider,
    repository_root: &Path,
    entry: &UnmergedIndexEntry,
) -> Result<GitConflictSidePreview, String> {
    if !matches!(entry.object.len(), 40 | 64)
        || !entry.object.bytes().all(|byte| byte.is_ascii_hexdigit())
    {
        return Err("Git returned an invalid conflict object ID".to_owned());
    }

    if entry.mode == "160000" {
        // A gitlink names a commit in the submodule's object database. It is
        // normal for that commit not to be present in the superproject's
        // database, so do not pass it to `cat-file` or interpret it as a blob.
        return Ok(GitConflictSidePreview {
            kind: GitConflictSideKind::SubmoduleCommit,
            object_id: Some(entry.object.clone()),
            text: None,
            byte_len: 0,
            binary: false,
            too_large: false,
        });
    }

    let object_type = run_git_args(
        git,
        repository_root,
        ["cat-file", "-t", entry.object.as_str()],
    )?;
    if !object_type.status.success() {
        return Err(command_failure(
            "could not confirm a conflict side object type",
            &object_type,
        ));
    }
    if String::from_utf8_lossy(&object_type.stdout).trim() != "blob" {
        return Err("Git returned a non-blob object for a file conflict side".to_owned());
    }

    let size_output = run_git_args(
        git,
        repository_root,
        ["cat-file", "-s", entry.object.as_str()],
    )?;
    if !size_output.status.success() {
        return Err(command_failure(
            "could not inspect a conflict side",
            &size_output,
        ));
    }
    let byte_len = String::from_utf8_lossy(&size_output.stdout)
        .trim()
        .parse::<usize>()
        .map_err(|_| "Git returned an invalid conflict blob size".to_owned())?;
    if byte_len > MAX_GIT_CONFLICT_SIDE_BYTES {
        return Ok(GitConflictSidePreview {
            kind: GitConflictSideKind::Blob,
            object_id: None,
            text: None,
            byte_len,
            binary: false,
            too_large: true,
        });
    }

    let arguments = vec![
        OsString::from("-C"),
        repository_root.as_os_str().to_owned(),
        OsString::from("cat-file"),
        OsString::from("blob"),
        OsString::from(&entry.object),
    ];
    let blob = git
        .run_output_bounded_for_identity(arguments, MAX_GIT_CONFLICT_SIDE_BYTES + 1)
        .map_err(|error| format!("failed to read a merge conflict side: {error}"))?;
    if !blob.status.success() || blob.truncated {
        return Err("could not read a bounded merge conflict side".to_owned());
    }
    let content = match std::str::from_utf8(&blob.stdout) {
        Ok(content) if !blob.stdout.contains(&0) => Some(escape_diff_controls(content)),
        _ => None,
    };
    Ok(GitConflictSidePreview {
        kind: GitConflictSideKind::Blob,
        object_id: None,
        binary: content.is_none(),
        text: content,
        byte_len,
        too_large: false,
    })
}

fn validate_change_paths(paths: &[String]) -> Result<(), String> {
    if paths.is_empty() {
        return Err("select at least one repository-relative path".to_owned());
    }
    if paths.len() > 256 {
        return Err("select at most 256 repository-relative paths".to_owned());
    }
    let mut seen = std::collections::HashSet::new();
    for path in paths {
        let candidate = PathBuf::from(path);
        if path.is_empty()
            || path.len() > 4096
            || path.contains('\0')
            || path
                .split('/')
                .any(|component| component.is_empty() || component == "." || component == "..")
            || candidate.is_absolute()
            || candidate
                .components()
                .any(|component| !matches!(component, Component::Normal(_)))
        {
            return Err(format!(
                "path '{path}' must be a normal repository-relative path"
            ));
        }
        if !seen.insert(path) {
            return Err(format!("path '{path}' was selected more than once"));
        }
    }
    Ok(())
}

fn active_git_operations(
    git: &GitProvider,
    repository_root: &Path,
) -> Result<Vec<&'static str>, String> {
    let markers = [
        "MERGE_HEAD",
        "CHERRY_PICK_HEAD",
        "REVERT_HEAD",
        "REBASE_HEAD",
        "rebase-merge",
        "rebase-apply",
        "sequencer",
    ];
    let mut active = Vec::new();
    for marker in markers {
        let output = run_git_args(git, repository_root, ["rev-parse", "--git-path", marker])?;
        if !output.status.success() {
            return Err(command_failure(
                "could not inspect Git operation state",
                &output,
            ));
        }
        let path = PathBuf::from(String::from_utf8_lossy(&output.stdout).trim());
        let path = if path.is_absolute() {
            path
        } else {
            repository_root.join(path)
        };
        if path.exists() {
            active.push(marker);
        }
    }
    Ok(active)
}

fn ensure_no_git_operation_for_action(
    git: &GitProvider,
    repository_root: &Path,
    action: &str,
) -> Result<(), String> {
    if let Some(operation) = active_git_operations(git, repository_root)?.first() {
        return Err(format!(
            "Git operation '{operation}' is in progress; finish or abort it before {action}"
        ));
    }
    Ok(())
}

fn run_git_os_args(
    git: &GitProvider,
    root: &Path,
    arguments: Vec<OsString>,
    context: &str,
) -> Result<(), String> {
    let mut command = vec![OsString::from("-C"), root.as_os_str().to_owned()];
    command.extend(arguments);
    let output = git
        .run_for_identity(command)
        .map_err(|error| format!("failed to run Git in {}: {error}", root.display()))?;
    if output.status.success() {
        Ok(())
    } else {
        Err(command_failure(context, &output))
    }
}

fn run_git_with_paths<const N: usize>(
    git: &GitProvider,
    root: &Path,
    arguments: [&str; N],
    paths: &[String],
    context: &str,
) -> Result<(), String> {
    let output = run_git_with_paths_output(git, root, arguments, paths)?;
    if output.status.success() {
        Ok(())
    } else {
        Err(command_failure(context, &output))
    }
}

fn run_git_with_paths_output<const N: usize>(
    git: &GitProvider,
    root: &Path,
    arguments: [&str; N],
    paths: &[String],
) -> Result<std::process::Output, String> {
    let mut command = vec![OsString::from("-C"), root.as_os_str().to_owned()];
    command.push(OsString::from("--literal-pathspecs"));
    command.extend(arguments.into_iter().map(OsString::from));
    command.push(OsString::from("--"));
    command.extend(paths.iter().map(OsString::from));
    git.run_for_identity(command)
        .map_err(|error| format!("failed to run Git in {}: {error}", root.display()))
}

fn validate_branch_name(
    git: &GitProvider,
    repository_root: &Path,
    branch: &str,
) -> Result<(), String> {
    if branch.trim().is_empty() || branch.len() > 1024 {
        return Err("branch name must contain between 1 and 1024 bytes".to_owned());
    }
    let output = run_git_args(
        git,
        repository_root,
        ["check-ref-format", "--branch", branch],
    )?;
    if !output.status.success() {
        return Err(format!("'{branch}' is not a valid Git branch name"));
    }
    Ok(())
}

fn ensure_no_git_operation_in_progress(
    git: &GitProvider,
    repository_root: &Path,
) -> Result<(), String> {
    for marker in [
        "MERGE_HEAD",
        "CHERRY_PICK_HEAD",
        "REVERT_HEAD",
        "REBASE_HEAD",
        "rebase-merge",
        "rebase-apply",
        "sequencer",
    ] {
        let output = run_git_args(git, repository_root, ["rev-parse", "--git-path", marker])?;
        if !output.status.success() {
            return Err(command_failure(
                "could not inspect Git operation state",
                &output,
            ));
        }
        let path = Path::new(String::from_utf8_lossy(&output.stdout).trim()).to_path_buf();
        let path = if path.is_absolute() {
            path
        } else {
            repository_root.join(path)
        };
        if path.exists() {
            return Err(format!(
                "Git operation '{marker}' is in progress; finish or abort it before switching branches"
            ));
        }
    }
    Ok(())
}

fn run_git_args<const N: usize>(
    git: &GitProvider,
    root: &Path,
    arguments: [&str; N],
) -> Result<std::process::Output, String> {
    let mut command = vec![OsString::from("-C"), root.as_os_str().to_owned()];
    command.extend(arguments.into_iter().map(OsString::from));
    git.run_for_identity(command)
        .map_err(|error| format!("failed to run Git in {}: {error}", root.display()))
}

fn run_git<const N: usize>(
    git: &GitProvider,
    root: &Path,
    arguments: [&str; N],
) -> Result<std::process::Output, String> {
    let mut command = vec![OsString::from("-C"), root.as_os_str().to_owned()];
    command.extend(arguments.into_iter().map(OsString::from));
    git.run_for_identity(command)
        .map_err(|error| format!("failed to run Git in {}: {error}", root.display()))
}

fn command_failure(context: &str, output: &std::process::Output) -> String {
    let detail = String::from_utf8_lossy(&output.stderr)
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    if detail.is_empty() {
        format!("{context} (Git exited with {})", output.status)
    } else {
        format!("{context}: {detail}")
    }
}

#[cfg(test)]
mod tests {
    use crate::git_provider::{self, GitProvider};
    use std::{fs, path::Path};
    use tempfile::TempDir;

    fn repository() -> (TempDir, GitProvider) {
        let directory = tempfile::tempdir().expect("create repository fixture");
        let root = directory.path();
        let git = git_provider::resolve().expect("resolve system Git");
        git_in(&git, root, ["init", "--quiet", "-b", "main"]);
        git_in(&git, root, ["config", "user.name", "Vapor Test"]);
        git_in(
            &git,
            root,
            ["config", "user.email", "vapor-test@example.invalid"],
        );
        fs::write(root.join("tracked.txt"), "fixture\n").expect("write tracked fixture");
        git_in(&git, root, ["add", "tracked.txt"]);
        git_in(&git, root, ["commit", "--quiet", "-m", "fixture"]);
        (directory, git)
    }

    fn git_in<const N: usize>(git: &GitProvider, root: &Path, args: [&str; N]) {
        let mut command = vec!["-C".into(), root.as_os_str().to_owned()];
        command.extend(args.into_iter().map(Into::into));
        let result = git.run_for_identity(command).expect("run fixture Git");
        assert!(
            result.status.success(),
            "fixture Git command failed: {result:?}"
        );
    }

    #[test]
    fn branch_inventory_is_shared_read_only_and_omits_symbolic_remote_head() {
        let (directory, git) = repository();
        let root = directory.path();
        git_in(&git, root, ["branch", "feature/example"]);
        git_in(
            &git,
            root,
            ["update-ref", "refs/remotes/origin/main", "HEAD"],
        );
        git_in(
            &git,
            root,
            [
                "symbolic-ref",
                "refs/remotes/origin/HEAD",
                "refs/remotes/origin/main",
            ],
        );

        let inventory = super::inspect_branch_refs(&git, root).expect("inspect branch refs");

        assert_eq!(inventory.current.as_deref(), Some("main"));
        assert_eq!(inventory.local, ["feature/example", "main"]);
        assert_eq!(inventory.remote_tracking, ["origin/main"]);
        assert!(!root.join(".git/FETCH_HEAD").exists());
    }

    #[test]
    fn create_local_branch_creates_untracked_ref_without_switching() {
        let (directory, git) = repository();
        let root = directory.path();

        let commit =
            super::create_local_branch(&git, root, "feature/shared", None).expect("create branch");

        let inventory = super::inspect_branch_refs(&git, root).expect("inspect refs");
        assert_eq!(inventory.current.as_deref(), Some("main"));
        assert!(
            inventory
                .local
                .iter()
                .any(|branch| branch == "feature/shared")
        );
        let head = git_in_output(&git, root, ["rev-parse", "HEAD"]);
        assert_eq!(commit, String::from_utf8_lossy(&head.stdout).trim());
        let upstream = git_in_output(
            &git,
            root,
            [
                "for-each-ref",
                "--format=%(upstream)",
                "refs/heads/feature/shared",
            ],
        );
        assert!(String::from_utf8_lossy(&upstream.stdout).trim().is_empty());
    }

    #[test]
    fn create_local_branch_rejects_bad_names_duplicates_and_unresolvable_start_points() {
        let (directory, git) = repository();
        let root = directory.path();

        assert!(super::create_local_branch(&git, root, "bad name", None).is_err());
        assert!(
            super::create_local_branch(&git, root, "main", None)
                .expect_err("duplicate branch")
                .contains("already exists")
        );
        assert!(
            super::create_local_branch(&git, root, "feature/missing", Some("missing-ref"))
                .expect_err("missing start point")
                .contains("start point")
        );
        assert!(!root.join(".git/refs/heads/feature/missing").exists());
    }

    #[test]
    fn checkout_local_branch_requires_clean_worktree_and_existing_local_ref() {
        let (directory, git) = repository();
        let root = directory.path();
        git_in(&git, root, ["branch", "feature/ready"]);

        assert!(
            super::checkout_local_branch(&git, root, "origin/main")
                .expect_err("remote only branch")
                .contains("local branch")
        );
        fs::write(root.join("untracked.txt"), "keep me\n").expect("write untracked file");
        assert!(
            super::checkout_local_branch(&git, root, "feature/ready")
                .expect_err("dirty worktree")
                .contains("uncommitted changes")
        );
        assert!(root.join("untracked.txt").exists());
        fs::remove_file(root.join("untracked.txt")).expect("remove test file");

        assert!(
            !super::checkout_local_branch(&git, root, "feature/ready")
                .expect("checkout clean worktree")
        );
        assert_eq!(
            super::inspect_branch_refs(&git, root)
                .expect("inspect refs")
                .current
                .as_deref(),
            Some("feature/ready")
        );
        assert!(
            super::checkout_local_branch(&git, root, "feature/ready")
                .expect("same branch is a no-op")
        );
    }

    #[test]
    fn shared_merge_conflict_api_inspects_sides_and_resolves_one_path() {
        let (directory, git) = repository();
        let root = directory.path();
        git_in(&git, root, ["switch", "-c", "feature/conflict"]);
        fs::write(root.join("tracked.txt"), "theirs\n").expect("edit feature side");
        git_in(&git, root, ["commit", "--quiet", "-am", "theirs"]);
        git_in(&git, root, ["switch", "main"]);
        fs::write(root.join("tracked.txt"), "ours\n").expect("edit main side");
        git_in(&git, root, ["commit", "--quiet", "-am", "ours"]);
        let merge = git_in_output(&git, root, ["merge", "--no-edit", "feature/conflict"]);
        assert!(
            !merge.status.success(),
            "fixture should have a merge conflict"
        );

        let conflicts = super::inspect_merge_conflicts(&git, root).expect("inspect conflicts");
        assert_eq!(conflicts.len(), 1);
        assert_eq!(conflicts[0].path, "tracked.txt");
        assert_eq!(
            conflicts[0].base.as_ref().unwrap().text.as_deref(),
            Some("fixture\n")
        );
        assert_eq!(
            conflicts[0].ours.as_ref().unwrap().text.as_deref(),
            Some("ours\n")
        );
        assert_eq!(
            conflicts[0].theirs.as_ref().unwrap().text.as_deref(),
            Some("theirs\n")
        );

        super::resolve_merge_conflict(&git, root, "tracked.txt", super::GitConflictChoice::Theirs)
            .expect("resolve from the shared API");
        let changes = super::inspect_local_changes(&git, root).expect("inspect resolved paths");
        assert!(changes.conflicted.is_empty());
        assert_eq!(changes.staged, ["tracked.txt"]);
        assert_eq!(
            fs::read_to_string(root.join("tracked.txt")).unwrap(),
            "theirs\n"
        );
    }

    #[test]
    fn shared_merge_conflict_api_rejects_non_conflicts_and_non_merge_operations() {
        let (directory, git) = repository();
        let root = directory.path();

        assert!(
            super::inspect_merge_conflicts(&git, root)
                .expect_err("inspection requires an active merge")
                .contains("no Git merge")
        );
        assert!(
            super::resolve_merge_conflict(
                &git,
                root,
                "tracked.txt",
                super::GitConflictChoice::Ours
            )
            .expect_err("resolution requires an active merge")
            .contains("no Git merge")
        );
    }

    #[test]
    fn shared_merge_conflict_api_reports_submodule_commit_sides_without_blob_reads() {
        let (directory, git) = repository();
        let root = directory.path();

        // Model a superproject gitlink without requiring a populated submodule
        // checkout. The index mode carries the submodule identity; its commit
        // may not exist in the superproject's object database.
        let base =
            String::from_utf8_lossy(&git_in_output(&git, root, ["rev-parse", "HEAD"]).stdout)
                .trim()
                .to_owned();
        git_in(
            &git,
            root,
            [
                "update-index",
                "--add",
                "--cacheinfo",
                &format!("160000,{base},submodule"),
            ],
        );
        git_in(&git, root, ["commit", "--quiet", "-m", "base gitlink"]);

        git_in(&git, root, ["switch", "-c", "feature/submodule"]);
        fs::write(root.join("tracked.txt"), "feature side\n").expect("edit feature side");
        git_in(&git, root, ["commit", "--quiet", "-am", "feature content"]);
        let theirs =
            String::from_utf8_lossy(&git_in_output(&git, root, ["rev-parse", "HEAD"]).stdout)
                .trim()
                .to_owned();
        git_in(
            &git,
            root,
            [
                "update-index",
                "--add",
                "--cacheinfo",
                &format!("160000,{theirs},submodule"),
            ],
        );
        git_in(&git, root, ["commit", "--quiet", "-m", "feature gitlink"]);

        git_in(&git, root, ["switch", "main"]);
        fs::write(root.join("tracked.txt"), "ours side\n").expect("edit ours side");
        git_in(&git, root, ["commit", "--quiet", "-am", "ours content"]);
        let ours =
            String::from_utf8_lossy(&git_in_output(&git, root, ["rev-parse", "HEAD"]).stdout)
                .trim()
                .to_owned();
        git_in(
            &git,
            root,
            [
                "update-index",
                "--add",
                "--cacheinfo",
                &format!("160000,{ours},submodule"),
            ],
        );
        git_in(&git, root, ["commit", "--quiet", "-m", "ours gitlink"]);

        let merge = git_in_output(&git, root, ["merge", "--no-edit", "feature/submodule"]);
        assert!(!merge.status.success(), "fixture should conflict");

        let conflicts = super::inspect_merge_conflicts(&git, root)
            .expect("submodule conflict must not abort conflict inspection");
        let conflict = conflicts
            .iter()
            .find(|conflict| conflict.path == "submodule")
            .expect("submodule conflict should be listed");
        for (side, expected_id) in [
            (conflict.base.as_ref(), &base),
            (conflict.ours.as_ref(), &ours),
            (conflict.theirs.as_ref(), &theirs),
        ] {
            let side = side.expect("gitlink side is present");
            assert_eq!(side.kind, super::GitConflictSideKind::SubmoduleCommit);
            assert_eq!(side.object_id.as_deref(), Some(expected_id.as_str()));
            assert!(side.text.is_none());
            assert!(!side.binary);
            assert!(!side.too_large);
        }
    }

    #[test]
    fn stage_and_unstage_paths_preserve_unselected_work_and_file_contents() {
        let (directory, git) = repository();
        let root = directory.path();
        fs::write(root.join("other.txt"), "other\n").expect("write second fixture");
        git_in(&git, root, ["add", "other.txt"]);
        git_in(&git, root, ["commit", "--quiet", "-m", "second fixture"]);
        fs::write(root.join("tracked.txt"), "selected edit\n").expect("edit selected file");
        fs::write(root.join("other.txt"), "unselected edit\n").expect("edit other file");

        super::stage_paths(&git, root, &["tracked.txt".to_owned()]).expect("stage selected path");
        let changes = super::inspect_local_changes(&git, root).expect("inspect staged paths");
        assert_eq!(changes.staged, ["tracked.txt"]);
        assert_eq!(changes.unstaged, ["other.txt"]);

        super::unstage_paths(&git, root, &["tracked.txt".to_owned()])
            .expect("unstage selected path");
        let changes = super::inspect_local_changes(&git, root).expect("inspect unstaged paths");
        assert!(changes.staged.is_empty());
        assert_eq!(changes.unstaged, ["other.txt", "tracked.txt"]);
        assert_eq!(
            fs::read_to_string(root.join("tracked.txt")).unwrap(),
            "selected edit\n"
        );
    }

    #[test]
    fn commit_selected_paths_preserves_other_staged_changes() {
        let (directory, git) = repository();
        let root = directory.path();
        fs::write(root.join("other.txt"), "other\n").expect("write second fixture");
        git_in(&git, root, ["add", "other.txt"]);
        git_in(&git, root, ["commit", "--quiet", "-m", "second fixture"]);
        fs::write(root.join("tracked.txt"), "selected edit\n").expect("edit selected file");
        fs::write(root.join("other.txt"), "other edit\n").expect("edit other file");
        git_in(&git, root, ["add", "--", "tracked.txt", "other.txt"]);

        super::commit_paths(&git, root, "selected commit", &["tracked.txt".to_owned()])
            .expect("commit selected path");

        let committed = git_in_output(&git, root, ["show", "HEAD:tracked.txt"]);
        assert_eq!(
            String::from_utf8_lossy(&committed.stdout),
            "selected edit\n"
        );
        let still_staged = git_in_output(&git, root, ["diff", "--cached", "--name-only"]);
        assert_eq!(
            String::from_utf8_lossy(&still_staged.stdout).trim(),
            "other.txt"
        );
    }

    #[test]
    fn selected_commit_rejects_untracked_paths_and_invalid_selections() {
        let (directory, git) = repository();
        let root = directory.path();
        fs::write(root.join("new.txt"), "new\n").expect("write untracked file");
        assert!(super::stage_paths(&git, root, &[]).is_err());
        assert!(super::stage_paths(&git, root, &["../outside".to_owned()]).is_err());
        assert!(super::stage_paths(&git, root, &["same".into(), "same".into()]).is_err());
        assert!(
            super::commit_paths(&git, root, "commit", &["new.txt".to_owned()])
                .expect_err("untracked path is not commit-ready")
                .contains("untracked")
        );
        assert!(super::commit_paths(&git, root, "  ", &["tracked.txt".to_owned()]).is_err());
        assert!(root.join("new.txt").exists());
    }

    fn git_in_output<const N: usize>(
        git: &GitProvider,
        root: &Path,
        args: [&str; N],
    ) -> std::process::Output {
        let mut command = vec!["-C".into(), root.as_os_str().to_owned()];
        command.extend(args.into_iter().map(Into::into));
        git.run_for_identity(command).expect("run fixture Git")
    }
}

#[cfg(test)]
mod local_change_tests {
    use super::{inspect_local_changes, parse_local_changes};
    use crate::git_provider;
    use std::{fs, path::Path};

    #[test]
    fn parses_staged_unstaged_untracked_and_conflicted_paths() {
        let output = b"1 M. N... 100644 100644 100644 aaaaaaa bbbbbbb staged.txt\0\
1 .M N... 100644 100644 100644 aaaaaaa bbbbbbb unstaged.txt\0\
? new file.txt\0\
u UU N... 100644 100644 100644 100644 aaaaaaa bbbbbbb ccccccc conflict.txt\0";

        let changes = parse_local_changes(output).expect("parse porcelain v2 status");

        assert_eq!(changes.staged, ["staged.txt"]);
        assert_eq!(changes.unstaged, ["unstaged.txt"]);
        assert_eq!(changes.untracked, ["new file.txt"]);
        assert_eq!(changes.conflicted, ["conflict.txt"]);
        assert!(!changes.is_empty());
    }

    #[test]
    fn malformed_rename_status_is_rejected() {
        let error =
            parse_local_changes(b"2 R. N... 100644 100644 100644 aaaaaaa bbbbbbb R100 new.txt\0")
                .expect_err("rename record requires its original path");

        assert!(error.contains("without its original path"));
    }

    #[test]
    fn rename_keeps_both_git_path_identities_separate_from_its_label() {
        let changes = parse_local_changes(
            b"2 R. N... 100644 100644 100644 aaaaaaa bbbbbbb R100 new name.txt\0old name.txt\0",
        )
        .expect("parse rename status");

        let path = &changes.paths[0];
        assert_eq!(path.display, "old name.txt -> new name.txt");
        assert_eq!(path.pathspecs, ["old name.txt", "new name.txt"]);
        assert!(path.selectable);
        assert!(path.staged);
        assert!(!path.unstaged);
        assert_eq!(changes.staged, ["old name.txt -> new name.txt"]);
    }

    #[test]
    fn copy_uses_only_the_destination_as_the_mutation_identity() {
        let changes = parse_local_changes(
            b"2 C. N... 100644 100644 100644 aaaaaaa bbbbbbb C100 copied.txt\0source.txt\0",
        )
        .expect("parse copy status");

        let path = &changes.paths[0];
        assert_eq!(path.display, "source.txt (copied to) copied.txt");
        assert_eq!(path.pathspecs, ["copied.txt"]);
        assert!(path.staged);
        assert!(!path.unstaged);
    }

    #[test]
    fn control_characters_remain_exact_in_git_identity_while_display_is_escaped() {
        let changes = parse_local_changes(b"? tab\tname.txt\0")
            .expect("parse untracked control-character path");

        let path = &changes.paths[0];
        assert_eq!(path.display, "tab\\tname.txt");
        assert_eq!(path.pathspecs, ["tab\tname.txt"]);
        assert!(path.selectable);
    }

    #[test]
    #[cfg(unix)]
    fn non_utf8_git_paths_are_visible_but_not_selectable() {
        let changes =
            parse_local_changes(b"? bad-\xff-name\0").expect("parse non-UTF-8 untracked path");

        let path = &changes.paths[0];
        assert!(!path.selectable);
        assert!(path.pathspecs.is_empty());
        assert!(path.display.contains("\\u{fffd}"));
    }

    #[test]
    fn inspection_reports_real_local_changes_without_mutating_the_worktree() {
        let directory = tempfile::tempdir().expect("create repository fixture");
        let root = directory.path();
        let git = git_provider::resolve().expect("resolve system Git");
        git_in(&git, root, ["init", "--quiet", "-b", "main"]);
        git_in(&git, root, ["config", "user.name", "Vapor Test"]);
        git_in(
            &git,
            root,
            ["config", "user.email", "vapor@example.invalid"],
        );
        fs::write(root.join("tracked.txt"), "initial\n").expect("write tracked fixture");
        git_in(&git, root, ["add", "tracked.txt"]);
        git_in(&git, root, ["commit", "--quiet", "-m", "initial"]);
        fs::write(root.join("tracked.txt"), "changed\n").expect("modify tracked fixture");
        fs::write(root.join("new.txt"), "untracked\n").expect("write untracked fixture");

        let changes = inspect_local_changes(&git, root).expect("inspect local changes");

        assert_eq!(changes.unstaged, ["tracked.txt"]);
        assert_eq!(changes.untracked, ["new.txt"]);
        assert!(changes.staged.is_empty());
        assert!(changes.conflicted.is_empty());
        assert_eq!(
            fs::read_to_string(root.join("tracked.txt")).unwrap(),
            "changed\n"
        );
        assert_eq!(
            fs::read_to_string(root.join("new.txt")).unwrap(),
            "untracked\n"
        );
    }

    fn git_in<const N: usize>(
        git: &crate::git_provider::GitProvider,
        root: &Path,
        args: [&str; N],
    ) {
        let mut command = vec!["-C".to_owned(), root.display().to_string()];
        command.extend(args.into_iter().map(str::to_owned));
        assert!(git.run(command).expect("run fixture Git").success());
    }
}

#[cfg(test)]
mod diff_preview_tests {
    use super::{GitDiffScope, MAX_GIT_DIFF_PREVIEW_BYTES, inspect_diff, validate_diff_paths};
    use crate::git_provider;
    use std::{fs, path::Path};

    #[test]
    fn diff_preview_separates_staged_and_unstaged_changes_without_mutation() {
        let directory = tempfile::tempdir().expect("create repository fixture");
        let root = directory.path();
        let git = git_provider::resolve().expect("resolve system Git");
        git_in(&git, root, ["init", "--quiet", "-b", "main"]);
        git_in(&git, root, ["config", "user.name", "Vapor Test"]);
        git_in(
            &git,
            root,
            ["config", "user.email", "vapor@example.invalid"],
        );
        fs::write(root.join("tracked.txt"), "base\n").expect("write tracked fixture");
        git_in(&git, root, ["add", "tracked.txt"]);
        git_in(&git, root, ["commit", "--quiet", "-m", "initial"]);
        fs::write(root.join("tracked.txt"), "staged\n").expect("stage first edit");
        git_in(&git, root, ["add", "tracked.txt"]);
        fs::write(root.join("tracked.txt"), "unstaged\n").expect("write second edit");
        fs::write(root.join("new.txt"), "untracked\n").expect("write untracked fixture");

        let staged =
            inspect_diff(&git, root, GitDiffScope::Staged, &[]).expect("inspect staged patch");
        let unstaged =
            inspect_diff(&git, root, GitDiffScope::Unstaged, &[]).expect("inspect unstaged patch");
        let changes = super::inspect_local_changes(&git, root).expect("inspect status");

        assert!(staged.patch.contains("+staged"));
        assert!(!staged.patch.contains("+unstaged"));
        assert!(unstaged.patch.contains("+unstaged"));
        assert!(!unstaged.patch.contains("+staged"));
        assert!(!unstaged.patch.contains("untracked"));
        assert_eq!(changes.untracked, ["new.txt"]);
        assert!(!staged.truncated);
        assert!(!unstaged.truncated);
    }

    #[test]
    fn diff_preview_stops_at_the_display_limit() {
        let directory = tempfile::tempdir().expect("create repository fixture");
        let root = directory.path();
        let git = git_provider::resolve().expect("resolve system Git");
        git_in(&git, root, ["init", "--quiet", "-b", "main"]);
        git_in(&git, root, ["config", "user.name", "Vapor Test"]);
        git_in(
            &git,
            root,
            ["config", "user.email", "vapor@example.invalid"],
        );
        fs::write(root.join("tracked.txt"), "base\n").expect("write tracked fixture");
        git_in(&git, root, ["add", "tracked.txt"]);
        git_in(&git, root, ["commit", "--quiet", "-m", "initial"]);
        fs::write(
            root.join("tracked.txt"),
            format!("{}\n", "x".repeat(400_000)),
        )
        .expect("write oversized tracked fixture");

        let preview =
            inspect_diff(&git, root, GitDiffScope::Unstaged, &[]).expect("inspect bounded patch");

        assert!(preview.truncated);
        assert!(preview.patch.len() <= MAX_GIT_DIFF_PREVIEW_BYTES);
    }

    #[test]
    fn diff_preview_rejects_paths_that_are_not_unique_normal_relative_paths() {
        assert!(validate_diff_paths(&["../outside".to_owned()]).is_err());
        assert!(validate_diff_paths(&["/outside".to_owned()]).is_err());
        assert!(validate_diff_paths(&["same.txt".into(), "same.txt".into()]).is_err());
        assert!(validate_diff_paths(&["folder/./file.txt".to_owned()]).is_err());
        assert!(validate_diff_paths(&["literal*.txt".to_owned()]).is_ok());
    }

    fn git_in<const N: usize>(
        git: &crate::git_provider::GitProvider,
        root: &Path,
        args: [&str; N],
    ) {
        let mut command = vec!["-C".to_owned(), root.display().to_string()];
        command.extend(args.into_iter().map(str::to_owned));
        assert!(git.run(command).expect("run fixture Git").success());
    }
}

#[cfg(test)]
mod saved_task_merge_tests {
    use crate::git_provider::{self, GitProvider};
    use std::{fs, path::Path};
    use tempfile::TempDir;

    use super::{
        SavedTaskMergeLink, abort_saved_task_merge, continue_saved_task_merge,
        find_matching_task_merge, read_saved_task_merge_link,
    };

    fn repository() -> (TempDir, GitProvider) {
        let directory = tempfile::tempdir().expect("create repository fixture");
        let root = directory.path();
        let git = git_provider::resolve().expect("resolve system Git");
        git_in(&git, root, ["init", "--quiet", "-b", "main"]);
        git_in(&git, root, ["config", "user.name", "Vapor Test"]);
        git_in(
            &git,
            root,
            ["config", "user.email", "vapor-test@example.invalid"],
        );
        fs::write(root.join("base.txt"), "base\n").expect("write base");
        git_in(&git, root, ["add", "base.txt"]);
        git_in(&git, root, ["commit", "--quiet", "-m", "base"]);
        (directory, git)
    }

    fn git_in<const N: usize>(git: &GitProvider, root: &Path, args: [&str; N]) {
        let mut command = vec!["-C".into(), root.as_os_str().to_owned()];
        command.extend(args.into_iter().map(Into::into));
        let output = git.run_for_identity(command).expect("run fixture Git");
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    fn output<const N: usize>(git: &GitProvider, root: &Path, args: [&str; N]) -> String {
        let mut command = vec!["-C".into(), root.as_os_str().to_owned()];
        command.extend(args.into_iter().map(Into::into));
        let output = git.run_for_identity(command).expect("run fixture Git");
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).trim().to_owned()
    }

    fn task_link(git: &GitProvider, root: &Path) -> SavedTaskMergeLink {
        let base_commit = output(git, root, ["rev-parse", "HEAD"]);
        git_in(git, root, ["switch", "--quiet", "-c", "task/demo"]);
        fs::write(root.join("task.txt"), "task\n").expect("write task change");
        git_in(git, root, ["add", "task.txt"]);
        git_in(git, root, ["commit", "--quiet", "-m", "task"]);
        git_in(git, root, ["switch", "--quiet", "main"]);
        SavedTaskMergeLink {
            branch: "task/demo".into(),
            base_branch: Some("main".into()),
            base_commit,
        }
    }

    fn ledger(state_dir: &Path, task_id: &str, link: &SavedTaskMergeLink, repo: &str) {
        fs::create_dir_all(state_dir).expect("create state directory");
        fs::write(
            state_dir.join("branch-tasks.toml"),
            format!(
                "schema = 1\n\n[[tasks]]\nid = {task_id:?}\ntitle = \"demo\"\nlifetime = \"temporary\"\nstarted_at_unix_seconds = 1\n\n[[tasks.repositories]]\nname = {repo:?}\nbranch = {:?}\nbase_branch = {:?}\nbase_commit = {:?}\n",
                link.branch, link.base_branch.as_deref().unwrap_or(""), link.base_commit
            ),
        )
        .expect("write task ledger");
    }

    #[test]
    fn reads_exact_task_and_repository_from_schema_one_ledger() {
        let (directory, _) = repository();
        let state = directory.path().join("state");
        let link = SavedTaskMergeLink {
            branch: "task/demo".into(),
            base_branch: Some("main".into()),
            base_commit: "a".repeat(40),
        };
        ledger(&state, "demo", &link, "Vapor/Core");

        assert_eq!(
            read_saved_task_merge_link(&state, "demo", "Vapor/Core").unwrap(),
            Some(link)
        );
        assert_eq!(
            read_saved_task_merge_link(&state, "demo", "Vapor/Client").unwrap(),
            None
        );
        assert_eq!(
            read_saved_task_merge_link(&state, "other", "Vapor/Core").unwrap(),
            None
        );
    }

    #[test]
    fn ledger_reader_fails_closed_for_malformed_schema_records_and_oversize() {
        let (directory, _) = repository();
        let state = directory.path().join("state");
        fs::create_dir_all(&state).unwrap();
        let file = state.join("branch-tasks.toml");

        fs::write(&file, "schema = 2\ntasks = []\n").unwrap();
        assert!(read_saved_task_merge_link(&state, "demo", "repo").is_err());
        fs::write(&file, "schema = 1\n[[tasks]]\nid = \"demo\"\n").unwrap();
        assert!(read_saved_task_merge_link(&state, "demo", "repo").is_err());
        fs::write(&file, vec![b'x'; 1024 * 1024 + 1]).unwrap();
        assert!(read_saved_task_merge_link(&state, "demo", "repo").is_err());
    }

    #[test]
    fn continue_finishes_only_the_validated_saved_task_merge() {
        let (directory, git) = repository();
        let root = directory.path();
        let link = task_link(&git, root);
        let state = root.join("state");
        ledger(&state, "demo", &link, "Vapor/Core");
        git_in(&git, root, ["merge", "--no-ff", "--no-commit", "task/demo"]);

        assert_eq!(
            find_matching_task_merge(&git, root, &state, "Vapor/Core").unwrap(),
            Some(("demo".into(), link.clone()))
        );
        continue_saved_task_merge(&git, root, "demo", &link).expect("finish saved merge");
        let parents = output(&git, root, ["rev-list", "--parents", "-n", "1", "HEAD"]);
        let parts = parents.split_whitespace().collect::<Vec<_>>();
        assert_eq!(parts.len(), 3);
        assert_eq!(parts[1], link.base_commit);
        assert_eq!(parts[2], output(&git, root, ["rev-parse", "task/demo"]));
    }

    #[test]
    fn stale_deleted_task_branch_does_not_hide_matching_active_merge() {
        let (directory, git) = repository();
        let root = directory.path();
        let link = task_link(&git, root);
        let state = root.join("state");
        fs::create_dir_all(&state).unwrap();
        fs::write(
            state.join("branch-tasks.toml"),
            format!(
                "schema = 1\n\n[[tasks]]\nid = \"stale\"\ntitle = \"stale\"\nlifetime = \"temporary\"\nstarted_at_unix_seconds = 1\n\n[[tasks.repositories]]\nname = \"Vapor/Core\"\nbranch = \"task/deleted\"\nbase_branch = \"main\"\nbase_commit = {:?}\n\n[[tasks]]\nid = \"live\"\ntitle = \"live\"\nlifetime = \"temporary\"\nstarted_at_unix_seconds = 2\n\n[[tasks.repositories]]\nname = \"Vapor/Core\"\nbranch = {:?}\nbase_branch = \"main\"\nbase_commit = {:?}\n",
                link.base_commit, link.branch, link.base_commit
            ),
        )
        .unwrap();
        git_in(&git, root, ["merge", "--no-ff", "--no-commit", "task/demo"]);

        assert_eq!(
            find_matching_task_merge(&git, root, &state, "Vapor/Core").unwrap(),
            Some(("live".into(), link))
        );
    }

    #[test]
    fn continue_refuses_unresolved_conflicts_without_committing() {
        let (directory, git) = repository();
        let root = directory.path();
        git_in(&git, root, ["switch", "--quiet", "-c", "task/demo"]);
        fs::write(root.join("base.txt"), "task\n").unwrap();
        git_in(&git, root, ["commit", "--quiet", "-am", "task"]);
        git_in(&git, root, ["switch", "--quiet", "main"]);
        fs::write(root.join("base.txt"), "main\n").unwrap();
        git_in(&git, root, ["commit", "--quiet", "-am", "main"]);
        let base_commit = output(&git, root, ["rev-parse", "HEAD"]);
        let mut merge = vec![
            "-C".into(),
            root.as_os_str().to_owned(),
            "merge".into(),
            "--no-commit".into(),
            "task/demo".into(),
        ];
        assert!(
            !git.run_for_identity(merge.drain(..))
                .unwrap()
                .status
                .success()
        );
        let link = SavedTaskMergeLink {
            branch: "task/demo".into(),
            base_branch: Some("main".into()),
            base_commit,
        };
        let before = output(&git, root, ["rev-parse", "HEAD"]);

        assert!(
            continue_saved_task_merge(&git, root, "demo", &link)
                .unwrap_err()
                .contains("unresolved")
        );
        assert_eq!(output(&git, root, ["rev-parse", "HEAD"]), before);
        assert_eq!(
            output(&git, root, ["rev-parse", "MERGE_HEAD"]),
            output(&git, root, ["rev-parse", "task/demo"])
        );
    }

    #[test]
    fn rejects_wrong_saved_base_or_source_and_refuses_other_operations() {
        let (directory, git) = repository();
        let root = directory.path();
        let link = task_link(&git, root);
        git_in(&git, root, ["merge", "--no-ff", "--no-commit", "task/demo"]);

        let mut wrong_base = link.clone();
        wrong_base.base_branch = Some("other".into());
        assert!(continue_saved_task_merge(&git, root, "demo", &wrong_base).is_err());
        let mut wrong_source = link.clone();
        wrong_source.branch = "main".into();
        assert!(continue_saved_task_merge(&git, root, "demo", &wrong_source).is_err());

        let (other, other_git) = repository();
        let root = other.path();
        let link = task_link(&other_git, root);
        git_in(&other_git, root, ["switch", "--quiet", "-c", "task/cherry"]);
        fs::write(root.join("base.txt"), "cherry\n").unwrap();
        git_in(&other_git, root, ["commit", "--quiet", "-am", "cherry"]);
        let cherry = output(&other_git, root, ["rev-parse", "HEAD"]);
        git_in(&other_git, root, ["switch", "--quiet", "main"]);
        fs::write(root.join("base.txt"), "main\n").unwrap();
        git_in(&other_git, root, ["commit", "--quiet", "-am", "main"]);
        let mut command = vec![
            "-C".into(),
            root.as_os_str().to_owned(),
            "cherry-pick".into(),
            cherry.into(),
        ];
        assert!(
            !other_git
                .run_for_identity(command.drain(..))
                .unwrap()
                .status
                .success()
        );
        assert!(continue_saved_task_merge(&other_git, root, "demo", &link).is_err());
    }

    #[test]
    fn abort_safely_restores_the_pre_merge_checkout() {
        let (directory, git) = repository();
        let root = directory.path();
        let link = task_link(&git, root);
        git_in(&git, root, ["merge", "--no-ff", "--no-commit", "task/demo"]);

        abort_saved_task_merge(&git, root, "demo", &link).expect("abort saved merge");
        assert_eq!(
            output(&git, root, ["symbolic-ref", "--short", "HEAD"]),
            "main"
        );
        assert_eq!(output(&git, root, ["rev-parse", "HEAD"]), link.base_commit);
        assert!(output(&git, root, ["status", "--porcelain"]).is_empty());
        let mut command = vec![
            "-C".into(),
            root.as_os_str().to_owned(),
            "rev-parse".into(),
            "--verify".into(),
            "--quiet".into(),
            "MERGE_HEAD".into(),
        ];
        assert!(
            !git.run_for_identity(command.drain(..))
                .unwrap()
                .status
                .success()
        );
    }
}
