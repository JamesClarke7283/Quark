// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! One running language server: starting it, keeping it in step with the
//! documents, answering what it asks and noticing when it dies.

use std::{
    collections::{HashMap, HashSet},
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use globset::{GlobBuilder, GlobMatcher};
use parking_lot::Mutex;
use quark_protocol::{
    events,
    lang::{ApplyEdit, DocChange, FileDiagnostics, ServerState},
};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufReadExt, AsyncRead, BufReader},
    sync::{Notify, mpsc, oneshot, watch},
    time::timeout,
};

use super::{Doc, Inner};
use crate::{
    encoding::PositionEncoding,
    lsp::{
        caps::{self, ServerCaps, SyncKind},
        connection::{Connection, Inbound, RequestError},
        convert::{self, Texts, lsp_range},
        rpc::{self, RpcError},
        wire,
    },
    platform::{LaunchCommand, Launched, ServerProcess},
    servers::{self, Resolution, ServerKind, ServerSpec, Slot},
    text::Text,
    uri,
};

const INITIALIZE_TIMEOUT: Duration = Duration::from_secs(60);
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(3);
/// How long a server gets to exit by itself after `exit`.
const EXIT_GRACE: Duration = Duration::from_secs(2);
/// Restarts after crashes before a server is left for dead.
const MAX_RESTARTS: u32 = 3;
/// A server that ran this long before crashing gets its restarts back.
const STABLE_AFTER: Duration = Duration::from_secs(60);
/// Files read from disk to convert the positions in one answer.
const MAX_READ_FILES: usize = 200;
const MAX_READ_BYTES: u64 = 4 * 1024 * 1024;

/// Where a server is in its life.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Phase {
    /// Started; the `initialize` handshake is not over.
    Starting,
    Ready,
    Dead,
}

/// A started language server.
pub(crate) struct Server {
    pub(crate) slot: Slot,
    /// Unique among all servers the service ever started.
    pub(crate) epoch: u64,
    pub(crate) spec: Arc<ServerSpec>,
    /// The settings tree `workspace/configuration` is answered from.
    settings: Mutex<Value>,
    pub(crate) connection: Arc<Connection>,
    pub(crate) shared: Mutex<Shared>,
    phase: watch::Sender<Phase>,
    /// Set when Quark itself is ending the server.
    stopping: AtomicBool,
    /// Wakes the supervisor to end the process.
    halt: Notify,
}

/// What changes while a server runs.
#[derive(Default)]
pub(crate) struct Shared {
    pub(crate) caps: ServerCaps,
    /// URIs of the documents the server has been told about.
    pub(crate) open: HashSet<String>,
    /// The diagnostics last published per URI, as the server sent them:
    /// code action requests hand them back verbatim.
    pub(crate) raw_diagnostics: HashMap<String, Vec<Value>>,
    /// Work in progress, oldest first.
    progress: Vec<Progress>,
    /// rust-analyzer's own word on whether it has settled.
    quiescent: Option<bool>,
    /// What rust-analyzer says is wrong with it, if anything.
    health: Option<String>,
    watchers: Vec<(String, Vec<FileWatcher>)>,
    /// While a command executes: the edits the server asked to be applied.
    pub(crate) collecting: Option<Vec<wire::Change>>,
    /// The newest request of each kind per document; replacing an entry
    /// ends the request that put it there.
    latest: HashMap<(String, &'static str), (u64, oneshot::Sender<()>)>,
    /// Why the server is being given up on, when Quark decided so.
    failure: Option<String>,
}

struct Progress {
    token: String,
    title: String,
    message: Option<String>,
    percentage: Option<f64>,
}

/// One compiled watcher of a `workspace/didChangeWatchedFiles` registration.
struct FileWatcher {
    /// The directory the pattern is relative to, with `/` separators.
    base: Option<String>,
    matcher: GlobMatcher,
    /// Bit set: 1 create, 2 change, 4 delete.
    kinds: u8,
}

impl FileWatcher {
    fn new(watcher: &wire::Watcher) -> Option<Self> {
        let glob = GlobBuilder::new(&watcher.pattern.replace('\\', "/"))
            .literal_separator(true)
            .case_insensitive(cfg!(windows))
            .build()
            .ok()?;
        Some(Self {
            base: watcher
                .base_uri
                .as_deref()
                .and_then(uri::uri_to_path)
                .map(|base| base.replace('\\', "/").trim_end_matches('/').to_owned()),
            matcher: glob.compile_matcher(),
            kinds: watcher.kinds,
        })
    }

