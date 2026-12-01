// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! What is installed on this machine, and what to tell the user when
//! something is not.
//!
//! Detection asks the same few questions over and over ("is Bun installed?",
//! "which Node is this?", "can this interpreter import pytest?"). They all go
//! through [`Tools`], which answers from the real system in the application
//! and from a fixed description in tests.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{Arc, OnceLock},
    time::{Duration, Instant},
};

use parking_lot::Mutex;
use quark_protocol::Error;

use crate::util;

/// A `major.minor.patch` version.
pub(crate) type Version = (u32, u32, u32);

/// The questions detection asks about the machine.
pub(crate) trait Probe: Send + Sync + 'static {
    /// Locate a program the way a child process would be started.
    fn find(&self, program: &str) -> Option<PathBuf>;
    /// The version of the installed Node.js, if any.
    fn node_version(&self) -> Option<Version>;
    /// Whether `program args…` is a Python interpreter that can import
    /// `module`.
    fn python_has_module(&self, program: &str, args: &[String], module: &str) -> bool;
    /// An environment variable of the application.
    fn env_var(&self, name: &str) -> Option<String>;
}

/// A cheaply clonable handle on a [`Probe`].
#[derive(Clone)]
pub(crate) struct Tools(Arc<dyn Probe>);

impl Tools {
    /// The real machine.
    pub(crate) fn system() -> Tools {
        static SYSTEM: OnceLock<Tools> = OnceLock::new();
        SYSTEM
            .get_or_init(|| Tools(Arc::new(SystemProbe::default())))
            .clone()
    }

    #[cfg(test)]
    pub(crate) fn fake(probe: FakeProbe) -> Tools {
        Tools(Arc::new(probe))
    }

    pub(crate) fn find(&self, program: &str) -> Option<PathBuf> {
        self.0.find(program)
    }

    pub(crate) fn has(&self, program: &str) -> bool {
        self.0.find(program).is_some()
    }

    pub(crate) fn node_version(&self) -> Option<Version> {
        self.0.node_version()
    }

    pub(crate) fn python_has_module(&self, program: &str, args: &[String], module: &str) -> bool {
        self.0.python_has_module(program, args, module)
    }

    pub(crate) fn env_var(&self, name: &str) -> Option<String> {
        self.0.env_var(name)
    }
}

/// How long the answer to "can this interpreter import that module" is
/// trusted. Short enough that `pip install pytest` is noticed without a
/// restart, long enough that detection does not start Python on every call.
const MODULE_CACHE_TTL: Duration = Duration::from_secs(30);

/// An importable module as asked about: interpreter, its arguments, name.
type ModuleQuestion = (String, Vec<String>, String);

#[derive(Default)]
struct SystemProbe {
    /// Node's version per resolved executable: it does not change while the
    /// executable stays the same.
    node: Mutex<HashMap<PathBuf, Option<Version>>>,
    modules: Mutex<HashMap<ModuleQuestion, (Instant, bool)>>,
}

impl Probe for SystemProbe {
    fn find(&self, program: &str) -> Option<PathBuf> {
        quark_proc::find(program)
    }

    fn node_version(&self) -> Option<Version> {
        let node = quark_proc::find("node")?;
        if let Some(version) = self.node.lock().get(&node) {
            return *version;
        }
        let mut command = quark_proc::command(&node);
        command.arg("--version");
        let version = util::run_capture(command, Duration::from_secs(5))
            .filter(|captured| captured.success)
            .and_then(|captured| parse_version(&captured.stdout));
        self.node.lock().insert(node, version);
        version
    }

    fn python_has_module(&self, program: &str, args: &[String], module: &str) -> bool {
        let key = (program.to_owned(), args.to_vec(), module.to_owned());
        if let Some((at, found)) = self.modules.lock().get(&key)
            && at.elapsed() < MODULE_CACHE_TTL
        {
            return *found;
        }
        let mut command = quark_proc::command(program);
        command.args(args).args([
            "-c",
            "import importlib.util, sys; sys.exit(0 if importlib.util.find_spec(sys.argv[1]) else 1)",
            module,
        ]);
        let found = util::run_capture(command, Duration::from_secs(5))
            .is_some_and(|captured| captured.success);
        self.modules.lock().insert(key, (Instant::now(), found));
        found
    }

