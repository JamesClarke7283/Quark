// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! The Quark AI harness: providers, presets, sessions, tools, skills, MCP
//! servers and ChatGPT sign-in.
//!
//! [`AiService`] is the whole public surface. It keeps the list of
//! providers (any number of OpenAI-compatible servers, Ollama servers,
//! ChatGPT sign-ins and agents), stores conversations, and runs the agent
//! loop: the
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
//!
//! Three things extend what a conversation works with. A message can point
//! at files and folders with `@` and call a skill with `$`; both are found
//! in the text that is sent and come along as context. Skills are folders
//! with a `SKILL.md`, in the layout Claude Code and Codex use. And Model
//! Context Protocol servers, configured in Claude's `mcpServers` JSON and
//! spoken to through the protocol's official SDK (`rmcp`), lend the model
//! further tools, which it can also connect itself.
//!
//! A provider can also be a coding agent with a harness of its own (Claude
//! Code, Codex, OpenCode …): a program Quark starts and speaks to through the Agent
//! Client Protocol's official SDK (`agent-client-protocol`). Such an agent
//! brings its own tools and its own rules; Quark hands it the messages,
//! shows what it does and passes on what it asks. The agents found on the
//! machine are added by themselves.
//!
//! Beside conversations there is one errand a model runs on its own: writing
//! the message for the commit the user is about to make
//! ([`AiService::commit_message`]), from what the IDE says that commit would
//! record.

mod acp;
mod agent;
mod checkpoints;
mod commit;
mod discovery;
mod error;
mod host;
mod instructions;
mod mcp;
mod mentions;
mod net;
mod oauth;
mod presets;
mod prompt;
mod providers;
mod service;
mod sessions;
mod skills;
mod store;
#[cfg(test)]
mod testing;
#[cfg(test)]
mod tests;
mod tools;
mod turns;
mod wire;

pub use host::{BrowserAction, ToolHost};
pub use service::{AiOptions, AiPaths, AiService};
