// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! Search and replace across the folder.

use leptos::prelude::*;
use quark_protocol::{
    Pos, Range,
    search::{SearchQuery, SearchResults},
};
use quark_ui_kit::{
    prelude::*,
    ui::{button::ButtonKind, dialog, misc::Section},
    util::plural,
};

fn globs(text: &str) -> Vec<String> {
    text.split(',')
        .map(str::trim)
        .filter(|glob| !glob.is_empty())
        .map(str::to_owned)
        .collect()
}

#[component]
fn Toggle(icon: &'static str, label: &'static str, value: RwSignal<bool>) -> impl IntoView {
    view! {
        <button
            type="button"
            class="icon-btn icon-btn-sm size-6"
            aria-label=label
            aria-pressed=move || if value.get() { "true" } else { "false" }
            data-tip=label
            on:click=move |_| value.update(|value| *value = !*value)
        >
            <span class="icon" aria-hidden="true">{icon}</span>
        </button>
    }
}

#[component]
pub fn SearchPanel() -> impl IntoView {
    let app = use_app();
    let pattern = RwSignal::new(String::new());
    let replacement = RwSignal::new(String::new());
    let include = RwSignal::new(String::new());
    let exclude = RwSignal::new(String::new());
    let (case, word, regex) = (
        RwSignal::new(false),
        RwSignal::new(false),
        RwSignal::new(false),
    );
    let details = RwSignal::new(false);
    let results = RwSignal::new(None::<SearchResults>);
    let problem = RwSignal::new(None::<String>);
    let busy = RwSignal::new(false);
    let ticket = StoredValue::new(0u32);

    let query = move || SearchQuery {
        pattern: pattern.get_untracked(),
        is_regex: regex.get_untracked(),
        case_sensitive: case.get_untracked(),
        whole_word: word.get_untracked(),
        include: globs(&include.get_untracked()),
        exclude: globs(&exclude.get_untracked()),
        max_results: 0,
    };
    let run = move || {
        if pattern.with_untracked(String::is_empty) {
            results.set(None);
            problem.set(None);
            return;
        }
        let mine = ticket.get_value().wrapping_add(1);
        ticket.set_value(mine);
        busy.set(true);
        let query = query();
        spawn(async move {
            let outcome = api::search_run(&query).await;
            if ticket.try_get_value() != Some(mine) {
                return;
            }
            busy.try_set(false);
            match outcome {
                Ok(found) => {
                    problem.try_set(None);
                    results.try_set(Some(found));
                }
                Err(error) if error.kind == quark_protocol::ErrorKind::Cancelled => {}
                Err(error) => {
                    results.try_set(None);
                    problem.try_set(Some(error.message));
                }
            }
        });
    };
    // A different folder starts with a clean search.
    Effect::new(move |_| {
        app.workspace.track();
        ticket.update_value(|serial| *serial = serial.wrapping_add(1));
        results.set(None);
        problem.set(None);
        busy.set(false);
    });
    // Options take effect at once; the pattern on Enter.
    Effect::new(move |previous: Option<()>| {
        case.track();
        word.track();
        regex.track();
        if previous.is_some() {
            run();
        }
    });
    let replace_all = move || {
        let Some(found) = results.get_untracked() else {
            return;
        };
        let query = query();
        let with = replacement.get_untracked();
        let message = format!(
            "{} in {} will be replaced with “{with}”. Files are saved straight away; unsaved editors are not touched.",
            plural(found.total_matches as usize, "match", "matches"),
            plural(found.files.len(), "file", "files"),
        );
        dialog::confirm(
            app,
            "Replace everywhere?",
            message,
            "Replace all",
            false,
            move || {
                let (query, with) = (query.clone(), with.clone());
                spawn(async move {
                    match api::search_replace(&query, &with).await {
                        Ok(summary) => {
                            app.success(format!(
                                "Replaced {} in {}",
                                plural(summary.replacements as usize, "match", "matches"),
                                plural(summary.files_changed as usize, "file", "files"),
                            ));
                            run();
                        }
                        Err(error) => app.error("Could not replace", &error),
                    }
                });
            },
        );
    };
    let has_folder = Memo::new(move |_| app.workspace.with(Option::is_some));

    // Showing the panel puts the cursor in the search field.
    let field = NodeRef::<leptos::html::Input>::new();
    if let Some(crate::shell::PanelVisible(visible)) = use_context() {
        Effect::new(move |_| {
            if visible.get()
                && let Some(element) = field.get()
            {
                _ = element.focus();
                element.select();
            }
        });
    }

    view! {
        <PanelHeader title="Search">
            <IconButton
                icon="tune"
                label="Files to include and exclude"
                small=true
                pressed=Signal::derive(move || details.get())
                on_click=move |_| details.update(|open| *open = !*open)
            />
        </PanelHeader>
        <div class="flex flex-none flex-col gap-1.5 px-3 pb-2">
            <TextField
                value=pattern
                placeholder="Search"
                label="Search"
                icon="search"
                mono=true
                invalid=Signal::derive(move || problem.with(Option::is_some))
                class="pr-1"
                node_ref=field
                on_enter=move |_: String| run()
            >
                <Toggle icon="match_case" label="Match case" value=case />
                <Toggle icon="match_word" label="Match whole word" value=word />
                <Toggle icon="regular_expression" label="Use regular expression" value=regex />
            </TextField>
            <div class="flex items-center gap-1.5">
                <TextField value=replacement placeholder="Replace with" label="Replace with" icon="find_replace" mono=true class="min-w-0 flex-1" />
                <Button
                    label="Replace all"
                    kind=ButtonKind::Tonal
                    small=true
                    disabled=Signal::derive(move || results.with(|results| results.as_ref().is_none_or(|found| found.total_matches == 0)))
                    on_click=move |_| replace_all()
                />
            </div>
            <Show when=move || details.get()>
                <TextField value=include placeholder="Only in, e.g. src, *.rs" label="Files to include" icon="filter_list" mono=true on_enter=move |_: String| run() />
                <TextField value=exclude placeholder="Skip, e.g. tests, *.min.js" label="Files to exclude" icon="visibility_off" mono=true on_enter=move |_: String| run() />
            </Show>
            <p class="flex min-h-5 items-center gap-2 text-xs text-on-surface-variant" class:text-error=move || problem.with(Option::is_some)>
                <Show when=move || busy.get()>
                    <Spinner class="size-3" />
                </Show>
                {move || {
                    if let Some(message) = problem.get() {
                        return message;
                    }
                    match results.get() {
                        None if !has_folder.get() => "Open a folder to search it.".to_owned(),
                        None => "Type what you are looking for and press Enter.".to_owned(),
                        Some(found) if found.total_matches == 0 => "Nothing found.".to_owned(),
                        Some(found) => {
                            format!(
                                "{} in {}{}",
                                plural(found.total_matches as usize, "result", "results"),
                                plural(found.files.len(), "file", "files"),
                                if found.truncated { " (there are more; narrow the search)" } else { "" },
                            )
                        }
                    }
                }}
            </p>
        </div>
        <div class="min-h-0 flex-1 overflow-y-auto px-1.5 pb-2">
            {move || {
                results
                    .get()
                    .map(|found| {
                        found
                            .files
                            .into_iter()
                            .map(|file| {
                                let open = RwSignal::new(true);
                                let count = file.matches.len();
                                let path = StoredValue::new(file.path.clone());
                                let matches = StoredValue::new(file.matches);
                                let title = file.rel_path.clone();
                                view! {
                                    <Section title=title count=Signal::derive(move || Some(count)) open=open>
                                        {move || {
                                            matches
                                                .get_value()
                                                .into_iter()
                                                .map(|found| {
                                                    let chars: Vec<char> = found.preview.chars().collect();
                                                    let (from, to) = (
                                                        (found.preview_start as usize).min(chars.len()),
                                                        (found.preview_end as usize).min(chars.len()),
                                                    );
                                                    // The panel is narrow: keep the match in view
                                                    // by showing only the end of a long lead-in.
                                                    const LEAD: usize = 18;
                                                    let before: String = if from > LEAD + 6 {
                                                        std::iter::once('\u{2026}')
                                                            .chain(chars[from - LEAD..from].iter().copied())
                                                            .collect()
                                                    } else {
                                                        chars[..from].iter().collect()
                                                    };
                                                    let hit: String = chars[from..to.max(from)].iter().collect();
                                                    let after: String = chars[to.max(from)..].iter().collect();
                                                    let range = Range::new(
                                                        Pos::new(found.line, found.col_start),
                                                        Pos::new(found.line, found.col_end),
                                                    );
                                                    view! {
                                                        <button
                                                            type="button"
                                                            class="row state w-full pl-7 text-left font-mono text-xs"
                                                            data-tip=format!("Line {}", found.line + 1)
                                                            on:click=move |_| app.open_file_with(path.get_value(), Some(range), true, false)
                                                            on:dblclick=move |_| app.open_file(path.get_value(), Some(range))
                                                        >
                                                            <span class="min-w-0 truncate">
                                                                {before}
                                                                <mark class="rounded-xs bg-find-match text-on-surface">{hit}</mark>
                                                                {after}
                                                            </span>
                                                        </button>
                                                    }
                                                })
                                                .collect_view()
                                        }}
                                    </Section>
                                }
                            })
                            .collect_view()
                    })
            }}
        </div>
    }
}
