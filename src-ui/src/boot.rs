// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! Start-up: subscribe to backend events, load the settings, reopen the
//! last folder, and install the global keyboard handler.

use leptos::prelude::*;
use quark_protocol::{
    Location,
    debug::{DebugEvent, DebugEventEnvelope, SessionState},
    events,
    fs::FsChanged,
    lang::{FileDiagnostics, ServerStatus},
    settings::PanelId,
    task::{TaskFinished, TaskRun},
};
use quark_ui_kit::{
    ipc,
    keys::Chord,
    prelude::*,
    state::StoppedAt,
    util::{self, active_element},
};
use wasm_bindgen::{JsCast, prelude::Closure};

use crate::workspace;

pub fn start(app: App) {
    subscribe(app);
    install_keys(app);
    spawn(async move {
        match api::app_info().await {
            Ok(info) => {
                util::set_platform(&info.os);
                app.info.set(info);
            }
            Err(error) => log::error!("Could not read the application info: {error}"),
        }
        match api::settings_load().await {
            Ok((mut settings, warning)) => {
                settings.layout.sanitize();
                app.layout.set(settings.layout.clone());
                app.settings.set(settings);
                if let Some(warning) = warning {
                    app.toast(Toast::warning(warning).sticky());
                }
            }
            Err(error) => app.error("Could not load the settings", &error),
        }
        if let Ok(recent) = api::workspace_recent().await {
            app.recent.set(recent);
        }
        // A folder given on the command line wins; otherwise pick up where
        // the user left off. A file opens together with its folder.
        let startup = app.info.with_untracked(|info| info.startup_path.clone());
        let last = app
            .recent
            .with_untracked(|recent| recent.first().map(|recent| recent.path.clone()));
        let file = match &startup {
            Some(path) if api::fs_read_dir(path).await.is_err() => {
                let home = app.info.with_untracked(|info| info.home_dir.clone());
                Some((project_folder(path, &home).await, path.clone()))
            }
            _ => None,
        };
        match (file, startup.or(last)) {
            (Some((folder, file)), _) => {
                workspace::open(app, folder, true).await;
                app.open_file(file, None);
            }
            (None, Some(path)) => workspace::open(app, path, true).await,
            (None, None) => {
                app.open_tab(TabKind::Welcome, false);
            }
        }
        #[cfg(feature = "demo")]
        crate::demo::apply(app);
    });
}

/// The folder to open for a file given on the command line: the nearest
/// folder above it that is a repository or holds a project manifest, else
/// the folder the file is in. The home folder is never chosen for its
/// dotfiles' sake.
async fn project_folder(file: &str, home: &str) -> String {
    let own = util::parent_dir(file).unwrap_or(file).to_owned();
    let mut folders = vec![own.clone()];
    while let Some(up) = folders
        .last()
        .and_then(|folder| util::parent_dir(folder))
        .map(str::to_owned)
    {
        if up == home || util::parent_dir(&up).is_none() || folders.len() >= 12 {
            break;
        }
        folders.push(up);
    }
    for markers in [
        &[".git"][..],
        &["Cargo.toml", "pyproject.toml", "package.json"][..],
    ] {
        for folder in &folders {
            for marker in markers {
                let candidate = util::join_path(folder, marker);
                if api::fs_stat(&candidate).await.is_ok()
                    || api::fs_read_dir(&candidate).await.is_ok()
                {
                    return folder.clone();
                }
            }
        }
    }
    own
}

fn subscribe(app: App) {
    ipc::on::<FsChanged>(events::FS_CHANGED, move |change| {
        app.fs_changed.set(change.paths)
    });
    ipc::on::<serde_json::Value>(events::GIT_CHANGED, move |_| app.refresh_git());
    ipc::on::<FileDiagnostics>(events::LANG_DIAGNOSTICS, move |report| {
        app.diagnostics.update(|store| store.update(report));
    });
    ipc::on::<ServerStatus>(events::LANG_STATUS, move |status| {
        app.servers.update(|servers| {
            match servers.iter_mut().find(|server| server.id == status.id) {
                Some(server) => *server = status,
                None => servers.push(status),
            }
        });
    });
    ipc::on::<TaskRun>(events::TASK_STARTED, move |run| {
        app.tasks.update(|tasks| {
            tasks.retain(|task| task.run_id != run.run_id);
            tasks.push(run);
        });
    });
    ipc::on::<TaskFinished>(events::TASK_FINISHED, move |finished| {
        let task = app.tasks.with_untracked(|tasks| {
            tasks
                .iter()
                .find(|task| task.run_id == finished.run_id)
                .map(|run| run.task.clone())
        });
        app.tasks
            .update(|tasks| tasks.retain(|task| task.run_id != finished.run_id));
        let Some(task) = task else { return };
        let took = util::format_duration(finished.duration_ms);
        match finished.exit_code {
            _ if finished.cancelled => app.info(format!("Stopped “{}”", task.label)),
            Some(0) => app.success(format!("“{}” finished in {took}", task.label)),
            Some(code) => app.toast(
                Toast::error(format!("“{}” failed with exit code {code}", task.label))
                    .action("Show output", move || app.reveal_panel(PanelId::RunLog)),
            ),
            None => app.toast(Toast::error(format!("“{}” was terminated", task.label))),
        }
        // A build may have changed what can be run.
        app.refresh_git();
    });
    ipc::on::<DebugEventEnvelope>(events::DEBUG_EVENT, move |envelope| {
        on_debug_event(app, envelope)
    });
    ipc::on::<bool>(events::SYSTEM_THEME, move |dark| app.system_dark.set(dark));
    ipc::on::<PanelId>(events::UI_REVEAL_PANEL, move |panel| {
        app.reveal_panel(panel)
    });
    ipc::on::<Location>(events::UI_OPEN_FILE, move |location| {
        app.open_file(location.path, Some(location.range))
    });
}

