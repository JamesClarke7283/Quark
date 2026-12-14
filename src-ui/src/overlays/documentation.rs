// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! Search official reference indexes locally. Only choosing a destination
//! opens a page in the native browser.

use std::collections::{BTreeMap, HashMap};

use leptos::{html, prelude::*};
use quark_protocol::Language;
use quark_ui_kit::prelude::*;

use crate::{editor::docs::use_docs, panels::browser::BrowserStore};

const LANGUAGES: [(Language, &str); 4] = [
    (Language::Rust, "Rust"),
    (Language::Python, "Python"),
    (Language::JavaScript, "Bun"),
    (Language::Go, "Go"),
];

type Index = BTreeMap<String, String>;

#[derive(Clone, Copy)]
pub(super) struct References(RwSignal<HashMap<Language, Index>>);

impl References {
    pub(super) fn provide() {
        provide_context(Self(RwSignal::new(HashMap::new())));
    }
}

fn initial(app: App) -> (Language, String) {
    let docs = use_docs();
    app.active_path_untracked()
        .and_then(|path| {
            docs.get(&path)?.with(|doc| {
                let language = match doc.language {
                    Language::Python | Language::Go => doc.language,
                    lang if lang.is_js_family() => Language::JavaScript,
                    _ => Language::Rust,
                };
                let selection = doc.editor.primary();
                let range = if selection.is_empty() {
                    doc.editor.word_at(selection.head)
                } else {
                    Some(selection.range())
                };
                let term = range
                    .filter(|r| {
                        r.start.line == r.end.line && r.end.col.saturating_sub(r.start.col) <= 160
                    })
                    .map(|r| doc.editor.slice(r).trim().to_owned())
                    .unwrap_or_default();
                (language, term)
            })
        })
        .unwrap_or((Language::Rust, String::new()))
}

fn destinations(language: Language, typed: &str, index: Option<&Index>) -> Vec<(String, String)> {
    let term = typed.trim();
    let lower = term.to_lowercase();
    let mut matches = Vec::new();
    if !lower.is_empty()
        && let Some(index) = index
    {
        for (name, url) in index {
            let key = name.to_lowercase();
            let last = key.rsplit([':', '.', '/']).next().unwrap_or_default();
            let rank = if key == lower || last == lower {
                0
            } else if last.starts_with(&lower) || key.starts_with(&lower) {
                1
            } else if key.contains(&lower) {
                2
            } else {
                continue;
            };
            // Case distinguishes Rust's Vec from vec and Bun.serve from Bun.Serve.
            let exact_case = name == term || name.rsplit([':', '.', '/']).next() == Some(term);
            matches.push((rank, !exact_case, name.len(), name, url));
        }
        matches.sort_unstable();
    }
    let query = encode_query(term);
    let links: &[(&str, &str)] = match language {
        Language::Python => &[
            ("Python documentation", "https://docs.python.org/3/"),
            ("Standard library", "https://docs.python.org/3/library/"),
            ("Language reference", "https://docs.python.org/3/reference/"),
        ],
        Language::Go => &[
            ("Standard library", "https://pkg.go.dev/std"),
            ("Go specification", "https://go.dev/ref/spec"),
            ("Effective Go", "https://go.dev/doc/effective_go"),
        ],
        Language::JavaScript => &[
            ("Bun API reference", "https://bun.com/reference/bun"),
            ("Runtime and guides", "https://bun.com/docs"),
            ("Package manager", "https://bun.com/docs/pm/cli/install"),
        ],
        _ => &[
            ("Standard library", "https://doc.rust-lang.org/std/"),
            ("The Rust Book", "https://doc.rust-lang.org/book/"),
            ("Cargo Book", "https://doc.rust-lang.org/cargo/"),
            ("Rust Reference", "https://doc.rust-lang.org/reference/"),
        ],
    };
    let mut rows = Vec::new();
    if !term.is_empty() {
        let searches: &[(&str, &str)] = match language {
            Language::Python => &[
                ("Python docs", "https://docs.python.org/3/search.html?q="),
                ("PyPI", "https://pypi.org/search/?q="),
            ],
            Language::Go => &[("Go packages and symbols", "https://pkg.go.dev/search?q=")],
            Language::JavaScript => &[
                (
                    "MDN JavaScript",
                    "https://developer.mozilla.org/en-US/search?q=",
                ),
                ("npm", "https://www.npmjs.com/search?q="),
            ],
            _ => &[
                (
                    "Rust standard library",
                    "https://doc.rust-lang.org/std/?search=",
                ),
                ("docs.rs", "https://docs.rs/releases/search?query="),
            ],
        };
        rows.extend(searches.iter().map(|(name, url)| {
            (
                format!("Search {name} for “{term}”"),
                format!("{url}{query}"),
            )
        }));
    }
    let direct = matches.iter().take_while(|(rank, ..)| *rank == 0).count();
    let split = if language == Language::JavaScript {
        matches.len().min(8)
    } else {
        direct.min(4)
    };
    let mut found = matches
        .into_iter()
        .take(60)
        .map(|(_, _, _, name, url)| (name.clone(), url.clone()));
    rows.splice(0..0, found.by_ref().take(split));
    rows.extend(
        links
            .iter()
            .map(|(name, url)| (name.to_string(), url.to_string())),
    );
    rows.extend(found);
    rows
}

