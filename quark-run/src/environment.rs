// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! The Python environment of a project: finding it, making it and filling
//! it, with `uv`.
//!
//! Looking happens here; whatever changes something is a [`TaskSpec`] from
//! [`python_task`], which runs in the Run log like any other task. The user
//! sees the command, its progress and what went wrong, and can stop it.

use std::{
    collections::{BTreeMap, HashSet},
    path::{Path, PathBuf},
    str::FromStr,
};

use pep440_rs::{Version, VersionSpecifiers};
use quark_proc::venv::Venv;
use quark_protocol::{
    Error, Result,
    python::{
        PYTHON_TASK, PythonAction, PythonEnvironment, PythonPackage, PythonProject, PythonVersion,
    },
    task::{TaskKind, TaskSpec},
};
use serde::Deserialize;

use crate::{Env, RunContext, python, rust, tools, tools::Tools, util};

/// Where a new environment is made.
const VENV: &str = ".venv";
/// Larger files are not lists of dependencies.
const MAX_MANIFEST: u64 = 2 * 1024 * 1024;

/// The project the focused file belongs to, or the folder's own.
fn project_dir(env: Env<'_>) -> PathBuf {
    let root = env.root();
    if let Some(file) = env.active()
        && matches!(
            util::extension(file).as_str(),
            "py" | "pyw" | "pyi" | "ipynb"
        )
        && util::is_under(file, root)
    {
        return python::project_dir_for(env, file);
    }
    if python::is_project_dir(root) || Venv::find(root, root).is_some() {
        return root.to_path_buf();
    }
    rust::tasks::project_subdirs(root)
        .into_iter()
        .find(|dir| python::is_project_dir(dir))
        .unwrap_or_else(|| root.to_path_buf())
}

/// What a project says about itself.
#[derive(Default)]
struct Manifest {
    /// The name of the file.
    file: Option<&'static str>,
    requires: Option<String>,
    can_record: bool,
    /// The packages it names, normalised.
    declared: HashSet<String>,
}

/// The name at the start of a requirement as package indexes compare names.
fn package_name(requirement: &str) -> String {
    let mut name = String::new();
    for c in requirement.trim().chars() {
        match c {
            '-' | '_' | '.' => {
                if !name.ends_with('-') {
                    name.push('-');
                }
            }
            c if c.is_ascii_alphanumeric() => name.push(c.to_ascii_lowercase()),
            _ => break,
        }
    }
    name.trim_end_matches('-').to_owned()
}

fn manifest(dir: &Path) -> Manifest {
    let mut manifest = Manifest::default();
    if let Some(text) = util::read_text(&dir.join("pyproject.toml"), MAX_MANIFEST)
        && let Ok(table) = toml::from_str::<toml::Table>(&text)
        && let Some(project) = table.get("project").and_then(toml::Value::as_table)
    {
        manifest.file = Some("pyproject.toml");
        manifest.can_record = !["poetry.lock", "pdm.lock", "Pipfile.lock"]
            .iter()
            .any(|lock| dir.join(lock).is_file());
        manifest.requires = project
            .get("requires-python")
            .and_then(toml::Value::as_str)
            .map(str::to_owned);
        let mut lists = vec![project.get("dependencies")];
        for groups in [
            project.get("optional-dependencies"),
            table.get("dependency-groups"),
        ] {
            let groups = groups.and_then(toml::Value::as_table);
            lists.extend(
                groups
                    .into_iter()
                    .flat_map(|groups| groups.values().map(Some)),
            );
        }
        manifest.declared = lists
            .into_iter()
            .flatten()
            .filter_map(toml::Value::as_array)
            .flatten()
            .filter_map(toml::Value::as_str)
            .map(package_name)
            .collect();
        return manifest;
    }
    if let Some(text) = util::read_text(&dir.join("requirements.txt"), MAX_MANIFEST) {
        manifest.file = Some("requirements.txt");
        manifest.declared = text
            .lines()
            .map(str::trim)
            .filter(|line| !line.starts_with(['#', '-']))
            .map(package_name)
            .filter(|name| !name.is_empty())
            .collect();
    }
    manifest
}

