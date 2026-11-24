// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! Running the `git` executable for everything that changes a repository.
//!
//! Git is started through `quark-proc` (repaired `PATH`, no console window)
//! in a way that cannot stall the interface: it has no terminal to prompt on,
//! no pager, no editor, a closed standard input and a time limit. Output is
//! requested in plain English so that it reads the same on every machine.

use std::{
    ffi::{OsStr, OsString},
    io::{Read, Write},
    path::{Path, PathBuf},
    process::{Child, ChildStdin, Command, Stdio},
    sync::{Arc, Mutex, mpsc},
    thread,
    time::{Duration, Instant},
};

use quark_protocol::{Error, ErrorKind, Result};

use crate::repo::Repo;

/// The time limit for operations that only touch the index or the
/// references.
pub(crate) const LOCAL_TIMEOUT: Duration = Duration::from_secs(30);

/// The time limit for operations that talk to a remote.
pub(crate) const NETWORK_TIMEOUT: Duration = Duration::from_secs(120);

/// The time limit for operations that rewrite the work tree or run the
/// user's hooks (commit, checkout, stash). Stopping one of those half-way
/// through is worse than waiting, and hooks or a signing prompt can
/// legitimately take minutes, so the limit is generous.
pub(crate) const WORKTREE_TIMEOUT: Duration = Duration::from_secs(600);

/// How long to keep reading output after Git itself has exited. A helper it
/// left behind (an SSH connection kept open for reuse, for instance) can hold
/// the pipe open for much longer than that.
const DRAIN_GRACE: Duration = Duration::from_millis(250);

/// Variables that point Git at a particular repository. Quark always names
/// the repository by its directory, so a value inherited from whatever
/// started Quark (a hook, a `git` alias) must not redirect a command.
const REPOSITORY_ENV: &[&str] = &[
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_INDEX_FILE",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_COMMON_DIR",
    "GIT_NAMESPACE",
    "GIT_PREFIX",
];

/// Whether the `git` executable is available, with its version string
/// (`"2.47.1"`, without the `git version` prefix).
pub fn git_version() -> Option<String> {
    let program = quark_proc::find("git")?;
    let output = Git::with_program(program, None)
        .args(["--version"])
        .output()
        .ok()?;
    if !output.success {
        return None;
    }
    let line = output.stdout_text();
    let version = line.trim();
    let version = version
        .strip_prefix("git version ")
        .unwrap_or(version)
        .trim();
    (!version.is_empty()).then(|| version.to_owned())
}

/// The error for every write operation when Git is not installed.
fn missing_git() -> Error {
    Error::missing_tool(
        "Git is not installed, or not on your PATH. Install it from https://git-scm.com/downloads \
         (or with your package manager) to stage, commit and sync. Viewing changes and history \
         works without it.",
    )
}

/// What a finished `git` process left behind.
pub(crate) struct Output {
    /// True when Git exited with status zero.
    pub success: bool,
    /// Everything written to standard output.
    pub stdout: Vec<u8>,
    /// Everything written to standard error — or, for a
    /// [combined](Git::combined) run, nothing: it is part of `stdout` then.
    pub stderr: Vec<u8>,
    /// Set when Git was stopped because it ran into its time limit.
    pub timed_out: Option<Duration>,
}

impl Output {
    /// Standard output as text.
    pub fn stdout_text(&self) -> String {
        String::from_utf8_lossy(&self.stdout).into_owned()
    }

    /// The message to show when the command failed: what Git wrote to
    /// standard error, or to standard output when it explained itself there
    /// (`git commit` does), trimmed.
    pub fn failure_message(&self, what: &str) -> String {
        if let Some(limit) = self.timed_out {
            return timeout_message(what, limit);
        }
        let stderr = String::from_utf8_lossy(&self.stderr);
        let stdout = String::from_utf8_lossy(&self.stdout);
        let message = match (stderr.trim(), stdout.trim()) {
            ("", "") => return format!("{what} failed without saying why."),
            ("", stdout) => stdout,
            (stderr, _) => stderr,
        };
        message.to_owned()
    }
}

fn timeout_message(what: &str, limit: Duration) -> String {
    format!(
        "{what} did not finish within {} seconds and was stopped.",
        limit.as_secs()
    )
}

/// What every operation that changes a repository starts with: the Git
/// executable and the repository to run it in.
pub(crate) struct Session {
    program: PathBuf,
    /// The repository the commands run in.
    pub repo: Repo,
}

