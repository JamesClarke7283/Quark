// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! The session logic of the inspector bridge, driven by a scripted runtime
//! at the other end of an in-memory connection. This is where the WebKit
//! dialect (Bun) is exercised, since no Bun is at hand to test against.

use std::{path::Path, sync::Arc, time::Duration};

use quark_protocol::{
    ErrorKind,
    debug::{BreakpointStatus, DebugEvent, OutputCategory, SessionState, SourceBreakpoint},
};
use serde_json::{Value, json};
use tokio::task::JoinHandle;

use super::*;
use crate::{
    inspector::client::testing::{FakeInspector, pair},
    session::testing::Recorder,
};

const ID: u32 = 1;

struct Harness {
    core: Arc<SessionCore>,
    recorder: Arc<Recorder>,
    session: Arc<InspectorSession>,
    inspector: FakeInspector,
    driver: JoinHandle<()>,
}

fn start(
    kind: AdapterKind,
    stop_on_entry: bool,
    store: Arc<BreakpointStore>,
    root: Option<&Path>,
) -> Harness {
    let recorder = Recorder::new();
    let core = SessionCore::new(ID, "Test", kind.id(), recorder.clone(), root);
    core.started();
    let (wire, inspector) = pair();
    let session = InspectorSession::start(
        core.clone(),
        store,
        InspectorConfig {
            kind,
            stop_on_entry,
            workspace_root: root.map(Path::to_path_buf),
            tunables: Tunables {
                call: Duration::from_secs(5),
                evaluate: Duration::from_secs(5),
                ..Default::default()
            },
        },
        wire,
        None,
    );
    let driver = {
        let session = session.clone();
        let core = core.clone();
        tokio::spawn(async move {
            session.run().await;
            core.finish();
        })
    };
    Harness {
        core,
        recorder,
        session,
        inspector,
        driver,
    }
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
    /// Answer the next request, which must call `method`, with `result`.
    async fn answer(&mut self, method: &str, result: Value) -> Value {
        let request = self.inspector.expect(method).await;
        self.inspector.reply(&request, result);
        request
    }

    /// Play the runtime's part of attaching in V8's dialect, answering each
    /// breakpoint registration with the next of `breakpoints`.
    async fn attach_v8(&mut self, breakpoints: Vec<Value>) -> Vec<Value> {
        self.inspector
            .event("Runtime.executionContextCreated", main_context());
        self.answer("Runtime.enable", json!({})).await;
        self.answer("Debugger.enable", json!({"debuggerId": "d"}))
            .await;
        let exceptions = self
            .answer("Debugger.setPauseOnExceptions", json!({}))
            .await;
        assert_eq!(exceptions["params"], json!({"state": "uncaught"}));
        self.answer("Debugger.setAsyncCallStackDepth", json!({}))
            .await;
        let mut requests = Vec::new();
        for reply in breakpoints {
            requests.push(self.answer("Debugger.setBreakpointByUrl", reply).await);
        }
        self.answer("Runtime.runIfWaitingForDebugger", json!({}))
            .await;
        self.recorder
            .wait_for(ID, 0, "Running", |e| {
                matches!(e, DebugEvent::Running { .. })
            })
            .await;
        requests
    }

    async fn wait_stopped(&self, from: usize) -> (usize, DebugEvent) {
        self.recorder
            .wait_for(ID, from, "Stopped", |e| {
                matches!(e, DebugEvent::Stopped { .. })
            })
            .await
    }

    /// Wait for the session to be over and return everything it emitted.
    async fn join(self) -> Vec<DebugEvent> {
        tokio::time::timeout(Duration::from_secs(20), self.driver)
            .await
            .expect("the session ends")
            .unwrap();
        let events = self.recorder.events(ID);
        assert_eq!(
            events
                .iter()
                .filter(|e| matches!(e, DebugEvent::Ended))
                .count(),
            1,
            "{events:#?}"
        );
        assert_eq!(events.last(), Some(&DebugEvent::Ended));
        events
    }

    /// Let the program run to its end, V8 style, and collect the events.
    async fn finish_v8(mut self) -> Vec<DebugEvent> {
        self.inspector.event(
            "Runtime.executionContextDestroyed",
            json!({"executionContextId": 1}),
        );
        // The debugger lets go, which is what allows the runtime to exit.
        assert!(self.inspector.hung_up().await);
        self.join().await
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

/// A script on disk and its `file://` URL.
fn script(dir: &Path, name: &str) -> (String, String) {
    let path = crate::util::canonicalize(dir).unwrap().join(name);
    std::fs::write(&path, "// test\n").unwrap();
    let url = crate::util::path_to_file_url(&path).unwrap();
    (path.to_string_lossy().into_owned(), url)
}

fn main_context() -> Value {
    json!({"context": {"id": 1, "origin": "", "name": "node[1]", "auxData": {"isDefault": true}}})
}

/// A call frame as V8 reports it.
fn call_frame(id: &str, function: &str, script: &str, line: u32, scopes: Value) -> Value {
    json!({
        "callFrameId": id,
        "functionName": function,
        "location": {"scriptId": script, "lineNumber": line, "columnNumber": 2},
        "url": "",
        "scopeChain": scopes,
        "this": {"type": "undefined"},
    })
}

// ----------------------------------------------------------------------
// V8
// ----------------------------------------------------------------------

#[tokio::test]
async fn v8_attach_registers_breakpoints_and_skips_the_entry_pause() {
    let dir = tempfile::tempdir().unwrap();
    let (path, url) = script(dir.path(), "app.js");
    let store = Arc::new(BreakpointStore::default());
    store.set(
        &path,
        vec![
            at(3),
            SourceBreakpoint {
                condition: Some("total === 3".into()),
                ..at(9)
            },
            SourceBreakpoint {
                enabled: false,
                ..at(11)
            },
        ],
    );
    let mut h = start(AdapterKind::Node, false, store, None);
    let requests = h
        .attach_v8(vec![
            json!({"breakpointId": "1:3:0:app", "locations": []}),
            json!({"breakpointId": "1:9:0:app", "locations": []}),
        ])
        .await;
    if cfg!(windows) {
        assert!(requests[0]["params"]["urlRegex"].is_string());
    } else {
        assert_eq!(
            requests[0]["params"],
            json!({"lineNumber": 3, "columnNumber": 0, "url": url})
        );
        assert_eq!(
            requests[1]["params"],
            json!({"lineNumber": 9, "columnNumber": 0, "url": url, "condition": "total === 3"})
        );
    }

    // The script loads: the breakpoints bind, one of them a line further.
    h.inspector.event(
        "Debugger.scriptParsed",
        json!({"scriptId": "7", "url": url}),
    );
    h.inspector.event(
        "Debugger.breakpointResolved",
        json!({"breakpointId": "1:3:0:app", "location": {"scriptId": "7", "lineNumber": 4, "columnNumber": 2}}),
    );
    // The pause every run starts with is passed over.
    h.inspector.event(
        "Debugger.paused",
        json!({"reason": "Break on start", "hitBreakpoints": [], "callFrames": [call_frame("f0", "", "7", 0, json!([]))]}),
    );
    h.answer("Debugger.resume", json!({})).await;
    h.inspector.event("Debugger.resumed", json!({}));

    // A real breakpoint.
    h.inspector.event(
        "Debugger.paused",
        json!({"reason": "other", "hitBreakpoints": ["1:3:0:app"],
        "callFrames": [
            call_frame("f0", "add", "7", 4, json!([])),
            call_frame("f1", "", "9", 100, json!([])),
        ]}),
    );
    let (_, stopped) = h.wait_stopped(0).await;
    assert_eq!(
        stopped,
        DebugEvent::Stopped {
            reason: "breakpoint".into(),
            description: None,
            thread: Some(1),
            frame: Some(quark_protocol::debug::StackFrame {
                id: 1,
                name: "add".into(),
                path: Some(path.clone()),
                line: 4,
                col: 2,
                subtle: false,
            }),
        }
    );
    let stack = h.session.stack().unwrap();
    assert_eq!(stack.len(), 2);
    assert_eq!(
        (
            stack[1].name.as_str(),
            stack[1].path.as_deref(),
            stack[1].subtle
        ),
        ("(anonymous)", None, true)
    );
    assert_eq!(h.session.threads().unwrap()[0].name, "Main thread");

    let events = h.finish_v8().await;
    let reported: Vec<Vec<BreakpointStatus>> = events
        .iter()
        .filter_map(|event| match event {
            DebugEvent::Breakpoints { breakpoints, .. } => Some(breakpoints.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(reported.len(), 2);
    assert!(reported[0].iter().all(|status| !status.verified));
    assert_eq!(
        reported[1]
            .iter()
            .map(|s| (s.requested_line, s.line, s.verified))
            .collect::<Vec<_>>(),
        [(3, 4, true), (9, 9, false), (11, 11, false)]
    );
    // One `Running`: the swallowed entry pause produced no events.
    assert_eq!(
        events
            .iter()
            .filter(|e| matches!(e, DebugEvent::Running { .. }))
            .count(),
        1
    );
    assert_eq!(
        events
            .iter()
            .filter(|e| matches!(e, DebugEvent::Stopped { .. }))
            .count(),
        1
    );
    // The session had no process of its own, so no exit to report.
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, DebugEvent::Exited { .. }))
    );
    assert!(errors(&events).is_empty());
}

#[tokio::test]
async fn v8_stop_on_entry_reports_the_entry_pause() {
    let dir = tempfile::tempdir().unwrap();
    let (path, url) = script(dir.path(), "app.js");
    let mut h = start(
        AdapterKind::Node,
        true,
        Arc::new(BreakpointStore::default()),
        None,
    );
    h.attach_v8(Vec::new()).await;
    h.inspector.event(
        "Debugger.scriptParsed",
        json!({"scriptId": "7", "url": url}),
    );
    h.inspector.event(
        "Debugger.paused",
        json!({"reason": "Break on start", "hitBreakpoints": [], "callFrames": [call_frame("f0", "", "7", 0, json!([]))]}),
    );
    let (_, stopped) = h.wait_stopped(0).await;
    assert!(
        matches!(&stopped, DebugEvent::Stopped { reason, frame: Some(frame), .. }
            if reason == "entry" && frame.path.as_deref() == Some(path.as_str()) && frame.line == 0),
        "{stopped:?}"
    );
    // Resuming is the runtime's to confirm.
    let session = h.session.clone();
    let resume = tokio::spawn(async move { session.resume().await });
    h.answer("Debugger.resume", json!({})).await;
    resume.await.unwrap().unwrap();
    assert_eq!(h.core.state(), SessionState::Stopped);
    h.inspector.event("Debugger.resumed", json!({}));
    h.answer("Runtime.releaseObjectGroup", json!({})).await;
    assert_eq!(h.core.state(), SessionState::Running);
    h.finish_v8().await;
}

#[tokio::test]
async fn breakpoints_follow_a_script_to_the_url_the_runtime_knows_it_by() {
    // The editor names the file through a link; the runtime resolves it.
    let real = tempfile::tempdir().unwrap();
    let (real_path, real_url) = script(real.path(), "app.js");
    let outside = tempfile::tempdir().unwrap();
    let link = crate::util::canonicalize(outside.path())
        .unwrap()
        .join("linked");
    #[cfg(unix)]
    std::os::unix::fs::symlink(crate::util::canonicalize(real.path()).unwrap(), &link).unwrap();
    #[cfg(not(unix))]
    {
        // Without links to play with, use the real directory directly.
        let _ = &link;
    }
    let shown = if cfg!(unix) {
        link.join("app.js").to_string_lossy().into_owned()
    } else {
        real_path.clone()
    };
    let store = Arc::new(BreakpointStore::default());
    store.set(&shown, vec![at(2)]);
    // No workspace root: nothing rewrites the path for the debugger.
    let mut h = start(AdapterKind::Node, false, store, None);
    let requests = h
        .attach_v8(vec![json!({"breakpointId": "old", "locations": []})])
        .await;
    if cfg!(unix) {
        assert_ne!(requests[0]["params"]["url"], json!(real_url));
        // The script arrives under its real URL: the breakpoint moves.
        h.inspector.event(
            "Debugger.scriptParsed",
            json!({"scriptId": "7", "url": real_url}),
        );
        let removed = h.answer("Debugger.removeBreakpoint", json!({})).await;
        assert_eq!(removed["params"], json!({"breakpointId": "old"}));
        let moved = h
            .answer(
                "Debugger.setBreakpointByUrl",
                json!({"breakpointId": "new", "locations": [{"scriptId": "7", "lineNumber": 2, "columnNumber": 0}]}),
            )
            .await;
        assert_eq!(moved["params"]["url"], json!(real_url));
        h.recorder
            .wait_for(ID, 0, "the breakpoint to bind", |event| {
                matches!(event, DebugEvent::Breakpoints { path, breakpoints } if *path == shown && breakpoints[0].verified)
            })
            .await;
        // A second script with the same URL changes nothing.
        h.inspector.event(
            "Debugger.scriptParsed",
            json!({"scriptId": "8", "url": real_url}),
        );
    }
    h.finish_v8().await;
}

#[tokio::test]
async fn scopes_variables_and_getters_are_read_from_the_runtime() {
    let dir = tempfile::tempdir().unwrap();
    let (_, url) = script(dir.path(), "app.js");
    let mut h = start(
        AdapterKind::Node,
        false,
        Arc::new(BreakpointStore::default()),
        None,
    );
    h.attach_v8(Vec::new()).await;
    h.inspector.event(
        "Debugger.scriptParsed",
        json!({"scriptId": "7", "url": url}),
    );
    h.inspector.event(
        "Debugger.paused",
        json!({"reason": "Break on start", "callFrames": []}),
    );
    h.answer("Debugger.resume", json!({})).await;
    h.inspector.event(
        "Debugger.paused",
        json!({"reason": "other", "hitBreakpoints": [], "callFrames": [{
            "callFrameId": "f0", "functionName": "area",
            "location": {"scriptId": "7", "lineNumber": 5, "columnNumber": 4},
            "scopeChain": [
                {"type": "local", "name": "area", "object": {"type": "object", "objectId": "scope-local"}},
                {"type": "closure", "name": "outer", "object": {"type": "object", "objectId": "scope-closure"}},
                {"type": "global", "object": {"type": "object", "objectId": "scope-global"}},
            ],
            "this": {"type": "object", "className": "Shape", "description": "Shape", "objectId": "this-1"},
            "returnValue": {"type": "number", "value": 12, "description": "12"},
        }]}),
    );
    let (_, stopped) = h.wait_stopped(0).await;
    // A `debugger` statement: nothing was hit, nothing was asked for.
    assert!(
        matches!(&stopped, DebugEvent::Stopped { reason, description: Some(text), .. }
            if reason == "breakpoint" && text == "Paused on a debugger statement."),
        "{stopped:?}"
    );

    let frame = h.session.stack().unwrap()[0].id;
    let scopes = h.session.scopes(frame).unwrap();
    assert_eq!(
        scopes
            .iter()
            .map(|s| (s.name.as_str(), s.expensive))
            .collect::<Vec<_>>(),
        [
            ("Local", false),
            ("Closure (outer)", false),
            ("Global", true)
        ]
    );

    // The local scope: the return value and `this` first, then variables.
    let session = h.session.clone();
    let reference = scopes[0].variables_ref;
    let locals = tokio::spawn(async move { session.variables(reference).await });
    let request = h.inspector.expect("Runtime.getProperties").await;
    assert_eq!(
        request["params"],
        json!({"objectId": "scope-local", "ownProperties": true, "accessorPropertiesOnly": false, "generatePreview": true})
    );
    h.inspector.reply(
        &request,
        json!({"result": [
            {"name": "width", "value": {"type": "number", "value": 3, "description": "3"}},
            {"name": "shape", "value": {"type": "object", "className": "Shape", "description": "Shape", "objectId": "shape-1",
                "preview": {"type": "object", "description": "Shape", "overflow": false,
                    "properties": [{"name": "w", "type": "number", "value": "3"}]}}},
            {"name": "later"},
        ]}),
    );
    let locals = locals.await.unwrap().unwrap();
    assert_eq!(
        locals
            .iter()
            .map(|v| (v.name.as_str(), v.value.as_str()))
            .collect::<Vec<_>>(),
        [
            ("Return value", "12"),
            ("this", "Shape"),
            ("width", "3"),
            ("shape", "Shape {w: 3}"),
            ("later", "<value unavailable>"),
        ]
    );
    assert_eq!(locals[1].evaluate_name.as_deref(), Some("this"));
    assert_eq!(locals[2].evaluate_name.as_deref(), Some("width"));
    assert_eq!(locals[2].variables_ref, 0);

    // An object: own properties, an inherited getter, internal slots.
    let session = h.session.clone();
    let reference = locals[3].variables_ref;
    let members = tokio::spawn(async move { session.variables(reference).await });
    let own = h.inspector.expect("Runtime.getProperties").await;
    assert_eq!(own["params"]["objectId"], "shape-1");
    h.inspector.reply(
        &own,
        json!({"result": [{"name": "w", "value": {"type": "number", "value": 3, "description": "3"}}],
            "internalProperties": [{"name": "[[Prototype]]", "value": {"type": "object", "className": "Object", "description": "Object", "objectId": "proto"}}]}),
    );
    let inherited = h.inspector.expect("Runtime.getProperties").await;
    assert_eq!(
        inherited["params"],
        json!({"objectId": "shape-1", "ownProperties": false, "accessorPropertiesOnly": true, "generatePreview": true})
    );
    h.inspector.reply(
        &inherited,
        json!({"result": [
            {"name": "area", "get": {"type": "function", "description": "get area() { return this.w * this.w }", "objectId": "getter-1"}, "isOwn": false},
            {"name": "__proto__", "get": {"type": "function", "objectId": "g"}, "set": {"type": "function", "objectId": "s"}, "isOwn": false},
        ]}),
    );
    let members = members.await.unwrap().unwrap();
    assert_eq!(
        members
            .iter()
            .map(|v| (v.name.as_str(), v.value.as_str()))
            .collect::<Vec<_>>(),
        [("w", "3"), ("area", "(…)"), ("[[Prototype]]", "Object")]
    );
    assert_eq!(members[0].evaluate_name.as_deref(), Some("shape.w"));
    assert_eq!(members[1].type_name.as_deref(), Some("accessor"));
    assert_eq!(members[2].evaluate_name, None);

    // The getter runs only now.
    let session = h.session.clone();
    let reference = members[1].variables_ref;
    let computed = tokio::spawn(async move { session.variables(reference).await });
    let call = h.inspector.expect("Runtime.callFunctionOn").await;
    assert_eq!(call["params"]["objectId"], "shape-1");
    assert_eq!(
        call["params"]["arguments"],
        json!([{"objectId": "getter-1"}])
    );
    h.inspector.reply(
        &call,
        json!({"result": {"type": "number", "value": 9, "description": "9"}}),
    );
    let computed = computed.await.unwrap().unwrap();
    assert_eq!(
        (computed[0].name.as_str(), computed[0].value.as_str()),
        ("(value)", "9")
    );

    // A getter that throws is an error, not a value.
    let session = h.session.clone();
    let failing = tokio::spawn(async move { session.variables(reference).await });
    let call = h.inspector.expect("Runtime.callFunctionOn").await;
    h.inspector.reply(
        &call,
        json!({"result": {"type": "object", "subtype": "error", "description": "RangeError: too big\n    at get area"},
            "exceptionDetails": {"text": "Uncaught"}}),
    );
    assert_eq!(
        failing.await.unwrap().unwrap_err().message,
        "RangeError: too big"
    );

    // After the program ran, every handle is void.
    h.inspector.event("Debugger.resumed", json!({}));
    h.answer("Runtime.releaseObjectGroup", json!({})).await;
    assert_eq!(
        h.session.variables(reference).await.unwrap_err().kind,
        ErrorKind::NotFound
    );
    assert_eq!(
        h.session.scopes(frame).unwrap_err().kind,
        ErrorKind::Unsupported
    );
    h.finish_v8().await;
}

#[tokio::test]
async fn console_input_refreshes_the_snapshot_of_a_scope() {
    let dir = tempfile::tempdir().unwrap();
    let (_, url) = script(dir.path(), "app.js");
    let mut h = start(
        AdapterKind::Node,
        true,
        Arc::new(BreakpointStore::default()),
        None,
    );
    h.attach_v8(Vec::new()).await;
    h.inspector.event(
        "Debugger.scriptParsed",
        json!({"scriptId": "7", "url": url}),
    );
    h.inspector.event(
        "Debugger.paused",
        json!({"reason": "Break on start", "callFrames": [{
            "callFrameId": "f0", "functionName": "inner",
            "location": {"scriptId": "7", "lineNumber": 1, "columnNumber": 0},
            "scopeChain": [
                {"type": "block", "object": {"type": "object", "objectId": "scope-block"}},
                {"type": "local", "object": {"type": "object", "objectId": "scope-local"}},
            ],
            "this": {"type": "undefined"},
        }]}),
    );
    h.wait_stopped(0).await;
    let frame = h.session.stack().unwrap()[0].id;
    let scopes = h.session.scopes(frame).unwrap();

    // The console assigns to a variable.
    let session = h.session.clone();
    let evaluation =
        tokio::spawn(async move { session.evaluate(Some(frame), "total = 40", "repl").await });
    let request = h.inspector.expect("Debugger.evaluateOnCallFrame").await;
    assert_eq!(request["params"]["callFrameId"], "f0");
    assert_eq!(request["params"]["expression"], "total = 40");
    assert_eq!(request["params"]["includeCommandLineAPI"], true);
    assert!(request["params"].get("throwOnSideEffect").is_none());
    h.inspector.reply(
        &request,
        json!({"result": {"type": "number", "value": 40, "description": "40"}}),
    );
    assert_eq!(evaluation.await.unwrap().unwrap().result, "40");

    // Listing the outer scope afterwards: the runtime's snapshot is stale,
    // so the names are read again — except `i`, which the inner block
    // scope declares too and would be read from there.
    let session = h.session.clone();
    let reference = scopes[1].variables_ref;
    let listing = tokio::spawn(async move { session.variables(reference).await });
    let snapshot = h.inspector.expect("Runtime.getProperties").await;
    assert_eq!(snapshot["params"]["objectId"], "scope-local");
    h.inspector.reply(
        &snapshot,
        json!({"result": [
            {"name": "total", "value": {"type": "number", "value": 3, "description": "3"}},
            {"name": "i", "value": {"type": "number", "value": 7, "description": "7"}},
        ]}),
    );
    let inner = h.inspector.expect("Runtime.getProperties").await;
    assert_eq!(inner["params"]["objectId"], "scope-block");
    h.inspector.reply(&inner, json!({"result": [{"name": "i", "value": {"type": "number", "value": 1, "description": "1"}}]}));
    let read = h.inspector.expect("Debugger.evaluateOnCallFrame").await;
    let expression = read["params"]["expression"].as_str().unwrap();
    assert!(expression.contains("r[\"total\"]=total"), "{expression}");
    assert!(!expression.contains("r[\"i\"]"), "{expression}");
    h.inspector.reply(
        &read,
        json!({"result": {"type": "object", "objectId": "fresh"}}),
    );
    let fresh = h.inspector.expect("Runtime.getProperties").await;
    assert_eq!(fresh["params"]["objectId"], "fresh");
    h.inspector.reply(
        &fresh,
        json!({"result": [{"name": "total", "value": {"type": "number", "value": 40, "description": "40"}}]}),
    );
    let listing = listing.await.unwrap().unwrap();
    assert_eq!(
        listing
            .iter()
            .map(|v| (v.name.as_str(), v.value.as_str()))
            .collect::<Vec<_>>(),
        [("total", "40"), ("i", "7")]
    );

    // A hover is evaluated without side effects and marks nothing stale.
    let session = h.session.clone();
    let hover = tokio::spawn(async move { session.evaluate(None, "total", "hover").await });
    let request = h.inspector.expect("Runtime.evaluate").await;
    assert_eq!(request["params"]["throwOnSideEffect"], true);
    assert!(request["params"].get("replMode").is_none());
    h.inspector.reply(
        &request,
        json!({"result": {"type": "object", "subtype": "error", "description": "EvalError: Possible side-effect in debug-evaluate"},
            "exceptionDetails": {"text": "Uncaught"}}),
    );
    assert!(
        hover
            .await
            .unwrap()
            .unwrap_err()
            .message
            .contains("side-effect")
    );
    h.finish_v8().await;
}

#[tokio::test]
async fn stops_inside_the_runtimes_own_code_are_moved_on() {
    let dir = tempfile::tempdir().unwrap();
    let (path, url) = script(dir.path(), "app.js");
    let mut h = start(
        AdapterKind::Node,
        true,
        Arc::new(BreakpointStore::default()),
        None,
    );
    h.attach_v8(Vec::new()).await;
    h.inspector.event(
        "Debugger.scriptParsed",
        json!({"scriptId": "7", "url": url}),
    );
    h.inspector.event(
        "Debugger.scriptParsed",
        json!({"scriptId": "50", "url": "node:internal/console/constructor"}),
    );
    let user = |line| call_frame("u", "main", "7", line, json!([]));
    let internal = |name: &str| call_frame("i", name, "50", 400, json!([]));
    h.inspector.event(
        "Debugger.paused",
        json!({"reason": "Break on start", "callFrames": [user(0)]}),
    );
    let (next, _) = h.wait_stopped(0).await;

    // "Step into" on `console.log(…)`: the runtime stops in its own
    // JavaScript, which is followed inwards for a while…
    let session = h.session.clone();
    let stepping = tokio::spawn(async move { session.step(Step::Into).await });
    h.answer("Debugger.stepInto", json!({})).await;
    stepping.await.unwrap().unwrap();
    h.inspector.event("Debugger.resumed", json!({}));
    h.answer("Runtime.releaseObjectGroup", json!({})).await;
    for _ in 0..24 {
        h.inspector.event(
            "Debugger.paused",
            json!({"reason": "step", "callFrames": [internal("log"), user(3)]}),
        );
        h.answer("Debugger.stepInto", json!({})).await;
        h.inspector.event("Debugger.resumed", json!({}));
    }
    // …and then left by stepping out, back to the program.
    h.inspector.event(
        "Debugger.paused",
        json!({"reason": "step", "callFrames": [internal("formatWithOptions"), internal("log"), user(3)]}),
    );
    h.answer("Debugger.stepOut", json!({})).await;
    h.inspector.event("Debugger.resumed", json!({}));
    h.inspector.event(
        "Debugger.paused",
        json!({"reason": "step", "callFrames": [user(4)]}),
    );
    let (next, stopped) = h.wait_stopped(next).await;
    assert!(
        matches!(&stopped, DebugEvent::Stopped { reason, frame: Some(frame), .. }
            if reason == "step" && frame.path.as_deref() == Some(path.as_str()) && frame.line == 4),
        "{stopped:?}"
    );

    // Stepping over the last statement leaves the program: it just runs.
    let session = h.session.clone();
    let stepping = tokio::spawn(async move { session.step(Step::Over).await });
    h.answer("Debugger.stepOver", json!({})).await;
    stepping.await.unwrap().unwrap();
    h.inspector.event("Debugger.resumed", json!({}));
    h.answer("Runtime.releaseObjectGroup", json!({})).await;
    h.inspector.event(
        "Debugger.paused",
        json!({"reason": "step", "callFrames": [internal("processTimers")]}),
    );
    h.answer("Debugger.resume", json!({})).await;
    h.inspector.event("Debugger.resumed", json!({}));

    // A pause that lands in the runtime's code steps on to the program's.
    let session = h.session.clone();
    let pausing = tokio::spawn(async move { session.pause().await });
    h.answer("Debugger.pause", json!({})).await;
    pausing.await.unwrap().unwrap();
    h.inspector.event(
        "Debugger.paused",
        json!({"reason": "other", "callFrames": [internal("processTimers")]}),
    );
    h.answer("Debugger.stepInto", json!({})).await;
    h.inspector.event("Debugger.resumed", json!({}));
    h.inspector.event(
        "Debugger.paused",
        json!({"reason": "step", "callFrames": [user(9)]}),
    );
    let (next, stopped) = h.wait_stopped(next).await;
    assert!(
        matches!(&stopped, DebugEvent::Stopped { reason, .. } if reason == "pause"),
        "{stopped:?}"
    );

    // A pause inside the runtime's code *called by* the program is shown:
    // the program's frame is right there on the stack.
    let session = h.session.clone();
    let resume = tokio::spawn(async move { session.resume().await });
    h.answer("Debugger.resume", json!({})).await;
    resume.await.unwrap().unwrap();
    h.inspector.event("Debugger.resumed", json!({}));
    h.answer("Runtime.releaseObjectGroup", json!({})).await;
    let session = h.session.clone();
    let pausing = tokio::spawn(async move { session.pause().await });
    h.answer("Debugger.pause", json!({})).await;
    pausing.await.unwrap().unwrap();
    h.inspector.event(
        "Debugger.paused",
        json!({"reason": "other", "callFrames": [internal("readSync"), user(12)]}),
    );
    let (_, stopped) = h.wait_stopped(next).await;
    assert!(
        matches!(&stopped, DebugEvent::Stopped { reason, frame: Some(frame), .. } if reason == "pause" && frame.line == 12),
        "{stopped:?}"
    );
    let events = h.finish_v8().await;
    // The detours were invisible: four stops, and running in between.
    assert_eq!(
        events
            .iter()
            .filter(|e| matches!(e, DebugEvent::Stopped { .. }))
            .count(),
        4,
        "{events:#?}"
    );
}

#[tokio::test]
async fn asynchronous_callers_are_listed_below_the_stack() {
    let dir = tempfile::tempdir().unwrap();
    let (path, url) = script(dir.path(), "app.js");
    let mut h = start(
        AdapterKind::Node,
        true,
        Arc::new(BreakpointStore::default()),
        None,
    );
    h.attach_v8(Vec::new()).await;
    h.inspector.event(
        "Debugger.scriptParsed",
        json!({"scriptId": "7", "url": url}),
    );
    h.inspector.event(
        "Debugger.paused",
        json!({"reason": "Break on start",
            "callFrames": [call_frame("f0", "onTimeout", "7", 8, json!([]))],
            "asyncStackTrace": {"description": "setTimeout", "callFrames": [
                {"functionName": "schedule", "scriptId": "7", "url": url, "lineNumber": 20, "columnNumber": 2},
            ], "parent": {"description": "await", "callFrames": [
                {"functionName": "", "scriptId": "99", "url": "node:internal/main", "lineNumber": 1, "columnNumber": 0},
            ]}}}),
    );
    h.wait_stopped(0).await;
    let stack = h.session.stack().unwrap();
    assert_eq!(
        stack
            .iter()
            .map(|f| (f.name.as_str(), f.line, f.subtle))
            .collect::<Vec<_>>(),
        [
            ("onTimeout", 8, false),
            ("— setTimeout —", 0, true),
            ("schedule", 20, false),
            ("— await —", 0, true),
            ("(anonymous)", 1, true),
        ]
    );
    assert_eq!(stack[2].path.as_deref(), Some(path.as_str()));
    // Such a frame can be shown but not looked into.
    assert!(h.session.scopes(stack[2].id).unwrap().is_empty());
    let error = h
        .session
        .evaluate(Some(stack[2].id), "x", "watch")
        .await
        .unwrap_err();
    assert_eq!(error.kind, ErrorKind::Unsupported);
    h.finish_v8().await;
}

#[tokio::test]
async fn console_messages_are_forwarded_when_nothing_else_carries_them() {
    // A session without a process of Quark's has no standard streams to
    // read the program's output from: the inspector's copy is all there is.
    let mut h = start(
        AdapterKind::Node,
        false,
        Arc::new(BreakpointStore::default()),
        None,
    );
    h.attach_v8(Vec::new()).await;
    h.inspector.event(
        "Runtime.consoleAPICalled",
        json!({"type": "log", "args": [{"type": "string", "value": "total"}, {"type": "number", "value": 3, "description": "3"}]}),
    );
    h.inspector.event(
        "Runtime.consoleAPICalled",
        json!({"type": "error", "args": [{"type": "string", "value": "bad"}]}),
    );
    h.inspector.event(
        "Runtime.exceptionThrown",
        json!({"exceptionDetails": {"text": "Uncaught", "exception": {"type": "object", "subtype": "error",
            "description": "TypeError: boom\n    at x"}}}),
    );
    let recorder = h.recorder.clone();
    h.finish_v8().await;
    assert_eq!(recorder.output(ID, OutputCategory::Stdout), "total 3\n");
    assert_eq!(
        recorder.output(ID, OutputCategory::Stderr),
        "bad\nUncaught TypeError: boom\n"
    );
}

#[tokio::test]
async fn a_lost_connection_ends_the_session_with_an_error() {
    let mut h = start(
        AdapterKind::Node,
        false,
        Arc::new(BreakpointStore::default()),
        None,
    );
    h.attach_v8(Vec::new()).await;
    h.inspector.hang_up();
    let events = h.join().await;
    assert_eq!(
        errors(&events),
        ["The connection to the debugger of Node.js was lost."]
    );
}

#[tokio::test]
async fn a_runtime_that_refuses_the_debugger_is_reported() {
    let mut h = start(
        AdapterKind::Node,
        false,
        Arc::new(BreakpointStore::default()),
        None,
    );
    h.answer("Runtime.enable", json!({})).await;
    let enable = h.inspector.expect("Debugger.enable").await;
    h.inspector.fail(&enable, "Debugger agent is not available");
    assert!(h.inspector.hung_up().await);
    let events = h.join().await;
    assert_eq!(
        errors(&events),
        ["The debugger of Node.js could not be set up: Debugger agent is not available"]
    );
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, DebugEvent::Running { .. }))
    );
}