/// The Python project in view and its environment.
pub fn python_project(ctx: &RunContext) -> PythonProject {
    project_with(Env {
        ctx,
        tools: &Tools::system(),
    })
}

fn project_with(env: Env<'_>) -> PythonProject {
    let root = env.root();
    let dir = project_dir(env);
    let venv = Venv::find(&dir, root);
    let manifest = manifest(&dir);
    let configured = env.ctx.settings.python.trim();
    PythonProject {
        name: util::file_name(&dir),
        is_python: venv.is_some()
            || python::is_project_dir(&dir)
            || env
                .active()
                .is_some_and(|file| matches!(util::extension(file).as_str(), "py" | "pyw")),
        environment: venv.map(|venv| PythonEnvironment {
            path: util::path_str(&venv.prefix),
            name: util::display_path(&venv.prefix, root),
            version: venv.version,
            broken: venv.python.is_none(),
        }),
        configured: (!configured.is_empty()).then(|| configured.to_owned()),
        system: ["python3", "python"]
            .iter()
            .find_map(|name| env.tools.find(name))
            .map(|path| util::path_str(&path)),
        requires: manifest.requires,
        manifest: manifest.file.map(str::to_owned),
        can_record: manifest.can_record,
        has_uv: env.tools.has("uv"),
        dir: util::path_str(&dir),
    }
}

/// Let a task the user wrote in `.quark/tasks.toml` find the programs of the
/// project's environment, as in a terminal where it is active. The tasks
/// Quark detects name the interpreter they need themselves.
pub fn activate_environment(task: &mut TaskSpec, root: &Path) {
    if task.source != crate::config::SOURCE {
        return;
    }
    let dir = task
        .cwd
        .as_deref()
        .map_or_else(|| root.to_path_buf(), |cwd| root.join(cwd));
    for (name, value) in quark_proc::venv::activation(&dir, root) {
        task.env.entry(name).or_insert(value);
    }
}

