// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! Go: modules, what can be built and run in them, and how tests run.
//!
//! Everything goes through the `go` command, which is the build system, the
//! runner and the test runner at once. A program is a `package main` with a
//! `func main()`, and it is run as its directory (`go run ./cmd/tool`), so
//! that all of the package's files take part. Tests are the `TestXxx` and
//! `FuzzXxx` functions of `_test.go` files and benchmarks the
//! `BenchmarkXxx` ones, found here by reading the source: nothing is
//! compiled to list them.

use std::path::{Path, PathBuf};

use quark_protocol::{
    Pos, Range,
    debug::DebugSpec,
    lang::{RunnableKind, RunnableSite},
    task::{TaskKind, TaskSpec},
};

use crate::{
    Env, rust, spec,
    util::{self, strs},
};

/// The `source` of Go tasks.
pub(crate) const SOURCE: &str = "go";
/// The debugger of Go programs, as `DebugSpec::adapter` names it.
const DEBUGGER: &str = "delve";
/// Go sources larger than this are not read.
const MAX_SOURCE_BYTES: u64 = 2 * 1024 * 1024;
/// How deep below a module's root programs are looked for.
const MAIN_DEPTH: usize = 4;
/// The most programs of one module that are offered.
const MAX_MAINS: usize = 24;

/// Whether `dir` is the root of a Go module.
pub(crate) fn is_module_dir(dir: &Path) -> bool {
    dir.join("go.mod").is_file()
}

/// Whether `path` is a Go source file.
pub(crate) fn is_go_file(path: &Path) -> bool {
    util::extension(path) == "go"
}

/// Whether `path` is a file `go test` reads tests from.
pub(crate) fn is_test_file(path: &Path) -> bool {
    util::file_name(path).ends_with("_test.go")
}

/// The module `file` belongs to: the nearest directory with a `go.mod` at
/// or above the file's own, up to the workspace root. `None` for a file
/// that is in no module (which `go run` still runs, by its name).
pub(crate) fn module_dir_for(env: Env<'_>, file: &Path) -> Option<PathBuf> {
    let root = env.root();
    let inside = util::is_under(file, root);
    for dir in file.ancestors().skip(1).take(32) {
        if is_module_dir(dir) {
            return Some(dir.to_path_buf());
        }
        if inside && util::same_path(dir, root) {
            break;
        }
    }
    None
}

/// What the module in `dir` calls itself: the last part of the path its
/// `go.mod` declares (`example.com/tools/lint` is `lint`), or the name of
/// the directory.
pub(crate) fn module_name(dir: &Path) -> String {
    util::read_text(&dir.join("go.mod"), 256 * 1024)
        .and_then(|text| {
            text.lines().find_map(|line| {
                let declared = line.trim().strip_prefix("module")?;
                // `module` is followed by blanks, and the path may be quoted.
                declared.starts_with(char::is_whitespace).then(|| {
                    declared
                        .split("//")
                        .next()
                        .unwrap_or("")
                        .trim()
                        .trim_matches('"')
                        .to_owned()
                })
            })
        })
        .and_then(|path| {
            // A major version is no name: `example.com/tool/v2` is `tool`.
            path.rsplit('/')
                .find(|part| {
                    !part.is_empty()
                        && !(part.starts_with('v')
                            && part.len() > 1
                            && part[1..].chars().all(|c| c.is_ascii_digit()))
                })
                .map(str::to_owned)
        })
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| util::file_name(dir))
}

/// What a Go source file is, as far as running it goes.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct Scan {
    /// The name in its `package` clause.
    package: String,
    sites: Vec<RunnableSite>,
}

/// The name a function declared at the start of `line` has, the column it
/// starts in and what follows the name. `None` for a method (which has a
/// receiver) and for anything that is not a function.
fn function(line: &str) -> Option<(&str, u32, &str)> {
    let rest = line.strip_prefix("func")?;
    if !rest.starts_with(char::is_whitespace) {
        return None;
    }
    let name_and_more = rest.trim_start();
    let end = name_and_more
        .find(|c: char| !(c.is_alphanumeric() || c == '_'))
        .unwrap_or(name_and_more.len());
    let (name, more) = name_and_more.split_at(end);
    if name.is_empty() {
        return None;
    }
    let col = line.len() - name_and_more.len();
    Some((name, u32::try_from(line[..col].chars().count()).ok()?, more))
}

