// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! A debug session run through a Debug Adapter Protocol server.
//!
//! The session owns the adapter process and everything started on its
//! behalf. Its life has three phases: the handshake (`initialize`, `launch`,
//! configuration, `configurationDone`), the run (events from the adapter on
//! one side, requests from the UI on the other), and the teardown, which
//! leaves no process behind however the session ends.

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
    io::{AsyncRead, AsyncWrite, AsyncWriteExt},
    process::{ChildStderr, ChildStdin, ChildStdout},
    sync::{mpsc, watch},
    task::JoinHandle,
};

use super::{
    client::{DapClient, Incoming},
    convert,
};
use crate::{
    adapters::AdapterKind,
    launch,
    process::{self, ProcessTree, TextFilter},
    pty::Pty,
    rpc::RequestError,
    session::{
        BreakpointStore, END_OF_INPUT, EndReason, SessionCore, child_ranges, frame_to_show,
        range_label, unverified,
    },
};

/// How many frames are fetched to find the place to show when the program
/// stops.
const STOP_FRAMES: u32 = 32;

/// How many frames a stack listing holds at most. A runaway recursion has
/// hundreds of thousands; the newest ones are the ones that matter.
const STACK_LIMIT: u32 = 512;

/// The first handle Quark makes up for a range of a large container. Adapter
/// references are 31-bit numbers, so the two can never collide.
const FIRST_RANGE_HANDLE: i64 = 1 << 40;

/// How long the various steps of a session may take.
#[derive(Debug, Clone)]
pub(crate) struct Tunables {
    /// An ordinary request: threads, stack, variables, stepping …
    pub(crate) request: Duration,
    /// The `initialize` request, which includes the adapter starting up.
    pub(crate) initialize: Duration,
    /// From `launch` until the adapter is ready to be configured, and again
    /// until it confirms the launch. Loading the symbols of a large program
    /// happens in here.
    pub(crate) launch: Duration,
    /// An `evaluate` request, which may run code in the debuggee.
    pub(crate) evaluate: Duration,
    /// The `terminate` request and the debuggee ending because of it.
    pub(crate) terminate: Duration,
    /// The `disconnect` request.
    pub(crate) disconnect: Duration,
    /// How long a process gets to exit by itself before it is killed.
    pub(crate) exit_grace: Duration,
    /// How long to wait for the last output of the debuggee once it exited.
    pub(crate) drain: Duration,
}

impl Default for Tunables {
    fn default() -> Self {
        Self {
            request: Duration::from_secs(15),
            initialize: Duration::from_secs(30),
            launch: Duration::from_secs(120),
            evaluate: Duration::from_secs(30),
            terminate: Duration::from_secs(2),
            disconnect: Duration::from_secs(3),
            exit_grace: Duration::from_secs(2),
            drain: Duration::from_millis(1500),
        }
    }
}

/// What a session needs to know about the run it drives.
#[derive(Debug, Clone)]
pub(crate) struct DapConfig {
    /// Which adapter is at the other end; a few of them need special care.
    pub(crate) kind: AdapterKind,
    /// The arguments of the `launch` request.
    pub(crate) launch_arguments: Value,
    /// Serve `runInTerminal` requests (and say so in `initialize`).
    pub(crate) run_in_terminal: bool,
    /// The user asked to stop at the program's entry.
    pub(crate) stop_on_entry: bool,
    /// The program is Rust: stop when it panics.
    pub(crate) rust: bool,
    /// Where relative source paths are looked up, and where `runInTerminal`
    /// commands run when the adapter names no directory.
    pub(crate) cwd: Option<PathBuf>,
    /// The workspace, whose frames are preferred when an exception stops the
    /// program deep inside a library.
    pub(crate) workspace_root: Option<PathBuf>,
    /// Timeouts.
    pub(crate) tunables: Tunables,
}

/// How to start an adapter process.
#[derive(Debug, Clone)]
pub(crate) struct AdapterCommand {
    /// The executable.
    pub(crate) program: PathBuf,
    /// Its arguments.
    pub(crate) args: Vec<OsString>,
    /// Its working directory.
    pub(crate) cwd: Option<PathBuf>,
    /// Variables to set on top of Quark's child environment.
    pub(crate) env: Vec<(String, String)>,
}

/// A running adapter process and its three pipes.
pub(crate) struct SpawnedAdapter {
    /// The process.
    pub(crate) child: ProcessTree,
    /// Where requests are written.
    pub(crate) stdin: ChildStdin,
    /// Where the adapter's messages are read.
    pub(crate) stdout: ChildStdout,
    /// Whatever the adapter prints for people.
    pub(crate) stderr: ChildStderr,
}

impl AdapterCommand {
    /// Start the adapter with its standard streams connected to pipes.
    pub(crate) fn spawn(&self) -> Result<SpawnedAdapter> {
        let mut command = quark_proc::tokio_command(&self.program);
        command
            .args(&self.args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if let Some(cwd) = self.cwd.as_deref().filter(|cwd| cwd.is_dir()) {
            command.current_dir(cwd);
        }
        for (name, value) in &self.env {
            command.env(name, value);
        }
        let mut child = ProcessTree::new(command.spawn().map_err(|error| {
            Error::new(
                ErrorKind::Io,
                format!("{} could not be started: {error}", self.program.display()),
            )
        })?);
        match (child.stdin.take(), child.stdout.take(), child.stderr.take()) {
            (Some(stdin), Some(stdout), Some(stderr)) => Ok(SpawnedAdapter {
                child,
                stdin,
                stdout,
                stderr,
            }),
            _ => Err(Error::other(format!(
                "{} started without its standard streams.",
                self.program.display()
            ))),
        }
    }
}

/// A way of resuming the debuggee for one step.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Step {
    /// Run to the next line, stepping over calls.
    Over,
    /// Step into the call on the current line.
    Into,
    /// Run until the current function returns.
    Out,
}

impl Step {
    fn command(self) -> &'static str {
        match self {
            Step::Over => "next",
            Step::Into => "stepIn",
            Step::Out => "stepOut",
        }
    }
}

/// What the adapter has told us so far, as far as the session's life cycle
/// is concerned.
#[derive(Debug, Clone, Default)]
struct Progress {
    /// The `initialized` event arrived: the adapter accepts configuration.
    initialized: bool,
    /// An `exited` event arrived.
    exited: bool,
    /// The `terminated` event arrived: debugging is over.
    terminated: bool,
    /// The adapter's output ended.
    closed: bool,
}

/// The last stop reported to the UI, kept to restore it when a resume
/// request is refused.
#[derive(Debug, Clone)]
struct LastStop {
    reason: String,
    description: Option<String>,
    thread: Option<i64>,
    frame: Option<StackFrame>,
}

