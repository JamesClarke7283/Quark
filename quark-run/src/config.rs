// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! The user's own tasks: `.quark/tasks.toml`.

use std::{
    collections::{BTreeMap, HashSet},
    path::{Path, PathBuf},
};

use quark_protocol::{
    Error, ErrorKind, Result,
    debug::DebugSpec,
    task::{DebugDef, NamedTaskDef, TaskDef, TaskKind, TaskSpec, TasksFile},
};

use crate::{Env, spec, util};

/// The `source` of tasks that come from `.quark/tasks.toml`.
pub(crate) const SOURCE: &str = ".quark";

/// Where the file lives, relative to the workspace root.
const FILE: &str = ".quark/tasks.toml";

fn tasks_path(root: &Path) -> PathBuf {
    root.join(".quark").join("tasks.toml")
}

/// Parse `.quark/tasks.toml`.
///
/// `Ok(None)` when the file does not exist. A file that does not parse, or
/// that has fields the schema does not know, is an
/// [`ErrorKind::InvalidInput`] error whose message names the line.
pub fn load_tasks_file(root: &Path) -> Result<Option<TasksFile>> {
    let path = tasks_path(root);
    let bytes = match std::fs::read(&path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(Error::new(
                ErrorKind::Io,
                format!("Could not read `{FILE}`: {error}"),
            ));
        }
    };
    let text = String::from_utf8_lossy(&bytes);
    let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
    parse_tasks_file(text).map(Some)
}

/// Parse the text of a tasks file.
pub(crate) fn parse_tasks_file(text: &str) -> Result<TasksFile> {
    toml::from_str::<TasksFile>(text).map_err(|error| {
        let line = error
            .span()
            .map(|span| text[..span.start.min(text.len())].matches('\n').count() + 1);
        let message = error.message().trim();
        Error::invalid(match line {
            Some(line) => format!("`{FILE}`, line {line}: {message}"),
            None => format!("`{FILE}`: {message}"),
        })
    })
}

// ---------------------------------------------------------------------------
// Variables
// ---------------------------------------------------------------------------

/// What `${…}` variables stand for.
struct Vars<'a> {
    root: &'a Path,
    file: Option<&'a Path>,
    env: Env<'a>,
}

/// A variable that refers to the active file was used while no file is
/// focused: the task cannot run right now.
struct NeedsFile;

impl Vars<'_> {
    fn lookup(&self, name: &str) -> std::result::Result<Option<String>, NeedsFile> {
        let file = || self.file.ok_or(NeedsFile);
        let text = |part: Option<&std::ffi::OsStr>| {
            part.map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_default()
        };
        Ok(Some(match name {
            "workspaceRoot" | "workspaceFolder" => util::path_str(self.root),
            "workspaceFolderBasename" => util::file_name(self.root),
            "file" => util::path_str(file()?),
            "fileDirname" => file()?.parent().map(util::path_str).unwrap_or_default(),
            "fileBasename" => text(file()?.file_name()),
            "fileBasenameNoExtension" => text(file()?.file_stem()),
            "fileExtname" => file()?
                .extension()
                .map(|ext| format!(".{}", ext.to_string_lossy()))
                .unwrap_or_default(),
            "relativeFile" => {
                let file = file()?;
                util::rel_to(file, self.root)
                    .map(|rel| util::path_str(&rel))
                    .unwrap_or_else(|| util::path_str(file))
            }
            other => match other.strip_prefix("env:") {
                Some(variable) => self.env.tools.env_var(variable).unwrap_or_default(),
                // Not one of ours: `${HOME}` in a shell command, say.
                None => return Ok(None),
            },
        }))
    }

    /// Replace the variables in `text`. Unknown `${…}` sequences are left
    /// for whatever runs the command.
    fn expand(&self, text: &str) -> std::result::Result<String, NeedsFile> {
        let mut out = String::with_capacity(text.len());
        let mut rest = text;
        while let Some(start) = rest.find("${") {
            out.push_str(&rest[..start]);
            let after = &rest[start + 2..];
            match after.find('}') {
                Some(end) => {
                    let name = &after[..end];
                    match self.lookup(name)? {
                        Some(value) => out.push_str(&value),
                        None => {
                            out.push_str("${");
                            out.push_str(name);
                            out.push('}');
                        }
                    }
                    rest = &after[end + 1..];
                }
                None => {
                    out.push_str(&rest[start..]);
                    rest = "";
                }
            }
        }
        out.push_str(rest);
        Ok(out)
    }
}

// ---------------------------------------------------------------------------
// Definitions → tasks
// ---------------------------------------------------------------------------

/// The tasks a tasks file defines, and what is wrong with it.
#[derive(Debug, Default)]
pub(crate) struct ConfigTasks {
    pub build: Vec<TaskSpec>,
    pub run: Vec<TaskSpec>,
    pub test: Vec<TaskSpec>,
    pub custom: Vec<TaskSpec>,
    pub errors: Vec<String>,
    /// Whether the file has a `[build]` section.
    pub has_build: bool,
}

