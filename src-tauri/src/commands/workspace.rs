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

use tauri::AppHandle;

use super::App;

#[tauri::command(rename_all = "snake_case")]
pub async fn workspace_open(app: AppHandle, state: App<'_>, path: String) -> Result<WorkspaceInfo> {
    // The folder that is open already stays as it is: its file watcher and
    // its language servers, with everything they have indexed, keep
    // running. An interface that was reloaded asks for exactly this.
    let open = state.workspace.read().as_ref().map(Arc::clone);
    if let Some(open) = open {
        let wanted = Path::new(&path);
        let same = open.root() == wanted
            || matches!(
                (std::fs::canonicalize(wanted), std::fs::canonicalize(open.root())),
                (Ok(wanted), Ok(root)) if wanted == root
            );
        if same {
            return Ok(open.info());
        }
    }
    let events = Arc::clone(&state.events);
    let workspace = super::blocking(move || Workspace::open(Path::new(&path), events)).await?;
    let workspace = Arc::new(workspace);
    let info = workspace.info();
    if let Err(error) = state.store.add_recent(workspace.root()) {
        log::warn!("Could not remember the folder: {error}");
    }
    let root = workspace.root().to_path_buf();
    // Replacing the previous workspace stops its watcher.
    *state.workspace.write() = Some(workspace);
    state.test_tree.lock().clear();
    if let Err(error) = state.browser.folder_changed(&app, Some(root.clone())) {
        log::warn!("Could not bring the browser's tabs back: {error}");
    }
    let settings = state.settings.read().lang.clone();
    state.lang.set_workspace(Some(root), settings).await;
    // The folder's MCP servers replace those of the folder before.
    state.ai.workspace_changed();
    Ok(info)
}

#[tauri::command(rename_all = "snake_case")]
pub async fn workspace_close(app: AppHandle, state: App<'_>) -> Result<()> {
    *state.workspace.write() = None;
    if let Err(error) = state.browser.folder_changed(&app, None) {
        log::warn!("Could not put the browser's tabs away: {error}");
    }
    state.test_tree.lock().clear();
    let settings = state.settings.read().lang.clone();
    state.lang.set_workspace(None, settings).await;
    state.ai.workspace_changed();
    Ok(())
}

#[tauri::command(async, rename_all = "snake_case")]
pub fn workspace_info(state: App<'_>) -> Option<WorkspaceInfo> {
    state
        .workspace
        .read()
        .as_ref()
        .map(|workspace| workspace.info())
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
