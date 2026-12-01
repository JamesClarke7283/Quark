// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! A debug session on a JavaScript runtime, spoken to directly over its
//! inspector protocol: no debug adapter in between.
//!
//! The runtime is started with `--inspect-brk`, which makes it wait for a
//! debugger and pause before the first statement. Quark connects, sets the
//! breakpoints, and lets it run.

use std::{
    collections::{BTreeMap, HashMap},
    ffi::OsString,
    path::{Path, PathBuf},
    process::Stdio,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use parking_lot::Mutex;
use quark_protocol::{
    Error, ErrorKind, Result,
    debug::{
        BreakpointStatus, DebugThread, EvalResult, OutputCategory, Scope, SessionState,
        SourceBreakpoint, StackFrame, Variable,
    },
};
use serde_json::{Value, json};
use tokio::{
    io::AsyncWriteExt,
    process::ChildStdin,
    sync::{Notify, mpsc, watch},
    task::JoinHandle,
};

use super::{
    client::{InspectorClient, Notification, Wire},
    convert::{self, Dialect, PauseContext, PauseKind, PropertyValue},
};
use crate::{
    adapters::AdapterKind,
    dap::session::Step,
    process::{self, LinePrefixFilter, ProcessTree, TextFilter},
    rpc::RequestError,
    session::{
        BreakpointStore, END_OF_INPUT, EndReason, SessionCore, child_ranges, frame_to_show,
        range_label, unverified,
    },
    util,
};

/// The only thread a JavaScript program has, as far as its debugger goes.
const MAIN_THREAD: i64 = 1;

/// The name under which values created for the debug console are kept
/// alive in the runtime until the program resumes.
const OBJECT_GROUP: &str = "quark";

/// How deep the chain of asynchronous callers is followed.
const ASYNC_STACK_DEPTH: u32 = 32;

/// How many frames of asynchronous callers are listed at most.
const MAX_ASYNC_FRAMES: usize = 64;

/// What Node prints about its inspector on standard error. These lines are
/// about the debugger, not output of the program.
const NODE_NOTICES: &[&str] = &[
    "Debugger listening on ws://",
    "For help, see: https://nodejs.org/",
    "Debugger attached.",
    "Waiting for the debugger to disconnect...",
    "Debugger ending on ws://",
];

/// How long the various steps of a session may take.
#[derive(Debug, Clone)]
pub(crate) struct Tunables {
    /// An ordinary call: stepping, listing properties …
    pub(crate) call: Duration,
    /// An evaluation, which may run arbitrary code of the program.
    pub(crate) evaluate: Duration,
    /// From starting the runtime until it announces its inspector.
    pub(crate) startup: Duration,
    /// Connecting to the inspector.
    pub(crate) connect: Duration,
    /// How long a finished program gets to exit once the debugger let go.
    pub(crate) exit: Duration,
    /// How long a process gets to die after it was told to.
    pub(crate) exit_grace: Duration,
    /// How long to wait for the last output once the program exited.
    pub(crate) drain: Duration,
}

impl Default for Tunables {
    fn default() -> Self {
        Self {
            call: Duration::from_secs(15),
            evaluate: Duration::from_secs(30),
            startup: Duration::from_secs(20),
            connect: Duration::from_secs(10),
            exit: Duration::from_secs(5),
            exit_grace: Duration::from_secs(2),
            drain: Duration::from_millis(1500),
        }
    }
}

/// What a session needs to know about the run it drives.
#[derive(Debug, Clone)]
pub(crate) struct InspectorConfig {
    /// Node or Bun.
    pub(crate) kind: AdapterKind,
    /// The user asked to stop before the first statement.
    pub(crate) stop_on_entry: bool,
    /// The workspace, whose frames are preferred when an exception stops
    /// the program inside a dependency.
    pub(crate) workspace_root: Option<PathBuf>,
    /// Timeouts.
    pub(crate) tunables: Tunables,
}

impl InspectorConfig {
    fn dialect(&self) -> Dialect {
        match self.kind {
            AdapterKind::Bun => Dialect::WebKit,
            _ => Dialect::V8,
        }
    }
}

/// How to start a runtime.
#[derive(Debug, Clone)]
pub(crate) struct RuntimeCommand {
    /// The runtime's executable.
    pub(crate) program: PathBuf,
    /// Its arguments, starting with the `--inspect-brk` flag.
    pub(crate) args: Vec<OsString>,
    /// The program's working directory.
    pub(crate) cwd: Option<PathBuf>,
    /// Variables to set on top of Quark's child environment.
    pub(crate) env: BTreeMap<String, String>,
    /// The inspector address the runtime was told to use, when Quark chose
    /// it; used if the runtime does not print one.
    pub(crate) expected_url: Option<String>,
}

/// Which of the runtime's standard streams have ended.
#[derive(Default)]
struct StreamsEnded {
    stdout: AtomicBool,
    stderr: AtomicBool,
}

/// A running runtime process.
///
/// The process itself is owned by a supervisor task, so that waiting for
/// its exit and killing it never get in each other's way.
pub(crate) struct RuntimeProcess {
    stdin: tokio::sync::Mutex<Option<ChildStdin>>,
    /// `Some(code)` once the process is gone; the code is `None` when it
    /// was killed by a signal.
    exit: watch::Receiver<Option<Option<i32>>>,
    kill: Arc<Notify>,
    pumps: Mutex<Vec<JoinHandle<()>>>,
    ended: Arc<StreamsEnded>,
    /// Receives the inspector address as soon as the runtime prints it.
    url: watch::Receiver<Option<String>>,
    /// The end of what the runtime printed on standard error.
    stderr_tail: Arc<Mutex<String>>,
}

/// Watches a stream for the inspector's address, remembers its tail, and
/// notes when it ends.
struct StreamWatch {
    seen: String,
    url: Option<watch::Sender<Option<String>>>,
    tail: Option<Arc<Mutex<String>>>,
    ended: Arc<StreamsEnded>,
    is_stderr: bool,
    inner: Option<Box<dyn TextFilter>>,
}

impl TextFilter for StreamWatch {
    fn push(&mut self, text: &str) -> String {
        if let Some(url) = &self.url {
            self.seen.push_str(text);
            // The address is complete once something follows it.
            let found = convert::find_ws_url(&self.seen).filter(|found| {
                self.seen
                    .find(found.as_str())
                    .is_some_and(|at| at + found.len() < self.seen.len())
            });
            if let Some(found) = found {
                url.send_replace(Some(found));
                self.url = None;
                self.seen = String::new();
            } else if self.seen.len() > 16 * 1024 {
                // Not an inspector banner any more; stop looking.
                self.url = None;
                self.seen = String::new();
            }
        }
        if let Some(tail) = &self.tail {
            const KEEP: usize = 2000;
            let mut tail = tail.lock();
            tail.push_str(text);
            if tail.len() > KEEP {
                let mut cut = tail.len() - KEEP;
                while !tail.is_char_boundary(cut) {
                    cut += 1;
                }
                tail.drain(..cut);
            }
        }
        match self.inner.as_mut() {
            Some(inner) => inner.push(text),
            None => text.to_owned(),
        }
    }

    fn finish(&mut self) -> String {
        let flag = if self.is_stderr {
            &self.ended.stderr
        } else {
            &self.ended.stdout
        };
        flag.store(true, Ordering::Release);
        match self.inner.as_mut() {
            Some(inner) => inner.finish(),
            None => String::new(),
        }
    }
}

impl RuntimeProcess {
    /// Start the runtime and begin forwarding what it prints.
    pub(crate) fn spawn(
        command: &RuntimeCommand,
        core: &Arc<SessionCore>,
        kind: AdapterKind,
        exit_grace: Duration,
    ) -> Result<RuntimeProcess> {
        let mut process = quark_proc::tokio_command(&command.program);
        process
            .args(&command.args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if let Some(cwd) = command.cwd.as_deref().filter(|cwd| cwd.is_dir()) {
            process.current_dir(cwd);
        }
        for (name, value) in &command.env {
            process.env(name, value);
        }
        let mut child = ProcessTree::new(process.spawn().map_err(|error| {
            Error::new(
                ErrorKind::Io,
                format!(
                    "{} could not be started: {error}",
                    command.program.display()
                ),
            )
        })?);
        let ended = Arc::new(StreamsEnded::default());
        let (url_tx, url) = watch::channel(None);
        let stderr_tail = Arc::new(Mutex::new(String::new()));
        let mut pumps = Vec::new();
        if let Some(stdout) = child.stdout.take() {
            pumps.push(process::pump_output(
                stdout,
                core.clone(),
                OutputCategory::Stdout,
                Some(Box::new(StreamWatch {
                    seen: String::new(),
                    url: Some(url_tx.clone()),
                    tail: None,
                    ended: ended.clone(),
                    is_stderr: false,
                    inner: None,
                })),
            ));
        }
        if let Some(stderr) = child.stderr.take() {
            let notices: Option<Box<dyn TextFilter>> = match kind {
                AdapterKind::Node => Some(Box::new(LinePrefixFilter::new(NODE_NOTICES))),
                _ => None,
            };
            pumps.push(process::pump_output(
                stderr,
                core.clone(),
                OutputCategory::Stderr,
                Some(Box::new(StreamWatch {
                    seen: String::new(),
                    url: Some(url_tx),
                    tail: Some(stderr_tail.clone()),
                    ended: ended.clone(),
                    is_stderr: true,
                    inner: notices,
                })),
            ));
        }
        let stdin = child.stdin.take();
        let (exit_tx, exit) = watch::channel(None);
        let kill = Arc::new(Notify::new());
        let asked = kill.clone();
        tokio::spawn(async move {
            let code = tokio::select! {
                status = child.wait() => status.ok().and_then(|status| status.code()),
                _ = asked.notified() => process::stop_child(&mut child, exit_grace).await,
            };
            exit_tx.send_replace(Some(code));
        });
        Ok(RuntimeProcess {
            stdin: tokio::sync::Mutex::new(stdin),
            exit,
            kill,
            pumps: Mutex::new(pumps),
            ended,
            url,
            stderr_tail,
        })
    }

    /// The exit code, if the process is gone: `Some(None)` when it was
    /// killed by a signal.
    fn exited(&self) -> Option<Option<i32>> {
        *self.exit.borrow()
    }

    /// Wait until the process is gone.
    async fn wait_exit(&self) -> Option<i32> {
        let mut exit = self.exit.clone();
        loop {
            if let Some(code) = *exit.borrow_and_update() {
                return code;
            }
            if exit.changed().await.is_err() {
                return None;
            }
        }
    }

    /// Kill the process and everything it started, and wait until it is
    /// gone.
    async fn kill(&self) -> Option<i32> {
        if let Some(code) = self.exited() {
            return code;
        }
        self.kill.notify_one();
        self.wait_exit().await
    }

    /// Give up on the runtime before a session was built around it: kill
    /// it, show what it still printed, and report its exit.
    pub(crate) async fn abort(&self, core: &SessionCore, drain: Duration) {
        let code = self.kill().await;
        self.stdin.lock().await.take();
        let pumps = std::mem::take(&mut *self.pumps.lock());
        process::drain_pumps(pumps, drain).await;
        core.exited(code);
    }

    /// Wait for the address of the inspector.
    ///
    /// Fails when the runtime exits first or does not announce an address
    /// in time. `expected` is used when the runtime stays silent about an
    /// address Quark chose for it.
    pub(crate) async fn inspector_url(
        &self,
        kind: AdapterKind,
        expected: Option<&str>,
        limit: Duration,
    ) -> std::result::Result<String, String> {
        let mut url = self.url.clone();
        let mut exit = self.exit.clone();
        let deadline = tokio::time::Instant::now() + limit;
        // A runtime that was told which address to use is given a moment to
        // confirm it, then the address is simply tried.
        let fallback = tokio::time::Instant::now() + Duration::from_secs(3).min(limit);
        loop {
            if let Some(found) = url.borrow_and_update().clone() {
                return Ok(found);
            }
            if exit.borrow_and_update().is_some() {
                // Let the last words of the runtime arrive.
                tokio::time::sleep(Duration::from_millis(100)).await;
                let said = self.stderr_tail.lock().trim().to_owned();
                return Err(if said.is_empty() {
                    format!("{} exited before its debugger was ready.", kind.name())
                } else {
                    format!(
                        "{} exited before its debugger was ready:\n{said}",
                        kind.name()
                    )
                });
            }
            let now = tokio::time::Instant::now();
            if let Some(expected) = expected
                && now >= fallback
            {
                return Ok(expected.to_owned());
            }
            if now >= deadline {
                return Err(format!(
                    "{} did not announce its debugger within {}.",
                    kind.name(),
                    crate::rpc::describe(limit)
                ));
            }
            let wake = if expected.is_some() {
                fallback.min(deadline)
            } else {
                deadline
            };
            tokio::select! {
                changed = url.changed() => {
                    if changed.is_err() {
                        // Its output ended. That usually means it is about
                        // to exit, which makes for the better explanation.
                        if tokio::time::timeout(Duration::from_millis(500), exit.changed())
                            .await
                            .is_ok()
                        {
                            continue;
                        }
                        return Err(format!(
                            "{} closed its output before its debugger was ready.",
                            kind.name()
                        ));
                    }
                }
                _ = exit.changed() => {}
                _ = tokio::time::sleep_until(wake) => {}
            }
        }
    }
}

/// What the runtime has told us about the session's life cycle.
#[derive(Debug, Clone, Default)]
struct Progress {
    /// The program's main context is gone: it ran to completion.
    finished: bool,
    /// The inspector connection ended.
    closed: bool,
}

/// What a frame id handed to the UI stands for.
#[derive(Debug, Clone)]
enum FrameHandle {
    /// A live frame, with the call frame as the runtime described it.
    Call(Value),
    /// A frame of an asynchronous caller: it can be shown, not inspected.
    Async,
}

/// What a variables reference handed to the UI stands for.
#[derive(Debug, Clone)]
enum Handle {
    /// A scope: the object holding its variables, plus values that are not
    /// in it (`this`, a return value), and its place in its frame's chain.
    Scope {
        object_id: String,
        extras: Vec<(String, Value)>,
        frame: i64,
        index: usize,
    },
    /// An object.
    Object {
        object_id: String,
        /// An expression that evaluates to it, when there is one.
        expression: Option<String>,
        /// Its number of indexed elements, for arrays.
        length: Option<u64>,
    },
    /// A range of the elements of a large array.
    Range {
        object_id: String,
        expression: Option<String>,
        start: u64,
        end: u64,
    },
    /// An accessor that is only called when the user asks.
    Getter {
        object_id: String,
        getter_id: String,
    },
}

#[derive(Default)]
struct PauseState {
    /// Script ids to URLs.
    scripts: HashMap<String, String>,
    /// The execution context of the program itself.
    main_context: Option<i64>,
    first_pause_seen: bool,
    pause_requested: bool,
    /// The step in progress, if the program is running because of one.
    stepping: Option<Step>,
    /// How many automatic steps were taken to get out of the runtime's own
    /// code since the user last did something.
    skips: u32,
    /// The stack while paused, newest frame first.
    frames: Option<Vec<StackFrame>>,
    frame_handles: HashMap<i64, FrameHandle>,
    handles: HashMap<i64, Handle>,
    next_handle: i64,
    /// Script URLs to the path the editor knows them by.
    sources: HashMap<String, Option<String>>,
    /// The console has run code since the program stopped, so the values
    /// the runtime captured for the scopes at the stop may be out of date.
    dirty: bool,
    /// The variable names of the scopes listed during this stop, by scope
    /// object.
    scope_names: HashMap<String, Vec<String>>,
}

impl PauseState {
    fn handle(&mut self, handle: Handle) -> i64 {
        self.next_handle += 1;
        self.handles.insert(self.next_handle, handle);
        self.next_handle
    }

    fn frame(&mut self, handle: FrameHandle) -> i64 {
        self.next_handle += 1;
        self.frame_handles.insert(self.next_handle, handle);
        self.next_handle
    }

    /// The program runs again: every handle given out is void.
    fn resume(&mut self) {
        self.frames = None;
        self.frame_handles.clear();
        self.handles.clear();
        self.dirty = false;
        self.scope_names.clear();
    }
}

struct BreakpointEntry {
    /// The runtime's id for the breakpoint.
    id: Option<String>,
    status: BreakpointStatus,
}

struct BreakpointFile {
    /// How the breakpoints name their script.
    locator: Locator,
    /// The spellings of the script's address the locator was made from.
    expected: Vec<String>,
    /// The file's identity for comparing with scripts as they load.
    key: String,
    entries: Vec<BreakpointEntry>,
}

impl BreakpointFile {
    /// Whether breakpoints registered this way apply to a script that the
    /// runtime reports under `url`.
    fn covers(&self, url: &str) -> bool {
        match &self.locator {
            Locator::Url(registered) => registered == url,
            // A pattern accepts the spellings it was built from, in any
            // case where the file system ignores case.
            Locator::Regex(_) => self.expected.iter().any(|expected| {
                if cfg!(windows) {
                    expected.eq_ignore_ascii_case(url)
                } else {
                    expected == url
                }
            }),
        }
    }
}

#[derive(Default)]
struct BreakpointState {
    ready: bool,
    files: BTreeMap<String, BreakpointFile>,
    reported: BTreeMap<String, Vec<BreakpointStatus>>,
    /// The URL each loaded file script really has, by file identity.
    loaded: HashMap<String, String>,
}

/// A debug session on a JavaScript runtime.
pub(crate) struct InspectorSession {
    core: Arc<SessionCore>,
    store: Arc<BreakpointStore>,
    config: InspectorConfig,
    client: InspectorClient,
    process: Option<RuntimeProcess>,
    state: Mutex<PauseState>,
    breakpoints: tokio::sync::Mutex<BreakpointState>,
    progress: watch::Sender<Progress>,
    events: Mutex<Option<JoinHandle<()>>>,
}

impl InspectorSession {
    /// Take charge of a runtime whose inspector is reachable over `wire`.
    /// `process` is the runtime's process when Quark started it.
    pub(crate) fn start(
        core: Arc<SessionCore>,
        store: Arc<BreakpointStore>,
        config: InspectorConfig,
        wire: Wire,
        process: Option<RuntimeProcess>,
    ) -> Arc<InspectorSession> {
        let (client, notifications) = InspectorClient::connect(wire);
        let session = Arc::new(InspectorSession {
            core,
            store,
            config,
            client,
            process,
            state: Mutex::new(PauseState::default()),
            breakpoints: tokio::sync::Mutex::new(BreakpointState::default()),
            progress: watch::channel(Progress::default()).0,
            events: Mutex::new(None),
        });
        let events = tokio::spawn(session.clone().listen(notifications));
        *session.events.lock() = Some(events);
        session
    }

    fn dialect(&self) -> Dialect {
        self.config.dialect()
    }

    async fn call(&self, method: &str, params: Value) -> std::result::Result<Value, RequestError> {
        self.client
            .call(method, params, self.config.tunables.call)
            .await
    }

    // ------------------------------------------------------------------
    // Life cycle
    // ------------------------------------------------------------------

    /// Set the runtime up, let the program run, and stay with the session
    /// until it is over. Emits everything up to and including `Exited`; the
    /// caller emits `Ended`.
    pub(crate) async fn run(&self) {
        let reason = tokio::select! {
            biased;
            outcome = self.attach() => match outcome {
                Ok(()) | Err(RequestError::Closed) => self.next_end().await,
                Err(error) => EndReason::Failed(format!(
                    "The debugger of {} could not be set up: {error}",
                    self.config.kind.name()
                )),
            },
            reason = self.next_end() => reason,
        };
        self.core.request_end(reason.clone());
        let reason = self.core.end_reason().unwrap_or(reason);
        self.teardown(reason).await;
    }

    /// Enable the debugger, register the breakpoints, and release the
    /// runtime from its wait.
    async fn attach(&self) -> std::result::Result<(), RequestError> {
        match self.dialect() {
            Dialect::V8 => {
                self.call("Runtime.enable", json!({})).await?;
                self.call("Debugger.enable", json!({})).await?;
                self.call(
                    "Debugger.setPauseOnExceptions",
                    json!({"state": "uncaught"}),
                )
                .await?;
                // Conveniences that an older runtime may lack.
                let _ = self
                    .call(
                        "Debugger.setAsyncCallStackDepth",
                        json!({"maxDepth": ASYNC_STACK_DEPTH}),
                    )
                    .await;
                self.sync_all_breakpoints().await;
                self.call("Runtime.runIfWaitingForDebugger", json!({}))
                    .await?;
            }
            Dialect::WebKit => {
                let _ = self.call("Inspector.enable", json!({})).await;
                self.call("Runtime.enable", json!({})).await?;
                let _ = self.call("Console.enable", json!({})).await;
                self.call("Debugger.enable", json!({})).await?;
                let _ = self
                    .call("Debugger.setBreakpointsActive", json!({"active": true}))
                    .await;
                let _ = self
                    .call(
                        "Debugger.setPauseOnExceptions",
                        json!({"state": "uncaught"}),
                    )
                    .await;
                let _ = self
                    .call(
                        "Debugger.setPauseOnDebuggerStatements",
                        json!({"enabled": true}),
                    )
                    .await;
                self.sync_all_breakpoints().await;
                // WebKit's way of saying "the debugger is ready, go on".
                let _ = self.call("Inspector.initialized", json!({})).await;
            }
        }
        self.core.set_running(Some(MAIN_THREAD));
        Ok(())
    }

    /// Wait for the first thing that ends the session.
    async fn next_end(&self) -> EndReason {
        let mut progress = self.progress.subscribe();
        let mut exit = self.process.as_ref().map(|process| process.exit.clone());
        loop {
            let seen = progress.borrow_and_update().clone();
            if seen.finished {
                return EndReason::Finished;
            }
            if seen.closed {
                return self.connection_lost().await;
            }
            if let Some(exit) = exit.as_mut()
                && exit.borrow_and_update().is_some()
            {
                return EndReason::Finished;
            }
            tokio::select! {
                reason = self.core.wait_end() => return reason,
                changed = progress.changed() => {
                    if changed.is_err() {
                        return EndReason::Disconnected;
                    }
                }
                _ = async {
                    match exit.as_mut() {
                        Some(exit) => { let _ = exit.changed().await; }
                        None => std::future::pending().await,
                    }
                } => {}
            }
        }
    }

    /// The inspector hung up. That is how a program's end looks in runtimes
    /// that do not announce it; otherwise the connection broke.
    async fn connection_lost(&self) -> EndReason {
        match &self.process {
            Some(process) => {
                match tokio::time::timeout(Duration::from_secs(1), process.wait_exit()).await {
                    Ok(_) => EndReason::Finished,
                    Err(_) => EndReason::Disconnected,
                }
            }
            None => EndReason::Disconnected,
        }
    }

    async fn teardown(&self, reason: EndReason) {
        match &reason {
            EndReason::Failed(message) => self.core.error(message.clone()),
            EndReason::Disconnected => self.core.error(format!(
                "The connection to the debugger of {} was lost.",
                self.config.kind.name()
            )),
            EndReason::Finished | EndReason::Stopped => {}
        }
        // Detaching is what lets a finished Node program exit: it waits
        // for its debugger to disconnect.
        self.client.close();
        if let Some(process) = &self.process {
            let code = if reason == EndReason::Finished {
                match tokio::time::timeout(self.config.tunables.exit, process.wait_exit()).await {
                    Ok(code) => code,
                    Err(_) => process.kill().await,
                }
            } else {
                process.kill().await
            };
            process.stdin.lock().await.take();
            let pumps = std::mem::take(&mut *process.pumps.lock());
            process::drain_pumps(pumps, self.config.tunables.drain).await;
            self.core.exited(code);
        }
        let events = self.events.lock().take();
        if let Some(mut events) = events
            && tokio::time::timeout(Duration::from_millis(500), &mut events)
                .await
                .is_err()
        {
            events.abort();
        }
    }

    // ------------------------------------------------------------------
    // Events from the runtime
    // ------------------------------------------------------------------

    async fn listen(self: Arc<Self>, mut notifications: mpsc::UnboundedReceiver<Notification>) {
        while let Some(notification) = notifications.recv().await {
            match notification {
                Notification::Event { method, params } => self.on_event(&method, &params).await,
                Notification::Closed => {
                    self.progress.send_modify(|progress| progress.closed = true);
                    break;
                }
            }
        }
    }

    async fn on_event(&self, method: &str, params: &Value) {
        match method {
            "Debugger.scriptParsed" => self.on_script_parsed(params).await,
            "Debugger.breakpointResolved" => self.on_breakpoint_resolved(params).await,
            "Debugger.paused" => self.on_paused(params).await,
            "Debugger.resumed" => {
                self.state.lock().resume();
                if self.core.set_running(Some(MAIN_THREAD)) {
                    // Values kept alive for the debug console can go now.
                    let _ = self
                        .call(
                            "Runtime.releaseObjectGroup",
                            json!({"objectGroup": OBJECT_GROUP}),
                        )
                        .await;
                }
            }
            "Runtime.executionContextCreated" => {
                let context = params.get("context");
                let id = context
                    .and_then(|context| context.get("id"))
                    .and_then(Value::as_i64);
                let is_default = context
                    .and_then(|context| context.get("auxData"))
                    .and_then(|aux| aux.get("isDefault"))
                    .and_then(Value::as_bool)
                    .unwrap_or(true);
                let mut state = self.state.lock();
                if is_default && state.main_context.is_none() {
                    state.main_context = id;
                }
            }
            "Runtime.executionContextDestroyed" => {
                let id = params.get("executionContextId").and_then(Value::as_i64);
                let main = self.state.lock().main_context;
                if id.is_some() && id == main {
                    self.progress
                        .send_modify(|progress| progress.finished = true);
                }
            }
            "Runtime.consoleAPICalled" => self.on_console(convert::console_call(params)),
            "Console.messageAdded" => self.on_console(convert::console_message(params)),
            "Runtime.exceptionThrown" => {
                let text = params
                    .get("exceptionDetails")
                    .and_then(|details| details.get("exception"))
                    .and_then(convert::exception_text);
                self.on_console(
                    text.map(|text| (OutputCategory::Stderr, format!("Uncaught {text}\n"))),
                );
            }
            _ => {}
        }
    }

    /// Forward a console message reported by the inspector — but only when
    /// the stream the runtime also wrote it to is not being read any more.
    ///
    /// Node and Bun print every console call on standard output or standard
    /// error, which Quark forwards as it arrives; showing the inspector's
    /// copy as well would print each line twice. The copy matters when a
    /// program has closed its standard streams.
    fn on_console(&self, message: Option<(OutputCategory, String)>) {
        let Some((category, text)) = message else {
            return;
        };
        let stream_ended = match &self.process {
            Some(process) => {
                let flag = if category == OutputCategory::Stderr {
                    &process.ended.stderr
                } else {
                    &process.ended.stdout
                };
                flag.load(Ordering::Acquire)
            }
            // No process of ours: nothing else carries the program's output.
            None => true,
        };
        if stream_ended {
            self.core.output(category, text);
        }
    }

    async fn on_script_parsed(&self, params: &Value) {
        let (Some(id), Some(url)) = (
            params.get("scriptId").and_then(Value::as_str),
            params.get("url").and_then(Value::as_str),
        ) else {
            return;
        };
        self.state
            .lock()
            .scripts
            .insert(id.to_owned(), url.to_owned());
        let Some(path) = script_path(url) else {
            return;
        };
        // Breakpoints are registered for the address a file is expected to
        // have. If the runtime knows the file under another spelling
        // (through a link, with other escapes), they are moved to it.
        let key = file_key(&path);
        let mut sync = self.breakpoints.lock().await;
        sync.loaded.insert(key.clone(), url.to_owned());
        let stale: Vec<String> = sync
            .files
            .iter()
            .filter(|(_, file)| file.key == key && !file.covers(url))
            .map(|(path, _)| path.clone())
            .collect();
        for path in stale {
            let wanted = self.store.get(&path);
            self.sync_file(&mut sync, &path, &wanted).await;
        }
    }

    async fn on_breakpoint_resolved(&self, params: &Value) {
        let Some(id) = params.get("breakpointId").and_then(Value::as_str) else {
            return;
        };
        let line = params
            .get("location")
            .and_then(|location| location.get("lineNumber"))
            .and_then(Value::as_i64);
        let mut sync = self.breakpoints.lock().await;
        let mut changed = None;
        for (path, file) in sync.files.iter_mut() {
            if let Some(entry) = file
                .entries
                .iter_mut()
                .find(|entry| entry.id.as_deref() == Some(id))
            {
                entry.status.verified = true;
                entry.status.message = None;
                if let Some(line) = line {
                    entry.status.line = util::clamp_u32(line);
                }
                changed = Some(path.clone());
                break;
            }
        }
        if let Some(path) = changed {
            let statuses: Vec<BreakpointStatus> = sync
                .files
                .get(&path)
                .map(|file| {
                    file.entries
                        .iter()
                        .map(|entry| entry.status.clone())
                        .collect()
                })
                .unwrap_or_default();
            self.report_breakpoints(&mut sync, &path, statuses);
        }
    }

    async fn on_paused(&self, params: &Value) {
        let dialect = self.dialect();
        let hits = convert::hit_breakpoints(params, dialect);
        let hit_known = if hits.is_empty() {
            false
        } else {
            let sync = self.breakpoints.lock().await;
            sync.files
                .values()
                .flat_map(|file| file.entries.iter())
                .any(|entry| entry.id.as_ref().is_some_and(|id| hits.contains(id)))
        };
        let (context, step) = {
            let mut state = self.state.lock();
            let step = state.stepping.take();
            let context = PauseContext {
                first: !state.first_pause_seen,
                pause_requested: state.pause_requested,
                stepping: step.is_some(),
                hit_known_breakpoint: hit_known,
            };
            state.first_pause_seen = true;
            state.pause_requested = false;
            (context, step)
        };
        let kind = convert::classify_pause(params, context);
        if kind == PauseKind::Entry && !self.config.stop_on_entry {
            // The pause every `--inspect-brk` run starts with; the user did
            // not ask to see it. The program runs from here on, and its
            // first output must not overtake that news.
            self.core.set_running(Some(MAIN_THREAD));
            let _ = self.call("Debugger.resume", json!({})).await;
            return;
        }

        let frames = self.build_frames(params);
        let (reason, description) = match kind {
            PauseKind::Entry => ("entry".to_owned(), None),
            PauseKind::Breakpoint => ("breakpoint".to_owned(), None),
            PauseKind::Step => ("step".to_owned(), None),
            PauseKind::Pause => ("pause".to_owned(), None),
            PauseKind::DebuggerStatement => (
                "breakpoint".to_owned(),
                Some("Paused on a debugger statement.".to_owned()),
            ),
            PauseKind::Exception(description) => ("exception".to_owned(), description),
            PauseKind::Other(reason) => (reason, None),
        };
        let frame = frame_to_show(
            &frames,
            self.config.workspace_root.as_deref(),
            reason == "exception",
        );
        if self.dialect() == Dialect::V8
            && let Some(method) = self.way_out_of_the_runtime(&reason, step, &frames)
        {
            // The program stopped inside the runtime's own JavaScript,
            // which has no source to show: move on to the program's code.
            {
                let mut state = self.state.lock();
                state.skips += 1;
                state.resume();
                match reason.as_str() {
                    "pause" => state.pause_requested = true,
                    _ if method != "Debugger.resume" => state.stepping = step,
                    _ => {}
                }
            }
            if self.call(method, json!({})).await.is_ok() {
                return;
            }
        }
        {
            let mut state = self.state.lock();
            state.skips = 0;
            state.frames = Some(frames);
        }
        self.core
            .set_stopped(&reason, description, Some(MAIN_THREAD), frame);
    }

    /// Decide how to move on when a step or a requested pause ended inside
    /// the runtime's own JavaScript (Node implements `console.log`, timers
    /// and module loading in JavaScript that has no file on disk).
    ///
    /// V8 can be told to skip such scripts, but Node's built-in modules are
    /// not affected by that (checked with Node 26), so it is done here:
    /// a "step into" keeps stepping in for a while, in case the runtime is
    /// about to call back into the program, and then steps out; other
    /// steps step out to the program's frame; a pause steps on until the
    /// program's code runs. Returns the inspector method to call, or `None`
    /// when the stop should be reported as it is.
    fn way_out_of_the_runtime(
        &self,
        reason: &str,
        step: Option<Step>,
        frames: &[StackFrame],
    ) -> Option<&'static str> {
        /// How many times a "step into" follows the runtime inwards.
        const STEP_IN_LIMIT: u32 = 24;
        /// How many automatic steps are taken in all before giving up.
        const SKIP_LIMIT: u32 = 400;
        let skips = self.state.lock().skips;
        let own = |frame: &StackFrame| frame.path.is_some() && !frame.name.starts_with('—');
        // Frames of asynchronous callers come after a separator and are not
        // on the stack any more.
        let live = frames.iter().take_while(|frame| {
            !(frame.subtle && frame.path.is_none() && frame.name.starts_with('—'))
        });
        let mut live = live.peekable();
        if skips >= SKIP_LIMIT || live.peek().is_none_or(|top| own(top)) {
            return None;
        }
        let program_below = live.any(own);
        match (reason, step) {
            ("pause", _) if program_below => None,
            ("pause", _) => Some("Debugger.stepInto"),
            ("step", Some(Step::Into)) if skips < STEP_IN_LIMIT => Some("Debugger.stepInto"),
            ("step", _) if program_below => Some("Debugger.stepOut"),
            // Stepped off the end of the program's own code: let it run.
            ("step", _) => Some("Debugger.resume"),
            _ => None,
        }
    }

    /// Turn the call frames of a `paused` event into the stack shown to the
    /// user, and remember what each frame id stands for.
    fn build_frames(&self, params: &Value) -> Vec<StackFrame> {
        let mut frames = Vec::new();
        let call_frames = params
            .get("callFrames")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or_default();
        for call_frame in call_frames {
            let location = call_frame.get("location");
            let (path, line, col) = self.locate(location, call_frame.get("url"));
            let id = self
                .state
                .lock()
                .frame(FrameHandle::Call(call_frame.clone()));
            frames.push(StackFrame {
                id,
                name: convert::frame_name(call_frame),
                subtle: path.is_none(),
                path,
                line,
                col,
            });
        }
        // The chain of asynchronous callers: who awaited, who set the timer.
        let mut parent = params.get("asyncStackTrace");
        let mut listed = 0;
        while let Some(trace) = parent.filter(|trace| trace.is_object()) {
            let async_frames = trace
                .get("callFrames")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or_default();
            if !async_frames.is_empty() && listed < MAX_ASYNC_FRAMES {
                let description = trace
                    .get("description")
                    .and_then(Value::as_str)
                    .filter(|text| !text.is_empty())
                    .unwrap_or("async");
                let id = self.state.lock().frame(FrameHandle::Async);
                frames.push(StackFrame {
                    id,
                    name: format!("— {description} —"),
                    path: None,
                    line: 0,
                    col: 0,
                    subtle: true,
                });
            }
            for async_frame in async_frames {
                if listed >= MAX_ASYNC_FRAMES {
                    break;
                }
                listed += 1;
                // These frames carry their position inline.
                let (path, line, col) = self.locate(Some(async_frame), async_frame.get("url"));
                let id = self.state.lock().frame(FrameHandle::Async);
                frames.push(StackFrame {
                    id,
                    name: convert::frame_name(async_frame),
                    subtle: path.is_none(),
                    path,
                    line,
                    col,
                });
            }
            parent = trace.get("parent");
        }
        frames
    }

    /// The file and zero-based position a location refers to.
    fn locate(&self, location: Option<&Value>, url: Option<&Value>) -> (Option<String>, u32, u32) {
        let number = |key: &str| {
            location
                .and_then(|location| location.get(key))
                .and_then(Value::as_i64)
                .map(util::clamp_u32)
                .unwrap_or(0)
        };
        let script = location
            .and_then(|location| location.get("scriptId"))
            .and_then(Value::as_str);
        let url = {
            let state = self.state.lock();
            script
                .and_then(|script| state.scripts.get(script).cloned())
                .or_else(|| {
                    url.and_then(Value::as_str)
                        .filter(|url| !url.is_empty())
                        .map(str::to_owned)
                })
        };
        let path = url.and_then(|url| self.resolve_url(&url));
        (path, number("lineNumber"), number("columnNumber"))
    }

    /// The path the editor knows a script by, if it is a file on disk.
    fn resolve_url(&self, url: &str) -> Option<String> {
        if let Some(known) = self.state.lock().sources.get(url) {
            return known.clone();
        }
        let shown = script_path(url)
            .filter(|path| path.is_file())
            .map(|path| self.core.paths.to_editor(&path.to_string_lossy()));
        self.state
            .lock()
            .sources
            .insert(url.to_owned(), shown.clone());
        shown
    }

    // ------------------------------------------------------------------
    // Breakpoints
    // ------------------------------------------------------------------

    /// Apply the stored breakpoints of `path` to this session.
    pub(crate) async fn set_breakpoints(&self, path: &str) -> Vec<BreakpointStatus> {
        let mut sync = self.breakpoints.lock().await;
        let wanted = self.store.get(path);
        if !sync.ready || self.client.is_closed() {
            return wanted
                .iter()
                .map(|breakpoint| unverified(breakpoint, None))
                .collect();
        }
        self.sync_file(&mut sync, path, &wanted).await
    }

    async fn sync_all_breakpoints(&self) {
        let mut sync = self.breakpoints.lock().await;
        sync.ready = true;
        for (path, wanted) in self.store.snapshot() {
            self.sync_file(&mut sync, &path, &wanted).await;
        }
    }

    async fn sync_file(
        &self,
        sync: &mut BreakpointState,
        path: &str,
        wanted: &[SourceBreakpoint],
    ) -> Vec<BreakpointStatus> {
        // Inspectors have no "replace the breakpoints of this file": the
        // old ones are removed one by one.
        if let Some(previous) = sync.files.remove(path) {
            for entry in previous.entries {
                if let Some(id) = entry.id {
                    let _ = self
                        .call("Debugger.removeBreakpoint", json!({"breakpointId": id}))
                        .await;
                }
            }
        }
        if wanted.is_empty() {
            self.report_breakpoints(sync, path, Vec::new());
            return Vec::new();
        }
        let debugger_path = PathBuf::from(self.core.paths.to_debugger(path));
        let key = file_key(&debugger_path);
        let expected = vec![
            util::path_to_file_url(&debugger_path).unwrap_or_default(),
            debugger_path.to_string_lossy().into_owned(),
        ];
        let planned = locator_for(&debugger_path, self.dialect());
        let planned_covers = |url: &str| {
            BreakpointFile {
                locator: planned.clone(),
                expected: expected.clone(),
                key: String::new(),
                entries: Vec::new(),
            }
            .covers(url)
        };
        // A script that is loaded under a spelling the usual locator would
        // miss is named exactly.
        let locator = match sync.loaded.get(&key) {
            Some(url) if !planned_covers(url) => Locator::Url(url.clone()),
            _ => planned.clone(),
        };
        let mut entries = Vec::with_capacity(wanted.len());
        for breakpoint in wanted {
            if !breakpoint.enabled {
                entries.push(BreakpointEntry {
                    id: None,
                    status: unverified(breakpoint, None),
                });
                continue;
            }
            let condition = match convert::breakpoint_condition(
                breakpoint,
                &format!("{}:{}", debugger_path.display(), breakpoint.line),
            ) {
                Ok(condition) => condition,
                Err(message) => {
                    entries.push(BreakpointEntry {
                        id: None,
                        status: unverified(breakpoint, Some(&message)),
                    });
                    continue;
                }
            };
            let params = breakpoint_params(&locator, breakpoint.line, condition, self.dialect());
            let entry = match self.call("Debugger.setBreakpointByUrl", params).await {
                Ok(result) => {
                    let resolved = result
                        .get("locations")
                        .and_then(Value::as_array)
                        .and_then(|locations| locations.first())
                        .and_then(|location| location.get("lineNumber"))
                        .and_then(Value::as_i64);
                    BreakpointEntry {
                        id: result
                            .get("breakpointId")
                            .and_then(Value::as_str)
                            .map(str::to_owned),
                        status: BreakpointStatus {
                            requested_line: breakpoint.line,
                            line: resolved.map(util::clamp_u32).unwrap_or(breakpoint.line),
                            // Not resolved yet means the file has not been
                            // loaded; the runtime binds it when it is.
                            verified: resolved.is_some(),
                            message: None,
                        },
                    }
                }
                Err(error) => BreakpointEntry {
                    id: None,
                    status: unverified(breakpoint, Some(&error.to_string())),
                },
            };
            entries.push(entry);
        }
        let statuses: Vec<BreakpointStatus> =
            entries.iter().map(|entry| entry.status.clone()).collect();
        sync.files.insert(
            path.to_owned(),
            BreakpointFile {
                locator,
                expected,
                key,
                entries,
            },
        );
        self.report_breakpoints(sync, path, statuses.clone());
        statuses
    }

    fn report_breakpoints(
        &self,
        sync: &mut BreakpointState,
        path: &str,
        statuses: Vec<BreakpointStatus>,
    ) {
        if sync.reported.get(path) == Some(&statuses) {
            return;
        }
        if statuses.is_empty() {
            if sync.reported.remove(path).is_none() {
                return;
            }
        } else {
            sync.reported.insert(path.to_owned(), statuses.clone());
        }
        self.core.breakpoints(path, statuses);
    }

    // ------------------------------------------------------------------
    // Requests from the UI
    // ------------------------------------------------------------------

    fn ensure_started(&self) -> Result<()> {
        match self.core.state() {
            SessionState::Running | SessionState::Stopped => Ok(()),
            SessionState::Starting => Err(Error::unsupported("The program has not started yet.")),
            SessionState::Ended => Err(Error::not_found("The debug session has ended.")),
        }
    }

    fn ensure_paused(&self) -> Result<()> {
        if self.core.state() == SessionState::Stopped {
            Ok(())
        } else {
            Err(Error::unsupported("The program is not paused."))
        }
    }

    /// Continue running.
    pub(crate) async fn resume(&self) -> Result<()> {
        self.ensure_paused()?;
        self.call("Debugger.resume", json!({})).await?;
        Ok(())
    }

    /// Step over, into or out.
    pub(crate) async fn step(&self, step: Step) -> Result<()> {
        self.ensure_paused()?;
        let method = match step {
            Step::Over => "Debugger.stepOver",
            Step::Into => "Debugger.stepInto",
            Step::Out => "Debugger.stepOut",
        };
        {
            let mut state = self.state.lock();
            state.stepping = Some(step);
            state.skips = 0;
        }
        if let Err(error) = self.call(method, json!({})).await {
            self.state.lock().stepping = None;
            return Err(error.into());
        }
        Ok(())
    }

    /// Interrupt a running program at its next statement.
    pub(crate) async fn pause(&self) -> Result<()> {
        match self.core.state() {
            SessionState::Stopped => return Ok(()),
            SessionState::Running => {}
            _ => return self.ensure_started(),
        }
        {
            let mut state = self.state.lock();
            state.pause_requested = true;
            state.skips = 0;
        }
        if let Err(error) = self.call("Debugger.pause", json!({})).await {
            self.state.lock().pause_requested = false;
            return Err(error.into());
        }
        Ok(())
    }

    /// JavaScript runs on one thread.
    pub(crate) fn threads(&self) -> Result<Vec<DebugThread>> {
        self.ensure_started()?;
        Ok(vec![DebugThread {
            id: MAIN_THREAD,
            name: "Main thread".to_owned(),
        }])
    }

    /// The call stack, newest frame first.
    pub(crate) fn stack(&self) -> Result<Vec<StackFrame>> {
        self.ensure_paused()?;
        Ok(self.state.lock().frames.clone().unwrap_or_default())
    }

    /// The scopes of a stack frame.
    pub(crate) fn scopes(&self, frame: i64) -> Result<Vec<Scope>> {
        self.ensure_paused()?;
        let dialect = self.dialect();
        let mut state = self.state.lock();
        let call_frame = match state.frame_handles.get(&frame) {
            Some(FrameHandle::Call(call_frame)) => call_frame.clone(),
            // A frame of an asynchronous caller is gone; only its position
            // was recorded.
            Some(FrameHandle::Async) => return Ok(Vec::new()),
            None => return Err(stale()),
        };
        let chain = call_frame
            .get("scopeChain")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or_default();
        let mut scopes = Vec::new();
        let mut closures_seen = 0;
        let mut local_seen = false;
        for (index, scope) in chain.iter().enumerate() {
            let is_closure = scope.get("type").and_then(Value::as_str) == Some("closure");
            let (name, expensive) =
                convert::scope_label(scope, is_closure && closures_seen == 0, dialect);
            if is_closure {
                closures_seen += 1;
            }
            let Some(object_id) = scope
                .get("object")
                .and_then(|object| object.get("objectId"))
                .and_then(Value::as_str)
            else {
                continue;
            };
            let mut extras = Vec::new();
            if name == "Local" && !local_seen {
                local_seen = true;
                // The receiver and a pending return value belong to the
                // function's own scope, though the runtime lists them apart.
                if let Some(value) = call_frame.get("returnValue") {
                    extras.push(("Return value".to_owned(), value.clone()));
                }
                if let Some(this) = call_frame
                    .get("this")
                    .filter(|this| this.get("type").and_then(Value::as_str) != Some("undefined"))
                {
                    extras.push(("this".to_owned(), this.clone()));
                }
            }
            let variables_ref = state.handle(Handle::Scope {
                object_id: object_id.to_owned(),
                extras,
                frame,
                index,
            });
            scopes.push(Scope {
                name,
                variables_ref,
                expensive,
            });
        }
        Ok(scopes)
    }

    /// The children of a scope or object.
    pub(crate) async fn variables(&self, reference: i64) -> Result<Vec<Variable>> {
        self.ensure_started()?;
        let handle = self
            .state
            .lock()
            .handles
            .get(&reference)
            .cloned()
            .ok_or_else(stale)?;
        match handle {
            Handle::Scope {
                object_id,
                extras,
                frame,
                index,
            } => {
                let mut variables: Vec<Variable> = extras
                    .iter()
                    .map(|(name, value)| {
                        let expression = (name == "this").then(|| "this".to_owned());
                        self.remote_variable(name, value, expression)
                    })
                    .collect();
                let own = self.object_properties(&object_id, None, true).await?;
                let dirty = {
                    let mut state = self.state.lock();
                    state.scope_names.insert(
                        object_id.clone(),
                        own.iter().map(|variable| variable.name.clone()).collect(),
                    );
                    state.dirty
                };
                let own = if dirty {
                    self.refresh_scope(frame, index, own).await
                } else {
                    own
                };
                variables.extend(own);
                Ok(variables)
            }
            Handle::Object {
                object_id,
                expression,
                length,
            } => match length.and_then(|length| child_ranges(0, length)) {
                Some(ranges) => Ok(self.range_variables(&object_id, expression.as_deref(), ranges)),
                None => {
                    self.object_properties(&object_id, expression.as_deref(), false)
                        .await
                }
            },
            Handle::Range {
                object_id,
                expression,
                start,
                end,
            } => match child_ranges(start, end) {
                Some(ranges) => Ok(self.range_variables(&object_id, expression.as_deref(), ranges)),
                None => {
                    self.slice(&object_id, expression.as_deref(), start, end)
                        .await
                }
            },
            Handle::Getter {
                object_id,
                getter_id,
            } => {
                let value = self
                    .call_on(
                        &object_id,
                        "function(getter){return getter.call(this)}",
                        json!([{"objectId": getter_id}]),
                    )
                    .await?;
                Ok(vec![self.remote_variable("(value)", &value, None)])
            }
        }
    }

    /// Bring the variables of a scope up to date after the console ran
    /// code.
    ///
    /// The scope objects a runtime hands out when it pauses are snapshots:
    /// after `total = 40` in the console they still say what `total` was.
    /// The current values are read by evaluating the names in the frame.
    /// A name that an inner scope of the same frame also declares is left
    /// alone, because evaluating it would yield the inner variable.
    async fn refresh_scope(
        &self,
        frame: i64,
        index: usize,
        mut variables: Vec<Variable>,
    ) -> Vec<Variable> {
        let (call_frame_id, inner): (Option<String>, Vec<String>) = {
            let state = self.state.lock();
            match state.frame_handles.get(&frame) {
                Some(FrameHandle::Call(call_frame)) => (
                    call_frame
                        .get("callFrameId")
                        .and_then(Value::as_str)
                        .map(str::to_owned),
                    call_frame
                        .get("scopeChain")
                        .and_then(Value::as_array)
                        .map(|chain| {
                            chain
                                .iter()
                                .take(index)
                                .filter_map(|scope| {
                                    scope
                                        .get("object")
                                        .and_then(|object| object.get("objectId"))
                                        .and_then(Value::as_str)
                                        .map(str::to_owned)
                                })
                                .collect()
                        })
                        .unwrap_or_default(),
                ),
                _ => (None, Vec::new()),
            }
        };
        let Some(call_frame_id) = call_frame_id else {
            return variables;
        };
        let mut shadowed: Vec<String> = Vec::new();
        for object_id in inner {
            let known = self.state.lock().scope_names.get(&object_id).cloned();
            let names = match known {
                Some(names) => names,
                None => {
                    let Ok(listing) = self.get_properties(&object_id, true, false).await else {
                        return variables;
                    };
                    let names: Vec<String> = convert::properties(&listing, self.dialect(), false)
                        .into_iter()
                        .map(|property| property.name)
                        .collect();
                    self.state
                        .lock()
                        .scope_names
                        .insert(object_id.clone(), names.clone());
                    names
                }
            };
            shadowed.extend(names);
        }
        let names: Vec<String> = variables
            .iter()
            .map(|variable| variable.name.clone())
            .filter(|name| convert::is_identifier(name) && !shadowed.contains(name))
            .collect();
        if names.is_empty() {
            return variables;
        }
        // A name that cannot be read yet (a `let` before its declaration)
        // is simply left out.
        let reads: String = names
            .iter()
            .map(|name| format!("try{{r[{name:?}]={name}}}catch(e){{}}"))
            .collect();
        let mut params = json!({
            "callFrameId": call_frame_id,
            "expression": format!("(()=>{{const r=Object.create(null);{reads}return r}})()"),
            "objectGroup": OBJECT_GROUP,
            "returnByValue": false,
            "generatePreview": false,
        });
        match self.dialect() {
            Dialect::V8 => params["silent"] = json!(true),
            Dialect::WebKit => params["doNotPauseOnExceptionsAndMuteConsole"] = json!(true),
        }
        let Ok(response) = self.call("Debugger.evaluateOnCallFrame", params).await else {
            return variables;
        };
        if convert::evaluation_error(&response).is_some() {
            return variables;
        }
        let Some(current_id) = response.get("result").and_then(convert::object_id) else {
            return variables;
        };
        let Ok(listing) = self.get_properties(current_id, true, false).await else {
            return variables;
        };
        let current: HashMap<String, Value> = convert::properties(&listing, self.dialect(), false)
            .into_iter()
            .filter_map(|property| match property.value {
                PropertyValue::Known(value) if !property.hidden => Some((property.name, value)),
                _ => None,
            })
            .collect();
        for variable in &mut variables {
            if names.contains(&variable.name)
                && let Some(value) = current.get(&variable.name)
            {
                *variable =
                    self.remote_variable(&variable.name, value, Some(variable.name.clone()));
            }
        }
        variables
    }

    fn range_variables(
        &self,
        object_id: &str,
        expression: Option<&str>,
        ranges: Vec<(u64, u64)>,
    ) -> Vec<Variable> {
        let mut state = self.state.lock();
        ranges
            .into_iter()
            .map(|(start, end)| Variable {
                name: range_label(start, end),
                value: String::new(),
                type_name: None,
                variables_ref: state.handle(Handle::Range {
                    object_id: object_id.to_owned(),
                    expression: expression.map(str::to_owned),
                    start,
                    end,
                }),
                evaluate_name: None,
            })
            .collect()
    }

    /// The elements `start..end` of an array.
    async fn slice(
        &self,
        object_id: &str,
        expression: Option<&str>,
        start: u64,
        end: u64,
    ) -> Result<Vec<Variable>> {
        let piece = self
            .call_on(
                object_id,
                "function(start,end){const out=Object.create(null);for(let i=start;i<end&&i<this.length;i++)out[i]=this[i];return out}",
                json!([{"value": start}, {"value": end}]),
            )
            .await?;
        let Some(piece_id) = convert::object_id(&piece) else {
            return Ok(Vec::new());
        };
        let listing = self.get_properties(piece_id, true, false).await?;
        Ok(convert::properties(&listing, self.dialect(), false)
            .into_iter()
            .filter(|property| !property.hidden)
            .filter_map(|property| match property.value {
                PropertyValue::Known(value) => Some(self.remote_variable(
                    &property.name,
                    &value,
                    convert::member_expression(expression, &property.name),
                )),
                _ => None,
            })
            .collect())
    }

    /// Call a function with `this` bound to an object of the runtime and
    /// return what it returns.
    async fn call_on(&self, object_id: &str, declaration: &str, arguments: Value) -> Result<Value> {
        let mut params = json!({
            "objectId": object_id,
            "functionDeclaration": declaration,
            "arguments": arguments,
            "returnByValue": false,
            "generatePreview": true,
        });
        match self.dialect() {
            Dialect::V8 => {
                params["silent"] = json!(true);
                params["objectGroup"] = json!(OBJECT_GROUP);
            }
            Dialect::WebKit => {
                params["doNotPauseOnExceptionsAndMuteConsole"] = json!(true);
            }
        }
        let response = self.call("Runtime.callFunctionOn", params).await?;
        if let Some(message) = convert::evaluation_error(&response) {
            return Err(Error::other(message));
        }
        Ok(response.get("result").cloned().unwrap_or(Value::Null))
    }

    async fn get_properties(
        &self,
        object_id: &str,
        own: bool,
        accessors_only: bool,
    ) -> Result<Value> {
        let params = match self.dialect() {
            Dialect::V8 => json!({
                "objectId": object_id,
                "ownProperties": own,
                "accessorPropertiesOnly": accessors_only,
                "generatePreview": true,
            }),
            Dialect::WebKit => json!({
                "objectId": object_id,
                "ownProperties": own,
                "generatePreview": true,
            }),
        };
        Ok(self.call("Runtime.getProperties", params).await?)
    }

    /// The properties of an object as variables: its own, then accessors it
    /// inherits (shown lazily), then private fields and internal slots.
    async fn object_properties(
        &self,
        object_id: &str,
        expression: Option<&str>,
        is_scope: bool,
    ) -> Result<Vec<Variable>> {
        let dialect = self.dialect();
        let own = self.get_properties(object_id, true, false).await?;
        let mut properties = convert::properties(&own, dialect, false);
        if !is_scope && dialect == Dialect::V8 {
            // Getters defined by a class live on the prototype.
            if let Ok(inherited) = self.get_properties(object_id, false, true).await {
                let hidden_from = properties
                    .iter()
                    .position(|property| property.hidden)
                    .unwrap_or(properties.len());
                let known: Vec<String> = properties.iter().map(|p| p.name.clone()).collect();
                let extra: Vec<_> = convert::properties(&inherited, dialect, true)
                    .into_iter()
                    .filter(|property| !known.contains(&property.name))
                    .collect();
                properties.splice(hidden_from..hidden_from, extra);
            }
        }
        Ok(properties
            .into_iter()
            .map(|property| {
                let member = if property.hidden {
                    None
                } else if is_scope {
                    convert::is_identifier(&property.name).then(|| property.name.clone())
                } else {
                    convert::member_expression(expression, &property.name)
                };
                match property.value {
                    PropertyValue::Known(value) => {
                        self.remote_variable(&property.name, &value, member)
                    }
                    PropertyValue::Getter(getter) => {
                        let variables_ref = match convert::object_id(&getter) {
                            Some(getter_id) => self.state.lock().handle(Handle::Getter {
                                object_id: object_id.to_owned(),
                                getter_id: getter_id.to_owned(),
                            }),
                            None => 0,
                        };
                        Variable {
                            name: property.name,
                            value: "(…)".to_owned(),
                            type_name: Some("accessor".to_owned()),
                            variables_ref,
                            evaluate_name: member,
                        }
                    }
                    PropertyValue::Unavailable => Variable {
                        name: property.name,
                        value: "<value unavailable>".to_owned(),
                        type_name: None,
                        variables_ref: 0,
                        evaluate_name: None,
                    },
                }
            })
            .collect())
    }

    /// A variable for a value of the runtime, with a handle to its children
    /// when it has any.
    fn remote_variable(&self, name: &str, value: &Value, expression: Option<String>) -> Variable {
        let variables_ref = match convert::object_id(value) {
            Some(object_id) => self.state.lock().handle(Handle::Object {
                object_id: object_id.to_owned(),
                expression: expression.clone(),
                length: convert::indexed_length(value),
            }),
            None => 0,
        };
        Variable {
            name: name.to_owned(),
            value: convert::describe(value),
            type_name: convert::type_label(value),
            variables_ref,
            evaluate_name: expression,
        }
    }

    /// Evaluate `expression`, in `frame` if given. `context` is `repl`,
    /// `watch` or `hover`; hovers are evaluated without side effects where
    /// the runtime can guarantee that.
    pub(crate) async fn evaluate(
        &self,
        frame: Option<i64>,
        expression: &str,
        context: &str,
    ) -> Result<EvalResult> {
        self.ensure_started()?;
        let expression = expression.trim();
        if expression.is_empty() {
            return Err(Error::invalid("There is nothing to evaluate."));
        }
        let call_frame = match frame {
            Some(frame) => match self.state.lock().frame_handles.get(&frame) {
                Some(FrameHandle::Call(call_frame)) => call_frame
                    .get("callFrameId")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
                Some(FrameHandle::Async) => {
                    return Err(Error::unsupported(
                        "Expressions cannot be evaluated in the frame of an asynchronous caller.",
                    ));
                }
                None => return Err(stale()),
            },
            None => None,
        };
        let repl = context == "repl";
        let hover = context == "hover";
        let mut params = json!({
            "expression": expression,
            "objectGroup": OBJECT_GROUP,
            "includeCommandLineAPI": repl,
            "returnByValue": false,
            "generatePreview": true,
        });
        match self.dialect() {
            Dialect::V8 => {
                params["silent"] = json!(true);
                if hover {
                    params["throwOnSideEffect"] = json!(true);
                }
            }
            Dialect::WebKit => {
                params["doNotPauseOnExceptionsAndMuteConsole"] = json!(true);
            }
        }
        let method = match call_frame {
            Some(call_frame) => {
                params["callFrameId"] = json!(call_frame);
                "Debugger.evaluateOnCallFrame"
            }
            None => {
                if repl && self.dialect() == Dialect::V8 {
                    // Lets a console session redeclare `let` and `const`.
                    params["replMode"] = json!(true);
                }
                "Runtime.evaluate"
            }
        };
        let response = self
            .client
            .call(method, params, self.config.tunables.evaluate)
            .await?;
        if repl {
            // Whatever the console ran may have changed the program's
            // variables, also when it ended in an error.
            self.state.lock().dirty = true;
        }
        if let Some(message) = convert::evaluation_error(&response) {
            return Err(Error::other(message));
        }
        let value = response.get("result").cloned().unwrap_or(Value::Null);
        let variable = self.remote_variable("", &value, None);
        Ok(EvalResult {
            result: variable.value,
            type_name: variable.type_name,
            variables_ref: variable.variables_ref,
        })
    }

    /// Send a line to the program's standard input.
    pub(crate) async fn send_input(&self, text: &str) -> Result<()> {
        let failed = |error: std::io::Error| {
            Error::new(
                ErrorKind::Io,
                format!("The input could not be sent to the program: {error}"),
            )
        };
        let Some(process) = &self.process else {
            return Err(Error::unsupported(
                "The program's standard input is not connected to Quark.",
            ));
        };
        let mut stdin = process.stdin.lock().await;
        if text == END_OF_INPUT {
            // Closing the pipe is how a program reading to the end of its
            // input learns that there is no more.
            stdin.take();
            return Ok(());
        }
        let mut line = text.to_owned();
        if !line.ends_with('\n') {
            line.push('\n');
        }
        match stdin.as_mut() {
            Some(stdin) => {
                stdin.write_all(line.as_bytes()).await.map_err(failed)?;
                stdin.flush().await.map_err(failed)
            }
            None => Err(Error::unsupported(
                "The program's standard input is closed.",
            )),
        }
    }
}

/// The error for a frame or variable reference from before the last resume.
fn stale() -> Error {
    Error::not_found("This is no longer available: the program has run since it was shown.")
}

/// The file a script URL names: a `file://` URL, or — as some runtimes
/// report their scripts — a plain absolute path.
pub(crate) fn script_path(url: &str) -> Option<PathBuf> {
    if let Some(path) = util::file_url_to_path(url) {
        return Some(path);
    }
    let path = Path::new(url);
    (path.is_absolute() && !url.contains("://")).then(|| path.to_path_buf())
}

/// An identity for a file that survives different spellings of its path:
/// links resolved, and case folded where the file system ignores it.
fn file_key(path: &Path) -> String {
    util::path_key(&util::canonicalize(path).unwrap_or_else(|| path.to_path_buf()))
}

/// How a breakpoint names the script it belongs to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Locator {
    /// The script's exact URL.
    Url(String),
    /// A regular expression the script's URL must match.
    Regex(String),
}