#[tokio::test]
async fn stopping_hangs_up_on_the_runtime() {
    let mut h = start(
        AdapterKind::Node,
        false,
        Arc::new(BreakpointStore::default()),
        None,
    );
    h.attach_v8(Vec::new()).await;
    // Requests that need a paused program are refused while it runs.
    assert_eq!(h.session.stack().unwrap_err().kind, ErrorKind::Unsupported);
    assert_eq!(
        h.session.resume().await.unwrap_err().kind,
        ErrorKind::Unsupported
    );
    assert_eq!(
        h.session.step(Step::Over).await.unwrap_err().kind,
        ErrorKind::Unsupported
    );
    assert_eq!(
        h.session.send_input("x").await.unwrap_err().kind,
        ErrorKind::Unsupported
    );
    h.core.request_end(EndReason::Stopped);
    assert!(h.inspector.hung_up().await);
    let events = h.join().await;
    assert!(errors(&events).is_empty());
}

// ----------------------------------------------------------------------
// WebKit (Bun)
// ----------------------------------------------------------------------

impl Harness {
    /// Play the runtime's part of attaching in WebKit's dialect.
    async fn attach_webkit(&mut self, breakpoints: Vec<Value>) -> Vec<Value> {
        self.answer("Inspector.enable", json!({})).await;
        self.answer("Runtime.enable", json!({})).await;
        self.answer("Console.enable", json!({})).await;
        self.answer("Debugger.enable", json!({})).await;
        self.answer("Debugger.setBreakpointsActive", json!({}))
            .await;
        self.answer("Debugger.setPauseOnExceptions", json!({}))
            .await;
        // A method this runtime does not know must not stop the attach.
        let unknown = self
            .inspector
            .expect("Debugger.setPauseOnDebuggerStatements")
            .await;
        self.inspector.fail(
            &unknown,
            "'Debugger.setPauseOnDebuggerStatements' was not found",
        );
        let mut requests = Vec::new();
        for reply in breakpoints {
            requests.push(self.answer("Debugger.setBreakpointByUrl", reply).await);
        }
        self.answer("Inspector.initialized", json!({})).await;
        self.recorder
            .wait_for(ID, 0, "Running", |e| {
                matches!(e, DebugEvent::Running { .. })
            })
            .await;
        requests
    }
}

