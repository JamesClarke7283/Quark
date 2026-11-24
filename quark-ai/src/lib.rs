// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! The Quark AI harness: providers, presets, sessions, tools and ChatGPT
//! sign-in.
//!
//! [`AiService`] is the whole public surface. It keeps the list of
//! providers (any number of OpenAI-compatible servers, Ollama servers and
//! ChatGPT sign-ins), stores conversations, and runs the agent loop: the
//! model is asked, the tools it calls are run (with the user's consent
//! where the approval policy wants it), the results are fed back, until the
//! model answers. Everything that happens during a turn is emitted as
//! [`quark_protocol::events::AI_EVENT`].
//!
//! The wire protocols are spoken through `async-openai` (chat completions
//! and the Responses API) and `ollama-rs` (Ollama's native API). What the
//! tools may touch is lent by the IDE through [`ToolHost`]: the workspace,
//! the editor's unsaved documents, the diagnostics and the embedded browser
//! pane.

mod agent;
mod discovery;
mod error;
mod host;
mod net;
mod oauth;
mod presets;
mod prompt;
mod providers;
mod service;
mod sessions;
mod store;
#[cfg(test)]
mod testing;
#[cfg(test)]
mod tests;
mod tools;
mod wire;

pub use host::{BrowserAction, ToolHost};
pub use service::{AiOptions, AiPaths, AiService};
