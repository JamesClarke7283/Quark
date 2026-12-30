// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! Python: which interpreter to use, what can be run and how tests run.

use std::path::{Path, PathBuf};

use quark_protocol::{
    debug::DebugSpec,
    lang::{RunnableKind, RunnableSite},
    task::{TaskKind, TaskSpec},
};

use crate::{
    Env, spec,
    util::{self, strs},
};

/// The `source` of Python tasks.
pub(crate) const SOURCE: &str = "python";

/// A program and the arguments that precede everything else.
pub(crate) type Command = (String, Vec<String>);

/// Files that make a directory a Python project.
const PROJECT_MARKERS: &[&str] = &[
    "pyproject.toml",
    "setup.py",
    "setup.cfg",
    "requirements.txt",
    "Pipfile",
    "manage.py",
    "uv.lock",
    "poetry.lock",
    "tox.ini",
    "pytest.ini",
];

/// Whether `dir` holds a Python project of its own.
pub(crate) fn is_project_dir(dir: &Path) -> bool {
    PROJECT_MARKERS
        .iter()
        .any(|marker| dir.join(marker).is_file())
}

/// The directory commands for `file` run in: the nearest project directory
/// between the file and the workspace root, the root itself when there is
/// none, or the file's directory for a file outside the workspace.
pub(crate) fn project_dir_for(env: Env<'_>, file: &Path) -> PathBuf {
    let root = env.root();
    if util::is_under(file, root) {
        for dir in file.ancestors().skip(1) {
            if util::same_path(dir, root) {
                break;
            }
            if is_project_dir(dir) {
                return dir.to_path_buf();
            }
        }
        return root.to_path_buf();
    }
    file.parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| root.to_path_buf())
}

/// The interpreter inside a virtual environment, if `venv` is one.
fn venv_python(venv: &Path) -> Option<PathBuf> {
    let candidates: &[&str] = if cfg!(windows) {
        &[
            "Scripts/python.exe",
            "Scripts/python3.exe",
            "bin/python.exe",
        ]
    } else {
        &["bin/python", "bin/python3"]
    };
    candidates
        .iter()
        .map(|candidate| venv.join(candidate))
        .find(|path| path.is_file())
}

/// The interpreter name to try when nothing was found, so that running the
/// task explains how to install Python.
fn default_python() -> Command {
    let name = if cfg!(windows) { "python" } else { "python3" };
    (name.to_owned(), Vec::new())
}

/// The interpreter the user configured, which may be a path, a program name
/// or a command line such as `uv run python`.
fn configured_python(env: Env<'_>, setting: &str) -> Command {
    let resolve = |text: &str| -> String {
        let path = Path::new(text);
        if path.is_relative() && path.components().count() > 1 {
            util::path_str(&util::absolute(path, env.root()))
        } else {
            text.to_owned()
        }
    };
    let whole = resolve(setting);
    let exists = |program: &str| {
        if Path::new(program).components().count() > 1 {
            Path::new(program).exists()
        } else {
            env.tools.has(program)
        }
    };
    if exists(&whole) {
        return (whole, Vec::new());
    }
    match quark_proc::split_command_line(setting) {
        Ok(words) if words.len() > 1 => (resolve(&words[0]), words[1..].to_vec()),
        _ => (whole, Vec::new()),
    }
}

/// The Python to use for the project in `dir`: program and leading
/// arguments. See [`crate::python_command`] for the order of preference.
pub(crate) fn python_for(env: Env<'_>, dir: &Path) -> Option<Command> {
    let root = env.root();
    let setting = env.ctx.settings.python.trim();
    if !setting.is_empty() {
        return Some(configured_python(env, setting));
    }
    let mut dirs = vec![dir];
    if !util::same_path(dir, root) {
        dirs.push(root);
    }
    if dirs.iter().any(|d| d.join("uv.lock").is_file()) && env.tools.has("uv") {
        return Some(("uv".to_owned(), strs(&["run", "python"])));
    }
    for base in &dirs {
        for name in [".venv", "venv", "env"] {
            if let Some(python) = venv_python(&base.join(name)) {
                return Some((util::path_str(&python), Vec::new()));
            }
        }
    }
    // One in a folder between the two, or of a kind not looked for above.
    if let Some(python) = quark_proc::venv::Venv::find(dir, root).and_then(|venv| venv.python) {
        return Some((util::path_str(&python), Vec::new()));
    }
    if let Some(venv) = env.tools.env_var("VIRTUAL_ENV")
        && let Some(python) = venv_python(Path::new(&venv))
    {
        return Some((util::path_str(&python), Vec::new()));
    }
    let names: &[&str] = if cfg!(windows) {
        &["python", "python3"]
    } else {
        &["python3", "python"]
    };
    if let Some(name) = names.iter().find(|name| env.tools.has(name)) {
        return Some(((*name).to_owned(), Vec::new()));
    }
    if cfg!(windows) && env.tools.has("py") {
        return Some(("py".to_owned(), strs(&["-3"])));
    }
    None
}

