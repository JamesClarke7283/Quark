// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! The questions the editor asks about code, answered by the document's
//! language server, by native analysis, or by both.
//!
//! Where both can answer, the server's answer is preferred and native
//! analysis fills in when the server has none. Completion asks both at once
//! and does not let a slow server hold the list back; formatting of Python,
//! JavaScript and TypeScript is always native, so that a project is
//! formatted the same way whatever server happens to be installed.

use std::{sync::Arc, time::Duration};

use quark_protocol::{
    Error, Language, Location, Pos, Range, Result, TextEdit, WorkspaceEdit,
    lang::{
        CodeAction, CompletionItem, CompletionList, DocSymbol, Hover, InlayHint, RenameTarget,
        Runnable, RunnableSite, SemanticToken, SignatureHelp, WorkspaceSymbol,
    },
};
use serde_json::{Value, json};

use super::{
    Inner, LangService, Snapshot, Stored,
    server::{Server, describe},
    words,
};
use crate::{
    diff,
    lsp::{
        caps::ServerCaps,
        connection::RequestError,
        convert::{self, Mapper, Texts, lsp_position, lsp_range},
        rpc, wire,
    },
    servers::Slot,
    uri,
};

/// How long a server gets for what the user is waiting on.
const INTERACTIVE_TIMEOUT: Duration = Duration::from_secs(10);
/// How long a server gets for formatting, renaming and commands.
const SLOW_TIMEOUT: Duration = Duration::from_secs(30);
/// How long completion waits for a server when native results are at hand.
const SERVER_PATIENCE: Duration = Duration::from_millis(400);
/// How long a request waits for a server that is still starting.
const STARTUP_WAIT: Duration = Duration::from_secs(3);
/// The most completion items handed to the interface at once.
const MAX_COMPLETIONS: usize = 1500;
/// The most code actions remembered for running later.
const MAX_ACTION_TOKENS: usize = 512;
const MAX_SYMBOLS: usize = 500;

/// A document and the server that knows it, for one request.
struct Target {
    doc: Snapshot,
    server: Option<Arc<Server>>,
}

impl Target {
    /// The server and the document's URI, when the server can do what
    /// `wanted` checks for.
    fn capable(
        &self,
        wanted: impl Fn(&ServerCaps) -> bool,
    ) -> Option<(&Arc<Server>, &str, ServerCaps)> {
        let server = self.server.as_ref()?;
        let uri = self.doc.uri.as_deref()?;
        let caps = server.caps();
        wanted(&caps).then_some((server, uri, caps))
    }

    fn mapper(&self, caps: &ServerCaps) -> Mapper<'_> {
        Mapper::new(Some(&self.doc.text), caps.encoding)
    }

    /// `{ textDocument, position }` for the server.
    fn at(&self, uri: &str, caps: &ServerCaps, pos: Pos) -> Value {
        json!({
            "textDocument": { "uri": uri },
            "position": lsp_position(&self.doc.text, caps.encoding, pos),
        })
    }

    /// The document itself, for converting positions in answers about it.
    fn texts(&self, uri: &str, caps: &ServerCaps) -> Texts {
        let mut texts = Texts::new(caps.encoding);
        texts.insert(
            uri,
            Some(self.doc.path.clone()),
            Some(self.doc.text.clone()),
        );
        texts
    }
}

/// Note a failed request in the log, unless failing was the point.
fn log_failure(server: &Server, method: &str, error: &RequestError) {
    if let RequestError::Rpc(error) = error
        && matches!(
            error.code,
            rpc::REQUEST_CANCELLED | rpc::CONTENT_MODIFIED | rpc::SERVER_CANCELLED
        )
    {
        return;
    }
    log::debug!("{}: {method} failed: {}", server.spec.name, describe(error));
}

