// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! The service's window on the machine: finding executables and starting
//! language servers.
//!
//! Everything that touches the operating system goes through the
//! [`Platform`] trait so that the tests can run the whole service against
//! scripted servers wired up with in-memory pipes.

use std::{
    future::Future,
    path::{Path, PathBuf},
    pin::Pin,
    process::Stdio,
};

use quark_protocol::{Error, ErrorKind, Result};
use tokio::io::{AsyncRead, AsyncWrite};

/// How to start a language server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LaunchCommand {
    pub(crate) program: PathBuf,
    pub(crate) args: Vec<String>,
    /// Working directory; the server inherits Quark's when `None`.
    pub(crate) cwd: Option<PathBuf>,
}

/// A started language server process.
pub(crate) trait ServerProcess: Send + 'static {
    /// The operating system's identifier of the process, while it runs.
    fn id(&self) -> Option<u32>;

    /// Resolves when the process has exited, with a description of how
    /// (`exit status: 0`, `signal: 9 (SIGKILL)` …).
    fn wait(&mut self) -> Pin<Box<dyn Future<Output = String> + Send + '_>>;

    /// End the process and its children now, and wait until it is gone.
    fn kill(&mut self) -> Pin<Box<dyn Future<Output = ()> + Send + '_>>;
}

/// The pipes of a started server and the handle on its process.
pub(crate) struct Launched {
    pub(crate) stdin: Box<dyn AsyncWrite + Send + Unpin>,
    pub(crate) stdout: Box<dyn AsyncRead + Send + Unpin>,
    pub(crate) stderr: Option<Box<dyn AsyncRead + Send + Unpin>>,
    pub(crate) process: Box<dyn ServerProcess>,
}

/// Access to executables. The lookups block; call them from a blocking
/// thread. [`Platform::launch`] must be called on the Tokio runtime.
pub(crate) trait Platform: Send + Sync + 'static {
    /// Locate `program` the way the user's shell would, looking in
    /// `extra_dirs` first.
    fn find(&self, program: &str, extra_dirs: &[PathBuf]) -> Option<PathBuf>;

    /// Whether `path` is one of rustup's proxies rather than a tool itself.
    fn is_rustup_proxy(&self, path: &Path) -> bool;

    /// The executable `rustup which <tool>` names for the toolchain that
    /// applies in `cwd`.
    fn rustup_which(&self, tool: &str, cwd: Option<&Path>) -> Option<PathBuf>;

    /// Start a server with its standard streams piped.
    fn launch(&self, command: &LaunchCommand) -> Result<Launched>;
}

/// The real machine, reached through `quark-proc`.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct SystemPlatform;

impl Platform for SystemPlatform {
    fn find(&self, program: &str, extra_dirs: &[PathBuf]) -> Option<PathBuf> {
        quark_proc::find_in(program, extra_dirs)
    }

    fn is_rustup_proxy(&self, path: &Path) -> bool {
        // rustup installs its proxies as links to (or copies of) the
        // `rustup` executable next to them.
        let Some(dir) = path.parent() else {
            return false;
        };
        let rustup = dir.join(format!("rustup{}", std::env::consts::EXE_SUFFIX));
        let same_target = match (std::fs::canonicalize(path), std::fs::canonicalize(&rustup)) {
            (Ok(tool), Ok(rustup)) => tool == rustup,
            _ => false,
        };
        let same_size = match (std::fs::metadata(path), std::fs::metadata(&rustup)) {
            (Ok(tool), Ok(rustup)) => tool.len() == rustup.len(),
            _ => false,
        };
        same_target || same_size
    }

    fn rustup_which(&self, tool: &str, cwd: Option<&Path>) -> Option<PathBuf> {
        let mut command = quark_proc::command("rustup");
        command
            .args(["which", tool])
            .stdin(Stdio::null())
            .stderr(Stdio::null());
        if let Some(cwd) = cwd.filter(|cwd| cwd.is_dir()) {
            command.current_dir(cwd);
        }
        let output = command.output().ok()?;
        if !output.status.success() {
            return None;
        }
        let path = PathBuf::from(String::from_utf8_lossy(&output.stdout).trim());
        path.is_file().then_some(path)
    }