/// Why a definition produced no task.
enum Skip {
    /// It needs the active file and there is none: not an error.
    NeedsFile,
    /// It is wrong; the message says how.
    Invalid(String),
}

impl From<NeedsFile> for Skip {
    fn from(_: NeedsFile) -> Self {
        Skip::NeedsFile
    }
}

/// The fields every kind of definition has.
struct Def<'a> {
    /// `[run]`, `[[task]] "Docs"` …: how messages refer to the definition.
    section: String,
    id: String,
    label: String,
    kind: TaskKind,
    command: &'a str,
    cwd: Option<&'a str>,
    env: &'a BTreeMap<String, String>,
    shell: bool,
}

impl<'a> Def<'a> {
    fn section(name: &str, kind: TaskKind, def: &'a TaskDef) -> Self {
        let title = match kind {
            TaskKind::Build => "Build",
            TaskKind::Run => "Run",
            TaskKind::Test => "Test",
            TaskKind::Custom => "Task",
        };
        Def {
            section: format!("[{name}]"),
            id: format!("quark:{name}"),
            label: format!("{title} (tasks.toml)"),
            kind,
            command: &def.command,
            cwd: def.cwd.as_deref(),
            env: &def.env,
            shell: def.shell,
        }
    }

    fn named(def: &'a NamedTaskDef) -> Self {
        Def {
            section: format!("[[task]] \"{}\"", def.name),
            id: format!("quark:task:{}", def.name),
            label: def.name.clone(),
            kind: def.kind.unwrap_or(TaskKind::Custom),
            command: &def.command,
            cwd: def.cwd.as_deref(),
            env: &def.env,
            shell: def.shell,
        }
    }
}

fn resolve_cwd(vars: &Vars<'_>, cwd: Option<&str>) -> std::result::Result<PathBuf, NeedsFile> {
    Ok(match cwd.map(str::trim).filter(|cwd| !cwd.is_empty()) {
        Some(cwd) => util::absolute(Path::new(&vars.expand(cwd)?), vars.root),
        None => vars.root.to_path_buf(),
    })
}

fn expand_env(
    vars: &Vars<'_>,
    env: &BTreeMap<String, String>,
) -> std::result::Result<BTreeMap<String, String>, NeedsFile> {
    env.iter()
        .map(|(key, value)| Ok((key.clone(), vars.expand(value)?)))
        .collect()
}

/// A program given as a relative path (`./scripts/build.sh`) made absolute:
/// against the task's working directory when it exists there, otherwise
/// against the workspace root. Bare names are left for the `PATH`.
fn resolve_program(program: &str, cwd: &Path, root: &Path) -> String {
    let path = Path::new(program);
    if path.is_absolute() || path.components().count() < 2 {
        return program.to_owned();
    }
    let in_cwd = util::absolute(path, cwd);
    if in_cwd.exists() {
        util::path_str(&in_cwd)
    } else {
        util::path_str(&util::absolute(path, root))
    }
}

fn build_task(vars: &Vars<'_>, def: &Def<'_>) -> std::result::Result<TaskSpec, Skip> {
    let invalid = |problem: String| Skip::Invalid(format!("`{FILE}`: {} {problem}", def.section));
    if def.command.trim().is_empty() {
        return Err(invalid(
            "has an empty `command`. Write the command to run.".into(),
        ));
    }
    let cwd = resolve_cwd(vars, def.cwd)?;
    let (program, args, detail) = if def.shell {
        let line = vars.expand(def.command)?;
        let (program, args) = quark_proc::shell_command(&line);
        (program, args, line)
    } else {
        let words = quark_proc::split_command_line(def.command).map_err(|problem| {
            invalid(format!(
                "has a `command` that cannot be split into arguments: {problem}. \
                 Close the quote, or set `shell = true` to pass the line to your shell."
            ))
        })?;
        let mut words = words
            .iter()
            .map(|word| vars.expand(word))
            .collect::<std::result::Result<Vec<String>, NeedsFile>>()?
            .into_iter();
        let program = words.next().unwrap_or_default();
        let args: Vec<String> = words.collect();
        let detail = spec::command_line(&program, &args);
        (resolve_program(&program, &cwd, vars.root), args, detail)
    };
    Ok(TaskSpec {
        id: def.id.clone(),
        label: def.label.clone(),
        detail,
        kind: def.kind,
        program,
        args,
        cwd: Some(util::path_str(&cwd)),
        env: expand_env(vars, def.env)?,
        source: SOURCE.to_owned(),
        debug: None,
    })
}

