// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! What the IDE lends to the assistant.

use std::path::{Path, PathBuf};

use quark_protocol::{Result, git::PendingChanges};

/// What the IDE lends to the assistant's tools. Implemented by the Tauri shell.
///
/// Everything the assistant does to the editor, the embedded browser and the
/// user's default web browser goes through this trait, so that the harness
/// itself stays free of any knowledge of the user interface.
#[async_trait::async_trait]
pub trait ToolHost: Send + Sync + 'static {
    /// The open workspace; file and command tools are confined to it.
    fn workspace_root(&self) -> Option<PathBuf>;

    /// Text of `path` if it is open in an editor (possibly with unsaved changes).
    async fn open_document_text(&self, path: &Path) -> Option<String>;

    /// The problems the IDE currently knows about, formatted for a model.
    /// `None` = whole workspace.
    async fn diagnostics(&self, path: Option<&Path>) -> Result<String>;

    /// Drive the embedded browser pane; returns text for the model.
    async fn browser(&self, action: BrowserAction) -> Result<String>;

    /// Tools created or changed these files; editors showing them should reload.
    async fn files_changed(&self, paths: &[PathBuf]);

    /// Open a URL in the user's default web browser (OAuth sign-in).
    async fn open_external(&self, url: &str) -> Result<()>;

    /// What a commit made now in the open folder would record, with the
    /// diff kept to about `limit` characters: what a commit message is
    /// written from.
    async fn pending_changes(&self, limit: usize) -> Result<PendingChanges>;
}

/// An action in the embedded browser pane, which shows the web application
/// under test.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BrowserAction {
    /// Load a page.
    Navigate { url: String },
    /// A compact text outline of the page: title, URL, and the
    /// interactive/meaningful elements with stable references the other
    /// actions accept.
    Snapshot,
    /// Click the element `target` refers to.
    Click { target: String },
    /// Type `text` into the element `target` refers to; `submit` presses Enter
    /// afterwards.
    Type {
        target: String,
        text: String,
        submit: bool,
    },
    /// Press a key such as `Enter`, `Escape` or `ArrowDown`.
    PressKey { key: String },
    /// Evaluate a JavaScript expression in the page under test and return its
    /// JSON result.
    Evaluate { script: String },
    /// Console messages and uncaught errors since the last call.
    Console,
    /// Go back in the page history.
    Back,
    /// Go forward in the page history.
    Forward,
    /// Load the current page again.
    Reload,
    /// Do nothing for `ms` milliseconds, for pages that settle asynchronously.
    Wait { ms: u64 },
}
