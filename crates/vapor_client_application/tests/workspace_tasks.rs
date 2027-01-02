use vapor_client_application::{WorkspaceTaskStep, list_workspace_tasks, parse_workspace_task};

#[test]
fn shared_task_catalog_lists_sorted_recipes_and_reports_invalid_recipes() {
    let root = std::env::temp_dir().join(format!("vapor-task-catalog-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let tasks = root.join("tasks");
    std::fs::create_dir_all(tasks.join("nested")).unwrap();
    std::fs::write(
        tasks.join("zeta.vapor"),
        "task-version 1\nsdk --workspace . check\n",
    )
    .unwrap();
    std::fs::write(
        tasks.join("alpha.vapor"),
        "task-version 1\nsdk --workspace . fmt\n",
    )
    .unwrap();
    std::fs::write(
        tasks.join("broken.vapor"),
        "task-version 1\nsh -c 'not allowed'\n",
    )
    .unwrap();
    std::fs::write(tasks.join("notes.md"), "not a task\n").unwrap();
    std::fs::write(
        tasks.join("nested/hidden.vapor"),
        "task-version 1\nsdk --workspace . test\n",
    )
    .unwrap();

    let catalog = list_workspace_tasks(&root).unwrap();

    assert_eq!(
        catalog
            .iter()
            .map(|task| task.name.as_str())
            .collect::<Vec<_>>(),
        ["alpha", "broken", "zeta"]
    );
    assert!(catalog[0].summary.is_ok());
    assert!(
        catalog[1]
            .summary
            .as_ref()
            .is_err_and(|error| error.contains("unsupported task step"))
    );
    assert!(catalog[2].summary.is_ok());
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn task_catalog_is_empty_when_a_workspace_has_no_task_directory() {
    let root =
        std::env::temp_dir().join(format!("vapor-task-catalog-empty-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);

    assert!(list_workspace_tasks(&root).unwrap().is_empty());
}

#[test]
fn task_recipes_require_declared_schema_version_one() {
    let task = parse_workspace_task("versioned", "task-version 1\nsdk --workspace . check\n")
        .expect("schema version one should be accepted");
    assert_eq!(task.version, 1);
    assert_eq!(task.steps.len(), 1);
}

#[test]
fn task_recipes_reject_missing_or_unsupported_schema_versions() {
    let missing = parse_workspace_task("missing-version", "sdk --workspace . check\n")
        .expect_err("unversioned task recipes must not be interpreted implicitly");
    assert!(missing.contains("task-version 1"));

    let unsupported = parse_workspace_task(
        "future-version",
        "task-version 2\nsdk --workspace . check\n",
    )
    .expect_err("unknown task recipe versions must fail clearly");
    assert!(unsupported.contains("unsupported task format version `2`"));
}

#[test]
fn task_schema_version_must_appear_once_before_all_steps() {
    let duplicate = parse_workspace_task(
        "duplicate-version",
        "task-version 1\nsdk --workspace . check\ntask-version 1\n",
    )
    .expect_err("a task schema must be declared exactly once");
    assert!(duplicate.contains("exactly once"));

    let late = parse_workspace_task("late-version", "sdk --workspace . check\ntask-version 1\n")
        .expect_err("a task schema must precede all steps");
    assert!(late.contains("task-version 1"));
}

#[test]
fn release_task_parses_to_shared_build_and_stage_steps() {
    let task = parse_workspace_task(
        "release-build-both",
        "# Build and stage both targets.\ntask-version 1\nroot build --release --release-targets\nroot stage-standalone --release-targets\n",
    )
    .expect("task should parse");

    assert_eq!(
        task.steps,
        vec![
            WorkspaceTaskStep::BuildRelease {
                targets: vapor_client_application::WorkspaceTaskTargets::Declared,
            },
            WorkspaceTaskStep::StageStandalone {
                targets: vapor_client_application::WorkspaceTaskTargets::Declared,
            },
        ]
    );
    assert_eq!(
        task.preview_summary(),
        "Task 'release-build-both' v1 (2 step(s)):\n1. Build release for the declared runtime targets\n2. Stage standalone release artifacts for the declared runtime targets"
    );
}

#[test]
fn checked_in_client_task_recipes_use_the_shared_task_language() {
    let repository_root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(3)
        .expect("application crate is nested in the Client source repository");
    let task_directory = repository_root.join("tasks");
    let mut recipe_count = 0;
    for entry in std::fs::read_dir(task_directory).expect("Client task directory") {
        let path = entry.expect("task directory entry").path();
        if path
            .extension()
            .is_some_and(|extension| extension == "vapor")
        {
            let name = path.file_stem().unwrap().to_string_lossy().into_owned();
            let source = std::fs::read_to_string(path).expect("task recipe");
            let task = parse_workspace_task(&name, &source)
                .expect("checked-in recipe follows shared grammar");
            assert_eq!(task.version, 1, "checked-in recipe declares schema v1");
            recipe_count += 1;
        }
    }
    assert!(recipe_count >= 4, "expected the checked-in Client task set");
}

#[test]
fn task_parser_rejects_arbitrary_commands_before_execution() {
    let error = parse_workspace_task("unsafe", "task-version 1\nsh -c 'rm -rf /'\n")
        .expect_err("arbitrary shell commands must not be accepted");
    assert!(error.contains("unsupported task step"));
}

#[test]
fn platform_server_test_recipe_uses_the_same_sdk_task_step() {
    let task = parse_workspace_task(
        "platform-cargo-test",
        "task-version 1\nsdk --workspace . test\n",
    )
    .expect("Platform Server SDK recipe should use the shared language");
    assert_eq!(
        task.steps,
        vec![WorkspaceTaskStep::SdkTool {
            workspace: std::path::PathBuf::from("."),
            operation: vapor_client_domain::WorkspaceToolOperation::Test,
        }]
    );
}

#[test]
fn sdk_task_paths_must_stay_inside_the_workspace() {
    let error = parse_workspace_task(
        "escape",
        "task-version 1\nsdk --workspace ../outside test\n",
    )
    .expect_err("task must not address an external workspace");
    assert!(error.contains("relative path"));
}