/// [`python_for`], falling back to a name whose absence is explained when
/// the task runs.
pub(crate) fn python_or_default(env: Env<'_>, dir: &Path) -> Command {
    python_for(env, dir).unwrap_or_else(default_python)
}

fn is_identifier(text: &str) -> bool {
    let mut chars = text.chars();
    chars.next().is_some_and(|c| c == '_' || c.is_alphabetic())
        && chars.all(|c| c == '_' || c.is_alphanumeric())
}

fn is_dotted_name(text: &str) -> bool {
    !text.is_empty() && text.split('.').all(is_identifier)
}

/// Where a module lives for the import system.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ModulePath {
    /// The directory that has to be on `sys.path`.
    pub base: PathBuf,
    /// `pkg.sub.module`.
    pub dotted: String,
    /// Whether the file is inside a package (a directory with
    /// `__init__.py`).
    pub in_package: bool,
}

/// The dotted name of `file` and the directory it is importable from.
///
/// Packages are the directories with an `__init__.py` between the file and
/// `stop` (which is never treated as a package itself). `__main__.py` names
/// its package. `None` for `__init__.py` and for names Python cannot import.
pub(crate) fn module_path(file: &Path, stop: &Path) -> Option<ModulePath> {
    let stem = file.file_stem()?.to_str()?;
    let mut parts: Vec<String> = Vec::new();
    match stem {
        "__init__" => return None,
        "__main__" => {}
        other => parts.push(other.to_owned()),
    }
    let mut dir = file.parent()?;
    let mut in_package = false;
    for _ in 0..64 {
        if util::same_path(dir, stop) || !dir.join("__init__.py").is_file() {
            break;
        }
        parts.insert(0, dir.file_name()?.to_str()?.to_owned());
        in_package = true;
        dir = dir.parent()?;
    }
    if parts.is_empty() || !parts.iter().all(|part| is_identifier(part)) {
        return None;
    }
    Some(ModulePath {
        base: dir.to_path_buf(),
        dotted: parts.join("."),
        in_package,
    })
}

/// `PYTHONPATH` with `base` in front of what the application already has.
fn python_path(env: Env<'_>, bases: &[&Path]) -> String {
    let mut dirs: Vec<PathBuf> = bases.iter().map(|base| base.to_path_buf()).collect();
    if let Some(existing) = env.tools.env_var("PYTHONPATH") {
        dirs.extend(std::env::split_paths(&existing));
    }
    std::env::join_paths(dirs)
        .map(|joined| joined.to_string_lossy().into_owned())
        .unwrap_or_else(|_| bases.first().map(|b| util::path_str(b)).unwrap_or_default())
}

/// Put `base` on the module search path of `task` unless Python already
/// looks there (it is the working directory).
fn add_import_base(env: Env<'_>, task: &mut TaskSpec, base: &Path, cwd: &Path) {
    if !util::same_path(base, cwd) {
        task.env
            .insert("PYTHONPATH".to_owned(), python_path(env, &[base]));
    }
}

