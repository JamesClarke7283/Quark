// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! Foundations of the Quark interface.
//!
//! Everything the feature crates of the interface share: the bridge to the
//! backend ([`ipc`], [`api`]), the shared application state ([`state`]), the
//! appearance ([`theme`]), keyboard chords ([`keys`]) and the Material
//! Design 3 component library ([`ui`]).
//!
//! The interface is HTML, CSS and WebAssembly only — see `AGENTS.md`.

pub mod api;
pub mod ipc;
pub mod keys;
pub mod nav;
pub mod state;
pub mod tabs;
pub mod theme;
pub mod ui;
pub mod util;

#[cfg(feature = "demo")]
pub mod demo;

/// What nearly every view needs.
pub mod prelude {
    pub use leptos::prelude::*;
    pub use quark_protocol as protocol;

    pub use crate::{
        api,
        state::{
            App, Command, Overlay, PaletteMode, SettingsSection, Tab, TabId, TabKind, When, use_app,
        },
        ui::{
            button::{Button, ButtonKind, IconButton},
            controls::{Checkbox, Segmented, Select, Slider, Switch},
            field::TextField,
            icon::{FileBadge, Icon, SymbolBadge},
            list::VirtualList,
            menu::{
                MenuItem, MenuSearch, context_menu, open_list_for, open_menu_at, open_menu_for,
            },
            misc::{EmptyState, Kbd, PanelHeader, Quarks, Spinner},
            toast::Toast,
        },
        util::spawn,
    };
}
