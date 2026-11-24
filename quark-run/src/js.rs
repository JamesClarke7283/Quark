// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! JavaScript and TypeScript: the runtime, the package manager, scripts from
//! `package.json` and the test runner.

use std::{
    collections::BTreeSet,
    fmt,
    path::{Path, PathBuf},
};

use quark_protocol::{
    debug::DebugSpec,
    fs::JsRuntime,
    lang::{RunnableKind, RunnableSite},
    task::{TaskKind, TaskSpec},
};
use serde::{
    Deserialize, Deserializer,
    de::{IgnoredAny, MapAccess, SeqAccess, Visitor},
};

use crate::{
    Env, spec,
    util::{self, strs},
};

/// Extensions of files a JavaScript runtime can be pointed at.
pub(crate) const EXTENSIONS: &[&str] = &["js", "mjs", "cjs", "ts", "mts", "cts", "jsx", "tsx"];

/// Whether `path` is a JavaScript or TypeScript source file.
pub(crate) fn is_js_file(path: &Path) -> bool {
    EXTENSIONS.contains(&util::extension(path).as_str())
}

/// Whether `path` looks like a test file: `*.test.*`, `*.spec.*` or anything
/// inside a `__tests__` directory.
pub(crate) fn is_test_file(path: &Path) -> bool {
    if !is_js_file(path) {
        return false;
    }
    let name = util::file_name(path).to_ascii_lowercase();
    let stem = name.rsplit_once('.').map(|(stem, _)| stem).unwrap_or(&name);
    stem.ends_with(".test")
        || stem.ends_with(".spec")
        || path
            .parent()
            .is_some_and(|dir| dir.components().any(|c| c.as_os_str() == "__tests__"))
}

// ---------------------------------------------------------------------------
// package.json
// ---------------------------------------------------------------------------

/// The parts of a `package.json` detection looks at.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Package {
    /// The directory of the manifest.
    pub dir: PathBuf,
    pub name: Option<String>,
    /// Scripts in the order they are written in the file.
    pub scripts: Vec<(String, String)>,
    /// Names of all dependencies, of every kind.
    pub deps: BTreeSet<String>,
    /// The `packageManager` field, e.g. `pnpm@9.1.0`.
    pub package_manager: Option<String>,
    /// Whether the file has a top-level `jest` configuration.
    pub has_jest_config: bool,
}

impl Package {
    pub(crate) fn manifest(&self) -> PathBuf {
        self.dir.join("package.json")
    }

    pub(crate) fn script(&self, name: &str) -> Option<&str> {
        self.scripts
            .iter()
            .find(|(script, _)| script == name)
            .map(|(_, command)| command.as_str())
    }

    fn has_dep(&self, name: &str) -> bool {
        self.deps.contains(name)
    }
}

/// The entries of a JSON object in file order; anything that is not an
/// object is read as empty rather than rejected, because one odd field must
/// not make the whole manifest unreadable.
#[derive(Debug, Default)]
struct Entries(Vec<(String, serde_json::Value)>);

impl<'de> Deserialize<'de> for Entries {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct EntriesVisitor;

        impl<'de> Visitor<'de> for EntriesVisitor {
            type Value = Entries;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("any JSON value")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Entries, A::Error> {
                let mut entries = Vec::new();
                while let Some(entry) = map.next_entry::<String, serde_json::Value>()? {
                    entries.push(entry);
                }
                Ok(Entries(entries))
            }

            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Entries, A::Error> {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(Entries::default())
            }

            fn visit_bool<E>(self, _: bool) -> Result<Entries, E> {
                Ok(Entries::default())
            }

            fn visit_i64<E>(self, _: i64) -> Result<Entries, E> {
                Ok(Entries::default())
            }

            fn visit_u64<E>(self, _: u64) -> Result<Entries, E> {
                Ok(Entries::default())
            }

            fn visit_f64<E>(self, _: f64) -> Result<Entries, E> {
                Ok(Entries::default())
            }