fn build_debug(vars: &Vars<'_>, def: &DebugDef) -> std::result::Result<DebugSpec, Skip> {
    let invalid = |problem: String| Skip::Invalid(format!("`{FILE}`: [debug] {problem}"));
    if def.program.trim().is_empty() {
        return Err(invalid(
            "has an empty `program`. Name the executable or script to debug.".into(),
        ));
    }
    let program = util::absolute(Path::new(&vars.expand(&def.program)?), vars.root);
    let pre_command = match def.pre_command.as_deref().map(str::trim) {
        None | Some("") => None,
        Some(line) => {
            let words = quark_proc::split_command_line(line).map_err(|problem| {
                invalid(format!(
                    "has a `pre_command` that cannot be split into arguments: {problem}."
                ))
            })?;
            let mut words = words
                .iter()
                .map(|word| vars.expand(word))
                .collect::<std::result::Result<Vec<String>, NeedsFile>>()?
                .into_iter();
            words.next().map(|program| (program, words.collect()))
        }
    };
    Ok(DebugSpec {
        name: util::file_name(&program),
        adapter: def.adapter.clone().unwrap_or_default().trim().to_owned(),
        program: util::path_str(&program),
        args: def
            .args
            .iter()
            .map(|arg| vars.expand(arg))
            .collect::<std::result::Result<_, _>>()?,
        cwd: Some(util::path_str(&resolve_cwd(vars, def.cwd.as_deref())?)),
        env: expand_env(vars, &def.env)?,
        stop_on_entry: def.stop_on_entry,
        pre_command,
        cargo_artifact: false,
        tests: def.tests,
    })
}

/// Turn the definitions of a tasks file into tasks.
///
/// Mistakes become messages in `errors` and never prevent the other
/// definitions from working. A definition that uses `${file}` while no file
/// is focused is left out without complaint; it comes back when a file is.
pub(crate) fn config_tasks(env: Env<'_>, file: &TasksFile) -> ConfigTasks {
    let vars = Vars {
        root: env.root(),
        file: env.active(),
        env,
    };
    let mut tasks = ConfigTasks {
        has_build: file.build.is_some(),
        ..ConfigTasks::default()
    };
    let mut ids: HashSet<String> = HashSet::new();

    let debug = file
        .debug
        .as_ref()
        .and_then(|def| match build_debug(&vars, def) {
            Ok(spec) => Some(spec),
            Err(Skip::Invalid(message)) => {
                tasks.errors.push(message);
                None
            }
            Err(Skip::NeedsFile) => None,
        });

    let sections = [
        ("build", TaskKind::Build, &file.build),
        ("run", TaskKind::Run, &file.run),
        ("test", TaskKind::Test, &file.test),
    ];
    let mut defs: Vec<Def<'_>> = sections
        .into_iter()
        .filter_map(|(name, kind, def)| Some(Def::section(name, kind, def.as_ref()?)))
        .collect();
    for (index, named) in file.tasks.iter().enumerate() {
        if named.name.trim().is_empty() {
            tasks.errors.push(format!(
                "`{FILE}`: [[task]] number {} has an empty `name`. Give it a name to show in the menu.",
                index + 1
            ));
            continue;
        }
        defs.push(Def::named(named));
    }

    for def in &defs {
        let mut task = match build_task(&vars, def) {
            Ok(task) => task,
            Err(Skip::Invalid(message)) => {
                tasks.errors.push(message);
                continue;
            }
            Err(Skip::NeedsFile) => continue,
        };
        if !ids.insert(task.id.clone()) {
            tasks.errors.push(format!(
                "`{FILE}`: more than one task is named \"{}\". Give each [[task]] its own name.",
                task.label
            ));
            let mut n = 2;
            while !ids.insert(format!("{}#{n}", task.id)) {
                n += 1;
            }
            task.id = format!("{}#{n}", task.id);
        }
        if def.id == "quark:run" {
            task.debug = debug.clone().map(Box::new);
        }
        match task.kind {
            TaskKind::Build => tasks.build.push(task),
            TaskKind::Run => tasks.run.push(task),
            TaskKind::Test => tasks.test.push(task),
            TaskKind::Custom => tasks.custom.push(task),
        }
    }

    // `[debug]` without `[run]`: a task of its own that starts the program
    // and carries the way to debug it.
    if file.run.is_none()
        && let Some(debug) = debug
    {
        tasks.custom.push(TaskSpec {
            id: "quark:debug".to_owned(),
            label: "Debug (tasks.toml)".to_owned(),
            detail: spec::command_line(&debug.program, &debug.args),
            kind: TaskKind::Custom,
            program: debug.program.clone(),
            args: debug.args.clone(),
            cwd: debug.cwd.clone(),
            env: debug.env.clone(),
            source: SOURCE.to_owned(),
            debug: Some(Box::new(debug)),
        });
    }
    tasks
}

/// Read and convert `.quark/tasks.toml`; a missing file is no tasks, a
/// broken one is no tasks and one error.
pub(crate) fn load(env: Env<'_>) -> ConfigTasks {
    match load_tasks_file(env.root()) {
        Ok(Some(file)) => config_tasks(env, &file),
        Ok(None) => ConfigTasks::default(),
        Err(error) => ConfigTasks {
            errors: vec![error.message],
            ..ConfigTasks::default()
        },
    }
}

// ---------------------------------------------------------------------------
// The starter file
// ---------------------------------------------------------------------------

