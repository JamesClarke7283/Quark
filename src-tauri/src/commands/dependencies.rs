// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! What the Rust, Go and JavaScript projects of the folder depend on:
//! forwards to `quark-run`.

use std::path::Path;

use quark_protocol::{
    Result,
    dependencies::{Dependency, DependencyAction, DependencyProject},
    task::TaskSpec,
};

use super::App;

/// The projects that list dependencies, the one of the file in view first.
#[tauri::command(async, rename_all = "snake_case")]
pub fn dependency_projects(
    state: App<'_>,
    active_file: Option<String>,
) -> Result<Vec<DependencyProject>> {
    Ok(quark_run::dependency_projects(
        &state.run_context(active_file)?,
    ))
}

/// What the project of `manifest` depends on.
#[tauri::command(async, rename_all = "snake_case")]
pub fn dependencies_of(state: App<'_>, manifest: String) -> Result<Vec<Dependency>> {
    quark_run::dependencies(&state.run_context(None)?, Path::new(&manifest))
}

/// The task that does `action`; `task_run` runs it.
#[tauri::command(async, rename_all = "snake_case")]
pub fn dependency_task(
    state: App<'_>,
    manifest: String,
    action: DependencyAction,
) -> Result<TaskSpec> {
    quark_run::dependency_task(&state.run_context(None)?, Path::new(&manifest), &action)
}
