// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! Opening folders and remembering what was open in them.

use std::{path::Path, sync::Arc};

use quark_core::workspace::Workspace;
use quark_protocol::{
    Result,
    fs::{RecentWorkspace, WorkspaceInfo},
    settings::WorkspaceSession,
};

use super::App;

#[tauri::command(async, rename_all = "snake_case")]
pub fn workspace_open(state: App<'_>, path: String) -> Result<WorkspaceInfo> {
    let workspace = Arc::new(Workspace::open(Path::new(&path), Arc::clone(&state.events))?);
    let info = workspace.info();
    if let Err(error) = state.store.add_recent(workspace.root()) {
        log::warn!("Could not remember the folder: {error}");
    }
    // Replacing the previous workspace stops its watcher.
    *state.workspace.write() = Some(workspace);
    Ok(info)
}

#[tauri::command(async, rename_all = "snake_case")]
pub fn workspace_close(state: App<'_>) -> Result<()> {
    *state.workspace.write() = None;
    Ok(())
}

#[tauri::command(async, rename_all = "snake_case")]
pub fn workspace_info(state: App<'_>) -> Option<WorkspaceInfo> {
    state.workspace.read().as_ref().map(|workspace| workspace.info())
}

#[tauri::command(async, rename_all = "snake_case")]
pub fn workspace_recent(state: App<'_>) -> Vec<RecentWorkspace> {
    state.store.recent()
}

#[tauri::command(async, rename_all = "snake_case")]
pub fn workspace_remove_recent(state: App<'_>, path: String) -> Result<()> {
    state.store.remove_recent(Path::new(&path))
}

#[tauri::command(async, rename_all = "snake_case")]
pub fn session_load(state: App<'_>) -> Result<WorkspaceSession> {
    Ok(state.store.load_session(&state.root()?))
}

#[tauri::command(async, rename_all = "snake_case")]
pub fn session_save(state: App<'_>, session: WorkspaceSession) -> Result<()> {
    state.store.save_session(&state.root()?, &session)
}
