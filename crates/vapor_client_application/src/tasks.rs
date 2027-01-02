//! Repository-authored task recipes interpreted by Vapor's shared application layer.

use crate::publishing::run_workspace_tool_with_context;
use std::{
    fs,
    path::{Component, Path, PathBuf},
};
use vapor_client_domain::{WorkspaceProjectSelection, WorkspaceToolOperation};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceTask {
    pub name: String,
    pub version: u16,
    pub steps: Vec<WorkspaceTaskStep>,
}

/// A repository recipe listed for CLI and GUI surfaces.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceTaskCatalogEntry {
    pub name: String,
    /// Validated preview text, or the recipe's validation/read error.
    pub summary: Result<String, String>,
}

/// Discover top-level `tasks/*.vapor` recipes and validate each one through
/// Vapor's shared task grammar before presenting it to a user.
pub fn list_workspace_tasks(root: &Path) -> Result<Vec<WorkspaceTaskCatalogEntry>, String> {
    let task_directory = root.join("tasks");
    let entries = match fs::read_dir(&task_directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => {
            return Err(format!(
                "could not list repository tasks in '{}': {error}",
                task_directory.display()
            ));
        }
    };
    let mut tasks = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|error| {
            format!(
                "could not read repository task entry in '{}': {error}",
                task_directory.display()
            )
        })?;
        let path = entry.path();
        if !entry
            .file_type()
            .map_err(|error| {
                format!(
                    "could not inspect repository task '{}': {error}",
                    path.display()
                )
            })?
            .is_file()
            || !path
                .extension()
                .is_some_and(|extension| extension == "vapor")
        {
            continue;
        }
        let Some(name) = path.file_stem().and_then(|stem| stem.to_str()) else {
            continue;
        };
        let summary = fs::read_to_string(&path)
            .map_err(|error| {
                format!(
                    "could not read repository task '{}': {error}",
                    path.display()
                )
            })
            .and_then(|source| parse_workspace_task(name, &source))
            .map(|task| task.preview_summary());
        tasks.push(WorkspaceTaskCatalogEntry {
            name: name.to_owned(),
            summary,
        });
    }
    tasks.sort_by(|left, right| left.name.cmp(&right.name));
    Ok(tasks)
}