            fn visit_str<E>(self, _: &str) -> Result<Entries, E> {
                Ok(Entries::default())
            }

            fn visit_unit<E>(self) -> Result<Entries, E> {
                Ok(Entries::default())
            }
        }

        deserializer.deserialize_any(EntriesVisitor)
    }
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct RawPackage {
    name: Option<serde_json::Value>,
    scripts: Entries,
    dependencies: Entries,
    dev_dependencies: Entries,
    peer_dependencies: Entries,
    optional_dependencies: Entries,
    package_manager: Option<serde_json::Value>,
    jest: Option<serde_json::Value>,
}

/// Parse the text of a `package.json` that lives in `dir`.
pub(crate) fn parse_package(dir: &Path, text: &str) -> Option<Package> {
    let raw: RawPackage = serde_json::from_str(text).ok()?;
    let text_of = |value: Option<serde_json::Value>| match value {
        Some(serde_json::Value::String(text)) if !text.trim().is_empty() => Some(text),
        _ => None,
    };
    let mut deps = BTreeSet::new();
    for group in [
        raw.dependencies,
        raw.dev_dependencies,
        raw.peer_dependencies,
        raw.optional_dependencies,
    ] {
        deps.extend(group.0.into_iter().map(|(name, _)| name));
    }
    Some(Package {
        dir: dir.to_path_buf(),
        name: text_of(raw.name),
        scripts: raw
            .scripts
            .0
            .into_iter()
            .filter_map(|(name, command)| match command {
                serde_json::Value::String(command) => Some((name, command)),
                _ => None,
            })
            .collect(),
        deps,
        package_manager: text_of(raw.package_manager),
        has_jest_config: raw.jest.is_some_and(|jest| !jest.is_null()),
    })
}

/// The `package.json` in `dir`, if it has one that parses.
pub(crate) fn read_package(dir: &Path) -> Option<Package> {
    let text = util::read_text(&dir.join("package.json"), 4 * 1024 * 1024)?;
    parse_package(dir, &text)
}

/// `dir` and the directories above it that belong to the same project:
/// up to the workspace root for a directory inside the workspace, otherwise
/// up to the enclosing repository (a directory containing `.git`), a few
/// levels at most.
pub(crate) fn project_dirs<'p>(env: Env<'_>, dir: &'p Path) -> Vec<&'p Path> {
    let root = env.root();
    let inside = util::is_under(dir, root);
    let mut dirs = Vec::new();
    for (level, ancestor) in dir.ancestors().enumerate() {
        dirs.push(ancestor);
        let top = if inside {
            util::same_path(ancestor, root)
        } else {
            ancestor.join(".git").exists() || level >= 6
        };
        if top {
            break;
        }
    }
    dirs
}

/// The nearest `package.json` in or above `dir` (see [`project_dirs`]).
pub(crate) fn nearest_package(env: Env<'_>, dir: &Path) -> Option<Package> {
    project_dirs(env, dir).into_iter().find_map(read_package)
}

// ---------------------------------------------------------------------------
// Runtime and package manager
// ---------------------------------------------------------------------------

fn runtime_from_setting(setting: &str) -> Option<JsRuntime> {
    match setting.trim().to_ascii_lowercase().as_str() {
        "bun" => Some(JsRuntime::Bun),
        "node" | "nodejs" | "node.js" => Some(JsRuntime::Node),
        "deno" => Some(JsRuntime::Deno),
        _ => None,
    }
}

/// The runtime the files of a project say it is written for, if they say.
fn runtime_from_markers(env: Env<'_>, dir: &Path) -> Option<JsRuntime> {
    for dir in project_dirs(env, dir) {
        if ["bun.lock", "bun.lockb", "bunfig.toml"]
            .iter()
            .any(|marker| dir.join(marker).is_file())
        {
            return Some(JsRuntime::Bun);
        }
        if let Some(package) = read_package(dir) {
            let by_manager = package
                .package_manager
                .as_deref()
                .is_some_and(|pm| pm.starts_with("bun@"));
            if by_manager || package.has_dep("@types/bun") || package.has_dep("bun-types") {
                return Some(JsRuntime::Bun);
            }
        }
        if ["deno.json", "deno.jsonc", "deno.lock"]
            .iter()
            .any(|marker| dir.join(marker).is_file())
        {
            return Some(JsRuntime::Deno);
        }
    }
    None
}