/// A string as a TOML basic string.
fn toml_string(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 2);
    out.push('"');
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c.is_control() => out.push_str(&format!("\\u{:04X}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// The lines that define `task` as the section `header`, commented out.
fn template_section(root: &Path, header: &str, task: Option<&TaskSpec>, fallback: &str) -> String {
    let mut out = format!("#{header}\n");
    match task {
        Some(task) => {
            out.push_str(&format!(
                "#command = {}\n",
                toml_string(&spec::command_line(&task.program, &task.args))
            ));
            if let Some(cwd) = task.cwd.as_deref().map(Path::new)
                && !util::same_path(cwd, root)
            {
                out.push_str(&format!(
                    "#cwd = {}\n",
                    toml_string(&util::display_path(cwd, root))
                ));
            }
            if !task.env.is_empty() {
                let pairs: Vec<String> = task
                    .env
                    .iter()
                    .map(|(key, value)| format!("{} = {}", toml_string(key), toml_string(value)))
                    .collect();
                out.push_str(&format!("#env = {{ {} }}\n", pairs.join(", ")));
            }
        }
        None => out.push_str(&format!("#command = {}\n", toml_string(fallback))),
    }
    out
}

/// The `[debug]` section for the first run task Quark knows how to debug.
fn template_debug(env: Env<'_>, run: Option<&TaskSpec>) -> String {
    let root = env.root();
    let mut out = String::from("#[debug]\n");
    let Some(debug) = run.and_then(|task| task.debug.as_deref()) else {
        out.push_str("#program = \"path/to/program\"\n#args = []\n");
        return out;
    };
    let cwd = debug.cwd.as_deref().map(Path::new);
    // A Cargo build names its artifact only when it runs; in a file the
    // path has to be spelled out.
    let (program, pre_command) = if debug.cargo_artifact {
        let target_dir = cwd
            .and_then(crate::rust::cargo::find_manifest)
            .and_then(|manifest| crate::rust::cargo::workspace_for_manifest(env.tools, &manifest))
            .map(|workspace| workspace.target_dir.clone())
            .unwrap_or_else(|| root.join("target"));
        let is_example = debug
            .pre_command
            .as_ref()
            .is_some_and(|(_, args)| args.iter().any(|arg| arg == "--example"));
        let mut program = target_dir.join("debug");
        if is_example {
            program.push("examples");
        }
        program.push(&debug.program);
        let pre_command = debug.pre_command.as_ref().map(|(program, args)| {
            let args: Vec<String> = args
                .iter()
                .filter(|arg| !arg.starts_with("--message-format"))
                .cloned()
                .collect();
            spec::command_line(program, &args)
        });
        (util::display_path(&program, root), pre_command)
    } else {
        (
            util::display_path(Path::new(&debug.program), root),
            debug
                .pre_command
                .as_ref()
                .map(|(program, args)| spec::command_line(program, args)),
        )
    };
    out.push_str(&format!("#program = {}\n", toml_string(&program)));
    if !debug.args.is_empty() {
        let args: Vec<String> = debug.args.iter().map(|arg| toml_string(arg)).collect();
        out.push_str(&format!("#args = [{}]\n", args.join(", ")));
    }
    if let Some(cwd) = cwd
        && !util::same_path(cwd, root)
    {
        out.push_str(&format!(
            "#cwd = {}\n",
            toml_string(&util::display_path(cwd, root))
        ));
    }
    if !debug.adapter.is_empty() {
        out.push_str(&format!("#adapter = {}\n", toml_string(&debug.adapter)));
    }
    if debug.tests {
        out.push_str("#tests = true\n");
    }
    if let Some(pre_command) = pre_command {
        out.push_str(&format!("#pre_command = {}\n", toml_string(&pre_command)));
    }
    out
}

/// A commented starter `.quark/tasks.toml` for this workspace, pre-filled
/// with what detection found, for the "Configure tasks" command.
///
/// Explanations start with `# `; the settings themselves start with `#`
/// alone, so removing that one character from the lines of a section
/// switches it on.
pub fn tasks_file_template(ctx: &crate::RunContext) -> String {
    let tools = crate::tools::Tools::system();
    template(Env { ctx, tools: &tools })
}

pub(crate) fn template(env: Env<'_>) -> String {
    let root = env.root();
    let detected = crate::detect::detect_projects(env);
    let mut out = String::from(
        "# Tasks for this workspace, read by Quark from `.quark/tasks.toml`.\n\
         #\n\
         # Quark works out how to build, run and test most projects by itself. Use\n\
         # this file to change what the Build, Run and Test buttons do, or to add\n\
         # commands of your own to the Run menu. Everything below is switched off:\n\
         # remove the `#` in front of the lines of a section to switch it on.\n\
         #\n\
         # `command` is split into a program and its arguments the way a shell\n\
         # would, but no shell runs it. Set `shell = true` when the command needs\n\
         # pipes, globs or `&&`. `cwd` is relative to the workspace root.\n\
         #\n\
         # These variables can be used in `command`, `cwd`, `args` and `env` values:\n\
         #   ${workspaceRoot}            the folder that is open\n\
         #   ${file}                     the file in the focused editor\n\
         #   ${fileDirname}              its folder\n\
         #   ${fileBasename}             its name\n\
         #   ${fileBasenameNoExtension}  its name without the extension\n\
         #   ${relativeFile}             its path relative to the workspace root\n\
         #   ${env:NAME}                 an environment variable\n\
         \n",
    );

    out.push_str("# What the Build button runs.\n");
    out.push_str(&template_section(
        root,
        "[build]",
        detected.build.first(),
        "make",
    ));
    out.push_str("\n# What the Run button runs.\n");
    out.push_str(&template_section(
        root,
        "[run]",
        detected.run.first(),
        "./run.sh --verbose",
    ));
    if detected.run.first().is_none_or(|task| task.env.is_empty()) {
        out.push_str("#env = { LOG_LEVEL = \"debug\" }\n");
    }
    out.push_str("\n# What the Test button runs.\n");
    out.push_str(&template_section(
        root,
        "[test]",
        detected.test.first(),
        "make test",
    ));
    out.push_str(
        "\n# What the Debug button starts. `adapter` is one of `gdb`, `lldb-dap`,\n\
         # `codelldb`, `debugpy`, `delve`, `node` or `bun`; leave it out to let\n\
         # Quark choose. `pre_command` runs to completion first, typically the\n\
         # build. For Go, `program` is the directory of a package (Delve builds\n\
         # it) and `tests = true` debugs the package's tests.\n",
    );
    out.push_str(&template_debug(env, detected.run.first()));
    out.push_str(
        "#stop_on_entry = false\n\
         \n\
         # More commands for the Run menu. `kind` is `build`, `run`, `test` or\n\
         # `custom` (the default) and decides which menu the task appears in.\n\
         #[[task]]\n\
         #name = \"Lint\"\n\
         #command = \"echo lint && echo done\"\n\
         #shell = true\n\
         #kind = \"custom\"\n",
    );
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        RunContext,
        tools::{FakeProbe, Tools},
    };
    use quark_protocol::settings::LangSettings;

    fn ctx(root: &Path, active: Option<&Path>) -> RunContext {
        RunContext::new(
            root.to_path_buf(),
            active.map(Path::to_path_buf),
            LangSettings::default(),
        )
    }

    fn tasks_from(root: &Path, active: Option<&Path>, text: &str) -> ConfigTasks {
        let ctx = ctx(root, active);
        let tools = Tools::fake(FakeProbe::default().env("QUARK_CFG_TEST", "from-env"));
        let file = parse_tasks_file(text).unwrap();
        config_tasks(
            Env {
                ctx: &ctx,
                tools: &tools,
            },
            &file,
        )
    }

    /// The folder these tests pretend is open. It has to be absolute on
    /// every platform, and on Windows a path without a drive is not.
    fn work() -> PathBuf {
        PathBuf::from(if cfg!(windows) { r"C:\work" } else { "/work" })
    }

    /// `rel`, written with `/`, below [`work`], spelt the platform's way.
    fn at(rel: &str) -> String {
        let mut path = work();
        path.extend(rel.split('/').filter(|part| !part.is_empty()));
        util::path_str(&path)
    }

    const FULL: &str = r#"
[build]
command = "cargo build --release"

[run]
command = "cargo run --release -- --port 8080 'two words'"
cwd = "server"
env = { RUST_LOG = "debug", ROOT = "${workspaceRoot}" }

[test]
command = "cargo test | tee test.log"
shell = true

[debug]
program = "target/debug/server"
args = ["--port", "8080"]
cwd = "server"
env = { MODE = "debug" }
adapter = "gdb"
pre_command = "cargo build -p server"
stop_on_entry = true

[[task]]
name = "Docs"
command = "cargo doc --open"

[[task]]
name = "Lint"
command = "cargo clippy"
kind = "build"

[[task]]
name = "Serve"
command = "python -m http.server"
kind = "run"

[[task]]
name = "Slow tests"
command = "cargo test -- --ignored"
kind = "test"
"#;

    #[test]
    fn every_section_becomes_a_task_in_its_list() {
        let root = &work();
        let tasks = tasks_from(root, None, FULL);
        assert_eq!(tasks.errors, Vec::<String>::new());
        assert!(tasks.has_build);

        let ids = |list: &[TaskSpec]| list.iter().map(|t| t.id.clone()).collect::<Vec<_>>();
        assert_eq!(ids(&tasks.build), ["quark:build", "quark:task:Lint"]);
        assert_eq!(ids(&tasks.run), ["quark:run", "quark:task:Serve"]);
        assert_eq!(ids(&tasks.test), ["quark:test", "quark:task:Slow tests"]);
        assert_eq!(ids(&tasks.custom), ["quark:task:Docs"]);

        let build = &tasks.build[0];
        assert_eq!(build.label, "Build (tasks.toml)");
        assert_eq!(build.kind, TaskKind::Build);
        assert_eq!(build.program, "cargo");
        assert_eq!(build.args, ["build", "--release"]);
        assert_eq!(build.cwd, Some(at("")));
        assert_eq!(build.detail, "cargo build --release");
        assert_eq!(build.source, ".quark");
        assert!(build.debug.is_none());

        let run = &tasks.run[0];
        assert_eq!(run.label, "Run (tasks.toml)");
        assert_eq!(
            run.args,
            ["run", "--release", "--", "--port", "8080", "two words"]
        );
        assert_eq!(run.cwd, Some(at("server")));
        assert_eq!(run.env["RUST_LOG"], "debug");
        assert_eq!(run.env["ROOT"], at(""));
        assert_eq!(run.detail, "cargo run --release -- --port 8080 'two words'");

        // `[debug]` rides on `[run]`.
        let debug = run.debug.as_deref().unwrap();
        assert_eq!(debug.name, "server");
        assert_eq!(debug.adapter, "gdb");
        assert_eq!(debug.program, at("target/debug/server"));
        assert_eq!(debug.args, ["--port", "8080"]);
        assert_eq!(debug.cwd, Some(at("server")));
        assert_eq!(debug.env["MODE"], "debug");
        assert!(debug.stop_on_entry);
        assert_eq!(
            debug.pre_command,
            Some((
                "cargo".to_owned(),
                vec!["build".into(), "-p".into(), "server".into()]
            ))
        );
        assert!(!debug.cargo_artifact);

        // A shell task hands the whole line to the user's shell.
        let test = &tasks.test[0];
        let (shell, shell_args) = quark_proc::shell_command("cargo test | tee test.log");
        assert_eq!(test.program, shell);
        assert_eq!(test.args, shell_args);
        assert_eq!(test.detail, "cargo test | tee test.log");

        assert_eq!(tasks.custom[0].label, "Docs");
        assert_eq!(tasks.custom[0].kind, TaskKind::Custom);
        assert_eq!(tasks.build[1].kind, TaskKind::Build);
        assert_eq!(tasks.run[1].label, "Serve");
        assert_eq!(tasks.test[1].args, ["test", "--", "--ignored"]);
    }

    #[test]
    fn debug_without_run_is_a_task_of_its_own() {
        let root = &work();
        let tasks = tasks_from(
            root,
            None,
            "[debug]\nprogram = \"main.py\"\nargs = [\"--fast\"]\n",
        );
        assert_eq!(tasks.errors, Vec::<String>::new());
        assert!(tasks.run.is_empty());
        assert_eq!(tasks.custom.len(), 1);
        let task = &tasks.custom[0];
        assert_eq!(task.id, "quark:debug");
        assert_eq!(task.label, "Debug (tasks.toml)");
        assert_eq!(task.program, at("main.py"));
        assert_eq!(task.args, ["--fast"]);
        assert_eq!(task.cwd, Some(at("")));
        let debug = task.debug.as_deref().unwrap();
        assert_eq!(debug.adapter, "");
        assert_eq!(debug.program, at("main.py"));
        assert_eq!(debug.pre_command, None);
        assert!(!debug.stop_on_entry);
    }

    #[test]
    fn variables_expand_in_command_cwd_and_env() {
        let root = &work();
        let active = root.join("src").join("my file.test.py");
        let text = r#"
[run]
command = "python ${file} --name=${fileBasenameNoExtension} ${fileBasename} ${fileExtname} ${relativeFile} ${workspaceFolder} ${env:QUARK_CFG_TEST} ${env:QUARK_UNSET}x ${HOME} ${unclosed"
cwd = "${fileDirname}"
env = { TARGET = "${workspaceRoot}/out", KEEP = "${NOT_OURS:-default}" }

[test]
command = "pytest ${file} | tee ${workspaceFolderBasename}.log"
shell = true
"#;
        let tasks = tasks_from(root, Some(&active), text);
        assert_eq!(tasks.errors, Vec::<String>::new());
        let run = &tasks.run[0];
        assert_eq!(run.program, "python");
        assert_eq!(
            run.args,
            [
                // One argument although the path has a space.
                at("src/my file.test.py").as_str(),
                "--name=my file.test",
                "my file.test.py",
                ".py",
                &util::path_str(Path::new("src").join("my file.test.py").as_path()),
                at("").as_str(),
                "from-env",
                "x",
                "${HOME}",
                "${unclosed",
            ]
        );
        assert_eq!(run.cwd, Some(at("src")));
        // A value is text: what a variable stands for is put in as it is.
        assert_eq!(run.env["TARGET"], format!("{}/out", at("")));
        assert_eq!(run.env["KEEP"], "${NOT_OURS:-default}");
        assert_eq!(
            tasks.test[0].detail,
            format!("pytest {} | tee work.log", at("src/my file.test.py"))
        );
    }

    #[test]
    fn tasks_that_need_a_file_wait_for_one() {
        let root = &work();
        let text = r#"
[build]
command = "make"

[run]
command = "python ${file}"

[debug]
program = "${file}"

[[task]]
name = "Format file"
command = "fmt"
cwd = "${fileDirname}"

[[task]]
name = "With env"
command = "tool"
env = { F = "${relativeFile}" }
"#;
        let without = tasks_from(root, None, text);
        assert_eq!(without.errors, Vec::<String>::new());
        assert_eq!(without.build.len(), 1);
        assert!(without.run.is_empty());
        // `[run]` exists, so `[debug]` does not turn into a task either.
        assert!(without.custom.is_empty());

        let active = root.join("a.py");
        let with = tasks_from(root, Some(&active), text);
        assert_eq!(with.run.len(), 1);
        assert_eq!(with.run[0].args, [at("a.py")]);
        assert_eq!(with.run[0].debug.as_deref().unwrap().program, at("a.py"));
        assert_eq!(with.custom.len(), 2);
        // The identifier is the same whether or not it is available.
        assert_eq!(with.run[0].id, "quark:run");
    }

    #[test]
    fn mistakes_are_reported_and_do_not_stop_the_rest() {
        let root = Path::new("/work");
        let text = r#"
[build]
command = "make 'unterminated"

[run]
command = "   "

[test]
command = "make test"

[debug]
program = ""

[[task]]
name = "Twice"
command = "one"

[[task]]
name = "Twice"
command = "two"

[[task]]
name = " "
command = "nameless"
"#;
        let tasks = tasks_from(root, None, text);
        assert_eq!(tasks.test.len(), 1);
        assert!(tasks.build.is_empty());
        assert!(tasks.run.is_empty());
        assert!(tasks.has_build, "a broken [build] is still a build step");
        let ids: Vec<&str> = tasks.custom.iter().map(|t| t.id.as_str()).collect();
        assert_eq!(ids, ["quark:task:Twice", "quark:task:Twice#2"]);

        let errors = tasks.errors.join("\n");
        assert_eq!(tasks.errors.len(), 5, "{errors}");
        assert!(
            errors.contains("[build] has a `command` that cannot be split"),
            "{errors}"
        );
        assert!(errors.contains("unterminated single quote"), "{errors}");
        assert!(errors.contains("[run] has an empty `command`"), "{errors}");
        assert!(
            errors.contains("[debug] has an empty `program`"),
            "{errors}"
        );
        assert!(
            errors.contains("more than one task is named \"Twice\""),
            "{errors}"
        );
        assert!(
            errors.contains("[[task]] number 3 has an empty `name`"),
            "{errors}"
        );
        assert!(
            tasks
                .errors
                .iter()
                .all(|e| e.starts_with("`.quark/tasks.toml`"))
        );
    }

    #[test]
    fn relative_programs_resolve_against_cwd_then_root() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("scripts")).unwrap();
        std::fs::create_dir_all(root.join("web/bin")).unwrap();
        std::fs::write(root.join("scripts/build.sh"), "").unwrap();
        std::fs::write(root.join("web/bin/serve"), "").unwrap();
        let text = r#"
[build]
command = "./scripts/build.sh --fast"

[run]
command = "bin/serve"
cwd = "web"

[test]
command = "scripts/build.sh"
cwd = "web"

[[task]]
name = "Bare"
command = "build.sh"

[[task]]
name = "Missing"
command = "./nope/tool"
"#;
        let tasks = tasks_from(root, None, text);
        assert_eq!(tasks.errors, Vec::<String>::new());
        let script = util::path_str(&root.join("scripts").join("build.sh"));
        assert_eq!(tasks.build[0].program, script);
        // The detail stays as written.
        assert_eq!(tasks.build[0].detail, "./scripts/build.sh --fast");
        assert_eq!(
            tasks.run[0].program,
            util::path_str(&root.join("web").join("bin").join("serve"))
        );
        // Not in the task's directory: the workspace root is tried.
        assert_eq!(tasks.test[0].program, script);
        assert_eq!(tasks.custom[0].program, "build.sh");
        assert_eq!(
            tasks.custom[1].program,
            util::path_str(&root.join("nope").join("tool"))
        );
    }

    #[test]
    fn the_file_is_loaded_from_the_quark_directory() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        assert_eq!(load_tasks_file(root).unwrap(), None);

        std::fs::create_dir_all(root.join(".quark")).unwrap();
        std::fs::write(tasks_path(root), "\u{feff}[run]\ncommand = \"make run\"\n").unwrap();
        let file = load_tasks_file(root).unwrap().unwrap();
        assert_eq!(file.run.unwrap().command, "make run");
        assert!(file.build.is_none());

        // An empty file is a valid file with nothing in it.
        std::fs::write(tasks_path(root), "").unwrap();
        assert_eq!(load_tasks_file(root).unwrap(), Some(TasksFile::default()));
    }

    #[test]
    fn parse_errors_name_the_line() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join(".quark")).unwrap();

        std::fs::write(
            tasks_path(root),
            "[run]\ncommand = \"ok\"\n\n[build]\ncomand = \"typo\"\n",
        )
        .unwrap();
        let error = load_tasks_file(root).unwrap_err();
        assert_eq!(error.kind, ErrorKind::InvalidInput);
        assert!(
            error.message.starts_with("`.quark/tasks.toml`, line 5:"),
            "{}",
            error.message
        );
        assert!(error.message.contains("comand"), "{}", error.message);

        std::fs::write(tasks_path(root), "[run]\ncommand = \"ok\"\n[run\n").unwrap();
        let error = load_tasks_file(root).unwrap_err();
        assert_eq!(error.kind, ErrorKind::InvalidInput);
        assert!(error.message.contains("line 3"), "{}", error.message);

        std::fs::write(
            tasks_path(root),
            "[[task]]\nname = \"x\"\ncommand = \"y\"\nkind = \"deploy\"\n",
        )
        .unwrap();
        let error = load_tasks_file(root).unwrap_err();
        assert!(error.message.contains("line 4"), "{}", error.message);

        std::fs::write(tasks_path(root), "[run]\ncwd = \"x\"\n").unwrap();
        let error = load_tasks_file(root).unwrap_err();
        assert!(error.message.contains("command"), "{}", error.message);

        // Detection reports the problem instead of failing.
        let ctx = ctx(root, None);
        let tools = Tools::fake(FakeProbe::default());
        let loaded = load(Env {
            ctx: &ctx,
            tools: &tools,
        });
        assert_eq!(loaded.errors.len(), 1);
        assert!(loaded.run.is_empty());
    }

    #[test]
    fn toml_strings_are_escaped() {
        assert_eq!(toml_string("plain"), "\"plain\"");
        assert_eq!(toml_string("a \"b\" c\\d"), "\"a \\\"b\\\" c\\\\d\"");
        assert_eq!(toml_string("tab\there\n"), "\"tab\\there\\n\"");
        let text = format!("v = {}", toml_string("quote \" backslash \\ bell \u{7} é"));
        let parsed: toml::Table = toml::from_str(&text).unwrap();
        assert_eq!(
            parsed["v"].as_str(),
            Some("quote \" backslash \\ bell \u{7} é")
        );
    }

    /// Switch a template on: drop the `#` of every setting line.
    fn uncomment(template: &str) -> String {
        template
            .lines()
            .map(|line| match line.strip_prefix('#') {
                Some(rest) if !rest.starts_with(' ') && !rest.is_empty() => rest,
                _ => line,
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn the_template_is_inert_until_uncommented_and_valid_after() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let ctx = ctx(root, None);
        let tools = Tools::fake(FakeProbe::default());
        let text = template(Env {
            ctx: &ctx,
            tools: &tools,
        });

        // As written it defines nothing.
        assert_eq!(parse_tasks_file(&text).unwrap(), TasksFile::default());
        assert!(text.starts_with("# Tasks for this workspace"));

        // Switched on, every section parses and turns into a task.
        let file = parse_tasks_file(&uncomment(&text)).unwrap();
        assert_eq!(file.build.as_ref().unwrap().command, "make");
        assert_eq!(file.run.as_ref().unwrap().command, "./run.sh --verbose");
        assert_eq!(file.run.as_ref().unwrap().env["LOG_LEVEL"], "debug");
        assert_eq!(file.test.as_ref().unwrap().command, "make test");
        assert_eq!(file.debug.as_ref().unwrap().program, "path/to/program");
        assert_eq!(file.tasks.len(), 1);
        assert_eq!(file.tasks[0].name, "Lint");
        assert!(file.tasks[0].shell);
        let tasks = config_tasks(
            Env {
                ctx: &ctx,
                tools: &tools,
            },
            &file,
        );
        assert_eq!(tasks.errors, Vec::<String>::new());
        assert_eq!(tasks.custom.len(), 1);
    }

    #[test]
    fn the_template_is_filled_in_from_what_was_detected() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(
            root.join("Cargo.toml"),
            "[package]\nname = \"my-tool\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("src/main.rs"), "fn main() {}\n").unwrap();
        let ctx = ctx(root, None);
        // No Cargo: the manifest is read directly, which is all this needs.
        let tools = Tools::fake(FakeProbe::default());
        let text = template(Env {
            ctx: &ctx,
            tools: &tools,
        });
        let file = parse_tasks_file(&uncomment(&text)).unwrap();
        assert_eq!(file.build.unwrap().command, "cargo build");
        assert_eq!(
            file.run.unwrap().command,
            "cargo run -p my-tool --bin my-tool"
        );
        assert_eq!(file.test.unwrap().command, "cargo test");
        let debug = file.debug.unwrap();
        assert_eq!(debug.program, "target/debug/my-tool");
        assert_eq!(
            debug.pre_command.as_deref(),
            Some("cargo build -p my-tool --bin my-tool")
        );
        assert_eq!(debug.adapter, None);
    }
}
