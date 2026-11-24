// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! The drag handle between two panes.

use leptos::prelude::*;
use wasm_bindgen::JsCast;

/// A handle that reports pointer movement while dragged.
///
/// `vertical` handles sit between side-by-side panes and report horizontal
/// movement; otherwise they sit between stacked panes and report vertical
/// movement. `on_drag` receives the distance in CSS pixels since the last
/// call.
#[component]
pub fn Splitter(
    #[prop(optional)] vertical: bool,
    #[prop(into)] on_drag: Callback<f64>,
    /// Called when the drag ends (to persist the new size).
    #[prop(optional, into)]
    on_end: Option<Callback<()>>,
    /// Called on double click (to restore the default size).
    #[prop(optional, into)]
    on_reset: Option<Callback<()>>,
    #[prop(optional, into)] label: String,
) -> impl IntoView {
    let dragging = RwSignal::new(false);
    let last = StoredValue::new(0.0_f64);
    let coordinate = move |event: &web_sys::PointerEvent| {
        if vertical {
            f64::from(event.client_x())
        } else {
            f64::from(event.client_y())
        }
    };
    let finish = move |event: web_sys::PointerEvent| {
        if dragging.get_untracked() {
            dragging.set(false);
            if let Some(element) = event
                .current_target()
                .and_then(|target| target.dyn_into::<web_sys::Element>().ok())
            {
                _ = element.release_pointer_capture(event.pointer_id());
            }
            if let Some(on_end) = on_end {
                on_end.run(());
            }
        }
    };
    view! {
        <div
            class=if vertical { "splitter-x" } else { "splitter-y" }
            role="separator"
            aria-orientation=if vertical { "vertical" } else { "horizontal" }
            aria-label=(!label.is_empty()).then_some(label)
            data-dragging=move || dragging.get().then_some("")
            on:pointerdown=move |event| {
                if event.button() != 0 {
                    return;
                }
                event.prevent_default();
                if let Some(element) = event
                    .current_target()
                    .and_then(|target| target.dyn_into::<web_sys::Element>().ok())
                {
                    _ = element.set_pointer_capture(event.pointer_id());
                }
                last.set_value(coordinate(&event));
                dragging.set(true);
            }
            on:pointermove=move |event| {
                if dragging.get_untracked() {
                    let now = coordinate(&event);
                    let delta = now - last.get_value();
                    if delta != 0.0 {
                        last.set_value(now);
                        on_drag.run(delta);
                    }
                }
            }
            on:pointerup=finish
            on:pointercancel=finish
            on:dblclick=move |_| {
                if let Some(on_reset) = on_reset {
                    on_reset.run(());
                }
            }
        ></div>
    }
}
