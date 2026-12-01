// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! The debugger service: the one object the application talks to.

use std::{
    collections::BTreeMap,
    hash::{BuildHasher, Hasher},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicU32, Ordering},
    },
    time::Duration,
};

use parking_lot::Mutex;
use quark_protocol::{
    Error, Result,
    debug::{
        BreakpointStatus, DebugAdapterInfo, DebugSessionId, DebugSessionInfo, DebugSpec,
        DebugThread, EvalResult, Scope, SourceBreakpoint, StackFrame, Variable,
    },
    events::EventSink,
};

use crate::{
    adapters::{self, AdapterKind, ProgramKind},
    cargo,
    dap::session::{
        AdapterCommand, AdapterLink, DapConfig, DapSession, SpawnedAdapter, Step, Tunables,
    },
    inspector::{
        client::connect_websocket,
        session::{InspectorConfig, InspectorSession, RuntimeCommand, RuntimeProcess},
    },
    launch::{self, LaunchPlan},
    prelaunch::{self, PrelaunchError},
    pty::Pty,
    session::{BreakpointStore, EndReason, SessionCore, unverified},
    util,
};

/// How long stopping a session may take before the caller is told that it
/// is stuck. Every step of the teardown has its own, shorter limit.
const STOP_LIMIT: Duration = Duration::from_secs(30);

/// The debugger a session runs on, once it is connected.
#[derive(Clone)]
enum Backend {
    Dap(Arc<DapSession>),
    Inspector(Arc<InspectorSession>),
}

/// One debug session as the service keeps it.
struct SessionEntry {
    core: Arc<SessionCore>,
    /// What was asked for, kept to start again.
    spec: DebugSpec,
    workspace_root: Option<PathBuf>,
    python: Option<PathBuf>,
    backend: Mutex<Option<Backend>>,
}

impl SessionEntry {
    fn backend(&self) -> Result<Backend> {
        self.backend.lock().clone().ok_or_else(|| {
            Error::unsupported("The debugger is still starting. Try again in a moment.")
        })
    }
}

struct Shared {
    events: Arc<dyn EventSink>,
    store: Arc<BreakpointStore>,
    sessions: Mutex<BTreeMap<DebugSessionId, Arc<SessionEntry>>>,
    next_id: AtomicU32,
}

/// Ends a session when its task is done — also when the task panics or is
/// dropped with the runtime, so that `Ended` is emitted whatever happens.
struct Finisher {
    shared: Arc<Shared>,
    core: Arc<SessionCore>,
}

impl Drop for Finisher {
    fn drop(&mut self) {
        // Gone from the list before the UI hears that the id is void.
        self.shared.sessions.lock().remove(&self.core.id());
        self.core.finish();
    }
}

/// Quark's debugger: starts debug sessions, keeps the breakpoints, and
/// forwards every debugging request to the session it is meant for.
///
/// Native programs, Python scripts and JavaScript are debugged through very
/// different machinery (GDB, LLDB or debugpy behind the Debug Adapter
/// Protocol; Node and Bun through their inspector), but they all look the
/// same from here: the types of `quark_protocol::debug`, and events of kind
/// `quark_protocol::events::DEBUG_EVENT`.
pub struct DebugService {
    shared: Arc<Shared>,
    runtime: tokio::runtime::Handle,
}

impl DebugService {
    /// Create the service.
    ///
    /// Sessions emit their events through `events` and run their background
    /// work on `runtime`.
    pub fn new(events: Arc<dyn EventSink>, runtime: tokio::runtime::Handle) -> Arc<DebugService> {
        Arc::new(DebugService {
            shared: Arc::new(Shared {
                events,
                store: Arc::new(BreakpointStore::default()),
                sessions: Mutex::new(BTreeMap::new()),
                next_id: AtomicU32::new(1),
            }),
            runtime,
        })
    }

    /// Every adapter Quark knows, whether it is installed, and how to get
    /// it when it is not.
    ///
    /// `python` is the workspace's interpreter, used to check for debugpy;
    /// `None` means `python3` or `python` on PATH. This starts a few helper
    /// processes and waits for them (a fraction of a second in all): call
    /// it off the UI thread.
    pub fn adapters(&self, python: Option<&Path>) -> Vec<DebugAdapterInfo> {
        adapters::adapter_infos(python)
    }