#[tokio::test]
async fn webkit_attach_uses_its_own_methods_and_breakpoint_shape() {
    let dir = tempfile::tempdir().unwrap();
    let (path, _) = script(dir.path(), "app.ts");
    let store = Arc::new(BreakpointStore::default());
    store.set(
        &path,
        vec![SourceBreakpoint {
            condition: Some("n > 1".into()),
            ..at(2)
        }],
    );
    let mut h = start(AdapterKind::Bun, false, store, None);
    let requests = h
        .attach_webkit(vec![json!({"breakpointId": "bp-1", "locations": []})])
        .await;
    // The script is named by a pattern that accepts a URL as well as a
    // bare path, and the condition lives under `options`.
    let params = &requests[0]["params"];
    assert_eq!(params["lineNumber"], 2);
    assert_eq!(params["options"], json!({"condition": "n > 1"}));
    assert!(params.get("condition").is_none());
    assert!(params.get("url").is_none());
    let pattern = params["urlRegex"].as_str().unwrap();
    assert!(
        pattern.starts_with("^(?:") && pattern.ends_with(")$"),
        "{pattern}"
    );
    // Letter by letter in both cases on Windows, whose file system does
    // not tell them apart.
    let scheme = if cfg!(windows) {
        "[fF][iI][lL][eE]:"
    } else {
        "file:"
    };
    assert!(pattern.contains(scheme), "{pattern}");

    // Bun reports the script by its bare path, which the pattern covers:
    // the breakpoint stays as it is and binds.
    h.inspector.event(
        "Debugger.scriptParsed",
        json!({"scriptId": "3", "url": path}),
    );
    h.inspector.event(
        "Debugger.breakpointResolved",
        json!({"breakpointId": "bp-1", "location": {"scriptId": "3", "lineNumber": 2, "columnNumber": 0}}),
    );

    // The first pause is the entry, whatever the runtime calls it.
    h.inspector.event(
        "Debugger.paused",
        json!({"reason": "Breakpoint", "data": {"breakpointId": "internal-entry"}, "callFrames": []}),
    );
    h.answer("Debugger.resume", json!({})).await;
    h.inspector.event("Debugger.resumed", json!({}));

    // A stop on the user's breakpoint names it in `data`.
    h.inspector.event(
        "Debugger.paused",
        json!({"reason": "Breakpoint", "data": {"breakpointId": "bp-1"}, "callFrames": [{
            "callFrameId": "cf-0", "functionName": "work",
            "location": {"scriptId": "3", "lineNumber": 2, "columnNumber": 4},
            "scopeChain": [
                {"type": "closure", "name": "work", "object": {"type": "object", "objectId": "s0"}},
                {"type": "closure", "name": "outer", "object": {"type": "object", "objectId": "s1"}},
                {"type": "globalLexicalEnvironment", "object": {"type": "object", "objectId": "s2"}},
                {"type": "global", "object": {"type": "object", "objectId": "s3"}},
            ],
            "this": {"type": "undefined"},
        }]}),
    );
    let (_, stopped) = h.wait_stopped(0).await;
    assert!(
        matches!(&stopped, DebugEvent::Stopped { reason, frame: Some(frame), .. }
            if reason == "breakpoint" && frame.path.as_deref() == Some(path.as_str()) && frame.line == 2),
        "{stopped:?}"
    );
    let frame = h.session.stack().unwrap()[0].id;
    let scopes = h.session.scopes(frame).unwrap();
    assert_eq!(
        scopes
            .iter()
            .map(|s| (s.name.as_str(), s.expensive))
            .collect::<Vec<_>>(),
        [
            ("Local", false),
            ("Closure (outer)", false),
            ("Script", false),
            ("Global", true)
        ]
    );

    // Properties come under another key, and only one listing is asked for.
    let session = h.session.clone();
    let reference = scopes[0].variables_ref;
    let locals = tokio::spawn(async move { session.variables(reference).await });
    let request = h.inspector.expect("Runtime.getProperties").await;
    assert_eq!(
        request["params"],
        json!({"objectId": "s0", "ownProperties": true, "generatePreview": true})
    );
    h.inspector.reply(
        &request,
        json!({"properties": [{"name": "n", "value": {"type": "number", "value": 2, "description": "2"}}]}),
    );
    let locals = locals.await.unwrap().unwrap();
    assert_eq!(
        (locals[0].name.as_str(), locals[0].value.as_str()),
        ("n", "2")
    );

    // A failed evaluation is flagged, not described.
    let session = h.session.clone();
    let evaluation =
        tokio::spawn(async move { session.evaluate(Some(frame), "missing.x", "watch").await });
    let request = h.inspector.expect("Debugger.evaluateOnCallFrame").await;
    assert_eq!(
        request["params"]["doNotPauseOnExceptionsAndMuteConsole"],
        true
    );
    assert!(request["params"].get("silent").is_none());
    h.inspector.reply(
        &request,
        json!({"result": {"type": "object", "subtype": "error", "className": "ReferenceError",
            "description": "ReferenceError: Can't find variable: missing"}, "wasThrown": true}),
    );
    assert_eq!(
        evaluation.await.unwrap().unwrap_err().message,
        "ReferenceError: Can't find variable: missing"
    );

    // The program ends when the runtime hangs up; without a process of
    // Quark's to wait for, that reads as a lost connection.
    h.inspector.hang_up();
    let events = h.join().await;
    let reported: Vec<bool> = events
        .iter()
        .filter_map(|event| match event {
            DebugEvent::Breakpoints { breakpoints, .. } => Some(breakpoints[0].verified),
            _ => None,
        })
        .collect();
    assert_eq!(reported, [false, true]);
}