    fn env_var(&self, name: &str) -> Option<String> {
        std::env::var(name).ok().filter(|value| !value.is_empty())
    }
}

/// Parse `v22.18.0`, `22.18.0` or `1.2` (missing parts are zero).
pub(crate) fn parse_version(text: &str) -> Option<Version> {
    let text = text.trim();
    let text = text.strip_prefix('v').unwrap_or(text);
    let mut parts = text.split(|c: char| !c.is_ascii_digit());
    let major = parts.next()?.parse().ok()?;
    let mut next = || parts.next().and_then(|p| p.parse().ok()).unwrap_or(0);
    let minor = next();
    let patch = next();
    Some((major, minor, patch))
}

/// The name a program is known by: its file name without `.exe` and friends,
/// in lower case.
fn tool_name(program: &str) -> String {
    // Split on both separators: a Windows path may be described on any host.
    let name = program
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(program)
        .to_ascii_lowercase();
    for suffix in [".exe", ".cmd", ".bat", ".ps1"] {
        if let Some(stem) = name.strip_suffix(suffix) {
            return stem.to_owned();
        }
    }
    name
}

/// What to do to get `program`, as a sentence.
pub(crate) fn install_hint(program: &str) -> String {
    let name = tool_name(program);
    let hint = match name.as_str() {
        "cargo" | "rustc" | "rustup" | "rustfmt" => "Install Rust with rustup: https://rustup.rs",
        "bun" | "bunx" => "Install Bun: https://bun.sh",
        "node" | "npm" | "npx" => "Install Node.js: https://nodejs.org",
        "deno" => "Install Deno: https://deno.com",
        "python" | "python3" | "pythonw" | "py" | "pip" | "pip3" => {
            "Install Python: https://www.python.org/downloads/"
        }
        "uv" | "uvx" => "Install uv: https://docs.astral.sh/uv/getting-started/installation/",
        "pnpm" => "Install pnpm: https://pnpm.io/installation",
        "yarn" => "Install Yarn: https://yarnpkg.com/getting-started/install",
        "pytest" => "Install pytest: python -m pip install pytest",
        "cargo-tauri" => "Install the Tauri CLI: cargo install tauri-cli",
        "poetry" => "Install Poetry: https://python-poetry.org/docs/#installation",
        "go" => "Install Go: https://go.dev/dl",
        "make" | "just" | "docker" | "git" => {
            return format!("Install `{name}` with your system's package manager.");
        }
        _ => "Install it, or check that its directory is on your PATH.",
    };
    hint.to_owned()
}

/// The error for a program that is not installed.
pub(crate) fn missing_tool(program: &str) -> Error {
    let hint = install_hint(program);
    if Path::new(program).components().count() > 1 {
        Error::missing_tool(format!(
            "`{program}` does not exist or is not executable. {hint}"
        ))
    } else {
        Error::missing_tool(format!("`{program}` was not found on your PATH. {hint}"))
    }
}

/// A machine described by a test.
#[cfg(test)]
#[derive(Default, Clone)]
pub(crate) struct FakeProbe {
    pub programs: HashMap<String, PathBuf>,
    pub node: Option<Version>,
    pub modules: Vec<String>,
    pub env: HashMap<String, String>,
}

#[cfg(test)]
impl FakeProbe {
    /// A machine with these programs installed under `/usr/bin`.
    pub(crate) fn with(programs: &[&str]) -> Self {
        let mut probe = Self::default();
        for program in programs {
            probe
                .programs
                .insert((*program).to_owned(), Path::new("/usr/bin").join(program));
        }
        probe
    }

