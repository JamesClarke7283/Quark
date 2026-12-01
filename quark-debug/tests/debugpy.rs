// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! End-to-end tests against a real debugpy.
//!
//! debugpy is taken from the system's Python if it has it; otherwise a
//! virtual environment is created in Cargo's directory for test scratch
//! files and debugpy installed into it. When neither works (no Python, no
//! network) every test skips itself with a message.

mod common;

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    process::Stdio,
    sync::{Arc, OnceLock},
};

use common::*;
use quark_debug::DebugService;
use quark_protocol::{
    ErrorKind,
    debug::{DebugEvent, DebugSpec, OutputCategory, SessionState, Variable},
};

const SCRIPT: &str = r#"import sys  # marker: first statement


class Point:
    def __init__(self, x, y):
        self.x = x
        self.y = y


def add(a, b):
    total = a + b  # marker: in add
    return total  # marker: return total


def main():
    name = "quark"
    items = [1, 2, 3]
    point = Point(3, 4)
    total = 0
    for i in range(3):
        total = add(total, i)  # marker: call add
        print("total", total)  # marker: print total
    mode = sys.argv[1] if len(sys.argv) > 1 else ""
    if mode == "read":
        line = input("name? ")
        print("read:", line)
    if mode == "raise":
        raise ValueError("uncaught boom")  # marker: raises here
    if mode == "sleep":
        import time

        print("sleeping")
        while True:
            time.sleep(0.02)
    if mode == "exit3":
        print("leaving with 3", file=sys.stderr)
        sys.exit(3)
    if mode == "big":
        big = list(range(1000))
        print(len(big))  # marker: big list
    print(name, len(items), point.x + point.y)


main()
"#;

fn succeeds(program: &Path, args: &[&str]) -> bool {
    quark_proc::command(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

/// A Python interpreter that can import debugpy, if one can be had.
fn python() -> Option<&'static PathBuf> {
    static PYTHON: OnceLock<Option<PathBuf>> = OnceLock::new();
    PYTHON
        .get_or_init(|| {
            let Some(system) = quark_proc::find("python3").or_else(|| quark_proc::find("python"))
            else {
                eprintln!("skipping: Python is not installed");
                return None;
            };
            if succeeds(&system, &["-c", "import debugpy"]) {
                return Some(system);
            }
            let venv = Path::new(env!("CARGO_TARGET_TMPDIR")).join("quark-debug-debugpy-venv");
            let interpreter = if cfg!(windows) {
                venv.join("Scripts").join("python.exe")
            } else {
                venv.join("bin").join("python")
            };
            if interpreter.is_file() && succeeds(&interpreter, &["-c", "import debugpy"]) {
                return Some(interpreter);
            }
            eprintln!("installing debugpy into {} for the tests…", venv.display());
            let venv_text = venv.to_string_lossy().into_owned();
            if !succeeds(&system, &["-m", "venv", &venv_text]) {
                eprintln!("skipping: a virtual environment could not be created");
                return None;
            }
            if !succeeds(
                &interpreter,
                &[
                    "-m",
                    "pip",
                    "install",
                    "--quiet",
                    "--disable-pip-version-check",
                    "debugpy",
                ],
            ) {
                eprintln!("skipping: debugpy could not be installed (no network?)");
                return None;
            }
            succeeds(&interpreter, &["-c", "import debugpy"]).then_some(interpreter)
        })
        .as_ref()
}

struct Fixture {
    _dir: tempfile::TempDir,
    root: PathBuf,
    script: PathBuf,
}

fn fixture() -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let root = real(dir.path());
    let script = root.join("app.py");
    std::fs::write(&script, SCRIPT).unwrap();
    Fixture {
        _dir: dir,
        root,
        script,
    }
}

fn line(marker: &str) -> u32 {
    line_of(SCRIPT, marker)
}

fn service() -> Option<(Arc<DebugService>, Arc<Recorder>, PathBuf)> {
    let python = python()?.clone();
    let recorder = Recorder::new();
    let service = DebugService::new(recorder.clone(), tokio::runtime::Handle::current());
    Some((service, recorder, python))
}

