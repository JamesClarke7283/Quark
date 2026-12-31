// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! What the Rust, Go and JavaScript projects of the folder depend on, and
//! the commands of their own tools that change it: `cargo add`, `go get`,
//! `bun add` and so on.
//!
//! Looking reads the manifests and what the tools wrote beside them;
//! whatever changes something is a [`TaskSpec`] from [`dependency_task`],
//! which runs in the Run log like any other task.

use std::{
    collections::{BTreeMap, HashSet},
    path::{Path, PathBuf},
    time::Duration,
};

use ignore::WalkBuilder;
use quark_protocol::{
    Error, Result,
    dependencies::{
        DEPENDENCY_TASK, Dependency, DependencyAction, DependencyGroup, DependencyProject,
        Ecosystem,
    },
    task::{TaskKind, TaskSpec},
};
use serde_json::Value;

use crate::{Env, RunContext, go, js, js::PackageManager, rust::tasks::SKIPPED_DIRS, tools};
use crate::{tools::Tools, util};

const MAX_MANIFEST: u64 = 4 * 1024 * 1024;
/// Lock files list everything, and grow with it.
const MAX_LOCK: u64 = 64 * 1024 * 1024;
/// How far below the folder projects are looked for, and how many are shown.
const MAX_DEPTH: usize = 5;
const MAX_PROJECTS: usize = 200;
const MAX_ENTRIES: usize = 50_000;

const ALL_KINDS: [Ecosystem; 3] = [Ecosystem::Rust, Ecosystem::Go, Ecosystem::JavaScript];

/// The projects of the folder that list what they depend on. The one the
/// focused file belongs to comes first.
pub fn dependency_projects(ctx: &RunContext) -> Vec<DependencyProject> {
    projects_with(Env {
        ctx,
        tools: &Tools::system(),
    })
}

fn projects_with(env: Env<'_>) -> Vec<DependencyProject> {
    let root = env.root();
    let mut manifests: Vec<PathBuf> = WalkBuilder::new(root)
        .max_depth(Some(MAX_DEPTH))
        .require_git(false)
        .filter_entry(|entry| {
            entry.depth() == 0
                || !entry.file_type().is_some_and(|kind| kind.is_dir())
                || !SKIPPED_DIRS.contains(&entry.file_name().to_string_lossy().as_ref())
        })
        .build()
        .take(MAX_ENTRIES)
        .flatten()
        .filter(|entry| entry.depth() > 0 && kind_of(entry.path()).is_ok())
        .map(ignore::DirEntry::into_path)
        .collect();
    manifests.sort_by_cached_key(|path| (path.components().count(), path.clone()));
    if let Some(own) = manifest_in_view(env) {
        manifests.retain(|path| *path != own);
        manifests.insert(0, own);
    }
    manifests
        .iter()
        .filter_map(|manifest| project(env, manifest))
        .take(MAX_PROJECTS)
        .collect()
}

fn kind_of(manifest: &Path) -> Result<Ecosystem> {
    Ecosystem::of_manifest(&util::file_name(manifest)).ok_or_else(|| {
        Error::invalid(format!(
            "{} is not a list of dependencies Quark knows.",
            manifest.display()
        ))
    })
}

/// The manifest the focused file belongs to: the nearest one of the file's
/// own language, or the nearest of any.
fn manifest_in_view(env: Env<'_>) -> Option<PathBuf> {
    let file = env
        .active()
        .filter(|file| util::is_under(file, env.root()))?;
    if kind_of(file).is_ok() {
        return Some(file.to_path_buf());
    }
    let language = if util::extension(file) == "rs" {
        Some(Ecosystem::Rust)
    } else if go::is_go_file(file) {
        Some(Ecosystem::Go)
    } else if js::is_js_file(file) {
        Some(Ecosystem::JavaScript)
    } else {
        None
    };
    let nearest = |kinds: &[Ecosystem]| {
        js::project_dirs(env, file.parent()?)
            .into_iter()
            .flat_map(|dir| kinds.iter().map(|kind| dir.join(kind.manifest())))
            .find(|manifest| manifest.is_file())
    };
    language
        .and_then(|kind| nearest(&[kind]))
        .or_else(|| nearest(&ALL_KINDS))
}