/// Whether `name` is a function `go test` takes for `prefix`: `TestXxx`,
/// where what follows the prefix does not begin with a lower-case letter.
fn has_test_prefix<'a>(name: &'a str, prefix: &str) -> Option<&'a str> {
    let rest = name.strip_prefix(prefix)?;
    (!rest.chars().next().is_some_and(char::is_lowercase)).then_some(rest)
}

/// Read a Go source: its package, its `main`, and — for a `_test.go` file —
/// its tests and benchmarks. The reading is by line: Go's own formatter puts
/// every declaration of the top level at the start of one, and what is
/// inside a comment or a raw string that spans lines is passed over.
fn scan(text: &str, is_test_file: bool) -> Scan {
    let mut found = Scan::default();
    let mut in_comment = false;
    let mut in_raw_string = false;
    for (number, line) in text.lines().enumerate() {
        let starts_inside = in_comment || in_raw_string;
        // Where the line leaves off: inside a comment or a raw string, or not.
        let mut chars = line.char_indices().peekable();
        let mut in_string = false;
        while let Some((_, c)) = chars.next() {
            if in_comment {
                if c == '*' && chars.peek().is_some_and(|(_, next)| *next == '/') {
                    chars.next();
                    in_comment = false;
                }
            } else if in_raw_string {
                in_raw_string = c != '`';
            } else if in_string {
                match c {
                    '\\' => {
                        chars.next();
                    }
                    '"' => in_string = false,
                    _ => {}
                }
            } else {
                match c {
                    '"' => in_string = true,
                    '`' => in_raw_string = true,
                    '/' if chars.peek().is_some_and(|(_, next)| *next == '/') => break,
                    '/' if chars.peek().is_some_and(|(_, next)| *next == '*') => {
                        chars.next();
                        in_comment = true;
                    }
                    // A rune such as '"' is no string.
                    '\'' => {
                        if chars.next().is_some_and(|(_, next)| next == '\\') {
                            chars.next();
                        }
                        chars.next();
                    }
                    _ => {}
                }
            }
        }
        if starts_inside {
            continue;
        }
        if found.package.is_empty()
            && let Some(name) = line.strip_prefix("package")
            && name.starts_with(char::is_whitespace)
        {
            found.package = name.split("//").next().unwrap_or("").trim().to_owned();
            continue;
        }
        let Some((name, col, more)) = function(line) else {
            continue;
        };
        let line_number = u32::try_from(number).unwrap_or(u32::MAX);
        let name_len = u32::try_from(name.chars().count()).unwrap_or(0);
        let range = Range::new(
            Pos::new(line_number, col),
            Pos::new(line_number, col + name_len),
        );
        let site = |kind: RunnableKind, test_path: Vec<String>| RunnableSite {
            label: name.to_owned(),
            kind,
            range,
            test_path,
            is_suite: false,
        };
        if name == "main" && found.package == "main" && more.trim_start().starts_with("()") {
            found.sites.push(site(RunnableKind::Run, Vec::new()));
        } else if is_test_file && name != "TestMain" {
            let takes = |what: &str| more.contains(what);
            if (has_test_prefix(name, "Test").is_some() && takes("testing.T"))
                || (has_test_prefix(name, "Fuzz").is_some() && takes("testing.F"))
            {
                found
                    .sites
                    .push(site(RunnableKind::Test, vec![name.to_owned()]));
            } else if has_test_prefix(name, "Benchmark").is_some() && takes("testing.B") {
                found
                    .sites
                    .push(site(RunnableKind::Bench, vec![name.to_owned()]));
            }
        }
    }
    found
}

/// The places in a Go source that can be run: `func main` of a `package
/// main`, and in a test file (`is_test_file`) its tests and benchmarks.
pub fn go_runnable_sites(text: &str, is_test_file: bool) -> Vec<RunnableSite> {
    scan(text, is_test_file).sites
}

