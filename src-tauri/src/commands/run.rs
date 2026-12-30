// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! Build and run tasks and the test explorer: forwards to `quark-run`.

use quark_protocol::{
    Error, Result,
    task::{RunTargets, TaskRun, TaskSpec},
    testing::TestNode,
};

use super::App;

/// What can be built, run and tested, given the file being edited.
#[tauri::command(async, rename_all = "snake_case")]
pub fn run_targets(state: App<'_>, active_file: Option<String>) -> Result<RunTargets> {
    let ctx = state.run_context(active_file)?;
    Ok(quark_run::detect(&ctx))
}

#[tauri::command(async, rename_all = "snake_case")]
pub fn task_run(state: App<'_>, mut task: TaskSpec, cols: u16, rows: u16) -> Result<TaskRun> {
    let root = state.root_opt();
    if let Some(root) = &root {
        quark_run::activate_environment(&mut task, root);
    }
    state.tasks.run(task, cols, rows, root.as_deref())
}

#[tauri::command(async, rename_all = "snake_case")]
pub fn task_stop(state: App<'_>, run_id: u32) -> Result<()> {
    state.tasks.stop(run_id)
}

#[tauri::command(rename_all = "snake_case")]
pub fn task_running(state: App<'_>) -> Vec<TaskRun> {
    state.tasks.running()
}

/// Make sure `.quark/tasks.toml` exists (creating it from a template that
/// fits the project) and return its path, for the editor to open.
#[tauri::command(async, rename_all = "snake_case")]
pub fn tasks_configure(state: App<'_>, active_file: Option<String>) -> Result<String> {
    let ctx = state.run_context(active_file)?;
    let dir = state.root()?.join(".quark");
    let file = dir.join("tasks.toml");
    if !file.exists() {
        std::fs::create_dir_all(&dir)
            .and_then(|()| std::fs::write(&file, quark_run::tasks_file_template(&ctx)))
            .map_err(|error| {
                Error::new(
                    quark_protocol::ErrorKind::Io,
                    format!("Could not create {}: {error}", file.display()),
                )
            })?;
    }
    Ok(file.to_string_lossy().into_owned())
}

#[tauri::command(async, rename_all = "snake_case")]
pub fn tests_discover(state: App<'_>) -> Result<Vec<TestNode>> {
    let ctx = state.run_context(None)?;
    let tree = quark_run::discover_tests(&ctx)?;
    *state.test_tree.lock() = tree.clone();
    Ok(tree)
}

/// Run the tests with the given ids (every test when empty). Progress
/// arrives as test events carrying the returned run id.
#[tauri::command(async, rename_all = "snake_case")]
pub fn tests_run(state: App<'_>, ids: Vec<String>) -> Result<u32> {
    let ctx = state.run_context(None)?;
    let tree = state.test_tree.lock().clone();
    state.tests.run(&ctx, &tree, &ids)
}

#[tauri::command(async, rename_all = "snake_case")]
pub fn tests_cancel(state: App<'_>, run_id: u32) -> Result<()> {
    state.tests.cancel(run_id)
}
