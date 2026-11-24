// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

use leptos::prelude::*;

fn main() {
    _ = console_log::init_with_level(if cfg!(debug_assertions) {
        log::Level::Debug
    } else {
        log::Level::Info
    });
    console_error_panic_hook::set_once();
    mount_to_body(quark_ui::Root);
}