    /// Whether the event `kind` (1 created, 2 changed, 3 deleted) of `path`
    /// (with `/` separators) is one the server asked to hear about.
    fn matches(&self, path: &str, kind: u8) -> bool {
        let bit = match kind {
            1 => 1,
            2 => 2,
            _ => 4,
        };
        if self.kinds & bit == 0 {
            return false;
        }
        match &self.base {
            Some(base) => path
                .strip_prefix(base.as_str())
                .and_then(|rest| rest.strip_prefix('/'))
                .is_some_and(|rest| self.matcher.is_match(rest)),
            None => self.matcher.is_match(path),
        }
    }
}

/// Removes a request's entry from the "latest" table when it is over.
struct LatestGuard<'a> {
    server: &'a Server,
    key: (String, &'static str),
    serial: u64,
}

impl Drop for LatestGuard<'_> {
    fn drop(&mut self) {
        let mut shared = self.server.shared.lock();
        if shared
            .latest
            .get(&self.key)
            .is_some_and(|(serial, _)| *serial == self.serial)
        {
            shared.latest.remove(&self.key);
        }
    }
}

impl Server {
    pub(crate) fn is_ready(&self) -> bool {
        *self.phase.borrow() == Phase::Ready
    }

    /// Wait until the handshake is over; true when the server is ready.
    pub(crate) async fn wait_ready(&self, limit: Duration) -> bool {
        let mut phase = self.phase.subscribe();
        match timeout(limit, phase.wait_for(|phase| *phase != Phase::Starting)).await {
            Ok(Ok(phase)) => *phase == Phase::Ready,
            _ => false,
        }
    }

    async fn wait_dead(&self, limit: Duration) {
        let mut phase = self.phase.subscribe();
        let _ = timeout(limit, phase.wait_for(|phase| *phase == Phase::Dead)).await;
    }

    pub(crate) fn encoding(&self) -> PositionEncoding {
        self.shared.lock().caps.encoding
    }

    pub(crate) fn caps(&self) -> ServerCaps {
        self.shared.lock().caps.clone()
    }

    /// Give the server up with `reason`, which the interface shows.
    fn fail(&self, reason: String) {
        self.shared.lock().failure.get_or_insert(reason);
        self.halt.notify_one();
    }

    /// Tell the server that `doc` is open.
    pub(crate) fn open(&self, doc: &Doc) {
        let Some(uri) = &doc.uri else {
            return;
        };
        let mut shared = self.shared.lock();
        if !shared.open.insert(uri.clone()) || !shared.caps.open_close {
            return;
        }
        self.connection.notify(
            "textDocument/didOpen",
            json!({
                "textDocument": {
                    "uri": uri,
                    "languageId": doc.language.lsp_id(),
                    "version": doc.version,
                    "text": doc.text.to_string(),
                }
            }),
        );
    }

    /// Tell the server about `changes`, which turned `before` into `after`.
    pub(crate) fn change(
        &self,
        uri: &str,
        version: i32,
        before: &Text,
        changes: &[DocChange],
        after: &Text,
    ) {
        let shared = self.shared.lock();
        if !shared.open.contains(uri) {
            return;
        }
        let content: Vec<Value> = match shared.caps.change {
            SyncKind::None => return,
            SyncKind::Full => vec![json!({ "text": after.to_string() })],
            SyncKind::Incremental => {
                // Each range refers to the text the change before it left.
                let mut text = before.clone();
                changes
                    .iter()
                    .map(|change| {
                        let range = lsp_range(&text, shared.caps.encoding, change.range);
                        text.replace(change.range, &change.text);
                        json!({ "range": range, "text": change.text })
                    })
                    .collect()
            }
        };
        self.connection.notify(
            "textDocument/didChange",
            json!({
                "textDocument": { "uri": uri, "version": version },
                "contentChanges": content,
            }),
        );
    }

    pub(crate) fn save(&self, uri: &str, text: &Text) {
        let shared = self.shared.lock();
        let Some(include_text) = shared.caps.save.filter(|_| shared.open.contains(uri)) else {
            return;
        };
        let mut params = json!({ "textDocument": { "uri": uri } });
        if include_text {
            params["text"] = Value::from(text.to_string());
        }
        self.connection.notify("textDocument/didSave", params);
    }

    /// A manifest is not a Rust text document, so didSave cannot trigger
    /// its check. Ask the existing analyzer to check all linked workspaces.
    pub(crate) fn check_workspace(&self) {
        self.connection
            .notify("rust-analyzer/runFlycheck", json!({"textDocument": null}));
    }

