// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! Where Python modules live: the project's environment and import
//! resolution.
//!
//! Imports are resolved the way a type checker does it, without running
//! Python: first-party code, then the standard library (typeshed stubs
//! bundled with Quark), then the packages installed in the project's
//! environment.

use std::{
    collections::{BTreeSet, HashMap},
    path::{Path, PathBuf},
    sync::{
        Arc, LazyLock, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use parking_lot::Mutex;

use super::model::{Module, Origin, summarise};
use crate::util::is_identifier;

/// How long a detected environment is trusted before the directories are
/// looked at again (creating `.venv` must not need a restart).
const ENV_TTL: Duration = Duration::from_secs(15);
/// How long the interpreter may take to print its search path.
const PROBE_TIMEOUT: Duration = Duration::from_secs(4);

/// The third-party side of a project's Python environment.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct PyEnv {
    /// The virtual environment in use, when one was found.
    pub prefix: Option<PathBuf>,
    /// Directories searched for installed packages, in order.
    pub site: Vec<PathBuf>,
}

/// An environment and when it was detected.
type Detected = (Instant, Arc<PyEnv>);

/// Detected environments by the directory they were looked for from.
#[derive(Debug, Default)]
pub(crate) struct EnvCache {
    entries: Mutex<HashMap<Option<PathBuf>, Detected>>,
}

impl EnvCache {
    pub fn clear(&self) {
        self.entries.lock().clear();
    }

    /// The environment for the document at `path` in the workspace at
    /// `root`: that of `interpreter` when one was chosen.
    pub fn get(
        &self,
        root: Option<&Path>,
        path: Option<&Path>,
        interpreter: Option<&Path>,
    ) -> Arc<PyEnv> {
        // A workspace can hold several projects, each with an environment:
        // what counts is where the document is.
        let from = path
            .and_then(Path::parent)
            .filter(|dir| root.is_some_and(|root| dir.starts_with(root)))
            .or(root);
        let key = from.map(Path::to_path_buf);
        if let Some((at, env)) = self.entries.lock().get(&key)
            && at.elapsed() < ENV_TTL
        {
            return env.clone();
        }
        let env = Arc::new(detect(root, from, interpreter));
        self.entries
            .lock()
            .insert(key, (Instant::now(), env.clone()));
        env
    }
}

/// Whether the machine's ambient Python may be used when the workspace has
/// no environment of its own: `$VIRTUAL_ENV`, `$CONDA_PREFIX` and, as a last
/// resort, asking the interpreter for its search path. Unit tests keep this
/// off so that they never depend on what is installed.
static AMBIENT_ENABLED: AtomicBool = AtomicBool::new(!cfg!(test));

/// The virtual environments directly in `dir`, the likeliest first.
fn environments_in(dir: &Path) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = [".venv", "venv", "env"]
        .iter()
        .map(|name| dir.join(name))
        .collect();
    // Whatever else it is called, this file is in it.
    if let Ok(entries) = std::fs::read_dir(dir) {
        let mut others: Vec<PathBuf> = entries
            .flatten()
            .take(2000)
            .map(|entry| entry.path())
            .filter(|path| !out.contains(path) && path.join("pyvenv.cfg").is_file())
            .collect();
        others.sort();
        out.extend(others);
    }
    out
}

