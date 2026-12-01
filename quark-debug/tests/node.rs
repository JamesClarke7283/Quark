// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! End-to-end tests of the inspector bridge against a real Node.js.
//!
//! Every test skips itself with a message when Node.js is not installed.

mod common;

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::Arc,
};

use common::*;
use quark_debug::DebugService;
use quark_protocol::{
    ErrorKind,
    debug::{DebugEvent, DebugSpec, OutputCategory, SessionState, SourceBreakpoint},
};

const SCRIPT: &str = r#"const config = { name: 'quark', nested: { depth: 2 } }; // marker: first statement

function add(a, b) {
  const sum = a + b; // marker: in add
  return sum; // marker: return sum
}

function makeCounter(start) {
  let count = start;
  return function increment(step) {
    count += step; // marker: in closure
    return count;
  };
}

class Point {
  #secret = 'hidden';
  constructor(x, y) {
    this.x = x;
    this.y = y;
  }
  get length() {
    return Math.hypot(this.x, this.y);
  }
}

function risky() {
  try {
    throw new Error('caught boom');
  } catch (err) {
    return err.message;
  }
}

const items = [1, 'two', { three: 3 }];
const point = new Point(3, 4);
const counter = makeCounter(10);
let total = 0;
for (let i = 0; i < 3; i++) {
  total = add(total, i); // marker: call add
  console.log('total', total); // marker: print total
}
counter(5);
console.log(risky(), config.name, items.length, point.length);
const mode = process.argv[2];
if (mode === 'read') {
  process.stdin.once('data', (data) => {
    console.log('read: ' + String(data).trim());
    process.stdin.destroy();
  });
}
if (mode === 'cat') {
  let seen = '';
  process.stdin.on('data', (data) => {
    seen += String(data);
  });
  process.stdin.on('end', () => {
    console.log('end of input after ' + JSON.stringify(seen));
  });
}
if (mode === 'sleep') {
  console.log('sleeping');
  setInterval(() => {
    total += 1;
  }, 10);
}
if (mode === 'throw') {
  throw new TypeError('uncaught boom'); // marker: throws here
}
if (mode === 'exit3') {
  console.error('leaving with 3');
  process.exit(3);
}
if (mode === 'big') {
  const big = new Array(1000).fill(7);
  debugger; // marker: debugger statement
  console.log(big.length);
}
if (mode === 'later') {
  setTimeout(() => {
    console.log(require('./later.js').double(21));
  }, 30);
}
"#;

const LATER: &str = r#"exports.double = function double(n) {
  const twice = n * 2; // marker: in double
  return twice;
};
"#;

/// A directory with the script the tests debug.
struct Fixture {
    _dir: tempfile::TempDir,
    root: PathBuf,
    script: PathBuf,
}

fn fixture() -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let root = real(dir.path());
    let script = root.join("app.js");
    std::fs::write(&script, SCRIPT).unwrap();
    std::fs::write(root.join("later.js"), LATER).unwrap();
    Fixture {
        _dir: dir,
        root,
        script,
    }
}

fn line(marker: &str) -> u32 {
    line_of(SCRIPT, marker)
}

/// The service under test, or `None` (with a message) without Node.js.
fn service() -> Option<(Arc<DebugService>, Arc<Recorder>)> {
    if quark_proc::find("node").is_none() {
        eprintln!("skipping: Node.js is not installed");
        return None;
    }
    let recorder = Recorder::new();
    let service = DebugService::new(recorder.clone(), tokio::runtime::Handle::current());
    Some((service, recorder))
}

fn spec(script: &Path, args: &[&str]) -> DebugSpec {
    DebugSpec {
        name: "Script".into(),
        adapter: "node".into(),
        program: script.to_string_lossy().into_owned(),
        args: args.iter().map(|arg| arg.to_string()).collect(),
        cwd: None,
        env: BTreeMap::new(),
        stop_on_entry: false,
        pre_command: None,
        cargo_artifact: false,
        tests: false,
    }
}

