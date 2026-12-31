// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! Run targets for Quark: build/run task detection, .quark/tasks.toml and the test explorer.
//!
//! [`detect`] answers "what can be built, run and tested here?" for Rust,
//! Go, Python and JavaScript/TypeScript projects and for the tasks the user
//! defined in `.quark/tasks.toml`. [`Tasks`] runs a task in a
//! pseudo-terminal so its output streams into the Run log. The second half
//! of the crate is the test explorer: [`discover_tests`] lists tests without
//! running anything, and [`TestRunner`] runs them and reports each result.

mod config;
mod dependencies;
mod environment;
mod go;
mod js;
mod python;
mod runner;
mod rust;
mod spec;
mod testing;
mod tools;
mod util;

use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

use quark_protocol::{
    fs::JsRuntime,
    lang::RunnableSite,
    settings::LangSettings,
    task::{RunTargets, TaskSpec},
};

pub use config::{load_tasks_file, tasks_file_template};
pub use dependencies::{dependencies, dependency_projects, dependency_task};
pub use environment::{
    activate_environment, python_packages, python_project, python_task, python_versions,
};
pub use go::go_runnable_sites;
pub use runner::Tasks;
pub use rust::scan::rust_runnable_sites;
pub use testing::{TestRunner, discover_tests};

use tools::Tools;

/// Finds the tests and entry points of a Python or JavaScript source file.
pub type SiteProvider = Arc<dyn Fn(&quark_analysis::Source<'_>) -> Vec<RunnableSite> + Send + Sync>;

/// What detection needs to know.
#[derive(Clone)]
pub struct RunContext {
    /// The workspace root.
    pub root: PathBuf,
    /// The file in the focused editor, if any.
    pub active_file: Option<PathBuf>,
    pub settings: LangSettings,
    /// Source analysis for Python and JavaScript/TypeScript.
    pub sites: SiteProvider,
}

impl RunContext {
    /// A context that analyses sources with `quark-analysis`.
    pub fn new(root: PathBuf, active_file: Option<PathBuf>, settings: LangSettings) -> Self {
        Self {
            root,
            active_file,
            settings,
            sites: Arc::new(quark_analysis::runnable_sites),
        }
    }
}

impl std::fmt::Debug for RunContext {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RunContext")
            .field("root", &self.root)
            .field("active_file", &self.active_file)
            .finish()
    }
}

/// The context plus a way to ask what is installed.
#[derive(Clone, Copy)]
pub(crate) struct Env<'a> {
    pub ctx: &'a RunContext,
    pub tools: &'a Tools,
}

impl<'a> Env<'a> {
    pub(crate) fn root(&self) -> &'a Path {
        &self.ctx.root
    }

    pub(crate) fn active(&self) -> Option<&'a Path> {
        self.ctx.active_file.as_deref()
    }
}

/// Everything that can be built, run or tested here, most relevant first
/// within each list: the user's `.quark` tasks, then what matches the
/// focused file, then the projects' own targets.
pub fn detect(ctx: &RunContext) -> RunTargets {
    let tools = Tools::system();
    detect_with(Env { ctx, tools: &tools })
}

pub(crate) fn detect_with(env: Env<'_>) -> RunTargets {
    let configured = config::load(env);
    let mut targets = RunTargets {
        build: configured.build,
        run: configured.run,
        test: configured.test,
        custom: configured.custom,
        has_build_step: configured.has_build,
        config_errors: configured.errors,
    };
    detect::add_projects(env, &mut targets);
    spec::dedupe(&mut targets.build);
    spec::dedupe(&mut targets.run);
    spec::dedupe(&mut targets.test);
    spec::dedupe(&mut targets.custom);
    targets
}

pub(crate) mod detect {
    //! What the projects in the folder offer by themselves.

    use quark_protocol::task::RunTargets;

    use crate::{Env, go, js, python, rust, spec, util};