/// Whether the Go files directly in `dir` make a program: one of them is of
/// `package main` and has a `func main()`.
fn is_main_package(dir: &Path) -> bool {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return false;
    };
    entries
        .flatten()
        .take(2048)
        .map(|entry| entry.path())
        .filter(|path| is_go_file(path) && !is_test_file(path))
        .any(|path| {
            util::read_text(&path, MAX_SOURCE_BYTES).is_some_and(|text| {
                text.contains("func main")
                    && scan(&text, false)
                        .sites
                        .iter()
                        .any(|site| site.kind == RunnableKind::Run)
            })
        })
}

/// The directories of `module` that hold a program, the module's own first.
fn main_packages(module: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let walk = ignore::WalkBuilder::new(module)
        .max_depth(Some(MAIN_DEPTH))
        .hidden(true)
        .sort_by_file_path(Ord::cmp)
        .filter_entry(|entry| {
            let name = entry.file_name().to_string_lossy();
            // `testdata` is not built, and a nested module is its own.
            !rust::tasks::SKIPPED_DIRS.contains(&name.as_ref())
                && name != "testdata"
                && !name.starts_with('_')
        })
        .build();
    for entry in walk.flatten().take(20_000) {
        if !entry.file_type().is_some_and(|kind| kind.is_dir()) {
            continue;
        }
        let dir = entry.path();
        if entry.depth() > 0 && is_module_dir(dir) {
            continue;
        }
        if is_main_package(dir) {
            found.push(dir.to_path_buf());
            if found.len() >= MAX_MAINS {
                break;
            }
        }
    }
    found
}

/// `dir` as the `go` command takes a package below `module`: `.` or
/// `./cmd/tool`.
fn package_arg(dir: &Path, module: &Path) -> String {
    match util::rel_slash(dir, module) {
        Some(relative) if !relative.is_empty() => format!("./{relative}"),
        _ => ".".to_owned(),
    }
}

/// What a debugging session of the package in `dir` is told: its program,
/// run in `cwd`, or — with `test_args` — its tests, which run in the
/// package's own directory as they do under `go test`.
fn debug_spec(name: &str, dir: &Path, cwd: &Path, test_args: Option<&[&str]>) -> Box<DebugSpec> {
    Box::new(DebugSpec {
        name: name.to_owned(),
        adapter: DEBUGGER.to_owned(),
        // Delve builds the package itself, from its directory.
        program: util::path_str(dir),
        args: strs(test_args.unwrap_or_default()),
        cwd: Some(util::path_str(cwd)),
        tests: test_args.is_some(),
        ..DebugSpec::default()
    })
}

/// "Run <program>": the package in `dir`, a program of `module`.
fn run_task(env: Env<'_>, dir: &Path, module: &Path) -> TaskSpec {
    let name = if util::same_path(dir, module) {
        module_name(module)
    } else {
        util::file_name(dir)
    };
    let mut task = spec::task(
        env.root(),
        TaskKind::Run,
        format!("Run {name}"),
        SOURCE,
        "go",
        vec!["run".to_owned(), package_arg(dir, module)],
        module,
    );
    task.debug = Some(debug_spec(&name, dir, module, None));
    task
}

/// What a Go module offers.
#[derive(Debug, Default)]
pub(crate) struct ModuleTasks {
    pub build: Vec<TaskSpec>,
    pub run: Vec<TaskSpec>,
    pub test: Vec<TaskSpec>,
}

/// The tasks of the module in `dir`: build and vet everything, run each of
/// its programs, test everything.
pub(crate) fn module_tasks(env: Env<'_>, dir: &Path) -> ModuleTasks {
    let root = env.root();
    let suffix = spec::scope_suffix(dir, root);
    let all = || "./...".to_owned();
    let go = |kind: TaskKind, label: String, args: Vec<String>| {
        spec::task(root, kind, label, SOURCE, "go", args, dir)
    };
    ModuleTasks {
        build: vec![
            go(
                TaskKind::Build,
                format!("Build{suffix}"),
                vec!["build".to_owned(), all()],
            ),
            go(
                TaskKind::Build,
                format!("Vet{suffix}"),
                vec!["vet".to_owned(), all()],
            ),
        ],
        run: main_packages(dir)
            .iter()
            .map(|package| run_task(env, package, dir))
            .collect(),
        test: vec![go(
            TaskKind::Test,
            format!("Test {}", module_name(dir)),
            vec!["test".to_owned(), all()],
        )],
    }
}

