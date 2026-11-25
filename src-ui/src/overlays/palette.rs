// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! The palette: one field to go to a file, run a command, jump to a symbol
//! or a line. What it does follows from the first character typed:
//! nothing = files, `>` = commands, `#` = symbols in the workspace,
//! `@` = symbols in this file, `:` = a line number.

use leptos::{html, prelude::*};
use quark_protocol::{
    Pos, Range,
    lang::{DocSymbol, SymbolKind},
};
use quark_ui_kit::{prelude::*, util::parent_dir};

/// What leads a result row.
#[derive(Clone, PartialEq)]
enum Lead {
    Icon(&'static str),
    File(String),
    Symbol(SymbolKind),
}

#[derive(Clone)]
struct Item {
    lead: Lead,
    label: String,
    /// Character indices of `label` that matched the query.
    marks: Vec<u32>,
    detail: String,
    keys: Option<String>,
    run: Callback<()>,
}

fn prefix_of(mode: PaletteMode) -> &'static str {
    match mode {
        PaletteMode::Files => "",
        PaletteMode::Commands => ">",
        PaletteMode::Symbols => "#",
        PaletteMode::Outline => "@",
        PaletteMode::Line => ":",
    }
}

fn mode_of(text: &str) -> (PaletteMode, &str) {
    match text.chars().next() {
        Some('>') => (PaletteMode::Commands, text[1..].trim_start()),
        Some('#') => (PaletteMode::Symbols, text[1..].trim_start()),
        Some('@') => (PaletteMode::Outline, text[1..].trim_start()),
        Some(':') => (PaletteMode::Line, text[1..].trim_start()),
        _ => (PaletteMode::Files, text.trim()),
    }
}

/// Case-insensitive subsequence match. Returns a score (higher is better)
/// and the matched character indices of `candidate`.
pub fn fuzzy(query: &str, candidate: &str) -> Option<(i32, Vec<u32>)> {
    if query.is_empty() {
        return Some((0, Vec::new()));
    }
    let needle: Vec<char> = query
        .chars()
        .filter(|c| !c.is_whitespace())
        .flat_map(char::to_lowercase)
        .collect();
    let mut marks = Vec::with_capacity(needle.len());
    let mut score = 0;
    let mut next = 0;
    let mut previous_matched = false;
    let mut previous_char = ' ';
    for (index, c) in candidate.chars().enumerate() {
        if next == needle.len() {
            break;
        }
        let matches = c.to_lowercase().next() == Some(needle[next]);
        if matches {
            let boundary = index == 0
                || !previous_char.is_alphanumeric()
                || (previous_char.is_lowercase() && c.is_uppercase());
            score += 1;
            if previous_matched {
                score += 4;
            }
            if boundary {
                score += 6;
            }
            marks.push(index as u32);
            next += 1;
        }
        previous_matched = matches;
        previous_char = c;
    }
    (next == needle.len()).then(|| (score - (candidate.chars().count() as i32) / 8, marks))
}

/// A label with its matched characters emphasised.
fn marked(label: &str, marks: &[u32]) -> impl IntoView + use<> {
    if marks.is_empty() {
        return label.to_owned().into_any();
    }
    let mut parts = Vec::new();
    let mut run = String::new();
    let mut run_marked = false;
    for (index, c) in label.chars().enumerate() {
        let is_marked = marks.binary_search(&(index as u32)).is_ok();
        if is_marked != run_marked && !run.is_empty() {
            parts.push((std::mem::take(&mut run), run_marked));
        }
        run_marked = is_marked;
        run.push(c);
    }
    if !run.is_empty() {
        parts.push((run, run_marked));
    }
    parts
        .into_iter()
        .map(|(text, strong)| {
            if strong {
                view! { <b class="font-[720] text-primary">{text}</b> }.into_any()
            } else {
                text.into_any()
            }
        })
        .collect_view()
        .into_any()
}

fn flatten_symbols(symbols: &[DocSymbol], container: &str, out: &mut Vec<(DocSymbol, String)>) {
    for symbol in symbols {
        out.push((symbol.clone(), container.to_owned()));
        let inner = if container.is_empty() {
            symbol.name.clone()
        } else {
            format!("{container} › {}", symbol.name)
        };
        flatten_symbols(&symbol.children, &inner, out);
    }
}

