// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! Rust tasks: what Cargo can build, run and test in a workspace, which
//! target a source file belongs to, and the task behind a code lens.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{Arc, OnceLock},
    time::SystemTime,
};

use parking_lot::Mutex;
use quark_protocol::{
    debug::DebugSpec,
    lang::{RunnableKind, RunnableSite},
    task::{TaskKind, TaskSpec},
};

use super::{
    cargo::{self, CargoPackage, CargoTarget, CargoWorkspace, TargetKind},
    scan,
};
use crate::{
    Env, spec,
    util::{self, strs},
};

/// The `source` of Cargo tasks.
pub(crate) const SOURCE: &str = "cargo";

/// Directories that never hold a project of their own.
pub(crate) const SKIPPED_DIRS: &[&str] = &[
    "target",
    "node_modules",
    "dist",
    "build",
    "out",
    "venv",
    "env",
    "__pycache__",
    "site-packages",
    "vendor",
];

/// The directories directly inside `root` that may hold a project, sorted.
pub(crate) fn project_subdirs(root: &Path) -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = std::fs::read_dir(root)
        .into_iter()
        .flatten()
        .flatten()
        .take(4096)
        .filter(|entry| {
            let name = entry.file_name().to_string_lossy().into_owned();
            !name.starts_with('.') && !SKIPPED_DIRS.contains(&name.as_str())
        })
        .map(|entry| entry.path())
        .filter(|path| path.is_dir())
        .collect();
    dirs.sort();
    dirs
}

/// The Cargo workspaces of the Quark workspace, most relevant first: the one
/// the active file belongs to, the one at (or above) the root, then those
/// one directory below the root.
pub(crate) fn workspaces(env: Env<'_>) -> Vec<Arc<CargoWorkspace>> {
    let root = env.root();
    let mut manifests: Vec<PathBuf> = Vec::new();
    if let Some(file) = env.active()
        && util::is_under(file, root)
        && let Some(manifest) = file.parent().and_then(cargo::find_manifest)
    {
        manifests.push(manifest);
    }
    manifests.extend(cargo::find_manifest(root));
    manifests.extend(
        project_subdirs(root)
            .into_iter()
            .map(|dir| dir.join("Cargo.toml"))
            .filter(|manifest| manifest.is_file())
            .take(24),
    );

    let mut found: Vec<Arc<CargoWorkspace>> = Vec::new();
    for manifest in manifests {
        let known = found.iter().any(|workspace| {
            workspace.root.join("Cargo.toml") == manifest
                || workspace.packages.iter().any(|p| p.manifest == manifest)
        });
        if known {
            continue;
        }
        if let Some(workspace) = cargo::workspace_for_manifest(env.tools, &manifest)
            && !found.iter().any(|other| other.root == workspace.root)
        {
            found.push(workspace);
        }
    }
    found
}

/// The workspace a source file belongs to, when the file is inside the
/// Quark workspace. (Sources of dependencies opened from elsewhere are not
/// something to build or run in place.)
pub(crate) fn workspace_of_file(env: Env<'_>, file: &Path) -> Option<Arc<CargoWorkspace>> {
    if !util::is_under(file, env.root()) {
        return None;
    }
    let manifest = cargo::find_manifest(file.parent()?)?;
    cargo::workspace_for_manifest(env.tools, &manifest)
}

// ---------------------------------------------------------------------------
// Which target a file belongs to
// ---------------------------------------------------------------------------

/// The target a source file is compiled into.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Owner<'w> {
    pub package: &'w CargoPackage,
    pub target: &'w CargoTarget,
}

/// [`Owner`] with the file's module path inside the target.
#[derive(Debug, Clone)]
pub(crate) struct Located<'w> {
    pub owner: Owner<'w>,
    /// `["parser"]` for `src/parser/mod.rs`; empty for the crate root.
    pub module: Vec<String>,
}

/// Names of the modules a crate root declares at its top level, cached by
/// modification time: code lenses ask once per test of a file.
fn root_modules(root_file: &Path) -> Arc<Vec<String>> {
    type Key = (PathBuf, Option<(SystemTime, u64)>);
    static CACHE: OnceLock<Mutex<HashMap<Key, Arc<Vec<String>>>>> = OnceLock::new();
    let state = std::fs::metadata(root_file).ok().map(|meta| {
        (
            meta.modified().unwrap_or(SystemTime::UNIX_EPOCH),
            meta.len(),
        )
    });
    let key = (root_file.to_path_buf(), state);
    let cache = CACHE.get_or_init(Default::default);
    if let Some(modules) = cache.lock().get(&key) {
        return Arc::clone(modules);
    }
    let modules: Vec<String> = util::read_text(root_file, MAX_SOURCE_BYTES)
        .map(|text| {
            scan::scan(&text)
                .mods
                .into_iter()
                .map(|decl| decl.parents.into_iter().next().unwrap_or(decl.name))
                .collect()
        })
        .unwrap_or_default();
    let modules = Arc::new(modules);
    let mut cache = cache.lock();
    if cache.len() > 512 {
        cache.clear();
    }
    cache.insert(key, Arc::clone(&modules));
    modules
}