/// The server's items, best first, then the native ones it did not already
/// offer. `server_late` says the server was not waited for.
pub(crate) fn merge_completions(
    server: Option<CompletionList>,
    server_late: bool,
    native: Option<CompletionList>,
) -> CompletionList {
    let mut list = server.unwrap_or_default();
    list.incomplete |= server_late;
    // A server sends its items in no particular order and says in
    // `sortText` how they rank (the label where it gives none): putting
    // them in that order is the client's job.
    let rank = |item: &CompletionItem| item.sort_text.clone().unwrap_or_else(|| item.label.clone());
    list.items.sort_by_cached_key(rank);
    if let Some(mut native) = native {
        native.items.sort_by_cached_key(rank);
        list.incomplete |= native.incomplete;
        let known: std::collections::HashSet<String> =
            list.items.iter().map(|item| item.label.clone()).collect();
        list.items.extend(
            native
                .items
                .into_iter()
                .filter(|item| !known.contains(&item.label)),
        );
    }
    list
}

/// Server actions first, then the native ones that are not among them.
pub(crate) fn merge_actions(
    mut server: Vec<CodeAction>,
    native: Vec<CodeAction>,
) -> Vec<CodeAction> {
    for action in native {
        if !server.iter().any(|known| known.title == action.title) {
            server.push(action);
        }
    }
    server
}

impl Inner {
    /// The document at `path` with the server that knows it. Waits a
    /// moment for a server that is still starting.
    async fn target(&self, path: &str) -> Option<Target> {
        let starting = {
            let state = self.state.lock();
            let doc = state.docs.get(&uri::path_key(path))?;
            Slot::for_language(doc.language)
                .and_then(|slot| state.slots[slot.index()].server.clone())
                .filter(|server| !server.is_ready())
        };
        if let Some(server) = starting {
            server.wait_ready(STARTUP_WAIT).await;
        }
        let state = self.state.lock();
        let doc = state.docs.get(&uri::path_key(path))?;
        let server = state
            .ready_server(doc.language)
            .filter(|server| {
                doc.uri
                    .as_ref()
                    .is_some_and(|uri| server.shared.lock().open.contains(uri))
            })
            .cloned();
        Some(Target {
            doc: state.snapshot(doc),
            server,
        })
    }

    /// The running server that handed out something in `epoch`.
    fn server_of(&self, slot: Slot, epoch: u64) -> Option<Arc<Server>> {
        let state = self.state.lock();
        state.slots[slot.index()]
            .server
            .as_ref()
            .filter(|server| server.epoch == epoch && server.is_ready())
            .cloned()
    }

    /// Ask the server; `None` when it has no answer. Failures are logged.
    async fn ask(
        &self,
        server: &Arc<Server>,
        method: &str,
        params: Value,
        limit: Duration,
    ) -> Option<Value> {
        match server.request(method, params, limit).await {
            Ok(Value::Null) => None,
            Ok(value) => Some(value),
            Err(error) => {
                log_failure(server, method, &error);
                None
            }
        }
    }

    /// Like [`Inner::ask`], for requests that a newer one of the same
    /// `kind` makes pointless.
    async fn ask_latest(
        &self,
        server: &Arc<Server>,
        target: &Target,
        kind: &'static str,
        method: &str,
        params: Value,
    ) -> Option<Value> {
        let serial = self.next();
        match server
            .request_latest(
                &target.doc.path,
                kind,
                serial,
                method,
                params,
                INTERACTIVE_TIMEOUT,
            )
            .await
        {
            Ok(Value::Null) => None,
            Ok(value) => Some(value),
            Err(error) => {
                log_failure(server, method, &error);
                None
            }
        }
    }

