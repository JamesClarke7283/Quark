// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! Which language server serves which language, where to find it and how
//! to configure it.
//!
//! Quark has four *slots* for external servers: rust-analyzer, one Python
//! server, one JavaScript/TypeScript server and gopls for Go. A slot keeps
//! its identifier whatever program ends up filling it, so the interface can
//! track it across settings changes.

use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

use quark_protocol::{Language, settings::LangSettings};
use serde_json::{Map, Value, json};

use crate::platform::Platform;

/// A place for one external language server.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum Slot {
    Rust,
    Python,
    TypeScript,
    Go,
}

impl Slot {
    /// How many slots there are.
    pub(crate) const COUNT: usize = 4;

    pub(crate) const ALL: [Slot; Slot::COUNT] =
        [Slot::Rust, Slot::Python, Slot::TypeScript, Slot::Go];

    /// The slot's stable identifier: the `id` of its status row and the
    /// `producer` of its diagnostics.
    pub(crate) fn id(self) -> &'static str {
        match self {
            Slot::Rust => "rust-analyzer",
            Slot::Python => "python-lsp",
            Slot::TypeScript => "typescript-lsp",
            Slot::Go => "gopls",
        }
    }

    pub(crate) fn from_id(id: &str) -> Option<Slot> {
        Slot::ALL.into_iter().find(|slot| slot.id() == id)
    }

    pub(crate) fn index(self) -> usize {
        match self {
            Slot::Rust => 0,
            Slot::Python => 1,
            Slot::TypeScript => 2,
            Slot::Go => 3,
        }
    }

    /// The languages whose documents the slot's server is told about.
    pub(crate) fn languages(self) -> &'static [Language] {
        match self {
            Slot::Rust => &[Language::Rust],
            Slot::Python => &[Language::Python],
            Slot::TypeScript => &[
                Language::JavaScript,
                Language::TypeScript,
                Language::Jsx,
                Language::Tsx,
            ],
            Slot::Go => &[Language::Go],
        }
    }

    /// The slot that serves `language`, if any.
    pub(crate) fn for_language(language: Language) -> Option<Slot> {
        Slot::ALL
            .into_iter()
            .find(|slot| slot.languages().contains(&language))
    }

    /// What the slot is called while no particular server fills it.
    pub(crate) fn description(self) -> &'static str {
        match self {
            Slot::Rust => "rust-analyzer",
            Slot::Python => "Python language server",
            Slot::TypeScript => "TypeScript language server",
            Slot::Go => "gopls",
        }
    }
}

/// The servers Quark knows how to start and configure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ServerKind {
    RustAnalyzer,
    Ty,
    BasedPyright,
    Pyright,
    Pylsp,
    TypeScriptLanguageServer,
    Vtsls,
    Tsgo,
    Gopls,
    /// A command from the settings that Quark does not recognise.
    Other,
}

impl ServerKind {
    /// Recognise a server by the name of its executable.
    fn of_program(program: &Path) -> ServerKind {
        let stem = program
            .file_stem()
            .map(|stem| stem.to_string_lossy().to_ascii_lowercase())
            .unwrap_or_default();
        match stem.as_str() {
            "rust-analyzer" => ServerKind::RustAnalyzer,
            "ty" => ServerKind::Ty,
            "basedpyright-langserver" | "basedpyright" => ServerKind::BasedPyright,
            "pyright-langserver" | "pyright" => ServerKind::Pyright,
            "pylsp" => ServerKind::Pylsp,
            "typescript-language-server" => ServerKind::TypeScriptLanguageServer,
            "vtsls" => ServerKind::Vtsls,
            "tsgo" => ServerKind::Tsgo,
            "gopls" => ServerKind::Gopls,
            _ => ServerKind::Other,
        }
    }

    /// The arguments that make the server speak LSP on its standard streams.
    fn default_args(self) -> &'static [&'static str] {
        match self {
            ServerKind::Ty => &["server"],
            ServerKind::BasedPyright
            | ServerKind::Pyright
            | ServerKind::TypeScriptLanguageServer
            | ServerKind::Vtsls => &["--stdio"],
            ServerKind::Tsgo => &["--lsp", "--stdio"],
            // gopls serves on its standard streams when given nothing.
            ServerKind::RustAnalyzer
            | ServerKind::Pylsp
            | ServerKind::Gopls
            | ServerKind::Other => &[],
        }
    }

    fn display_name(self, program: &Path) -> String {
        match self {
            ServerKind::RustAnalyzer => "rust-analyzer".into(),
            ServerKind::Ty => "ty".into(),
            ServerKind::BasedPyright => "basedpyright".into(),
            ServerKind::Pyright => "Pyright".into(),
            ServerKind::Pylsp => "python-lsp-server".into(),
            ServerKind::TypeScriptLanguageServer => "typescript-language-server".into(),
            ServerKind::Vtsls => "vtsls".into(),
            ServerKind::Tsgo => "tsgo".into(),
            ServerKind::Gopls => "gopls".into(),
            ServerKind::Other => program
                .file_stem()
                .map(|stem| stem.to_string_lossy().into_owned())
                .unwrap_or_else(|| program.to_string_lossy().into_owned()),
        }
    }
}

/// Everything needed to start one server and keep it configured.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ServerSpec {
    pub(crate) slot: Slot,
    pub(crate) kind: ServerKind,
    /// Display name, e.g. `rust-analyzer` or `Pyright`.
    pub(crate) name: String,
    /// The resolved executable.
    pub(crate) program: PathBuf,
    pub(crate) args: Vec<String>,
    /// `initializationOptions`; `null` when the server takes none.
    pub(crate) initialization_options: Value,
    /// The settings tree `workspace/configuration` is answered from, keyed
    /// by top-level section.
    pub(crate) settings: Value,
    /// Whether the server wants the tree pushed with
    /// `workspace/didChangeConfiguration` instead of asking for it.
    pub(crate) push_settings: bool,
}