    /// The targets Quark finds without the user's tasks file (which is
    /// what a new tasks file is pre-filled with).
    pub(crate) fn detect_projects(env: Env<'_>) -> RunTargets {
        let mut targets = RunTargets::default();
        add_projects(env, &mut targets);
        spec::dedupe(&mut targets.build);
        spec::dedupe(&mut targets.run);
        spec::dedupe(&mut targets.test);
        targets
    }

    pub(crate) fn add_projects(env: Env<'_>, targets: &mut RunTargets) {
        let root = env.root();
        let mut project_run = Vec::new();
        let mut project_test = Vec::new();

        // Rust.
        let workspaces = rust::tasks::workspaces(env);
        let located = env
            .active()
            .and_then(|file| rust::tasks::locate(&workspaces, file));
        for workspace in &workspaces {
            let active = located
                .as_ref()
                .filter(|located| {
                    workspace
                        .packages
                        .iter()
                        .any(|package| package.manifest == located.owner.package.manifest)
                })
                .map(|located| located.owner);
            let tasks = rust::tasks::workspace_tasks(env, workspace, active);
            targets.run.extend(tasks.active_run);
            targets.test.extend(tasks.active_test);
            targets.build.extend(tasks.build);
            project_run.extend(tasks.run);
            project_test.extend(tasks.test);
            targets.has_build_step = true;
        }

        // The focused script, or the Go program and package the focused
        // file is part of.
        if let Some(file) = env.active().filter(|file| file.is_file()) {
            if util::extension(file) == "py" {
                targets.run.push(python::run_file_task(env, file));
            } else if js::is_js_file(file) {
                targets.run.push(js::run_file_task(env, file));
            } else if go::is_go_file(file) {
                let (run, test) = go::file_tasks(env, file);
                targets.run.extend(run);
                targets.test.extend(test);
            }
        }

        // Go, Python and JavaScript projects at the root and one level
        // below.
        let mut dirs = vec![root.to_path_buf()];
        dirs.extend(rust::tasks::project_subdirs(root));
        for dir in &dirs {
            if go::is_module_dir(dir) {
                let tasks = go::module_tasks(env, dir);
                targets.build.extend(tasks.build);
                project_run.extend(tasks.run);
                project_test.extend(tasks.test);
                targets.has_build_step = true;
            }
            if python::is_project_dir(dir) {
                let tasks = python::project_tasks(env, dir);
                project_run.extend(tasks.run);
                project_test.extend(tasks.test);
            }
            if let Some(package) = js::read_package(dir) {
                let tasks = js::project_tasks(env, &package);
                project_run.extend(tasks.run);
                project_test.extend(tasks.test);
                targets.build.extend(tasks.build);
                targets.has_build_step |= tasks.has_build_step;
            }
        }
        targets.run.extend(project_run);
        targets.test.extend(project_test);
    }
}

/// Turn a runnable site of `file` (a "Run" or "Test" button in the code)
/// into a task, with a debug configuration where one is possible.
pub fn task_for_site(ctx: &RunContext, file: &Path, site: &RunnableSite) -> Option<TaskSpec> {
    let tools = Tools::system();
    let env = Env { ctx, tools: &tools };
    match util::extension(file).as_str() {
        "rs" => rust::tasks::task_for_site(env, file, site),
        "py" | "pyw" => python::task_for_site(env, file, site),
        "go" => go::task_for_site(env, file, site),
        _ if js::is_js_file(file) => js::task_for_site(env, file, site),
        _ => None,
    }
}

/// The Python interpreter for the workspace as a program and its leading
/// arguments: the setting, a virtual environment in the root, `uv run`
/// for uv projects, or `python3`/`python` on the PATH.
pub fn python_command(ctx: &RunContext) -> Option<(String, Vec<String>)> {
    let tools = Tools::system();
    python::python_for(Env { ctx, tools: &tools }, &ctx.root)
}

