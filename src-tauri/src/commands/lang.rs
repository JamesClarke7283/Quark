// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! Language intelligence: forwards to `quark-lang`.

use std::path::Path;

use quark_protocol::{
    Language, Location, Pos, Range, Result, TextEdit, WorkspaceEdit,
    lang::{
        CodeAction, CompletionItem, CompletionList, DocChange, DocOpen, DocSymbol, FileDiagnostics,
        Hover, InlayHint, RenameTarget, Runnable, SemanticToken, ServerStatus, SignatureHelp,
        WorkspaceSymbol,
    },
};

use super::App;

// The four commands that keep the backend's copy of a document in step with
// the editor are synchronous on purpose. Tauri runs such commands one after
// another, in the order the interface sent them; asynchronous ones start on
// a thread pool and may overtake each other, which would apply two quick
// edits in the wrong order and leave the copy — and everything computed
// from it — wrong until the next save. Running them inline also means that
// a question asked right after an edit is answered about the edited text.
// None of them waits for anything: they update the copy and hand the rest
// to background tasks.

#[tauri::command(rename_all = "snake_case")]
pub fn lang_did_open(state: App<'_>, doc: DocOpen) -> Result<()> {
    tauri::async_runtime::block_on(state.lang.did_open(doc))
}

#[tauri::command(rename_all = "snake_case")]
pub fn lang_did_change(
    state: App<'_>,
    path: String,
    version: i32,
    changes: Vec<DocChange>,
) -> Result<()> {
    tauri::async_runtime::block_on(state.lang.did_change(&path, version, changes))
}

#[tauri::command(rename_all = "snake_case")]
pub fn lang_did_save(state: App<'_>, path: String, text: Option<String>) -> Result<()> {
    tauri::async_runtime::block_on(state.lang.did_save(&path, text))
}

#[tauri::command(rename_all = "snake_case")]
pub fn lang_did_close(state: App<'_>, path: String) -> Result<()> {
    tauri::async_runtime::block_on(state.lang.did_close(&path))
}

#[tauri::command(rename_all = "snake_case")]
pub async fn lang_completions(
    state: App<'_>,
    path: String,
    pos: Pos,
    trigger: Option<String>,
) -> Result<CompletionList> {
    state.lang.completions(&path, pos, trigger).await
}

#[tauri::command(rename_all = "snake_case")]
pub async fn lang_resolve_completion(
    state: App<'_>,
    item: CompletionItem,
) -> Result<CompletionItem> {
    state.lang.resolve_completion(item).await
}

/// Load the selected language's documentation index.
#[tauri::command(rename_all = "snake_case")]
pub async fn lang_documentation(
    language: Language,
) -> Result<std::collections::BTreeMap<String, String>> {
    quark_lang::documentation(language).await
}

#[tauri::command(rename_all = "snake_case")]
pub async fn lang_hover(state: App<'_>, path: String, pos: Pos) -> Result<Option<Hover>> {
    state.lang.hover(&path, pos).await
}

#[tauri::command(rename_all = "snake_case")]
pub async fn lang_signature_help(
    state: App<'_>,
    path: String,
    pos: Pos,
) -> Result<Option<SignatureHelp>> {
    state.lang.signature_help(&path, pos).await
}

#[tauri::command(rename_all = "snake_case")]
pub async fn lang_definition(state: App<'_>, path: String, pos: Pos) -> Result<Vec<Location>> {
    state.lang.definition(&path, pos).await
}

#[tauri::command(rename_all = "snake_case")]
pub async fn lang_type_definition(state: App<'_>, path: String, pos: Pos) -> Result<Vec<Location>> {
    state.lang.type_definition(&path, pos).await
}

#[tauri::command(rename_all = "snake_case")]
pub async fn lang_implementation(state: App<'_>, path: String, pos: Pos) -> Result<Vec<Location>> {
    state.lang.implementation(&path, pos).await
}

#[tauri::command(rename_all = "snake_case")]
pub async fn lang_references(state: App<'_>, path: String, pos: Pos) -> Result<Vec<Location>> {
    state.lang.references(&path, pos).await
}