    /// Start debugging.
    ///
    /// Returns as soon as the session exists, in the `Starting` state;
    /// progress, output, stops and the end of the session arrive as
    /// `DEBUG_EVENT` events. The session runs `spec.pre_command` if there
    /// is one (its output is shown; if it fails the session ends with an
    /// `Error`), works out the program (from Cargo's build output when
    /// `spec.cargo_artifact` is set), starts the debugger named by
    /// `spec.adapter` — or the one that suits the program when that is
    /// empty —, sends the breakpoints and runs the program.
    ///
    /// Only a request that makes no sense is refused here (no program, an
    /// unknown adapter). Everything that can go wrong later, including a
    /// debugger that is not installed, is reported through the session's
    /// events, with advice on what to install.
    pub async fn start(
        &self,
        spec: DebugSpec,
        workspace_root: Option<PathBuf>,
        python: Option<PathBuf>,
    ) -> Result<DebugSessionInfo> {
        if spec.program.trim().is_empty() && !spec.cargo_artifact {
            return Err(Error::invalid("There is no program to debug."));
        }
        let kind = if spec.adapter.trim().is_empty() {
            let program = spec.program.clone();
            let cargo_artifact = spec.cargo_artifact;
            let root = workspace_root.clone();
            let base = launch::working_directory(&spec, workspace_root.as_deref());
            // Looking for debuggers starts a process or two.
            self.runtime
                .spawn_blocking(move || {
                    let path = util::absolute_path(Path::new(program.trim()), base.as_deref());
                    let kind = if cargo_artifact {
                        ProgramKind::Native
                    } else if adapters::is_go_package(&path) {
                        // A package is a directory: it has no extension to
                        // go by.
                        ProgramKind::Go
                    } else {
                        adapters::program_kind(&program)
                    };
                    let bun_project = matches!(kind, ProgramKind::Script { .. })
                        && adapters::is_bun_project(root.as_deref(), &path);
                    adapters::choose_adapter(kind, bun_project, &adapters::is_installed)
                })
                .await
                .map_err(|error| Error::other(format!("Looking for a debugger failed: {error}")))?
        } else {
            AdapterKind::from_id(&spec.adapter).ok_or_else(|| {
                Error::invalid(format!(
                    "`{}` is not a debugger Quark knows. Use one of: {}.",
                    spec.adapter.trim(),
                    AdapterKind::ALL.map(AdapterKind::id).join(", ")
                ))
            })?
        };

        let id = self.shared.next_id.fetch_add(1, Ordering::Relaxed);
        let name = match spec.name.trim() {
            "" => Path::new(spec.program.trim())
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .filter(|name| !name.is_empty())
                .unwrap_or_else(|| "Debug".to_owned()),
            name => name.to_owned(),
        };
        let core = SessionCore::new(
            id,
            &name,
            kind.id(),
            self.shared.events.clone(),
            workspace_root.as_deref(),
        );
        let entry = Arc::new(SessionEntry {
            core: core.clone(),
            spec,
            workspace_root,
            python,
            backend: Mutex::new(None),
        });
        self.shared.sessions.lock().insert(id, entry.clone());
        core.started();
        let info = core.info();

        let shared = self.shared.clone();
        // Made before the task is: should the runtime drop the task without
        // ever running it, the session still ends properly.
        let finisher = Finisher {
            shared: shared.clone(),
            core: entry.core.clone(),
        };
        self.runtime.spawn(async move {
            let _finisher = finisher;
            drive(&shared, &entry, kind).await;
        });
        Ok(info)
    }

    /// Run `work` on the service's runtime and wait for it.
    ///
    /// The methods of the service may be awaited from any executor, and the
    /// caller may lose interest and drop the future half-way: either way
    /// the request itself runs to completion here, so that a session is
    /// never left between two states.
    async fn on_runtime<T, F>(&self, work: F) -> Result<T>
    where
        T: Send + 'static,
        F: std::future::Future<Output = Result<T>> + Send + 'static,
    {
        match self.runtime.spawn(work).await {
            Ok(result) => result,
            Err(error) => Err(Error::other(format!(
                "The debugger could not finish the request: {error}"
            ))),
        }
    }

    /// Replace the breakpoints of one source file.
    ///
    /// Breakpoints are remembered across sessions and applied to every live
    /// one; the result has one status per given breakpoint, in order. With
    /// no live session they are all unverified. Later changes (a debugger
    /// moving a breakpoint to the next line with code, or binding it when a
    /// library loads) arrive as `Breakpoints` events.
    pub async fn set_breakpoints(
        &self,
        path: &str,
        breakpoints: Vec<SourceBreakpoint>,
    ) -> Result<Vec<BreakpointStatus>> {
        if path.trim().is_empty() {
            return Err(Error::invalid("Breakpoints need a source file."));
        }
        self.shared.store.set(path, breakpoints.clone());
        let backends: Vec<Backend> = self
            .shared
            .sessions
            .lock()
            .values()
            .filter_map(|entry| entry.backend.lock().clone())
            .collect();
        let path = path.to_owned();
        self.on_runtime(async move {
            let mut merged: Option<Vec<BreakpointStatus>> = None;
            for backend in backends {
                let statuses = match backend {
                    Backend::Dap(session) => session.set_breakpoints(&path).await,
                    Backend::Inspector(session) => session.set_breakpoints(&path).await,
                };
                // A newer call for the same file may have got in between;
                // its statuses do not line up with this call's breakpoints.
                if statuses.len() != breakpoints.len() {
                    continue;
                }
                merged = Some(match merged {
                    None => statuses,
                    // With several sessions a breakpoint counts as verified
                    // when any of them bound it.
                    Some(previous) => previous
                        .into_iter()
                        .zip(statuses)
                        .map(|(a, b)| if a.verified || !b.verified { a } else { b })
                        .collect(),
                });
            }
            Ok(merged.unwrap_or_else(|| {
                breakpoints
                    .iter()
                    .map(|breakpoint| unverified(breakpoint, None))
                    .collect()
            }))
        })
        .await
    }