/// Find the environment for what is in the directory `from` of the
/// workspace at `root`: that of `interpreter`, else the nearest one on the
/// way up to the root.
fn detect(root: Option<&Path>, from: Option<&Path>, interpreter: Option<&Path>) -> PyEnv {
    let mut candidates: Vec<PathBuf> = Vec::new();
    // `<prefix>/bin/python`, or `<prefix>\Scripts\python.exe`; an
    // interpreter that is not in an environment on Windows is in the prefix.
    if let Some(interpreter) = interpreter {
        let interpreter = match root {
            Some(root) if interpreter.components().count() > 1 => root.join(interpreter),
            _ => interpreter.to_path_buf(),
        };
        candidates.extend(
            interpreter
                .ancestors()
                .skip(1)
                .take(2)
                .filter(|dir| dir.is_absolute())
                .map(Path::to_path_buf),
        );
        candidates.reverse();
    }
    if let (Some(root), Some(from)) = (root, from) {
        for dir in from.ancestors().take_while(|dir| dir.starts_with(root)) {
            candidates.extend(environments_in(dir));
        }
    }
    let ambient = AMBIENT_ENABLED.load(Ordering::Relaxed);
    if ambient {
        for variable in ["VIRTUAL_ENV", "CONDA_PREFIX"] {
            if let Some(value) = std::env::var_os(variable).filter(|v| !v.is_empty()) {
                candidates.push(PathBuf::from(value));
            }
        }
    }
    for prefix in candidates {
        let site = site_packages(&prefix);
        if !site.is_empty() {
            return PyEnv {
                site: with_pth(site),
                prefix: Some(prefix),
            };
        }
    }
    PyEnv {
        prefix: None,
        site: if ambient {
            probed_sys_path().to_vec()
        } else {
            Vec::new()
        },
    }
}

/// The `site-packages` directories of the environment at `prefix`.
fn site_packages(prefix: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    // Windows layout.
    let windows = prefix.join("Lib").join("site-packages");
    if windows.is_dir() {
        out.push(windows);
    }
    // Unix layout: `lib/python3.x/site-packages`, sometimes also `lib64`.
    for lib in ["lib", "lib64"] {
        let Ok(entries) = std::fs::read_dir(prefix.join(lib)) else {
            continue;
        };
        let mut versions: Vec<PathBuf> = entries
            .flatten()
            .filter(|e| {
                e.file_name()
                    .to_str()
                    .is_some_and(|n| n.starts_with("python3") || n.starts_with("pypy3"))
            })
            .map(|e| e.path().join("site-packages"))
            .filter(|p| p.is_dir())
            .collect();
        versions.sort();
        for path in versions {
            let same = |other: &PathBuf| {
                other == &path
                    || matches!((other.canonicalize(), path.canonicalize()), (Ok(a), Ok(b)) if a == b)
            };
            if !out.iter().any(same) {
                out.push(path);
            }
        }
    }
    out
}

/// `site` followed by the directories its `.pth` files add (editable
/// installs and the like).
fn with_pth(site: Vec<PathBuf>) -> Vec<PathBuf> {
    let mut out = site.clone();
    for dir in &site {
        let Ok(entries) = std::fs::read_dir(dir) else {
            continue;
        };
        let mut files: Vec<PathBuf> = entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|e| e == "pth"))
            .collect();
        files.sort();
        for file in files {
            let Ok(text) = std::fs::read_to_string(&file) else {
                continue;
            };
            for line in text.lines().take(200) {
                let line = line.trim();
                if line.is_empty() || line.starts_with('#') || line.starts_with("import") {
                    continue;
                }
                let path = dir.join(line);
                if path.is_dir() && !out.contains(&path) {
                    out.push(path);
                }
            }
        }
    }
    out
}

/// The interpreter's own `sys.path`, asked for once per process.
fn probed_sys_path() -> &'static [PathBuf] {
    static PROBED: OnceLock<Vec<PathBuf>> = OnceLock::new();
    PROBED.get_or_init(|| {
        let programs: &[&str] = if cfg!(windows) {
            &["python", "python3"]
        } else {
            &["python3", "python"]
        };
        programs
            .iter()
            .filter(|program| quark_proc::exists(program))
            .find_map(|program| ask_sys_path(program))
            .unwrap_or_default()
    })
}