struct RunState {
    capabilities: Value,
    /// The launch was confirmed, or the adapter reported a process.
    debuggee_started: bool,
    /// The exit code from the `exited` event.
    exit_code: Option<i32>,
    /// Quark is ending the session: what the adapter reports about the
    /// debuggee's end from now on is its own doing and not to be trusted.
    ending: bool,
    first_stop_seen: bool,
    /// Counts every `stopped` event.
    stop_epoch: u64,
    stopped_thread: Option<i64>,
    last_stop: Option<LastStop>,
    /// Adapter ids of the function breakpoints on the Rust panic hook.
    panic_breakpoints: Vec<i64>,
    /// Named and indexed child counts announced for variable references.
    counts: HashMap<i64, (u64, u64)>,
    /// Quark's handles for ranges of large containers:
    /// `(adapter reference, start, end)`.
    ranges: HashMap<i64, (i64, u64, u64)>,
    next_range: i64,
    /// Whether a source path names a file the editor can open, and how the
    /// editor spells it.
    sources: HashMap<String, Option<String>>,
    /// Why the adapter's output ended, when it was not a clean end.
    close_error: Option<String>,
}

impl RunState {
    /// Forget everything that is only valid while the program is stopped.
    fn forget_stop(&mut self) {
        self.counts.clear();
        self.ranges.clear();
        self.stopped_thread = None;
    }
}

struct Tracked {
    /// The adapter's id for the breakpoint, to follow later changes.
    id: Option<i64>,
    status: BreakpointStatus,
}

#[derive(Default)]
struct BreakpointSync {
    /// The adapter accepts breakpoints (the configuration phase began).
    ready: bool,
    /// What was sent for each file, by the editor's path.
    files: BTreeMap<String, Vec<Tracked>>,
    /// What the UI was last told about each file.
    reported: BTreeMap<String, Vec<BreakpointStatus>>,
}

/// A command run for the adapter in answer to `runInTerminal`.
struct Terminal {
    child: ProcessTree,
}

/// Remembers the end of what the adapter printed, to explain a crash, and
/// passes it on to the console — until Quark has told the adapter to go.
/// What an adapter prints while it shuts down is about itself, not about
/// the user's program: debugpy, for one, logs a traceback when the request
/// to disconnect reaches it while it is closing the session on its own.
struct Tail {
    kept: Arc<Mutex<String>>,
    leaving: Arc<AtomicBool>,
}

impl TextFilter for Tail {
    fn push(&mut self, text: &str) -> String {
        const KEEP: usize = 2000;
        let mut tail = self.kept.lock();
        tail.push_str(text);
        if tail.len() > KEEP {
            let mut cut = tail.len() - KEEP;
            while !tail.is_char_boundary(cut) {
                cut += 1;
            }
            tail.drain(..cut);
        }
        if self.leaving.load(Ordering::Relaxed) {
            String::new()
        } else {
            text.to_owned()
        }
    }

    fn finish(&mut self) -> String {
        String::new()
    }
}

/// A debug session driven through a debug adapter.
pub(crate) struct DapSession {
    core: Arc<SessionCore>,
    store: Arc<BreakpointStore>,
    config: DapConfig,
    client: DapClient,
    progress: watch::Sender<Progress>,
    run: Mutex<RunState>,
    breakpoints: tokio::sync::Mutex<BreakpointSync>,
    adapter: tokio::sync::Mutex<Option<ProcessTree>>,
    terminals: tokio::sync::Mutex<Vec<Terminal>>,
    /// Standard input of the command last run for the adapter.
    terminal_input: tokio::sync::Mutex<Option<ChildStdin>>,
    /// Tasks forwarding the output of `runInTerminal` commands.
    terminal_pumps: Mutex<Vec<JoinHandle<()>>>,
    /// The task forwarding what the adapter prints on standard error.
    stderr_pump: Mutex<Option<JoinHandle<()>>>,
    /// The task forwarding what an adapter that speaks the protocol
    /// elsewhere prints on standard output.
    stdout_pump: Mutex<Option<JoinHandle<()>>>,
    stderr_tail: Arc<Mutex<String>>,
    /// Quark has told the adapter to disconnect: what it prints from now on
    /// is kept for a crash report, and no longer shown.
    leaving: Arc<AtomicBool>,
    /// The terminal the debuggee runs on, when Quark provides one.
    pty: Option<Pty>,
    pty_reader: Mutex<Option<JoinHandle<()>>>,
    events: Mutex<Option<JoinHandle<()>>>,
}

/// The connection to an adapter, with what belongs to it.
pub(crate) struct AdapterLink<R, W> {
    /// Where the adapter's messages are read.
    pub(crate) reader: R,
    /// Where requests are written.
    pub(crate) writer: W,
    /// The adapter's process, when Quark started it.
    pub(crate) child: Option<ProcessTree>,
    /// The adapter's standard error.
    pub(crate) stderr: Option<ChildStderr>,
    /// The adapter's standard input, when the protocol does not run over
    /// it: Delve talks through a socket and hands its own input on to the
    /// program it starts, so this is where the program is given input.
    pub(crate) input: Option<ChildStdin>,
    /// The adapter's standard output, likewise: whatever arrives there is
    /// shown as the program's.
    pub(crate) output: Option<ChildStdout>,
    /// The terminal the debuggee will run on, when Quark provides one.
    pub(crate) pty: Option<Pty>,
}

impl DapSession {
    /// Take charge of an adapter.
    ///
    /// Must be called inside a Tokio runtime: the tasks that listen to the
    /// adapter are spawned here.
    pub(crate) fn start<R, W>(
        core: Arc<SessionCore>,
        store: Arc<BreakpointStore>,
        config: DapConfig,
        link: AdapterLink<R, W>,
    ) -> Arc<DapSession>
    where
        R: AsyncRead + Send + Unpin + 'static,
        W: AsyncWrite + Send + Unpin + 'static,
    {
        let AdapterLink {
            reader,
            writer,
            child,
            stderr,
            input,
            output,
            pty,
        } = link;
        let (client, incoming) = DapClient::connect(reader, writer);
        let stderr_tail = Arc::new(Mutex::new(String::new()));
        let leaving = Arc::new(AtomicBool::new(false));
        let stderr_pump = stderr.map(|stderr| {
            process::pump_output(
                stderr,
                core.clone(),
                OutputCategory::Console,
                Some(Box::new(Tail {
                    kept: stderr_tail.clone(),
                    leaving: leaving.clone(),
                })),
            )
        });
        let stdout_pump = output
            .map(|output| process::pump_output(output, core.clone(), OutputCategory::Stdout, None));
        let pty_reader = pty.as_ref().map(|pty| pty.spawn_reader(core.clone()));
        let session = Arc::new(DapSession {
            core,
            store,
            config,
            client,
            progress: watch::channel(Progress::default()).0,
            run: Mutex::new(RunState {
                capabilities: json!({}),
                debuggee_started: false,
                exit_code: None,
                ending: false,
                first_stop_seen: false,
                stop_epoch: 0,
                stopped_thread: None,
                last_stop: None,
                panic_breakpoints: Vec::new(),
                counts: HashMap::new(),
                ranges: HashMap::new(),
                next_range: FIRST_RANGE_HANDLE,
                sources: HashMap::new(),
                close_error: None,
            }),
            breakpoints: tokio::sync::Mutex::new(BreakpointSync::default()),
            adapter: tokio::sync::Mutex::new(child),
            terminals: tokio::sync::Mutex::new(Vec::new()),
            terminal_input: tokio::sync::Mutex::new(input),
            terminal_pumps: Mutex::new(Vec::new()),
            stderr_pump: Mutex::new(stderr_pump),
            stdout_pump: Mutex::new(stdout_pump),
            stderr_tail,
            leaving,
            pty,
            pty_reader: Mutex::new(pty_reader),
            events: Mutex::new(None),
        });
        let events = tokio::spawn(session.clone().listen(incoming));
        *session.events.lock() = Some(events);
        session
    }