    /// Every breakpoint the user has set, by source file.
    pub fn breakpoints(&self) -> BTreeMap<String, Vec<SourceBreakpoint>> {
        self.shared.store.snapshot()
    }

    fn entry(&self, session: DebugSessionId) -> Result<Arc<SessionEntry>> {
        self.shared
            .sessions
            .lock()
            .get(&session)
            .cloned()
            .ok_or_else(|| Error::not_found(format!("There is no debug session {session}.")))
    }

    fn backend(&self, session: DebugSessionId) -> Result<Backend> {
        self.entry(session)?.backend()
    }

    /// Continue a paused program. `thread` matters to debuggers that can
    /// resume threads separately; `None` means the thread that stopped.
    pub async fn resume(&self, session: DebugSessionId, thread: Option<i64>) -> Result<()> {
        let backend = self.backend(session)?;
        self.on_runtime(async move {
            match backend {
                Backend::Dap(dap) => dap.resume(thread).await,
                Backend::Inspector(inspector) => inspector.resume().await,
            }
        })
        .await
    }

    /// Interrupt a running program. Pausing a paused program does nothing.
    pub async fn pause(&self, session: DebugSessionId, thread: Option<i64>) -> Result<()> {
        let backend = self.backend(session)?;
        self.on_runtime(async move {
            match backend {
                Backend::Dap(dap) => dap.pause(thread).await,
                Backend::Inspector(inspector) => inspector.pause().await,
            }
        })
        .await
    }

    async fn step(&self, session: DebugSessionId, thread: i64, step: Step) -> Result<()> {
        let backend = self.backend(session)?;
        self.on_runtime(async move {
            match backend {
                Backend::Dap(dap) => dap.step(step, thread).await,
                Backend::Inspector(inspector) => inspector.step(step).await,
            }
        })
        .await
    }

    /// Run to the next line, stepping over calls.
    pub async fn step_over(&self, session: DebugSessionId, thread: i64) -> Result<()> {
        self.step(session, thread, Step::Over).await
    }

    /// Step into the call on the current line.
    pub async fn step_into(&self, session: DebugSessionId, thread: i64) -> Result<()> {
        self.step(session, thread, Step::Into).await
    }

    /// Run until the current function returns.
    pub async fn step_out(&self, session: DebugSessionId, thread: i64) -> Result<()> {
        self.step(session, thread, Step::Out).await
    }

    /// Stop debugging: terminate the debuggee and the debugger.
    ///
    /// Returns once the session has ended (its `Ended` event has been
    /// emitted) and all of its processes are gone. Stopping a session that
    /// is already over is not an error.
    pub async fn stop(&self, session: DebugSessionId) -> Result<()> {
        let Some(entry) = self.shared.sessions.lock().get(&session).cloned() else {
            return Ok(());
        };
        entry.core.request_end(EndReason::Stopped);
        self.on_runtime(async move {
            tokio::time::timeout(STOP_LIMIT, entry.core.wait_finished())
                .await
                .map_err(|_| Error::other("The debug session is taking too long to stop."))
        })
        .await
    }

    /// Stop the session and start again with the same specification;
    /// returns the new session.
    pub async fn restart(&self, session: DebugSessionId) -> Result<DebugSessionInfo> {
        let entry = self.entry(session)?;
        self.stop(session).await?;
        self.start(
            entry.spec.clone(),
            entry.workspace_root.clone(),
            entry.python.clone(),
        )
        .await
    }

    /// The debuggee's threads. JavaScript programs have one.
    pub async fn threads(&self, session: DebugSessionId) -> Result<Vec<DebugThread>> {
        let backend = self.backend(session)?;
        self.on_runtime(async move {
            match backend {
                Backend::Dap(dap) => dap.threads().await,
                Backend::Inspector(inspector) => inspector.threads(),
            }
        })
        .await
    }

    /// The call stack of a thread of a paused program, newest frame first.
    pub async fn stack(&self, session: DebugSessionId, thread: i64) -> Result<Vec<StackFrame>> {
        let backend = self.backend(session)?;
        self.on_runtime(async move {
            match backend {
                Backend::Dap(dap) => dap.stack(thread).await,
                Backend::Inspector(inspector) => inspector.stack(),
            }
        })
        .await
    }

