// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! A running agent: its process, and the connection the protocol's SDK
//! keeps to it over the process's standard streams.

use std::{path::Path, pin::Pin, process::Stdio, sync::Arc, time::Duration};

use agent_client_protocol::{
    Agent, ByteStreams, Client,
    schema::ProtocolVersion,
    v1::{
        ConnectionTo,
        schema::{
            ClientCapabilities, ClientSessionCapabilities, CompactionCapabilities,
            FileSystemCapabilities, Implementation, InitializeRequest, InitializeResponse,
        },
    },
};
use parking_lot::Mutex;
use tokio::{
    io::{AsyncBufReadExt, BufReader},
    process::{ChildStderr, ChildStdin, ChildStdout},
    sync::oneshot,
};
use tokio_util::{
    compat::{TokioAsyncReadCompatExt, TokioAsyncWriteCompatExt},
    sync::CancellationToken,
};

use super::launch::Launch;
use crate::error::clip;

/// How long an agent gets to answer the handshake. A package runner may be
/// fetching the adapter first, which on a slow line takes minutes.
const START_TIMEOUT: Duration = Duration::from_secs(15 * 60);
/// How much of what the agent wrote to its standard error is kept.
const LOG_KEPT: usize = 4000;
/// How much of that is shown when the agent is gone.
const LOG_SHOWN: usize = 600;

/// The agent's process. On Unix it leads a process group of its own, so
/// that stopping it also stops what it started: `npx` is a script that runs
/// `node`, which runs the harness.
struct Process {
    #[cfg(unix)]
    child: Box<dyn process_wrap::tokio::ChildWrapper>,
    #[cfg(not(unix))]
    child: tokio::process::Child,
}

type Streams = (ChildStdin, ChildStdout, ChildStderr);

/// The two ends of an agent's streams, and what there is of the program
/// behind them.
pub(crate) struct Wire {
    /// What Quark writes: the agent's standard input.
    pub writer: Pin<Box<dyn futures::AsyncWrite + Send>>,
    /// What the agent writes: its standard output.
    pub reader: Pin<Box<dyn futures::AsyncRead + Send>>,
    stderr: Option<ChildStderr>,
    process: Option<Process>,
}

impl Wire {
    /// Streams with no program of Quark's behind them: an agent that runs
    /// in this process, as the tests have.
    #[cfg(test)]
    pub(crate) fn over(
        writer: impl futures::AsyncWrite + Send + 'static,
        reader: impl futures::AsyncRead + Send + 'static,
    ) -> Self {
        Self {
            writer: Box::pin(writer),
            reader: Box::pin(reader),
            stderr: None,
            process: None,
        }
    }
}

/// Gets the two ends of an agent's streams. Injected so that tests can put
/// an agent of their own at the other end.
pub(crate) type Dialer = Arc<dyn Fn(&Launch, &Path) -> std::io::Result<Wire> + Send + Sync>;

/// Starts the agent's program: how agents are reached outside of tests.
pub(crate) fn program_dialer() -> Dialer {
    Arc::new(|launch: &Launch, cwd: &Path| {
        let (process, (stdin, stdout, stderr)) = Process::spawn(launch, cwd)?;
        Ok(Wire {
            writer: Box::pin(stdin.compat_write()),
            reader: Box::pin(stdout.compat()),
            stderr: Some(stderr),
            process: Some(process),
        })
    })
}