    pub(crate) fn node(mut self, version: Version) -> Self {
        self.node = Some(version);
        self
    }

    pub(crate) fn module(mut self, module: &str) -> Self {
        self.modules.push(module.to_owned());
        self
    }

    pub(crate) fn env(mut self, name: &str, value: &str) -> Self {
        self.env.insert(name.to_owned(), value.to_owned());
        self
    }
}

#[cfg(test)]
impl Probe for FakeProbe {
    fn find(&self, program: &str) -> Option<PathBuf> {
        let path = Path::new(program);
        if path.components().count() > 1 {
            return path.exists().then(|| path.to_path_buf());
        }
        self.programs.get(program).cloned()
    }

    fn node_version(&self) -> Option<Version> {
        self.node
    }

    fn python_has_module(&self, _program: &str, _args: &[String], module: &str) -> bool {
        self.modules.iter().any(|m| m == module)
    }

    fn env_var(&self, name: &str) -> Option<String> {
        self.env.get(name).cloned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use quark_protocol::ErrorKind;

    #[test]
    fn versions_are_parsed() {
        assert_eq!(parse_version("v22.18.0\n"), Some((22, 18, 0)));
        assert_eq!(parse_version("26.13.1"), Some((26, 13, 1)));
        assert_eq!(parse_version("v20"), Some((20, 0, 0)));
        assert_eq!(parse_version("v23.0.0-nightly2024"), Some((23, 0, 0)));
        assert_eq!(parse_version("not a version"), None);
        assert_eq!(parse_version(""), None);
    }

    #[test]
    fn missing_tools_say_how_to_get_them() {
        for (program, needle) in [
            ("cargo", "rustup.rs"),
            ("bun", "bun.sh"),
            ("node", "nodejs.org"),
            ("npx", "nodejs.org"),
            ("python3", "python.org"),
            ("uv", "astral.sh"),
            ("pnpm", "pnpm.io"),
            ("yarn", "yarnpkg.com"),
            ("deno", "deno.com"),
            ("go", "go.dev"),
            ("C:\\Tools\\Bun.EXE", "bun.sh"),
            ("make", "package manager"),
            ("frobnicate", "PATH"),
        ] {
            let hint = install_hint(program);
            assert!(hint.contains(needle), "{program}: {hint}");
        }
        let error = missing_tool("cargo");
        assert_eq!(error.kind, ErrorKind::MissingTool);
        assert!(error.message.contains("`cargo`"), "{}", error.message);
        assert!(error.message.contains("rustup"), "{}", error.message);
        let error = missing_tool("./scripts/build.sh");
        assert!(
            error.message.contains("does not exist"),
            "{}",
            error.message
        );
    }

    #[test]
    fn the_system_probe_finds_what_is_installed() {
        let tools = Tools::system();
        assert!(!tools.has("quark-no-such-program"));
        if let Some(version) = tools.node_version() {
            assert!(version.0 >= 1);
            // Cached: asking again gives the same answer.
            assert_eq!(tools.node_version(), Some(version));
        }
        if let Some(python) = ["python3", "python"].into_iter().find(|p| tools.has(p)) {
            assert!(tools.python_has_module(python, &[], "json"));
            assert!(!tools.python_has_module(python, &[], "quark_no_such_module"));
        }
    }

    #[test]
    fn fake_machines_answer_from_their_description() {
        let tools = Tools::fake(
            FakeProbe::with(&["bun"])
                .node((20, 11, 0))
                .module("pytest")
                .env("VIRTUAL_ENV", "/venv"),
        );
        assert!(tools.has("bun"));
        assert!(!tools.has("node"));
        assert_eq!(tools.node_version(), Some((20, 11, 0)));
        assert!(tools.python_has_module("python3", &[], "pytest"));
        assert!(!tools.python_has_module("python3", &[], "numpy"));
        assert_eq!(tools.env_var("VIRTUAL_ENV").as_deref(), Some("/venv"));
        assert_eq!(tools.env_var("OTHER"), None);
    }
}
