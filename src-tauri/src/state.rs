// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! What the shell keeps between commands.

use std::{
    path::PathBuf,
    sync::{Arc, OnceLock, atomic::AtomicBool},
};

use parking_lot::{Mutex, RwLock};
use quark_ai::{AiPaths, AiService};
use quark_core::{store::Store, workspace::Workspace};
use quark_debug::DebugService;
use quark_lang::LangService;
use quark_protocol::{
    Error, Result,
    events::{self, EventSink},
    fs::FsChanged,
    settings::Settings,
    testing::TestNode,
};
use quark_run::{RunContext, Tasks, TestRunner};
use quark_term::Terminals;
use tauri::{AppHandle, Emitter, Manager};

use crate::{browser::Browser, host::Host};

/// Delivers backend events to the webview. File changes are also passed to
/// the language service, which tells the language servers.
pub struct TauriSink {
    app: AppHandle,
    lang: OnceLock<Arc<LangService>>,
    /// The assistant hears of changed files too: one of them may be a file
    /// that configures its MCP servers.
    ai: OnceLock<Arc<AiService>>,
}

impl EventSink for TauriSink {
    fn emit(&self, event: &str, payload: serde_json::Value) {
        if event == events::FS_CHANGED
            && let Some(lang) = self.lang.get()
            && let Ok(changed) = serde_json::from_value::<FsChanged>(payload.clone())
        {
            // Not on this thread: it may be a folder's watcher, which is
            // waited for when the folder is replaced, and the assistant
            // asks which folder is open.
            if let Some(ai) = self.ai.get() {
                let ai = Arc::clone(ai);
                let paths = changed.paths.clone();
                tauri::async_runtime::spawn_blocking(move || ai.files_changed(&paths));
            }
            let lang = Arc::clone(lang);
            tauri::async_runtime::spawn(async move { lang.files_changed(changed.paths).await });
        }
        if let Err(error) = self.app.emit(event, payload) {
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
    /// Language intelligence: documents, language servers, native analysis.
    pub lang: Arc<LangService>,
    pub debug: Arc<DebugService>,
    /// The assistant: providers, conversations and the agent loop.
    pub ai: Arc<AiService>,
    /// The embedded browser pane.
    pub browser: Browser,
    /// Build and run tasks, each in a terminal of its own.
    pub tasks: Tasks,
    pub tests: TestRunner,
    /// The test tree as last discovered; runs resolve their ids against it.
    pub test_tree: Mutex<Vec<TestNode>>,
    /// The interface has documents with unsaved changes: closing the window
    /// asks about them first.
    pub unsaved: AtomicBool,
    /// When the window was last asked to close and was not, so that asking
    /// again at once closes it whatever the interface is doing.
    pub close_asked: Mutex<Option<std::time::Instant>>,
}

impl AppState {
    pub fn new(app: &AppHandle) -> Result<Self> {
        let sink = Arc::new(TauriSink {
            app: app.clone(),
            lang: OnceLock::new(),
            ai: OnceLock::new(),
        });
        let events: Arc<dyn EventSink> = sink.clone();
        let store = Store::new()?;
        let settings = store.load_settings().settings;
        let runtime = tauri::async_runtime::handle().inner().clone();
        let lang = LangService::new(Arc::clone(&events), runtime.clone());
        let debug = DebugService::new(Arc::clone(&events), runtime.clone());
        let ai = AiService::new(
            AiPaths {
                config_dir: store.config_dir().join("assistant"),
                data_dir: store.data_dir().join("assistant"),
                // `mcp.json` and `skills/` sit beside `settings.json`, where
                // the user finds and edits them.
                user_dir: store.config_dir().to_path_buf(),
                home_dir: app.path().home_dir().ok(),
            },
            Arc::clone(&events),
            Arc::new(Host(app.clone())),
            runtime,
        );
        ai.set_instructions(settings.ai.instructions.clone());
        ai.set_co_author(settings.git.co_author_template());
        // The sink was created just above; nothing else can have set these.
        let _ = sink.lang.set(Arc::clone(&lang));
        let _ = sink.ai.set(Arc::clone(&ai));
        let terminals = Terminals::new(Arc::clone(&events));
        Ok(Self {
            tasks: Tasks::new(terminals.clone(), Arc::clone(&events)),
            tests: TestRunner::new(Arc::clone(&events)),
            test_tree: Mutex::new(Vec::new()),
            unsaved: AtomicBool::new(false),
            close_asked: Mutex::new(None),
            lang,
            debug,
            ai,
            browser: Browser::default(),
            terminals,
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
        self.workspace
            .read()
            .clone()
            .ok_or_else(|| Error::invalid("No folder is open."))
    }

    /// The root of the open folder.
    pub fn root(&self) -> Result<PathBuf> {
        Ok(self.workspace()?.root().to_path_buf())
    }

    /// The root of the open folder, if there is one.
    pub fn root_opt(&self) -> Option<PathBuf> {
        self.workspace
            .read()
            .as_ref()
            .map(|workspace| workspace.root().to_path_buf())
    }

    /// What run and test detection needs to know about the workspace.
    pub fn run_context(&self, active_file: Option<String>) -> Result<RunContext> {
        Ok(RunContext::new(
            self.root()?,
            active_file.map(PathBuf::from),
            self.settings.read().lang.clone(),
        ))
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