impl ServerSpec {
    /// Whether `other` would start the very same process, so that a running
    /// server can be kept when only its settings changed.
    pub(crate) fn same_process(&self, other: &ServerSpec) -> bool {
        self.kind == other.kind && self.program == other.program && self.args == other.args
    }
}

/// What looking for a slot's server came to.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Resolution {
    Found(Arc<ServerSpec>),
    /// Not installed, or not where the settings say; `hint` tells the user
    /// what to do about it.
    Missing {
        name: String,
        hint: String,
        /// The command that installs one, with what is on this machine.
        install: Option<String>,
    },
    /// Turned off in the settings.
    Off {
        name: String,
    },
}

/// Find the server of every slot. Touches the file system and may run
/// `rustup`: call it from a blocking thread.
pub(crate) fn discover(
    platform: &dyn Platform,
    root: Option<&Path>,
    settings: &LangSettings,
) -> [Resolution; Slot::COUNT] {
    [
        discover_rust(platform, root, settings),
        discover_python(platform, root, settings),
        discover_typescript(platform, root, settings),
        discover_go(platform, root, settings),
    ]
}

fn discover_rust(
    platform: &dyn Platform,
    root: Option<&Path>,
    settings: &LangSettings,
) -> Resolution {
    let configured = settings.rust_analyzer.trim();
    let program = if !configured.is_empty() {
        match locate(platform, configured, root, &[]) {
            Some(program) => program,
            None => {
                return Resolution::Missing {
                    name: Slot::Rust.description().into(),
                    install: None,
                    hint: format!(
                        "`{configured}` was not found. Check the rust-analyzer path in Settings."
                    ),
                };
            }
        }
    } else {
        // A rustup proxy on `PATH` exists whether or not the component is
        // installed, so rustup itself is asked what the proxy would run.
        let on_path = platform
            .find("rust-analyzer", &[])
            .filter(|path| !platform.is_rustup_proxy(path));
        match on_path.or_else(|| platform.rustup_which("rust-analyzer", root)) {
            Some(program) => program,
            None => {
                return Resolution::Missing {
                    name: Slot::Rust.description().into(),
                    install: platform
                        .find("rustup", &[])
                        .map(|_| "rustup component add rust-analyzer".into()),
                    hint: "rust-analyzer is not installed. Install it with \
                           `rustup component add rust-analyzer`."
                        .into(),
                };
            }
        }
    };
    let clippy = settings.rust_lint && has_clippy(platform, root);
    let config = rust_analyzer_config(settings, clippy);
    Resolution::Found(Arc::new(ServerSpec {
        slot: Slot::Rust,
        kind: ServerKind::RustAnalyzer,
        name: "rust-analyzer".into(),
        program,
        args: Vec::new(),
        initialization_options: config.clone(),
        settings: json!({ "rust-analyzer": config }),
        push_settings: false,
    }))
}

/// Whether `cargo clippy` would run. Without Clippy it fails, and takes the
/// compiler's own findings with it: `cargo check` is what is left then.
fn has_clippy(platform: &dyn Platform, root: Option<&Path>) -> bool {
    platform
        .find("cargo-clippy", &[])
        .is_some_and(|path| !platform.is_rustup_proxy(&path))
        || platform.rustup_which("cargo-clippy", root).is_some()
}

/// rust-analyzer's configuration, in the shape it takes both as
/// initialization options and as the `rust-analyzer` settings section.
fn rust_analyzer_config(settings: &LangSettings, clippy: bool) -> Value {
    json!({
        "checkOnSave": true,
        "check": {
            "command": if clippy { "clippy" } else { "check" },
            "workspace": true,
            "allTargets": true,
        },
        "cargo": { "buildScripts": { "enable": true } },
        "procMacro": { "enable": true },
        "completion": {
            "callable": {
                "snippets": if settings.complete_calls { "fill_arguments" } else { "none" },
            },
        },
    })
}

fn discover_python(
    platform: &dyn Platform,
    root: Option<&Path>,
    settings: &LangSettings,
) -> Resolution {
    let extra = project_dirs(
        root,
        &[
            &[".venv", "bin"],
            &[".venv", "Scripts"],
            &["venv", "bin"],
            &["venv", "Scripts"],
            &["node_modules", ".bin"],
        ],
    );
    let candidates = [
        ("ty", ServerKind::Ty),
        ("basedpyright-langserver", ServerKind::BasedPyright),
        ("pyright-langserver", ServerKind::Pyright),
        ("pylsp", ServerKind::Pylsp),
    ];
    let hint = "No Python language server is installed. Built-in analysis is active; for \
                type-aware features install one, for example with `uv tool install ty` or \
                `npm install -g pyright`.";
    let python = python_interpreter(root, settings);
    resolve_slot(
        platform,
        Slot::Python,
        &settings.python_server,
        root,
        &extra,
        &candidates,
        hint,
        &|kind| python_settings(kind, python.as_deref()),
    )
}