    pub(crate) fn close(&self, uri: &str) {
        let mut shared = self.shared.lock();
        shared.raw_diagnostics.remove(uri);
        if shared.open.remove(uri) && shared.caps.open_close {
            self.connection.notify(
                "textDocument/didClose",
                json!({ "textDocument": { "uri": uri } }),
            );
        }
    }

    /// Pass on the file events (path; 1 created, 2 changed, 3 deleted) the
    /// server registered watchers for.
    pub(crate) fn files_changed(&self, events: &[(String, u8)]) {
        let shared = self.shared.lock();
        if shared.watchers.is_empty() {
            return;
        }
        let changes: Vec<Value> = events
            .iter()
            .filter(|(path, kind)| {
                let path = path.replace('\\', "/");
                shared
                    .watchers
                    .iter()
                    .flat_map(|(_, watchers)| watchers)
                    .any(|watcher| watcher.matches(&path, *kind))
            })
            .filter_map(|(path, kind)| {
                Some(json!({ "uri": uri::path_to_uri(path)?, "type": kind }))
            })
            .collect();
        if !changes.is_empty() {
            self.connection.notify(
                "workspace/didChangeWatchedFiles",
                json!({ "changes": changes }),
            );
        }
    }

    /// Adopt the settings of `spec`, which starts the same process.
    pub(crate) fn configure(&self, spec: &ServerSpec) {
        *self.settings.lock() = spec.settings.clone();
        if !self.is_ready() {
            return;
        }
        // Servers that pull their configuration take the notification as
        // the cue to ask again.
        let settings = if spec.push_settings {
            spec.settings.clone()
        } else {
            Value::Null
        };
        self.connection.notify(
            "workspace/didChangeConfiguration",
            json!({ "settings": settings }),
        );
    }

    /// Send a request and wait for its answer.
    pub(crate) async fn request(
        self: &Arc<Self>,
        method: &str,
        params: Value,
        limit: Duration,
    ) -> Result<Value, RequestError> {
        self.connection.request(method, params).wait(limit).await
    }

    /// Like [`Server::request`], but a newer request of the same `kind` for
    /// the same document ends this one (it is cancelled on the server).
    pub(crate) async fn request_latest(
        self: &Arc<Self>,
        document: &str,
        kind: &'static str,
        serial: u64,
        method: &str,
        params: Value,
        limit: Duration,
    ) -> Result<Value, RequestError> {
        let key = (document.to_owned(), kind);
        let (newer, superseded) = oneshot::channel();
        // Replacing the entry drops the older request's sender.
        self.shared
            .lock()
            .latest
            .insert(key.clone(), (serial, newer));
        let _guard = LatestGuard {
            server: self,
            key,
            serial,
        };
        let pending = self.connection.request(method, params);
        tokio::select! {
            answer = pending.wait(limit) => answer,
            // Dropping the pending request cancels it on the server.
            _ = superseded => Err(RequestError::Rpc(RpcError::new(
                rpc::REQUEST_CANCELLED,
                "superseded by a newer request",
            ))),
        }
    }

    /// The state the server's own reports amount to.
    fn activity(&self) -> (ServerState, Option<String>, Option<f32>) {
        let shared = self.shared.lock();
        if let Some(work) = shared.progress.first() {
            let message = match work
                .message
                .as_deref()
                .filter(|message| !message.is_empty())
            {
                Some(message) if work.title.is_empty() => message.to_owned(),
                Some(message) => format!("{}: {message}", work.title),
                None => work.title.clone(),
            };
            return (
                ServerState::Busy,
                Some(message).filter(|message| !message.is_empty()),
                work.percentage
                    .map(|percentage| percentage.clamp(0.0, 100.0) as f32),
            );
        }
        if shared.quiescent == Some(false) {
            return (ServerState::Busy, shared.health.clone(), None);
        }
        (ServerState::Ready, shared.health.clone(), None)
    }
}

/// Why a request failed, for the log and for error messages.
pub(crate) fn describe(error: &RequestError) -> String {
    match error {
        RequestError::Timeout => "it did not answer in time".into(),
        RequestError::Closed => "the connection closed".into(),
        RequestError::Rpc(error) => error.message.clone(),
    }
}

/// Read a file whose positions a server's answer refers to.
fn read_small(path: &str) -> Option<String> {
    let meta = std::fs::metadata(path).ok()?;
    if !meta.is_file() || meta.len() > MAX_READ_BYTES {
        return None;
    }
    std::fs::read_to_string(path).ok()
}