/// Run `program -c "…print(sys.path)"` with a timeout.
fn ask_sys_path(program: &str) -> Option<Vec<PathBuf>> {
    use std::{io::Read, process::Stdio};
    let mut child = quark_proc::command(program)
        .args([
            "-c",
            "import sys, json; print(json.dumps([p for p in sys.path if p]))",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let started = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if started.elapsed() < PROBE_TIMEOUT => {
                std::thread::sleep(Duration::from_millis(15));
            }
            _ => {
                // Too slow or unobservable: stop waiting for it.
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    };
    if !status.success() {
        return None;
    }
    let mut output = String::new();
    child.stdout.take()?.read_to_string(&mut output).ok()?;
    let paths: Vec<String> = serde_json::from_str(output.trim()).ok()?;
    Some(
        paths
            .into_iter()
            .map(PathBuf::from)
            .filter(|p| p.is_dir())
            .collect(),
    )
}

/// The directories first-party imports of `importer` are resolved against.
pub(crate) fn first_party_roots(importer: Option<&Path>, root: Option<&Path>) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = Vec::new();
    let mut push = |dir: PathBuf| {
        if !out.contains(&dir) {
            out.push(dir);
        }
    };
    if let Some(importer) = importer {
        // What Python puts first on `sys.path`: the directory holding the
        // script, or holding the top-level package the file belongs to.
        let mut dir = importer.parent();
        let mut steps = 0;
        while let Some(current) = dir {
            let is_package =
                current.join("__init__.py").is_file() || current.join("__init__.pyi").is_file();
            if !is_package || steps > 32 {
                break;
            }
            dir = current.parent();
            steps += 1;
        }
        if let Some(dir) = dir.filter(|d| !d.as_os_str().is_empty()) {
            push(dir.to_path_buf());
        }
    }
    if let Some(root) = root {
        push(root.to_path_buf());
        let src = root.join("src");
        if src.is_dir() {
            push(src);
        }
    }
    out
}

/// The bundled typeshed archive.
fn typeshed() -> &'static ruff_db::vendored::VendoredFileSystem {
    ty_vendored::file_system()
}

/// The source of a bundled stub.
pub(crate) fn bundled_text(path: &str) -> Option<String> {
    typeshed().read_to_string(path).ok()
}

/// Resolve `parts` inside the bundled standard library.
fn in_typeshed(parts: &[&str]) -> Option<Origin> {
    let fs = typeshed();
    let joined = format!("stdlib/{}", parts.join("/"));
    let init = format!("{joined}/__init__.pyi");
    if fs.exists(init.as_str()) {
        return Some(Origin::Bundled(init));
    }
    let file = format!("{joined}.pyi");
    fs.exists(file.as_str()).then_some(Origin::Bundled(file))
}

/// Resolve `parts` below the directory `dir`.
fn in_dir(dir: &Path, parts: &[&str]) -> Option<Origin> {
    let mut current = dir.to_path_buf();
    for (i, part) in parts.iter().enumerate() {
        if part.is_empty() {
            return None;
        }
        let package = current.join(part);
        let init = ["__init__.pyi", "__init__.py"]
            .iter()
            .map(|name| package.join(name))
            .find(|p| p.is_file());
        if i + 1 == parts.len() {
            if let Some(init) = init {
                return Some(Origin::File(init));
            }
            for extension in ["pyi", "py"] {
                let file = current.join(format!("{part}.{extension}"));
                if file.is_file() {
                    return Some(Origin::File(file));
                }
            }
            return package.is_dir().then(|| Origin::Namespace(vec![package]));
        }
        if init.is_none() && !package.is_dir() {
            return None;
        }
        current = package;
    }
    None
}

/// Resolve `parts` below `dir`, preferring a `<package>-stubs` distribution.
fn in_site(dir: &Path, parts: &[&str]) -> Option<Origin> {
    if let Some(first) = parts.first() {
        let stubs = format!("{first}-stubs");
        let mut with_stubs: Vec<&str> = parts.to_vec();
        with_stubs[0] = &stubs;
        if let Some(Origin::File(found)) = in_dir(dir, &with_stubs) {
            return Some(Origin::File(found));
        }
    }
    in_dir(dir, parts)
}

/// Resolve the absolute module `name` (`a.b.c`).
pub(crate) fn resolve_absolute(name: &str, first_party: &[PathBuf], env: &PyEnv) -> Option<Origin> {
    let parts: Vec<&str> = name.split('.').collect();
    if parts.iter().any(|p| p.is_empty()) {
        return None;
    }
    // Regular modules and packages win over namespace portions wherever
    // those are found.
    let mut namespace: Vec<PathBuf> = Vec::new();
    let mut note = |found: Option<Origin>| -> Option<Origin> {
        match found {
            Some(Origin::Namespace(dirs)) => {
                namespace.extend(dirs);
                None
            }
            other => other,
        }
    };
    for dir in first_party {
        if let Some(found) = note(in_dir(dir, &parts)) {
            return Some(found);
        }
    }
    if let Some(found) = in_typeshed(&parts) {
        return Some(found);
    }
    for dir in &env.site {
        if let Some(found) = note(in_site(dir, &parts)) {
            return Some(found);
        }
    }
    (!namespace.is_empty()).then_some(Origin::Namespace(namespace))
}