fn discover_typescript(
    platform: &dyn Platform,
    root: Option<&Path>,
    settings: &LangSettings,
) -> Resolution {
    let extra = project_dirs(root, &[&["node_modules", ".bin"]]);
    let candidates = [
        (
            "typescript-language-server",
            ServerKind::TypeScriptLanguageServer,
        ),
        ("vtsls", ServerKind::Vtsls),
        ("tsgo", ServerKind::Tsgo),
    ];
    let hint = "No TypeScript language server is installed. Built-in analysis is active; for \
                type-aware features install one, for example with \
                `npm install -g typescript-language-server typescript`.";
    resolve_slot(
        platform,
        Slot::TypeScript,
        &settings.typescript_server,
        root,
        &extra,
        &candidates,
        hint,
        &typescript_settings,
    )
}

/// Where `go install` puts programs, in the order Go itself looks: `GOBIN`,
/// the `bin` of every entry of `GOPATH`, and `go/bin` in the home directory,
/// which is where they are when neither is set. A program started from a
/// desktop often has none of these on its `PATH`.
fn go_bin_dirs(env: &dyn Fn(&str) -> Option<String>, home: Option<&Path>) -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = Vec::new();
    let mut add = |dir: PathBuf| {
        if !dir.as_os_str().is_empty() && !dirs.contains(&dir) {
            dirs.push(dir);
        }
    };
    if let Some(bin) = env("GOBIN") {
        add(PathBuf::from(bin));
    }
    if let Some(paths) = env("GOPATH") {
        for path in std::env::split_paths(&paths) {
            add(path.join("bin"));
        }
    }
    if let Some(home) = home {
        add(home.join("go").join("bin"));
    }
    dirs
}

fn discover_go(
    platform: &dyn Platform,
    root: Option<&Path>,
    settings: &LangSettings,
) -> Resolution {
    let env = |name: &str| {
        std::env::var(name)
            .ok()
            .filter(|value| !value.trim().is_empty())
    };
    let extra = go_bin_dirs(&env, std::env::home_dir().as_deref());
    let candidates = [("gopls", ServerKind::Gopls)];
    // gopls is of no use without the toolchain it drives.
    let hint = if platform.find("go", &[]).is_some() {
        "gopls is not installed. Install it with `go install golang.org/x/tools/gopls@latest`."
    } else {
        "Go is not installed. Install it from https://go.dev/dl, then gopls with \
         `go install golang.org/x/tools/gopls@latest`."
    };
    resolve_slot(
        platform,
        Slot::Go,
        &settings.go_server,
        root,
        &extra,
        &candidates,
        hint,
        &|kind| go_settings(kind, settings),
    )
}

/// gopls's configuration, which it takes both as initialization options and
/// as the `gopls` settings section. Its analysers are Go's linter here: the
/// ones `go vet` runs are on by default, and `staticcheck` adds those of
/// staticcheck.io.
fn go_settings(kind: ServerKind, settings: &LangSettings) -> KindSettings {
    if kind != ServerKind::Gopls {
        return KindSettings {
            initialization_options: Value::Null,
            settings: json!({}),
            push_settings: false,
        };
    }
    let config = json!({
        "staticcheck": settings.go_staticcheck,
        "completeFunctionCalls": settings.complete_calls,
        "analyses": {
            "unusedparams": true,
            "unusedwrite": true,
            "nilness": true,
            "useany": true,
            "shadow": false,
        },
        "hints": {
            "parameterNames": true,
            "assignVariableTypes": true,
            "rangeVariableTypes": true,
            "constantValues": true,
            "compositeLiteralFields": false,
            "compositeLiteralTypes": false,
            "functionTypeParameters": false,
        },
        "semanticTokens": true,
        "usePlaceholders": false,
        "completeUnimported": true,
        "directoryFilters": ["-**/node_modules", "-**/target", "-**/.git"],
    });
    KindSettings {
        initialization_options: config.clone(),
        settings: json!({ "gopls": config }),
        push_settings: false,
    }
}

/// The parts of a spec that depend on which server it is.
struct KindSettings {
    initialization_options: Value,
    settings: Value,
    push_settings: bool,
}

/// The command that installs a server for `slot`, using what this machine
/// has. It is offered to the user, never run unasked.
fn install_command(platform: &dyn Platform, slot: Slot) -> Option<String> {
    let has = |program: &str| platform.find(program, &[]).is_some();
    let command = match slot {
        Slot::Rust if has("rustup") => "rustup component add rust-analyzer",
        Slot::Python if has("uv") => "uv tool install ty",
        Slot::Python if has("pipx") => "pipx install ty",
        // The server runs on Node, whoever installs it. Bun and pnpm
        // install into the home directory; npm often may not write to where
        // it installs, so it comes last.
        Slot::TypeScript if has("node") && has("bun") => {
            "bun add --global typescript-language-server typescript"
        }
        Slot::TypeScript if has("node") && has("pnpm") => {
            "pnpm add --global typescript-language-server typescript"
        }
        Slot::TypeScript if has("npm") => {
            "npm install --global typescript-language-server typescript"
        }
        Slot::Go if has("go") => "go install golang.org/x/tools/gopls@latest",
        _ => return None,
    };
    Some(command.to_owned())
}