/// "Run <file>": the file as a script, or as a module when it is part of a
/// package (so that its relative imports work).
pub(crate) fn run_file_task(env: Env<'_>, file: &Path) -> TaskSpec {
    let cwd = project_dir_for(env, file);
    let (program, mut args) = python_or_default(env, &cwd);
    let module = module_path(file, &cwd).filter(|module| module.in_package);
    match &module {
        Some(module) => {
            args.push("-m".to_owned());
            args.push(module.dotted.clone());
        }
        None => args.push(util::arg_path(file, &cwd)),
    }
    let name = util::file_name(file);
    let mut task = spec::task(
        env.root(),
        TaskKind::Run,
        format!("Run {name}"),
        SOURCE,
        program,
        args,
        &cwd,
    );
    if let Some(module) = &module {
        add_import_base(env, &mut task, &module.base, &cwd);
    }
    task.debug = Some(Box::new(DebugSpec {
        name,
        adapter: "debugpy".to_owned(),
        program: util::path_str(file),
        cwd: Some(util::path_str(&cwd)),
        env: task.env.clone(),
        ..DebugSpec::default()
    }));
    task
}

/// Whether `name` looks like a test module to pytest and unittest.
pub(crate) fn is_test_file_name(name: &str) -> bool {
    let Some(stem) = name.strip_suffix(".py") else {
        return false;
    };
    stem.starts_with("test_") || stem.ends_with("_test")
}

// ---------------------------------------------------------------------------
// pytest or unittest
// ---------------------------------------------------------------------------

/// The framework that runs a project's tests.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PyRunner {
    Pytest,
    Unittest,
}

impl PyRunner {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            PyRunner::Pytest => "pytest",
            PyRunner::Unittest => "unittest",
        }
    }
}

/// The distribution name at the start of a requirement such as
/// `pytest-cov>=4 ; python_version < "3.13"`, normalised.
fn requirement_name(requirement: &str) -> String {
    requirement
        .trim()
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        .collect::<String>()
        .to_ascii_lowercase()
        .replace(['_', '.'], "-")
}

/// pytest itself or one of its plugins.
fn is_pytest_requirement(requirement: &str) -> bool {
    let name = requirement_name(requirement);
    name == "pytest" || name.starts_with("pytest-")
}

/// Whether a `pyproject.toml` mentions pytest: as a dependency in any of the
/// places tools keep them, or as a `[tool.pytest]` table.
fn toml_mentions_pytest(value: &toml::Value) -> bool {
    match value {
        toml::Value::Array(items) => items.iter().any(|item| match item {
            toml::Value::String(requirement) => is_pytest_requirement(requirement),
            other => toml_mentions_pytest(other),
        }),
        toml::Value::Table(table) => table
            .iter()
            .any(|(key, value)| is_pytest_requirement(key) || toml_mentions_pytest(value)),
        _ => false,
    }
}

/// Whether the project in `dir` is set up for pytest, judging by its files.
fn project_declares_pytest(dir: &Path) -> bool {
    const SMALL: u64 = 2 * 1024 * 1024;
    if dir.join("pytest.ini").is_file() || dir.join("conftest.py").is_file() {
        return true;
    }
    if let Some(text) = util::read_text(&dir.join("pyproject.toml"), SMALL)
        && let Ok(table) = toml::from_str::<toml::Table>(&text)
        && toml_mentions_pytest(&toml::Value::Table(table))
    {
        return true;
    }
    // `[pytest]` in tox.ini, `[tool:pytest]` in setup.cfg, or pytest among
    // the dependencies these files list.
    for file in ["tox.ini", "setup.cfg", "Pipfile"] {
        if let Some(text) = util::read_text(&dir.join(file), SMALL)
            && text.contains("pytest")
        {
            return true;
        }
    }
    // Lock files list every installed distribution.
    for lock in ["uv.lock", "poetry.lock"] {
        if let Some(text) = util::read_text(&dir.join(lock), 32 * 1024 * 1024)
            && text.contains("name = \"pytest\"")
        {
            return true;
        }
    }
    std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|entry| {
            let name = entry.file_name().to_string_lossy().to_ascii_lowercase();
            name.ends_with(".txt")
                && (name.contains("requirements") || name.contains("constraints"))
        })
        .filter_map(|entry| util::read_text(&entry.path(), SMALL))
        .any(|text| text.lines().any(is_pytest_requirement))
}