/// The Python interpreter itself for programs in `dir`: like
/// [`python_command`], with the project's environment where that says
/// `uv run`. `None` when only a launcher is known.
pub fn python_interpreter(ctx: &RunContext, dir: Option<&Path>) -> Option<PathBuf> {
    let tools = Tools::system();
    let dir = dir.unwrap_or(&ctx.root);
    let (program, args) = python::python_for(Env { ctx, tools: &tools }, dir)?;
    if args.is_empty() {
        return Some(PathBuf::from(program));
    }
    quark_proc::venv::Venv::find(dir, &ctx.root)?.python
}

/// The JavaScript runtime to use for `dir`: the setting, the project's
/// markers, or what is installed.
pub fn js_runtime(ctx: &RunContext, dir: &Path) -> Option<JsRuntime> {
    let tools = Tools::system();
    js::runtime_for(Env { ctx, tools: &tools }, dir)
}

#[cfg(test)]
mod tests {
    use std::fs;

    use quark_protocol::task::TaskKind;

    use super::*;
    use crate::tools::FakeProbe;

    fn write(root: &Path, relative: &str, text: &str) {
        let path = root.join(relative);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    #[test]
    fn a_mixed_folder_offers_everything_in_order_of_relevance() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write(
            root,
            "Cargo.toml",
            "[package]\nname = \"hadron\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        );
        write(root, "src/main.rs", "fn main() {}\n");
        write(root, "scripts/plot.py", "print('hi')\n");
        write(
            root,
            "web/package.json",
            r#"{ "name": "web", "scripts": { "dev": "vite", "build": "vite build", "test": "vitest" } }"#,
        );
        write(
            root,
            ".quark/tasks.toml",
            "[run]\ncommand = \"./launch --fast\"\n\n[[task]]\nname = \"Lint\"\ncommand = \"cargo clippy\"\n",
        );

        let ctx = RunContext::new(
            root.to_path_buf(),
            Some(root.join("scripts/plot.py")),
            LangSettings::default(),
        );
        let tools = Tools::fake(FakeProbe::with(&["python3", "node", "npm"]));
        let targets = detect_with(Env {
            ctx: &ctx,
            tools: &tools,
        });

        assert!(
            targets.config_errors.is_empty(),
            "{:?}",
            targets.config_errors
        );
        assert!(targets.has_build_step);
        let labels = |tasks: &[TaskSpec]| {
            tasks
                .iter()
                .map(|task| task.label.clone())
                .collect::<Vec<_>>()
        };
        let run = labels(&targets.run);
        // The user's own task leads, then the focused file, then projects.
        assert!(
            targets.run[0].program.ends_with("launch"),
            "{}",
            targets.run[0].program
        );
        assert_eq!(targets.run[0].args, ["--fast"]);
        assert_eq!(targets.run[0].source, ".quark");
        assert!(run[1].contains("plot.py"), "{run:?}");
        assert!(run.iter().any(|label| label.contains("hadron")), "{run:?}");
        assert!(run.iter().any(|label| label.contains("dev")), "{run:?}");
        assert!(labels(&targets.custom).contains(&"Lint".to_owned()));
        assert!(
            targets
                .build
                .iter()
                .any(|task| task.program == "cargo" && task.kind == TaskKind::Build)
        );
        assert!(targets.test.iter().any(|task| task.program == "cargo"));
        // Ids are stable from one detection to the next.
        let again = detect_with(Env {
            ctx: &ctx,
            tools: &tools,
        });
        assert_eq!(
            targets.run.iter().map(|task| &task.id).collect::<Vec<_>>(),
            again.run.iter().map(|task| &task.id).collect::<Vec<_>>()
        );
    }

    #[test]
    fn an_empty_folder_offers_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = RunContext::new(dir.path().to_path_buf(), None, LangSettings::default());
        let tools = Tools::fake(FakeProbe::default());
        let targets = detect_with(Env {
            ctx: &ctx,
            tools: &tools,
        });
        assert!(targets.run.is_empty() && targets.build.is_empty() && targets.test.is_empty());
        assert!(!targets.has_build_step);
    }
}