#[allow(clippy::too_many_arguments)]
fn resolve_slot(
    platform: &dyn Platform,
    slot: Slot,
    setting: &str,
    root: Option<&Path>,
    extra: &[PathBuf],
    candidates: &[(&str, ServerKind)],
    install_hint: &str,
    kind_settings: &dyn Fn(ServerKind) -> KindSettings,
) -> Resolution {
    let name = || slot.description().to_owned();
    let found = |kind: ServerKind, program: PathBuf, args: Vec<String>| {
        let KindSettings {
            initialization_options,
            settings,
            push_settings,
        } = kind_settings(kind);
        Resolution::Found(Arc::new(ServerSpec {
            slot,
            kind,
            name: kind.display_name(&program),
            program,
            args,
            initialization_options,
            settings,
            push_settings,
        }))
    };

    let setting = setting.trim();
    if setting.eq_ignore_ascii_case("off") {
        return Resolution::Off { name: name() };
    }
    if setting.is_empty() || setting.eq_ignore_ascii_case("auto") {
        for (program, kind) in candidates {
            if let Some(path) = platform.find(program, extra) {
                let args = kind
                    .default_args()
                    .iter()
                    .map(|a| (*a).to_owned())
                    .collect();
                return found(*kind, path, args);
            }
        }
        return Resolution::Missing {
            name: name(),
            install: install_command(platform, slot),
            hint: install_hint.to_owned(),
        };
    }

    let mut words = match quark_proc::split_command_line(setting) {
        Ok(words) if !words.is_empty() => words,
        Ok(_) => {
            return Resolution::Missing {
                name: name(),
                install: None,
                hint: install_hint.to_owned(),
            };
        }
        Err(problem) => {
            return Resolution::Missing {
                name: name(),
                install: None,
                hint: format!(
                    "The {} command in Settings cannot be read: {problem}.",
                    slot.description()
                ),
            };
        }
    };
    let program = words.remove(0);
    let Some(path) = locate(platform, &program, root, extra) else {
        return Resolution::Missing {
            name: name(),
            install: None,
            hint: format!(
                "`{program}` was not found. Check the {} command in Settings.",
                slot.description()
            ),
        };
    };
    let kind = ServerKind::of_program(&path);
    // A bare program name of a server Quark knows gets the arguments that
    // server needs; anything more explicit is taken at its word.
    let args = if words.is_empty() {
        kind.default_args()
            .iter()
            .map(|a| (*a).to_owned())
            .collect()
    } else {
        words
    };
    found(kind, path, args)
}

/// Find the program a settings entry names: a bare name is searched like a
/// shell would, a path may start with `~` or be relative to the workspace.
fn locate(
    platform: &dyn Platform,
    program: &str,
    root: Option<&Path>,
    extra: &[PathBuf],
) -> Option<PathBuf> {
    let expanded = expand_home(program);
    let path = Path::new(&expanded);
    if path.is_relative()
        && path.components().count() > 1
        && let Some(found) = root
            .map(|root| root.join(path))
            .and_then(|candidate| platform.find(&candidate.to_string_lossy(), extra))
    {
        return Some(found);
    }
    platform.find(&expanded, extra)
}

/// `~/x` with the user's home directory in place of the tilde.
fn expand_home(program: &str) -> String {
    let rest = program
        .strip_prefix("~/")
        .or_else(|| program.strip_prefix("~\\"));
    match (rest, std::env::home_dir()) {
        (Some(rest), Some(home)) => home.join(rest).to_string_lossy().into_owned(),
        _ => program.to_owned(),
    }
}

fn project_dirs(root: Option<&Path>, relative: &[&[&str]]) -> Vec<PathBuf> {
    let Some(root) = root else {
        return Vec::new();
    };
    relative
        .iter()
        .map(|parts| {
            parts
                .iter()
                .fold(root.to_path_buf(), |dir, part| dir.join(part))
        })
        .collect()
}

/// The interpreter a Python server should resolve imports with: the one
/// from the settings, else the project's virtual environment.
fn python_interpreter(root: Option<&Path>, settings: &LangSettings) -> Option<String> {
    let configured = settings.python.trim();
    if !configured.is_empty() {
        return Some(configured.to_owned());
    }
    let root = root?;
    [".venv", "venv", "env"].into_iter().find_map(|env| {
        let python = if cfg!(windows) {
            root.join(env).join("Scripts").join("python.exe")
        } else {
            root.join(env).join("bin").join("python")
        };
        python
            .is_file()
            .then(|| python.to_string_lossy().into_owned())
    })
}

fn python_settings(kind: ServerKind, python: Option<&str>) -> KindSettings {
    let mut python_section = Map::new();
    if let Some(python) = python {
        python_section.insert("pythonPath".into(), Value::from(python));
    }
    python_section.insert("analysis".into(), json!({}));
    let python_section = Value::Object(python_section);
    let (settings, push_settings) = match kind {
        ServerKind::Ty => (json!({ "ty": {} }), false),
        ServerKind::BasedPyright => (
            json!({ "python": python_section, "basedpyright": { "analysis": {} } }),
            false,
        ),
        ServerKind::Pyright => (json!({ "python": python_section, "pyright": {} }), false),
        ServerKind::Pylsp => {
            // Quark lints and formats Python natively (Ruff); the plugins
            // that would report the same things twice are switched off.
            let mut plugins = json!({
                "pycodestyle": { "enabled": false },
                "pyflakes": { "enabled": false },
                "mccabe": { "enabled": false },
                "autopep8": { "enabled": false },
                "yapf": { "enabled": false },
            });
            if let Some(python) = python {
                plugins["jedi"] = json!({ "environment": python });
            }
            (json!({ "pylsp": { "plugins": plugins } }), true)
        }
        _ => (json!({}), false),
    };
    KindSettings {
        initialization_options: Value::Null,
        settings,
        push_settings,
    }
}

fn typescript_settings(kind: ServerKind) -> KindSettings {
    let (initialization_options, settings) = match kind {
        ServerKind::TypeScriptLanguageServer => (
            json!({ "hostInfo": "Quark" }),
            json!({ "typescript": {}, "javascript": {} }),
        ),
        ServerKind::Vtsls => (
            Value::Null,
            json!({ "typescript": {}, "javascript": {}, "vtsls": {} }),
        ),
        ServerKind::Tsgo => (Value::Null, json!({ "typescript": {}, "javascript": {} })),
        _ => (Value::Null, json!({})),
    };
    KindSettings {
        initialization_options,
        settings,
        push_settings: false,
    }
}