#[component]
pub fn Palette() -> impl IntoView {
    let app = use_app();
    let initial = match app.overlay.get_untracked() {
        Overlay::Palette(mode) => prefix_of(mode),
        _ => "",
    };
    let text = RwSignal::new(initial.to_owned());
    let items = RwSignal::new(Vec::<Item>::new());
    let active = RwSignal::new(0usize);
    let busy = RwSignal::new(false);
    let input = NodeRef::<html::Input>::new();
    let list = NodeRef::<html::Div>::new();
    let close = move || app.overlay.set(Overlay::None);
    let ticket = StoredValue::new(0u32);
    // The outline of the focused file, fetched once.
    let outline = RwSignal::new(None::<Vec<(DocSymbol, String)>>);

    // The same palette is reused when another mode is requested.
    Effect::new(move |_| {
        if let Overlay::Palette(mode) = app.overlay.get() {
            let current = text.get_untracked();
            if mode_of(&current).0 != mode {
                text.set(prefix_of(mode).to_owned());
            }
            if let Some(element) = input.get() {
                _ = element.focus();
            }
        }
    });

    let open_at = move |path: String, range: Option<Range>| {
        Callback::new(move |()| {
            close();
            app.open_file(path.clone(), range);
        })
    };

    Effect::new(move |_| {
        let typed = text.get();
        let (mode, query) = mode_of(&typed);
        let query = query.to_owned();
        let my_ticket = ticket.get_value().wrapping_add(1);
        ticket.set_value(my_ticket);
        let publish = move |list: Vec<Item>| {
            if ticket.get_value() == my_ticket {
                items.set(list);
                active.set(0);
                busy.set(false);
            }
        };
        match mode {
            PaletteMode::Commands => {
                let mut scored: Vec<(i32, Item)> = app
                    .commands()
                    .into_iter()
                    .filter(|command| !command.hidden && app.command_applies(command))
                    .filter_map(|command| {
                        let label = format!("{}: {}", command.category, command.title);
                        let (score, marks) = fuzzy(&query, &label)?;
                        let run = command.run;
                        Some((
                            score,
                            Item {
                                lead: Lead::Icon(if command.icon.is_empty() {
                                    "chevron_right"
                                } else {
                                    command.icon
                                }),
                                label,
                                marks,
                                detail: String::new(),
                                keys: app.key_label(command.id),
                                run: Callback::new(move |()| {
                                    close();
                                    run.run(());
                                }),
                            },
                        ))
                    })
                    .collect();
                scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.label.cmp(&b.1.label)));
                publish(scored.into_iter().map(|(_, item)| item).collect());
            }
            PaletteMode::Line => {
                let mut parts = query.split([':', ',']).map(str::trim);
                let line = parts.next().and_then(|line| line.parse::<u32>().ok());
                let col = parts
                    .next()
                    .and_then(|col| col.parse::<u32>().ok())
                    .unwrap_or(1);
                let list = match (line, app.active_path_untracked()) {
                    (Some(line), Some(path)) if line > 0 => {
                        let at = Pos::new(line - 1, col.saturating_sub(1));
                        vec![Item {
                            lead: Lead::Icon("tag"),
                            label: if col > 1 {
                                format!("Go to line {line}, column {col}")
                            } else {
                                format!("Go to line {line}")
                            },
                            marks: Vec::new(),
                            detail: String::new(),
                            keys: None,
                            run: open_at(path, Some(Range::point(at))),
                        }]
                    }
                    _ => Vec::new(),
                };
                publish(list);
            }
            PaletteMode::Files => {
                if app.workspace.with_untracked(Option::is_none) {
                    return publish(Vec::new());
                }
                busy.set(true);
                spawn(async move {
                    let found = api::quick_open(&query, 60).await.unwrap_or_default();
                    let list = found
                        .into_iter()
                        .map(|file| {
                            let name_start = file.rel_path.chars().count() as u32
                                - quark_ui_kit::util::file_name(&file.rel_path)
                                    .chars()
                                    .count() as u32;
                            let marks = file
                                .indices
                                .iter()
                                .filter(|index| **index >= name_start)
                                .map(|index| index - name_start)
                                .collect();
                            Item {
                                lead: Lead::File(file.path.clone()),
                                label: quark_ui_kit::util::file_name(&file.rel_path).to_owned(),
                                marks,
                                detail: parent_dir(&file.rel_path).unwrap_or_default().to_owned(),
                                keys: None,
                                run: open_at(file.path, None),
                            }
                        })
                        .collect();
                    publish(list);
                });
            }
            PaletteMode::Symbols => {
                if query.is_empty() {
                    return publish(Vec::new());
                }
                busy.set(true);
                spawn(async move {
                    let root = app
                        .workspace
                        .with_untracked(|w| w.as_ref().map(|w| w.root.clone()))
                        .unwrap_or_default();
                    let found = api::lang_workspace_symbols(&query)
                        .await
                        .unwrap_or_default();
                    let list = found
                        .into_iter()
                        .take(80)
                        .map(|symbol| {
                            let marks = fuzzy(&query, &symbol.name)
                                .map(|(_, marks)| marks)
                                .unwrap_or_default();
                            let file =
                                quark_ui_kit::util::relative_path(&root, &symbol.location.path)
                                    .to_owned();
                            Item {
                                lead: Lead::Symbol(symbol.kind),
                                label: symbol.name,
                                marks,
                                detail: match symbol.container {
                                    Some(container) if !container.is_empty() => {
                                        format!("{container}, {file}")
                                    }
                                    _ => file,
                                },
                                keys: None,
                                run: open_at(symbol.location.path, Some(symbol.location.range)),
                            }
                        })
                        .collect();
                    publish(list);
                });
            }
            PaletteMode::Outline => {
                let Some(path) = app.active_path_untracked() else {
                    return publish(Vec::new());
                };
                let build = move |symbols: &[(DocSymbol, String)]| {
                    let mut scored: Vec<(i32, usize, Item)> = symbols
                        .iter()
                        .enumerate()
                        .filter_map(|(order, (symbol, container))| {
                            let (score, marks) = fuzzy(&query, &symbol.name)?;
                            Some((
                                score,
                                order,
                                Item {
                                    lead: Lead::Symbol(symbol.kind),
                                    label: symbol.name.clone(),
                                    marks,
                                    detail: container.clone(),
                                    keys: None,
                                    run: open_at(path.clone(), Some(symbol.selection)),
                                },
                            ))
                        })
                        .collect();
                    if !query.is_empty() {
                        scored.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
                    }
                    scored
                        .into_iter()
                        .map(|(_, _, item)| item)
                        .collect::<Vec<_>>()
                };
                match outline.get_untracked() {
                    Some(symbols) => publish(build(&symbols)),
                    None => {
                        busy.set(true);
                        let path = app.active_path_untracked().unwrap_or_default();
                        spawn(async move {
                            let tree = api::lang_document_symbols(&path).await.unwrap_or_default();
                            let mut flat = Vec::new();
                            flatten_symbols(&tree, "", &mut flat);
                            publish(build(&flat));
                            outline.set(Some(flat));
                        });
                    }
                }
            }
        }
    });

    // Keep the highlighted row in view.
    Effect::new(move |_| {
        let index = active.get();
        let Some(list) = list.get() else { return };
        if let Ok(Some(row)) = list.query_selector(&format!("[data-index='{index}']")) {
            let options = web_sys::ScrollIntoViewOptions::new();
            options.set_block(web_sys::ScrollLogicalPosition::Nearest);
            row.scroll_into_view_with_scroll_into_view_options(&options);
        }
    });

    let on_keydown = move |event: web_sys::KeyboardEvent| {
        let count = items.with_untracked(Vec::len);
        match event.key().as_str() {
            "ArrowDown" if count > 0 => active.update(|index| *index = (*index + 1) % count),
            "ArrowUp" if count > 0 => active.update(|index| *index = (*index + count - 1) % count),
            "PageDown" if count > 0 => active.update(|index| *index = (*index + 8).min(count - 1)),
            "PageUp" => active.update(|index| *index = index.saturating_sub(8)),
            "Enter" => {
                let run = items
                    .with_untracked(|items| items.get(active.get_untracked()).map(|item| item.run));
                if let Some(run) = run {
                    run.run(());
                }
            }
            "Escape" => close(),
            _ => return,
        }
        event.prevent_default();
        event.stop_propagation();
    };

    let hint = move || {
        let typed = text.get();
        let (mode, query) = mode_of(&typed);
        let no_folder = app.workspace.with(Option::is_none);
        match mode {
            PaletteMode::Files if no_folder => {
                "Open a folder to search its files. Type > to run a command."
            }
            PaletteMode::Files => {
                "No files match. Type > for commands, # for symbols, @ for this file, : for a line."
            }
            PaletteMode::Commands => "No commands match.",
            PaletteMode::Symbols if query.is_empty() => {
                "Type the name of a function, type or constant."
            }
            PaletteMode::Symbols => "No symbols match. The language server may still be indexing.",
            PaletteMode::Outline => "No symbols in this file.",
            PaletteMode::Line => "Type a line number, optionally followed by a colon and a column.",
        }
    };

    view! {
        <div
            class="scrim place-items-start justify-items-center pt-[11vh]"
            on:pointerdown=move |event| {
                if event.target() == event.current_target() {
                    close();
                }
            }
        >
            <div
                class="dialog w-[40rem] overflow-hidden !rounded-2xl !animate-slide-down"
                role="dialog"
                aria-modal="true"
                aria-label="Search files and commands"
                on:keydown=on_keydown
            >
                <label class="flex h-13 flex-none items-center gap-3 px-4">
                    <span class="icon text-on-surface-variant" aria-hidden="true">"search"</span>
                    <input
                        node_ref=input
                        class="h-full min-w-0 flex-1 bg-transparent text-lg outline-none"
                        type="text"
                        spellcheck="false"
                        autocomplete="off"
                        placeholder="Search files by name"
                        aria-label="Search"
                        prop:value=move || text.get()
                        on:input=move |event| text.set(event_target_value(&event))
                    />
                    <Show when=move || busy.get()>
                        <Quarks color=true />
                    </Show>
                </label>
                <div node_ref=list class="max-h-[26rem] min-h-0 overflow-y-auto border-t border-hairline p-1.5" role="listbox">
                    {move || {
                        let list = items.get();
                        if list.is_empty() {
                            return view! { <p class="px-3 py-5 text-sm text-on-surface-variant">{hint()}</p> }.into_any();
                        }
                        list.into_iter()
                            .enumerate()
                            .map(|(index, item)| {
                                let run = item.run;
                                let lead = match item.lead {
                                    Lead::Icon(icon) => {
                                        view! { <span class="icon text-[1.125rem] text-on-surface-variant" aria-hidden="true">{icon}</span> }
                                            .into_any()
                                    }
                                    Lead::File(path) => view! { <FileBadge path=path /> }.into_any(),
                                    Lead::Symbol(kind) => view! { <SymbolBadge kind=kind /> }.into_any(),
                                };
                                view! {
                                    <div
                                        class="row h-9 cursor-pointer gap-2.5 px-2.5"
                                        role="option"
                                        data-index=index
                                        aria-selected=move || if active.get() == index { "true" } else { "false" }
                                        on:pointermove=move |_| {
                                            if active.get_untracked() != index {
                                                active.set(index);
                                            }
                                        }
                                        on:click=move |_| run.run(())
                                    >
                                        {lead}
                                        <span class="min-w-0 flex-none truncate">{marked(&item.label, &item.marks)}</span>
                                        <span class="min-w-0 flex-1 truncate text-xs opacity-70">{item.detail}</span>
                                        {item.keys.map(|keys| view! { <Kbd keys=keys /> })}
                                    </div>
                                }
                            })
                            .collect_view()
                            .into_any()
                    }}
                </div>
                <footer class="flex h-9 flex-none items-center gap-4 border-t border-hairline px-4 text-xs text-on-surface-variant">
                    <span class="flex items-center gap-1.5"><kbd class="kbd">">"</kbd>"commands"</span>
                    <span class="flex items-center gap-1.5"><kbd class="kbd">"#"</kbd>"symbols"</span>
                    <span class="flex items-center gap-1.5"><kbd class="kbd">"@"</kbd>"in this file"</span>
                    <span class="flex items-center gap-1.5"><kbd class="kbd">":"</kbd>"line"</span>
                    <span class="flex-1"></span>
                    <span class="flex items-center gap-1.5"><kbd class="kbd">"↵"</kbd>"open"</span>
                </footer>
            </div>
        </div>
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fuzzy_matching() {
        assert!(fuzzy("gtf", "Go: Go to file").is_some());
        assert!(fuzzy("xyz", "Go: Go to file").is_none());
        let (_, marks) = fuzzy("tgl term", "View: Toggle Terminal").unwrap();
        assert_eq!(marks.len(), 7);
        // Word starts beat scattered letters.
        let start = fuzzy("st", "Stop the task").unwrap().0;
        let scattered = fuzzy("st", "Reset layout").unwrap().0;
        assert!(start > scattered);
        // Contiguous beats spread out.
        assert!(
            fuzzy("save", "File: Save").unwrap().0
                > fuzzy("save", "Show all values elsewhere").unwrap().0
        );
        assert_eq!(fuzzy("", "anything").unwrap().1, Vec::<u32>::new());
    }

    #[test]
    fn modes_follow_the_prefix() {
        assert_eq!(mode_of("main.rs"), (PaletteMode::Files, "main.rs"));
        assert_eq!(mode_of("> toggle"), (PaletteMode::Commands, "toggle"));
        assert_eq!(mode_of("#Parser"), (PaletteMode::Symbols, "Parser"));
        assert_eq!(mode_of("@new"), (PaletteMode::Outline, "new"));
        assert_eq!(mode_of(":42"), (PaletteMode::Line, "42"));
        assert_eq!(mode_of(""), (PaletteMode::Files, ""));
    }
}
