// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! Model Context Protocol servers: which ones are configured, which ones
//! are running, and the tools they lend the assistant.
//!
//! Servers are read from up to three files, all in the shape Claude uses
//! (see [`config`]): `mcp.json` in Quark's configuration directory for every
//! folder, and `.quark/mcp.json` and `.mcp.json` in the open folder for that
//! project. A server defined closer to the project hides one of the same
//! name defined further away.
//!
//! A file in a folder is somebody else's word for what should run on this
//! machine, so a server from one starts only after the user has agreed to
//! exactly that definition; when the definition changes, they are asked
//! again. What Quark writes itself, for the user or for the assistant with
//! the user's consent, is agreed to by that.

mod client;
pub(crate) mod config;

use std::{
    collections::{BTreeMap, HashSet},
    path::{Path, PathBuf},
    sync::{
        Arc, Weak,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, SystemTime},
};

use parking_lot::Mutex;
use quark_protocol::{
    Error, Result,
    ai::{McpOverview, McpScope, McpServer, McpServerInput, McpState, McpTool},
    events::{self, EventSink},
};
use serde_json::Value;
use tokio::{sync::Notify, task::JoinHandle};
use tokio_util::sync::CancellationToken;

use self::{
    client::{Handler, Log, Service},
    config::{Entry, Launch},
};
use crate::{
    error::clip, host::ToolHost, net::HttpClients, providers::EnvLookup, store, tools::ToolOutcome,
};

/// How long a server gets to start and list its tools.
const START_TIMEOUT: Duration = Duration::from_secs(60);
/// How long one tool call may take.
const CALL_TIMEOUT: Duration = Duration::from_secs(600);
/// How long a server gets to wind down when it is stopped.
const STOP_TIMEOUT: Duration = Duration::from_secs(8);
/// How often a running server is checked for having gone away.
const WATCH_INTERVAL: Duration = Duration::from_secs(1);
/// What prefixes the name of every tool that comes from a server.
pub(crate) const TOOL_PREFIX: &str = "mcp__";
/// The longest tool name providers accept.
const MAX_TOOL_NAME: usize = 64;
/// The most of a tool's description, and of a server's instructions, that is
/// passed on to the model.
const MAX_DESCRIPTION: usize = 4000;

/// A tool of a running server, as the model is told about it.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Exposed {
    /// The name the model calls: `mcp__server__tool`.
    pub exposed: String,
    pub server: String,
    /// The server's own name for the tool.
    pub tool: String,
    pub description: String,
    /// The JSON Schema of its arguments.
    pub schema: Value,
    pub read_only: bool,
}

/// What the running servers offer right now.
#[derive(Debug, Clone, Default)]
pub(crate) struct Snapshot {
    pub tools: Vec<Exposed>,
    /// What each server says about how to use it: `(server, instructions)`.
    pub instructions: Vec<(String, String)>,
}

impl Snapshot {
    pub(crate) fn find(&self, exposed: &str) -> Option<&Exposed> {
        self.tools.iter().find(|tool| tool.exposed == exposed)
    }
}

/// A connection that is up, and what came over it.
struct Connection {
    service: Service,
    tools: Mutex<Vec<Exposed>>,
    implementation: Option<String>,
    instructions: Option<String>,
}

enum Status {
    Starting,
    Ready(Arc<Connection>),
    Failed(String),
}

/// A server that is wanted: starting, running or failed.
struct Server {
    /// Tells this start of the server from the one before.
    serial: u64,
    /// What it was started with; `Err` when the definition cannot work.
    launch: std::result::Result<Launch, String>,
    status: Status,
    log: Log,
    stop: CancellationToken,
    task: Option<JoinHandle<()>>,
}

/// When a file was last changed and how long it is: enough to notice edits.
type Stamp = Option<(SystemTime, u64)>;

#[derive(Default)]
struct State {
    loaded: bool,
    root: Option<PathBuf>,
    stamps: Vec<(PathBuf, Stamp)>,
    /// Every entry of every file, in the order the files are read.
    entries: Vec<Entry>,
    problems: Vec<String>,
    servers: BTreeMap<String, Server>,
}

