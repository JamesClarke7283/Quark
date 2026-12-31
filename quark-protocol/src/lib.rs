// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! Shared data types exchanged between the Quark backend and its WebAssembly
//! frontend.
//!
//! Everything in this crate is plain data: it compiles for `wasm32` as well as
//! for native targets and has no dependency beyond `serde`. The backend crates
//! return these types from their services, the Tauri shell forwards them
//! unchanged, and the UI deserialises them on the other side of the IPC
//! bridge.
//!
//! # Conventions
//!
//! * **Paths** are absolute, platform-native strings. The UI treats them as
//!   opaque identifiers and only derives display names from them.
//! * **Positions** are zero-based `(line, col)` pairs where `col` counts
//!   Unicode scalar values (Rust `char`s) from the start of the line. The
//!   backend converts to whatever encoding a language server negotiated.
//! * **Times** are milliseconds since the Unix epoch.

pub mod ai;
pub mod browser;
pub mod common;
pub mod debug;
pub mod dependencies;
pub mod events;
pub mod fs;
pub mod git;
pub mod lang;
pub mod python;
pub mod search;
pub mod settings;
pub mod task;
pub mod term;
pub mod testing;
pub mod text;

pub use common::*;
