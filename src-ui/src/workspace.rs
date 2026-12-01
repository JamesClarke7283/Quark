// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! Opening and closing folders, and remembering what was open in them.

use std::collections::BTreeSet;

use leptos::prelude::*;
use quark_protocol::{
    Pos, Range,
    settings::{TabState, WorkspaceSession},
};
use quark_ui_kit::{prelude::*, state::Diagnostics, ui::dialog, util};

/// State of the workspace that only the workbench needs.
#[derive(Clone, Copy)]
pub struct Session {
    /// Directories expanded in the explorer.
    pub expanded: RwSignal<BTreeSet<String>>,
    /// Set while a session is being restored, so that restoring does not
    /// trigger a save of the half-restored state.
    restoring: RwSignal<bool>,
}

impl Session {
    pub fn provide() -> Session {
        let session = Session {
            expanded: RwSignal::new(BTreeSet::new()),
            restoring: RwSignal::new(false),
        };
        provide_context(session);
        session
    }
}

pub fn use_session() -> Session {
    expect_context::<Session>()
}

/// If any open tab has unsaved changes, ask the user whether to save them,
/// discard them or cancel; otherwise run `proceed` straight away.
pub fn confirm_unsaved(
    app: App,
    title: &'static str,
    discard_label: &'static str,
    save_label: &'static str,
    proceed: impl Fn() + Send + Sync + 'static,
) {
    let unsaved: Vec<String> = app.tabs.with_untracked(|tabs| {
        tabs.iter()
            .filter(|tab| tab.dirty)
            .map(|tab| tab.title())
            .collect()
    });
    if unsaved.is_empty() {
        return proceed();
    }
    let message = match unsaved.as_slice() {
        [one] => format!("{one} has changes that are not saved."),
        many => format!(
            "{} files have changes that are not saved: {}.",
            many.len(),
            many.join(", ")
        ),
    };
    let proceed = std::sync::Arc::new(proceed);
    let after_discard = std::sync::Arc::clone(&proceed);
    let after_save = std::sync::Arc::clone(&proceed);
    app.dialog.set(Some(dialog::DialogState {
        icon: "",
        title: title.to_owned(),
        message,
        input: None,
        buttons: vec![
            dialog::DialogButton::new(discard_label, ButtonKind::Text, move |_| after_discard()),
            dialog::DialogButton::cancel(),
            dialog::DialogButton::new(save_label, ButtonKind::Filled, move |_| {
                let after_save = std::sync::Arc::clone(&after_save);
                spawn(async move {
                    if app.save_all().await {
                        after_save();
                    }
                });
            })
            .primary(),
        ],
    }));
}

/// Let the user pick a folder and open it, asking about unsaved changes first.
pub fn pick_and_open(app: App) {
    spawn(async move {
        match api::dialog_pick_folder().await {
            Ok(Some(path)) => open_confirmed(app, path),
            Ok(None) => {}
            Err(error) => app.error("Could not show the folder picker", &error),
        }
    });
}

/// Open a folder as the workspace, asking first if the current folder has
/// unsaved changes.
pub fn open_confirmed(app: App, path: String) {
    let same = app
        .workspace
        .with_untracked(|workspace| workspace.as_ref().is_some_and(|w| w.root == path));
    if same {
        return;
    }
    confirm_unsaved(
        app,
        "Save your changes before switching folders?",
        "Switch without saving",
        "Save all and switch",
        move || {
            let path = path.clone();
            spawn(async move { open(app, path, false).await });
        },
    );
}

/// Open a folder as the workspace. `quiet` is for start-up: a folder that
/// no longer exists then just leads to the start page.
pub async fn open(app: App, path: String, quiet: bool) {
    save_now(app).await;
    let info = match api::workspace_open(&path).await {
        Ok(info) => info,
        Err(error) => {
            if quiet {
                log::warn!("Could not reopen {path}: {error}");
            } else {
                app.error("Could not open the folder", &error);
            }
            if app.tabs.with_untracked(Vec::is_empty) {
                app.open_tab(TabKind::Welcome, false);
            }
            return;
        }
    };
    let session = use_session_untracked();

    // Start from a clean slate.
    app.clear_tabs();
    app.cursor.set(None);
    app.nav.update(|nav| nav.clear());
    app.diagnostics.set(Diagnostics::default());
    app.servers.set(Vec::new());
    app.breakpoints.set(Default::default());
    app.selected_run.set(None);
    app.selected_build.set(None);
    _ = api::window_set_title(&format!("{} — Quark", info.name)).await;
    let root = info.root.clone();
    app.workspace.set(Some(info));

    if let Some(session) = session {
        session.restoring.set(true);
        session.expanded.set(BTreeSet::new());
    }
    match api::session_load().await {
        Ok(stored) => restore(app, session, &root, stored),
        Err(error) => log::warn!("Could not load the workspace session: {error}"),
    }
    if app.tabs.with_untracked(Vec::is_empty) {
        app.open_tab(TabKind::Welcome, false);
    }
    if let Some(session) = session {
        session.restoring.set(false);
    }

    app.refresh_git();
    app.refresh_run_targets();
    if let Ok(recent) = api::workspace_recent().await {
        app.recent.set(recent);
    }
    if let Ok(reports) = api::lang_diagnostics().await {
        app.diagnostics.update(|store| store.seed(reports));
    }
    // Like the problems above: a server that has reported its state while
    // this list was on its way has said something newer.
    if let Ok(servers) = api::lang_servers().await {
        app.servers.update(|known| {
            for server in servers {
                if !known.iter().any(|heard| heard.id == server.id) {
                    known.push(server);
                }
            }
        });
    }
}