#[tokio::test]
async fn webkit_console_messages_and_stepping_are_understood() {
    let dir = tempfile::tempdir().unwrap();
    let (_, _) = script(dir.path(), "app.ts");
    let mut h = start(
        AdapterKind::Bun,
        true,
        Arc::new(BreakpointStore::default()),
        None,
    );
    h.attach_webkit(Vec::new()).await;
    h.inspector.event(
        "Console.messageAdded",
        json!({"message": {"source": "console-api", "level": "log", "text": "hi",
            "parameters": [{"type": "string", "value": "hi"}, {"type": "number", "value": 1, "description": "1"}]}}),
    );
    // With stop on entry the first pause is reported as the entry.
    h.inspector.event(
        "Debugger.paused",
        json!({"reason": "PauseOnNextStatement", "callFrames": []}),
    );
    let (next, stopped) = h.wait_stopped(0).await;
    assert!(
        matches!(&stopped, DebugEvent::Stopped { reason, .. } if reason == "entry"),
        "{stopped:?}"
    );

    // A step reports no reason of its own in this dialect; Quark knows it
    // asked for one. Nothing is "moved on" here: that is V8-specific.
    let session = h.session.clone();
    let stepping = tokio::spawn(async move { session.step(Step::Over).await });
    h.answer("Debugger.stepOver", json!({})).await;
    stepping.await.unwrap().unwrap();
    h.inspector.event("Debugger.resumed", json!({}));
    h.answer("Runtime.releaseObjectGroup", json!({})).await;
    h.inspector.event(
        "Debugger.paused",
        json!({"reason": "other", "callFrames": []}),
    );
    let (next, stopped) = h.wait_stopped(next).await;
    assert!(
        matches!(&stopped, DebugEvent::Stopped { reason, .. } if reason == "step"),
        "{stopped:?}"
    );

    // An exception carries the thrown value as the pause's data.
    let session = h.session.clone();
    let resume = tokio::spawn(async move { session.resume().await });
    h.answer("Debugger.resume", json!({})).await;
    resume.await.unwrap().unwrap();
    h.inspector.event("Debugger.resumed", json!({}));
    h.answer("Runtime.releaseObjectGroup", json!({})).await;
    h.inspector.event(
        "Debugger.paused",
        json!({"reason": "exception", "data": {"type": "object", "subtype": "error", "className": "TypeError",
            "description": "TypeError: undefined is not a function"}, "callFrames": []}),
    );
    let (_, stopped) = h.wait_stopped(next).await;
    assert!(
        matches!(&stopped, DebugEvent::Stopped { reason, description: Some(text), .. }
            if reason == "exception" && text == "TypeError: undefined is not a function"),
        "{stopped:?}"
    );
    let recorder = h.recorder.clone();
    h.core.request_end(EndReason::Stopped);
    h.join().await;
    assert_eq!(recorder.output(ID, OutputCategory::Stdout), "hi 1\n");
}

