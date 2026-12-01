// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! The test explorer: finding tests without running anything, then running
//! the selected ones and reporting each result.
//!
//! Discovery is static: Rust and Go sources are scanned lexically, Python
//! and JavaScript/TypeScript test files are analysed by `quark-analysis`.
//! Running groups the selected tests into as few runner invocations as
//! possible — `cargo test` per target, `go test` per package,
//! `pytest`/`unittest` per project, `bun test`/`vitest`/`jest`/`node --test`
//! per package — and maps the runners' reports back to the tests of the
//! tree.

use std::{
    collections::{BTreeMap, HashMap},
    io::{BufRead, BufReader, Read},
    path::{Path, PathBuf},
    process::Stdio,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU32, Ordering},
        mpsc,
    },
    time::Instant,
};

use parking_lot::Mutex;
use quark_protocol::{
    Language, Result,
    events::{self, EventSink},
    lang::{RunnableKind, RunnableSite},
    testing::{TestEvent, TestNode, TestNodeKind, TestOutput, TestRunSummary, TestState},
};

use crate::{
    Env, RunContext, go, js, python,
    rust::{self, cargo::TargetKind},
    tools::{self, Tools},
    util,
};

/// Separates the parts of a test id.
const SEP: char = '\u{1f}';
/// Source files larger than this are not scanned.
const MAX_SOURCE_BYTES: u64 = 2 * 1024 * 1024;

fn id(parts: &[&str]) -> String {
    parts.join(&SEP.to_string())
}

fn files_under(root: &Path, keep: impl Fn(&Path) -> bool) -> Vec<PathBuf> {
    let mut files: Vec<PathBuf> = ignore::WalkBuilder::new(root)
        .hidden(false)
        .filter_entry(|entry| {
            let name = entry.file_name().to_string_lossy();
            !rust::tasks::SKIPPED_DIRS.contains(&name.as_ref()) && name != ".git"
        })
        .build()
        .flatten()
        .filter(|entry| entry.file_type().is_some_and(|kind| kind.is_file()))
        .map(ignore::DirEntry::into_path)
        .filter(|path| keep(path))
        .collect();
    files.sort();
    files
}

/// Nest sites (in source order, each with its path of enclosing suites)
/// into a tree below a file node.
fn nest(
    file_node: &mut TestNode,
    sites: &[RunnableSite],
    runner: &str,
    path: &Path,
    leaf_id: impl Fn(&[String]) -> String,
) {
    for site in sites
        .iter()
        .filter(|site| matches!(site.kind, RunnableKind::Test | RunnableKind::Bench))
    {
        let mut parent = &mut *file_node;
        let (name, suites) = match site.test_path.split_last() {
            Some(split) => split,
            None => continue,
        };
        for (depth, suite) in suites.iter().enumerate() {
            let suite_id = format!(
                "{}{SEP}suite{SEP}{}",
                parent_file_id(path),
                site.test_path[..=depth].join("::")
            );
            let position = parent
                .children
                .iter()
                .position(|child| child.id == suite_id);
            let index = match position {
                Some(index) => index,
                None => {
                    parent.children.push(TestNode {
                        id: suite_id,
                        label: suite.clone(),
                        kind: TestNodeKind::Suite,
                        runner: runner.to_owned(),
                        path: Some(util::path_str(path)),
                        range: None,
                        children: Vec::new(),
                    });
                    parent.children.len() - 1
                }
            };
            parent = &mut parent.children[index];
        }
        if site.is_suite {
            let suite_id = format!(
                "{}{SEP}suite{SEP}{}",
                parent_file_id(path),
                site.test_path.join("::")
            );
            match parent
                .children
                .iter_mut()
                .find(|child| child.id == suite_id)
            {
                Some(existing) => existing.range = Some(site.range),
                None => parent.children.push(TestNode {
                    id: suite_id,
                    label: name.clone(),
                    kind: TestNodeKind::Suite,
                    runner: runner.to_owned(),
                    path: Some(util::path_str(path)),
                    range: Some(site.range),
                    children: Vec::new(),
                }),
            }
        } else {
            parent.children.push(TestNode {
                id: leaf_id(&site.test_path),
                label: name.clone(),
                kind: TestNodeKind::Test,
                runner: runner.to_owned(),
                path: Some(util::path_str(path)),
                range: Some(site.range),
                children: Vec::new(),
            });
        }
    }
}

fn parent_file_id(path: &Path) -> String {
    format!("file{SEP}{}", util::path_str(path))
}

fn file_node(path: &Path, base: &Path, runner: &str) -> TestNode {
    TestNode {
        id: parent_file_id(path),
        label: util::display_path(path, base),
        kind: TestNodeKind::File,
        runner: runner.to_owned(),
        path: Some(util::path_str(path)),
        range: None,
        children: Vec::new(),
    }
}

fn project_node(
    label: String,
    key: &str,
    runner: &str,
    path: &Path,
    children: Vec<TestNode>,
) -> TestNode {
    TestNode {
        id: format!("project{SEP}{key}"),
        label,
        kind: TestNodeKind::Project,
        runner: runner.to_owned(),
        path: Some(util::path_str(path)),
        range: None,
        children,
    }
}

/// The test tree of the workspace: project → file → suite → test.
/// Nothing is compiled or executed to build it.
pub fn discover_tests(ctx: &RunContext) -> Result<Vec<TestNode>> {
    let tools = Tools::system();
    Ok(discover(Env { ctx, tools: &tools }))
}

