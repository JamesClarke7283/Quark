// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! The Python environment of the project: forwards to `quark-run`.

use std::path::Path;

use quark_protocol::{
    Result,
    python::{PythonAction, PythonPackage, PythonProject, PythonVersion},
    task::TaskSpec,
};

use super::App;

/// The Python project the file in view belongs to, and its environment.
#[tauri::command(async, rename_all = "snake_case")]
pub fn python_project(state: App<'_>, active_file: Option<String>) -> Result<PythonProject> {
    Ok(quark_run::python_project(&state.run_context(active_file)?))
}

/// The Pythons an environment can be made from, installed or not.
#[tauri::command(async, rename_all = "snake_case")]
pub fn python_versions(state: App<'_>, active_file: Option<String>) -> Result<Vec<PythonVersion>> {
    quark_run::python_versions(&state.run_context(active_file)?)
}

/// What is installed in the project's environment.
#[tauri::command(async, rename_all = "snake_case")]
pub fn python_packages(state: App<'_>, active_file: Option<String>) -> Result<Vec<PythonPackage>> {
    quark_run::python_packages(&state.run_context(active_file)?)
}

/// The task that does `action`; `task_run` runs it.
#[tauri::command(async, rename_all = "snake_case")]
pub fn python_task(
    state: App<'_>,
    active_file: Option<String>,
    action: PythonAction,
) -> Result<TaskSpec> {
    quark_run::python_task(&state.run_context(active_file)?, &action)
}

/// The environment in the directory `path` was made, filled or removed:
/// look at it again, so that imports resolve to what is there now.
#[tauri::command(rename_all = "snake_case")]
pub async fn python_changed(state: App<'_>, path: String) -> Result<()> {
    let config = Path::new(&path).join("pyvenv.cfg");
    state
        .lang
        .files_changed(vec![config.to_string_lossy().into_owned()])
        .await;
    state.lang.restart_server("python-lsp").await
}