    async fn server_completions(
        &self,
        target: &Target,
        pos: Pos,
        trigger: Option<String>,
    ) -> Option<CompletionList> {
        let (server, uri, caps) = target.capable(|caps| caps.completion)?;
        let mut params = target.at(uri, &caps, pos);
        // 1: invoked, 2: typed one of the server's trigger characters.
        params["context"] = match trigger.filter(|typed| caps.completion_triggers.contains(typed)) {
            Some(character) => json!({ "triggerKind": 2, "triggerCharacter": character }),
            None => json!({ "triggerKind": 1 }),
        };
        let value = self
            .ask_latest(
                server,
                target,
                "completion",
                "textDocument/completion",
                params,
            )
            .await?;
        let (raw_items, incomplete) = wire::completion_list(value);
        let truncated = raw_items.len() > MAX_COMPLETIONS;
        let mapper = target.mapper(&caps);
        let mut items = Vec::with_capacity(raw_items.len().min(MAX_COMPLETIONS));
        let mut tokens = self.tokens.lock();
        // Only the newest list can still be on screen.
        tokens
            .completions
            .retain(|_, stored| stored.slot != server.slot);
        for raw in raw_items.into_iter().take(MAX_COMPLETIONS) {
            let Some(mut item) = convert::completion_item(&raw, &mapper, &server.spec.name) else {
                continue;
            };
            if caps.completion_resolve {
                let token = self.next();
                item.resolve = Some(token.to_string());
                tokens.completions.insert(
                    token,
                    Stored {
                        slot: server.slot,
                        epoch: server.epoch,
                        path: target.doc.path.clone(),
                        raw,
                    },
                );
            }
            items.push(item);
        }
        Some(CompletionList {
            items,
            incomplete: incomplete || truncated,
        })
    }

    /// A go-to request: `method` at `pos`, answered with locations.
    async fn server_locations(
        &self,
        target: &Target,
        pos: Pos,
        method: &str,
        wanted: fn(&ServerCaps) -> bool,
        references: bool,
    ) -> Vec<Location> {
        let Some((server, uri, caps)) = target.capable(wanted) else {
            return Vec::new();
        };
        let mut params = target.at(uri, &caps, pos);
        if references {
            params["context"] = json!({ "includeDeclaration": true });
        }
        let Some(value) = self.ask(server, method, params, INTERACTIVE_TIMEOUT).await else {
            return Vec::new();
        };
        let found = wire::locations(value);
        let texts = self
            .texts(
                caps.encoding,
                found.iter().map(|location| location.uri.clone()),
            )
            .await;
        convert::locations(&found, &texts)
    }

    /// Turn the steps of a server's workspace edit into Quark's.
    async fn convert_edit(&self, caps: &ServerCaps, changes: &[wire::Change]) -> WorkspaceEdit {
        let uris: Vec<String> = wire::change_uris(changes).map(str::to_owned).collect();
        let texts = self.texts(caps.encoding, uris).await;
        convert::workspace_edit(changes, &texts)
    }
}

impl LangService {
    /// What could be typed at `pos`. `trigger` is the character that was
    /// just typed, when typing it is what asked.
    pub async fn completions(
        &self,
        path: &str,
        pos: Pos,
        trigger: Option<String>,
    ) -> Result<CompletionList> {
        let inner = &self.inner;
        let Some(target) = inner.target(path).await else {
            return Ok(CompletionList::default());
        };
        let server = inner.server_completions(&target, pos, trigger);
        if !quark_analysis::supports(target.doc.language) {
            let list = merge_completions(server.await, false, None);
            return Ok(words::or_words(
                list,
                &target.doc,
                pos,
                target.server.is_some(),
            ));
        }
        let native = inner.native(&target.doc, move |source, index, options| {
            quark_analysis::completions(source, pos, index, options)
        });
        // The native list is there in a moment; a server that takes longer
        // is left behind and the list marked as unfinished.
        let (native, server) = tokio::join!(native, tokio::time::timeout(SERVER_PATIENCE, server));
        let late = server.is_err() && target.server.is_some();
        let list = merge_completions(server.ok().flatten(), late, native);
        Ok(words::or_words(
            list,
            &target.doc,
            pos,
            target.server.is_some(),
        ))
    }