impl Process {
    fn spawn(launch: &Launch, cwd: &Path) -> std::io::Result<(Process, Streams)> {
        let mut command = quark_proc::tokio_command(&launch.program);
        command
            .args(&launch.args)
            // `python` and `pytest` are the project's for the agent, too.
            .envs(quark_proc::venv::activation(cwd, cwd))
            .envs(launch.env.iter().map(|(name, value)| (name, value)))
            .current_dir(cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let missing = || std::io::Error::other("the program's standard streams are not there");
        #[cfg(unix)]
        {
            let mut wrapped = process_wrap::tokio::CommandWrap::from(command);
            wrapped.wrap(process_wrap::tokio::ProcessGroup::leader());
            let mut child = wrapped.spawn()?;
            let streams = (
                child.stdin().take().ok_or_else(missing)?,
                child.stdout().take().ok_or_else(missing)?,
                child.stderr().take().ok_or_else(missing)?,
            );
            Ok((Process { child }, streams))
        }
        #[cfg(not(unix))]
        {
            let mut child = command.spawn()?;
            let streams = (
                child.stdin.take().ok_or_else(missing)?,
                child.stdout.take().ok_or_else(missing)?,
                child.stderr.take().ok_or_else(missing)?,
            );
            Ok((Process { child }, streams))
        }
    }

    /// Stop the process and what it started. Best effort: it may be gone.
    fn stop(&mut self) {
        #[cfg(not(unix))]
        if let Some(pid) = self.child.id() {
            quark_proc::kill_tree(pid);
        }
        let _ = self.child.start_kill();
    }
}

/// A connection to a running agent.
pub(crate) struct Connection {
    /// What the agent is called, for messages: "Claude Code".
    pub name: String,
    /// The command line it was started with. A provider whose command has
    /// changed since gets a new process.
    pub command: String,
    pub cx: ConnectionTo<Agent>,
    /// What the agent said about itself in the handshake.
    pub info: InitializeResponse,
    /// Ends the connection when cancelled.
    stop: CancellationToken,
    /// Fires when the connection has ended, whatever the reason.
    gone: CancellationToken,
    /// The last of what the agent wrote to its standard error.
    log: Arc<Mutex<String>>,
    process: Mutex<Option<Process>>,
}

/// Keep the end of what the agent writes to its standard error: it is what
/// explains an agent that will not start. Nothing of it is logged, since a
/// harness may print what the user is working on.
async fn follow(stderr: ChildStderr, log: Arc<Mutex<String>>) {
    let mut lines = BufReader::new(stderr).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        let mut log = log.lock();
        log.push_str(&line);
        log.push('\n');
        if log.len() > LOG_KEPT * 2 {
            let mut cut = log.len() - LOG_KEPT;
            while !log.is_char_boundary(cut) {
                cut += 1;
            }
            log.drain(..cut);
        }
    }
}

/// What to tell the user when the agent's program cannot be found.
fn missing_program(program: &str) -> String {
    let hint = match program {
        "npx" | "npm" | "node" => "It comes with Node.js: install that from https://nodejs.org.",
        "bunx" | "bun" => "It comes with Bun: install that from https://bun.sh.",
        _ => "Install it, or give the full path of the program in the agent's command.",
    };
    format!("The program `{program}` was not found. {hint}")
}