/// Where the servers are configured and what the user agreed to.
#[derive(Debug, Clone)]
pub(crate) struct McpPaths {
    /// `mcp.json` in Quark's configuration directory.
    pub user_file: PathBuf,
    /// Which servers of which folders may start.
    pub trust_file: PathBuf,
}

struct Inner {
    events: Arc<dyn EventSink>,
    host: Arc<dyn ToolHost>,
    runtime: tokio::runtime::Handle,
    http: HttpClients,
    paths: McpPaths,
    env: EnvLookup,
    state: Mutex<State>,
    /// Wakes whoever waits for a server to finish starting.
    changed: Notify,
    serial: AtomicU64,
}

/// The MCP servers of the application.
pub(crate) struct Mcp {
    inner: Arc<Inner>,
}

/// The folder's servers the user agreed to: folder → server → fingerprint.
type Trusted = BTreeMap<String, BTreeMap<String, String>>;

fn stamp(path: &Path) -> Stamp {
    let meta = std::fs::metadata(path).ok()?;
    Some((meta.modified().ok()?, meta.len()))
}

/// Scopes nearest the project first: an entry found earlier is the one used.
fn precedence(scope: McpScope) -> u8 {
    match scope {
        McpScope::Workspace => 0,
        McpScope::Project => 1,
        McpScope::User => 2,
    }
}

/// The name a model calls a server's tool by. Only letters, digits, `-` and
/// `_` survive, the server's part holds no `__` (so that the first `__`
/// after the prefix ends it), and a name that would be too long is cut and
/// given a few digits of its own.
fn exposed_name(server: &str, tool: &str) -> String {
    let clean = |text: &str| -> String {
        text.chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                    c
                } else {
                    '_'
                }
            })
            .collect()
    };
    let mut server = clean(server);
    while server.contains("__") {
        server = server.replace("__", "_");
    }
    let name = format!("{TOOL_PREFIX}{server}__{}", clean(tool));
    if name.len() <= MAX_TOOL_NAME {
        return name;
    }
    let digest = ring::digest::digest(&ring::digest::SHA256, name.as_bytes());
    let tail: String = digest.as_ref()[..4]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    format!("{}_{tail}", &name[..MAX_TOOL_NAME - 9])
}

/// The server and the tool an exposed name stands for, read from the name
/// alone: good enough to describe a call of a server that is gone.
pub(crate) fn split_exposed(exposed: &str) -> Option<(&str, &str)> {
    exposed.strip_prefix(TOOL_PREFIX)?.split_once("__")
}

/// A server's tools as the model is told about them.
fn expose(server: &str, tools: Vec<rmcp::model::Tool>) -> Vec<Exposed> {
    let mut taken = HashSet::new();
    let mut exposed = Vec::with_capacity(tools.len());
    for tool in tools {
        let name = exposed_name(server, &tool.name);
        if !taken.insert(name.clone()) {
            log::warn!(
                "the MCP server {server} offers two tools that both become {name}; the second is left out"
            );
            continue;
        }
        let mut schema = tool.input_schema.as_ref().clone();
        schema.remove("$schema");
        schema
            .entry("type")
            .or_insert_with(|| Value::String("object".into()));
        schema
            .entry("properties")
            .or_insert_with(|| Value::Object(Default::default()));
        let annotations = tool.annotations.as_ref();
        let description = tool
            .description
            .as_deref()
            .filter(|text| !text.trim().is_empty())
            .map(str::to_owned)
            .or_else(|| tool.title.clone())
            .or_else(|| annotations.and_then(|annotations| annotations.title.clone()))
            .unwrap_or_else(|| format!("The tool {} of the MCP server {server}.", tool.name));
        exposed.push(Exposed {
            exposed: name,
            server: server.to_owned(),
            tool: tool.name.to_string(),
            description: clip(description.trim(), MAX_DESCRIPTION),
            schema: Value::Object(schema),
            read_only: annotations
                .and_then(|annotations| annotations.read_only_hint)
                .unwrap_or(false),
        });
    }
    exposed
}

