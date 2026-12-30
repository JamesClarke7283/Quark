// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! The language service: the documents open in the editor, the language
//! servers that are told about them and Quark's own analysers.
//!
//! One lock guards the picture of the workspace (documents, settings and
//! which server fills which slot). Messages to servers are queued while it
//! is held, never awaited, which is what keeps every request in step with
//! the edits around it.

mod cargo;
mod features;
mod native;
mod project;
mod server;
#[cfg(test)]
mod tests;
mod words;

use std::{
    collections::{HashMap, HashSet},
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use parking_lot::Mutex;
use quark_analysis::{Options, ProjectIndex};
use quark_protocol::{
    Error, Language, Pos, Range, Result,
    events::{self, EventSink},
    lang::{DocChange, DocOpen, FileDiagnostics, ServerState, ServerStatus},
    settings::LangSettings,
};
use serde_json::Value;
use tokio::runtime::Handle;

use crate::{
    platform::{Platform, SystemPlatform},
    servers::{self, Resolution, Slot},
    text::{Text, normalize_newlines},
    uri,
};

use server::Server;

/// How long analysis waits after the last edit before it runs.
const NATIVE_DEBOUNCE: Duration = Duration::from_millis(150);

/// Everything language-related the IDE asks for: document mirror, language
/// servers, native analysis and the merge of their answers.
pub struct LangService {
    inner: Arc<Inner>,
}

/// The state shared by the service's methods and background tasks.
pub(crate) struct Inner {
    pub(crate) events: Arc<dyn EventSink>,
    pub(crate) runtime: Handle,
    pub(crate) platform: Arc<dyn Platform>,
    pub(crate) index: Arc<ProjectIndex>,
    pub(crate) state: Mutex<State>,
    pub(crate) tokens: Mutex<Tokens>,
    registry: cargo::Registry,
    /// Source of document revisions, server epochs and token numbers.
    counter: AtomicU64,
    pub(crate) debounce: Duration,
    /// The latest request to look through the project's files.
    sweep: AtomicU64,
}

/// The picture of the workspace.
pub(crate) struct State {
    pub(crate) root: Option<PathBuf>,
    pub(crate) settings: LangSettings,
    /// Open documents by path key.
    pub(crate) docs: HashMap<String, Doc>,
    pub(crate) slots: [SlotState; Slot::COUNT],
    /// What native analysis last said about each open document, and about
    /// the project's other files that were linted, by path key.
    pub(crate) native_diagnostics: HashMap<String, FileDiagnostics>,
    /// What each server last said about each file, by slot and path key.
    pub(crate) server_diagnostics: HashMap<(usize, String), FileDiagnostics>,
    /// Files the servers have been told exist, to tell creations from
    /// changes when the watcher reports a path.
    pub(crate) known_files: HashSet<String>,
    /// The files of the project that were linted without being open, by
    /// path key, and which version of each.
    pub(crate) linted: HashMap<String, project::Linted>,
    /// Changes whenever the workspace does; lets late work notice.
    pub(crate) generation: u64,
}

/// One open document as the editor has it.
pub(crate) struct Doc {
    pub(crate) path: String,
    /// The document's `file:` URI; `None` for paths that have none.
    pub(crate) uri: Option<String>,
    pub(crate) language: Language,
    pub(crate) version: i32,
    pub(crate) text: Text,
    /// Changes with every edit; lets slow work notice it is out of date.
    pub(crate) revision: u64,
    /// The text as it was last saved (or opened), which is what findings
    /// about the file on disk refer to.
    pub(crate) saved: Text,
    /// The edits made since then: for each, what was replaced and where
    /// the new text ends. Findings about the file on disk are carried
    /// through them to where their text is now. `None` once there were too
    /// many to keep.
    pub(crate) unsaved: Option<Vec<(Range, Pos)>>,
}

/// How many edits since the last save are remembered. A longer stretch of
/// typing without saving leaves findings about the saved file where they
/// were reported.
const MAX_UNSAVED_EDITS: usize = 50_000;

impl Doc {
    // Opening a manifest also starts workspace checks. The TOML itself
    // stays with native analysis, outside the server's Rust document set.
    fn slot(&self) -> Option<Slot> {
        if cargo::manifest(&self.path) {
            Some(Slot::Rust)
        } else {
            Slot::for_language(self.language)
        }
    }

    /// Where a range in the saved file is in the document as it is now;
    /// `None` when what it covered has been edited away.
    pub(crate) fn since_save(&self, range: Range) -> Option<Range> {
        let Some(edits) = &self.unsaved else {
            return Some(range);
        };
        edits.iter().try_fold(range, |range, (replaced, new_end)| {
            range.after_replacing(*replaced, *new_end)
        })
    }
}

/// One slot for an external server.
#[derive(Default)]
pub(crate) struct SlotState {
    /// What looking for the slot's server came to; `None` before the first
    /// look.
    pub(crate) resolution: Option<Resolution>,
    pub(crate) server: Option<Arc<Server>>,
    /// True from the decision to start a server until it is in `server`.
    pub(crate) launching: bool,
    pub(crate) state: Option<ServerState>,
    pub(crate) message: Option<String>,
    pub(crate) progress: Option<f32>,
    /// Restarts after crashes since the server last ran for a while.
    pub(crate) restarts: u32,
    pub(crate) started_at: Option<Instant>,
}

/// A document frozen at the moment a request was made.
#[derive(Clone)]
pub(crate) struct Snapshot {
    pub(crate) path: String,
    pub(crate) uri: Option<String>,
    pub(crate) language: Language,
    pub(crate) version: i32,
    pub(crate) text: Text,
    pub(crate) revision: u64,
    pub(crate) root: Option<PathBuf>,
    pub(crate) options: Options,
}

/// What servers gave out that the interface may hand back later.
#[derive(Default)]
pub(crate) struct Tokens {
    /// The raw items of the latest completion list, for
    /// `completionItem/resolve`.
    pub(crate) completions: HashMap<u64, Stored>,
    /// Raw code actions and commands, for [`LangService::run_code_action`].
    pub(crate) actions: HashMap<u64, Stored>,
}

/// A raw value from a server, with enough to find that server again.
pub(crate) struct Stored {
    pub(crate) slot: Slot,
    pub(crate) epoch: u64,
    /// The document the value was computed for.
    pub(crate) path: String,
    pub(crate) raw: Value,
}

impl State {
    /// The running server that is told about documents in `language`.
    pub(crate) fn ready_server(&self, language: Language) -> Option<&Arc<Server>> {
        let slot = Slot::for_language(language)?;
        self.slots[slot.index()]
            .server
            .as_ref()
            .filter(|server| server.is_ready())
    }

    fn options(&self) -> Options {
        Options {
            ruff_select: self.settings.ruff_select.clone(),
            suggestions: self.settings.python_suggestions,
            complete_calls: self.settings.complete_calls,
        }
    }

    fn snapshot(&self, doc: &Doc) -> Snapshot {
        Snapshot {
            path: doc.path.clone(),
            uri: doc.uri.clone(),
            language: doc.language,
            version: doc.version,
            text: doc.text.clone(),
            revision: doc.revision,
            root: self.root.clone(),
            options: self.options(),
        }
    }

    /// The status row of `slot`.
    pub(crate) fn status(&self, slot: Slot) -> ServerStatus {
        let entry = &self.slots[slot.index()];
        let languages = slot.languages().to_vec();
        let base = |name: &str, state: ServerState, message: Option<String>| ServerStatus {
            id: slot.id().into(),
            name: name.to_owned(),
            languages: languages.clone(),
            state,
            message,
            progress: None,
            command: None,
            install: None,
            native: false,
        };
        match &entry.resolution {
            None => base(slot.description(), ServerState::Stopped, None),
            Some(Resolution::Missing {
                name,
                hint,
                install,
            }) => ServerStatus {
                install: install.clone(),
                ..base(name, ServerState::Missing, Some(hint.clone()))
            },
            Some(Resolution::Off { name }) => base(
                name,
                ServerState::Stopped,
                Some("Turned off in Settings.".into()),
            ),
            Some(Resolution::Found(spec)) => {
                let mut command = vec![spec.program.to_string_lossy().into_owned()];
                command.extend(spec.args.iter().cloned());
                ServerStatus {
                    state: entry.state.unwrap_or(ServerState::Stopped),
                    message: entry.message.clone(),
                    progress: entry.progress,
                    command: Some(display_command(&command)),
                    ..base(&spec.name, ServerState::Stopped, None)
                }
            }
        }
    }
}

/// A command line for showing to the user.
fn display_command(parts: &[String]) -> String {
    parts
        .iter()
        .map(|part| {
            if part.is_empty() || part.contains(char::is_whitespace) {
                format!("\"{part}\"")
            } else {
                part.clone()
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// The Python interpreter the settings name, if they name one.
fn chosen_python(settings: &LangSettings) -> Option<PathBuf> {
    let configured = settings.python.trim();
    (!configured.is_empty()).then(|| PathBuf::from(configured))
}

/// The status rows of the analysers that are part of Quark.
fn native_statuses() -> Vec<ServerStatus> {
    let row = |id: &str, name: &str, languages: &[Language]| ServerStatus {
        id: id.into(),
        name: name.into(),
        languages: languages.to_vec(),
        state: ServerState::Ready,
        message: None,
        progress: None,
        command: None,
        install: None,
        native: true,
    };
    vec![
        row("native-python", "Ruff (built in)", &[Language::Python]),
        row(
            "native-javascript",
            "Oxc (built in)",
            &[
                Language::JavaScript,
                Language::TypeScript,
                Language::Jsx,
                Language::Tsx,
            ],
        ),
        row(
            "native-data",
            "JSON, TOML and YAML (built in)",
            &[Language::Json, Language::Toml, Language::Yaml],
        ),
    ]
}

impl Inner {
    /// A number no other call has returned.
    pub(crate) fn next(&self) -> u64 {
        self.counter.fetch_add(1, Ordering::Relaxed) + 1
    }

    pub(crate) fn emit<T: serde::Serialize>(&self, event: &str, payload: &T) {
        match serde_json::to_value(payload) {
            Ok(value) => self.events.emit(event, value),
            Err(error) => log::error!("could not serialise the payload of {event}: {error}"),
        }
    }

    /// Tell the interface what `slot` is doing now.
    pub(crate) fn emit_status(&self, slot: Slot) {
        let status = self.state.lock().status(slot);
        self.emit(events::LANG_STATUS, &status);
    }

    /// The document at `path`, frozen.
    pub(crate) fn snapshot(&self, path: &str) -> Option<Snapshot> {
        let state = self.state.lock();
        let doc = state.docs.get(&uri::path_key(path))?;
        Some(state.snapshot(doc))
    }

    /// Look for the servers of every slot that has not been looked for.
    async fn resolve(self: &Arc<Self>) {
        let (root, settings, generation) = {
            let state = self.state.lock();
            if state.slots.iter().all(|slot| slot.resolution.is_some()) {
                return;
            }
            (state.root.clone(), state.settings.clone(), state.generation)
        };
        let platform = self.platform.clone();
        let found = tokio::task::spawn_blocking(move || {
            servers::discover(platform.as_ref(), root.as_deref(), &settings)
        })
        .await;
        let Ok(found) = found else {
            log::error!("looking for language servers failed");
            return;
        };
        let mut changed = Vec::new();
        {
            let mut state = self.state.lock();
            if state.generation != generation {
                return;
            }
            for (slot, resolution) in Slot::ALL.into_iter().zip(found) {
                let entry = &mut state.slots[slot.index()];
                if entry.resolution.is_none() {
                    entry.resolution = Some(resolution);
                    changed.push(slot);
                }
            }
        }
        for slot in changed {
            self.emit_status(slot);
        }
    }

    /// Whether a document of one of `slot`'s languages is open.
    fn has_documents(state: &State, slot: Slot) -> bool {
        state.docs.values().any(|doc| doc.slot() == Some(slot))
    }

    /// Forget every diagnostic and tell the interface the files are clean.
    fn clear_diagnostics(&self) {
        let cleared: Vec<FileDiagnostics> = {
            let mut state = self.state.lock();
            let native = std::mem::take(&mut state.native_diagnostics);
            let server = std::mem::take(&mut state.server_diagnostics);
            state.linted.clear();
            native
                .into_values()
                .chain(server.into_values())
                .map(|file| FileDiagnostics {
                    diagnostics: Vec::new(),
                    version: None,
                    ..file
                })
                .collect()
        };
        for file in cleared {
            self.emit(events::LANG_DIAGNOSTICS, &file);
        }
    }
}

impl LangService {
    /// Create the service. `runtime` is the Tokio runtime its background
    /// tasks run on; `events` receives diagnostics, status and edits.
    pub fn new(events: Arc<dyn EventSink>, runtime: Handle) -> Arc<LangService> {
        Self::with_platform(events, runtime, Arc::new(SystemPlatform), NATIVE_DEBOUNCE)
    }

    pub(crate) fn with_platform(
        events: Arc<dyn EventSink>,
        runtime: Handle,
        platform: Arc<dyn Platform>,
        debounce: Duration,
    ) -> Arc<LangService> {
        Arc::new(LangService {
            inner: Arc::new(Inner {
                events,
                runtime,
                platform,
                index: Arc::new(ProjectIndex::new()),
                state: Mutex::new(State {
                    root: None,
                    settings: LangSettings::default(),
                    docs: HashMap::new(),
                    slots: Default::default(),
                    native_diagnostics: HashMap::new(),
                    server_diagnostics: HashMap::new(),
                    known_files: HashSet::new(),
                    linted: HashMap::new(),
                    generation: 0,
                }),
                tokens: Mutex::new(Tokens::default()),
                registry: cargo::Registry::default(),
                counter: AtomicU64::new(0),
                debounce,
                sweep: AtomicU64::new(0),
            }),
        })
    }

    /// Open or switch the workspace (`None` closes it). The servers of the
    /// previous root are stopped; servers start when the first document of
    /// one of their languages is open.
    pub async fn set_workspace(&self, root: Option<PathBuf>, settings: LangSettings) {
        let inner = &self.inner;
        // From here on a server that is still starting knows it is stale.
        inner.state.lock().generation += 1;
        inner.stop_all().await;
        inner.clear_diagnostics();
        let closed_paths: Vec<String> = {
            let mut state = inner.state.lock();
            state.root = root.clone();
            inner.index.set_python(chosen_python(&settings));
            state.settings = settings;
            state.known_files.clear();
            let paths = state.docs.drain().map(|(_, doc)| doc.path).collect();
            for slot in &mut state.slots {
                *slot = SlotState::default();
            }
            paths
        };
        for path in closed_paths {
            inner.index.set_overlay(std::path::Path::new(&path), None);
        }
        *inner.tokens.lock() = Tokens::default();
        inner.index.set_root(root);
        inner.resolve().await;
        self.start_wanted();
        self.reanalyse_all();
        inner.schedule_sweep();
    }

    /// Apply changed settings. Servers whose command changed are restarted;
    /// the others are told about their new configuration.
    pub async fn update_settings(&self, settings: LangSettings) {
        let inner = &self.inner;
        let (root, generation) = {
            let mut state = inner.state.lock();
            if state.settings == settings {
                return;
            }
            state.settings = settings.clone();
            inner.index.set_python(chosen_python(&settings));
            (state.root.clone(), state.generation)
        };
        let platform = inner.platform.clone();
        let found = tokio::task::spawn_blocking(move || {
            servers::discover(platform.as_ref(), root.as_deref(), &settings)
        })
        .await;
        let Ok(found) = found else {
            return;
        };
        let mut stop = Vec::new();
        let mut changed = Vec::new();
        {
            let mut state = inner.state.lock();
            if state.generation != generation {
                return;
            }
            for (slot, resolution) in Slot::ALL.into_iter().zip(found) {
                let entry = &mut state.slots[slot.index()];
                if entry.resolution.as_ref() == Some(&resolution) {
                    continue;
                }
                let same_process = match (&entry.resolution, &resolution) {
                    (Some(Resolution::Found(old)), Resolution::Found(new)) => old.same_process(new),
                    _ => false,
                };
                match (&entry.server, &resolution) {
                    (Some(server), Resolution::Found(spec)) if same_process => {
                        server.configure(spec);
                    }
                    (Some(server), _) => {
                        stop.push(server.clone());
                        entry.restarts = 0;
                    }
                    _ => {}
                }
                entry.resolution = Some(resolution);
                changed.push(slot);
            }
        }
        for server in stop {
            inner.stop_server(&server).await;
        }
        for slot in changed {
            inner.emit_status(slot);
        }
        self.start_wanted();
        self.reanalyse_all();
        // What was found under the old settings no longer counts.
        inner.state.lock().linted.clear();
        inner.schedule_sweep();
    }

    /// Start the server of every slot that has a document open.
    fn start_wanted(&self) {
        for slot in Slot::ALL {
            let wanted = Inner::has_documents(&self.inner.state.lock(), slot);
            if wanted {
                self.inner.ensure_server(slot);
            }
        }
    }

    /// Run native analysis again for every open document.
    fn reanalyse_all(&self) {
        let paths: Vec<String> = {
            let state = self.inner.state.lock();
            state.docs.values().map(|doc| doc.path.clone()).collect()
        };
        for path in paths {
            self.inner.schedule_native(&path);
        }
    }

    /// The editor opened a document.
    pub async fn did_open(&self, doc: DocOpen) -> Result<()> {
        let inner = &self.inner;
        let key = uri::path_key(&doc.path);
        let slot;
        {
            let mut state = inner.state.lock();
            // Opened twice: the servers see the old copy close first.
            if let Some(old) = state.docs.remove(&key)
                && let (Some(uri), Some(server)) = (&old.uri, state.ready_server(old.language))
            {
                server.close(uri);
            }
            let text = Text::new(&normalize_newlines(doc.text));
            let document = Doc {
                uri: uri::path_to_uri(&doc.path),
                path: doc.path.clone(),
                language: doc.language,
                version: doc.version,
                saved: text.clone(),
                text,
                revision: inner.next(),
                unsaved: Some(Vec::new()),
            };
            if let Some(server) = state.ready_server(document.language) {
                server.open(&document);
            }
            slot = document.slot();
            // From here on the editor's text is what is linted.
            state.linted.remove(&key);
            state.docs.insert(key, document);
        }
        if let Some(slot) = slot {
            inner.ensure_server(slot);
        }
        inner.schedule_native(&doc.path);
        Ok(())
    }

    /// The editor changed a document. `changes` apply one after another,
    /// each range referring to the text the previous change left; `version`
    /// is the document's version afterwards.
    pub async fn did_change(
        &self,
        path: &str,
        version: i32,
        changes: Vec<DocChange>,
    ) -> Result<()> {
        let changes: Vec<DocChange> = changes
            .into_iter()
            .map(|change| DocChange {
                range: change.range,
                text: normalize_newlines(change.text),
            })
            .collect();
        self.inner.apply_changes(path, Some(version), &changes)?;
        self.inner.schedule_native(path);
        Ok(())
    }

    /// The document was saved. `text`, when given, is the saved content and
    /// replaces the mirror should the two ever have drifted apart.
    pub async fn did_save(&self, path: &str, text: Option<String>) -> Result<()> {
        let inner = &self.inner;
        if let Some(saved) = text.map(normalize_newlines) {
            let drifted = {
                let state = inner.state.lock();
                state
                    .docs
                    .get(&uri::path_key(path))
                    .map(|doc| (!doc.text.is(&saved)).then(|| doc.text.end()))
            };
            match drifted {
                None => return Ok(()),
                Some(Some(end)) => {
                    log::warn!("the mirror of {path} had drifted from the editor; resynchronised");
                    let whole = DocChange {
                        range: Range::new(Pos::new(0, 0), end),
                        text: saved,
                    };
                    inner.apply_changes(path, None, &[whole])?;
                }
                Some(None) => {}
            }
        }
        {
            let mut state = inner.state.lock();
            // What is on disk is what the document holds: nothing unsaved.
            if let Some(doc) = state.docs.get_mut(&uri::path_key(path)) {
                doc.saved = doc.text.clone();
                doc.unsaved = Some(Vec::new());
            }
            if let Some(doc) = state.docs.get(&uri::path_key(path))
                && let (Some(uri), Some(server)) = (&doc.uri, state.ready_server(doc.language))
            {
                server.save(uri, &doc.text);
            } else if cargo::manifest(path)
                && let Some(server) = state.ready_server(Language::Rust)
            {
                server.check_workspace();
            }
        }
        // Other open documents may import what was just saved.
        self.inner.index.invalidate(std::path::Path::new(path));
        self.reanalyse_all();
        self.inner.sweep_after(&[path.to_owned()]);
        Ok(())
    }

    /// The editor closed a document.
    pub async fn did_close(&self, path: &str) -> Result<()> {
        let inner = &self.inner;
        let key = uri::path_key(path);
        let cleared = {
            let mut state = inner.state.lock();
            let Some(doc) = state.docs.remove(&key) else {
                return Ok(());
            };
            if let (Some(uri), Some(server)) = (&doc.uri, state.ready_server(doc.language)) {
                server.close(uri);
            }
            state.native_diagnostics.remove(&key)
        };
        inner.index.set_overlay(std::path::Path::new(path), None);
        if let Some(file) = cleared {
            inner.emit(
                events::LANG_DIAGNOSTICS,
                &FileDiagnostics {
                    diagnostics: Vec::new(),
                    version: None,
                    ..file
                },
            );
        }
        // The file on disk is still part of the project.
        inner.sweep_after(&[path.to_owned()]);
        Ok(())
    }

    /// Files changed on disk outside the editor.
    pub async fn files_changed(&self, paths: Vec<String>) {
        let inner = &self.inner;
        if paths.is_empty() {
            return;
        }
        for path in &paths {
            inner.index.invalidate(std::path::Path::new(path));
        }
        let exists: Vec<(String, bool)> = {
            let paths = paths.clone();
            tokio::task::spawn_blocking(move || {
                paths
                    .into_iter()
                    .map(|path| {
                        let exists = std::path::Path::new(&path).exists();
                        (path, exists)
                    })
                    .collect()
            })
            .await
            .unwrap_or_default()
        };
        {
            let mut state = inner.state.lock();
            // 1 created, 2 changed, 3 deleted.
            let events: Vec<(String, u8)> = exists
                .into_iter()
                .map(|(path, exists)| {
                    let key = uri::path_key(&path);
                    let kind = match (exists, state.known_files.contains(&key)) {
                        (true, true) => 2,
                        (true, false) => {
                            state.known_files.insert(key);
                            1
                        }
                        (false, _) => {
                            state.known_files.remove(&key);
                            3
                        }
                    };
                    (path, kind)
                })
                .collect();
            for slot in &state.slots {
                if let Some(server) = slot.server.as_ref().filter(|server| server.is_ready()) {
                    server.files_changed(&events);
                }
            }
        }
        self.reanalyse_all();
        inner.sweep_after(&paths);
    }

    /// Every external server slot (found, missing or switched off) and the
    /// analysers that are part of Quark.
    pub fn servers(&self) -> Vec<ServerStatus> {
        let state = self.inner.state.lock();
        let mut rows: Vec<ServerStatus> = Slot::ALL
            .into_iter()
            .map(|slot| state.status(slot))
            .collect();
        rows.extend(native_statuses());
        rows
    }

    /// Stop the server with the given status `id` and start it again. Looks
    /// for the program anew, so a server installed since is found.
    pub async fn restart_server(&self, id: &str) -> Result<()> {
        let inner = &self.inner;
        if native_statuses().iter().any(|status| status.id == id) {
            return Ok(());
        }
        let Some(slot) = Slot::from_id(id) else {
            return Err(Error::not_found(format!(
                "There is no language server called `{id}`."
            )));
        };
        let server = {
            let mut state = inner.state.lock();
            let entry = &mut state.slots[slot.index()];
            entry.restarts = 0;
            entry.resolution = None;
            entry.server.clone()
        };
        if let Some(server) = server {
            inner.stop_server(&server).await;
        }
        inner.resolve().await;
        inner.emit_status(slot);
        inner.ensure_server(slot);
        Ok(())
    }

    /// The current text of an open document.
    pub fn document_text(&self, path: &str) -> Option<String> {
        let state = self.inner.state.lock();
        state
            .docs
            .get(&uri::path_key(path))
            .map(|doc| doc.text.to_string())
    }

    /// Every known diagnostic, one entry per file and producer; only those
    /// of `path` when it is given.
    pub fn diagnostics(&self, path: Option<&str>) -> Vec<FileDiagnostics> {
        let state = self.inner.state.lock();
        let key = path.map(uri::path_key);
        let wanted = |candidate: &str| key.as_deref().is_none_or(|key| key == candidate);
        let mut out: Vec<FileDiagnostics> = state
            .native_diagnostics
            .iter()
            .filter(|(key, _)| wanted(key))
            .map(|(_, file)| file.clone())
            .chain(
                state
                    .server_diagnostics
                    .iter()
                    .filter(|((_, key), _)| wanted(key))
                    .map(|(_, file)| file.clone()),
            )
            .filter(|file| !file.diagnostics.is_empty())
            .collect();
        out.sort_by(|a, b| (&a.path, &a.producer).cmp(&(&b.path, &b.producer)));
        out
    }

    /// Stop every server: a polite `shutdown` and `exit` first, then by
    /// force if one does not go.
    pub async fn shutdown(&self) {
        self.inner.stop_all().await;
    }
}

impl Inner {
    /// Apply `changes` to the mirror of `path` and tell its server.
    fn apply_changes(&self, path: &str, version: Option<i32>, changes: &[DocChange]) -> Result<()> {
        let mut state = self.state.lock();
        let state = &mut *state;
        let Some(doc) = state.docs.get_mut(&uri::path_key(path)) else {
            return Err(Error::not_found(format!(
                "{path} is not open, so its changes cannot be followed."
            )));
        };
        let before = doc.text.clone();
        for change in changes {
            doc.text.replace(change.range, &change.text);
            if let Some(edits) = &mut doc.unsaved {
                edits.push((
                    change.range,
                    quark_protocol::end_of(change.range.start, &change.text),
                ));
            }
        }
        if doc
            .unsaved
            .as_ref()
            .is_some_and(|edits| edits.len() > MAX_UNSAVED_EDITS)
        {
            doc.unsaved = None;
        }
        if let Some(version) = version {
            doc.version = version;
        } else {
            doc.version = doc.version.wrapping_add(1);
        }
        doc.revision = self.next();
        let slot = Slot::for_language(doc.language);
        let server = slot
            .and_then(|slot| state.slots[slot.index()].server.as_ref())
            .filter(|server| server.is_ready());
        if let (Some(uri), Some(server)) = (&doc.uri, server) {
            server.change(uri, doc.version, &before, changes, &doc.text);
        }
        Ok(())
    }
}
