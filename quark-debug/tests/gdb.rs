// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! End-to-end tests against a real GDB: a small Rust program is built with
//! Cargo and debugged through the public API.
//!
//! Every test skips itself with a message when GDB 14 or newer, or Cargo,
//! is not installed.

mod common;

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::{Arc, OnceLock},
};

use common::*;
use quark_debug::DebugService;
use quark_protocol::{
    ErrorKind,
    debug::{DebugEvent, DebugSpec, OutputCategory, SessionState, SourceBreakpoint},
};

const CRATE: &str = "quark_gdb_fixture";

const MAIN_RS: &str = r#"use std::io::BufRead;

struct Point {
    x: i32,
    y: i32,
}

fn add(a: i32, b: i32) -> i32 {
    // marker: no code here
    let sum = a + b; // marker: in add
    sum
} // marker: end of add

fn main() {
    let name = String::from("quark"); // marker: first line of main
    let items = vec![1, 2, 3];
    let point = Point { x: 3, y: 4 };
    let mut total = 0;
    for i in 0..3 {
        total = add(total, i); // marker: call add
        println!("total {total}"); // marker: print total
    }
    let mode = std::env::args().nth(1).unwrap_or_default();
    if mode == "read" {
        let mut line = String::new();
        std::io::stdin().lock().read_line(&mut line).unwrap();
        println!("read: {}", line.trim());
    }
    if mode == "sleep" {
        println!("sleeping");
        loop {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }
    if mode == "panic" {
        let empty: Vec<i32> = Vec::new();
        println!("{}", empty[items.len()]); // marker: panics here
    }
    if mode == "exit3" {
        std::process::exit(3);
    }
    println!("{name} {} {}", items.len(), point.x + point.y);
}
"#;

/// The Cargo project the tests debug. It lives in Cargo's directory for
/// test scratch files, so it is built once and reused between runs.
struct Fixture {
    root: PathBuf,
    source: PathBuf,
}

fn fixture() -> &'static Fixture {
    static FIXTURE: OnceLock<Fixture> = OnceLock::new();
    FIXTURE.get_or_init(|| {
        let root = real(Path::new(env!("CARGO_TARGET_TMPDIR"))).join("quark-debug-gdb-fixture");
        write_project(&root, CRATE, MAIN_RS);
        Fixture {
            source: root.join("src").join("main.rs"),
            root,
        }
    })
}

/// Write a minimal Cargo project, touching only files whose content
/// changes so that Cargo does not rebuild needlessly.
fn write_project(root: &Path, name: &str, main_rs: &str) {
    let manifest = format!(
        "[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[workspace]\n\n[profile.dev]\ndebug = true\n"
    );
    std::fs::create_dir_all(root.join("src")).unwrap();
    for (path, content) in [
        (root.join("Cargo.toml"), manifest.as_str()),
        (root.join("src").join("main.rs"), main_rs),
    ] {
        if std::fs::read_to_string(&path).ok().as_deref() != Some(content) {
            std::fs::write(&path, content).unwrap();
        }
    }
}

fn line(marker: &str) -> u32 {
    line_of(MAIN_RS, marker)
}

/// The service under test, or `None` (with a message) when the tools the
/// tests need are missing.
fn service() -> Option<(Arc<DebugService>, Arc<Recorder>)> {
    let recorder = Recorder::new();
    let service = DebugService::new(recorder.clone(), tokio::runtime::Handle::current());
    let adapters = service.adapters(None);
    let gdb = adapters.iter().find(|adapter| adapter.id == "gdb").unwrap();
    if !gdb.available {
        eprintln!("skipping: GDB cannot be used here ({})", gdb.detail);
        return None;
    }
    if quark_proc::find("cargo").is_none() {
        eprintln!("skipping: Cargo is not installed");
        return None;
    }
    // GDB reads DWARF. What the MSVC toolchain writes instead (PDB) it does
    // not, so the fixture built here would run without ever stopping; that
    // toolchain's programs are debugged with LLDB, which Quark prefers on
    // Windows.
    if cfg!(target_env = "msvc") {
        eprintln!("skipping: GDB cannot read the debug information the MSVC toolchain writes");
        return None;
    }
    Some((service, recorder))
}