impl Inner {
    fn announce(&self) {
        self.changed.notify_waiters();
        self.events
            .emit(events::AI_MCP_CHANGED, serde_json::Value::Null);
    }

    /// The files servers are read from for the folder `root`, nearest first.
    fn files(&self, root: Option<&Path>) -> Vec<(PathBuf, McpScope)> {
        let mut files = Vec::with_capacity(3);
        if let Some(root) = root {
            files.push((root.join(".quark").join("mcp.json"), McpScope::Workspace));
            files.push((root.join(".mcp.json"), McpScope::Project));
        }
        files.push((self.paths.user_file.clone(), McpScope::User));
        files
    }

    fn file_for(&self, scope: McpScope, root: Option<&Path>) -> Result<PathBuf> {
        self.files(root)
            .into_iter()
            .find(|(_, found)| *found == scope)
            .map(|(file, _)| file)
            .ok_or_else(|| {
                Error::invalid(
                    "Open a folder first: this server would be written into the folder's own \
                     configuration.",
                )
            })
    }

    fn trusted(&self) -> Trusted {
        match store::read_json::<Trusted>(&self.paths.trust_file) {
            Ok(trusted) => trusted.unwrap_or_default(),
            Err(error) => {
                log::warn!("{}", error.message);
                Trusted::new()
            }
        }
    }

    /// Record that the user agreed to `fingerprint` for `name` in `root`,
    /// or (with `None`) forget that they did.
    fn set_trusted(&self, root: &Path, name: &str, fingerprint: Option<String>) -> Result<()> {
        let mut trusted = self.trusted();
        let key = root.to_string_lossy().into_owned();
        let folder = trusted.entry(key.clone()).or_default();
        match fingerprint {
            Some(fingerprint) => {
                folder.insert(name.to_owned(), fingerprint);
            }
            None => {
                folder.remove(name);
            }
        }
        if folder.is_empty() {
            trusted.remove(&key);
        }
        store::write_json(&self.paths.trust_file, &trusted)
    }

    /// Record the outcome of the start numbered `serial`; a start that has
    /// been replaced in the meantime is ignored.
    fn set(&self, name: &str, serial: u64, status: Status) -> bool {
        {
            let mut state = self.state.lock();
            let Some(server) = state
                .servers
                .get_mut(name)
                .filter(|server| server.serial == serial)
            else {
                return false;
            };
            server.status = status;
        }
        self.announce();
        true
    }

    fn start(self: &Arc<Self>, state: &mut State, name: &str, launch: Launch) {
        let serial = self.serial.fetch_add(1, Ordering::Relaxed) + 1;
        let stop = CancellationToken::new();
        let log = Log::default();
        let task = self.runtime.spawn(run(
            Arc::clone(self),
            name.to_owned(),
            serial,
            launch.clone(),
            log.clone(),
            stop.clone(),
        ));
        state.servers.insert(
            name.to_owned(),
            Server {
                serial,
                launch: Ok(launch),
                status: Status::Starting,
                log,
                stop,
                task: Some(task),
            },
        );
    }

    /// Bring the running servers in line with the entries: stop what is no
    /// longer wanted or was redefined, start what is new.
    fn sync(self: &Arc<Self>, state: &mut State) {
        let root = state.root.clone();
        let trusted = root
            .as_ref()
            .and_then(|root| self.trusted().remove(root.to_string_lossy().as_ref()))
            .unwrap_or_default();
        let mut wanted: BTreeMap<String, std::result::Result<Launch, String>> = BTreeMap::new();
        for entry in active(&state.entries) {
            let agreed =
                !entry.scope.is_shared() || trusted.get(&entry.name) == Some(&entry.fingerprint());
            if entry.enabled() && agreed {
                wanted.insert(
                    entry.name.clone(),
                    entry.launch(self.env.as_ref(), root.as_deref()),
                );
            }
        }
        state.servers.retain(|name, server| {
            let keep = wanted.get(name) == Some(&server.launch);
            if !keep {
                server.stop.cancel();
            }
            keep
        });
        for (name, launch) in wanted {
            if state.servers.contains_key(&name) {
                continue;
            }
            match launch {
                Ok(launch) => self.start(state, &name, launch),
                Err(problem) => {
                    state.servers.insert(
                        name,
                        Server {
                            serial: 0,
                            launch: Err(problem.clone()),
                            status: Status::Failed(problem),
                            log: Log::default(),
                            stop: CancellationToken::new(),
                            task: None,
                        },
                    );
                }
            }
        }
    }

