// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! Command handlers of the mock backend.

use std::{
    cell::RefCell,
    collections::{BTreeMap, BTreeSet},
};

use base64::Engine as _;
use quark_protocol::{
    Error, Language, Pos, Range, Result, Severity,
    dependencies::{
        DEPENDENCY_TASK, Dependency, DependencyAction, DependencyGroup, DependencyProject,
        Ecosystem,
    },
    events,
    fs::{
        AppInfo, DirEntry, EntryKind, Eol, FileBytes, FileKind, FileMatch, FileMeta, FileText,
        JsRuntime, PathMatch, ProjectInfo, ProjectKind, RecentWorkspace, WorkspaceInfo,
    },
    git::{GitChange, GitFileStatus, GitStatus, LineChange, LineChangeKind},
    lang::{
        CompletionItem, CompletionList, Diagnostic, FileDiagnostics, Hover, ServerState,
        ServerStatus, SymbolKind,
    },
    python::{
        PYTHON_TASK, PythonAction, PythonEnvironment, PythonPackage, PythonProject, PythonVersion,
    },
    search::{SearchFileResult, SearchMatch, SearchQuery, SearchResults},
    settings::{Settings, WorkspaceSession},
    task::{RunTargets, TaskFinished, TaskKind, TaskRun, TaskSpec},
    term::{TermData, TermExit, TermInfo},
};
use serde::{Serialize, de::DeserializeOwned};
use serde_json::Value;

use super::{data, emit};

struct State {
    /// Absolute path → content.
    files: BTreeMap<String, String>,
    dirs: BTreeSet<String>,
    settings: Settings,
    session: WorkspaceSession,
    clipboard: String,
    terminals: Vec<TermInfo>,
    next_id: u32,
    /// The version of Python in the pretended `.venv`, if there is one, and
    /// the packages in it.
    python: Option<String>,
    packages: Vec<PythonPackage>,
    dependencies: Vec<Dependency>,
}

thread_local! {
    static STATE: RefCell<State> = RefCell::new(State::new());
}

fn absolute(relative: &str) -> String {
    format!("{}/{relative}", data::ROOT)
}

impl State {
    fn new() -> Self {
        let mut state = State {
            files: BTreeMap::new(),
            dirs: BTreeSet::new(),
            settings: Settings::default(),
            session: WorkspaceSession::default(),
            clipboard: String::new(),
            terminals: Vec::new(),
            next_id: 1,
            python: None,
            dependencies: vec![
                Dependency {
                    name: "rand".to_owned(),
                    wanted: "0.9".to_owned(),
                    version: Some("0.9.2".to_owned()),
                    ..Dependency::default()
                },
                Dependency {
                    name: "serde".to_owned(),
                    wanted: "1".to_owned(),
                    version: Some("1.0.231".to_owned()),
                    ..Dependency::default()
                },
                Dependency {
                    name: "tempfile".to_owned(),
                    wanted: "3".to_owned(),
                    version: Some("3.24.0".to_owned()),
                    group: DependencyGroup::Dev,
                    ..Dependency::default()
                },
            ],
            packages: Vec::new(),
        };
        state.dirs.insert(data::ROOT.to_owned());
        for (path, content) in data::FILES {
            state.add_file(&absolute(path), content);
        }
        state.dirs.insert(absolute("target"));
        state
    }

    fn add_file(&mut self, path: &str, content: &str) {
        let mut dir = parent(path);
        while let Some(current) = dir {
            if !self.dirs.insert(current.to_owned()) {
                break;
            }
            dir = parent(current);
        }
        self.files.insert(path.to_owned(), content.to_owned());
    }

    fn id(&mut self) -> u32 {
        self.next_id += 1;
        self.next_id
    }
}

fn parent(path: &str) -> Option<&str> {
    let index = path.rfind('/')?;
    (index > 0).then(|| &path[..index])
}

