// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! The find-and-replace bar of the code editor.

use leptos::prelude::*;
use quark_editor::FindQuery;
use quark_protocol::Range;
use quark_ui_kit::prelude::*;

/// What the find bar is looking for, shared with the editor view.
#[derive(Clone, Copy)]
pub struct FindState {
    pub open: RwSignal<bool>,
    pub replace_open: RwSignal<bool>,
    pub pattern: RwSignal<String>,
    pub replacement: RwSignal<String>,
    pub case: RwSignal<bool>,
    pub word: RwSignal<bool>,
    pub regex: RwSignal<bool>,
    pub matches: RwSignal<Vec<Range>>,
    pub error: RwSignal<Option<String>>,
}

impl FindState {
    pub fn new() -> Self {
        Self {
            open: RwSignal::new(false),
            replace_open: RwSignal::new(false),
            pattern: RwSignal::new(String::new()),
            replacement: RwSignal::new(String::new()),
            case: RwSignal::new(false),
            word: RwSignal::new(false),
            regex: RwSignal::new(false),
            matches: RwSignal::new(Vec::new()),
            error: RwSignal::new(None),
        }
    }

    pub fn query(&self) -> FindQuery {
        FindQuery {
            pattern: self.pattern.get_untracked(),
            is_regex: self.regex.get_untracked(),
            case_sensitive: self.case.get_untracked(),
            whole_word: self.word.get_untracked(),
        }
    }
}

/// A small toggle inside a field.
#[component]
pub fn FieldToggle(
    icon: &'static str,
    #[prop(into)] label: String,
    value: RwSignal<bool>,
) -> impl IntoView {
    view! {
        <button
            type="button"
            class="icon-btn icon-btn-sm size-6"
            aria-label=label.clone()
            aria-pressed=move || if value.get() { "true" } else { "false" }
            data-tip=label
            on:click=move |_| value.update(|value| *value = !*value)
        >
            <span class="icon" aria-hidden="true">{icon}</span>
        </button>
    }
}

#[component]
pub fn FindWidget(
    state: FindState,
    /// Go to the next (`true`) or previous match.
    on_step: Callback<bool>,
    on_replace: Callback<()>,
    on_replace_all: Callback<()>,
    on_close: Callback<()>,
    /// Index of the match the cursor is on.
    #[prop(into)]
    current: Signal<Option<usize>>,
) -> impl IntoView {
    let count = move || {
        if let Some(error) = state.error.get() {
            return error;
        }
        let total = state.matches.with(Vec::len);
        if state.pattern.with(String::is_empty) {
            String::new()
        } else if total == 0 {
            "No matches".to_owned()
        } else {
            match current.get() {
                Some(index) => format!("{} of {total}", index + 1),
                None => format!("{total} found"),
            }
        }
    };
    view! {
        <div
            class="absolute right-4 top-2 z-10 flex animate-slide-down items-start gap-1 rounded-xl bg-surface-container-high p-1.5 font-sans text-sm shadow-3"
            role="search"
            on:pointerdown=move |event| event.stop_propagation()
            on:keydown=move |event| {
                if event.key() == "Escape" {
                    event.prevent_default();
                    event.stop_propagation();
                    on_close.run(());
                }
            }
        >
            <button
                type="button"
                class="icon-btn icon-btn-sm mt-1"
                aria-label="Toggle replace"
                aria-expanded=move || if state.replace_open.get() { "true" } else { "false" }
                data-tip="Toggle replace"
                on:click=move |_| state.replace_open.update(|open| *open = !*open)
            >
                <span
                    class="icon transition-transform duration-150"
                    style:transform=move || if state.replace_open.get() { "rotate(90deg)" } else { "none" }
                    aria-hidden="true"
                >
                    "chevron_right"
                </span>
            </button>
            <div class="flex flex-col gap-1.5">
                <div class="flex items-center gap-1">
                    <span class="field w-72 pr-1" data-invalid=move || state.error.get().map(|_| "")>
                        <input
                            type="text"
                            class="font-mono"
                            spellcheck="false"
                            autocomplete="off"
                            placeholder="Find"
                            aria-label="Find"
                            data-find-input=""
                            prop:value=move || state.pattern.get()
                            on:input=move |event| state.pattern.set(event_target_value(&event))
                            on:keydown=move |event| {
                                if event.key() == "Enter" {
                                    event.prevent_default();
                                    on_step.run(!event.shift_key());
                                }
                            }
                        />
                        <FieldToggle icon="match_case" label="Match case" value=state.case />
                        <FieldToggle icon="match_word" label="Match whole word" value=state.word />
                        <FieldToggle icon="regular_expression" label="Use regular expression" value=state.regex />
                    </span>
                    <span
                        class="w-24 truncate px-1 text-xs tabular-nums text-on-surface-variant"
                        class:text-error=move || state.error.with(Option::is_some)
                        data-tip=move || state.error.get()
                    >
                        {count}
                    </span>
                    <IconButton icon="arrow_upward" label="Previous match" keys=Signal::derive(|| Some("Shift+Enter".to_owned())) small=true on_click=move |_| on_step.run(false) />
                    <IconButton icon="arrow_downward" label="Next match" keys=Signal::derive(|| Some("Enter".to_owned())) small=true on_click=move |_| on_step.run(true) />
                    <IconButton icon="close" label="Close" keys=Signal::derive(|| Some("Esc".to_owned())) small=true on_click=move |_| on_close.run(()) />
                </div>
                <Show when=move || state.replace_open.get()>
                    <div class="flex items-center gap-1">
                        <span class="field w-72">
                            <input
                                type="text"
                                class="font-mono"
                                spellcheck="false"
                                autocomplete="off"
                                placeholder="Replace with"
                                aria-label="Replace with"
                                prop:value=move || state.replacement.get()
                                on:input=move |event| state.replacement.set(event_target_value(&event))
                                on:keydown=move |event| {
                                    if event.key() == "Enter" {
                                        event.prevent_default();
                                        on_replace.run(());
                                    }
                                }
                            />
                        </span>
                        <button type="button" class="btn btn-text btn-sm" on:click=move |_| on_replace.run(())>"Replace"</button>
                        <button type="button" class="btn btn-tonal btn-sm" on:click=move |_| on_replace_all.run(())>"Replace all"</button>
                    </div>
                </Show>
            </div>
        </div>
    }
}