fn project(env: Env<'_>, manifest: &Path) -> Option<DependencyProject> {
    let kind = kind_of(manifest).ok()?;
    let dir = manifest.parent()?;
    let own_name = match kind {
        // Without a package it only holds a workspace together, and there
        // is nothing in it to add to. One that cannot be read is shown, so
        // that it can be said why.
        Ecosystem::Rust => match read_toml(manifest) {
            Ok(table) => Some(
                table
                    .get("package")?
                    .get("name")?
                    .as_str()
                    .unwrap_or_default()
                    .to_owned(),
            ),
            Err(_) => None,
        },
        Ecosystem::Go => Some(go::module_name(dir)),
        Ecosystem::JavaScript => js::read_package(dir).and_then(|package| package.name),
    };
    let tool = Tool::of(env, kind, dir);
    Some(DependencyProject {
        kind,
        manifest: util::path_str(manifest),
        place: util::display_path(manifest, env.root()),
        name: own_name
            .filter(|name| !name.is_empty())
            .unwrap_or_else(|| util::file_name(dir)),
        tool: tool.program().to_owned(),
        missing: (!env.tools.has(tool.program()))
            .then(|| tools::missing_tool(tool.program()).message),
        groups: tool.groups().to_vec(),
    })
}

fn read_toml(path: &Path) -> Result<toml::Table> {
    let text = util::read_text(path, MAX_MANIFEST)
        .ok_or_else(|| Error::other(format!("{} could not be read.", path.display())))?;
    toml::from_str(&text).map_err(|error| {
        Error::invalid(format!(
            "{} has a mistake in it: {}",
            util::file_name(path),
            error.message()
        ))
    })
}

// ---------------------------------------------------------------------------
// What a project depends on
// ---------------------------------------------------------------------------

/// What the project of `manifest` depends on.
pub fn dependencies(ctx: &RunContext, manifest: &Path) -> Result<Vec<Dependency>> {
    dependencies_with(
        Env {
            ctx,
            tools: &Tools::system(),
        },
        manifest,
    )
}

fn dependencies_with(env: Env<'_>, manifest: &Path) -> Result<Vec<Dependency>> {
    let dir = manifest.parent().unwrap_or(manifest);
    let mut found = match kind_of(manifest)? {
        Ecosystem::Rust => crates(manifest)?,
        Ecosystem::Go => {
            let text = util::read_text(manifest, MAX_MANIFEST).ok_or_else(|| {
                Error::other(format!("{} could not be read.", manifest.display()))
            })?;
            let mut found = go_requirements(&text);
            // `go get` calls a module indirect until something imports it.
            // It is, if another module needs it.
            if found.iter().any(|module| module.indirect)
                && let Some(needed) = needed_by_others(env, dir)
            {
                for module in &mut found {
                    module.indirect &= needed.contains(&module.name);
                }
            }
            found
        }
        Ecosystem::JavaScript => packages(env, dir, manifest)?,
    };
    found.sort_by_cached_key(|dependency| {
        (
            dependency.indirect,
            dependency.group,
            dependency.name.to_lowercase(),
        )
    });
    Ok(found)
}

const CARGO_TABLES: [(&str, DependencyGroup); 3] = [
    ("dependencies", DependencyGroup::Normal),
    ("dev-dependencies", DependencyGroup::Dev),
    ("build-dependencies", DependencyGroup::Build),
];

fn crates(manifest: &Path) -> Result<Vec<Dependency>> {
    let table = read_toml(manifest)?;
    let dir = manifest.parent().unwrap_or(manifest);
    let root = cargo_root(dir);
    let shared = read_toml(&root.join("Cargo.toml")).unwrap_or_default();
    let shared = shared
        .get("workspace")
        .and_then(|workspace| workspace.get("dependencies"));
    let name = table
        .get("package")
        .and_then(|package| package.get("name"))
        .and_then(toml::Value::as_str)
        .unwrap_or_default();
    let locked = locked_crates(&root, name);

    let mut found = Vec::new();
    let mut take = |tables: &toml::Table, target: Option<&str>| {
        for (table, group) in CARGO_TABLES {
            for (key, value) in tables
                .get(table)
                .and_then(toml::Value::as_table)
                .into_iter()
                .flatten()
            {
                let inherited = value.get("workspace").and_then(toml::Value::as_bool);
                let value = match shared.and_then(|shared| shared.get(key)) {
                    Some(value) if inherited == Some(true) => value,
                    _ => value,
                };
                let package = value
                    .get("package")
                    .and_then(toml::Value::as_str)
                    .unwrap_or(key);
                found.push(Dependency {
                    name: key.clone(),
                    wanted: crate_source(value),
                    version: locked.get(package).and_then(|versions| {
                        let wanted = crate_source(value);
                        let wanted = wanted.trim_start_matches(|c: char| !c.is_ascii_digit());
                        versions
                            .iter()
                            .find(|version| version.starts_with(wanted))
                            .or_else(|| versions.last())
                            .cloned()
                    }),
                    group,
                    target: target.map(str::to_owned),
                    indirect: false,
                });
            }
        }
    };
    take(&table, None);
    for (target, tables) in table
        .get("target")
        .and_then(toml::Value::as_table)
        .into_iter()
        .flatten()
    {
        if let Some(tables) = tables.as_table() {
            take(tables, Some(target));
        }
    }
    Ok(found)
}

