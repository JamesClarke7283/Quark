// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! Typed wrappers for every backend command.
//!
//! One function per `#[tauri::command]` in `src-tauri/src/commands`. The
//! function name is the command name and the parameter names are the
//! command's argument names, so the two lists must be kept in step.

use std::collections::BTreeMap;

use quark_protocol::{
    Location, Pos, Range, Result, TextEdit, WorkspaceEdit,
    ai::{
        AgentStatus, AiAnswer, AiCheckpoint, AiCommand, AiCommitRequest, AiSendRequest, AiSession,
        AiSessionSummary, AiSkill, AiToolInfo, ApprovalPolicy, McpOverview, McpScope,
        McpServerInput, ModelInfo, ProviderConfig, ProviderInput, ProviderPreset, ProviderProbe,
        SkillScope, ToolDecision,
    },
    browser::{Annotations, BrowserBounds, BrowserState, ConsoleEntry},
    debug::{
        BreakpointStatus, DebugAdapterInfo, DebugSessionId, DebugSessionInfo, DebugSpec,
        DebugThread, EvalResult, Scope, SourceBreakpoint, StackFrame, Variable,
    },
    dependencies::{Dependency, DependencyAction, DependencyProject},
    fs::{
        AppInfo, DirEntry, Eol, FileBytes, FileMatch, FileMeta, FileText, PathMatch,
        RecentWorkspace, WorkspaceInfo,
    },
    git::{
        BlameLine, CommitOptions, DiffTarget, FileDiff, GitBranch, GitCommit, GitFileStatus,
        GitOutput, GitStatus, LineChange,
    },
    lang::{
        CodeAction, CompletionItem, CompletionList, DocChange, DocOpen, DocSymbol, FileDiagnostics,
        Hover, InlayHint, RenameTarget, Runnable, SemanticToken, ServerStatus, SignatureHelp,
        WorkspaceSymbol,
    },
    python::{PythonAction, PythonPackage, PythonProject, PythonVersion},
    search::{ReplaceSummary, SearchQuery, SearchResults},
    settings::{Settings, WorkspaceSession},
    task::{RunTargets, TaskRun, TaskSpec},
    term::{TermId, TermInfo, TermOptions},
    testing::TestNode,
};

use crate::ipc;

