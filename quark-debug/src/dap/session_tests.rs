// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! The session logic of the Debug Adapter Protocol client, driven by a
//! scripted adapter at the other end of an in-memory connection.

#[cfg(unix)]
use std::path::PathBuf;
use std::{sync::Arc, time::Duration};

use quark_protocol::{
    ErrorKind,
    debug::{DebugEvent, OutputCategory, SessionState, SourceBreakpoint},
};
use serde_json::{Value, json};
use tokio::task::JoinHandle;

use super::*;
use crate::{
    dap::client::testing::{FakeAdapter, pipe},
    session::testing::Recorder,
};

const ID: u32 = 1;

/// A session connected to a fake adapter, with the task that drives it the
/// way the service does.
struct Harness {
    core: Arc<SessionCore>,
    recorder: Arc<Recorder>,
    store: Arc<BreakpointStore>,
    session: Arc<DapSession>,
    adapter: FakeAdapter,
    driver: JoinHandle<()>,
}

fn config(kind: AdapterKind) -> DapConfig {
    DapConfig {
        kind,
        launch_arguments: json!({"program": "/w/app"}),
        run_in_terminal: false,
        stop_on_entry: false,
        rust: false,
        cwd: None,
        workspace_root: None,
        tunables: Tunables {
            request: Duration::from_secs(5),
            initialize: Duration::from_secs(5),
            launch: Duration::from_secs(5),
            evaluate: Duration::from_secs(5),
            terminate: Duration::from_millis(300),
            disconnect: Duration::from_millis(300),
            exit_grace: Duration::from_millis(300),
            drain: Duration::from_millis(300),
        },
    }
}

fn start_with(config: DapConfig, store: Arc<BreakpointStore>) -> Harness {
    start_linked(config, store, None)
}

/// Like [`start_with`], with something for the adapter's standard error.
fn start_linked(
    config: DapConfig,
    store: Arc<BreakpointStore>,
    stderr: Option<ChildStderr>,
) -> Harness {
    let recorder = Recorder::new();
    let core = SessionCore::new(ID, "Test", config.kind.id(), recorder.clone(), None);
    core.started();
    let ((reader, writer), adapter) = pipe();
    let session = DapSession::start(
        core.clone(),
        store.clone(),
        config,
        AdapterLink {
            reader,
            writer,
            child: None,
            stderr,
            input: None,
            output: None,
            pty: None,
        },
    );
    let driver = {
        let session = session.clone();
        let core = core.clone();
        tokio::spawn(async move {
            match session.initialize().await {
                Ok(()) => session.run().await,
                Err(error) => {
                    core.error(format!("The debugger did not start: {error}"));
                    session.abandon().await;
                }
            }
            core.finish();
        })
    };
    Harness {
        core,
        recorder,
        store,
        session,
        adapter,
        driver,
    }
}

fn start(kind: AdapterKind) -> Harness {
    start_with(config(kind), Arc::new(BreakpointStore::default()))
}

fn full_capabilities() -> Value {
    json!({
        "supportsConfigurationDoneRequest": true,
        "supportsConditionalBreakpoints": true,
        "supportsHitConditionalBreakpoints": true,
        "supportsLogPoints": true,
        "supportsTerminateRequest": true,
        "supportsEvaluateForHovers": true,
        "supportsFunctionBreakpoints": true,
    })
}

fn at(line: u32) -> SourceBreakpoint {
    SourceBreakpoint {
        line,
        condition: None,
        hit_condition: None,
        log_message: None,
        enabled: true,
    }
}

impl Harness {
    /// Play the adapter's part of a plain handshake: capabilities, the
    /// `initialized` event after `launch`, and the launch confirmed after
    /// `configurationDone`.
    async fn handshake(&mut self, capabilities: Value) {
        let initialize = self.adapter.expect("initialize").await;
        self.adapter.reply(&initialize, capabilities.clone()).await;
        let launch = self.adapter.expect("launch").await;
        self.adapter.event("initialized", Value::Null).await;
        if capabilities["supportsConfigurationDoneRequest"] == true {
            let done = self.adapter.expect("configurationDone").await;
            self.adapter.reply(&done, Value::Null).await;
        }
        self.adapter.reply(&launch, Value::Null).await;
        self.recorder
            .wait_for(ID, 0, "Running", |e| {
                matches!(e, DebugEvent::Running { .. })
            })
            .await;
    }

    /// Announce a stop on thread 1 and answer the stack request it causes.
    async fn stop_at(&mut self, body: Value, frames: Value) {
        self.adapter.event("stopped", body).await;
        let stack = self.adapter.expect("stackTrace").await;
        assert_eq!(stack["arguments"]["threadId"], 1);
        self.adapter
            .reply(&stack, json!({"stackFrames": frames}))
            .await;
    }

    /// Let the program end normally and the session wind down.
    async fn finish(mut self, exit_code: i64) -> Vec<DebugEvent> {
        self.adapter
            .event("exited", json!({"exitCode": exit_code}))
            .await;
        self.adapter.event("terminated", Value::Null).await;
        self.expect_goodbye().await;
        self.join().await
    }

    /// The `disconnect` every session ends with, answered.
    async fn expect_goodbye(&mut self) {
        let disconnect = self.adapter.expect("disconnect").await;
        assert_eq!(
            disconnect["arguments"],
            json!({"restart": false, "terminateDebuggee": true})
        );
        self.adapter.reply(&disconnect, Value::Null).await;
    }

    /// Wait for the session to be over and return everything it emitted.
    async fn join(self) -> Vec<DebugEvent> {
        tokio::time::timeout(Duration::from_secs(20), self.driver)
            .await
            .expect("the session ends")
            .unwrap();
        let events = self.recorder.events(ID);
        assert!(matches!(events.first(), Some(DebugEvent::Started { .. })));
        assert_eq!(
            events
                .iter()
                .filter(|e| matches!(e, DebugEvent::Ended))
                .count(),
            1,
            "Ended exactly once: {events:#?}"
        );
        assert_eq!(events.last(), Some(&DebugEvent::Ended), "{events:#?}");
        events
    }

    async fn wait_stopped(&self, from: usize) -> (usize, DebugEvent) {
        self.recorder
            .wait_for(ID, from, "Stopped", |e| {
                matches!(e, DebugEvent::Stopped { .. })
            })
            .await
    }
}

fn errors(events: &[DebugEvent]) -> Vec<String> {
    events
        .iter()
        .filter_map(|event| match event {
            DebugEvent::Error { message } => Some(message.clone()),
            _ => None,
        })
        .collect()
}

// ----------------------------------------------------------------------
// Handshake
// ----------------------------------------------------------------------

#[tokio::test]
async fn the_handshake_works_when_the_launch_is_confirmed_last() {
    // GDB and debugpy answer `launch` only after `configurationDone`.
    let store = Arc::new(BreakpointStore::default());
    store.set(
        "/w/src/main.rs",
        vec![
            at(9),
            SourceBreakpoint {
                condition: Some("total > 2".into()),
                ..at(20)
            },
        ],
    );
    let mut h = start_with(config(AdapterKind::Debugpy), store);

    let initialize = h.adapter.expect("initialize").await;
    assert_eq!(initialize["arguments"]["clientID"], "quark");
    assert_eq!(initialize["arguments"]["linesStartAt1"], true);
    assert_eq!(initialize["arguments"]["columnsStartAt1"], true);
    assert_eq!(initialize["arguments"]["pathFormat"], "path");
    let mut capabilities = full_capabilities();
    capabilities["exceptionBreakpointFilters"] = json!([
        {"filter": "raised", "label": "Raised Exceptions", "default": false},
        {"filter": "uncaught", "label": "Uncaught Exceptions", "default": true},
    ]);
    h.adapter.reply(&initialize, capabilities).await;

    let launch = h.adapter.expect("launch").await;
    assert_eq!(launch["arguments"], json!({"program": "/w/app"}));
    // Nothing is configured before the adapter says it is ready.
    assert!(
        tokio::time::timeout(Duration::from_millis(50), h.adapter.receive())
            .await
            .is_err()
    );
    h.adapter.event("initialized", Value::Null).await;

    let breakpoints = h.adapter.expect("setBreakpoints").await;
    assert_eq!(
        breakpoints["arguments"]["source"],
        json!({"name": "main.rs", "path": "/w/src/main.rs"})
    );
    // Zero-based lines 9 and 20 are lines 10 and 21 on the wire.
    assert_eq!(
        breakpoints["arguments"]["breakpoints"],
        json!([{"line": 10}, {"line": 21, "condition": "total > 2"}])
    );
    h.adapter
        .reply(
            &breakpoints,
            json!({"breakpoints": [
                {"id": 1, "verified": true, "line": 11},
                {"id": 2, "verified": false, "message": "No symbol 'total' in current context"},
            ]}),
        )
        .await;
    let exceptions = h.adapter.expect("setExceptionBreakpoints").await;
    assert_eq!(exceptions["arguments"], json!({"filters": ["uncaught"]}));
    h.adapter.reply(&exceptions, Value::Null).await;
    let done = h.adapter.expect("configurationDone").await;
    assert!(done.get("arguments").is_none());

    // The program counts as running from the moment the adapter is told to
    // go: its first output may arrive before either confirmation.
    h.recorder
        .wait_for(ID, 0, "Running", |e| {
            matches!(e, DebugEvent::Running { .. })
        })
        .await;
    h.adapter.reply(&done, Value::Null).await;
    h.adapter.reply(&launch, Value::Null).await;
    h.adapter
        .event("output", json!({"category": "stdout", "output": "hello\n"}))
        .await;

    let events = h.finish(0).await;
    assert_eq!(
        events,
        vec![
            DebugEvent::Started {
                info: quark_protocol::debug::DebugSessionInfo {
                    id: ID,
                    name: "Test".into(),
                    adapter: "debugpy".into(),
                    state: SessionState::Starting,
                }
            },
            DebugEvent::Breakpoints {
                path: "/w/src/main.rs".into(),
                breakpoints: vec![
                    quark_protocol::debug::BreakpointStatus {
                        requested_line: 9,
                        line: 10,
                        verified: true,
                        message: None
                    },
                    quark_protocol::debug::BreakpointStatus {
                        requested_line: 20,
                        line: 20,
                        verified: false,
                        message: Some("No symbol 'total' in current context".into())
                    },
                ],
            },
            DebugEvent::Running { thread: None },
            DebugEvent::Output {
                category: OutputCategory::Stdout,
                text: "hello\n".into()
            },
            DebugEvent::Exited { code: Some(0) },
            DebugEvent::Ended,
        ]
    );
}