pub(crate) fn discover(env: Env<'_>) -> Vec<TestNode> {
    let root = env.root();
    let mut projects = Vec::new();

    // ---- Rust: one project per package ------------------------------------
    let workspaces = rust::tasks::workspaces(env);
    for workspace in &workspaces {
        for package in &workspace.packages {
            let mut files = Vec::new();
            for path in files_under(&package.dir, |path| util::extension(path) == "rs") {
                // A nested package's files belong to that package.
                let nested = workspace.packages.iter().any(|other| {
                    other.manifest != package.manifest
                        && other.dir.starts_with(&package.dir)
                        && path.starts_with(&other.dir)
                });
                if nested {
                    continue;
                }
                let Some(text) = util::read_text(&path, MAX_SOURCE_BYTES) else {
                    continue;
                };
                if !text.contains("#[") {
                    continue;
                }
                let sites = crate::rust_runnable_sites(&text);
                if !sites
                    .iter()
                    .any(|site| site.kind == RunnableKind::Test || site.kind == RunnableKind::Bench)
                {
                    continue;
                }
                let single = [Arc::clone(workspace)];
                let Some(located) = rust::tasks::locate(&single, &path) else {
                    continue;
                };
                if located.owner.package.manifest != package.manifest {
                    continue;
                }
                let manifest = util::path_str(&package.manifest);
                let target = located.owner.target;
                let module = located.module.clone();
                let mut node = file_node(&path, &package.dir, "cargo");
                nest(&mut node, &sites, "cargo", &path, |test_path| {
                    let full: Vec<&str> =
                        module.iter().chain(test_path).map(String::as_str).collect();
                    id(&[
                        "rust",
                        &manifest,
                        target.kind.as_str(),
                        &target.name,
                        &full.join("::"),
                    ])
                });
                if !node.children.is_empty() {
                    files.push(node);
                }
            }
            if !files.is_empty() {
                projects.push(project_node(
                    package.name.clone(),
                    &util::path_str(&package.manifest),
                    "cargo",
                    &package.dir,
                    files,
                ));
            }
        }
    }

    // ---- Go: one project per module -----------------------------------------
    let mut go_modules: BTreeMap<PathBuf, Vec<TestNode>> = BTreeMap::new();
    for path in files_under(root, go::is_test_file) {
        let Some(text) = util::read_text(&path, MAX_SOURCE_BYTES) else {
            continue;
        };
        // Benchmarks are run from the code, not from the explorer: they
        // measure, and pass or fail nothing.
        let sites: Vec<RunnableSite> = crate::go_runnable_sites(&text, true)
            .into_iter()
            .filter(|site| site.kind == RunnableKind::Test)
            .collect();
        if sites.is_empty() {
            continue;
        }
        // Test files outside a module are run where they are.
        let Some(dir) =
            go::module_dir_for(env, &path).or_else(|| path.parent().map(Path::to_path_buf))
        else {
            continue;
        };
        let file = util::path_str(&path);
        let mut node = file_node(&path, &dir, go::SOURCE);
        nest(&mut node, &sites, go::SOURCE, &path, |test_path| {
            id(&["go", &file, &test_path.join("/")])
        });
        go_modules.entry(dir).or_default().push(node);
    }
    for (dir, files) in go_modules {
        projects.push(project_node(
            go::module_name(&dir),
            &format!("go:{}", util::path_str(&dir)),
            go::SOURCE,
            &dir,
            files,
        ));
    }

    // ---- Python and JavaScript: by project directory ------------------------------
    let read_sites = |path: &Path, language: Language| -> Vec<RunnableSite> {
        let Some(text) = util::read_text(path, MAX_SOURCE_BYTES) else {
            return Vec::new();
        };
        (env.ctx.sites)(&quark_analysis::Source {
            path,
            text: &text,
            language,
            root: Some(root),
        })
    };
    let mut python_projects: BTreeMap<PathBuf, Vec<TestNode>> = BTreeMap::new();
    let mut js_projects: BTreeMap<(PathBuf, js::JsRunner), Vec<TestNode>> = BTreeMap::new();
    for path in files_under(root, |path| {
        util::extension(path) == "py" || js::is_js_file(path)
    }) {
        if util::extension(&path) == "py" {
            let in_tests_dir = path.strip_prefix(root).is_ok_and(|relative| {
                relative.parent().is_some_and(|parent| {
                    parent
                        .components()
                        .any(|part| part.as_os_str() == "tests" || part.as_os_str() == "test")
                })
            });
            if !python::is_test_file_name(&util::file_name(&path)) && !in_tests_dir {
                continue;
            }
            let dir = python::project_dir_for(env, &path);
            let file = util::path_str(&path);
            let mut node = file_node(&path, &dir, "pytest");
            nest(
                &mut node,
                &read_sites(&path, Language::Python),
                "pytest",
                &path,
                |test_path| id(&["py", &file, &test_path.join("::")]),
            );
            if !node.children.is_empty() {
                python_projects.entry(dir).or_default().push(node);
            }
        } else if js::is_test_file(&path) {
            let dir = js::project_dir_for(env, &path);
            let text = util::read_text(&path, MAX_SOURCE_BYTES);
            let runner = js::test_runner(env, text.as_deref(), &dir);
            let file = util::path_str(&path);
            let mut node = file_node(&path, &dir, runner.as_str());
            nest(
                &mut node,
                &read_sites(&path, Language::from_path(&file)),
                runner.as_str(),
                &path,
                |test_path| id(&["js", &file, &test_path.join(" > ")]),
            );
            if !node.children.is_empty() {
                js_projects.entry((dir, runner)).or_default().push(node);
            }
        }
    }
    for (dir, files) in python_projects {
        let python = python::python_or_default(env, &dir);
        let runner = python::test_runner(env, &dir, &python);
        let mut files = files;
        for file in &mut files {
            set_runner(file, runner.as_str());
        }
        projects.push(project_node(
            python::project_name(&dir),
            &format!("py:{}", util::path_str(&dir)),
            runner.as_str(),
            &dir,
            files,
        ));
    }
    for ((dir, runner), files) in js_projects {
        let name = js::read_package(&dir)
            .and_then(|package| package.name.clone())
            .filter(|name| !name.is_empty())
            .unwrap_or_else(|| util::file_name(&dir));
        projects.push(project_node(
            name,
            &format!("js:{}:{}", runner.as_str(), util::path_str(&dir)),
            runner.as_str(),
            &dir,
            files,
        ));
    }
    projects
}

fn set_runner(node: &mut TestNode, runner: &str) {
    node.runner = runner.to_owned();
    for child in &mut node.children {
        set_runner(child, runner);
    }
}

/// The tests (leaves) selected by `ids`: a selected node selects
/// everything below it; no ids selects everything.
fn selected(tree: &[TestNode], ids: &[String]) -> Vec<TestNode> {
    fn walk(node: &TestNode, ids: &[String], inherited: bool, out: &mut Vec<TestNode>) {
        let chosen = inherited || ids.is_empty() || ids.contains(&node.id);
        if node.kind == TestNodeKind::Test {
            if chosen {
                out.push(TestNode {
                    children: Vec::new(),
                    ..node.clone()
                });
            }
            return;
        }
        for child in &node.children {
            walk(child, ids, chosen && !ids.is_empty(), out);
        }
    }
    let mut out = Vec::new();
    for node in tree {
        walk(node, ids, false, &mut out);
    }
    out
}

/// One runner invocation and the tests it is expected to report.
struct Batch {
    program: String,
    args: Vec<String>,
    cwd: PathBuf,
    kind: BatchKind,
    /// Test ids with what identifies each in the runner's report.
    tests: Vec<(String, Vec<String>)>,
    /// Where the runner writes its JUnit report, when it does.
    report: Option<PathBuf>,
}

#[derive(Clone, Copy, PartialEq)]
enum BatchKind {
    Cargo,
    /// `go test -json`: every line of the output is an event.
    Go,
    Pytest,
    Unittest,
    JsJunit,
    /// Only the exit code is known.
    ExitCode,
}

/// A test's result as a runner reported it.
#[derive(Debug, Clone, PartialEq)]
struct Case {
    /// How the runner names the test, most specific part last.
    names: Vec<String>,
    state: TestState,
    duration_ms: Option<u64>,
    message: Option<String>,
}

/// Runs tests and reports results as events.
pub struct TestRunner {
    events: Arc<dyn EventSink>,
    next_id: AtomicU32,
    cancels: Arc<Mutex<HashMap<u32, Arc<Cancel>>>>,
}

#[derive(Default)]
struct Cancel {
    flag: AtomicBool,
    pid: Mutex<Option<u32>>,
}

impl TestRunner {
    pub fn new(events: Arc<dyn EventSink>) -> TestRunner {
        TestRunner {
            events,
            next_id: AtomicU32::new(1),
            cancels: Arc::default(),
        }
    }

    /// Run the nodes with these ids (a project, file or suite id runs
    /// everything below it; no ids runs everything). Returns the run id at
    /// once; progress arrives as [`events::TEST_EVENT`],
    /// [`events::TEST_OUTPUT`] and finally [`events::TEST_RUN_FINISHED`].
    pub fn run(&self, ctx: &RunContext, tree: &[TestNode], ids: &[String]) -> Result<u32> {
        let run_id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let tests = selected(tree, ids);
        let cancel = Arc::new(Cancel::default());
        self.cancels.lock().insert(run_id, Arc::clone(&cancel));
        let (events, cancels, ctx) = (
            Arc::clone(&self.events),
            Arc::clone(&self.cancels),
            ctx.clone(),
        );
        let spawned = std::thread::Builder::new()
            .name("quark-tests".into())
            .spawn(move || {
                let tools = Tools::system();
                let summary = execute(
                    Env {
                        ctx: &ctx,
                        tools: &tools,
                    },
                    run_id,
                    tests,
                    events.as_ref(),
                    &cancel,
                );
                cancels.lock().remove(&run_id);
                events::emit(events.as_ref(), events::TEST_RUN_FINISHED, &summary);
            });
        if let Err(error) = spawned {
            self.cancels.lock().remove(&run_id);
            return Err(error.into());
        }
        Ok(run_id)
    }

