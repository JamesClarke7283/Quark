// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! The outline: the symbols of the file being edited, as a tree.

use std::collections::HashSet;

use leptos::prelude::*;
use quark_protocol::{Range, lang::DocSymbol};
use quark_ui_kit::{
    prelude::*,
    util::{file_name, sleep, spawn},
};

use crate::editor::docs::use_docs;

fn matches_filter(symbol: &DocSymbol, needle: &str) -> bool {
    needle.is_empty()
        || symbol.name.to_lowercase().contains(needle)
        || symbol
            .children
            .iter()
            .any(|child| matches_filter(child, needle))
}

/// The innermost symbol that contains `line`, as its path of names.
fn enclosing(symbols: &[DocSymbol], line: u32, path: &mut Vec<String>) -> bool {
    for symbol in symbols {
        if symbol.range.start.line <= line && line <= symbol.range.end.line {
            path.push(symbol.name.clone());
            enclosing(&symbol.children, line, path);
            return true;
        }
    }
    false
}

fn collect_keys(symbols: &[DocSymbol], trail: &mut Vec<String>, out: &mut HashSet<String>) {
    for symbol in symbols {
        if symbol.children.is_empty() {
            continue;
        }
        trail.push(symbol.name.clone());
        out.insert(trail.join("\u{1f}"));
        collect_keys(&symbol.children, trail, out);
        trail.pop();
    }
}

fn symbol_view(
    app: App,
    path: StoredValue<String>,
    symbol: DocSymbol,
    trail: Vec<String>,
    collapsed: RwSignal<HashSet<String>>,
    needle: &str,
    current: &[String],
) -> AnyView {
    if !matches_filter(&symbol, needle) {
        return ().into_any();
    }
    let mut trail = trail;
    trail.push(symbol.name.clone());
    let key = trail.join("\u{1f}");
    let depth = trail.len() - 1;
    let has_children = !symbol.children.is_empty();
    let is_collapsed = collapsed.with(|collapsed| collapsed.contains(&key)) && needle.is_empty();
    let is_current = current == trail.as_slice();
    let selection = symbol.selection;
    let children = (!is_collapsed).then(|| {
        symbol
            .children
            .clone()
            .into_iter()
            .map(|child| symbol_view(app, path, child, trail.clone(), collapsed, needle, current))
            .collect_view()
    });
    let toggle_key = key.clone();
    view! {
        <div
            class="row state cursor-pointer"
            class=(["bg-secondary-container", "text-on-secondary-container"], is_current)
            style=format!("padding-left:{}rem", 0.375 + depth as f64 * 0.875)
            on:click=move |_| app.open_file(path.get_value(), Some(Range::point(selection.start)))
        >
            <span
                class="icon flex-none text-[1.125rem] text-on-surface-variant transition-transform duration-200"
                style:transform=if is_collapsed { "none" } else { "rotate(90deg)" }
                style:visibility=if has_children { "visible" } else { "hidden" }
                aria-hidden="true"
                on:click=move |event: web_sys::MouseEvent| {
                    event.stop_propagation();
                    let key = toggle_key.clone();
                    collapsed.update(|collapsed| {
                        if !collapsed.remove(&key) {
                            collapsed.insert(key);
                        }
                    });
                }
            >
                "chevron_right"
            </span>
            <SymbolBadge kind=symbol.kind />
            <span class="min-w-0 truncate">{symbol.name.clone()}</span>
            <span class="min-w-0 flex-1 truncate text-xs text-on-surface-variant">{symbol.detail.clone().unwrap_or_default()}</span>
        </div>
        {children}
    }
    .into_any()
}

#[component]
pub fn OutlinePanel() -> impl IntoView {
    let app = use_app();
    let docs = use_docs();
    let symbols = RwSignal::new(Vec::<DocSymbol>::new());
    let loaded_for = RwSignal::new(None::<String>);
    let collapsed = RwSignal::new(HashSet::<String>::new());
    let filter = RwSignal::new(String::new());
    let request = StoredValue::new(0u64);

    // Refresh when a language server finishes starting or indexing.
    let tools = Memo::new(move |_| {
        app.servers.with(|servers| {
            servers
                .iter()
                .map(|server| (server.id.clone(), server.state, server.progress.is_some()))
                .collect::<Vec<_>>()
        })
    });

    // Follow the active file and its text; ask again once typing pauses.
    Effect::new(move |_| {
        tools.track();
        let Some(path) = app.active_path() else {
            symbols.set(Vec::new());
            loaded_for.set(None);
            return;
        };
        if let Some(handle) = docs.get(&path) {
            handle.text_rev.track();
            handle.load.track();
        }
        let serial = request.get_value() + 1;
        request.set_value(serial);
        let fresh = loaded_for.with_untracked(|loaded| loaded.as_deref() != Some(path.as_str()));
        spawn(async move {
            if !fresh {
                sleep(350).await;
            }
            if request.try_get_value() != Some(serial) {
                return;
            }
            let found = api::lang_document_symbols(&path).await.unwrap_or_default();
            if request.try_get_value() == Some(serial) {
                if fresh {
                    collapsed.try_set(HashSet::new());
                }
                symbols.try_set(found);
                loaded_for.try_set(Some(path));
            }
        });
    });

    let detail = Signal::derive(move || {
        app.active_path()
            .map(|path| file_name(&path).to_owned())
            .unwrap_or_default()
    });
    view! {
        <PanelHeader title="Outline" detail=detail>
            <IconButton
                icon="unfold_less"
                label="Collapse all"
                small=true
                on_click=move |_| {
                    let mut keys = HashSet::new();
                    symbols.with_untracked(|symbols| {
                        collect_keys(symbols, &mut Vec::new(), &mut keys);
                    });
                    collapsed.set(keys);
                }
            />
        </PanelHeader>
        <Show when=move || !symbols.with(Vec::is_empty)>
            <div class="flex-none px-2 pb-2">
                <TextField value=filter placeholder="Filter symbols" icon="filter_list" label="Filter symbols" />
            </div>
        </Show>
        <div class="min-h-0 flex-1 overflow-y-auto px-1.5 pb-2">
            {move || {
                let Some(path) = app.active_path() else {
                    return view! { <EmptyState icon="segment" title="No file is open" hint="The outline lists the functions, types and other symbols of the file you are editing." /> }
                        .into_any();
                };
                if symbols.with(Vec::is_empty) {
                    return view! { <EmptyState icon="segment" title="No symbols" hint="Nothing in this file has a name the language tools know about, or they are still starting." /> }
                        .into_any();
                }
                let needle = filter.get().trim().to_lowercase();
                let line = app.cursor.with(|cursor| cursor.as_ref().map(|cursor| cursor.line)).unwrap_or(0);
                let mut current = Vec::new();
                symbols.with(|symbols| enclosing(symbols, line, &mut current));
                let path = StoredValue::new(path);
                symbols
                    .get()
                    .into_iter()
                    .map(|symbol| symbol_view(app, path, symbol, Vec::new(), collapsed, &needle, &current))
                    .collect_view()
                    .into_any()
            }}
        </div>
    }
}