/// Resolve a relative import (`level` leading dots, then `name`, which may
/// be empty) made by the module at `importer`.
pub(crate) fn resolve_relative(importer: &Origin, level: u32, name: &str) -> Option<Origin> {
    let parts: Vec<&str> = if name.is_empty() {
        Vec::new()
    } else {
        name.split('.').collect()
    };
    let ups = level.saturating_sub(1) as usize;
    match importer {
        Origin::File(path) => {
            let mut base = path.parent()?;
            for _ in 0..ups {
                base = base.parent()?;
            }
            if parts.is_empty() {
                // `from . import x`: the package itself.
                let name = base.file_name()?.to_str()?;
                return in_dir(base.parent()?, &[name]);
            }
            in_dir(base, &parts)
        }
        Origin::Bundled(path) => {
            let mut base: Vec<&str> = path.split('/').collect();
            base.pop();
            for _ in 0..ups {
                base.pop()?;
            }
            // `base` starts with `stdlib`.
            let mut all: Vec<&str> = base.iter().skip(1).copied().collect();
            all.extend(parts);
            if all.is_empty() {
                return None;
            }
            in_typeshed(&all)
        }
        Origin::Namespace(dirs) => {
            let base = dirs.first()?;
            let mut base = base.as_path();
            for _ in 0..ups {
                base = base.parent()?;
            }
            if parts.is_empty() {
                return Some(Origin::Namespace(vec![base.to_path_buf()]));
            }
            in_dir(base, &parts)
        }
    }
}

/// The dotted module name a bundled stub path stands for.
pub(crate) fn bundled_name(path: &str) -> String {
    let trimmed = path.strip_prefix("stdlib/").unwrap_or(path);
    let trimmed = trimmed.strip_suffix(".pyi").unwrap_or(trimmed);
    let trimmed = trimmed.strip_suffix("/__init__").unwrap_or(trimmed);
    trimmed.replace('/', ".")
}

/// Summaries of bundled stubs. They never change, so they are kept for the
/// life of the process.
pub(crate) fn bundled_module(path: &str) -> Option<Arc<Module>> {
    static CACHE: LazyLock<Mutex<HashMap<String, Option<Arc<Module>>>>> =
        LazyLock::new(Mutex::default);
    if let Some(cached) = CACHE.lock().get(path) {
        return cached.clone();
    }
    let module = bundled_text(path).map(|text| {
        Arc::new(summarise(
            &text,
            &bundled_name(path),
            Origin::Bundled(path.to_string()),
        ))
    });
    CACHE.lock().insert(path.to_string(), module.clone());
    module
}

/// The names of the modules directly inside the package at `origin`.
pub(crate) fn submodules(origin: &Origin) -> Vec<String> {
    let mut names = BTreeSet::new();
    match origin {
        Origin::File(path) => {
            if origin.is_package_init()
                && let Some(dir) = path.parent()
            {
                modules_in_dir(dir, &mut names);
            }
        }
        Origin::Namespace(dirs) => {
            for dir in dirs {
                modules_in_dir(dir, &mut names);
            }
        }
        Origin::Bundled(path) => {
            if let Some(dir) = path.strip_suffix("/__init__.pyi") {
                for entry in typeshed().read_directory(dir) {
                    let Some(name) = entry.path().file_name() else {
                        continue;
                    };
                    let name = name.strip_suffix(".pyi").unwrap_or(name);
                    if name != "__init__" && is_identifier(name, false) {
                        names.insert(name.to_string());
                    }
                }
            }
        }
    }
    names.into_iter().collect()
}