    /// Stop a run: the runner's process tree is killed and the tests that
    /// had not reported are marked skipped.
    pub fn cancel(&self, run_id: u32) -> Result<()> {
        if let Some(cancel) = self.cancels.lock().get(&run_id) {
            cancel.flag.store(true, Ordering::Release);
            if let Some(pid) = *cancel.pid.lock() {
                quark_proc::kill_tree(pid);
            }
        }
        Ok(())
    }
}

fn parts(test_id: &str) -> Vec<&str> {
    test_id.split(SEP).collect()
}

/// Group the selected tests into runner invocations.
fn batches(env: Env<'_>, tests: &[TestNode], scratch: &Path) -> Vec<Batch> {
    let mut out: Vec<Batch> = Vec::new();
    // Rust: by manifest and target.
    /// Tests of one file-based runner: id, file, name.
    type Picked = Vec<(String, PathBuf, String)>;
    /// A Cargo target: manifest, kind, name.
    type CargoTarget = (String, String, String);
    let mut cargo: BTreeMap<CargoTarget, Vec<(String, String)>> = BTreeMap::new();
    let mut py: BTreeMap<PathBuf, Picked> = BTreeMap::new();
    let mut js: BTreeMap<(PathBuf, js::JsRunner), Picked> = BTreeMap::new();
    // Go: by package, which is a directory.
    let mut go_packages: BTreeMap<PathBuf, Vec<(String, String)>> = BTreeMap::new();
    for test in tests {
        match parts(&test.id).as_slice() {
            ["go", file, name] => {
                if let Some(dir) = Path::new(file).parent() {
                    go_packages
                        .entry(dir.to_path_buf())
                        .or_default()
                        .push((test.id.clone(), (*name).to_owned()));
                }
            }
            ["rust", manifest, kind, target, path] => {
                cargo
                    .entry((
                        (*manifest).to_owned(),
                        (*kind).to_owned(),
                        (*target).to_owned(),
                    ))
                    .or_default()
                    .push((test.id.clone(), (*path).to_owned()));
            }
            ["py", file, path] => {
                let file = PathBuf::from(file);
                py.entry(python::project_dir_for(env, &file))
                    .or_default()
                    .push((test.id.clone(), file, (*path).to_owned()));
            }
            ["js", file, title] => {
                let file = PathBuf::from(file);
                let dir = js::project_dir_for(env, &file);
                let runner = js::JsRunner::parse(&test.runner).unwrap_or(js::JsRunner::Node);
                js.entry((dir, runner)).or_default().push((
                    test.id.clone(),
                    file,
                    (*title).to_owned(),
                ));
            }
            _ => {}
        }
    }
    for ((manifest, kind, target), list) in cargo {
        let mut args = vec![
            "test".to_owned(),
            "--manifest-path".to_owned(),
            manifest.clone(),
        ];
        if let Some(kind) = TargetKind::parse(&kind) {
            args.extend(rust::cargo::select_args(kind, &target));
        }
        args.push("--".to_owned());
        args.push("--color".to_owned());
        args.push("never".to_owned());
        // A few tests are named exactly; many run as the whole target.
        if list.len() <= 24 {
            args.extend(list.iter().map(|(_, path)| path.clone()));
        }
        let cwd = Path::new(&manifest)
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| env.root().to_path_buf());
        out.push(Batch {
            program: "cargo".to_owned(),
            args,
            cwd,
            kind: BatchKind::Cargo,
            tests: list
                .into_iter()
                .map(|(test_id, path)| (test_id, path.split("::").map(str::to_owned).collect()))
                .collect(),
            report: None,
        });
    }
    for (dir, list) in go_packages {
        let names: Vec<String> = list.iter().map(|(_, name)| name.clone()).collect();
        out.push(Batch {
            program: "go".to_owned(),
            args: go::json_test_args(&names),
            cwd: dir,
            kind: BatchKind::Go,
            tests: list
                .into_iter()
                .map(|(test_id, name)| (test_id, vec![name]))
                .collect(),
            report: None,
        });
    }
    for (index, (dir, list)) in py.into_iter().enumerate() {
        let (program, mut args) = python::python_or_default(env, &dir);
        let runner = python::test_runner(env, &dir, &(program.clone(), args.clone()));
        let tests: Vec<(String, Vec<String>)> = list
            .iter()
            .map(|(test_id, file, path)| {
                let mut names = vec![util::file_name(file).trim_end_matches(".py").to_owned()];
                names.extend(path.split("::").map(str::to_owned));
                (test_id.clone(), names)
            })
            .collect();
        match runner {
            python::PyRunner::Pytest => {
                let report = scratch.join(format!("pytest-{index}.xml"));
                args.extend(
                    [
                        "-m",
                        "pytest",
                        "-q",
                        "--no-header",
                        "-p",
                        "no:cacheprovider",
                    ]
                    .map(str::to_owned),
                );
                args.push(format!("--junitxml={}", report.display()));
                for (_, file, path) in &list {
                    args.push(format!("{}::{path}", python::pytest_path(file, &dir)));
                }
                out.push(Batch {
                    program,
                    args,
                    cwd: dir,
                    kind: BatchKind::Pytest,
                    tests,
                    report: Some(report),
                });
            }
            python::PyRunner::Unittest => {
                args.extend(["-m", "unittest", "-v"].map(str::to_owned));
                for (_, file, path) in &list {
                    if let Some(module) = python::unittest_module(file, &dir) {
                        args.push(format!("{}.{}", module.dotted, path.replace("::", ".")));
                    }
                }
                out.push(Batch {
                    program,
                    args,
                    cwd: dir,
                    kind: BatchKind::Unittest,
                    tests,
                    report: None,
                });
            }
        }
    }
    for (index, ((dir, runner), list)) in js.into_iter().enumerate() {
        let (program, mut args) = js::runner_command(env, runner, &dir);
        let mut files: Vec<&PathBuf> = list.iter().map(|(_, file, _)| file).collect();
        files.sort();
        files.dedup();
        let report = scratch.join(format!("js-{index}.xml"));
        let kind = match runner {
            js::JsRunner::Bun => {
                args.push("--reporter=junit".to_owned());
                args.push(format!("--reporter-outfile={}", report.display()));
                BatchKind::JsJunit
            }
            js::JsRunner::Node => {
                args.push("--test-reporter=junit".to_owned());
                args.push(format!("--test-reporter-destination={}", report.display()));
                BatchKind::JsJunit
            }
            js::JsRunner::Vitest => {
                args.push("--reporter=junit".to_owned());
                args.push(format!("--outputFile={}", report.display()));
                BatchKind::JsJunit
            }
            js::JsRunner::Jest => BatchKind::ExitCode,
        };
        for file in files {
            args.extend(js::file_args(runner, &util::arg_path(file, &dir)));
        }
        out.push(Batch {
            program,
            args,
            cwd: dir,
            kind,
            tests: list
                .into_iter()
                .map(|(test_id, _, title)| {
                    (test_id, title.split(" > ").map(str::to_owned).collect())
                })
                .collect(),
            report: (kind == BatchKind::JsJunit).then_some(report),
        });
    }
    out
}