/// Rust sources larger than this are not scanned (generated code).
pub(crate) const MAX_SOURCE_BYTES: u64 = 2 * 1024 * 1024;

/// The module path of `file` under the directory of a crate root:
/// `a/b.rs` → `["a", "b"]`, `parser/mod.rs` → `["parser"]`.
pub(crate) fn module_from_path(rel: &Path) -> Option<Vec<String>> {
    let mut parts: Vec<String> = rel
        .components()
        .map(|c| c.as_os_str().to_str().map(str::to_owned))
        .collect::<Option<_>>()?;
    let last = parts.pop()?;
    let stem = last.strip_suffix(".rs")?;
    if stem != "mod" {
        parts.push(stem.to_owned());
    }
    Some(parts)
}

/// Find the package and target that compile `file`, and the file's module
/// path within the target.
///
/// A crate root owns itself. Any other file belongs to the nearest crate
/// root above it; when several targets share that directory (`src/lib.rs`
/// and `src/main.rs`, or the files of `tests/`), the one whose root declares
/// the file's top-level module wins.
pub(crate) fn locate<'w>(
    workspaces: &'w [Arc<CargoWorkspace>],
    file: &Path,
) -> Option<Located<'w>> {
    let packages = || workspaces.iter().flat_map(|w| w.packages.iter());

    for package in packages() {
        if let Some(target) = package
            .targets
            .iter()
            .find(|target| target.src_path == file)
            .or_else(|| {
                package
                    .targets
                    .iter()
                    .find(|target| util::same_path(&target.src_path, file))
            })
        {
            return Some(Located {
                owner: Owner { package, target },
                module: Vec::new(),
            });
        }
    }

    // The package whose directory is the nearest above the file.
    let package = packages()
        .filter(|package| util::is_under(file, &package.dir))
        .max_by_key(|package| package.dir.components().count())?;

    // Its crate roots above the file, nearest first.
    let mut candidates: Vec<(&CargoTarget, PathBuf)> = package
        .targets
        .iter()
        .filter(|target| target.kind != TargetKind::BuildScript)
        .filter_map(|target| {
            let rel = util::rel_to(file, target.src_path.parent()?)?;
            Some((target, rel))
        })
        .collect();
    let nearest = candidates
        .iter()
        .map(|(_, rel)| rel.components().count())
        .min()?;
    candidates.retain(|(_, rel)| rel.components().count() == nearest);

    let module = module_from_path(&candidates.first()?.1)?;
    let target = match (candidates.len(), module.first()) {
        (1, _) | (_, None) => candidates[0].0,
        (_, Some(top)) => candidates
            .iter()
            .map(|(target, _)| *target)
            .find(|target| root_modules(&target.src_path).iter().any(|m| m == top))
            .unwrap_or(candidates[0].0),
    };
    Some(Located {
        owner: Owner { package, target },
        module,
    })
}

// ---------------------------------------------------------------------------
// Tasks
// ---------------------------------------------------------------------------

/// `cargo` followed by `args`, as a task of the given kind.
fn cargo_task(
    env: Env<'_>,
    kind: TaskKind,
    label: String,
    args: Vec<String>,
    cwd: &Path,
) -> TaskSpec {
    spec::task(env.root(), kind, label, SOURCE, "cargo", args, cwd)
}

/// The task that runs a binary or an example, with how to debug it.
pub(crate) fn run_task(env: Env<'_>, owner: Owner<'_>, label: String) -> TaskSpec {
    let Owner { package, target } = owner;
    let mut select = vec!["-p".to_owned(), package.name.clone()];
    select.extend(target.select_args());
    select.extend(target.feature_args());

    let mut args = vec!["run".to_owned()];
    args.extend(select.iter().cloned());
    // The program runs where Cargo was started: its package, so that Run
    // and Debug see the same working directory.
    let mut task = cargo_task(env, TaskKind::Run, label, args, &package.dir);

    let mut build = vec!["build".to_owned()];
    build.extend(select);
    build.push("--message-format=json".to_owned());
    task.debug = Some(Box::new(DebugSpec {
        name: match target.kind {
            TargetKind::Example => format!("example {}", target.name),
            _ => target.name.clone(),
        },
        // Empty: the debugger picks the adapter for a native executable.
        adapter: String::new(),
        program: target.name.clone(),
        cwd: Some(util::path_str(&package.dir)),
        pre_command: Some(("cargo".to_owned(), build)),
        cargo_artifact: true,
        tests: false,
        ..DebugSpec::default()
    }));
    task
}