    /// The scopes of a stack frame.
    pub async fn scopes(&self, session: DebugSessionId, frame: i64) -> Result<Vec<Scope>> {
        let backend = self.backend(session)?;
        self.on_runtime(async move {
            match backend {
                Backend::Dap(dap) => dap.scopes(frame).await,
                Backend::Inspector(inspector) => inspector.scopes(frame),
            }
        })
        .await
    }

    /// The children of a scope or structured value.
    ///
    /// A container with very many elements is returned as ranges
    /// (`[0 … 99]`), which are fetched the same way.
    pub async fn variables(
        &self,
        session: DebugSessionId,
        variables_ref: i64,
    ) -> Result<Vec<Variable>> {
        let backend = self.backend(session)?;
        self.on_runtime(async move {
            match backend {
                Backend::Dap(dap) => dap.variables(variables_ref).await,
                Backend::Inspector(inspector) => inspector.variables(variables_ref).await,
            }
        })
        .await
    }

    /// Evaluate an expression, in a stack frame if one is given.
    ///
    /// `context` is `repl` (the debug console: side effects are wanted),
    /// `watch`, or `hover` (no side effects where the debugger can promise
    /// that). In the console of a native debugger, input that starts with a
    /// backtick is a command for the debugger itself, as in `` `info
    /// registers ``; everything else is an expression of the program.
    pub async fn evaluate(
        &self,
        session: DebugSessionId,
        frame: Option<i64>,
        expression: &str,
        context: &str,
    ) -> Result<EvalResult> {
        let backend = self.backend(session)?;
        let expression = expression.to_owned();
        let context = context.to_owned();
        self.on_runtime(async move {
            match backend {
                Backend::Dap(dap) => dap.evaluate(frame, &expression, &context).await,
                Backend::Inspector(inspector) => {
                    inspector.evaluate(frame, &expression, &context).await
                }
            }
        })
        .await
    }

    /// Send a line to the debuggee's standard input. A line feed is added
    /// unless `text` ends with one. The single character U+0004 (what a
    /// terminal sends for Ctrl-D) ends the input instead: a program reading
    /// until end of file then sees it.
    pub async fn send_input(&self, session: DebugSessionId, text: &str) -> Result<()> {
        let backend = self.backend(session)?;
        let text = text.to_owned();
        self.on_runtime(async move {
            match backend {
                Backend::Dap(dap) => dap.send_input(&text).await,
                Backend::Inspector(inspector) => inspector.send_input(&text).await,
            }
        })
        .await
    }

    /// The sessions that have not ended.
    pub fn sessions(&self) -> Vec<DebugSessionInfo> {
        self.shared
            .sessions
            .lock()
            .values()
            .map(|entry| entry.core.info())
            .collect()
    }

    /// Stop everything, for when the application exits. Returns once every
    /// session has ended.
    pub async fn shutdown(&self) {
        let entries: Vec<Arc<SessionEntry>> =
            self.shared.sessions.lock().values().cloned().collect();
        for entry in &entries {
            entry.core.request_end(EndReason::Stopped);
        }
        let _ = self
            .on_runtime(async move {
                let all = async {
                    for entry in &entries {
                        entry.core.wait_finished().await;
                    }
                };
                let _ = tokio::time::timeout(STOP_LIMIT, all).await;
                Ok(())
            })
            .await;
    }
}

/// Carry a session from its pre-launch command to its end.
async fn drive(shared: &Arc<Shared>, entry: &Arc<SessionEntry>, kind: AdapterKind) {
    let core = &entry.core;
    let spec = &entry.spec;
    let root = entry.workspace_root.as_deref();
    let cwd = launch::working_directory(spec, root);

    let mut artifacts = Vec::new();
    if let Some((program, args)) = &spec.pre_command {
        match prelaunch::run(core, program, args, cwd.as_deref(), spec.cargo_artifact).await {
            Ok(built) => artifacts = built,
            Err(PrelaunchError::Failed(message)) => {
                core.error(message);
                return;
            }
            Err(PrelaunchError::Cancelled) => return,
        }
    }
    if core.end_reason().is_some() {
        return;
    }

    let program = if spec.cargo_artifact {
        match cargo::select_executable(&artifacts, &spec.program) {
            Some(artifact) => artifact.executable.clone(),
            None => {
                core.error(match (spec.program.trim(), spec.pre_command.is_some()) {
                    (_, false) => "The program is to be taken from a Cargo build, but there is no build command to run.".to_owned(),
                    ("", true) => "The build did not produce an executable to debug.".to_owned(),
                    (name, true) => format!("The build did not produce an executable for `{name}`."),
                });
                return;
            }
        }
    } else {
        util::absolute_path(Path::new(spec.program.trim()), cwd.as_deref())
    };

    if kind.is_inspector() {
        launch_runtime(shared, entry, kind, &program, cwd).await;
    } else if kind == AdapterKind::Delve {
        launch_delve(shared, entry, &program, cwd).await;
    } else {
        launch_adapter(shared, entry, kind, &program, cwd).await;
    }
}