/// Whether the virtual environment `python` belongs to has pytest installed,
/// judged without starting the interpreter. `None` when `python` is not
/// inside a virtual environment.
fn venv_has_pytest(python: &Path) -> Option<bool> {
    let bin = python.parent()?;
    let venv = bin.parent()?;
    if !venv.join("pyvenv.cfg").is_file() {
        return None;
    }
    if ["pytest", "pytest.exe", "py.test"]
        .iter()
        .any(|name| bin.join(name).is_file())
    {
        return Some(true);
    }
    let windows_site = venv.join("Lib").join("site-packages").join("pytest");
    if windows_site.is_dir() {
        return Some(true);
    }
    let in_lib = std::fs::read_dir(venv.join("lib"))
        .into_iter()
        .flatten()
        .flatten()
        .any(|entry| entry.path().join("site-packages").join("pytest").is_dir());
    Some(in_lib)
}

/// Whether tests of the project in `dir` run with pytest: when the project
/// declares it, or when the environment has it installed.
pub(crate) fn test_runner(env: Env<'_>, dir: &Path, python: &Command) -> PyRunner {
    let root = env.root();
    if project_declares_pytest(dir)
        || (!util::same_path(dir, root) && project_declares_pytest(root))
    {
        return PyRunner::Pytest;
    }
    let (program, args) = python;
    let program_path = Path::new(program);
    let installed = if program == "uv" {
        // `uv run` may create or sync the environment: never start it just
        // to look. The project's own environment is `.venv`.
        venv_python(&dir.join(".venv"))
            .and_then(|python| venv_has_pytest(&python))
            .unwrap_or(false)
    } else if let Some(found) = program_path
        .is_absolute()
        .then(|| venv_has_pytest(program_path))
        .flatten()
    {
        found
    } else {
        env.tools.python_has_module(program, args, "pytest")
    };
    if installed {
        PyRunner::Pytest
    } else {
        PyRunner::Unittest
    }
}

// ---------------------------------------------------------------------------
// Project-level tasks
// ---------------------------------------------------------------------------

/// What a Python project offers at the level of the whole project.
#[derive(Debug, Default)]
pub(crate) struct ProjectTasks {
    pub run: Vec<TaskSpec>,
    pub test: Vec<TaskSpec>,
}

fn read_pyproject(dir: &Path) -> Option<toml::Table> {
    let text = util::read_text(&dir.join("pyproject.toml"), 2 * 1024 * 1024)?;
    toml::from_str(&text).ok()
}

/// The name of the project in `dir`: `[project].name`, `[tool.poetry].name`
/// or the directory's name.
pub(crate) fn project_name(dir: &Path) -> String {
    let from_pyproject = read_pyproject(dir).and_then(|table| {
        let name = |path: &[&str]| -> Option<String> {
            let mut value = table.get(path[0])?;
            for key in &path[1..] {
                value = value.get(key)?;
            }
            value.as_str().map(str::to_owned)
        };
        name(&["project", "name"]).or_else(|| name(&["tool", "poetry", "name"]))
    });
    from_pyproject.unwrap_or_else(|| util::file_name(dir))
}

/// `name = "module:attr"` console scripts declared in `pyproject.toml`.
fn script_entries(pyproject: &toml::Table) -> Vec<(String, String)> {
    let mut entries: Vec<(String, String)> = Vec::new();
    let tables = [
        pyproject.get("project").and_then(|p| p.get("scripts")),
        pyproject.get("project").and_then(|p| p.get("gui-scripts")),
        pyproject
            .get("tool")
            .and_then(|t| t.get("poetry"))
            .and_then(|p| p.get("scripts")),
    ];
    for table in tables.into_iter().flatten().filter_map(|t| t.as_table()) {
        for (name, target) in table {
            if let Some(target) = target.as_str()
                && !entries.iter().any(|(existing, _)| existing == name)
            {
                entries.push((name.clone(), target.to_owned()));
            }
        }
    }
    entries
}

/// Split an entry point `pkg.cli:main [extra]` into module and callable.
fn parse_entry_point(target: &str) -> Option<(String, Option<String>)> {
    let target = target.split('[').next()?.trim();
    let (module, attr) = match target.split_once(':') {
        Some((module, attr)) => (module.trim(), Some(attr.trim())),
        None => (target, None),
    };
    if !is_dotted_name(module) || attr.is_some_and(|attr| !is_dotted_name(attr)) {
        return None;
    }
    Some((module.to_owned(), attr.map(str::to_owned)))
}

