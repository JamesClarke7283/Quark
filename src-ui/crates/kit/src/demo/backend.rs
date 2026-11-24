// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! Command handlers of the mock backend.

use quark_protocol::{Result, fs::AppInfo, settings::Settings};
use serde::Serialize;
use serde_json::Value;

fn ok<T: Serialize>(value: T) -> Option<Result<Value>> {
    Some(serde_json::to_value(value).map_err(Into::into))
}

/// `None` when the command is unknown.
pub fn handle(command: &str, _args: &Value) -> Option<Result<Value>> {
    match command {
        "app_info" => ok(AppInfo {
            version: env!("CARGO_PKG_VERSION").to_owned(),
            os: "linux".to_owned(),
            arch: "x86_64".to_owned(),
            home_dir: "/home/ada".to_owned(),
            desktop: true,
            startup_path: None,
        }),
        "settings_load" => ok((Settings::default(), None::<String>)),
        "settings_save" => ok(()),
        _ => None,
    }
}