/// Where a crate comes from: the versions that will do, or a place.
fn crate_source(value: &toml::Value) -> String {
    if let Some(version) = value.as_str() {
        return version.to_owned();
    }
    ["version", "path", "git"]
        .iter()
        .find_map(|key| value.get(key).and_then(toml::Value::as_str))
        .unwrap_or_default()
        .to_owned()
}

/// The directory with the `Cargo.lock` of the package in `dir`.
fn cargo_root(dir: &Path) -> PathBuf {
    if dir.join("Cargo.lock").is_file() {
        return dir.to_path_buf();
    }
    dir.ancestors()
        .take(16)
        .find(|dir| {
            read_toml(&dir.join("Cargo.toml")).is_ok_and(|table| table.contains_key("workspace"))
        })
        .unwrap_or(dir)
        .to_path_buf()
}

/// The versions `Cargo.lock` settles on for what `package` depends on.
/// Two, when it asks for one crate in two versions under different names.
fn locked_crates(root: &Path, package: &str) -> BTreeMap<String, Vec<String>> {
    let lock = util::read_text(&root.join("Cargo.lock"), MAX_LOCK)
        .and_then(|text| toml::from_str::<toml::Table>(&text).ok());
    let packages: Vec<&toml::Table> = lock
        .as_ref()
        .and_then(|lock| lock.get("package")?.as_array())
        .into_iter()
        .flatten()
        .filter_map(toml::Value::as_table)
        .collect();
    let text = |package: &toml::Table, key: &str| {
        package
            .get(key)
            .and_then(toml::Value::as_str)
            .map(str::to_owned)
    };
    let versions: BTreeMap<String, String> = packages
        .iter()
        .filter_map(|package| Some((text(package, "name")?, text(package, "version")?)))
        .collect();
    let mut locked: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let entries = packages
        .iter()
        .find(|entry| {
            !entry.contains_key("source") && text(entry, "name").as_deref() == Some(package)
        })
        .and_then(|entry| entry.get("dependencies")?.as_array())
        .into_iter()
        .flatten()
        .filter_map(toml::Value::as_str);
    for entry in entries {
        // The version is only written where there are several.
        let mut words = entry.split(' ');
        let Some(name) = words.next() else { continue };
        let version = words
            .next()
            .map(str::to_owned)
            .or_else(|| versions.get(name).cloned());
        locked.entry(name.to_owned()).or_default().extend(version);
    }
    locked
}

fn go_requirements(text: &str) -> Vec<Dependency> {
    let mut found = Vec::new();
    let mut inside = false;
    for line in text.lines() {
        let (line, comment) = line.split_once("//").unwrap_or((line, ""));
        let mut words = line.split_whitespace().peekable();
        if inside {
            if words.peek() == Some(&")") {
                inside = false;
                continue;
            }
        } else {
            if words.next() != Some("require") {
                continue;
            }
            if words.peek() == Some(&"(") {
                inside = true;
                continue;
            }
        }
        if let (Some(name), Some(version)) = (words.next(), words.next()) {
            found.push(Dependency {
                name: name.trim_matches('"').to_owned(),
                wanted: version.to_owned(),
                version: Some(version.to_owned()),
                indirect: comment.trim() == "indirect",
                ..Dependency::default()
            });
        }
    }
    found
}

/// The modules that modules other than the one in `dir` require, as far as
/// Go can tell from what it has downloaded.
fn needed_by_others(env: Env<'_>, dir: &Path) -> Option<HashSet<String>> {
    let go = env.tools.find("go")?;
    let mut command = quark_proc::command(go);
    command
        .args(["mod", "graph"])
        .current_dir(dir)
        // Looking downloads nothing, a version of Go least of all.
        .env("GOPROXY", "off")
        .env("GOTOOLCHAIN", "local");
    let graph =
        util::run_capture(command, Duration::from_secs(5)).filter(|captured| captured.success)?;
    Some(needed_from(&graph.stdout))
}

/// Each line of the graph is a module and one that it requires. The project
/// itself is the one without a version.
fn needed_from(graph: &str) -> HashSet<String> {
    graph
        .lines()
        .filter_map(|line| {
            let (module, needs) = line.split_once(' ')?;
            module.contains('@').then_some(())?;
            Some(needs.split('@').next()?.to_owned())
        })
        .collect()
}

const NODE_TABLES: [(&str, DependencyGroup); 4] = [
    ("dependencies", DependencyGroup::Normal),
    ("devDependencies", DependencyGroup::Dev),
    ("optionalDependencies", DependencyGroup::Optional),
    ("peerDependencies", DependencyGroup::Peer),
];