impl Session {
    /// Find Git, then the repository containing `path`.
    ///
    /// Git is looked for first: when it is missing, that is the problem the
    /// user has to solve, wherever `path` points.
    pub fn open(path: &Path) -> Result<Self> {
        let program = program()?;
        let repo = crate::repo::open(path)?;
        Ok(Self { program, repo })
    }

    /// A Git command that runs in the root of the repository.
    pub fn git(&self) -> Git {
        Git::with_program(self.program.clone(), Some(&self.repo.root))
    }
}

/// The Git executable, or [`ErrorKind::MissingTool`] when it is not
/// installed.
pub(crate) fn program() -> Result<PathBuf> {
    quark_proc::find("git").ok_or_else(missing_git)
}

/// A `git` invocation under construction.
pub(crate) struct Git {
    command: Command,
    /// The sub-command and its arguments, for error messages.
    summary: String,
    timeout: Duration,
    stdin: Option<Vec<u8>>,
    combined: bool,
}

impl Git {
    /// A Git command that runs in `dir`, or [`ErrorKind::MissingTool`] when
    /// Git is not installed.
    pub fn new(dir: &Path) -> Result<Self> {
        Ok(Self::with_program(program()?, Some(dir)))
    }

    fn with_program(program: PathBuf, dir: Option<&Path>) -> Self {
        let mut command = quark_proc::command(program);
        if let Some(dir) = dir {
            command.current_dir(dir);
        }
        for name in REPOSITORY_ENV {
            command.env_remove(name);
        }
        command
            // Never wait for an answer nobody can give: no prompt on a
            // terminal, no editor, no pager.
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_EDITOR", "true")
            .env("GIT_SEQUENCE_EDITOR", "true")
            .env("GIT_MERGE_AUTOEDIT", "no")
            .env("GIT_PAGER", "cat")
            .env("PAGER", "cat")
            // Do not take the index lock for housekeeping; the user may be
            // running Git in a terminal at the same time.
            .env("GIT_OPTIONAL_LOCKS", "0")
            // Messages are shown as they are and sometimes recognised, so
            // they must not depend on the user's locale.
            .env("LC_ALL", "C")
            .args([
                "--no-pager",
                "-c",
                "core.quotepath=off",
                "-c",
                "color.ui=never",
            ]);
        Self {
            command,
            summary: String::from("git"),
            timeout: LOCAL_TIMEOUT,
            stdin: None,
            combined: false,
        }
    }

    /// Append arguments. The first ones name the sub-command and show up in
    /// error messages.
    pub fn args<I, S>(mut self, args: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        for arg in args {
            let arg = arg.as_ref();
            // Enough to recognise the command; never the paths or messages.
            if self.summary.split(' ').count() < 2 && !arg.to_string_lossy().starts_with('-') {
                self.summary.push(' ');
                self.summary.push_str(&arg.to_string_lossy());
            }
            self.command.arg(arg);
        }
        self
    }

    /// Append one argument that is data (a path, a name, a message) and must
    /// not influence the summary used in error messages.
    pub fn value(mut self, value: impl AsRef<OsStr>) -> Self {
        self.command.arg(value);
        self
    }

    /// Append many data arguments, see [`Git::value`].
    pub fn values<I, S>(mut self, values: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        self.command.args(values);
        self
    }

    /// Take the paths that follow literally: no wildcards, no pathspec
    /// magic. A file may well be called `*.txt` or `:(top)`. This is an
    /// option of `git` itself, so it has to come before the sub-command.
    pub fn literal_pathspecs(mut self) -> Self {
        self.command.arg("--literal-pathspecs");
        self
    }

    /// Change the time limit (30 seconds unless set).
    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// Feed `input` to Git's standard input, which is closed otherwise.
    pub fn stdin(mut self, input: impl Into<Vec<u8>>) -> Self {
        self.stdin = Some(input.into());
        self
    }

    /// Capture standard error interleaved with standard output, in the order
    /// Git wrote them, for output that is shown to the user as a whole.
    pub fn combined(mut self) -> Self {
        self.combined = true;
        self
    }

    /// Run Git and fail unless it exits with status zero. The error message
    /// is what Git printed.
    pub fn run(self) -> Result<Output> {
        let summary = self.summary.clone();
        let output = self.output()?;
        if output.success {
            Ok(output)
        } else {
            Err(Error::other(output.failure_message(&summary)))
        }
    }

