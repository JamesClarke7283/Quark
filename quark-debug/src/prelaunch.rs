// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! The command that runs before a program is debugged, usually its build.

use std::{path::Path, process::Stdio, sync::Arc, time::Duration};

use quark_protocol::debug::OutputCategory;
use tokio::io::{AsyncBufReadExt, BufReader};

use crate::{
    cargo::{self, Artifact, CargoLine},
    process::{self, ProcessTree},
    session::SessionCore,
};

/// Why the pre-launch command did not lead to a launch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PrelaunchError {
    /// It could not run or it failed; the message is for the user.
    Failed(String),
    /// The session was stopped while it ran.
    Cancelled,
}

/// Run `program` with `args` to completion, showing what it prints in the
/// debug console.
///
/// With `cargo` the standard output is read as Cargo's JSON message stream:
/// diagnostics are shown as text and the executables that were built are
/// returned. The command is killed if the session is asked to end.
pub(crate) async fn run(
    core: &Arc<SessionCore>,
    program: &str,
    args: &[String],
    cwd: Option<&Path>,
    cargo: bool,
) -> Result<Vec<Artifact>, PrelaunchError> {
    let mut command = quark_proc::tokio_command(program);
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(cwd) = cwd.filter(|cwd| cwd.is_dir()) {
        command.current_dir(cwd);
    }
    core.output(
        OutputCategory::Console,
        format!("> {}\n", command_line(program, args)),
    );
    let mut child = ProcessTree::new(command.spawn().map_err(|error| {
        PrelaunchError::Failed(format!(
            "The pre-launch command `{program}` could not be started: {error}"
        ))
    })?);

    let mut pumps = Vec::new();
    if let Some(stderr) = child.stderr.take() {
        pumps.push(process::pump_output(
            stderr,
            core.clone(),
            OutputCategory::Console,
            None,
        ));
    }
    let stdout = child.stdout.take();
    let reader_core = core.clone();
    let reader = tokio::spawn(async move {
        let mut artifacts = Vec::new();
        let Some(stdout) = stdout else {
            return artifacts;
        };
        let mut lines = BufReader::new(stdout);
        let mut line = Vec::new();
        loop {
            line.clear();
            match lines.read_until(b'\n', &mut line).await {
                Ok(0) | Err(_) => break,
                Ok(_) => {}
            }
            let text = String::from_utf8_lossy(&line);
            if !cargo {
                reader_core.output(OutputCategory::Console, text.replace("\r\n", "\n"));
                continue;
            }
            match cargo::parse_line(&text) {
                CargoLine::Artifact(artifact) => artifacts.push(artifact),
                CargoLine::Diagnostic(rendered) => {
                    let mut rendered = rendered;
                    if !rendered.ends_with('\n') {
                        rendered.push('\n');
                    }
                    reader_core.output(OutputCategory::Console, rendered);
                }
                CargoLine::Text(other) => {
                    reader_core.output(OutputCategory::Console, format!("{other}\n"));
                }
                CargoLine::Finished { .. } | CargoLine::Ignored => {}
            }
        }
        artifacts
    });

    let status = tokio::select! {
        status = child.wait() => status,
        _ = core.wait_end() => {
            process::stop_child(&mut child, Duration::from_secs(2)).await;
            reader.abort();
            process::drain_pumps(pumps, Duration::from_millis(200)).await;
            return Err(PrelaunchError::Cancelled);
        }
    };
    // Everything the command printed is shown before its result is judged.
    let artifacts = match tokio::time::timeout(Duration::from_secs(5), reader).await {
        Ok(Ok(artifacts)) => artifacts,
        _ => Vec::new(),
    };
    process::drain_pumps(pumps, Duration::from_secs(2)).await;
    match status {
        Ok(status) if status.success() => Ok(artifacts),
        Ok(status) => Err(PrelaunchError::Failed(match status.code() {
            Some(code) => {
                format!("The pre-launch command `{program}` failed with exit code {code}.")
            }
            None => format!("The pre-launch command `{program}` was terminated by a signal."),
        })),
        Err(error) => Err(PrelaunchError::Failed(format!(
            "The pre-launch command `{program}` could not be waited for: {error}"
        ))),
    }
}