#[tokio::test]
async fn the_handshake_works_when_the_launch_is_confirmed_first() {
    // Other adapters answer `launch` at once and send `initialized` after.
    let mut h = start(AdapterKind::LldbDap);
    let initialize = h.adapter.expect("initialize").await;
    h.adapter.reply(&initialize, full_capabilities()).await;
    let launch = h.adapter.expect("launch").await;
    h.adapter.reply(&launch, Value::Null).await;
    // Still nothing until `initialized`.
    assert!(
        tokio::time::timeout(Duration::from_millis(50), h.adapter.receive())
            .await
            .is_err()
    );
    assert_eq!(h.core.state(), SessionState::Starting);
    h.adapter.event("initialized", Value::Null).await;
    let done = h.adapter.expect("configurationDone").await;
    h.adapter.reply(&done, Value::Null).await;
    h.recorder
        .wait_for(ID, 0, "Running", |e| {
            matches!(e, DebugEvent::Running { .. })
        })
        .await;
    let events = h.finish(7).await;
    assert!(events.contains(&DebugEvent::Exited { code: Some(7) }));
    assert!(errors(&events).is_empty());
}

#[tokio::test]
async fn the_handshake_works_when_initialized_comes_before_the_launch_request() {
    // GDB announces `initialized` right after its capabilities.
    let mut h = start(AdapterKind::Gdb);
    let initialize = h.adapter.expect("initialize").await;
    h.adapter.reply(&initialize, full_capabilities()).await;
    h.adapter.event("initialized", Value::Null).await;
    let launch = h.adapter.expect("launch").await;
    let done = h.adapter.expect("configurationDone").await;
    h.adapter.reply(&done, Value::Null).await;
    h.adapter.reply(&launch, Value::Null).await;
    h.adapter.event("exited", json!({"exitCode": 3})).await;
    h.adapter.event("terminated", Value::Null).await;
    h.expect_goodbye().await;
    let events = h.join().await;
    assert!(events.contains(&DebugEvent::Exited { code: Some(3) }));
}

#[tokio::test]
async fn an_adapter_without_optional_steps_is_not_sent_them() {
    // No `configurationDone`, no exception filters, no terminate request.
    let mut h = start(AdapterKind::LldbDap);
    let initialize = h.adapter.expect("initialize").await;
    h.adapter.reply(&initialize, json!({})).await;
    let launch = h.adapter.expect("launch").await;
    h.adapter.event("initialized", Value::Null).await;
    h.adapter.reply(&launch, Value::Null).await;
    h.recorder
        .wait_for(ID, 0, "Running", |e| {
            matches!(e, DebugEvent::Running { .. })
        })
        .await;
    // Stopping goes straight to `disconnect`.
    h.core.request_end(EndReason::Stopped);
    h.expect_goodbye().await;
    let events = h.join().await;
    assert_eq!(events[events.len() - 2], DebugEvent::Exited { code: None });
}

#[tokio::test]
async fn a_refused_launch_is_reported_with_the_adapters_reason() {
    let mut h = start(AdapterKind::Gdb);
    let initialize = h.adapter.expect("initialize").await;
    h.adapter.reply(&initialize, full_capabilities()).await;
    let launch = h.adapter.expect("launch").await;
    h.adapter.event("initialized", Value::Null).await;
    let done = h.adapter.expect("configurationDone").await;
    h.adapter.reply(&done, Value::Null).await;
    h.adapter
        .fail(
            &launch,
            "\"/w/app\": not in executable format: file format not recognized",
        )
        .await;
    h.expect_goodbye().await;
    let events = h.join().await;
    assert_eq!(
        errors(&events),
        [
            "The debugger could not start the program: \"/w/app\": not in executable format: file format not recognized"
        ]
    );
    // The program never ran: no exit is reported for it.
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, DebugEvent::Exited { .. }))
    );
}

#[tokio::test]
async fn a_launch_refused_before_configuration_ends_the_session_at_once() {
    let mut h = start(AdapterKind::LldbDap);
    let initialize = h.adapter.expect("initialize").await;
    h.adapter.reply(&initialize, full_capabilities()).await;
    let launch = h.adapter.expect("launch").await;
    h.adapter.fail(&launch, "no such file").await;
    h.expect_goodbye().await;
    let events = h.join().await;
    assert_eq!(
        errors(&events),
        ["The debugger could not start the program: no such file"]
    );
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, DebugEvent::Running { .. }))
    );
}

#[tokio::test]
async fn an_adapter_that_never_becomes_ready_times_out() {
    let mut configuration = config(AdapterKind::Gdb);
    configuration.tunables.launch = Duration::from_millis(80);
    let mut h = start_with(configuration, Arc::new(BreakpointStore::default()));
    let initialize = h.adapter.expect("initialize").await;
    h.adapter.reply(&initialize, full_capabilities()).await;
    h.adapter.expect("launch").await;
    // No `initialized`, ever.
    h.expect_goodbye().await;
    let events = h.join().await;
    let errors = errors(&events);
    assert_eq!(errors.len(), 1);
    assert!(
        errors[0].contains("was not ready to start the program"),
        "{errors:?}"
    );
}

#[tokio::test]
async fn an_adapter_that_never_answers_initialize_is_given_up_on() {
    let mut configuration = config(AdapterKind::Gdb);
    configuration.tunables.initialize = Duration::from_millis(60);
    let mut h = start_with(configuration, Arc::new(BreakpointStore::default()));
    h.adapter.expect("initialize").await;
    let events = h.join().await;
    let errors = errors(&events);
    assert_eq!(errors.len(), 1);
    assert!(
        errors[0].contains("did not answer `initialize`"),
        "{errors:?}"
    );
}

// ----------------------------------------------------------------------
// Running, stopping, stepping
// ----------------------------------------------------------------------

