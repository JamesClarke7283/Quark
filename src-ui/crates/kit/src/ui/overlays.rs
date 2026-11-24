// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! The layers above the workbench, and the ripple effect.

use leptos::{ev, prelude::*};
use wasm_bindgen::JsCast;

use super::{dialog::DialogHost, menu::MenuHost, toast::ToastHost, tooltip::TooltipHost};
use crate::util::event_closest;

/// Dialogs, menus, snackbars and tooltips. Mount once, last in the root.
#[component]
pub fn Overlays() -> impl IntoView {
    install_ripples();
    view! {
        <DialogHost />
        <MenuHost />
        <ToastHost />
        <TooltipHost />
    }
}

/// Material's ripple: a circle of the content colour spreading from the
/// point of contact. Any element with the `ripple` class gets one; a single
/// window listener positions it and restarts the CSS animation.
fn install_ripples() {
    let handle = window_event_listener(ev::pointerdown, |event| {
        if event.button() != 0 {
            return;
        }
        let Some(element) = event_closest(&event, ".ripple") else {
            return;
        };
        if element.has_attribute("disabled") {
            return;
        }
        let Some(html) = element.dyn_ref::<web_sys::HtmlElement>() else {
            return;
        };
        let rect = element.get_bounding_client_rect();
        let x = f64::from(event.client_x()) - rect.left();
        let y = f64::from(event.client_y()) - rect.top();
        // Large enough to cover the element from the contact point.
        let reach_x = x.max(rect.width() - x);
        let reach_y = y.max(rect.height() - y);
        let size = 2.0 * (reach_x * reach_x + reach_y * reach_y).sqrt();
        let style = html.style();
        _ = style.set_property("--ripple-x", &format!("{x:.0}px"));
        _ = style.set_property("--ripple-y", &format!("{y:.0}px"));
        _ = style.set_property("--ripple-size", &format!("{size:.0}px"));
        let classes = element.class_list();
        _ = classes.remove_1("rippling");
        // Reading layout forces the removal to take effect, so adding the
        // class again restarts the animation.
        _ = html.offset_width();
        _ = classes.add_1("rippling");
    });
    on_cleanup(move || handle.remove());
}