    /// Fill in what the server left out of a completion item (its
    /// documentation, the imports it adds).
    pub async fn resolve_completion(&self, item: CompletionItem) -> Result<CompletionItem> {
        let inner = &self.inner;
        let stored = item
            .resolve
            .as_deref()
            .and_then(|token| token.parse::<u64>().ok())
            .and_then(|token| {
                let tokens = inner.tokens.lock();
                let stored = tokens.completions.get(&token)?;
                Some((
                    stored.slot,
                    stored.epoch,
                    stored.path.clone(),
                    stored.raw.clone(),
                ))
            });
        let Some((slot, epoch, path, raw)) = stored else {
            return Ok(item);
        };
        let (Some(server), Some(doc)) = (inner.server_of(slot, epoch), inner.snapshot(&path))
        else {
            return Ok(item);
        };
        match server
            .request("completionItem/resolve", raw, INTERACTIVE_TIMEOUT)
            .await
        {
            Ok(resolved) => {
                let mapper = Mapper::new(Some(&doc.text), server.encoding());
                Ok(convert::resolved_completion(item, &resolved, &mapper))
            }
            Err(error) => {
                log_failure(&server, "completionItem/resolve", &error);
                Ok(item)
            }
        }
    }

    /// What is known about the symbol at `pos`, as Markdown.
    pub async fn hover(&self, path: &str, pos: Pos) -> Result<Option<Hover>> {
        let inner = &self.inner;
        let Some(target) = inner.target(path).await else {
            return Ok(None);
        };
        if super::cargo::manifest(path)
            && let Some(hover) = inner.cargo_hover(&target.doc, pos).await
        {
            return Ok(Some(hover));
        }
        if let Some((server, uri, caps)) = target.capable(|caps| caps.hover) {
            let params = target.at(uri, &caps, pos);
            let hover = inner
                .ask_latest(server, &target, "hover", "textDocument/hover", params)
                .await
                .and_then(|value| convert::hover(value, &target.mapper(&caps)));
            if hover.is_some() {
                return Ok(hover);
            }
        }
        Ok(inner
            .native(&target.doc, move |source, index, _| {
                quark_analysis::hover(source, pos, index)
            })
            .await
            .flatten())
    }

    /// The signature of the call `pos` is inside.
    pub async fn signature_help(&self, path: &str, pos: Pos) -> Result<Option<SignatureHelp>> {
        let inner = &self.inner;
        let Some(target) = inner.target(path).await else {
            return Ok(None);
        };
        if let Some((server, uri, caps)) = target.capable(|caps| caps.signature_help) {
            let params = target.at(uri, &caps, pos);
            let help = inner
                .ask_latest(
                    server,
                    &target,
                    "signature",
                    "textDocument/signatureHelp",
                    params,
                )
                .await
                .and_then(convert::signature_help);
            if help.is_some() {
                return Ok(help);
            }
        }
        Ok(inner
            .native(&target.doc, move |source, index, _| {
                quark_analysis::signature_help(source, pos, index)
            })
            .await
            .flatten())
    }

    /// Where the symbol at `pos` is defined.
    pub async fn definition(&self, path: &str, pos: Pos) -> Result<Vec<Location>> {
        let inner = &self.inner;
        let Some(target) = inner.target(path).await else {
            return Ok(Vec::new());
        };
        let found = inner
            .server_locations(
                &target,
                pos,
                "textDocument/definition",
                |caps| caps.definition,
                false,
            )
            .await;
        if !found.is_empty() {
            return Ok(found);
        }
        Ok(inner
            .native(&target.doc, move |source, index, _| {
                quark_analysis::definition(source, pos, index)
            })
            .await
            .unwrap_or_default())
    }

    /// Where the type of the symbol at `pos` is defined.
    pub async fn type_definition(&self, path: &str, pos: Pos) -> Result<Vec<Location>> {
        let inner = &self.inner;
        let Some(target) = inner.target(path).await else {
            return Ok(Vec::new());
        };
        Ok(inner
            .server_locations(
                &target,
                pos,
                "textDocument/typeDefinition",
                |caps| caps.type_definition,
                false,
            )
            .await)
    }