#[tokio::test]
async fn stops_report_where_the_program_is_and_resuming_is_announced() {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("main.py");
    std::fs::write(&source, "print('hi')\n").unwrap();
    let source_text = source.to_string_lossy().into_owned();

    let mut h = start(AdapterKind::Debugpy);
    h.handshake(full_capabilities()).await;
    assert_eq!(h.core.state(), SessionState::Running);
    // While it runs there is nothing to resume.
    assert_eq!(
        h.session.resume(None).await.unwrap_err().kind,
        ErrorKind::Unsupported
    );

    h.stop_at(
        json!({"reason": "breakpoint", "threadId": 1, "allThreadsStopped": true, "hitBreakpointIds": [4]}),
        json!([
            // The newest frame has no file on disk; the one below has.
            {"id": 10, "name": "helper", "line": 3, "column": 1, "source": {"path": "/does/not/exist.py"}},
            {"id": 11, "name": "main", "line": 7, "column": 5, "source": {"path": source_text}},
        ]),
    )
    .await;
    let (next, stopped) = h.wait_stopped(0).await;
    assert_eq!(
        stopped,
        DebugEvent::Stopped {
            reason: "breakpoint".into(),
            description: None,
            thread: Some(1),
            frame: Some(quark_protocol::debug::StackFrame {
                id: 11,
                name: "main".into(),
                path: Some(source_text.clone()),
                line: 6,
                col: 4,
                subtle: false,
            }),
        }
    );
    assert_eq!(h.core.state(), SessionState::Stopped);

    // The full stack keeps the frame without a file, dimmed.
    let session = h.session.clone();
    let stack = tokio::spawn(async move { session.stack(1).await });
    let request = h.adapter.expect("stackTrace").await;
    assert_eq!(request["arguments"]["startFrame"], 0);
    h.adapter
        .reply(
            &request,
            json!({"stackFrames": [
                {"id": 10, "name": "helper", "line": 3, "column": 1, "source": {"path": "/does/not/exist.py"}},
                {"id": 11, "name": "main", "line": 7, "column": 5, "source": {"path": source_text}},
            ]}),
        )
        .await;
    let stack = stack.await.unwrap().unwrap();
    assert_eq!(stack.len(), 2);
    assert_eq!((stack[0].path.as_deref(), stack[0].subtle), (None, true));
    assert_eq!(stack[1].path.as_deref(), Some(source_text.as_str()));

    // Continue: announced before the adapter even answers.
    let session = h.session.clone();
    let resume = tokio::spawn(async move { session.resume(None).await });
    let request = h.adapter.expect("continue").await;
    assert_eq!(request["arguments"], json!({"threadId": 1}));
    h.recorder
        .wait_for(ID, next, "Running", |e| {
            *e == DebugEvent::Running { thread: Some(1) }
        })
        .await;
    h.adapter
        .reply(&request, json!({"allThreadsContinued": true}))
        .await;
    resume.await.unwrap().unwrap();
    // debugpy also sends `continued`; it is not announced twice.
    h.adapter
        .event(
            "continued",
            json!({"threadId": 1, "allThreadsContinued": true}),
        )
        .await;

    // Step over, into, out use the protocol's names.
    for (step, command) in [
        (Step::Over, "next"),
        (Step::Into, "stepIn"),
        (Step::Out, "stepOut"),
    ] {
        let from = h.recorder.events(ID).len();
        h.stop_at(
            json!({"reason": "step", "threadId": 1}),
            json!([{"id": 20, "name": "main", "line": 8, "column": 1, "source": {"path": source_text}}]),
        )
        .await;
        h.wait_stopped(from).await;
        let session = h.session.clone();
        let stepping = tokio::spawn(async move { session.step(step, 1).await });
        let request = h.adapter.expect(command).await;
        assert_eq!(request["arguments"], json!({"threadId": 1}));
        h.adapter.reply(&request, Value::Null).await;
        stepping.await.unwrap().unwrap();
        assert_eq!(h.core.state(), SessionState::Running);
    }

    let events = h.finish(0).await;
    let runs = events
        .iter()
        .filter(|e| matches!(e, DebugEvent::Running { .. }))
        .count();
    let stops = events
        .iter()
        .filter(|e| matches!(e, DebugEvent::Stopped { .. }))
        .count();
    assert_eq!((runs, stops), (5, 4), "{events:#?}");
}

#[tokio::test]
async fn a_stop_reported_before_the_step_is_answered_is_not_lost() {
    // Some adapters report the next stop before they answer the request
    // that caused it.
    let mut h = start(AdapterKind::LldbDap);
    h.handshake(full_capabilities()).await;
    h.stop_at(json!({"reason": "breakpoint", "threadId": 1}), json!([]))
        .await;
    let (next, _) = h.wait_stopped(0).await;

    let session = h.session.clone();
    let stepping = tokio::spawn(async move { session.step(Step::Over, 1).await });
    let request = h.adapter.expect("next").await;
    h.stop_at(json!({"reason": "step", "threadId": 1}), json!([]))
        .await;
    let (_, stopped) = h.wait_stopped(next).await;
    assert!(matches!(stopped, DebugEvent::Stopped { ref reason, .. } if reason == "step"));
    h.adapter.reply(&request, Value::Null).await;
    stepping.await.unwrap().unwrap();
    // The late answer does not turn the stop back into "running".
    assert_eq!(h.core.state(), SessionState::Stopped);
    h.finish(0).await;
}

#[tokio::test]
async fn a_refused_resume_leaves_the_program_stopped() {
    let mut h = start(AdapterKind::Gdb);
    h.handshake(full_capabilities()).await;
    h.stop_at(json!({"reason": "breakpoint", "threadId": 1}), json!([]))
        .await;
    let (next, first) = h.wait_stopped(0).await;

    let session = h.session.clone();
    let resume = tokio::spawn(async move { session.resume(Some(1)).await });
    let request = h.adapter.expect("continue").await;
    h.adapter
        .fail(
            &request,
            "Cannot execute this command while the selected thread is running.",
        )
        .await;
    let error = resume.await.unwrap().unwrap_err();
    assert!(error.message.contains("Cannot execute"), "{error:?}");
    // Announced as running, then as stopped where it was.
    let (_, again) = h.wait_stopped(next).await;
    assert_eq!(again, first);
    assert_eq!(h.core.state(), SessionState::Stopped);
    h.finish_gdb(0).await;
}

#[tokio::test]
async fn pausing_asks_for_a_thread_when_none_is_given() {
    let mut h = start(AdapterKind::Debugpy);
    h.handshake(full_capabilities()).await;
    let session = h.session.clone();
    let pause = tokio::spawn(async move { session.pause(None).await });
    let threads = h.adapter.expect("threads").await;
    h.adapter
        .reply(
            &threads,
            json!({"threads": [{"id": 7, "name": "MainThread"}, {"id": 8, "name": "worker"}]}),
        )
        .await;
    let request = h.adapter.expect("pause").await;
    assert_eq!(request["arguments"], json!({"threadId": 7}));
    h.adapter.reply(&request, Value::Null).await;
    pause.await.unwrap().unwrap();

    // The stop that follows names no thread: the first one is assumed.
    h.adapter.event("stopped", json!({"reason": "pause"})).await;
    let threads = h.adapter.expect("threads").await;
    h.adapter
        .reply(
            &threads,
            json!({"threads": [{"id": 7, "name": "MainThread"}]}),
        )
        .await;
    let stack = h.adapter.expect("stackTrace").await;
    assert_eq!(stack["arguments"]["threadId"], 7);
    h.adapter.reply(&stack, json!({"stackFrames": []})).await;
    let (_, stopped) = h.wait_stopped(0).await;
    assert_eq!(
        stopped,
        DebugEvent::Stopped {
            reason: "pause".into(),
            description: None,
            thread: Some(7),
            frame: None
        }
    );
    // Pausing what is paused asks the adapter nothing.
    h.session.pause(None).await.unwrap();
    h.finish(0).await;
}

#[tokio::test]
async fn a_stop_is_reported_even_when_the_stack_cannot_be_fetched() {
    let mut configuration = config(AdapterKind::Debugpy);
    configuration.tunables.request = Duration::from_millis(60);
    let mut h = start_with(configuration, Arc::new(BreakpointStore::default()));
    h.handshake(full_capabilities()).await;
    h.adapter
        .event("stopped", json!({"reason": "exception", "threadId": 1, "text": "ValueError", "description": "boom"}))
        .await;
    h.adapter.expect("stackTrace").await;
    // Never answered.
    let (_, stopped) = h.wait_stopped(0).await;
    assert_eq!(
        stopped,
        DebugEvent::Stopped {
            reason: "exception".into(),
            description: Some("ValueError: boom".into()),
            thread: Some(1),
            frame: None
        }
    );
    h.finish(1).await;
}

