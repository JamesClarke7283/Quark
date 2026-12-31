// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! Modal surfaces above the workbench: the palette, the settings, About.

mod dependencies;
mod documentation;
mod palette;
mod python;
mod settings;

use leptos::{ev, html, prelude::*};
use quark_ui_kit::{prelude::*, ui::logo::Logo};

#[component]
pub fn OverlayHost() -> impl IntoView {
    documentation::References::provide();
    let app = use_app();
    // The palette keeps its own text while its mode changes, so key it on
    // "is a palette open" rather than on the mode.
    let kind = Memo::new(move |_| match app.overlay.get() {
        Overlay::None => 0,
        Overlay::Palette(_) => 1,
        Overlay::Settings(_) => 2,
        Overlay::About => 3,
        Overlay::Documentation => 4,
        Overlay::Python => 5,
        Overlay::Dependencies(_) => 6,
    });
    view! {
        {move || match kind.get() {
            1 => view! { <palette::Palette /> }.into_any(),
            2 => view! { <settings::SettingsDialog /> }.into_any(),
            3 => view! { <About /> }.into_any(),
            4 => view! { <documentation::Documentation /> }.into_any(),
            5 => view! { <python::PythonDialog /> }.into_any(),
            6 => view! { <dependencies::DependenciesDialog /> }.into_any(),
            _ => ().into_any(),
        }}
    }
}

#[component]
fn About() -> impl IntoView {
    let app = use_app();
    let close = move || app.overlay.set(Overlay::None);
    let dialog = NodeRef::<html::Div>::new();
    Effect::new(move |_| {
        if let Some(element) = dialog.get() {
            _ = element.focus();
        }
    });
    let escape = window_event_listener(ev::keydown, move |event| {
        if event.key() == "Escape"
            && !event.default_prevented()
            && app.dialog.with_untracked(Option::is_none)
            && app.menu.with_untracked(Option::is_none)
        {
            event.prevent_default();
            close();
        }
    });
    on_cleanup(move || escape.remove());
    let info = app.info.get_untracked();
    view! {
        <div
            class="scrim"
            on:pointerdown=move |event| {
                if event.target() == event.current_target() {
                    close();
                }
            }
        >
            <div
                node_ref=dialog
                tabindex="-1"
                class="dialog w-[26rem] items-center p-8 text-center outline-none"
                role="dialog"
                aria-modal="true"
                aria-label="About Quark"
            >
                <span class="grid size-24 place-items-center rounded-3xl bg-primary-container text-on-primary-container">
                    <Logo size=4.0 />
                </span>
                <h2 class="mt-4 font-display text-3xl font-[860] tracking-[-0.03em]">"Quark"</h2>
                <p class="mt-1 flex items-center gap-2 text-sm text-on-surface-variant tabular-nums">
                    <span>{format!("Version {}", info.version)}</span>
                    <span class="rounded-full bg-tertiary-container px-2 py-0.5 text-xs font-[640] text-on-tertiary-container">"alpha"</span>
                </p>
                <p class="mt-4 text-sm text-on-surface-variant text-balance">
                    "A batteries-included IDE written in Rust. Copyright © 2026 James David Clarke."
                </p>
                <p class="mt-2 text-xs text-on-surface-variant text-balance">
                    "Quark is free software: you can redistribute it and modify it under the terms of the GNU General Public License, version 3 or later. It comes with no warranty."
                </p>
                <p class="mt-3 text-xs text-on-surface-variant tabular-nums">{format!("{}, {}", info.os, info.arch)}</p>
                <div class="mt-6 flex gap-2">
                    <Button
                        label="Source code"
                        kind=quark_ui_kit::ui::button::ButtonKind::Tonal
                        icon="code"
                        on_click=move |_| {
                            spawn(async {
                                _ = api::open_external(env!("CARGO_PKG_REPOSITORY")).await;
                            });
                        }
                    />
                    <Button label="Close" kind=quark_ui_kit::ui::button::ButtonKind::Filled on_click=move |_| close() />
                </div>
            </div>
        </div>
    }
}