fn packages(env: Env<'_>, dir: &Path, manifest: &Path) -> Result<Vec<Dependency>> {
    let text = util::read_text(manifest, MAX_MANIFEST)
        .ok_or_else(|| Error::other(format!("{} could not be read.", manifest.display())))?;
    let package: Value = serde_json::from_str(&text)
        .map_err(|error| Error::invalid(format!("package.json has a mistake in it: {error}")))?;
    let dirs = js::project_dirs(env, dir);
    let installed = |name: &str| {
        // The name is a path below `node_modules`, and stays there.
        if name.contains("..") || Path::new(name).is_absolute() {
            return None;
        }
        dirs.iter().find_map(|dir| {
            let file = dir.join("node_modules").join(name).join("package.json");
            let package: Value =
                serde_json::from_str(&util::read_text(&file, MAX_MANIFEST)?).ok()?;
            Some(package.get("version")?.as_str()?.to_owned())
        })
    };
    let mut found = Vec::new();
    for (table, group) in NODE_TABLES {
        for (name, wanted) in package
            .get(table)
            .and_then(Value::as_object)
            .into_iter()
            .flatten()
        {
            found.push(Dependency {
                name: name.clone(),
                wanted: wanted.as_str().unwrap_or_default().to_owned(),
                version: installed(name),
                group,
                ..Dependency::default()
            });
        }
    }
    Ok(found)
}

// ---------------------------------------------------------------------------
// Changing it
// ---------------------------------------------------------------------------

/// The program that looks after a project's dependencies.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tool {
    Cargo,
    Go,
    Node(PackageManager),
}

impl Tool {
    fn of(env: Env<'_>, kind: Ecosystem, dir: &Path) -> Tool {
        match kind {
            Ecosystem::Rust => Tool::Cargo,
            Ecosystem::Go => Tool::Go,
            Ecosystem::JavaScript => Tool::Node(js::package_manager(
                env,
                dir,
                js::runtime_or_default(env, dir),
            )),
        }
    }

    fn program(self) -> &'static str {
        match self {
            Tool::Cargo => "cargo",
            Tool::Go => "go",
            Tool::Node(PackageManager::Npm) => "npm",
            Tool::Node(PackageManager::Pnpm) => "pnpm",
            Tool::Node(PackageManager::Yarn) => "yarn",
            Tool::Node(PackageManager::Bun) => "bun",
            Tool::Node(PackageManager::Deno) => "deno",
        }
    }

    fn groups(self) -> &'static [DependencyGroup] {
        use DependencyGroup::{Build, Dev, Normal, Optional, Peer};
        match self {
            Tool::Cargo => &[Normal, Dev, Build],
            Tool::Go => &[Normal],
            Tool::Node(PackageManager::Deno) => &[Normal, Dev],
            Tool::Node(_) => &[Normal, Dev, Optional, Peer],
        }
    }

    /// The option that selects a group, if it needs one.
    fn group_option(self, group: DependencyGroup) -> Result<Option<&'static str>> {
        if !self.groups().contains(&group) {
            return Err(Error::invalid(format!(
                "{} has no such group of dependencies.",
                self.program()
            )));
        }
        let long = matches!(self, Tool::Node(PackageManager::Npm | PackageManager::Pnpm));
        Ok(match group {
            DependencyGroup::Normal => None,
            DependencyGroup::Dev if long => Some("--save-dev"),
            DependencyGroup::Dev => Some("--dev"),
            DependencyGroup::Build => Some("--build"),
            DependencyGroup::Optional if long => Some("--save-optional"),
            DependencyGroup::Optional => Some("--optional"),
            DependencyGroup::Peer if long => Some("--save-peer"),
            DependencyGroup::Peer => Some("--peer"),
        })
    }

    /// Everything typed ends up on a command line: whatever is not the name
    /// of a package, an option above all, is refused.
    fn check(self, package: &str) -> Result<()> {
        let fine = match self {
            Tool::Cargo => package.starts_with(|c: char| c.is_ascii_alphanumeric() || c == '_'),
            Tool::Go => package.starts_with(|c: char| c.is_ascii_alphanumeric()),
            Tool::Node(_) => {
                package.starts_with(|c: char| c.is_ascii_alphanumeric() || c == '@')
                    || is_place(package)
            }
        };
        if fine {
            Ok(())
        } else {
            Err(Error::invalid(format!(
                "\u{201c}{package}\u{201d} is not the name of a package."
            )))
        }
    }
}

/// A directory, written so that it cannot be mistaken for a name.
fn is_place(package: &str) -> bool {
    package.starts_with("./") || package.starts_with("../") || Path::new(package).is_absolute()
}

fn is_repository(package: &str) -> bool {
    ["https://", "http://", "ssh://", "git@"]
        .iter()
        .any(|start| package.starts_with(start))
}

/// The command that does `action` for the project of `manifest`.
pub fn dependency_task(
    ctx: &RunContext,
    manifest: &Path,
    action: &DependencyAction,
) -> Result<TaskSpec> {
    task_with(
        Env {
            ctx,
            tools: &Tools::system(),
        },
        manifest,
        action,
    )
}