/// A command line for display, with arguments quoted where a reader would
/// otherwise misread them.
pub(crate) fn command_line(program: &str, args: &[String]) -> String {
    std::iter::once(program)
        .chain(args.iter().map(String::as_str))
        .map(|word| {
            if word.is_empty() || word.contains(char::is_whitespace) || word.contains('"') {
                format!("\"{}\"", word.replace('\\', "\\\\").replace('"', "\\\""))
            } else {
                word.to_owned()
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use crate::session::EndReason;
    use crate::session::testing::Recorder;

    #[cfg(unix)]
    fn console(recorder: &Recorder) -> String {
        recorder.output(1, OutputCategory::Console)
    }

    #[test]
    fn command_lines_are_shown_with_quotes_where_needed() {
        assert_eq!(
            command_line("cargo", &["build".into(), "--message-format=json".into()]),
            "cargo build --message-format=json"
        );
        assert_eq!(
            command_line(
                "make",
                &["CFLAGS=-g -O0".into(), String::new(), "say \"hi\"".into()]
            ),
            "make \"CFLAGS=-g -O0\" \"\" \"say \\\"hi\\\"\""
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn output_is_shown_and_success_reported() {
        let recorder = Recorder::new();
        let core = SessionCore::new(1, "t", "gdb", recorder.clone(), None);
        let artifacts = run(
            &core,
            "sh",
            &["-c".into(), "echo building; echo warning >&2".into()],
            None,
            false,
        )
        .await
        .unwrap();
        assert!(artifacts.is_empty());
        let shown = console(&recorder);
        assert!(
            shown.starts_with("> sh -c \"echo building; echo warning >&2\"\n"),
            "{shown}"
        );
        assert!(shown.contains("building\n"));
        assert!(shown.contains("warning\n"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_failing_command_is_reported_with_its_exit_code() {
        let recorder = Recorder::new();
        let core = SessionCore::new(1, "t", "gdb", recorder.clone(), None);
        let error = run(
            &core,
            "sh",
            &["-c".into(), "echo oops >&2; exit 3".into()],
            None,
            false,
        )
        .await
        .unwrap_err();
        assert_eq!(
            error,
            PrelaunchError::Failed("The pre-launch command `sh` failed with exit code 3.".into())
        );
        // What it printed before failing is not lost.
        assert!(console(&recorder).contains("oops\n"));
    }

    #[tokio::test]
    async fn a_command_that_does_not_exist_is_reported() {
        let recorder = Recorder::new();
        let core = SessionCore::new(1, "t", "gdb", recorder.clone(), None);
        let error = run(&core, "quark-no-such-build-tool", &[], None, false)
            .await
            .unwrap_err();
        match error {
            PrelaunchError::Failed(message) => {
                assert!(
                    message.contains("`quark-no-such-build-tool` could not be started"),
                    "{message}"
                );
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn cargo_output_yields_artifacts_and_readable_diagnostics() {
        let recorder = Recorder::new();
        let core = SessionCore::new(1, "t", "gdb", recorder.clone(), None);
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("fake-cargo.sh");
        std::fs::write(
            &script,
            r#"cat <<'EOF'
{"reason":"compiler-message","message":{"rendered":"warning: unused variable: `x`\n --> src/main.rs:2:9\n","level":"warning"}}
{"reason":"compiler-artifact","target":{"kind":["bin"],"name":"demo"},"profile":{"test":false},"executable":"/w/target/debug/demo"}
plain text from a build script
{"reason":"build-finished","success":true}
EOF
echo "   Compiling demo v0.1.0" >&2
"#,
        )
        .unwrap();
        let artifacts = run(
            &core,
            "sh",
            &[script.to_string_lossy().into_owned()],
            Some(dir.path()),
            true,
        )
        .await
        .unwrap();
        assert_eq!(artifacts.len(), 1);
        assert_eq!(artifacts[0].name, "demo");
        let shown = console(&recorder);
        assert!(
            shown.contains("warning: unused variable: `x`\n --> src/main.rs:2:9\n"),
            "{shown}"
        );
        assert!(shown.contains("plain text from a build script\n"));
        assert!(shown.contains("   Compiling demo v0.1.0\n"));
        // The JSON itself is not shown.
        assert!(!shown.contains("compiler-artifact"), "{shown}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn the_command_is_killed_when_the_session_is_stopped() {
        let recorder = Recorder::new();
        let core = SessionCore::new(1, "t", "gdb", recorder.clone(), None);
        let stopper = {
            let core = core.clone();
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(100)).await;
                core.request_end(EndReason::Stopped);
            })
        };
        let started = std::time::Instant::now();
        let result = run(
            &core,
            "sh",
            &["-c".into(), "echo started; sleep 300".into()],
            None,
            false,
        )
        .await;
        assert_eq!(result.unwrap_err(), PrelaunchError::Cancelled);
        assert!(started.elapsed() < Duration::from_secs(20));
        stopper.await.unwrap();
    }
}