/// The task that runs a console script without it being installed: what the
/// generated launcher does, spelled out.
fn script_task(
    env: Env<'_>,
    dir: &Path,
    python: &Command,
    name: &str,
    target: &str,
) -> Option<TaskSpec> {
    let (module, attr) = parse_entry_point(target)?;
    let (program, mut args) = python.clone();
    match &attr {
        Some(attr) => {
            let object = attr.split('.').next().unwrap_or(attr);
            let quoted = name.replace('\\', "\\\\").replace('\'', "\\'");
            args.push("-c".to_owned());
            args.push(format!(
                "import sys; from {module} import {object}; sys.argv[0] = '{quoted}'; sys.exit({attr}())"
            ));
        }
        None => {
            args.push("-m".to_owned());
            args.push(module.clone());
        }
    }
    let mut task = spec::task(
        env.root(),
        TaskKind::Run,
        format!("Run {name}{}", spec::scope_suffix(dir, env.root())),
        SOURCE,
        program,
        args,
        dir,
    );
    task.detail = format!("{name} = {target} (pyproject.toml)");
    // The `src` layout: the package is importable from `src/` unless the
    // project is installed.
    let top = module.split('.').next().unwrap_or(&module);
    let src = dir.join("src");
    let in_src = src.join(top).is_dir() || src.join(format!("{top}.py")).is_file();
    let in_dir = dir.join(top).is_dir() || dir.join(format!("{top}.py")).is_file();
    if in_src && !in_dir {
        add_import_base(env, &mut task, &src, dir);
    }
    Some(task)
}

/// Packages (directories with `__init__.py`) directly inside `base` that can
/// be run with `python -m`, i.e. have a `__main__.py`.
fn runnable_packages(base: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(base)
        .into_iter()
        .flatten()
        .flatten()
        .take(512)
        .filter_map(|entry| {
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().into_owned();
            (is_identifier(&name)
                && path.join("__main__.py").is_file()
                && path.join("__init__.py").is_file())
            .then_some(name)
        })
        .collect();
    names.sort();
    names
}

/// Whether the project in `dir` appears to have tests at all.
fn has_tests(dir: &Path) -> bool {
    if dir.join("tests").is_dir() || dir.join("test").is_dir() || dir.join("conftest.py").is_file()
    {
        return true;
    }
    std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .take(2048)
        .any(|entry| is_test_file_name(&entry.file_name().to_string_lossy()))
}

/// Project-level run and test tasks of the Python project in `dir`.
pub(crate) fn project_tasks(env: Env<'_>, dir: &Path) -> ProjectTasks {
    let root = env.root();
    let suffix = spec::scope_suffix(dir, root);
    let python = python_or_default(env, dir);
    let mut tasks = ProjectTasks::default();

    if let Some(pyproject) = read_pyproject(dir) {
        for (name, target) in script_entries(&pyproject) {
            tasks
                .run
                .extend(script_task(env, dir, &python, &name, &target));
        }
    }

    if dir.join("manage.py").is_file() {
        let (program, mut args) = python.clone();
        args.extend(strs(&["manage.py", "runserver"]));
        tasks.run.push(spec::task(
            root,
            TaskKind::Run,
            format!("Run Django server{suffix}"),
            SOURCE,
            program,
            args,
            dir,
        ));
    }

    for base in [dir.to_path_buf(), dir.join("src")] {
        for name in ["main.py", "app.py", "__main__.py"] {
            let file = base.join(name);
            if !file.is_file() {
                continue;
            }
            // The same task the file gets when it is the active one, so the
            // two are recognised as one.
            let mut task = run_file_task(env, &file);
            task.label = format!("Run {}{suffix}", util::display_path(&file, dir));
            tasks.run.push(task);
        }
    }

    for base in [dir.to_path_buf(), dir.join("src")] {
        for package in runnable_packages(&base) {
            let (program, mut args) = python.clone();
            args.extend(["-m".to_owned(), package.clone()]);
            let mut task = spec::task(
                root,
                TaskKind::Run,
                format!("Run {package}{suffix}"),
                SOURCE,
                program,
                args,
                dir,
            );
            add_import_base(env, &mut task, &base, dir);
            task.debug = Some(Box::new(DebugSpec {
                name: package.clone(),
                adapter: "debugpy".to_owned(),
                program: util::path_str(&base.join(&package).join("__main__.py")),
                cwd: Some(util::path_str(dir)),
                env: task.env.clone(),
                ..DebugSpec::default()
            }));
            tasks.run.push(task);
        }
    }

    if has_tests(dir) || project_declares_pytest(dir) {
        let (program, mut args) = python.clone();
        let label = match test_runner(env, dir, &python) {
            PyRunner::Pytest => {
                args.extend(strs(&["-m", "pytest"]));
                "Test with pytest"
            }
            PyRunner::Unittest => {
                args.extend(strs(&["-m", "unittest", "discover"]));
                // Discovery only descends into packages: a plain `tests`
                // directory has to be named as the place to start.
                for tests in ["tests", "test"] {
                    let tests_dir = dir.join(tests);
                    if tests_dir.is_dir() && !tests_dir.join("__init__.py").is_file() {
                        args.extend(["-s".to_owned(), tests.to_owned()]);
                        break;
                    }
                }
                "Test with unittest"
            }
        };
        tasks.test.push(spec::task(
            root,
            TaskKind::Test,
            format!("{label}{suffix}"),
            SOURCE,
            program,
            args,
            dir,
        ));
    }
    tasks
}