fn spec(script: &Path, args: &[&str]) -> DebugSpec {
    DebugSpec {
        name: "Script".into(),
        adapter: "debugpy".into(),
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

/// The variables of the scope called `name` of `frame`.
async fn scope(service: &DebugService, session: u32, frame: i64, name: &str) -> Vec<Variable> {
    let scopes = service.scopes(session, frame).await.unwrap();
    let scope = scopes
        .iter()
        .find(|scope| scope.name == name)
        .unwrap_or_else(|| panic!("no scope {name:?} in {scopes:?}"));
    service
        .variables(session, scope.variables_ref)
        .await
        .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn debugpy_is_listed_for_an_interpreter_that_has_it() {
    let Some((service, _, python)) = service() else {
        return;
    };
    let adapters = service.adapters(Some(&python));
    let debugpy = adapters
        .iter()
        .find(|adapter| adapter.id == "debugpy")
        .unwrap();
    assert!(debugpy.available, "{debugpy:?}");
    assert!(debugpy.detail.contains("debugpy "), "{debugpy:?}");
    assert_eq!(debugpy.languages, "Python");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn breakpoints_stepping_variables_and_output() {
    let Some((service, recorder, python)) = service() else {
        return;
    };
    let fixture = fixture();
    let script = text(&fixture.script);
    service
        .set_breakpoints(&script, vec![breakpoint(line("in add"))])
        .await
        .unwrap();
    let mut spec = spec(&fixture.script, &[]);
    // An empty adapter picks debugpy for a `.py` file.
    spec.adapter = String::new();
    let info = service
        .start(spec, Some(fixture.root.clone()), Some(python))
        .await
        .unwrap();
    assert_eq!(info.adapter, "debugpy");
    assert_eq!(info.state, SessionState::Starting);
    let id = info.id;

    let (next, stop) = recorder.wait_stopped(id, 0).await;
    assert_eq!(stop.reason, "breakpoint");
    assert_eq!(stop.line_in(&fixture.script), line("in add"));
    let thread = stop.thread.expect("a thread");
    let reported = recorder
        .breakpoints(id, &script)
        .expect("breakpoint statuses");
    assert!(reported[0].verified, "{reported:?}");
    assert_eq!(reported[0].line, line("in add"));

    let threads = service.threads(id).await.unwrap();
    assert!(
        threads
            .iter()
            .any(|t| t.id == thread && t.name == "MainThread"),
        "{threads:?}"
    );
    let stack = service.stack(id, thread).await.unwrap();
    let names: Vec<&str> = stack.iter().map(|frame| frame.name.as_str()).collect();
    assert_eq!(names, ["add", "main", "<module>"]);
    assert_eq!(stack[0].line, line("in add"));
    assert_eq!(stack[0].path.as_deref(), Some(script.as_str()));
    assert_eq!(stack[1].line, line("call add"));

    let arguments = scope(&service, id, stack[0].id, "Locals").await;
    assert_eq!(variable(&arguments, "a").value, "0");
    assert_eq!(variable(&arguments, "a").type_name.as_deref(), Some("int"));
    assert_eq!(variable(&arguments, "b").value, "0");

    let main_locals = scope(&service, id, stack[1].id, "Locals").await;
    assert_eq!(variable(&main_locals, "name").value, "'quark'");
    assert_eq!(variable(&main_locals, "total").value, "0");
    let items = variable(&main_locals, "items");
    assert_eq!(items.value, "[1, 2, 3]");
    assert_ne!(items.variables_ref, 0);
    let elements = service.variables(id, items.variables_ref).await.unwrap();
    assert_eq!(variable(&elements, "0").value, "1");
    assert_eq!(variable(&elements, "2").value, "3");
    assert_eq!(
        variable(&elements, "2").evaluate_name.as_deref(),
        Some("items[2]")
    );
    let point = variable(&main_locals, "point");
    assert_eq!(point.type_name.as_deref(), Some("Point"));
    let members = service.variables(id, point.variables_ref).await.unwrap();
    assert_eq!(variable(&members, "x").value, "3");
    assert_eq!(variable(&members, "y").value, "4");

    // Expressions.
    let sum = service
        .evaluate(id, Some(stack[0].id), "a + b", "watch")
        .await
        .unwrap();
    assert_eq!(
        (sum.result.as_str(), sum.type_name.as_deref()),
        ("0", Some("int"))
    );
    let hover = service
        .evaluate(id, Some(stack[1].id), "point.x", "hover")
        .await
        .unwrap();
    assert_eq!(hover.result, "3");
    let missing = service
        .evaluate(id, Some(stack[0].id), "nosuch", "repl")
        .await
        .unwrap_err();
    // The exception, not a whole traceback.
    assert_eq!(missing.message, "NameError: name 'nosuch' is not defined");

    // Step over, out, over the print, and into `add` again.
    service.step_over(id, thread).await.unwrap();
    let (next, stop) = recorder.wait_stopped(id, next).await;
    assert_eq!(stop.reason, "step");
    assert_eq!(stop.line_in(&fixture.script), line("return total"));
    let stack = service.stack(id, thread).await.unwrap();
    assert_eq!(
        variable(&scope(&service, id, stack[0].id, "Locals").await, "total").value,
        "0"
    );

    service.step_out(id, thread).await.unwrap();
    let (mut next, stop) = recorder.wait_stopped(id, next).await;
    assert_eq!(stop.line_in(&fixture.script), line("call add"));

    let mut steps = 0;
    while !recorder
        .output(id, OutputCategory::Stdout)
        .contains("total 0\n")
    {
        service.step_over(id, thread).await.unwrap();
        let (after, stop) = recorder.wait_stopped(id, next).await;
        next = after;
        stop.line_in(&fixture.script);
        steps += 1;
        assert!(steps < 6, "never got past the print");
    }
    assert_eq!(recorder.output(id, OutputCategory::Stdout), "total 0\n");

    let mut steps = 0;
    loop {
        let stack = service.stack(id, thread).await.unwrap();
        if stack[0].line == line("call add") && stack[0].name == "main" {
            break;
        }
        service.step_over(id, thread).await.unwrap();
        (next, _) = recorder.wait_stopped(id, next).await;
        steps += 1;
        assert!(steps < 8, "never reached the call again: {stack:#?}");
    }
    service.step_into(id, thread).await.unwrap();
    let (next, stop) = recorder.wait_stopped(id, next).await;
    assert_eq!(stop.line_in(&fixture.script), line("in add"));
    let stack = service.stack(id, thread).await.unwrap();
    assert_eq!(stack[0].name, "add");
    assert_eq!(
        variable(&scope(&service, id, stack[0].id, "Locals").await, "b").value,
        "1"
    );

    // The console runs statements: `a` becomes 40, so the sum is 41.
    service
        .evaluate(id, Some(stack[0].id), "a = 40", "repl")
        .await
        .unwrap();
    let stack = service.stack(id, thread).await.unwrap();
    assert_eq!(
        variable(&scope(&service, id, stack[0].id, "Locals").await, "a").value,
        "40"
    );

    service.set_breakpoints(&script, Vec::new()).await.unwrap();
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
    // Each line once: debugpy is told not to capture what Quark reads.
    assert_eq!(
        recorder.output(id, OutputCategory::Stdout),
        "total 0\ntotal 41\ntotal 43\nquark 3 7\n"
    );
    assert_eq!(recorder.output(id, OutputCategory::Stderr), "");
    assert!(recorder.errors(id).is_empty(), "{:?}", recorder.errors(id));
    assert!(service.sessions().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn input_reaches_the_program() {
    let Some((service, recorder, python)) = service() else {
        return;
    };
    let fixture = fixture();
    let id = service
        .start(
            spec(&fixture.script, &["read"]),
            Some(fixture.root.clone()),
            Some(python),
        )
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
async fn an_uncaught_exception_stops_the_program() {
    let Some((service, recorder, python)) = service() else {
        return;
    };
    let fixture = fixture();
    let id = service
        .start(
            spec(&fixture.script, &["raise"]),
            Some(fixture.root.clone()),
            Some(python),
        )
        .await
        .unwrap()
        .id;
    let (_, stop) = recorder.wait_stopped(id, 0).await;
    assert_eq!(stop.reason, "exception");
    assert_eq!(
        stop.description.as_deref(),
        Some("ValueError: uncaught boom")
    );
    assert_eq!(stop.line_in(&fixture.script), line("raises here"));
    service.resume(id, None).await.unwrap();
    let events = recorder.wait_ended(id).await;
    assert_well_formed(&events);
    assert_eq!(
        events[events.len() - 2],
        DebugEvent::Exited { code: Some(1) }
    );
    let stderr = recorder.output(id, OutputCategory::Stderr);
    assert!(stderr.contains("ValueError: uncaught boom"), "{stderr}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_on_entry_and_exit_codes() {
    let Some((service, recorder, python)) = service() else {
        return;
    };
    let fixture = fixture();
    let mut entry = spec(&fixture.script, &["exit3"]);
    entry.stop_on_entry = true;
    let id = service
        .start(entry, Some(fixture.root.clone()), Some(python))
        .await
        .unwrap()
        .id;
    let (next, stop) = recorder.wait_stopped(id, 0).await;
    assert_eq!(stop.reason, "entry");
    assert_eq!(stop.line_in(&fixture.script), line("first statement"));
    assert_eq!(recorder.output(id, OutputCategory::Stdout), "");
    service.resume(id, None).await.unwrap();
    // debugpy treats leaving with a failure code as an uncaught exception,
    // which is where the program is still alive to be looked at.
    let (_, stop) = recorder.wait_stopped(id, next).await;
    assert_eq!(stop.reason, "exception");
    assert_eq!(stop.description.as_deref(), Some("SystemExit: 3"));
    service.resume(id, stop.thread).await.unwrap();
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
async fn pausing_and_stopping_a_running_program() {
    let Some((service, recorder, python)) = service() else {
        return;
    };
    let fixture = fixture();
    let token = unique_token("debugpy-stop");
    let id = service
        .start(
            spec(&fixture.script, &["sleep", &token]),
            Some(fixture.root.clone()),
            Some(python),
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
    stop.line_in(&fixture.script);
    service.resume(id, stop.thread).await.unwrap();
    recorder
        .wait_for(id, next, "Running", |e| {
            matches!(e, DebugEvent::Running { .. })
        })
        .await;

    // The debuggee and debugpy's launcher both carry the token; the
    // adapter of this session is the one working in this test's directory.
    #[cfg(target_os = "linux")]
    let pids = {
        let mut pids = processes_with(&[&token]);
        assert!(
            pids.len() >= 2,
            "expected the launcher and the debuggee: {pids:?}"
        );
        let adapters: Vec<u32> = processes_with(&["debugpy.adapter"])
            .into_iter()
            .filter(|pid| {
                std::fs::read_link(format!("/proc/{pid}/cwd")).is_ok_and(|cwd| cwd == fixture.root)
            })
            .collect();
        assert!(!adapters.is_empty(), "the adapter was not found");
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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn large_lists_can_be_inspected() {
    let Some((service, recorder, python)) = service() else {
        return;
    };
    let fixture = fixture();
    let script = text(&fixture.script);
    service
        .set_breakpoints(&script, vec![breakpoint(line("big list"))])
        .await
        .unwrap();
    let id = service
        .start(
            spec(&fixture.script, &["big"]),
            Some(fixture.root.clone()),
            Some(python),
        )
        .await
        .unwrap()
        .id;
    let (_, stop) = recorder.wait_stopped(id, 0).await;
    let stack = service.stack(id, stop.thread.unwrap()).await.unwrap();
    let locals = scope(&service, id, stack[0].id, "Locals").await;
    let big = variable(&locals, "big");
    assert_ne!(big.variables_ref, 0);
    // debugpy shows the first hundred elements of a long list and puts the
    // rest behind a "more" entry; Quark passes that through. However the
    // list is presented, its last element can be reached.
    let mut pending = vec![big.variables_ref];
    let mut found = false;
    let mut fetched = 0;
    while let Some(reference) = pending.pop() {
        fetched += 1;
        assert!(fetched < 200, "too many levels");
        for child in service.variables(id, reference).await.unwrap() {
            if child.name == "999" && child.value == "999" {
                found = true;
            } else if (child.name == "more" || child.name.starts_with('['))
                && child.variables_ref != 0
            {
                pending.push(child.variables_ref);
            }
        }
    }
    assert!(found, "element 999 was not found");
    service.stop(id).await.unwrap();
    assert_well_formed(&recorder.events(id));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_module_can_be_debugged_by_name() {
    let Some((service, recorder, python)) = service() else {
        return;
    };
    let fixture = fixture();
    let package = fixture.root.join("pkgmod");
    std::fs::create_dir_all(&package).unwrap();
    std::fs::write(package.join("__init__.py"), "").unwrap();
    std::fs::write(
        package.join("tool.py"),
        "import sys\nprint('module ran with', sys.argv[1:])\n",
    )
    .unwrap();
    let mut spec = spec(Path::new("pkgmod.tool"), &["x"]);
    spec.cwd = Some(text(&fixture.root));
    let id = service
        .start(spec, Some(fixture.root.clone()), Some(python))
        .await
        .unwrap()
        .id;
    let events = recorder.wait_ended(id).await;
    assert_well_formed(&events);
    assert!(recorder.errors(id).is_empty(), "{:?}", recorder.errors(id));
    assert_eq!(
        recorder.output(id, OutputCategory::Stdout),
        "module ran with ['x']\n"
    );
    assert!(events.contains(&DebugEvent::Exited { code: Some(0) }));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_interpreter_without_debugpy_is_reported_with_advice() {
    let Some((service, recorder, with_debugpy)) = service() else {
        return;
    };
    let Some(system) = quark_proc::find("python3").or_else(|| quark_proc::find("python")) else {
        return;
    };
    if system == with_debugpy || succeeds(&system, &["-c", "import debugpy"]) {
        eprintln!("skipping: the system's Python has debugpy");
        return;
    }
    let fixture = fixture();
    let id = service
        .start(
            spec(&fixture.script, &[]),
            Some(fixture.root.clone()),
            Some(system.clone()),
        )
        .await
        .unwrap()
        .id;
    let events = recorder.wait_ended(id).await;
    assert_well_formed(&events);
    let errors = recorder.errors(id);
    assert_eq!(errors.len(), 1, "{errors:?}");
    assert!(errors[0].contains("debugpy is not installed"), "{errors:?}");
    assert!(errors[0].contains("-m pip install debugpy"), "{errors:?}");
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, DebugEvent::Running { .. } | DebugEvent::Exited { .. }))
    );
    let listed = service.adapters(Some(&system));
    let debugpy = listed
        .iter()
        .find(|adapter| adapter.id == "debugpy")
        .unwrap();
    assert!(!debugpy.available);
    assert!(
        debugpy.detail.contains("pip install debugpy"),
        "{debugpy:?}"
    );

    // An interpreter that does not exist at all.
    let id = service
        .start(
            spec(&fixture.script, &[]),
            Some(fixture.root.clone()),
            Some(PathBuf::from("/no/such/python")),
        )
        .await
        .unwrap()
        .id;
    recorder.wait_ended(id).await;
    assert!(
        recorder.errors(id)[0].contains("does not exist"),
        "{:?}",
        recorder.errors(id)
    );
    assert_eq!(
        service.threads(id).await.unwrap_err().kind,
        ErrorKind::NotFound
    );
}

/// A service that is dropped without `shutdown()` still leaves no process
/// behind: not debugpy, not its launcher, and not the program the launcher
/// started, which nobody else would stop.
#[cfg(target_os = "linux")]
#[test]
fn nothing_survives_a_service_that_goes_away_without_shutting_down() {
    let Some(python) = python().cloned() else {
        return;
    };
    let runtime = own_runtime();
    let recorder = Recorder::new();
    let fixture = fixture();
    let token = unique_token("debugpy-drop");
    let (id, pids) = runtime.block_on(async {
        let service = DebugService::new(recorder.clone(), tokio::runtime::Handle::current());
        let id = service
            .start(
                spec(&fixture.script, &["sleep", &token]),
                Some(fixture.root.clone()),
                Some(python),
            )
            .await
            .unwrap()
            .id;
        recorder
            .wait_output(id, OutputCategory::Stdout, "sleeping\n")
            .await;
        let pids = processes_with(&[&token]);
        assert!(
            pids.len() >= 2,
            "expected the launcher and the debuggee: {pids:?}"
        );
        (id, pids)
    });
    drop(runtime);
    assert_gone_blocking(&pids, "after the runtime went away");
    assert_eq!(recorder.events(id).last(), Some(&DebugEvent::Ended));
}