/// "Run name", naming the package when that is needed to tell targets apart.
fn run_label(workspace: &CargoWorkspace, package: &CargoPackage, target: &CargoTarget) -> String {
    let what = match target.kind {
        TargetKind::Example => format!("example {}", target.name),
        _ => target.name.clone(),
    };
    if workspace.packages.len() > 1 && target.name != package.name {
        format!("Run {what} ({})", package.name)
    } else {
        format!("Run {what}")
    }
}

/// `cargo test` (or `cargo bench`) for one integration-test or benchmark
/// target.
fn target_test_task(env: Env<'_>, workspace: &CargoWorkspace, owner: Owner<'_>) -> TaskSpec {
    let Owner { package, target } = owner;
    let (verb, label) = match target.kind {
        TargetKind::Bench => ("bench", format!("Bench {}", target.name)),
        _ => ("test", format!("Test {}", target.name)),
    };
    let mut args = vec![verb.to_owned(), "-p".to_owned(), package.name.clone()];
    args.extend(target.select_args());
    args.extend(target.feature_args());
    cargo_task(env, TaskKind::Test, label, args, &workspace.root)
}

fn is_tauri_app(package: &CargoPackage) -> bool {
    ["tauri.conf.json", "tauri.conf.json5", "Tauri.toml"]
        .iter()
        .any(|name| package.dir.join(name).is_file())
}

/// What one Cargo workspace offers.
#[derive(Debug, Default)]
pub(crate) struct WorkspaceTasks {
    /// Tasks for the target or package the active file belongs to.
    pub active_run: Vec<TaskSpec>,
    pub active_test: Vec<TaskSpec>,
    pub build: Vec<TaskSpec>,
    pub run: Vec<TaskSpec>,
    pub test: Vec<TaskSpec>,
}

/// The tasks of `workspace`. `active` is the target the focused file
/// belongs to, when it is in this workspace.
pub(crate) fn workspace_tasks(
    env: Env<'_>,
    workspace: &CargoWorkspace,
    active: Option<Owner<'_>>,
) -> WorkspaceTasks {
    let root = env.root();
    let suffix = spec::scope_suffix(&workspace.root, root);
    let multi = workspace.packages.len() > 1;
    let is_active = |package: &CargoPackage| {
        active.is_some_and(|owner| owner.package.manifest == package.manifest)
    };
    let mut tasks = WorkspaceTasks::default();

    if let Some(owner) = active {
        match owner.target.kind {
            TargetKind::Bin | TargetKind::Example => tasks.active_run.push(run_task(
                env,
                owner,
                run_label(workspace, owner.package, owner.target),
            )),
            TargetKind::Test | TargetKind::Bench => {
                tasks
                    .active_test
                    .push(target_test_task(env, workspace, owner));
            }
            TargetKind::Lib | TargetKind::BuildScript => {}
        }
    }

    // The active file's package, then what a plain `cargo build` covers,
    // then the rest, each group by name.
    let mut packages: Vec<&CargoPackage> = workspace.packages.iter().collect();
    packages.sort_by_key(|package| (!is_active(package), !package.default_member));

    let tauri_apps = packages.iter().filter(|p| is_tauri_app(p)).count();
    let has_tauri_cli = tauri_apps > 0 && env.tools.has("cargo-tauri");
    for package in &packages {
        if has_tauri_cli && is_tauri_app(package) {
            let label = if tauri_apps > 1 {
                format!("Run Tauri app ({})", package.name)
            } else {
                "Run Tauri app".to_owned()
            };
            tasks.run.push(cargo_task(
                env,
                TaskKind::Run,
                label,
                strs(&["tauri", "dev"]),
                &package.dir,
            ));
        }
        let default_bin = package.default_bin().map(|target| target.name.as_str());
        let mut bins: Vec<&CargoTarget> = package.targets_of(TargetKind::Bin).collect();
        bins.sort_by_key(|target| Some(target.name.as_str()) != default_bin);
        for target in bins
            .into_iter()
            .chain(package.targets_of(TargetKind::Example))
        {
            tasks.run.push(run_task(
                env,
                Owner { package, target },
                run_label(workspace, package, target),
            ));
        }
    }

    tasks.build = vec![
        cargo_task(
            env,
            TaskKind::Build,
            format!("Build{suffix}"),
            strs(&["build"]),
            &workspace.root,
        ),
        cargo_task(
            env,
            TaskKind::Build,
            format!("Build release{suffix}"),
            strs(&["build", "--release"]),
            &workspace.root,
        ),
        cargo_task(
            env,
            TaskKind::Build,
            format!("Check{suffix}"),
            strs(&["check"]),
            &workspace.root,
        ),
    ];
    if multi && let Some(owner) = active {
        tasks.build.push(cargo_task(
            env,
            TaskKind::Build,
            format!("Build {}", owner.package.name),
            vec![
                "build".to_owned(),
                "-p".to_owned(),
                owner.package.name.clone(),
            ],
            &workspace.root,
        ));
    }

    let package_test = |package: &CargoPackage| {
        cargo_task(
            env,
            TaskKind::Test,
            format!("Test {}", package.name),
            vec!["test".to_owned(), "-p".to_owned(), package.name.clone()],
            &workspace.root,
        )
    };
    match packages.as_slice() {
        [only] => tasks.test.push(cargo_task(
            env,
            TaskKind::Test,
            format!("Test {}", only.name),
            strs(&["test"]),
            &workspace.root,
        )),
        many => {
            if let Some(owner) = active {
                tasks.active_test.push(package_test(owner.package));
            }
            tasks.test.push(cargo_task(
                env,
                TaskKind::Test,
                format!("Test workspace{suffix}"),
                strs(&["test"]),
                &workspace.root,
            ));
            tasks.test.extend(
                many.iter()
                    .filter(|p| !is_active(p))
                    .map(|p| package_test(p)),
            );
        }
    }
    tasks
}

