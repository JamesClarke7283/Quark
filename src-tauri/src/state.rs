// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! What the shell keeps between commands.

use std::{
    path::PathBuf,
    sync::{Arc, atomic::AtomicBool},
};

use parking_lot::{Mutex, RwLock};
use quark_core::{store::Store, workspace::Workspace};
use quark_protocol::{Error, Result, events::EventSink, settings::Settings};
use quark_term::Terminals;
use tauri::{AppHandle, Emitter};

/// Delivers backend events to the interface.
pub struct TauriSink(pub AppHandle);

impl EventSink for TauriSink {
    fn emit(&self, event: &str, payload: serde_json::Value) {
        if let Err(error) = self.0.emit(event, payload) {
            log::warn!("Could not deliver `{event}`: {error}");
        }
    }
}

pub struct AppState {
    pub events: Arc<dyn EventSink>,
    pub store: Store,
    /// The settings as last loaded or saved, for the backend's own use.
    pub settings: RwLock<Settings>,
    pub workspace: RwLock<Option<Arc<Workspace>>>,
    pub terminals: Terminals,
    /// Cancels the search in progress.
    pub search: Mutex<Arc<AtomicBool>>,
    /// A folder or file given on the command line.
    pub startup_path: Option<String>,
}

impl AppState {
    pub fn new(app: &AppHandle) -> Result<Self> {
        let events: Arc<dyn EventSink> = Arc::new(TauriSink(app.clone()));
        let store = Store::new()?;
        let settings = store.load_settings().settings;
        Ok(Self {
            terminals: Terminals::new(Arc::clone(&events)),
            events,
            store,
            settings: RwLock::new(settings),
            workspace: RwLock::new(None),
            search: Mutex::new(Arc::new(AtomicBool::new(false))),
            startup_path: startup_path(),
        })
    }

    /// The open folder.
    pub fn workspace(&self) -> Result<Arc<Workspace>> {
        self.workspace.read().clone().ok_or_else(|| Error::invalid("No folder is open."))
    }

    /// The root of the open folder.
    pub fn root(&self) -> Result<PathBuf> {
        Ok(self.workspace()?.root().to_path_buf())
    }

    /// The root of the open folder, if there is one.
    pub fn root_opt(&self) -> Option<PathBuf> {
        self.workspace.read().as_ref().map(|workspace| workspace.root().to_path_buf())
    }
}

/// The first command-line argument that names something that exists.
fn startup_path() -> Option<String> {
    std::env::args_os()
        .skip(1)
        .map(PathBuf::from)
        .find(|path| path.exists())
        .and_then(|path| std::fs::canonicalize(&path).ok())
        .map(|path| path.to_string_lossy().into_owned())
}
