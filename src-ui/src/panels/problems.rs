// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! The Problems panel: every diagnostic the language tools have reported.

use leptos::prelude::*;
use quark_protocol::{Range, Severity, lang::Diagnostic};
use quark_ui_kit::{
    prelude::*,
    state::ProblemFilter,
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

/// The problems to list, by file, and how many match `filter` in all. When
/// there are more than `most`, the milder ones are left out first: an error
/// is never crowded out by suggestions about other files.
fn choose(
    files: Vec<(String, Vec<Diagnostic>)>,
    filter: ProblemFilter,
    most: usize,
) -> (Vec<(String, Vec<Diagnostic>)>, usize) {
    const ORDER: [Severity; 4] = [
        Severity::Error,
        Severity::Warning,
        Severity::Info,
        Severity::Hint,
    ];
    // How many of each kind there is room for.
    let mut room = most;
    let mut total = 0;
    let mut quota = ORDER.map(|severity| {
        let count = files
            .iter()
            .flat_map(|(_, list)| list)
            .filter(|problem| problem.severity == severity && filter.shows(severity))
            .count();
        total += count;
        let taken = count.min(room);
        room -= taken;
        (severity, taken)
    });
    let chosen = files
        .into_iter()
        .filter_map(|(path, mut list)| {
            list.retain(|problem| {
                quota
                    .iter_mut()
                    .find(|(severity, left)| *severity == problem.severity && *left > 0)
                    .map(|(_, left)| *left -= 1)
                    .is_some()
            });
            (!list.is_empty()).then_some((path, list))
        })
        .collect();
    (chosen, total)
}

/// The buttons that choose what is listed, each with how many there are.
#[component]
fn Filters() -> impl IntoView {
    let app = use_app();
    let counts = Memo::new(move |_| {
        app.diagnostics.with(|store| {
            let (errors, warnings) = store.counts();
            (errors, warnings, store.suggestions())
        })
    });
    let chip = move |severity: Severity,
                     (one, many): (&'static str, &'static str),
                     count: fn((usize, usize, usize)) -> usize,
                     flip: fn(&mut ProblemFilter)| {
        let (icon, tone) = severity_icon(severity);
        view! {
            <button
                type="button"
                class="chip"
                aria-pressed=move || app.problem_filter.get().shows(severity).to_string()
                on:click=move |_| app.problem_filter.update(flip)
            >
                <span class=format!("icon icon-fill text-[1rem] {tone}") aria-hidden="true">{icon}</span>
                {move || plural(count(counts.get()), one, many)}
            </button>
        }
    };
    view! {
        <div class="flex flex-none flex-wrap gap-1.5 px-3 py-1.5 font-sans" role="group" aria-label="Problems to list">
            {chip(Severity::Error, ("error", "errors"), |counts| counts.0, |filter| filter.errors = !filter.errors)}
            {chip(Severity::Warning, ("warning", "warnings"), |counts| counts.1, |filter| filter.warnings = !filter.warnings)}
            {chip(Severity::Info, ("suggestion", "suggestions"), |counts| counts.2, |filter| filter.suggestions = !filter.suggestions)}
        </div>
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
    let any = Memo::new(move |_| files.with(|files| !files.is_empty()));
    view! {
        {move || any.get().then(|| view! { <Filters /> })}
        <div class="min-h-0 flex-1 overflow-y-auto px-1.5 pb-2 font-sans">
            {move || {
                let files = files.get();
                if files.is_empty() {
                    return view! {
                        <EmptyState
                            icon="check_circle"
                            title="No problems"
                            hint="Errors, warnings and suggestions from the compiler, linters and language servers are listed here."
                        />
                    }
                        .into_any();
                }
                let (files, total) = choose(files, app.problem_filter.get(), MAX_SHOWN);
                if files.is_empty() {
                    return view! {
                        <p class="px-3 py-2 text-sm text-on-surface-variant">
                            "The problems there are of kinds that are switched off above."
                        </p>
                    }
                        .into_any();
                }
                let root = root.get();
                let groups = files
                    .into_iter()
                    .map(|(path, list)| {
                        let count = list.len();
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
                                        {count}
                                    </span>
                                </button>
                                {list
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

#[cfg(test)]
mod tests {
    use super::*;

    fn problem(line: u32, severity: Severity) -> Diagnostic {
        Diagnostic {
            range: Range::on_line(line, 0, 1),
            severity,
            message: String::new(),
            source: String::new(),
            code: None,
            code_href: None,
            tags: Vec::new(),
            related: Vec::new(),
        }
    }

    #[test]
    fn suggestions_never_crowd_out_errors() {
        let files = vec![
            (
                "a.py".to_owned(),
                vec![
                    problem(1, Severity::Info),
                    problem(2, Severity::Info),
                    problem(3, Severity::Hint),
                ],
            ),
            (
                "b.py".to_owned(),
                vec![problem(1, Severity::Warning), problem(2, Severity::Error)],
            ),
        ];
        let lines = |chosen: &[(String, Vec<Diagnostic>)]| -> Vec<(String, Vec<u32>)> {
            chosen
                .iter()
                .map(|(path, list)| {
                    let lines = list.iter().map(|problem| problem.range.start.line);
                    (path.clone(), lines.collect())
                })
                .collect()
        };
        let all = ProblemFilter::default();
        let (chosen, total) = choose(files.clone(), all, 3);
        assert_eq!(total, 5);
        assert_eq!(
            lines(&chosen),
            [
                ("a.py".to_owned(), vec![1]),
                ("b.py".to_owned(), vec![1, 2])
            ]
        );
        let quiet = ProblemFilter {
            suggestions: false,
            ..all
        };
        let (chosen, total) = choose(files, quiet, 100);
        assert_eq!(total, 2);
        assert_eq!(lines(&chosen), [("b.py".to_owned(), vec![1, 2])]);
    }
}