    /// The implementations of the trait, interface or method at `pos`.
    pub async fn implementation(&self, path: &str, pos: Pos) -> Result<Vec<Location>> {
        let inner = &self.inner;
        let Some(target) = inner.target(path).await else {
            return Ok(Vec::new());
        };
        Ok(inner
            .server_locations(
                &target,
                pos,
                "textDocument/implementation",
                |caps| caps.implementation,
                false,
            )
            .await)
    }

    /// Every use of the symbol at `pos`, its declaration included.
    pub async fn references(&self, path: &str, pos: Pos) -> Result<Vec<Location>> {
        let inner = &self.inner;
        let Some(target) = inner.target(path).await else {
            return Ok(Vec::new());
        };
        let found = inner
            .server_locations(
                &target,
                pos,
                "textDocument/references",
                |caps| caps.references,
                true,
            )
            .await;
        if !found.is_empty() {
            return Ok(found);
        }
        Ok(inner
            .native(&target.doc, move |source, index, _| {
                quark_analysis::references(source, pos, index)
            })
            .await
            .unwrap_or_default())
    }

    /// The outline of the document.
    pub async fn document_symbols(&self, path: &str) -> Result<Vec<DocSymbol>> {
        let inner = &self.inner;
        let Some(target) = inner.target(path).await else {
            return Ok(Vec::new());
        };
        if let Some((server, uri, caps)) = target.capable(|caps| caps.document_symbol) {
            let params = json!({ "textDocument": { "uri": uri } });
            let symbols = inner
                .ask(
                    server,
                    "textDocument/documentSymbol",
                    params,
                    INTERACTIVE_TIMEOUT,
                )
                .await
                .map(|value| convert::document_symbols(value, &target.mapper(&caps)))
                .unwrap_or_default();
            if !symbols.is_empty() {
                return Ok(symbols);
            }
        }
        Ok(inner
            .native(&target.doc, |source, _, _| {
                quark_analysis::document_symbols(source)
            })
            .await
            .unwrap_or_default())
    }

    /// Symbols anywhere in the workspace whose name matches `query`.
    pub async fn workspace_symbols(&self, query: &str) -> Result<Vec<WorkspaceSymbol>> {
        let inner = &self.inner;
        let servers: Vec<Arc<Server>> = {
            let state = inner.state.lock();
            state
                .slots
                .iter()
                .filter_map(|slot| slot.server.clone())
                .filter(|server| server.is_ready() && server.caps().workspace_symbol)
                .collect()
        };
        let mut out = Vec::new();
        for server in servers {
            let Some(value) = inner
                .ask(
                    &server,
                    "workspace/symbol",
                    json!({ "query": query }),
                    INTERACTIVE_TIMEOUT,
                )
                .await
            else {
                continue;
            };
            let mut found: Vec<wire::SymbolInformation> =
                wire::parse_list("workspace symbol", value);
            found.truncate(MAX_SYMBOLS.saturating_sub(out.len()));
            let texts = inner
                .texts(
                    server.encoding(),
                    found.iter().map(|symbol| symbol.location.uri.clone()),
                )
                .await;
            out.extend(convert::workspace_symbols(&found, &texts));
        }
        Ok(out)
    }

    /// Whether the symbol at `pos` can be renamed, and what it is called.
    pub async fn prepare_rename(&self, path: &str, pos: Pos) -> Result<Option<RenameTarget>> {
        let inner = &self.inner;
        let Some(target) = inner.target(path).await else {
            return Ok(None);
        };
        if let Some((server, uri, caps)) = target.capable(|caps| caps.rename) {
            if !caps.prepare_rename {
                // The server renames without saying what: the word it is.
                return Ok(convert::identifier_at(&target.doc.text, pos).map(|range| {
                    RenameTarget {
                        placeholder: target.doc.text.slice(range),
                        range,
                    }
                }));
            }
            let params = target.at(uri, &caps, pos);
            return Ok(
                match server
                    .request("textDocument/prepareRename", params, INTERACTIVE_TIMEOUT)
                    .await
                {
                    Ok(value) => {
                        convert::prepare_rename(value, &target.doc.text, caps.encoding, pos)
                    }
                    // "Cannot rename this" arrives as an error from some.
                    Err(error) => {
                        log_failure(server, "textDocument/prepareRename", &error);
                        None
                    }
                },
            );
        }
        Ok(inner
            .native(&target.doc, move |source, _, _| {
                quark_analysis::prepare_rename(source, pos)
            })
            .await
            .flatten())
    }

