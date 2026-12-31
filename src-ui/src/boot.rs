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
    install_mouse_navigation(app);
    install_guards();
    install_code_buttons(app);
    keep_focus(app);
    fetch_now_and_then(app);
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
        // After a reload of the interface the backend may still be
        // debugging: pick the sessions up again.
        if let Ok(sessions) = api::debug_sessions().await
            && !sessions.is_empty()
        {
            app.debug.update(|debug| {
                debug.active = sessions.last().map(|session| session.id);
                debug.sessions = sessions;
            });
        }
        app.starting.set(false);
        #[cfg(feature = "demo")]
        crate::demo::apply(app);
        dismiss_loading_screen();
    });
}

/// Take away the loading screen that the page shows from its first moment
/// (`index.html`): fade it out, then remove it.
fn dismiss_loading_screen() {
    let Some(screen) = document().get_element_by_id("boot") else {
        return;
    };
    _ = screen.set_attribute("data-done", "");
    // Once the fade (`styles/boot.css`) is over.
    util::later(420, move || screen.remove());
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
        app.fs_changed.update(|log| log.push(change.paths));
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
            // With the run log in view its header already says how the
            // task ended; a toast on top of the output only hides it.
            _ if app.panel_visible_untracked(PanelId::RunLog) => {}
            Some(0) => app.success(format!("“{}” finished in {took}", task.label)),
            Some(code) => app.toast(
                Toast::error(format!("“{}” failed with exit code {code}", task.label))
                    .action("Show output", move || app.reveal_panel(PanelId::RunLog)),
            ),
            None => app.toast(Toast::error(format!("“{}” was terminated", task.label))),
        }
        if finished.exit_code == Some(0)
            && let Some(server) = quark_ui_kit::state::installs_server(&task).map(str::to_owned)
        {
            spawn(async move {
                if let Err(error) = api::lang_restart_server(&server).await {
                    app.error("Could not start the language server", &error);
                }
            });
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
    // The window was asked to close while something is unsaved.
    ipc::on::<serde_json::Value>(events::UI_CLOSE_REQUESTED, move |_| {
        crate::commands::quit(app)
    });
    // The backend lets the window close at once unless told that there is
    // something to lose.
    let unsaved = Memo::new(move |_| app.tabs.with(|tabs| tabs.iter().any(|tab| tab.dirty)));
    Effect::new(move |_| {
        let unsaved = unsaved.get();
        spawn(async move {
            _ = api::app_set_unsaved(unsaved).await;
        });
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
                // Stepping through a file is not a string of jumps to come
                // back from; stopping in another file is one.
                let focus = !util::focus_in_text_input();
                if app.active_path_untracked().as_deref() == Some(path.as_str()) {
                    app.show_file(path.clone(), Some(at), false, focus);
                } else {
                    app.open_file_with(path.clone(), Some(at), false, focus);
                }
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
        DebugEvent::Breakpoints { path, breakpoints } => {
            app.debug.update(|debug| {
                if breakpoints.is_empty() {
                    debug.breakpoints.remove(&path);
                } else {
                    debug.breakpoints.insert(path, breakpoints);
                }
            });
        }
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
                if debug.sessions.is_empty() {
                    debug.breakpoints.clear();
                }
            });
        }
        // Output and exit codes are shown by the debug panels, which listen for
        // themselves.
        DebugEvent::Output { .. } | DebugEvent::Exited { .. } => {}
    }
}