fn task_with(env: Env<'_>, manifest: &Path, action: &DependencyAction) -> Result<TaskSpec> {
    let kind = kind_of(manifest)?;
    let dir = manifest.parent().unwrap_or(manifest);
    if !manifest.is_file() {
        return Err(Error::not_found(format!(
            "{} is not there any more.",
            manifest.display()
        )));
    }
    let tool = Tool::of(env, kind, dir);
    if !env.tools.has(tool.program()) {
        return Err(tools::missing_tool(tool.program()));
    }
    let (id, label, args) = match action {
        DependencyAction::Install => (
            "install",
            "Install the dependencies".to_owned(),
            util::strs(match tool {
                Tool::Cargo => &["fetch"],
                Tool::Go => &["mod", "download"],
                Tool::Node(_) => &["install"],
            }),
        ),
        DependencyAction::Update => (
            "update",
            "Update the dependencies".to_owned(),
            util::strs(match tool {
                Tool::Cargo => &["update"],
                Tool::Go => &["get", "-u", "./..."],
                Tool::Node(PackageManager::Yarn) if is_modern_yarn(env, dir) => &["up", "*"],
                Tool::Node(PackageManager::Yarn) => &["upgrade"],
                Tool::Node(PackageManager::Deno) => &["outdated", "--update"],
                Tool::Node(_) => &["update"],
            }),
        ),
        DependencyAction::Tidy => {
            if tool != Tool::Go {
                return Err(Error::invalid("Only Go modules can be tidied."));
            }
            (
                "tidy",
                "Tidy the dependencies".to_owned(),
                util::strs(&["mod", "tidy"]),
            )
        }
        DependencyAction::Add {
            packages,
            group,
            features,
        } => {
            let label = match packages.as_slice() {
                [] => return Err(Error::invalid("Enter the name of a package.")),
                [one] => format!("Add {one}"),
                more => format!("Add {} packages", more.len()),
            };
            ("add", label, add(tool, packages, *group, features)?)
        }
        DependencyAction::Remove {
            package,
            group,
            target,
        } => {
            tool.check(package)?;
            let args = match tool {
                Tool::Cargo => {
                    let mut args = util::strs(&["remove"]);
                    args.extend(tool.group_option(*group)?.map(str::to_owned));
                    if let Some(target) = target {
                        args.push(format!("--target={target}"));
                    }
                    args.push(package.clone());
                    args
                }
                Tool::Go => vec!["get".to_owned(), format!("{package}@none")],
                Tool::Node(PackageManager::Npm) => util::strs(&["uninstall", package]),
                Tool::Node(_) => util::strs(&["remove", package]),
            };
            ("remove", format!("Remove {package}"), args)
        }
    };
    let mut task = TaskSpec {
        id: format!("{DEPENDENCY_TASK}{id}"),
        label,
        kind: TaskKind::Custom,
        program: tool.program().to_owned(),
        args,
        cwd: Some(util::path_str(dir)),
        source: tool.program().to_owned(),
        ..TaskSpec::default()
    };
    task.detail = task.command_line();
    Ok(task)
}

fn add(
    tool: Tool,
    packages: &[String],
    group: DependencyGroup,
    features: &[String],
) -> Result<Vec<String>> {
    let mut args = util::strs(match tool {
        Tool::Go => &["get"],
        Tool::Node(PackageManager::Npm) => &["install"],
        _ => &["add"],
    });
    args.extend(tool.group_option(group)?.map(str::to_owned));
    if tool == Tool::Cargo {
        if let Some(wrong) = features
            .iter()
            .find(|feature| !feature.starts_with(|c: char| c.is_ascii_alphanumeric() || c == '_'))
        {
            return Err(Error::invalid(format!(
                "\u{201c}{wrong}\u{201d} is not the name of a feature."
            )));
        }
        if !features.is_empty() {
            args.push(format!("--features={}", features.join(",")));
        }
        if let Some(source) = packages
            .iter()
            .find(|package| is_repository(package) || is_place(package))
        {
            if packages.len() > 1 {
                return Err(Error::invalid(
                    "Add a crate from a repository or a folder on its own.",
                ));
            }
            let option = if is_place(source) { "path" } else { "git" };
            args.push(format!("--{option}={source}"));
            return Ok(args);
        }
    }
    for package in packages {
        tool.check(package)?;
        args.push(match tool {
            // Deno asks where a package comes from.
            Tool::Node(PackageManager::Deno) if !package.contains(':') && !is_place(package) => {
                format!("npm:{package}")
            }
            _ => package.clone(),
        });
    }
    Ok(args)
}