fn use_session_untracked() -> Option<Session> {
    use_context::<Session>()
}

fn restore(app: App, session: Option<Session>, root: &str, stored: WorkspaceSession) {
    if let Some(session) = session {
        session.expanded.set(
            stored
                .expanded
                .into_iter()
                .filter(|path| util::is_within(root, path))
                .collect(),
        );
    }
    app.breakpoints.set(stored.breakpoints);
    app.selected_run.set(stored.last_run);
    app.selected_build.set(stored.last_build);
    let ids = app.restore_tabs(
        stored.tabs.iter().map(|tab| {
            (
                TabKind::File {
                    path: tab.path.clone(),
                },
                tab.pinned,
                tab.group,
            )
        }),
        stored.active,
        stored.side,
    );
    app.split
        .set(f64::from(stored.split.unwrap_or(0.5)).clamp(0.15, 0.85));
    // The assistant puts the conversation back on show when it sees this.
    app.conversation.set(stored.conversation);
    let active = app.active_tab.get_untracked();
    let shown = ids
        .iter()
        .zip(&stored.tabs)
        .find(|(id, _)| Some(**id) == active);
    if let Some((_, tab)) = shown {
        let nonce = app.next_id();
        app.reveal.set(Some(quark_ui_kit::state::Reveal {
            path: tab.path.clone(),
            range: Some(Range::point(tab.cursor)),
            // The keyboard goes to the editor, unless the user has begun
            // typing somewhere else while the folder was opening.
            focus: !util::focus_in_text_input(),
            nonce,
        }));
    }
}

/// Close the folder and return to the start page, asking about unsaved
/// changes first.
pub fn close(app: App) {
    confirm_unsaved(
        app,
        "Save your changes before closing the folder?",
        "Close without saving",
        "Save all and close",
        move || {
            spawn(async move {
                save_now(app).await;
                if let Err(error) = api::workspace_close().await {
                    app.error("Could not close the folder", &error);
                    return;
                }
                app.workspace.set(None);
                app.clear_tabs();
                app.cursor.set(None);
                app.nav.update(|nav| nav.clear());
                app.diagnostics.set(Diagnostics::default());
                app.servers.set(Vec::new());
                app.breakpoints.set(Default::default());
                app.selected_run.set(None);
                app.selected_build.set(None);
                app.git.set(Default::default());
                app.run_targets.set(Default::default());
                app.debug.update(|debug| {
                    if debug.sessions.is_empty() {
                        debug.breakpoints.clear();
                    }
                });
                app.open_tab(TabKind::Welcome, false);
                _ = api::window_set_title("Quark").await;
            });
        },
    );
}

fn snapshot(app: App, session: Session) -> WorkspaceSession {
    let active = app.active_tab.get();
    let side = app.side_tab.get();
    let cursor = app.cursor.get();
    let mut active_index = None;
    let mut side_index = None;
    let tabs: Vec<TabState> = app.tabs.with(|tabs| {
        tabs.iter()
            .filter_map(|tab| match &tab.kind {
                TabKind::File { path } if !tab.preview => Some((tab, path)),
                _ => None,
            })
            .enumerate()
            .map(|(index, (tab, path))| {
                if Some(tab.id) == active {
                    active_index = Some(index);
                }
                if Some(tab.id) == side {
                    side_index = Some(index);
                }
                let position = cursor
                    .as_ref()
                    .filter(|cursor| cursor.path == *path)
                    .map(|cursor| Pos::new(cursor.line, cursor.col))
                    .unwrap_or_default();
                TabState {
                    path: path.clone(),
                    cursor: position,
                    scroll_top: 0.0,
                    preview: false,
                    pinned: tab.pinned,
                    group: tab.group,
                }
            })
            .collect()
    });
    WorkspaceSession {
        tabs,
        active: active_index,
        side: side_index,
        split: side.is_some().then(|| app.split.get() as f32),
        expanded: session.expanded.get().into_iter().collect(),
        breakpoints: app.breakpoints.get(),
        last_run: app.selected_run.get(),
        last_build: app.selected_build.get(),
        browser_url: None,
        conversation: app.conversation.get(),
    }
}

pub async fn save_now(app: App) {
    let Some(session) = use_session_untracked() else {
        return;
    };
    if app.workspace.with_untracked(Option::is_none) {
        return;
    }
    let stored = untrack(|| snapshot(app, session));
    if let Err(error) = api::session_save(&stored).await {
        log::warn!("Could not save the workspace session: {error}");
    }
}

/// Save the session a moment after anything in it changes.
pub fn autosave(app: App, session: Session) {
    let pending = StoredValue::new(0u32);
    Effect::new(move |_| {
        // Track everything the snapshot reads.
        let stored = snapshot(app, session);
        if app.workspace.with(Option::is_none) || session.restoring.get() {
            return;
        }
        let ticket = pending.get_value().wrapping_add(1);
        pending.set_value(ticket);
        _ = set_timeout(
            move || {
                if pending.get_value() != ticket {
                    return;
                }
                spawn(async move {
                    if let Err(error) = api::session_save(&stored).await {
                        log::warn!("Could not save the workspace session: {error}");
                    }
                });
            },
            std::time::Duration::from_millis(900),
        );
    });
}
