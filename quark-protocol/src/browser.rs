// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! The embedded browser pane.

use serde::{Deserialize, Serialize};

/// Where the native webview sits, in logical pixels relative to the window's
/// content area.
#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize, Deserialize)]
pub struct BrowserBounds {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

/// Payload of [`crate::events::BROWSER_STATE`].
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct BrowserState {
    /// False until the pane has been opened once.
    pub open: bool,
    pub url: String,
    pub title: String,
    pub loading: bool,
}

/// One line captured from the page's console.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConsoleEntry {
    /// `log`, `info`, `warn`, `error` or `exception`.
    pub level: String,
    pub text: String,
    pub time_ms: u64,
}