fn text(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn breakpoints_stepping_variables_and_output() {
    let Some((service, recorder)) = service() else {
        return;
    };
    let fixture = fixture();
    let script = text(&fixture.script);
    service
        .set_breakpoints(&script, vec![breakpoint(line("in add"))])
        .await
        .unwrap();
    let mut spec = spec(&fixture.script, &[]);
    // An empty adapter picks the runtime by the file's extension.
    spec.adapter = String::new();
    let info = service
        .start(spec, Some(fixture.root.clone()), None)
        .await
        .unwrap();
    assert!(info.adapter == "node" || info.adapter == "bun", "{info:?}");
    if info.adapter != "node" {
        eprintln!("skipping: Bun is preferred on this machine");
        service.stop(info.id).await.unwrap();
        return;
    }
    assert_eq!(info.state, SessionState::Starting);
    let id = info.id;

    let (next, stop) = recorder.wait_stopped(id, 0).await;
    assert_eq!(stop.reason, "breakpoint");
    assert_eq!(stop.thread, Some(1));
    assert_eq!(stop.line_in(&fixture.script), line("in add"));

    // The breakpoint, set before the script existed for the runtime, was
    // bound when it loaded.
    let reported = recorder
        .breakpoints(id, &script)
        .expect("breakpoint statuses");
    assert_eq!(reported.len(), 1);
    assert!(reported[0].verified, "{reported:?}");
    assert_eq!(reported[0].line, line("in add"));

    // One thread; a stack whose own frames have paths and whose runtime
    // internals are dimmed.
    let threads = service.threads(id).await.unwrap();
    assert_eq!(threads.len(), 1);
    assert_eq!(
        (threads[0].id, threads[0].name.as_str()),
        (1, "Main thread")
    );
    let stack = service.stack(id, 1).await.unwrap();
    assert_eq!(stack[0].name, "add");
    assert_eq!(stack[0].path.as_deref(), Some(script.as_str()));
    assert_eq!(stack[0].line, line("in add"));
    assert!(!stack[0].subtle);
    assert_eq!(stack[1].name, "(anonymous)");
    assert_eq!(stack[1].line, line("call add"));
    let internal = stack
        .iter()
        .find(|frame| frame.path.is_none())
        .expect("runtime frames");
    assert!(internal.subtle);

    // Arguments of `add`; `sum` is declared but has no value yet.
    let scopes = service.scopes(id, stack[0].id).await.unwrap();
    assert_eq!(scopes[0].name, "Local");
    assert!(!scopes[0].expensive);
    let global = scopes.last().unwrap();
    assert_eq!(global.name, "Global");
    assert!(global.expensive);
    let arguments = service
        .variables(id, scopes[0].variables_ref)
        .await
        .unwrap();
    assert_eq!(variable(&arguments, "a").value, "0");
    assert_eq!(
        variable(&arguments, "a").type_name.as_deref(),
        Some("number")
    );
    assert_eq!(
        variable(&arguments, "a").evaluate_name.as_deref(),
        Some("a")
    );
    assert_eq!(variable(&arguments, "b").value, "0");
    // Declared further down and not initialised yet, which the runtime says
    // from Node 22 on; Node 20 reports such a binding as `undefined`.
    let sum = &variable(&arguments, "sum").value;
    assert!(sum == "<value unavailable>" || sum == "undefined", "{sum}");

    // The module's variables: an object, an array, a class instance, a
    // closure.
    let module = locals(&service, id, stack[1].id).await;
    assert_eq!(variable(&module, "total").value, "0");
    let config = variable(&module, "config");
    assert_eq!(config.value, "{name: \"quark\", nested: {…}}");
    assert_eq!(config.type_name.as_deref(), Some("Object"));
    let fields = service.variables(id, config.variables_ref).await.unwrap();
    assert_eq!(variable(&fields, "name").value, "\"quark\"");
    assert_eq!(variable(&fields, "name").variables_ref, 0);
    assert_eq!(
        variable(&fields, "name").evaluate_name.as_deref(),
        Some("config.name")
    );
    let nested = variable(&fields, "nested");
    assert_eq!(nested.value, "{depth: 2}");
    let inner = service.variables(id, nested.variables_ref).await.unwrap();
    assert_eq!(variable(&inner, "depth").value, "2");
    assert_eq!(
        variable(&inner, "depth").evaluate_name.as_deref(),
        Some("config.nested.depth")
    );
    assert!(fields.iter().any(|field| field.name == "[[Prototype]]"));

    let items = variable(&module, "items");
    assert_eq!(items.value, "(3) [1, \"two\", {…}]");
    assert_eq!(items.type_name.as_deref(), Some("Array"));
    let elements = service.variables(id, items.variables_ref).await.unwrap();
    assert_eq!(variable(&elements, "0").value, "1");
    assert_eq!(variable(&elements, "1").value, "\"two\"");
    assert_eq!(variable(&elements, "2").value, "{three: 3}");
    assert_eq!(
        variable(&elements, "2").evaluate_name.as_deref(),
        Some("items[2]")
    );
    assert_eq!(variable(&elements, "length").value, "3");

    let point = variable(&module, "point");
    assert_eq!(point.value, "Point {#secret: \"hidden\", x: 3, y: 4}");
    assert_eq!(point.type_name.as_deref(), Some("Point"));
    let members = service.variables(id, point.variables_ref).await.unwrap();
    assert_eq!(variable(&members, "x").value, "3");
    assert_eq!(variable(&members, "#secret").value, "\"hidden\"");
    // The getter is not run until asked for.
    let length = variable(&members, "length");
    assert_eq!(length.value, "(…)");
    assert_ne!(length.variables_ref, 0);
    let computed = service.variables(id, length.variables_ref).await.unwrap();
    assert_eq!(computed.len(), 1);
    assert_eq!(computed[0].value, "5");

    assert_eq!(variable(&module, "counter").value, "ƒ increment(step)");
    assert_eq!(variable(&module, "add").value, "ƒ add(a, b)");
    assert_eq!(variable(&module, "Point").value, "class Point");

    // Expressions.
    let sum = service
        .evaluate(id, Some(stack[0].id), "a + b", "watch")
        .await
        .unwrap();
    assert_eq!(
        (sum.result.as_str(), sum.type_name.as_deref()),
        ("0", Some("number"))
    );
    let object = service
        .evaluate(id, Some(stack[1].id), "config.nested", "hover")
        .await
        .unwrap();
    assert_eq!(object.result, "{depth: 2}");
    assert_ne!(object.variables_ref, 0);
    let inner = service.variables(id, object.variables_ref).await.unwrap();
    assert_eq!(variable(&inner, "depth").value, "2");
    let missing = service
        .evaluate(id, Some(stack[0].id), "nosuch.field", "watch")
        .await
        .unwrap_err();
    assert_eq!(missing.message, "ReferenceError: nosuch is not defined");
    // A hover never changes the program.
    let refused = service
        .evaluate(id, Some(stack[1].id), "total = 99", "hover")
        .await
        .unwrap_err();
    assert!(refused.message.contains("side-effect"), "{refused:?}");
    // Without a frame the expression runs in the global scope.
    let global = service
        .evaluate(id, None, "typeof process.version", "watch")
        .await
        .unwrap();
    assert_eq!(global.result, "\"string\"");

    // Step over: `sum` gets its value.
    service.step_over(id, 1).await.unwrap();
    let (next, stop) = recorder.wait_stopped(id, next).await;
    assert_eq!(stop.reason, "step");
    assert_eq!(stop.line_in(&fixture.script), line("return sum"));
    let stack = service.stack(id, 1).await.unwrap();
    let after = locals(&service, id, stack[0].id).await;
    assert_eq!(variable(&after, "sum").value, "0");
    // Handles from before the step are void.
    let stale = service
        .variables(id, config.variables_ref)
        .await
        .unwrap_err();
    assert_eq!(stale.kind, ErrorKind::NotFound);

    // Step out: back in the caller, where the call returns to (V8 stops
    // either on the rest of the calling statement or on the next one).
    service.step_out(id, 1).await.unwrap();
    let (mut next, stop) = recorder.wait_stopped(id, next).await;
    let landed = stop.line_in(&fixture.script);
    assert!(
        landed == line("call add") || landed == line("print total"),
        "{stop:?}"
    );
    assert_eq!(service.stack(id, 1).await.unwrap()[0].name, "(anonymous)");

    // Step over `console.log`: its output arrives while we are stopped,
    // and stepping does not wander into the runtime's own code.
    let mut steps = 0;
    while !recorder
        .output(id, OutputCategory::Stdout)
        .contains("total 0\n")
    {
        service.step_over(id, 1).await.unwrap();
        let (after, stop) = recorder.wait_stopped(id, next).await;
        next = after;
        stop.line_in(&fixture.script);
        steps += 1;
        assert!(steps < 6, "never got past console.log");
    }
    assert_eq!(recorder.output(id, OutputCategory::Stdout), "total 0\n");

    // Step into `add` on the next round.
    let mut steps = 0;
    loop {
        let stack = service.stack(id, 1).await.unwrap();
        if stack[0].line == line("call add") && stack[0].name == "(anonymous)" {
            break;
        }
        service.step_over(id, 1).await.unwrap();
        (next, _) = recorder.wait_stopped(id, next).await;
        steps += 1;
        assert!(steps < 8, "never reached the call again: {stack:#?}");
    }
    service.step_into(id, 1).await.unwrap();
    let (next, stop) = recorder.wait_stopped(id, next).await;
    assert_eq!(stop.line_in(&fixture.script), line("in add"));
    let stack = service.stack(id, 1).await.unwrap();
    assert_eq!(stack[0].name, "add");
    let arguments = locals(&service, id, stack[0].id).await;
    assert_eq!(variable(&arguments, "b").value, "1");

    // The console changes the program: `a` becomes 40, so the sum is 41.
    let assigned = service
        .evaluate(id, Some(stack[0].id), "a = 40", "repl")
        .await
        .unwrap();
    assert_eq!(assigned.result, "40");
    let arguments = locals(&service, id, stack[0].id).await;
    assert_eq!(variable(&arguments, "a").value, "40");

    // Clear the breakpoint and run to the end.
    assert!(
        service
            .set_breakpoints(&script, Vec::new())
            .await
            .unwrap()
            .is_empty()
    );
    service.resume(id, None).await.unwrap();
    recorder
        .wait_for(id, next, "Running after continue", |e| {
            matches!(e, DebugEvent::Running { .. })
        })
        .await;
    let events = recorder.wait_ended(id).await;
    assert_well_formed(&events);
    assert_eq!(
        events[events.len() - 2],
        DebugEvent::Exited { code: Some(0) }
    );
    // Each line once: the console calls are not reported a second time by
    // the inspector, and the caught error stopped nothing.
    assert_eq!(
        recorder.output(id, OutputCategory::Stdout),
        "total 0\ntotal 41\ntotal 43\ncaught boom quark 3 5\n"
    );
    // The runtime's notices about its inspector are not the program's.
    assert_eq!(recorder.output(id, OutputCategory::Stderr), "");
    assert!(recorder.errors(id).is_empty(), "{:?}", recorder.errors(id));
    assert!(service.sessions().is_empty());
    assert_eq!(
        service.stack(id, 1).await.unwrap_err().kind,
        ErrorKind::NotFound
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stepping_never_strands_the_user_in_the_runtimes_own_code() {
    let Some((service, recorder)) = service() else {
        return;
    };
    let fixture = fixture();
    let script = text(&fixture.script);
    service
        .set_breakpoints(&script, vec![breakpoint(line("print total"))])
        .await
        .unwrap();
    let id = service
        .start(spec(&fixture.script, &[]), Some(fixture.root.clone()), None)
        .await
        .unwrap()
        .id;
    let (next, stop) = recorder.wait_stopped(id, 0).await;
    assert_eq!(stop.line_in(&fixture.script), line("print total"));
    service.set_breakpoints(&script, Vec::new()).await.unwrap();

    // Stepping *into* `console.log` goes through Node's implementation of
    // it, which is JavaScript without a file; the user ends up on the next
    // line of the program instead, with the output printed.
    service.step_into(id, 1).await.unwrap();
    let (next, stop) = recorder.wait_stopped(id, next).await;
    assert_eq!(stop.reason, "step");
    let landed = stop.line_in(&fixture.script);
    assert_ne!(landed, line("print total"), "{stop:?}");
    assert_eq!(recorder.output(id, OutputCategory::Stdout), "total 0\n");
    let stack = service.stack(id, 1).await.unwrap();
    assert!(stack[0].path.is_some() && !stack[0].subtle, "{stack:#?}");

    // Stepping over the last statement of the program leaves nothing of
    // the program on the stack: it simply runs to its end.
    let _ = next;
    let mut from = next;
    let mut ended = false;
    for _ in 0..40 {
        if service.step_over(id, 1).await.is_err() {
            ended = true;
            break;
        }
        let events = recorder.events(id);
        let deadline = std::time::Instant::now() + PATIENCE;
        // Either the program stops again in its own code, or it is over.
        loop {
            let events = recorder.events(id);
            if events.iter().any(|e| matches!(e, DebugEvent::Ended)) {
                ended = true;
                break;
            }
            if let Some(index) = events
                .iter()
                .enumerate()
                .skip(from)
                .find(|(_, e)| matches!(e, DebugEvent::Stopped { .. }))
                .map(|(index, _)| index)
            {
                let DebugEvent::Stopped { frame, .. } = &events[index] else {
                    unreachable!()
                };
                let frame = frame.as_ref().expect("a frame of the program");
                assert_eq!(frame.path.as_deref(), Some(script.as_str()));
                from = index + 1;
                break;
            }
            assert!(std::time::Instant::now() < deadline, "{events:#?}");
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        let _ = events;
        if ended {
            break;
        }
    }
    assert!(
        ended,
        "the program never finished: {:#?}",
        recorder.events(id)
    );
    let events = recorder.wait_ended(id).await;
    assert_well_formed(&events);
    assert!(events.contains(&DebugEvent::Exited { code: Some(0) }));
    assert_eq!(
        recorder.output(id, OutputCategory::Stdout),
        "total 0\ntotal 1\ntotal 3\ncaught boom quark 3 5\n"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_on_entry_stops_before_the_first_statement() {
    let Some((service, recorder)) = service() else {
        return;
    };
    let fixture = fixture();
    let mut spec = spec(&fixture.script, &[]);
    spec.stop_on_entry = true;
    let id = service
        .start(spec, Some(fixture.root.clone()), None)
        .await
        .unwrap()
        .id;
    let (_, stop) = recorder.wait_stopped(id, 0).await;
    assert_eq!(stop.reason, "entry");
    assert_eq!(stop.line_in(&fixture.script), line("first statement"));
    assert_eq!(recorder.output(id, OutputCategory::Stdout), "");
    let events = recorder.events(id);
    let running = events
        .iter()
        .position(|e| matches!(e, DebugEvent::Running { .. }))
        .unwrap();
    let stopped = events
        .iter()
        .position(|e| matches!(e, DebugEvent::Stopped { .. }))
        .unwrap();
    assert!(running < stopped, "{events:#?}");

    service.resume(id, None).await.unwrap();
    let events = recorder.wait_ended(id).await;
    assert_well_formed(&events);
    assert!(events.contains(&DebugEvent::Exited { code: Some(0) }));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_breakpoint_on_the_first_line_is_not_swallowed_with_the_entry_pause() {
    let Some((service, recorder)) = service() else {
        return;
    };
    let fixture = fixture();
    let script = text(&fixture.script);
    service
        .set_breakpoints(&script, vec![breakpoint(line("first statement"))])
        .await
        .unwrap();
    // Not stopping on entry: the runtime's own pause before the first
    // statement must be skipped, the user's breakpoint on that line not.
    let id = service
        .start(spec(&fixture.script, &[]), Some(fixture.root.clone()), None)
        .await
        .unwrap()
        .id;
    let (_, stop) = recorder.wait_stopped(id, 0).await;
    assert_eq!(stop.reason, "breakpoint");
    assert_eq!(stop.line_in(&fixture.script), line("first statement"));
    assert_eq!(recorder.output(id, OutputCategory::Stdout), "");
    service.set_breakpoints(&script, Vec::new()).await.unwrap();
    service.resume(id, None).await.unwrap();
    let events = recorder.wait_ended(id).await;
    assert_well_formed(&events);
    // Exactly one stop: nothing else interrupted the run.
    assert_eq!(
        events
            .iter()
            .filter(|e| matches!(e, DebugEvent::Stopped { .. }))
            .count(),
        1
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn conditions_log_points_and_hit_counts_work() {
    let Some((service, recorder)) = service() else {
        return;
    };
    let fixture = fixture();
    let script = text(&fixture.script);
    let statuses = service
        .set_breakpoints(
            &script,
            vec![
                // Prints and never stops.
                SourceBreakpoint {
                    log_message: Some("adding {a} and {b}".into()),
                    ..breakpoint(line("in add"))
                },
                // Stops on the third round only.
                SourceBreakpoint {
                    condition: Some("total === 3".into()),
                    ..breakpoint(line("print total"))
                },
                // Never: the counter is called once.
                SourceBreakpoint {
                    hit_condition: Some("2".into()),
                    ..breakpoint(line("in closure"))
                },
                // A hit count that makes no sense is refused with a reason.
                SourceBreakpoint {
                    hit_condition: Some("sometimes".into()),
                    ..breakpoint(line("return sum"))
                },
                // Disabled breakpoints do nothing.
                SourceBreakpoint {
                    enabled: false,
                    ..breakpoint(line("call add"))
                },
            ],
        )
        .await
        .unwrap();
    assert_eq!(statuses.len(), 5);
    let id = service
        .start(spec(&fixture.script, &[]), Some(fixture.root.clone()), None)
        .await
        .unwrap()
        .id;
    let (_, stop) = recorder.wait_stopped(id, 0).await;
    assert_eq!(stop.reason, "breakpoint");
    assert_eq!(stop.line_in(&fixture.script), line("print total"));
    let stack = service.stack(id, 1).await.unwrap();
    assert_eq!(
        variable(&locals(&service, id, stack[0].id).await, "total").value,
        "3"
    );
    assert_eq!(
        recorder.output(id, OutputCategory::Stdout),
        "adding 0 and 0\ntotal 0\nadding 0 and 1\ntotal 1\nadding 1 and 2\n"
    );
    let reported = recorder.breakpoints(id, &script).unwrap();
    assert_eq!(reported.len(), 5);
    assert!(
        reported[0].verified && reported[1].verified && reported[2].verified,
        "{reported:?}"
    );
    assert!(!reported[3].verified);
    assert!(
        reported[3]
            .message
            .as_deref()
            .unwrap()
            .contains("not understood"),
        "{reported:?}"
    );
    assert!(!reported[4].verified);

    service.resume(id, None).await.unwrap();
    let events = recorder.wait_ended(id).await;
    assert_well_formed(&events);
    assert_eq!(
        events
            .iter()
            .filter(|e| matches!(e, DebugEvent::Stopped { .. }))
            .count(),
        1
    );
    assert!(events.contains(&DebugEvent::Exited { code: Some(0) }));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_hit_count_skips_the_first_hits() {
    let Some((service, recorder)) = service() else {
        return;
    };
    let fixture = fixture();
    let script = text(&fixture.script);
    service
        .set_breakpoints(
            &script,
            vec![SourceBreakpoint {
                hit_condition: Some("== 2".into()),
                ..breakpoint(line("in add"))
            }],
        )
        .await
        .unwrap();
    let id = service
        .start(spec(&fixture.script, &[]), Some(fixture.root.clone()), None)
        .await
        .unwrap()
        .id;
    let (_, stop) = recorder.wait_stopped(id, 0).await;
    assert_eq!(stop.line_in(&fixture.script), line("in add"));
    let stack = service.stack(id, 1).await.unwrap();
    // The second call: `add(0, 1)`.
    assert_eq!(
        variable(&locals(&service, id, stack[0].id).await, "b").value,
        "1"
    );
    service.resume(id, None).await.unwrap();
    let events = recorder.wait_ended(id).await;
    assert_eq!(
        events
            .iter()
            .filter(|e| matches!(e, DebugEvent::Stopped { .. }))
            .count(),
        1
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_uncaught_exception_stops_the_program() {
    let Some((service, recorder)) = service() else {
        return;
    };
    let fixture = fixture();
    let id = service
        .start(
            spec(&fixture.script, &["throw"]),
            Some(fixture.root.clone()),
            None,
        )
        .await
        .unwrap()
        .id;
    let (_, stop) = recorder.wait_stopped(id, 0).await;
    assert_eq!(stop.reason, "exception");
    assert_eq!(
        stop.description.as_deref(),
        Some("TypeError: uncaught boom")
    );
    assert_eq!(stop.line_in(&fixture.script), line("throws here"));
    // The state at the throw can be inspected.
    let stack = service.stack(id, 1).await.unwrap();
    let mode = service
        .evaluate(id, Some(stack[0].id), "mode", "watch")
        .await
        .unwrap();
    assert_eq!(mode.result, "\"throw\"");

    service.resume(id, None).await.unwrap();
    let events = recorder.wait_ended(id).await;
    assert_well_formed(&events);
    assert_eq!(
        events[events.len() - 2],
        DebugEvent::Exited { code: Some(1) }
    );
    // Node prints the error itself; it is shown once.
    let stderr = recorder.output(id, OutputCategory::Stderr);
    assert_eq!(
        stderr.matches("TypeError: uncaught boom").count(),
        1,
        "{stderr}"
    );
    assert!(!stderr.contains("Debugger"), "{stderr}");
    assert!(!stderr.contains("Waiting for the debugger"), "{stderr}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pausing_and_stopping_a_running_program() {
    let Some((service, recorder)) = service() else {
        return;
    };
    let fixture = fixture();
    let token = unique_token("node-stop");
    let id = service
        .start(
            spec(&fixture.script, &["sleep", &token]),
            Some(fixture.root.clone()),
            None,
        )
        .await
        .unwrap()
        .id;
    recorder
        .wait_output(id, OutputCategory::Stdout, "sleeping\n")
        .await;
    assert_eq!(service.sessions()[0].state, SessionState::Running);
    // Nothing to show while it runs.
    assert_eq!(
        service.stack(id, 1).await.unwrap_err().kind,
        ErrorKind::Unsupported
    );
    assert_eq!(
        service.step_over(id, 1).await.unwrap_err().kind,
        ErrorKind::Unsupported
    );
    // …but the global scope can be evaluated.
    let version = service.evaluate(id, None, "1 + 1", "repl").await.unwrap();
    assert_eq!(version.result, "2");

    service.pause(id, None).await.unwrap();
    let (next, stop) = recorder.wait_stopped(id, 0).await;
    assert_eq!(stop.reason, "pause");
    stop.line_in(&fixture.script);
    service.pause(id, None).await.unwrap();
    service.resume(id, None).await.unwrap();
    recorder
        .wait_for(id, next, "Running", |e| {
            matches!(e, DebugEvent::Running { .. })
        })
        .await;

    #[cfg(target_os = "linux")]
    let pids = {
        let pids = processes_with(&[&token]);
        assert!(!pids.is_empty(), "the runtime was not found");
        pids
    };
    service.stop(id).await.unwrap();
    let events = recorder.events(id);
    assert_well_formed(&events);
    assert_eq!(events[events.len() - 2], DebugEvent::Exited { code: None });
    #[cfg(target_os = "linux")]
    assert_gone(&pids, "after stop()").await;
    assert!(service.sessions().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn input_reaches_the_program_and_exit_codes_are_reported() {
    let Some((service, recorder)) = service() else {
        return;
    };
    let fixture = fixture();
    let id = service
        .start(
            spec(&fixture.script, &["read"]),
            Some(fixture.root.clone()),
            None,
        )
        .await
        .unwrap()
        .id;
    recorder
        .wait_output(id, OutputCategory::Stdout, "caught boom quark 3 5\n")
        .await;
    service.send_input(id, "hello quark").await.unwrap();
    recorder
        .wait_output(id, OutputCategory::Stdout, "read: hello quark\n")
        .await;
    let events = recorder.wait_ended(id).await;
    assert_well_formed(&events);
    assert!(events.contains(&DebugEvent::Exited { code: Some(0) }));

    // A program that reads to the end of its input is told when it ends.
    let id = service
        .start(
            spec(&fixture.script, &["cat"]),
            Some(fixture.root.clone()),
            None,
        )
        .await
        .unwrap()
        .id;
    recorder
        .wait_output(id, OutputCategory::Stdout, "caught boom quark 3 5\n")
        .await;
    service.send_input(id, "one").await.unwrap();
    service.send_input(id, "two\n").await.unwrap();
    service.send_input(id, "\u{4}").await.unwrap();
    recorder
        .wait_output(
            id,
            OutputCategory::Stdout,
            "end of input after \"one\\ntwo\\n\"\n",
        )
        .await;
    let events = recorder.wait_ended(id).await;
    assert!(events.contains(&DebugEvent::Exited { code: Some(0) }));
    // Once closed, the input stays closed.
    assert!(service.send_input(id, "late").await.is_err());

    let id = service
        .start(
            spec(&fixture.script, &["exit3"]),
            Some(fixture.root.clone()),
            None,
        )
        .await
        .unwrap()
        .id;
    let events = recorder.wait_ended(id).await;
    assert_well_formed(&events);
    assert_eq!(
        events[events.len() - 2],
        DebugEvent::Exited { code: Some(3) }
    );
    assert_eq!(
        recorder.output(id, OutputCategory::Stderr),
        "leaving with 3\n"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn debugger_statements_stop_and_large_arrays_come_in_ranges() {
    let Some((service, recorder)) = service() else {
        return;
    };
    let fixture = fixture();
    let id = service
        .start(
            spec(&fixture.script, &["big"]),
            Some(fixture.root.clone()),
            None,
        )
        .await
        .unwrap()
        .id;
    let (_, stop) = recorder.wait_stopped(id, 0).await;
    assert_eq!(stop.reason, "breakpoint");
    assert_eq!(
        stop.description.as_deref(),
        Some("Paused on a debugger statement.")
    );
    assert_eq!(stop.line_in(&fixture.script), line("debugger statement"));

    let stack = service.stack(id, 1).await.unwrap();
    let scopes = service.scopes(id, stack[0].id).await.unwrap();
    assert_eq!(scopes[0].name, "Block");
    let block = service
        .variables(id, scopes[0].variables_ref)
        .await
        .unwrap();
    let big = variable(&block, "big");
    assert!(big.value.starts_with("(1000) [7, 7, 7"), "{big:?}");
    // A thousand elements are not sent in one piece.
    let ranges = service.variables(id, big.variables_ref).await.unwrap();
    assert_eq!(ranges.len(), 10);
    assert_eq!(ranges[0].name, "[0 … 99]");
    assert_eq!(ranges[9].name, "[900 … 999]");
    let last = service
        .variables(id, ranges[9].variables_ref)
        .await
        .unwrap();
    assert_eq!(last.len(), 100);
    assert_eq!(
        (last[0].name.as_str(), last[0].value.as_str()),
        ("900", "7")
    );
    assert_eq!(last[99].name, "999");
    assert_eq!(last[99].evaluate_name.as_deref(), Some("big[999]"));

    service.resume(id, None).await.unwrap();
    let events = recorder.wait_ended(id).await;
    assert_well_formed(&events);
    assert!(
        recorder
            .output(id, OutputCategory::Stdout)
            .ends_with("1000\n")
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_breakpoint_in_a_file_loaded_later_binds_when_it_loads() {
    let Some((service, recorder)) = service() else {
        return;
    };
    let fixture = fixture();
    let later = text(&fixture.root.join("later.js"));
    let wanted = line_of(LATER, "in double");
    let statuses = service
        .set_breakpoints(&later, vec![breakpoint(wanted)])
        .await
        .unwrap();
    assert!(!statuses[0].verified);
    let id = service
        .start(
            spec(&fixture.script, &["later"]),
            Some(fixture.root.clone()),
            None,
        )
        .await
        .unwrap()
        .id;
    let (_, stop) = recorder.wait_stopped(id, 0).await;
    assert_eq!(stop.reason, "breakpoint");
    assert_eq!(stop.line_in(&fixture.root.join("later.js")), wanted);
    // First reported as not bound, then as bound.
    let history: Vec<bool> = recorder
        .events(id)
        .into_iter()
        .filter_map(|event| match event {
            DebugEvent::Breakpoints { path, breakpoints } if path == later => {
                Some(breakpoints[0].verified)
            }
            _ => None,
        })
        .collect();
    assert_eq!(history, [false, true]);
    let stack = service.stack(id, 1).await.unwrap();
    assert_eq!(stack[0].name, "double");
    assert_eq!(
        variable(&locals(&service, id, stack[0].id).await, "n").value,
        "21"
    );
    // The timer that called us shows up as an asynchronous caller.
    assert!(
        stack.iter().any(|frame| frame.name.starts_with('—')),
        "{stack:#?}"
    );

    service.resume(id, None).await.unwrap();
    let events = recorder.wait_ended(id).await;
    assert_well_formed(&events);
    assert!(
        recorder
            .output(id, OutputCategory::Stdout)
            .ends_with("42\n")
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn es_modules_and_typescript_are_debugged_like_scripts() {
    let Some((service, recorder)) = service() else {
        return;
    };
    let fixture = fixture();
    let module = fixture.root.join("mod.mjs");
    let module_source = "import { readFileSync } from 'node:fs';\nconst size = readFileSync(new URL(import.meta.url)).length;\nconst big = size > 10; // marker: after read\nconsole.log('esm', big);\n";
    std::fs::write(&module, module_source).unwrap();
    service
        .set_breakpoints(
            &text(&module),
            vec![breakpoint(line_of(module_source, "after read"))],
        )
        .await
        .unwrap();
    let id = service
        .start(spec(&module, &[]), Some(fixture.root.clone()), None)
        .await
        .unwrap()
        .id;
    let (_, stop) = recorder.wait_stopped(id, 0).await;
    assert_eq!(stop.line_in(&module), line_of(module_source, "after read"));
    let stack = service.stack(id, 1).await.unwrap();
    let scopes = service.scopes(id, stack[0].id).await.unwrap();
    assert!(
        scopes.iter().any(|scope| scope.name == "Module"),
        "{scopes:?}"
    );
    let all = locals(&service, id, stack[0].id).await;
    assert!(variable(&all, "size").value.parse::<u32>().unwrap() > 10);
    service
        .set_breakpoints(&text(&module), Vec::new())
        .await
        .unwrap();
    service.resume(id, None).await.unwrap();
    recorder.wait_ended(id).await;
    assert_eq!(recorder.output(id, OutputCategory::Stdout), "esm true\n");

    // TypeScript runs directly on a recent Node.js; lines stay where they are.
    let typed = fixture.root.join("typed.ts");
    let typed_source = "interface Shape { name: string; sides: number }\nfunction describe(shape: Shape): string {\n  const label: string = `${shape.name}:${shape.sides}`;\n  return label; // marker: return label\n}\nconsole.log(describe({ name: 'tri', sides: 3 }));\n";
    std::fs::write(&typed, typed_source).unwrap();
    service
        .set_breakpoints(
            &text(&typed),
            vec![breakpoint(line_of(typed_source, "return label"))],
        )
        .await
        .unwrap();
    let id = service
        .start(spec(&typed, &[]), Some(fixture.root.clone()), None)
        .await
        .unwrap()
        .id;
    if !node_runs_typescript() {
        // An older Node.js: the session says why it cannot run the file.
        let events = recorder.wait_ended(id).await;
        assert_well_formed(&events);
        let errors = recorder.errors(id);
        assert!(
            errors[0].contains("cannot run TypeScript files directly"),
            "{errors:?}"
        );
        return;
    }
    let (_, stop) = recorder.wait_stopped(id, 0).await;
    assert_eq!(stop.line_in(&typed), line_of(typed_source, "return label"));
    let stack = service.stack(id, 1).await.unwrap();
    assert_eq!(
        variable(&locals(&service, id, stack[0].id).await, "label").value,
        "\"tri:3\""
    );
    service.resume(id, None).await.unwrap();
    recorder.wait_ended(id).await;
    assert_eq!(recorder.output(id, OutputCategory::Stdout), "tri:3\n");
}

/// Whether the installed Node.js strips TypeScript types by itself
/// (22.18 and newer on the 22 line, 23.6 and newer after that).
fn node_runs_typescript() -> bool {
    let output = quark_proc::command("node")
        .arg("--version")
        .output()
        .unwrap();
    let version = String::from_utf8_lossy(&output.stdout);
    let mut numbers = version
        .trim()
        .trim_start_matches('v')
        .split('.')
        .map(|part| part.parse::<u32>().unwrap_or(0));
    let (major, minor) = (numbers.next().unwrap_or(0), numbers.next().unwrap_or(0));
    major >= 24 || (major == 23 && minor >= 6) || (major == 22 && minor >= 18)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn files_node_cannot_run_are_refused_with_advice() {
    let Some((service, recorder)) = service() else {
        return;
    };
    let fixture = fixture();
    let view = fixture.root.join("view.tsx");
    std::fs::write(&view, "export const View = () => <div />;\n").unwrap();
    let id = service
        .start(spec(&view, &[]), Some(fixture.root.clone()), None)
        .await
        .unwrap()
        .id;
    let events = recorder.wait_ended(id).await;
    assert_well_formed(&events);
    let errors = recorder.errors(id);
    assert_eq!(errors.len(), 1);
    assert!(
        errors[0].contains("JSX or TSX") && errors[0].contains("Bun"),
        "{errors:?}"
    );

    // A script that is not there.
    let missing = fixture.root.join("missing.js");
    let id = service
        .start(spec(&missing, &[]), Some(fixture.root.clone()), None)
        .await
        .unwrap()
        .id;
    let events = recorder.wait_ended(id).await;
    assert_well_formed(&events);
    assert!(
        recorder.errors(id)[0].contains("does not exist"),
        "{:?}",
        recorder.errors(id)
    );
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, DebugEvent::Running { .. } | DebugEvent::Exited { .. }))
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_script_with_a_syntax_error_ends_with_its_exit_code() {
    let Some((service, recorder)) = service() else {
        return;
    };
    let fixture = fixture();
    let broken = fixture.root.join("broken.js");
    std::fs::write(&broken, "const = ;\n").unwrap();
    let id = service
        .start(spec(&broken, &[]), Some(fixture.root.clone()), None)
        .await
        .unwrap()
        .id;
    // Nothing of the program can run; the runtime's loader throws, which
    // is an uncaught exception like any other, without a place to show.
    let (_, stop) = recorder.wait_stopped(id, 0).await;
    assert_eq!(stop.reason, "exception");
    assert!(
        stop.description
            .as_deref()
            .unwrap()
            .starts_with("SyntaxError"),
        "{stop:?}"
    );
    assert!(stop.frame.is_none(), "{stop:?}");
    service.resume(id, None).await.unwrap();
    let events = recorder.wait_ended(id).await;
    assert_well_formed(&events);
    assert!(
        events.contains(&DebugEvent::Exited { code: Some(1) }),
        "{events:#?}"
    );
    let stderr = recorder.output(id, OutputCategory::Stderr);
    assert!(stderr.contains("SyntaxError"), "{stderr}");
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_workspace_behind_a_symbolic_link_keeps_its_spelling() {
    let Some((service, recorder)) = service() else {
        return;
    };
    let fixture = fixture();
    // The editor opened the project through a link; Node resolves it.
    let outside = tempfile::tempdir().unwrap();
    let link = real(outside.path()).join("project");
    std::os::unix::fs::symlink(&fixture.root, &link).unwrap();
    let script = link.join("app.js");
    service
        .set_breakpoints(&text(&script), vec![breakpoint(line("in add"))])
        .await
        .unwrap();
    let id = service
        .start(spec(&script, &[]), Some(link.clone()), None)
        .await
        .unwrap()
        .id;
    let (_, stop) = recorder.wait_stopped(id, 0).await;
    // The breakpoint bound although the runtime knows the file by its real
    // path, and the stop is reported under the path the editor uses.
    assert_eq!(stop.line_in(&script), line("in add"));
    let reported = recorder.breakpoints(id, &text(&script)).unwrap();
    assert!(reported[0].verified);
    let stack = service.stack(id, 1).await.unwrap();
    assert_eq!(stack[0].path.as_deref(), Some(text(&script).as_str()));
    service.stop(id).await.unwrap();
    assert_well_formed(&recorder.events(id));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_sessions_share_the_breakpoints() {
    let Some((service, recorder)) = service() else {
        return;
    };
    let fixture = fixture();
    let script = text(&fixture.script);
    service
        .set_breakpoints(&script, vec![breakpoint(line("in add"))])
        .await
        .unwrap();
    let first = service
        .start(spec(&fixture.script, &[]), Some(fixture.root.clone()), None)
        .await
        .unwrap()
        .id;
    let second = service
        .start(spec(&fixture.script, &[]), Some(fixture.root.clone()), None)
        .await
        .unwrap()
        .id;
    assert_ne!(first, second);
    // Both stop at the same breakpoint, independently.
    let (first_next, stop) = recorder.wait_stopped(first, 0).await;
    assert_eq!(stop.line_in(&fixture.script), line("in add"));
    let (second_next, stop) = recorder.wait_stopped(second, 0).await;
    assert_eq!(stop.line_in(&fixture.script), line("in add"));
    assert_eq!(service.sessions().len(), 2);

    // A change of breakpoints reaches both, and is answered once.
    let statuses = service
        .set_breakpoints(&script, vec![breakpoint(line("print total"))])
        .await
        .unwrap();
    assert_eq!(statuses.len(), 1);
    assert!(statuses[0].verified, "{statuses:?}");
    for (id, next) in [(first, first_next), (second, second_next)] {
        service.resume(id, None).await.unwrap();
        let (_, stop) = recorder.wait_stopped(id, next).await;
        assert_eq!(stop.line_in(&fixture.script), line("print total"));
        let reported = recorder.breakpoints(id, &script).unwrap();
        assert_eq!(reported[0].line, line("print total"));
    }
    // One session's variables are not the other's.
    let stack = service.stack(first, 1).await.unwrap();
    service
        .evaluate(first, Some(stack[0].id), "total = 500", "repl")
        .await
        .unwrap();
    let other = service.stack(second, 1).await.unwrap();
    let total = service
        .evaluate(second, Some(other[0].id), "total", "watch")
        .await
        .unwrap();
    assert_eq!(total.result, "0");

    // Application exit: everything stops.
    service.shutdown().await;
    assert!(service.sessions().is_empty());
    for id in [first, second] {
        let events = recorder.events(id);
        assert_well_formed(&events);
    }
    // The breakpoints outlive the sessions.
    assert_eq!(
        service.breakpoints()[&script],
        vec![breakpoint(line("print total"))]
    );
}

/// A service that is dropped without `shutdown()` still leaves no process
/// behind, and the session still reports its end.
#[cfg(target_os = "linux")]
#[test]
fn nothing_survives_a_service_that_goes_away_without_shutting_down() {
    if quark_proc::find("node").is_none() {
        eprintln!("skipping: Node.js is not installed");
        return;
    }
    let runtime = own_runtime();
    let recorder = Recorder::new();
    let fixture = fixture();
    let token = unique_token("node-drop");
    let (id, pids) = runtime.block_on(async {
        let service = DebugService::new(recorder.clone(), tokio::runtime::Handle::current());
        let id = service
            .start(
                spec(&fixture.script, &["sleep", &token]),
                Some(fixture.root.clone()),
                None,
            )
            .await
            .unwrap()
            .id;
        recorder
            .wait_output(id, OutputCategory::Stdout, "sleeping\n")
            .await;
        let pids = processes_with(&[&token]);
        assert!(!pids.is_empty(), "the runtime was not found");
        (id, pids)
    });
    drop(runtime);
    assert_gone_blocking(&pids, "after the runtime went away");
    assert_eq!(recorder.events(id).last(), Some(&DebugEvent::Ended));
}
