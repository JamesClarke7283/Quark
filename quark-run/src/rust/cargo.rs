// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! Cargo workspaces: their packages and targets.
//!
//! The model comes from `cargo metadata --no-deps`, which knows every rule of
//! target discovery. When Cargo is not installed, or refuses the manifest,
//! the manifests are read directly with the most common rules, so that the
//! Run button still shows what the project has (and running it explains how
//! to install Rust).
//!
//! Results are cached per manifest and revalidated with a handful of `stat`
//! calls, because code lenses ask for the same workspace once per test.

use std::{
    collections::{BTreeSet, HashMap},
    path::{Path, PathBuf},
    sync::{Arc, OnceLock},
    time::{Duration, SystemTime},
};

use parking_lot::Mutex;
use serde::Deserialize;

use crate::{tools::Tools, util};

/// How long `cargo metadata` may take before the manifests are read directly.
const METADATA_TIMEOUT: Duration = Duration::from_secs(15);

/// What a target is built as.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(crate) enum TargetKind {
    Lib,
    Bin,
    Example,
    Test,
    Bench,
    /// `build.rs`.
    BuildScript,
}

impl TargetKind {
    /// The name used in test identifiers and, except for libraries, the
    /// Cargo flag that selects a target of this kind.
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            TargetKind::Lib => "lib",
            TargetKind::Bin => "bin",
            TargetKind::Example => "example",
            TargetKind::Test => "test",
            TargetKind::Bench => "bench",
            TargetKind::BuildScript => "build",
        }
    }

    pub(crate) fn parse(text: &str) -> Option<TargetKind> {
        Some(match text {
            "lib" => TargetKind::Lib,
            "bin" => TargetKind::Bin,
            "example" => TargetKind::Example,
            "test" => TargetKind::Test,
            "bench" => TargetKind::Bench,
            "build" => TargetKind::BuildScript,
            _ => return None,
        })
    }
}

/// One compilation target of a package.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CargoTarget {
    pub name: String,
    pub kind: TargetKind,
    /// The crate root.
    pub src_path: PathBuf,
    pub required_features: Vec<String>,
}

impl CargoTarget {
    /// The arguments that select this target: `--lib`, `--bin name` …
    pub(crate) fn select_args(&self) -> Vec<String> {
        select_args(self.kind, &self.name)
    }

    /// `--features a,b` when the target needs features that are off by
    /// default.
    pub(crate) fn feature_args(&self) -> Vec<String> {
        if self.required_features.is_empty() {
            Vec::new()
        } else {
            vec!["--features".to_owned(), self.required_features.join(",")]
        }
    }
}

/// The arguments that select a target of `kind` called `name`.
pub(crate) fn select_args(kind: TargetKind, name: &str) -> Vec<String> {
    match kind {
        TargetKind::Lib | TargetKind::BuildScript => vec!["--lib".to_owned()],
        other => vec![format!("--{}", other.as_str()), name.to_owned()],
    }
}

/// A workspace member.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CargoPackage {
    pub name: String,
    pub manifest: PathBuf,
    /// The directory of the manifest.
    pub dir: PathBuf,
    pub default_run: Option<String>,
    pub targets: Vec<CargoTarget>,
    /// Whether a plain `cargo build` at the workspace root includes it.
    pub default_member: bool,
}

impl CargoPackage {
    pub(crate) fn targets_of(&self, kind: TargetKind) -> impl Iterator<Item = &CargoTarget> {
        self.targets.iter().filter(move |t| t.kind == kind)
    }

    /// The binary `cargo run` starts without `--bin`: `default-run`, or the
    /// only binary.
    pub(crate) fn default_bin(&self) -> Option<&CargoTarget> {
        if let Some(name) = &self.default_run
            && let Some(target) = self.targets_of(TargetKind::Bin).find(|t| &t.name == name)
        {
            return Some(target);
        }
        let mut bins = self.targets_of(TargetKind::Bin);
        match (bins.next(), bins.next()) {
            (Some(only), None) => Some(only),
            _ => None,
        }
    }

    #[cfg(test)]
    pub(crate) fn target(&self, kind: TargetKind, name: &str) -> Option<&CargoTarget> {
        self.targets
            .iter()
            .find(|t| t.kind == kind && t.name == name)
    }
}

/// A Cargo workspace (a single package is a workspace of one).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CargoWorkspace {
    pub root: PathBuf,
    pub target_dir: PathBuf,
    /// Members, sorted by name.
    pub packages: Vec<CargoPackage>,
    /// False when Cargo could not be asked and the manifests were read
    /// directly.
    pub from_cargo: bool,
}

impl CargoWorkspace {
    #[cfg(test)]
    pub(crate) fn package_by_manifest(&self, manifest: &Path) -> Option<&CargoPackage> {
        self.packages
            .iter()
            .find(|p| p.manifest == manifest)
            .or_else(|| {
                self.packages
                    .iter()
                    .find(|p| util::same_path(&p.manifest, manifest))
            })
    }
}