async fn log_stderr(name: String, stderr: Box<dyn AsyncRead + Send + Unpin>) {
    let mut lines = BufReader::new(stderr).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        if !line.trim().is_empty() {
            log::debug!("{name}: {line}");
        }
    }
}

impl Inner {
    /// The texts of the documents behind `uris`, so that positions in them
    /// can be converted: open documents from the mirror, others from disk.
    pub(crate) async fn texts(
        &self,
        encoding: PositionEncoding,
        uris: impl IntoIterator<Item = String>,
    ) -> Texts {
        let mut texts = Texts::new(encoding);
        let mut unread: Vec<(String, String)> = Vec::new();
        {
            let state = self.state.lock();
            for uri in uris {
                if texts.contains(&uri) {
                    continue;
                }
                let Some(path) = uri::uri_to_path(&uri) else {
                    texts.insert(&uri, None, None);
                    continue;
                };
                match state.docs.get(&uri::path_key(&path)) {
                    Some(doc) => texts.insert(&uri, Some(path), Some(doc.text.clone())),
                    None => {
                        texts.insert(&uri, Some(path.clone()), None);
                        if unread.len() < MAX_READ_FILES {
                            unread.push((uri, path));
                        }
                    }
                }
            }
        }
        if unread.is_empty() {
            return texts;
        }
        let read = tokio::task::spawn_blocking(move || {
            unread
                .into_iter()
                .filter_map(|(uri, path)| {
                    let text = read_small(&path)?;
                    Some((uri, path, text))
                })
                .collect::<Vec<_>>()
        })
        .await
        .unwrap_or_default();
        for (uri, path, text) in read {
            texts.insert(&uri, Some(path), Some(Text::new(&text)));
        }
        texts
    }

    /// Start the server of `slot` unless it runs, is starting or cannot be.
    pub(crate) fn ensure_server(self: &Arc<Self>, slot: Slot) {
        {
            let mut state = self.state.lock();
            let entry = &mut state.slots[slot.index()];
            if entry.server.is_some() || entry.launching {
                return;
            }
            if matches!(
                entry.resolution,
                Some(Resolution::Missing { .. } | Resolution::Off { .. })
            ) {
                return;
            }
            entry.launching = true;
        }
        let inner = self.clone();
        self.runtime.spawn(async move { inner.launch(slot).await });
    }

    async fn launch(self: Arc<Self>, slot: Slot) {
        self.resolve().await;
        let (spec, root, generation) = {
            let mut state = self.state.lock();
            let generation = state.generation;
            let root = state.root.clone();
            let entry = &mut state.slots[slot.index()];
            match &entry.resolution {
                Some(Resolution::Found(spec)) => {
                    let spec = spec.clone();
                    entry.state = Some(ServerState::Starting);
                    entry.message = None;
                    entry.progress = None;
                    (spec, root, generation)
                }
                _ => {
                    entry.launching = false;
                    return;
                }
            }
        };
        self.emit_status(slot);

        let command = LaunchCommand {
            program: spec.program.clone(),
            args: spec.args.clone(),
            cwd: root.clone(),
        };
        let launched = match self.platform.launch(&command) {
            Ok(launched) => launched,
            Err(error) => {
                {
                    let mut state = self.state.lock();
                    if state.generation != generation {
                        return;
                    }
                    let entry = &mut state.slots[slot.index()];
                    entry.launching = false;
                    entry.state = Some(ServerState::Failed);
                    entry.message = Some(error.message);
                }
                self.emit_status(slot);
                return;
            }
        };
        let Launched {
            stdin,
            stdout,
            stderr,
            process,
        } = launched;
        log::info!(
            "started {} ({}, process {:?})",
            spec.name,
            spec.program.display(),
            process.id()
        );
        let (connection, inbound) = Connection::open(&self.runtime, stdout, stdin);
        let (phase, _) = watch::channel(Phase::Starting);
        let server = Arc::new(Server {
            slot,
            epoch: self.next(),
            settings: Mutex::new(spec.settings.clone()),
            spec,
            connection,
            shared: Mutex::new(Shared::default()),
            phase,
            stopping: AtomicBool::new(false),
            halt: Notify::new(),
        });
        let current = {
            let mut state = self.state.lock();
            let current = state.generation == generation;
            if current {
                let entry = &mut state.slots[slot.index()];
                entry.launching = false;
                entry.server = Some(server.clone());
                entry.started_at = Some(Instant::now());
            }
            current
        };
        if let Some(stderr) = stderr {
            self.runtime
                .spawn(log_stderr(server.spec.name.clone(), stderr));
        }
        if !current {
            // The workspace changed while the server was starting.
            server.stopping.store(true, Ordering::SeqCst);
            server.halt.notify_one();
        }
        let supervisor = self.clone();
        let supervised = server.clone();
        self.runtime
            .spawn(async move { supervisor.supervise(supervised, process, inbound).await });
        if current {
            self.handshake(&server, root).await;
        }
    }