    fn launch(&self, command: &LaunchCommand) -> Result<Launched> {
        let mut process = quark_proc::tokio_command(&command.program);
        process
            .args(&command.args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if let Some(cwd) = command.cwd.as_deref().filter(|cwd| cwd.is_dir()) {
            process.current_dir(cwd);
        }
        let mut child = process.spawn().map_err(|error| {
            Error::new(
                if error.kind() == std::io::ErrorKind::NotFound {
                    ErrorKind::MissingTool
                } else {
                    ErrorKind::Io
                },
                format!("Could not start {}: {error}", command.program.display()),
            )
        })?;
        let (Some(stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else {
            // Both were requested as pipes above, so this cannot happen; if
            // it somehow does, the child is killed when `child` is dropped.
            return Err(Error::new(
                ErrorKind::Io,
                format!(
                    "Could not connect to {}: its standard streams are not available",
                    command.program.display()
                ),
            ));
        };
        let stderr = child
            .stderr
            .take()
            .map(|stderr| Box::new(stderr) as Box<dyn AsyncRead + Send + Unpin>);
        Ok(Launched {
            stdin: Box::new(stdin),
            stdout: Box::new(stdout),
            stderr,
            process: Box::new(ChildProcess(child)),
        })
    }
}

struct ChildProcess(tokio::process::Child);

impl ServerProcess for ChildProcess {
    fn id(&self) -> Option<u32> {
        self.0.id()
    }

    fn wait(&mut self) -> Pin<Box<dyn Future<Output = String> + Send + '_>> {
        Box::pin(async move {
            match self.0.wait().await {
                Ok(status) => status.to_string(),
                Err(error) => format!("its exit could not be observed: {error}"),
            }
        })
    }

    fn kill(&mut self) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
        Box::pin(async move {
            if let Some(pid) = self.0.id() {
                // Servers start helpers of their own (cargo, tsserver, proc
                // macro expanders). They have to be found while their
                // parent is still alive, so the tree goes first.
                let _ = tokio::task::spawn_blocking(move || quark_proc::kill_tree(pid)).await;
            }
            let _ = self.0.kill().await;
        })
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    fn sh(script: &str) -> LaunchCommand {
        LaunchCommand {
            program: PathBuf::from("sh"),
            args: vec!["-c".into(), script.into()],
            cwd: None,
        }
    }

    #[tokio::test]
    async fn a_real_process_is_started_with_piped_streams() {
        let mut launched = SystemPlatform
            .launch(&sh("read line; echo \"got $line\"; echo oops >&2; exit 3"))
            .unwrap();
        assert!(launched.process.id().is_some());
        launched.stdin.write_all(b"hello\n").await.unwrap();
        let mut out = String::new();
        launched.stdout.read_to_string(&mut out).await.unwrap();
        assert_eq!(out, "got hello\n");
        let mut err = String::new();
        launched
            .stderr
            .as_mut()
            .unwrap()
            .read_to_string(&mut err)
            .await
            .unwrap();
        assert_eq!(err, "oops\n");
        assert_eq!(launched.process.wait().await, "exit status: 3");
    }

    #[tokio::test]
    async fn the_working_directory_is_honoured() {
        let dir = tempfile::tempdir().unwrap();
        let mut command = sh("pwd");
        command.cwd = Some(dir.path().to_path_buf());
        let mut launched = SystemPlatform.launch(&command).unwrap();
        let mut out = String::new();
        launched.stdout.read_to_string(&mut out).await.unwrap();
        assert_eq!(
            std::fs::canonicalize(out.trim()).unwrap(),
            std::fs::canonicalize(dir.path()).unwrap()
        );
    }

    #[tokio::test]
    async fn killing_ends_a_process_that_would_not_stop() {
        // `exec`, so that the process is the sleeper whatever shell `sh` is.
        // A shell that starts its last command as a child (dash does) ends
        // by itself once that child is gone, with a status of its own.
        let mut launched = SystemPlatform.launch(&sh("exec sleep 600")).unwrap();
        launched.process.kill().await;
        let status = launched.process.wait().await;
        assert!(status.contains("signal"), "{status}");
        assert_eq!(launched.process.id(), None);
    }

    #[tokio::test]
    async fn a_missing_program_is_a_missing_tool() {
        let error = SystemPlatform
            .launch(&LaunchCommand {
                program: PathBuf::from("/nonexistent/quark-test-language-server"),
                args: Vec::new(),
                cwd: None,
            })
            .err()
            .unwrap();
        assert_eq!(error.kind, ErrorKind::MissingTool);
        assert!(error.message.contains("quark-test-language-server"));
    }

    #[test]
    fn ordinary_tools_are_not_rustup_proxies() {
        let dir = tempfile::tempdir().unwrap();
        let tool = dir.path().join("rust-analyzer");
        std::fs::write(&tool, b"#!/bin/sh\n").unwrap();
        assert!(!SystemPlatform.is_rustup_proxy(&tool));
        // A link to `rustup` next to it is one.
        let rustup = dir.path().join("rustup");
        std::fs::write(&rustup, b"#!/bin/sh\nexit 0\n# rustup\n").unwrap();
        assert!(!SystemPlatform.is_rustup_proxy(&tool));
        let proxy = dir.path().join("cargo");
        std::os::unix::fs::symlink(&rustup, &proxy).unwrap();
        assert!(SystemPlatform.is_rustup_proxy(&proxy));
        assert_eq!(SystemPlatform.find("", &[]), None);
    }
}
