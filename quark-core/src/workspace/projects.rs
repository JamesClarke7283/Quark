// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! Finding the projects inside a folder from their manifests.

use std::{
    collections::BTreeSet,
    io::Read,
    path::{Path, PathBuf},
};

use quark_protocol::fs::{JsRuntime, ProjectInfo, ProjectKind};

use crate::{
    natural,
    rules::{self, IgnoreRules},
    util::{self, path_string},
};

/// How many directory levels below the root are examined.
const MAX_DEPTH: usize = 3;

/// A bound on the work done in folders that are not projects at all (a home
/// directory, a disk root).
const MAX_DIRS: usize = 5_000;

/// Manifests are small. Anything bigger is not read.
const MAX_MANIFEST_BYTES: u64 = 4 * 1024 * 1024;

/// Directories that hold dependencies, build output or caches, never the
/// user's own projects.
const SKIPPED_DIRS: &[&str] = &[
    "node_modules",
    "target",
    ".venv",
    "venv",
    "dist",
    "build",
    rules::GIT_DIR,
    "vendor",
    "bower_components",
    "site-packages",
    "__pycache__",
    ".tox",
    ".nox",
    ".yarn",
];

/// Python manifests in order of preference: the first one present is reported
/// as the project's manifest.
const PYTHON_MANIFESTS: &[&str] = &[
    "pyproject.toml",
    "setup.py",
    "setup.cfg",
    "requirements.txt",
    "Pipfile",
];

/// File names whose appearance, change or removal can alter the result of
/// [`detect_projects`]; the workspace refreshes its cached information when
/// one of them changes.
pub(crate) const MANIFEST_NAMES: &[&str] = &[
    "Cargo.toml",
    "Cargo.lock",
    "go.mod",
    "pyproject.toml",
    "setup.py",
    "setup.cfg",
    "requirements.txt",
    "Pipfile",
    "Pipfile.lock",
    "poetry.lock",
    "uv.lock",
    "pyvenv.cfg",
    "package.json",
    "package-lock.json",
    "npm-shrinkwrap.json",
    "pnpm-lock.yaml",
    "yarn.lock",
    "bun.lock",
    "bun.lockb",
    "bunfig.toml",
    "deno.json",
    "deno.jsonc",
];

/// Find the projects in `root` and up to three directory levels below it.
///
/// Ignored directories are not entered, nor are the usual homes of
/// dependencies and build output (`node_modules`, `target`, `.venv`, `venv`,
/// `dist`, `build`, `.git`, `vendor` and a few more) or Python virtual
/// environments under any name.
///
/// * **Rust**: a `Cargo.toml` that is a workspace root, or a package that
///   does not belong to a workspace found further up in the scan.
/// * **Go**: a directory with `go.mod`, named by the last part of the path
///   its module declares.
/// * **Python**: a directory with `pyproject.toml`, `setup.py`, `setup.cfg`,
///   `requirements.txt` or `Pipfile`. Failing those, the root itself when it
///   directly contains `.py` files (the directory is then the manifest).
/// * **Node**: a directory with `package.json`, with the JavaScript runtime
///   and package manager it appears to use. Lock files and settings of an
///   enclosing package (a monorepo root) count for the packages below it.
///
/// Projects are returned in path order, outer directories first.
pub fn detect_projects(root: &Path) -> Vec<ProjectInfo> {
    let root = util::absolute(root);
    detect_with(&root, &IgnoreRules::new(&root))
}

/// [`detect_projects`] with ignore rules that are already loaded.
pub(crate) fn detect_with(root: &Path, rules: &IgnoreRules) -> Vec<ProjectInfo> {
    let mut scan = Scan {
        rules,
        projects: Vec::new(),
        cargo_workspaces: Vec::new(),
        dirs_left: MAX_DIRS,
    };
    scan.visit(root, 0, &JsContext::default());
    scan.projects
}

struct Scan<'a> {
    rules: &'a IgnoreRules,
    projects: Vec<ProjectInfo>,
    /// Cargo workspace roots found so far. The scan is depth-first, so every
    /// workspace enclosing the current directory is in here already.
    cargo_workspaces: Vec<CargoWorkspace>,
    dirs_left: usize,
}

struct CargoWorkspace {
    dir: PathBuf,
    /// Literal `members` and `exclude` paths, resolved against `dir`.
    members: Vec<PathBuf>,
    exclude: Vec<PathBuf>,
}

