// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! The commands the interface can call.
//!
//! Each one forwards to a backend crate: logic lives there, not here. The
//! names and argument names are mirrored by
//! `src-ui/crates/kit/src/api.rs`; keep the two in step.

pub mod ai;
pub mod app;
pub mod browser;
pub mod debug;
pub mod dependencies;
pub mod files;
pub mod git;
pub mod lang;
pub mod python;
pub mod run;
pub mod term;
pub mod workspace;

use quark_protocol::{Error, Result};
use tauri::State;

use crate::state::AppState;

pub(crate) type App<'a> = State<'a, AppState>;

/// Run `work`, which blocks, off the async threads.
pub(crate) async fn blocking<T, F>(work: F) -> Result<T>
where
    T: Send + 'static,
    F: FnOnce() -> Result<T> + Send + 'static,
{
    tauri::async_runtime::spawn_blocking(work)
        .await
        .map_err(|error| Error::other(format!("A background task failed: {error}")))?
}
