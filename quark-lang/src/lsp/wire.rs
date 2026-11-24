// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! The shapes of what language servers send, read leniently.
//!
//! Outgoing messages are built with the `lsp-types` crate. Incoming ones
//! are not parsed with it, for three reasons that all come down to servers
//! in the wild being less strict than the specification:
//!
//! * its `Uri` type accepts only RFC 3986 syntax, while servers built on
//!   WHATWG URL libraries (rust-analyzer among them) send `file:///app/[id]/x`
//!   unescaped, and a single such URI would fail a whole response;
//! * its untagged enums and required fields reject an item for one field of
//!   an unexpected type, where using the rest of the item is the better
//!   answer;
//! * it has no types for the extensions of rust-analyzer.
//!
//! Here every optional member that does not look as expected is treated as
//! absent, list elements that cannot be read are skipped, and URIs stay
//! plain strings until [`crate::uri`] turns them into paths.

use std::collections::BTreeMap;

use serde::{Deserialize, Deserializer, de::DeserializeOwned};
use serde_json::{Number, Value};

/// Read `value` as a `T`, logging and returning `None` when it is not one.
pub(crate) fn parse<T: DeserializeOwned>(what: &str, value: Value) -> Option<T> {
    match T::deserialize(value) {
        Ok(parsed) => Some(parsed),
        Err(error) => {
            log::debug!("ignoring a malformed {what} from a language server: {error}");
            None
        }
    }
}

/// Read every element of the array `value` that is a `T`; anything else,
/// including a `value` that is no array, is skipped.
pub(crate) fn parse_list<T: DeserializeOwned>(what: &str, value: Value) -> Vec<T> {
    match value {
        Value::Array(items) => items
            .into_iter()
            .filter_map(|item| parse(what, item))
            .collect(),
        _ => Vec::new(),
    }
}

/// A member of an unexpected type counts as absent.
fn lenient<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: Deserializer<'de>,
    T: DeserializeOwned + Default,
{
    let value = Value::deserialize(deserializer)?;
    Ok(T::deserialize(value).unwrap_or_default())
}

/// A list whose unreadable elements are skipped.
fn lenient_list<'de, D, T>(deserializer: D) -> Result<Vec<T>, D::Error>
where
    D: Deserializer<'de>,
    T: DeserializeOwned,
{
    let value = Value::deserialize(deserializer)?;
    Ok(match value {
        Value::Array(items) => items
            .into_iter()
            .filter_map(|item| T::deserialize(item).ok())
            .collect(),
        _ => Vec::new(),
    })
}

/// A line or column number. Servers have been seen sending `-1` and the
/// largest number their language has for "the end"; both are clamped.
fn saturating_u32<'de, D: Deserializer<'de>>(deserializer: D) -> Result<u32, D::Error> {
    let number = Number::deserialize(deserializer)?;
    Ok(saturate(&number))
}

fn saturate(number: &Number) -> u32 {
    if let Some(value) = number.as_u64() {
        u32::try_from(value).unwrap_or(u32::MAX)
    } else if number.as_i64().is_some() {
        // Not a `u64`, so it is negative.
        0
    } else {
        // `as` saturates floats and maps NaN to zero.
        number.as_f64().unwrap_or(0.0) as u32
    }
}