fn execute(
    env: Env<'_>,
    run_id: u32,
    tests: Vec<TestNode>,
    events: &dyn EventSink,
    cancel: &Cancel,
) -> TestRunSummary {
    let started = Instant::now();
    let report =
        |test_id: &str, state: TestState, duration_ms: Option<u64>, message: Option<String>| {
            events::emit(
                events,
                events::TEST_EVENT,
                &TestEvent {
                    run_id,
                    test_id: test_id.to_owned(),
                    state,
                    duration_ms,
                    message,
                },
            );
        };
    for test in &tests {
        report(&test.id, TestState::Queued, None, None);
    }
    let mut summary = TestRunSummary {
        run_id,
        passed: 0,
        failed: 0,
        skipped: 0,
        errored: 0,
        duration_ms: 0,
        cancelled: false,
    };
    let scratch = tempfile::tempdir().ok();
    let scratch_path = scratch
        .as_ref()
        .map_or_else(std::env::temp_dir, |dir| dir.path().to_path_buf());

    for batch in batches(env, &tests, &scratch_path) {
        let mut finish =
            |test_id: &str, state: TestState, duration_ms: Option<u64>, message: Option<String>| {
                match state {
                    TestState::Passed => summary.passed += 1,
                    TestState::Failed => summary.failed += 1,
                    TestState::Skipped => summary.skipped += 1,
                    TestState::Errored => summary.errored += 1,
                    TestState::Queued | TestState::Running => {}
                }
                report(test_id, state, duration_ms, message);
            };
        if cancel.flag.load(Ordering::Acquire) {
            for (test_id, _) in &batch.tests {
                finish(test_id, TestState::Skipped, None, None);
            }
            continue;
        }
        if env.tools.find(&batch.program).is_none() && !Path::new(&batch.program).is_absolute() {
            let hint = tools::missing_tool(&batch.program).message;
            for (test_id, _) in &batch.tests {
                finish(test_id, TestState::Errored, None, Some(hint.clone()));
            }
            continue;
        }
        for (test_id, _) in &batch.tests {
            report(test_id, TestState::Running, None, None);
        }
        let (output, exit_code) = run_batch(&batch, run_id, events, cancel);
        // What the runner said, as it was shown: Go's report is JSON, which
        // nobody reads.
        let mut shown = None;
        let cases = match batch.kind {
            BatchKind::Cargo => parse_libtest(&output),
            BatchKind::Go => {
                let (cases, text) = parse_go_json(&output);
                shown = Some(text);
                cases
            }
            BatchKind::Unittest => parse_unittest(&output),
            BatchKind::Pytest | BatchKind::JsJunit => batch
                .report
                .as_deref()
                .and_then(|path| std::fs::read_to_string(path).ok())
                .map(|xml| parse_junit(&xml))
                .unwrap_or_default(),
            BatchKind::ExitCode => Vec::new(),
        };
        let cancelled = cancel.flag.load(Ordering::Acquire);
        for (test_id, names) in &batch.tests {
            let matching: Vec<&Case> = cases
                .iter()
                .filter(|case| case_matches(case, names, batch.kind))
                .collect();
            if matching.is_empty() {
                // Nothing was reported for this test.
                let (state, message) = if cancelled {
                    (TestState::Skipped, None)
                } else if batch.kind == BatchKind::ExitCode {
                    match exit_code {
                        Some(0) => (TestState::Passed, None),
                        _ => (
                            TestState::Failed,
                            Some("The test run failed; see the output for details.".to_owned()),
                        ),
                    }
                } else if exit_code == Some(0) {
                    (
                        TestState::Skipped,
                        Some("The runner did not report this test.".to_owned()),
                    )
                } else {
                    let said = shown.as_deref().unwrap_or(&output);
                    (TestState::Errored, Some(util::cap_tail(said, 4000)))
                };
                finish(test_id, state, None, message);
                continue;
            }
            // A parametrised test is one node with several cases.
            let worst = [
                TestState::Errored,
                TestState::Failed,
                TestState::Passed,
                TestState::Skipped,
            ]
            .into_iter()
            .find(|state| matching.iter().any(|case| case.state == *state))
            .unwrap_or(TestState::Passed);
            let duration: u64 = matching.iter().filter_map(|case| case.duration_ms).sum();
            let message = matching
                .iter()
                .find(|case| case.state == worst)
                .and_then(|case| case.message.clone());
            finish(test_id, worst, (duration > 0).then_some(duration), message);
        }
    }
    summary.duration_ms = started.elapsed().as_millis() as u64;
    summary.cancelled = cancel.flag.load(Ordering::Acquire);
    summary
}

/// Whether a reported case is the test identified by `names`.
fn case_matches(case: &Case, names: &[String], kind: BatchKind) -> bool {
    let Some(wanted) = names.last() else {
        return false;
    };
    let Some(reported) = case.names.last() else {
        return false;
    };
    match kind {
        // A test of a Go package is its name and nothing else.
        BatchKind::Go => case.names == names,
        BatchKind::Cargo => {
            let full = names.join("::");
            let reported = case.names.join("::");
            // Cases of a parametrised test are named `<test>::<case>`.
            reported == full || reported.starts_with(&format!("{full}::"))
        }
        BatchKind::Pytest | BatchKind::Unittest => {
            let base = reported.split('[').next().unwrap_or(reported);
            if base != wanted {
                return false;
            }
            // Module and classes must agree where the report has them.
            let context = case.names[..case.names.len() - 1].join(".");
            names[..names.len() - 1]
                .iter()
                .all(|part| context.is_empty() || context.split('.').any(|piece| piece == part))
        }
        BatchKind::JsJunit | BatchKind::ExitCode => {
            let joined = names.join(" > ");
            let context = case.names[..case.names.len() - 1].join(" ");
            *reported == joined
                || reported.ends_with(&format!(" > {wanted}"))
                || reported.ends_with(&format!(" {wanted}"))
                    && names.len() > 1
                    && reported.contains(names[names.len() - 2].as_str())
                || (reported == wanted
                    && names[..names.len() - 1].last().is_none_or(|parent| {
                        context.is_empty() || context.contains(parent.as_str())
                    }))
        }
    }
}

/// Run one batch to completion, forwarding its output as it arrives.
fn run_batch(
    batch: &Batch,
    run_id: u32,
    events: &dyn EventSink,
    cancel: &Cancel,
) -> (String, Option<i32>) {
    let mut command = quark_proc::command(&batch.program);
    command
        .args(&batch.args)
        .current_dir(&batch.cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    command
        .env("CARGO_TERM_COLOR", "never")
        .env("NO_COLOR", "1")
        .env("PYTHONUNBUFFERED", "1");
    events::emit(
        events,
        events::TEST_OUTPUT,
        &TestOutput {
            run_id,
            text: format!(
                "$ {}\n",
                crate::spec::command_line(&batch.program, &batch.args)
            ),
        },
    );
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(error) => return (format!("Could not start {}: {error}", batch.program), None),
    };
    *cancel.pid.lock() = Some(child.id());
    let (tx, rx) = mpsc::channel::<String>();
    let mut readers = Vec::new();
    let mut pipe = |stream: Option<Box<dyn Read + Send>>| {
        if let Some(stream) = stream {
            let tx = tx.clone();
            readers.push(std::thread::spawn(move || {
                let mut reader = BufReader::new(stream);
                let mut line = Vec::new();
                while reader
                    .read_until(b'\n', &mut line)
                    .is_ok_and(|read| read > 0)
                {
                    if tx
                        .send(String::from_utf8_lossy(&line).into_owned())
                        .is_err()
                    {
                        break;
                    }
                    line.clear();
                }
            }));
        }
    };
    pipe(
        child
            .stdout
            .take()
            .map(|stream| Box::new(stream) as Box<dyn Read + Send>),
    );
    pipe(
        child
            .stderr
            .take()
            .map(|stream| Box::new(stream) as Box<dyn Read + Send>),
    );
    drop(tx);
    let mut output = String::new();
    for line in rx {
        let clean = util::strip_ansi(&line).into_owned();
        // An event of `go test -json` is shown as what it printed, if it
        // printed anything; the report itself is kept whole for reading
        // the results from.
        let shown = match (batch.kind, go::TestEvent::parse(&clean)) {
            (BatchKind::Go, Some(event)) => event.printed().unwrap_or_default().to_owned(),
            _ => clean.clone(),
        };
        if !shown.is_empty() {
            events::emit(
                events,
                events::TEST_OUTPUT,
                &TestOutput {
                    run_id,
                    text: shown,
                },
            );
        }
        output.push_str(&clean);
    }
    for reader in readers {
        let _ = reader.join();
    }
    let exit_code = child.wait().ok().and_then(|status| status.code());
    *cancel.pid.lock() = None;
    (output, exit_code)
}

