// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! Incremental, dependency-light syntax highlighting for the Quark editor.

mod config;

pub use config::{LanguageConfig, config};
pub use quark_protocol::Language;