fn lenient_u32<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<u32>, D::Error> {
    let value = Value::deserialize(deserializer)?;
    Ok(match value {
        Value::Number(number) if number.as_i64().is_none_or(|n| n >= 0) => Some(saturate(&number)),
        _ => None,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
pub(crate) struct Position {
    #[serde(deserialize_with = "saturating_u32")]
    pub(crate) line: u32,
    /// In the encoding negotiated with the server.
    #[serde(deserialize_with = "saturating_u32")]
    pub(crate) character: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
pub(crate) struct Range {
    pub(crate) start: Position,
    pub(crate) end: Position,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub(crate) struct Location {
    pub(crate) uri: String,
    #[serde(default, deserialize_with = "lenient")]
    pub(crate) range: Range,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct LocationLink {
    pub(crate) target_uri: String,
    #[serde(default, deserialize_with = "lenient")]
    pub(crate) target_range: Range,
    #[serde(default, deserialize_with = "lenient")]
    pub(crate) target_selection_range: Option<Range>,
}

impl LocationLink {
    /// The place to put the cursor: the target's name when the server
    /// singled it out, the whole target otherwise.
    pub(crate) fn into_location(self) -> Location {
        Location {
            uri: self.target_uri,
            range: self.target_selection_range.unwrap_or(self.target_range),
        }
    }
}

/// The result of a go-to request in any of its forms: one location, a list
/// of locations, a list of links, or nothing.
pub(crate) fn locations(value: Value) -> Vec<Location> {
    let one = |item: Value| -> Option<Location> {
        if item.get("targetUri").is_some() {
            parse::<LocationLink>("location link", item).map(LocationLink::into_location)
        } else {
            parse("location", item)
        }
    };
    match value {
        Value::Array(items) => items.into_iter().filter_map(one).collect(),
        Value::Object(_) => one(value).into_iter().collect(),
        _ => Vec::new(),
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct TextEdit {
    pub(crate) range: Range,
    #[serde(default, deserialize_with = "lenient")]
    pub(crate) new_text: String,
}

/// A completion's `textEdit`: a plain edit or an insert/replace pair.
#[derive(Debug, Clone, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub(crate) struct CompletionEdit {
    #[serde(deserialize_with = "lenient")]
    pub(crate) new_text: String,
    #[serde(deserialize_with = "lenient")]
    pub(crate) range: Option<Range>,
    #[serde(deserialize_with = "lenient")]
    pub(crate) insert: Option<Range>,
    #[serde(deserialize_with = "lenient")]
    pub(crate) replace: Option<Range>,
}

/// Text that is either plain or marked up: `string | MarkupContent`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(untagged)]
pub(crate) enum Markup {
    Plain(String),
    Content {
        #[serde(default)]
        kind: String,
        #[serde(default)]
        value: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Deserialize)]
#[serde(default)]
pub(crate) struct LabelDetails {
    #[serde(deserialize_with = "lenient")]
    pub(crate) detail: Option<String>,
    #[serde(deserialize_with = "lenient")]
    pub(crate) description: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub(crate) struct CompletionItem {
    pub(crate) label: String,
    #[serde(deserialize_with = "lenient")]
    pub(crate) label_details: Option<LabelDetails>,
    #[serde(deserialize_with = "lenient")]
    pub(crate) kind: Option<i64>,
    #[serde(deserialize_with = "lenient")]
    pub(crate) detail: Option<String>,
    #[serde(deserialize_with = "lenient")]
    pub(crate) documentation: Option<Markup>,
    #[serde(deserialize_with = "lenient")]
    pub(crate) deprecated: Option<bool>,
    #[serde(deserialize_with = "lenient")]
    pub(crate) sort_text: Option<String>,
    #[serde(deserialize_with = "lenient")]
    pub(crate) filter_text: Option<String>,
    #[serde(deserialize_with = "lenient")]
    pub(crate) insert_text: Option<String>,
    #[serde(deserialize_with = "lenient")]
    pub(crate) insert_text_format: Option<i64>,
    #[serde(deserialize_with = "lenient")]
    pub(crate) text_edit: Option<CompletionEdit>,
    #[serde(deserialize_with = "lenient_list")]
    pub(crate) additional_text_edits: Vec<TextEdit>,
    #[serde(deserialize_with = "lenient_list")]
    pub(crate) tags: Vec<i64>,
}

/// A completion result in either form: a bare array of items, or a list
/// object with an `isIncomplete` flag. Items are kept raw so that the one
/// the user picks can be sent back for `completionItem/resolve` untouched.
pub(crate) fn completion_list(value: Value) -> (Vec<Value>, bool) {
    match value {
        Value::Array(items) => (items, false),
        Value::Object(mut list) => {
            let incomplete = list
                .get("isIncomplete")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            match list.remove("items") {
                Some(Value::Array(items)) => (items, incomplete),
                _ => (Vec::new(), incomplete),
            }
        }
        _ => (Vec::new(), false),
    }
}

#[derive(Debug, Clone, PartialEq, Default, Deserialize)]
#[serde(default)]
pub(crate) struct Hover {
    /// `MarkedString | MarkedString[] | MarkupContent`.
    pub(crate) contents: Value,
    #[serde(deserialize_with = "lenient")]
    pub(crate) range: Option<Range>,
}

#[derive(Debug, Clone, PartialEq, Default, Deserialize)]
#[serde(default)]
pub(crate) struct ParameterInformation {
    /// A substring of the signature's label, or `[start, end)` offsets into
    /// it counted in UTF-16 code units.
    pub(crate) label: Value,
    #[serde(deserialize_with = "lenient")]
    pub(crate) documentation: Option<Markup>,
}

#[derive(Debug, Clone, PartialEq, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub(crate) struct SignatureInformation {
    pub(crate) label: String,
    #[serde(deserialize_with = "lenient")]
    pub(crate) documentation: Option<Markup>,
    #[serde(deserialize_with = "lenient_list")]
    pub(crate) parameters: Vec<ParameterInformation>,
    #[serde(deserialize_with = "lenient_u32")]
    pub(crate) active_parameter: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub(crate) struct SignatureHelp {
    #[serde(deserialize_with = "lenient_list")]
    pub(crate) signatures: Vec<SignatureInformation>,
    #[serde(deserialize_with = "lenient_u32")]
    pub(crate) active_signature: Option<u32>,
    #[serde(deserialize_with = "lenient_u32")]
    pub(crate) active_parameter: Option<u32>,
}

/// One entry of a hierarchical `textDocument/documentSymbol` answer.
#[derive(Debug, Clone, PartialEq, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub(crate) struct DocumentSymbol {
    pub(crate) name: String,
    #[serde(deserialize_with = "lenient")]
    pub(crate) detail: Option<String>,
    #[serde(deserialize_with = "lenient")]
    pub(crate) kind: i64,
    pub(crate) range: Range,
    #[serde(deserialize_with = "lenient")]
    pub(crate) selection_range: Option<Range>,
    #[serde(deserialize_with = "lenient_list")]
    pub(crate) children: Vec<DocumentSymbol>,
}

/// Where a flat symbol is; workspace symbols may leave the range for a
/// resolve request Quark does not make.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub(crate) struct SymbolLocation {
    pub(crate) uri: String,
    #[serde(default, deserialize_with = "lenient")]
    pub(crate) range: Range,
}

/// `SymbolInformation` and `WorkspaceSymbol`, which differ only in what
/// their location may omit.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SymbolInformation {
    pub(crate) name: String,
    #[serde(default, deserialize_with = "lenient")]
    pub(crate) kind: i64,
    pub(crate) location: SymbolLocation,
    #[serde(default, deserialize_with = "lenient")]
    pub(crate) container_name: Option<String>,
}

/// A document symbol answer: hierarchical or flat, decided per element.
pub(crate) enum Symbols {
    Nested(Vec<DocumentSymbol>),
    Flat(Vec<SymbolInformation>),
}

pub(crate) fn document_symbols(value: Value) -> Symbols {
    let flat = value
        .as_array()
        .and_then(|items| items.first())
        .is_some_and(|first| first.get("location").is_some());
    if flat {
        Symbols::Flat(parse_list("symbol", value))
    } else {
        Symbols::Nested(parse_list("document symbol", value))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(untagged)]
pub(crate) enum Code {
    Number(i64),
    Text(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub(crate) struct CodeDescription {
    pub(crate) href: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub(crate) struct RelatedInformation {
    pub(crate) location: Location,
    #[serde(default, deserialize_with = "lenient")]
    pub(crate) message: String,
}

#[derive(Debug, Clone, PartialEq, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub(crate) struct Diagnostic {
    pub(crate) range: Range,
    #[serde(deserialize_with = "lenient")]
    pub(crate) severity: Option<i64>,
    #[serde(deserialize_with = "lenient")]
    pub(crate) code: Option<Code>,
    #[serde(deserialize_with = "lenient")]
    pub(crate) code_description: Option<CodeDescription>,
    #[serde(deserialize_with = "lenient")]
    pub(crate) source: Option<String>,
    #[serde(deserialize_with = "lenient")]
    pub(crate) message: Option<Markup>,
    #[serde(deserialize_with = "lenient_list")]
    pub(crate) related_information: Vec<RelatedInformation>,
    #[serde(deserialize_with = "lenient_list")]
    pub(crate) tags: Vec<i64>,
}

/// The parameters of `textDocument/publishDiagnostics`. The diagnostics
/// stay raw: they are handed back verbatim in code action requests.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub(crate) struct PublishDiagnostics {
    pub(crate) uri: String,
    #[serde(default, deserialize_with = "lenient")]
    pub(crate) version: Option<i64>,
    #[serde(default, deserialize_with = "lenient")]
    pub(crate) diagnostics: Vec<Value>,
}

/// The identifier of a text document in a versioned edit.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub(crate) struct DocumentId {
    pub(crate) uri: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct TextDocumentEdit {
    pub(crate) text_document: DocumentId,
    #[serde(default, deserialize_with = "lenient_list")]
    pub(crate) edits: Vec<TextEdit>,
}

/// One step of a workspace edit, in the order the server wants it applied.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Change {
    Edit { uri: String, edits: Vec<TextEdit> },
    Create { uri: String },
    Rename { old_uri: String, new_uri: String },
    Delete { uri: String },
}

/// A workspace edit, with `documentChanges` taking precedence over
/// `changes` as the protocol prescribes.
pub(crate) fn workspace_edit(value: Value) -> Vec<Change> {
    let Value::Object(mut edit) = value else {
        return Vec::new();
    };
    if let Some(Value::Array(changes)) = edit.remove("documentChanges") {
        return changes.into_iter().filter_map(document_change).collect();
    }
    let Some(Value::Object(changes)) = edit.remove("changes") else {
        return Vec::new();
    };
    // The members of a JSON object have no order; sorting makes the result
    // the same whatever map type `serde_json` was built with.
    let mut changes: Vec<(String, Value)> = changes.into_iter().collect();
    changes.sort_by(|a, b| a.0.cmp(&b.0));
    changes
        .into_iter()
        .map(|(uri, edits)| Change::Edit {
            uri,
            edits: parse_list("text edit", edits),
        })
        .collect()
}

fn document_change(value: Value) -> Option<Change> {
    let text = |value: &Value, key: &str| value.get(key).and_then(Value::as_str).map(str::to_owned);
    match value.get("kind").and_then(Value::as_str) {
        Some("create") => Some(Change::Create {
            uri: text(&value, "uri")?,
        }),
        Some("rename") => Some(Change::Rename {
            old_uri: text(&value, "oldUri")?,
            new_uri: text(&value, "newUri")?,
        }),
        Some("delete") => Some(Change::Delete {
            uri: text(&value, "uri")?,
        }),
        _ => {
            let edit: TextDocumentEdit = parse("document edit", value)?;
            Some(Change::Edit {
                uri: edit.text_document.uri,
                edits: edit.edits,
            })
        }
    }
}

/// A command the server can execute.
#[derive(Debug, Clone, PartialEq, Default, Deserialize)]
#[serde(default)]
pub(crate) struct Command {
    #[serde(deserialize_with = "lenient")]
    pub(crate) title: String,
    pub(crate) command: String,
    #[serde(deserialize_with = "lenient")]
    pub(crate) arguments: Option<Vec<Value>>,
}

/// One entry of a `textDocument/codeAction` answer, which is either a code
/// action or a bare command.
#[derive(Debug, Clone, PartialEq, Default)]
pub(crate) struct CodeAction {
    pub(crate) title: String,
    pub(crate) kind: Option<String>,
    pub(crate) preferred: bool,
    pub(crate) disabled: bool,
    /// The raw workspace edit, when the action already carries one.
    pub(crate) edit: Option<Value>,
    pub(crate) command: Option<Command>,
    /// True when the server wants `codeAction/resolve` to fill in the rest.
    pub(crate) has_data: bool,
}

pub(crate) fn code_action(value: &Value) -> Option<CodeAction> {
    let title = value.get("title")?.as_str()?.to_owned();
    // `Command | CodeAction`: only a bare command has a string `command`.
    if value.get("command").is_some_and(Value::is_string) {
        let command = parse("command", value.clone())?;
        return Some(CodeAction {
            title,
            command: Some(command),
            ..CodeAction::default()
        });
    }
    Some(CodeAction {
        title,
        kind: value.get("kind").and_then(Value::as_str).map(str::to_owned),
        preferred: value
            .get("isPreferred")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        disabled: value.get("disabled").is_some_and(|d| !d.is_null()),
        edit: value.get("edit").filter(|edit| edit.is_object()).cloned(),
        command: value
            .get("command")
            .filter(|command| command.is_object())
            .and_then(|command| parse("command", command.clone())),
        has_data: value.get("data").is_some_and(|data| !data.is_null()),
    })
}

#[derive(Debug, Clone, PartialEq, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub(crate) struct InlayHint {
    pub(crate) position: Position,
    /// `string | InlayHintLabelPart[]`.
    pub(crate) label: Value,
    #[serde(deserialize_with = "lenient")]
    pub(crate) kind: Option<i64>,
    #[serde(deserialize_with = "lenient")]
    pub(crate) padding_left: bool,
    #[serde(deserialize_with = "lenient")]
    pub(crate) padding_right: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Deserialize)]
#[serde(default)]
pub(crate) struct SemanticTokens {
    #[serde(deserialize_with = "lenient")]
    pub(crate) data: Vec<u32>,
}

/// The answer to `textDocument/prepareRename`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PrepareRename {
    /// The symbol cannot be renamed.
    No,
    /// Rename what is in this range.
    Range(Range),
    /// Rename this range, starting from the given text.
    Placeholder(Range, String),
    /// The client is to pick the identifier at the position itself.
    Default,
}

pub(crate) fn prepare_rename(value: Value) -> PrepareRename {
    if value.get("defaultBehavior").and_then(Value::as_bool) == Some(true) {
        return PrepareRename::Default;
    }
    if value.get("start").is_some() {
        return match parse::<Range>("rename range", value) {
            Some(range) => PrepareRename::Range(range),
            None => PrepareRename::No,
        };
    }
    let Some(range) = value
        .get("range")
        .cloned()
        .and_then(|range| parse::<Range>("rename range", range))
    else {
        return PrepareRename::No;
    };
    match value.get("placeholder").and_then(Value::as_str) {
        Some(placeholder) => PrepareRename::Placeholder(range, placeholder.to_owned()),
        None => PrepareRename::Range(range),
    }
}

/// The `value` of a `$/progress` notification about work done.
#[derive(Debug, Clone, PartialEq, Default, Deserialize)]
#[serde(default)]
pub(crate) struct WorkDoneProgress {
    /// `begin`, `report` or `end`.
    pub(crate) kind: String,
    #[serde(deserialize_with = "lenient")]
    pub(crate) title: Option<String>,
    #[serde(deserialize_with = "lenient")]
    pub(crate) message: Option<String>,
    #[serde(deserialize_with = "lenient")]
    pub(crate) percentage: Option<f64>,
}

/// `window/showMessage` and `window/logMessage`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Deserialize)]
#[serde(default)]
pub(crate) struct ServerMessage {
    /// 1 error, 2 warning, 3 info, 4 log.
    #[serde(rename = "type", deserialize_with = "lenient")]
    pub(crate) kind: i64,
    #[serde(deserialize_with = "lenient")]
    pub(crate) message: String,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Registration {
    pub(crate) id: String,
    pub(crate) method: String,
    #[serde(default)]
    pub(crate) register_options: Value,
}

#[derive(Debug, Clone, PartialEq, Default, Deserialize)]
#[serde(default)]
pub(crate) struct RegistrationParams {
    #[serde(deserialize_with = "lenient_list")]
    pub(crate) registrations: Vec<Registration>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub(crate) struct Unregistration {
    pub(crate) id: String,
    #[serde(default, deserialize_with = "lenient")]
    pub(crate) method: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Deserialize)]
#[serde(default)]
pub(crate) struct UnregistrationParams {
    /// The protocol misspells this member; both spellings are read.
    #[serde(alias = "unregistrations", deserialize_with = "lenient_list")]
    pub(crate) unregisterations: Vec<Unregistration>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Deserialize)]
#[serde(default)]
pub(crate) struct ConfigurationItem {
    #[serde(deserialize_with = "lenient")]
    pub(crate) section: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Deserialize)]
#[serde(default)]
pub(crate) struct ConfigurationParams {
    #[serde(deserialize_with = "lenient_list")]
    pub(crate) items: Vec<ConfigurationItem>,
}

#[derive(Debug, Clone, PartialEq, Default, Deserialize)]
#[serde(default)]
pub(crate) struct ApplyEditParams {
    #[serde(deserialize_with = "lenient")]
    pub(crate) label: Option<String>,
    pub(crate) edit: Value,
}

/// A file watcher from a `workspace/didChangeWatchedFiles` registration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Watcher {
    /// The directory the pattern is relative to, for relative patterns.
    pub(crate) base_uri: Option<String>,
    pub(crate) pattern: String,
    /// Bit set: 1 create, 2 change, 4 delete.
    pub(crate) kinds: u8,
}

pub(crate) fn watchers(register_options: &Value) -> Vec<Watcher> {
    let Some(items) = register_options.get("watchers").and_then(Value::as_array) else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|item| {
            let kinds = item
                .get("kind")
                .and_then(Value::as_u64)
                .map_or(7, |kind| (kind & 7) as u8);
            let glob = item.get("globPattern")?;
            if let Some(pattern) = glob.as_str() {
                return Some(Watcher {
                    base_uri: None,
                    pattern: pattern.to_owned(),
                    kinds,
                });
            }
            // A relative pattern: its base is a URI or a workspace folder.
            let base = glob.get("baseUri")?;
            let base_uri = base
                .as_str()
                .or_else(|| base.get("uri").and_then(Value::as_str))?;
            Some(Watcher {
                base_uri: Some(base_uri.to_owned()),
                pattern: glob.get("pattern")?.as_str()?.to_owned(),
                kinds,
            })
        })
        .collect()
}