/// The JavaScript runtime for `dir`: the user's setting, else what the
/// project's files say, else what is installed (Node, then Bun, then Deno).
pub(crate) fn runtime_for(env: Env<'_>, dir: &Path) -> Option<JsRuntime> {
    runtime_from_setting(&env.ctx.settings.js_runtime)
        .or_else(|| runtime_from_markers(env, dir))
        .or_else(|| {
            [JsRuntime::Node, JsRuntime::Bun, JsRuntime::Deno]
                .into_iter()
                .find(|runtime| env.tools.has(runtime.program()))
        })
}

/// [`runtime_for`], falling back to Node so that running the task explains
/// what to install.
pub(crate) fn runtime_or_default(env: Env<'_>, dir: &Path) -> JsRuntime {
    runtime_for(env, dir).unwrap_or(JsRuntime::Node)
}

/// The tool that installs dependencies and runs scripts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PackageManager {
    Npm,
    Pnpm,
    Yarn,
    Bun,
    Deno,
}

impl PackageManager {
    pub(crate) fn program(self) -> &'static str {
        match self {
            PackageManager::Npm => "npm",
            PackageManager::Pnpm => "pnpm",
            PackageManager::Yarn => "yarn",
            PackageManager::Bun => "bun",
            PackageManager::Deno => "deno",
        }
    }

    /// The command that runs a `package.json` script.
    fn run_script(self, script: &str) -> (String, Vec<String>) {
        let verb = if self == PackageManager::Deno {
            "task"
        } else {
            "run"
        };
        (self.program().to_owned(), strs(&[verb, script]))
    }

    /// The command prefix that runs a tool from the project's dependencies.
    fn exec(self) -> (String, Vec<String>) {
        match self {
            PackageManager::Npm => ("npx".to_owned(), Vec::new()),
            PackageManager::Pnpm => ("pnpm".to_owned(), strs(&["exec"])),
            PackageManager::Yarn => ("yarn".to_owned(), Vec::new()),
            PackageManager::Bun => ("bun".to_owned(), strs(&["x"])),
            PackageManager::Deno => ("deno".to_owned(), strs(&["run", "-A"])),
        }
    }

    /// How to install the project's dependencies, for error messages.
    pub(crate) fn install_command(self) -> &'static str {
        match self {
            PackageManager::Npm => "npm install",
            PackageManager::Pnpm => "pnpm install",
            PackageManager::Yarn => "yarn install",
            PackageManager::Bun => "bun install",
            PackageManager::Deno => "deno install",
        }
    }
}

/// The package manager of the project `dir` belongs to: the `packageManager`
/// field, else the lock file, else the one that comes with the runtime.
pub(crate) fn package_manager(env: Env<'_>, dir: &Path, runtime: JsRuntime) -> PackageManager {
    let dirs = project_dirs(env, dir);
    for dir in &dirs {
        if let Some(field) = read_package(dir).and_then(|package| package.package_manager) {
            let name = field.split('@').next().unwrap_or_default();
            match name {
                "pnpm" => return PackageManager::Pnpm,
                "yarn" => return PackageManager::Yarn,
                "bun" => return PackageManager::Bun,
                "npm" => return PackageManager::Npm,
                _ => {}
            }
        }
    }
    for dir in &dirs {
        let has = |name: &str| dir.join(name).is_file();
        if has("bun.lock") || has("bun.lockb") {
            return PackageManager::Bun;
        }
        if has("pnpm-lock.yaml") {
            return PackageManager::Pnpm;
        }
        if has("yarn.lock") {
            return PackageManager::Yarn;
        }
        if has("package-lock.json") || has("npm-shrinkwrap.json") {
            return PackageManager::Npm;
        }
    }
    match runtime {
        JsRuntime::Bun => PackageManager::Bun,
        JsRuntime::Deno => PackageManager::Deno,
        JsRuntime::Node => PackageManager::Npm,
    }
}

