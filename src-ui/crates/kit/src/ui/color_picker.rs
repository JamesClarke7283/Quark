// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! A colour picker: a saturation/brightness plane, a hue slider and a hex
//! field.

use leptos::prelude::*;
use quark_theme::{hsv_to_rgb, parse_hex, rgb_to_hsv, to_hex};
use wasm_bindgen::JsCast;

/// Pick any colour. `value` is `#RRGGBB`; `on_change` fires continuously
/// while dragging, `on_commit` when the user lets go or confirms the field.
#[component]
pub fn ColorPicker(
    #[prop(into)] value: Signal<String>,
    #[prop(into)] on_change: Callback<String>,
    #[prop(optional, into)] on_commit: Option<Callback<String>>,
) -> impl IntoView {
    let initial = parse_hex(&value.get_untracked()).unwrap_or([0x67, 0x50, 0xF0]);
    let (h, s, v) = rgb_to_hsv(initial);
    let hue = RwSignal::new(h);
    let saturation = RwSignal::new(s);
    let brightness = RwSignal::new(v);
    let text = RwSignal::new(to_hex(initial));
    let dragging = RwSignal::new(false);

    let current = move || {
        to_hex(hsv_to_rgb(
            hue.get_untracked(),
            saturation.get_untracked(),
            brightness.get_untracked(),
        ))
    };

    // Follow changes made elsewhere (a swatch was clicked).
    Effect::new(move |_| {
        let Some(rgb) = parse_hex(&value.get()) else {
            return;
        };
        if to_hex(rgb) != current() {
            let (h, s, v) = rgb_to_hsv(rgb);
            // Greys carry no hue: keep the slider where the user left it.
            if s > 0.0 && v > 0.0 {
                hue.set(h);
            }
            saturation.set(s);
            brightness.set(v);
        }
        text.set(to_hex(rgb));
    });

    let emit = move || {
        let hex = current();
        text.set(hex.clone());
        on_change.run(hex);
    };
    let commit = move || {
        if let Some(on_commit) = on_commit {
            on_commit.run(current());
        }
    };

    let pick = move |event: &web_sys::PointerEvent| {
        let Some(plane) = event
            .current_target()
            .and_then(|target| target.dyn_into::<web_sys::Element>().ok())
        else {
            return;
        };
        let rect = plane.get_bounding_client_rect();
        if rect.width() <= 0.0 || rect.height() <= 0.0 {
            return;
        }
        saturation
            .set(((f64::from(event.client_x()) - rect.left()) / rect.width()).clamp(0.0, 1.0));
        brightness.set(
            (1.0 - (f64::from(event.client_y()) - rect.top()) / rect.height()).clamp(0.0, 1.0),
        );
        emit();
    };
    let release = move |event: web_sys::PointerEvent| {
        if dragging.get_untracked() {
            dragging.set(false);
            if let Some(plane) = event
                .current_target()
                .and_then(|target| target.dyn_into::<web_sys::Element>().ok())
            {
                _ = plane.release_pointer_capture(event.pointer_id());
            }
            commit();
        }
    };

    view! {
        <div class="flex flex-col gap-3">
            <div
                class="sv-plane relative h-36 cursor-crosshair touch-none overflow-hidden rounded-lg"
                style=("--hue", move || format!("{:.1}", hue.get()))
                role="slider"
                aria-label="Saturation and brightness"
                aria-valuetext=move || text.get()
                tabindex="0"
                on:pointerdown=move |event| {
                    if event.button() != 0 {
                        return;
                    }
                    event.prevent_default();
                    if let Some(plane) = event
                        .current_target()
                        .and_then(|target| target.dyn_into::<web_sys::Element>().ok())
                    {
                        _ = plane.set_pointer_capture(event.pointer_id());
                    }
                    dragging.set(true);
                    pick(&event);
                }
                on:pointermove=move |event| {
                    if dragging.get_untracked() {
                        pick(&event);
                    }
                }
                on:pointerup=release
                on:pointercancel=release
                on:keydown=move |event| {
                    let step = if event.shift_key() { 0.1 } else { 0.02 };
                    let handled = match event.key().as_str() {
                        "ArrowLeft" => {
                            saturation.update(|s| *s = (*s - step).max(0.0));
                            true
                        }
                        "ArrowRight" => {
                            saturation.update(|s| *s = (*s + step).min(1.0));
                            true
                        }
                        "ArrowUp" => {
                            brightness.update(|v| *v = (*v + step).min(1.0));
                            true
                        }
                        "ArrowDown" => {
                            brightness.update(|v| *v = (*v - step).max(0.0));
                            true
                        }
                        _ => false,
                    };
                    if handled {
                        event.prevent_default();
                        emit();
                        commit();
                    }
                }
            >
                <span
                    class="pointer-events-none absolute size-4 -translate-x-1/2 -translate-y-1/2 rounded-full shadow-2 ring-2 ring-white"
                    style:left=move || format!("{:.2}%", saturation.get() * 100.0)
                    style:top=move || format!("{:.2}%", (1.0 - brightness.get()) * 100.0)
                    style:background=move || text.get()
                ></span>
            </div>
            <input
                type="range"
                class="hue-slider"
                min="0"
                max="359"
                step="1"
                aria-label="Hue"
                prop:value=move || hue.get().round()
                on:input=move |event| {
                    if let Ok(degrees) = event_target_value(&event).parse::<f64>() {
                        hue.set(degrees);
                        emit();
                    }
                }
                on:change=move |_| commit()
            />
            <label class="flex items-center gap-2">
                <span
                    class="size-8 flex-none rounded-full ring-1 ring-outline-variant"
                    style:background=move || text.get()
                ></span>
                <span class="field flex-1">
                    <input
                        type="text"
                        class="font-mono"
                        spellcheck="false"
                        maxlength="7"
                        aria-label="Hex colour"
                        prop:value=move || text.get()
                        on:input=move |event| {
                            let typed = event_target_value(&event);
                            text.set(typed.clone());
                            if let Some(rgb) = parse_hex(&typed).filter(|_| typed.trim().trim_start_matches('#').len() == 6) {
                                let (h, s, v) = rgb_to_hsv(rgb);
                                if s > 0.0 && v > 0.0 {
                                    hue.set(h);
                                }
                                saturation.set(s);
                                brightness.set(v);
                                on_change.run(to_hex(rgb));
                            }
                        }
                        on:change=move |_| {
                            text.set(current());
                            commit();
                        }
                    />
                </span>
            </label>
        </div>
    }
}