/// Run a blocking tool lookup without holding up the runtime.
async fn blocking<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> Option<T> {
    tokio::task::spawn_blocking(work).await.ok()
}

fn missing_program(program: &Path) -> String {
    format!(
        "The program {} does not exist. Build it first, or check the path in the debug configuration.",
        program.display()
    )
}

/// Debug `program` through a debug adapter.
async fn launch_adapter(
    shared: &Arc<Shared>,
    entry: &Arc<SessionEntry>,
    kind: AdapterKind,
    program: &Path,
    cwd: Option<PathBuf>,
) {
    let core = &entry.core;
    let spec = &entry.spec;
    let root = entry.workspace_root.clone();

    let python = entry.python.clone();
    let located = match blocking(move || adapters::locate(kind, python.as_deref())).await {
        Some(Ok(located)) => located,
        Some(Err(message)) => {
            core.error(message);
            return;
        }
        None => {
            core.error(format!("Looking for {} failed.", kind.name()));
            return;
        }
    };

    // A Python target may be a module (`python -m package.tool`) rather
    // than a file.
    let module = (kind == AdapterKind::Debugpy
        && !program.is_file()
        && launch::looks_like_python_module(spec.program.trim()))
    .then(|| spec.program.trim().to_owned());
    let mut program = program.to_path_buf();
    if module.is_none() && !program.is_file() {
        let with_exe = program.with_extension("exe");
        if cfg!(windows) && kind.is_native() && with_exe.is_file() {
            program = with_exe;
        } else {
            core.error(missing_program(&program));
            return;
        }
    }

    let rust = kind.is_native()
        && adapters::is_rust_program(
            spec.cargo_artifact,
            spec.pre_command
                .as_ref()
                .map(|(command, _)| command.as_str()),
            root.as_deref(),
            &program,
        );
    // GDB loads the Rust pretty-printers when started through `rust-gdb`;
    // plain GDB is the fallback if that wrapper does not work here.
    let mut candidates = vec![located.program.clone()];
    if kind == AdapterKind::Gdb
        && rust
        && let Some(wrapper) = adapters::find_rust_gdb()
    {
        candidates.insert(0, wrapper);
    }
    let rust_commands = if kind == AdapterKind::LldbDap && rust {
        let dir = cwd.clone();
        blocking(move || adapters::rust_sysroot(dir.as_deref()))
            .await
            .flatten()
            .map(|sysroot| launch::rust_lldb_commands(&sysroot))
            .unwrap_or_default()
    } else {
        Vec::new()
    };

    let attempts = candidates.len();
    for (attempt, adapter) in candidates.into_iter().enumerate() {
        let last = attempt + 1 == attempts;
        // Native programs get a terminal of their own for input and output.
        let pty = if kind.is_native() {
            Pty::open().ok()
        } else {
            None
        };
        let tty = pty.as_ref().map(|pty| pty.slave_name().to_owned());
        let plan = LaunchPlan {
            spec,
            program: &program,
            cwd: cwd.as_deref(),
            rust,
            tty: tty.as_deref(),
        };
        let dumb_terminal = || {
            // The debug console is plain text: programs on Quark's terminal
            // are told not to colour their output.
            (tty.is_some() && !spec.env.keys().any(|key| key.eq_ignore_ascii_case("TERM")))
                .then(|| ("TERM".to_owned(), "dumb".to_owned()))
        };
        let (command, launch_arguments, run_in_terminal) = match kind {
            AdapterKind::Gdb => {
                // GDB's `env` replaces the whole environment, so the
                // complete one is spelled out.
                let mut extra = spec.env.clone();
                extra.extend(dumb_terminal());
                let environment = launch::merged_env(quark_proc::child_env(), &extra);
                (
                    AdapterCommand {
                        program: adapter,
                        args: launch::gdb_arguments(&program, tty.as_deref()),
                        cwd: cwd.clone(),
                        env: dumb_terminal().into_iter().collect(),
                    },
                    launch::gdb_launch(&plan, &environment),
                    false,
                )
            }
            AdapterKind::LldbDap => (
                AdapterCommand {
                    program: adapter,
                    args: Vec::new(),
                    cwd: cwd.clone(),
                    env: Vec::new(),
                },
                launch::lldb_dap_launch(&plan, &rust_commands),
                false,
            ),
            AdapterKind::CodeLldb => (
                AdapterCommand {
                    program: adapter,
                    args: Vec::new(),
                    cwd: cwd.clone(),
                    env: Vec::new(),
                },
                launch::codelldb_launch(&plan),
                false,
            ),
            _ => (
                AdapterCommand {
                    program: adapter.clone(),
                    args: vec!["-m".into(), "debugpy.adapter".into()],
                    cwd: cwd.clone(),
                    env: Vec::new(),
                },
                // debugpy starts the program through a command it asks
                // Quark to run, which is what gives the program an input.
                launch::debugpy_launch(&plan, &adapter, true, module.as_deref()),
                true,
            ),
        };
        let spawned = match command.spawn() {
            Ok(spawned) => spawned,
            Err(error) if last => {
                core.error(error.message);
                return;
            }
            Err(_) => continue,
        };
        let session = DapSession::start(
            core.clone(),
            shared.store.clone(),
            DapConfig {
                kind,
                launch_arguments,
                run_in_terminal,
                stop_on_entry: spec.stop_on_entry,
                rust,
                cwd: cwd.clone(),
                workspace_root: root.clone(),
                tunables: Default::default(),
            },
            AdapterLink {
                reader: spawned.stdout,
                writer: spawned.stdin,
                child: Some(spawned.child),
                stderr: Some(spawned.stderr),
                input: None,
                output: None,
                pty,
            },
        );
        let initialized = tokio::select! {
            outcome = session.initialize() => Some(outcome),
            _ = core.wait_end() => None,
        };
        match initialized {
            Some(Ok(())) => {
                *entry.backend.lock() = Some(Backend::Dap(session.clone()));
                session.run().await;
                return;
            }
            // Stopped by the user before the debugger was even up.
            None => {
                session.abandon().await;
                return;
            }
            Some(Err(error)) => {
                let said = session.stderr_tail();
                session.abandon().await;
                if last {
                    let mut message = format!(
                        "{} did not start as a debugger: {error}",
                        command.program.display()
                    );
                    if !said.is_empty() {
                        message.push('\n');
                        message.push_str(&said);
                    }
                    if kind == AdapterKind::Gdb {
                        message.push_str(
                            "\nQuark needs a GDB built with Python support, version 14 or newer.",
                        );
                    }
                    core.error(message);
                    return;
                }
            }
        }
    }
}