/// A spec that builds the fixture with Cargo and debugs it with GDB.
fn spec(args: &[&str]) -> DebugSpec {
    DebugSpec {
        name: "Fixture".into(),
        adapter: "gdb".into(),
        program: CRATE.into(),
        args: args.iter().map(|arg| arg.to_string()).collect(),
        cwd: None,
        env: BTreeMap::new(),
        stop_on_entry: false,
        pre_command: Some((
            "cargo".into(),
            vec!["build".into(), "--message-format=json".into()],
        )),
        cargo_artifact: true,
        tests: false,
    }
}

fn source() -> String {
    fixture().source.to_string_lossy().into_owned()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn gdb_is_listed_with_its_executable() {
    let Some((service, _)) = service() else {
        return;
    };
    let adapters = service.adapters(None);
    assert_eq!(
        adapters.iter().map(|a| a.id.as_str()).collect::<Vec<_>>(),
        [
            "gdb", "lldb-dap", "codelldb", "debugpy", "delve", "node", "bun"
        ]
    );
    let gdb = &adapters[0];
    assert_eq!(gdb.name, "GDB");
    assert!(
        gdb.detail.contains("gdb") && gdb.detail.contains("GDB "),
        "{gdb:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn breakpoints_stepping_variables_and_output() {
    let Some((service, recorder)) = service() else {
        return;
    };
    let source = source();
    let statuses = service
        .set_breakpoints(&source, vec![breakpoint(line("in add"))])
        .await
        .unwrap();
    // Nothing is running yet: remembered, not verified.
    assert_eq!(statuses.len(), 1);
    assert!(!statuses[0].verified);
    assert_eq!(
        service.breakpoints()[&source],
        vec![breakpoint(line("in add"))]
    );

    let info = service
        .start(spec(&[]), Some(fixture().root.clone()), None)
        .await
        .unwrap();
    assert_eq!(info.adapter, "gdb");
    assert_eq!(info.name, "Fixture");
    assert_eq!(info.state, SessionState::Starting);
    let id = info.id;
    assert_eq!(service.sessions().len(), 1);

    // The program stops at the breakpoint, and the stop says where.
    let (next, stop) = recorder.wait_stopped(id, 0).await;
    assert_eq!(stop.reason, "breakpoint");
    assert_eq!(stop.line_in(&fixture().source), line("in add"));
    let thread = stop.thread.expect("a thread");
    assert_eq!(service.sessions()[0].state, SessionState::Stopped);

    // The build output was shown, and the breakpoint verified.
    let console = recorder.output(id, OutputCategory::Console);
    assert!(
        console.contains("> cargo build --message-format=json"),
        "{console}"
    );
    let reported = recorder
        .breakpoints(id, &source)
        .expect("breakpoint statuses");
    assert_eq!(reported.len(), 1);
    assert!(reported[0].verified, "{reported:?}");
    assert_eq!(reported[0].line, line("in add"));

    // Threads and stack.
    let threads = service.threads(id).await.unwrap();
    assert!(threads.iter().any(|t| t.id == thread), "{threads:?}");
    let stack = service.stack(id, thread).await.unwrap();
    assert!(stack.len() >= 2, "{stack:#?}");
    assert!(stack[0].name.contains("add"), "{stack:#?}");
    assert_eq!(stack[0].line, line("in add"));
    assert_eq!(stack[0].path.as_deref(), Some(source.as_str()));
    assert!(!stack[0].subtle);
    assert!(stack[1].name.contains("main"), "{stack:#?}");
    assert_eq!(stack[1].line, line("call add"));

    // Arguments of `add`.
    let arguments = locals(&service, id, stack[0].id).await;
    assert_eq!(variable(&arguments, "a").value, "0");
    assert_eq!(variable(&arguments, "b").value, "0");
    assert_eq!(variable(&arguments, "a").type_name.as_deref(), Some("i32"));

    // Locals of `main`: a string, a vector and a struct.
    let main_locals = locals(&service, id, stack[1].id).await;
    assert_eq!(variable(&main_locals, "total").value, "0");
    let name = variable(&main_locals, "name");
    assert!(name.value.contains("quark"), "{name:?}");
    let items = variable(&main_locals, "items");
    assert_ne!(items.variables_ref, 0, "{items:?}");
    let elements = service.variables(id, items.variables_ref).await.unwrap();
    let values: Vec<&str> = elements.iter().map(|v| v.value.as_str()).collect();
    assert!(
        ["1", "2", "3"].iter().all(|v| values.contains(v)) || !name.value.starts_with('"'),
        "{elements:#?}"
    );
    let point = variable(&main_locals, "point");
    assert_ne!(point.variables_ref, 0, "{point:?}");
    assert!(
        !point.value.is_empty(),
        "a struct needs something to show: {point:?}"
    );
    let fields = service.variables(id, point.variables_ref).await.unwrap();
    assert_eq!(variable(&fields, "x").value, "3");
    assert_eq!(variable(&fields, "y").value, "4");

    // Expressions.
    let sum = service
        .evaluate(id, Some(stack[0].id), "a + b", "watch")
        .await
        .unwrap();
    assert_eq!(sum.result, "0");
    let seven = service
        .evaluate(id, Some(stack[1].id), "point.x + point.y", "repl")
        .await
        .unwrap();
    assert_eq!(seven.result, "7");
    let hover = service
        .evaluate(id, Some(stack[1].id), "total", "hover")
        .await
        .unwrap();
    assert_eq!(hover.result, "0");
    let missing = service
        .evaluate(id, Some(stack[0].id), "no_such_variable", "watch")
        .await
        .unwrap_err();
    assert!(missing.message.contains("no_such_variable"), "{missing:?}");
    // A debugger command, escaped with a backtick.
    let version = service
        .evaluate(id, None, "`show version", "repl")
        .await
        .unwrap();
    assert!(version.result.contains("GNU gdb"), "{version:?}");

    // Step over: `sum` is computed, and the next line with code of its own
    // is the end of the function (returning `sum` has none).
    service.step_over(id, thread).await.unwrap();
    let (next, stop) = recorder.wait_stopped(id, next).await;
    assert_eq!(stop.reason, "step");
    assert_eq!(stop.line_in(&fixture().source), line("end of add"));
    let stack = service.stack(id, thread).await.unwrap();
    assert!(stack[0].name.contains("add"), "{stack:#?}");

    // Step out: back in `main`, on the line of the call.
    service.step_out(id, thread).await.unwrap();
    let (mut next, stop) = recorder.wait_stopped(id, next).await;
    assert_eq!(stop.line_in(&fixture().source), line("call add"));
    let stack = service.stack(id, thread).await.unwrap();
    assert!(stack[0].name.contains("main"), "{stack:#?}");

    // Step over the `println!`: its output arrives while we are stopped.
    let mut steps = 0;
    loop {
        service.step_over(id, thread).await.unwrap();
        let (after, stop) = recorder.wait_stopped(id, next).await;
        next = after;
        steps += 1;
        if recorder
            .output(id, OutputCategory::Stdout)
            .contains("total 0\n")
        {
            break;
        }
        assert!(steps < 8, "never got past the println!: {stop:?}");
    }
    assert_eq!(recorder.output(id, OutputCategory::Stdout), "total 0\n");

    // Step into `add` on the next round of the loop.
    let mut steps = 0;
    loop {
        let stack = service.stack(id, thread).await.unwrap();
        if stack[0].line == line("call add") && stack[0].name.contains("main") {
            break;
        }
        service.step_over(id, thread).await.unwrap();
        (next, _) = recorder.wait_stopped(id, next).await;
        steps += 1;
        assert!(steps < 12, "never reached the call again: {stack:#?}");
    }
    service.step_into(id, thread).await.unwrap();
    let (next, stop) = recorder.wait_stopped(id, next).await;
    assert_eq!(stop.line_in(&fixture().source), line("in add"));
    let stack = service.stack(id, thread).await.unwrap();
    assert!(stack[0].name.contains("add"), "{stack:#?}");
    let arguments = locals(&service, id, stack[0].id).await;
    assert_eq!(variable(&arguments, "b").value, "1");

    // Clear the breakpoint and let the program finish.
    assert!(
        service
            .set_breakpoints(&source, Vec::new())
            .await
            .unwrap()
            .is_empty()
    );
    assert!(service.breakpoints().is_empty());
    service.resume(id, Some(thread)).await.unwrap();
    recorder
        .wait_for(id, next, "Running after continue", |e| {
            matches!(e, DebugEvent::Running { .. })
        })
        .await;
    let events = recorder.wait_ended(id).await;
    assert_well_formed(&events);
    let exited = events
        .iter()
        .position(|e| matches!(e, DebugEvent::Exited { .. }))
        .unwrap();
    assert_eq!(events[exited], DebugEvent::Exited { code: Some(0) });
    assert_eq!(exited, events.len() - 2, "Exited comes right before Ended");
    assert_eq!(
        recorder.output(id, OutputCategory::Stdout),
        "total 0\ntotal 1\ntotal 3\nquark 3 7\n"
    );
    assert!(recorder.errors(id).is_empty(), "{:?}", recorder.errors(id));
    assert!(service.sessions().is_empty());

    // The session is gone: its id means nothing any more.
    let gone = service.threads(id).await.unwrap_err();
    assert_eq!(gone.kind, ErrorKind::NotFound);
    service.stop(id).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_on_entry_stops_in_main() {
    let Some((service, recorder)) = service() else {
        return;
    };
    let mut spec = spec(&[]);
    spec.stop_on_entry = true;
    let id = service
        .start(spec, Some(fixture().root.clone()), None)
        .await
        .unwrap()
        .id;
    let (next, stop) = recorder.wait_stopped(id, 0).await;
    assert_eq!(stop.reason, "entry");
    assert_eq!(stop.description, None);
    assert_eq!(stop.line_in(&fixture().source), line("first line of main"));
    // Nothing has run yet.
    assert_eq!(recorder.output(id, OutputCategory::Stdout), "");
    // The documented order: Started … Running, Stopped.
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
    assert!(
        events[next..].contains(&DebugEvent::Exited { code: Some(0) }),
        "{events:#?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_breakpoint_on_a_line_without_code_moves_or_stays_unverified() {
    let Some((service, recorder)) = service() else {
        return;
    };
    let source = source();
    let comment = line("no code here");
    let beyond = u32::try_from(MAIN_RS.lines().count()).unwrap() + 40;
    service
        .set_breakpoints(&source, vec![breakpoint(comment), breakpoint(beyond)])
        .await
        .unwrap();
    let id = service
        .start(spec(&[]), Some(fixture().root.clone()), None)
        .await
        .unwrap()
        .id;
    let (_, stop) = recorder.wait_stopped(id, 0).await;
    // The breakpoint on the comment took effect on the next line with code.
    assert_eq!(stop.reason, "breakpoint");
    assert_eq!(stop.line_in(&fixture().source), line("in add"));
    let reported = recorder
        .breakpoints(id, &source)
        .expect("breakpoint statuses");
    assert_eq!(reported.len(), 2);
    assert_eq!(reported[0].requested_line, comment);
    assert!(reported[0].verified);
    assert_eq!(reported[0].line, line("in add"), "{reported:?}");
    // A line past the end of the file can never be hit.
    assert_eq!(reported[1].requested_line, beyond);
    assert!(!reported[1].verified, "{reported:?}");
    assert!(reported[1].message.is_some(), "{reported:?}");

    // Changing breakpoints while stopped answers with their real state.
    let statuses = service
        .set_breakpoints(&source, vec![breakpoint(line("print total"))])
        .await
        .unwrap();
    assert_eq!(statuses.len(), 1);
    assert!(statuses[0].verified, "{statuses:?}");
    assert_eq!(statuses[0].line, line("print total"));

    service.set_breakpoints(&source, Vec::new()).await.unwrap();
    service.stop(id).await.unwrap();
    assert_well_formed(&recorder.events(id));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn conditions_and_log_points_work() {
    let Some((service, recorder)) = service() else {
        return;
    };
    // A second copy of the source keeps this test's breakpoints apart from
    // the other tests': breakpoints are per service, which each test has.
    let source = source();
    service
        .set_breakpoints(
            &source,
            vec![
                SourceBreakpoint {
                    log_message: Some("adding {a} and {b}".into()),
                    ..breakpoint(line("in add"))
                },
                SourceBreakpoint {
                    condition: Some("total == 3".into()),
                    ..breakpoint(line("print total"))
                },
            ],
        )
        .await
        .unwrap();
    let id = service
        .start(spec(&[]), Some(fixture().root.clone()), None)
        .await
        .unwrap()
        .id;
    // The log point never stops; the conditional one stops on the third
    // round only.
    let (_, stop) = recorder.wait_stopped(id, 0).await;
    assert_eq!(stop.reason, "breakpoint");
    assert_eq!(stop.line_in(&fixture().source), line("print total"));
    let thread = stop.thread.unwrap();
    let stack = service.stack(id, thread).await.unwrap();
    let main_locals = locals(&service, id, stack[0].id).await;
    assert_eq!(variable(&main_locals, "total").value, "3");
    assert_eq!(
        recorder.output(id, OutputCategory::Stdout),
        "total 0\ntotal 1\n"
    );
    let console = recorder.output(id, OutputCategory::Console);
    assert!(
        console.ends_with("adding 0 and 0\nadding 0 and 1\nadding 1 and 2\n"),
        "{console:?}"
    );

    service.set_breakpoints(&source, Vec::new()).await.unwrap();
    service.resume(id, None).await.unwrap();
    let events = recorder.wait_ended(id).await;
    assert_well_formed(&events);
    assert!(events.contains(&DebugEvent::Exited { code: Some(0) }));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn input_reaches_the_program() {
    let Some((service, recorder)) = service() else {
        return;
    };
    if cfg!(not(unix)) {
        eprintln!("skipping: GDB only gives the program an input on Unix");
        return;
    }
    let id = service
        .start(spec(&["read"]), Some(fixture().root.clone()), None)
        .await
        .unwrap()
        .id;
    recorder
        .wait_output(id, OutputCategory::Stdout, "total 3\n")
        .await;
    service.send_input(id, "hello quark").await.unwrap();
    recorder
        .wait_output(id, OutputCategory::Stdout, "read: hello quark\n")
        .await;
    let events = recorder.wait_ended(id).await;
    assert_well_formed(&events);
    assert!(events.contains(&DebugEvent::Exited { code: Some(0) }));
    // The input was not echoed back as if the program had printed it.
    assert_eq!(
        recorder.output(id, OutputCategory::Stdout),
        "total 0\ntotal 1\ntotal 3\nread: hello quark\nquark 3 7\n"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pausing_and_stopping_a_running_program() {
    let Some((service, recorder)) = service() else {
        return;
    };
    let token = unique_token("gdb-stop");
    let id = service
        .start(spec(&["sleep", &token]), Some(fixture().root.clone()), None)
        .await
        .unwrap()
        .id;
    recorder
        .wait_output(id, OutputCategory::Stdout, "sleeping\n")
        .await;
    assert_eq!(service.sessions()[0].state, SessionState::Running);

    // Requests that need a paused program say so.
    let threads = service.threads(id).await.unwrap();
    let error = service.stack(id, threads[0].id).await.unwrap_err();
    assert!(error.message.contains("running"), "{error:?}");
    let error = service.step_over(id, threads[0].id).await.unwrap_err();
    assert_eq!(error.kind, ErrorKind::Unsupported);

    // Pause: the program stops wherever it is.
    service.pause(id, None).await.unwrap();
    let (next, stop) = recorder.wait_stopped(id, 0).await;
    assert_eq!(stop.reason, "pause");
    let thread = stop.thread.unwrap();
    let stack = service.stack(id, thread).await.unwrap();
    assert!(
        stack.iter().any(|frame| frame.name.contains("main")),
        "{stack:#?}"
    );
    // The frame to show is in a file that exists, even though the program
    // was interrupted inside the C library.
    let shown = stop.frame.expect("a frame with a source file");
    assert!(Path::new(shown.path.as_deref().unwrap()).is_file());
    // Pausing a paused program is a no-op.
    service.pause(id, None).await.unwrap();

    service.resume(id, Some(thread)).await.unwrap();
    recorder
        .wait_for(id, next, "Running", |e| {
            matches!(e, DebugEvent::Running { .. })
        })
        .await;

    // The processes of the session, found by what is on their command line.
    #[cfg(target_os = "linux")]
    let pids = {
        let debuggee = processes_with(&[&token]);
        let debugger = processes_with(&["--interpreter=dap", CRATE]);
        assert!(!debuggee.is_empty(), "the debuggee was not found");
        assert!(!debugger.is_empty(), "the debugger was not found");
        [debuggee, debugger].concat()
    };

    service.stop(id).await.unwrap();
    let events = recorder.events(id);
    assert_well_formed(&events);
    // Killed, not exited: there is no exit code.
    assert_eq!(events[events.len() - 2], DebugEvent::Exited { code: None });
    assert!(service.sessions().is_empty());
    #[cfg(target_os = "linux")]
    assert_gone(&pids, "after stop()").await;
    // Stopping again is harmless.
    service.stop(id).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_panic_stops_the_program_at_the_users_code() {
    let Some((service, recorder)) = service() else {
        return;
    };
    let id = service
        .start(spec(&["panic"]), Some(fixture().root.clone()), None)
        .await
        .unwrap()
        .id;
    let (_, stop) = recorder.wait_stopped(id, 0).await;
    assert_eq!(stop.reason, "exception", "{stop:?}");
    assert_eq!(stop.description.as_deref(), Some("The program panicked."));
    // The top frames are inside the standard library; the editor is sent
    // to the line of the user's program that caused the panic.
    assert_eq!(stop.line_in(&fixture().source), line("panics here"));
    // The panic message was printed before the stop.
    let printed = recorder.output(id, OutputCategory::Stdout);
    assert!(printed.contains("index out of bounds"), "{printed}");

    service.resume(id, None).await.unwrap();
    let events = recorder.wait_ended(id).await;
    assert_well_formed(&events);
    assert!(
        events.contains(&DebugEvent::Exited { code: Some(101) }),
        "{events:#?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_exit_code_is_reported() {
    let Some((service, recorder)) = service() else {
        return;
    };
    let id = service
        .start(spec(&["exit3"]), Some(fixture().root.clone()), None)
        .await
        .unwrap()
        .id;
    let events = recorder.wait_ended(id).await;
    assert_well_formed(&events);
    assert!(
        events.contains(&DebugEvent::Exited { code: Some(3) }),
        "{events:#?}"
    );
    assert!(recorder.errors(id).is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn restarting_ends_the_session_and_starts_another() {
    let Some((service, recorder)) = service() else {
        return;
    };
    let mut spec = spec(&[]);
    spec.stop_on_entry = true;
    let first = service
        .start(spec, Some(fixture().root.clone()), None)
        .await
        .unwrap()
        .id;
    recorder.wait_stopped(first, 0).await;

    let second = service.restart(first).await.unwrap();
    assert_ne!(second.id, first);
    assert_eq!(second.state, SessionState::Starting);
    // The first session ended before the second was announced.
    assert_well_formed(&recorder.events(first));
    let (_, stop) = recorder.wait_stopped(second.id, 0).await;
    assert_eq!(stop.reason, "entry");
    assert_eq!(service.sessions().len(), 1);

    // An ended session cannot be restarted.
    assert_eq!(
        service.restart(first).await.unwrap_err().kind,
        ErrorKind::NotFound
    );
    service.shutdown().await;
    assert!(service.sessions().is_empty());
    assert_well_formed(&recorder.events(second.id));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_build_ends_the_session_with_an_error() {
    let Some((service, recorder)) = service() else {
        return;
    };
    let root = real(Path::new(env!("CARGO_TARGET_TMPDIR"))).join("quark-debug-gdb-broken");
    write_project(
        &root,
        "quark_gdb_broken",
        "fn main() {\n    let x: i32 = \"not a number\";\n}\n",
    );
    let mut spec = spec(&[]);
    spec.program = "quark_gdb_broken".into();
    spec.cwd = Some(root.to_string_lossy().into_owned());
    let id = service.start(spec, None, None).await.unwrap().id;
    let events = recorder.wait_ended(id).await;
    assert_well_formed(&events);
    // The compiler's diagnostic is readable text, not JSON.
    let console = recorder.output(id, OutputCategory::Console);
    assert!(console.contains("mismatched types"), "{console}");
    let place = Path::new("src").join("main.rs");
    assert!(
        console.contains(&format!("{}:2", place.display())),
        "{console}"
    );
    assert!(!console.contains("\"reason\""), "{console}");
    let errors = recorder.errors(id);
    assert_eq!(errors.len(), 1, "{errors:?}");
    assert!(
        errors[0].contains("pre-launch command `cargo` failed"),
        "{errors:?}"
    );
    // The program never ran.
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, DebugEvent::Exited { .. } | DebugEvent::Running { .. }))
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_build_without_the_wanted_executable_is_an_error() {
    let Some((service, recorder)) = service() else {
        return;
    };
    let mut spec = spec(&[]);
    spec.program = "some_other_binary".into();
    let id = service
        .start(spec, Some(fixture().root.clone()), None)
        .await
        .unwrap()
        .id;
    let events = recorder.wait_ended(id).await;
    assert_well_formed(&events);
    assert_eq!(
        recorder.errors(id),
        ["The build did not produce an executable for `some_other_binary`."]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_program_that_does_not_exist_is_an_error() {
    let Some((service, recorder)) = service() else {
        return;
    };
    let spec = DebugSpec {
        name: String::new(),
        adapter: "gdb".into(),
        program: "/nowhere/at/all/app".into(),
        ..Default::default()
    };
    let info = service.start(spec, None, None).await.unwrap();
    // Without a name the session is called after its program.
    assert_eq!(info.name, "app");
    let events = recorder.wait_ended(info.id).await;
    assert_well_formed(&events);
    let errors = recorder.errors(info.id);
    assert_eq!(errors.len(), 1);
    assert!(
        errors[0].contains("/nowhere/at/all/app does not exist"),
        "{errors:?}"
    );
}

/// A service that is dropped without `shutdown()` — the application
/// panicked, say — still leaves no process behind, and the session still
/// reports its end.
#[cfg(target_os = "linux")]
#[test]
fn nothing_survives_a_service_that_goes_away_without_shutting_down() {
    let runtime = own_runtime();
    let recorder = Recorder::new();
    let token = unique_token("gdb-drop");
    let started = runtime.block_on(async {
        // Checks that the tools are there; the service under test is one
        // that reports to this test's recorder.
        service()?;
        let service = DebugService::new(recorder.clone(), tokio::runtime::Handle::current());
        let id = service
            .start(spec(&["sleep", &token]), Some(fixture().root.clone()), None)
            .await
            .unwrap()
            .id;
        recorder
            .wait_output(id, OutputCategory::Stdout, "sleeping\n")
            .await;
        let mut pids = processes_with(&[&token]);
        pids.extend(processes_with(&["--interpreter=dap", CRATE, &token]));
        assert!(!pids.is_empty(), "the debuggee was not found");
        Some((id, pids))
    });
    let Some((id, pids)) = started else { return };
    drop(runtime);
    assert_gone_blocking(&pids, "after the runtime went away");
    assert_eq!(recorder.events(id).last(), Some(&DebugEvent::Ended));
}