#[tokio::test]
async fn the_first_stop_of_a_stop_on_entry_run_is_the_entry() {
    let mut configuration = config(AdapterKind::Gdb);
    configuration.stop_on_entry = true;
    let store = Arc::new(BreakpointStore::default());
    store.set("/w/src/main.rs", vec![at(30)]);
    let mut h = start_with(configuration, store);
    let initialize = h.adapter.expect("initialize").await;
    h.adapter.reply(&initialize, full_capabilities()).await;
    h.adapter.event("initialized", Value::Null).await;
    let launch = h.adapter.expect("launch").await;
    let breakpoints = h.adapter.expect("setBreakpoints").await;
    h.adapter
        .reply(
            &breakpoints,
            json!({"breakpoints": [{"id": 1, "verified": true, "line": 31}]}),
        )
        .await;
    let done = h.adapter.expect("configurationDone").await;
    h.adapter.reply(&done, Value::Null).await;
    h.adapter.reply(&launch, Value::Null).await;

    // GDB stops in `main` on a temporary breakpoint of its own (id 2).
    h.stop_at(
        json!({"reason": "breakpoint", "threadId": 1, "hitBreakpointIds": [2], "allThreadsStopped": true}),
        json!([]),
    )
    .await;
    let (next, stopped) = h.wait_stopped(0).await;
    assert!(
        matches!(stopped, DebugEvent::Stopped { ref reason, .. } if reason == "entry"),
        "{stopped:?}"
    );

    // Later stops on the user's breakpoint are breakpoints.
    let session = h.session.clone();
    let resume = tokio::spawn(async move { session.resume(None).await });
    let request = h.adapter.expect("continue").await;
    h.adapter.reply(&request, Value::Null).await;
    resume.await.unwrap().unwrap();
    h.stop_at(
        json!({"reason": "breakpoint", "threadId": 1, "hitBreakpointIds": [1]}),
        json!([]),
    )
    .await;
    let (_, stopped) = h.wait_stopped(next).await;
    assert!(matches!(stopped, DebugEvent::Stopped { ref reason, .. } if reason == "breakpoint"));
    h.finish_gdb(0).await;
}

impl Harness {
    /// Like [`Harness::finish`] for GDB, which is asked whether an exit
    /// code of 0 hides a death by signal.
    async fn finish_gdb(mut self, exit_code: i64) -> Vec<DebugEvent> {
        self.adapter
            .event("exited", json!({"exitCode": exit_code}))
            .await;
        self.adapter.event("terminated", Value::Null).await;
        if exit_code == 0 {
            let query = self.adapter.expect("evaluate").await;
            assert_eq!(query["arguments"]["expression"], "$_exitsignal");
            self.adapter
                .reply(&query, json!({"result": "void", "variablesReference": 0}))
                .await;
        }
        self.expect_goodbye().await;
        self.join().await
    }
}

#[tokio::test]
async fn a_user_breakpoint_in_main_is_not_mistaken_for_the_entry() {
    let mut configuration = config(AdapterKind::Gdb);
    configuration.stop_on_entry = true;
    let store = Arc::new(BreakpointStore::default());
    store.set("/w/src/main.rs", vec![at(13)]);
    let mut h = start_with(configuration, store);
    let initialize = h.adapter.expect("initialize").await;
    h.adapter.reply(&initialize, full_capabilities()).await;
    h.adapter.event("initialized", Value::Null).await;
    let launch = h.adapter.expect("launch").await;
    let breakpoints = h.adapter.expect("setBreakpoints").await;
    h.adapter
        .reply(
            &breakpoints,
            json!({"breakpoints": [{"id": 1, "verified": true, "line": 14}]}),
        )
        .await;
    let done = h.adapter.expect("configurationDone").await;
    h.adapter.reply(&done, Value::Null).await;
    h.adapter.reply(&launch, Value::Null).await;
    h.stop_at(
        json!({"reason": "breakpoint", "threadId": 1, "hitBreakpointIds": [2, 1]}),
        json!([]),
    )
    .await;
    let (_, stopped) = h.wait_stopped(0).await;
    assert!(matches!(stopped, DebugEvent::Stopped { ref reason, .. } if reason == "breakpoint"));
    h.finish_gdb(0).await;
}

#[tokio::test]
async fn rust_panics_stop_the_program_as_exceptions() {
    let mut configuration = config(AdapterKind::Gdb);
    configuration.rust = true;
    let mut h = start_with(configuration, Arc::new(BreakpointStore::default()));
    let initialize = h.adapter.expect("initialize").await;
    h.adapter.reply(&initialize, full_capabilities()).await;
    h.adapter.event("initialized", Value::Null).await;
    let launch = h.adapter.expect("launch").await;
    // GDB only finds the panic hook by its full path.
    let function = h.adapter.expect("setFunctionBreakpoints").await;
    assert_eq!(
        function["arguments"],
        json!({"breakpoints": [{"name": "std::panicking::rust_panic"}]})
    );
    h.adapter
        .reply(
            &function,
            json!({"breakpoints": [{"id": 9, "verified": true}]}),
        )
        .await;
    let done = h.adapter.expect("configurationDone").await;
    h.adapter.reply(&done, Value::Null).await;
    h.adapter.reply(&launch, Value::Null).await;

    h.stop_at(
        json!({"reason": "breakpoint", "threadId": 1, "hitBreakpointIds": [9]}),
        json!([]),
    )
    .await;
    let (_, stopped) = h.wait_stopped(0).await;
    assert_eq!(
        stopped,
        DebugEvent::Stopped {
            reason: "exception".into(),
            description: Some("The program panicked.".into()),
            thread: Some(1),
            frame: None
        }
    );
    h.finish_gdb(101).await;
}

#[tokio::test]
async fn the_panic_breakpoint_is_left_to_adapters_that_have_a_filter_for_it() {
    let mut configuration = config(AdapterKind::CodeLldb);
    configuration.rust = true;
    let mut h = start_with(configuration, Arc::new(BreakpointStore::default()));
    let initialize = h.adapter.expect("initialize").await;
    h.adapter.reply(&initialize, full_capabilities()).await;
    let launch = h.adapter.expect("launch").await;
    // CodeLLDB announces its Rust filter once it knows the language.
    h.adapter
        .event(
            "capabilities",
            json!({"capabilities": {"exceptionBreakpointFilters": [
                {"filter": "cpp_throw", "label": "C++: on throw", "default": true},
                {"filter": "rust_panic", "label": "Rust: on panic", "default": true},
            ]}}),
        )
        .await;
    h.adapter.event("initialized", Value::Null).await;
    let exceptions = h.adapter.expect("setExceptionBreakpoints").await;
    assert_eq!(exceptions["arguments"], json!({"filters": ["rust_panic"]}));
    h.adapter.reply(&exceptions, Value::Null).await;
    let done = h.adapter.expect("configurationDone").await;
    h.adapter.reply(&done, Value::Null).await;
    h.adapter.reply(&launch, Value::Null).await;
    h.finish(0).await;
}

#[tokio::test]
async fn gdb_is_asked_which_signal_stopped_the_program() {
    let mut h = start(AdapterKind::Gdb);
    h.handshake(full_capabilities()).await;
    h.stop_at(
        json!({"reason": "signal", "threadId": 1, "allThreadsStopped": true}),
        json!([]),
    )
    .await;
    let query = h.adapter.expect("evaluate").await;
    assert_eq!(
        query["arguments"],
        json!({"expression": "info program", "context": "repl"})
    );
    h.adapter
        .reply(
            &query,
            json!({"result": "Program stopped at 0x7ffff7c9a11c.\nIt stopped with signal SIGSEGV, Segmentation fault.\n", "variablesReference": 0}),
        )
        .await;
    let (_, stopped) = h.wait_stopped(0).await;
    assert_eq!(
        stopped,
        DebugEvent::Stopped {
            reason: "exception".into(),
            description: Some("Segmentation fault (SIGSEGV)".into()),
            thread: Some(1),
            frame: None
        }
    );

    // The program then dies of the signal; GDB calls that exit code 0.
    let session = h.session.clone();
    let resume = tokio::spawn(async move { session.resume(None).await });
    let request = h.adapter.expect("continue").await;
    h.adapter.reply(&request, Value::Null).await;
    resume.await.unwrap().unwrap();
    h.adapter.event("exited", json!({"exitCode": 0})).await;
    h.adapter.event("terminated", Value::Null).await;
    let query = h.adapter.expect("evaluate").await;
    assert_eq!(query["arguments"]["expression"], "$_exitsignal");
    h.adapter
        .reply(
            &query,
            json!({"result": "11", "type": "int", "variablesReference": 0}),
        )
        .await;
    h.expect_goodbye().await;
    let recorder = h.recorder.clone();
    let events = h.join().await;
    assert_eq!(events[events.len() - 2], DebugEvent::Exited { code: None });
    let console = recorder.output(ID, OutputCategory::Console);
    assert!(console.contains("terminated by signal 11"), "{console}");
}

