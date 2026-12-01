// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! Tests of the service that need no debugger at all: what it refuses, what
//! it remembers, and how a session ends before a debugger is ever started.

mod common;

#[cfg(unix)]
use std::time::Instant;
use std::{collections::BTreeMap, path::PathBuf, sync::Arc};

use common::*;
use quark_debug::DebugService;
#[cfg(unix)]
use quark_protocol::debug::OutputCategory;
use quark_protocol::{
    ErrorKind,
    debug::{DebugEvent, DebugSpec, SessionState, SourceBreakpoint},
};

fn service() -> (Arc<DebugService>, Arc<Recorder>) {
    let recorder = Recorder::new();
    let service = DebugService::new(recorder.clone(), tokio::runtime::Handle::current());
    (service, recorder)
}

fn spec(adapter: &str, program: &str) -> DebugSpec {
    DebugSpec {
        name: "Test".into(),
        adapter: adapter.into(),
        program: program.into(),
        args: Vec::new(),
        cwd: None,
        env: BTreeMap::new(),
        stop_on_entry: false,
        pre_command: None,
        cargo_artifact: false,
        tests: false,
    }
}

/// A file that exists, to stand in for a program.
fn existing_program() -> (tempfile::TempDir, String) {
    let dir = tempfile::tempdir().unwrap();
    let program = dir.path().join("app");
    std::fs::write(&program, "not really a program").unwrap();
    let text = program.to_string_lossy().into_owned();
    (dir, text)
}