// Encode one query value, including '+', '#' and UTF-8 bytes.
fn encode_query(term: &str) -> String {
    let mut encoded = String::new();
    for byte in term.bytes() {
        if byte.is_ascii_alphanumeric() || b"-_.~".contains(&byte) {
            encoded.push(byte as char);
        } else {
            use std::fmt::Write;
            _ = write!(encoded, "%{byte:02X}");
        }
    }
    encoded
}

/// The documentation picker, available even without an open workspace.
#[component]
pub(super) fn Documentation() -> impl IntoView {
    let app = use_app();
    let browser = expect_context::<BrowserStore>();
    let References(cache) = expect_context::<References>();
    let (lang, term) = initial(app);
    let language = RwSignal::new(lang);
    let text = RwSignal::new(term);
    let active = RwSignal::new(0usize);
    let input = NodeRef::<html::Input>::new();
    let list = NodeRef::<html::Div>::new();
    let loading = RwSignal::new(false);
    let pending_enter = StoredValue::new(false);
    let error = RwSignal::new(None::<String>);
    let close = move || app.overlay.set(Overlay::None);
    Effect::new(move |_| {
        let lang = language.get();
        if let Some(field) = input.get() {
            _ = field.focus();
            field.select();
        }
        error.set(None);
        let missing = !cache.with_untracked(|all| all.contains_key(&lang));
        loading.set(missing);
        if missing {
            spawn(async move {
                let reply = api::lang_documentation(lang).await;
                let current = language.try_get_untracked() == Some(lang);
                match reply {
                    Ok(index) => {
                        cache.update(|all| {
                            all.insert(lang, index);
                        });
                    }
                    Err(reason) if current => error.set(Some(reason.message)),
                    _ => {}
                }
                if current {
                    loading.set(false);
                }
            });
        }
    });
    let rows = Memo::new(move |_| {
        cache.with(|all| {
            let lang = language.get();
            destinations(lang, &text.get(), all.get(&lang))
        })
    });
    let open = move |index: usize| {
        if let Some(url) = rows.with_untracked(|rows| rows.get(index).map(|(_, url)| url.clone())) {
            close();
            browser.open(app, url);
        }
    };
    Effect::new(move |_| {
        if !loading.get() && pending_enter.get_value() {
            pending_enter.set_value(false);
            open(0);
        }
    });
    Effect::new(move |_| {
        let index = active.get();
        if let Some(list) = list.get()
            && let Ok(Some(row)) = list.query_selector(&format!("[data-index='{index}']"))
        {
            let options = web_sys::ScrollIntoViewOptions::new();
            options.set_block(web_sys::ScrollLogicalPosition::Nearest);
            row.scroll_into_view_with_scroll_into_view_options(&options);
        }
    });
    view! {
        <div class="scrim place-items-start justify-items-center pt-[11vh]"
            on:pointerdown=move |event| { if event.target() == event.current_target() { close(); } }>
            <div class="dialog w-[40rem] overflow-hidden !rounded-2xl !animate-slide-down"
                role="dialog" aria-modal="true" aria-label="Search documentation"
                on:keydown=move |event| {
                    let count = rows.with_untracked(Vec::len);
                    if event.key() != "Enter" { pending_enter.set_value(false); }
                    match event.key().as_str() {
                        "Escape" => close(),
                        "ArrowDown" if count > 0 => active.update(|i| *i = (*i + 1) % count),
                        "ArrowUp" if count > 0 => active.update(|i| *i = (*i + count - 1) % count),
                        _ => return,
                    }
                    event.prevent_default();
                    event.stop_propagation();
                }>
                <div class="flex items-center gap-2 px-4 pt-3">
                    <span class="icon text-primary" aria-hidden="true">"menu_book"</span>
                    <h2 class="flex-1 text-base font-[650]">"Documentation"</h2>
                    <IconButton icon="close" label="Close documentation" small=true on_click=move |_| close() />
                </div>
                <div class="flex flex-wrap gap-1.5 px-4 pt-2">
                    {LANGUAGES.into_iter().map(|(lang, name)| view! {
                        <button class="chip" aria-pressed=move || (language.get() == lang).to_string()
                            on:click=move |_| { pending_enter.set_value(false); active.set(0); language.set(lang); }>{name}</button>
                    }).collect_view()}
                </div>
                <label class="flex h-13 flex-none items-center gap-3 px-4">
                    <span class="icon text-on-surface-variant" aria-hidden="true">"search"</span>
                    <input node_ref=input class="min-w-0 flex-1 bg-transparent text-lg outline-none" type="text"
                        spellcheck="false" autocomplete="off" aria-label="Documentation query" maxlength="256"
                        placeholder="Search APIs, modules and packages" prop:value=move || text.get()
                        on:input=move |event| { pending_enter.set_value(false); active.set(0); text.set(event_target_value(&event)); }
                        on:keydown=move |event| {
                            if event.key() == "Enter" {
                                event.prevent_default();
                                if loading.get_untracked() && active.get_untracked() == 0 && !text.get_untracked().is_empty() {
                                    pending_enter.set_value(true);
                                } else {
                                    open(active.get_untracked());
                                }
                            }
                        } />
                    <Show when=move || loading.get()><Quarks color=true /></Show>
                </label>
                <div node_ref=list class="max-h-[45vh] min-h-0 overflow-y-auto border-t border-hairline p-1.5" role="listbox">
                    {move || rows.get().into_iter().enumerate().map(|(i, (name, url))| {
                        let domain = url.split('/').nth(2).unwrap_or_default().to_owned();
                        view! {
                            <div role="option" class="row h-9 cursor-pointer gap-2 px-3" data-index=i
                                aria-selected=move || (active.get() == i).to_string()
                                on:click=move |_| open(i)>
                                <span class="min-w-0 flex-1 truncate">{name}</span>
                                <span class="text-xs opacity-70">{domain}</span>
                            </div>
                        }
                    }).collect_view()}
                </div>
                <footer class="border-t border-hairline px-4 py-2 text-xs text-on-surface-variant">
                    {move || error.get().unwrap_or_else(|| "↑ ↓ to navigate · Enter to open in Browser".to_owned())}
                </footer>
            </div>
        </div>
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_symbols_come_before_web_search() {
        let index = Index::from([
            ("std::vec".into(), "macro".into()),
            ("std::vec::Vec".into(), "vec".into()),
            ("std::vec::VecDeque".into(), "deque".into()),
        ]);
        let rows = destinations(Language::Rust, "Vec", Some(&index));
        assert_eq!(rows[0].1, "vec");
        assert_eq!(rows[1].1, "macro");
        assert!(rows[2].1.ends_with("?search=Vec"));
        let bun = Index::from([
            ("Bun.Serve".into(), "type".into()),
            ("Bun.serve".into(), "function".into()),
        ]);
        assert_eq!(
            destinations(Language::JavaScript, "serve", Some(&bun))[0].1,
            "function"
        );
        assert_eq!(encode_query("a+#& é"), "a%2B%23%26%20%C3%A9");
        assert_eq!(
            destinations(Language::Go, "Println", None)[0].1,
            "https://pkg.go.dev/search?q=Println"
        );
    }
}