/// The answer to one item of a `workspace/configuration` request: the part
/// of `settings` that the dotted `section` names, the whole tree when no
/// section is given, and `null` (the protocol's "not available") for
/// anything Quark has no settings for.
pub(crate) fn configuration(settings: &Value, section: Option<&str>) -> Value {
    let Some(section) = section.filter(|section| !section.is_empty()) else {
        return settings.clone();
    };
    let mut current = settings;
    for key in section.split('.') {
        match current.get(key) {
            Some(next) => current = next,
            None => return Value::Null,
        }
    }
    current.clone()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform::{LaunchCommand, Launched};
    use quark_protocol::Result;

    /// A machine on which exactly the listed programs exist.
    #[derive(Default)]
    struct Machine {
        programs: Vec<(&'static str, &'static str)>,
        proxies: Vec<&'static str>,
        rustup: Option<&'static str>,
    }

    impl Platform for Machine {
        fn find(&self, program: &str, extra_dirs: &[PathBuf]) -> Option<PathBuf> {
            // A program registered under a project-relative directory is
            // only found when that directory is searched.
            self.programs.iter().find_map(|(name, path)| {
                let path = Path::new(path);
                let visible = path.starts_with("/usr/bin")
                    || extra_dirs.iter().any(|dir| path.starts_with(dir));
                ((*name == program || path == Path::new(program)) && visible)
                    .then(|| path.to_path_buf())
            })
        }

        fn is_rustup_proxy(&self, path: &Path) -> bool {
            self.proxies.iter().any(|proxy| Path::new(proxy) == path)
        }

        fn rustup_which(&self, tool: &str, _cwd: Option<&Path>) -> Option<PathBuf> {
            (tool == "rust-analyzer")
                .then_some(self.rustup)
                .flatten()
                .map(PathBuf::from)
        }

        fn launch(&self, command: &LaunchCommand) -> Result<Launched> {
            Err(quark_protocol::Error::other(format!(
                "nothing is launched in this test: {command:?}"
            )))
        }
    }

    fn spec(resolution: &Resolution) -> &ServerSpec {
        match resolution {
            Resolution::Found(spec) => spec,
            other => panic!("expected a server, got {other:?}"),
        }
    }

    fn hint(resolution: &Resolution) -> &str {
        match resolution {
            Resolution::Missing { hint, .. } => hint,
            other => panic!("expected a missing server, got {other:?}"),
        }
    }

    #[test]
    fn slots_have_stable_identifiers_and_languages() {
        assert_eq!(Slot::Rust.id(), "rust-analyzer");
        assert_eq!(Slot::from_id("python-lsp"), Some(Slot::Python));
        assert_eq!(Slot::from_id("typescript-lsp"), Some(Slot::TypeScript));
        assert_eq!(Slot::from_id("native"), None);
        assert_eq!(Slot::for_language(Language::Rust), Some(Slot::Rust));
        assert_eq!(Slot::for_language(Language::Python), Some(Slot::Python));
        for language in [
            Language::JavaScript,
            Language::TypeScript,
            Language::Jsx,
            Language::Tsx,
        ] {
            assert_eq!(Slot::for_language(language), Some(Slot::TypeScript));
        }
        assert_eq!(Slot::for_language(Language::Go), Some(Slot::Go));
        assert_eq!(Slot::from_id("gopls"), Some(Slot::Go));
        assert_eq!(Slot::for_language(Language::Json), None);
        assert_eq!(Slot::for_language(Language::Markdown), None);
        assert_eq!(Slot::ALL.len(), Slot::COUNT);
        for (index, slot) in Slot::ALL.into_iter().enumerate() {
            assert_eq!(slot.index(), index);
        }
    }

    #[test]
    fn gopls_is_found_and_told_how_to_lint() {
        let mut settings = LangSettings::default();
        let machine = Machine {
            programs: vec![("go", "/usr/bin/go"), ("gopls", "/usr/bin/gopls")],
            ..Machine::default()
        };
        let found = discover(&machine, None, &settings);
        let gopls = spec(&found[Slot::Go.index()]);
        assert_eq!(
            (gopls.kind, gopls.name.as_str()),
            (ServerKind::Gopls, "gopls")
        );
        assert_eq!(gopls.slot, Slot::Go);
        assert!(
            gopls.args.is_empty(),
            "it serves on its standard streams by itself"
        );
        // What `go vet` checks is on in gopls by default; staticcheck's
        // analyses come on top unless the user says otherwise.
        assert_eq!(gopls.settings["gopls"]["staticcheck"], true);
        assert_eq!(gopls.settings["gopls"]["semanticTokens"], true);
        assert_eq!(gopls.initialization_options, gopls.settings["gopls"]);
        assert_eq!(
            configuration(&gopls.settings, Some("gopls.hints.parameterNames")),
            Value::Bool(true)
        );
        settings.go_staticcheck = false;
        let found = discover(&machine, None, &settings);
        let quiet = spec(&found[Slot::Go.index()]);
        assert_eq!(quiet.settings["gopls"]["staticcheck"], false);
        assert!(
            gopls.same_process(quiet),
            "a setting is no reason to start it again"
        );

        // Off is off, and a command of the user's own is taken at its word.
        settings.go_server = "off".into();
        assert!(matches!(
            discover(&machine, None, &settings)[Slot::Go.index()],
            Resolution::Off { .. }
        ));
        settings.go_server = "gopls -rpc.trace serve".into();
        let found = discover(&machine, None, &settings);
        assert_eq!(spec(&found[Slot::Go.index()]).args, ["-rpc.trace", "serve"]);
    }

    #[test]
    fn a_missing_gopls_says_what_to_install() {
        let settings = LangSettings::default();
        // With Go there, only gopls is wanting…
        let machine = Machine {
            programs: vec![("go", "/usr/bin/go")],
            ..Machine::default()
        };
        let found = discover(&machine, None, &settings);
        let told = hint(&found[Slot::Go.index()]);
        assert!(told.starts_with("gopls is not installed."), "{told}");
        assert!(told.contains("go install golang.org/x/tools/gopls@latest"));
        // …without it, Go comes first.
        let found = discover(&Machine::default(), None, &settings);
        let told = hint(&found[Slot::Go.index()]);
        assert!(told.starts_with("Go is not installed."), "{told}");
        assert!(told.contains("https://go.dev/dl"));
    }

    #[test]
    fn go_programs_are_looked_for_where_go_installs_them() {
        let env = |name: &str| match name {
            "GOBIN" => Some("/opt/gobin".to_owned()),
            "GOPATH" => Some(
                std::env::join_paths(["/work/go", "/other/go"])
                    .unwrap()
                    .to_string_lossy()
                    .into_owned(),
            ),
            _ => None,
        };
        assert_eq!(
            go_bin_dirs(&env, Some(Path::new("/home/ada"))),
            [
                PathBuf::from("/opt/gobin"),
                PathBuf::from("/work/go/bin"),
                PathBuf::from("/other/go/bin"),
                PathBuf::from("/home/ada/go/bin"),
            ]
        );
        // With nothing set, it is the directory Go uses by default.
        assert_eq!(
            go_bin_dirs(&|_| None, Some(Path::new("/home/ada"))),
            [PathBuf::from("/home/ada/go/bin")]
        );
        assert!(go_bin_dirs(&|_| None, None).is_empty());
    }

    #[test]
    fn nothing_installed_means_missing_with_install_hints() {
        let found = discover(&Machine::default(), None, &LangSettings::default());
        assert!(hint(&found[0]).contains("rustup component add rust-analyzer"));
        assert!(hint(&found[1]).contains("uv tool install ty"));
        assert!(hint(&found[2]).contains("npm install -g typescript-language-server"));
        assert!(
            matches!(&found[1], Resolution::Missing { name, .. } if name == "Python language server")
        );
    }

    #[test]
    fn rust_analyzer_is_found_on_the_path_or_through_rustup() {
        let settings = LangSettings::default();
        // A real binary on the path.
        let machine = Machine {
            programs: vec![("rust-analyzer", "/usr/bin/rust-analyzer")],
            ..Machine::default()
        };
        let found = discover(&machine, None, &settings);
        let rust = spec(&found[0]);
        assert_eq!(rust.program, Path::new("/usr/bin/rust-analyzer"));
        assert_eq!(rust.kind, ServerKind::RustAnalyzer);
        assert_eq!(rust.name, "rust-analyzer");
        assert!(rust.args.is_empty());
        assert_eq!(rust.initialization_options["checkOnSave"], true);
        assert_eq!(rust.initialization_options["check"]["workspace"], true);
        assert_eq!(rust.initialization_options["check"]["allTargets"], true);
        assert_eq!(rust.initialization_options["check"]["command"], "check");
        assert_eq!(
            rust.initialization_options["cargo"]["buildScripts"]["enable"],
            true
        );
        assert_eq!(rust.initialization_options["procMacro"]["enable"], true);
        assert_eq!(rust.settings["rust-analyzer"], rust.initialization_options);

        // A rustup proxy: rustup says what it resolves to …
        let machine = Machine {
            programs: vec![("rust-analyzer", "/usr/bin/rust-analyzer")],
            proxies: vec!["/usr/bin/rust-analyzer"],
            rustup: Some("/toolchains/stable/bin/rust-analyzer"),
        };
        let found = discover(&machine, None, &settings);
        assert_eq!(
            spec(&found[0]).program,
            Path::new("/toolchains/stable/bin/rust-analyzer")
        );
        // … or that the component is not installed.
        let machine = Machine {
            programs: vec![("rust-analyzer", "/usr/bin/rust-analyzer")],
            proxies: vec!["/usr/bin/rust-analyzer"],
            rustup: None,
        };
        assert!(hint(&discover(&machine, None, &settings)[0]).contains("rustup component add"));

        // Not on the path at all, but rustup has it.
        let machine = Machine {
            rustup: Some("/toolchains/stable/bin/rust-analyzer"),
            ..Machine::default()
        };
        assert_eq!(
            spec(&discover(&machine, None, &settings)[0]).program,
            Path::new("/toolchains/stable/bin/rust-analyzer")
        );
    }

    #[test]
    fn the_rust_analyzer_setting_wins_and_clippy_is_configurable() {
        let machine = Machine {
            programs: vec![
                ("rust-analyzer", "/usr/bin/rust-analyzer"),
                ("ra-nightly", "/usr/bin/ra-nightly"),
                ("cargo-clippy", "/usr/bin/cargo-clippy"),
            ],
            ..Machine::default()
        };
        let settings = LangSettings {
            rust_analyzer: " ra-nightly ".into(),
            ..LangSettings::default()
        };
        let found = discover(&machine, None, &settings);
        let rust = spec(&found[0]);
        assert_eq!(rust.program, Path::new("/usr/bin/ra-nightly"));
        let command = |machine: &Machine, rust_lint: bool| {
            let settings = LangSettings {
                rust_lint,
                ..settings.clone()
            };
            let found = discover(machine, None, &settings);
            spec(&found[0]).initialization_options["check"]["command"].clone()
        };
        assert_eq!(command(&machine, true), "clippy");
        assert_eq!(command(&machine, false), "check");
        // A proxy is no proof that the component is installed.
        let proxied = Machine {
            proxies: vec!["/usr/bin/cargo-clippy"],
            programs: machine.programs.clone(),
            ..Machine::default()
        };
        assert_eq!(command(&proxied, true), "check");

        let settings = LangSettings {
            rust_analyzer: "/opt/nowhere/rust-analyzer".into(),
            ..LangSettings::default()
        };
        let found = discover(&machine, None, &settings);
        assert!(hint(&found[0]).contains("`/opt/nowhere/rust-analyzer` was not found"));
        assert!(hint(&found[0]).contains("Settings"));
    }

    #[test]
    fn the_first_installed_python_server_is_chosen() {
        let settings = LangSettings::default();
        let machine = Machine {
            programs: vec![
                ("pylsp", "/usr/bin/pylsp"),
                ("pyright-langserver", "/usr/bin/pyright-langserver"),
            ],
            ..Machine::default()
        };
        let found = discover(&machine, None, &settings);
        let python = spec(&found[1]);
        assert_eq!(python.kind, ServerKind::Pyright);
        assert_eq!(python.name, "Pyright");
        assert_eq!(python.args, ["--stdio"]);
        assert_eq!(python.slot, Slot::Python);

        let machine = Machine {
            programs: vec![
                ("pyright-langserver", "/usr/bin/pyright-langserver"),
                ("ty", "/usr/bin/ty"),
                (
                    "basedpyright-langserver",
                    "/usr/bin/basedpyright-langserver",
                ),
            ],
            ..Machine::default()
        };
        let found = discover(&machine, None, &settings);
        assert_eq!(spec(&found[1]).kind, ServerKind::Ty);
        assert_eq!(spec(&found[1]).args, ["server"]);
    }

    #[test]
    fn project_local_servers_are_found() {
        let root = Path::new("/work/app");
        let machine = Machine {
            programs: vec![
                (
                    "typescript-language-server",
                    "/work/app/node_modules/.bin/typescript-language-server",
                ),
                (
                    "basedpyright-langserver",
                    "/work/app/.venv/bin/basedpyright-langserver",
                ),
            ],
            ..Machine::default()
        };
        let settings = LangSettings::default();
        let found = discover(&machine, Some(root), &settings);
        assert_eq!(spec(&found[1]).kind, ServerKind::BasedPyright);
        assert_eq!(
            spec(&found[2]).program,
            Path::new("/work/app/node_modules/.bin/typescript-language-server")
        );
        assert_eq!(spec(&found[2]).initialization_options["hostInfo"], "Quark");
        // Without the workspace they are invisible.
        let found = discover(&machine, None, &settings);
        assert!(matches!(found[1], Resolution::Missing { .. }));
        assert!(matches!(found[2], Resolution::Missing { .. }));
    }

    #[test]
    fn a_missing_server_can_be_installed_with_what_is_there() {
        let install = |programs: &[(&'static str, &'static str)], slot: Slot| {
            install_command(
                &Machine {
                    programs: programs.to_vec(),
                    ..Machine::default()
                },
                slot,
            )
        };
        let node = ("node", "/usr/bin/node");
        let npm = ("npm", "/usr/bin/npm");
        let bun = ("bun", "/usr/bin/bun");
        let uv = ("uv", "/usr/bin/uv");
        assert_eq!(
            install(&[uv], Slot::Python).as_deref(),
            Some("uv tool install ty")
        );
        assert!(install(&[node, npm, bun], Slot::TypeScript).is_some_and(|c| c.starts_with("bun")));
        assert!(install(&[node, npm], Slot::TypeScript).is_some_and(|c| c.starts_with("npm")));
        // Bun alone could install the server but not run it.
        assert_eq!(install(&[bun], Slot::TypeScript), None);
        assert_eq!(install(&[], Slot::Go), None);
    }

    #[test]
    fn servers_can_be_turned_off_or_named_explicitly() {
        let machine = Machine {
            programs: vec![
                ("ty", "/usr/bin/ty"),
                ("pylsp", "/usr/bin/pylsp"),
                ("vtsls", "/usr/bin/vtsls"),
                ("my-ls", "/usr/bin/my-ls"),
                ("tsgo", "/usr/bin/tsgo"),
            ],
            ..Machine::default()
        };
        let settings = LangSettings {
            python_server: "OFF".into(),
            typescript_server: "my-ls --stdio --log-level 'very high'".into(),
            ..LangSettings::default()
        };
        let found = discover(&machine, None, &settings);
        assert_eq!(
            found[1],
            Resolution::Off {
                name: "Python language server".into()
            }
        );
        let custom = spec(&found[2]);
        assert_eq!(custom.kind, ServerKind::Other);
        assert_eq!(custom.name, "my-ls");
        assert_eq!(custom.args, ["--stdio", "--log-level", "very high"]);
        assert_eq!(custom.settings, json!({}));

        // A known server named without arguments gets the ones it needs;
        // with arguments it is taken literally.
        let settings = LangSettings {
            python_server: "pylsp".into(),
            typescript_server: "tsgo --lsp --pipe".into(),
            ..LangSettings::default()
        };
        let found = discover(&machine, None, &settings);
        assert_eq!(spec(&found[1]).kind, ServerKind::Pylsp);
        assert!(spec(&found[1]).args.is_empty());
        assert!(spec(&found[1]).push_settings);
        assert_eq!(spec(&found[2]).kind, ServerKind::Tsgo);
        assert_eq!(spec(&found[2]).args, ["--lsp", "--pipe"]);

        let settings = LangSettings {
            python_server: "ty".into(),
            typescript_server: "not-installed --stdio".into(),
            ..LangSettings::default()
        };
        let found = discover(&machine, None, &settings);
        assert_eq!(spec(&found[1]).args, ["server"]);
        assert!(hint(&found[2]).contains("`not-installed` was not found"));
        assert!(hint(&found[2]).contains("TypeScript language server command"));

        let settings = LangSettings {
            python_server: "ty 'unterminated".into(),
            ..LangSettings::default()
        };
        let found = discover(&machine, None, &settings);
        assert!(hint(&found[1]).contains("cannot be read"));
    }

    #[test]
    fn python_servers_learn_about_the_interpreter() {
        let dir = tempfile::tempdir().unwrap();
        let bin = if cfg!(windows) {
            dir.path().join(".venv").join("Scripts")
        } else {
            dir.path().join(".venv").join("bin")
        };
        std::fs::create_dir_all(&bin).unwrap();
        let python = bin.join(if cfg!(windows) {
            "python.exe"
        } else {
            "python"
        });
        std::fs::write(&python, b"").unwrap();
        let machine = Machine {
            programs: vec![("pyright-langserver", "/usr/bin/pyright-langserver")],
            ..Machine::default()
        };

        // The project's virtual environment is picked up …
        let found = discover(&machine, Some(dir.path()), &LangSettings::default());
        assert_eq!(
            spec(&found[1]).settings["python"]["pythonPath"],
            *python.to_string_lossy()
        );
        // … unless the settings name an interpreter.
        let settings = LangSettings {
            python: "/usr/bin/python3.13".into(),
            ..LangSettings::default()
        };
        let found = discover(&machine, Some(dir.path()), &settings);
        assert_eq!(
            spec(&found[1]).settings["python"]["pythonPath"],
            "/usr/bin/python3.13"
        );
        // Without either the key is left out rather than guessed.
        let found = discover(&machine, None, &LangSettings::default());
        assert_eq!(
            spec(&found[1]).settings,
            json!({ "python": { "analysis": {} }, "pyright": {} })
        );

        let machine = Machine {
            programs: vec![("pylsp", "/usr/bin/pylsp")],
            ..Machine::default()
        };
        let found = discover(&machine, None, &settings);
        let plugins = &spec(&found[1]).settings["pylsp"]["plugins"];
        assert_eq!(plugins["pyflakes"]["enabled"], false);
        assert_eq!(plugins["jedi"]["environment"], "/usr/bin/python3.13");
    }

    #[test]
    fn specs_tell_a_restart_from_a_settings_change() {
        let machine = Machine {
            programs: vec![
                ("rust-analyzer", "/usr/bin/rust-analyzer"),
                ("cargo-clippy", "/usr/bin/cargo-clippy"),
            ],
            ..Machine::default()
        };
        let clippy = discover(&machine, None, &LangSettings::default());
        let check = discover(
            &machine,
            None,
            &LangSettings {
                rust_lint: false,
                ..LangSettings::default()
            },
        );
        assert!(spec(&check[0]).same_process(spec(&clippy[0])));
        assert_ne!(spec(&check[0]), spec(&clippy[0]));
        let elsewhere = ServerSpec {
            program: "/opt/rust-analyzer".into(),
            ..spec(&check[0]).clone()
        };
        assert!(!spec(&check[0]).same_process(&elsewhere));
    }

    #[test]
    fn configuration_requests_are_answered_by_section() {
        let settings = json!({
            "rust-analyzer": { "check": { "command": "clippy" }, "procMacro": { "enable": true } },
            "empty": {},
        });
        assert_eq!(
            configuration(&settings, Some("rust-analyzer")),
            settings["rust-analyzer"]
        );
        assert_eq!(
            configuration(&settings, Some("rust-analyzer.check.command")),
            json!("clippy")
        );
        assert_eq!(configuration(&settings, Some("empty")), json!({}));
        assert_eq!(
            configuration(&settings, Some("editor.tabSize")),
            Value::Null
        );
        assert_eq!(
            configuration(&settings, Some("rust-analyzer.check.command.deeper")),
            Value::Null
        );
        assert_eq!(configuration(&settings, None), settings);
        assert_eq!(configuration(&settings, Some("")), settings);
    }

    #[test]
    fn home_relative_and_workspace_relative_commands_resolve() {
        if let Some(home) = std::env::home_dir() {
            assert_eq!(
                Path::new(&expand_home("~/bin/ls")),
                home.join("bin").join("ls")
            );
        }
        assert_eq!(expand_home("~user/bin/ls"), "~user/bin/ls");
        assert_eq!(expand_home("plain"), "plain");

        let machine = Machine {
            programs: vec![("unused", "/work/app/tools/my-ls")],
            ..Machine::default()
        };
        let extra = [PathBuf::from("/work/app/tools")];
        assert_eq!(
            locate(
                &machine,
                "tools/my-ls",
                Some(Path::new("/work/app")),
                &extra
            ),
            Some(PathBuf::from("/work/app/tools/my-ls"))
        );
        assert_eq!(locate(&machine, "tools/my-ls", None, &extra), None);
    }
}
