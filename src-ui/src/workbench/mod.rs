// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! The editor island: tabs, the run controls, and whatever the active tab
//! shows.

mod diff;
mod run;
pub mod tabs;
mod welcome;

use leptos::prelude::*;
use quark_ui_kit::prelude::*;

#[component]
pub fn EditorArea() -> impl IntoView {
    let app = use_app();

    // What can be run depends on the focused file.
    Effect::new(move |_| {
        app.workspace.track();
        app.active_path();
        app.refresh_run_targets();
    });

    // Rebuild the content only when the active tab's identity changes.
    let active = Memo::new(move |_| app.active().map(|tab| (tab.id, tab.kind)));
    // Non-file views (start page, diffs, empty workbench) have no text cursor.
    Effect::new(move |_| {
        if !matches!(active.get(), Some((_, TabKind::File { .. })))
            && app.cursor.with_untracked(Option::is_some)
        {
            app.cursor.set(None);
        }
    });

    view! {
        <main class="island flex min-h-0 min-w-0 flex-1 flex-col" style="background:var(--color-editor)">
            <header class="flex h-11 flex-none items-center gap-1 pl-1.5 pr-2">
                <tabs::TabStrip />
                <run::RunControls />
            </header>
            <div class="relative flex min-h-0 flex-1 flex-col">
                {move || match active.get() {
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
        </main>
    }
}
