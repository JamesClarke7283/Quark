// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! The embedded browser pane, as the interface drives it.

use quark_protocol::{
    Result,
    browser::{BrowserBounds, BrowserState, ConsoleEntry},
};
use tauri::AppHandle;

use super::App;

/// Show the pane at `bounds` (logical pixels in the window), loading `url`
/// when one is given.
#[tauri::command(rename_all = "snake_case")]
pub async fn browser_show(
    app: AppHandle,
    state: App<'_>,
    url: Option<String>,
    bounds: BrowserBounds,
) -> Result<BrowserState> {
    state.browser.show(&app, url, bounds)
}

#[tauri::command(rename_all = "snake_case")]
pub async fn browser_hide(app: AppHandle, state: App<'_>) -> Result<()> {
    state.browser.hide(&app)
}

#[tauri::command(rename_all = "snake_case")]
pub async fn browser_set_bounds(
    app: AppHandle,
    state: App<'_>,
    bounds: BrowserBounds,
) -> Result<()> {
    state.browser.set_bounds(&app, bounds)
}

#[tauri::command(rename_all = "snake_case")]
pub async fn browser_navigate(app: AppHandle, state: App<'_>, url: String) -> Result<()> {
    state.browser.navigate(&app, &url)
}

#[tauri::command(rename_all = "snake_case")]
pub async fn browser_back(app: AppHandle, state: App<'_>) -> Result<()> {
    state.browser.back(&app)
}

#[tauri::command(rename_all = "snake_case")]
pub async fn browser_forward(app: AppHandle, state: App<'_>) -> Result<()> {
    state.browser.forward(&app)
}

#[tauri::command(rename_all = "snake_case")]
pub async fn browser_reload(app: AppHandle, state: App<'_>) -> Result<()> {
    state.browser.reload(&app)
}

#[tauri::command(rename_all = "snake_case")]
pub fn browser_state(state: App<'_>) -> BrowserState {
    state.browser.state()
}

#[tauri::command(rename_all = "snake_case")]
pub async fn browser_console(app: AppHandle, state: App<'_>) -> Result<Vec<ConsoleEntry>> {
    Ok(state.browser.console(&app).await)
}