/// Results from `go test -json`, and what the run printed as text.
///
/// Every test reports `pass`, `fail` or `skip` with the time it took. What a
/// test printed comes as events of its own, a subtest's under the subtest's
/// name (`TestParse/empty`): it is collected by the test at the top, whose
/// failure it explains.
fn parse_go_json(output: &str) -> (Vec<Case>, String) {
    let mut cases: Vec<Case> = Vec::new();
    let mut said: HashMap<String, String> = HashMap::new();
    let mut text = String::new();
    for line in output.lines() {
        let Some(event) = go::TestEvent::parse(line) else {
            // The tools themselves, in words.
            text.push_str(line);
            text.push('\n');
            continue;
        };
        if let Some(printed) = event.printed() {
            text.push_str(printed);
        }
        let Some(name) = event.test.as_deref() else {
            continue;
        };
        let top = name.split('/').next().unwrap_or(name);
        if let Some(printed) = event.printed() {
            // `=== RUN`, `=== PAUSE` and `=== CONT` say nothing about why.
            if !printed.trim_start().starts_with("=== ") {
                said.entry(top.to_owned()).or_default().push_str(printed);
            }
            continue;
        }
        if name != top {
            continue;
        }
        let state = match event.action.as_str() {
            "pass" => TestState::Passed,
            "fail" => TestState::Failed,
            "skip" => TestState::Skipped,
            _ => continue,
        };
        cases.push(Case {
            names: vec![name.to_owned()],
            state,
            duration_ms: event
                .elapsed
                .filter(|seconds| seconds.is_finite() && *seconds > 0.0)
                .map(|seconds| (seconds * 1000.0).round() as u64),
            message: None,
        });
    }
    for case in &mut cases {
        if case.state != TestState::Passed {
            case.message = case
                .names
                .first()
                .and_then(|name| said.get(name))
                .map(|text| text.trim_end().to_owned())
                .filter(|text| !text.is_empty());
        }
    }
    (cases, text)
}

/// Results from libtest's human-readable output.
fn parse_libtest(output: &str) -> Vec<Case> {
    let mut cases: Vec<Case> = Vec::new();
    let mut failure: Option<(String, String)> = None;
    let mut messages: HashMap<String, String> = HashMap::new();
    for line in output.lines() {
        if let Some(rest) = line.strip_prefix("---- ") {
            if let Some((name, text)) = failure.take() {
                messages.insert(name, text);
            }
            if let Some(name) = rest
                .strip_suffix(" stdout ----")
                .or_else(|| rest.strip_suffix(" stderr ----"))
            {
                failure = Some((name.to_owned(), String::new()));
            }
            continue;
        }
        if let Some((name, text)) = failure.as_mut() {
            if line == "failures:" || line.starts_with("test result:") {
                messages.insert(std::mem::take(name), std::mem::take(text));
                failure = None;
            } else {
                text.push_str(line);
                text.push('\n');
                continue;
            }
        }
        let Some(rest) = line.strip_prefix("test ") else {
            continue;
        };
        let Some((name, status)) = rest.rsplit_once(" ... ") else {
            continue;
        };
        let name = name.split(" - ").next().unwrap_or(name).trim();
        let state = match status.trim() {
            "ok" => TestState::Passed,
            status if status.starts_with("FAILED") => TestState::Failed,
            status if status.starts_with("ignored") => TestState::Skipped,
            status if status.starts_with("bench") => TestState::Passed,
            _ => continue,
        };
        cases.push(Case {
            names: name.split("::").map(str::to_owned).collect(),
            state,
            duration_ms: None,
            message: None,
        });
    }
    if let Some((name, text)) = failure {
        messages.insert(name, text);
    }
    for case in &mut cases {
        if case.state == TestState::Failed {
            case.message = messages
                .get(&case.names.join("::"))
                .map(|text| text.trim_end().to_owned());
        }
    }
    cases
}

/// Results from `python -m unittest -v`.
fn parse_unittest(output: &str) -> Vec<Case> {
    let mut cases = Vec::new();
    for line in output.lines() {
        // test_name (package.module.Class.test_name) ... ok
        let Some((head, status)) = line.rsplit_once(" ... ") else {
            continue;
        };
        let Some((name, context)) = head.split_once(" (") else {
            continue;
        };
        let context = context.trim_end_matches(')');
        let state = match status.trim() {
            "ok" | "expected failure" => TestState::Passed,
            "FAIL" | "unexpected success" => TestState::Failed,
            "ERROR" => TestState::Errored,
            status if status.starts_with("skipped") => TestState::Skipped,
            _ => continue,
        };
        let mut names: Vec<String> = context.split('.').map(str::to_owned).collect();
        if names.last().map(String::as_str) != Some(name.trim()) {
            names.push(name.trim().to_owned());
        }
        cases.push(Case {
            names,
            state,
            duration_ms: None,
            message: None,
        });
    }
    // Failure reports follow, one block per failed test:
    // "FAIL: test_name (context)" … up to a line of dashes or equals signs.
    let mut current: Option<(String, String)> = None;
    let mut reports: Vec<(String, String)> = Vec::new();
    for line in output.lines() {
        if let Some(rest) = line
            .strip_prefix("FAIL: ")
            .or_else(|| line.strip_prefix("ERROR: "))
        {
            if let Some(done) = current.take() {
                reports.push(done);
            }
            current = Some((
                rest.split(" (").next().unwrap_or(rest).to_owned(),
                String::new(),
            ));
        } else if let Some((_, text)) = current.as_mut() {
            if line.starts_with("======") || line.starts_with("Ran ") {
                reports.extend(current.take());
            } else if !line.starts_with("------") {
                text.push_str(line);
                text.push('\n');
            }
        }
    }
    reports.extend(current);
    for case in &mut cases {
        if matches!(case.state, TestState::Failed | TestState::Errored) {
            case.message = reports
                .iter()
                .find(|(name, _)| case.names.last() == Some(name))
                .map(|(_, text)| text.trim().to_owned());
        }
    }
    cases
}

fn attribute(tag: &str, name: &str) -> Option<String> {
    // The leading space keeps `name` from matching inside `classname`.
    let start = tag.find(&format!(" {name}=\""))? + name.len() + 3;
    let end = start + tag[start..].find('"')?;
    Some(unescape(&tag[start..end]))
}

fn unescape(text: &str) -> String {
    text.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&#10;", "\n")
        .replace("&amp;", "&")
}