    fn tunables(&self) -> &Tunables {
        &self.config.tunables
    }

    fn capabilities(&self) -> Value {
        self.run.lock().capabilities.clone()
    }

    fn supports(&self, capability: &str) -> bool {
        self.run
            .lock()
            .capabilities
            .get(capability)
            .and_then(Value::as_bool)
            .unwrap_or(false)
    }

    // ------------------------------------------------------------------
    // Life cycle
    // ------------------------------------------------------------------

    /// Send `initialize` and remember what the adapter can do.
    ///
    /// Fails when the adapter does not answer, which is the moment to try
    /// another one: nothing has been shown to the user yet.
    pub(crate) async fn initialize(&self) -> std::result::Result<(), RequestError> {
        let arguments = launch::initialize_arguments(self.config.kind, self.config.run_in_terminal);
        let capabilities = self
            .client
            .request("initialize", Some(arguments), self.tunables().initialize)
            .await?;
        if capabilities.is_object() {
            self.run.lock().capabilities = capabilities;
        }
        Ok(())
    }

    /// The end of what the adapter printed on standard error.
    pub(crate) fn stderr_tail(&self) -> String {
        self.stderr_tail.lock().trim().to_owned()
    }

    /// Launch the program and stay with the session until it is over.
    ///
    /// Call after [`DapSession::initialize`] succeeded. Emits everything up
    /// to and including `Exited`; the caller emits `Ended`.
    pub(crate) async fn run(&self) {
        let reason = tokio::select! {
            biased;
            outcome = self.configure_and_launch() => match outcome {
                Ok(()) => self.next_end().await,
                // The connection went away under the handshake: the reason
                // is whatever ended it.
                Err(RequestError::Closed) => self.next_end().await,
                Err(error) => EndReason::Failed(error.to_string()),
            },
            reason = self.next_end() => reason,
        };
        self.core.request_end(reason.clone());
        // A stop requested by the user while something else went wrong is
        // still a stop requested by the user.
        let reason = self.core.end_reason().unwrap_or(reason);
        self.teardown(reason).await;
    }

    /// Give up on an adapter that never got as far as answering
    /// `initialize`: stop its process without reporting anything.
    pub(crate) async fn abandon(&self) {
        self.run.lock().ending = true;
        self.stop_processes(false).await;
    }

    /// Wait for the first thing that ends the session.
    async fn next_end(&self) -> EndReason {
        let mut progress = self.progress.subscribe();
        loop {
            {
                let seen = progress.borrow_and_update();
                if seen.terminated || (seen.closed && seen.exited) {
                    return EndReason::Finished;
                }
                if seen.closed {
                    return EndReason::Disconnected;
                }
            }
            tokio::select! {
                reason = self.core.wait_end() => return reason,
                changed = progress.changed() => {
                    if changed.is_err() {
                        return EndReason::Disconnected;
                    }
                }
            }
        }
    }

    /// The handshake after `initialize`: `launch`, wait for `initialized`,
    /// configure, `configurationDone`, and the launch response — which GDB
    /// and debugpy only send after `configurationDone`, and other adapters
    /// before `initialized`.
    async fn configure_and_launch(&self) -> std::result::Result<(), RequestError> {
        let tunables = self.tunables();
        let launch_failed = |error: RequestError| match error {
            RequestError::Failed(message) => RequestError::Failed(format!(
                "The debugger could not start the program: {message}"
            )),
            other => other,
        };

        let mut launch = Some(
            self.client
                .begin("launch", Some(self.config.launch_arguments.clone()))
                .await?,
        );
        let deadline = tokio::time::Instant::now() + tunables.launch;
        let mut progress = self.progress.subscribe();
        loop {
            if progress.borrow_and_update().initialized {
                break;
            }
            tokio::select! {
                changed = progress.changed() => {
                    if changed.is_err() {
                        return Err(RequestError::Closed);
                    }
                }
                response = async {
                    match launch.as_mut() {
                        Some(pending) => pending.ready().await,
                        None => std::future::pending().await,
                    }
                } => {
                    // Answered before `initialized`: a failure ends the
                    // launch here, a success is simply noted.
                    launch = None;
                    response.map_err(launch_failed)?;
                }
                _ = tokio::time::sleep_until(deadline) => {
                    return Err(RequestError::Failed(format!(
                        "The debugger was not ready to start the program after {}.",
                        crate::rpc::describe(tunables.launch)
                    )));
                }
            }
        }

        self.sync_all_breakpoints().await;
        self.set_panic_breakpoint().await;
        self.set_entry_breakpoint().await;
        self.set_exception_breakpoints().await;
        if self.supports("supportsConfigurationDoneRequest") {
            // This request is what lets the program run: GDB and debugpy
            // start it now and confirm both this and the launch only
            // afterwards, by which time the program may have printed its
            // first lines. It counts as running from here, so that its
            // output never overtakes the news that it runs.
            self.core.set_running(None);
            self.client
                .request("configurationDone", None, tunables.request)
                .await
                .map_err(|error| match error {
                    RequestError::Failed(message) => RequestError::Failed(format!(
                        "The debugger rejected its configuration: {message}"
                    )),
                    other => other,
                })?;
        }
        if let Some(pending) = launch {
            pending.wait(tunables.launch).await.map_err(launch_failed)?;
        }
        self.run.lock().debuggee_started = true;
        self.core.set_running(None);
        Ok(())
    }

