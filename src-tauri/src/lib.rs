// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! The Quark desktop shell: wires the backend crates to the WebAssembly UI.
//!
//! Nothing here implements a feature. The shell owns the window, keeps the
//! state the commands share ([`state::AppState`]) and forwards every command
//! to the crate that implements it.

mod browser;
mod commands;
mod display;
mod host;
mod state;

use quark_protocol::events;
use tauri::{Emitter, Manager, RunEvent, WindowEvent};

use commands::{
    ai, app, browser as pane, debug, dependencies, files, git, lang, python, run, term, workspace,
};

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    // Make the tools the user has in their shell available to child
    // processes even when Quark was started from a launcher.
    quark_proc::init();
    display::prepare();

    let app = tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .plugin(
            // Its script would take links that ask for a window away from
            // the pages in the browser pane, where they open a tab.
            tauri_plugin_opener::Builder::new()
                .open_js_links_on_click(false)
                .build(),
        )
        .plugin(tauri_plugin_clipboard_manager::init())
        .setup(|app| {
            let state = state::AppState::new(app.handle()).map_err(|error| error.to_string())?;
            app.manage(state);
            Ok(())
        })
        .on_window_event(|window, event| match event {
            WindowEvent::ThemeChanged(theme) => {
                let _ = window.emit(events::SYSTEM_THEME, matches!(theme, tauri::Theme::Dark));
            }
            // With unsaved changes the window stays, and the interface asks
            // what to do with them; it quits when that is settled. Asking
            // twice in a row closes regardless, in case the interface is
            // not answering.
            WindowEvent::CloseRequested { api, .. } if window.label() == "main" => {
                let Some(state) = window.try_state::<state::AppState>() else {
                    return;
                };
                if !state.unsaved.load(std::sync::atomic::Ordering::Acquire) {
                    return;
                }
                let now = std::time::Instant::now();
                let again = state
                    .close_asked
                    .lock()
                    .replace(now)
                    .is_some_and(|before| now.duration_since(before).as_secs() < 4);
                if !again {
                    api.prevent_close();
                    let _ = window.emit(events::UI_CLOSE_REQUESTED, ());
                }
            }
            _ => {}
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
            app::app_set_unsaved,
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
            files::find_paths,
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
            lang::lang_did_open,
            lang::lang_did_change,
            lang::lang_did_save,
            lang::lang_did_close,
            lang::lang_completions,
            lang::lang_resolve_completion,
            lang::lang_documentation,
            lang::lang_hover,
            lang::lang_signature_help,
            lang::lang_definition,
            lang::lang_type_definition,
            lang::lang_implementation,
            lang::lang_references,
            lang::lang_document_symbols,
            lang::lang_workspace_symbols,
            lang::lang_prepare_rename,
            lang::lang_rename,
            lang::lang_format,
            lang::lang_code_actions,
            lang::lang_run_code_action,
            lang::lang_inlay_hints,
            lang::lang_semantic_tokens,
            lang::lang_runnables,
            lang::lang_servers,
            lang::lang_restart_server,
            lang::lang_diagnostics,
            python::python_project,
            python::python_versions,
            python::python_packages,
            python::python_task,
            python::python_changed,
            dependencies::dependency_projects,
            dependencies::dependencies_of,
            dependencies::dependency_task,
            run::run_targets,
            run::task_run,
            run::task_stop,
            run::task_running,
            run::tasks_configure,
            run::tests_discover,
            run::tests_run,
            run::tests_cancel,
            debug::debug_adapters,
            debug::debug_start,
            debug::debug_set_breakpoints,
            debug::debug_breakpoints,
            debug::debug_resume,
            debug::debug_pause,
            debug::debug_step_over,
            debug::debug_step_into,
            debug::debug_step_out,
            debug::debug_stop,
            debug::debug_restart,
            debug::debug_threads,
            debug::debug_stack,
            debug::debug_scopes,
            debug::debug_variables,
            debug::debug_evaluate,
            debug::debug_send_input,
            debug::debug_sessions,
            ai::ai_presets,
            ai::ai_providers,
            ai::ai_save_provider,
            ai::ai_delete_provider,
            ai::ai_probe_provider,
            ai::ai_models,
            ai::ai_agents,
            ai::ai_detect_agents,
            ai::ai_agent_commands,
            ai::ai_sign_in,
            ai::ai_cancel_sign_in,
            ai::ai_sign_out,
            ai::ai_sessions,
            ai::ai_session,
            ai::ai_create_session,
            ai::ai_delete_session,
            ai::ai_rename_session,
            ai::ai_send,
            ai::ai_retry,
            ai::ai_resume,
            ai::ai_steer,
            ai::ai_unqueue,
            ai::ai_answer,
            ai::ai_clear_goal,
            ai::ai_commit_message,
            ai::ai_commit_message_cancel,
            ai::ai_cancel,
            ai::ai_decide,
            ai::ai_choose,
            ai::ai_set_approval,
            ai::ai_undo_changes,
            ai::ai_redo_changes,
            ai::ai_tools,
            ai::ai_skills,
            ai::ai_create_skill,
            ai::ai_mcp_servers,
            ai::ai_mcp_save,
            ai::ai_mcp_remove,
            ai::ai_mcp_set_enabled,
            ai::ai_mcp_trust,
            ai::ai_mcp_restart,
            pane::browser_show,
            pane::browser_hide,
            pane::browser_set_bounds,
            pane::browser_navigate,
            pane::browser_new_tab,
            pane::browser_select_tab,
            pane::browser_close_tab,
            pane::browser_stop,
            pane::browser_zoom,
            pane::browser_back,
            pane::browser_forward,
            pane::browser_reload,
            pane::browser_state,
            pane::browser_console,
            pane::browser_annotate,
            pane::browser_annotations,
            pane::browser_forget_annotation,
        ])
        .build(tauri::generate_context!())
        .expect("Quark could not start");

    app.run(|app, event| {
        if let RunEvent::Exit = event {
            // Leave no shells or tasks running behind a closed window.
            if let Some(state) = app.try_state::<state::AppState>() {
                state.terminals.kill_all();
                if let Err(error) = state.browser.save_tabs(app) {
                    log::warn!("{error}");
                }
                tauri::async_runtime::block_on(async {
                    state.debug.shutdown().await;
                    state.lang.shutdown().await;
                    // MCP servers are programs too.
                    state.ai.shutdown().await;
                });
            }
        }
    });
}