#[tokio::test]
async fn exception_details_are_fetched_when_the_stop_has_none() {
    let mut capabilities = full_capabilities();
    capabilities["supportsExceptionInfoRequest"] = json!(true);
    let mut h = start(AdapterKind::Debugpy);
    h.handshake(capabilities).await;
    h.stop_at(json!({"reason": "exception", "threadId": 1}), json!([]))
        .await;
    let info = h.adapter.expect("exceptionInfo").await;
    assert_eq!(info["arguments"], json!({"threadId": 1}));
    h.adapter
        .reply(&info, json!({"exceptionId": "KeyError", "description": "'missing'", "breakMode": "unhandled"}))
        .await;
    let (_, stopped) = h.wait_stopped(0).await;
    assert!(
        matches!(&stopped, DebugEvent::Stopped { description: Some(text), .. } if text == "KeyError: 'missing'"),
        "{stopped:?}"
    );
    h.finish(1).await;
}

// ----------------------------------------------------------------------
// Inspection
// ----------------------------------------------------------------------

#[tokio::test]
async fn scopes_variables_and_evaluation_are_translated() {
    let mut h = start(AdapterKind::Gdb);
    h.handshake(full_capabilities()).await;
    // Nothing can be inspected before the first stop is known… but the
    // adapter decides, so the requests go through and its refusal is shown.
    h.stop_at(json!({"reason": "breakpoint", "threadId": 1}), json!([]))
        .await;
    h.wait_stopped(0).await;

    let session = h.session.clone();
    let scopes = tokio::spawn(async move { session.scopes(0).await });
    let request = h.adapter.expect("scopes").await;
    assert_eq!(request["arguments"], json!({"frameId": 0}));
    h.adapter
        .reply(
            &request,
            json!({"scopes": [
                {"variablesReference": 1, "name": "Locals", "presentationHint": "locals", "expensive": false, "namedVariables": 2},
                {"variablesReference": 2, "name": "Registers", "presentationHint": "registers", "expensive": false, "namedVariables": 59},
            ]}),
        )
        .await;
    let scopes = scopes.await.unwrap().unwrap();
    assert_eq!(scopes.len(), 2);
    assert_eq!(
        (
            scopes[0].name.as_str(),
            scopes[0].variables_ref,
            scopes[0].expensive
        ),
        ("Locals", 1, false)
    );
    assert!(scopes[1].expensive);

    let session = h.session.clone();
    let variables = tokio::spawn(async move { session.variables(1).await });
    let request = h.adapter.expect("variables").await;
    assert_eq!(request["arguments"], json!({"variablesReference": 1}));
    h.adapter
        .reply(
            &request,
            json!({"variables": [
                {"variablesReference": 0, "name": "total", "value": "3", "type": "i32"},
                {"variablesReference": 7, "name": "point", "value": "", "namedVariables": 2, "type": "probe::Point"},
            ]}),
        )
        .await;
    let variables = variables.await.unwrap().unwrap();
    assert_eq!(variables[0].value, "3");
    assert_eq!(variables[0].type_name.as_deref(), Some("i32"));
    assert_eq!(
        (variables[1].value.as_str(), variables[1].variables_ref),
        ("{…}", 7)
    );

    // Console input is an expression for GDB, unless escaped.
    let session = h.session.clone();
    let evaluation =
        tokio::spawn(async move { session.evaluate(Some(0), "total + 1", "repl").await });
    let request = h.adapter.expect("evaluate").await;
    assert_eq!(
        request["arguments"],
        json!({"expression": "total + 1", "context": "watch", "frameId": 0})
    );
    h.adapter
        .reply(
            &request,
            json!({"result": "4", "type": "i32", "variablesReference": 0}),
        )
        .await;
    let result = evaluation.await.unwrap().unwrap();
    assert_eq!(
        (result.result.as_str(), result.type_name.as_deref()),
        ("4", Some("i32"))
    );

    let session = h.session.clone();
    let command = tokio::spawn(async move { session.evaluate(None, "`info line", "repl").await });
    let request = h.adapter.expect("evaluate").await;
    assert_eq!(
        request["arguments"],
        json!({"expression": "info line", "context": "repl"})
    );
    h.adapter.fail(&request, "notStopped").await;
    let error = command.await.unwrap().unwrap_err();
    assert_eq!(error.message, "The program is running. Pause it first.");

    // A hover the adapter cannot do safely is not sent at all.
    h.finish_gdb(0).await;
}

#[tokio::test]
async fn hovers_are_not_sent_to_adapters_that_cannot_evaluate_them() {
    let mut h = start(AdapterKind::LldbDap);
    h.handshake(json!({"supportsConfigurationDoneRequest": true}))
        .await;
    let error = h.session.evaluate(None, "x", "hover").await.unwrap_err();
    assert_eq!(error.kind, ErrorKind::Unsupported);
    // Nothing was sent: the next thing the adapter sees is the goodbye.
    h.finish(0).await;
}

#[tokio::test]
async fn large_containers_are_fetched_in_ranges() {
    let mut h = start(AdapterKind::Gdb);
    h.handshake(full_capabilities()).await;
    h.stop_at(json!({"reason": "breakpoint", "threadId": 1}), json!([]))
        .await;
    h.wait_stopped(0).await;

    let session = h.session.clone();
    let locals = tokio::spawn(async move { session.variables(1).await });
    let request = h.adapter.expect("variables").await;
    h.adapter
        .reply(
            &request,
            json!({"variables": [
                {"variablesReference": 8, "name": "items", "value": "Vec(size=1000)", "indexedVariables": 1000, "type": "alloc::vec::Vec<i32>"},
                {"variablesReference": 9, "name": "few", "value": "Vec(size=3)", "indexedVariables": 3, "type": "alloc::vec::Vec<i32>"},
            ]}),
        )
        .await;
    let locals = locals.await.unwrap().unwrap();

    // A thousand elements: ten ranges, without asking the adapter.
    let ranges = h.session.variables(locals[0].variables_ref).await.unwrap();
    assert_eq!(ranges.len(), 10);
    assert_eq!(ranges[0].name, "[0 … 99]");
    assert_eq!(ranges[3].name, "[300 … 399]");
    assert!(
        ranges
            .iter()
            .all(|range| range.variables_ref >= FIRST_RANGE_HANDLE)
    );

    // A range is fetched with paging arguments.
    let session = h.session.clone();
    let reference = ranges[3].variables_ref;
    let piece = tokio::spawn(async move { session.variables(reference).await });
    let request = h.adapter.expect("variables").await;
    assert_eq!(
        request["arguments"],
        json!({"variablesReference": 8, "filter": "indexed", "start": 300, "count": 100})
    );
    let hundred: Vec<Value> = (300..400)
        .map(|i| json!({"variablesReference": 0, "name": format!("[{i}]"), "value": i.to_string(), "type": "i32"}))
        .collect();
    h.adapter
        .reply(&request, json!({"variables": hundred}))
        .await;
    let piece = piece.await.unwrap().unwrap();
    assert_eq!(piece.len(), 100);
    assert_eq!(piece[0].name, "[300]");

    // An adapter that ignores paging and sends everything is cut to size.
    let session = h.session.clone();
    let reference = ranges[9].variables_ref;
    let piece = tokio::spawn(async move { session.variables(reference).await });
    let request = h.adapter.expect("variables").await;
    let everything: Vec<Value> = (0..1000)
        .map(|i| json!({"variablesReference": 0, "name": format!("[{i}]"), "value": i.to_string()}))
        .collect();
    h.adapter
        .reply(&request, json!({"variables": everything}))
        .await;
    let piece = piece.await.unwrap().unwrap();
    assert_eq!(piece.len(), 100);
    assert_eq!(
        (piece[0].name.as_str(), piece[99].name.as_str()),
        ("[900]", "[999]")
    );

    // A small container is fetched whole.
    let session = h.session.clone();
    let reference = locals[1].variables_ref;
    let few = tokio::spawn(async move { session.variables(reference).await });
    let request = h.adapter.expect("variables").await;
    assert_eq!(request["arguments"], json!({"variablesReference": 9}));
    h.adapter.reply(&request, json!({"variables": []})).await;
    assert!(few.await.unwrap().unwrap().is_empty());

    // After the program has run, the ranges are void.
    let session = h.session.clone();
    let resume = tokio::spawn(async move { session.resume(None).await });
    let request = h.adapter.expect("continue").await;
    h.adapter.reply(&request, Value::Null).await;
    resume.await.unwrap().unwrap();
    let stale = h
        .session
        .variables(ranges[0].variables_ref)
        .await
        .unwrap_err();
    assert_eq!(stale.kind, ErrorKind::NotFound);
    h.finish_gdb(0).await;
}

// ----------------------------------------------------------------------
// Output
// ----------------------------------------------------------------------