// ----------------------------------------------------------------------
// Pieces
// ----------------------------------------------------------------------

#[test]
fn scripts_are_located_by_url_or_by_pattern() {
    let path = if cfg!(windows) {
        Path::new(r"C:\work\my app\main.ts")
    } else {
        Path::new("/work/my app/main.ts")
    };
    let v8 = locator_for(path, Dialect::V8);
    if cfg!(windows) {
        assert!(matches!(&v8, Locator::Regex(pattern) if pattern.contains("[mM][aA][iI][nN]")));
    } else {
        assert_eq!(v8, Locator::Url("file:///work/my%20app/main.ts".into()));
    }
    // What Windows gets, whatever this test runs on: the URL, and the bare
    // path under which Node reports a TypeScript file, in either case.
    assert_eq!(
        either_spelling("file:///C:/w/a.ts", r"C:\w\a.ts", true),
        r"^(?:[fF][iI][lL][eE]:\/\/\/[cC]:\/[wW]\/[aA]\.[tT][sS]|[cC]:\\[wW]\\[aA]\.[tT][sS])$"
    );
    // A name that ends in a dollar sign keeps it.
    assert_eq!(either_spelling("a$", "b$", true), r"^(?:[aA]\$|[bB]\$)$");
    let Locator::Regex(pattern) = locator_for(path, Dialect::WebKit) else {
        panic!("WebKit runtimes are matched by pattern");
    };
    if cfg!(not(windows)) {
        assert_eq!(
            pattern,
            r"^(?:file:\/\/\/work\/my%20app\/main\.ts|\/work\/my app\/main\.ts)$"
        );
    }

    assert_eq!(
        breakpoint_params(&Locator::Url("file:///a.js".into()), 4, None, Dialect::V8),
        json!({"lineNumber": 4, "columnNumber": 0, "url": "file:///a.js"})
    );
    assert_eq!(
        breakpoint_params(
            &Locator::Regex("^x$".into()),
            0,
            Some("a > 1".into()),
            Dialect::V8
        ),
        json!({"lineNumber": 0, "columnNumber": 0, "urlRegex": "^x$", "condition": "a > 1"})
    );
    assert_eq!(
        breakpoint_params(
            &Locator::Url("/a.ts".into()),
            1,
            Some("a".into()),
            Dialect::WebKit
        ),
        json!({"lineNumber": 1, "columnNumber": 0, "url": "/a.ts", "options": {"condition": "a"}})
    );
}

