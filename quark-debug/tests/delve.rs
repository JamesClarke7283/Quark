// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! End-to-end tests against a real Delve.
//!
//! They need Go and Delve (`go install github.com/go-delve/delve/cmd/dlv@latest`);
//! without either every test skips itself with a message. Nothing is
//! fetched: the fixture is a module with no dependencies.

mod common;

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::Arc,
};

use common::*;
use quark_debug::DebugService;
use quark_protocol::debug::{DebugEvent, DebugSpec, OutputCategory, SessionState};

const PROGRAM: &str = r#"package main

import (
	"bufio"
	"fmt"
	"os"
	"time"
)

// Point is a place.
type Point struct {
	X, Y int
}

func add(a, b int) int {
	total := a + b // marker: in add
	return total   // marker: return total
}

func main() {
	name := "quark" // marker: first statement
	items := []int{1, 2, 3}
	point := Point{3, 4}
	total := 0
	for i := 0; i < 3; i++ {
		total = add(total, i)       // marker: call add
		fmt.Println("total", total) // marker: print total
	}
	mode := ""
	if len(os.Args) > 1 {
		mode = os.Args[1]
	}
	switch mode {
	case "read":
		fmt.Print("name? ")
		line, _ := bufio.NewReader(os.Stdin).ReadString('\n')
		fmt.Print("read: ", line)
	case "panic":
		var missing map[string]int
		missing["boom"] = 1 // marker: panics here
	case "sleep":
		fmt.Println("sleeping")
		for {
			time.Sleep(20 * time.Millisecond)
		}
	case "exit3":
		fmt.Fprintln(os.Stderr, "leaving with 3")
		os.Exit(3)
	}
	fmt.Println(name, len(items), point.X+point.Y)
}
"#;

const LIBRARY: &str = "package cart\n\n// Add adds.\nfunc Add(a, b int) int {\n\treturn a + b\n}\n";

const TESTS: &str = r#"package cart

import (
	"os"
	"testing"
)

func TestAdds(t *testing.T) {
	got := Add(1, 2) // marker: in the test
	if _, err := os.Stat("cart_test.go"); err != nil {
		t.Fatal("tests run in their package:", err)
	}
	if got != 3 {
		t.Fatal("wrong")
	}
}

func TestOther(t *testing.T) {
	t.Fatal("this one was not asked for")
}
"#;

/// Whether Go and Delve are here to test with.
fn tools() -> bool {
    if quark_proc::find("go").is_none() {
        eprintln!("skipping: Go is not installed");
        return false;
    }
    if quark_proc::find("dlv").is_none() {
        eprintln!(
            "skipping: Delve is not installed (go install github.com/go-delve/delve/cmd/dlv@latest)"
        );
        return false;
    }
    true
}

struct Fixture {
    _dir: tempfile::TempDir,
    root: PathBuf,
    program: PathBuf,
    tests: PathBuf,
}

fn fixture() -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let root = real(dir.path());
    std::fs::create_dir(root.join("cart")).unwrap();
    std::fs::write(root.join("go.mod"), "module example.com/shop\n\ngo 1.21\n").unwrap();
    let program = root.join("main.go");
    std::fs::write(&program, PROGRAM).unwrap();
    std::fs::write(root.join("cart").join("cart.go"), LIBRARY).unwrap();
    let tests = root.join("cart").join("cart_test.go");
    std::fs::write(&tests, TESTS).unwrap();
    Fixture {
        _dir: dir,
        root,
        program,
        tests,
    }
}

fn line(marker: &str) -> u32 {
    line_of(PROGRAM, marker)
}

fn service() -> Option<(Arc<DebugService>, Arc<Recorder>)> {
    if !tools() {
        return None;
    }
    let recorder = Recorder::new();
    let service = DebugService::new(recorder.clone(), tokio::runtime::Handle::current());
    Some((service, recorder))
}

