// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! Running a command in the user's shell.

use std::{process::Stdio, sync::Arc, time::Duration};

use parking_lot::Mutex;
use serde_json::Value;
use tokio::io::{AsyncRead, AsyncReadExt};

use super::{
    ToolContext, ToolOutcome, optional_number, optional_text, output::strip_terminal_codes,
    path::Workspace, text,
};

const DEFAULT_TIMEOUT: u64 = 120;
const MAX_TIMEOUT: u64 = 600;
/// Output beyond this is dropped while the command runs; the cap applied to
/// what the model reads is far lower.
const MAX_CAPTURE: usize = 4 * 1024 * 1024;

/// Append what `stream` produces to the shared buffer, in arrival order.
async fn drain(mut stream: impl AsyncRead + Unpin, into: Arc<Mutex<Vec<u8>>>) {
    let mut chunk = [0u8; 8192];
    loop {
        match stream.read(&mut chunk).await {
            Ok(0) | Err(_) => break,
            Ok(count) => {
                let mut buffer = into.lock();
                if buffer.len() < MAX_CAPTURE {
                    buffer.extend_from_slice(&chunk[..count]);
                }
            }
        }
    }
}

pub(super) async fn run_command(ctx: &ToolContext, args: &Value) -> Result<ToolOutcome, String> {
    let space = Workspace::open(ctx.host.workspace_root())?;
    let line = text(args, "command")?.trim().to_owned();
    if line.is_empty() {
        return Err("The command is empty.".to_owned());
    }
    let cwd = space.resolve(optional_text(args, "cwd")?.unwrap_or("."))?;
    if !cwd.real.is_dir() {
        return Err(format!("{} is not a directory.", cwd.relative));
    }
    let limit = optional_number(args, "timeout_seconds")?
        .unwrap_or(DEFAULT_TIMEOUT)
        .clamp(1, MAX_TIMEOUT);

    // As in a terminal of the project: its Python environment is active.
    let environment = space
        .resolve(".")
        .map(|root| quark_proc::venv::activation(&cwd.real, &root.real))?;
    let (program, arguments) = quark_proc::shell_command(&line);
    let mut command = quark_proc::tokio_command(&program);
    command
        .args(&arguments)
        .current_dir(&cwd.real)
        .env("TERM", "dumb")
        .envs(environment)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let mut child = command
        .spawn()
        .map_err(|error| format!("Could not start the shell ({program}): {error}"))?;
    let pid = child.id();
    let captured = Arc::new(Mutex::new(Vec::new()));
    let readers = [
        child
            .stdout
            .take()
            .map(|out| tokio::spawn(drain(out, captured.clone()))),
        child
            .stderr
            .take()
            .map(|err| tokio::spawn(drain(err, captured.clone()))),
    ];

    enum End {
        Exited(Option<i32>),
        TimedOut,
        Cancelled,
    }
    let end = tokio::select! {
        status = child.wait() => End::Exited(status.ok().and_then(|status| status.code())),
        () = tokio::time::sleep(Duration::from_secs(limit)) => End::TimedOut,
        () = ctx.cancel.cancelled() => End::Cancelled,
    };
    if !matches!(end, End::Exited(_)) {
        // The shell's children first: they are found through their parent.
        if let Some(pid) = pid {
            let _ = tokio::task::spawn_blocking(move || quark_proc::kill_tree(pid)).await;
        }
        let _ = child.kill().await;
    }
    // A background process the command left behind keeps the pipes open;
    // the output so far is all there will be.
    for reader in readers.into_iter().flatten() {
        let abort = reader.abort_handle();
        if tokio::time::timeout(Duration::from_millis(500), reader)
            .await
            .is_err()
        {
            abort.abort();
        }
    }
    let bytes = std::mem::take(&mut *captured.lock());
    let mut output = strip_terminal_codes(&String::from_utf8_lossy(&bytes));
    if !output.is_empty() && !output.ends_with('\n') {
        output.push('\n');
    }
    let ok = match end {
        End::Exited(Some(0)) => {
            output.push_str("Exit code: 0");
            true
        }
        End::Exited(Some(code)) => {
            output.push_str(&format!("Exit code: {code}"));
            false
        }
        End::Exited(None) => {
            output.push_str("The command was ended by a signal.");
            false
        }
        End::TimedOut => {
            output.push_str(&format!(
                "The command did not finish within {limit} seconds and was stopped."
            ));
            false
        }
        End::Cancelled => {
            output.push_str("The command was stopped because the user cancelled.");
            false
        }
    };
    Ok(ToolOutcome::done(ok, &output, None, Vec::new()))
}