#[tokio::test]
async fn output_is_forwarded_by_category_and_telemetry_is_dropped() {
    let mut h = start(AdapterKind::Debugpy);
    h.handshake(full_capabilities()).await;
    for (category, text) in [
        (Some("stdout"), "out\n"),
        (Some("stderr"), "err\n"),
        (Some("console"), "note\n"),
        (Some("important"), "look\n"),
        (Some("telemetry"), "debugpy"),
        (None, "default\n"),
        (Some("stdout"), ""),
    ] {
        let mut body = json!({"output": text});
        if let Some(category) = category {
            body["category"] = json!(category);
        }
        h.adapter.event("output", body).await;
    }
    // Events Quark has no use for are ignored.
    h.adapter
        .event("module", json!({"reason": "new", "module": {"id": 1}}))
        .await;
    h.adapter
        .event("thread", json!({"reason": "started", "threadId": 1}))
        .await;
    h.adapter
        .event("debugpySockets", json!({"sockets": []}))
        .await;
    let events = h.finish(0).await;
    let output: Vec<(OutputCategory, &str)> = events
        .iter()
        .filter_map(|event| match event {
            DebugEvent::Output { category, text } => Some((*category, text.as_str())),
            _ => None,
        })
        .collect();
    assert_eq!(
        output,
        [
            (OutputCategory::Stdout, "out\n"),
            (OutputCategory::Stderr, "err\n"),
            (OutputCategory::Console, "note\n"),
            (OutputCategory::Important, "look\n"),
            (OutputCategory::Console, "default\n"),
        ]
    );
}

#[tokio::test]
async fn gdbs_housekeeping_is_not_shown_as_program_output() {
    let mut h = start(AdapterKind::Gdb);
    h.handshake(full_capabilities()).await;
    for text in [
        "Reading symbols from /w/target/debug/app...\n",
        "Breakpoint 1 at 0x1ab2c: file src/main.rs, line 10.\n",
        "\u{274c}\u{fe0f} No source file named /w/src/main.rs.\n",
        "total 3\n",
        "\n",
        "warning: Source file is more recent than executable.\n",
    ] {
        h.adapter
            .event("output", json!({"category": "stdout", "output": text}))
            .await;
    }
    // A log point's message comes without a line ending.
    h.adapter
        .event(
            "output",
            json!({"category": "console", "output": "sum is 3"}),
        )
        .await;
    let recorder = h.recorder.clone();
    h.finish_gdb(0).await;
    // Without a terminal of Quark's own, what GDB forwards is the program's
    // output, blank lines included.
    assert_eq!(
        recorder.output(ID, OutputCategory::Stdout),
        "total 3\n\nwarning: Source file is more recent than executable.\n"
    );
    assert_eq!(recorder.output(ID, OutputCategory::Console), "sum is 3\n");
}

// ----------------------------------------------------------------------
// Breakpoints
// ----------------------------------------------------------------------

#[tokio::test]
async fn breakpoints_follow_the_store_and_the_adapters_updates() {
    let mut h = start(AdapterKind::Gdb);
    // Before the adapter is ready, breakpoints are only remembered.
    h.store.set("/w/a.rs", vec![at(4)]);
    let early = h.session.set_breakpoints("/w/a.rs").await;
    assert_eq!(early.len(), 1);
    assert!(!early[0].verified);

    let initialize = h.adapter.expect("initialize").await;
    h.adapter.reply(&initialize, full_capabilities()).await;
    h.adapter.event("initialized", Value::Null).await;
    let launch = h.adapter.expect("launch").await;
    let first = h.adapter.expect("setBreakpoints").await;
    assert_eq!(first["arguments"]["breakpoints"], json!([{"line": 5}]));
    h.adapter
        .reply(
            &first,
            json!({"breakpoints": [{"id": 1, "verified": false, "reason": "pending"}]}),
        )
        .await;
    let done = h.adapter.expect("configurationDone").await;
    h.adapter.reply(&done, Value::Null).await;
    h.adapter.reply(&launch, Value::Null).await;

    // The adapter binds it later, on another line; unknown ids and
    // removals are ignored, and a repeated update is not reported twice.
    for _ in 0..2 {
        h.adapter
            .event(
                "breakpoint",
                json!({"reason": "changed", "breakpoint": {"id": 1, "verified": true, "line": 6}}),
            )
            .await;
    }
    h.adapter
        .event(
            "breakpoint",
            json!({"reason": "new", "breakpoint": {"id": 77, "verified": true, "line": 1}}),
        )
        .await;
    h.adapter
        .event(
            "breakpoint",
            json!({"reason": "removed", "breakpoint": {"id": 1, "verified": false}}),
        )
        .await;
    // An update without a line keeps the known one.
    h.adapter
        .event("breakpoint", json!({"reason": "changed", "breakpoint": {"id": 1, "verified": false, "message": "unloaded"}}))
        .await;
    h.recorder
        .wait_for(ID, 0, "the updates to be applied", |event| {
            matches!(event, DebugEvent::Breakpoints { breakpoints, .. }
                if breakpoints[0].message.as_deref() == Some("unloaded"))
        })
        .await;

    // Replacing the breakpoints of the file while the session runs.
    h.store.set(
        "/w/a.rs",
        vec![
            at(4),
            SourceBreakpoint {
                enabled: false,
                ..at(8)
            },
            SourceBreakpoint {
                log_message: Some("here".into()),
                ..at(12)
            },
        ],
    );
    let session = h.session.clone();
    let update = tokio::spawn(async move { session.set_breakpoints("/w/a.rs").await });
    let second = h.adapter.expect("setBreakpoints").await;
    // The disabled one is not sent.
    assert_eq!(
        second["arguments"]["breakpoints"],
        json!([{"line": 5}, {"line": 13, "logMessage": "here"}])
    );
    h.adapter
        .reply(
            &second,
            json!({"breakpoints": [{"id": 1, "verified": true, "line": 5}, {"id": 2, "verified": true, "line": 13}]}),
        )
        .await;
    let statuses = update.await.unwrap();
    assert_eq!(statuses.len(), 3);
    assert!(statuses[0].verified && !statuses[1].verified && statuses[2].verified);
    assert_eq!(statuses[1].requested_line, 8);

    // A refused request leaves every sent breakpoint unverified, with the
    // adapter's reason.
    h.store.set("/w/b.rs", vec![at(1)]);
    let session = h.session.clone();
    let update = tokio::spawn(async move { session.set_breakpoints("/w/b.rs").await });
    let refused = h.adapter.expect("setBreakpoints").await;
    h.adapter
        .fail(&refused, "No source file named /w/b.rs.")
        .await;
    let statuses = update.await.unwrap();
    assert_eq!(
        statuses[0].message.as_deref(),
        Some("No source file named /w/b.rs.")
    );
    assert!(!statuses[0].verified);

    // Clearing a file sends an empty list, once.
    h.store.set("/w/a.rs", Vec::new());
    let session = h.session.clone();
    let update = tokio::spawn(async move { session.set_breakpoints("/w/a.rs").await });
    let cleared = h.adapter.expect("setBreakpoints").await;
    assert_eq!(cleared["arguments"]["breakpoints"], json!([]));
    h.adapter.reply(&cleared, json!({"breakpoints": []})).await;
    assert!(update.await.unwrap().is_empty());
    assert!(h.session.set_breakpoints("/w/a.rs").await.is_empty());

    let events = h.finish_gdb(0).await;
    let history: Vec<(String, Vec<(u32, bool)>)> = events
        .iter()
        .filter_map(|event| match event {
            DebugEvent::Breakpoints { path, breakpoints } => Some((
                path.clone(),
                breakpoints.iter().map(|b| (b.line, b.verified)).collect(),
            )),
            _ => None,
        })
        .collect();
    assert_eq!(
        history,
        [
            ("/w/a.rs".to_owned(), vec![(4, false)]),
            ("/w/a.rs".to_owned(), vec![(5, true)]),
            ("/w/a.rs".to_owned(), vec![(5, false)]),
            (
                "/w/a.rs".to_owned(),
                vec![(4, true), (8, false), (12, true)]
            ),
            ("/w/b.rs".to_owned(), vec![(1, false)]),
            ("/w/a.rs".to_owned(), vec![]),
        ]
    );
}