/// What the directories above say about the JavaScript tooling in use.
#[derive(Debug, Clone, Default)]
struct JsContext {
    runtime: Option<JsRuntime>,
    manager: Option<&'static str>,
}

impl Scan<'_> {
    fn visit(&mut self, dir: &Path, depth: usize, inherited: &JsContext) {
        if self.dirs_left == 0 {
            return;
        }
        self.dirs_left -= 1;
        let Ok(reader) = std::fs::read_dir(dir) else {
            return;
        };
        let mut files = BTreeSet::new();
        let mut subdirs = Vec::new();
        for entry in reader.flatten() {
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            let Ok(name) = entry.file_name().into_string() else {
                continue;
            };
            if file_type.is_dir() {
                subdirs.push(name);
            } else {
                // Links to files count: a manifest may well be one.
                files.insert(name);
            }
        }
        // A Python virtual environment, whatever it is called.
        if depth > 0 && files.contains("pyvenv.cfg") {
            return;
        }

        self.detect_rust(dir, &files);
        self.detect_go(dir, &files);
        self.detect_python(dir, depth, &files);
        let context = self.detect_node(dir, &files, inherited);

        if depth >= MAX_DEPTH {
            return;
        }
        subdirs.retain(|name| !SKIPPED_DIRS.contains(&name.as_str()));
        subdirs.sort_by(|a, b| natural::cmp_names(a, b));
        for name in subdirs {
            let path = dir.join(&name);
            if self.rules.is_ignored(&path, true) {
                continue;
            }
            self.visit(&path, depth + 1, &context);
        }
    }

    fn detect_rust(&mut self, dir: &Path, files: &BTreeSet<String>) {
        if !files.contains("Cargo.toml") {
            return;
        }
        let manifest_path = dir.join("Cargo.toml");
        let manifest = CargoManifest::read(&manifest_path);
        if let Some(workspace) = &manifest.workspace {
            self.cargo_workspaces.push(CargoWorkspace {
                dir: dir.to_path_buf(),
                members: workspace.members.iter().map(|m| dir.join(m)).collect(),
                exclude: workspace.exclude.iter().map(|e| dir.join(e)).collect(),
            });
        } else if self.is_workspace_member(dir) {
            return;
        }
        self.projects.push(ProjectInfo {
            kind: ProjectKind::Rust,
            name: manifest.name.unwrap_or_else(|| util::display_name(dir)),
            root: path_string(dir),
            manifest: path_string(&manifest_path),
            js_runtime: None,
            package_manager: None,
        });
    }

    /// Whether the package in `dir` belongs to a workspace found above it.
    ///
    /// Cargo looks for the closest manifest with a `[workspace]` table above
    /// a package and takes the package to be a member unless the workspace
    /// excludes it, so the same is done here.
    fn is_workspace_member(&self, dir: &Path) -> bool {
        let enclosing = self
            .cargo_workspaces
            .iter()
            .filter(|workspace| dir != workspace.dir && dir.starts_with(&workspace.dir))
            .max_by_key(|workspace| workspace.dir.components().count());
        match enclosing {
            None => false,
            Some(workspace) => {
                let listed = |paths: &[PathBuf]| paths.iter().any(|path| dir.starts_with(path));
                // An explicit member wins over an exclusion of its parent.
                listed(&workspace.members) || !listed(&workspace.exclude)
            }
        }
    }

    fn detect_go(&mut self, dir: &Path, files: &BTreeSet<String>) {
        if !files.contains("go.mod") {
            return;
        }
        let manifest_path = dir.join("go.mod");
        let name = read_manifest(&manifest_path)
            .and_then(|text| go_module_name(&text))
            .unwrap_or_else(|| util::display_name(dir));
        self.projects.push(ProjectInfo {
            kind: ProjectKind::Go,
            name,
            root: path_string(dir),
            manifest: path_string(&manifest_path),
            js_runtime: None,
            package_manager: None,
        });
    }

    fn detect_python(&mut self, dir: &Path, depth: usize, files: &BTreeSet<String>) {
        let manifest = PYTHON_MANIFESTS
            .iter()
            .find(|name| files.contains(**name))
            .map(|name| dir.join(name));
        let manifest = match manifest {
            Some(manifest) => manifest,
            // Loose scripts make the folder that was opened a Python project;
            // further down they are just files of some other project.
            None if depth == 0 && files.iter().any(|name| is_python_file(name)) => {
                dir.to_path_buf()
            }
            None => return,
        };
        let name = files
            .contains("pyproject.toml")
            .then(|| python_project_name(&dir.join("pyproject.toml")))
            .flatten()
            .unwrap_or_else(|| util::display_name(dir));
        self.projects.push(ProjectInfo {
            kind: ProjectKind::Python,
            name,
            root: path_string(dir),
            manifest: path_string(&manifest),
            js_runtime: None,
            package_manager: None,
        });
    }

    /// Report the package in `dir`, if there is one, and return what `dir`
    /// tells the packages below it about their tooling.
    fn detect_node(
        &mut self,
        dir: &Path,
        files: &BTreeSet<String>,
        inherited: &JsContext,
    ) -> JsContext {
        let has = |name: &str| files.contains(name);
        let package = has("package.json").then(|| PackageJson::read(&dir.join("package.json")));

        let bun_here = has("bun.lock")
            || has("bun.lockb")
            || has("bunfig.toml")
            || package
                .as_ref()
                .is_some_and(|p| p.manager == Some("bun") || p.has_bun_types);
        let runtime_here = if bun_here {
            Some(JsRuntime::Bun)
        } else if has("deno.json") || has("deno.jsonc") {
            Some(JsRuntime::Deno)
        } else {
            None
        };
        let manager_here = package.as_ref().and_then(|p| p.manager).or({
            if has("bun.lock") || has("bun.lockb") {
                Some("bun")
            } else if has("pnpm-lock.yaml") {
                Some("pnpm")
            } else if has("yarn.lock") {
                Some("yarn")
            } else if has("package-lock.json") || has("npm-shrinkwrap.json") {
                Some("npm")
            } else {
                None
            }
        });
        // What is found here outweighs what the directories above suggest.
        let context = JsContext {
            runtime: runtime_here.or(inherited.runtime),
            manager: manager_here.or(inherited.manager),
        };

        if let Some(package) = package {
            let runtime = context.runtime.unwrap_or(JsRuntime::Node);
            let manager = context.manager.unwrap_or(match runtime {
                JsRuntime::Bun => "bun",
                JsRuntime::Node | JsRuntime::Deno => "npm",
            });
            self.projects.push(ProjectInfo {
                kind: ProjectKind::Node,
                name: package.name.unwrap_or_else(|| util::display_name(dir)),
                root: path_string(dir),
                manifest: path_string(&dir.join("package.json")),
                js_runtime: Some(runtime),
                package_manager: Some(manager.to_owned()),
            });
        }
        context
    }
}

