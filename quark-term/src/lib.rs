// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! Pseudo-terminal sessions for Quark's integrated terminals and task runner.
//!
//! [`Terminals`] owns every pseudo-terminal the application has open. Each
//! session runs a program (the user's shell by default) on the slave side of
//! a PTY; bytes the program writes are batched and pushed to the UI as
//! [`TERM_DATA`](quark_protocol::events::TERM_DATA) events, where a terminal
//! emulator written in Rust renders them. When the program ends a
//! [`TERM_EXIT`](quark_protocol::events::TERM_EXIT) event follows the last
//! byte of output.
//!
//! The same sessions back the Run log: the task runner spawns a build or run
//! command through [`Terminals::spawn_with`] and learns the exit code from
//! its callback.

use std::{
    collections::HashMap,
    io::{Read, Write},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicU32, Ordering},
        mpsc::{self, RecvTimeoutError},
    },
    thread,
    time::{Duration, Instant},
};

use base64::Engine as _;
use parking_lot::Mutex;
use portable_pty::{ChildKiller, CommandBuilder, MasterPty, PtySize, native_pty_system};
use quark_protocol::{
    Error, ErrorKind, Result,
    events::{self, EventSink},
    term::{TermData, TermExit, TermId, TermInfo, TermOptions},
};

/// Called once, after the last output event, when a session's program ends.
pub type ExitCallback = Box<dyn FnOnce(TermId, Option<i32>) + Send + 'static>;

/// Output is flushed to the UI at least this often while data keeps coming.
const FLUSH_INTERVAL: Duration = Duration::from_millis(8);
/// … or as soon as this many bytes are waiting.
const FLUSH_BYTES: usize = 64 * 1024;
/// After the program exits, how long to keep draining its remaining output.
const DRAIN_GRACE: Duration = Duration::from_millis(60);

/// All pseudo-terminal sessions of the application. Cheap to clone.
#[derive(Clone)]
pub struct Terminals {
    inner: Arc<Inner>,
}

struct Inner {
    events: Arc<dyn EventSink>,
    next_id: AtomicU32,
    sessions: Mutex<HashMap<TermId, Session>>,
}

struct Session {
    info: TermInfo,
    master: Box<dyn MasterPty + Send>,
    writer: Box<dyn Write + Send>,
    killer: Box<dyn ChildKiller + Send + Sync>,
}

enum Message {
    Data(Vec<u8>),
    Exit(Option<i32>),
}

impl Terminals {
    pub fn new(events: Arc<dyn EventSink>) -> Self {
        Self {
            inner: Arc::new(Inner {
                events,
                next_id: AtomicU32::new(1),
                sessions: Mutex::new(HashMap::new()),
            }),
        }
    }

    /// Start a session. `default_cwd` is used when the options name none.
    pub fn spawn(&self, options: TermOptions, default_cwd: Option<&Path>) -> Result<TermInfo> {
        self.spawn_with(options, default_cwd, None)
    }