    /// Run Git and return whatever it did; only failing to start it at all is
    /// an error.
    pub fn output(self) -> Result<Output> {
        execute(
            self.command,
            &self.summary,
            self.timeout,
            self.stdin,
            self.combined,
        )
    }
}

/// Run `command` to completion or to its time limit, collecting its output.
///
/// `stdin` is written to the child's standard input, which is closed when
/// there is none. With `combined`, standard error is captured interleaved
/// with standard output, in the order the child wrote them.
fn execute(
    mut command: Command,
    summary: &str,
    timeout: Duration,
    stdin: Option<Vec<u8>>,
    combined: bool,
) -> Result<Output> {
    command.stdin(if stdin.is_some() {
        Stdio::piped()
    } else {
        Stdio::null()
    });

    let (mut child, stdout, stderr) = if combined {
        let (reader, writer) = std::io::pipe().map_err(|err| spawn_error(summary, &err))?;
        let second = writer
            .try_clone()
            .map_err(|err| spawn_error(summary, &err))?;
        command.stdout(writer).stderr(second);
        let child = command.spawn().map_err(|err| spawn_error(summary, &err))?;
        // The command keeps its own copies of the write ends alive; without
        // dropping them the reader would never see the end.
        drop(command);
        (child, Collector::start(reader), None)
    } else {
        command.stdout(Stdio::piped()).stderr(Stdio::piped());
        let mut child = command.spawn().map_err(|err| spawn_error(summary, &err))?;
        let stdout = child.stdout.take().map(Collector::start);
        let stderr = child.stderr.take().map(Collector::start);
        match stdout {
            Some(stdout) => (child, stdout, stderr),
            None => {
                // Cannot happen with piped output, but a child must never be
                // left running behind an error.
                stop(&mut child);
                return Err(Error::other(format!(
                    "Could not read the output of {summary}."
                )));
            }
        }
    };

    if let (Some(input), Some(pipe)) = (stdin, child.stdin.take()) {
        feed(pipe, input);
    }

    let exit = wait(&mut child, timeout);
    let stdout = stdout.finish();
    let stderr = stderr.map(Collector::finish).unwrap_or_default();
    match exit {
        Exit::Status(success) => Ok(Output {
            success,
            stdout,
            stderr,
            timed_out: None,
        }),
        Exit::TimedOut => Ok(Output {
            success: false,
            stdout,
            stderr,
            timed_out: Some(timeout),
        }),
        Exit::Failed(err) => Err(Error::new(
            ErrorKind::Io,
            format!("Could not wait for {summary} to finish: {err}"),
        )),
    }
}

fn spawn_error(summary: &str, err: &std::io::Error) -> Error {
    // "Not found" at this point is either Git having disappeared since it
    // was located, or the directory to run it in.
    if err.kind() == std::io::ErrorKind::NotFound && quark_proc::find("git").is_none() {
        return missing_git();
    }
    Error::new(ErrorKind::Io, format!("Could not start {summary}: {err}"))
}

/// Write `input` to the child's standard input on a thread of its own, so a
/// child that writes a lot before it reads cannot deadlock with us. The
/// thread is not joined: it ends when everything is written or the child
/// closes the pipe, whichever comes first.
fn feed(mut pipe: ChildStdin, input: Vec<u8>) {
    thread::spawn(move || {
        // A child that exits without reading everything closes the pipe;
        // that is its decision and its exit status tells the story.
        let _ = pipe.write_all(&input);
    });
}

enum Exit {
    Status(bool),
    TimedOut,
    Failed(std::io::Error),
}

/// Wait for `child`, stopping it (and what it started) at the deadline.
fn wait(child: &mut Child, timeout: Duration) -> Exit {
    let deadline = Instant::now() + timeout;
    // Most commands finish within a few milliseconds: poll quickly at first
    // and back off for the ones that do not.
    let mut pause = Duration::from_micros(500);
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Exit::Status(status.success()),
            Ok(None) => {}
            Err(err) => {
                stop(child);
                return Exit::Failed(err);
            }
        }
        let now = Instant::now();
        if now >= deadline {
            stop(child);
            return Exit::TimedOut;
        }
        thread::sleep(pause.min(deadline - now));
        pause = (pause * 2).min(Duration::from_millis(20));
    }
}