#[tokio::test]
async fn options_an_adapter_lacks_are_not_sent() {
    let store = Arc::new(BreakpointStore::default());
    store.set(
        "/w/a.c",
        vec![
            SourceBreakpoint {
                condition: Some("i > 3".into()),
                ..at(1)
            },
            at(2),
        ],
    );
    let mut h = start_with(config(AdapterKind::LldbDap), store);
    let initialize = h.adapter.expect("initialize").await;
    // No conditional breakpoints.
    h.adapter
        .reply(
            &initialize,
            json!({"supportsConfigurationDoneRequest": true}),
        )
        .await;
    let launch = h.adapter.expect("launch").await;
    h.adapter.event("initialized", Value::Null).await;
    let request = h.adapter.expect("setBreakpoints").await;
    assert_eq!(request["arguments"]["breakpoints"], json!([{"line": 3}]));
    h.adapter
        .reply(
            &request,
            json!({"breakpoints": [{"id": 1, "verified": true, "line": 3}]}),
        )
        .await;
    let done = h.adapter.expect("configurationDone").await;
    h.adapter.reply(&done, Value::Null).await;
    h.adapter.reply(&launch, Value::Null).await;
    let events = h.finish(0).await;
    let reported = events
        .iter()
        .find_map(|event| match event {
            DebugEvent::Breakpoints { breakpoints, .. } => Some(breakpoints.clone()),
            _ => None,
        })
        .unwrap();
    assert!(!reported[0].verified);
    assert_eq!(
        reported[0].message.as_deref(),
        Some("This debugger does not support conditional breakpoints.")
    );
    assert!(reported[1].verified);
}

// ----------------------------------------------------------------------
// Reverse requests
// ----------------------------------------------------------------------

#[tokio::test]
async fn reverse_requests_quark_does_not_serve_are_declined() {
    let mut h = start(AdapterKind::Debugpy);
    h.handshake(full_capabilities()).await;
    for (command, expected) in [
        (
            "startDebugging",
            "does not support debugging child processes",
        ),
        ("frobnicate", "does not support the `frobnicate` request"),
        // Not offered in `initialize`, so not served either.
        ("runInTerminal", "does not run commands for this debugger"),
    ] {
        let seq = h.adapter.request(command, json!({"args": ["x"]})).await;
        let response = h.adapter.receive().await.unwrap();
        assert_eq!(response["type"], "response");
        assert_eq!(response["request_seq"], seq);
        assert_eq!(response["command"], command);
        assert_eq!(response["success"], false);
        assert!(
            response["message"].as_str().unwrap().contains(expected),
            "{response}"
        );
    }
    h.finish(0).await;
}

#[cfg(unix)]
#[tokio::test]
async fn commands_run_for_the_adapter_have_their_streams_connected() {
    let mut configuration = config(AdapterKind::Debugpy);
    configuration.run_in_terminal = true;
    let mut h = start_with(configuration, Arc::new(BreakpointStore::default()));
    let initialize = h.adapter.expect("initialize").await;
    assert_eq!(
        initialize["arguments"]["supportsRunInTerminalRequest"],
        true
    );
    h.adapter.reply(&initialize, full_capabilities()).await;
    let launch = h.adapter.expect("launch").await;

    // debugpy asks for its launcher to be run before it is ready.
    let dir = tempfile::tempdir().unwrap();
    let seq = h
        .adapter
        .request(
            "runInTerminal",
            json!({
                "kind": "integrated",
                "title": "Python Debug Console",
                "cwd": dir.path(),
                "args": ["sh", "-c", "echo \"in $(basename \"$PWD\") with $QUARK_TEST_VALUE\"; echo oops >&2; read line; echo \"got $line\""],
                "env": {"QUARK_TEST_VALUE": "42", "QUARK_UNSET_ME": null},
            }),
        )
        .await;
    let response = h.adapter.receive().await.unwrap();
    assert_eq!(response["request_seq"], seq);
    assert_eq!(response["success"], true, "{response}");
    assert!(response["body"]["processId"].as_u64().unwrap() > 0);

    h.adapter.event("initialized", Value::Null).await;
    let done = h.adapter.expect("configurationDone").await;
    h.adapter.reply(&done, Value::Null).await;
    h.adapter.reply(&launch, Value::Null).await;

    let directory = dir
        .path()
        .file_name()
        .unwrap()
        .to_string_lossy()
        .into_owned();
    let recorder = h.recorder.clone();
    let wait_for = |category, needle: String| {
        let recorder = recorder.clone();
        async move {
            let deadline = std::time::Instant::now() + Duration::from_secs(20);
            while !recorder.output(ID, category).contains(&needle) {
                assert!(
                    std::time::Instant::now() < deadline,
                    "no {needle:?} in {category:?}"
                );
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        }
    };
    wait_for(OutputCategory::Stdout, format!("in {directory} with 42\n")).await;
    wait_for(OutputCategory::Stderr, "oops\n".to_owned()).await;
    // What the user types reaches the command.
    h.session.send_input("hello").await.unwrap();
    wait_for(OutputCategory::Stdout, "got hello\n".to_owned()).await;

    let events = h.finish(0).await;
    // Everything the command printed comes before the exit.
    let exited = events
        .iter()
        .position(|e| matches!(e, DebugEvent::Exited { .. }))
        .unwrap();
    let last_output = events
        .iter()
        .rposition(|e| matches!(e, DebugEvent::Output { .. }))
        .unwrap();
    assert!(last_output < exited, "{events:#?}");
}

#[tokio::test]
async fn a_command_that_cannot_be_run_ends_the_session_with_the_reason() {
    let mut configuration = config(AdapterKind::Debugpy);
    configuration.run_in_terminal = true;
    let mut h = start_with(configuration, Arc::new(BreakpointStore::default()));
    let initialize = h.adapter.expect("initialize").await;
    h.adapter.reply(&initialize, full_capabilities()).await;
    h.adapter.expect("launch").await;
    h.adapter
        .request("runInTerminal", json!({"args": ["/no/such/launcher", "x"]}))
        .await;
    let response = h.adapter.receive().await.unwrap();
    assert_eq!(response["success"], false);
    h.expect_goodbye().await;
    let events = h.join().await;
    let errors = errors(&events);
    assert_eq!(errors.len(), 1);
    assert!(
        errors[0].contains("/no/such/launcher could not be started"),
        "{errors:?}"
    );
}

#[tokio::test]
async fn input_is_refused_when_the_program_has_no_input() {
    let mut h = start(AdapterKind::LldbDap);
    h.handshake(full_capabilities()).await;
    let error = h.session.send_input("hello").await.unwrap_err();
    assert_eq!(error.kind, ErrorKind::Unsupported);
    assert!(error.message.contains("standard input"), "{error:?}");
    h.finish(0).await;
}

// ----------------------------------------------------------------------
// The end of a session
// ----------------------------------------------------------------------

#[tokio::test]
async fn stopping_terminates_the_debuggee_and_disconnects() {
    let mut h = start(AdapterKind::Debugpy);
    h.handshake(full_capabilities()).await;
    h.core.request_end(EndReason::Stopped);
    let terminate = h.adapter.expect("terminate").await;
    assert_eq!(terminate["arguments"], json!({"restart": false}));
    h.adapter.reply(&terminate, Value::Null).await;
    // What the adapter reports about the kill is not the program's doing.
    h.adapter.event("exited", json!({"exitCode": 0})).await;
    h.adapter.event("terminated", Value::Null).await;
    h.expect_goodbye().await;
    let events = h.join().await;
    assert_eq!(events[events.len() - 2], DebugEvent::Exited { code: None });
    assert!(errors(&events).is_empty());
}

#[tokio::test]
async fn an_exit_code_from_before_the_stop_is_kept() {
    let mut h = start(AdapterKind::Debugpy);
    h.handshake(full_capabilities()).await;
    h.adapter.event("exited", json!({"exitCode": 5})).await;
    // Give the event time to be seen, then stop before `terminated`.
    h.session.wait_progress(|progress| progress.exited).await;
    h.core.request_end(EndReason::Stopped);
    let terminate = h.adapter.expect("terminate").await;
    h.adapter.reply(&terminate, Value::Null).await;
    h.expect_goodbye().await;
    let events = h.join().await;
    assert_eq!(
        events[events.len() - 2],
        DebugEvent::Exited { code: Some(5) }
    );
}

#[tokio::test]
async fn stopping_during_the_handshake_ends_the_session_quietly() {
    let mut h = start(AdapterKind::Gdb);
    let initialize = h.adapter.expect("initialize").await;
    h.adapter.reply(&initialize, full_capabilities()).await;
    h.adapter.expect("launch").await;
    h.core.request_end(EndReason::Stopped);
    // No `terminate`: nothing was started.
    h.expect_goodbye().await;
    let events = h.join().await;
    assert_eq!(events.len(), 2, "{events:#?}");
}

#[tokio::test]
async fn termination_without_an_exit_code_reports_none() {
    let mut h = start(AdapterKind::LldbDap);
    h.handshake(full_capabilities()).await;
    h.adapter.event("terminated", Value::Null).await;
    h.expect_goodbye().await;
    let events = h.join().await;
    assert_eq!(events[events.len() - 2], DebugEvent::Exited { code: None });
}

#[tokio::test]
async fn an_adapter_that_crashes_ends_the_session_exactly_once() {
    let mut h = start(AdapterKind::Debugpy);
    h.handshake(full_capabilities()).await;
    h.stop_at(json!({"reason": "breakpoint", "threadId": 1}), json!([]))
        .await;
    h.wait_stopped(0).await;
    // A request is in flight when the adapter dies.
    let session = h.session.clone();
    let pending = tokio::spawn(async move { session.scopes(1).await });
    h.adapter.expect("scopes").await;
    let Harness {
        adapter,
        driver,
        recorder,
        core,
        session,
        ..
    } = h;
    drop(adapter);
    assert_eq!(
        pending.await.unwrap().unwrap_err().kind,
        ErrorKind::Cancelled
    );
    tokio::time::timeout(Duration::from_secs(20), driver)
        .await
        .expect("the session ends")
        .unwrap();
    let events = recorder.events(ID);
    assert_eq!(
        events
            .iter()
            .filter(|e| matches!(e, DebugEvent::Ended))
            .count(),
        1
    );
    assert_eq!(events.last(), Some(&DebugEvent::Ended));
    assert_eq!(errors(&events), ["The debugger exited unexpectedly."]);
    assert_eq!(core.state(), SessionState::Ended);
    // Whatever is asked of the dead session fails cleanly.
    assert!(session.threads().await.is_err());
    assert!(session.resume(None).await.is_err());
    assert_eq!(session.set_breakpoints("/w/a.rs").await.len(), 0);
    // And nothing more is emitted, however late.
    core.output(OutputCategory::Stdout, "late");
    core.finish();
    assert_eq!(recorder.events(ID).len(), events.len());
}

#[tokio::test]
async fn an_adapter_that_crashes_during_the_handshake_is_reported() {
    let mut h = start(AdapterKind::Gdb);
    let initialize = h.adapter.expect("initialize").await;
    h.adapter.reply(&initialize, full_capabilities()).await;
    h.adapter.expect("launch").await;
    let Harness {
        adapter,
        driver,
        recorder,
        ..
    } = h;
    drop(adapter);
    tokio::time::timeout(Duration::from_secs(20), driver)
        .await
        .expect("the session ends")
        .unwrap();
    let events = recorder.events(ID);
    assert_eq!(errors(&events), ["The debugger exited unexpectedly."]);
    assert_eq!(events.last(), Some(&DebugEvent::Ended));
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, DebugEvent::Running { .. } | DebugEvent::Exited { .. }))
    );
}