    /// Read the files again when they changed, or when `force` says so.
    fn refresh(self: &Arc<Self>, force: bool) {
        let root = self.host.workspace_root();
        let files = self.files(root.as_deref());
        let stamps: Vec<(PathBuf, Stamp)> = files
            .iter()
            .map(|(path, _)| (path.clone(), stamp(path)))
            .collect();
        {
            let mut state = self.state.lock();
            if !force && state.loaded && state.root == root && state.stamps == stamps {
                return;
            }
            let mut entries = Vec::new();
            let mut problems = Vec::new();
            for (path, scope) in &files {
                let read = config::read(path, *scope);
                entries.extend(read.entries);
                problems.extend(read.problem);
            }
            state.loaded = true;
            state.root = root;
            state.stamps = stamps;
            state.entries = entries;
            state.problems = problems;
            self.sync(&mut state);
        }
        self.announce();
    }

    /// Ask the server for its tools again, after it said they changed.
    async fn reload_tools(self: Arc<Self>, name: String, serial: u64) {
        let connection = {
            let state = self.state.lock();
            match state.servers.get(&name) {
                Some(Server {
                    serial: current,
                    status: Status::Ready(connection),
                    ..
                }) if *current == serial => Arc::clone(connection),
                _ => return,
            }
        };
        match client::tools(&connection.service).await {
            Ok(tools) => {
                *connection.tools.lock() = expose(&name, tools);
                self.announce();
            }
            Err(problem) => log::warn!("the MCP server {name}: {problem}"),
        }
    }
}

/// The entries that are used: of several with one name, the one defined
/// nearest the project.
fn active(entries: &[Entry]) -> Vec<&Entry> {
    let mut nearest: BTreeMap<&str, &Entry> = BTreeMap::new();
    for entry in entries {
        match nearest.get(entry.name.as_str()) {
            Some(found) if precedence(found.scope) <= precedence(entry.scope) => {}
            _ => {
                nearest.insert(&entry.name, entry);
            }
        }
    }
    nearest.into_values().collect()
}