    /// The edits that rename the symbol at `pos` to `new_name` everywhere.
    pub async fn rename(&self, path: &str, pos: Pos, new_name: &str) -> Result<WorkspaceEdit> {
        let inner = &self.inner;
        let Some(target) = inner.target(path).await else {
            return Ok(WorkspaceEdit::default());
        };
        let mut failure = None;
        if let Some((server, uri, caps)) = target.capable(|caps| caps.rename) {
            let mut params = target.at(uri, &caps, pos);
            params["newName"] = Value::from(new_name);
            match server
                .request("textDocument/rename", params, SLOW_TIMEOUT)
                .await
            {
                Ok(value) => {
                    let changes = wire::workspace_edit(value);
                    let edit = inner.convert_edit(&caps, &changes).await;
                    if !edit.is_empty() {
                        return Ok(edit);
                    }
                }
                Err(error) => {
                    failure = Some(Error::remote(format!(
                        "{} could not rename this: {}",
                        server.spec.name,
                        describe(&error)
                    )));
                }
            }
        }
        let new_name = new_name.to_owned();
        let native = inner
            .native(&target.doc, move |source, index, _| {
                quark_analysis::rename(source, pos, &new_name, index)
            })
            .await
            .flatten();
        match (native, failure) {
            (Some(edit), _) => Ok(edit),
            (None, Some(failure)) => Err(failure),
            (None, None) => Ok(WorkspaceEdit::default()),
        }
    }

    /// Format the whole document. The result is the smallest set of edits
    /// against the current text, so that cursors and undo history survive.
    pub async fn format(
        &self,
        path: &str,
        tab_size: u32,
        insert_spaces: bool,
    ) -> Result<Vec<TextEdit>> {
        let inner = &self.inner;
        let Some(target) = inner.target(path).await else {
            return Ok(Vec::new());
        };
        if quark_analysis::supports(target.doc.language) {
            let formatted = inner
                .native(&target.doc, |source, _, _| quark_analysis::format(source))
                .await
                .unwrap_or(Ok(None))?;
            let Some(formatted) = formatted else {
                return Ok(Vec::new());
            };
            let old = target.doc.text.to_string();
            return Ok(
                tokio::task::spawn_blocking(move || diff::minimal_edits(&old, &formatted))
                    .await
                    .unwrap_or_default(),
            );
        }
        let Some((server, uri, caps)) = target.capable(|caps| caps.formatting) else {
            return Ok(Vec::new());
        };
        let params = json!({
            "textDocument": { "uri": uri },
            "options": {
                "tabSize": tab_size.max(1),
                "insertSpaces": insert_spaces,
                "trimTrailingWhitespace": true,
                "insertFinalNewline": true,
            },
        });
        let value = server
            .request("textDocument/formatting", params, SLOW_TIMEOUT)
            .await
            .map_err(|error| {
                Error::remote(format!(
                    "{} could not format this file: {}",
                    server.spec.name,
                    describe(&error)
                ))
            })?;
        let edits = convert::text_edits(value, &target.mapper(&caps));
        Ok(edits
            .into_iter()
            .flat_map(|edit| diff::refine_edit(&target.doc.text, edit))
            .collect())
    }