#[tauri::command(rename_all = "snake_case")]
pub async fn lang_document_symbols(state: App<'_>, path: String) -> Result<Vec<DocSymbol>> {
    state.lang.document_symbols(&path).await
}

#[tauri::command(rename_all = "snake_case")]
pub async fn lang_workspace_symbols(state: App<'_>, query: String) -> Result<Vec<WorkspaceSymbol>> {
    state.lang.workspace_symbols(&query).await
}

#[tauri::command(rename_all = "snake_case")]
pub async fn lang_prepare_rename(
    state: App<'_>,
    path: String,
    pos: Pos,
) -> Result<Option<RenameTarget>> {
    state.lang.prepare_rename(&path, pos).await
}

#[tauri::command(rename_all = "snake_case")]
pub async fn lang_rename(
    state: App<'_>,
    path: String,
    pos: Pos,
    new_name: String,
) -> Result<WorkspaceEdit> {
    state.lang.rename(&path, pos, &new_name).await
}

#[tauri::command(rename_all = "snake_case")]
pub async fn lang_format(
    state: App<'_>,
    path: String,
    tab_size: u32,
    insert_spaces: bool,
) -> Result<Vec<TextEdit>> {
    state.lang.format(&path, tab_size, insert_spaces).await
}

#[tauri::command(rename_all = "snake_case")]
pub async fn lang_code_actions(
    state: App<'_>,
    path: String,
    range: Range,
) -> Result<Vec<CodeAction>> {
    state.lang.code_actions(&path, range).await
}

#[tauri::command(rename_all = "snake_case")]
pub async fn lang_run_code_action(state: App<'_>, token: String) -> Result<Option<WorkspaceEdit>> {
    state.lang.run_code_action(&token).await
}

#[tauri::command(rename_all = "snake_case")]
pub async fn lang_inlay_hints(
    state: App<'_>,
    path: String,
    range: Range,
) -> Result<Vec<InlayHint>> {
    state.lang.inlay_hints(&path, range).await
}

#[tauri::command(rename_all = "snake_case")]
pub async fn lang_semantic_tokens(state: App<'_>, path: String) -> Result<Vec<SemanticToken>> {
    state.lang.semantic_tokens(&path).await
}

/// The "Run" and "Test" markers of a file: rust-analyzer's runnables for
/// Rust when it is running, otherwise what Quark's own scanners find (which
/// is how Go's programs, tests and benchmarks are found).
#[tauri::command(rename_all = "snake_case")]
pub async fn lang_runnables(state: App<'_>, path: String) -> Result<Vec<Runnable>> {
    let language = Language::from_path(&path);
    let sites = if language == Language::Rust {
        let found = state.lang.rust_runnables(&path).await?;
        if !found.is_empty() {
            return Ok(found);
        }
        state
            .lang
            .document_text(&path)
            .map(|text| quark_run::rust_runnable_sites(&text))
            .unwrap_or_default()
    } else if language == Language::Go {
        let is_test_file = path.ends_with("_test.go");
        state
            .lang
            .document_text(&path)
            .map(|text| quark_run::go_runnable_sites(&text, is_test_file))
            .unwrap_or_default()
    } else {
        state.lang.runnable_sites(&path).await?
    };
    let Ok(ctx) = state.run_context(Some(path.clone())) else {
        return Ok(Vec::new());
    };
    super::blocking(move || {
        Ok(sites
            .into_iter()
            .filter_map(|site| {
                let task = quark_run::task_for_site(&ctx, Path::new(&path), &site)?;
                Some(Runnable {
                    label: site.label,
                    kind: site.kind,
                    range: site.range,
                    task,
                })
            })
            .collect())
    })
    .await
}

#[tauri::command(rename_all = "snake_case")]
pub fn lang_servers(state: App<'_>) -> Vec<ServerStatus> {
    state.lang.servers()
}

#[tauri::command(rename_all = "snake_case")]
pub async fn lang_restart_server(state: App<'_>, id: String) -> Result<()> {
    state.lang.restart_server(&id).await
}

#[tauri::command(rename_all = "snake_case")]
pub fn lang_diagnostics(state: App<'_>) -> Vec<FileDiagnostics> {
    state.lang.diagnostics(None)
}