/// The nearest `Cargo.toml` in `dir` or one of its ancestors.
pub(crate) fn find_manifest(dir: &Path) -> Option<PathBuf> {
    dir.ancestors()
        .map(|dir| dir.join("Cargo.toml"))
        .find(|manifest| manifest.is_file())
}

// ---------------------------------------------------------------------------
// Cache
// ---------------------------------------------------------------------------

/// The state of one path when a workspace was loaded.
type Stamp = (PathBuf, Option<(SystemTime, u64)>);

fn stamp(path: &Path) -> Stamp {
    let state = std::fs::metadata(path).ok().map(|meta| {
        (
            meta.modified().unwrap_or(SystemTime::UNIX_EPOCH),
            meta.len(),
        )
    });
    (path.to_path_buf(), state)
}

#[derive(Clone)]
struct Entry {
    workspace: Option<Arc<CargoWorkspace>>,
    /// Everything whose change may alter the answer.
    stamps: Arc<Vec<Stamp>>,
    /// Whether Cargo was installed when the entry was made.
    had_cargo: bool,
}

impl Entry {
    fn is_fresh(&self, has_cargo: bool) -> bool {
        // An answer made without Cargo is redone once Cargo appears.
        (self.had_cargo || !has_cargo)
            && self
                .stamps
                .iter()
                .all(|(path, state)| stamp(path).1 == *state)
    }
}

fn cache() -> &'static Mutex<HashMap<PathBuf, Entry>> {
    static CACHE: OnceLock<Mutex<HashMap<PathBuf, Entry>>> = OnceLock::new();
    CACHE.get_or_init(Default::default)
}

/// The workspace `manifest` (a `Cargo.toml`) belongs to.
pub(crate) fn workspace_for_manifest(
    tools: &Tools,
    manifest: &Path,
) -> Option<Arc<CargoWorkspace>> {
    let manifest = util::normalize(manifest);
    let has_cargo = tools.has("cargo");
    if let Some(entry) = cache().lock().get(&manifest).cloned()
        && entry.is_fresh(has_cargo)
    {
        return entry.workspace;
    }

    let workspace = load(tools, &manifest).map(Arc::new);
    let stamps = Arc::new(fingerprint(&manifest, workspace.as_deref()));
    let entry = Entry {
        workspace: workspace.clone(),
        stamps,
        had_cargo: has_cargo,
    };
    let mut cache = cache().lock();
    if let Some(workspace) = &workspace {
        // Every member leads to the same answer.
        cache.insert(workspace.root.join("Cargo.toml"), entry.clone());
        for package in &workspace.packages {
            cache.insert(package.manifest.clone(), entry.clone());
        }
    }
    cache.insert(manifest, entry);
    workspace
}

/// The paths whose modification invalidates a cached workspace.
fn fingerprint(manifest: &Path, workspace: Option<&CargoWorkspace>) -> Vec<Stamp> {
    let mut paths: BTreeSet<PathBuf> = BTreeSet::new();
    paths.insert(manifest.to_path_buf());
    match workspace {
        Some(workspace) => {
            paths.insert(workspace.root.join("Cargo.toml"));
            // New members matched by a glob appear as new directories.
            paths.insert(workspace.root.clone());
            for package in &workspace.packages {
                paths.insert(package.manifest.clone());
                // A member's siblings can only be new members when they are
                // inside the workspace; what happens next to the workspace
                // itself is none of its business.
                if let Some(parent) = package.dir.parent()
                    && parent.starts_with(&workspace.root)
                {
                    paths.insert(parent.to_path_buf());
                }
                // Targets are discovered from these directories: adding
                // `src/bin/tool.rs` changes the directory, not a manifest.
                for dir in ["src", "src/bin", "examples", "tests", "benches"] {
                    paths.insert(package.dir.join(dir));
                }
                paths.insert(package.dir.join("build.rs"));
            }
        }
        None => {
            // A manifest that could not be read may be fixed by editing it
            // or the workspace manifest above it.
            for dir in manifest.ancestors().skip(2).take(4) {
                paths.insert(dir.join("Cargo.toml"));
            }
        }
    }
    paths.iter().map(|path| stamp(path)).collect()
}

fn load(tools: &Tools, manifest: &Path) -> Option<CargoWorkspace> {
    if !manifest.is_file() {
        return None;
    }
    if let Some(cargo) = tools.find("cargo")
        && let Some(workspace) = load_with_cargo(&cargo, manifest)
    {
        return Some(workspace);
    }
    load_from_manifests(manifest)
}

// ---------------------------------------------------------------------------
// `cargo metadata`
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
struct Metadata {
    #[serde(default)]
    packages: Vec<MetaPackage>,
    workspace_root: PathBuf,
    #[serde(default)]
    target_directory: Option<PathBuf>,
    #[serde(default)]
    workspace_members: Vec<String>,
    /// Absent from the output of old Cargo versions.
    #[serde(default)]
    workspace_default_members: Option<Vec<String>>,
}

