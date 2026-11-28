// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! Files, "go to file" and search across the folder.

use std::{
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use quark_core::fs::{self, ListOptions};
use quark_protocol::{
    Result,
    fs::{DirEntry, Eol, FileBytes, FileMatch, FileMeta, FileText, PathMatch},
    search::{ReplaceSummary, SearchQuery, SearchResults},
};

use super::App;

/// Images larger than this are not sent to the viewer.
const MAX_VIEW_BYTES: u64 = 64 * 1024 * 1024;

#[tauri::command(async, rename_all = "snake_case")]
pub fn fs_read_dir(state: App<'_>, path: String) -> Result<Vec<DirEntry>> {
    let options = {
        let settings = state.settings.read();
        ListOptions {
            show_hidden: settings.files.show_hidden,
            show_ignored: settings.files.show_ignored,
            hidden_names: settings.files.hidden_names.clone(),
        }
    };
    fs::read_dir(Path::new(&path), state.root_opt().as_deref(), &options)
}

#[tauri::command(async, rename_all = "snake_case")]
pub fn fs_stat(path: String) -> Result<FileMeta> {
    fs::stat(Path::new(&path))
}

#[tauri::command(async, rename_all = "snake_case")]
pub fn fs_read_text(path: String) -> Result<FileText> {
    fs::read_text(Path::new(&path))
}

#[tauri::command(async, rename_all = "snake_case")]
pub fn fs_write_text(
    path: String,
    text: String,
    eol: Eol,
    encoding: String,
    bom: bool,
) -> Result<FileMeta> {
    fs::write_text(Path::new(&path), &text, eol, &encoding, bom)
}

#[tauri::command(async, rename_all = "snake_case")]
pub fn fs_read_bytes(path: String) -> Result<FileBytes> {
    fs::read_bytes(Path::new(&path), MAX_VIEW_BYTES)
}

#[tauri::command(async, rename_all = "snake_case")]
pub fn fs_create_file(path: String) -> Result<()> {
    fs::create_file(Path::new(&path))
}

#[tauri::command(async, rename_all = "snake_case")]
pub fn fs_create_dir(path: String) -> Result<()> {
    fs::create_dir(Path::new(&path))
}

#[tauri::command(async, rename_all = "snake_case")]
pub fn fs_rename(from: String, to: String) -> Result<()> {
    fs::rename(Path::new(&from), Path::new(&to))
}

#[tauri::command(async, rename_all = "snake_case")]
pub fn fs_delete(state: App<'_>, path: String) -> Result<()> {
    let use_trash = state.settings.read().files.use_trash;
    fs::delete(Path::new(&path), use_trash)
}

#[tauri::command(async, rename_all = "snake_case")]
pub fn fs_copy_into(from: String, to_dir: String) -> Result<String> {
    fs::copy_into(Path::new(&from), Path::new(&to_dir))
        .map(|created| created.to_string_lossy().into_owned())
}

#[tauri::command(async, rename_all = "snake_case")]
pub fn quick_open(state: App<'_>, query: String, limit: usize) -> Result<Vec<FileMatch>> {
    Ok(state.workspace()?.quick_open(&query, limit.min(500)))
}

/// Files and folders for a path that is being typed: what the assistant
/// offers after an `@`. Nothing when no folder is open.
#[tauri::command(async, rename_all = "snake_case")]
pub fn find_paths(state: App<'_>, query: String, limit: usize) -> Vec<PathMatch> {
    state
        .workspace()
        .map(|workspace| workspace.find_paths(&query, limit.min(200)))
        .unwrap_or_default()
}

/// Start a search, cancelling the one in progress.
fn new_search(state: &App<'_>) -> Arc<AtomicBool> {
    let cancel = Arc::new(AtomicBool::new(false));
    let previous = std::mem::replace(&mut *state.search.lock(), Arc::clone(&cancel));
    previous.store(true, Ordering::Relaxed);
    cancel
}

#[tauri::command(async, rename_all = "snake_case")]
pub fn search_run(state: App<'_>, query: SearchQuery) -> Result<SearchResults> {
    let root = state.root()?;
    let cancel = new_search(&state);
    quark_core::search::search(&root, &query, &cancel)
}

#[tauri::command(rename_all = "snake_case")]
pub fn search_cancel(state: App<'_>) {
    state.search.lock().store(true, Ordering::Relaxed);
}

#[tauri::command(async, rename_all = "snake_case")]
pub fn search_replace(
    state: App<'_>,
    query: SearchQuery,
    replacement: String,
) -> Result<ReplaceSummary> {
    let root = state.root()?;
    let cancel = new_search(&state);
    quark_core::search::replace(&root, &query, &replacement, &cancel)
}