fn on_debug_event(app: App, envelope: DebugEventEnvelope) {
    let session = envelope.session;
    let set_state = move |state: SessionState| {
        app.debug.update(|debug| {
            if let Some(info) = debug.sessions.iter_mut().find(|info| info.id == session) {
                info.state = state;
            }
        });
    };
    match envelope.event {
        DebugEvent::Started { info } => {
            app.debug.update(|debug| {
                debug.sessions.retain(|existing| existing.id != info.id);
                debug.sessions.push(info);
                debug.active = Some(session);
                debug.stopped = None;
            });
            app.reveal_panel(PanelId::Debug);
        }
        DebugEvent::Running { .. } => {
            set_state(SessionState::Running);
            app.debug.update(|debug| {
                if debug
                    .stopped
                    .as_ref()
                    .is_some_and(|stopped| stopped.session == session)
                {
                    debug.stopped = None;
                }
            });
        }
        DebugEvent::Stopped {
            reason,
            description,
            thread,
            frame,
        } => {
            set_state(SessionState::Stopped);
            if let Some(frame) = &frame
                && let Some(path) = &frame.path
            {
                let at =
                    quark_protocol::Range::point(quark_protocol::Pos::new(frame.line, frame.col));
                app.open_file(path.clone(), Some(at));
            }
            app.debug.update(|debug| {
                debug.active = Some(session);
                debug.stopped = Some(StoppedAt {
                    session,
                    thread,
                    reason,
                    description,
                    frame,
                });
            });
        }
        DebugEvent::Error { message } => app.toast(Toast::error(message)),
        DebugEvent::Ended => {
            app.debug.update(|debug| {
                debug.sessions.retain(|info| info.id != session);
                if debug
                    .stopped
                    .as_ref()
                    .is_some_and(|stopped| stopped.session == session)
                {
                    debug.stopped = None;
                }
                if debug.active == Some(session) {
                    debug.active = debug.sessions.last().map(|info| info.id);
                }
            });
        }
        // Output, breakpoint verification and exit codes are shown by the
        // debug panels, which listen for themselves.
        DebugEvent::Output { .. } | DebugEvent::Breakpoints { .. } | DebugEvent::Exited { .. } => {}
    }
}

/// Global shortcuts. The listener runs in the capture phase so that a bound
/// chord wins over whatever has focus; chords nobody bound continue to the
/// focused element (the editor, a text field, the terminal).
fn install_keys(app: App) {
    let handler =
        Closure::<dyn FnMut(web_sys::KeyboardEvent)>::new(move |event: web_sys::KeyboardEvent| {
            if event.is_composing() || event.default_prevented() {
                return;
            }
            let Some(chord) = Chord::from_event(&event) else {
                return;
            };
            let focused = active_element();
            let in_terminal = focused.as_ref().is_some_and(|element| {
                element
                    .closest("[data-keys='terminal']")
                    .ok()
                    .flatten()
                    .is_some()
            });
            // A terminal needs Ctrl+letter for itself (Ctrl+C, Ctrl+R …).
            if in_terminal
                && chord.ctrl
                && !chord.shift
                && !chord.alt
                && !chord.meta
                && chord.key != "`"
            {
                return;
            }
            // Typing in a field must never trigger a command.
            if chord.is_plain() && !chord.key.starts_with('F') && util::focus_in_text_input() {
                return;
            }
            // Modal surfaces own the keyboard while they are open.
            if app.dialog.with_untracked(Option::is_some)
                || app.menu.with_untracked(Option::is_some)
            {
                return;
            }
            if let Some(command) = app.command_for(&chord) {
                event.prevent_default();
                event.stop_propagation();
                command.run.run(());
            }
        });
    _ = window().add_event_listener_with_callback_and_bool(
        "keydown",
        handler.as_ref().unchecked_ref(),
        true,
    );
    // Lives as long as the window.
    handler.forget();
}