#[derive(Deserialize)]
struct MetaPackage {
    name: String,
    id: String,
    manifest_path: PathBuf,
    #[serde(default)]
    default_run: Option<String>,
    #[serde(default)]
    targets: Vec<MetaTarget>,
}

#[derive(Deserialize)]
struct MetaTarget {
    name: String,
    #[serde(default)]
    kind: Vec<String>,
    src_path: PathBuf,
    #[serde(default, rename = "required-features")]
    required_features: Vec<String>,
}

fn load_with_cargo(cargo: &Path, manifest: &Path) -> Option<CargoWorkspace> {
    let mut command = quark_proc::command(cargo);
    command
        .args(["metadata", "--no-deps", "--format-version", "1"])
        .arg("--manifest-path")
        .arg(manifest);
    if let Some(dir) = manifest.parent() {
        command.current_dir(dir);
    }
    let captured = util::run_capture(command, METADATA_TIMEOUT)?;
    if !captured.success {
        return None;
    }
    parse_metadata(&captured.stdout)
}

/// Build the model from the JSON `cargo metadata` prints.
pub(crate) fn parse_metadata(json: &str) -> Option<CargoWorkspace> {
    let metadata: Metadata = serde_json::from_str(json).ok()?;
    let members: BTreeSet<&str> = metadata
        .workspace_members
        .iter()
        .map(String::as_str)
        .collect();
    let default_members: Option<BTreeSet<&str>> = metadata
        .workspace_default_members
        .as_ref()
        .map(|ids| ids.iter().map(String::as_str).collect());

    let mut packages: Vec<CargoPackage> = metadata
        .packages
        .iter()
        // With `--no-deps` every package is a member; the filter guards
        // against output produced without it.
        .filter(|package| members.is_empty() || members.contains(package.id.as_str()))
        .map(|package| {
            let mut targets: Vec<CargoTarget> = package
                .targets
                .iter()
                .map(|target| CargoTarget {
                    name: target.name.clone(),
                    kind: meta_kind(&target.kind),
                    src_path: target.src_path.clone(),
                    required_features: target.required_features.clone(),
                })
                .collect();
            targets.sort_by(|a, b| (a.kind, &a.name).cmp(&(b.kind, &b.name)));
            CargoPackage {
                name: package.name.clone(),
                dir: package
                    .manifest_path
                    .parent()
                    .map(Path::to_path_buf)
                    .unwrap_or_default(),
                manifest: package.manifest_path.clone(),
                default_run: package.default_run.clone(),
                targets,
                default_member: default_members
                    .as_ref()
                    .is_none_or(|ids| ids.contains(package.id.as_str())),
            }
        })
        .collect();
    packages.sort_by(|a, b| (&a.name, &a.manifest).cmp(&(&b.name, &b.manifest)));
    Some(CargoWorkspace {
        target_dir: metadata
            .target_directory
            .unwrap_or_else(|| metadata.workspace_root.join("target")),
        root: metadata.workspace_root,
        packages,
        from_cargo: true,
    })
}

fn meta_kind(kinds: &[String]) -> TargetKind {
    let has = |kind: &str| kinds.iter().any(|k| k == kind);
    if has("bin") {
        TargetKind::Bin
    } else if has("example") {
        TargetKind::Example
    } else if has("test") {
        TargetKind::Test
    } else if has("bench") {
        TargetKind::Bench
    } else if has("custom-build") {
        TargetKind::BuildScript
    } else {
        // lib, rlib, dylib, cdylib, staticlib, proc-macro.
        TargetKind::Lib
    }
}

// ---------------------------------------------------------------------------
// Reading manifests without Cargo
// ---------------------------------------------------------------------------

fn read_manifest(path: &Path) -> Option<toml::Table> {
    let text = util::read_text(path, 4 * 1024 * 1024)?;
    toml::from_str(&text).ok()
}