    /// The `initialize` exchange, after which the server learns about the
    /// open documents.
    async fn handshake(self: &Arc<Self>, server: &Arc<Server>, root: Option<PathBuf>) {
        let params = caps::initialize_params(&server.spec, root.as_deref());
        let answer = server
            .request("initialize", params, INITIALIZE_TIMEOUT)
            .await;
        let result = match answer {
            Ok(result) => result,
            Err(error) => {
                server.fail(format!(
                    "{} could not be started: {}.",
                    server.spec.name,
                    describe(&error)
                ));
                return;
            }
        };
        let capabilities = ServerCaps::parse(result.get("capabilities").unwrap_or(&Value::Null));
        server.connection.notify("initialized", json!({}));
        if server.spec.push_settings {
            let settings = server.settings.lock().clone();
            server.connection.notify(
                "workspace/didChangeConfiguration",
                json!({ "settings": settings }),
            );
        }
        {
            // Under the lock, so that no edit slips between the documents
            // being opened and the server counting as ready.
            let state = self.state.lock();
            server.shared.lock().caps = capabilities;
            for doc in state.docs.values() {
                if server.slot.languages().contains(&doc.language) {
                    server.open(doc);
                }
            }
            server.phase.send_replace(Phase::Ready);
        }
        self.refresh_status(server);
    }

    /// Bring the slot's status in line with what its server reports.
    fn refresh_status(&self, server: &Arc<Server>) {
        if !server.is_ready() {
            return;
        }
        let (activity, message, progress) = server.activity();
        let changed = {
            let mut state = self.state.lock();
            let entry = &mut state.slots[server.slot.index()];
            if !entry
                .server
                .as_ref()
                .is_some_and(|current| Arc::ptr_eq(current, server))
            {
                return;
            }
            // Whole percents are enough for a progress bar.
            let progress = progress.map(f32::round);
            let changed = entry.state != Some(activity)
                || entry.message != message
                || entry.progress != progress;
            entry.state = Some(activity);
            entry.message = message;
            entry.progress = progress;
            changed
        };
        if changed {
            self.emit_status(server.slot);
        }
    }

    /// Stay with the server until its end, handling what it sends.
    async fn supervise(
        self: Arc<Self>,
        server: Arc<Server>,
        mut process: Box<dyn ServerProcess>,
        mut inbound: mpsc::UnboundedReceiver<Inbound>,
    ) {
        enum End {
            Exited(String),
            Closed(String),
            Halted,
        }
        let end = loop {
            tokio::select! {
                message = inbound.recv() => match message {
                    Some(Inbound::Closed(reason)) => break End::Closed(reason),
                    None => break End::Closed("its output closed".into()),
                    Some(message) => self.handle_inbound(&server, message).await,
                },
                status = process.wait() => break End::Exited(status),
                _ = server.halt.notified() => break End::Halted,
            }
        };
        let stopping = server.stopping.load(Ordering::SeqCst);
        let reason = match end {
            End::Exited(status) => status,
            // The output of a process that exits closes just before the
            // exit can be observed; the status says more.
            End::Closed(reason) => {
                match timeout(Duration::from_millis(500), process.wait()).await {
                    Ok(status) => status,
                    Err(_) => reason,
                }
            }
            End::Halted => {
                if stopping {
                    let _ = timeout(EXIT_GRACE, process.wait()).await;
                }
                String::new()
            }
        };
        process.kill().await;
        server.connection.close();
        server.phase.send_replace(Phase::Dead);
        self.server_ended(&server, stopping, &reason);
    }