    /// Fixes and refactorings on offer for `range`.
    pub async fn code_actions(&self, path: &str, range: Range) -> Result<Vec<CodeAction>> {
        let inner = &self.inner;
        let Some(target) = inner.target(path).await else {
            return Ok(Vec::new());
        };
        let mut from_server = Vec::new();
        if let Some((server, uri, caps)) = target.capable(|caps| caps.code_action) {
            let wanted = lsp_range(&target.doc.text, caps.encoding, range);
            let diagnostics: Vec<Value> = {
                let shared = server.shared.lock();
                shared
                    .raw_diagnostics
                    .get(uri)
                    .map(|raw| {
                        raw.iter()
                            .filter(|raw| convert::diagnostic_touches(raw, &wanted))
                            .cloned()
                            .collect()
                    })
                    .unwrap_or_default()
            };
            let params = json!({
                "textDocument": { "uri": uri },
                "range": wanted,
                "context": { "diagnostics": diagnostics, "triggerKind": 1 },
            });
            let answer = inner
                .ask_latest(
                    server,
                    &target,
                    "actions",
                    "textDocument/codeAction",
                    params,
                )
                .await;
            if let Some(Value::Array(raw_actions)) = answer {
                let mut tokens = inner.tokens.lock();
                for raw in raw_actions {
                    let Some(action) = wire::code_action(&raw).filter(|action| !action.disabled)
                    else {
                        continue;
                    };
                    // A command only the client could run is of no use.
                    let runnable = action.edit.is_some()
                        || action.has_data
                        || action
                            .command
                            .as_ref()
                            .is_some_and(|command| caps.commands.contains(&command.command));
                    if !runnable {
                        continue;
                    }
                    let token = inner.next();
                    tokens.actions.insert(
                        token,
                        Stored {
                            slot: server.slot,
                            epoch: server.epoch,
                            path: target.doc.path.clone(),
                            raw,
                        },
                    );
                    from_server.push(CodeAction {
                        title: action.title,
                        kind: action.kind,
                        preferred: action.preferred,
                        edit: None,
                        token: Some(token.to_string()),
                    });
                }
                if tokens.actions.len() > MAX_ACTION_TOKENS {
                    // Tokens count upwards: the oldest are the smallest.
                    let mut known: Vec<u64> = tokens.actions.keys().copied().collect();
                    known.sort_unstable();
                    let cut = known[known.len() - MAX_ACTION_TOKENS / 2];
                    tokens.actions.retain(|token, _| *token >= cut);
                }
            }
        }
        let native = inner
            .native(&target.doc, move |source, index, options| {
                quark_analysis::code_actions(source, range, options, index)
            })
            .await
            .unwrap_or_default();
        Ok(merge_actions(from_server, native))
    }

    /// Work out the edit of a code action that came with a `token`: the
    /// action is resolved, its command (if any) executed, and whatever the
    /// server wants changed is returned for the editor to apply.
    pub async fn run_code_action(&self, token: &str) -> Result<Option<WorkspaceEdit>> {
        let inner = &self.inner;
        let stored = token.parse::<u64>().ok().and_then(|token| {
            let tokens = inner.tokens.lock();
            let stored = tokens.actions.get(&token)?;
            Some((stored.slot, stored.epoch, stored.raw.clone()))
        });
        let gone =
            || Error::not_found("This action is no longer available. Ask for the actions again.");
        let (slot, epoch, raw) = stored.ok_or_else(gone)?;
        let server = inner.server_of(slot, epoch).ok_or_else(gone)?;
        let caps = server.caps();
        let failed = |error: &RequestError| {
            Error::remote(format!(
                "{} could not carry out the action: {}",
                server.spec.name,
                describe(error)
            ))
        };
        let mut action = wire::code_action(&raw).ok_or_else(gone)?;
        if action.edit.is_none() && action.has_data && caps.code_action_resolve {
            let resolved = server
                .request("codeAction/resolve", raw, SLOW_TIMEOUT)
                .await
                .map_err(|error| failed(&error))?;
            if let Some(resolved) = wire::code_action(&resolved) {
                action = resolved;
            }
        }
        let mut changes = action.edit.map(wire::workspace_edit).unwrap_or_default();
        if let Some(command) = action
            .command
            .filter(|command| caps.commands.contains(&command.command))
        {
            // What the command changes arrives as `workspace/applyEdit`
            // requests while it runs; they are gathered up instead of
            // being applied behind the caller's back.
            server.shared.lock().collecting = Some(Vec::new());
            let outcome = server
                .request(
                    "workspace/executeCommand",
                    json!({
                        "command": command.command,
                        "arguments": command.arguments.unwrap_or_default(),
                    }),
                    SLOW_TIMEOUT,
                )
                .await;
            let collected = server.shared.lock().collecting.take().unwrap_or_default();
            changes.extend(collected);
            if let Err(error) = outcome
                && changes.is_empty()
            {
                return Err(failed(&error));
            }
        }
        if changes.is_empty() {
            return Ok(None);
        }
        let edit = inner.convert_edit(&caps, &changes).await;
        Ok((!edit.is_empty()).then_some(edit))
    }

