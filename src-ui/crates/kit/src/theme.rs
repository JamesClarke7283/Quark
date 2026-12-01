// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! Applies the appearance settings to the page: the colour tokens generated
//! by `quark-theme`, the zoom factor and the editor's font metrics, all as
//! CSS custom properties on the root element.

use leptos::prelude::*;
use quark_protocol::settings::{EditorSettings, ThemeSettings};
use wasm_bindgen::{JsCast, prelude::Closure};

fn root_style() -> Option<(web_sys::Element, web_sys::CssStyleDeclaration)> {
    let root = document().document_element()?;
    let style = root.dyn_ref::<web_sys::HtmlElement>()?.style();
    Some((root, style))
}

/// The interface's accent colour and the colour of what is written on it,
/// as CSS values: for what is drawn outside the interface and should match
/// it (the marks on a page in the browser pane). Empty when the theme has
/// not been applied yet.
pub fn accent_colors() -> (String, String) {
    let read = |name: &str| {
        root_style()
            .and_then(|(_, style)| style.get_property_value(name).ok())
            .map(|value| value.trim().to_owned())
            .unwrap_or_default()
    };
    (read("--color-primary"), read("--color-on-primary"))
}

/// Recolour the interface for these settings.
pub fn apply_theme(settings: &ThemeSettings, system_dark: bool) {
    let Some((root, style)) = root_style() else {
        return;
    };
    let theme = quark_theme::theme(settings, system_dark);
    for (name, value) in theme.tokens() {
        _ = style.set_property(&format!("--{name}"), value);
    }
    let mode = if theme.dark { "dark" } else { "light" };
    _ = root.set_attribute("data-theme", mode);
    _ = style.set_property("color-scheme", mode);

    let zoom = if settings.zoom.is_finite() {
        settings.zoom.clamp(0.7, 1.6)
    } else {
        1.0
    };
    _ = style.set_property("--zoom", &zoom.to_string());

    if settings.ui_font.trim().is_empty() {
        _ = style.remove_property("--default-font-family");
    } else {
        let family = format!(
            "{}, \"Recursive\", system-ui, sans-serif",
            quote_family(&settings.ui_font)
        );
        _ = style.set_property("--default-font-family", &family);
    }
    if settings.reduce_motion {
        _ = root.set_attribute("data-reduce-motion", "");
    } else {
        _ = root.remove_attribute("data-reduce-motion");
    }
}

/// Apply the editor's typography settings.
pub fn apply_editor(settings: &EditorSettings) {
    let Some((root, style)) = root_style() else {
        return;
    };
    let size = if settings.font_size.is_finite() {
        settings.font_size.clamp(8.0, 40.0)
    } else {
        13.5
    };
    let line_height = if settings.line_height.is_finite() {
        settings.line_height.clamp(1.0, 3.0)
    } else {
        1.55
    };
    _ = style.set_property("--editor-font-size", &format!("{size}px"));
    _ = style.set_property("--editor-line-height", &line_height.to_string());
    _ = style.set_property(
        "--editor-tab-size",
        &settings.tab_size.clamp(1, 16).to_string(),
    );
    _ = style.set_property(
        "--editor-ligatures",
        if settings.ligatures { "1" } else { "0" },
    );
    if settings.font_family.trim().is_empty() {
        _ = style.remove_property("--font-mono");
    } else {
        let family = format!(
            "{}, \"Recursive\", ui-monospace, monospace",
            quote_family(&settings.font_family)
        );
        _ = style.set_property("--font-mono", &family);
    }
    let classes = root.class_list();
    if settings.cursive_comments {
        _ = classes.add_1("cursive-comments");
    } else {
        _ = classes.remove_1("cursive-comments");
    }
}

/// A user-supplied font family as a safe CSS value.
fn quote_family(family: &str) -> String {
    let clean: String = family
        .chars()
        .filter(|c| !matches!(c, '"' | '\\' | ';' | '{' | '}' | '<' | '>'))
        .collect();
    format!("\"{}\"", clean.trim())
}

/// Whether the system currently asks for a dark appearance.
pub fn system_prefers_dark() -> bool {
    window()
        .match_media("(prefers-color-scheme: dark)")
        .ok()
        .flatten()
        .is_some_and(|query| query.matches())
}

/// Keep `signal` in step with the system's light/dark preference.
pub fn watch_system_theme(signal: RwSignal<bool>) {
    signal.set(system_prefers_dark());
    let Ok(Some(query)) = window().match_media("(prefers-color-scheme: dark)") else {
        return;
    };
    let listener = Closure::<dyn FnMut(web_sys::MediaQueryListEvent)>::new(
        move |event: web_sys::MediaQueryListEvent| {
            signal.set(event.matches());
        },
    );
    _ = query.add_event_listener_with_callback("change", listener.as_ref().unchecked_ref());
    // Lives as long as the window.
    listener.forget();
}
