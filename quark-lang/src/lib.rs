// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! Language intelligence for Quark: document store, LSP client and the facade over native analysis.

mod diff;
mod encoding;
mod lsp;
mod platform;
mod servers;
mod service;
mod text;
mod uri;

pub use service::LangService;
