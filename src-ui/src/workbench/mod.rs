// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! The editor area: one group of tabs or two side by side, each with what
//! its tab shows, and the run controls.

mod diff;
mod drag;
mod run;
pub mod tabs;
mod welcome;

use leptos::{html, prelude::*};
use quark_ui_kit::{prelude::*, ui::splitter::Splitter};

/// The least share of the editor area a group keeps beside the other.
const MIN_SHARE: f64 = 0.15;

#[component]
pub fn EditorArea() -> impl IntoView {
    let app = use_app();
    let area = NodeRef::<html::Main>::new();
    let dragging = drag::install(app);

    // What can be run depends on the focused file.
    Effect::new(move |_| {
        app.workspace.track();
        app.active_path();
        app.refresh_run_targets();
    });

    // Non-file views (start page, diffs, empty workbench) have no text cursor.
    let on_file = Memo::new(move |_| {
        app.active()
            .is_some_and(|tab| matches!(tab.kind, TabKind::File { .. }))
    });
    Effect::new(move |_| {
        if !on_file.get() && app.cursor.with_untracked(Option::is_some) {
            app.cursor.set(None);
        }
    });

    let split = Memo::new(move |_| app.is_split());
    let resize = move |delta: f64| {
        let width = area
            .get_untracked()
            .map(|area| f64::from(area.client_width()))
            .unwrap_or(0.0);
        if width > 1.0 {
            app.split.update(|share| {
                *share = (*share + delta / width).clamp(MIN_SHARE, 1.0 - MIN_SHARE)
            });
        }
    };

    view! {
        <main node_ref=area class="flex min-h-0 min-w-0 flex-1" data-editor-area="">
            <EditorGroup group=0 />
            <Show when=move || split.get()>
                <Splitter
                    vertical=true
                    on_drag=resize
                    on_reset=move |()| app.split.set(0.5)
                    label="Resize the editors"
                />
                <EditorGroup group=1 />
            </Show>
            <drag::DragLayer drag=dragging />
        </main>
    }
}

/// One group of tabs and what the tab it shows is about.
#[component]
fn EditorGroup(group: u8) -> impl IntoView {
    let app = use_app();
    // Rebuild the content only when the identity of the tab changes.
    let shown = Memo::new(move |_| {
        let id = app.group_tab(group)?;
        app.tabs.with(|tabs| {
            tabs.iter()
                .find(|tab| tab.id == id)
                .map(|tab| (tab.id, tab.kind.clone()))
        })
    });
    // The run controls sit at the far end of the editor area.
    let last = Memo::new(move |_| group == 1 || !app.is_split());
    let share = move || {
        let first = app.split.get().clamp(MIN_SHARE, 1.0 - MIN_SHARE);
        let share = if group == 0 { first } else { 1.0 - first };
        if app.is_split() {
            format!("background:var(--color-editor);flex:{share:.4} 1 0%")
        } else {
            "background:var(--color-editor)".to_owned()
        }
    };
    // Something to put beside the others: any tab but the only one.
    let can_move = Memo::new(move |_| app.tabs.with(|tabs| tabs.len() > 1));

    view! {
        <section class="island flex min-h-0 min-w-0 flex-1 flex-col" style=share data-editor-group=group>
            <header class="@container flex h-11 flex-none items-center gap-1 pl-1.5 pr-2">
                <tabs::TabStrip group=group />
                <Show when=move || can_move.get()>
                    <IconButton
                        icon="splitscreen_right"
                        label=Signal::derive(move || {
                            if !app.is_split() {
                                "Move this tab to a second group".to_owned()
                            } else if group == 0 {
                                "Move this tab to the right group".to_owned()
                            } else {
                                "Move this tab to the left group".to_owned()
                            }
                        })
                        keys=Signal::derive(move || app.key_label("tab.moveAcross"))
                        on_click=move |_| {
                            if let Some(id) = app.group_tab_untracked(group) {
                                tabs::move_across(app, id);
                            }
                        }
                    />
                </Show>
                <Show when=move || last.get()>
                    <run::RunControls />
                </Show>
            </header>
            <div
                class="relative flex min-h-0 flex-1 flex-col"
                // Whatever is pressed in here, the user has turned to this group.
                on:pointerdown=move |_| app.focus_group(group)
            >
                {move || match shown.get() {
                    // The start page would only flash by before the folder
                    // and its tabs come back.
                    None if app.starting.get() => ().into_any(),
                    None => view! { <welcome::Welcome /> }.into_any(),
                    Some((_, TabKind::Welcome)) => view! { <welcome::Welcome /> }.into_any(),
                    Some((_, TabKind::File { path })) => view! { <crate::editor::FileView path=path /> }.into_any(),
                    Some((_, TabKind::Diff { path, target })) => {
                        view! { <diff::DiffView source=diff::DiffSource::Working { path, target } /> }.into_any()
                    }
                    Some((_, TabKind::CommitDiff { commit, short_id, rel_path })) => {
                        view! { <diff::DiffView source=diff::DiffSource::Commit { commit, short_id, rel_path } /> }.into_any()
                    }
                }}
            </div>
        </section>
    }
}