/// What the focused Go file offers: running the program it is part of, and
/// testing the package it is in.
pub(crate) fn file_tasks(env: Env<'_>, file: &Path) -> (Option<TaskSpec>, Option<TaskSpec>) {
    let Some(dir) = file.parent() else {
        return (None, None);
    };
    let module = module_dir_for(env, file);
    let run = match &module {
        Some(module) => is_main_package(dir).then(|| run_task(env, dir, module)),
        // A file in no module is run by its name.
        None => util::read_text(file, MAX_SOURCE_BYTES)
            .filter(|text| {
                scan(text, false)
                    .sites
                    .iter()
                    .any(|site| site.kind == RunnableKind::Run)
            })
            .map(|_| {
                let name = util::file_name(file);
                let mut task = spec::task(
                    env.root(),
                    TaskKind::Run,
                    format!("Run {name}"),
                    SOURCE,
                    "go",
                    vec!["run".to_owned(), name.clone()],
                    dir,
                );
                task.debug = Some(debug_spec(&name, file, dir, None));
                task
            }),
    };
    let has_tests = module.is_some()
        && std::fs::read_dir(dir).is_ok_and(|entries| {
            entries
                .flatten()
                .take(2048)
                .any(|entry| is_test_file(&entry.path()))
        });
    let test = has_tests.then(|| {
        let module = module.as_deref().unwrap_or(dir);
        let package = package_arg(dir, module);
        let name = if package == "." {
            module_name(module)
        } else {
            package.trim_start_matches("./").to_owned()
        };
        spec::task(
            env.root(),
            TaskKind::Test,
            format!("Test {name}"),
            SOURCE,
            "go",
            vec!["test".to_owned(), package],
            module,
        )
    });
    (run, test)
}

/// A pattern that matches the test called `name` and no other.
pub(crate) fn exactly(name: &str) -> String {
    format!("^{name}$")
}

/// The task that runs one test, fuzz target or benchmark of `file`.
fn test_task(env: Env<'_>, file: &Path, name: &str, bench: bool) -> Option<TaskSpec> {
    let dir = file.parent()?;
    let module = module_dir_for(env, file).unwrap_or_else(|| dir.to_path_buf());
    let package = package_arg(dir, &module);
    let pattern = exactly(name);
    let args = if bench {
        // No tests, this benchmark.
        vec![
            "test".to_owned(),
            "-run".to_owned(),
            "^$".to_owned(),
            "-bench".to_owned(),
            pattern.clone(),
            package,
        ]
    } else {
        vec![
            "test".to_owned(),
            "-v".to_owned(),
            "-run".to_owned(),
            pattern.clone(),
            package,
        ]
    };
    let mut task = spec::task(
        env.root(),
        TaskKind::Test,
        format!("Test {name}"),
        SOURCE,
        "go",
        args,
        &module,
    );
    // What follows `-test.` is for the test binary Delve builds.
    let test_args: Vec<String> = if bench {
        vec![
            "-test.run".to_owned(),
            "^$".to_owned(),
            "-test.bench".to_owned(),
            pattern,
        ]
    } else {
        vec!["-test.v".to_owned(), "-test.run".to_owned(), pattern]
    };
    let test_args: Vec<&str> = test_args.iter().map(String::as_str).collect();
    task.debug = Some(debug_spec(name, dir, dir, Some(&test_args)));
    Some(task)
}

/// A code lens of a Go file as a task.
pub(crate) fn task_for_site(env: Env<'_>, file: &Path, site: &RunnableSite) -> Option<TaskSpec> {
    match site.kind {
        RunnableKind::Run => file_tasks(env, file).0,
        RunnableKind::Test => test_task(env, file, &site.label, false),
        RunnableKind::Bench => test_task(env, file, &site.label, true),
        RunnableKind::Doc => None,
    }
}