// ---------------------------------------------------------------------------
// Code lenses
// ---------------------------------------------------------------------------

/// The path of a test inside its crate, given the module path of its file.
///
/// Sites found by [`scan`] are relative to the file. Sites that already
/// start with the file's module path are either relative to the crate (as
/// rust-analyzer reports them) or belong to a file that repeats its own
/// module names inline; the file itself tells the two apart.
fn crate_path(module: &[String], site: &RunnableSite, file: &Path) -> Vec<String> {
    let path = if site.test_path.is_empty() {
        vec![site.label.clone()]
    } else {
        site.test_path.clone()
    };
    if !module.is_empty() && path.len() > module.len() && path.starts_with(module) {
        let relative_to_file = util::read_text(file, MAX_SOURCE_BYTES).is_some_and(|text| {
            scan::scan(&text)
                .items
                .iter()
                .any(|item| item.site.test_path == path)
        });
        if !relative_to_file {
            return path;
        }
    }
    module.iter().cloned().chain(path).collect()
}

/// The libtest filter for a test path: the exact name of a test, or a
/// prefix ending in `::` for everything inside a suite.
pub(crate) fn test_filter(path: &[String], is_suite: bool) -> String {
    let mut filter = path.join("::");
    if is_suite {
        filter.push_str("::");
    }
    filter
}

/// A code lens of a Rust file as a task.
pub(crate) fn task_for_site(env: Env<'_>, file: &Path, site: &RunnableSite) -> Option<TaskSpec> {
    let workspace = workspace_of_file(env, file)?;
    let workspaces = [workspace];
    let located = locate(&workspaces, file)?;
    let Owner { package, target } = located.owner;
    let verb = match site.kind {
        RunnableKind::Run => {
            // `fn main` is an entry point only in the root of a binary or
            // an example.
            let runnable = located.module.is_empty()
                && matches!(target.kind, TargetKind::Bin | TargetKind::Example);
            return runnable.then(|| {
                run_task(
                    env,
                    located.owner,
                    run_label(&workspaces[0], package, target),
                )
            });
        }
        RunnableKind::Test => "test",
        RunnableKind::Bench => "bench",
        RunnableKind::Doc => return None,
    };
    if target.kind == TargetKind::BuildScript {
        return None;
    }

    let path = crate_path(&located.module, site, file);
    let filter = test_filter(&path, site.is_suite);
    let mut select = vec!["-p".to_owned(), package.name.clone()];
    select.extend(target.select_args());
    select.extend(target.feature_args());

    let mut harness_args = vec![filter];
    if !site.is_suite {
        harness_args.push("--exact".to_owned());
    }
    if site.kind == RunnableKind::Test {
        harness_args.push("--nocapture".to_owned());
    }

    let mut args = vec![verb.to_owned()];
    args.extend(select.iter().cloned());
    args.push("--".to_owned());
    args.extend(harness_args.iter().cloned());

    let label = format!(
        "{} {}",
        if site.kind == RunnableKind::Bench {
            "Bench"
        } else {
            "Test"
        },
        path.join("::")
    );
    let mut task = cargo_task(env, TaskKind::Test, label.clone(), args, &package.dir);
    if site.kind == RunnableKind::Test {
        let mut build = strs(&["test", "--no-run"]);
        build.extend(select);
        build.push("--message-format=json".to_owned());
        task.debug = Some(Box::new(DebugSpec {
            name: label,
            adapter: String::new(),
            program: target.name.clone(),
            args: harness_args,
            cwd: Some(util::path_str(&package.dir)),
            pre_command: Some(("cargo".to_owned(), build)),
            cargo_artifact: true,
            tests: false,
            ..DebugSpec::default()
        }));
    }
    Some(task)
}