/// Results from a JUnit XML report (pytest, bun, vitest, node).
fn parse_junit(xml: &str) -> Vec<Case> {
    let mut cases = Vec::new();
    let mut rest = xml;
    while let Some(start) = rest.find("<testcase") {
        let after = &rest[start..];
        let Some(tag_end) = after.find('>') else {
            break;
        };
        let tag = &after[..=tag_end];
        let self_closing = tag.ends_with("/>");
        let body_end = if self_closing {
            tag_end + 1
        } else {
            after.find("</testcase>").unwrap_or(after.len())
        };
        let body = if self_closing {
            ""
        } else {
            &after[tag_end + 1..body_end]
        };

        let name = attribute(tag, "name").unwrap_or_default();
        let mut names: Vec<String> = attribute(tag, "classname")
            .filter(|class| !class.is_empty())
            .map(|class| vec![class])
            .unwrap_or_default();
        names.push(name);
        let duration_ms = attribute(tag, "time")
            .and_then(|time| time.parse::<f64>().ok())
            .map(|seconds| (seconds * 1000.0) as u64);
        let detail = |element: &str| -> Option<String> {
            let at = body.find(&format!("<{element}"))?;
            let element_tag_end = at + body[at..].find('>')?;
            let element_tag = &body[at..=element_tag_end];
            let mut text = attribute(element_tag, "message").unwrap_or_default();
            if !element_tag.ends_with("/>")
                && let Some(close) = body[element_tag_end..].find(&format!("</{element}>"))
            {
                let inner = body[element_tag_end + 1..element_tag_end + close].trim();
                let inner = inner
                    .strip_prefix("<![CDATA[")
                    .and_then(|inner| inner.strip_suffix("]]>"))
                    .unwrap_or(inner);
                if !inner.is_empty() {
                    if !text.is_empty() {
                        text.push('\n');
                    }
                    text.push_str(&unescape(inner));
                }
            }
            Some(text)
        };
        let (state, message) = if let Some(text) = detail("failure") {
            (TestState::Failed, Some(text))
        } else if let Some(text) = detail("error") {
            (TestState::Errored, Some(text))
        } else if let Some(text) = detail("skipped") {
            (
                TestState::Skipped,
                Some(text).filter(|text| !text.is_empty()),
            )
        } else {
            (TestState::Passed, None)
        };
        cases.push(Case {
            names,
            state,
            duration_ms,
            message,
        });
        rest = &after[body_end.max(1)..];
    }
    cases
}

#[cfg(test)]
mod tests {
    use std::{fs, sync::mpsc, time::Duration};

    use quark_protocol::settings::LangSettings;

    use super::*;

    #[test]
    fn libtest_output_is_understood() {
        let output = "\nrunning 4 tests\ntest tests::adds ... ok\ntest tests::breaks ... FAILED\ntest tests::later ... ignored, slow\ntest tests::boom - should panic ... ok\n\nfailures:\n\n---- tests::breaks stdout ----\n\nthread 'tests::breaks' panicked at src/lib.rs:9:9:\nassertion `left == right` failed\n  left: 1\n right: 2\n\n\nfailures:\n    tests::breaks\n\ntest result: FAILED. 2 passed; 1 failed; 1 ignored\n";
        let cases = parse_libtest(output);
        assert_eq!(cases.len(), 4);
        assert_eq!(cases[0].state, TestState::Passed);
        assert_eq!(cases[1].state, TestState::Failed);
        assert!(cases[1].message.as_ref().unwrap().contains("left: 1"));
        assert_eq!(cases[2].state, TestState::Skipped);
        assert_eq!(cases[3].names, ["tests", "boom"]);
        let names = |path: &str| path.split("::").map(str::to_owned).collect::<Vec<_>>();
        assert!(case_matches(
            &cases[0],
            &names("tests::adds"),
            BatchKind::Cargo
        ));
        assert!(!case_matches(
            &cases[0],
            &names("tests::add"),
            BatchKind::Cargo
        ));
        // A case of a parametrised test belongs to the test.
        let case = Case {
            names: names("tests::adds::case_1"),
            state: TestState::Passed,
            duration_ms: None,
            message: None,
        };
        assert!(case_matches(&case, &names("tests::adds"), BatchKind::Cargo));
    }

    #[test]
    fn junit_reports_are_understood() {
        let xml = r#"<?xml version="1.0"?><testsuites><testsuite name="pytest" tests="4">
<testcase classname="tests.test_math.TestMath" name="test_mul" time="0.002" />
<testcase classname="tests.test_math" name="test_add[1-2]" time="0.5"><failure message="assert 3 == 4">def test_add():
&gt;   assert 3 == 4</failure></testcase>
<testcase classname="tests.test_math" name="test_skip" time="0"><skipped type="pytest.skip" message="later"></skipped></testcase>
<testcase classname="tests.test_math" name="test_err"><error message="boom"/></testcase>
</testsuite></testsuites>"#;
        let cases = parse_junit(xml);
        assert_eq!(
            cases.iter().map(|case| case.state).collect::<Vec<_>>(),
            [
                TestState::Passed,
                TestState::Failed,
                TestState::Skipped,
                TestState::Errored
            ]
        );
        assert_eq!(cases[0].duration_ms, Some(2));
        assert!(
            cases[1]
                .message
                .as_ref()
                .unwrap()
                .contains(">   assert 3 == 4")
        );
        let names = |list: &[&str]| {
            list.iter()
                .map(|part| (*part).to_owned())
                .collect::<Vec<_>>()
        };
        assert!(case_matches(
            &cases[0],
            &names(&["test_math", "TestMath", "test_mul"]),
            BatchKind::Pytest
        ));
        assert!(!case_matches(
            &cases[0],
            &names(&["test_other", "TestMath", "test_mul"]),
            BatchKind::Pytest
        ));
        assert!(
            case_matches(
                &cases[1],
                &names(&["test_math", "test_add"]),
                BatchKind::Pytest
            ),
            "parametrised"
        );
        // JavaScript runners name cases in several ways.
        let case = |classname: &str, name: &str| Case {
            names: vec![classname.to_owned(), name.to_owned()],
            state: TestState::Passed,
            duration_ms: None,
            message: None,
        };
        assert!(case_matches(
            &case("math", "adds"),
            &names(&["math", "adds"]),
            BatchKind::JsJunit
        ));
        assert!(case_matches(
            &case("src/a.test.ts", "math > adds"),
            &names(&["math", "adds"]),
            BatchKind::JsJunit
        ));
        assert!(!case_matches(
            &case("other", "adds"),
            &names(&["math", "adds"]),
            BatchKind::JsJunit
        ));
    }

    #[test]
    fn unittest_output_is_understood() {
        let output = "test_mul (test_math.TestMath.test_mul) ... ok\ntest_div (test_math.TestMath.test_div) ... FAIL\ntest_old (test_math.TestMath) ... skipped 'later'\n\n======================================================================\nFAIL: test_div (test_math.TestMath.test_div)\n----------------------------------------------------------------------\nTraceback (most recent call last):\nAssertionError: 1 != 2\n\n----------------------------------------------------------------------\nRan 3 tests in 0.001s\n";
        let cases = parse_unittest(output);
        assert_eq!(
            cases.iter().map(|case| case.state).collect::<Vec<_>>(),
            [TestState::Passed, TestState::Failed, TestState::Skipped]
        );
        assert!(
            cases[1]
                .message
                .as_ref()
                .unwrap()
                .contains("AssertionError: 1 != 2")
        );
        assert_eq!(cases[2].names.last().map(String::as_str), Some("test_old"));
    }

    struct Channel(Mutex<mpsc::Sender<(String, serde_json::Value)>>);
    impl EventSink for Channel {
        fn emit(&self, event: &str, payload: serde_json::Value) {
            let _ = self.0.lock().send((event.to_owned(), payload));
        }
    }

