// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! Display quirks that have to be settled before the window exists.

/// Prepare the display for the window that is about to be created.
///
/// On Linux, WebKitGTK derives the page's device pixel ratio from the
/// screen's font resolution. A display that reports none — GTK's Broadway
/// backend, some remote sessions — hands it `-1`, the ratio becomes negative
/// and the window stays blank. Such a display gets the conventional 96 dpi.
pub fn prepare() {
    #[cfg(target_os = "linux")]
    {
        /// The resolution every toolkit assumes when the display gives none.
        const DEFAULT_DPI: f64 = 96.0;

        // Tauri initialises GTK again when it builds its event loop; doing it
        // here first is harmless and makes the default screen available.
        if gtk::init().is_err() {
            return;
        }
        if let Some(screen) = gdk::Screen::default()
            && screen.resolution() <= 0.0
        {
            screen.set_resolution(DEFAULT_DPI);
        }
    }
}