impl WorkspaceTask {
    /// Return the ordered, human-readable plan without executing any step.
    pub fn preview_summary(&self) -> String {
        let steps = self
            .steps
            .iter()
            .enumerate()
            .map(|(index, step)| format!("{}. {}", index + 1, describe_task_step(step)))
            .collect::<Vec<_>>()
            .join("\n");
        format!(
            "Task '{}' v{} ({} step(s)):\n{}",
            self.name,
            self.version,
            self.steps.len(),
            steps
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorkspaceTaskStep {
    SdkTool {
        workspace: PathBuf,
        operation: WorkspaceToolOperation,
    },
    BuildRelease {
        targets: WorkspaceTaskTargets,
    },
    StageStandalone {
        targets: WorkspaceTaskTargets,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorkspaceTaskTargets {
    Declared,
    Explicit(Vec<String>),
}

/// Parse the safe, fixed command vocabulary used in `tasks/*.vapor` files.
///
/// Task files are data interpreted by Vapor, not shell scripts. Every line is
/// parsed and validated before the caller starts executing any step.
pub fn parse_workspace_task(name: &str, source: &str) -> Result<WorkspaceTask, String> {
    if name.is_empty()
        || name.len() > 128
        || name.contains('/')
        || name.contains('\\')
        || name == "."
        || name == ".."
    {
        return Err("task name must be a simple filename stem".to_owned());
    }

    let mut version = None;
    let mut steps = Vec::new();
    for (index, line) in source.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let args = line.split_whitespace().collect::<Vec<_>>();
        if version.is_none() {
            if args.len() != 2 || args[0] != "task-version" {
                return Err(format!(
                    "task file must begin with `task-version 1` at {name}:{}",
                    index + 1
                ));
            }
            let parsed = args[1]
                .parse::<u16>()
                .map_err(|_| format!("invalid task format version at {name}:{}", index + 1))?;
            if parsed != 1 {
                return Err(format!(
                    "unsupported task format version `{parsed}` at {name}:{}",
                    index + 1
                ));
            }
            version = Some(parsed);
            continue;
        }
        if args.first() == Some(&"task-version") {
            return Err(format!(
                "task-version must appear exactly once as the first non-comment line ({name}:{})",
                index + 1
            ));
        }
        let step = parse_task_step(&args).map_err(|message| {
            format!("unsupported task step at {}:{}: {message}", name, index + 1)
        })?;
        steps.push(step);
        if steps.len() > 128 {
            return Err("task files may contain at most 128 steps".to_owned());
        }
    }
    let version = version.ok_or_else(|| "task file must begin with `task-version 1`".to_owned())?;
    if steps.is_empty() {
        return Err("task file contains no steps".to_owned());
    }
    Ok(WorkspaceTask {
        name: name.to_owned(),
        version,
        steps,
    })
}

fn parse_task_step(args: &[&str]) -> Result<WorkspaceTaskStep, String> {
    match args {
        ["sdk", "--workspace", workspace, operation] => {
            let workspace = Path::new(workspace);
            if workspace.is_absolute()
                || workspace.components().any(|component| {
                    matches!(component, Component::ParentDir | Component::RootDir | Component::Prefix(_))
                })
            {
                return Err("SDK workspace must be a relative path inside the repository".to_owned());
            }
            let operation = match *operation {
                "fmt" => WorkspaceToolOperation::Format,
                "check" => WorkspaceToolOperation::Check,
                "test" => WorkspaceToolOperation::Test,
                other => return Err(format!("SDK operation `{other}` is not supported in task files")),
            };
            Ok(WorkspaceTaskStep::SdkTool {
                workspace: workspace.to_path_buf(),
                operation,
            })
        }
        ["root", "build", "--release", "--release-targets"] => {
            Ok(WorkspaceTaskStep::BuildRelease {
                targets: WorkspaceTaskTargets::Declared,
            })
        }
        ["root", "build", "--release", "--target", target] if valid_target_triple(target) => {
            Ok(WorkspaceTaskStep::BuildRelease {
                targets: WorkspaceTaskTargets::Explicit(vec![(*target).to_owned()]),
            })
        }
        ["root", "stage-standalone", "--release-targets"] => {
            Ok(WorkspaceTaskStep::StageStandalone {
                targets: WorkspaceTaskTargets::Declared,
            })
        }
        ["root", "stage-standalone", "--target", target] if valid_target_triple(target) => {
            Ok(WorkspaceTaskStep::StageStandalone {
                targets: WorkspaceTaskTargets::Explicit(vec![(*target).to_owned()]),
            })
        }
        _ => Err("allowed forms are `sdk --workspace <relative-path> fmt|check|test`, `root build --release --release-targets|--target <triple>`, and `root stage-standalone --release-targets|--target <triple>`".to_owned()),
    }
}

fn valid_target_triple(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
}

fn describe_task_step(step: &WorkspaceTaskStep) -> String {
    match step {
        WorkspaceTaskStep::SdkTool {
            workspace,
            operation,
        } => {
            let operation = match operation {
                WorkspaceToolOperation::Format => "format",
                WorkspaceToolOperation::Check => "check",
                WorkspaceToolOperation::Test => "test",
                _ => "unsupported",
            };
            format!("Run SDK {operation} for {}", workspace.display())
        }
        WorkspaceTaskStep::BuildRelease { targets } => {
            format!("Build release for {}", describe_task_targets(targets))
        }
        WorkspaceTaskStep::StageStandalone { targets } => format!(
            "Stage standalone release artifacts for {}",
            describe_task_targets(targets)
        ),
    }
}

fn describe_task_targets(targets: &WorkspaceTaskTargets) -> String {
    match targets {
        WorkspaceTaskTargets::Declared => "the declared runtime targets".to_owned(),
        WorkspaceTaskTargets::Explicit(targets) => targets.join(", "),
    }
}

/// Execute a parsed repository task as one cancellable service operation.
pub fn run_workspace_task_with_context(
    application_executable: &Path,
    workspace_root: &Path,
    task: &WorkspaceTask,
    context: &vapor_core::OperationContext,
) -> Result<String, String> {
    let workspace_root = workspace_root.canonicalize().map_err(|error| {
        format!(
            "could not resolve workspace root '{}': {error}",
            workspace_root.display()
        )
    })?;
    let manifest = task
        .steps
        .iter()
        .any(|step| {
            matches!(
                step,
                WorkspaceTaskStep::BuildRelease { .. } | WorkspaceTaskStep::StageStandalone { .. }
            )
        })
        .then(|| {
            vapor_client_provider::workspace::WorkspaceManifest::load_from_source_root(
                &workspace_root,
            )
        })
        .transpose()?;

    for (index, step) in task.steps.iter().enumerate() {
        if context.is_cancelled() {
            return Err(format!("task '{}' was cancelled", task.name));
        }
        context.report_progress(vapor_core::Progress {
            completed: index as u64,
            total: Some(task.steps.len() as u64),
            unit: "task steps".to_owned(),
            message: Some(format!(
                "{}: step {}/{}",
                task.name,
                index + 1,
                task.steps.len()
            )),
        });
        match step {
            WorkspaceTaskStep::SdkTool {
                workspace,
                operation,
            } => {
                let requested = workspace_root.join(workspace);
                let step_root = requested.canonicalize().map_err(|error| {
                    format!(
                        "task workspace '{}' is unavailable: {error}",
                        requested.display()
                    )
                })?;
                if !step_root.starts_with(&workspace_root) || !step_root.is_dir() {
                    return Err(format!(
                        "task workspace '{}' must be a directory inside the repository",
                        requested.display()
                    ));
                }
                run_workspace_tool_with_context(
                    application_executable,
                    &step_root,
                    *operation,
                    &WorkspaceProjectSelection::All,
                    &[],
                    context,
                )?;
            }
            WorkspaceTaskStep::BuildRelease { targets } => {
                let manifest = manifest
                    .as_ref()
                    .expect("release steps require a source manifest");
                let targets = resolve_task_targets(targets, manifest.runtime_targets())?;
                run_workspace_tool_with_context(
                    application_executable,
                    &workspace_root,
                    WorkspaceToolOperation::BuildRelease,
                    &WorkspaceProjectSelection::Installable,
                    &targets,
                    context,
                )?;
            }
            WorkspaceTaskStep::StageStandalone { targets } => {
                let manifest = manifest
                    .as_ref()
                    .expect("standalone stage steps require a source manifest");
                let targets = resolve_task_targets(targets, manifest.runtime_targets())?;
                context.set_phase(vapor_core::OperationPhase::Staging);
                let (staged_root, promoted) =
                    vapor_client_provider::standalone_release::stage_standalone_release(
                        &workspace_root,
                        &manifest,
                        &targets,
                    )?;
                context.report_output(vapor_core::OperationOutput {
                    stream: vapor_core::OperationOutputStream::Stdout,
                    level: vapor_core::ConsoleLevel::Success,
                    process: Some("vapor".to_owned()),
                    diagnostic: None,
                    raw_payload: None,
                    text: format!(
                        "Staged {promoted} release artifact(s) for [{}] at {}.",
                        targets.join(", "),
                        staged_root.display()
                    ),
                });
            }
        }
    }
    context.report_progress(vapor_core::Progress {
        completed: task.steps.len() as u64,
        total: Some(task.steps.len() as u64),
        unit: "task steps".to_owned(),
        message: Some(format!("{} completed", task.name)),
    });
    Ok(format!(
        "Task '{}' completed ({} steps).",
        task.name,
        task.steps.len()
    ))
}

fn resolve_task_targets(
    targets: &WorkspaceTaskTargets,
    declared: &[String],
) -> Result<Vec<String>, String> {
    let selected = match targets {
        WorkspaceTaskTargets::Declared => declared.to_vec(),
        WorkspaceTaskTargets::Explicit(targets) => targets.clone(),
    };
    if selected.is_empty() {
        return Err("task selected no declared runtime targets".to_owned());
    }
    if let Some(target) = selected.iter().find(|target| !declared.contains(target)) {
        return Err(format!(
            "task target '{target}' is not declared by this workspace"
        ));
    }
    Ok(selected)
}