// ---------------------------------------------------------------------------
// Running a file
// ---------------------------------------------------------------------------

/// The first Node.js that runs TypeScript without help (type stripping is on
/// by default from 22.18).
const NODE_RUNS_TYPESCRIPT: (u32, u32, u32) = (22, 18, 0);

/// A relative path that cannot be mistaken for a script or package name.
fn explicit_relative(arg: &str) -> String {
    if Path::new(arg).is_absolute() || arg.starts_with("./") || arg.starts_with("../") {
        arg.to_owned()
    } else {
        format!("./{}", arg.replace('\\', "/"))
    }
}

/// Whether Node can run `file` directly.
fn node_runs(env: Env<'_>, file: &Path) -> bool {
    match util::extension(file).as_str() {
        "ts" | "mts" | "cts" => env
            .tools
            .node_version()
            .is_none_or(|version| version >= NODE_RUNS_TYPESCRIPT),
        // JSX needs a transform no Node version has.
        "tsx" | "jsx" => false,
        _ => true,
    }
}

/// The directory commands for `file` run in: its package, else the
/// workspace root, else its own directory.
pub(crate) fn project_dir_for(env: Env<'_>, file: &Path) -> PathBuf {
    let dir = file.parent().unwrap_or(file);
    if let Some(package) = nearest_package(env, dir) {
        return package.dir;
    }
    if util::is_under(file, env.root()) {
        env.root().to_path_buf()
    } else {
        dir.to_path_buf()
    }
}

/// "Run <file>" with the project's runtime.
pub(crate) fn run_file_task(env: Env<'_>, file: &Path) -> TaskSpec {
    let cwd = project_dir_for(env, file);
    let runtime = runtime_or_default(env, &cwd);
    let arg = util::arg_path(file, &cwd);
    let mut debug_adapter = Some(runtime.program());
    let (program, args) = match runtime {
        JsRuntime::Bun => ("bun", vec!["run".to_owned(), explicit_relative(&arg)]),
        JsRuntime::Deno => {
            debug_adapter = None;
            ("deno", vec!["run".to_owned(), arg])
        }
        JsRuntime::Node if node_runs(env, file) => ("node", vec![arg]),
        JsRuntime::Node => {
            // The debugger attaches to Node itself, which cannot load this
            // file.
            debug_adapter = None;
            ("npx", vec!["--yes".to_owned(), "tsx".to_owned(), arg])
        }
    };
    let name = util::file_name(file);
    let mut task = spec::task(
        env.root(),
        TaskKind::Run,
        format!("Run {name}"),
        runtime.program(),
        program,
        args,
        &cwd,
    );
    task.debug = debug_adapter.map(|adapter| {
        Box::new(DebugSpec {
            name,
            adapter: adapter.to_owned(),
            program: util::path_str(file),
            cwd: Some(util::path_str(&cwd)),
            ..DebugSpec::default()
        })
    });
    task
}

// ---------------------------------------------------------------------------
// Scripts
// ---------------------------------------------------------------------------