    #[test]
    fn a_cargo_project_is_discovered_and_run_end_to_end() {
        if quark_proc::find("cargo").is_none() {
            eprintln!("skipped: cargo is not installed");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(root.join("Cargo.toml"), "[package]\nname = \"sample\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[workspace]\n").unwrap();
        fs::write(
            root.join("src/lib.rs"),
            "pub fn add(a: i32, b: i32) -> i32 { a + b }\n\n#[cfg(test)]\nmod tests {\n    use super::*;\n\n    #[test]\n    fn adds() {\n        assert_eq!(add(1, 2), 3);\n    }\n\n    #[test]\n    fn breaks() {\n        assert_eq!(add(1, 1), 3, \"arithmetic\");\n    }\n\n    #[test]\n    #[ignore]\n    fn later() {}\n}\n",
        )
        .unwrap();
        let ctx = RunContext::new(root.to_path_buf(), None, LangSettings::default());
        let tree = discover_tests(&ctx).unwrap();
        assert_eq!(tree.len(), 1, "{tree:#?}");
        assert_eq!(tree[0].label, "sample");
        let file = &tree[0].children[0];
        assert_eq!(file.label, "src/lib.rs");
        let suite = &file.children[0];
        assert_eq!(
            (suite.label.as_str(), suite.kind),
            ("tests", TestNodeKind::Suite)
        );
        let labels: Vec<&str> = suite
            .children
            .iter()
            .map(|test| test.label.as_str())
            .collect();
        assert_eq!(labels, ["adds", "breaks", "later"]);

        let (tx, rx) = mpsc::channel();
        let runner = TestRunner::new(Arc::new(Channel(Mutex::new(tx))));
        let run_id = runner.run(&ctx, &tree, &[]).unwrap();
        let mut states: HashMap<String, (TestState, Option<String>)> = HashMap::new();
        let summary = loop {
            let (event, payload) = rx
                .recv_timeout(Duration::from_secs(300))
                .expect("the run reports");
            match event.as_str() {
                events::TEST_EVENT => {
                    let event: TestEvent = serde_json::from_value(payload).unwrap();
                    assert_eq!(event.run_id, run_id);
                    let label = event.test_id.rsplit("::").next().unwrap().to_owned();
                    states.insert(label, (event.state, event.message));
                }
                events::TEST_RUN_FINISHED => {
                    break serde_json::from_value::<TestRunSummary>(payload).unwrap();
                }
                _ => {}
            }
        };
        assert_eq!(
            (
                summary.passed,
                summary.failed,
                summary.skipped,
                summary.errored
            ),
            (1, 1, 1, 0),
            "{states:?}"
        );
        assert_eq!(states["adds"].0, TestState::Passed);
        assert_eq!(states["breaks"].0, TestState::Failed);
        assert!(states["breaks"].1.as_ref().unwrap().contains("arithmetic"));
        assert_eq!(states["later"].0, TestState::Skipped);

        // One test by id.
        let only = suite.children[0].id.clone();
        runner.run(&ctx, &tree, &[only]).unwrap();
        let summary = loop {
            let (event, payload) = rx
                .recv_timeout(Duration::from_secs(300))
                .expect("the run reports");
            if event == events::TEST_RUN_FINISHED {
                break serde_json::from_value::<TestRunSummary>(payload).unwrap();
            }
        };
        assert_eq!((summary.passed, summary.failed, summary.skipped), (1, 0, 0));
    }

    #[test]
    fn go_reports_are_understood() {
        let output = r#"{"Time":"2026-01-01T10:00:00Z","Action":"start","Package":"example.com/shop"}
{"Action":"run","Package":"example.com/shop","Test":"TestAdds"}
{"Action":"output","Package":"example.com/shop","Test":"TestAdds","Output":"=== RUN   TestAdds\n"}
{"Action":"output","Package":"example.com/shop","Test":"TestAdds","Output":"--- PASS: TestAdds (0.00s)\n"}
{"Action":"pass","Package":"example.com/shop","Test":"TestAdds","Elapsed":0}
{"Action":"run","Package":"example.com/shop","Test":"TestBreaks"}
{"Action":"output","Package":"example.com/shop","Test":"TestBreaks","Output":"=== RUN   TestBreaks\n"}
{"Action":"run","Package":"example.com/shop","Test":"TestBreaks/empty"}
{"Action":"output","Package":"example.com/shop","Test":"TestBreaks/empty","Output":"=== RUN   TestBreaks/empty\n"}
{"Action":"output","Package":"example.com/shop","Test":"TestBreaks/empty","Output":"    shop_test.go:14: arithmetic: got 2, want 3\n"}
{"Action":"output","Package":"example.com/shop","Test":"TestBreaks/empty","Output":"    --- FAIL: TestBreaks/empty (0.00s)\n"}
{"Action":"fail","Package":"example.com/shop","Test":"TestBreaks/empty","Elapsed":0}
{"Action":"output","Package":"example.com/shop","Test":"TestBreaks","Output":"--- FAIL: TestBreaks (0.25s)\n"}
{"Action":"fail","Package":"example.com/shop","Test":"TestBreaks","Elapsed":0.25}
{"Action":"output","Package":"example.com/shop","Test":"TestLater","Output":"    shop_test.go:20: not yet\n"}
{"Action":"skip","Package":"example.com/shop","Test":"TestLater","Elapsed":0}
{"Action":"output","Package":"example.com/shop","Output":"FAIL\n"}
{"Action":"fail","Package":"example.com/shop","Elapsed":0.3}
"#;
        let (cases, text) = parse_go_json(output);
        let seen: Vec<(&str, TestState)> = cases
            .iter()
            .map(|case| (case.names[0].as_str(), case.state))
            .collect();
        // Subtests belong to their test; the package's own verdict is no test.
        assert_eq!(
            seen,
            [
                ("TestAdds", TestState::Passed),
                ("TestBreaks", TestState::Failed),
                ("TestLater", TestState::Skipped),
            ]
        );
        assert_eq!(cases[0].message, None);
        assert_eq!(cases[1].duration_ms, Some(250));
        assert_eq!(
            cases[1].message.as_deref(),
            Some(
                "    shop_test.go:14: arithmetic: got 2, want 3\n    --- FAIL: TestBreaks/empty (0.00s)\n--- FAIL: TestBreaks (0.25s)"
            )
        );
        assert_eq!(
            cases[2].message.as_deref(),
            Some("    shop_test.go:20: not yet")
        );
        // What is shown is what the tests printed, not the report.
        assert!(text.starts_with("=== RUN   TestAdds\n--- PASS: TestAdds (0.00s)\n"));
        assert!(
            text.ends_with("FAIL\n") && !text.contains("Action"),
            "{text}"
        );
        assert!(case_matches(
            &cases[1],
            &["TestBreaks".to_owned()],
            BatchKind::Go
        ));
        assert!(!case_matches(
            &cases[1],
            &["TestBreak".to_owned()],
            BatchKind::Go
        ));

        // A package that does not build reports no test: the compiler's
        // words are what there is, whether Go wraps them or not.
        let broken = "{\"ImportPath\":\"example.com/shop [example.com/shop.test]\",\"Action\":\"build-output\",\"Output\":\"./shop.go:3:9: undefined: nothing\\n\"}\n{\"ImportPath\":\"example.com/shop [example.com/shop.test]\",\"Action\":\"build-fail\"}\n# example.com/shop\nFAIL\texample.com/shop [build failed]\n";
        let (cases, text) = parse_go_json(broken);
        assert!(cases.is_empty());
        assert_eq!(
            text,
            "./shop.go:3:9: undefined: nothing\n# example.com/shop\nFAIL\texample.com/shop [build failed]\n"
        );
    }

    /// A Go module in `root` with a program, a library and its tests.
    fn go_module(root: &Path) {
        fs::create_dir_all(root.join("cart")).unwrap();
        fs::write(root.join("go.mod"), "module example.com/shop\n\ngo 1.21\n").unwrap();
        fs::write(
            root.join("main.go"),
            "package main\n\nimport (\n\t\"fmt\"\n\n\t\"example.com/shop/cart\"\n)\n\nfunc main() {\n\tfmt.Println(cart.Add(1, 2))\n}\n",
        )
        .unwrap();
        fs::write(
            root.join("cart/cart.go"),
            "package cart\n\n// Add adds.\nfunc Add(a, b int) int { return a + b }\n",
        )
        .unwrap();
        fs::write(
            root.join("cart/cart_test.go"),
            "package cart\n\nimport \"testing\"\n\nfunc TestAdds(t *testing.T) {\n\tif Add(1, 2) != 3 {\n\t\tt.Fatal(\"wrong\")\n\t}\n}\n\nfunc TestBreaks(t *testing.T) {\n\tt.Run(\"sum\", func(t *testing.T) {\n\t\tif got := Add(1, 1); got != 3 {\n\t\t\tt.Errorf(\"arithmetic: got %d, want 3\", got)\n\t\t}\n\t})\n}\n\nfunc TestLater(t *testing.T) {\n\tt.Skip(\"not yet\")\n}\n\nfunc BenchmarkAdd(b *testing.B) {\n\tfor i := 0; i < b.N; i++ {\n\t\tAdd(i, i)\n\t}\n}\n",
        )
        .unwrap();
    }

    #[test]
    fn a_go_module_is_discovered_without_running_anything() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        go_module(root);
        // A second module below the first is a project of its own.
        fs::create_dir_all(root.join("tools/gen")).unwrap();
        fs::write(root.join("tools/go.mod"), "module example.com/shop/tools\n").unwrap();
        fs::write(
            root.join("tools/gen/gen_test.go"),
            "package gen\n\nimport \"testing\"\n\nfunc TestGenerates(t *testing.T) {}\n",
        )
        .unwrap();
        let ctx = RunContext::new(root.to_path_buf(), None, LangSettings::default());
        let tools = Tools::fake(crate::tools::FakeProbe::default());
        let tree = discover(Env {
            ctx: &ctx,
            tools: &tools,
        });
        let labels: Vec<&str> = tree.iter().map(|node| node.label.as_str()).collect();
        assert_eq!(labels, ["shop", "tools"], "{tree:#?}");
        let file = &tree[0].children[0];
        assert_eq!(
            (file.label.as_str(), file.runner.as_str()),
            ("cart/cart_test.go", "go")
        );
        let tests: Vec<&str> = file
            .children
            .iter()
            .map(|test| test.label.as_str())
            .collect();
        assert_eq!(tests, ["TestAdds", "TestBreaks", "TestLater"]);
        assert_eq!(file.children[0].kind, TestNodeKind::Test);
        assert_eq!(tree[1].children[0].label, "gen/gen_test.go");

        // The tests of a package run together, in the package.
        let picked = selected(&tree, &[tree[0].id.clone()]);
        let scratch = tempfile::tempdir().unwrap();
        let batches = batches(
            Env {
                ctx: &ctx,
                tools: &tools,
            },
            &picked,
            scratch.path(),
        );
        assert_eq!(batches.len(), 1);
        assert_eq!(batches[0].program, "go");
        assert_eq!(
            batches[0].args,
            [
                "test",
                "-json",
                "-count=1",
                "-run",
                "^(TestAdds|TestBreaks|TestLater)$",
                "."
            ]
        );
        assert_eq!(batches[0].cwd, root.join("cart"));
    }