/// Run `uv` for its answer. It must not take long or ask anything.
fn ask_uv(args: &[&str], dir: &Path) -> Result<String> {
    if Tools::system().find("uv").is_none() {
        return Err(tools::missing_tool("uv"));
    }
    let output = quark_proc::command("uv")
        .args(args)
        .current_dir(dir)
        // An environment Quark was started from is not the project's.
        .env_remove("VIRTUAL_ENV")
        .stdin(std::process::Stdio::null())
        .output()
        .map_err(|error| Error::other(format!("Could not run uv: {error}")))?;
    if !output.status.success() {
        let said = String::from_utf8_lossy(&output.stderr);
        return Err(Error::other(format!(
            "uv could not answer: {}",
            said.trim().trim_start_matches("error: ")
        )));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// The Pythons an environment can be made from, newest first: those that
/// are installed, and those `uv` can download.
pub fn python_versions(ctx: &RunContext) -> Result<Vec<PythonVersion>> {
    let env = Env {
        ctx,
        tools: &Tools::system(),
    };
    let dir = project_dir(env);
    let listed = ask_uv(&["python", "list", "--output-format", "json"], &dir)?;
    versions_from(&listed, manifest(&dir).requires.as_deref())
}

fn versions_from(listed: &str, requires: Option<&str>) -> Result<Vec<PythonVersion>> {
    #[derive(Deserialize)]
    struct Listed {
        version: String,
        path: Option<String>,
        implementation: String,
        #[serde(default)]
        variant: Option<String>,
    }
    let listed: Vec<Listed> = serde_json::from_str(listed).map_err(|error| {
        Error::other(format!(
            "This version of uv lists Pythons in a way Quark does not know ({error}). \
             Update it with `uv self update` or your package manager."
        ))
    })?;
    let wanted = requires.and_then(|text| VersionSpecifiers::from_str(text).ok());
    let mut found: BTreeMap<Version, Option<String>> = BTreeMap::new();
    for python in listed {
        if python.implementation != "cpython"
            || python.variant.is_some_and(|variant| variant != "default")
        {
            continue;
        }
        let Ok(version) = Version::from_str(&python.version) else {
            continue;
        };
        // The first of several copies is the one uv prefers.
        let path = found.entry(version).or_default();
        if path.is_none() {
            *path = python.path;
        }
    }
    Ok(found
        .into_iter()
        .rev()
        .map(|(version, path)| PythonVersion {
            fits: wanted
                .as_ref()
                .is_none_or(|wanted| wanted.contains(&version)),
            prerelease: version.any_prerelease(),
            version: version.to_string(),
            path,
        })
        .collect())
}

/// What is installed in the project's environment.
pub fn python_packages(ctx: &RunContext) -> Result<Vec<PythonPackage>> {
    let env = Env {
        ctx,
        tools: &Tools::system(),
    };
    let dir = project_dir(env);
    let Some(python) = Venv::find(&dir, env.root()).and_then(|venv| venv.python) else {
        return Ok(Vec::new());
    };
    let python = util::path_str(&python);
    let listed = ask_uv(
        &["pip", "list", "--python", &python, "--format", "json"],
        &dir,
    )?;
    packages_from(&listed, &manifest(&dir).declared)
}

fn packages_from(listed: &str, declared: &HashSet<String>) -> Result<Vec<PythonPackage>> {
    #[derive(Deserialize)]
    struct Listed {
        name: String,
        version: String,
        #[serde(default)]
        editable_project_location: Option<String>,
    }
    let listed: Vec<Listed> = serde_json::from_str(listed)
        .map_err(|error| Error::other(format!("Could not read uv's list of packages: {error}")))?;
    Ok(listed
        .into_iter()
        .map(|package| PythonPackage {
            declared: declared.contains(&package_name(&package.name)),
            editable: package.editable_project_location.is_some(),
            name: package.name,
            version: package.version,
        })
        .collect())
}

/// The command that does `action` for the project in view.
pub fn python_task(ctx: &RunContext, action: &PythonAction) -> Result<TaskSpec> {
    task_with(
        Env {
            ctx,
            tools: &Tools::system(),
        },
        action,
    )
}

fn task_with(env: Env<'_>, action: &PythonAction) -> Result<TaskSpec> {
    if !env.tools.has("uv") {
        return Err(tools::missing_tool("uv"));
    }
    let root = env.root();
    let dir = project_dir(env);
    let venv = Venv::find(&dir, root);
    let manifest = manifest(&dir);
    // The environment that is in use, for uv's project commands too: they
    // would otherwise make a second one when it has another name.
    let mut vars = BTreeMap::new();
    let mut in_use = || -> Result<String> {
        let venv = venv.as_ref().ok_or_else(|| {
            Error::invalid("This project has no Python environment yet. Create one first.")
        })?;
        let python = venv.python.as_ref().ok_or_else(|| {
            Error::invalid(format!(
                "The Python that {} was made from is gone. Create the environment again.",
                venv.prefix.display()
            ))
        })?;
        vars.insert(
            "UV_PROJECT_ENVIRONMENT".to_owned(),
            util::path_str(&venv.prefix),
        );
        Ok(util::path_str(python))
    };
    let (id, label, args) = match action {
        PythonAction::Create { python, replace } => {
            if python.trim().is_empty() || python.starts_with('-') {
                return Err(Error::invalid("Choose a version of Python."));
            }
            let target = dir.join(VENV);
            let mut args = vec!["venv".to_owned()];
            if target.symlink_metadata().is_ok() {
                // Only ever an environment is replaced, and only on request.
                if !target.join("pyvenv.cfg").is_file() {
                    return Err(Error::invalid(format!(
                        "{} exists and is not a Python environment. Move it away first.",
                        target.display()
                    )));
                }
                if !replace {
                    return Err(Error::invalid("This project has an environment already."));
                }
                args.push("--clear".to_owned());
            }
            args.extend(["--python".to_owned(), python.clone(), VENV.to_owned()]);
            // Choosing a version that is not here means downloading it.
            vars.insert("UV_PYTHON_DOWNLOADS".to_owned(), "automatic".to_owned());
            ("create", "Create the Python environment".to_owned(), args)
        }
        PythonAction::Install => {
            let python = in_use()?;
            let args = match manifest.file {
                Some("pyproject.toml") if manifest.can_record => vec!["sync".to_owned()],
                Some("pyproject.toml") => pip("install", &python, &["-e", "."]),
                Some(file) => pip("install", &python, &["-r", file]),
                None => {
                    return Err(Error::invalid(
                        "This project has no pyproject.toml or requirements.txt that lists what to install.",
                    ));
                }
            };
            ("install", "Install the dependencies".to_owned(), args)
        }
        PythonAction::Add { packages, record } => {
            let python = in_use()?;
            // Everything here comes from a text field: none of it is an
            // option for uv.
            if let Some(wrong) = packages
                .iter()
                .find(|package| !package.starts_with(|c: char| c.is_ascii_alphanumeric()))
            {
                return Err(Error::invalid(format!(
                    "\u{201c}{wrong}\u{201d} is not the name of a package."
                )));
            }
            if packages.is_empty() {
                return Err(Error::invalid("Enter the name of a package."));
            }
            let names: Vec<&str> = packages.iter().map(String::as_str).collect();
            let args = if *record && manifest.can_record {
                let mut args = vec!["add".to_owned(), "--".to_owned()];
                args.extend(packages.iter().cloned());
                args
            } else {
                pip("install", &python, &names)
            };
            let label = match names.as_slice() {
                [one] => format!("Add {one}"),
                more => format!("Add {} packages", more.len()),
            };
            ("add", label, args)
        }
        PythonAction::Remove { package } => {
            let python = in_use()?;
            let name = package_name(package);
            if name.is_empty() {
                return Err(Error::invalid("Choose a package to remove."));
            }
            let args = if manifest.can_record && main_dependency(&dir, &name) {
                vec!["remove".to_owned(), "--".to_owned(), name]
            } else {
                pip("uninstall", &python, &[&name])
            };
            ("remove", format!("Remove {package}"), args)
        }
    };
    let mut task = TaskSpec {
        id: format!("{PYTHON_TASK}{id}"),
        label,
        kind: TaskKind::Custom,
        program: "uv".to_owned(),
        args,
        cwd: Some(util::path_str(&dir)),
        env: vars,
        source: "uv".to_owned(),
        ..TaskSpec::default()
    };
    task.detail = task.command_line();
    Ok(task)
}

/// `uv pip <what> --python <python> [-- names]`.
fn pip(what: &str, python: &str, rest: &[&str]) -> Vec<String> {
    let mut args = vec![
        "pip".to_owned(),
        what.to_owned(),
        "--python".to_owned(),
        python.to_owned(),
    ];
    if !rest.first().is_some_and(|first| first.starts_with('-')) {
        args.push("--".to_owned());
    }
    args.extend(rest.iter().map(|arg| (*arg).to_owned()));
    args
}

/// Whether `[project] dependencies` names the package: `uv remove` looks
/// nowhere else.
fn main_dependency(dir: &Path, name: &str) -> bool {
    util::read_text(&dir.join("pyproject.toml"), MAX_MANIFEST)
        .and_then(|text| toml::from_str::<toml::Table>(&text).ok())
        .and_then(|table| {
            table
                .get("project")?
                .get("dependencies")?
                .as_array()
                .cloned()
        })
        .into_iter()
        .flatten()
        .any(|entry| {
            entry
                .as_str()
                .is_some_and(|entry| package_name(entry) == name)
        })
}

#[cfg(test)]
mod tests {
    use std::fs;

    use quark_protocol::settings::LangSettings;

    use super::*;
    use crate::tools::FakeProbe;

    fn write(root: &Path, relative: &str, text: &str) {
        let path = root.join(relative);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    fn venv(dir: &Path) {
        write(dir, "pyvenv.cfg", "version_info = 3.13.2\n");
        let python = if cfg!(windows) {
            "Scripts/python.exe"
        } else {
            "bin/python"
        };
        write(dir, python, "");
    }

    struct Bench {
        ctx: RunContext,
        tools: Tools,
    }

    impl Bench {
        fn new(root: &Path, active: Option<&str>) -> Self {
            Self {
                ctx: RunContext::new(
                    root.to_path_buf(),
                    active.map(|file| root.join(file)),
                    LangSettings::default(),
                ),
                tools: Tools::fake(FakeProbe::with(&["uv"])),
            }
        }

        fn env(&self) -> Env<'_> {
            Env {
                ctx: &self.ctx,
                tools: &self.tools,
            }
        }

        fn line(&self, action: PythonAction) -> Result<String> {
            task_with(self.env(), &action).map(|task| {
                assert!(task.id.starts_with(PYTHON_TASK));
                task.command_line()
            })
        }
    }

    fn create(replace: bool) -> PythonAction {
        PythonAction::Create {
            python: "3.14.2".into(),
            replace,
        }
    }

    fn add(packages: &[&str], record: bool) -> PythonAction {
        PythonAction::Add {
            packages: packages.iter().map(|name| (*name).to_owned()).collect(),
            record,
        }
    }

    const PYPROJECT: &str = "[project]\nname = \"shop\"\nversion = \"1\"\nrequires-python = \">=3.12\"\n\
         dependencies = [\"httpx>=0.28\", \"Ruamel_yaml\"]\n[dependency-groups]\ndev = [\"pytest\"]\n";

    #[test]
    fn the_project_in_view_and_its_environment_are_described() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write(root, "README.md", "");
        let bench = Bench::new(root, Some("README.md"));
        let project = project_with(bench.env());
        assert!(!project.is_python && project.has_uv && project.environment.is_none());
        assert_eq!(project.dir, util::path_str(root));

        // A project one level down stands in for a root without one.
        write(root, "api/pyproject.toml", PYPROJECT);
        venv(&root.join("api/.venv"));
        let project = project_with(bench.env());
        assert_eq!((project.name.as_str(), project.is_python), ("api", true));
        assert_eq!(project.requires.as_deref(), Some(">=3.12"));
        assert_eq!(project.manifest.as_deref(), Some("pyproject.toml"));
        assert!(project.can_record);
        let environment = project.environment.unwrap();
        assert_eq!(environment.version.as_deref(), Some("3.13.2"));
        assert!(!environment.broken);

        // Another tool's lock file is not uv's to bring out of date.
        write(root, "api/poetry.lock", "");
        assert!(!project_with(bench.env()).can_record);

        // The file in view decides between projects.
        write(
            root,
            "jobs/requirements.txt",
            "# list\nrequests==2\n-r more.txt\n",
        );
        write(root, "jobs/run.py", "");
        let bench = Bench::new(root, Some("jobs/run.py"));
        let project = project_with(bench.env());
        assert_eq!(project.name, "jobs");
        assert_eq!(project.manifest.as_deref(), Some("requirements.txt"));
        assert_eq!(project.environment, None);
        assert_eq!(
            manifest(&root.join("jobs")).declared,
            HashSet::from(["requests".to_owned()])
        );
    }

    #[test]
    fn programs_run_with_the_environment_also_where_uv_would_start_them() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write(root, "pyproject.toml", PYPROJECT);
        write(root, "uv.lock", "");
        write(root, "src/shop/main.py", "");
        venv(&root.join(".venv"));
        let bench = Bench::new(root, None);
        let python = Venv::find(root, root).unwrap().python;
        assert!(python.is_some());
        assert_eq!(crate::python_interpreter(&bench.ctx, None), python);
        let below = root.join("src/shop");
        assert_eq!(crate::python_interpreter(&bench.ctx, Some(&below)), python);
    }

    #[test]
    fn an_environment_is_made_and_only_an_environment_is_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let bench = Bench::new(root, None);
        assert_eq!(
            bench.line(create(false)).unwrap(),
            "uv venv --python 3.14.2 .venv"
        );
        assert!(bench.line(add(&["httpx"], false)).is_err());
        assert!(bench.line(PythonAction::Install).is_err());

        write(root, ".venv/notes.txt", "mine");
        assert!(bench.line(create(true)).is_err());
        venv(&root.join(".venv"));
        assert!(bench.line(create(false)).is_err());
        assert_eq!(
            bench.line(create(true)).unwrap(),
            "uv venv --clear --python 3.14.2 .venv"
        );
        let option = PythonAction::Create {
            python: "--help".into(),
            replace: true,
        };
        assert!(bench.line(option).is_err());
    }

    #[test]
    fn packages_go_into_the_environment_and_where_it_is_wanted_into_the_project() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        venv(&root.join(".venv"));
        let bench = Bench::new(root, None);
        let python = util::path_str(&Venv::find(root, root).unwrap().python.unwrap());
        let quoted = TaskSpec {
            program: python.clone(),
            ..TaskSpec::default()
        }
        .command_line();
        assert_eq!(
            bench.line(add(&["httpx>=0.28", "rich"], true)).unwrap(),
            format!("uv pip install --python {quoted} -- 'httpx>=0.28' rich")
        );
        for wrong in ["--index-url=http://evil", "", "  "] {
            assert!(bench.line(add(&[wrong], false)).is_err(), "{wrong}");
        }
        assert!(bench.line(add(&[], false)).is_err());

        write(root, "requirements.txt", "httpx\n");
        assert_eq!(
            bench.line(PythonAction::Install).unwrap(),
            format!("uv pip install --python {quoted} -r requirements.txt")
        );

        write(root, "pyproject.toml", PYPROJECT);
        assert_eq!(bench.line(PythonAction::Install).unwrap(), "uv sync");
        assert_eq!(bench.line(add(&["rich"], true)).unwrap(), "uv add -- rich");
        let task = task_with(bench.env(), &add(&["rich"], true)).unwrap();
        assert_eq!(
            task.env["UV_PROJECT_ENVIRONMENT"],
            util::path_str(&root.join(".venv"))
        );
        let remove = |package: &str| {
            bench
                .line(PythonAction::Remove {
                    package: package.into(),
                })
                .unwrap()
        };
        assert_eq!(remove("ruamel.yaml"), "uv remove -- ruamel-yaml");
        assert_eq!(
            remove("pytest"),
            format!("uv pip uninstall --python {quoted} -- pytest")
        );

        let bare = Bench {
            tools: Tools::fake(FakeProbe::with(&[])),
            ..bench
        };
        let error = bare.line(create(true)).unwrap_err();
        assert_eq!(error.kind, quark_protocol::ErrorKind::MissingTool);
    }

    #[test]
    fn pythons_are_listed_once_newest_first() {
        let listed = r#"[
            {"version":"3.16.0a3","implementation":"cpython","variant":"default","path":null},
            {"version":"3.15.3","implementation":"cpython","variant":"default","path":"/a/python3.15"},
            {"version":"3.15.3","implementation":"cpython","variant":"default","path":"/b/python3.15"},
            {"version":"3.15.3","implementation":"cpython","variant":"freethreaded","path":null},
            {"version":"3.9.25","implementation":"cpython","path":null},
            {"version":"3.12.16","implementation":"cpython","variant":"default","path":"/c/python3.12"},
            {"version":"3.12.15","implementation":"pypy","variant":"default","path":null}
        ]"#;
        let found = versions_from(listed, Some(">=3.10,<3.16")).unwrap();
        let rows: Vec<_> = found
            .iter()
            .map(|python| {
                (
                    python.version.as_str(),
                    python.path.as_deref(),
                    python.prerelease,
                    python.fits,
                )
            })
            .collect();
        assert_eq!(
            rows,
            [
                ("3.16.0a3", None, true, false),
                ("3.15.3", Some("/a/python3.15"), false, true),
                ("3.12.16", Some("/c/python3.12"), false, true),
                ("3.9.25", None, false, false),
            ]
        );
        // What cannot be read excludes nothing.
        assert!(versions_from(listed, Some("whatever")).unwrap()[3].fits);
        assert!(versions_from("usage: uv", None).is_err());
    }

    #[test]
    fn installed_packages_are_told_from_what_they_brought_along() {
        let declared = HashSet::from(["ruamel-yaml".to_owned()]);
        let listed = r#"[{"name":"anyio","version":"4.9"},{"name":"ruamel.yaml","version":"0.18"},
            {"name":"shop","version":"1","editable_project_location":"/w/shop"}]"#;
        let found = packages_from(listed, &declared).unwrap();
        assert_eq!(
            found
                .iter()
                .map(|package| (package.declared, package.editable))
                .collect::<Vec<_>>(),
            [(false, false), (true, false), (false, true)]
        );
    }
}