/// The module's program, as `quark-run` describes it: the package's
/// directory, run in the module.
fn spec(fixture: &Fixture, args: &[&str]) -> DebugSpec {
    DebugSpec {
        name: "shop".into(),
        adapter: "delve".into(),
        program: text(&fixture.root),
        args: args.iter().map(|arg| arg.to_string()).collect(),
        cwd: Some(text(&fixture.root)),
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
async fn delve_is_listed_when_it_is_installed() {
    let Some((service, _)) = service() else {
        return;
    };
    let adapters = service.adapters(None);
    let delve = adapters
        .iter()
        .find(|adapter| adapter.id == "delve")
        .unwrap();
    assert!(delve.available, "{delve:?}");
    assert!(delve.detail.contains("Delve "), "{delve:?}");
    assert_eq!(
        (delve.name.as_str(), delve.languages.as_str()),
        ("Delve", "Go")
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn breakpoints_stepping_variables_and_output() {
    let Some((service, recorder)) = service() else {
        return;
    };
    let fixture = fixture();
    let source = text(&fixture.program);
    service
        .set_breakpoints(&source, vec![breakpoint(line("in add"))])
        .await
        .unwrap();
    let mut spec = spec(&fixture, &[]);
    // An empty adapter picks Delve for a directory of Go sources.
    spec.adapter = String::new();
    let info = service
        .start(spec, Some(fixture.root.clone()), None)
        .await
        .unwrap();
    assert_eq!(info.adapter, "delve");
    assert_eq!(info.state, SessionState::Starting);
    let id = info.id;

    let (next, stop) = recorder.wait_stopped(id, 0).await;
    assert_eq!(stop.reason, "breakpoint");
    assert_eq!(stop.line_in(&fixture.program), line("in add"));
    let thread = stop.thread.expect("a goroutine");
    let reported = recorder
        .breakpoints(id, &source)
        .expect("breakpoint statuses");
    assert!(reported[0].verified, "{reported:?}");
    assert_eq!(reported[0].line, line("in add"));

    // The runtime's own goroutines are left out.
    let threads = service.threads(id).await.unwrap();
    assert!(threads.iter().any(|t| t.id == thread), "{threads:?}");
    assert!(
        threads.iter().all(|t| !t.name.contains("runtime.gopark")),
        "{threads:?}"
    );
    let stack = service.stack(id, thread).await.unwrap();
    let names: Vec<&str> = stack.iter().map(|frame| frame.name.as_str()).collect();
    assert_eq!(&names[..2], ["main.add", "main.main"], "{names:?}");
    assert_eq!(stack[0].line, line("in add"));
    assert_eq!(stack[0].path.as_deref(), Some(source.as_str()));
    assert_eq!(stack[1].line, line("call add"));

    let arguments = locals(&service, id, stack[0].id).await;
    assert_eq!(variable(&arguments, "a").value, "0");
    assert_eq!(variable(&arguments, "a").type_name.as_deref(), Some("int"));
    assert_eq!(variable(&arguments, "b").value, "0");

    let main_locals = locals(&service, id, stack[1].id).await;
    assert_eq!(variable(&main_locals, "name").value, "\"quark\"");
    assert_eq!(variable(&main_locals, "total").value, "0");
    let items = variable(&main_locals, "items");
    assert!(items.value.contains("len: 3"), "{items:?}");
    assert_ne!(items.variables_ref, 0);
    let elements = service.variables(id, items.variables_ref).await.unwrap();
    assert_eq!(variable(&elements, "[0]").value, "1");
    assert_eq!(variable(&elements, "[2]").value, "3");
    let point = variable(&main_locals, "point");
    assert_eq!(point.type_name.as_deref(), Some("main.Point"));
    let members = service.variables(id, point.variables_ref).await.unwrap();
    assert_eq!(variable(&members, "X").value, "3");
    assert_eq!(variable(&members, "Y").value, "4");

    // Expressions.
    let sum = service
        .evaluate(id, Some(stack[0].id), "a + b", "watch")
        .await
        .unwrap();
    assert_eq!(sum.result, "0");
    let hover = service
        .evaluate(id, Some(stack[1].id), "point.X", "hover")
        .await
        .unwrap();
    assert_eq!(hover.result, "3");
    let missing = service
        .evaluate(id, Some(stack[0].id), "nosuch", "repl")
        .await
        .unwrap_err();
    assert!(missing.message.contains("nosuch"), "{}", missing.message);

    // Step over, then out into `main`.
    service.step_over(id, thread).await.unwrap();
    let (next, stop) = recorder.wait_stopped(id, next).await;
    assert_eq!(stop.reason, "step");
    assert_eq!(stop.line_in(&fixture.program), line("return total"));
    service.step_out(id, thread).await.unwrap();
    let (next, stop) = recorder.wait_stopped(id, next).await;
    assert_eq!(stop.line_in(&fixture.program), line("call add"));

    // The next time round `b` is 1.
    service.resume(id, Some(thread)).await.unwrap();
    let (next, stop) = recorder.wait_stopped(id, next).await;
    assert_eq!(stop.line_in(&fixture.program), line("in add"));
    let stack = service.stack(id, thread).await.unwrap();
    assert_eq!(
        variable(&locals(&service, id, stack[0].id).await, "b").value,
        "1"
    );
    assert_eq!(recorder.output(id, OutputCategory::Stdout), "total 0\n");

    service.set_breakpoints(&source, Vec::new()).await.unwrap();
    service.resume(id, Some(thread)).await.unwrap();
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
    // The program's own words, and none of Delve's among them.
    assert_eq!(
        recorder.output(id, OutputCategory::Stdout),
        "total 0\ntotal 1\ntotal 3\nquark 3 7\n"
    );
    assert_eq!(recorder.output(id, OutputCategory::Stderr), "");
    assert!(recorder.errors(id).is_empty(), "{:?}", recorder.errors(id));
    assert!(service.sessions().is_empty());
    // What Delve built is not left in the project.
    let left: Vec<String> = std::fs::read_dir(&fixture.root)
        .unwrap()
        .flatten()
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| name.contains("debug"))
        .collect();
    assert!(left.is_empty(), "{left:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn input_reaches_the_program() {
    let Some((service, recorder)) = service() else {
        return;
    };
    let fixture = fixture();
    let id = service
        .start(spec(&fixture, &["read"]), Some(fixture.root.clone()), None)
        .await
        .unwrap()
        .id;
    // The prompt has no line feed; it must still arrive before the answer.
    recorder
        .wait_output(id, OutputCategory::Stdout, "name? ")
        .await;
    service.send_input(id, "Ada").await.unwrap();
    recorder
        .wait_output(id, OutputCategory::Stdout, "read: Ada\n")
        .await;
    let events = recorder.wait_ended(id).await;
    assert_well_formed(&events);
    assert!(events.contains(&DebugEvent::Exited { code: Some(0) }));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_panic_stops_the_program() {
    let Some((service, recorder)) = service() else {
        return;
    };
    let fixture = fixture();
    let id = service
        .start(spec(&fixture, &["panic"]), Some(fixture.root.clone()), None)
        .await
        .unwrap()
        .id;
    let (_, stop) = recorder.wait_stopped(id, 0).await;
    assert_eq!(stop.reason, "exception");
    let why = stop.description.clone().unwrap_or_default();
    assert!(why.contains("assignment to entry in nil map"), "{stop:?}");
    // Where the program's own code was, not inside the runtime.
    assert_eq!(stop.line_in(&fixture.program), line("panics here"));
    service.resume(id, None).await.unwrap();
    let events = recorder.wait_ended(id).await;
    assert_well_formed(&events);
    assert_eq!(
        events[events.len() - 2],
        DebugEvent::Exited { code: Some(2) }
    );
    let stderr = recorder.output(id, OutputCategory::Stderr);
    assert!(
        stderr.contains("assignment to entry in nil map"),
        "{stderr}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_on_entry_and_exit_codes() {
    let Some((service, recorder)) = service() else {
        return;
    };
    let fixture = fixture();
    // A single source file is a program too.
    let mut entry = spec(&fixture, &["exit3"]);
    entry.program = text(&fixture.program);
    entry.stop_on_entry = true;
    let id = service
        .start(entry, Some(fixture.root.clone()), None)
        .await
        .unwrap()
        .id;
    let (_, stop) = recorder.wait_stopped(id, 0).await;
    // In `main`, not in the runtime's start-up code.
    assert_eq!(stop.reason, "entry");
    let frame = stop.frame.clone().expect("a frame");
    assert_eq!(frame.name, "main.main");
    assert_eq!(frame.path.as_deref(), Some(text(&fixture.program).as_str()));
    assert_eq!(recorder.output(id, OutputCategory::Stdout), "");
    service.resume(id, None).await.unwrap();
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
async fn the_tests_of_a_package_are_debugged() {
    let Some((service, recorder)) = service() else {
        return;
    };
    let fixture = fixture();
    let source = text(&fixture.tests);
    let at = line_of(TESTS, "in the test");
    service
        .set_breakpoints(&source, vec![breakpoint(at)])
        .await
        .unwrap();
    let package = fixture.root.join("cart");
    let spec = DebugSpec {
        name: "TestAdds".into(),
        program: text(&package),
        args: vec!["-test.v".into(), "-test.run".into(), "^TestAdds$".into()],
        cwd: Some(text(&package)),
        tests: true,
        ..spec(&fixture, &[])
    };
    let id = service
        .start(spec, Some(fixture.root.clone()), None)
        .await
        .unwrap()
        .id;
    let (_, stop) = recorder.wait_stopped(id, 0).await;
    assert_eq!(stop.reason, "breakpoint");
    assert_eq!(stop.line_in(&fixture.tests), at);
    let thread = stop.thread.expect("a goroutine");
    let stack = service.stack(id, thread).await.unwrap();
    assert!(stack[0].name.ends_with("cart.TestAdds"), "{stack:#?}");
    service.resume(id, Some(thread)).await.unwrap();
    let events = recorder.wait_ended(id).await;
    assert_well_formed(&events);
    assert_eq!(
        events[events.len() - 2],
        DebugEvent::Exited { code: Some(0) }
    );
    let stdout = recorder.output(id, OutputCategory::Stdout);
    assert!(stdout.contains("--- PASS: TestAdds"), "{stdout}");
    assert!(!stdout.contains("TestOther"), "{stdout}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_program_that_does_not_build_says_why() {
    let Some((service, recorder)) = service() else {
        return;
    };
    let fixture = fixture();
    std::fs::write(
        &fixture.program,
        "package main\n\nfunc main() {\n\tnothing()\n}\n",
    )
    .unwrap();
    let id = service
        .start(spec(&fixture, &[]), Some(fixture.root.clone()), None)
        .await
        .unwrap()
        .id;
    let events = recorder.wait_ended(id).await;
    assert_well_formed(&events);
    let errors = recorder.errors(id).join("\n");
    assert!(errors.contains("could not start the program"), "{errors}");
    // The compiler's own words are in the console.
    let said: String = [OutputCategory::Stderr, OutputCategory::Console]
        .into_iter()
        .map(|category| recorder.output(id, category))
        .collect();
    assert!(said.contains("undefined: nothing"), "{said}\n{errors}");
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, DebugEvent::Exited { .. })),
        "nothing ran: {events:#?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_program_that_is_not_there_is_refused_with_advice() {
    let Some((service, recorder)) = service() else {
        return;
    };
    let fixture = fixture();
    let mut spec = spec(&fixture, &[]);
    spec.program = text(&fixture.root.join("cmd").join("missing"));
    let id = service
        .start(spec, Some(fixture.root.clone()), None)
        .await
        .unwrap()
        .id;
    let events = recorder.wait_ended(id).await;
    assert_well_formed(&events);
    let errors = recorder.errors(id).join("\n");
    assert!(errors.contains("does not exist"), "{errors}");
    assert!(errors.contains("directory of a package"), "{errors}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pausing_and_stopping_a_running_program() {
    let Some((service, recorder)) = service() else {
        return;
    };
    let fixture = fixture();
    let token = unique_token("delve-stop");
    let id = service
        .start(
            spec(&fixture, &["sleep", &token]),
            Some(fixture.root.clone()),
            None,
        )
        .await
        .unwrap()
        .id;
    recorder
        .wait_output(id, OutputCategory::Stdout, "sleeping\n")
        .await;
    // The output of a program never precedes the news that it runs.
    assert_eq!(service.sessions()[0].state, SessionState::Running);

    service.pause(id, None).await.unwrap();
    let (next, stop) = recorder.wait_stopped(id, 0).await;
    assert_eq!(stop.reason, "pause");
    service.resume(id, stop.thread).await.unwrap();
    recorder
        .wait_for(id, next, "Running", |e| {
            matches!(e, DebugEvent::Running { .. })
        })
        .await;

    // The debuggee carries the token; the Delve of this session is the one
    // working in this test's directory.
    #[cfg(target_os = "linux")]
    let pids = {
        let mut pids = processes_with(&[&token]);
        assert!(!pids.is_empty(), "the debuggee was not found");
        let adapters: Vec<u32> = processes_with(&["dap", "--client-addr"])
            .into_iter()
            .filter(|pid| {
                std::fs::read_link(format!("/proc/{pid}/cwd")).is_ok_and(|cwd| cwd == fixture.root)
            })
            .collect();
        assert!(!adapters.is_empty(), "Delve was not found");
        pids.extend(adapters);
        pids
    };
    service.stop(id).await.unwrap();
    let events = recorder.events(id);
    assert_well_formed(&events);
    assert!(
        matches!(events[events.len() - 2], DebugEvent::Exited { .. }),
        "{events:#?}"
    );
    #[cfg(target_os = "linux")]
    assert_gone(&pids, "after stop()").await;
    assert!(service.sessions().is_empty());
}