/// Declares `pub async fn name(args…) -> Result<Ret>` that invokes the
/// backend command of the same name with the arguments as named fields.
macro_rules! commands {
    ($( $(#[$meta:meta])* fn $name:ident ( $($arg:ident : $ty:ty),* $(,)? ) -> $ret:ty; )*) => {
        $(
            $(#[$meta])*
            pub async fn $name($($arg: $ty),*) -> Result<$ret> {
                ipc::invoke(stringify!($name), &serde_json::json!({ $(stringify!($arg): $arg),* })).await
            }
        )*
    };
}

commands! {
    // ---- Application -------------------------------------------------------
    fn app_info() -> AppInfo;
    /// The stored settings and, when the settings file could not be read, a
    /// message explaining what happened to it.
    fn settings_load() -> (Settings, Option<String>);
    fn settings_save(settings: &Settings) -> ();
    /// Ask the user to pick a folder; `None` when they cancel.
    fn dialog_pick_folder() -> Option<String>;
    fn dialog_pick_file() -> Option<String>;
    fn dialog_save_file(default_path: &str) -> Option<String>;
    /// Open a URL or file with the system's default application.
    fn open_external(target: &str) -> ();
    /// Show a file in the system's file manager.
    fn reveal_in_file_manager(path: &str) -> ();
    fn clipboard_read() -> String;
    fn clipboard_write(text: &str) -> ();
    fn window_set_title(title: &str) -> ();
    fn window_toggle_fullscreen() -> ();
    /// Tell the backend whether there are unsaved changes; it asks before
    /// closing the window when there are.
    fn app_set_unsaved(unsaved: bool) -> ();
    fn app_quit() -> ();

    // ---- Workspace -----------------------------------------------------------
    fn workspace_open(path: &str) -> WorkspaceInfo;
    fn workspace_close() -> ();
    fn workspace_info() -> Option<WorkspaceInfo>;
    fn workspace_recent() -> Vec<RecentWorkspace>;
    fn workspace_remove_recent(path: &str) -> ();
    fn session_load() -> WorkspaceSession;
    fn session_save(session: &WorkspaceSession) -> ();

    // ---- Files ---------------------------------------------------------------
    fn fs_read_dir(path: &str) -> Vec<DirEntry>;
    fn fs_stat(path: &str) -> FileMeta;
    fn fs_read_text(path: &str) -> FileText;
    fn fs_write_text(path: &str, text: &str, eol: Eol, encoding: &str, bom: bool) -> FileMeta;
    fn fs_read_bytes(path: &str) -> FileBytes;
    fn fs_create_file(path: &str) -> ();
    fn fs_create_dir(path: &str) -> ();
    fn fs_rename(from: &str, to: &str) -> ();
    fn fs_delete(path: &str) -> ();
    /// Copy `from` into the directory `to_dir`; returns the path created.
    fn fs_copy_into(from: &str, to_dir: &str) -> String;
    fn quick_open(query: &str, limit: usize) -> Vec<FileMatch>;
    /// Files and folders for a path that is being typed (the assistant's
    /// `@`): the top of the workspace for an empty query, the contents of a
    /// folder for `folder/`, fuzzy matches otherwise.
    fn find_paths(query: &str, limit: usize) -> Vec<PathMatch>;
    /// Search the workspace. A newer search or `search_cancel` cancels it.
    fn search_run(query: &SearchQuery) -> SearchResults;
    fn search_cancel() -> ();
    fn search_replace(query: &SearchQuery, replacement: &str) -> ReplaceSummary;

    // ---- Source control -------------------------------------------------------
    fn git_status() -> GitStatus;
    fn git_diff_file(path: &str, target: DiffTarget) -> FileDiff;
    fn git_diff_commit_file(commit: &str, rel_path: &str) -> FileDiff;
    fn git_commit_files(commit: &str) -> Vec<GitFileStatus>;
    fn git_line_changes(path: &str, text: &str) -> Vec<LineChange>;
    fn git_stage(paths: &[String]) -> ();
    fn git_unstage(paths: &[String]) -> ();
    fn git_stage_all() -> ();
    fn git_unstage_all() -> ();
    fn git_discard(paths: &[String]) -> ();
    fn git_commit(options: &CommitOptions) -> GitCommit;
    fn git_branches() -> Vec<GitBranch>;
    fn git_checkout(name: &str) -> ();
    fn git_create_branch(name: &str, checkout: bool) -> ();
    fn git_delete_branch(name: &str, force: bool) -> ();
    fn git_log(skip: usize, limit: usize, path: Option<&str>) -> Vec<GitCommit>;
    fn git_blame(path: &str) -> Vec<BlameLine>;
    fn git_init() -> ();
    fn git_stash(message: Option<&str>, include_untracked: bool) -> ();
    fn git_stash_pop() -> ();
    fn git_fetch() -> GitOutput;
    fn git_pull() -> GitOutput;
    fn git_push() -> GitOutput;

    // ---- Language intelligence ---------------------------------------------------
    fn lang_did_open(doc: &DocOpen) -> ();
    fn lang_did_change(path: &str, version: i32, changes: &[DocChange]) -> ();
    fn lang_did_save(path: &str, text: Option<&str>) -> ();
    fn lang_did_close(path: &str) -> ();
    fn lang_completions(path: &str, pos: Pos, trigger: Option<&str>) -> CompletionList;
    fn lang_resolve_completion(item: &CompletionItem) -> CompletionItem;
    /// Official reference links by searchable name.
    fn lang_documentation(language: quark_protocol::Language) -> BTreeMap<String, String>;
    fn lang_hover(path: &str, pos: Pos) -> Option<Hover>;
    fn lang_signature_help(path: &str, pos: Pos) -> Option<SignatureHelp>;
    fn lang_definition(path: &str, pos: Pos) -> Vec<Location>;
    fn lang_type_definition(path: &str, pos: Pos) -> Vec<Location>;
    fn lang_implementation(path: &str, pos: Pos) -> Vec<Location>;
    fn lang_references(path: &str, pos: Pos) -> Vec<Location>;
    fn lang_document_symbols(path: &str) -> Vec<DocSymbol>;
    fn lang_workspace_symbols(query: &str) -> Vec<WorkspaceSymbol>;
    fn lang_prepare_rename(path: &str, pos: Pos) -> Option<RenameTarget>;
    fn lang_rename(path: &str, pos: Pos, new_name: &str) -> WorkspaceEdit;
    fn lang_format(path: &str, tab_size: u32, insert_spaces: bool) -> Vec<TextEdit>;
    fn lang_code_actions(path: &str, range: Range) -> Vec<CodeAction>;
    fn lang_run_code_action(token: &str) -> Option<WorkspaceEdit>;
    fn lang_inlay_hints(path: &str, range: Range) -> Vec<InlayHint>;
    fn lang_semantic_tokens(path: &str) -> Vec<SemanticToken>;
    /// What can be run from this file: entry points and tests, each with a
    /// ready task (the code lenses).
    fn lang_runnables(path: &str) -> Vec<Runnable>;
    fn lang_servers() -> Vec<ServerStatus>;
    fn lang_restart_server(id: &str) -> ();
    fn lang_diagnostics() -> Vec<FileDiagnostics>;

    // ---- Terminals ------------------------------------------------------------------
    fn term_spawn(options: &TermOptions) -> TermInfo;
    /// Send input; `data` is the text typed (UTF-8).
    fn term_write(id: TermId, data: &str) -> ();
    fn term_resize(id: TermId, cols: u16, rows: u16) -> ();
    fn term_kill(id: TermId) -> ();
    fn term_list() -> Vec<TermInfo>;

    // ---- Python environment -------------------------------------------------------------
    /// The Python project a file belongs to, and its environment.
    fn python_project(active_file: Option<&str>) -> PythonProject;
    fn python_versions(active_file: Option<&str>) -> Vec<PythonVersion>;
    fn python_packages(active_file: Option<&str>) -> Vec<PythonPackage>;
    /// The task that does this; give it to `task_run`.
    fn python_task(active_file: Option<&str>, action: &PythonAction) -> TaskSpec;
    /// The environment in the directory `path` is not what it was.
    fn python_changed(path: &str) -> ();

    // ---- Dependencies -------------------------------------------------------------------
    /// The projects of the folder that list what they depend on, that of the
    /// file first.
    fn dependency_projects(active_file: Option<&str>) -> Vec<DependencyProject>;
    fn dependencies_of(manifest: &str) -> Vec<Dependency>;
    /// The task that does this; give it to `task_run`.
    fn dependency_task(manifest: &str, action: &DependencyAction) -> TaskSpec;

    // ---- Build, run, test ---------------------------------------------------------------
    fn run_targets(active_file: Option<&str>) -> RunTargets;
    fn task_run(task: &TaskSpec, cols: u16, rows: u16) -> TaskRun;
    fn task_stop(run_id: u32) -> ();
    fn task_running() -> Vec<TaskRun>;
    /// Create `.quark/tasks.toml` from a template when it does not exist;
    /// returns its path.
    fn tasks_configure(active_file: Option<&str>) -> String;
    fn tests_discover() -> Vec<TestNode>;
    /// Run the tests with these ids (empty = all); returns the run id.
    fn tests_run(ids: &[String]) -> u32;
    fn tests_cancel(run_id: u32) -> ();

    // ---- Debugger ------------------------------------------------------------------------
    fn debug_adapters() -> Vec<DebugAdapterInfo>;
    fn debug_start(spec: &DebugSpec) -> DebugSessionInfo;
    fn debug_set_breakpoints(path: &str, breakpoints: &[SourceBreakpoint]) -> Vec<BreakpointStatus>;
    fn debug_breakpoints() -> BTreeMap<String, Vec<SourceBreakpoint>>;
    fn debug_resume(session: DebugSessionId, thread: Option<i64>) -> ();
    fn debug_pause(session: DebugSessionId, thread: Option<i64>) -> ();
    fn debug_step_over(session: DebugSessionId, thread: i64) -> ();
    fn debug_step_into(session: DebugSessionId, thread: i64) -> ();
    fn debug_step_out(session: DebugSessionId, thread: i64) -> ();
    fn debug_stop(session: DebugSessionId) -> ();
    fn debug_restart(session: DebugSessionId) -> DebugSessionInfo;
    fn debug_threads(session: DebugSessionId) -> Vec<DebugThread>;
    fn debug_stack(session: DebugSessionId, thread: i64) -> Vec<StackFrame>;
    fn debug_scopes(session: DebugSessionId, frame: i64) -> Vec<Scope>;
    fn debug_variables(session: DebugSessionId, variables_ref: i64) -> Vec<Variable>;
    fn debug_evaluate(session: DebugSessionId, frame: Option<i64>, expression: &str, context: &str) -> EvalResult;
    fn debug_send_input(session: DebugSessionId, text: &str) -> ();
    fn debug_sessions() -> Vec<DebugSessionInfo>;

    // ---- Assistant -------------------------------------------------------------------------
    fn ai_presets() -> Vec<ProviderPreset>;
    fn ai_providers() -> Vec<ProviderConfig>;
    fn ai_save_provider(input: &ProviderInput) -> ProviderConfig;
    fn ai_delete_provider(id: &str) -> ();
    fn ai_probe_provider(id: &str) -> ProviderProbe;
    fn ai_models(id: &str, refresh: bool) -> Vec<ModelInfo>;
    /// The agents Quark knows how to start (Claude Code, Codex …), and what
    /// was found of each on this machine.
    fn ai_agents() -> Vec<AgentStatus>;
    /// Look for them again. One that is found and has no provider gets one.
    fn ai_detect_agents() -> Vec<AgentStatus>;
    /// The commands the harness of an agent understands, called with a
    /// slash at the start of a message.
    fn ai_agent_commands(provider_id: &str) -> Vec<AiCommand>;
    /// Start "Sign in with ChatGPT"; returns the address that was opened in
    /// the browser.
    fn ai_sign_in(provider_id: Option<&str>) -> String;
    fn ai_cancel_sign_in() -> ();
    fn ai_sign_out(provider_id: &str) -> ();
    fn ai_sessions() -> Vec<AiSessionSummary>;
    fn ai_session(id: &str) -> AiSession;
    fn ai_create_session() -> AiSession;
    fn ai_delete_session(id: &str) -> ();
    fn ai_rename_session(id: &str, title: &str) -> ();
    fn ai_send(request: &AiSendRequest) -> ();
    /// Go on with a turn that ended in an error, without a new message:
    /// the request that failed is made again. The request's text is unused.
    fn ai_retry(request: &AiSendRequest) -> ();
    /// Take up the work of a conversation that was cut off by closing
    /// Quark. The request's text is unused.
    fn ai_resume(request: &AiSendRequest) -> ();
    /// Send a message that waits its turn now. While the assistant works
    /// that interrupts it.
    fn ai_steer(session_id: &str, queued_id: &str) -> ();
    /// Take a message that waits its turn out of the queue.
    fn ai_unqueue(session_id: &str, queued_id: &str) -> ();
    /// Answer the questions the assistant put with its `ask_user` tool,
    /// one answer per question.
    fn ai_answer(session_id: &str, call_id: &str, answers: &[AiAnswer]) -> ();
    /// Drop the goal a conversation works towards.
    fn ai_clear_goal(session_id: &str) -> ();
    /// Have the model write the message for the commit the user is about
    /// to make, from what that commit would record. Nothing is committed.
    fn ai_commit_message(request: &AiCommitRequest) -> String;
    /// Stop writing a commit message.
    fn ai_commit_message_cancel() -> ();
    fn ai_cancel(session_id: &str) -> ();
    fn ai_decide(session_id: &str, call_id: &str, decision: ToolDecision) -> ();
    /// Answer an agent that asks before it acts with one of the answers it
    /// offers.
    fn ai_choose(session_id: &str, call_id: &str, choice_id: &str) -> ();
    /// Change what the turn in progress may do without asking. Calls that
    /// are waiting and need no answer any more go ahead.
    fn ai_set_approval(session_id: &str, approval: ApprovalPolicy) -> ();
    /// Take back what the assistant's file tools changed in its latest
    /// turn that is not undone yet; the files are as they were before it.
    fn ai_undo_changes(session_id: &str) -> AiCheckpoint;
    /// Bring back the changes that were undone last.
    fn ai_redo_changes(session_id: &str) -> AiCheckpoint;
    fn ai_tools() -> Vec<AiToolInfo>;
    /// The skills a `$` in a message can call.
    fn ai_skills() -> Vec<AiSkill>;
    /// Start a new skill from a template; returns the path of its `SKILL.md`.
    fn ai_create_skill(name: &str, scope: SkillScope) -> String;
    /// The MCP servers that are configured and how each one is doing.
    /// Changes are announced with `ai:mcp-changed`.
    fn ai_mcp_servers() -> McpOverview;
    fn ai_mcp_save(input: &McpServerInput) -> ();
    fn ai_mcp_remove(name: &str, scope: McpScope) -> ();
    fn ai_mcp_set_enabled(name: &str, scope: McpScope, enabled: bool) -> ();
    /// Allow a server that the open folder defines to start.
    fn ai_mcp_trust(name: &str) -> ();
    fn ai_mcp_restart(name: &str) -> ();

    // ---- Browser pane ----------------------------------------------------------------------
    /// Show the browser pane at `bounds` (CSS pixels of the main window),
    /// loading `url` if it is not open yet.
    fn browser_show(url: Option<&str>, bounds: BrowserBounds) -> BrowserState;
    fn browser_hide() -> ();
    fn browser_set_bounds(bounds: BrowserBounds) -> ();
    /// Open what was typed: an address, or words to search for.
    fn browser_navigate(url: &str) -> ();
    /// Open an empty tab in front of the others.
    fn browser_new_tab() -> ();
    fn browser_select_tab(id: u64) -> ();
    fn browser_close_tab(id: u64) -> ();
    fn browser_stop() -> ();
    /// Show pages so many steps larger or smaller, or as they are for 0.
    fn browser_zoom(steps: i32) -> ();
    fn browser_back() -> ();
    fn browser_forward() -> ();
    fn browser_reload() -> ();
    fn browser_state() -> BrowserState;
    fn browser_console() -> Vec<ConsoleEntry>;
    /// Let the user pin notes to the page in the pane, or stop. While `on`,
    /// a click on the page asks for a note; `color` and `ink` are the
    /// colours of the marks.
    fn browser_annotate(on: bool, color: &str, ink: &str) -> Annotations;
    /// The notes pinned so far, and whether the page is taking more.
    fn browser_annotations() -> Annotations;
    /// Drop one note by its number, or all of them for 0.
    fn browser_forget_annotation(number: u32) -> Annotations;
}