/// Scripts npm runs by itself around installs and publishes: nothing a user
/// starts from a Run menu.
const LIFECYCLE_SCRIPTS: &[&str] = &[
    "preinstall",
    "install",
    "postinstall",
    "prepublish",
    "prepublishOnly",
    "prepare",
    "prepack",
    "postpack",
    "publish",
    "postpublish",
    "preversion",
    "version",
    "postversion",
    "preuninstall",
    "uninstall",
    "postuninstall",
    "dependencies",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum ScriptClass {
    /// With its rank: smaller comes first.
    Run(u8),
    Build(u8),
    Test(u8),
    Hidden,
}

/// Whether `name` is `base` followed by a variant suffix: `test:unit`,
/// `build-prod`, `test.e2e`.
fn is_variant(name: &str, base: &str) -> bool {
    name.strip_prefix(base)
        .is_some_and(|rest| rest.starts_with([':', '-', '.', '_']))
}

fn classify_script(name: &str, package: &Package) -> ScriptClass {
    if LIFECYCLE_SCRIPTS.contains(&name) {
        return ScriptClass::Hidden;
    }
    // `pretest` and `postbuild` run automatically around `test` and `build`.
    for prefix in ["pre", "post"] {
        if let Some(base) = name.strip_prefix(prefix)
            && !base.is_empty()
            && package.script(base).is_some()
        {
            return ScriptClass::Hidden;
        }
    }
    match name {
        "build" => ScriptClass::Build(0),
        "compile" => ScriptClass::Build(2),
        "typecheck" | "type-check" | "check-types" | "tsc" | "check" => ScriptClass::Build(3),
        "test" => ScriptClass::Test(0),
        "tests" => ScriptClass::Test(1),
        "dev" => ScriptClass::Run(0),
        "start" => ScriptClass::Run(1),
        "serve" => ScriptClass::Run(2),
        "preview" => ScriptClass::Run(3),
        _ if is_variant(name, "build") => ScriptClass::Build(1),
        _ if is_variant(name, "test") => ScriptClass::Test(1),
        _ => ScriptClass::Run(4),
    }
}

/// What a JavaScript package offers at the level of the whole project.
#[derive(Debug, Default)]
pub(crate) struct ProjectTasks {
    pub build: Vec<TaskSpec>,
    pub run: Vec<TaskSpec>,
    pub test: Vec<TaskSpec>,
    /// True when the package has a `build` script.
    pub has_build_step: bool,
}

/// The scripts of `package` as tasks: `dev`, `start`, `serve` and `preview`
/// lead the run list, `build` and type checks make the build list, `test`
/// the test list.
pub(crate) fn project_tasks(env: Env<'_>, package: &Package) -> ProjectTasks {
    let root = env.root();
    let runtime = runtime_or_default(env, &package.dir);
    let manager = package_manager(env, &package.dir, runtime);
    let manifest = util::display_path(&package.manifest(), root);

    let mut classified: Vec<(ScriptClass, usize, &str)> = package
        .scripts
        .iter()
        .enumerate()
        .map(|(index, (name, _))| (classify_script(name, package), index, name.as_str()))
        .collect();
    // By class and rank; scripts of equal rank keep their order in the file.
    classified.sort();

    let mut tasks = ProjectTasks {
        has_build_step: package.script("build").is_some(),
        ..ProjectTasks::default()
    };
    for (class, _, name) in classified {
        let (kind, list) = match class {
            ScriptClass::Run(_) => (TaskKind::Run, &mut tasks.run),
            ScriptClass::Build(_) => (TaskKind::Build, &mut tasks.build),
            ScriptClass::Test(_) => (TaskKind::Test, &mut tasks.test),
            ScriptClass::Hidden => continue,
        };
        let (program, args) = manager.run_script(name);
        list.push(spec::task(
            root,
            kind,
            format!("{name} ({manifest})"),
            manager.program(),
            program,
            args,
            &package.dir,
        ));
    }

    // A project that tests without a `test` script still has a way to run
    // all of its tests.
    if tasks.test.is_empty() {
        let runner = test_runner(env, None, &package.dir);
        let declared = match runner {
            JsRunner::Vitest | JsRunner::Jest => true,
            JsRunner::Bun => runtime == JsRuntime::Bun,
            JsRunner::Node => false,
        };
        if declared {
            let (program, args) = runner_command(env, runner, &package.dir);
            tasks.test.push(spec::task(
                root,
                TaskKind::Test,
                format!(
                    "Test with {}{}",
                    runner.as_str(),
                    spec::scope_suffix(&package.dir, root)
                ),
                runner.as_str(),
                program,
                args,
                &package.dir,
            ));
        }
    }
    tasks
}

// ---------------------------------------------------------------------------
// Test runners
// ---------------------------------------------------------------------------

/// The program that runs a project's tests.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(crate) enum JsRunner {
    Bun,
    Vitest,
    Jest,
    Node,
}

