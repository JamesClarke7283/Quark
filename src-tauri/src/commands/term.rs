// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! Terminals.

use std::path::Path;

use quark_protocol::{
    Result,
    term::{TermId, TermInfo, TermOptions},
};

use super::App;

#[tauri::command(async, rename_all = "snake_case")]
pub fn term_spawn(state: App<'_>, mut options: TermOptions) -> Result<TermInfo> {
    let root = state.root_opt();
    if options.program.is_none() {
        let settings = state.settings.read();
        if settings.terminal.python_environment
            && let Some(root) = &root
        {
            let dir = options.cwd.as_deref().map_or(root.as_path(), Path::new);
            for (name, value) in quark_proc::venv::activation(dir, root) {
                options.env.entry(name).or_insert(value);
            }
        }
        if !settings.terminal.shell.trim().is_empty() {
            options.program = Some(settings.terminal.shell.trim().to_owned());
            options.args = settings.terminal.shell_args.clone();
        }
    }
    state.terminals.spawn(options, root.as_deref())
}

#[tauri::command(rename_all = "snake_case")]
pub fn term_write(state: App<'_>, id: TermId, data: String) -> Result<()> {
    state.terminals.write(id, data.as_bytes())
}

#[tauri::command(rename_all = "snake_case")]
pub fn term_resize(state: App<'_>, id: TermId, cols: u16, rows: u16) -> Result<()> {
    state.terminals.resize(id, cols, rows)
}

#[tauri::command(async, rename_all = "snake_case")]
pub fn term_kill(state: App<'_>, id: TermId) -> Result<()> {
    state.terminals.kill(id)
}

#[tauri::command(rename_all = "snake_case")]
pub fn term_list(state: App<'_>) -> Vec<TermInfo> {
    state.terminals.list()
}