/// How to name the script at `path` for a breakpoint before the runtime
/// has loaded it.
///
/// V8 reports file scripts by `file://` URL, which can be matched exactly.
/// Not so on Windows: the case of the drive letter varies there, and Node
/// names a TypeScript file it has stripped the types from by its bare path
/// (in a `sourceURL` comment), which a pattern made for the URL would never
/// match. WebKit runtimes report either a URL or the bare path. Where the
/// URL is not matched exactly, a pattern accepts both spellings.
pub(crate) fn locator_for(path: &Path, dialect: Dialect) -> Locator {
    let url = util::path_to_file_url(path).unwrap_or_else(|| path.to_string_lossy().into_owned());
    match dialect {
        Dialect::V8 if !cfg!(windows) => Locator::Url(url),
        Dialect::V8 | Dialect::WebKit => Locator::Regex(either_spelling(
            &url,
            &path.to_string_lossy(),
            cfg!(windows),
        )),
    }
}

/// A pattern for the two spellings of a script's address, its `file://` URL
/// and its bare path. With `fold_case` letters match in either case, as a
/// file system that ignores case needs it.
pub(crate) fn either_spelling(url: &str, path: &str, fold_case: bool) -> String {
    let part = |text: &str| {
        if fold_case {
            // Without its anchors, to combine the alternatives.
            let pattern = util::case_insensitive_url_regex(text);
            let pattern = pattern.strip_prefix('^').unwrap_or(&pattern);
            pattern.strip_suffix('$').unwrap_or(pattern).to_owned()
        } else {
            let mut pattern = String::new();
            for c in text.chars() {
                if "\\^$.*+?()[]{}|/-".contains(c) {
                    pattern.push('\\');
                }
                pattern.push(c);
            }
            pattern
        }
    };
    format!("^(?:{}|{})$", part(url), part(path))
}

/// The parameters of `Debugger.setBreakpointByUrl` for a breakpoint on the
/// zero-based `line`.
pub(crate) fn breakpoint_params(
    locator: &Locator,
    line: u32,
    condition: Option<String>,
    dialect: Dialect,
) -> Value {
    let mut params = json!({"lineNumber": line, "columnNumber": 0});
    match locator {
        Locator::Url(url) => params["url"] = json!(url),
        Locator::Regex(pattern) => params["urlRegex"] = json!(pattern),
    }
    if let Some(condition) = condition {
        match dialect {
            Dialect::V8 => params["condition"] = json!(condition),
            // WebKit groups a breakpoint's behaviour under `options`.
            Dialect::WebKit => params["options"] = json!({"condition": condition}),
        }
    }
    params
}

#[cfg(test)]
#[path = "session_tests.rs"]
mod tests;