    /// End the session for `reason`: report what there is to report, shut
    /// the adapter down, and make sure every process is gone.
    async fn teardown(&self, reason: EndReason) {
        let (exit_code, started) = {
            let mut run = self.run.lock();
            run.ending = true;
            (run.exit_code, run.debuggee_started)
        };
        let finished = reason == EndReason::Finished;
        match &reason {
            EndReason::Failed(message) => self.core.error(message.clone()),
            EndReason::Disconnected => self.core.error(self.crash_report()),
            EndReason::Finished | EndReason::Stopped => {}
        }

        if finished {
            // The program ended by itself: everything it printed is shown
            // before its exit is announced.
            let code = self.final_exit_code().await;
            self.drain_debuggee_output().await;
            self.core.exited(code);
        } else if reason == EndReason::Stopped
            && started
            && !self.client.is_closed()
            && !self.progress.borrow().terminated
            && self.supports("supportsTerminateRequest")
        {
            // Give the debuggee the chance to end cleanly before the
            // debugger is disconnected.
            let terminate = self
                .client
                .request(
                    "terminate",
                    Some(json!({"restart": false})),
                    self.tunables().terminate,
                )
                .await;
            if terminate.is_ok() {
                let _ = tokio::time::timeout(
                    self.tunables().terminate,
                    self.wait_progress(|p| p.terminated || p.exited || p.closed),
                )
                .await;
            }
        }

        self.stop_processes(true).await;

        if !finished {
            self.drain_debuggee_output().await;
            if started {
                // An exit code the program produced on its own before the
                // session was stopped is real; anything later is not.
                self.core.exited(exit_code);
            }
        }
    }

    /// The exit code to report for a program that ended by itself.
    async fn final_exit_code(&self) -> Option<i32> {
        if !self.progress.borrow().exited {
            // `terminated` sometimes overtakes `exited`.
            let _ = tokio::time::timeout(
                Duration::from_millis(300),
                self.wait_progress(|p| p.exited || p.closed),
            )
            .await;
        }
        let code = self.run.lock().exit_code;
        if self.config.kind == AdapterKind::Gdb && code == Some(0) && !self.client.is_closed() {
            // GDB reports 0 for a program that was killed by a signal. The
            // convenience variable `$_exitsignal` knows better.
            let signal = self
                .client
                .request(
                    "evaluate",
                    Some(json!({"expression": "$_exitsignal", "context": "watch"})),
                    Duration::from_secs(2),
                )
                .await
                .ok()
                .and_then(|body| body.get("result")?.as_str()?.trim().parse::<i64>().ok());
            if let Some(signal) = signal {
                let name = if cfg!(target_os = "linux") {
                    convert::linux_signal_name(signal)
                } else {
                    None
                };
                self.core.output(
                    OutputCategory::Console,
                    match name {
                        Some(name) => {
                            format!("The program was terminated by signal {signal} ({name}).\n")
                        }
                        None => format!("The program was terminated by signal {signal}.\n"),
                    },
                );
                return None;
            }
        }
        code
    }

    /// Let everything the debuggee printed reach the console.
    async fn drain_debuggee_output(&self) {
        let limit = self.tunables().drain;
        if let Some(pty) = &self.pty {
            pty.settle();
        }
        let reader = self.pty_reader.lock().take();
        if let Some(mut reader) = reader
            && tokio::time::timeout(limit, &mut reader).await.is_err()
        {
            reader.abort();
        }
        let pumps = std::mem::take(&mut *self.terminal_pumps.lock());
        process::drain_pumps(pumps, limit).await;
    }

    /// Shut the adapter down and stop every process of the session.
    ///
    /// With `polite` the adapter is first asked to disconnect and terminate
    /// the debuggee; either way it is killed, with its descendants, if it
    /// has not exited after a grace period.
    async fn stop_processes(&self, polite: bool) {
        let tunables = self.tunables();
        if polite && !self.client.is_closed() {
            // From here on the adapter talks about its own end. An adapter
            // that is gone already (it crashed) is not asked, and what it
            // still has to say is shown.
            self.leaving.store(true, Ordering::Relaxed);
            let _ = self
                .client
                .request(
                    "disconnect",
                    Some(json!({"restart": false, "terminateDebuggee": true})),
                    tunables.disconnect,
                )
                .await;
        }
        // The end of its input is the order to exit for every adapter.
        self.client.close().await;
        if let Some(mut child) = self.adapter.lock().await.take()
            && process::wait_child(&mut child, tunables.exit_grace)
                .await
                .is_none()
        {
            process::stop_child(&mut child, tunables.exit_grace).await;
        }
        self.terminal_input.lock().await.take();
        let terminals: Vec<Terminal> = self.terminals.lock().await.drain(..).collect();
        for mut terminal in terminals {
            // A launcher exits on its own once its debuggee is gone.
            if process::wait_child(&mut terminal.child, Duration::from_millis(300))
                .await
                .is_none()
            {
                process::stop_child(&mut terminal.child, tunables.exit_grace).await;
            }
        }
        let pumps: Vec<JoinHandle<()>> = [
            self.stderr_pump.lock().take(),
            self.stdout_pump.lock().take(),
        ]
        .into_iter()
        .flatten()
        .collect();
        if !pumps.is_empty() {
            process::drain_pumps(pumps, Duration::from_millis(500)).await;
        }
        // With the adapter gone nothing more will arrive; an in-memory
        // adapter in tests may never hang up, so the listener is stopped.
        let events = self.events.lock().take();
        if let Some(mut events) = events
            && tokio::time::timeout(Duration::from_millis(500), &mut events)
                .await
                .is_err()
        {
            events.abort();
        }
    }

    /// What to tell the user when the adapter vanished.
    fn crash_report(&self) -> String {
        let mut report = String::from("The debugger exited unexpectedly.");
        if let Some(error) = self.run.lock().close_error.clone() {
            report.push_str(&format!(" ({error})"));
        }
        let tail = self.stderr_tail();
        if !tail.is_empty() {
            report.push('\n');
            report.push_str(&tail);
        }
        report
    }

    async fn wait_progress(&self, done: impl Fn(&Progress) -> bool) {
        let mut progress = self.progress.subscribe();
        loop {
            if done(&progress.borrow_and_update()) {
                return;
            }
            if progress.changed().await.is_err() {
                return;
            }
        }
    }

    // ------------------------------------------------------------------
    // Messages from the adapter
    // ------------------------------------------------------------------

    /// Handle everything the adapter sends, in order, until its output ends.
    async fn listen(self: Arc<Self>, mut incoming: mpsc::UnboundedReceiver<Incoming>) {
        while let Some(message) = incoming.recv().await {
            match message {
                Incoming::Event { event, body } => self.on_event(&event, &body).await,
                Incoming::Request {
                    seq,
                    command,
                    arguments,
                } => self.on_reverse_request(seq, &command, &arguments).await,
                Incoming::Closed { error } => {
                    self.run.lock().close_error = error;
                    self.progress.send_modify(|progress| progress.closed = true);
                    break;
                }
            }
        }
    }

