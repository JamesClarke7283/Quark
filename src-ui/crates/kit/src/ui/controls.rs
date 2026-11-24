// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! Selection controls: switch, checkbox, slider, segmented buttons, select.

use leptos::prelude::*;

use super::menu::{MenuItem, open_menu_for};
use crate::state::use_app;

/// An on/off setting that takes effect immediately.
#[component]
pub fn Switch(
    #[prop(into)] checked: Signal<bool>,
    #[prop(into)] on_change: Callback<bool>,
    /// Accessible name (the visible label usually sits beside the switch).
    #[prop(optional, into)]
    label: String,
    #[prop(optional, into)] disabled: Signal<bool>,
) -> impl IntoView {
    view! {
        <button
            type="button"
            class="switch"
            role="switch"
            aria-checked=move || if checked.get() { "true" } else { "false" }
            aria-label=(!label.is_empty()).then_some(label)
            disabled=move || disabled.get()
            on:click=move |event| {
                event.stop_propagation();
                on_change.run(!checked.get_untracked());
            }
        ></button>
    }
}

/// A checkbox; `mixed` draws the indeterminate state.
#[component]
pub fn Checkbox(
    #[prop(into)] checked: Signal<bool>,
    #[prop(optional, into)] mixed: Signal<bool>,
    #[prop(into)] on_change: Callback<bool>,
    #[prop(optional, into)] label: String,
) -> impl IntoView {
    view! {
        <button
            type="button"
            class="checkbox"
            role="checkbox"
            aria-checked=move || {
                if mixed.get() {
                    "mixed"
                } else if checked.get() {
                    "true"
                } else {
                    "false"
                }
            }
            aria-label=(!label.is_empty()).then_some(label)
            on:click=move |event| {
                event.stop_propagation();
                on_change.run(!checked.get_untracked());
            }
        >
            <span class="icon" aria-hidden="true">{move || if mixed.get() { "remove" } else { "check" }}</span>
        </button>
    }
}

/// A slider for a number in `min..=max`.
#[component]
pub fn Slider(
    #[prop(into)] value: Signal<f64>,
    min: f64,
    max: f64,
    #[prop(default = 1.0)] step: f64,
    /// Called continuously while dragging.
    #[prop(into)]
    on_input: Callback<f64>,
    /// Called when the user lets go.
    #[prop(optional, into)]
    on_commit: Option<Callback<f64>>,
    #[prop(optional, into)] label: String,
) -> impl IntoView {
    let percent = move || {
        if max > min {
            ((value.get() - min) / (max - min) * 100.0).clamp(0.0, 100.0)
        } else {
            0.0
        }
    };
    let parse = |event: &web_sys::Event| event_target_value(event).parse::<f64>().ok();
    view! {
        <input
            type="range"
            class="slider"
            min=min
            max=max
            step=step
            aria-label=(!label.is_empty()).then_some(label)
            prop:value=move || value.get()
            style=("--value", move || format!("{:.2}", percent()))
            on:input=move |event| {
                if let Some(number) = parse(&event) {
                    on_input.run(number);
                }
            }
            on:change=move |event| {
                if let (Some(on_commit), Some(number)) = (on_commit, parse(&event)) {
                    on_commit.run(number);
                }
            }
        />
    }
}

/// A connected group of buttons for choosing one of a few options.
#[component]
pub fn Segmented<T>(
    #[prop(into)] value: Signal<T>,
    /// `(value, label, icon)`; the icon may be empty.
    options: Vec<(T, &'static str, &'static str)>,
    #[prop(into)] on_change: Callback<T>,
    /// Show only the icons, with the labels as tooltips.
    #[prop(optional)]
    icons_only: bool,
) -> impl IntoView
where
    T: Clone + PartialEq + Send + Sync + 'static,
{
    let count = options.len();
    let buttons = options
        .into_iter()
        .enumerate()
        .map(|(index, (option, label, icon))| {
            let selected = {
                let option = option.clone();
                move || value.with(|value| *value == option)
            };
            // Outer corners stay round; inner ones are tight until selected.
            let shape = match (index == 0, index + 1 == count) {
                (true, true) => "rounded-full",
                (true, false) => "rounded-l-full rounded-r-[0.375rem]",
                (false, true) => "rounded-r-full rounded-l-[0.375rem]",
                (false, false) => "rounded-[0.375rem]",
            };
            view! {
                <button
                    type="button"
                    class=format!(
                        "state flex h-8 items-center justify-center gap-1.5 px-3 text-xs font-[620] transition-[border-radius,background-color,color] duration-200 {shape} aria-pressed:rounded-full aria-pressed:bg-secondary-container aria-pressed:text-on-secondary-container bg-surface-container-highest text-on-surface-variant",
                    )
                    aria-pressed={
                        let selected = selected.clone();
                        move || if selected() { "true" } else { "false" }
                    }
                    data-tip=icons_only.then_some(label)
                    on:click={
                        let option = option.clone();
                        move |_| on_change.run(option.clone())
                    }
                >
                    {(!icon.is_empty())
                        .then(|| {
                            let selected = selected.clone();
                            view! {
                                <span class="icon text-[1.125rem]" class:icon-fill=selected aria-hidden="true">
                                    {icon}
                                </span>
                            }
                        })}
                    {(!icons_only).then(|| view! { <span>{label}</span> })}
                </button>
            }
        })
        .collect_view();
    view! { <div class="inline-flex items-center gap-0.5" role="group">{buttons}</div> }
}

/// A dropdown for choosing one of several options.
#[component]
pub fn Select<T>(
    #[prop(into)] value: Signal<T>,
    /// `(value, label)`.
    #[prop(into)]
    options: Signal<Vec<(T, String)>>,
    #[prop(into)] on_change: Callback<T>,
    #[prop(optional, into)] label: String,
    #[prop(optional, into)] class: String,
    /// Shown when the current value is not among the options.
    #[prop(optional, into)]
    placeholder: String,
) -> impl IntoView
where
    T: Clone + PartialEq + Send + Sync + 'static,
{
    let app = use_app();
    let current = move || {
        let value = value.get();
        options.with(|options| {
            options
                .iter()
                .find(|(option, _)| *option == value)
                .map(|(_, label)| label.clone())
        })
    };
    view! {
        <button
            type="button"
            class=format!("field state justify-between gap-2 text-left text-sm {class}")
            style="cursor:pointer"
            aria-haspopup="listbox"
            aria-label=(!label.is_empty()).then_some(label)
            on:click=move |event| {
                let selected = value.get_untracked();
                let items = options
                    .get_untracked()
                    .into_iter()
                    .map(|(option, label)| {
                        let checked = option == selected;
                        MenuItem::action(label, move || on_change.run(option.clone())).checked(checked)
                    })
                    .collect();
                open_menu_for(app, &event, items);
            }
        >
            <span class="min-w-0 truncate">{move || current().unwrap_or_else(|| placeholder.clone())}</span>
            <span class="icon -mr-1 text-[1.125rem] text-on-surface-variant" aria-hidden="true">"unfold_more"</span>
        </button>
    }
}
