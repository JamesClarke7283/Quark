// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! Buttons.

use leptos::prelude::*;

/// Material's button emphasis levels.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ButtonKind {
    /// The one main action of a surface.
    Filled,
    /// Important, but not the main action.
    #[default]
    Tonal,
    /// A neutral action on a tinted surface.
    Surface,
    Outlined,
    /// The least emphasis: dialogs' dismissive actions, inline actions.
    Text,
    /// A destructive main action.
    Danger,
}

impl ButtonKind {
    fn class(self) -> &'static str {
        match self {
            ButtonKind::Filled => "btn btn-filled ripple",
            ButtonKind::Tonal => "btn btn-tonal ripple",
            ButtonKind::Surface => "btn btn-surface ripple",
            ButtonKind::Outlined => "btn btn-outlined ripple",
            ButtonKind::Text => "btn btn-text ripple",
            ButtonKind::Danger => "btn btn-danger ripple",
        }
    }
}

/// A labelled button. The label says what happens ("Save changes").
#[component]
pub fn Button(
    #[prop(into)] label: Signal<String>,
    #[prop(optional)] kind: ButtonKind,
    /// Leading icon.
    #[prop(optional)]
    icon: &'static str,
    #[prop(optional)] small: bool,
    #[prop(optional)] large: bool,
    #[prop(optional, into)] disabled: Signal<bool>,
    /// Tooltip.
    #[prop(optional, into)]
    tip: String,
    #[prop(optional, into)] class: String,
    #[prop(into)] on_click: Callback<web_sys::MouseEvent>,
) -> impl IntoView {
    let size = if small {
        " btn-sm"
    } else if large {
        " btn-lg"
    } else {
        ""
    };
    let class = format!("{}{size} {class}", kind.class());
    view! {
        <button
            type="button"
            class=class
            disabled=move || disabled.get()
            data-tip=(!tip.is_empty()).then_some(tip)
            on:click=move |event| on_click.run(event)
        >
            {(!icon.is_empty()).then(|| view! { <span class="icon" aria-hidden="true">{icon}</span> })}
            <span>{move || label.get()}</span>
        </button>
    }
}

/// A button that is only an icon. `label` is its tooltip and accessible name.
#[component]
pub fn IconButton(
    icon: &'static str,
    #[prop(into)] label: Signal<String>,
    /// Shortcut shown in the tooltip, already formatted for display.
    #[prop(optional, into)]
    keys: Signal<Option<String>>,
    /// Makes this a toggle button and sets its state.
    #[prop(optional, into)]
    pressed: Option<Signal<bool>>,
    #[prop(optional, into)] disabled: Signal<bool>,
    #[prop(optional)] small: bool,
    /// `filled` or `tonal` container; none by default.
    #[prop(optional)]
    container: &'static str,
    /// Where the tooltip appears: `top`, `bottom` (default), `left`, `right`.
    #[prop(optional)]
    tip_side: &'static str,
    #[prop(optional, into)] class: String,
    #[prop(into)] on_click: Callback<web_sys::MouseEvent>,
) -> impl IntoView {
    let mut classes = String::from("icon-btn ripple");
    if small {
        classes.push_str(" icon-btn-sm");
    }
    match container {
        "filled" => classes.push_str(" icon-btn-filled"),
        "tonal" => classes.push_str(" icon-btn-tonal"),
        _ => {}
    }
    classes.push(' ');
    classes.push_str(&class);
    view! {
        <button
            type="button"
            class=classes
            aria-label=move || label.get()
            aria-pressed=move || pressed.map(|pressed| if pressed.get() { "true" } else { "false" })
            disabled=move || disabled.get()
            data-tip=move || label.get()
            data-tip-keys=move || keys.get()
            data-tip-side=(!tip_side.is_empty()).then_some(tip_side)
            on:click=move |event| on_click.run(event)
        >
            <span class="icon" aria-hidden="true">{icon}</span>
        </button>
    }
}
