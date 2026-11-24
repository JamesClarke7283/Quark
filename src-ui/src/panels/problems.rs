// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! The Problems panel: every diagnostic the language tools have reported.

use leptos::prelude::*;
use quark_protocol::{Range, Severity};
use quark_ui_kit::{
    prelude::*,
    util::{plural, relative_path},
};

/// Problems shown at most; beyond this the list says how many more exist.
const MAX_SHOWN: usize = 800;

pub fn severity_icon(severity: Severity) -> (&'static str, &'static str) {
    match severity {
        Severity::Error => ("error", "text-error"),
        Severity::Warning => ("warning", "text-warning"),
        Severity::Info => ("info", "text-info"),
        Severity::Hint => ("lightbulb", "text-on-surface-variant"),
    }
}

#[component]
pub fn ProblemsPanel() -> impl IntoView {
    let app = use_app();
    let files = Memo::new(move |_| app.diagnostics.with(|store| store.files()));
    let root = Memo::new(move |_| {
        app.workspace.with(|workspace| {
            workspace
                .as_ref()
                .map(|w| w.root.clone())
                .unwrap_or_default()
        })
    });
    view! {
        <div class="min-h-0 flex-1 overflow-y-auto px-1.5 pb-2 font-sans">
            {move || {
                let files = files.get();
                if files.is_empty() {
                    return view! {
                        <EmptyState
                            icon="check_circle"
                            title="No problems"
                            hint="Errors and warnings from the compiler, linters and language servers are listed here."
                        />
                    }
                        .into_any();
                }
                let total: usize = files.iter().map(|(_, list)| list.len()).sum();
                let mut budget = MAX_SHOWN;
                let root = root.get();
                let groups = files
                    .into_iter()
                    .map(|(path, list)| {
                        let shown: Vec<_> = list.iter().take(budget).cloned().collect();
                        budget -= shown.len();
                        let errors = list.iter().filter(|diagnostic| diagnostic.severity == Severity::Error).count();
                        let relative = relative_path(&root, &path).to_owned();
                        let open_path = path.clone();
                        view! {
                            <section>
                                <button
                                    type="button"
                                    class="row state w-full text-left"
                                    on:click={
                                        let path = path.clone();
                                        move |_| app.open_file(path.clone(), None)
                                    }
                                >
                                    <FileBadge path=path.clone() />
                                    <span class="min-w-0 truncate font-[620]">{relative}</span>
                                    <span class="badge bg-surface-container-highest text-on-surface-variant" class=(["bg-error-container", "text-on-error-container"], errors > 0)>
                                        {list.len()}
                                    </span>
                                </button>
                                {shown
                                    .into_iter()
                                    .map(|diagnostic| {
                                        let (icon, tone) = severity_icon(diagnostic.severity);
                                        let at = diagnostic.range.start;
                                        let path = open_path.clone();
                                        let origin = match (&diagnostic.code, diagnostic.source.is_empty()) {
                                            (Some(code), false) => format!("{} {code}", diagnostic.source),
                                            (Some(code), true) => code.clone(),
                                            (None, _) => diagnostic.source.clone(),
                                        };
                                        view! {
                                            <button
                                                type="button"
                                                class="row state h-auto min-h-7 w-full items-start gap-2 py-1 pl-7 text-left"
                                                on:click=move |_| app.open_file(path.clone(), Some(Range::point(at)))
                                            >
                                                <span class=format!("icon icon-fill mt-px text-[1.0625rem] {tone}") aria-hidden="true">{icon}</span>
                                                <span class="selectable min-w-0 flex-1 whitespace-pre-wrap text-sm">{diagnostic.message.clone()}</span>
                                                <span class="flex-none text-xs text-on-surface-variant">{origin}</span>
                                                <span class="w-24 flex-none text-right text-xs text-on-surface-variant tabular-nums">
                                                    {format!("Ln {}, Col {}", at.line + 1, at.col + 1)}
                                                </span>
                                            </button>
                                        }
                                    })
                                    .collect_view()}
                            </section>
                        }
                    })
                    .collect_view();
                view! {
                    {groups}
                    {(total > MAX_SHOWN)
                        .then(|| {
                            view! {
                                <p class="px-3 py-2 text-xs text-on-surface-variant">
                                    {format!("And {} more.", plural(total - MAX_SHOWN, "problem", "problems"))}
                                </p>
                            }
                        })}
                }
                    .into_any()
            }}
        </div>
    }
}