/// Build the model from the manifests alone.
pub(crate) fn load_from_manifests(manifest: &Path) -> Option<CargoWorkspace> {
    let table = read_manifest(manifest)?;
    let dir = manifest.parent()?.to_path_buf();

    // The workspace root: this manifest, or the nearest one above it that
    // declares a workspace and does not exclude this package.
    let (root, root_table) = if table.contains_key("workspace") {
        (dir.clone(), table.clone())
    } else {
        dir.ancestors()
            .skip(1)
            .filter_map(|ancestor| {
                let table = read_manifest(&ancestor.join("Cargo.toml"))?;
                let workspace = table.get("workspace")?.as_table()?;
                let excluded = string_list(workspace.get("exclude"))
                    .iter()
                    .any(|pattern| dir.starts_with(ancestor.join(pattern)));
                (!excluded).then(|| (ancestor.to_path_buf(), table.clone()))
            })
            .next()
            .unwrap_or_else(|| (dir.clone(), table.clone()))
    };

    let workspace = root_table.get("workspace").and_then(|w| w.as_table());
    let mut member_dirs: Vec<PathBuf> = Vec::new();
    if root_table.contains_key("package") {
        member_dirs.push(root.clone());
    }
    if let Some(workspace) = workspace {
        let excluded: Vec<PathBuf> = string_list(workspace.get("exclude"))
            .iter()
            .map(|pattern| util::normalize(&root.join(pattern)))
            .collect();
        for pattern in string_list(workspace.get("members")) {
            for member in expand_member(&root, &pattern) {
                if !excluded.iter().any(|ex| member.starts_with(ex))
                    && !member_dirs.contains(&member)
                {
                    member_dirs.push(member);
                }
            }
        }
    }
    // A package that the workspace above does not list is its own workspace.
    let standalone = table.contains_key("package") && !member_dirs.contains(&dir);
    let (root, member_dirs, default_dirs) = if standalone {
        (dir.clone(), vec![dir.clone()], None)
    } else {
        let default_dirs: Option<Vec<PathBuf>> = workspace
            .and_then(|w| w.get("default-members"))
            .map(|value| {
                string_list(Some(value))
                    .iter()
                    .flat_map(|pattern| expand_member(&root, pattern))
                    .collect()
            })
            .or_else(|| {
                // Without `default-members` a root package is the default; a
                // virtual workspace builds everything.
                root_table
                    .contains_key("package")
                    .then(|| vec![root.clone()])
            });
        (root, member_dirs, default_dirs)
    };

    let mut packages: Vec<CargoPackage> = member_dirs
        .iter()
        .filter_map(|member| {
            let manifest = member.join("Cargo.toml");
            let table = if *member == dir {
                table.clone()
            } else {
                read_manifest(&manifest)?
            };
            let mut package = package_from_manifest(&manifest, &table)?;
            package.default_member = default_dirs
                .as_ref()
                .is_none_or(|dirs| dirs.contains(member));
            Some(package)
        })
        .collect();
    if packages.is_empty() {
        return None;
    }
    packages.sort_by(|a, b| (&a.name, &a.manifest).cmp(&(&b.name, &b.manifest)));
    Some(CargoWorkspace {
        target_dir: root.join("target"),
        root,
        packages,
        from_cargo: false,
    })
}