    /// Clean up after a server and decide whether it gets another go.
    fn server_ended(self: &Arc<Self>, server: &Arc<Server>, stopping: bool, reason: &str) {
        let slot = server.slot;
        let failure = server.shared.lock().failure.take();
        let mut cleared = Vec::new();
        let mut restart_in = None;
        let generation;
        {
            let mut state = self.state.lock();
            generation = state.generation;
            let wanted = Inner::has_documents(&state, slot);
            let keys: Vec<(usize, String)> = state
                .server_diagnostics
                .keys()
                .filter(|(index, _)| *index == slot.index())
                .cloned()
                .collect();
            let entry = &mut state.slots[slot.index()];
            let current = entry
                .server
                .as_ref()
                .is_some_and(|current| Arc::ptr_eq(current, server));
            if current {
                entry.server = None;
                entry.progress = None;
                if stopping {
                    entry.state = Some(ServerState::Stopped);
                    entry.message = None;
                } else {
                    entry.state = Some(ServerState::Failed);
                    entry.message = Some(failure.unwrap_or_else(|| {
                        format!("{} stopped unexpectedly ({reason}).", server.spec.name)
                    }));
                    if entry
                        .started_at
                        .is_some_and(|started| started.elapsed() > STABLE_AFTER)
                    {
                        entry.restarts = 0;
                    }
                    if wanted && entry.restarts < MAX_RESTARTS {
                        entry.restarts += 1;
                        restart_in = Some(Duration::from_secs(1 << (entry.restarts - 1)));
                    }
                }
                for key in keys {
                    if let Some(file) = state.server_diagnostics.remove(&key) {
                        cleared.push(FileDiagnostics {
                            diagnostics: Vec::new(),
                            version: None,
                            ..file
                        });
                    }
                }
            }
        }
        {
            let mut tokens = self.tokens.lock();
            tokens
                .completions
                .retain(|_, stored| stored.epoch != server.epoch);
            tokens
                .actions
                .retain(|_, stored| stored.epoch != server.epoch);
        }
        self.emit_status(slot);
        for file in cleared {
            self.emit(events::LANG_DIAGNOSTICS, &file);
        }
        if let Some(delay) = restart_in {
            log::warn!(
                "{} died ({reason}); starting it again in {delay:?}",
                server.spec.name
            );
            let inner = self.clone();
            self.runtime.spawn(async move {
                tokio::time::sleep(delay).await;
                if inner.state.lock().generation == generation {
                    inner.ensure_server(slot);
                }
            });
        }
    }

    /// End `server` politely and wait until it is gone.
    pub(crate) async fn stop_server(&self, server: &Arc<Server>) {
        server.stopping.store(true, Ordering::SeqCst);
        if server.is_ready() {
            let _ = server
                .request("shutdown", Value::Null, SHUTDOWN_TIMEOUT)
                .await;
            server.connection.notify("exit", Value::Null);
        }
        server.halt.notify_one();
        server.wait_dead(EXIT_GRACE + Duration::from_secs(6)).await;
    }

    /// Stop every running server, all at once.
    pub(crate) async fn stop_all(&self) {
        let running: Vec<Arc<Server>> = {
            let state = self.state.lock();
            state
                .slots
                .iter()
                .filter_map(|slot| slot.server.clone())
                .collect()
        };
        let mut stops = tokio::task::JoinSet::new();
        for server in running {
            server.stopping.store(true, Ordering::SeqCst);
            stops.spawn(async move {
                if server.is_ready() {
                    let _ = server
                        .request("shutdown", Value::Null, SHUTDOWN_TIMEOUT)
                        .await;
                    server.connection.notify("exit", Value::Null);
                }
                server.halt.notify_one();
                server.wait_dead(EXIT_GRACE + Duration::from_secs(6)).await;
            });
        }
        while stops.join_next().await.is_some() {}
    }

    /// Act on one message the server sent on its own initiative.
    async fn handle_inbound(self: &Arc<Self>, server: &Arc<Server>, message: Inbound) {
        match message {
            Inbound::Request { id, method, params } => {
                let result = self.answer(server, &method, params).await;
                server.connection.respond(id, result);
            }
            Inbound::Notification { method, params } => {
                self.notified(server, &method, params).await;
            }
            Inbound::Closed(_) => {}
        }
    }