/// Global shortcuts. The listener runs in the capture phase so that a bound
/// chord wins over whatever has focus; chords nobody bound continue to the
/// focused element (the editor, a text field, the terminal).
fn install_keys(app: App) {
    let browser = expect_context::<crate::panels::browser::BrowserStore>();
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
            // And Alt with an arrow, which shells move by words with.
            if in_terminal
                && chord.alt
                && !chord.ctrl
                && !chord.meta
                && chord.key.starts_with("Arrow")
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
                || matches!(
                    app.overlay.get_untracked(),
                    Overlay::Settings(_)
                        | Overlay::About
                        | Overlay::Documentation
                        | Overlay::Python
                        | Overlay::Dependencies(_)
                )
            {
                return;
            }
            // Ctrl+T and its kind mean something else in the browser panel.
            if browser.handle_key(app, &chord) {
                event.prevent_default();
                event.stop_propagation();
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

/// The "back" and "forward" buttons a mouse may have on its side go back and
/// forward through the places the user has been.
fn install_mouse_navigation(app: App) {
    let handler =
        Closure::<dyn FnMut(web_sys::MouseEvent)>::new(move |event: web_sys::MouseEvent| {
            let go: fn(&App) = match event.button() {
                3 => App::go_back,
                4 => App::go_forward,
                _ => return,
            };
            event.prevent_default();
            if app.dialog.with_untracked(Option::is_none) {
                go(&app);
            }
        });
    _ = window().add_event_listener_with_callback("mouseup", handler.as_ref().unchecked_ref());
    handler.forget();
}

/// Chords a web view acts on by itself — reload, print, find in page, view
/// source, history — and that have no place in an application.
fn is_browser_shortcut(chord: &Chord) -> bool {
    let main = if util::is_mac() {
        chord.meta
    } else {
        chord.ctrl
    };
    match chord.key.as_str() {
        "F3" | "F5" | "F7" | "BrowserBack" | "BrowserForward" | "BrowserRefresh" => true,
        "R" | "P" | "F" | "G" | "U" | "J" | "H" | "D" | "O" | "S" | "E" => main && !chord.alt,
        "ArrowLeft" | "ArrowRight" => chord.alt && !chord.ctrl && !chord.meta && !util::is_mac(),
        "[" | "]" => util::is_mac() && chord.meta,
        _ => false,
    }
}

/// Keep the web view from behaving like a browser: no page menu with
/// "Reload" and "Back" behind a right click, and no browser shortcuts.
/// Both listeners run after everything else has had its say, so whatever
/// the interface handles itself is unaffected.
fn install_guards() {
    let menu = Closure::<dyn FnMut(web_sys::MouseEvent)>::new(move |event: web_sys::MouseEvent| {
        if event.default_prevented() {
            return;
        }
        // Text fields keep the system's menu: it has cut, copy and paste.
        let editable = util::event_element(&event).is_some_and(|element| {
            element
                .closest("input, textarea, [contenteditable='true']")
                .ok()
                .flatten()
                .is_some_and(|field| !field.class_list().contains("ed-input"))
        });
        if !editable {
            event.prevent_default();
        }
    });
    _ = window().add_event_listener_with_callback("contextmenu", menu.as_ref().unchecked_ref());
    menu.forget();

    let keys =
        Closure::<dyn FnMut(web_sys::KeyboardEvent)>::new(move |event: web_sys::KeyboardEvent| {
            if event.default_prevented() {
                return;
            }
            if Chord::from_event(&event).is_some_and(|chord| is_browser_shortcut(&chord)) {
                event.prevent_default();
            }
        });
    _ = window().add_event_listener_with_callback("keydown", keys.as_ref().unchecked_ref());
    keys.forget();
}

/// Give the keyboard back to whatever had it when a dialog, a menu, the
/// palette or the settings close: without this the focus is left on the
/// page itself and typing goes nowhere until the next click.
fn keep_focus(app: App) {
    let before = StoredValue::new_local(None::<web_sys::HtmlElement>);
    Effect::new(move |was_open: Option<bool>| {
        let open = !matches!(app.overlay.get(), Overlay::None)
            || app.menu.with(Option::is_some)
            || app.dialog.with(Option::is_some);
        match (was_open.unwrap_or(false), open) {
            (false, true) => {
                let focused = active_element()
                    .and_then(|element| element.dyn_into::<web_sys::HtmlElement>().ok())
                    .filter(|element| element.tag_name() != "BODY");
                before.set_value(focused);
            }
            (true, false) => {
                let Some(element) = before.try_update_value(Option::take).flatten() else {
                    return open;
                };
                // After the surface is gone and whatever it started has
                // taken the focus it wants.
                util::next_frame(move || {
                    util::next_frame(move || {
                        let lost = active_element().is_none_or(|now| now.tag_name() == "BODY");
                        if lost && element.is_connected() {
                            _ = element.focus();
                        }
                    });
                });
            }
            _ => {}
        }
        open
    });
}

/// With "Fetch automatically" on, ask the remote for new commits every few
/// minutes, quietly: the branch's ahead and behind counts stay current, and
/// a remote that cannot be reached is not worth a message each time.
fn fetch_now_and_then(app: App) {
    const EVERY_MS: u32 = 3 * 60 * 1000;
    spawn(async move {
        loop {
            util::sleep(EVERY_MS).await;
            let wanted = app
                .settings
                .with_untracked(|settings| settings.git.auto_fetch)
                && app
                    .git
                    .with_untracked(|git| git.is_repo && git.upstream.is_some());
            if wanted && api::git_fetch().await.is_ok() {
                app.refresh_git();
            }
        }
    });
}

/// The buttons in the header of a block of code in a conversation (see
/// `markdown::render_chat`): copy the code, or put it into the editor.
/// Rendered Markdown is plain HTML without handlers of its own, so one
/// listener on the window serves every block.
fn install_code_buttons(app: App) {
    let click =
        Closure::<dyn FnMut(web_sys::MouseEvent)>::new(move |event: web_sys::MouseEvent| {
            let Some(button) = util::event_closest(&event, "[data-code-copy], [data-code-insert]")
            else {
                return;
            };
            let Some(code) = button
                .closest(".code-block")
                .ok()
                .flatten()
                .and_then(|block| block.query_selector("pre > code").ok().flatten())
                .and_then(|code| code.text_content())
            else {
                return;
            };
            event.prevent_default();
            if button.has_attribute("data-code-insert") {
                if app.hooks().insert.run(code) {
                    app.info("Inserted at the cursor.");
                } else {
                    app.info("Open a file first: the code goes where its cursor is.");
                }
                return;
            }
            spawn(async move {
                match api::clipboard_write(&code).await {
                    Ok(()) => app.info("Copied."),
                    Err(error) => app.error("Could not copy the code", &error),
                }
            });
        });
    _ = window().add_event_listener_with_callback("click", click.as_ref().unchecked_ref());
    click.forget();
}