    /// Start a session and call `on_exit` with the program's exit code once
    /// all of its output has been delivered.
    pub fn spawn_with(
        &self,
        options: TermOptions,
        default_cwd: Option<&Path>,
        on_exit: Option<ExitCallback>,
    ) -> Result<TermInfo> {
        let (program, args) = match options.program.as_deref().filter(|p| !p.is_empty()) {
            Some(program) => (program.to_owned(), options.args.clone()),
            None => {
                let (shell, mut shell_args) = quark_proc::default_shell();
                shell_args.extend(options.args.iter().cloned());
                (shell, shell_args)
            }
        };
        let resolved = quark_proc::find(&program).ok_or_else(|| {
            Error::new(
                ErrorKind::MissingTool,
                format!("`{program}` was not found on PATH"),
            )
        })?;
        let cwd = resolve_cwd(options.cwd.as_deref(), default_cwd);

        let size = pty_size(options.cols, options.rows);
        let pair = native_pty_system().openpty(size).map_err(pty_error)?;

        let mut command = CommandBuilder::new(&resolved);
        command.args(&args);
        command.cwd(&cwd);
        command.env_clear();
        for (key, value) in quark_proc::child_env() {
            command.env(key, value);
        }
        command.env("TERM", "xterm-256color");
        command.env("COLORTERM", "truecolor");
        command.env("TERM_PROGRAM", "Quark");
        command.env("TERM_PROGRAM_VERSION", env!("CARGO_PKG_VERSION"));
        for (key, value) in &options.env {
            command.env(key, value);
        }

        let mut child = pair
            .slave
            .spawn_command(command)
            .map_err(|e| Error::new(ErrorKind::Io, format!("Could not start `{program}`: {e}")))?;
        // The child holds its own handle to the slave; ours must be closed or
        // the reader below never sees end-of-file.
        drop(pair.slave);

        let reader = pair.master.try_clone_reader().map_err(pty_error)?;
        let writer = pair.master.take_writer().map_err(pty_error)?;
        let killer = child.clone_killer();

        let id = self.inner.next_id.fetch_add(1, Ordering::Relaxed);
        let title = options
            .title
            .clone()
            .filter(|t| !t.is_empty())
            .unwrap_or_else(|| {
                Path::new(&program)
                    .file_stem()
                    .map(|s| s.to_string_lossy().into_owned())
                    .unwrap_or_else(|| program.clone())
            });
        let info = TermInfo {
            id,
            title,
            program: resolved.to_string_lossy().into_owned(),
            cwd: cwd.to_string_lossy().into_owned(),
            pid: child.process_id(),
        };
        self.inner.sessions.lock().insert(
            id,
            Session {
                info: info.clone(),
                master: pair.master,
                writer,
                killer,
            },
        );

        let (tx, rx) = mpsc::channel::<Message>();

        let data_tx = tx.clone();
        thread::Builder::new()
            .name(format!("quark-term-{id}-read"))
            .spawn(move || read_loop(reader, data_tx))
            .map_err(Error::from)?;

        thread::Builder::new()
            .name(format!("quark-term-{id}-wait"))
            .spawn(move || {
                let code = child.wait().ok().map(|status| status.exit_code() as i32);
                // Let the reader drain what the program wrote just before it
                // ended, then announce the exit.
                thread::sleep(DRAIN_GRACE);
                let _ = tx.send(Message::Exit(code));
            })
            .map_err(Error::from)?;

        let inner = Arc::clone(&self.inner);
        thread::Builder::new()
            .name(format!("quark-term-{id}-emit"))
            .spawn(move || emit_loop(id, rx, inner, on_exit))
            .map_err(Error::from)?;

        Ok(info)
    }

    /// Send input (keystrokes, pasted text) to the program.
    pub fn write(&self, id: TermId, data: &[u8]) -> Result<()> {
        let mut sessions = self.inner.sessions.lock();
        let session = sessions.get_mut(&id).ok_or_else(|| no_session(id))?;
        session.writer.write_all(data)?;
        session.writer.flush()?;
        Ok(())
    }

    pub fn resize(&self, id: TermId, cols: u16, rows: u16) -> Result<()> {
        let sessions = self.inner.sessions.lock();
        let session = sessions.get(&id).ok_or_else(|| no_session(id))?;
        session
            .master
            .resize(pty_size(cols, rows))
            .map_err(pty_error)
    }

    /// Terminate the program. The exit event still arrives as usual.
    pub fn kill(&self, id: TermId) -> Result<()> {
        let pid = {
            let mut sessions = self.inner.sessions.lock();
            let session = sessions.get_mut(&id).ok_or_else(|| no_session(id))?;
            let pid = session.info.pid;
            // Ignore the result: the program may have ended a moment ago.
            let _ = session.killer.kill();
            pid
        };
        // A shell's children (the build it started, a dev server …) should
        // not outlive the terminal.
        if let Some(pid) = pid {
            thread::spawn(move || quark_proc::kill_tree(pid));
        }
        Ok(())
    }

    pub fn info(&self, id: TermId) -> Option<TermInfo> {
        self.inner.sessions.lock().get(&id).map(|s| s.info.clone())
    }

    /// Sessions that are still running, oldest first.
    pub fn list(&self) -> Vec<TermInfo> {
        let mut list: Vec<TermInfo> = self
            .inner
            .sessions
            .lock()
            .values()
            .map(|s| s.info.clone())
            .collect();
        list.sort_by_key(|info| info.id);
        list
    }

    /// Terminate everything, e.g. when the application quits.
    pub fn kill_all(&self) {
        let ids: Vec<TermId> = self.inner.sessions.lock().keys().copied().collect();
        for id in ids {
            let _ = self.kill(id);
        }
    }
}