/// rust-analyzer's `experimental/serverStatus` notification.
#[derive(Debug, Clone, PartialEq, Eq, Default, Deserialize)]
#[serde(default)]
pub(crate) struct ServerStatus {
    /// `ok`, `warning` or `error`.
    #[serde(deserialize_with = "lenient")]
    pub(crate) health: String,
    /// False while background work may still change the picture.
    #[serde(deserialize_with = "lenient")]
    pub(crate) quiescent: bool,
    #[serde(deserialize_with = "lenient")]
    pub(crate) message: Option<String>,
}

/// The `args` of a rust-analyzer runnable of kind `cargo`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub(crate) struct CargoRunnableArgs {
    #[serde(deserialize_with = "lenient")]
    pub(crate) workspace_root: Option<String>,
    #[serde(deserialize_with = "lenient")]
    pub(crate) cwd: Option<String>,
    #[serde(deserialize_with = "lenient")]
    pub(crate) cargo_args: Vec<String>,
    /// Sent separately by older releases; appended to the cargo arguments.
    #[serde(deserialize_with = "lenient")]
    pub(crate) cargo_extra_args: Vec<String>,
    #[serde(deserialize_with = "lenient")]
    pub(crate) executable_args: Vec<String>,
    #[serde(deserialize_with = "lenient")]
    pub(crate) environment: BTreeMap<String, String>,
    #[serde(deserialize_with = "lenient")]
    pub(crate) override_cargo: Option<String>,
}

