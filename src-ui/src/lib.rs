// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! The Quark user interface.
//!
//! This crate is the workbench: the window layout with its docks and
//! rails, the panels that are simple enough to live here, the command
//! palette and the settings. The heavier views (code editor, terminal,
//! assistant …) are separate crates under `src-ui/crates`, all built on
//! `quark-ui-kit`.
//!
//! No JavaScript: HTML, CSS and this WebAssembly module. See `AGENTS.md`.

mod assistant;
mod boot;
mod commands;
mod debugger;
#[cfg(feature = "demo")]
mod demo;
mod dependencies;
mod editor;
mod markdown;
mod overlays;
mod panels;
mod python;
mod shell;
mod term_grid;
mod terminal;
mod workbench;
mod workspace;

use leptos::prelude::*;
use quark_ui_kit::{prelude::*, theme, ui::overlays::Overlays};

/// The root component.
#[component]
pub fn Root() -> impl IntoView {
    let app = App::provide();

    // Appearance follows the settings and the system, live.
    theme::watch_system_theme(app.system_dark);
    Effect::new(move |_| {
        let settings = app.settings.with(|settings| settings.theme.clone());
        theme::apply_theme(&settings, app.system_dark.get());
    });
    Effect::new(move |_| {
        app.settings
            .with(|settings| theme::apply_editor(&settings.editor))
    });

    commands::register(app);
    editor::docs::Docs::provide(app);
    terminal::Terms::provide(app);
    panels::testing::Tests::provide(app);
    panels::browser::BrowserStore::provide(app);
    debugger::Debugger::provide(app);
    python::Python::provide(app);
    dependencies::Dependencies::provide(app);
    assistant::Assistant::provide(app);
    boot::start(app);

    view! {
        <shell::Shell />
        <overlays::OverlayHost />
        <Overlays />
    }
}
