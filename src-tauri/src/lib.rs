// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! The Quark desktop shell: wires the backend crates to the WebAssembly UI.
//!
//! Nothing here implements a feature. The shell owns the window, keeps the
//! state the commands share ([`state::AppState`]) and forwards every command
//! to the crate that implements it.

mod commands;
mod state;

use quark_protocol::events;
use tauri::{Emitter, Manager, RunEvent, WindowEvent};

use commands::{app, files, git, term, workspace};

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    // Make the tools the user has in their shell available to child
    // processes even when Quark was started from a launcher.
    quark_proc::init();

    let app = tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_clipboard_manager::init())
        .setup(|app| {
            let state = state::AppState::new(app.handle()).map_err(|error| error.to_string())?;
            app.manage(state);
            Ok(())
        })
        .on_window_event(|window, event| {
            if let WindowEvent::ThemeChanged(theme) = event {
                let _ = window.emit(events::SYSTEM_THEME, matches!(theme, tauri::Theme::Dark));
            }
        })
        .invoke_handler(tauri::generate_handler![
            app::app_info,
            app::settings_load,
            app::settings_save,
            app::dialog_pick_folder,
            app::dialog_pick_file,
            app::dialog_save_file,
            app::open_external,
            app::reveal_in_file_manager,
            app::clipboard_read,
            app::clipboard_write,
            app::window_set_title,
            app::window_toggle_fullscreen,
            app::app_quit,
            workspace::workspace_open,
            workspace::workspace_close,
            workspace::workspace_info,
            workspace::workspace_recent,
            workspace::workspace_remove_recent,
            workspace::session_load,
            workspace::session_save,
            files::fs_read_dir,
            files::fs_stat,
            files::fs_read_text,
            files::fs_write_text,
            files::fs_read_bytes,
            files::fs_create_file,
            files::fs_create_dir,
            files::fs_rename,
            files::fs_delete,
            files::fs_copy_into,
            files::quick_open,
            files::search_run,
            files::search_cancel,
            files::search_replace,
            git::git_status,
            git::git_diff_file,
            git::git_diff_commit_file,
            git::git_commit_files,
            git::git_line_changes,
            git::git_stage,
            git::git_unstage,
            git::git_stage_all,
            git::git_unstage_all,
            git::git_discard,
            git::git_commit,
            git::git_branches,
            git::git_checkout,
            git::git_create_branch,
            git::git_delete_branch,
            git::git_log,
            git::git_blame,
            git::git_init,
            git::git_stash,
            git::git_stash_pop,
            git::git_fetch,
            git::git_pull,
            git::git_push,
            term::term_spawn,
            term::term_write,
            term::term_resize,
            term::term_kill,
            term::term_list,
        ])
        .build(tauri::generate_context!())
        .expect("Quark could not start");

    app.run(|app, event| {
        if let RunEvent::Exit = event {
            // Leave no shells or tasks running behind a closed window.
            if let Some(state) = app.try_state::<state::AppState>() {
                state.terminals.kill_all();
            }
        }
    });
}