impl Connection {
    /// Start the agent in `cwd` and shake hands with it.
    pub(crate) async fn start(
        name: &str,
        launch: &Launch,
        cwd: &Path,
        dial: &Dialer,
        runtime: &tokio::runtime::Handle,
        cancel: &CancellationToken,
    ) -> Result<Arc<Connection>, String> {
        let Wire {
            writer,
            reader,
            stderr,
            mut process,
        } = dial(launch, cwd).map_err(|error| match error.kind() {
            std::io::ErrorKind::NotFound => missing_program(&launch.program),
            std::io::ErrorKind::PermissionDenied => {
                format!("Quark is not allowed to run `{}`: {error}.", launch.program)
            }
            _ => format!("`{}` could not be started: {error}.", launch.program),
        })?;
        let log = Arc::new(Mutex::new(String::new()));
        if let Some(stderr) = stderr {
            runtime.spawn(follow(stderr, Arc::clone(&log)));
        }

        let transport = ByteStreams::new(writer, reader);
        let (handed, receive) = oneshot::channel::<ConnectionTo<Agent>>();
        let stop = CancellationToken::new();
        let gone = CancellationToken::new();
        let driver = {
            let (stop, gone) = (stop.clone(), gone.clone());
            let label = name.to_owned();
            async move {
                let outcome = Client
                    .v1()
                    .name("quark")
                    .connect_with(transport, async move |cx: ConnectionTo<Agent>| {
                        let closed = cx.clone();
                        // The receiver is only gone when starting was given up.
                        let _ = handed.send(cx);
                        tokio::select! {
                            () = stop.cancelled() => {}
                            () = closed.incoming_closed() => {}
                        }
                        Ok(())
                    })
                    .await;
                if let Err(error) = outcome {
                    log::warn!("the connection to {label} ended: {}", error.message);
                }
                gone.cancel();
            }
        };
        runtime.spawn(driver);

        let shaken = async {
            let cx = receive
                .await
                .map_err(|_| "the connection could not be set up".to_owned())?;
            let capabilities = ClientCapabilities::new()
                .fs(FileSystemCapabilities::new()
                    .read_text_file(true)
                    .write_text_file(true))
                .session(
                    // Agents tell that they sum a conversation up only to a
                    // client that says it can show it.
                    ClientSessionCapabilities::new().compaction(CompactionCapabilities::new()),
                )
                .terminal(false);
            let request = InitializeRequest::new(ProtocolVersion::V1)
                .client_capabilities(capabilities)
                .client_info(
                    Implementation::new("quark", env!("CARGO_PKG_VERSION")).title("Quark"),
                );
            let info = cx
                .send_request(request)
                .block_task()
                .await
                .map_err(|error| error.message)?;
            Ok::<_, String>((cx, info))
        };
        let outcome = tokio::select! {
            outcome = tokio::time::timeout(START_TIMEOUT, shaken) => match outcome {
                Ok(outcome) => outcome,
                Err(_) => Err("it did not answer in time".to_owned()),
            },
            () = gone.cancelled() => Err("it stopped before it answered".to_owned()),
            () = cancel.cancelled() => Err(String::new()),
        };
        match outcome {
            Ok((cx, info)) if info.protocol_version == ProtocolVersion::V1 => {
                Ok(Arc::new(Connection {
                    name: name.to_owned(),
                    command: launch.shown(),
                    cx,
                    info,
                    stop,
                    gone,
                    log,
                    process: Mutex::new(process),
                }))
            }
            Ok(_) => {
                stop.cancel();
                if let Some(process) = process.as_mut() {
                    process.stop();
                }
                Err(format!(
                    "{name} speaks a version of the Agent Client Protocol that Quark does not: \
                     update one of the two."
                ))
            }
            Err(problem) => {
                stop.cancel();
                if let Some(process) = process.as_mut() {
                    process.stop();
                }
                if problem.is_empty() {
                    // Stopped by the user: nothing went wrong.
                    return Err(String::new());
                }
                // The log is read after the process has had a moment to say
                // why it is going.
                tokio::time::sleep(Duration::from_millis(150)).await;
                let said = tail(&log.lock());
                Err(match said.is_empty() {
                    true => format!("{name} could not be started: {problem}."),
                    false => format!("{name} could not be started: {problem}. It said:\n{said}"),
                })
            }
        }
    }

    /// Whether the connection has ended.
    pub(crate) fn is_gone(&self) -> bool {
        self.gone.is_cancelled()
    }

    /// Resolves when the connection has ended.
    pub(crate) async fn gone(&self) {
        self.gone.cancelled().await;
    }

    /// What to say of an agent that went away in the middle of something.
    pub(crate) fn obituary(&self) -> String {
        let said = tail(&self.log.lock());
        match said.is_empty() {
            true => format!(
                "{} stopped unexpectedly. Send the message again.",
                self.name
            ),
            false => format!(
                "{} stopped unexpectedly. The last it said:\n{said}",
                self.name
            ),
        }
    }

    /// End the connection and stop the agent's process.
    pub(crate) fn stop(&self) {
        self.stop.cancel();
        if let Some(mut process) = self.process.lock().take() {
            process.stop();
        }
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        self.stop();
    }
}

/// The end of the agent's log, short enough for a message.
fn tail(log: &str) -> String {
    let log = log.trim();
    if log.chars().count() <= LOG_SHOWN {
        return log.to_owned();
    }
    let skip = log.chars().count() - LOG_SHOWN;
    let cut: String = log.chars().skip(skip).collect();
    // From the start of a line, where there is one.
    match cut.split_once('\n') {
        Some((_, rest)) if !rest.trim().is_empty() => format!("…\n{}", rest.trim()),
        _ => format!("…{}", clip(&cut, LOG_SHOWN)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_end_of_a_long_log_is_what_is_shown() {
        assert_eq!(tail("  one line\n"), "one line");
        let long: String = (0..200).map(|n| format!("line number {n}\n")).collect();
        let shown = tail(&long);
        assert!(shown.starts_with("…\nline number"), "{shown}");
        assert!(shown.ends_with("line number 199"));
        assert!(shown.chars().count() <= LOG_SHOWN + 2);
    }

    #[test]
    fn a_missing_program_says_what_to_install() {
        assert!(missing_program("npx").contains("Node.js"));
        assert!(missing_program("bunx").contains("Bun"));
        assert!(missing_program("my-agent").contains("full path"));
    }
}