/// Yarn 2 and later call some things by another name than Yarn 1.
fn is_modern_yarn(env: Env<'_>, dir: &Path) -> bool {
    js::project_dirs(env, dir).into_iter().any(|dir| {
        dir.join(".yarnrc.yml").is_file()
            || js::read_package(dir)
                .and_then(|package| package.package_manager)
                .and_then(|manager| tools::parse_version(manager.strip_prefix("yarn@")?))
                .is_some_and(|(major, ..)| major > 1)
    })
}

#[cfg(test)]
mod tests {
    use std::fs;

    use quark_protocol::settings::LangSettings;

    use super::*;
    use crate::tools::FakeProbe;

    struct Bench {
        dir: tempfile::TempDir,
        tools: Tools,
    }

    impl Bench {
        fn new(files: &[(&str, &str)]) -> Self {
            let dir = tempfile::tempdir().unwrap();
            let bench = Self {
                dir,
                tools: Tools::fake(FakeProbe::with(&[
                    "cargo", "bun", "npm", "pnpm", "yarn", "deno", "node",
                ])),
            };
            for (path, text) in files {
                bench.write(path, text);
            }
            bench
        }

        fn write(&self, path: &str, text: &str) {
            let path = self.dir.path().join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, text).unwrap();
        }

        fn with<T>(&self, active: Option<&str>, then: impl FnOnce(Env<'_>) -> T) -> T {
            let root = self.dir.path();
            let ctx = RunContext::new(
                root.to_path_buf(),
                active.map(|file| root.join(file)),
                LangSettings::default(),
            );
            then(Env {
                ctx: &ctx,
                tools: &self.tools,
            })
        }

        fn places(&self, active: Option<&str>) -> Vec<String> {
            self.with(active, projects_with)
                .into_iter()
                .map(|project| util::slash(Path::new(&project.place)))
                .collect()
        }

        fn line(&self, manifest: &str, action: &DependencyAction) -> Result<String> {
            let manifest = self.dir.path().join(manifest);
            self.with(None, |env| task_with(env, &manifest, action))
                .map(|task| {
                    assert!(task.id.starts_with(DEPENDENCY_TASK));
                    assert_eq!(task.cwd, Some(util::path_str(manifest.parent().unwrap())));
                    task.command_line()
                })
        }

        fn listed(&self, manifest: &str) -> Vec<Dependency> {
            let manifest = self.dir.path().join(manifest);
            self.with(None, |env| dependencies_with(env, &manifest))
                .unwrap()
        }
    }

    fn add(packages: &[&str], group: DependencyGroup) -> DependencyAction {
        DependencyAction::Add {
            packages: util::strs(packages),
            group,
            features: Vec::new(),
        }
    }

    fn remove(package: &str, group: DependencyGroup) -> DependencyAction {
        DependencyAction::Remove {
            package: package.into(),
            group,
            target: None,
        }
    }

    const MEMBER: &str = "[package]\nname = \"core\"\n[dependencies]\nserde = \"1\"\n\
        rand = { workspace = true }\nold = { package = \"rand\", version = \"0.8\" }\n\
        util = { path = \"../util\" }\n[dev-dependencies]\ntempfile = \"3\"\n\
        [target.'cfg(windows)'.dependencies]\nwinapi = \"0.3\"\n";

    #[test]
    fn the_projects_of_a_folder_are_found_and_the_one_in_view_is_first() {
        let bench = Bench::new(&[
            ("Cargo.toml", "[workspace]\nmembers = [\"crates/*\"]\n"),
            ("crates/core/Cargo.toml", MEMBER),
            ("crates/core/src/lib.rs", ""),
            ("web/package.json", "{\"name\": \"@shop/web\"}"),
            ("web/bun.lock", ""),
            ("web/node_modules/react/package.json", "{}"),
            ("api/go.mod", "module example.com/shop/api\n"),
            ("api/web.ts", ""),
            ("broken/Cargo.toml", "[package\n"),
            (".gitignore", "generated/\n"),
            ("generated/package.json", "{}"),
        ]);
        assert_eq!(
            bench.places(None),
            [
                "api/go.mod",
                "broken/Cargo.toml",
                "web/package.json",
                "crates/core/Cargo.toml"
            ]
        );
        for (active, first) in [
            ("crates/core/src/lib.rs", "crates/core/Cargo.toml"),
            ("web/bun.lock", "web/package.json"),
            ("web/package.json", "web/package.json"),
            // None of its own language is around it.
            ("api/web.ts", "api/go.mod"),
        ] {
            let places = bench.places(Some(active));
            assert_eq!((places[0].as_str(), places.len()), (first, 4), "{active}");
        }
        let projects = bench.with(None, projects_with);
        let web = &projects[2];
        assert_eq!((web.name.as_str(), web.tool.as_str()), ("@shop/web", "bun"));
        assert_eq!(web.missing, None);
        assert_eq!(
            (projects[0].name.as_str(), projects[0].groups.len()),
            ("api", 1)
        );
        assert!(projects[0].missing.as_deref().unwrap().contains("go.dev"));
    }