    /// Type and parameter name hints for `range`.
    pub async fn inlay_hints(&self, path: &str, range: Range) -> Result<Vec<InlayHint>> {
        let inner = &self.inner;
        let Some(target) = inner.target(path).await else {
            return Ok(Vec::new());
        };
        let Some((server, uri, caps)) = target.capable(|caps| caps.inlay_hint) else {
            return Ok(Vec::new());
        };
        let params = json!({
            "textDocument": { "uri": uri },
            "range": lsp_range(&target.doc.text, caps.encoding, range),
        });
        Ok(inner
            .ask_latest(server, &target, "hints", "textDocument/inlayHint", params)
            .await
            .map(|value| convert::inlay_hints(value, &target.mapper(&caps)))
            .unwrap_or_default())
    }

    /// The server's classification of every token in the document.
    pub async fn semantic_tokens(&self, path: &str) -> Result<Vec<SemanticToken>> {
        let inner = &self.inner;
        let Some(target) = inner.target(path).await else {
            return Ok(Vec::new());
        };
        let Some((server, uri, caps)) = target.capable(|caps| caps.semantic_tokens.is_some())
        else {
            return Ok(Vec::new());
        };
        let Some(legend) = caps.semantic_tokens.clone() else {
            return Ok(Vec::new());
        };
        let params = json!({ "textDocument": { "uri": uri } });
        Ok(inner
            .ask_latest(
                server,
                &target,
                "tokens",
                "textDocument/semanticTokens/full",
                params,
            )
            .await
            .map(|value| convert::semantic_tokens(value, &legend, &target.doc.text, caps.encoding))
            .unwrap_or_default())
    }

    /// What rust-analyzer says can be run in the file, with the cargo
    /// command for each. Empty when the file is not Rust or rust-analyzer
    /// is not running.
    pub async fn rust_runnables(&self, path: &str) -> Result<Vec<Runnable>> {
        let inner = &self.inner;
        let Some(target) = inner.target(path).await else {
            return Ok(Vec::new());
        };
        if target.doc.language != Language::Rust {
            return Ok(Vec::new());
        }
        let Some((server, uri, caps)) = target.capable(|caps| caps.runnables) else {
            return Ok(Vec::new());
        };
        let params = json!({ "textDocument": { "uri": uri }, "position": null });
        Ok(inner
            .ask(
                server,
                "experimental/runnables",
                params,
                INTERACTIVE_TIMEOUT,
            )
            .await
            .map(|value| convert::runnables(value, &target.doc.path, &target.texts(uri, &caps)))
            .unwrap_or_default())
    }

    /// Entry points and tests that native analysis finds in the file
    /// (Python, JavaScript and TypeScript).
    pub async fn runnable_sites(&self, path: &str) -> Result<Vec<RunnableSite>> {
        let inner = &self.inner;
        let Some(doc) = inner.snapshot(path) else {
            return Ok(Vec::new());
        };
        Ok(inner
            .native(&doc, |source, _, _| quark_analysis::runnable_sites(source))
            .await
            .unwrap_or_default())
    }
}
