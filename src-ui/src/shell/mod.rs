// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! The window layout: a tinted field carrying rounded islands.
//!
//! ```text
//! ┌ top bar ───────────────────────────────────────────────┐
//! │ rail │ left dock │ editor            │ right dock │ rail │
//! │      │           ├───────────────────┤            │      │
//! │      │           │ bottom dock       │            │      │
//! └ status bar ────────────────────────────────────────────┘
//! ```
//!
//! Panels live in three docks and can be dragged between them (see
//! [`dnd`]); the rails show the panels of the side docks as icons.

mod dnd;
mod dock;

pub use dock::PanelVisible;
mod rail;
mod statusbar;
mod topbar;

use leptos::prelude::*;
use quark_protocol::settings::DockSide;
use quark_ui_kit::prelude::*;

use crate::{workbench::EditorArea, workspace};

#[component]
pub fn Shell() -> impl IntoView {
    let app = use_app();
    let session = workspace::Session::provide();
    workspace::autosave(app, session);
    dnd::install(app);

    view! {
        <div class="flex h-screen w-screen flex-col overflow-hidden bg-field text-on-surface">
            <topbar::TopBar />
            <div class="relative flex min-h-0 flex-1" data-main-row="">
                <rail::Rail side=DockSide::Left />
                <dock::SideDock side=DockSide::Left />
                <div class="flex min-w-0 flex-1 flex-col">
                    <EditorArea />
                    <dock::BottomDock />
                </div>
                <dock::SideDock side=DockSide::Right />
                <rail::Rail side=DockSide::Right />
                <dnd::DropZones />
            </div>
            <statusbar::StatusBar />
            <dnd::Ghost />
        </div>
    }
}
