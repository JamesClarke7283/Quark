// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! Scenes for the demo build: query-string parameters that put the
//! interface into a particular state, for reviewing designs and taking
//! screenshots.
//!
//! - `open=src/main.rs,README.md` — files to open (the last one is active)
//! - `theme=dark|light`, `accent=RRGGBB`, `style=tonal|vibrant|expressive|neutral`
//! - `left=`, `right=`, `bottom=` — the panel to show in each dock
//! - `overlay=palette|commands|settings|editor|languages|keyboard|about`
//! - `line=12` — where to put the cursor in the active file

use quark_protocol::{
    Pos, Range,
    settings::{ColorStyle, PanelId, ThemeMode},
};
use quark_ui_kit::{demo::ROOT, prelude::*, util::query_param};

fn panel(name: &str) -> Option<PanelId> {
    PanelId::ALL
        .into_iter()
        .find(|panel| format!("{panel:?}").eq_ignore_ascii_case(name))
}

pub fn apply(app: App) {
    app.settings.update(|settings| {
        match query_param("theme").as_deref() {
            Some("dark") => settings.theme.mode = ThemeMode::Dark,
            Some("light") => settings.theme.mode = ThemeMode::Light,
            _ => {}
        }
        if let Some(accent) = query_param("accent") {
            settings.theme.accent = format!("#{}", accent.trim_start_matches('#'));
        }
        match query_param("style").as_deref() {
            Some("tonal") => settings.theme.style = ColorStyle::Tonal,
            Some("expressive") => settings.theme.style = ColorStyle::Expressive,
            Some("neutral") => settings.theme.style = ColorStyle::Neutral,
            _ => {}
        }
    });
    if let Some(files) = query_param("open") {
        let line = query_param("line").and_then(|line| line.parse::<u32>().ok());
        let list: Vec<&str> = files.split(',').filter(|file| !file.is_empty()).collect();
        for (index, file) in list.iter().enumerate() {
            let last = index + 1 == list.len();
            let range = line
                .filter(|_| last)
                .map(|line| Range::point(Pos::new(line.saturating_sub(1), 0)));
            app.open_file_with(format!("{ROOT}/{file}"), range, false, last);
        }
    }
    app.layout.update(|layout| {
        for (key, visible_default) in [("left", true), ("right", false), ("bottom", false)] {
            match query_param(key).as_deref() {
                Some("none") => {
                    if let Some(side) = [
                        ("left", quark_protocol::settings::DockSide::Left),
                        ("right", quark_protocol::settings::DockSide::Right),
                        ("bottom", quark_protocol::settings::DockSide::Bottom),
                    ]
                    .into_iter()
                    .find(|(name, _)| *name == key)
                    .map(|(_, side)| side)
                    {
                        layout.dock_mut(side).visible = false;
                    }
                }
                Some(name) => {
                    if let Some(panel) = panel(name) {
                        layout.reveal(panel);
                    }
                }
                None => {
                    let _ = visible_default;
                }
            }
        }
    });
    match query_param("overlay").as_deref() {
        Some("palette") => app.overlay.set(Overlay::Palette(PaletteMode::Files)),
        Some("commands") => app.overlay.set(Overlay::Palette(PaletteMode::Commands)),
        Some("settings") => app
            .overlay
            .set(Overlay::Settings(SettingsSection::Appearance)),
        Some("editor") => app.overlay.set(Overlay::Settings(SettingsSection::Editor)),
        Some("languages") => app
            .overlay
            .set(Overlay::Settings(SettingsSection::Languages)),
        Some("keyboard") => app
            .overlay
            .set(Overlay::Settings(SettingsSection::Keyboard)),
        Some("providers") => app
            .overlay
            .set(Overlay::Settings(SettingsSection::Providers)),
        Some("mcp") => app.overlay.set(Overlay::Settings(SettingsSection::Mcp)),
        Some("skills") => app.overlay.set(Overlay::Settings(SettingsSection::Skills)),
        Some("browser") => app.overlay.set(Overlay::Settings(SettingsSection::Browser)),
        Some("dependencies") => app.overlay.set(Overlay::Dependencies(None)),
        Some("python") => app.overlay.set(Overlay::Python),
        Some("about") => app.overlay.set(Overlay::About),
        _ => {}
    }
}
