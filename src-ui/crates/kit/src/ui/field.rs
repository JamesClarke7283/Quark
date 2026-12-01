// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! Text fields.

use leptos::{html, prelude::*};
use wasm_bindgen::{JsCast, closure::Closure};

use crate::util::next_frame;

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

/// Give a text area the height its text takes: no less than the `rows` it
/// has for the lines as written, no more than `max_rows`.
fn fit_height(area: &web_sys::HtmlTextAreaElement, rows: u32, max_rows: u32) {
    // Spelt out: Leptos has a `style` of its own for elements.
    let style = web_sys::HtmlElement::style(area);
    // Back to the height of its rows, which says how tall one row is.
    _ = style.remove_property("height");
    let (natural, wanted) = (area.client_height(), area.scroll_height());
    if rows == 0 || natural <= 0 || wanted <= natural {
        // Not laid out (its panel is hidden), or nothing has wrapped.
        return;
    }
    let row = f64::from(natural) / f64::from(rows);
    let most = (row * f64::from(max_rows.max(rows))).round();
    let height = f64::from(wanted).min(most);
    _ = style.set_property("height", &format!("{height}px"));
}

/// A multi-line text field that grows with its content up to `max_rows`:
/// with the lines written, and with the rows that long lines wrap into.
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
    /// Trailing content inside the field, beside the text: a button that
    /// acts on what is written.
    #[prop(optional)]
    children: Option<Children>,
) -> impl IntoView {
    let rows = Memo::new(move |_| {
        let lines = value.with(|text| text.split('\n').count() as u32);
        lines.clamp(min_rows.max(1), max_rows.max(1))
    });
    // The rows above count the lines as written. How many rows those take
    // once long lines have wrapped only the layout knows, so the height is
    // taken from it: after every change of the text, and whenever the
    // field gets wider or narrower (its panel is resized, or shown again).
    let fit = move || {
        // Also asked for from callbacks that may outlive the field.
        if let (Some(Some(area)), Some(rows)) =
            (node_ref.try_get_untracked(), rows.try_get_untracked())
        {
            fit_height(&area, rows, max_rows);
        }
    };
    type Observer = (web_sys::ResizeObserver, Closure<dyn FnMut(js_sys::Array)>);
    let observer = StoredValue::new_local(None::<Observer>);
    Effect::new(move |_| {
        value.track();
        rows.track();
        let Some(area) = node_ref.get() else { return };
        // Now, for what was typed; and once more before the next repaint,
        // for text that was set from elsewhere: this may run before the
        // field has been given it.
        fit();
        next_frame(fit);
        if observer.with_value(Option::is_some) {
            return;
        }
        // Fitting changes the height, which the observer reports like any
        // other change of size: only another width is a reason to fit.
        let mut width = area.client_width();
        let watched = area.clone();
        let callback = Closure::<dyn FnMut(js_sys::Array)>::new(move |_entries: js_sys::Array| {
            let now = watched.client_width();
            if now != width {
                width = now;
                fit();
            }
        });
        if let Ok(created) = web_sys::ResizeObserver::new(callback.as_ref().unchecked_ref()) {
            created.observe(&area);
            observer.set_value(Some((created, callback)));
        }
    });
    on_cleanup(move || {
        observer.try_update_value(|slot| {
            if let Some((old, _)) = slot.take() {
                old.disconnect();
            }
        });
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
            {children.map(|children| children())}
        </span>
    }
}