    #[test]
    fn a_go_module_is_run_end_to_end() {
        if quark_proc::find("go").is_none() {
            eprintln!("skipped: go is not installed");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        go_module(root);
        let ctx = RunContext::new(root.to_path_buf(), None, LangSettings::default());
        let tree = discover_tests(&ctx).unwrap();
        assert_eq!(tree.len(), 1, "{tree:#?}");

        let (tx, rx) = mpsc::channel();
        let runner = TestRunner::new(Arc::new(Channel(Mutex::new(tx))));
        let run_id = runner.run(&ctx, &tree, &[]).unwrap();
        let mut states: HashMap<String, (TestState, Option<String>)> = HashMap::new();
        let mut printed = String::new();
        let summary = loop {
            let (event, payload) = rx
                .recv_timeout(Duration::from_secs(300))
                .expect("the run reports");
            match event.as_str() {
                events::TEST_EVENT => {
                    let event: TestEvent = serde_json::from_value(payload).unwrap();
                    assert_eq!(event.run_id, run_id);
                    let label = event.test_id.rsplit(SEP).next().unwrap().to_owned();
                    states.insert(label, (event.state, event.message));
                }
                events::TEST_OUTPUT => {
                    let output: TestOutput = serde_json::from_value(payload).unwrap();
                    printed.push_str(&output.text);
                }
                events::TEST_RUN_FINISHED => {
                    break serde_json::from_value::<TestRunSummary>(payload).unwrap();
                }
                _ => {}
            }
        };
        assert_eq!(
            (
                summary.passed,
                summary.failed,
                summary.skipped,
                summary.errored
            ),
            (1, 1, 1, 0),
            "{states:?}\n{printed}"
        );
        assert_eq!(states["TestAdds"].0, TestState::Passed);
        assert_eq!(states["TestBreaks"].0, TestState::Failed);
        let why = states["TestBreaks"].1.as_deref().unwrap();
        assert!(why.contains("arithmetic: got 2, want 3"), "{why}");
        assert_eq!(states["TestLater"].0, TestState::Skipped);
        // The log reads as `go test -v` would, not as JSON.
        assert!(printed.starts_with("$ go test -json"), "{printed}");
        assert!(printed.contains("--- FAIL: TestBreaks"), "{printed}");
        assert!(!printed.contains("\"Action\""), "{printed}");

        // One test by id.
        let only = tree[0].children[0].children[0].id.clone();
        runner.run(&ctx, &tree, &[only]).unwrap();
        let summary = loop {
            let (event, payload) = rx
                .recv_timeout(Duration::from_secs(300))
                .expect("the run reports");
            if event == events::TEST_RUN_FINISHED {
                break serde_json::from_value::<TestRunSummary>(payload).unwrap();
            }
        };
        assert_eq!((summary.passed, summary.failed, summary.skipped), (1, 0, 0));

        // A package that does not compile: every test says what the
        // compiler said.
        fs::write(
            root.join("cart/cart.go"),
            "package cart\n\nfunc Add(a, b int) int { return nothing }\n",
        )
        .unwrap();
        runner.run(&ctx, &tree, &[]).unwrap();
        let mut errors = Vec::new();
        let summary = loop {
            let (event, payload) = rx
                .recv_timeout(Duration::from_secs(300))
                .expect("the run reports");
            match event.as_str() {
                events::TEST_EVENT => {
                    let event: TestEvent = serde_json::from_value(payload).unwrap();
                    if event.state == TestState::Errored {
                        errors.push(event.message.unwrap_or_default());
                    }
                }
                events::TEST_RUN_FINISHED => {
                    break serde_json::from_value::<TestRunSummary>(payload).unwrap();
                }
                _ => {}
            }
        };
        assert_eq!(summary.errored, 3, "{errors:?}");
        assert!(errors[0].contains("undefined: nothing"), "{errors:?}");
        assert!(!errors[0].contains("\"Action\""), "{errors:?}");
    }
}