fn name(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

fn ok<T: Serialize>(value: T) -> Option<Result<Value>> {
    Some(serde_json::to_value(value).map_err(Into::into))
}

fn arg<T: DeserializeOwned>(args: &Value, key: &str) -> Result<T> {
    serde_json::from_value(args.get(key).cloned().unwrap_or(Value::Null))
        .map_err(|error| Error::invalid(format!("argument `{key}`: {error}")))
}

fn is_image(path: &str) -> bool {
    path.ends_with(".svg") || path.ends_with(".png")
}

fn meta(path: &str, size: usize) -> FileMeta {
    FileMeta {
        path: path.to_owned(),
        kind: if is_image(path) {
            FileKind::Image
        } else {
            FileKind::Text
        },
        size: size as u64,
        modified_ms: 1_795_000_000_000,
        readonly: false,
        mime: if is_image(path) {
            "image/svg+xml".to_owned()
        } else {
            "text/plain".to_owned()
        },
    }
}

fn later(ms: u64, run: impl FnOnce() + 'static) {
    crate::util::later(u32::try_from(ms).unwrap_or(u32::MAX), run);
}

fn term_data(id: u32, text: &str) {
    let base64 = base64::engine::general_purpose::STANDARD.encode(text.as_bytes());
    emit(events::TERM_DATA, &TermData { id, base64 });
}

fn workspace() -> WorkspaceInfo {
    WorkspaceInfo {
        root: data::ROOT.to_owned(),
        name: "hadron".to_owned(),
        is_git: true,
        projects: vec![
            ProjectInfo {
                kind: ProjectKind::Rust,
                name: "hadron".to_owned(),
                root: data::ROOT.to_owned(),
                manifest: absolute("Cargo.toml"),
                js_runtime: None,
                package_manager: None,
            },
            ProjectInfo {
                kind: ProjectKind::Node,
                name: "hadron-web".to_owned(),
                root: absolute("web"),
                manifest: absolute("web/package.json"),
                js_runtime: Some(JsRuntime::Bun),
                package_manager: Some("bun".to_owned()),
            },
        ],
        has_quark_dir: true,
    }
}

fn task(id: &str, label: &str, kind: TaskKind, program: &str, args: &[&str]) -> TaskSpec {
    let mut spec = TaskSpec {
        id: id.to_owned(),
        label: label.to_owned(),
        kind,
        program: program.to_owned(),
        args: args.iter().map(|arg| (*arg).to_owned()).collect(),
        cwd: Some(data::ROOT.to_owned()),
        source: "cargo".to_owned(),
        ..TaskSpec::default()
    };
    spec.detail = spec.command_line();
    if kind == TaskKind::Run {
        spec.debug = Some(Box::new(quark_protocol::debug::DebugSpec {
            name: "hadron".to_owned(),
            program: "hadron".to_owned(),
            ..Default::default()
        }));
    }
    spec
}

fn targets() -> RunTargets {
    RunTargets {
        run: vec![task(
            "run:hadron",
            "Run hadron",
            TaskKind::Run,
            "cargo",
            &["run", "--bin", "hadron"],
        )],
        build: vec![
            task("build", "Build", TaskKind::Build, "cargo", &["build"]),
            task(
                "build:release",
                "Build for release",
                TaskKind::Build,
                "cargo",
                &["build", "--release"],
            ),
        ],
        test: vec![task(
            "test",
            "Test hadron",
            TaskKind::Test,
            "cargo",
            &["test"],
        )],
        custom: vec![task(
            "custom:plot",
            "Plot masses",
            TaskKind::Custom,
            "python",
            &["scripts/plot.py"],
        )],
        has_build_step: true,
        config_errors: Vec::new(),
    }
}

fn diagnostics_for(path: &str) -> Vec<Diagnostic> {
    if !path.ends_with("src/main.rs") {
        return Vec::new();
    }
    let diagnostic =
        |line: u32, start: u32, end: u32, severity, message: &str, code: &str| Diagnostic {
            range: Range::on_line(line, start, end),
            severity,
            message: message.to_owned(),
            source: "rustc".to_owned(),
            code: Some(code.to_owned()),
            code_href: None,
            tags: Vec::new(),
            related: Vec::new(),
        };
    vec![
        diagnostic(
            40,
            8,
            14,
            Severity::Warning,
            "unused variable: `unused`",
            "unused_variables",
        ),
        diagnostic(
            38,
            21,
            26,
            Severity::Error,
            "mismatched types: expected `usize`, found `i32`",
            "E0308",
        ),
        Diagnostic {
            source: "clippy".to_owned(),
            ..diagnostic(
                26,
                8,
                24,
                Severity::Info,
                "this function could be a `const fn`",
                "missing_const_for_fn",
            )
        },
    ]
}

fn search(state: &State, query: &SearchQuery) -> SearchResults {
    let needle = if query.case_sensitive {
        query.pattern.clone()
    } else {
        query.pattern.to_lowercase()
    };
    let mut files = Vec::new();
    let mut total = 0;
    if !needle.is_empty() {
        for (path, content) in &state.files {
            let mut matches = Vec::new();
            for (number, line) in content.lines().enumerate() {
                let haystack = if query.case_sensitive {
                    line.to_owned()
                } else {
                    line.to_lowercase()
                };
                let mut from = 0;
                while let Some(found) = haystack[from..].find(&needle) {
                    let start = from + found;
                    let indent = line.len() - line.trim_start().len();
                    let col_start = line[..start].chars().count() as u32;
                    let col_end = col_start + needle.chars().count() as u32;
                    let shift = line[..indent.min(start)].chars().count() as u32;
                    matches.push(SearchMatch {
                        line: number as u32,
                        col_start,
                        col_end,
                        preview: line.trim_start().to_owned(),
                        preview_start: col_start - shift,
                        preview_end: col_end - shift,
                    });
                    from = start + needle.len().max(1);
                }
            }
            if !matches.is_empty() {
                total += matches.len() as u32;
                files.push(SearchFileResult {
                    path: path.clone(),
                    rel_path: path[data::ROOT.len() + 1..].to_owned(),
                    matches,
                });
            }
        }
    }
    SearchResults {
        files,
        total_matches: total,
        truncated: false,
        elapsed_ms: 3,
    }
}

/// The demo's answer to a path being typed: folders and files directly in
/// the folder that is named, or whatever contains the letters typed.
fn find_paths(state: &State, query: &str, limit: usize) -> Vec<PathMatch> {
    let relative: Vec<&str> = state
        .files
        .keys()
        .map(|path| &path[data::ROOT.len() + 1..])
        .collect();
    let mut folders: Vec<String> = relative
        .iter()
        .flat_map(|path| {
            path.match_indices('/')
                .map(|(end, _)| path[..=end].to_owned())
                .collect::<Vec<_>>()
        })
        .collect();
    folders.sort();
    folders.dedup();
    let entries = folders
        .iter()
        .map(|folder| (folder.as_str(), true))
        .chain(relative.iter().map(|file| (*file, false)));
    let inside = query.is_empty() || (query.ends_with('/') && folders.iter().any(|f| f == query));
    let needle = query.to_lowercase();
    entries
        .filter(|(path, _)| {
            if inside {
                path.strip_prefix(query).is_some_and(|rest| {
                    !rest.is_empty() && !rest.trim_end_matches('/').contains('/')
                })
            } else {
                path.to_lowercase().contains(&needle)
            }
        })
        .map(|(path, is_dir)| {
            let start = if inside {
                0
            } else {
                path.to_lowercase().find(&needle).unwrap_or(0)
            };
            let first = path[..start].chars().count() as u32;
            PathMatch {
                rel_path: path.to_owned(),
                is_dir,
                indices: (first..first + query.chars().count() as u32).collect(),
            }
        })
        .take(limit)
        .collect()
}

/// `None` when the command is unknown.
pub fn handle(command: &str, args: &Value) -> Option<Result<Value>> {
    STATE.with(|state| dispatch(&mut state.borrow_mut(), command, args))
}

fn dispatch(state: &mut State, command: &str, args: &Value) -> Option<Result<Value>> {
    macro_rules! get {
        ($key:literal) => {
            match arg(args, $key) {
                Ok(value) => value,
                Err(error) => return Some(Err(error)),
            }
        };
    }
    match command {
        "app_info" => ok(AppInfo {
            version: env!("CARGO_PKG_VERSION").to_owned(),
            os: "linux".to_owned(),
            arch: "x86_64".to_owned(),
            home_dir: "/home/ada".to_owned(),
            desktop: true,
            startup_path: crate::util::query_param("empty")
                .is_none()
                .then(|| data::ROOT.to_owned()),
        }),
        "settings_load" => ok((state.settings.clone(), None::<String>)),
        "settings_save" => {
            state.settings = get!("settings");
            ok(())
        }
        "dialog_pick_folder" => ok(Some(data::ROOT)),
        "dialog_pick_file" | "dialog_save_file" => ok(None::<String>),
        "open_external"
        | "reveal_in_file_manager"
        | "window_set_title"
        | "window_toggle_fullscreen"
        | "app_set_unsaved"
        | "app_quit" => ok(()),
        "clipboard_read" => ok(state.clipboard.clone()),
        "clipboard_write" => {
            state.clipboard = get!("text");
            ok(())
        }
        "workspace_open" | "workspace_info" => ok(workspace()),
        "workspace_close" => ok(()),
        "workspace_recent" => ok(vec![
            RecentWorkspace {
                path: data::ROOT.to_owned(),
                name: "hadron".to_owned(),
                last_opened_ms: js_sys::Date::now() as u64,
            },
            RecentWorkspace {
                path: "/home/ada/projects/lattice-qcd".to_owned(),
                name: "lattice-qcd".to_owned(),
                last_opened_ms: js_sys::Date::now() as u64 - 3 * 3_600_000,
            },
            RecentWorkspace {
                path: "/home/ada/projects/detector-sim".to_owned(),
                name: "detector-sim".to_owned(),
                last_opened_ms: js_sys::Date::now() as u64 - 4 * 86_400_000,
            },
        ]),
        "workspace_remove_recent" => ok(()),
        "session_load" => ok(state.session.clone()),
        "session_save" => {
            state.session = get!("session");
            ok(())
        }

        // ---- Files -------------------------------------------------------
        "fs_read_dir" => {
            let dir: String = get!("path");
            let prefix = format!("{}/", dir.trim_end_matches('/'));
            let mut entries: Vec<DirEntry> = Vec::new();
            for path in &state.dirs {
                if path
                    .strip_prefix(&prefix)
                    .is_some_and(|rest| !rest.contains('/') && !rest.is_empty())
                {
                    entries.push(DirEntry {
                        name: name(path).to_owned(),
                        path: path.clone(),
                        kind: EntryKind::Dir,
                        is_dir_like: true,
                        hidden: name(path).starts_with('.'),
                        ignored: name(path) == "target",
                        size: 0,
                    });
                }
            }
            for (path, content) in &state.files {
                if path
                    .strip_prefix(&prefix)
                    .is_some_and(|rest| !rest.contains('/'))
                {
                    entries.push(DirEntry {
                        name: name(path).to_owned(),
                        path: path.clone(),
                        kind: EntryKind::File,
                        is_dir_like: false,
                        hidden: name(path).starts_with('.'),
                        ignored: false,
                        size: content.len() as u64,
                    });
                }
            }
            if !state.dirs.contains(dir.trim_end_matches('/')) {
                return Some(Err(Error::not_found(format!("{dir} does not exist"))));
            }
            ok(entries)
        }
        "fs_stat" => {
            let path: String = get!("path");
            match state.files.get(&path) {
                Some(content) => ok(meta(&path, content.len())),
                None => Some(Err(Error::not_found(format!("{path} does not exist")))),
            }
        }
        "fs_read_text" => {
            let path: String = get!("path");
            if is_image(&path) {
                return Some(Err(Error::new(
                    quark_protocol::ErrorKind::NotText,
                    "It is an image.",
                )));
            }
            match state.files.get(&path) {
                Some(content) => ok(FileText {
                    meta: meta(&path, content.len()),
                    text: content.clone(),
                    eol: Eol::Lf,
                    encoding: "UTF-8".to_owned(),
                    bom: false,
                }),
                None => Some(Err(Error::not_found(format!("{path} does not exist")))),
            }
        }
        "fs_write_text" => {
            let path: String = get!("path");
            let text: String = get!("text");
            let size = text.len();
            state.add_file(&path, &text);
            ok(meta(&path, size))
        }
        "fs_read_bytes" => {
            let path: String = get!("path");
            ok(FileBytes {
                meta: meta(&path, data::LOGO_SVG.len()),
                base64: base64::engine::general_purpose::STANDARD.encode(data::LOGO_SVG),
                width: Some(512),
                height: Some(512),
            })
        }
        "fs_create_file" => {
            let path: String = get!("path");
            state.add_file(&path, "");
            emit(
                events::FS_CHANGED,
                &quark_protocol::fs::FsChanged { paths: vec![path] },
            );
            ok(())
        }
        "fs_create_dir" => {
            let path: String = get!("path");
            state.dirs.insert(path);
            ok(())
        }
        "fs_rename" => {
            let (from, to): (String, String) = (get!("from"), get!("to"));
            if let Some(content) = state.files.remove(&from) {
                state.add_file(&to, &content);
            }
            ok(())
        }
        "fs_delete" => {
            let path: String = get!("path");
            state
                .files
                .retain(|file, _| *file != path && !file.starts_with(&format!("{path}/")));
            state
                .dirs
                .retain(|dir| *dir != path && !dir.starts_with(&format!("{path}/")));
            ok(())
        }
        "fs_copy_into" => {
            let (from, to_dir): (String, String) = (get!("from"), get!("to_dir"));
            let created = format!("{to_dir}/copy of {}", name(&from));
            let content = state.files.get(&from).cloned().unwrap_or_default();
            state.add_file(&created, &content);
            ok(created)
        }
        "quick_open" => {
            let query: String = get!("query");
            let needle = query.to_lowercase();
            let found: Vec<FileMatch> = state
                .files
                .keys()
                .map(|path| (path, &path[data::ROOT.len() + 1..]))
                .filter(|(_, relative)| {
                    let mut chars = relative.chars().flat_map(char::to_lowercase);
                    needle.chars().all(|wanted| chars.any(|c| c == wanted))
                })
                .map(|(path, relative)| {
                    let lower = relative.to_lowercase();
                    let indices = lower
                        .find(&needle)
                        .filter(|_| !needle.is_empty())
                        .map(|start| {
                            let first = lower[..start].chars().count() as u32;
                            (first..first + needle.chars().count() as u32).collect()
                        })
                        .unwrap_or_default();
                    FileMatch {
                        path: path.clone(),
                        rel_path: relative.to_owned(),
                        score: 1,
                        indices,
                    }
                })
                .collect();
            ok(found)
        }
        "find_paths" => {
            let (query, limit): (String, usize) = (get!("query"), get!("limit"));
            ok(find_paths(state, &query, limit))
        }
        "search_run" => {
            let query: SearchQuery = get!("query");
            ok(search(state, &query))
        }
        "search_cancel" => ok(()),

        // ---- Source control ----------------------------------------------------
        "git_status" => {
            let file = |path: &str, staged, unstaged| GitFileStatus {
                rel_path: path.to_owned(),
                path: absolute(path),
                old_rel_path: None,
                staged,
                unstaged,
            };
            ok(GitStatus {
                is_repo: true,
                root: data::ROOT.to_owned(),
                branch: Some("main".to_owned()),
                head: Some("3f9c2ab41d7e".to_owned()),
                upstream: Some("origin/main".to_owned()),
                ahead: 2,
                behind: 0,
                files: vec![
                    file(
                        "README.md",
                        Some(GitChange::Modified),
                        Some(GitChange::Modified),
                    ),
                    file("scripts/plot.py", Some(GitChange::Added), None),
                    file("src/main.rs", None, Some(GitChange::Modified)),
                    file("web/app.tsx", None, Some(GitChange::Untracked)),
                ],
                operation: None,
            })
        }
        "git_line_changes" => {
            let path: String = get!("path");
            ok(if path.ends_with("src/main.rs") {
                vec![
                    LineChange {
                        kind: LineChangeKind::Modified,
                        start: 20,
                        end: 23,
                    },
                    LineChange {
                        kind: LineChangeKind::Added,
                        start: 37,
                        end: 41,
                    },
                    LineChange {
                        kind: LineChangeKind::Deleted,
                        start: 44,
                        end: 44,
                    },
                ]
            } else {
                Vec::new()
            })
        }

        // ---- Language intelligence ------------------------------------------------
        "lang_did_open" => {
            let path = args
                .get("doc")
                .and_then(|doc| doc.get("path"))
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            later(250, move || {
                let diagnostics = diagnostics_for(&path);
                if !diagnostics.is_empty() {
                    emit(
                        events::LANG_DIAGNOSTICS,
                        &FileDiagnostics {
                            path,
                            producer: "rust-analyzer".to_owned(),
                            version: None,
                            diagnostics,
                        },
                    );
                }
            });
            ok(())
        }
        "lang_did_change" | "lang_did_save" | "lang_did_close" | "lang_restart_server" => ok(()),
        "lang_diagnostics" => ok(Vec::<FileDiagnostics>::new()),
        "lang_servers" => ok(vec![
            ServerStatus {
                id: "rust-analyzer".to_owned(),
                name: "rust-analyzer".to_owned(),
                languages: vec![Language::Rust],
                state: ServerState::Ready,
                message: None,
                progress: None,
                command: Some("/home/ada/.cargo/bin/rust-analyzer".to_owned()),
                install: None,
                native: false,
            },
            ServerStatus {
                id: "native-python".to_owned(),
                name: "Python analysis (Ruff)".to_owned(),
                languages: vec![Language::Python],
                state: ServerState::Ready,
                message: None,
                progress: None,
                command: None,
                install: Some("bun add -g typescript-language-server typescript".to_owned()),
                native: true,
            },
            ServerStatus {
                id: "typescript".to_owned(),
                name: "TypeScript language server".to_owned(),
                languages: vec![Language::TypeScript, Language::JavaScript],
                state: ServerState::Missing,
                message: Some(
                    "Install it with: bun add -g typescript-language-server typescript".to_owned(),
                ),
                progress: None,
                command: None,
                install: None,
                native: false,
            },
        ]),
        "lang_completions" => {
            let item = |label: &str, kind, detail: &str| CompletionItem {
                label: label.to_owned(),
                kind: Some(kind),
                detail: Some(detail.to_owned()),
                source: "rust-analyzer".to_owned(),
                ..CompletionItem::default()
            };
            ok(CompletionList {
                items: vec![
                    CompletionItem {
                        documentation: Some(
                            "How many quarks of each flavour there are.".to_owned(),
                        ),
                        ..item(
                            "census",
                            SymbolKind::Method,
                            "fn(&self) -> HashMap<Flavor, usize>",
                        )
                    },
                    item("charge_thirds", SymbolKind::Method, "fn(&self) -> i32"),
                    item("clone", SymbolKind::Method, "fn(&self) -> Hadron"),
                    item("name", SymbolKind::Field, "&'static str"),
                    item("quarks", SymbolKind::Field, "Vec<Flavor>"),
                ],
                incomplete: false,
            })
        }
        "lang_documentation" => {
            let language: quark_protocol::Language = get!("language");
            ok(match language {
                quark_protocol::Language::Rust => {
                    serde_json::json!({"std::vec::Vec": "https://doc.rust-lang.org/std/vec/struct.Vec.html"})
                }
                quark_protocol::Language::Python => {
                    serde_json::json!({"pathlib": "https://docs.python.org/3/library/pathlib.html"})
                }
                quark_protocol::Language::Go => {
                    serde_json::json!({"net/http": "https://pkg.go.dev/net/http"})
                }
                _ => serde_json::json!({"Bun.serve": "https://bun.com/reference/bun/serve"}),
            })
        }
        "lang_hover" => {
            let at: Pos = get!("pos");
            ok(Some(Hover {
                crate_update: None,
                contents: "```rust\nfn charge_thirds(&self) -> i32\n```\n\nElectric charge in units of *e*, times three.".to_owned(),
                range: Some(Range::point(at)),
            }))
        }
        "lang_signature_help" | "lang_prepare_rename" | "lang_run_code_action" => ok(Value::Null),
        "lang_definition"
        | "lang_type_definition"
        | "lang_implementation"
        | "lang_references"
        | "lang_document_symbols"
        | "lang_workspace_symbols"
        | "lang_format"
        | "lang_code_actions"
        | "lang_inlay_hints"
        | "lang_semantic_tokens"
        | "lang_runnables" => ok(Vec::<Value>::new()),

        // ---- Terminals and tasks ------------------------------------------------------
        "term_spawn" => {
            let id = state.id();
            let info = TermInfo {
                id,
                title: "bash".to_owned(),
                program: "/usr/bin/bash".to_owned(),
                cwd: data::ROOT.to_owned(),
                pid: Some(4242),
            };
            state.terminals.push(info.clone());
            later(60, move || term_data(id, data::SHELL_BANNER));
            ok(info)
        }
        "term_write" => {
            let id: u32 = get!("id");
            let typed: String = get!("data");
            // Echo, as a terminal in canonical mode would.
            let echo = typed
                .replace('\r', "\r\n\x1b[1;32m❯\x1b[0m ")
                .replace('\x7f', "\x08 \x08");
            later(5, move || term_data(id, &echo));
            ok(())
        }
        "term_resize" => ok(()),
        "term_kill" => {
            let id: u32 = get!("id");
            state.terminals.retain(|terminal| terminal.id != id);
            later(5, move || {
                emit(events::TERM_EXIT, &TermExit { id, code: Some(0) })
            });
            ok(())
        }
        "term_list" => ok(state.terminals.clone()),
        "python_project" => ok(PythonProject {
            dir: data::ROOT.to_owned(),
            name: "hadron".to_owned(),
            is_python: true,
            environment: state.python.clone().map(|version| PythonEnvironment {
                path: absolute(".venv"),
                name: ".venv".to_owned(),
                version: Some(version),
                broken: false,
            }),
            system: Some("/usr/bin/python3".to_owned()),
            requires: Some(">=3.12".to_owned()),
            manifest: Some("pyproject.toml".to_owned()),
            can_record: true,
            has_uv: true,
            ..PythonProject::default()
        }),
        "python_versions" => {
            let version = |version: &str, installed: bool, fits: bool| PythonVersion {
                version: version.to_owned(),
                path: installed.then(|| format!("/usr/bin/python{version}")),
                prerelease: false,
                fits,
            };
            ok(vec![
                version("3.15.3", false, true),
                version("3.14.2", true, true),
                version("3.13.11", false, true),
                version("3.12.12", false, true),
                version("3.11.14", false, false),
            ])
        }
        "python_packages" => ok(state.packages.clone()),
        "python_task" => {
            let package = |name: &str, version: &str, declared: bool| PythonPackage {
                name: name.to_owned(),
                version: version.to_owned(),
                declared,
                editable: false,
            };
            let (id, label) = match get!("action") {
                PythonAction::Create { python, .. } => {
                    let version = python.trim_start_matches("/usr/bin/python");
                    state.python = Some(version.to_owned());
                    state.packages.clear();
                    ("create", "Create the Python environment".to_owned())
                }
                PythonAction::Install => {
                    state.packages = vec![
                        package("matplotlib", "3.11.0", true),
                        package("numpy", "2.5.1", true),
                        package("packaging", "26.2", false),
                        package("pillow", "12.4.0", false),
                    ];
                    ("install", "Install the dependencies".to_owned())
                }
                PythonAction::Add { packages, .. } => {
                    let label = format!("Add {}", packages.join(", "));
                    for name in packages {
                        state.packages.push(package(&name, "1.0.0", true));
                    }
                    ("add", label)
                }
                PythonAction::Remove { package } => {
                    state.packages.retain(|known| known.name != package);
                    ("remove", format!("Remove {package}"))
                }
            };
            ok(TaskSpec {
                id: format!("{PYTHON_TASK}{id}"),
                label,
                kind: TaskKind::Custom,
                program: "uv".to_owned(),
                ..TaskSpec::default()
            })
        }
        "python_changed" => ok(()),
        "dependency_projects" => ok(vec![DependencyProject {
            kind: Ecosystem::Rust,
            manifest: absolute("Cargo.toml"),
            place: "Cargo.toml".to_owned(),
            name: "hadron".to_owned(),
            tool: "cargo".to_owned(),
            missing: None,
            groups: vec![
                DependencyGroup::Normal,
                DependencyGroup::Dev,
                DependencyGroup::Build,
            ],
        }]),
        "dependencies_of" => ok(state.dependencies.clone()),
        "dependency_task" => {
            let label = match get!("action") {
                DependencyAction::Add {
                    packages, group, ..
                } => {
                    let label = format!("Add {}", packages.join(", "));
                    state
                        .dependencies
                        .extend(packages.into_iter().map(|name| Dependency {
                            name,
                            wanted: "1".to_owned(),
                            version: Some("1.0.0".to_owned()),
                            group,
                            ..Dependency::default()
                        }));
                    state
                        .dependencies
                        .sort_by_key(|known| (known.group, known.name.clone()));
                    label
                }
                DependencyAction::Remove { package, .. } => {
                    state.dependencies.retain(|known| known.name != package);
                    format!("Remove {package}")
                }
                _ => "Update the dependencies".to_owned(),
            };
            ok(TaskSpec {
                id: format!("{DEPENDENCY_TASK}demo"),
                label,
                kind: TaskKind::Custom,
                program: "cargo".to_owned(),
                ..TaskSpec::default()
            })
        }
        "run_targets" => ok(targets()),
        "task_running" => ok(Vec::<TaskRun>::new()),
        "task_run" => {
            let spec: TaskSpec = get!("task");
            let (run_id, term_id) = (state.id(), state.id());
            let run = TaskRun {
                run_id,
                term_id,
                task: spec,
                started_ms: js_sys::Date::now() as u64,
            };
            let started = run.clone();
            later(10, move || emit(events::TASK_STARTED, &started));
            for (index, line) in data::RUN_OUTPUT.split_inclusive("\r\n").enumerate() {
                let line = line.to_owned();
                later(120 + 180 * index as u64, move || term_data(term_id, &line));
            }
            later(1500, move || {
                emit(
                    events::TASK_FINISHED,
                    &TaskFinished {
                        run_id,
                        term_id,
                        exit_code: Some(0),
                        duration_ms: 1480,
                        cancelled: false,
                    },
                );
            });
            ok(run)
        }
        "task_stop" | "tests_cancel" => ok(()),
        "tasks_configure" => ok(absolute(".quark/tasks.toml")),
        "tests_discover" => ok(Vec::<Value>::new()),
        "tests_run" => ok(1u32),

        // ---- Debugger, assistant, browser: quiet stand-ins --------------------------------
        "debug_set_breakpoints"
        | "debug_adapters"
        | "debug_sessions"
        | "debug_threads"
        | "debug_stack"
        | "debug_scopes"
        | "debug_variables"
        | "ai_presets"
        | "ai_providers"
        | "ai_sessions"
        | "ai_tools"
        | "ai_models"
        | "browser_console" => ok(Vec::<Value>::new()),
        "debug_breakpoints" => ok(BTreeMap::<String, Value>::new()),
        "browser_show" | "browser_state" => ok(quark_protocol::browser::BrowserState::default()),
        "browser_annotate" | "browser_annotations" | "browser_forget_annotation" => {
            ok(quark_protocol::browser::Annotations::default())
        }
        "browser_hide" | "browser_set_bounds" | "browser_navigate" | "browser_back"
        | "browser_forward" | "browser_reload" | "browser_stop" | "browser_zoom"
        | "browser_new_tab" | "browser_select_tab" | "browser_close_tab" | "ai_cancel"
        | "ai_cancel_sign_in" | "git_stage" | "git_unstage" | "git_stage_all"
        | "git_unstage_all" | "git_discard" => ok(()),
        _ => None,
    }
}