#[tokio::test]
async fn an_adapter_that_sends_garbage_is_reported_with_the_reason() {
    let mut h = start(AdapterKind::Debugpy);
    h.handshake(full_capabilities()).await;
    h.adapter.raw(b"Content-Length: 4\r\n\r\nnope").await;
    let events = h.join().await;
    let errors = errors(&events);
    assert_eq!(errors.len(), 1);
    assert!(
        errors[0].starts_with("The debugger exited unexpectedly. ("),
        "{errors:?}"
    );
}

#[tokio::test]
async fn an_adapter_that_ignores_the_goodbye_does_not_hold_the_session_up() {
    let mut h = start(AdapterKind::Debugpy);
    h.handshake(full_capabilities()).await;
    h.core.request_end(EndReason::Stopped);
    // Neither `terminate` nor `disconnect` is answered.
    h.adapter.expect("terminate").await;
    h.adapter.expect("disconnect").await;
    let started = std::time::Instant::now();
    let events = h.join().await;
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "{:?}",
        started.elapsed()
    );
    assert_eq!(events[events.len() - 2], DebugEvent::Exited { code: None });
}

/// What an adapter prints on standard error is shown while the session
/// runs, and no longer once Quark has told it to disconnect: from then on
/// it talks about its own end. debugpy logs a traceback there when the
/// request reaches it while it is closing the session on its own, which
/// used to land in the console after the program's exit. It is still kept,
/// in case the adapter's end has to be explained.
#[cfg(unix)]
#[tokio::test]
async fn what_a_leaving_adapter_prints_is_not_shown() {
    use tokio::io::AsyncWriteExt;

    // The adapter's standard error, played by a process of its own: it
    // prints one line at once and another when it is sent a line.
    let noise = AdapterCommand {
        program: PathBuf::from("sh"),
        args: vec![
            "-c".into(),
            "echo 'warming up' >&2; read line; echo 'Traceback: no more messages' >&2".into(),
        ],
        cwd: None,
        env: Vec::new(),
    };
    let mut spawned = noise.spawn().unwrap();
    let mut h = start_linked(
        config(AdapterKind::Debugpy),
        Arc::new(BreakpointStore::default()),
        Some(spawned.stderr),
    );
    h.handshake(full_capabilities()).await;
    h.recorder
        .wait_for(ID, 0, "the adapter's first line", |e| {
            matches!(e, DebugEvent::Output { category: OutputCategory::Console, text }
                if text.contains("warming up"))
        })
        .await;

    h.adapter.event("exited", json!({"exitCode": 0})).await;
    h.adapter.event("terminated", Value::Null).await;
    let disconnect = h.adapter.expect("disconnect").await;
    // The adapter complains while it deals with the request.
    spawned.stdin.write_all(b"\n").await.unwrap();
    spawned.stdin.flush().await.unwrap();
    for _ in 0..300 {
        if h.session.stderr_tail().contains("Traceback") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(
        h.session.stderr_tail(),
        "warming up\nTraceback: no more messages"
    );
    h.adapter.reply(&disconnect, Value::Null).await;

    let recorder = h.recorder.clone();
    let events = h.join().await;
    assert_eq!(
        recorder.output(ID, OutputCategory::Console),
        "warming up\n",
        "{events:#?}"
    );
    assert_eq!(
        events[events.len() - 2],
        DebugEvent::Exited { code: Some(0) },
        "nothing comes between the program's exit and the end: {events:#?}"
    );
}

/// An adapter process that never speaks the protocol and ignores polite
/// requests to leave: the session must give up on it and leave no process.
#[cfg(unix)]
#[tokio::test]
async fn a_deaf_adapter_process_is_killed() {
    let recorder = Recorder::new();
    let core = SessionCore::new(ID, "Test", "gdb", recorder.clone(), None);
    let mut configuration = config(AdapterKind::Gdb);
    configuration.tunables.initialize = Duration::from_millis(150);
    // Ignores the end of its input and SIGTERM alike; starts a child too.
    let command = AdapterCommand {
        program: PathBuf::from("sh"),
        args: vec![
            "-c".into(),
            "trap '' TERM; sleep 300 & echo \"child $!\" >&2; while :; do sleep 1; done".into(),
        ],
        cwd: None,
        env: Vec::new(),
    };
    let spawned = command.spawn().unwrap();
    let pid = spawned.child.id().unwrap();
    let session = DapSession::start(
        core.clone(),
        Arc::new(BreakpointStore::default()),
        configuration,
        AdapterLink {
            reader: spawned.stdout,
            writer: spawned.stdin,
            child: Some(spawned.child),
            stderr: Some(spawned.stderr),
            input: None,
            output: None,
            pty: None,
        },
    );
    let error = session.initialize().await.unwrap_err();
    assert!(matches!(error, RequestError::TimedOut { .. }), "{error:?}");
    // What it printed on standard error was shown, and is remembered.
    let tail = session.stderr_tail();
    assert!(tail.starts_with("child "), "{tail:?}");
    let grandchild: u32 = tail.trim_start_matches("child ").trim().parse().unwrap();

    let started = std::time::Instant::now();
    session.abandon().await;
    assert!(
        started.elapsed() < Duration::from_secs(8),
        "{:?}",
        started.elapsed()
    );
    if cfg!(target_os = "linux") {
        let gone = |pid: u32| !std::path::Path::new(&format!("/proc/{pid}")).exists();
        for _ in 0..300 {
            if gone(pid) && gone(grandchild) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(gone(pid), "the adapter process is still there");
        assert!(gone(grandchild), "the adapter's child is still there");
    }
    assert_eq!(
        recorder.output(ID, OutputCategory::Console),
        format!("child {grandchild}\n")
    );
}

#[cfg(unix)]
#[tokio::test]
async fn a_missing_adapter_program_is_an_error_that_names_it() {
    let command = AdapterCommand {
        program: PathBuf::from("/no/such/debugger"),
        args: Vec::new(),
        cwd: None,
        env: Vec::new(),
    };
    let error = command.spawn().err().expect("it cannot start");
    assert_eq!(error.kind, ErrorKind::Io);
    assert!(
        error
            .message
            .starts_with("/no/such/debugger could not be started"),
        "{error}"
    );
}