fn read_loop(mut reader: Box<dyn Read + Send>, tx: mpsc::Sender<Message>) {
    let mut buf = vec![0u8; 16 * 1024];
    loop {
        match reader.read(&mut buf) {
            // End of file, or EIO on Linux once the slave side is closed.
            Ok(0) | Err(_) => break,
            Ok(n) => {
                if tx.send(Message::Data(buf[..n].to_vec())).is_err() {
                    break;
                }
            }
        }
    }
}

fn emit_loop(
    id: TermId,
    rx: mpsc::Receiver<Message>,
    inner: Arc<Inner>,
    on_exit: Option<ExitCallback>,
) {
    let mut pending: Vec<u8> = Vec::new();
    let flush = |pending: &mut Vec<u8>| {
        if pending.is_empty() {
            return;
        }
        let base64 = base64::engine::general_purpose::STANDARD.encode(&*pending);
        pending.clear();
        events::emit(&*inner.events, events::TERM_DATA, &TermData { id, base64 });
    };

    let mut exit_code = None;
    'outer: loop {
        // Block for the first message, then keep collecting for a few
        // milliseconds so that a burst of output becomes one event.
        match rx.recv() {
            Ok(Message::Data(data)) => pending.extend_from_slice(&data),
            Ok(Message::Exit(code)) => {
                exit_code = code;
                break;
            }
            Err(_) => break,
        }
        let deadline = Instant::now() + FLUSH_INTERVAL;
        while pending.len() < FLUSH_BYTES {
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            match rx.recv_timeout(deadline - now) {
                Ok(Message::Data(data)) => pending.extend_from_slice(&data),
                Ok(Message::Exit(code)) => {
                    exit_code = code;
                    break 'outer;
                }
                Err(RecvTimeoutError::Timeout) => break,
                Err(RecvTimeoutError::Disconnected) => break 'outer,
            }
        }
        flush(&mut pending);
    }
    // Whatever the reader managed to queue before the exit was announced.
    while let Ok(Message::Data(data)) = rx.try_recv() {
        pending.extend_from_slice(&data);
    }
    flush(&mut pending);

    // Dropping the session closes the master side, which also unblocks the
    // reader on platforms where it does not see end-of-file by itself.
    inner.sessions.lock().remove(&id);
    events::emit(
        &*inner.events,
        events::TERM_EXIT,
        &TermExit {
            id,
            code: exit_code,
        },
    );
    if let Some(callback) = on_exit {
        callback(id, exit_code);
    }
}

fn resolve_cwd(requested: Option<&str>, default_cwd: Option<&Path>) -> PathBuf {
    requested
        .map(PathBuf::from)
        .filter(|p| p.is_dir())
        .or_else(|| default_cwd.map(Path::to_path_buf).filter(|p| p.is_dir()))
        .or_else(|| std::env::current_dir().ok())
        .unwrap_or_else(|| PathBuf::from("."))
}

fn pty_size(cols: u16, rows: u16) -> PtySize {
    PtySize {
        rows: rows.clamp(2, 1000),
        cols: cols.clamp(2, 2000),
        pixel_width: 0,
        pixel_height: 0,
    }
}

fn pty_error(error: impl std::fmt::Display) -> Error {
    Error::new(ErrorKind::Io, format!("Terminal error: {error}"))
}