/// The end of what a process that has been stopped wrote to `pipe`: the
/// last words of a program that failed to start usually say why.
async fn last_words<R: tokio::io::AsyncRead + Unpin>(pipe: R) -> String {
    use tokio::io::AsyncReadExt;

    let mut bytes = Vec::new();
    // What was written is there already; a grandchild holding the pipe
    // open must not hold this up.
    let _ = tokio::time::timeout(
        Duration::from_millis(500),
        pipe.take(64 * 1024).read_to_end(&mut bytes),
    )
    .await;
    let text = String::from_utf8_lossy(&bytes);
    let lines: Vec<&str> = text
        .lines()
        .map(str::trim_end)
        .filter(|line| !line.trim().is_empty())
        .collect();
    lines[lines.len().saturating_sub(12)..].join("\n")
}

/// How long Delve may take to start and connect to Quark.
const DELVE_CONNECT: Duration = Duration::from_secs(20);

/// How long Delve's `launch` may take: it builds the program first, and a
/// large one with a cold build cache takes minutes.
const DELVE_BUILD: Duration = Duration::from_secs(15 * 60);

/// The first Delve that can reach its client through a Unix domain socket.
#[cfg(unix)]
const DELVE_UNIX_SOCKETS: (u32, u32, u32) = (1, 24, 0);

/// The two directions of the connection Delve made.
type DelveWire = (
    Box<dyn tokio::io::AsyncRead + Send + Unpin>,
    Box<dyn tokio::io::AsyncWrite + Send + Unpin>,
);

/// Where Quark waits for Delve to connect.
enum DelveDoor {
    Tcp(tokio::net::TcpListener),
    #[cfg(unix)]
    Unix(tokio::net::UnixListener),
}

impl DelveDoor {
    /// Open a door for a Delve of version `delve` and say how it is told to
    /// find it.
    ///
    /// A socket in `private` (a directory only this user can enter) is
    /// preferred: a port on the loopback interface can be connected to by
    /// any program on the machine, and whoever connects first is taken for
    /// the debugger. Where there are no such sockets, or Delve is too old
    /// to use them, it is a port.
    async fn open(
        private: Option<&Path>,
        delve: Option<(u32, u32, u32)>,
    ) -> std::io::Result<(DelveDoor, String)> {
        #[cfg(unix)]
        if let Some(dir) = private
            && delve.is_some_and(|version| version >= DELVE_UNIX_SOCKETS)
        {
            let path = dir.join("dlv.sock");
            // A socket's path has a short limit (about a hundred bytes);
            // a temporary directory with a long name falls back to a port.
            if let (Ok(listener), Some(text)) =
                (tokio::net::UnixListener::bind(&path), path.to_str())
            {
                return Ok((DelveDoor::Unix(listener), format!("unix:{text}")));
            }
        }
        #[cfg(not(unix))]
        let _ = (private, delve);
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await?;
        let address = listener.local_addr()?.to_string();
        Ok((DelveDoor::Tcp(listener), address))
    }