/// Stop `child` and its descendants (Git starts helpers for transports,
/// hooks and credential prompts) and reap it.
fn stop(child: &mut Child) {
    // Politely first: Git removes its lock files when it is asked to stop.
    quark_proc::kill_tree(child.id());
    let asked = Instant::now();
    while asked.elapsed() < Duration::from_secs(2) {
        if matches!(child.try_wait(), Ok(Some(_))) {
            return;
        }
        thread::sleep(Duration::from_millis(20));
    }
    let _ = child.kill();
    let _ = child.wait();
}

/// Collects everything a pipe delivers on a background thread.
struct Collector {
    buffer: Arc<Mutex<Vec<u8>>>,
    done: mpsc::Receiver<()>,
}

impl Collector {
    fn start(mut source: impl Read + Send + 'static) -> Self {
        let buffer = Arc::new(Mutex::new(Vec::new()));
        let (finished, done) = mpsc::channel();
        let sink = Arc::clone(&buffer);
        thread::spawn(move || {
            let mut chunk = [0u8; 8192];
            loop {
                match source.read(&mut chunk) {
                    Ok(0) | Err(_) => break,
                    Ok(read) => {
                        if let Ok(mut sink) = sink.lock() {
                            sink.extend_from_slice(&chunk[..read]);
                        }
                    }
                }
            }
            let _ = finished.send(());
        });
        Self { buffer, done }
    }

    /// What has been read. Called once the process has exited: the pipe
    /// normally ends at that moment, but a process Git left running in the
    /// background may keep it open, so the wait is bounded.
    fn finish(self) -> Vec<u8> {
        let _ = self.done.recv_timeout(DRAIN_GRACE);
        match self.buffer.lock() {
            Ok(mut buffer) => std::mem::take(&mut *buffer),
            Err(_) => Vec::new(),
        }
    }
}