fn string_list(value: Option<&toml::Value>) -> Vec<String> {
    value
        .and_then(|v| v.as_array())
        .map(|items| {
            items
                .iter()
                .filter_map(|item| item.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

/// The package directories a `members` entry stands for. `*` and `?` match
/// within one path component.
fn expand_member(root: &Path, pattern: &str) -> Vec<PathBuf> {
    let mut dirs = vec![root.to_path_buf()];
    for part in pattern
        .split(['/', '\\'])
        .filter(|p| !p.is_empty() && *p != ".")
    {
        let mut next = Vec::new();
        for dir in &dirs {
            if part.contains(['*', '?']) {
                let mut matches: Vec<PathBuf> = std::fs::read_dir(dir)
                    .into_iter()
                    .flatten()
                    .flatten()
                    .filter(|entry| wildcard_match(part, &entry.file_name().to_string_lossy()))
                    .map(|entry| entry.path())
                    .filter(|path| path.is_dir())
                    .collect();
                matches.sort();
                next.extend(matches);
            } else {
                next.push(dir.join(part));
            }
        }
        dirs = next;
    }
    dirs.into_iter()
        .map(|dir| util::normalize(&dir))
        .filter(|dir| dir.join("Cargo.toml").is_file())
        .collect()
}

/// Shell-style matching of one path component: `*` is any run of
/// characters, `?` any single one.
fn wildcard_match(pattern: &str, name: &str) -> bool {
    fn matches(pattern: &[char], name: &[char]) -> bool {
        match pattern.split_first() {
            None => name.is_empty(),
            Some(('*', rest)) => (0..=name.len()).any(|skip| matches(rest, &name[skip..])),
            Some(('?', rest)) => !name.is_empty() && matches(rest, &name[1..]),
            Some((c, rest)) => name.first() == Some(c) && matches(rest, &name[1..]),
        }
    }
    let pattern: Vec<char> = pattern.chars().collect();
    let name: Vec<char> = name.chars().collect();
    matches(&pattern, &name)
}

fn package_from_manifest(manifest: &Path, table: &toml::Table) -> Option<CargoPackage> {
    let package = table.get("package")?.as_table()?;
    let name = package.get("name")?.as_str()?.to_owned();
    let dir = manifest.parent()?.to_path_buf();
    let mut targets: Vec<CargoTarget> = Vec::new();

    // The library.
    let lib = table.get("lib").and_then(|l| l.as_table());
    let lib_path = lib
        .and_then(|l| l.get("path"))
        .and_then(|p| p.as_str())
        .map(|p| dir.join(p))
        .unwrap_or_else(|| dir.join("src").join("lib.rs"));
    if lib.is_some() || lib_path.is_file() {
        targets.push(CargoTarget {
            name: lib
                .and_then(|l| l.get("name"))
                .and_then(|n| n.as_str())
                .map(str::to_owned)
                .unwrap_or_else(|| name.replace('-', "_")),
            kind: TargetKind::Lib,
            src_path: lib_path,
            required_features: Vec::new(),
        });
    }

    let auto = |key: &str| package.get(key).and_then(|v| v.as_bool()).unwrap_or(true);
    let groups = [
        (TargetKind::Bin, "bin", "src/bin", auto("autobins")),
        (
            TargetKind::Example,
            "example",
            "examples",
            auto("autoexamples"),
        ),
        (TargetKind::Test, "test", "tests", auto("autotests")),
        (TargetKind::Bench, "bench", "benches", auto("autobenches")),
    ];
    for (kind, key, auto_dir, auto_enabled) in groups {
        let mut found: Vec<CargoTarget> = Vec::new();
        if auto_enabled {
            if kind == TargetKind::Bin {
                let main = dir.join("src").join("main.rs");
                if main.is_file() {
                    found.push(CargoTarget {
                        name: name.clone(),
                        kind,
                        src_path: main,
                        required_features: Vec::new(),
                    });
                }
            }
            found.extend(discover_targets(kind, &dir.join(auto_dir)));
        }
        for entry in table
            .get(key)
            .and_then(|v| v.as_array())
            .into_iter()
            .flatten()
            .filter_map(|e| e.as_table())
        {
            let Some(target_name) = entry.get("name").and_then(|n| n.as_str()) else {
                continue;
            };
            let explicit_path = entry
                .get("path")
                .and_then(|p| p.as_str())
                .map(|p| dir.join(p));
            let required_features = string_list(entry.get("required-features"));
            match found.iter_mut().find(|t| t.name == target_name) {
                Some(existing) => {
                    if let Some(path) = explicit_path {
                        existing.src_path = path;
                    }
                    existing.required_features = required_features;
                }
                None => {
                    let src_path = explicit_path.unwrap_or_else(|| {
                        let flat = dir.join(auto_dir).join(format!("{target_name}.rs"));
                        if flat.is_file() {
                            flat
                        } else {
                            dir.join(auto_dir).join(target_name).join("main.rs")
                        }
                    });
                    found.push(CargoTarget {
                        name: target_name.to_owned(),
                        kind,
                        src_path,
                        required_features,
                    });
                }
            }
        }
        // An explicit target may claim a file that discovery also found
        // under its file name.
        let mut seen: Vec<PathBuf> = Vec::new();
        found.reverse();
        found.retain(|target| {
            let duplicate = seen.contains(&target.src_path);
            seen.push(target.src_path.clone());
            !duplicate
        });
        found.reverse();
        targets.extend(found);
    }

    let build = match package.get("build") {
        Some(toml::Value::String(path)) => Some(dir.join(path)),
        Some(toml::Value::Boolean(false)) => None,
        _ => Some(dir.join("build.rs")).filter(|path| path.is_file()),
    };
    if let Some(src_path) = build {
        targets.push(CargoTarget {
            name: "build-script-build".to_owned(),
            kind: TargetKind::BuildScript,
            src_path,
            required_features: Vec::new(),
        });
    }

    targets.sort_by(|a, b| (a.kind, &a.name).cmp(&(b.kind, &b.name)));
    Some(CargoPackage {
        name,
        manifest: manifest.to_path_buf(),
        dir,
        default_run: package
            .get("default-run")
            .and_then(|v| v.as_str())
            .map(str::to_owned),
        targets,
        default_member: true,
    })
}

/// Targets Cargo discovers in a directory: `name.rs` and `name/main.rs`.
fn discover_targets(kind: TargetKind, dir: &Path) -> Vec<CargoTarget> {
    let mut targets: Vec<CargoTarget> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| {
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.starts_with('.') {
                return None;
            }
            let (name, src_path) = if path.is_dir() {
                let main = path.join("main.rs");
                (name, main.is_file().then_some(main)?)
            } else {
                (name.strip_suffix(".rs")?.to_owned(), path)
            };
            Some(CargoTarget {
                name,
                kind,
                src_path,
                required_features: Vec::new(),
            })
        })
        .collect();
    targets.sort_by(|a, b| a.name.cmp(&b.name));
    targets
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::FakeProbe;

    fn write(root: &Path, rel: &str, text: &str) {
        let path = root.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    fn names(package: &CargoPackage, kind: TargetKind) -> Vec<String> {
        package.targets_of(kind).map(|t| t.name.clone()).collect()
    }

    fn no_cargo() -> Tools {
        Tools::fake(FakeProbe::default())
    }

    const METADATA: &str = r#"{
      "packages": [
        {
          "name": "zeta", "version": "0.1.0", "id": "path+file:///w/zeta#0.1.0",
          "manifest_path": "/w/zeta/Cargo.toml", "default_run": null,
          "targets": [
            {"kind": ["proc-macro"], "crate_types": ["proc-macro"], "name": "zeta", "src_path": "/w/zeta/src/lib.rs"}
          ]
        },
        {
          "name": "app", "version": "0.1.0", "id": "path+file:///w/app#0.1.0",
          "manifest_path": "/w/app/Cargo.toml", "default_run": "beta",
          "targets": [
            {"kind": ["test"], "name": "integration", "src_path": "/w/app/tests/integration.rs"},
            {"kind": ["bin"], "name": "beta", "src_path": "/w/app/src/bin/beta.rs"},
            {"kind": ["bin"], "name": "alpha", "src_path": "/w/app/src/main.rs", "required-features": ["cli", "tls"]},
            {"kind": ["lib", "cdylib"], "name": "app", "src_path": "/w/app/src/lib.rs"},
            {"kind": ["example"], "name": "hello", "src_path": "/w/app/examples/hello.rs"},
            {"kind": ["bench"], "name": "speed", "src_path": "/w/app/benches/speed.rs"},
            {"kind": ["custom-build"], "name": "build-script-build", "src_path": "/w/app/build.rs"}
          ]
        }
      ],
      "workspace_members": ["path+file:///w/zeta#0.1.0", "path+file:///w/app#0.1.0"],
      "workspace_default_members": ["path+file:///w/app#0.1.0"],
      "target_directory": "/w/out",
      "workspace_root": "/w",
      "version": 1
    }"#;

    #[test]
    fn metadata_becomes_packages_and_targets() {
        let workspace = parse_metadata(METADATA).unwrap();
        assert_eq!(workspace.root, PathBuf::from("/w"));
        assert_eq!(workspace.target_dir, PathBuf::from("/w/out"));
        assert!(workspace.from_cargo);
        let package_names: Vec<&str> = workspace.packages.iter().map(|p| p.name.as_str()).collect();
        assert_eq!(package_names, ["app", "zeta"]);

        let app = &workspace.packages[0];
        assert_eq!(app.dir, PathBuf::from("/w/app"));
        assert!(app.default_member);
        assert_eq!(names(app, TargetKind::Lib), ["app"]);
        assert_eq!(names(app, TargetKind::Bin), ["alpha", "beta"]);
        assert_eq!(names(app, TargetKind::Example), ["hello"]);
        assert_eq!(names(app, TargetKind::Test), ["integration"]);
        assert_eq!(names(app, TargetKind::Bench), ["speed"]);
        assert_eq!(names(app, TargetKind::BuildScript), ["build-script-build"]);
        assert_eq!(app.default_bin().unwrap().name, "beta");
        let alpha = app.target(TargetKind::Bin, "alpha").unwrap();
        assert_eq!(alpha.select_args(), ["--bin", "alpha"]);
        assert_eq!(alpha.feature_args(), ["--features", "cli,tls"]);
        assert_eq!(app.targets[0].select_args(), ["--lib"]);
        assert!(app.targets[0].feature_args().is_empty());

        let zeta = &workspace.packages[1];
        assert!(!zeta.default_member);
        assert_eq!(names(zeta, TargetKind::Lib), ["zeta"]);
        assert!(zeta.default_bin().is_none());
        assert!(
            workspace
                .package_by_manifest(Path::new("/w/zeta/Cargo.toml"))
                .is_some()
        );
        assert!(parse_metadata("{").is_none());
        assert!(parse_metadata("{}").is_none());
    }

    #[test]
    fn target_kinds_round_trip_through_their_names() {
        for kind in [
            TargetKind::Lib,
            TargetKind::Bin,
            TargetKind::Example,
            TargetKind::Test,
            TargetKind::Bench,
            TargetKind::BuildScript,
        ] {
            assert_eq!(TargetKind::parse(kind.as_str()), Some(kind));
        }
        assert_eq!(TargetKind::parse("nope"), None);
        assert_eq!(
            select_args(TargetKind::Example, "hello"),
            ["--example", "hello"]
        );
        assert_eq!(select_args(TargetKind::Test, "it"), ["--test", "it"]);
        assert_eq!(
            select_args(TargetKind::Bench, "speed"),
            ["--bench", "speed"]
        );
    }

    #[test]
    fn a_package_is_read_from_its_manifest_without_cargo() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write(
            root,
            "Cargo.toml",
            r#"
[package]
name = "my-app"
version = "0.1.0"
default-run = "my-app"

[[bin]]
name = "renamed"
path = "src/bin/tool.rs"
required-features = ["cli"]

[[example]]
name = "custom"
path = "demos/custom.rs"

[[test]]
name = "declared"
"#,
        );
        write(root, "src/lib.rs", "");
        write(root, "src/main.rs", "fn main() {}");
        write(root, "src/bin/tool.rs", "fn main() {}");
        write(root, "src/bin/other.rs", "fn main() {}");
        write(root, "src/bin/multi/main.rs", "fn main() {}");
        write(root, "src/bin/multi/helper.rs", "");
        write(root, "src/bin/notes.txt", "");
        write(root, "examples/hello.rs", "fn main() {}");
        write(root, "demos/custom.rs", "fn main() {}");
        write(root, "tests/declared/main.rs", "");
        write(root, "tests/it.rs", "");
        write(root, "tests/common/mod.rs", "");
        write(root, "benches/speed.rs", "");
        write(root, "build.rs", "fn main() {}");

        let workspace = workspace_for_manifest(&no_cargo(), &root.join("Cargo.toml")).unwrap();
        assert!(!workspace.from_cargo);
        assert_eq!(workspace.root, root);
        assert_eq!(workspace.packages.len(), 1);
        let package = &workspace.packages[0];
        assert_eq!(package.name, "my-app");
        assert_eq!(names(package, TargetKind::Lib), ["my_app"]);
        assert_eq!(
            names(package, TargetKind::Bin),
            ["multi", "my-app", "other", "renamed"]
        );
        let renamed = package.target(TargetKind::Bin, "renamed").unwrap();
        assert_eq!(renamed.src_path, root.join("src/bin/tool.rs"));
        assert_eq!(renamed.required_features, ["cli"]);
        assert_eq!(
            package.target(TargetKind::Bin, "multi").unwrap().src_path,
            root.join("src/bin/multi/main.rs")
        );
        assert_eq!(package.default_bin().unwrap().name, "my-app");
        assert_eq!(names(package, TargetKind::Example), ["custom", "hello"]);
        assert_eq!(names(package, TargetKind::Test), ["declared", "it"]);
        assert_eq!(
            package
                .target(TargetKind::Test, "declared")
                .unwrap()
                .src_path,
            root.join("tests/declared/main.rs")
        );
        assert_eq!(names(package, TargetKind::Bench), ["speed"]);
        assert_eq!(
            names(package, TargetKind::BuildScript),
            ["build-script-build"]
        );
    }

    #[test]
    fn automatic_discovery_can_be_switched_off() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write(
            root,
            "Cargo.toml",
            "[package]\nname = \"p\"\nautobins = false\nautotests = false\nbuild = false\n\n[[bin]]\nname = \"only\"\npath = \"src/main.rs\"\n",
        );
        write(root, "src/main.rs", "fn main() {}");
        write(root, "src/bin/ignored.rs", "fn main() {}");
        write(root, "tests/ignored.rs", "");
        write(root, "examples/shown.rs", "fn main() {}");
        write(root, "build.rs", "fn main() {}");
        let workspace = load_from_manifests(&root.join("Cargo.toml")).unwrap();
        let package = &workspace.packages[0];
        assert_eq!(names(package, TargetKind::Bin), ["only"]);
        assert!(names(package, TargetKind::Test).is_empty());
        assert_eq!(names(package, TargetKind::Example), ["shown"]);
        assert!(names(package, TargetKind::BuildScript).is_empty());
        assert!(names(package, TargetKind::Lib).is_empty());
    }

    #[test]
    fn workspace_members_are_expanded_from_globs() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write(
            root,
            "Cargo.toml",
            "[workspace]\nmembers = [\"crates/*\", \"tools/xtask\", \"missing\"]\nexclude = [\"crates/skipped\"]\ndefault-members = [\"crates/core\"]\n",
        );
        for (rel, name) in [
            ("crates/core", "core-lib"),
            ("crates/app", "app"),
            ("crates/skipped", "skipped"),
            ("tools/xtask", "xtask"),
        ] {
            write(
                root,
                &format!("{rel}/Cargo.toml"),
                &format!("[package]\nname = \"{name}\"\n"),
            );
            write(root, &format!("{rel}/src/lib.rs"), "");
        }
        write(root, "crates/not-a-crate/README.md", "");

        // Asked through a member: the workspace above is found.
        let workspace =
            workspace_for_manifest(&no_cargo(), &root.join("crates/app/Cargo.toml")).unwrap();
        assert_eq!(workspace.root, root);
        let members: Vec<(&str, bool)> = workspace
            .packages
            .iter()
            .map(|p| (p.name.as_str(), p.default_member))
            .collect();
        assert_eq!(
            members,
            [("app", false), ("core-lib", true), ("xtask", false)]
        );

        // The excluded package is a workspace of its own.
        let skipped = load_from_manifests(&root.join("crates/skipped/Cargo.toml")).unwrap();
        assert_eq!(skipped.root, root.join("crates/skipped"));
        assert_eq!(skipped.packages.len(), 1);
        assert_eq!(skipped.packages[0].name, "skipped");
    }

    #[test]
    fn a_root_package_is_the_default_member() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write(
            root,
            "Cargo.toml",
            "[package]\nname = \"root-pkg\"\n\n[workspace]\nmembers = [\"sub\"]\n",
        );
        write(root, "src/main.rs", "fn main() {}");
        write(root, "sub/Cargo.toml", "[package]\nname = \"sub\"\n");
        write(root, "sub/src/lib.rs", "");
        write(root, "stray/Cargo.toml", "[package]\nname = \"stray\"\n");
        write(root, "stray/src/lib.rs", "");
        let workspace = load_from_manifests(&root.join("Cargo.toml")).unwrap();
        let members: Vec<(&str, bool)> = workspace
            .packages
            .iter()
            .map(|p| (p.name.as_str(), p.default_member))
            .collect();
        assert_eq!(members, [("root-pkg", true), ("sub", false)]);

        // A package under the root that the workspace does not list stands
        // alone.
        let stray = load_from_manifests(&root.join("stray/Cargo.toml")).unwrap();
        assert_eq!(stray.root, root.join("stray"));
        assert_eq!(stray.packages.len(), 1);
    }

    #[test]
    fn unreadable_manifests_yield_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        assert!(workspace_for_manifest(&no_cargo(), &root.join("Cargo.toml")).is_none());
        write(root, "Cargo.toml", "this is not toml [");
        assert!(workspace_for_manifest(&no_cargo(), &root.join("Cargo.toml")).is_none());
        // Fixing the file is noticed.
        write(root, "Cargo.toml", "[package]\nname = \"fixed-now\"\n");
        write(root, "src/lib.rs", "");
        let workspace = workspace_for_manifest(&no_cargo(), &root.join("Cargo.toml")).unwrap();
        assert_eq!(workspace.packages[0].name, "fixed-now");
        // A virtual manifest without members has no packages.
        let empty = tempfile::tempdir().unwrap();
        write(empty.path(), "Cargo.toml", "[workspace]\nmembers = []\n");
        assert!(load_from_manifests(&empty.path().join("Cargo.toml")).is_none());
    }

    #[test]
    fn the_cache_notices_new_targets_and_manifest_edits() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let manifest = root.join("Cargo.toml");
        write(root, "Cargo.toml", "[package]\nname = \"cached\"\n");
        write(root, "src/main.rs", "fn main() {}");
        let tools = no_cargo();

        let first = workspace_for_manifest(&tools, &manifest).unwrap();
        let again = workspace_for_manifest(&tools, &manifest).unwrap();
        assert!(
            Arc::ptr_eq(&first, &again),
            "an unchanged workspace is served from the cache"
        );

        write(root, "src/bin/extra.rs", "fn main() {}");
        let with_bin = workspace_for_manifest(&tools, &manifest).unwrap();
        assert_eq!(
            names(&with_bin.packages[0], TargetKind::Bin),
            ["cached", "extra"]
        );

        write(root, "examples/demo.rs", "fn main() {}");
        let with_example = workspace_for_manifest(&tools, &manifest).unwrap();
        assert_eq!(
            names(&with_example.packages[0], TargetKind::Example),
            ["demo"]
        );

        write(root, "Cargo.toml", "[package]\nname = \"renamed-pkg\"\n");
        let renamed = workspace_for_manifest(&tools, &manifest).unwrap();
        assert_eq!(renamed.packages[0].name, "renamed-pkg");
    }

    #[test]
    fn manifests_are_found_above_a_directory() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write(root, "Cargo.toml", "[package]\nname = \"p\"\n");
        write(root, "src/deep/er/mod.rs", "");
        assert_eq!(
            find_manifest(&root.join("src/deep/er")),
            Some(root.join("Cargo.toml"))
        );
        let elsewhere = tempfile::tempdir().unwrap();
        // Nothing here (assuming no Cargo.toml in the system temp directory
        // or above it).
        if find_manifest(elsewhere.path()).is_some() {
            eprintln!("skipping: a Cargo.toml exists above the temporary directory");
        }
    }

    #[test]
    fn wildcards_match_within_a_component() {
        assert!(wildcard_match("*", "anything"));
        assert!(wildcard_match("quark-*", "quark-run"));
        assert!(!wildcard_match("quark-*", "other"));
        assert!(wildcard_match("a?c", "abc"));
        assert!(!wildcard_match("a?c", "ac"));
        assert!(wildcard_match("*-sys", "lib-sys"));
        assert!(wildcard_match("", ""));
        assert!(!wildcard_match("", "x"));
    }

    #[test]
    fn real_cargo_metadata_is_understood() {
        let tools = Tools::system();
        if !tools.has("cargo") {
            eprintln!("skipping: cargo is not installed");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write(
            root,
            "Cargo.toml",
            "[package]\nname = \"real-meta\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[workspace]\n",
        );
        write(root, "src/lib.rs", "");
        write(root, "src/main.rs", "fn main() {}");
        write(root, "examples/hello.rs", "fn main() {}");
        write(root, "tests/it.rs", "");
        let workspace = workspace_for_manifest(&tools, &root.join("Cargo.toml")).unwrap();
        assert!(workspace.from_cargo);
        assert!(util::same_path(&workspace.root, root));
        let package = &workspace.packages[0];
        assert_eq!(package.name, "real-meta");
        assert!(package.default_member);
        assert_eq!(names(package, TargetKind::Lib), ["real_meta"]);
        assert_eq!(names(package, TargetKind::Bin), ["real-meta"]);
        assert_eq!(names(package, TargetKind::Example), ["hello"]);
        assert_eq!(names(package, TargetKind::Test), ["it"]);
        // Paths are reported under the manifest path that was asked about.
        assert_eq!(package.manifest, root.join("Cargo.toml"));
        assert_eq!(
            package
                .target(TargetKind::Example, "hello")
                .unwrap()
                .src_path,
            root.join("examples/hello.rs")
        );
    }
}
