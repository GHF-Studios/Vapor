use vapor_client_application::{WorkspaceTaskStep, list_workspace_tasks, parse_workspace_task};

#[test]
fn shared_task_catalog_lists_sorted_recipes_and_reports_invalid_recipes() {
    let root = std::env::temp_dir().join(format!("vapor-task-catalog-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let tasks = root.join("tasks");
    std::fs::create_dir_all(tasks.join("nested")).unwrap();
    std::fs::write(tasks.join("zeta.vapor"), "sdk --workspace . check\n").unwrap();
    std::fs::write(tasks.join("alpha.vapor"), "sdk --workspace . fmt\n").unwrap();
    std::fs::write(tasks.join("broken.vapor"), "sh -c 'not allowed'\n").unwrap();
    std::fs::write(tasks.join("notes.md"), "not a task\n").unwrap();
    std::fs::write(
        tasks.join("nested/hidden.vapor"),
        "sdk --workspace . test\n",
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
fn release_task_parses_to_shared_build_and_stage_steps() {
    let task = parse_workspace_task(
        "release-build-both",
        "# Build and stage both targets.\nroot build --release --release-targets\nroot stage-standalone --release-targets\n",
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
        "Task 'release-build-both' (2 step(s)):\n1. Build release for the declared runtime targets\n2. Stage standalone release artifacts for the declared runtime targets"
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
            parse_workspace_task(&name, &source).expect("checked-in recipe follows shared grammar");
            recipe_count += 1;
        }
    }
    assert!(recipe_count >= 4, "expected the checked-in Client task set");
}

#[test]
fn task_parser_rejects_arbitrary_commands_before_execution() {
    let error = parse_workspace_task("unsafe", "sh -c 'rm -rf /'\n")
        .expect_err("arbitrary shell commands must not be accepted");
    assert!(error.contains("unsupported task step"));
}

#[test]
fn platform_server_test_recipe_uses_the_same_sdk_task_step() {
    let task = parse_workspace_task("platform-cargo-test", "sdk --workspace . test\n")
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
    let error = parse_workspace_task("escape", "sdk --workspace ../outside test\n")
        .expect_err("task must not address an external workspace");
    assert!(error.contains("relative path"));
}