    async fn on_event(&self, event: &str, body: &Value) {
        match event {
            "initialized" => self
                .progress
                .send_modify(|progress| progress.initialized = true),
            "output" => self.on_output(body),
            "stopped" => self.on_stopped(body).await,
            "continued" => {
                if self.core.state() == SessionState::Stopped {
                    self.run.lock().forget_stop();
                    self.core
                        .set_running(body.get("threadId").and_then(Value::as_i64));
                }
            }
            "breakpoint" => self.on_breakpoint_changed(body).await,
            "process" => self.run.lock().debuggee_started = true,
            "exited" => {
                {
                    let mut run = self.run.lock();
                    if !run.ending {
                        run.exit_code = body
                            .get("exitCode")
                            .and_then(Value::as_i64)
                            .and_then(|code| i32::try_from(code).ok());
                    }
                }
                self.progress.send_modify(|progress| progress.exited = true);
            }
            "terminated" => self
                .progress
                .send_modify(|progress| progress.terminated = true),
            "capabilities" => {
                if let Some(update) = body.get("capabilities").and_then(Value::as_object) {
                    let mut run = self.run.lock();
                    if let Some(capabilities) = run.capabilities.as_object_mut() {
                        for (name, value) in update {
                            capabilities.insert(name.clone(), value.clone());
                        }
                    }
                }
            }
            // `thread`, `module`, `loadedSource`, progress reports and
            // adapter-specific events need no reaction: the UI asks for
            // threads when it wants them.
            _ => {}
        }
    }

    fn on_output(&self, body: &Value) {
        let Some(text) = body.get("output").and_then(Value::as_str) else {
            return;
        };
        let raw = body.get("category").and_then(Value::as_str);
        let Some(mut category) = convert::output_category(raw) else {
            return;
        };
        if self.config.kind == AdapterKind::Gdb && raw == Some("stdout") {
            // GDB sends its own chatter through the channel meant for the
            // program's output.
            if !text.trim().is_empty() && text.lines().all(convert::is_gdb_noise) {
                return;
            }
            if self.pty.is_some() {
                // The program writes to Quark's terminal, so whatever comes
                // this way is the debugger speaking.
                if text.trim().is_empty() {
                    return;
                }
                category = OutputCategory::Console;
            }
        }
        if category == OutputCategory::Console && self.leaving.load(Ordering::Relaxed) {
            // Told to disconnect, the adapter talks about its own end
            // ("Detaching"), which is not news about the program.
            return;
        }
        if self.config.kind == AdapterKind::Delve
            && raw == Some("stdout")
            && !self.progress.borrow().initialized
        {
            // Delve reports what it builds through the channel meant for
            // the program's output; the program itself only runs once the
            // session is configured.
            category = OutputCategory::Console;
        }
        if self.config.kind == AdapterKind::Gdb && raw == Some("console") && !text.ends_with('\n') {
            // GDB prints the message of a log point without ending the line.
            self.core.output(category, format!("{text}\n"));
            return;
        }
        self.core.output(category, text);
    }

    async fn on_stopped(&self, body: &Value) {
        let stop = convert::stop(body);
        let (first, epoch) = {
            let mut run = self.run.lock();
            run.forget_stop();
            run.stop_epoch += 1;
            let first = !run.first_stop_seen;
            run.first_stop_seen = true;
            (first, run.stop_epoch)
        };
        let thread = match stop.thread {
            Some(thread) => Some(thread),
            None => self
                .threads()
                .await
                .ok()
                .and_then(|threads| threads.first().map(|t| t.id)),
        };
        let frames = match thread {
            Some(thread) => self.frames(thread, STOP_FRAMES).await.unwrap_or_default(),
            None => Vec::new(),
        };

        let mut reason = stop.reason.clone();
        let mut description = stop.description.clone();
        let hit_panic = {
            let run = self.run.lock();
            stop.hit_breakpoints
                .iter()
                .any(|id| run.panic_breakpoints.contains(id))
        };
        let hit_ours = if stop.hit_breakpoints.is_empty() {
            false
        } else {
            let sync = self.breakpoints.lock().await;
            sync.files.values().flatten().any(|tracked| {
                tracked
                    .id
                    .is_some_and(|id| stop.hit_breakpoints.contains(&id))
            })
        };
        if hit_panic {
            reason = "exception".to_owned();
            description = Some("The program panicked.".to_owned());
        } else if first
            && self.config.stop_on_entry
            && !hit_ours
            && matches!(
                reason.as_str(),
                "entry" | "breakpoint" | "function breakpoint" | "step"
            )
        {
            // GDB stops in `main` with a temporary breakpoint of its own,
            // and for Delve Quark sets one (see `set_entry_breakpoint`).
            reason = "entry".to_owned();
            description = None;
        } else if reason == "signal" && self.config.kind == AdapterKind::Gdb {
            if let Some((name, text)) = self.gdb_stop_signal().await {
                let (kind, text) = convert::signal_stop(&name, &text);
                reason = kind.to_owned();
                description = Some(text);
            }
        } else if reason == "exception"
            && description.is_none()
            && self.supports("supportsExceptionInfoRequest")
            && let Some(thread) = thread
        {
            description = self
                .client
                .request(
                    "exceptionInfo",
                    Some(json!({"threadId": thread})),
                    self.tunables().request,
                )
                .await
                .ok()
                .and_then(|body| convert::exception_description(&body));
        }

        let prefer_workspace = matches!(reason.as_str(), "exception" | "signal");
        let frame = frame_to_show(
            &frames,
            self.config.workspace_root.as_deref(),
            prefer_workspace,
        );
        {
            let mut run = self.run.lock();
            if run.stop_epoch != epoch {
                // Another stop was reported in the meantime; it wins.
                return;
            }
            run.stopped_thread = thread;
            run.last_stop = Some(LastStop {
                reason: reason.clone(),
                description: description.clone(),
                thread,
                frame: frame.clone(),
            });
        }
        self.core.set_stopped(&reason, description, thread, frame);
    }

    /// Ask GDB which signal stopped the program; its `stopped` event does
    /// not say.
    async fn gdb_stop_signal(&self) -> Option<(String, String)> {
        let body = self
            .client
            .request(
                "evaluate",
                Some(json!({"expression": "info program", "context": "repl"})),
                self.tunables().request,
            )
            .await
            .ok()?;
        convert::gdb_stop_signal(body.get("result")?.as_str()?)
    }

    async fn on_breakpoint_changed(&self, body: &Value) {
        if body.get("reason").and_then(Value::as_str) == Some("removed") {
            return;
        }
        let Some(breakpoint) = body.get("breakpoint") else {
            return;
        };
        let Some(id) = breakpoint.get("id").and_then(Value::as_i64) else {
            return;
        };
        let mut sync = self.breakpoints.lock().await;
        let mut changed = None;
        for (path, tracked) in sync.files.iter_mut() {
            if let Some(entry) = tracked.iter_mut().find(|entry| entry.id == Some(id)) {
                let mut status =
                    convert::breakpoint_status(entry.status.requested_line, breakpoint);
                if breakpoint.get("line").is_none() {
                    // An update that only changes the verification keeps
                    // the line the breakpoint was known to be on.
                    status.line = entry.status.line;
                }
                entry.status = status;
                changed = Some(path.clone());
                break;
            }
        }
        if let Some(path) = changed {
            let statuses: Vec<BreakpointStatus> = sync
                .files
                .get(&path)
                .map(|tracked| tracked.iter().map(|entry| entry.status.clone()).collect())
                .unwrap_or_default();
            self.report_breakpoints(&mut sync, &path, statuses);
        }
    }