    /// The answer to a request from the server.
    async fn answer(
        self: &Arc<Self>,
        server: &Arc<Server>,
        method: &str,
        params: Value,
    ) -> Result<Value, RpcError> {
        match method {
            "workspace/configuration" => {
                let params: wire::ConfigurationParams =
                    wire::parse("configuration request", params).unwrap_or_default();
                let settings = server.settings.lock();
                Ok(Value::Array(
                    params
                        .items
                        .iter()
                        .map(|item| servers::configuration(&settings, item.section.as_deref()))
                        .collect(),
                ))
            }
            "window/workDoneProgress/create" => Ok(Value::Null),
            "client/registerCapability" => {
                let params: wire::RegistrationParams =
                    wire::parse("registration", params).unwrap_or_default();
                {
                    let mut shared = server.shared.lock();
                    for registration in &params.registrations {
                        shared
                            .caps
                            .register(&registration.method, &registration.register_options);
                        if registration.method == "workspace/didChangeWatchedFiles" {
                            let watchers = wire::watchers(&registration.register_options)
                                .iter()
                                .filter_map(FileWatcher::new)
                                .collect();
                            shared.watchers.push((registration.id.clone(), watchers));
                        }
                    }
                }
                Ok(Value::Null)
            }
            "client/unregisterCapability" => {
                let params: wire::UnregistrationParams =
                    wire::parse("unregistration", params).unwrap_or_default();
                let mut shared = server.shared.lock();
                for unregistration in &params.unregisterations {
                    if unregistration.method == "workspace/didChangeWatchedFiles" {
                        shared.watchers.retain(|(id, _)| *id != unregistration.id);
                    } else {
                        shared.caps.unregister(&unregistration.method);
                    }
                }
                Ok(Value::Null)
            }
            "workspace/applyEdit" => {
                let params: wire::ApplyEditParams =
                    wire::parse("apply edit", params).unwrap_or_default();
                let changes = wire::workspace_edit(params.edit);
                // Edits a command causes go back to whoever ran the command.
                let changes = {
                    let mut shared = server.shared.lock();
                    match shared.collecting.as_mut() {
                        Some(collected) => {
                            collected.extend(changes);
                            None
                        }
                        None => Some(changes),
                    }
                };
                if let Some(changes) = changes {
                    let uris: Vec<String> =
                        wire::change_uris(&changes).map(str::to_owned).collect();
                    let texts = self.texts(server.encoding(), uris).await;
                    let edit = convert::workspace_edit(&changes, &texts);
                    if !edit.is_empty() {
                        self.emit(
                            events::LANG_APPLY_EDIT,
                            &ApplyEdit {
                                label: params.label,
                                edit,
                            },
                        );
                    }
                }
                Ok(json!({ "applied": true }))
            }
            "workspace/workspaceFolders" => {
                let root = self.state.lock().root.clone();
                Ok(root
                    .and_then(|root| {
                        let uri = uri::path_to_uri(&root.to_string_lossy())?;
                        let name = root
                            .file_name()
                            .map(|name| name.to_string_lossy().into_owned())
                            .unwrap_or_else(|| "workspace".into());
                        Some(json!([{ "uri": uri, "name": name }]))
                    })
                    .unwrap_or(Value::Null))
            }
            "window/showMessageRequest" => {
                if let Some(message) = wire::parse::<wire::ServerMessage>("message", params) {
                    log::info!("{}: {}", server.spec.name, message.message);
                }
                Ok(Value::Null)
            }
            "workspace/semanticTokens/refresh"
            | "workspace/inlayHint/refresh"
            | "workspace/codeLens/refresh"
            | "workspace/diagnostic/refresh" => Ok(Value::Null),
            _ => Err(RpcError::method_not_found(method)),
        }
    }

    /// Act on a notification from the server.
    async fn notified(self: &Arc<Self>, server: &Arc<Server>, method: &str, params: Value) {
        match method {
            "textDocument/publishDiagnostics" => self.published(server, params).await,
            "$/progress" => {
                let token = match params.get("token") {
                    Some(Value::String(token)) => token.clone(),
                    Some(token) => token.to_string(),
                    None => return,
                };
                let Some(value) = params
                    .get("value")
                    .cloned()
                    .and_then(|value| wire::parse::<wire::WorkDoneProgress>("progress", value))
                else {
                    return;
                };
                {
                    let mut shared = server.shared.lock();
                    let at = shared.progress.iter().position(|work| work.token == token);
                    match (value.kind.as_str(), at) {
                        ("begin", None) => shared.progress.push(Progress {
                            token,
                            title: value.title.unwrap_or_default(),
                            message: value.message,
                            percentage: value.percentage,
                        }),
                        ("begin" | "report", Some(at)) => {
                            let work = &mut shared.progress[at];
                            if let Some(title) = value.title {
                                work.title = title;
                            }
                            if value.message.is_some() {
                                work.message = value.message;
                            }
                            if value.percentage.is_some() {
                                work.percentage = value.percentage;
                            }
                        }
                        ("end", Some(at)) => {
                            shared.progress.remove(at);
                        }
                        _ => return,
                    }
                }
                self.refresh_status(server);
            }
            "experimental/serverStatus" if server.spec.kind == ServerKind::RustAnalyzer => {
                let Some(status) = wire::parse::<wire::ServerStatus>("server status", params)
                else {
                    return;
                };
                {
                    let mut shared = server.shared.lock();
                    shared.quiescent = Some(status.quiescent);
                    shared.health = status
                        .message
                        .filter(|message| status.health != "ok" && !message.trim().is_empty());
                }
                self.refresh_status(server);
            }
            "window/showMessage" | "window/logMessage" => {
                if let Some(message) = wire::parse::<wire::ServerMessage>("message", params) {
                    let name = &server.spec.name;
                    match message.kind {
                        1 => log::error!("{name}: {}", message.message),
                        2 => log::warn!("{name}: {}", message.message),
                        3 => log::info!("{name}: {}", message.message),
                        _ => log::debug!("{name}: {}", message.message),
                    }
                }
            }
            _ => log::trace!("{}: unhandled notification {method}", server.spec.name),
        }
    }