/// What a Go module calls itself: the last part of the path its `go.mod`
/// declares, leaving out a major version (`example.com/tool/v2` is `tool`).
fn go_module_name(text: &str) -> Option<String> {
    let path = text.lines().find_map(|line| {
        let declared = line.trim().strip_prefix("module")?;
        declared.starts_with(char::is_whitespace).then(|| {
            declared
                .split("//")
                .next()
                .unwrap_or("")
                .trim()
                .trim_matches('"')
        })
    })?;
    let is_version = |part: &str| {
        part.strip_prefix('v')
            .is_some_and(|digits| !digits.is_empty() && digits.chars().all(|c| c.is_ascii_digit()))
    };
    path.rsplit('/')
        .find(|part| !part.is_empty() && !is_version(part))
        .map(str::to_owned)
}

pub(crate) fn is_python_file(name: &str) -> bool {
    Path::new(name)
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("py"))
}

/// Read a manifest, refusing absurdly large files.
fn read_manifest(path: &Path) -> Option<String> {
    let file = std::fs::File::open(path).ok()?;
    let mut text = String::new();
    file.take(MAX_MANIFEST_BYTES + 1)
        .read_to_string(&mut text)
        .ok()?;
    (text.len() as u64 <= MAX_MANIFEST_BYTES).then_some(text)
}