/// Split `values` into batches whose combined length stays well below the
/// shortest command-line limit of the supported platforms (about 32,000
/// characters on Windows).
pub(crate) fn batches(values: &[OsString]) -> Vec<&[OsString]> {
    const BUDGET: usize = 16 * 1024;
    let mut batches = Vec::new();
    let mut start = 0;
    let mut used = 0;
    for (index, value) in values.iter().enumerate() {
        let cost = value.len() + 1;
        if index > start && used + cost > BUDGET {
            batches.push(&values[start..index]);
            start = index;
            used = 0;
        }
        used += cost;
    }
    if start < values.len() {
        batches.push(&values[start..]);
    }
    batches
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arguments_are_batched_below_the_command_line_limit() {
        assert!(batches(&[]).is_empty());
        let few: Vec<OsString> = vec!["a".into(), "b".into()];
        assert_eq!(batches(&few), [&few[..]]);

        let many: Vec<OsString> = (0..5000)
            .map(|n| format!("some/long/directory/file-{n}.txt").into())
            .collect();
        let split = batches(&many);
        assert!(split.len() > 1);
        assert_eq!(split.iter().map(|batch| batch.len()).sum::<usize>(), 5000);
        for batch in &split {
            assert!(batch.iter().map(|v| v.len() + 1).sum::<usize>() <= 16 * 1024);
        }

        // A single over-long value still gets a batch of its own.
        let huge: Vec<OsString> = vec!["x".repeat(40_000).into(), "y".into()];
        assert_eq!(batches(&huge).len(), 2);
    }

    #[test]
    fn failure_messages_prefer_standard_error() {
        let output = |stdout: &str, stderr: &str| Output {
            success: false,
            stdout: stdout.as_bytes().to_vec(),
            stderr: stderr.as_bytes().to_vec(),
            timed_out: None,
        };
        assert_eq!(
            output("out\n", "fatal: nope\n").failure_message("git x"),
            "fatal: nope"
        );
        assert_eq!(
            output("nothing to commit\n", "").failure_message("git commit"),
            "nothing to commit"
        );
        assert_eq!(
            output("", " \n").failure_message("git x"),
            "git x failed without saying why."
        );
        let timed_out = Output {
            timed_out: Some(Duration::from_secs(30)),
            ..output("", "")
        };
        assert_eq!(
            timed_out.failure_message("git add"),
            "git add did not finish within 30 seconds and was stopped."
        );
    }

    #[test]
    fn a_missing_git_is_a_missing_tool() {
        let err = missing_git();
        assert_eq!(err.kind, ErrorKind::MissingTool);
        assert!(err.message.contains("Git is not installed"));
        assert!(err.message.contains("https://git-scm.com"));
    }

    #[test]
    fn the_summary_names_the_command_but_never_its_data() {
        let git = Git::with_program(PathBuf::from("git"), None)
            .args(["stash", "push", "--message"])
            .value("secret message")
            .values(["--", "some/path"]);
        assert_eq!(git.summary, "git stash");
        let bare = Git::with_program(PathBuf::from("git"), None).args(["--version"]);
        assert_eq!(bare.summary, "git");
    }

    /// A shell command, to exercise the process plumbing without Git.
    #[cfg(unix)]
    fn sh(script: &str) -> Command {
        let mut command = quark_proc::command("sh");
        command.args(["-c", script]);
        command
    }

    #[cfg(unix)]
    #[test]
    fn output_and_exit_status_are_captured() {
        let output = execute(
            sh("echo out; echo err >&2; exit 3"),
            "test",
            LOCAL_TIMEOUT,
            None,
            false,
        )
        .unwrap();
        assert!(!output.success);
        assert_eq!(output.stdout, b"out\n");
        assert_eq!(output.stderr, b"err\n");
        assert_eq!(output.timed_out, None);
        assert_eq!(output.failure_message("test"), "err");

        let output = execute(sh("printf ok"), "test", LOCAL_TIMEOUT, None, false).unwrap();
        assert!(output.success);
        assert_eq!(output.stdout_text(), "ok");
    }

    #[cfg(unix)]
    #[test]
    fn combined_output_keeps_the_order_it_was_written_in() {
        let output = execute(
            sh("echo one; echo two >&2; echo three"),
            "test",
            LOCAL_TIMEOUT,
            None,
            true,
        )
        .unwrap();
        assert!(output.success);
        assert_eq!(output.stdout_text(), "one\ntwo\nthree\n");
        assert!(output.stderr.is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn standard_input_is_fed_or_closed() {
        let output = execute(
            sh("cat"),
            "test",
            LOCAL_TIMEOUT,
            Some(b"a message\n".to_vec()),
            false,
        )
        .unwrap();
        assert_eq!(output.stdout_text(), "a message\n");

        // Without input the child reads end-of-file instead of waiting.
        let started = Instant::now();
        let output = execute(sh("cat; echo done"), "test", LOCAL_TIMEOUT, None, false).unwrap();
        assert_eq!(output.stdout_text(), "done\n");
        assert!(started.elapsed() < Duration::from_secs(10));

        // Large output and large input at the same time do not deadlock.
        let big = vec![b'x'; 1024 * 1024];
        let output = execute(sh("cat"), "test", LOCAL_TIMEOUT, Some(big.clone()), false).unwrap();
        assert_eq!(output.stdout.len(), big.len());
    }

    #[cfg(unix)]
    #[test]
    fn a_command_that_runs_too_long_is_stopped() {
        let started = Instant::now();
        let output = execute(
            sh("echo started; sleep 60"),
            "git slow",
            Duration::from_millis(300),
            None,
            false,
        )
        .unwrap();
        assert!(started.elapsed() < Duration::from_secs(20));
        assert!(!output.success);
        assert_eq!(output.timed_out, Some(Duration::from_millis(300)));
        assert_eq!(output.stdout, b"started\n");
        assert_eq!(
            output.failure_message("git slow"),
            "git slow did not finish within 0 seconds and was stopped."
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_helper_left_running_does_not_hold_up_the_result() {
        // The background process inherits the output pipes and keeps them
        // open, as a persistent SSH connection does.
        let started = Instant::now();
        let output = execute(
            sh("sleep 5 & echo finished"),
            "test",
            LOCAL_TIMEOUT,
            None,
            true,
        )
        .unwrap();
        assert!(output.success);
        assert_eq!(output.stdout_text(), "finished\n");
        assert!(
            started.elapsed() < Duration::from_secs(4),
            "{:?}",
            started.elapsed()
        );
    }

    #[test]
    fn a_program_that_cannot_be_started_is_an_error() {
        let command = quark_proc::command("quark-git-test-no-such-program");
        let err = execute(command, "git nothing", LOCAL_TIMEOUT, None, false)
            .err()
            .expect("starting a missing program fails");
        assert!(matches!(err.kind, ErrorKind::Io | ErrorKind::MissingTool));
    }
}