impl JsRunner {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            JsRunner::Bun => "bun",
            JsRunner::Vitest => "vitest",
            JsRunner::Jest => "jest",
            JsRunner::Node => "node",
        }
    }

    pub(crate) fn parse(text: &str) -> Option<JsRunner> {
        Some(match text {
            "bun" => JsRunner::Bun,
            "vitest" => JsRunner::Vitest,
            "jest" => JsRunner::Jest,
            "node" => JsRunner::Node,
            _ => return None,
        })
    }

    /// What separates the names of nested suites in the name a pattern is
    /// matched against. Vitest joined with a space before version 3 and
    /// with ` > ` since, so its patterns accept both.
    fn name_separator(self) -> &'static str {
        match self {
            JsRunner::Vitest => "(?: > | )",
            _ => " ",
        }
    }
}

/// The runner a test file is written for, judging by what it imports.
fn runner_from_imports(text: &str) -> Option<JsRunner> {
    let imports = |module: &str| {
        text.contains(&format!("\"{module}\"")) || text.contains(&format!("'{module}'"))
    };
    if imports("bun:test") {
        Some(JsRunner::Bun)
    } else if imports("vitest") {
        Some(JsRunner::Vitest)
    } else if imports("node:test") {
        Some(JsRunner::Node)
    } else if imports("@jest/globals") {
        Some(JsRunner::Jest)
    } else {
        None
    }
}

/// The runner the project `dir` belongs to is set up for, judging by its
/// dependencies, configuration files and `test` script.
fn runner_from_project(env: Env<'_>, dir: &Path) -> Option<JsRunner> {
    const CONFIG_EXTENSIONS: &[&str] = &["ts", "mts", "cts", "js", "mjs", "cjs", "json"];
    for dir in project_dirs(env, dir) {
        let has_config = |stem: &str| {
            CONFIG_EXTENSIONS
                .iter()
                .any(|ext| dir.join(format!("{stem}.{ext}")).is_file())
        };
        let package = read_package(dir);
        let script = package
            .as_ref()
            .and_then(|package| package.script("test"))
            .unwrap_or_default();
        let dep = |name: &str| package.as_ref().is_some_and(|package| package.has_dep(name));

        if dep("vitest") || has_config("vitest.config") || script.contains("vitest") {
            return Some(JsRunner::Vitest);
        }
        if dep("jest")
            || dep("ts-jest")
            || dep("@jest/globals")
            || dep("babel-jest")
            || has_config("jest.config")
            || package.as_ref().is_some_and(|package| package.has_jest_config)
            || script.contains("jest")
        {
            return Some(JsRunner::Jest);
        }
        if script.contains("bun test") {
            return Some(JsRunner::Bun);
        }
        if script.contains("node --test") {
            return Some(JsRunner::Node);
        }
    }
    None
}

/// The runner for a test file in `dir` whose text is `text` (when known):
/// what the file imports, else what the project is set up for, else the
/// runtime's own runner.
pub(crate) fn test_runner(env: Env<'_>, text: Option<&str>, dir: &Path) -> JsRunner {
    text.and_then(runner_from_imports)
        .or_else(|| runner_from_project(env, dir))
        .unwrap_or_else(|| match runtime_or_default(env, dir) {
            JsRuntime::Bun => JsRunner::Bun,
            JsRuntime::Node | JsRuntime::Deno => JsRunner::Node,
        })
}

