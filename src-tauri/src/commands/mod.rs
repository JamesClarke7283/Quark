// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! The commands the interface can call.
//!
//! Each one forwards to a backend crate: logic lives there, not here. The
//! names and argument names are mirrored by
//! `src-ui/crates/kit/src/api.rs`; keep the two in step.

pub mod app;
pub mod files;
pub mod git;
pub mod term;
pub mod workspace;

use tauri::State;

use crate::state::AppState;

pub(crate) type App<'a> = State<'a, AppState>;