    #[test]
    fn crates_are_listed_with_the_versions_in_use() {
        let bench = Bench::new(&[
            (
                "Cargo.toml",
                "[workspace]\nmembers = [\"core\"]\n[workspace.dependencies]\nrand = \"0.9\"\n",
            ),
            ("core/Cargo.toml", MEMBER),
            (
                "Cargo.lock",
                "[[package]]\nname = \"core\"\nversion = \"0.1.0\"\n\
                 dependencies = [\"rand 0.8.5\", \"rand 0.9.2\", \"serde\", \"tempfile\"]\n\
                 [[package]]\nname = \"rand\"\nversion = \"0.8.5\"\nsource = \"r\"\n\
                 [[package]]\nname = \"rand\"\nversion = \"0.9.2\"\nsource = \"r\"\n\
                 [[package]]\nname = \"serde\"\nversion = \"1.0.219\"\nsource = \"r\"\n",
            ),
        ]);
        let listed = bench.listed("core/Cargo.toml");
        let rows: Vec<_> = listed
            .iter()
            .map(|dependency| {
                (
                    dependency.name.as_str(),
                    dependency.wanted.as_str(),
                    dependency.version.as_deref(),
                    dependency.group,
                )
            })
            .collect();
        use DependencyGroup::{Dev, Normal};
        assert_eq!(
            rows,
            [
                ("old", "0.8", Some("0.8.5"), Normal),
                ("rand", "0.9", Some("0.9.2"), Normal),
                ("serde", "1", Some("1.0.219"), Normal),
                ("util", "../util", None, Normal),
                ("winapi", "0.3", None, Normal),
                ("tempfile", "3", None, Dev),
            ]
        );
        assert_eq!(listed[4].target.as_deref(), Some("cfg(windows)"));

        bench.write("core/Cargo.toml", "[package\n");
        let manifest = bench.dir.path().join("core/Cargo.toml");
        let error = bench.with(None, |env| dependencies_with(env, &manifest));
        assert!(error.unwrap_err().message.contains("mistake"));
    }

    #[test]
    fn go_modules_are_listed_and_told_from_what_they_need() {
        let listed = go_requirements(
            "module example.com/shop\n\ngo 1.26\n\nrequire github.com/a/one v1.2.0\n\
             require (\n\tgithub.com/b/two v0.3.1 // indirect\n\t// a note\n\tgithub.com/c/three v2.0.0+incompatible // why\n)\n\
             replace github.com/a/one => ../one\n",
        );
        let rows: Vec<_> = listed
            .iter()
            .map(|module| {
                (
                    module.name.as_str(),
                    module.wanted.as_str(),
                    module.indirect,
                )
            })
            .collect();
        assert_eq!(
            rows,
            [
                ("github.com/a/one", "v1.2.0", false),
                ("github.com/b/two", "v0.3.1", true),
                ("github.com/c/three", "v2.0.0+incompatible", false),
            ]
        );
        assert_eq!(
            needed_from(
                "example.com/shop github.com/a/one@v1.2.0\ngithub.com/a/one@v1.2.0 github.com/b/two@v0.3.1\n"
            ),
            HashSet::from(["github.com/b/two".to_owned()])
        );
    }

    #[test]
    fn packages_are_listed_with_the_versions_in_node_modules() {
        let bench = Bench::new(&[
            ("package.json", "{\"workspaces\": [\"web\"]}"),
            (
                "web/package.json",
                r#"{"dependencies": {"react": "^19", "../../secret": "1"}, "devDependencies": {"@types/bun": "latest"}}"#,
            ),
            (
                "node_modules/react/package.json",
                r#"{"version": "19.2.1"}"#,
            ),
            (
                "web/node_modules/@types/bun/package.json",
                r#"{"version": "1.4.0"}"#,
            ),
        ]);
        let listed = bench.listed("web/package.json");
        let versions: Vec<_> = listed
            .iter()
            .map(|package| (package.name.as_str(), package.version.as_deref()))
            .collect();
        assert_eq!(
            versions,
            [
                ("../../secret", None),
                ("react", Some("19.2.1")),
                ("@types/bun", Some("1.4.0"))
            ]
        );
    }