fn non_empty(value: Option<&str>) -> Option<String> {
    value
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

/// The parts of a `Cargo.toml` that matter for detection.
#[derive(Debug, Default, PartialEq)]
struct CargoManifest {
    name: Option<String>,
    workspace: Option<CargoWorkspaceTable>,
}

#[derive(Debug, Default, PartialEq)]
struct CargoWorkspaceTable {
    members: Vec<String>,
    exclude: Vec<String>,
}

impl CargoManifest {
    fn read(path: &Path) -> Self {
        read_manifest(path)
            .map(|text| Self::parse(&text))
            .unwrap_or_default()
    }

    fn parse(text: &str) -> Self {
        let Ok(table) = text.parse::<toml::Table>() else {
            // A manifest that is being edited may not parse right now. Whether
            // it declares a workspace decides which packages are reported, so
            // answer that much from the text rather than flip-flopping.
            let declares_workspace = text
                .lines()
                .any(|line| line.trim_start().starts_with("[workspace"));
            return Self {
                name: None,
                workspace: declares_workspace.then(CargoWorkspaceTable::default),
            };
        };
        let strings = |value: Option<&toml::Value>| -> Vec<String> {
            value
                .and_then(toml::Value::as_array)
                .map(|items| {
                    items
                        .iter()
                        .filter_map(toml::Value::as_str)
                        .map(str::to_owned)
                        .collect()
                })
                .unwrap_or_default()
        };
        Self {
            name: non_empty(
                table
                    .get("package")
                    .and_then(|package| package.get("name"))
                    .and_then(toml::Value::as_str),
            ),
            workspace: table.get("workspace").map(|workspace| CargoWorkspaceTable {
                members: strings(workspace.get("members")),
                exclude: strings(workspace.get("exclude")),
            }),
        }
    }
}

/// `[project].name`, or Poetry's `[tool.poetry].name`.
fn python_project_name(pyproject: &Path) -> Option<String> {
    let table = read_manifest(pyproject)?.parse::<toml::Table>().ok()?;
    let standard = table
        .get("project")
        .and_then(|project| project.get("name"))
        .and_then(toml::Value::as_str);
    let poetry = table
        .get("tool")
        .and_then(|tool| tool.get("poetry"))
        .and_then(|poetry| poetry.get("name"))
        .and_then(toml::Value::as_str);
    non_empty(standard).or_else(|| non_empty(poetry))
}

/// The parts of a `package.json` that matter for detection.
#[derive(Debug, Default, PartialEq)]
struct PackageJson {
    name: Option<String>,
    /// From the `packageManager` field (`pnpm@9.1.0` → `pnpm`).
    manager: Option<&'static str>,
    /// Whether Bun's type definitions are a dependency.
    has_bun_types: bool,
}

impl PackageJson {
    fn read(path: &Path) -> Self {
        read_manifest(path)
            .map(|text| Self::parse(&text))
            .unwrap_or_default()
    }

    fn parse(text: &str) -> Self {
        let Ok(value) = serde_json::from_str::<serde_json::Value>(text) else {
            return Self::default();
        };
        let manager = value
            .get("packageManager")
            .and_then(serde_json::Value::as_str)
            .and_then(|spec| {
                let name = spec.split('@').next().unwrap_or(spec).trim();
                ["bun", "pnpm", "yarn", "npm"]
                    .into_iter()
                    .find(|known| *known == name)
            });
        let has_bun_types = [
            "dependencies",
            "devDependencies",
            "peerDependencies",
            "optionalDependencies",
        ]
        .into_iter()
        .filter_map(|section| value.get(section)?.as_object())
        .any(|deps| deps.contains_key("@types/bun") || deps.contains_key("bun-types"));
        Self {
            name: non_empty(value.get("name").and_then(serde_json::Value::as_str)),
            manager,
            has_bun_types,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn write(root: &Path, rel: &str, text: &str) {
        let path = root.join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    /// `(kind, name, root relative to the workspace, manifest file name)`.
    fn summary(
        root: &Path,
        projects: &[ProjectInfo],
    ) -> Vec<(ProjectKind, String, String, String)> {
        projects
            .iter()
            .map(|project| {
                let rel = util::rel_slash(root, Path::new(&project.root)).unwrap();
                let manifest = Path::new(&project.manifest);
                let manifest = if manifest == Path::new(&project.root) {
                    ".".to_owned()
                } else {
                    assert_eq!(manifest.parent(), Some(Path::new(&project.root)));
                    util::display_name(manifest)
                };
                (project.kind, project.name.clone(), rel, manifest)
            })
            .collect()
    }

    fn entry(
        kind: ProjectKind,
        name: &str,
        rel: &str,
        manifest: &str,
    ) -> (ProjectKind, String, String, String) {
        (kind, name.to_owned(), rel.to_owned(), manifest.to_owned())
    }

    fn root_of(dir: &tempfile::TempDir) -> PathBuf {
        // A name that is the same on every run.
        let root = dir.path().join("workspace");
        fs::create_dir(&root).unwrap();
        root
    }

    #[test]
    fn a_single_rust_package() {
        let dir = tempfile::tempdir().unwrap();
        let root = root_of(&dir);
        write(
            &root,
            "Cargo.toml",
            "[package]\nname = \"rocket\"\nversion = \"0.1.0\"\n",
        );
        write(&root, "src/main.rs", "fn main() {}");
        let projects = detect_projects(&root);
        assert_eq!(
            summary(&root, &projects),
            [entry(ProjectKind::Rust, "rocket", "", "Cargo.toml")]
        );
        assert_eq!(projects[0].js_runtime, None);
        assert_eq!(projects[0].package_manager, None);
        assert_eq!(projects[0].root, path_string(&root));
    }

    #[test]
    fn go_modules_are_named_by_their_path() {
        let dir = tempfile::tempdir().unwrap();
        let root = root_of(&dir);
        write(
            &root,
            "go.mod",
            "// The shop.\nmodule example.com/acme/shop // v1\n\ngo 1.22\n",
        );
        write(&root, "main.go", "package main\n");
        write(
            &root,
            "tools/gen/go.mod",
            "module \"example.com/acme/gen/v2\"\n",
        );
        write(&root, "scratch/go.mod", "go 1.22\n");
        // Dependencies that were copied in are not projects.
        write(&root, "vendor/dep/go.mod", "module example.com/dep\n");
        let projects = detect_projects(&root);
        assert_eq!(
            summary(&root, &projects),
            [
                entry(ProjectKind::Go, "shop", "", "go.mod"),
                entry(ProjectKind::Go, "scratch", "scratch", "go.mod"),
                entry(ProjectKind::Go, "gen", "tools/gen", "go.mod"),
            ]
        );
        assert_eq!(go_module_name("module solo\n").as_deref(), Some("solo"));
        assert_eq!(go_module_name("modules are fun\n"), None);
        assert_eq!(go_module_name("module v2\n"), None);
    }

    #[test]
    fn a_cargo_workspace_hides_its_members() {
        let dir = tempfile::tempdir().unwrap();
        let root = root_of(&dir);
        write(
            &root,
            "Cargo.toml",
            "[workspace]\nmembers = [\"crates/*\", \"tools/kept\"]\nexclude = [\"tools\", \"examples/standalone\"]\n",
        );
        write(
            &root,
            "crates/core/Cargo.toml",
            "[package]\nname = \"core\"\n",
        );
        write(
            &root,
            "crates/cli/Cargo.toml",
            "[package]\nname = \"cli\"\n",
        );
        // Excluded from the workspace: a project of its own.
        write(&root, "tools/gen/Cargo.toml", "[package]\nname = \"gen\"\n");
        write(
            &root,
            "examples/standalone/Cargo.toml",
            "[package]\nname = \"standalone\"\n",
        );
        // Listed explicitly although its parent is excluded.
        write(
            &root,
            "tools/kept/Cargo.toml",
            "[package]\nname = \"kept\"\n",
        );
        // A nested workspace is a root in its own right, and hides its own.
        write(
            &root,
            "nested/Cargo.toml",
            "[workspace]\nmembers = [\"a\"]\n[package]\nname = \"nested-root\"\n",
        );
        write(
            &root,
            "nested/a/Cargo.toml",
            "[package]\nname = \"nested-a\"\n",
        );
        // Build output is never looked into.
        write(
            &root,
            "target/package/x/Cargo.toml",
            "[package]\nname = \"x\"\n",
        );

        assert_eq!(
            summary(&root, &detect_projects(&root)),
            [
                entry(ProjectKind::Rust, "workspace", "", "Cargo.toml"),
                entry(
                    ProjectKind::Rust,
                    "standalone",
                    "examples/standalone",
                    "Cargo.toml"
                ),
                entry(ProjectKind::Rust, "nested-root", "nested", "Cargo.toml"),
                entry(ProjectKind::Rust, "gen", "tools/gen", "Cargo.toml"),
            ]
        );
    }

    #[test]
    fn a_member_opened_on_its_own_is_a_project() {
        let dir = tempfile::tempdir().unwrap();
        let outer = root_of(&dir);
        write(
            &outer,
            "Cargo.toml",
            "[workspace]\nmembers = [\"member\"]\n",
        );
        write(
            &outer,
            "member/Cargo.toml",
            "[package]\nname = \"member\"\n",
        );
        // The enclosing workspace is above the folder that was opened, so it
        // was not detected and cannot claim the package.
        let root = outer.join("member");
        assert_eq!(
            summary(&root, &detect_projects(&root)),
            [entry(ProjectKind::Rust, "member", "", "Cargo.toml")]
        );
    }

    #[test]
    fn broken_cargo_manifests_still_count() {
        let dir = tempfile::tempdir().unwrap();
        let root = root_of(&dir);
        write(&root, "Cargo.toml", "[workspace]\nmembers = [\"a\"\n");
        write(&root, "a/Cargo.toml", "[package]\nname = \"a\"\n");
        write(&root, "b/Cargo.toml", "[package\nname = ");
        assert_eq!(
            summary(&root, &detect_projects(&root)),
            [entry(ProjectKind::Rust, "workspace", "", "Cargo.toml")],
            "the half-typed root is still a workspace, and `b` still its member"
        );

        assert_eq!(
            CargoManifest::parse("[package]\nname = \"x\"\n[workspace]\n"),
            CargoManifest {
                name: Some("x".into()),
                workspace: Some(CargoWorkspaceTable::default()),
            }
        );
        assert_eq!(CargoManifest::parse(""), CargoManifest::default());
        assert_eq!(
            CargoManifest::parse("[package]\nname = 3\n"),
            CargoManifest::default()
        );
    }

    #[test]
    fn python_projects_by_manifest() {
        let dir = tempfile::tempdir().unwrap();
        let root = root_of(&dir);
        write(&root, "pyproject.toml", "[project]\nname = \"snake\"\n");
        write(&root, "requirements.txt", "requests\n");
        write(
            &root,
            "services/api/pyproject.toml",
            "[tool.poetry]\nname = \"api\"\n",
        );
        write(
            &root,
            "services/worker/setup.py",
            "from setuptools import setup\n",
        );
        write(
            &root,
            "services/worker/setup.cfg",
            "[metadata]\nname = ignored\n",
        );
        write(&root, "tools/requirements.txt", "black\n");
        write(&root, "legacy/Pipfile", "[packages]\n");
        // Only tool settings, no name.
        write(
            &root,
            "docs/pyproject.toml",
            "[tool.ruff]\nline-length = 100\n",
        );
        // Scripts below the root do not make a project …
        write(&root, "scripts/run.py", "print('hi')\n");
        // … and neither do environments, whatever they are called.
        write(&root, "env/pyvenv.cfg", "home = /usr/bin\n");
        write(&root, "env/setup.py", "");
        write(&root, ".venv/lib/site/setup.py", "");

        assert_eq!(
            summary(&root, &detect_projects(&root)),
            [
                entry(ProjectKind::Python, "snake", "", "pyproject.toml"),
                entry(ProjectKind::Python, "docs", "docs", "pyproject.toml"),
                entry(ProjectKind::Python, "legacy", "legacy", "Pipfile"),
                entry(ProjectKind::Python, "api", "services/api", "pyproject.toml"),
                entry(ProjectKind::Python, "worker", "services/worker", "setup.py"),
                entry(ProjectKind::Python, "tools", "tools", "requirements.txt"),
            ]
        );
    }

    #[test]
    fn loose_python_scripts_make_the_root_a_project() {
        let dir = tempfile::tempdir().unwrap();
        let root = root_of(&dir);
        write(&root, "main.py", "print('hi')\n");
        write(&root, "sub/other.py", "");
        let projects = detect_projects(&root);
        assert_eq!(
            summary(&root, &projects),
            [entry(ProjectKind::Python, "workspace", "", ".")]
        );
        assert_eq!(projects[0].manifest, path_string(&root));

        // With a manifest the manifest is reported instead.
        write(&root, "requirements.txt", "");
        assert_eq!(
            summary(&root, &detect_projects(&root)),
            [entry(
                ProjectKind::Python,
                "workspace",
                "",
                "requirements.txt"
            )]
        );
    }

    fn node_summary(root: &Path) -> Vec<(String, String, JsRuntime, String)> {
        detect_projects(root)
            .into_iter()
            .filter(|project| project.kind == ProjectKind::Node)
            .map(|project| {
                assert!(project.manifest.ends_with("package.json"));
                (
                    util::rel_slash(root, Path::new(&project.root)).unwrap(),
                    project.name,
                    project.js_runtime.unwrap(),
                    project.package_manager.unwrap(),
                )
            })
            .collect()
    }

    fn node(
        rel: &str,
        name: &str,
        runtime: JsRuntime,
        manager: &str,
    ) -> (String, String, JsRuntime, String) {
        (rel.to_owned(), name.to_owned(), runtime, manager.to_owned())
    }

    #[test]
    fn node_projects_and_their_tooling() {
        let dir = tempfile::tempdir().unwrap();
        let root = root_of(&dir);
        write(&root, "plain/package.json", r#"{"name": "plain"}"#);
        write(
            &root,
            "plain/node_modules/dep/package.json",
            r#"{"name": "dep"}"#,
        );
        write(&root, "npm/package.json", r#"{"name": "@scope/npm-app"}"#);
        write(&root, "npm/package-lock.json", "{}");
        write(&root, "pnpm/package.json", "{}");
        write(&root, "pnpm/pnpm-lock.yaml", "");
        write(&root, "yarn/package.json", r#"{"name": ""}"#);
        write(&root, "yarn/yarn.lock", "");
        write(&root, "bun-lock/package.json", r#"{"name": "bun-lock"}"#);
        write(&root, "bun-lock/bun.lock", "{}");
        write(&root, "bun-binary-lock/package.json", "{}");
        write(&root, "bun-binary-lock/bun.lockb", "");
        write(&root, "bun-config/package.json", "{}");
        write(&root, "bun-config/bunfig.toml", "");
        write(
            &root,
            "bun-field/package.json",
            r#"{"packageManager": "bun@1.2.0"}"#,
        );
        write(
            &root,
            "bun-types/package.json",
            r#"{"devDependencies": {"@types/bun": "latest"}}"#,
        );
        write(
            &root,
            "bun-types-old/package.json",
            r#"{"dependencies": {"bun-types": "1.0.0"}, "name": "old"}"#,
        );
        // Bun's types with pnpm's lock file: Bun runs it, pnpm installs it.
        write(
            &root,
            "bun-with-pnpm/package.json",
            r#"{"devDependencies": {"@types/bun": "latest"}}"#,
        );
        write(&root, "bun-with-pnpm/pnpm-lock.yaml", "");
        write(&root, "deno/package.json", "{}");
        write(&root, "deno/deno.json", "{}");
        write(&root, "deno-c/package.json", "{}");
        write(&root, "deno-c/deno.jsonc", "{}");
        // The field wins over a stale lock file.
        write(
            &root,
            "field-wins/package.json",
            r#"{"packageManager": "pnpm@9.1.0+sha512.abc"}"#,
        );
        write(&root, "field-wins/yarn.lock", "");
        write(&root, "broken/package.json", "{ not json");
        // Not a package at all.
        write(&root, "no-manifest/bun.lock", "{}");

        assert_eq!(
            node_summary(&root),
            [
                node("broken", "broken", JsRuntime::Node, "npm"),
                node("bun-binary-lock", "bun-binary-lock", JsRuntime::Bun, "bun"),
                node("bun-config", "bun-config", JsRuntime::Bun, "bun"),
                node("bun-field", "bun-field", JsRuntime::Bun, "bun"),
                node("bun-lock", "bun-lock", JsRuntime::Bun, "bun"),
                node("bun-types", "bun-types", JsRuntime::Bun, "bun"),
                node("bun-types-old", "old", JsRuntime::Bun, "bun"),
                node("bun-with-pnpm", "bun-with-pnpm", JsRuntime::Bun, "pnpm"),
                node("deno", "deno", JsRuntime::Deno, "npm"),
                node("deno-c", "deno-c", JsRuntime::Deno, "npm"),
                node("field-wins", "field-wins", JsRuntime::Node, "pnpm"),
                node("npm", "@scope/npm-app", JsRuntime::Node, "npm"),
                node("plain", "plain", JsRuntime::Node, "npm"),
                node("pnpm", "pnpm", JsRuntime::Node, "pnpm"),
                node("yarn", "yarn", JsRuntime::Node, "yarn"),
            ]
        );
    }

    #[test]
    fn packages_of_a_monorepo_use_the_tooling_of_its_root() {
        let dir = tempfile::tempdir().unwrap();
        let root = root_of(&dir);
        write(
            &root,
            "package.json",
            r#"{"name": "mono", "workspaces": ["packages/*"]}"#,
        );
        write(&root, "bun.lock", "{}");
        write(&root, "packages/a/package.json", r#"{"name": "a"}"#);
        // A package may still say otherwise.
        write(&root, "packages/b/package.json", r#"{"name": "b"}"#);
        write(&root, "packages/b/yarn.lock", "");
        write(&root, "packages/c/package.json", r#"{"name": "c"}"#);
        write(&root, "packages/c/deno.json", "{}");
        assert_eq!(
            node_summary(&root),
            [
                node("", "mono", JsRuntime::Bun, "bun"),
                node("packages/a", "a", JsRuntime::Bun, "bun"),
                node("packages/b", "b", JsRuntime::Bun, "yarn"),
                node("packages/c", "c", JsRuntime::Deno, "bun"),
            ]
        );
    }

    #[test]
    fn several_kinds_can_share_a_folder() {
        let dir = tempfile::tempdir().unwrap();
        let root = root_of(&dir);
        write(&root, "package.json", r#"{"name": "app"}"#);
        write(
            &root,
            "src-tauri/Cargo.toml",
            "[package]\nname = \"app-shell\"\n",
        );
        write(&root, "Cargo.toml", "[package]\nname = \"native\"\n");
        write(&root, "pyproject.toml", "[project]\nname = \"bindings\"\n");
        assert_eq!(
            summary(&root, &detect_projects(&root)),
            [
                entry(ProjectKind::Rust, "native", "", "Cargo.toml"),
                entry(ProjectKind::Python, "bindings", "", "pyproject.toml"),
                entry(ProjectKind::Node, "app", "", "package.json"),
                entry(ProjectKind::Rust, "app-shell", "src-tauri", "Cargo.toml"),
            ]
        );
    }

    #[test]
    fn only_three_levels_are_examined_and_ignored_folders_are_skipped() {
        let dir = tempfile::tempdir().unwrap();
        let root = root_of(&dir);
        write(&root, ".gitignore", "generated/\n");
        write(
            &root,
            "a/b/c/Cargo.toml",
            "[package]\nname = \"level-three\"\n",
        );
        write(
            &root,
            "a/b/c/d/Cargo.toml",
            "[package]\nname = \"level-four\"\n",
        );
        write(
            &root,
            "generated/Cargo.toml",
            "[package]\nname = \"generated\"\n",
        );
        for skipped in [
            "node_modules",
            "target",
            ".venv",
            "venv",
            "dist",
            "build",
            ".git",
            "vendor",
        ] {
            write(
                &root,
                &format!("{skipped}/pkg/package.json"),
                r#"{"name": "skipped"}"#,
            );
        }
        assert_eq!(
            summary(&root, &detect_projects(&root)),
            [entry(
                ProjectKind::Rust,
                "level-three",
                "a/b/c",
                "Cargo.toml"
            )]
        );
    }

    #[test]
    fn nothing_is_found_in_empty_or_missing_folders() {
        let dir = tempfile::tempdir().unwrap();
        assert!(detect_projects(dir.path()).is_empty());
        assert!(detect_projects(&dir.path().join("missing")).is_empty());
        let file = dir.path().join("Cargo.toml");
        fs::write(&file, "[package]\nname = \"x\"\n").unwrap();
        assert!(detect_projects(&file).is_empty());
    }

    #[test]
    fn manifest_parsers_tolerate_anything() {
        assert_eq!(PackageJson::parse("[]"), PackageJson::default());
        assert_eq!(PackageJson::parse(r#"{"name": 7}"#), PackageJson::default());
        assert_eq!(
            PackageJson::parse(r#"{"name": " spaced ", "packageManager": "yarn@4.0.0"}"#),
            PackageJson {
                name: Some("spaced".into()),
                manager: Some("yarn"),
                has_bun_types: false,
            }
        );
        assert_eq!(
            PackageJson::parse(r#"{"packageManager": "rush@5", "dependencies": []}"#),
            PackageJson::default()
        );
        assert!(is_python_file("a.py") && is_python_file("A.PY"));
        assert!(!is_python_file("a.pyc") && !is_python_file("py"));
    }

    #[test]
    fn manifest_names_cover_everything_detection_reads() {
        for name in PYTHON_MANIFESTS {
            assert!(MANIFEST_NAMES.contains(name), "{name}");
        }
        for name in [
            "Cargo.toml",
            "package.json",
            "bun.lock",
            "bun.lockb",
            "bunfig.toml",
            "deno.json",
            "deno.jsonc",
            "pnpm-lock.yaml",
            "yarn.lock",
            "package-lock.json",
            "npm-shrinkwrap.json",
            "pyvenv.cfg",
        ] {
            assert!(MANIFEST_NAMES.contains(&name), "{name}");
        }
    }
}
