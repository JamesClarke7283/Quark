// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! Application-level commands: settings, dialogs, the clipboard, the window.

use quark_protocol::{Error, Result, fs::AppInfo, settings::Settings};
use tauri::{AppHandle, Manager, Window};
use tauri_plugin_clipboard_manager::ClipboardExt;
use tauri_plugin_dialog::{DialogExt, FileDialogBuilder};
use tauri_plugin_opener::OpenerExt;

use super::App;

#[tauri::command(rename_all = "snake_case")]
pub fn app_info(state: App<'_>) -> AppInfo {
    quark_core::app_info(env!("CARGO_PKG_VERSION"), state.startup_path.clone())
}

#[tauri::command(async, rename_all = "snake_case")]
pub fn settings_load(state: App<'_>) -> (Settings, Option<String>) {
    let loaded = state.store.load_settings();
    *state.settings.write() = loaded.settings.clone();
    (loaded.settings, loaded.warning)
}

#[tauri::command(rename_all = "snake_case")]
pub async fn settings_save(state: App<'_>, settings: Settings) -> Result<()> {
    state.store.save_settings(&settings)?;
    let lang = settings.lang.clone();
    state.ai.set_instructions(settings.ai.instructions.clone());
    state.ai.set_co_author(settings.git.co_author_template());
    *state.settings.write() = settings;
    state.lang.update_settings(lang).await;
    Ok(())
}

fn path_string(path: tauri_plugin_dialog::FilePath) -> Option<String> {
    path.into_path()
        .ok()
        .map(|path| path.to_string_lossy().into_owned())
}

// The commands below that need the window take it as a `Window`, never as a
// `WebviewWindow`: once the browser pane exists the main window holds two
// webviews, and Tauri then refuses to hand it out as "the" window of one
// ("current webview is not a WebviewWindow").

/// A file dialog that belongs to `window`: it opens over it and keeps it from
/// being used meanwhile. A phone or a tablet shows the system's own picker
/// over the whole application, and there is no window to name there.
fn file_dialog(app: &AppHandle, window: &Window) -> FileDialogBuilder<tauri::Wry> {
    let dialog = app.dialog().file();
    #[cfg(desktop)]
    let dialog = dialog.set_parent(window);
    #[cfg(not(desktop))]
    let _ = window;
    dialog
}

#[tauri::command(async, rename_all = "snake_case")]
pub fn dialog_pick_folder(app: AppHandle, window: Window) -> Option<String> {
    #[cfg(desktop)]
    {
        file_dialog(&app, &window)
            .set_title("Open folder")
            .blocking_pick_folder()
            .and_then(path_string)
    }
    // The pickers of phones and tablets offer files, never a folder.
    #[cfg(not(desktop))]
    {
        let _ = (app, window);
        None
    }
}

#[tauri::command(async, rename_all = "snake_case")]
pub fn dialog_pick_file(app: AppHandle, window: Window) -> Option<String> {
    file_dialog(&app, &window)
        .set_title("Open file")
        .blocking_pick_file()
        .and_then(path_string)
}

#[tauri::command(async, rename_all = "snake_case")]
pub fn dialog_save_file(app: AppHandle, window: Window, default_path: String) -> Option<String> {
    let path = std::path::Path::new(&default_path);
    let mut dialog = file_dialog(&app, &window).set_title("Save as");
    if let Some(parent) = path.parent().filter(|parent| parent.is_dir()) {
        dialog = dialog.set_directory(parent);
    }
    if let Some(name) = path.file_name() {
        dialog = dialog.set_file_name(name.to_string_lossy());
    }
    dialog.blocking_save_file().and_then(path_string)
}

#[tauri::command(async, rename_all = "snake_case")]
pub fn open_external(app: AppHandle, target: String) -> Result<()> {
    let opener = app.opener();
    let opened = if target.contains("://") || target.starts_with("mailto:") {
        opener.open_url(&target, None::<&str>)
    } else {
        opener.open_path(&target, None::<&str>)
    };
    opened.map_err(|error| Error::other(format!("Could not open {target}: {error}")))
}

#[tauri::command(async, rename_all = "snake_case")]
pub fn reveal_in_file_manager(app: AppHandle, path: String) -> Result<()> {
    app.opener().reveal_item_in_dir(&path).map_err(|error| {
        Error::other(format!(
            "Could not show {path} in the file manager: {error}"
        ))
    })
}

#[tauri::command(async, rename_all = "snake_case")]
pub fn clipboard_read(app: AppHandle) -> Result<String> {
    // An empty or non-text clipboard is not an error for the caller.
    Ok(app.clipboard().read_text().unwrap_or_default())
}

#[tauri::command(async, rename_all = "snake_case")]
pub fn clipboard_write(app: AppHandle, text: String) -> Result<()> {
    app.clipboard()
        .write_text(text)
        .map_err(|error| Error::other(format!("Could not copy to the clipboard: {error}")))
}

#[tauri::command(rename_all = "snake_case")]
pub fn window_set_title(window: Window, title: String) -> Result<()> {
    window
        .set_title(&title)
        .map_err(|error| Error::other(error.to_string()))
}

#[tauri::command(rename_all = "snake_case")]
pub fn window_toggle_fullscreen(window: Window) -> Result<()> {
    #[cfg(desktop)]
    {
        let fullscreen = window.is_fullscreen().unwrap_or(false);
        window
            .set_fullscreen(!fullscreen)
            .map_err(|error| Error::other(error.to_string()))
    }
    // On a phone or a tablet the application has the whole screen anyway.
    #[cfg(not(desktop))]
    {
        let _ = window;
        Ok(())
    }
}

/// The interface says whether it holds unsaved changes, so that closing the
/// window can ask about them.
#[tauri::command(rename_all = "snake_case")]
pub fn app_set_unsaved(state: App<'_>, unsaved: bool) {
    state
        .unsaved
        .store(unsaved, std::sync::atomic::Ordering::Release);
}

#[tauri::command(rename_all = "snake_case")]
pub fn app_quit(app: AppHandle) {
    app.state::<crate::state::AppState>().terminals.kill_all();
    app.exit(0);
}
