// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! What the IDE lends to the assistant's tools: the workspace, the editor's
//! documents, the diagnostics, the browser pane and the user's web browser.

use std::{
    path::{Path, PathBuf},
    time::Duration,
};

use quark_ai::{BrowserAction, ToolHost};
use quark_protocol::{
    Error, Result, Severity, events, fs::FsChanged, git::PendingChanges, settings::PanelId,
};
use tauri::{AppHandle, Emitter, Manager};
use tauri_plugin_opener::OpenerExt;

use crate::state::AppState;

/// The most problems reported to the model in one answer.
const MAX_PROBLEMS: usize = 200;

/// The assistant's window on the application.
pub struct Host(pub AppHandle);

impl Host {
    fn state(&self) -> Result<tauri::State<'_, AppState>> {
        self.0
            .try_state::<AppState>()
            .ok_or_else(|| Error::other("Quark is still starting."))
    }

    /// Have the interface show the browser pane and wait until it is there.
    async fn open_pane(&self) -> Result<()> {
        let state = self.state()?;
        if state.browser.is_open(&self.0) {
            return Ok(());
        }
        let _ = self.0.emit(events::UI_REVEAL_PANEL, PanelId::Browser);
        for _ in 0..60 {
            tokio::time::sleep(Duration::from_millis(50)).await;
            if state.browser.is_open(&self.0) {
                return Ok(());
            }
        }
        Err(Error::unsupported(
            "The browser pane could not be opened. Ask the user to open it from the right-hand rail.",
        ))
    }
}

#[async_trait::async_trait]
impl ToolHost for Host {
    fn workspace_root(&self) -> Option<PathBuf> {
        self.state().ok()?.root_opt()
    }

    async fn open_document_text(&self, path: &Path) -> Option<String> {
        self.state()
            .ok()?
            .lang
            .document_text(&path.to_string_lossy())
    }

    async fn diagnostics(&self, path: Option<&Path>) -> Result<String> {
        let state = self.state()?;
        let root = state.root_opt();
        let path = path.map(|path| path.to_string_lossy().into_owned());
        let files = state.lang.diagnostics(path.as_deref());
        let mut lines = Vec::new();
        for file in &files {
            let shown = root
                .as_deref()
                .and_then(|root| Path::new(&file.path).strip_prefix(root).ok())
                .map(|inside| inside.to_string_lossy().replace('\\', "/"))
                .unwrap_or_else(|| file.path.clone());
            for diagnostic in &file.diagnostics {
                let severity = match diagnostic.severity {
                    Severity::Error => "error",
                    Severity::Warning => "warning",
                    Severity::Info => "info",
                    Severity::Hint => "hint",
                };
                let code = diagnostic
                    .code
                    .as_deref()
                    .map(|code| format!(" [{code}]"))
                    .unwrap_or_default();
                lines.push((
                    diagnostic.severity,
                    format!(
                        "{shown}:{}:{}: {severity}: {}{code}",
                        diagnostic.range.start.line + 1,
                        diagnostic.range.start.col + 1,
                        diagnostic.message.replace('\n', " ")
                    ),
                ));
            }
        }
        if lines.is_empty() {
            return Ok(match path {
                Some(_) => {
                    "No problems are reported for this file. (Only files open in the editor \
                            and files a language server has checked are covered.)"
                        .to_owned()
                }
                None => "No problems are reported.".to_owned(),
            });
        }
        // Errors first; the order within a severity stays.
        lines.sort_by_key(|(severity, _)| *severity);
        let total = lines.len();
        let mut report: Vec<String> = lines
            .into_iter()
            .take(MAX_PROBLEMS)
            .map(|(_, line)| line)
            .collect();
        if total > MAX_PROBLEMS {
            report.push(format!("… and {} more.", total - MAX_PROBLEMS));
        }
        Ok(report.join("\n"))
    }

    async fn browser(&self, action: BrowserAction) -> Result<String> {
        let state = self.state()?;
        let app = &self.0;
        let browser = &state.browser;
        // Looking at a closed pane is an error; acting on it opens it.
        match &action {
            BrowserAction::Navigate { .. } => self.open_pane().await?,
            BrowserAction::Wait { .. } => {}
            _ if !browser.has_page(app) => {
                return Err(Error::unsupported(
                    "No page is open in the browser pane. Use browser_navigate to open one first.",
                ));
            }
            _ => {}
        }
        let settle = Duration::from_secs(10);
        match action {
            BrowserAction::Navigate { url } => {
                browser.navigate(app, &url)?;
                browser.settle(settle).await;
                let now = browser.state();
                Ok(format!(
                    "Opened {} ({}).",
                    now.url,
                    if now.title.is_empty() {
                        "no title"
                    } else {
                        &now.title
                    }
                ))
            }
            BrowserAction::Snapshot => browser.snapshot(app).await,
            BrowserAction::Click { target } => {
                let done = browser.click(app, &target).await?;
                browser.settle(Duration::from_secs(3)).await;
                Ok(done)
            }
            BrowserAction::Type {
                target,
                text,
                submit,
            } => {
                let done = browser.type_text(app, &target, &text, submit).await?;
                if submit {
                    browser.settle(Duration::from_secs(3)).await;
                }
                Ok(done)
            }
            BrowserAction::PressKey { key } => browser.press_key(app, &key).await,
            BrowserAction::Evaluate { script } => browser.evaluate(app, &script).await,
            BrowserAction::Console => browser.console_report(app).await,
            BrowserAction::Back => {
                browser.back(app)?;
                browser.settle(settle).await;
                Ok(format!("Went back to {}.", browser.state().url))
            }
            BrowserAction::Forward => {
                browser.forward(app)?;
                browser.settle(settle).await;
                Ok(format!("Went forward to {}.", browser.state().url))
            }
            BrowserAction::Reload => {
                browser.reload(app)?;
                browser.settle(settle).await;
                Ok(format!("Reloaded {}.", browser.state().url))
            }
            BrowserAction::Wait { ms } => {
                tokio::time::sleep(Duration::from_millis(ms.min(10_000))).await;
                Ok(format!("Waited {ms} ms."))
            }
        }
    }

    async fn files_changed(&self, paths: &[PathBuf]) {
        let Ok(state) = self.state() else {
            return;
        };
        let paths: Vec<String> = paths
            .iter()
            .map(|path| path.to_string_lossy().into_owned())
            .collect();
        // The same event the file watcher sends: editors reload, the tree
        // refreshes, language servers hear about it.
        events::emit(
            state.events.as_ref(),
            events::FS_CHANGED,
            &FsChanged { paths },
        );
    }

    async fn open_external(&self, url: &str) -> Result<()> {
        self.0
            .opener()
            .open_url(url, None::<&str>)
            .map_err(|error| Error::other(format!("Could not open the web browser: {error}")))
    }

    async fn pending_changes(&self, limit: usize) -> Result<PendingChanges> {
        let root = self.state()?.root()?;
        // Reading a repository's status and diffs is work for a thread
        // that may block.
        tokio::task::spawn_blocking(move || quark_git::pending_changes(&root, limit))
            .await
            .map_err(|error| Error::other(format!("Could not read the changes: {error}")))?
    }
}
