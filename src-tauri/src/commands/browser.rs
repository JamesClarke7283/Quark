// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! The embedded browser pane, as the interface drives it.

use quark_protocol::{
    Result,
    browser::{Annotations, BrowserBounds, BrowserState, ConsoleEntry},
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

/// Open what was typed into the address field in the tab in front: an
/// address, or words for the search engine from the settings.
#[tauri::command(rename_all = "snake_case")]
pub async fn browser_navigate(app: AppHandle, state: App<'_>, url: String) -> Result<()> {
    let settings = state.settings.read().browser.clone();
    state.browser.look_up(&app, &url, &settings)
}

/// Open an empty tab in front of the others.
#[tauri::command(rename_all = "snake_case")]
pub async fn browser_new_tab(app: AppHandle, state: App<'_>) -> Result<()> {
    state.browser.open_tab(&app, None)
}

#[tauri::command(rename_all = "snake_case")]
pub async fn browser_select_tab(app: AppHandle, state: App<'_>, id: u64) -> Result<()> {
    state.browser.select_tab(&app, id)
}

#[tauri::command(rename_all = "snake_case")]
pub async fn browser_close_tab(app: AppHandle, state: App<'_>, id: u64) -> Result<()> {
    state.browser.close_tab(&app, id)
}

#[tauri::command(rename_all = "snake_case")]
pub async fn browser_stop(app: AppHandle, state: App<'_>) -> Result<()> {
    state.browser.stop(&app)
}

/// Show pages so many steps larger or smaller, or as they are for 0.
#[tauri::command(rename_all = "snake_case")]
pub async fn browser_zoom(app: AppHandle, state: App<'_>, steps: i32) -> Result<()> {
    state.browser.zoom(&app, steps)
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

/// Let the user pin notes to the page in the pane, or stop. `color` and
/// `ink` are the colours of the marks: the interface's accent.
#[tauri::command(rename_all = "snake_case")]
pub async fn browser_annotate(
    app: AppHandle,
    state: App<'_>,
    on: bool,
    color: String,
    ink: String,
) -> Result<Annotations> {
    state.browser.annotate(&app, on, &color, &ink).await
}

/// The notes pinned to pages so far, and whether more are being taken.
#[tauri::command(rename_all = "snake_case")]
pub async fn browser_annotations(app: AppHandle, state: App<'_>) -> Result<Annotations> {
    Ok(state.browser.annotations(&app).await)
}

/// Drop one note by its number, or all of them for 0.
#[tauri::command(rename_all = "snake_case")]
pub async fn browser_forget_annotation(
    app: AppHandle,
    state: App<'_>,
    number: u32,
) -> Result<Annotations> {
    Ok(state.browser.forget_annotation(&app, number).await)
}