    /// The server published the diagnostics of one file.
    async fn published(self: &Arc<Self>, server: &Arc<Server>, params: Value) {
        let Some(published) = wire::parse::<wire::PublishDiagnostics>("diagnostics", params) else {
            return;
        };
        let Some(path) = uri::uri_to_path(&published.uri) else {
            return;
        };
        let key = uri::path_key(&path);
        let mut uris = vec![published.uri.clone()];
        uris.extend(convert::related_uris(&published.diagnostics));
        let texts = self.texts(server.encoding(), uris).await;
        // What the compiler found is about the file as it was last saved,
        // and its positions are read against that text, not the current.
        let saved = {
            let state = self.state.lock();
            state
                .docs
                .get(&key)
                .filter(|doc| doc.unsaved.as_ref().is_some_and(|edits| !edits.is_empty()))
                .map(|doc| texts.with_text(&published.uri, doc.saved.clone()))
        };
        let diagnostics: Vec<_> = published
            .diagnostics
            .iter()
            .filter_map(|raw| {
                let texts = match &saved {
                    Some(saved)
                        if raw
                            .get("source")
                            .and_then(Value::as_str)
                            .is_some_and(about_saved_file) =>
                    {
                        saved
                    }
                    _ => &texts,
                };
                convert::diagnostic(raw, &published.uri, texts, &server.spec.name)
            })
            .collect();
        let version = published
            .version
            .and_then(|version| i32::try_from(version).ok());
        let mut file = FileDiagnostics {
            path,
            producer: server.slot.id().into(),
            version,
            diagnostics,
        };
        {
            let mut state = self.state.lock();
            let current = state.slots[server.slot.index()]
                .server
                .as_ref()
                .is_some_and(|current| Arc::ptr_eq(current, server));
            if !current {
                return;
            }
            // Positions computed for an older text would be off.
            if let (Some(version), Some(doc)) = (version, state.docs.get(&key))
                && version != doc.version
            {
                return;
            }
            // What the compiler found, it found in the file as it was last
            // saved; the server goes on reporting it at those places while
            // the document is edited. Carry each finding through the edits
            // made since, to the code it is about.
            if let Some(doc) = state.docs.get(&key) {
                file.diagnostics.retain_mut(|diagnostic| {
                    if !about_saved_file(&diagnostic.source) {
                        return true;
                    }
                    match doc.since_save(diagnostic.range) {
                        Some(range) => {
                            diagnostic.range = range;
                            true
                        }
                        None => false,
                    }
                });
            }
            let slot_key = (server.slot.index(), key);
            if file.diagnostics.is_empty() {
                if state.server_diagnostics.remove(&slot_key).is_none() {
                    server.shared.lock().raw_diagnostics.remove(&published.uri);
                    return;
                }
            } else {
                state.server_diagnostics.insert(slot_key, file.clone());
            }
            let mut shared = server.shared.lock();
            if published.diagnostics.is_empty() {
                shared.raw_diagnostics.remove(&published.uri);
            } else {
                shared
                    .raw_diagnostics
                    .insert(published.uri.clone(), published.diagnostics);
            }
        }
        self.emit(events::LANG_DIAGNOSTICS, &file);
    }
}

/// Whether findings from `source` are about the file on disk rather than
/// the document being edited: the compiler's, which rust-analyzer gets by
/// running `cargo check` (or Clippy) when a file is saved.
fn about_saved_file(source: &str) -> bool {
    matches!(source, "rustc" | "clippy")
}