/// Add the importable names found directly in `dir`.
pub(crate) fn modules_in_dir(dir: &Path, names: &mut BTreeSet<String>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten().take(5000) {
        let file_name = entry.file_name();
        let Some(name) = file_name.to_str() else {
            continue;
        };
        if name.starts_with('.') || name == "__pycache__" {
            continue;
        }
        let path = entry.path();
        if path.is_dir() {
            let name = name.strip_suffix("-stubs").unwrap_or(name);
            if is_identifier(name, false) {
                names.insert(name.to_string());
            }
            continue;
        }
        // `name.py`, `name.pyi`, and extension modules such as
        // `name.cpython-313-x86_64-linux-gnu.so` or `name.pyd`.
        let Some((stem, rest)) = name.split_once('.') else {
            continue;
        };
        let importable = matches!(rest, "py" | "pyi" | "pyd")
            || rest.ends_with(".so")
            || rest == "so"
            || rest.ends_with(".pyd");
        if importable && stem != "__init__" && stem != "__main__" && is_identifier(stem, false) {
            names.insert(stem.to_string());
        }
    }
}

/// The top-level modules of the standard library, from typeshed's `VERSIONS`.
pub(crate) fn stdlib_modules() -> &'static [String] {
    static MODULES: LazyLock<Vec<String>> = LazyLock::new(|| {
        let mut names = BTreeSet::new();
        if let Some(versions) = bundled_text("stdlib/VERSIONS") {
            for line in versions.lines() {
                let line = line.split('#').next().unwrap_or("").trim();
                let Some((module, _)) = line.split_once(':') else {
                    continue;
                };
                let module = module.trim();
                if !module.contains('.') && is_identifier(module, false) {
                    names.insert(module.to_string());
                }
            }
        }
        names.into_iter().collect()
    });
    &MODULES
}

/// The names that can follow `import ` at the top level: first-party
/// modules, the standard library and installed packages.
pub(crate) fn top_level_modules(
    first_party: &[PathBuf],
    env: &PyEnv,
) -> Vec<(String, ModuleSource)> {
    let mut out: Vec<(String, ModuleSource)> = Vec::new();
    let mut seen = BTreeSet::new();
    let mut local = BTreeSet::new();
    for dir in first_party {
        modules_in_dir(dir, &mut local);
    }
    for name in local {
        if seen.insert(name.clone()) {
            out.push((name, ModuleSource::Project));
        }
    }
    for name in stdlib_modules() {
        if seen.insert(name.clone()) {
            out.push((name.clone(), ModuleSource::Stdlib));
        }
    }
    let mut installed = BTreeSet::new();
    for dir in &env.site {
        modules_in_dir(dir, &mut installed);
    }
    for name in installed {
        if seen.insert(name.clone()) {
            out.push((name, ModuleSource::Installed));
        }
    }
    out
}

/// Where a module offered for import comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ModuleSource {
    Project,
    Stdlib,
    Installed,
}