fn no_session(id: TermId) -> Error {
    Error::not_found(format!("Terminal {id} is not running"))
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::sync::Condvar;

    /// Collects events and lets a test wait for a condition on them.
    #[derive(Default)]
    struct Collector {
        state: std::sync::Mutex<(Vec<u8>, Option<Option<i32>>)>,
        changed: Condvar,
    }

    impl EventSink for Collector {
        fn emit(&self, event: &str, payload: serde_json::Value) {
            let mut state = self.state.lock().unwrap();
            match event {
                events::TERM_DATA => {
                    let data: TermData = serde_json::from_value(payload).unwrap();
                    let bytes = base64::engine::general_purpose::STANDARD
                        .decode(data.base64)
                        .unwrap();
                    assert!(state.1.is_none(), "output arrived after the exit event");
                    state.0.extend_from_slice(&bytes);
                }
                events::TERM_EXIT => {
                    let exit: TermExit = serde_json::from_value(payload).unwrap();
                    state.1 = Some(exit.code);
                }
                other => panic!("unexpected event {other}"),
            }
            self.changed.notify_all();
        }
    }

    impl Collector {
        fn wait_for(&self, what: &str, done: impl Fn(&str, Option<Option<i32>>) -> bool) -> String {
            let deadline = Instant::now() + Duration::from_secs(20);
            let mut state = self.state.lock().unwrap();
            loop {
                let text = String::from_utf8_lossy(&state.0).into_owned();
                if done(&text, state.1) {
                    return text;
                }
                let left = deadline.checked_duration_since(Instant::now());
                let Some(left) = left else {
                    panic!("timed out waiting for {what}; got {text:?}")
                };
                state = self.changed.wait_timeout(state, left).unwrap().0;
            }
        }
    }

    fn options(program: &str, args: &[&str]) -> TermOptions {
        TermOptions {
            program: Some(program.into()),
            args: args.iter().map(|s| s.to_string()).collect(),
            cols: 80,
            rows: 24,
            ..TermOptions::default()
        }
    }

    #[test]
    fn output_precedes_the_exit_event_and_the_code_is_reported() {
        let sink = Arc::new(Collector::default());
        let terminals = Terminals::new(sink.clone());
        let (tx, rx) = mpsc::channel();
        let info = terminals
            .spawn_with(
                options("sh", &["-c", "printf 'hello quark'; exit 7"]),
                None,
                Some(Box::new(move |id, code| tx.send((id, code)).unwrap())),
            )
            .unwrap();
        let text = sink.wait_for("exit", |_, exit| exit.is_some());
        assert!(text.contains("hello quark"), "{text:?}");
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(5)).unwrap(),
            (info.id, Some(7))
        );
        assert!(terminals.list().is_empty());
        assert!(terminals.info(info.id).is_none());
    }

    #[test]
    fn input_reaches_the_program_and_resize_is_visible_to_it() {
        let sink = Arc::new(Collector::default());
        let terminals = Terminals::new(sink.clone());
        let info = terminals.spawn(options("sh", &[]), None).unwrap();
        assert_eq!(terminals.list().len(), 1);
        terminals.resize(info.id, 100, 30).unwrap();
        terminals
            .write(info.id, b"stty size; echo done-$((40+2))\n")
            .unwrap();
        let text = sink.wait_for("command output", |text, _| text.contains("done-42"));
        assert!(text.contains("30 100"), "{text:?}");
        terminals.write(info.id, b"exit 0\n").unwrap();
        sink.wait_for("exit", |_, exit| exit == Some(Some(0)));
    }

    #[test]
    fn the_environment_identifies_quark_and_honours_overrides() {
        let sink = Arc::new(Collector::default());
        let terminals = Terminals::new(sink.clone());
        let dir = std::env::temp_dir();
        let mut opts = options("sh", &["-c", "echo $TERM/$TERM_PROGRAM/$QUARK_TEST; pwd"]);
        opts.env.insert("QUARK_TEST".into(), "yes".into());
        opts.cwd = Some(dir.to_string_lossy().into_owned());
        terminals.spawn(opts, None).unwrap();
        let text = sink.wait_for("exit", |_, exit| exit.is_some());
        assert!(text.contains("xterm-256color/Quark/yes"), "{text:?}");
        let canonical = dir.canonicalize().unwrap();
        assert!(
            text.contains(&*dir.to_string_lossy()) || text.contains(&*canonical.to_string_lossy()),
            "{text:?}"
        );
    }

    #[test]
    fn killing_a_session_ends_it() {
        let sink = Arc::new(Collector::default());
        let terminals = Terminals::new(sink.clone());
        let info = terminals
            .spawn(options("sh", &["-c", "sleep 600"]), None)
            .unwrap();
        terminals.kill(info.id).unwrap();
        sink.wait_for("exit", |_, exit| exit.is_some());
        assert!(terminals.write(info.id, b"x").is_err());
        assert!(terminals.kill(info.id).is_err());
    }

    #[test]
    fn missing_programs_are_reported_as_such() {
        let terminals = Terminals::new(Arc::new(events::NullSink));
        let error = terminals
            .spawn(options("quark-no-such-program", &[]), None)
            .unwrap_err();
        assert_eq!(error.kind, ErrorKind::MissingTool);
    }
}