// ---------------------------------------------------------------------------
// Tests of one file
// ---------------------------------------------------------------------------

/// How pytest names `file`: its path relative to the working directory with
/// `/`, or the absolute path for a file elsewhere.
pub(crate) fn pytest_path(file: &Path, cwd: &Path) -> String {
    match util::rel_slash(file, cwd) {
        Some(rel) if !rel.is_empty() => rel,
        _ => util::path_str(file),
    }
}

/// How unittest loads `file`: the dotted module and the directory it is
/// imported from (the directory above its outermost package, or its own
/// directory, like `unittest discover -s`).
pub(crate) fn unittest_module(file: &Path, cwd: &Path) -> Option<ModulePath> {
    module_path(file, cwd)
}

/// The task that runs the tests of `file` selected by `path` (class and
/// function names; empty for the whole file).
pub(crate) fn test_task(env: Env<'_>, file: &Path, path: &[String]) -> Option<TaskSpec> {
    let cwd = project_dir_for(env, file);
    let python = python_or_default(env, &cwd);
    let (program, mut args) = python.clone();
    let what = if path.is_empty() {
        util::file_name(file)
    } else {
        path.join("::")
    };
    let mut import_base = None;
    match test_runner(env, &cwd, &python) {
        PyRunner::Pytest => {
            let mut node = pytest_path(file, &cwd);
            for part in path {
                node.push_str("::");
                node.push_str(part);
            }
            args.extend(["-m".to_owned(), "pytest".to_owned(), node, "-q".to_owned()]);
        }
        PyRunner::Unittest => {
            let module = unittest_module(file, &cwd)?;
            let mut target = module.dotted.clone();
            for part in path {
                target.push('.');
                target.push_str(part);
            }
            args.extend(["-m".to_owned(), "unittest".to_owned(), target]);
            import_base = Some(module.base);
        }
    }
    let mut task = spec::task(
        env.root(),
        TaskKind::Test,
        format!("Test {what}"),
        SOURCE,
        program,
        args,
        &cwd,
    );
    if let Some(base) = import_base {
        add_import_base(env, &mut task, &base, &cwd);
    }
    Some(task)
}

/// A code lens of a Python file as a task.
pub(crate) fn task_for_site(env: Env<'_>, file: &Path, site: &RunnableSite) -> Option<TaskSpec> {
    match site.kind {
        RunnableKind::Run => Some(run_file_task(env, file)),
        RunnableKind::Test => {
            let path = if site.test_path.is_empty() {
                vec![site.label.clone()]
            } else {
                site.test_path.clone()
            };
            test_task(env, file, &path)
        }
        RunnableKind::Bench | RunnableKind::Doc => None,
    }
}