/// A tool from the project's `node_modules/.bin`, looked up from `dir`
/// upwards.
pub(crate) fn local_bin(env: Env<'_>, dir: &Path, name: &str) -> Option<PathBuf> {
    project_dirs(env, dir).into_iter().find_map(|dir| {
        let bin = dir.join("node_modules").join(".bin");
        let candidates: &[&str] = if cfg!(windows) {
            &["cmd", "exe", "ps1"]
        } else {
            &[""]
        };
        candidates
            .iter()
            .map(|ext| {
                if ext.is_empty() {
                    bin.join(name)
                } else {
                    bin.join(format!("{name}.{ext}"))
                }
            })
            .find(|path| path.is_file())
    })
}

/// The command that starts `runner` for the project in `dir`, up to and
/// including its "run once" subcommand: `bun test`, `npx vitest run`,
/// `pnpm exec jest`, `node --test`.
pub(crate) fn runner_command(env: Env<'_>, runner: JsRunner, dir: &Path) -> (String, Vec<String>) {
    match runner {
        JsRunner::Bun => ("bun".to_owned(), strs(&["test"])),
        JsRunner::Node => ("node".to_owned(), strs(&["--test"])),
        JsRunner::Vitest | JsRunner::Jest => {
            let manager = package_manager(env, dir, runtime_or_default(env, dir));
            let (program, mut args) = manager.exec();
            args.push(if manager == PackageManager::Deno {
                format!("npm:{}", runner.as_str())
            } else {
                runner.as_str().to_owned()
            });
            if runner == JsRunner::Vitest {
                args.push("run".to_owned());
            }
            (program, args)
        }
    }
}

/// How a runner is told to run exactly `file` (given relative to the
/// working directory).
pub(crate) fn file_args(runner: JsRunner, file_arg: &str) -> Vec<String> {
    match runner {
        // Bun treats a bare argument as a filter on paths; `./` makes it a
        // file.
        JsRunner::Bun => vec![explicit_relative(file_arg)],
        // Jest treats arguments as regular expressions unless told not to.
        JsRunner::Jest => vec!["--runTestsByPath".to_owned(), file_arg.to_owned()],
        JsRunner::Vitest | JsRunner::Node => vec![file_arg.to_owned()],
    }
}

/// The arguments that restrict a run to the tests matching `pattern`.
pub(crate) fn pattern_args(runner: JsRunner, pattern: &str) -> Vec<String> {
    match runner {
        JsRunner::Node => vec![format!("--test-name-pattern={pattern}")],
        JsRunner::Bun | JsRunner::Vitest | JsRunner::Jest => {
            vec!["-t".to_owned(), pattern.to_owned()]
        }
    }
}

/// A piece of a test title: literal text, or a placeholder that the runner
/// fills in for each case of a parametrised test (`%s`, `$name`, `${expr}`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum TitlePart {
    Text(String),
    Wildcard,
}

/// Split a title as written in the source into literal text and
/// placeholders.
pub(crate) fn title_parts(title: &str) -> Vec<TitlePart> {
    let chars: Vec<char> = title.chars().collect();
    let mut parts: Vec<TitlePart> = Vec::new();
    let mut text = String::new();
    let wildcard = |text: &mut String, parts: &mut Vec<TitlePart>| {
        if !text.is_empty() {
            parts.push(TitlePart::Text(std::mem::take(text)));
        }
        if parts.last() != Some(&TitlePart::Wildcard) {
            parts.push(TitlePart::Wildcard);
        }
    };
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        let next = chars.get(i + 1).copied();
        match (c, next) {
            // printf-style: `%s`, `%d`, `%i`, `%f`, `%j`, `%o`, `%p`, `%#`, `%$`.
            ('%', Some('%')) => {
                text.push('%');
                i += 2;
            }
            ('%', Some('s' | 'd' | 'i' | 'f' | 'j' | 'o' | 'O' | 'p' | 'c' | '#' | '$')) => {
                wildcard(&mut text, &mut parts);
                i += 2;
            }
            // Template-literal and tagged-table placeholders: `${expr}`.
            ('$', Some('{')) => {
                let close = chars[i..].iter().position(|&c| c == '}');
                wildcard(&mut text, &mut parts);
                i = close.map_or(chars.len(), |offset| i + offset + 1);
            }
            // Object properties: `$name`, `$user.id`, `$#`.
            ('$', Some(n)) if n == '#' || n == '_' || n.is_alphabetic() => {
                wildcard(&mut text, &mut parts);
                i += 2;
                while chars
                    .get(i)
                    .is_some_and(|&c| c == '_' || c == '.' || c.is_alphanumeric())
                {
                    i += 1;
                }
            }
            _ => {
                text.push(c);
                i += 1;
            }
        }
    }
    if !text.is_empty() {
        parts.push(TitlePart::Text(text));
    }
    parts
}

