// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! Names of the events the backend pushes to the UI, with their payloads.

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
/// Payload: [`crate::browser::BrowserState`].
pub const BROWSER_STATE: &str = "browser:state";
/// The assistant asks the UI to reveal a panel. Payload:
/// [`crate::settings::PanelId`].
pub const UI_REVEAL_PANEL: &str = "ui:reveal-panel";
/// The assistant asks the UI to open a file. Payload: [`crate::Location`].
pub const UI_OPEN_FILE: &str = "ui:open-file";
/// The operating system switched between light and dark. Payload: `bool`
/// (true = dark).
pub const SYSTEM_THEME: &str = "system:theme";