/// The arguments of the `go test` that runs the tests called `names` in the
/// package in `dir` and reports each one as a line of JSON.
pub(crate) fn json_test_args(names: &[String]) -> Vec<String> {
    let pattern = match names {
        [one] => exactly(one),
        many => format!("^({})$", many.join("|")),
    };
    vec![
        "test".to_owned(),
        "-json".to_owned(),
        // Run them: a result from the cache says nothing about now.
        "-count=1".to_owned(),
        "-run".to_owned(),
        pattern,
        ".".to_owned(),
    ]
}

/// One line of `go test -json`: what happened, to which test, and what was
/// printed.
#[derive(Debug, Clone, PartialEq, Default, serde::Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub(crate) struct TestEvent {
    pub action: String,
    pub test: Option<String>,
    pub elapsed: Option<f64>,
    pub output: Option<String>,
}

impl TestEvent {
    /// The event a line of the runner's output is; `None` for a line that
    /// is not one (the compiler's complaints about a package that does not
    /// build come as plain text).
    pub(crate) fn parse(line: &str) -> Option<TestEvent> {
        let line = line.trim();
        line.starts_with('{')
            .then(|| serde_json::from_str(line).ok())
            .flatten()
    }

    /// What the event adds to what the user reads: the text a test or the
    /// build printed.
    pub(crate) fn printed(&self) -> Option<&str> {
        matches!(self.action.as_str(), "output" | "build-output")
            .then_some(self.output.as_deref())
            .flatten()
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use quark_protocol::settings::LangSettings;

    use super::*;
    use crate::{RunContext, tools::Tools};

    fn write(root: &Path, relative: &str, text: &str) {
        let path = root.join(relative);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    const MAIN: &str =
        "package main\n\nimport \"fmt\"\n\nfunc main() {\n\tfmt.Println(\"hi\")\n}\n";

    #[test]
    fn a_main_function_of_package_main_can_be_run() {
        let sites = go_runnable_sites(MAIN, false);
        assert_eq!(sites.len(), 1);
        assert_eq!(
            (sites[0].label.as_str(), sites[0].kind),
            ("main", RunnableKind::Run)
        );
        assert_eq!(sites[0].range, Range::new(Pos::new(4, 5), Pos::new(4, 9)));
        // Neither a `main` of another package nor a method called main is one.
        assert!(go_runnable_sites("package tool\n\nfunc main() {}\n", false).is_empty());
        assert!(go_runnable_sites("package main\n\nfunc (a App) main() {}\n", false).is_empty());
        assert!(go_runnable_sites("package main\n\nfunc mainly() {}\n", false).is_empty());
        // A function type or a call at the start of a line is no declaration.
        assert!(
            go_runnable_sites("package main\n\nvar f = func() {}\nfunc(){}()\n", false).is_empty()
        );
    }

    #[test]
    fn tests_fuzz_targets_and_benchmarks_are_found_in_test_files() {
        let text = "\
package tool_test

import \"testing\"

func TestParses(t *testing.T) {}
func Test_snake(t *testing.T) {}
func TestMain(m *testing.M) {}
func Testable(t *testing.T) {}
func TestHelper(name string) {}
func (s *Suite) TestMethod(t *testing.T) {}
func FuzzParse(f *testing.F) {}
func BenchmarkParse(b *testing.B) {}
func ExampleParse() {}
func helper(t *testing.T) {}
";
        let sites = go_runnable_sites(text, true);
        let found: Vec<(&str, RunnableKind)> = sites
            .iter()
            .map(|site| (site.label.as_str(), site.kind))
            .collect();
        assert_eq!(
            found,
            [
                ("TestParses", RunnableKind::Test),
                ("Test_snake", RunnableKind::Test),
                ("FuzzParse", RunnableKind::Test),
                ("BenchmarkParse", RunnableKind::Bench),
            ]
        );
        assert_eq!(sites[0].test_path, ["TestParses"]);
        assert_eq!(sites[0].range, Range::new(Pos::new(4, 5), Pos::new(4, 15)));
        // The same file under another name has no tests: `go test` reads
        // them from `_test.go` files only.
        assert!(go_runnable_sites(text, false).is_empty());
    }

    #[test]
    fn what_is_in_comments_and_raw_strings_is_passed_over() {
        let text = "\
package main

/*
func main() {}
*/

const usage = `
func main() {}
package other
`

// func main() {}
var s = \"/* not a comment\" // and `not a string
var r = '`'
func main() { /* here */ }
";
        let sites = go_runnable_sites(text, false);
        assert_eq!(sites.len(), 1, "{sites:#?}");
        assert_eq!(sites[0].range.start.line, 14);
    }

    #[test]
    fn a_module_is_named_by_its_path() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write(
            root,
            "a/go.mod",
            "// A tool.\nmodule example.com/tools/lint // the linter\n\ngo 1.22\n",
        );
        write(root, "b/go.mod", "module \"example.com/app/v2\"\n");
        write(root, "c/go.mod", "go 1.22\n");
        write(root, "d/go.mod", "modules are fun\nmodule solo\n");
        assert_eq!(module_name(&root.join("a")), "lint");
        assert_eq!(module_name(&root.join("b")), "app");
        assert_eq!(
            module_name(&root.join("c")),
            "c",
            "no module line: the directory"
        );
        assert_eq!(module_name(&root.join("d")), "solo");
        assert!(is_module_dir(&root.join("a")) && !is_module_dir(root));
    }

    #[test]
    fn a_module_offers_its_programs_and_its_tests() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write(root, "go.mod", "module example.com/shop\n\ngo 1.22\n");
        write(root, "main.go", MAIN);
        write(root, "cmd/admin/main.go", MAIN);
        write(root, "cmd/admin/flags.go", "package main\n");
        write(
            root,
            "internal/cart/cart.go",
            "package cart\n\nfunc Total() int { return 0 }\n",
        );
        write(root, "internal/cart/cart_test.go", "package cart\n");
        // Not programs of this module: test data, another module, a vendored one.
        write(root, "testdata/main.go", MAIN);
        write(root, "tools/go.mod", "module example.com/shop/tools\n");
        write(root, "tools/main.go", MAIN);
        write(root, "vendor/dep/main.go", MAIN);
        let ctx = RunContext::new(root.to_path_buf(), None, LangSettings::default());
        let tools = Tools::system();
        let env = Env {
            ctx: &ctx,
            tools: &tools,
        };
        let tasks = module_tasks(env, root);
        let lines = |tasks: &[TaskSpec]| -> Vec<(String, String)> {
            tasks
                .iter()
                .map(|task| (task.label.clone(), task.detail.clone()))
                .collect()
        };
        assert_eq!(
            lines(&tasks.build),
            [
                ("Build".to_owned(), "go build ./...".to_owned()),
                ("Vet".to_owned(), "go vet ./...".to_owned())
            ]
        );
        assert_eq!(
            lines(&tasks.run),
            [
                ("Run shop".to_owned(), "go run .".to_owned()),
                ("Run admin".to_owned(), "go run ./cmd/admin".to_owned())
            ]
        );
        assert_eq!(
            lines(&tasks.test),
            [("Test shop".to_owned(), "go test ./...".to_owned())]
        );
        // A program is debugged as its directory, which Delve builds.
        let debug = tasks.run[1].debug.as_ref().unwrap();
        assert_eq!(debug.adapter, "delve");
        assert_eq!(Path::new(&debug.program), root.join("cmd/admin"));
        assert_eq!(debug.cwd.as_deref().map(Path::new), Some(root));
        assert!(debug.args.is_empty() && !debug.tests);

        // The focused file: its program, and the tests of its package.
        let (run, test) = file_tasks(env, &root.join("cmd/admin/flags.go"));
        assert_eq!(run.unwrap().detail, "go run ./cmd/admin");
        assert!(test.is_none(), "that package has no tests");
        let (run, test) = file_tasks(env, &root.join("internal/cart/cart.go"));
        assert!(run.is_none(), "a library is not run");
        let test = test.unwrap();
        assert_eq!(
            (test.label.as_str(), test.detail.as_str()),
            ("Test internal/cart", "go test ./internal/cart")
        );
    }