/// The life of one server: start it, list its tools, then watch over it
/// until it is told to stop or goes away by itself.
async fn run(
    inner: Arc<Inner>,
    name: String,
    serial: u64,
    launch: Launch,
    log: Log,
    stop: CancellationToken,
) {
    let handler = {
        let inner: Weak<Inner> = Arc::downgrade(&inner);
        let name = name.clone();
        Handler {
            tools_changed: Arc::new(move || {
                if let Some(inner) = inner.upgrade() {
                    let runtime = inner.runtime.clone();
                    runtime.spawn(inner.reload_tools(name.clone(), serial));
                }
            }),
        }
    };
    let starting = async {
        let service = client::connect(&inner.http, &launch, handler, &log).await?;
        let tools = client::tools(&service).await?;
        Ok::<_, String>((service, tools))
    };
    let started = tokio::select! {
        started = tokio::time::timeout(START_TIMEOUT, starting) => started,
        // Dropping the attempt ends the program that was being started.
        () = stop.cancelled() => return,
    };
    let (service, tools) = match started {
        Ok(Ok(started)) => started,
        Ok(Err(problem)) => {
            inner.set(&name, serial, Status::Failed(problem));
            return;
        }
        Err(_) => {
            inner.set(
                &name,
                serial,
                Status::Failed(format!(
                    "The server did not finish starting within {} seconds.",
                    START_TIMEOUT.as_secs()
                )),
            );
            return;
        }
    };
    let info = service.peer_info();
    let implementation = info
        .as_ref()
        .and_then(|info| info.server_info.as_ref())
        .map(|server| {
            let title = server.title.as_deref().unwrap_or(&server.name);
            format!("{title} {}", server.version).trim().to_owned()
        })
        .filter(|text| !text.is_empty());
    let instructions = info
        .as_ref()
        .and_then(|info| info.instructions.as_deref())
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(|text| clip(text, MAX_DESCRIPTION));
    let connection = Arc::new(Connection {
        service,
        tools: Mutex::new(expose(&name, tools)),
        implementation,
        instructions,
    });
    if !inner.set(&name, serial, Status::Ready(Arc::clone(&connection))) {
        connection.service.cancellation_token().cancel();
        return;
    }
    loop {
        tokio::select! {
            () = stop.cancelled() => break,
            () = tokio::time::sleep(WATCH_INTERVAL) => {
                if connection.service.is_transport_closed() {
                    inner.set(
                        &name,
                        serial,
                        Status::Failed("The server stopped. Restart it to use its tools again.".to_owned()),
                    );
                    return;
                }
            }
        }
    }
    // Stopping the service closes the connection in order: a program has
    // its input closed and is given time to leave before it is ended.
    connection.service.cancellation_token().cancel();
    let gone = async {
        while !connection.service.is_transport_closed() {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    };
    let _ = tokio::time::timeout(STOP_TIMEOUT, gone).await;
}

impl Mcp {
    pub(crate) fn new(
        paths: McpPaths,
        events: Arc<dyn EventSink>,
        host: Arc<dyn ToolHost>,
        runtime: tokio::runtime::Handle,
        http: HttpClients,
        env: EnvLookup,
    ) -> Self {
        Self {
            inner: Arc::new(Inner {
                events,
                host,
                runtime,
                http,
                paths,
                env,
                state: Mutex::new(State::default()),
                changed: Notify::new(),
                serial: AtomicU64::new(0),
            }),
        }
    }

    /// Read the configuration again if it changed (always with `force`) and
    /// start and stop servers to match it.
    pub(crate) fn refresh(&self, force: bool) {
        self.inner.refresh(force);
    }

    /// Whether `path` is one of the files servers are read from.
    pub(crate) fn is_config_file(&self, path: &Path) -> bool {
        let root = self.inner.host.workspace_root();
        self.inner
            .files(root.as_deref())
            .iter()
            .any(|(file, _)| file == path)
    }

    /// Every configured server and how it is doing.
    pub(crate) fn overview(&self) -> McpOverview {
        self.inner.refresh(false);
        let state = self.inner.state.lock();
        let root = state.root.clone();
        let trusted = root
            .as_ref()
            .and_then(|root| self.inner.trusted().remove(root.to_string_lossy().as_ref()))
            .unwrap_or_default();
        let used: HashSet<(&str, McpScope)> = active(&state.entries)
            .into_iter()
            .map(|entry| (entry.name.as_str(), entry.scope))
            .collect();
        let mut servers: Vec<McpServer> = state
            .entries
            .iter()
            .map(|entry| {
                let mut server = McpServer {
                    name: entry.name.clone(),
                    scope: entry.scope,
                    file: entry.file.to_string_lossy().into_owned(),
                    config: entry.raw.clone(),
                    transport: entry.transport(),
                    summary: entry.summary(),
                    enabled: entry.enabled(),
                    state: McpState::Disabled,
                    ..McpServer::default()
                };
                if !used.contains(&(entry.name.as_str(), entry.scope)) {
                    server.shadowed = true;
                    return server;
                }
                if !entry.enabled() {
                    return server;
                }
                if entry.scope.is_shared() && trusted.get(&entry.name) != Some(&entry.fingerprint())
                {
                    server.state = McpState::NeedsApproval;
                    return server;
                }
                match state.servers.get(&entry.name) {
                    None => server.state = McpState::Starting,
                    Some(running) => {
                        server.log = running.log.text();
                        match &running.status {
                            Status::Starting => server.state = McpState::Starting,
                            Status::Failed(problem) => {
                                server.state = McpState::Failed;
                                server.message = Some(problem.clone());
                            }
                            Status::Ready(connection) => {
                                server.state = McpState::Ready;
                                server.implementation = connection.implementation.clone();
                                server.tools = connection
                                    .tools
                                    .lock()
                                    .iter()
                                    .map(|tool| McpTool {
                                        name: tool.tool.clone(),
                                        exposed: tool.exposed.clone(),
                                        description: tool.description.clone(),
                                        read_only: tool.read_only,
                                    })
                                    .collect();
                            }
                        }
                    }
                }
                server
            })
            .collect();
        servers.sort_by(|a, b| {
            (a.name.to_lowercase(), precedence(a.scope))
                .cmp(&(b.name.to_lowercase(), precedence(b.scope)))
        });
        McpOverview {
            servers,
            user_file: self.inner.paths.user_file.to_string_lossy().into_owned(),
            workspace_file: root.map(|root| {
                root.join(".quark")
                    .join("mcp.json")
                    .to_string_lossy()
                    .into_owned()
            }),
            problems: state.problems.clone(),
        }
    }

    /// One server by name, as [`Mcp::overview`] describes the one in use.
    pub(crate) fn server(&self, name: &str) -> Option<McpServer> {
        self.overview()
            .servers
            .into_iter()
            .find(|server| server.name == name && !server.shadowed)
    }

    /// Add a server or replace its definition, and start it. Writing a
    /// definition is agreeing to it.
    pub(crate) fn save(&self, input: &McpServerInput) -> Result<()> {
        config::validate(&input.name, &input.config)?;
        let root = self.inner.host.workspace_root();
        let file = self.inner.file_for(input.scope, root.as_deref())?;
        config::write(&file, &input.name, Some(input.config.clone()))?;
        if input.scope.is_shared()
            && let Some(root) = &root
        {
            let entry = Entry {
                name: input.name.clone(),
                scope: input.scope,
                file,
                raw: input.config.clone(),
            };
            self.inner
                .set_trusted(root, &input.name, Some(entry.fingerprint()))?;
        }
        // Saving is also how a server that failed is tried again.
        self.forget(&input.name);
        self.inner.refresh(true);
        Ok(())
    }

    /// Take a server out of the file that defines it.
    pub(crate) fn remove(&self, name: &str, scope: McpScope) -> Result<()> {
        let root = self.inner.host.workspace_root();
        let file = self.inner.file_for(scope, root.as_deref())?;
        config::write(&file, name, None)?;
        self.inner.refresh(true);
        Ok(())
    }

    /// Switch a server on or off: `"disabled": true` in its entry.
    pub(crate) fn set_enabled(&self, name: &str, scope: McpScope, enabled: bool) -> Result<()> {
        self.inner.refresh(false);
        let entry = self.entry(name, Some(scope))?;
        let mut raw = entry.raw.clone();
        let Some(map) = raw.as_object_mut() else {
            return Err(Error::invalid(format!(
                "The entry of `{name}` in {} is not an object. Fix the file by hand.",
                entry.file.display()
            )));
        };
        if enabled {
            map.remove("disabled");
        } else {
            map.insert("disabled".to_owned(), Value::Bool(true));
        }
        config::write(&entry.file, name, Some(raw))?;
        self.inner.refresh(true);
        Ok(())
    }

    /// Agree to a server the open folder defines, as it is defined now.
    pub(crate) fn trust(&self, name: &str) -> Result<()> {
        self.inner.refresh(false);
        let entry = self.entry(name, None)?;
        let root = self.inner.host.workspace_root();
        let (true, Some(root)) = (entry.scope.is_shared(), root) else {
            return Ok(());
        };
        self.inner
            .set_trusted(&root, name, Some(entry.fingerprint()))?;
        self.inner.refresh(true);
        Ok(())
    }

    /// Stop a server and start it again.
    pub(crate) fn restart(&self, name: &str) -> Result<()> {
        self.inner.refresh(false);
        self.entry(name, None)?;
        self.forget(name);
        self.inner.refresh(true);
        Ok(())
    }

    /// The entry called `name`: the one in `scope`, or the one in use.
    fn entry(&self, name: &str, scope: Option<McpScope>) -> Result<Entry> {
        let state = self.inner.state.lock();
        let found = match scope {
            Some(scope) => state
                .entries
                .iter()
                .find(|entry| entry.name == name && entry.scope == scope),
            None => active(&state.entries)
                .into_iter()
                .find(|entry| entry.name == name),
        };
        found
            .cloned()
            .ok_or_else(|| Error::not_found(format!("There is no MCP server called `{name}`.")))
    }

    /// Stop the server called `name`, so that the next sync starts it anew.
    fn forget(&self, name: &str) {
        if let Some(server) = self.inner.state.lock().servers.remove(name) {
            server.stop.cancel();
        }
    }

    /// Wait until no server is starting any more, `limit` at most.
    pub(crate) async fn settle(&self, limit: Duration) {
        self.inner.refresh(false);
        let deadline = tokio::time::Instant::now() + limit;
        loop {
            let changed = self.inner.changed.notified();
            let starting = self
                .inner
                .state
                .lock()
                .servers
                .values()
                .any(|server| matches!(server.status, Status::Starting));
            if !starting || tokio::time::timeout_at(deadline, changed).await.is_err() {
                return;
            }
        }
    }

    /// Wait until the server called `name` has started or failed, `limit`
    /// at most, and say how it is doing.
    pub(crate) async fn wait_for(&self, name: &str, limit: Duration) -> Option<McpServer> {
        let deadline = tokio::time::Instant::now() + limit;
        loop {
            let changed = self.inner.changed.notified();
            let server = self.server(name)?;
            if server.state != McpState::Starting
                || tokio::time::timeout_at(deadline, changed).await.is_err()
            {
                return Some(server);
            }
        }
    }

    /// The tools of the servers that are running.
    pub(crate) fn snapshot(&self) -> Snapshot {
        let state = self.inner.state.lock();
        let mut snapshot = Snapshot::default();
        for (name, server) in &state.servers {
            if let Status::Ready(connection) = &server.status {
                snapshot
                    .tools
                    .extend(connection.tools.lock().iter().cloned());
                if let Some(instructions) = &connection.instructions {
                    snapshot
                        .instructions
                        .push((name.clone(), instructions.clone()));
                }
            }
        }
        snapshot
    }

    /// Call the tool the model knows as `exposed`.
    pub(crate) async fn call(
        &self,
        exposed: &str,
        arguments: serde_json::Map<String, Value>,
        cancel: &CancellationToken,
    ) -> ToolOutcome {
        let found = {
            let state = self.inner.state.lock();
            state.servers.values().find_map(|server| {
                let Status::Ready(connection) = &server.status else {
                    return None;
                };
                let tool = connection
                    .tools
                    .lock()
                    .iter()
                    .find(|tool| tool.exposed == exposed)
                    .map(|tool| tool.tool.clone())?;
                Some((Arc::clone(connection), tool))
            })
        };
        let Some((connection, tool)) = found else {
            return ToolOutcome::failure(match split_exposed(exposed) {
                Some((server, tool)) => format!(
                    "The MCP server `{server}` is not running, or has no tool called `{tool}` \
                     any more. Call mcp_servers to see how it is doing."
                ),
                None => format!("There is no tool called `{exposed}`."),
            });
        };
        let called = tokio::select! {
            called = client::call(&connection.service, &tool, arguments, CALL_TIMEOUT) => called,
            // Dropping the call tells the server that it was cancelled.
            () = cancel.cancelled() => {
                return ToolOutcome::failure("The user cancelled before this finished.");
            }
        };
        match called {
            Ok(result) => {
                let (text, failed) = client::render(&result);
                ToolOutcome::done(!failed, &text, None, Vec::new())
            }
            Err(problem) => ToolOutcome::failure(format!("The call failed: {problem}")),
        }
    }

    /// Stop every server and wait for them to be gone.
    pub(crate) async fn shutdown(&self) {
        let tasks: Vec<JoinHandle<()>> = {
            let mut state = self.inner.state.lock();
            let servers = std::mem::take(&mut state.servers);
            state.loaded = false;
            servers
                .into_values()
                .filter_map(|server| {
                    server.stop.cancel();
                    server.task
                })
                .collect()
        };
        let _ = tokio::time::timeout(STOP_TIMEOUT, futures::future::join_all(tasks)).await;
    }
}

#[cfg(test)]
mod tests;
