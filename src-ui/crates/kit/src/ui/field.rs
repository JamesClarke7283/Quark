// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! Text fields.

use leptos::{html, prelude::*};

/// A one-line text field bound to a signal.
#[component]
pub fn TextField(
    value: RwSignal<String>,
    #[prop(optional, into)] placeholder: TextProp,
    /// Leading icon.
    #[prop(optional)]
    icon: &'static str,
    /// Accessible name when there is no visible label.
    #[prop(optional, into)]
    label: String,
    #[prop(optional)] mono: bool,
    #[prop(optional)] password: bool,
    #[prop(optional, into)] invalid: Signal<bool>,
    #[prop(optional, into)] disabled: Signal<bool>,
    #[prop(optional, into)] class: String,
    /// Called with the text when Enter is pressed.
    #[prop(optional, into)]
    on_enter: Option<Callback<String>>,
    /// Called when Escape is pressed.
    #[prop(optional, into)]
    on_escape: Option<Callback<()>>,
    /// Called for other key presses (arrow keys in pickers, for example).
    #[prop(optional, into)]
    on_keydown: Option<Callback<web_sys::KeyboardEvent>>,
    #[prop(optional)] node_ref: NodeRef<html::Input>,
    /// Trailing content inside the field: toggles, a clear button.
    #[prop(optional)]
    children: Option<Children>,
) -> impl IntoView {
    let input_class = if mono { "font-mono" } else { "" };
    view! {
        <span class=format!("field {class}") data-invalid=move || invalid.get().then_some("")>
            {(!icon.is_empty()).then(|| view! { <span class="icon" aria-hidden="true">{icon}</span> })}
            <input
                node_ref=node_ref
                class=input_class
                type=if password { "password" } else { "text" }
                spellcheck="false"
                autocomplete="off"
                autocapitalize="off"
                aria-label=(!label.is_empty()).then_some(label)
                placeholder=move || placeholder.get()
                disabled=move || disabled.get()
                prop:value=move || value.get()
                on:input=move |event| value.set(event_target_value(&event))
                on:keydown=move |event| {
                    match event.key().as_str() {
                        "Enter" if !event.is_composing() => {
                            if let Some(on_enter) = on_enter {
                                event.prevent_default();
                                on_enter.run(value.get_untracked());
                            }
                        }
                        "Escape" => {
                            if let Some(on_escape) = on_escape {
                                event.prevent_default();
                                event.stop_propagation();
                                on_escape.run(());
                            }
                        }
                        _ => {}
                    }
                    if let Some(on_keydown) = on_keydown {
                        on_keydown.run(event);
                    }
                }
            />
            {children.map(|children| children())}
        </span>
    }
}

/// A multi-line text field that grows with its content up to `max_rows`.
#[component]
pub fn TextArea(
    value: RwSignal<String>,
    #[prop(optional, into)] placeholder: String,
    #[prop(optional, into)] label: String,
    #[prop(default = 1)] min_rows: u32,
    #[prop(default = 8)] max_rows: u32,
    #[prop(optional)] mono: bool,
    #[prop(optional, into)] disabled: Signal<bool>,
    #[prop(optional, into)] class: String,
    /// Called for key presses before the default action (to send on Enter).
    #[prop(optional, into)]
    on_keydown: Option<Callback<web_sys::KeyboardEvent>>,
    #[prop(optional)] node_ref: NodeRef<html::Textarea>,
) -> impl IntoView {
    let rows = Memo::new(move |_| {
        let lines = value.with(|text| text.split('\n').count() as u32);
        lines.clamp(min_rows.max(1), max_rows.max(1))
    });
    view! {
        <span class=format!("field field-area {class}")>
            <textarea
                node_ref=node_ref
                class=if mono { "font-mono" } else { "" }
                spellcheck="false"
                autocomplete="off"
                aria-label=(!label.is_empty()).then_some(label)
                placeholder=placeholder
                rows=move || rows.get()
                disabled=move || disabled.get()
                prop:value=move || value.get()
                on:input=move |event| value.set(event_target_value(&event))
                on:keydown=move |event| {
                    if let Some(on_keydown) = on_keydown {
                        on_keydown.run(event);
                    }
                }
            ></textarea>
        </span>
    }
}
