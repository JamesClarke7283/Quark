// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! Source control.

use std::path::{Path, PathBuf};

use quark_protocol::{
    Result,
    git::{
        BlameLine, CommitOptions, DiffTarget, FileDiff, GitBranch, GitCommit, GitFileStatus,
        GitOutput, GitStatus, LineChange,
    },
};

use super::App;

fn paths(list: Vec<String>) -> Vec<PathBuf> {
    list.into_iter().map(PathBuf::from).collect()
}

#[tauri::command(async, rename_all = "snake_case")]
pub fn git_status(state: App<'_>) -> Result<GitStatus> {
    quark_git::status(&state.root()?)
}

#[tauri::command(async, rename_all = "snake_case")]
pub fn git_diff_file(path: String, target: DiffTarget) -> Result<FileDiff> {
    quark_git::diff_file(Path::new(&path), target)
}

#[tauri::command(async, rename_all = "snake_case")]
pub fn git_diff_commit_file(state: App<'_>, commit: String, rel_path: String) -> Result<FileDiff> {
    quark_git::diff_commit_file(&state.root()?, &commit, &rel_path)
}

#[tauri::command(async, rename_all = "snake_case")]
pub fn git_commit_files(state: App<'_>, commit: String) -> Result<Vec<GitFileStatus>> {
    quark_git::commit_files(&state.root()?, &commit)
}

#[tauri::command(async, rename_all = "snake_case")]
pub fn git_line_changes(path: String, text: String) -> Result<Vec<LineChange>> {
    quark_git::line_changes(Path::new(&path), &text)
}

#[tauri::command(async, rename_all = "snake_case")]
pub fn git_stage(state: App<'_>, paths: Vec<String>) -> Result<()> {
    quark_git::stage(&state.root()?, &self::paths(paths))
}

#[tauri::command(async, rename_all = "snake_case")]
pub fn git_unstage(state: App<'_>, paths: Vec<String>) -> Result<()> {
    quark_git::unstage(&state.root()?, &self::paths(paths))
}

#[tauri::command(async, rename_all = "snake_case")]
pub fn git_stage_all(state: App<'_>) -> Result<()> {
    quark_git::stage_all(&state.root()?)
}

#[tauri::command(async, rename_all = "snake_case")]
pub fn git_unstage_all(state: App<'_>) -> Result<()> {
    quark_git::unstage_all(&state.root()?)
}

#[tauri::command(async, rename_all = "snake_case")]
pub fn git_discard(state: App<'_>, paths: Vec<String>) -> Result<()> {
    let use_trash = state.settings.read().files.use_trash;
    quark_git::discard(&state.root()?, &self::paths(paths), use_trash)
}

#[tauri::command(async, rename_all = "snake_case")]
pub fn git_commit(state: App<'_>, mut options: CommitOptions) -> Result<GitCommit> {
    options.sign_off |= state.settings.read().git.sign_off;
    quark_git::commit(&state.root()?, &options)
}

#[tauri::command(async, rename_all = "snake_case")]
pub fn git_branches(state: App<'_>) -> Result<Vec<GitBranch>> {
    quark_git::branches(&state.root()?)
}

#[tauri::command(async, rename_all = "snake_case")]
pub fn git_checkout(state: App<'_>, name: String) -> Result<()> {
    quark_git::checkout(&state.root()?, &name)
}

#[tauri::command(async, rename_all = "snake_case")]
pub fn git_create_branch(state: App<'_>, name: String, checkout: bool) -> Result<()> {
    quark_git::create_branch(&state.root()?, &name, checkout)
}

#[tauri::command(async, rename_all = "snake_case")]
pub fn git_delete_branch(state: App<'_>, name: String, force: bool) -> Result<()> {
    quark_git::delete_branch(&state.root()?, &name, force)
}

#[tauri::command(async, rename_all = "snake_case")]
pub fn git_log(
    state: App<'_>,
    skip: usize,
    limit: usize,
    path: Option<String>,
) -> Result<Vec<GitCommit>> {
    quark_git::log(
        &state.root()?,
        skip,
        limit.min(500),
        path.as_deref().map(Path::new),
    )
}

#[tauri::command(async, rename_all = "snake_case")]
pub fn git_blame(path: String) -> Result<Vec<BlameLine>> {
    quark_git::blame(Path::new(&path))
}

#[tauri::command(async, rename_all = "snake_case")]
pub fn git_init(state: App<'_>) -> Result<()> {
    quark_git::init(&state.root()?)
}

#[tauri::command(async, rename_all = "snake_case")]
pub fn git_stash(state: App<'_>, message: Option<String>, include_untracked: bool) -> Result<()> {
    quark_git::stash(&state.root()?, message.as_deref(), include_untracked)
}

#[tauri::command(async, rename_all = "snake_case")]
pub fn git_stash_pop(state: App<'_>) -> Result<()> {
    quark_git::stash_pop(&state.root()?)
}

#[tauri::command(async, rename_all = "snake_case")]
pub fn git_fetch(state: App<'_>) -> Result<GitOutput> {
    quark_git::fetch(&state.root()?)
}

#[tauri::command(async, rename_all = "snake_case")]
pub fn git_pull(state: App<'_>) -> Result<GitOutput> {
    quark_git::pull(&state.root()?)
}

#[tauri::command(async, rename_all = "snake_case")]
pub fn git_push(state: App<'_>) -> Result<GitOutput> {
    quark_git::push(&state.root()?)
}