/// Escape `text` for use inside a JavaScript regular expression.
fn regex_escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 8);
    for c in text.chars() {
        if matches!(
            c,
            '\\' | '^' | '$' | '.' | '*' | '+' | '?' | '(' | ')' | '[' | ']' | '{' | '}' | '|'
        ) {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

/// The regular expression for one title: escaped, with `.*` where the
/// runner substitutes values.
fn title_regex(title: &str) -> String {
    title_parts(title)
        .iter()
        .map(|part| match part {
            TitlePart::Text(text) => regex_escape(text),
            TitlePart::Wildcard => ".*".to_owned(),
        })
        .collect()
}

/// One alternative of a name pattern: the full name of a test (`describe`
/// titles, then its own) followed by the end of the name, or the name of a
/// suite followed by a separator so that everything inside it matches.
pub(crate) fn name_alternative(runner: JsRunner, titles: &[String], is_suite: bool) -> String {
    let separator = runner.name_separator();
    let mut out = titles
        .iter()
        .map(|title| title_regex(title))
        .collect::<Vec<_>>()
        .join(separator);
    out.push_str(if is_suite { separator } else { "$" });
    out
}

/// A pattern that matches names starting with any of the alternatives.
pub(crate) fn name_pattern(alternatives: &[String]) -> String {
    match alternatives {
        [only] => format!("^{only}"),
        many => format!("^(?:{})", many.join("|")),
    }
}

/// The task that runs the tests of `file` selected by `titles` (`describe`
/// titles, then possibly a test title; empty for the whole file).
pub(crate) fn test_task(env: Env<'_>, file: &Path, titles: &[String], is_suite: bool) -> TaskSpec {
    let cwd = project_dir_for(env, file);
    let text = util::read_text(file, 4 * 1024 * 1024);
    let runner = test_runner(env, text.as_deref(), &cwd);
    let (program, mut args) = runner_command(env, runner, &cwd);
    let file_arg = util::arg_path(file, &cwd);
    let pattern = (!titles.is_empty())
        .then(|| name_pattern(&[name_alternative(runner, titles, is_suite)]));
    match runner {
        // Node takes its options before the files.
        JsRunner::Node => {
            args.extend(pattern.iter().flat_map(|p| pattern_args(runner, p)));
            args.extend(file_args(runner, &file_arg));
        }
        _ => {
            args.extend(file_args(runner, &file_arg));
            args.extend(pattern.iter().flat_map(|p| pattern_args(runner, p)));
        }
    }
    let what = if titles.is_empty() {
        util::file_name(file)
    } else {
        titles.join(" > ")
    };
    spec::task(
        env.root(),
        TaskKind::Test,
        format!("Test {what}"),
        runner.as_str(),
        program,
        args,
        &cwd,
    )
}

/// A code lens of a JavaScript or TypeScript file as a task.
pub(crate) fn task_for_site(env: Env<'_>, file: &Path, site: &RunnableSite) -> Option<TaskSpec> {
    match site.kind {
        RunnableKind::Run => Some(run_file_task(env, file)),
        RunnableKind::Test => {
            let titles = if site.test_path.is_empty() {
                vec![site.label.clone()]
            } else {
                site.test_path.clone()
            };
            Some(test_task(env, file, &titles, site.is_suite))
        }
        RunnableKind::Bench | RunnableKind::Doc => None,
    }
}