    /// Wait for Delve to connect.
    async fn accept(&self) -> std::io::Result<DelveWire> {
        match self {
            DelveDoor::Tcp(listener) => {
                let (stream, _) = listener.accept().await?;
                // Requests are small and each one is waited for.
                let _ = stream.set_nodelay(true);
                let (reader, writer) = stream.into_split();
                Ok((Box::new(reader), Box::new(writer)))
            }
            #[cfg(unix)]
            DelveDoor::Unix(listener) => {
                let (stream, _) = listener.accept().await?;
                let (reader, writer) = stream.into_split();
                Ok((Box::new(reader), Box::new(writer)))
            }
        }
    }
}

/// Debug a Go program, or the tests of a Go package, with Delve.
///
/// Delve never speaks the protocol over its standard streams: Quark opens a
/// door (see [`DelveDoor`]) and Delve is started with its address. That
/// leaves Delve's standard input for the program, which inherits it.
async fn launch_delve(
    shared: &Arc<Shared>,
    entry: &Arc<SessionEntry>,
    program: &Path,
    cwd: Option<PathBuf>,
) {
    let kind = AdapterKind::Delve;
    let core = &entry.core;
    let spec = &entry.spec;
    let located = match blocking(move || adapters::locate(kind, None)).await {
        Some(Ok(located)) => located,
        Some(Err(message)) => {
            core.error(message);
            return;
        }
        None => {
            core.error(format!("Looking for {} failed.", kind.name()));
            return;
        }
    };
    if !program.exists() {
        core.error(format!(
            "{} does not exist. Check the program in the debug configuration: for Go it is the directory of a package, one of its source files, or a built executable.",
            program.display()
        ));
        return;
    }
    let mode = launch::delve_mode(spec, program);
    if mode.builds()
        && blocking(|| quark_proc::find("go"))
            .await
            .flatten()
            .is_none()
    {
        core.error(
            "Go is not installed, or not on PATH, and Delve needs it to build the program. Install Go from https://go.dev/dl.",
        );
        return;
    }

    // What Delve builds, and the socket it connects to, live in a directory
    // of the session's own: out of the project, closed to other users, and
    // gone with the session whatever becomes of Delve.
    let scratch = tempfile::Builder::new().prefix("quark-dlv-").tempdir().ok();
    let scratch_dir = scratch.as_ref().map(|dir| dir.path());
    let output = scratch_dir.map(|dir| dir.join(if cfg!(windows) { "debug.exe" } else { "debug" }));
    let (door, address) = match DelveDoor::open(scratch_dir, located.numbers).await {
        Ok(opened) => opened,
        Err(error) => {
            core.error(format!(
                "Quark could not open a connection for Delve to use: {error}"
            ));
            return;
        }
    };

    let command = AdapterCommand {
        program: located.program.clone(),
        args: launch::delve_arguments(&address),
        // Where `go build` runs, so that the module is found.
        cwd: cwd.clone(),
        env: Vec::new(),
    };
    let SpawnedAdapter {
        mut child,
        stdin,
        stdout,
        stderr,
    } = match command.spawn() {
        Ok(spawned) => spawned,
        Err(error) => {
            core.error(error.message);
            return;
        }
    };
    let accepted = tokio::select! {
        accepted = tokio::time::timeout(DELVE_CONNECT, door.accept()) => Some(accepted),
        _ = core.wait_end() => None,
    };
    let (reader, writer) = match accepted {
        Some(Ok(Ok(wire))) => wire,
        // Stopped by the user before Delve was even up.
        None => {
            crate::process::stop_child(&mut child, Duration::from_secs(2)).await;
            return;
        }
        Some(failed) => {
            crate::process::stop_child(&mut child, Duration::from_secs(2)).await;
            let said = last_words(stderr).await;
            let mut message = match failed {
                Ok(Err(error)) => format!(
                    "{} did not connect to Quark: {error}",
                    command.program.display()
                ),
                _ => format!(
                    "{} did not connect to Quark within {}.",
                    command.program.display(),
                    crate::rpc::describe(DELVE_CONNECT)
                ),
            };
            if !said.is_empty() {
                message.push('\n');
                message.push_str(&said);
            }
            core.error(message);
            return;
        }
    };

    let plan = LaunchPlan {
        spec,
        program,
        cwd: cwd.as_deref(),
        rust: false,
        tty: None,
    };
    let session = DapSession::start(
        core.clone(),
        shared.store.clone(),
        DapConfig {
            kind,
            launch_arguments: launch::delve_launch(&plan, mode, output.as_deref()),
            run_in_terminal: false,
            stop_on_entry: spec.stop_on_entry,
            rust: false,
            cwd: cwd.clone(),
            workspace_root: entry.workspace_root.clone(),
            tunables: Tunables {
                launch: DELVE_BUILD,
                ..Tunables::default()
            },
        },
        AdapterLink {
            reader,
            writer,
            child: Some(child),
            stderr: Some(stderr),
            input: Some(stdin),
            output: Some(stdout),
            pty: None,
        },
    );
    let initialized = tokio::select! {
        outcome = session.initialize() => Some(outcome),
        _ = core.wait_end() => None,
    };
    match initialized {
        Some(Ok(())) => {
            *entry.backend.lock() = Some(Backend::Dap(session.clone()));
            session.run().await;
        }
        None => session.abandon().await,
        Some(Err(error)) => {
            let said = session.stderr_tail();
            session.abandon().await;
            let mut message = format!(
                "{} did not start as a debugger: {error}",
                command.program.display()
            );
            if !said.is_empty() {
                message.push('\n');
                message.push_str(&said);
            }
            core.error(message);
        }
    }
    // Only now: Delve is gone, and so may be what it built.
    drop(scratch);
}