    async fn on_reverse_request(&self, seq: i64, command: &str, arguments: &Value) {
        let outcome = match command {
            "runInTerminal" if self.config.run_in_terminal => self.run_in_terminal(arguments).await,
            "runInTerminal" => Err("Quark does not run commands for this debugger.".to_owned()),
            // Child sessions (debugpy's subprocesses) are declined: the
            // parent session carries on without them.
            "startDebugging" => {
                Err("Quark does not support debugging child processes yet.".to_owned())
            }
            other => Err(format!("Quark does not support the `{other}` request.")),
        };
        let _ = self.client.respond(seq, command, outcome).await;
    }

    /// Run a command for the adapter with its standard streams on pipes:
    /// its output goes to the debug console, and the console's input to it.
    async fn run_in_terminal(&self, arguments: &Value) -> std::result::Result<Value, String> {
        let args: Vec<String> = arguments
            .get("args")
            .and_then(Value::as_array)
            .map(|args| {
                args.iter()
                    .filter_map(|arg| arg.as_str().map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default();
        let Some((program, rest)) = args.split_first() else {
            return Err("The debugger asked to run an empty command.".to_owned());
        };
        let mut command = quark_proc::tokio_command(program);
        command
            .args(rest)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let cwd = arguments
            .get("cwd")
            .and_then(Value::as_str)
            .filter(|cwd| !cwd.is_empty())
            .map(PathBuf::from)
            .or_else(|| self.config.cwd.clone());
        if let Some(cwd) = cwd.filter(|cwd| cwd.is_dir()) {
            command.current_dir(cwd);
        }
        if let Some(env) = arguments.get("env").and_then(Value::as_object) {
            for (name, value) in env {
                match value {
                    Value::String(value) => {
                        command.env(name, value);
                    }
                    Value::Null => {
                        command.env_remove(name);
                    }
                    other => {
                        command.env(name, other.to_string());
                    }
                }
            }
        }
        let mut child = ProcessTree::new(command.spawn().map_err(|error| {
            let message = format!("{program} could not be started: {error}");
            self.core.request_end(EndReason::Failed(message.clone()));
            message
        })?);
        let pid = child.id();
        {
            let mut pumps = self.terminal_pumps.lock();
            if let Some(stdout) = child.stdout.take() {
                pumps.push(process::pump_output(
                    stdout,
                    self.core.clone(),
                    OutputCategory::Stdout,
                    None,
                ));
            }
            if let Some(stderr) = child.stderr.take() {
                pumps.push(process::pump_output(
                    stderr,
                    self.core.clone(),
                    OutputCategory::Stderr,
                    None,
                ));
            }
        }
        *self.terminal_input.lock().await = child.stdin.take();
        self.terminals.lock().await.push(Terminal { child });
        self.run.lock().debuggee_started = true;
        Ok(match pid {
            Some(pid) => json!({"processId": pid}),
            None => json!({}),
        })
    }

    // ------------------------------------------------------------------
    // Breakpoints
    // ------------------------------------------------------------------

    /// Apply the stored breakpoints of `path` to this session.
    ///
    /// Before the adapter accepts breakpoints they are reported unverified;
    /// the session sends them all once it does.
    pub(crate) async fn set_breakpoints(&self, path: &str) -> Vec<BreakpointStatus> {
        let mut sync = self.breakpoints.lock().await;
        // Read under the lock: whoever gets here last sends the latest list.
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
        // Taken after `ready` is set, under the lock: a change made from now
        // on is sent by `set_breakpoints`, one made before is in here.
        for (path, wanted) in self.store.snapshot() {
            self.sync_file(&mut sync, &path, &wanted).await;
        }
    }

    async fn sync_file(
        &self,
        sync: &mut BreakpointSync,
        path: &str,
        wanted: &[SourceBreakpoint],
    ) -> Vec<BreakpointStatus> {
        if wanted.is_empty() && !sync.files.contains_key(path) {
            return Vec::new();
        }
        let (requests, statuses) = convert::plan_breakpoints(wanted, &self.capabilities());
        let mut tracked: Vec<Tracked> = statuses
            .into_iter()
            .map(|status| Tracked { id: None, status })
            .collect();
        let name = Path::new(path)
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| path.to_owned());
        let lines: Vec<&Value> = requests
            .iter()
            .filter_map(|(_, request)| request.get("line"))
            .collect();
        let arguments = json!({
            "source": {"name": name, "path": self.core.paths.to_debugger(path)},
            "breakpoints": requests.iter().map(|(_, request)| request).collect::<Vec<_>>(),
            "lines": lines,
            "sourceModified": false,
        });
        match self
            .client
            .request("setBreakpoints", Some(arguments), self.tunables().request)
            .await
        {
            Ok(body) => {
                let reported = body.get("breakpoints").and_then(Value::as_array);
                for (position, (index, _)) in requests.iter().enumerate() {
                    // Invariant: `index` comes from enumerating `wanted`, and
                    // `tracked` has one entry per wanted breakpoint.
                    if let Some(breakpoint) = reported.and_then(|list| list.get(position)) {
                        tracked[*index] = Tracked {
                            id: breakpoint.get("id").and_then(Value::as_i64),
                            status: convert::breakpoint_status(wanted[*index].line, breakpoint),
                        };
                    }
                }
            }
            Err(error) => {
                let message = convert::clean_error(error.into()).message;
                for (index, _) in &requests {
                    tracked[*index].status.message = Some(message.clone());
                }
            }
        }
        let statuses: Vec<BreakpointStatus> =
            tracked.iter().map(|entry| entry.status.clone()).collect();
        if wanted.is_empty() {
            sync.files.remove(path);
        } else {
            sync.files.insert(path.to_owned(), tracked);
        }
        self.report_breakpoints(sync, path, statuses.clone());
        statuses
    }

    /// Tell the UI about the breakpoints of `path`, unless it already knows.
    fn report_breakpoints(
        &self,
        sync: &mut BreakpointSync,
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

    /// Stop when a Rust program panics. CodeLLDB has an exception filter
    /// for that; for the other native debuggers a breakpoint on the function
    /// the standard library calls for exactly this purpose does the job.
    async fn set_panic_breakpoint(&self) {
        if !self.config.rust || !self.supports("supportsFunctionBreakpoints") {
            return;
        }
        if launch::exception_filters(&self.capabilities())
            .iter()
            .any(|filter| filter == "rust_panic")
        {
            return;
        }
        let response = self
            .client
            .request(
                "setFunctionBreakpoints",
                Some(json!({"breakpoints": [{"name": launch::panic_function(self.config.kind)}]})),
                self.tunables().request,
            )
            .await;
        if let Ok(body) = response {
            let ids: Vec<i64> = body
                .get("breakpoints")
                .and_then(Value::as_array)
                .map(|list| {
                    list.iter()
                        .filter_map(|breakpoint| breakpoint.get("id").and_then(Value::as_i64))
                        .collect()
                })
                .unwrap_or_default();
            self.run.lock().panic_breakpoints = ids;
        }
    }

    /// Stop a Go program where it starts, when that was asked for.
    ///
    /// Delve's own `stopOnEntry` stops in the start-up code of the runtime,
    /// before a single line of Go has run and with no source to show. What
    /// is meant is the first line of `main`, and `main.main` is called
    /// exactly once, so a breakpoint on it does the job.
    async fn set_entry_breakpoint(&self) {
        if self.config.kind != AdapterKind::Delve
            || !self.config.stop_on_entry
            || !self.supports("supportsFunctionBreakpoints")
        {
            return;
        }
        let _ = self
            .client
            .request(
                "setFunctionBreakpoints",
                Some(json!({"breakpoints": [{"name": launch::GO_ENTRY_FUNCTION}]})),
                self.tunables().request,
            )
            .await;
    }

    async fn set_exception_breakpoints(&self) {
        let capabilities = self.capabilities();
        let offered = capabilities
            .get("exceptionBreakpointFilters")
            .and_then(Value::as_array)
            .is_some_and(|filters| !filters.is_empty());
        if !offered {
            return;
        }
        let filters = launch::exception_filters(&capabilities);
        let _ = self
            .client
            .request(
                "setExceptionBreakpoints",
                Some(json!({"filters": filters})),
                self.tunables().request,
            )
            .await;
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

    async fn request(&self, command: &str, arguments: Option<Value>) -> Result<Value> {
        self.client
            .request(command, arguments, self.tunables().request)
            .await
            .map_err(|error| convert::clean_error(error.into()))
    }

    /// Resume a stopped program with `command`.
    async fn resume_with(
        &self,
        command: &str,
        thread: Option<i64>,
        extra: Option<(&str, Value)>,
    ) -> Result<()> {
        if self.core.state() != SessionState::Stopped {
            return Err(Error::unsupported("The program is not paused."));
        }
        let known = thread.or(self.run.lock().stopped_thread);
        let thread = match known {
            Some(thread) => thread,
            None => self.first_thread().await?,
        };
        let mut arguments = json!({"threadId": thread});
        if let Some((name, value)) = extra {
            arguments[name] = value;
        }
        // The program counts as running from here on: an adapter may report
        // the next stop before it answers this request, and that stop must
        // not be overwritten by a late "running".
        let (previous, epoch) = {
            let mut run = self.run.lock();
            run.forget_stop();
            (run.last_stop.take(), run.stop_epoch)
        };
        self.core.set_running(Some(thread));
        match self
            .client
            .request(command, Some(arguments), self.tunables().request)
            .await
        {
            Ok(_) => Ok(()),
            Err(error) => {
                if error.is_refusal() {
                    // The adapter turned the request down, so the program
                    // is still where it was: say so again.
                    let restore = {
                        let mut run = self.run.lock();
                        if run.stop_epoch == epoch {
                            run.stopped_thread = previous.as_ref().and_then(|stop| stop.thread);
                            run.last_stop = previous.clone();
                            previous
                        } else {
                            None
                        }
                    };
                    if let Some(stop) = restore {
                        self.core.set_stopped(
                            &stop.reason,
                            stop.description,
                            stop.thread,
                            stop.frame,
                        );
                    }
                }
                Err(convert::clean_error(error.into()))
            }
        }
    }

    async fn first_thread(&self) -> Result<i64> {
        self.threads()
            .await?
            .first()
            .map(|thread| thread.id)
            .ok_or_else(|| Error::other("The debugger reports no threads."))
    }

    /// Continue running.
    pub(crate) async fn resume(&self, thread: Option<i64>) -> Result<()> {
        self.resume_with("continue", thread, None).await
    }

    /// Step over, into or out.
    pub(crate) async fn step(&self, step: Step, thread: i64) -> Result<()> {
        self.resume_with(step.command(), Some(thread), None).await
    }

    /// Interrupt a running program.
    pub(crate) async fn pause(&self, thread: Option<i64>) -> Result<()> {
        match self.core.state() {
            SessionState::Stopped => return Ok(()),
            SessionState::Running => {}
            _ => return self.ensure_started(),
        }
        let thread = match thread {
            Some(thread) => thread,
            None => self.first_thread().await?,
        };
        self.request("pause", Some(json!({"threadId": thread})))
            .await?;
        Ok(())
    }

    /// The debuggee's threads.
    pub(crate) async fn threads(&self) -> Result<Vec<DebugThread>> {
        let body = self.request("threads", None).await?;
        Ok(body
            .get("threads")
            .and_then(Value::as_array)
            .map(|threads| threads.iter().filter_map(convert::thread).collect())
            .unwrap_or_default())
    }

    /// The call stack of `thread`, newest frame first.
    pub(crate) async fn stack(&self, thread: i64) -> Result<Vec<StackFrame>> {
        self.ensure_started()?;
        self.frames(thread, STACK_LIMIT).await
    }

    async fn frames(&self, thread: i64, levels: u32) -> Result<Vec<StackFrame>> {
        let body = self
            .request(
                "stackTrace",
                Some(json!({"threadId": thread, "startFrame": 0, "levels": levels})),
            )
            .await?;
        Ok(body
            .get("stackFrames")
            .and_then(Value::as_array)
            .map(|frames| {
                frames
                    .iter()
                    .map(|frame| self.present_frame(convert::stack_frame(frame)))
                    .collect()
            })
            .unwrap_or_default())
    }

    /// Keep a frame's path only if it is a file the editor can open, spelled
    /// the way the editor spells it; dim the frame otherwise.
    fn present_frame(&self, mut frame: StackFrame) -> StackFrame {
        frame.path = frame
            .path
            .take()
            .and_then(|path| self.resolve_source(&path));
        if frame.path.is_none() {
            frame.subtle = true;
        }
        frame
    }

    fn resolve_source(&self, path: &str) -> Option<String> {
        if let Some(known) = self.run.lock().sources.get(path) {
            return known.clone();
        }
        let candidate = Path::new(path);
        let found = if candidate.is_absolute() {
            candidate.is_file().then(|| path.to_owned())
        } else {
            // Debug information occasionally holds paths relative to the
            // directory the program was built in.
            [
                self.config.cwd.as_deref(),
                self.config.workspace_root.as_deref(),
            ]
            .into_iter()
            .flatten()
            .map(|base| base.join(candidate))
            .find(|joined| joined.is_file())
            .map(|joined| joined.to_string_lossy().into_owned())
        };
        let shown = found.map(|found| self.core.paths.to_editor(&found));
        self.run
            .lock()
            .sources
            .insert(path.to_owned(), shown.clone());
        shown
    }

    /// The scopes of a stack frame.
    pub(crate) async fn scopes(&self, frame: i64) -> Result<Vec<Scope>> {
        self.ensure_started()?;
        let body = self
            .request("scopes", Some(json!({"frameId": frame})))
            .await?;
        let raw = body
            .get("scopes")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or_default();
        let mut run = self.run.lock();
        Ok(raw
            .iter()
            .map(|scope| {
                let converted = convert::scope(scope);
                if converted.variables_ref != 0 {
                    run.counts
                        .insert(converted.variables_ref, convert::child_counts(scope));
                }
                converted
            })
            .collect())
    }

    /// The children of a scope or structured variable.
    ///
    /// A container with very many indexed children is presented as ranges,
    /// which are fetched from the adapter piece by piece.
    pub(crate) async fn variables(&self, reference: i64) -> Result<Vec<Variable>> {
        self.ensure_started()?;
        enum Plan {
            Whole,
            Ranges(i64, Vec<(u64, u64)>),
            Slice(i64, u64, u64),
        }
        let plan = {
            let run = self.run.lock();
            if let Some(&(adapter_ref, start, end)) = run.ranges.get(&reference) {
                match child_ranges(start, end) {
                    Some(ranges) => Plan::Ranges(adapter_ref, ranges),
                    None => Plan::Slice(adapter_ref, start, end),
                }
            } else if reference >= FIRST_RANGE_HANDLE {
                return Err(Error::not_found(
                    "This value is no longer available: the program has run since it was shown.",
                ));
            } else {
                match run.counts.get(&reference) {
                    // Only containers that are nothing but a long list are
                    // split: mixing ranges with named children would hide
                    // the latter.
                    Some(&(0, indexed)) => match child_ranges(0, indexed) {
                        Some(ranges) => Plan::Ranges(reference, ranges),
                        None => Plan::Whole,
                    },
                    _ => Plan::Whole,
                }
            }
        };
        match plan {
            Plan::Ranges(adapter_ref, ranges) => {
                let mut run = self.run.lock();
                Ok(ranges
                    .into_iter()
                    .map(|(start, end)| {
                        let handle = run.next_range;
                        run.next_range += 1;
                        run.ranges.insert(handle, (adapter_ref, start, end));
                        Variable {
                            name: range_label(start, end),
                            value: String::new(),
                            type_name: None,
                            variables_ref: handle,
                            evaluate_name: None,
                        }
                    })
                    .collect())
            }
            Plan::Slice(adapter_ref, start, end) => {
                let count = end.saturating_sub(start);
                let body = self
                    .request(
                        "variables",
                        Some(json!({
                            "variablesReference": adapter_ref,
                            "filter": "indexed",
                            "start": start,
                            "count": count,
                        })),
                    )
                    .await?;
                let mut raw: Vec<Value> = body
                    .get("variables")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                let wanted = usize::try_from(count).unwrap_or(usize::MAX);
                if raw.len() > wanted {
                    // The adapter ignored the paging and sent everything:
                    // cut the requested piece out of it.
                    let from = usize::try_from(start).unwrap_or(usize::MAX).min(raw.len());
                    let to = from.saturating_add(wanted).min(raw.len());
                    raw = if to - from == wanted {
                        raw[from..to].to_vec()
                    } else {
                        raw[..wanted].to_vec()
                    };
                }
                Ok(self.convert_variables(&raw))
            }
            Plan::Whole => {
                let body = self
                    .request("variables", Some(json!({"variablesReference": reference})))
                    .await?;
                let raw = body
                    .get("variables")
                    .and_then(Value::as_array)
                    .map(Vec::as_slice)
                    .unwrap_or_default();
                Ok(self.convert_variables(raw))
            }
        }
    }

    fn convert_variables(&self, raw: &[Value]) -> Vec<Variable> {
        let mut run = self.run.lock();
        raw.iter()
            .map(|variable| {
                let converted = convert::variable(variable);
                if converted.variables_ref != 0 {
                    run.counts
                        .insert(converted.variables_ref, convert::child_counts(variable));
                }
                converted
            })
            .collect()
    }

    /// Evaluate `expression`, in `frame` if given. `context` is `repl`,
    /// `watch` or `hover`; see [`convert::plan_evaluation`].
    pub(crate) async fn evaluate(
        &self,
        frame: Option<i64>,
        expression: &str,
        context: &str,
    ) -> Result<EvalResult> {
        self.ensure_started()?;
        let (context, expression) =
            convert::plan_evaluation(self.config.kind, &self.capabilities(), expression, context)?;
        let mut arguments = json!({"expression": expression, "context": context});
        if let Some(frame) = frame {
            arguments["frameId"] = json!(frame);
        }
        let body = self
            .client
            .request("evaluate", Some(arguments), self.tunables().evaluate)
            .await
            .map_err(|error| convert::clean_error(error.into()))?;
        let result = convert::eval_result(&body);
        if result.variables_ref != 0 {
            self.run
                .lock()
                .counts
                .insert(result.variables_ref, convert::child_counts(&body));
        }
        Ok(result)
    }

    /// Send a line to the debuggee's standard input.
    pub(crate) async fn send_input(&self, text: &str) -> Result<()> {
        // No check that the program has started: what is typed early waits
        // in the terminal or pipe until the program reads it.
        let end = text == END_OF_INPUT;
        let mut line = text.to_owned();
        if !end && !line.ends_with('\n') {
            line.push('\n');
        }
        if let Some(pty) = &self.pty {
            // On a terminal the end-of-input character does its own work.
            return pty.write_all(line.as_bytes()).await.map_err(input_failed);
        }
        let mut input = self.terminal_input.lock().await;
        if end {
            // Closing the pipe is how a program reading to the end of its
            // input learns that there is no more.
            input.take();
            return Ok(());
        }
        match input.as_mut() {
            Some(stdin) => {
                stdin
                    .write_all(line.as_bytes())
                    .await
                    .map_err(input_failed)?;
                stdin.flush().await.map_err(input_failed)
            }
            None => Err(Error::unsupported(
                "This debugger does not connect the program's standard input, so the program cannot be given input.",
            )),
        }
    }
}

fn input_failed(error: std::io::Error) -> Error {
    Error::new(
        ErrorKind::Io,
        format!("The input could not be sent to the program: {error}"),
    )
}

#[cfg(test)]
#[path = "session_tests.rs"]
mod tests;