#[test]
fn script_urls_are_files_or_not() {
    if cfg!(unix) {
        assert_eq!(script_path("file:///w/a%20b.js"), Some("/w/a b.js".into()));
        assert_eq!(script_path("/w/app.ts"), Some("/w/app.ts".into()));
    }
    for url in [
        "",
        "node:internal/timers",
        "internal:bun",
        "https://x/y.js",
        "relative/app.js",
        "evalmachine.<anonymous>",
    ] {
        assert_eq!(script_path(url), None, "{url}");
    }
}

#[cfg(unix)]
#[tokio::test]
async fn the_inspector_address_is_read_from_what_the_runtime_prints() {
    let recorder = Recorder::new();
    let core = SessionCore::new(ID, "Test", "node", recorder.clone(), None);
    let run = |script: &str| RuntimeCommand {
        program: "sh".into(),
        args: vec!["-c".into(), script.into()],
        cwd: None,
        env: Default::default(),
        expected_url: None,
    };
    // Node's banner on standard error, then the program's own output.
    let process = RuntimeProcess::spawn(
        &run("echo 'Debugger listening on ws://127.0.0.1:9229/abc-def' >&2; echo 'For help, see: https://nodejs.org/en/docs/inspector' >&2; echo ready; echo 'warning: x' >&2; sleep 300"),
        &core,
        AdapterKind::Node,
        Duration::from_millis(300),
    )
    .unwrap();
    let url = process
        .inspector_url(AdapterKind::Node, None, Duration::from_secs(10))
        .await
        .unwrap();
    assert_eq!(url, "ws://127.0.0.1:9229/abc-def");
    process.abort(&core, Duration::from_secs(2)).await;
    assert_eq!(recorder.output(ID, OutputCategory::Stdout), "ready\n");
    // The banner is not the program's output; its own warning is.
    assert_eq!(recorder.output(ID, OutputCategory::Stderr), "warning: x\n");
    assert_eq!(
        recorder.events(ID).last(),
        Some(&DebugEvent::Exited { code: None })
    );

    // A runtime that dies first is reported with what it said.
    let process = RuntimeProcess::spawn(
        &run("echo 'bad option: --inspect-brk' >&2; exit 9"),
        &core,
        AdapterKind::Node,
        Duration::from_millis(300),
    )
    .unwrap();
    let error = process
        .inspector_url(AdapterKind::Node, None, Duration::from_secs(10))
        .await
        .unwrap_err();
    assert_eq!(
        error,
        "Node.js exited before its debugger was ready:\nbad option: --inspect-brk"
    );

    // One that says nothing is given up on, unless Quark chose its address.
    let process = RuntimeProcess::spawn(
        &run("sleep 300"),
        &core,
        AdapterKind::Bun,
        Duration::from_millis(300),
    )
    .unwrap();
    let error = process
        .inspector_url(AdapterKind::Bun, None, Duration::from_millis(100))
        .await
        .unwrap_err();
    assert_eq!(error, "Bun did not announce its debugger within 100 ms.");
    let chosen = process
        .inspector_url(
            AdapterKind::Bun,
            Some("ws://127.0.0.1:1/token"),
            Duration::from_millis(200),
        )
        .await
        .unwrap();
    assert_eq!(chosen, "ws://127.0.0.1:1/token");
    assert_eq!(process.kill().await, None);
}
