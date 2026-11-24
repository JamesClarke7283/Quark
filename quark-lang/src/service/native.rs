// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! Quark's own analysers (`quark-analysis`), run off the async threads.

use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

use quark_analysis::{Options, ProjectIndex, Source};
use quark_protocol::{events, lang::FileDiagnostics};

use super::{Inner, Snapshot};
use crate::uri;

/// The `producer` of diagnostics that come from native analysis.
pub(crate) const NATIVE_PRODUCER: &str = "native";

impl Inner {
    /// Run `work` over the document on a blocking thread. `None` when the
    /// document's language has no native analyser.
    pub(crate) async fn native<T, F>(&self, doc: &Snapshot, work: F) -> Option<T>
    where
        T: Send + 'static,
        F: FnOnce(&Source<'_>, &ProjectIndex, &Options) -> T + Send + 'static,
    {
        if !quark_analysis::supports(doc.language) {
            return None;
        }
        let text = doc.text.to_string();
        let path = PathBuf::from(&doc.path);
        let root = doc.root.clone();
        let language = doc.language;
        let options = doc.options.clone();
        let index = self.index.clone();
        tokio::task::spawn_blocking(move || {
            let source = Source {
                path: &path,
                text: &text,
                language,
                root: root.as_deref(),
            };
            work(&source, &index, &options)
        })
        .await
        .ok()
    }

    /// Analyse the document at `path` once its edits pause, and publish
    /// what is found.
    pub(crate) fn schedule_native(self: &Arc<Self>, path: &str) {
        let Some(revision) = self
            .snapshot(path)
            .filter(|doc| quark_analysis::supports(doc.language))
            .map(|doc| doc.revision)
        else {
            return;
        };
        let inner = self.clone();
        let path = path.to_owned();
        self.runtime.spawn(async move {
            tokio::time::sleep(inner.debounce).await;
            // Only the task of the newest edit goes on.
            let Some(doc) = inner.snapshot(&path).filter(|doc| doc.revision == revision) else {
                return;
            };
            // Other documents' analyses see this one as it is in the editor.
            inner
                .index
                .set_overlay(Path::new(&path), Some(doc.text.to_arc_str()));
            let Some(diagnostics) = inner
                .native(&doc, |source, _, options| {
                    quark_analysis::diagnostics(source, options)
                })
                .await
            else {
                return;
            };
            let file = FileDiagnostics {
                path: path.clone(),
                producer: NATIVE_PRODUCER.into(),
                version: Some(doc.version),
                diagnostics,
            };
            {
                let mut state = inner.state.lock();
                let key = uri::path_key(&path);
                if !state
                    .docs
                    .get(&key)
                    .is_some_and(|current| current.revision == revision)
                {
                    return;
                }
                if file.diagnostics.is_empty() {
                    // Clean before and clean now: nothing to say.
                    if state.native_diagnostics.remove(&key).is_none() {
                        return;
                    }
                } else {
                    state.native_diagnostics.insert(key, file.clone());
                }
            }
            inner.emit(events::LANG_DIAGNOSTICS, &file);
        });
    }
}
