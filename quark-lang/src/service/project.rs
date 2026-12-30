// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! Linting the project's Python files that are not open.
//!
//! rust-analyzer checks a whole workspace; the native Python linter looks at
//! one text at a time. To make the Problems panel as complete for Python,
//! the files of the open folder are looked through in the background: when
//! the folder is opened, and again whenever something that could change the
//! picture happens. Only files that are new or different are linted, so
//! looking again costs little more than listing them.

use std::{
    path::{Path, PathBuf},
    sync::{Arc, atomic::Ordering},
    time::SystemTime,
};

use quark_analysis::{Options, Source};
use quark_protocol::{
    Language, events,
    lang::{Diagnostic, FileDiagnostics},
};

use super::{Inner, native::NATIVE_PRODUCER};
use crate::{text::normalize_newlines, uri};

/// A file larger than this is data, or was generated.
const MAX_BYTES: u64 = 1024 * 1024;

/// Files linted before the results are handed over.
const BATCH: usize = 24;

/// How long to wait for more changes, as a multiple of the pause after which
/// an open document is analysed.
const PATIENCE: u32 = 4;

/// A file that was linted, and the version of it that was.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Linted {
    path: String,
    modified: Option<SystemTime>,
    bytes: u64,
}

/// Whether a change to `path` can change which files there are to lint, or
/// what is found in them.
fn matters(path: &str) -> bool {
    let path = Path::new(path);
    match path.extension().and_then(|extension| extension.to_str()) {
        Some("py" | "pyi") => true,
        Some("toml") => is_config(path),
        // A directory, most likely: it can hold anything.
        None => !path.is_file() || is_config(path),
        Some(_) => false,
    }
}

/// Whether the file at `path` says how Python is linted, or which files are.
fn is_config(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| {
            matches!(
                name,
                "pyproject.toml" | "ruff.toml" | ".ruff.toml" | ".gitignore"
            )
        })
}

/// Lint the file at `path` as it is on disk.
fn lint(path: &Path, root: &Path, options: &Options) -> Vec<Diagnostic> {
    let Ok(bytes) = std::fs::read(path) else {
        return Vec::new();
    };
    // Not UTF-8: whatever it is, its positions could not be trusted.
    let Ok(text) = String::from_utf8(bytes) else {
        return Vec::new();
    };
    let text = normalize_newlines(text.strip_prefix('\u{feff}').unwrap_or(&text).to_owned());
    quark_analysis::project_diagnostics(
        &Source {
            path,
            text: &text,
            language: Language::Python,
            root: Some(root),
        },
        options,
    )
}

impl Inner {
    /// Look through the project again if a change to one of `paths` can
    /// make a difference.
    pub(crate) fn sweep_after(self: &Arc<Self>, paths: &[String]) {
        if !paths.iter().any(|path| matters(path)) {
            return;
        }
        if paths.iter().any(|path| is_config(Path::new(path))) {
            self.state.lock().linted.clear();
        }
        self.schedule_sweep();
    }

    /// Lint the project's Python files that are not open, once things have
    /// been quiet for a moment.
    pub(crate) fn schedule_sweep(self: &Arc<Self>) {
        let ticket = self.sweep.fetch_add(1, Ordering::Relaxed) + 1;
        let inner = self.clone();
        self.runtime.spawn(async move {
            tokio::time::sleep(inner.debounce * PATIENCE).await;
            inner.sweep(ticket).await;
        });
    }

    async fn sweep(self: &Arc<Self>, ticket: u64) {
        let current = |inner: &Inner| inner.sweep.load(Ordering::Relaxed) == ticket;
        let (root, options) = {
            let state = self.state.lock();
            let wanted = state.settings.python_lint_workspace;
            (
                state.root.clone().filter(|_| wanted),
                Arc::new(state.options()),
            )
        };
        if !current(self) {
            return;
        }
        let files = match root.clone() {
            Some(root) => {
                tokio::task::spawn_blocking(move || {
                    quark_analysis::python_files(&root)
                        .into_iter()
                        .filter_map(|path| {
                            let meta = std::fs::metadata(&path).ok()?;
                            let linted = Linted {
                                path: path.to_str()?.to_owned(),
                                modified: meta.modified().ok(),
                                bytes: meta.len(),
                            };
                            (meta.len() <= MAX_BYTES).then_some((path, linted))
                        })
                        .collect::<Vec<(PathBuf, Linted)>>()
                })
                .await
            }
            None => Ok(Vec::new()),
        };
        let Ok(files) = files else {
            log::error!("looking for the project's Python files failed");
            return;
        };

        // What is no longer there has no problems.
        let keys: std::collections::HashSet<String> = files
            .iter()
            .map(|(_, linted)| uri::path_key(&linted.path))
            .collect();
        let gone: Vec<String> = {
            let mut state = self.state.lock();
            if !current(self) {
                return;
            }
            state.linted.retain(|key, _| keys.contains(key));
            state
                .native_diagnostics
                .iter()
                .filter(|(key, _)| !keys.contains(*key) && !state.docs.contains_key(*key))
                .map(|(_, file)| file.path.clone())
                .collect()
        };
        for path in gone {
            self.report(path, Vec::new(), None);
        }
        // Without a folder, or with this switched off, that was all of it.
        let Some(root) = root else {
            return;
        };
        if !files.is_empty() {
            // Reading ahead what the packages offer takes no time once it
            // has been done.
            let (inner, root) = (self.clone(), root.clone());
            tokio::task::spawn_blocking(move || inner.index.warm(&root));
        }

        let changed: Vec<(PathBuf, Linted)> = {
            let state = self.state.lock();
            files
                .into_iter()
                .filter(|(_, linted)| {
                    let key = uri::path_key(&linted.path);
                    !state.docs.contains_key(&key) && state.linted.get(&key) != Some(linted)
                })
                .collect()
        };
        let mut changed = changed.into_iter();
        loop {
            let batch: Vec<(PathBuf, Linted)> = changed.by_ref().take(BATCH).collect();
            if batch.is_empty() || !current(self) {
                return;
            }
            let (root, options) = (root.clone(), options.clone());
            let found = tokio::task::spawn_blocking(move || {
                batch
                    .into_iter()
                    .map(|(path, linted)| {
                        let diagnostics = lint(&path, &root, &options);
                        (linted, diagnostics)
                    })
                    .collect::<Vec<_>>()
            })
            .await;
            let Ok(found) = found else {
                log::error!("linting the project's Python files failed");
                return;
            };
            if !current(self) {
                return;
            }
            for (linted, diagnostics) in found {
                self.report(linted.path.clone(), diagnostics, Some(linted));
            }
        }
    }

    /// Publish what was found in a file that is not open; `linted` is the
    /// version it was found in.
    fn report(&self, path: String, diagnostics: Vec<Diagnostic>, linted: Option<Linted>) {
        let key = uri::path_key(&path);
        let file = FileDiagnostics {
            path,
            producer: NATIVE_PRODUCER.into(),
            version: None,
            diagnostics,
        };
        let mut state = self.state.lock();
        // Opened meanwhile: the editor's text is what counts now.
        if state.docs.contains_key(&key) {
            return;
        }
        if let Some(linted) = linted {
            state.linted.insert(key.clone(), linted);
        }
        if file.diagnostics.is_empty() {
            if state.native_diagnostics.remove(&key).is_none() {
                return;
            }
        } else {
            state.native_diagnostics.insert(key, file.clone());
        }
        drop(state);
        self.emit(events::LANG_DIAGNOSTICS, &file);
    }
}