/// One entry of rust-analyzer's `experimental/runnables` answer.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub(crate) struct Runnable {
    pub(crate) label: String,
    #[serde(default, deserialize_with = "lenient")]
    pub(crate) location: Option<LocationLink>,
    #[serde(default, deserialize_with = "lenient")]
    pub(crate) kind: String,
    #[serde(default, deserialize_with = "lenient")]
    pub(crate) args: CargoRunnableArgs,
}

/// Every URI a workspace edit touches.
pub(crate) fn change_uris(changes: &[Change]) -> impl Iterator<Item = &str> {
    changes.iter().flat_map(|change| {
        let (first, second) = match change {
            Change::Edit { uri, .. } | Change::Create { uri } | Change::Delete { uri } => {
                (uri.as_str(), None)
            }
            Change::Rename { old_uri, new_uri } => (old_uri.as_str(), Some(new_uri.as_str())),
        };
        std::iter::once(first).chain(second)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn range(sl: u32, sc: u32, el: u32, ec: u32) -> Range {
        Range {
            start: Position {
                line: sl,
                character: sc,
            },
            end: Position {
                line: el,
                character: ec,
            },
        }
    }

    #[test]
    fn positions_saturate_instead_of_failing() {
        let parsed: Range = serde_json::from_value(json!({
            "start": {"line": -1, "character": 2.9},
            "end": {"line": 9007199254740991u64, "character": 2147483647}
        }))
        .unwrap();
        assert_eq!(parsed, range(0, 2, u32::MAX, 2_147_483_647));
        assert!(serde_json::from_value::<Position>(json!({"line": "1", "character": 0})).is_err());
    }

    #[test]
    fn go_to_answers_come_in_four_forms() {
        let location = json!({"uri": "file:///a.rs", "range": {
            "start": {"line": 1, "character": 2}, "end": {"line": 1, "character": 5}
        }});
        let expected = Location {
            uri: "file:///a.rs".into(),
            range: range(1, 2, 1, 5),
        };
        assert_eq!(locations(location.clone()), std::slice::from_ref(&expected));
        assert_eq!(
            locations(json!([location, {"nonsense": true}, 7])),
            std::slice::from_ref(&expected)
        );
        assert_eq!(locations(Value::Null), []);
        assert_eq!(locations(json!([])), []);

        let link = json!([{
            "originSelectionRange": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 3}},
            "targetUri": "file:///srv/app/[id]/b.rs",
            "targetRange": {"start": {"line": 10, "character": 0}, "end": {"line": 20, "character": 1}},
            "targetSelectionRange": {"start": {"line": 10, "character": 3}, "end": {"line": 10, "character": 7}}
        }, {
            "targetUri": "file:///c.rs",
            "targetRange": {"start": {"line": 4, "character": 0}, "end": {"line": 5, "character": 0}}
        }]);
        assert_eq!(
            locations(link),
            [
                Location {
                    uri: "file:///srv/app/[id]/b.rs".into(),
                    range: range(10, 3, 10, 7)
                },
                Location {
                    uri: "file:///c.rs".into(),
                    range: range(4, 0, 5, 0)
                },
            ]
        );
    }

    #[test]
    fn completion_answers_are_lists_or_arrays() {
        let (items, incomplete) = completion_list(json!([{"label": "a"}, {"label": "b"}]));
        assert_eq!(items.len(), 2);
        assert!(!incomplete);
        let (items, incomplete) =
            completion_list(json!({"isIncomplete": true, "items": [{"label": "a"}]}));
        assert_eq!(items, [json!({"label": "a"})]);
        assert!(incomplete);
        assert_eq!(completion_list(Value::Null), (vec![], false));
        assert_eq!(
            completion_list(json!({"isIncomplete": true})),
            (vec![], true)
        );
    }

    #[test]
    fn completion_items_tolerate_odd_members() {
        let item: CompletionItem = serde_json::from_value(json!({
            "label": "push",
            "kind": "method",
            "detail": 5,
            "documentation": {"kind": "restructuredtext", "value": "docs"},
            "deprecated": "yes",
            "insertTextFormat": 2,
            "textEdit": {"newText": "push($0)", "insert": {
                "start": {"line": 1, "character": 2}, "end": {"line": 1, "character": 4}
            }, "replace": {
                "start": {"line": 1, "character": 2}, "end": {"line": 1, "character": 9}
            }},
            "additionalTextEdits": [
                {"range": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 0}}, "newText": "use x;\n"},
                {"range": "broken"}
            ],
            "tags": [1, "two"],
            "data": {"anything": [1, 2, 3]},
            "futureMember": true
        }))
        .unwrap();
        assert_eq!(item.label, "push");
        assert_eq!(item.kind, None);
        assert_eq!(item.detail, None);
        assert_eq!(
            item.documentation,
            Some(Markup::Content {
                kind: "restructuredtext".into(),
                value: "docs".into()
            })
        );
        assert_eq!(item.deprecated, None);
        assert_eq!(item.insert_text_format, Some(2));
        let edit = item.text_edit.unwrap();
        assert_eq!(edit.new_text, "push($0)");
        assert_eq!(edit.range, None);
        assert_eq!(edit.insert, Some(range(1, 2, 1, 4)));
        assert_eq!(edit.replace, Some(range(1, 2, 1, 9)));
        assert_eq!(item.additional_text_edits.len(), 1);
        assert_eq!(item.tags, [1]);
    }

    #[test]
    fn workspace_edits_prefer_document_changes() {
        let edit = json!({"range": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 1}}, "newText": "x"});
        let parsed = workspace_edit(json!({
            "changes": {"file:///ignored.rs": [edit]},
            "documentChanges": [
                {"kind": "create", "uri": "file:///new.rs", "options": {"overwrite": false}},
                {"textDocument": {"uri": "file:///new.rs", "version": null}, "edits": [edit, {"annotationId": "a"}]},
                {"kind": "rename", "oldUri": "file:///a.rs", "newUri": "file:///b.rs"},
                {"kind": "delete", "uri": "file:///gone.rs"},
                {"kind": "rename", "oldUri": "file:///incomplete.rs"},
                "garbage"
            ]
        }));
        let text_edit = TextEdit {
            range: range(0, 0, 0, 1),
            new_text: "x".into(),
        };
        assert_eq!(
            parsed,
            [
                Change::Create {
                    uri: "file:///new.rs".into()
                },
                Change::Edit {
                    uri: "file:///new.rs".into(),
                    edits: vec![text_edit.clone()]
                },
                Change::Rename {
                    old_uri: "file:///a.rs".into(),
                    new_uri: "file:///b.rs".into()
                },
                Change::Delete {
                    uri: "file:///gone.rs".into()
                },
            ]
        );
        assert_eq!(
            change_uris(&parsed).collect::<Vec<_>>(),
            [
                "file:///new.rs",
                "file:///new.rs",
                "file:///a.rs",
                "file:///b.rs",
                "file:///gone.rs"
            ]
        );

        let parsed = workspace_edit(json!({"changes": {
            "file:///b.rs": [edit],
            "file:///a.rs": []
        }}));
        assert_eq!(
            parsed,
            [
                Change::Edit {
                    uri: "file:///a.rs".into(),
                    edits: vec![]
                },
                Change::Edit {
                    uri: "file:///b.rs".into(),
                    edits: vec![text_edit]
                },
            ]
        );
        assert_eq!(workspace_edit(Value::Null), []);
        assert_eq!(workspace_edit(json!({})), []);
    }

    #[test]
    fn code_actions_and_commands_are_told_apart() {
        let command = code_action(&json!({
            "title": "Organize imports", "command": "_typescript.organizeImports", "arguments": ["/a.ts"]
        }))
        .unwrap();
        assert_eq!(command.title, "Organize imports");
        assert_eq!(
            command.command,
            Some(Command {
                title: "Organize imports".into(),
                command: "_typescript.organizeImports".into(),
                arguments: Some(vec![json!("/a.ts")])
            })
        );
        assert!(command.edit.is_none() && !command.has_data);

        let action = code_action(&json!({
            "title": "Import `HashMap`", "kind": "quickfix", "isPreferred": true,
            "edit": {"changes": {}},
            "command": {"title": "", "command": "server.afterImport"},
            "data": {"id": 3}
        }))
        .unwrap();
        assert_eq!(action.kind.as_deref(), Some("quickfix"));
        assert!(action.preferred && action.has_data && !action.disabled);
        assert_eq!(action.edit, Some(json!({"changes": {}})));
        assert_eq!(action.command.unwrap().command, "server.afterImport");

        let lazy =
            code_action(&json!({"title": "Extract", "data": 1, "disabled": {"reason": "no"}}))
                .unwrap();
        assert!(lazy.edit.is_none() && lazy.command.is_none() && lazy.has_data && lazy.disabled);
        assert!(code_action(&json!({"kind": "quickfix"})).is_none());
    }

    #[test]
    fn prepare_rename_has_four_answers() {
        let r = json!({"start": {"line": 1, "character": 4}, "end": {"line": 1, "character": 7}});
        assert_eq!(
            prepare_rename(r.clone()),
            PrepareRename::Range(range(1, 4, 1, 7))
        );
        assert_eq!(
            prepare_rename(json!({"range": r, "placeholder": "foo"})),
            PrepareRename::Placeholder(range(1, 4, 1, 7), "foo".into())
        );
        assert_eq!(
            prepare_rename(json!({"range": r})),
            PrepareRename::Range(range(1, 4, 1, 7))
        );
        assert_eq!(
            prepare_rename(json!({"defaultBehavior": true})),
            PrepareRename::Default
        );
        assert_eq!(prepare_rename(Value::Null), PrepareRename::No);
        assert_eq!(
            prepare_rename(json!({"defaultBehavior": false})),
            PrepareRename::No
        );
    }

    #[test]
    fn symbols_are_nested_or_flat() {
        let nested = json!([{
            "name": "Point", "kind": 23, "detail": null,
            "range": {"start": {"line": 0, "character": 0}, "end": {"line": 3, "character": 1}},
            "selectionRange": {"start": {"line": 0, "character": 7}, "end": {"line": 0, "character": 12}},
            "children": [{
                "name": "x", "kind": 8,
                "range": {"start": {"line": 1, "character": 4}, "end": {"line": 1, "character": 10}},
                "selectionRange": {"start": {"line": 1, "character": 4}, "end": {"line": 1, "character": 5}}
            }, "junk"]
        }]);
        let Symbols::Nested(symbols) = document_symbols(nested) else {
            panic!("expected nested symbols");
        };
        assert_eq!(symbols.len(), 1);
        assert_eq!(symbols[0].kind, 23);
        assert_eq!(symbols[0].children.len(), 1);
        assert_eq!(symbols[0].children[0].name, "x");

        let flat = json!([{
            "name": "main", "kind": 12, "containerName": "app",
            "location": {"uri": "file:///m.py", "range": {
                "start": {"line": 2, "character": 0}, "end": {"line": 4, "character": 0}
            }}
        }, {"name": "partial", "kind": 5, "location": {"uri": "file:///m.py"}}]);
        let Symbols::Flat(symbols) = document_symbols(flat) else {
            panic!("expected flat symbols");
        };
        assert_eq!(symbols.len(), 2);
        assert_eq!(symbols[0].container_name.as_deref(), Some("app"));
        assert_eq!(symbols[1].location.range, Range::default());
        assert!(matches!(document_symbols(Value::Null), Symbols::Nested(s) if s.is_empty()));
    }

    #[test]
    fn diagnostics_keep_what_can_be_read() {
        let params: PublishDiagnostics = serde_json::from_value(json!({
            "uri": "file:///src/main.rs",
            "version": 7,
            "diagnostics": [{"message": "a"}, {"message": "b"}]
        }))
        .unwrap();
        assert_eq!(params.version, Some(7));
        assert_eq!(params.diagnostics.len(), 2);

        let diagnostic: Diagnostic = serde_json::from_value(json!({
            "range": {"start": {"line": 3, "character": 4}, "end": {"line": 3, "character": 9}},
            "severity": 1,
            "code": "E0308",
            "codeDescription": {"href": "https://doc.rust-lang.org/error-index.html#E0308"},
            "source": "rustc",
            "message": "mismatched types",
            "tags": [1, 2],
            "relatedInformation": [
                {"location": {"uri": "file:///src/[x]/lib.rs", "range": {
                    "start": {"line": 1, "character": 0}, "end": {"line": 1, "character": 3}
                }}, "message": "expected due to this"},
                {"location": null, "message": "dropped"}
            ],
            "data": {"rendered": "..."}
        }))
        .unwrap();
        assert_eq!(diagnostic.code, Some(Code::Text("E0308".into())));
        assert_eq!(
            diagnostic.message,
            Some(Markup::Plain("mismatched types".into()))
        );
        assert_eq!(diagnostic.related_information.len(), 1);
        assert_eq!(diagnostic.tags, [1, 2]);

        let numeric: Diagnostic =
            serde_json::from_value(json!({"code": 2322, "severity": "error", "message": {"kind": "markdown", "value": "**no**"}})).unwrap();
        assert_eq!(numeric.code, Some(Code::Number(2322)));
        assert_eq!(numeric.severity, None);
        assert_eq!(numeric.range, Range::default());
    }

    #[test]
    fn watcher_registrations_are_read() {
        let found = watchers(&json!({"watchers": [
            {"globPattern": "**/*.rs"},
            {"globPattern": "/work/**/Cargo.toml", "kind": 5},
            {"globPattern": {"baseUri": "file:///work", "pattern": "**/*.py"}, "kind": 7},
            {"globPattern": {"baseUri": {"uri": "file:///lib", "name": "lib"}, "pattern": "*.toml"}},
            {"globPattern": {"pattern": "no base"}},
            {"kind": 1}
        ]}));
        assert_eq!(
            found,
            [
                Watcher {
                    base_uri: None,
                    pattern: "**/*.rs".into(),
                    kinds: 7
                },
                Watcher {
                    base_uri: None,
                    pattern: "/work/**/Cargo.toml".into(),
                    kinds: 5
                },
                Watcher {
                    base_uri: Some("file:///work".into()),
                    pattern: "**/*.py".into(),
                    kinds: 7
                },
                Watcher {
                    base_uri: Some("file:///lib".into()),
                    pattern: "*.toml".into(),
                    kinds: 7
                },
            ]
        );
        assert!(watchers(&Value::Null).is_empty());
    }

    #[test]
    fn small_parameter_shapes_are_read() {
        let params: UnregistrationParams = serde_json::from_value(json!({
            "unregisterations": [{"id": "1", "method": "workspace/didChangeWatchedFiles"}]
        }))
        .unwrap();
        assert_eq!(params.unregisterations[0].id, "1");
        let params: UnregistrationParams =
            serde_json::from_value(json!({"unregistrations": [{"id": "2"}]})).unwrap();
        assert_eq!(params.unregisterations[0].id, "2");

        let params: RegistrationParams = serde_json::from_value(json!({"registrations": [
            {"id": "a", "method": "textDocument/formatting"},
            {"id": "b", "method": "workspace/didChangeWatchedFiles", "registerOptions": {"watchers": []}},
            {"method": "no id"}
        ]}))
        .unwrap();
        assert_eq!(params.registrations.len(), 2);
        assert!(params.registrations[0].register_options.is_null());

        let params: ConfigurationParams = serde_json::from_value(json!({"items": [
            {"scopeUri": "file:///work", "section": "rust-analyzer"}, {}
        ]}))
        .unwrap();
        assert_eq!(params.items[0].section.as_deref(), Some("rust-analyzer"));
        assert_eq!(params.items[1].section, None);

        let progress: WorkDoneProgress = serde_json::from_value(json!({
            "kind": "report", "message": "3/10 (core)", "percentage": 30, "cancellable": false
        }))
        .unwrap();
        assert_eq!(progress.kind, "report");
        assert_eq!(progress.percentage, Some(30.0));

        let status: ServerStatus =
            serde_json::from_value(json!({"health": "warning", "quiescent": true, "message": "x"}))
                .unwrap();
        assert!(status.quiescent);
        assert_eq!(status.health, "warning");

        let message: ServerMessage =
            serde_json::from_value(json!({"type": 2, "message": "careful"})).unwrap();
        assert_eq!((message.kind, message.message.as_str()), (2, "careful"));

        let tokens: SemanticTokens =
            serde_json::from_value(json!({"resultId": "1", "data": [0, 1, 2, 3, 4]})).unwrap();
        assert_eq!(tokens.data, [0, 1, 2, 3, 4]);
    }

    #[test]
    fn runnables_are_read_in_old_and_new_shapes() {
        let runnable: Runnable = serde_json::from_value(json!({
            "label": "test tests::it_works",
            "location": {
                "targetUri": "file:///p/src/main.rs",
                "targetRange": {"start": {"line": 8, "character": 4}, "end": {"line": 11, "character": 5}},
                "targetSelectionRange": {"start": {"line": 9, "character": 7}, "end": {"line": 9, "character": 15}}
            },
            "kind": "cargo",
            "args": {
                "workspaceRoot": "/p",
                "cwd": "/p",
                "cargoArgs": ["test", "--package", "p", "--bin", "p"],
                "cargoExtraArgs": ["--offline"],
                "executableArgs": ["tests::it_works", "--exact", "--show-output"],
                "environment": {"RUSTC_TOOLCHAIN": "/toolchain"},
                "overrideCargo": null,
                "expectTest": true
            }
        }))
        .unwrap();
        assert_eq!(runnable.kind, "cargo");
        assert_eq!(runnable.args.cargo_args[0], "test");
        assert_eq!(runnable.args.cargo_extra_args, ["--offline"]);
        assert_eq!(runnable.args.environment["RUSTC_TOOLCHAIN"], "/toolchain");
        assert_eq!(runnable.args.override_cargo, None);
        assert_eq!(
            runnable.location.unwrap().into_location().range,
            range(9, 7, 9, 15)
        );

        let bare: Runnable = serde_json::from_value(
            json!({"label": "cargo check -p p", "kind": "cargo", "args": {}}),
        )
        .unwrap();
        assert!(bare.location.is_none());
        assert!(bare.args.cargo_args.is_empty());
    }
}