    #[test]
    fn crates_are_added_and_removed_with_cargo() {
        use DependencyGroup::{Build, Dev, Normal, Peer};
        let bench = Bench::new(&[("core/Cargo.toml", MEMBER)]);
        let line = |action: &DependencyAction| bench.line("core/Cargo.toml", action);
        assert_eq!(
            line(&add(&["serde@1", "rand"], Normal)).unwrap(),
            "cargo add serde@1 rand"
        );
        assert_eq!(line(&add(&["cc"], Build)).unwrap(), "cargo add --build cc");
        let features = DependencyAction::Add {
            packages: util::strs(&["tokio"]),
            group: Dev,
            features: util::strs(&["full", "tracing"]),
        };
        assert_eq!(
            line(&features).unwrap(),
            "cargo add --dev --features=full,tracing tokio"
        );
        assert_eq!(
            line(&add(&["https://example.org/a.git"], Normal)).unwrap(),
            "cargo add --git=https://example.org/a.git"
        );
        assert_eq!(
            line(&add(&["../util"], Normal)).unwrap(),
            "cargo add --path=../util"
        );
        assert!(line(&add(&["../util", "serde"], Normal)).is_err());
        assert_eq!(
            line(&remove("tempfile", Dev)).unwrap(),
            "cargo remove --dev tempfile"
        );
        let windows = DependencyAction::Remove {
            package: "winapi".into(),
            group: Normal,
            target: Some("cfg(windows)".into()),
        };
        assert_eq!(
            line(&windows).unwrap(),
            "cargo remove '--target=cfg(windows)' winapi"
        );
        assert_eq!(line(&DependencyAction::Update).unwrap(), "cargo update");
        for wrong in [
            add(&["--config=evil"], Normal),
            add(&[], Normal),
            add(&["serde"], Peer),
            remove("--all", Normal),
            DependencyAction::Tidy,
        ] {
            assert!(line(&wrong).is_err(), "{wrong:?}");
        }
        assert!(
            bench
                .line("other/Cargo.toml", &DependencyAction::Install)
                .is_err()
        );
        assert!(
            bench
                .line("core/build.rs", &DependencyAction::Install)
                .is_err()
        );
    }

    #[test]
    fn go_modules_are_added_and_removed_with_go() {
        use DependencyGroup::{Dev, Normal};
        let mut bench = Bench::new(&[("go.mod", "module shop\n")]);
        let missing = bench
            .line("go.mod", &DependencyAction::Install)
            .unwrap_err();
        assert_eq!(missing.kind, quark_protocol::ErrorKind::MissingTool);
        bench.tools = Tools::fake(FakeProbe::with(&["go"]));
        let line = |action: &DependencyAction| bench.line("go.mod", action);
        assert_eq!(
            line(&add(&["golang.org/x/text@latest"], Normal)).unwrap(),
            "go get golang.org/x/text@latest"
        );
        assert_eq!(
            line(&remove("golang.org/x/text", Normal)).unwrap(),
            "go get golang.org/x/text@none"
        );
        assert_eq!(line(&DependencyAction::Tidy).unwrap(), "go mod tidy");
        assert!(line(&add(&["golang.org/x/text"], Dev)).is_err());
        assert!(line(&add(&["-u"], Normal)).is_err());
    }

    #[test]
    fn packages_are_added_with_the_tool_the_project_uses() {
        use DependencyGroup::{Dev, Normal, Optional, Peer};
        for (lock, added, removed, updated) in [
            ("bun.lock", "bun add --dev", "bun remove", "bun update"),
            (
                "package-lock.json",
                "npm install --save-dev",
                "npm uninstall",
                "npm update",
            ),
            (
                "pnpm-lock.yaml",
                "pnpm add --save-dev",
                "pnpm remove",
                "pnpm update",
            ),
            ("yarn.lock", "yarn add --dev", "yarn remove", "yarn upgrade"),
        ] {
            let bench = Bench::new(&[("package.json", "{}"), (lock, "")]);
            let line = |action: &DependencyAction| bench.line("package.json", action);
            assert_eq!(
                line(&add(&["react@19", "@types/react"], Dev)).unwrap(),
                format!("{added} react@19 @types/react")
            );
            assert_eq!(
                line(&remove("react", Dev)).unwrap(),
                format!("{removed} react")
            );
            assert_eq!(line(&DependencyAction::Update).unwrap(), updated);
            assert!(
                line(&add(&["react"], Peer))
                    .unwrap()
                    .contains("-peer react")
            );
            assert!(line(&add(&["--global"], Normal)).is_err());
        }
        let bench = Bench::new(&[
            ("package.json", r#"{"packageManager": "yarn@4.9.1"}"#),
            ("deno/package.json", "{}"),
            ("deno/deno.json", "{}"),
        ]);
        assert_eq!(
            bench
                .line("package.json", &DependencyAction::Update)
                .unwrap(),
            "yarn up '*'"
        );
        fs::remove_file(bench.dir.path().join("package.json")).unwrap();
        assert_eq!(
            bench
                .line(
                    "deno/package.json",
                    &add(&["react", "jsr:@std/path"], Normal)
                )
                .unwrap(),
            "deno add npm:react jsr:@std/path"
        );
        assert!(
            bench
                .line("deno/package.json", &add(&["react"], Optional))
                .is_err()
        );
    }
}