#[test]
fn the_service_and_its_requests_can_cross_threads() {
    fn assert_send<T: Send>(_: &T) {}
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<DebugService>();

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let service = DebugService::new(Recorder::new(), runtime.handle().clone());
    // The futures are only built, never polled: this is a compile-time
    // check that an application can await them from any worker thread.
    assert_send(&service.start(DebugSpec::default(), None, None));
    assert_send(&service.set_breakpoints("/w/a.rs", Vec::new()));
    assert_send(&service.resume(1, None));
    assert_send(&service.pause(1, None));
    assert_send(&service.step_over(1, 1));
    assert_send(&service.step_into(1, 1));
    assert_send(&service.step_out(1, 1));
    assert_send(&service.stop(1));
    assert_send(&service.restart(1));
    assert_send(&service.threads(1));
    assert_send(&service.stack(1, 1));
    assert_send(&service.scopes(1, 1));
    assert_send(&service.variables(1, 1));
    assert_send(&service.evaluate(1, None, "x", "watch"));
    assert_send(&service.send_input(1, "x"));
    assert_send(&service.shutdown());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn requests_that_make_no_sense_are_refused() {
    let (service, recorder) = service();
    let error = service
        .start(DebugSpec::default(), None, None)
        .await
        .unwrap_err();
    assert_eq!(error.kind, ErrorKind::InvalidInput);
    assert_eq!(error.message, "There is no program to debug.");
    let error = service
        .start(spec("windbg", "app"), None, None)
        .await
        .unwrap_err();
    assert_eq!(error.kind, ErrorKind::InvalidInput);
    assert!(
        error
            .message
            .contains("gdb, lldb-dap, codelldb, debugpy, delve, node, bun"),
        "{error:?}"
    );
    // Nothing was started, nothing was emitted.
    assert!(service.sessions().is_empty());
    assert!(recorder.events(1).is_empty());

    for kind in [
        service.threads(99).await.err(),
        service.resume(99, None).await.err(),
        service.pause(99, None).await.err(),
        service.step_over(99, 1).await.err(),
        service.stack(99, 1).await.err(),
        service.scopes(99, 0).await.err(),
        service.variables(99, 1).await.err(),
        service.evaluate(99, None, "x", "watch").await.err(),
        service.send_input(99, "x").await.err(),
        service.restart(99).await.err(),
    ] {
        let error = kind.expect("an unknown session is an error");
        assert_eq!(error.kind, ErrorKind::NotFound);
        assert_eq!(error.message, "There is no debug session 99.");
    }
    assert_eq!(
        service
            .set_breakpoints(" ", Vec::new())
            .await
            .unwrap_err()
            .kind,
        ErrorKind::InvalidInput
    );
    // Stopping what is not there, and shutting down nothing, are fine.
    service.stop(99).await.unwrap();
    service.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn breakpoints_are_remembered_without_a_session() {
    let (service, _) = service();
    let wanted = vec![
        breakpoint(3),
        SourceBreakpoint {
            condition: Some("x > 1".into()),
            enabled: false,
            ..breakpoint(9)
        },
    ];
    let statuses = service
        .set_breakpoints("/w/src/main.rs", wanted.clone())
        .await
        .unwrap();
    // One status per breakpoint, in order, none verified.
    assert_eq!(statuses.len(), 2);
    assert_eq!(
        statuses
            .iter()
            .map(|s| (s.requested_line, s.line, s.verified))
            .collect::<Vec<_>>(),
        [(3, 3, false), (9, 9, false)]
    );
    service
        .set_breakpoints("/w/src/lib.rs", vec![breakpoint(1)])
        .await
        .unwrap();
    let all = service.breakpoints();
    assert_eq!(all.len(), 2);
    assert_eq!(all["/w/src/main.rs"], wanted);
    // An empty list forgets the file.
    assert!(
        service
            .set_breakpoints("/w/src/main.rs", Vec::new())
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        service.breakpoints().keys().collect::<Vec<_>>(),
        ["/w/src/lib.rs"]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_debugger_that_is_not_installed_is_reported_with_advice() {
    let (service, recorder) = service();
    let (_dir, program) = existing_program();
    let listed = service.adapters(None);
    let mut checked = 0;
    for adapter in listed
        .iter()
        .filter(|adapter| !adapter.available && adapter.id != "debugpy")
    {
        let info = service
            .start(spec(&adapter.id, &program), None, None)
            .await
            .unwrap();
        // The session exists, says why it cannot go on, and ends.
        assert_eq!(info.adapter, adapter.id);
        assert_eq!(info.state, SessionState::Starting);
        let events = recorder.wait_ended(info.id).await;
        assert_well_formed(&events);
        assert_eq!(
            recorder.errors(info.id),
            std::slice::from_ref(&adapter.detail),
            "{adapter:?}"
        );
        assert!(adapter.detail.contains("nstall"), "{adapter:?}");
        assert!(
            !events
                .iter()
                .any(|e| matches!(e, DebugEvent::Running { .. } | DebugEvent::Exited { .. }))
        );
        checked += 1;
    }
    if checked == 0 {
        eprintln!("skipping: every debugger is installed here");
    }
    assert!(service.sessions().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_native_program_gets_a_native_debugger() {
    let (service, recorder) = service();
    let (_dir, program) = existing_program();
    let info = service.start(spec("", &program), None, None).await.unwrap();
    assert!(
        ["gdb", "lldb-dap", "codelldb"].contains(&info.adapter.as_str()),
        "{info:?}"
    );
    // Among the installed ones, the platform's first choice.
    let listed = service.adapters(None);
    let installed: Vec<&str> = listed
        .iter()
        .filter(|adapter| adapter.available)
        .map(|adapter| adapter.id.as_str())
        .collect();
    let preference: [&str; 3] = if cfg!(any(target_os = "macos", windows)) {
        ["codelldb", "lldb-dap", "gdb"]
    } else {
        ["gdb", "codelldb", "lldb-dap"]
    };
    let expected = preference
        .into_iter()
        .find(|id| installed.contains(id))
        .unwrap_or(preference[0]);
    assert_eq!(info.adapter, expected);
    // The file is not a program: whichever debugger was chosen says so, or
    // says that it is not installed. Either way the session ends cleanly.
    let events = recorder.wait_ended(info.id).await;
    assert_well_formed(&events);
    assert!(!recorder.errors(info.id).is_empty());
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failing_pre_launch_command_ends_the_session() {
    let (service, recorder) = service();
    let (_dir, program) = existing_program();
    let mut spec = spec("gdb", &program);
    spec.pre_command = Some((
        "sh".into(),
        vec![
            "-c".into(),
            "echo compiling; echo 'error: nope' >&2; exit 2".into(),
        ],
    ));
    let id = service.start(spec, None, None).await.unwrap().id;
    let events = recorder.wait_ended(id).await;
    assert_well_formed(&events);
    let console = recorder.output(id, OutputCategory::Console);
    assert!(
        console.contains("compiling\n") && console.contains("error: nope\n"),
        "{console}"
    );
    assert_eq!(
        recorder.errors(id),
        ["The pre-launch command `sh` failed with exit code 2."]
    );
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, DebugEvent::Running { .. } | DebugEvent::Exited { .. }))
    );
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stopping_during_the_pre_launch_command_cancels_it() {
    let (service, recorder) = service();
    let (_dir, program) = existing_program();
    // A duration nobody else on this machine sleeps for.
    let duration = format!("300.{}", std::process::id());
    let mut spec = spec("gdb", &program);
    spec.pre_command = Some((
        "sh".into(),
        vec![
            "-c".into(),
            format!("echo building; sleep {duration}; echo built"),
        ],
    ));
    let id = service.start(spec, None, None).await.unwrap().id;
    recorder
        .wait_output(id, OutputCategory::Console, "building\n")
        .await;
    assert_eq!(service.sessions()[0].state, SessionState::Starting);
    // While the build runs there is no debugger to ask anything of.
    let error = service.threads(id).await.unwrap_err();
    assert_eq!(error.kind, ErrorKind::Unsupported);
    assert!(error.message.contains("still starting"), "{error:?}");

    #[cfg(target_os = "linux")]
    let pids = {
        let pids = processes_with(&["sleep", &duration]);
        assert!(!pids.is_empty(), "the build was not found");
        pids
    };
    let started = Instant::now();
    service.stop(id).await.unwrap();
    assert!(started.elapsed() < PATIENCE);
    let events = recorder.events(id);
    assert_well_formed(&events);
    // A stop the user asked for is not an error, and nothing was launched.
    assert!(recorder.errors(id).is_empty(), "{events:#?}");
    // The rest of the command did not run ("built" does appear in the
    // console, as part of the command line that is echoed).
    let console = recorder.output(id, OutputCategory::Console);
    assert!(!console.contains("\nbuilt\n"), "{console}");
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, DebugEvent::Running { .. } | DebugEvent::Exited { .. }))
    );
    #[cfg(target_os = "linux")]
    assert_gone(&pids, "after stop()").await;
    assert!(service.sessions().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cargo_target_without_a_build_command_is_an_error() {
    let (service, recorder) = service();
    let mut spec = spec("gdb", "my_binary");
    spec.cargo_artifact = true;
    let id = service
        .start(spec, Some(PathBuf::from("/nowhere")), None)
        .await
        .unwrap()
        .id;
    let events = recorder.wait_ended(id).await;
    assert_well_formed(&events);
    assert_eq!(
        recorder.errors(id),
        ["The program is to be taken from a Cargo build, but there is no build command to run."]
    );
}