    #[test]
    fn one_test_is_run_and_debugged_by_its_name() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write(root, "go.mod", "module example.com/shop\n");
        let file = root.join("internal/cart/cart_test.go");
        write(root, "internal/cart/cart_test.go", "package cart\n");
        let ctx = RunContext::new(root.to_path_buf(), None, LangSettings::default());
        let tools = Tools::system();
        let env = Env {
            ctx: &ctx,
            tools: &tools,
        };
        let site = |label: &str, kind| RunnableSite {
            label: label.to_owned(),
            kind,
            range: Range::default(),
            test_path: vec![label.to_owned()],
            is_suite: false,
        };
        let test = task_for_site(env, &file, &site("TestTotal", RunnableKind::Test)).unwrap();
        assert_eq!(test.detail, "go test -v -run '^TestTotal$' ./internal/cart");
        assert_eq!(test.cwd.as_deref().map(Path::new), Some(root));
        let debug = test.debug.unwrap();
        assert_eq!(debug.adapter, "delve");
        assert!(debug.tests);
        assert_eq!(Path::new(&debug.program), root.join("internal/cart"));
        // Tests run where their package is, as under `go test`.
        assert_eq!(
            debug.cwd.as_deref().map(Path::new),
            Some(root.join("internal/cart").as_path())
        );
        assert_eq!(debug.args, ["-test.v", "-test.run", "^TestTotal$"]);
        let bench =
            task_for_site(env, &file, &site("BenchmarkTotal", RunnableKind::Bench)).unwrap();
        assert_eq!(
            bench.detail,
            "go test -run '^$' -bench '^BenchmarkTotal$' ./internal/cart"
        );
        // Several tests of a package in one go, each reported as JSON.
        assert_eq!(
            json_test_args(&["TestA".to_owned(), "TestB".to_owned()]),
            ["test", "-json", "-count=1", "-run", "^(TestA|TestB)$", "."]
        );
        assert_eq!(json_test_args(&["TestA".to_owned()])[4], "^TestA$");
    }

    #[test]
    fn a_file_in_no_module_is_run_by_its_name() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write(root, "scratch/hello.go", MAIN);
        write(root, "scratch/lib.go", "package lib\n");
        let ctx = RunContext::new(root.to_path_buf(), None, LangSettings::default());
        let tools = Tools::system();
        let env = Env {
            ctx: &ctx,
            tools: &tools,
        };
        let (run, test) = file_tasks(env, &root.join("scratch/hello.go"));
        let run = run.unwrap();
        assert_eq!(
            (run.label.as_str(), run.detail.as_str()),
            ("Run hello.go", "go run hello.go")
        );
        assert_eq!(
            run.cwd.as_deref().map(Path::new),
            Some(root.join("scratch").as_path())
        );
        assert!(test.is_none());
        assert_eq!(file_tasks(env, &root.join("scratch/lib.go")), (None, None));
    }

    #[test]
    fn the_runners_report_is_read_line_by_line() {
        let run = TestEvent::parse(r#"{"Time":"2026-01-01T00:00:00Z","Action":"run","Package":"example.com/x","Test":"TestA"}"#).unwrap();
        assert_eq!(
            (run.action.as_str(), run.test.as_deref()),
            ("run", Some("TestA"))
        );
        assert_eq!(run.printed(), None);
        let output = TestEvent::parse(
            r#"{"Action":"output","Test":"TestA","Output":"    a_test.go:9: wrong\n"}"#,
        )
        .unwrap();
        assert_eq!(output.printed(), Some("    a_test.go:9: wrong\n"));
        let fail = TestEvent::parse(r#"{"Action":"fail","Test":"TestA","Elapsed":0.25}"#).unwrap();
        assert_eq!((fail.action.as_str(), fail.elapsed), ("fail", Some(0.25)));
        let built = TestEvent::parse(r#"{"ImportPath":"example.com/x","Action":"build-output","Output":"./a.go:3:1: syntax error\n"}"#).unwrap();
        assert_eq!(built.printed(), Some("./a.go:3:1: syntax error\n"));
        // What is not JSON is the tools talking, not an event.
        assert_eq!(TestEvent::parse("# example.com/x [build failed]"), None);
        assert_eq!(TestEvent::parse("{ not json"), None);
    }
}