/// A file on disk for a bundled stub, so that "go to definition" on a
/// standard-library name has something to open. The stub is written to the
/// user's cache directory the first time it is needed.
pub(crate) fn bundled_file(path: &str) -> Option<PathBuf> {
    let base = dirs::cache_dir()
        .unwrap_or_else(std::env::temp_dir)
        .join("quark")
        .join("typeshed")
        .join(ty_vendored::SOURCE_COMMIT);
    let target = path.split('/').fold(base, |dir, part| dir.join(part));
    if target.is_file() {
        return Some(target);
    }
    let text = bundled_text(path)?;
    std::fs::create_dir_all(target.parent()?).ok()?;
    std::fs::write(&target, text).ok()?;
    Some(target)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn touch(path: &Path, text: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    #[test]
    fn virtual_environments_are_detected_from_the_root() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let site = root.join(".venv/lib/python3.13/site-packages");
        touch(&site.join("requests/__init__.py"), "");
        touch(&root.join(".venv/pyvenv.cfg"), "version = 3.13.0\n");
        // An editable install adds a directory through a `.pth` file.
        let editable = root.join("vendor/lib");
        touch(&editable.join("mylib/__init__.py"), "");
        touch(
            &site.join("_editable.pth"),
            &format!("# comment\nimport sys\n{}\n", editable.display()),
        );
        let env = detect(Some(root), Some(root), None);
        assert_eq!(env.prefix.as_deref(), Some(root.join(".venv").as_path()));
        assert_eq!(env.site, [site.clone(), editable.clone()]);

        // The nearest environment is the one that counts, whatever its
        // name, and an interpreter from the settings beats them all.
        let nested = root.join("service/python-3/lib/python3.12/site-packages");
        touch(&nested.join("flask/__init__.py"), "");
        touch(&root.join("service/python-3/pyvenv.cfg"), "");
        let inside = root.join("service/app");
        let env = detect(Some(root), Some(&inside), None);
        assert_eq!(env.site, [nested]);
        let python = root.join(".venv/bin/python");
        let env = detect(Some(root), Some(&inside), Some(&python));
        assert_eq!(env.site[0], site);

        // The Windows layout is recognised too.
        let other = tempfile::tempdir().unwrap();
        let win_site = other.path().join("venv/Lib/site-packages");
        touch(&win_site.join("six.py"), "");
        let env = detect(Some(other.path()), Some(other.path()), None);
        assert_eq!(env.site, [win_site]);

        // No environment and no probing: nothing third-party.
        let bare = tempfile::tempdir().unwrap();
        let cache = EnvCache::default();
        assert_eq!(*cache.get(Some(bare.path()), None, None), PyEnv::default());
    }

    #[test]
    fn imports_resolve_like_python() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        touch(&root.join("app/__init__.py"), "");
        touch(&root.join("app/core.py"), "");
        touch(&root.join("app/core.pyi"), "");
        touch(&root.join("app/sub/__init__.py"), "");
        touch(&root.join("app/sub/leaf.py"), "");
        touch(&root.join("tools/helper.py"), "");
        touch(&root.join("script.py"), "");
        let site = root.join(".venv/lib/python3.12/site-packages");
        touch(&site.join("numpy/__init__.py"), "");
        touch(&site.join("numpy-stubs/__init__.pyi"), "");
        touch(&site.join("numpy/linalg.py"), "");
        touch(&site.join("six.py"), "");
        touch(&site.join("json/__init__.py"), "# not the real one");
        let env = detect(Some(root), Some(root), None);
        let roots = first_party_roots(Some(&root.join("app/sub/leaf.py")), Some(root));
        assert_eq!(roots, [root.to_path_buf()]);

        let file = |name: &str| match resolve_absolute(name, &roots, &env) {
            Some(Origin::File(path)) => path,
            other => panic!("{name}: {other:?}"),
        };
        assert_eq!(file("app"), root.join("app/__init__.py"));
        // A stub next to a module wins.
        assert_eq!(file("app.core"), root.join("app/core.pyi"));
        assert_eq!(file("app.sub.leaf"), root.join("app/sub/leaf.py"));
        assert_eq!(file("script"), root.join("script.py"));
        // Stub packages win; modules they lack fall back to the package.
        assert_eq!(file("numpy"), site.join("numpy-stubs/__init__.pyi"));
        assert_eq!(file("numpy.linalg"), site.join("numpy/linalg.py"));
        assert_eq!(file("six"), site.join("six.py"));
        // Namespace packages have no file.
        assert_eq!(
            resolve_absolute("tools", &roots, &env),
            Some(Origin::Namespace(vec![root.join("tools")]))
        );
        assert_eq!(file("tools.helper"), root.join("tools/helper.py"));
        // The standard library comes from the bundled stubs, before
        // site-packages.
        assert_eq!(
            resolve_absolute("json", &roots, &env),
            Some(Origin::Bundled("stdlib/json/__init__.pyi".into()))
        );
        assert_eq!(
            resolve_absolute("os.path", &roots, &env),
            Some(Origin::Bundled("stdlib/os/path.pyi".into()))
        );
        assert_eq!(resolve_absolute("nope.nothing", &roots, &env), None);
        assert_eq!(resolve_absolute("app..core", &roots, &env), None);
        assert_eq!(resolve_absolute("script.inner", &roots, &env), None);

        // Relative imports.
        let leaf = Origin::File(root.join("app/sub/leaf.py"));
        assert_eq!(
            resolve_relative(&leaf, 1, ""),
            Some(Origin::File(root.join("app/sub/__init__.py")))
        );
        assert_eq!(
            resolve_relative(&leaf, 2, "core"),
            Some(Origin::File(root.join("app/core.pyi")))
        );
        assert_eq!(
            resolve_relative(&leaf, 2, ""),
            Some(Origin::File(root.join("app/__init__.py")))
        );
        assert_eq!(resolve_relative(&leaf, 1, "missing"), None);
        let os = Origin::Bundled("stdlib/os/__init__.pyi".into());
        assert_eq!(
            resolve_relative(&os, 1, "path"),
            Some(Origin::Bundled("stdlib/os/path.pyi".into()))
        );
    }

    #[test]
    fn scripts_outside_packages_use_their_own_directory() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        touch(&root.join("scripts/run.py"), "");
        touch(&root.join("scripts/util.py"), "");
        touch(&root.join("src/pkg/__init__.py"), "");
        let roots = first_party_roots(Some(&root.join("scripts/run.py")), Some(root));
        assert_eq!(
            roots,
            [root.join("scripts"), root.to_path_buf(), root.join("src")]
        );
        let env = PyEnv::default();
        assert!(matches!(
            resolve_absolute("util", &roots, &env),
            Some(Origin::File(_))
        ));
        assert!(matches!(
            resolve_absolute("pkg", &roots, &env),
            Some(Origin::File(_))
        ));
    }

    #[test]
    fn modules_are_listed_for_import_completion() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        touch(&root.join("app/__init__.py"), "");
        touch(&root.join("app/core.py"), "");
        touch(&root.join("app/_speed.cpython-313-x86_64-linux-gnu.so"), "");
        touch(&root.join("app/sub/__init__.py"), "");
        touch(&root.join("app/__pycache__/core.cpython-313.pyc"), "");
        touch(&root.join("main.py"), "");
        touch(&root.join("README.md"), "");
        touch(&root.join("not-a-module/x.py"), "");
        let site = root.join(".venv/lib/python3.12/site-packages");
        touch(&site.join("requests/__init__.py"), "");
        touch(&site.join("requests-2.0.dist-info/METADATA"), "");
        touch(&site.join("types_stuff-stubs/__init__.pyi"), "");
        let env = detect(Some(root), Some(root), None);
        let listed = top_level_modules(&[root.to_path_buf()], &env);
        let of = |source: ModuleSource| -> Vec<&str> {
            listed
                .iter()
                .filter(|(_, s)| *s == source)
                .map(|(n, _)| n.as_str())
                .collect()
        };
        assert_eq!(of(ModuleSource::Project), ["app", "main"]);
        assert_eq!(of(ModuleSource::Installed), ["requests", "types_stuff"]);
        let stdlib = of(ModuleSource::Stdlib);
        for expected in ["os", "sys", "json", "asyncio", "typing"] {
            assert!(stdlib.contains(&expected), "{expected}");
        }
        assert!(!stdlib.contains(&"os.path"));

        assert_eq!(
            submodules(&Origin::File(root.join("app/__init__.py"))),
            ["_speed", "core", "sub"]
        );
        assert!(submodules(&Origin::File(root.join("main.py"))).is_empty());
        let os = submodules(&Origin::Bundled("stdlib/os/__init__.pyi".into()));
        assert_eq!(os, ["path"]);
    }

    #[test]
    fn bundled_stubs_are_summarised_once() {
        let builtins = bundled_module("stdlib/builtins.pyi").expect("builtins");
        assert_eq!(builtins.name, "builtins");
        assert!(
            builtins
                .get("str")
                .unwrap()
                .as_class()
                .unwrap()
                .member("upper")
                .is_some()
        );
        assert!(builtins.get("open").unwrap().as_function().is_some());
        let again = bundled_module("stdlib/builtins.pyi").unwrap();
        assert!(Arc::ptr_eq(&builtins, &again));
        assert!(bundled_module("stdlib/no_such_module.pyi").is_none());
        assert_eq!(bundled_name("stdlib/os/__init__.pyi"), "os");
        assert_eq!(bundled_name("stdlib/os/path.pyi"), "os.path");
    }
}