/// A port on the loopback interface that is free right now.
fn free_port() -> Option<u16> {
    let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).ok()?;
    Some(listener.local_addr().ok()?.port())
}

/// An unguessable path component for an inspector address, so that other
/// local programs cannot attach to the runtime by scanning ports.
fn random_token() -> String {
    // `RandomState` is seeded from the operating system's random source.
    let word = || {
        std::collections::hash_map::RandomState::new()
            .build_hasher()
            .finish()
    };
    format!("{:016x}{:016x}", word(), word())
}

/// Debug `program` on a JavaScript runtime through its inspector.
async fn launch_runtime(
    shared: &Arc<Shared>,
    entry: &Arc<SessionEntry>,
    kind: AdapterKind,
    program: &Path,
    cwd: Option<PathBuf>,
) {
    let core = &entry.core;
    let spec = &entry.spec;
    let located = match blocking(move || adapters::locate(kind, None)).await {
        Some(Ok(located)) => located,
        Some(Err(message)) => {
            core.error(message);
            return;
        }
        None => {
            core.error(format!("Looking for {} failed.", kind.name()));
            return;
        }
    };
    if !program.is_file() {
        core.error(missing_program(program));
        return;
    }
    if kind == AdapterKind::Node
        && let ProgramKind::Script { typescript, jsx } =
            adapters::program_kind(&program.to_string_lossy())
    {
        if jsx {
            core.error(
                "Node.js cannot run JSX or TSX files directly. Debug this file with Bun, or compile it to JavaScript first.",
            );
            return;
        }
        let version = located.numbers;
        if typescript && !version.is_some_and(adapters::node_runs_typescript) {
            core.error(match version {
                Some((major, minor, patch)) => format!(
                    "Node.js {major}.{minor}.{patch} cannot run TypeScript files directly. Use Node.js 22.18 or newer, or debug this file with Bun."
                ),
                None => "This Node.js did not report its version, so Quark cannot tell whether it runs TypeScript files directly (Node.js 22.18 or newer does). Debug this file with Bun, or update Node.js.".to_owned(),
            });
            return;
        }
    }

    let config = InspectorConfig {
        kind,
        stop_on_entry: spec.stop_on_entry,
        workspace_root: entry.workspace_root.clone(),
        tunables: Default::default(),
    };
    // Node picks a free port itself and prints it. Bun is given an address,
    // which is used if it does not print one.
    let (endpoint, expected_url) = match kind {
        AdapterKind::Bun => match free_port() {
            Some(port) => {
                let address = format!("127.0.0.1:{port}/{}", random_token());
                (address.clone(), Some(format!("ws://{address}")))
            }
            None => ("127.0.0.1:0".to_owned(), None),
        },
        _ => ("127.0.0.1:0".to_owned(), None),
    };
    let command = RuntimeCommand {
        program: located.program,
        args: launch::inspector_arguments(&endpoint, program, &spec.args),
        cwd,
        env: spec.env.clone(),
        expected_url,
    };
    let process = match RuntimeProcess::spawn(&command, core, kind, config.tunables.exit_grace) {
        Ok(process) => process,
        Err(error) => {
            core.error(error.message);
            return;
        }
    };
    let url = tokio::select! {
        url = process.inspector_url(kind, command.expected_url.as_deref(), config.tunables.startup) => url,
        _ = core.wait_end() => {
            process.abort(core, config.tunables.drain).await;
            return;
        }
    };
    let url = match url {
        Ok(url) => url,
        Err(message) => {
            core.error(message);
            process.abort(core, config.tunables.drain).await;
            return;
        }
    };
    let wire = tokio::select! {
        wire = connect_websocket(&url, config.tunables.connect) => wire,
        _ = core.wait_end() => {
            process.abort(core, config.tunables.drain).await;
            return;
        }
    };
    let wire = match wire {
        Ok(wire) => wire,
        Err(error) => {
            core.error(error.message);
            process.abort(core, config.tunables.drain).await;
            return;
        }
    };
    let session = InspectorSession::start(
        core.clone(),
        shared.store.clone(),
        config,
        wire,
        Some(process),
    );
    *entry.backend.lock() = Some(Backend::Inspector(session.clone()));
    session.run().await;
}
