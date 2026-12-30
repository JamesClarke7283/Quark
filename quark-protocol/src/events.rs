// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! Names of the events the backend pushes to the UI, with their payloads,
//! and the sink the backend crates emit them through.

use serde::Serialize;

/// Where backend services send events. The Tauri shell implements this by
/// forwarding to the webview; tests collect events in memory.
pub trait EventSink: Send + Sync + 'static {
    fn emit(&self, event: &str, payload: serde_json::Value);
}

/// Serialise `payload` and send it through `sink`.
///
/// Serialisation of protocol types cannot fail; should a custom payload fail
/// to serialise the event is dropped rather than panicking a service thread.
pub fn emit<T: Serialize + ?Sized>(sink: &dyn EventSink, event: &str, payload: &T) {
    if let Ok(value) = serde_json::to_value(payload) {
        sink.emit(event, value);
    }
}

/// An [`EventSink`] that drops everything.
#[derive(Debug, Clone, Copy, Default)]
pub struct NullSink;

impl EventSink for NullSink {
    fn emit(&self, _event: &str, _payload: serde_json::Value) {}
}

/// Files changed on disk. Payload: [`crate::fs::FsChanged`].
pub const FS_CHANGED: &str = "fs:changed";
/// The Git state may have changed (index, HEAD or working tree). No payload.
pub const GIT_CHANGED: &str = "git:changed";
/// Payload: [`crate::lang::FileDiagnostics`].
pub const LANG_DIAGNOSTICS: &str = "lang:diagnostics";
/// Payload: [`crate::lang::ServerStatus`].
pub const LANG_STATUS: &str = "lang:status";
/// Payload: [`crate::lang::ApplyEdit`].
pub const LANG_APPLY_EDIT: &str = "lang:apply-edit";
/// Payload: [`crate::term::TermData`].
pub const TERM_DATA: &str = "term:data";
/// Payload: [`crate::term::TermExit`].
pub const TERM_EXIT: &str = "term:exit";
/// Payload: [`crate::task::TaskRun`].
pub const TASK_STARTED: &str = "task:started";
/// Payload: [`crate::task::TaskFinished`].
pub const TASK_FINISHED: &str = "task:finished";
/// Payload: [`crate::testing::TestEvent`].
pub const TEST_EVENT: &str = "test:event";
/// Payload: [`crate::testing::TestOutput`].
pub const TEST_OUTPUT: &str = "test:output";
/// Payload: [`crate::testing::TestRunSummary`].
pub const TEST_RUN_FINISHED: &str = "test:finished";
/// Payload: [`crate::debug::DebugEventEnvelope`].
pub const DEBUG_EVENT: &str = "debug:event";
/// Payload: [`crate::ai::AiEventEnvelope`].
pub const AI_EVENT: &str = "ai:event";
/// Payload: [`crate::ai::OAuthProgress`].
pub const AI_OAUTH: &str = "ai:oauth";
/// The provider list changed. No payload.
pub const AI_PROVIDERS_CHANGED: &str = "ai:providers-changed";
/// The MCP servers changed: one was added, removed, started or failed. No
/// payload; ask for the list again.
pub const AI_MCP_CHANGED: &str = "ai:mcp-changed";
/// Payload: [`crate::browser::BrowserState`].
pub const BROWSER_STATE: &str = "browser:state";
/// Payload: [`crate::browser::BrowserDownload`].
pub const BROWSER_DOWNLOAD: &str = "browser:download";
/// The user asked for the browser panel's address field from inside a page.
/// No payload.
pub const BROWSER_ADDRESS: &str = "browser:address";
/// The assistant asks the UI to reveal a panel. Payload:
/// [`crate::settings::PanelId`].
pub const UI_REVEAL_PANEL: &str = "ui:reveal-panel";
/// The assistant asks the UI to open a file. Payload: [`crate::Location`].
pub const UI_OPEN_FILE: &str = "ui:open-file";
/// The window was asked to close while there are unsaved changes: the UI
/// asks the user what to do with them and then quits. No payload.
pub const UI_CLOSE_REQUESTED: &str = "ui:close-requested";
/// The operating system switched between light and dark. Payload: `bool`
/// (true = dark).
pub const SYSTEM_THEME: &str = "system:theme";
