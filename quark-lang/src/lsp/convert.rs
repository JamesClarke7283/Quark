// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! Conversions between the Language Server Protocol and Quark's own types.
//!
//! Everything here is a pure function over data that was gathered before:
//! the server's answer, the texts of the documents it mentions (needed to
//! turn the server's columns into `char` columns and to clamp positions
//! into the document) and the paths its URIs stand for.

use std::collections::{BTreeMap, HashMap};

use quark_protocol::{
    FileEdits, FileOp, Location, Pos, Range, Severity, TextEdit, WorkspaceEdit,
    debug::DebugSpec,
    lang::{
        CompletionItem, Diagnostic, DiagnosticTag, DocSymbol, Hover, InlayHint, InlayKind,
        ParameterInfo, RelatedInfo, RenameTarget, Runnable, RunnableKind, SemanticToken,
        SignatureHelp, SignatureInfo, SymbolKind, WorkspaceSymbol,
    },
    task::{TaskKind, TaskSpec},
    text::char_col_from_utf16,
};
use serde::Deserialize;
use serde_json::Value;

use super::{caps::Legend, wire};
use crate::{
    diff::{apply_edits, minimal_edits},
    encoding::PositionEncoding,
    text::{Text, normalize_newlines, word_at},
    uri,
};

/// Translates one document's positions out of a server's encoding.
#[derive(Clone, Copy)]
pub(crate) struct Mapper<'a> {
    text: Option<&'a Text>,
    encoding: PositionEncoding,
}

impl<'a> Mapper<'a> {
    /// `text` is the document the positions refer to; without it columns
    /// are passed through, which is exact for ASCII lines and for UTF-32.
    pub(crate) fn new(text: Option<&'a Text>, encoding: PositionEncoding) -> Self {
        Self { text, encoding }
    }

    /// A server position as a position in the document, clamped into it.
    pub(crate) fn pos(&self, position: wire::Position) -> Pos {
        let Some(text) = self.text else {
            return Pos::new(position.line, position.character);
        };
        match text.line(position.line) {
            Some(line) => Pos::new(
                position.line,
                self.encoding.decode(&line, position.character),
            ),
            None => text.end(),
        }
    }

    /// A server range, clamped and with its ends in order.
    pub(crate) fn range(&self, range: wire::Range) -> Range {
        let (start, end) = (self.pos(range.start), self.pos(range.end));
        if end < start {
            Range::new(end, start)
        } else {
            Range::new(start, end)
        }
    }

    fn edit(&self, edit: &wire::TextEdit) -> TextEdit {
        TextEdit {
            range: self.range(edit.range),
            text: normalize_newlines(edit.new_text.clone()),
        }
    }
}

/// `pos` in `text` as a server position in `encoding`.
pub(crate) fn lsp_position(
    text: &Text,
    encoding: PositionEncoding,
    pos: Pos,
) -> lsp_types::Position {
    let pos = text.clamp(pos);
    let line = text.line(pos.line).unwrap_or_default();
    lsp_types::Position::new(pos.line, encoding.encode(&line, pos.col))
}

/// `range` in `text` as a server range in `encoding`.
pub(crate) fn lsp_range(text: &Text, encoding: PositionEncoding, range: Range) -> lsp_types::Range {
    let range = text.clamp_range(range);
    lsp_types::Range::new(
        lsp_position(text, encoding, range.start),
        lsp_position(text, encoding, range.end),
    )
}

/// The documents a server's answer mentions: the path each URI stands for
/// and, where it could be had, the text its positions refer to.
pub(crate) struct Texts {
    encoding: PositionEncoding,
    entries: HashMap<String, (Option<String>, Option<Text>)>,
}

impl Texts {
    pub(crate) fn new(encoding: PositionEncoding) -> Self {
        Self {
            encoding,
            entries: HashMap::new(),
        }
    }

    /// Record what `uri` stands for. `path` is `None` for URIs that are
    /// not files; `text` is `None` when the file could not be read.
    pub(crate) fn insert(&mut self, uri: &str, path: Option<String>, text: Option<Text>) {
        self.entries.insert(uri.to_owned(), (path, text));
    }

    pub(crate) fn contains(&self, uri: &str) -> bool {
        self.entries.contains_key(uri)
    }

    /// The same documents, with `text` as what the positions in `uri`
    /// refer to.
    pub(crate) fn with_text(&self, uri: &str, text: Text) -> Self {
        let mut entries = self.entries.clone();
        let path = entries.get(uri).and_then(|(path, _)| path.clone());
        entries.insert(uri.to_owned(), (path, Some(text)));
        Self {
            encoding: self.encoding,
            entries,
        }
    }

    /// The path `uri` stands for, when it is a file.
    pub(crate) fn path(&self, uri: &str) -> Option<String> {
        match self.entries.get(uri) {
            Some((path, _)) => path.clone(),
            None => uri::uri_to_path(uri),
        }
    }

    fn text(&self, uri: &str) -> Option<&Text> {
        self.entries.get(uri).and_then(|(_, text)| text.as_ref())
    }

    pub(crate) fn mapper(&self, uri: &str) -> Mapper<'_> {
        Mapper::new(self.text(uri), self.encoding)
    }

    fn location(&self, location: &wire::Location) -> Option<Location> {
        Some(Location {
            path: self.path(&location.uri)?,
            range: self.mapper(&location.uri).range(location.range),
        })
    }
}

// ---------------------------------------------------------------------------
// Markdown
// ---------------------------------------------------------------------------

/// Plain text as Markdown that renders as that text: markup characters are
/// escaped, line breaks and indentation kept.
pub(crate) fn plain_to_markdown(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + text.len() / 4);
    let mut lines = text.lines().peekable();
    while let Some(line) = lines.next() {
        let content = line.trim_start_matches([' ', '\t']);
        for indent in line[..line.len() - content.len()].chars() {
            out.push_str(if indent == '\t' {
                "&nbsp;&nbsp;&nbsp;&nbsp;"
            } else {
                "&nbsp;"
            });
        }
        // What would start a list, a heading underline or a quote.
        let digits = content.bytes().take_while(u8::is_ascii_digit).count();
        let ordered = digits > 0 && matches!(content.as_bytes().get(digits), Some(b'.' | b')'));
        for (at, c) in content.char_indices() {
            let special = matches!(
                c,
                '\\' | '`' | '*' | '_' | '[' | ']' | '<' | '>' | '&' | '|' | '~' | '#'
            ) || (at == 0 && matches!(c, '-' | '+' | '='))
                || (ordered && at == digits);
            if special {
                out.push('\\');
            }
            out.push(c);
        }
        if let Some(next) = lines.peek() {
            // Two trailing spaces make the line break a hard one; around an
            // empty line the break is a paragraph break already.
            if !content.is_empty() && !next.trim().is_empty() {
                out.push_str("  ");
            }
            out.push('\n');
        }
    }
    out
}

/// A fenced code block around `code`.
fn code_block(language: &str, code: &str) -> String {
    let longest_run = code.split(|c| c != '`').map(str::len).max().unwrap_or(0);
    let fence = "`".repeat(longest_run.max(2) + 1);
    format!(
        "{fence}{language}\n{}\n{fence}",
        code.trim_end_matches('\n')
    )
}

/// Documentation (`string | MarkupContent`) as Markdown.
fn markup(markup: &wire::Markup) -> Option<String> {
    let text = match markup {
        wire::Markup::Plain(text) => plain_to_markdown(text),
        wire::Markup::Content { kind, value } if kind == "markdown" => value.clone(),
        wire::Markup::Content { value, .. } => plain_to_markdown(value),
    };
    let text = text.trim();
    (!text.is_empty()).then(|| text.to_owned())
}

/// A `MarkedString`: Markdown, or code in a named language.
fn marked_string(value: &Value) -> Option<String> {
    let text = match value {
        Value::String(markdown) => markdown.clone(),
        Value::Object(code) => code_block(
            code.get("language").and_then(Value::as_str).unwrap_or(""),
            code.get("value").and_then(Value::as_str)?,
        ),
        _ => return None,
    };
    (!text.trim().is_empty()).then_some(text)
}

/// Hover contents in any of their three forms as Markdown.
fn hover_contents(contents: &Value) -> String {
    let text = match contents {
        Value::Array(parts) => parts
            .iter()
            .filter_map(marked_string)
            .collect::<Vec<_>>()
            .join("\n\n---\n\n"),
        Value::Object(content) if content.contains_key("kind") => {
            let value = content.get("value").and_then(Value::as_str).unwrap_or("");
            if content.get("kind").and_then(Value::as_str) == Some("markdown") {
                value.to_owned()
            } else {
                plain_to_markdown(value)
            }
        }
        other => marked_string(other).unwrap_or_default(),
    };
    text.trim().to_owned()
}

/// The answer to `textDocument/hover`.
pub(crate) fn hover(value: Value, mapper: &Mapper<'_>) -> Option<Hover> {
    let hover: wire::Hover = wire::parse("hover", value)?;
    let contents = hover_contents(&hover.contents);
    (!contents.is_empty()).then(|| Hover {
        crate_update: None,
        contents,
        range: hover.range.map(|range| mapper.range(range)),
    })
}

// ---------------------------------------------------------------------------
// Kinds
// ---------------------------------------------------------------------------

/// A protocol `SymbolKind` number.
pub(crate) fn symbol_kind(kind: i64) -> SymbolKind {
    match kind {
        1 => SymbolKind::File,
        2 => SymbolKind::Module,
        3 => SymbolKind::Namespace,
        4 => SymbolKind::Package,
        5 => SymbolKind::Class,
        6 => SymbolKind::Method,
        7 => SymbolKind::Property,
        8 => SymbolKind::Field,
        9 => SymbolKind::Constructor,
        10 => SymbolKind::Enum,
        11 => SymbolKind::Interface,
        12 => SymbolKind::Function,
        13 => SymbolKind::Variable,
        14 => SymbolKind::Constant,
        15 => SymbolKind::String,
        16 => SymbolKind::Number,
        17 => SymbolKind::Boolean,
        18 => SymbolKind::Array,
        19 => SymbolKind::Object,
        20 => SymbolKind::Key,
        21 => SymbolKind::Null,
        22 => SymbolKind::EnumMember,
        23 => SymbolKind::Struct,
        24 => SymbolKind::Event,
        25 => SymbolKind::Operator,
        26 => SymbolKind::TypeParameter,
        // A kind from a later protocol revision: show it as something.
        _ => SymbolKind::Variable,
    }
}

/// A protocol `CompletionItemKind` number.
fn completion_kind(kind: i64) -> Option<SymbolKind> {
    Some(match kind {
        1 => SymbolKind::Text,
        2 => SymbolKind::Method,
        3 => SymbolKind::Function,
        4 => SymbolKind::Constructor,
        5 => SymbolKind::Field,
        6 => SymbolKind::Variable,
        7 => SymbolKind::Class,
        8 => SymbolKind::Interface,
        9 => SymbolKind::Module,
        10 => SymbolKind::Property,
        11 => SymbolKind::Unit,
        12 => SymbolKind::Value,
        13 => SymbolKind::Enum,
        14 => SymbolKind::Keyword,
        15 => SymbolKind::Snippet,
        16 => SymbolKind::Color,
        17 => SymbolKind::File,
        18 => SymbolKind::Reference,
        19 => SymbolKind::Folder,
        20 => SymbolKind::EnumMember,
        21 => SymbolKind::Constant,
        22 => SymbolKind::Struct,
        23 => SymbolKind::Event,
        24 => SymbolKind::Operator,
        25 => SymbolKind::TypeParameter,
        _ => return None,
    })
}

// ---------------------------------------------------------------------------
// Diagnostics
// ---------------------------------------------------------------------------

/// One element of a `textDocument/publishDiagnostics` notification for the
/// document `uri`. `server` names the reporter when the diagnostic does not.
pub(crate) fn diagnostic(
    raw: &Value,
    uri: &str,
    texts: &Texts,
    server: &str,
) -> Option<Diagnostic> {
    let diagnostic = wire::Diagnostic::deserialize(raw).ok()?;
    let message = match diagnostic.message? {
        wire::Markup::Plain(text) => text,
        wire::Markup::Content { value, .. } => value,
    };
    if message.trim().is_empty() {
        return None;
    }
    // For every place a finding of the compiler mentions, rust-analyzer
    // adds a hint that points back at the finding, which lists those places
    // itself.
    const BACK: &str = "original diagnostic";
    if diagnostic.severity == Some(4)
        && (message == BACK
            || diagnostic
                .related_information
                .iter()
                .any(|related| related.message == BACK))
    {
        return None;
    }
    let advice = diagnostic.source.as_deref() == Some("clippy");
    let message = if advice || diagnostic.source.as_deref() == Some("rustc") {
        without_boilerplate(&message)
    } else {
        message
    };
    Some(Diagnostic {
        range: texts.mapper(uri).range(diagnostic.range),
        severity: match diagnostic.severity {
            // What Clippy warns about is advice: the program works. The
            // lints it is sure about come as errors and stay that.
            Some(2) if advice => Severity::Info,
            Some(2) => Severity::Warning,
            Some(3) => Severity::Info,
            Some(4) => Severity::Hint,
            // The protocol leaves an omitted severity to the client.
            _ => Severity::Error,
        },
        message,
        source: diagnostic
            .source
            .filter(|source| !source.is_empty())
            .unwrap_or_else(|| server.to_owned()),
        code: diagnostic
            .code
            .map(|code| match code {
                wire::Code::Number(number) => number.to_string(),
                wire::Code::Text(text) => text,
            })
            // gopls gives every finding of an analyser that has no
            // categories the code `default`, which tells the user nothing:
            // the analyser's name is the source.
            .filter(|code| !code.is_empty() && code != "default"),
        code_href: diagnostic
            .code_description
            .map(|description| description.href),
        tags: diagnostic
            .tags
            .iter()
            .filter_map(|tag| match tag {
                1 => Some(DiagnosticTag::Unnecessary),
                2 => Some(DiagnosticTag::Deprecated),
                _ => None,
            })
            .collect(),
        related: diagnostic
            .related_information
            .iter()
            .filter_map(|related| {
                Some(RelatedInfo {
                    location: texts.location(&related.location)?,
                    message: related.message.clone(),
                })
            })
            .collect(),
    })
}

/// A message of the Rust compiler without the lines that say which attribute
/// turned the lint on and where its page is: the code links there.
fn without_boilerplate(message: &str) -> String {
    let kept: Vec<&str> = message
        .lines()
        .filter(|line| {
            let line = line.trim_start();
            !(line.starts_with("for further information visit http")
                || (line.starts_with("`#[") && line.contains(" on by default"))
                || (line.starts_with("`#[") && line.contains("(part of `#[")))
        })
        .collect();
    if kept.iter().all(|line| line.trim().is_empty()) {
        return message.to_owned();
    }
    kept.join("\n").trim_end().to_owned()
}

/// The URIs of other documents that the raw diagnostics refer to.
pub(crate) fn related_uris(diagnostics: &[Value]) -> Vec<String> {
    diagnostics
        .iter()
        .filter_map(|raw| raw.get("relatedInformation")?.as_array())
        .flatten()
        .filter_map(|related| related.get("location")?.get("uri")?.as_str())
        .map(str::to_owned)
        .collect()
}

/// Whether the raw diagnostic's range touches `range` (both in the
/// server's own coordinates), for the context of a code action request.
pub(crate) fn diagnostic_touches(raw: &Value, range: &lsp_types::Range) -> bool {
    let Some(own) = raw
        .get("range")
        .cloned()
        .and_then(|own| wire::Range::deserialize(own).ok())
    else {
        return false;
    };
    let before = |a: (u32, u32), b: (u32, u32)| a < b;
    let (start, end) = (
        (own.start.line, own.start.character),
        (own.end.line, own.end.character),
    );
    let (wanted_start, wanted_end) = (
        (range.start.line, range.start.character),
        (range.end.line, range.end.character),
    );
    !before(end, wanted_start) && !before(wanted_end, start)
}

// ---------------------------------------------------------------------------
// Completion
// ---------------------------------------------------------------------------

/// What goes to the right of a completion's label: the label details'
/// description (an import source, a signature) or the item's detail,
/// preceded by the label details' own detail when that says something.
fn completion_detail(item: &wire::CompletionItem) -> Option<String> {
    let clean = |text: &Option<String>| {
        text.as_deref()
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .map(str::to_owned)
    };
    let details = item.label_details.as_ref();
    let description = details.and_then(|details| clean(&details.description));
    let main = description.or_else(|| clean(&item.detail));
    // Decorations such as `()` or `?` belong to the label and are dropped;
    // ones with words in them (`(use std::fmt::Write)`) carry information.
    let decoration = details
        .and_then(|details| clean(&details.detail))
        .filter(|detail| detail.chars().any(char::is_alphabetic));
    match (decoration, main) {
        (Some(decoration), Some(main)) if main.contains(&decoration) => Some(main),
        (Some(decoration), Some(main)) => Some(format!("{decoration} {main}")),
        (decoration, main) => decoration.or(main),
    }
}

/// One raw completion item. `source` is shown as the item's origin; the
/// caller adds the `resolve` token.
pub(crate) fn completion_item(
    raw: &Value,
    mapper: &Mapper<'_>,
    source: &str,
) -> Option<CompletionItem> {
    let item = wire::CompletionItem::deserialize(raw).ok()?;
    if item.label.is_empty() {
        return None;
    }
    // Of an insert/replace pair Quark applies the insert range: what is
    // right of the cursor stays, as most editors do by default.
    let edit = item.text_edit.as_ref().and_then(|edit| {
        Some(TextEdit {
            range: mapper.range(edit.range.or(edit.insert).or(edit.replace)?),
            text: normalize_newlines(edit.new_text.clone()),
        })
    });
    Some(CompletionItem {
        kind: item.kind.and_then(completion_kind),
        detail: completion_detail(&item),
        documentation: item.documentation.as_ref().and_then(markup),
        insert_text: match edit {
            Some(_) => None,
            None => item.insert_text.clone().map(normalize_newlines),
        },
        is_snippet: item.insert_text_format == Some(2),
        edit,
        additional_edits: item
            .additional_text_edits
            .iter()
            .map(|edit| mapper.edit(edit))
            .collect(),
        sort_text: item.sort_text,
        filter_text: item.filter_text,
        deprecated: item.deprecated == Some(true) || item.tags.contains(&1),
        source: source.to_owned(),
        resolve: None,
        label: item.label,
    })
}

/// Fold the answer to `completionItem/resolve` into the item it was asked
/// for. Only what a server may compute lazily is taken from the answer.
pub(crate) fn resolved_completion(
    mut item: CompletionItem,
    resolved: &Value,
    mapper: &Mapper<'_>,
) -> CompletionItem {
    if let Some(resolved) = completion_item(resolved, mapper, &item.source) {
        if resolved.detail.is_some() {
            item.detail = resolved.detail;
        }
        if resolved.documentation.is_some() {
            item.documentation = resolved.documentation;
        }
        if !resolved.additional_edits.is_empty() {
            item.additional_edits = resolved.additional_edits;
        }
    }
    item.resolve = None;
    item
}

// ---------------------------------------------------------------------------
// Signature help
// ---------------------------------------------------------------------------

fn signature(signature: &wire::SignatureInformation) -> SignatureInfo {
    let label = &signature.label;
    let char_of = |byte: usize| label[..byte].chars().count() as u32;
    let mut cursor = 0;
    let parameters = signature
        .parameters
        .iter()
        .map(|parameter| {
            let (start, end) = match &parameter.label {
                // Offsets into the label, in UTF-16 code units.
                Value::Array(offsets) => {
                    let offset = |i: usize| {
                        let units = offsets.get(i).and_then(Value::as_u64).unwrap_or(0);
                        char_col_from_utf16(label, u32::try_from(units).unwrap_or(u32::MAX))
                    };
                    (offset(0), offset(1).max(offset(0)))
                }
                // A substring: the first occurrence after the previous
                // parameter, so that `a: A, b: A` highlights the right `A`.
                Value::String(name) if !name.is_empty() => {
                    let found = label[cursor..]
                        .find(name.as_str())
                        .map(|at| at + cursor)
                        .or_else(|| label.find(name.as_str()));
                    match found {
                        Some(at) => {
                            cursor = at + name.len();
                            (char_of(at), char_of(at + name.len()))
                        }
                        None => (0, 0),
                    }
                }
                _ => (0, 0),
            };
            ParameterInfo {
                start,
                end,
                documentation: parameter.documentation.as_ref().and_then(markup),
            }
        })
        .collect();
    SignatureInfo {
        label: label.clone(),
        documentation: signature.documentation.as_ref().and_then(markup),
        parameters,
    }
}

/// The answer to `textDocument/signatureHelp`.
pub(crate) fn signature_help(value: Value) -> Option<SignatureHelp> {
    let help: wire::SignatureHelp = wire::parse("signature help", value)?;
    let last = help.signatures.len().checked_sub(1)?;
    let active_signature = (help.active_signature.unwrap_or(0) as usize).min(last);
    let active = &help.signatures[active_signature];
    // The signature's own active parameter wins over the shared one; a
    // value past the last parameter means none is active.
    let active_parameter = active
        .active_parameter
        .or(help.active_parameter)
        .unwrap_or(0);
    Some(SignatureHelp {
        active_signature: active_signature as u32,
        active_parameter: ((active_parameter as usize) < active.parameters.len())
            .then_some(active_parameter),
        signatures: help.signatures.iter().map(signature).collect(),
    })
}

// ---------------------------------------------------------------------------
// Locations and symbols
// ---------------------------------------------------------------------------

/// Locations as paths and document ranges; what is not a file is dropped,
/// as are repetitions.
pub(crate) fn locations(found: &[wire::Location], texts: &Texts) -> Vec<Location> {
    let mut out: Vec<Location> = Vec::with_capacity(found.len());
    for location in found.iter().filter_map(|found| texts.location(found)) {
        if !out.contains(&location) {
            out.push(location);
        }
    }
    out
}

fn symbol_name(name: &str) -> String {
    if name.trim().is_empty() {
        "(anonymous)".into()
    } else {
        name.to_owned()
    }
}

fn contains(outer: Range, inner: Range) -> bool {
    outer.start <= inner.start && inner.end <= outer.end
}

fn nested_symbol(symbol: &wire::DocumentSymbol, mapper: &Mapper<'_>) -> DocSymbol {
    let range = mapper.range(symbol.range);
    let selection = symbol
        .selection_range
        .map(|selection| mapper.range(selection))
        .filter(|selection| contains(range, *selection))
        .unwrap_or(Range::point(range.start));
    DocSymbol {
        name: symbol_name(&symbol.name),
        detail: symbol.detail.clone().filter(|detail| !detail.is_empty()),
        kind: symbol_kind(symbol.kind),
        range,
        selection,
        children: symbol
            .children
            .iter()
            .map(|child| nested_symbol(child, mapper))
            .collect(),
    }
}

/// Build an outline from flat symbols: a symbol whose range lies inside
/// another's becomes its child.
fn nest(mut flat: Vec<DocSymbol>) -> Vec<DocSymbol> {
    fn close(done: DocSymbol, open: &mut [DocSymbol], roots: &mut Vec<DocSymbol>) {
        match open.last_mut() {
            Some(parent) => parent.children.push(done),
            None => roots.push(done),
        }
    }
    // Outer symbols first: by start, then longest first.
    flat.sort_by(|a, b| {
        a.range
            .start
            .cmp(&b.range.start)
            .then(b.range.end.cmp(&a.range.end))
    });
    let mut roots = Vec::new();
    let mut open: Vec<DocSymbol> = Vec::new();
    for symbol in flat {
        while let Some(top) = open.last() {
            if contains(top.range, symbol.range) && top.range != symbol.range {
                break;
            }
            if let Some(done) = open.pop() {
                close(done, &mut open, &mut roots);
            }
        }
        open.push(symbol);
    }
    while let Some(done) = open.pop() {
        close(done, &mut open, &mut roots);
    }
    roots
}

/// The answer to `textDocument/documentSymbol`, hierarchical or flat.
pub(crate) fn document_symbols(value: Value, mapper: &Mapper<'_>) -> Vec<DocSymbol> {
    match wire::document_symbols(value) {
        wire::Symbols::Nested(symbols) => symbols
            .iter()
            .map(|symbol| nested_symbol(symbol, mapper))
            .collect(),
        wire::Symbols::Flat(symbols) => nest(
            symbols
                .iter()
                .map(|symbol| {
                    let range = mapper.range(symbol.location.range);
                    DocSymbol {
                        name: symbol_name(&symbol.name),
                        detail: None,
                        kind: symbol_kind(symbol.kind),
                        range,
                        selection: Range::point(range.start),
                        children: Vec::new(),
                    }
                })
                .collect(),
        ),
    }
}

/// The answer to `workspace/symbol`, in either of its element shapes.
pub(crate) fn workspace_symbols(
    found: &[wire::SymbolInformation],
    texts: &Texts,
) -> Vec<WorkspaceSymbol> {
    found
        .iter()
        .filter_map(|symbol| {
            Some(WorkspaceSymbol {
                name: symbol_name(&symbol.name),
                kind: symbol_kind(symbol.kind),
                container: symbol
                    .container_name
                    .clone()
                    .filter(|container| !container.is_empty()),
                location: Location {
                    path: texts.path(&symbol.location.uri)?,
                    range: texts
                        .mapper(&symbol.location.uri)
                        .range(symbol.location.range),
                },
            })
        })
        .collect()
}

// ---------------------------------------------------------------------------
// Edits
// ---------------------------------------------------------------------------

/// The text edits of a formatting answer, in document order.
pub(crate) fn text_edits(value: Value, mapper: &Mapper<'_>) -> Vec<TextEdit> {
    let mut edits: Vec<TextEdit> = wire::parse_list::<wire::TextEdit>("text edit", value)
        .iter()
        .map(|edit| mapper.edit(edit))
        .collect();
    // Stable: insertions at one position keep the server's order.
    edits.sort_by_key(|edit| edit.range.start);
    edits
}

/// The edits one file has collected while a workspace edit is converted.
struct FileChanges {
    path: String,
    key: String,
    /// The text before any edit, when it is known.
    original: Option<Text>,
    /// Edits against `original`.
    edits: Vec<TextEdit>,
    /// The text after every batch so far, once a second batch arrived.
    composed: Option<String>,
}

/// Workspace edits as file operations and per-file text edits.
///
/// `changes` are steps in the order the server wants them applied; several
/// workspace edits can be chained into one list. Quark's [`WorkspaceEdit`]
/// has no order between its parts, so the result is normalised to mean
/// "apply `ops` in order, then the text edits":
///
/// * edits to a file that a later step renames are filed under the new name;
/// * edits to a file that a later step deletes are dropped;
/// * when a file is edited in several steps, each relative to the result of
///   the one before, the steps are replayed on the file's text and replaced
///   by one set of edits against the original.
pub(crate) fn workspace_edit(changes: &[wire::Change], texts: &Texts) -> WorkspaceEdit {
    let mut files: Vec<FileChanges> = Vec::new();
    let mut ops = Vec::new();
    for change in changes {
        match change {
            wire::Change::Edit { uri, edits } => {
                let Some(path) = texts.path(uri) else {
                    continue;
                };
                let key = uri::path_key(&path);
                let at = match files.iter().position(|file| file.key == key) {
                    Some(at) => at,
                    None => {
                        files.push(FileChanges {
                            path,
                            key,
                            original: texts.text(uri).cloned(),
                            edits: Vec::new(),
                            composed: None,
                        });
                        files.len() - 1
                    }
                };
                let file = &mut files[at];
                if file.edits.is_empty() && file.composed.is_none() {
                    let mapper = Mapper::new(file.original.as_ref(), texts.encoding);
                    file.edits = edits.iter().map(|edit| mapper.edit(edit)).collect();
                    file.edits.sort_by_key(|edit| edit.range.start);
                    continue;
                }
                // A further batch refers to the text the earlier ones left.
                let before = match file.composed.take() {
                    Some(text) => text,
                    None => {
                        let original = file
                            .original
                            .as_ref()
                            .map(Text::to_string)
                            .unwrap_or_default();
                        apply_edits(&normalize_newlines(original), &file.edits)
                    }
                };
                let current = Text::new(&before);
                let mapper = Mapper::new(Some(&current), texts.encoding);
                let batch: Vec<TextEdit> = edits.iter().map(|edit| mapper.edit(edit)).collect();
                file.composed = Some(apply_edits(&before, &batch));
            }
            wire::Change::Create { uri } => {
                if let Some(path) = texts.path(uri) {
                    ops.push(FileOp::Create { path });
                }
            }
            wire::Change::Rename { old_uri, new_uri } => {
                let (Some(from), Some(to)) = (texts.path(old_uri), texts.path(new_uri)) else {
                    continue;
                };
                let (from_key, to_key) = (uri::path_key(&from), uri::path_key(&to));
                for file in files.iter_mut().filter(|file| file.key == from_key) {
                    file.path = to.clone();
                    file.key = to_key.clone();
                }
                ops.push(FileOp::Rename { from, to });
            }
            wire::Change::Delete { uri } => {
                if let Some(path) = texts.path(uri) {
                    let key = uri::path_key(&path);
                    files.retain(|file| file.key != key);
                    ops.push(FileOp::Delete { path });
                }
            }
        }
    }
    let files = files
        .into_iter()
        .map(|file| {
            let edits = match file.composed {
                Some(composed) => {
                    let original = file
                        .original
                        .as_ref()
                        .map(Text::to_string)
                        .unwrap_or_default();
                    minimal_edits(&normalize_newlines(original), &composed)
                }
                None => file.edits,
            };
            FileEdits {
                path: file.path,
                edits,
            }
        })
        .filter(|file| !file.edits.is_empty())
        .collect();
    WorkspaceEdit { files, ops }
}

// ---------------------------------------------------------------------------
// Inlay hints, semantic tokens, rename
// ---------------------------------------------------------------------------

/// The answer to `textDocument/inlayHint`.
pub(crate) fn inlay_hints(value: Value, mapper: &Mapper<'_>) -> Vec<InlayHint> {
    wire::parse_list::<wire::InlayHint>("inlay hint", value)
        .into_iter()
        .filter_map(|hint| {
            let label = match &hint.label {
                Value::String(label) => label.clone(),
                Value::Array(parts) => parts
                    .iter()
                    .filter_map(|part| part.get("value").and_then(Value::as_str))
                    .collect(),
                _ => return None,
            };
            (!label.is_empty()).then(|| InlayHint {
                pos: mapper.pos(hint.position),
                label,
                kind: match hint.kind {
                    Some(1) => InlayKind::Type,
                    Some(2) => InlayKind::Parameter,
                    _ => InlayKind::Other,
                },
                pad_left: hint.padding_left,
                pad_right: hint.padding_right,
            })
        })
        .collect()
}

/// Decode the answer to `textDocument/semanticTokens/full`: groups of five
/// numbers, each token positioned relative to the one before.
pub(crate) fn semantic_tokens(
    value: Value,
    legend: &Legend,
    text: &Text,
    encoding: PositionEncoding,
) -> Vec<SemanticToken> {
    let Some(tokens) = wire::parse::<wire::SemanticTokens>("semantic tokens", value) else {
        return Vec::new();
    };
    let mut out = Vec::with_capacity(tokens.data.len() / 5);
    let (mut line, mut start) = (0u32, 0u32);
    // The text of the current line, fetched once per line.
    let mut cached: Option<(u32, std::borrow::Cow<'_, str>)> = None;
    for token in tokens.data.as_chunks::<5>().0 {
        let (delta_line, delta_start, length) = (token[0], token[1], token[2]);
        if delta_line == 0 {
            start = start.saturating_add(delta_start);
        } else {
            line = line.saturating_add(delta_line);
            start = delta_start;
        }
        if cached
            .as_ref()
            .is_none_or(|(cached_line, _)| *cached_line != line)
        {
            cached = text.line(line).map(|content| (line, content));
        }
        // Tokens past the end of the document belong to a newer or older
        // version of it; there is nothing to colour.
        let Some((_, content)) = &cached else {
            break;
        };
        let Some(kind) = legend.types.get(token[3] as usize) else {
            continue;
        };
        let col = encoding.decode(content, start);
        let end = encoding.decode(content, start.saturating_add(length));
        if end <= col {
            continue;
        }
        out.push(SemanticToken {
            line,
            col,
            len: end - col,
            kind: kind.clone(),
            modifiers: legend
                .modifiers
                .iter()
                .enumerate()
                .filter(|(bit, _)| *bit < 32 && token[4] & (1 << bit) != 0)
                .map(|(_, modifier)| modifier.clone())
                .collect(),
        });
    }
    out
}

/// The answer to `textDocument/prepareRename` for a request at `pos`.
pub(crate) fn prepare_rename(
    value: Value,
    text: &Text,
    encoding: PositionEncoding,
    pos: Pos,
) -> Option<RenameTarget> {
    let mapper = Mapper::new(Some(text), encoding);
    let (range, placeholder) = match wire::prepare_rename(value) {
        wire::PrepareRename::No => return None,
        wire::PrepareRename::Range(range) => (mapper.range(range), None),
        wire::PrepareRename::Placeholder(range, placeholder) => {
            (mapper.range(range), Some(placeholder))
        }
        wire::PrepareRename::Default => (identifier_at(text, pos)?, None),
    };
    Some(RenameTarget {
        placeholder: placeholder.unwrap_or_else(|| text.slice(range)),
        range,
    })
}

/// The identifier touching `pos`, the default subject of a rename.
pub(crate) fn identifier_at(text: &Text, pos: Pos) -> Option<Range> {
    let pos = text.clamp(pos);
    let line = text.line(pos.line)?;
    let (start, end) = word_at(&line, pos.col)?;
    Some(Range::on_line(pos.line, start, end))
}

// ---------------------------------------------------------------------------
// rust-analyzer's runnables
// ---------------------------------------------------------------------------

/// The value of the cargo option `name` (`--bin x` or `--bin=x`).
fn cargo_option<'a>(args: &'a [String], name: &str) -> Option<&'a str> {
    args.iter().enumerate().find_map(|(at, arg)| {
        if arg == name {
            args.get(at + 1).map(String::as_str)
        } else {
            arg.strip_prefix(name)?.strip_prefix('=')
        }
    })
}

/// The answer to rust-analyzer's `experimental/runnables` for the document
/// at `document` (a path), as tasks ready to run.
pub(crate) fn runnables(value: Value, document: &str, texts: &Texts) -> Vec<Runnable> {
    let document_key = uri::path_key(document);
    let mut out = Vec::new();
    for runnable in wire::parse_list::<wire::Runnable>("runnable", value) {
        if runnable.kind != "cargo" {
            continue;
        }
        // Runnables without a place in the file ("check this package") are
        // commands, not code lenses.
        let Some(location) = runnable.location.map(wire::LocationLink::into_location) else {
            continue;
        };
        let Some(path) = texts.path(&location.uri) else {
            continue;
        };
        if uri::path_key(&path) != document_key {
            continue;
        }
        let args = runnable.args;
        let mut cargo_args = args.cargo_args.clone();
        cargo_args.extend(args.cargo_extra_args.iter().cloned());
        let kind = match cargo_args.first().map(String::as_str) {
            Some("run") => RunnableKind::Run,
            Some("test") if cargo_args.iter().any(|arg| arg == "--doc") => RunnableKind::Doc,
            Some("test") => RunnableKind::Test,
            Some("bench") => RunnableKind::Bench,
            _ => continue,
        };
        let program = args
            .override_cargo
            .clone()
            .unwrap_or_else(|| "cargo".into());
        let mut task_args = cargo_args.clone();
        if !args.executable_args.is_empty() {
            task_args.push("--".into());
            task_args.extend(args.executable_args.iter().cloned());
        }
        let range = texts.mapper(&location.uri).range(location.range);

        let debug = matches!(kind, RunnableKind::Run | RunnableKind::Test).then(|| {
            // Build the same target without running it; the debugger takes
            // the executable's path from cargo's JSON messages.
            let mut build: Vec<String> = match kind {
                RunnableKind::Run => vec!["build".into()],
                _ => vec!["test".into(), "--no-run".into()],
            };
            build.extend(cargo_args.iter().skip(1).cloned());
            build.push("--message-format=json".into());
            let target = ["--bin", "--example", "--test", "--bench"]
                .into_iter()
                .find_map(|option| cargo_option(&cargo_args, option))
                .or_else(|| cargo_args.iter().any(|arg| arg == "--lib").then_some("lib"))
                .or_else(|| cargo_option(&cargo_args, "--package"))
                .or_else(|| cargo_option(&cargo_args, "-p"))
                .unwrap_or("bin");
            Box::new(DebugSpec {
                name: runnable.label.clone(),
                adapter: String::new(),
                program: target.to_owned(),
                args: args.executable_args.clone(),
                cwd: args.cwd.clone().or_else(|| args.workspace_root.clone()),
                env: args.environment.clone(),
                stop_on_entry: false,
                pre_command: Some((program.clone(), build)),
                cargo_artifact: true,
                tests: false,
            })
        });

        let mut task = TaskSpec {
            id: format!("cargo:{}:{}", runnable.label, range.start.line),
            label: runnable.label.clone(),
            detail: String::new(),
            kind: match kind {
                RunnableKind::Run => TaskKind::Run,
                _ => TaskKind::Test,
            },
            program,
            args: task_args,
            cwd: args.workspace_root.clone().or_else(|| args.cwd.clone()),
            env: args.environment.clone(),
            source: "cargo".into(),
            debug,
        };
        task.detail = task.command_line();
        out.push(Runnable {
            label: runnable.label,
            kind,
            range,
            task,
        });
    }
    out
}

/// The environment of a runnable is a string map; anything else is dropped.
#[allow(dead_code)]
type Environment = BTreeMap<String, String>;

#[cfg(test)]
mod tests {
    use super::*;
    use quark_protocol::lang::CompletionList;
    use serde_json::json;

    const UTF8: PositionEncoding = PositionEncoding::Utf8;
    const UTF16: PositionEncoding = PositionEncoding::Utf16;
    const UTF32: PositionEncoding = PositionEncoding::Utf32;

    fn lsp_range_json(sl: u32, sc: u32, el: u32, ec: u32) -> Value {
        json!({"start": {"line": sl, "character": sc}, "end": {"line": el, "character": ec}})
    }

    fn range(sl: u32, sc: u32, el: u32, ec: u32) -> Range {
        Range::new(Pos::new(sl, sc), Pos::new(el, ec))
    }

    /// A path and its URI that are valid on the platform running the tests.
    fn file(name: &str) -> (String, String) {
        let path = if cfg!(windows) {
            format!(r"C:\work\{name}")
        } else {
            format!("/work/{name}")
        };
        let uri = uri::path_to_uri(&path).unwrap();
        (path, uri)
    }

    #[test]
    fn positions_convert_through_every_encoding() {
        // `🌍` is 4 UTF-8 bytes, 2 UTF-16 units, 1 char.
        let text = Text::new("let s = \"🌍é\"; // x\nsecond\n");
        let target = Pos::new(0, 13); // the `;`
        for (encoding, character) in [(UTF8, 17), (UTF16, 14), (UTF32, 13)] {
            let sent = lsp_position(&text, encoding, target);
            assert_eq!((sent.line, sent.character), (0, character), "{encoding:?}");
            let mapper = Mapper::new(Some(&text), encoding);
            let back = mapper.pos(wire::Position { line: 0, character });
            assert_eq!(back, target, "{encoding:?}");
        }
        let sent = lsp_range(&text, UTF16, range(1, 2, 0, 9));
        assert_eq!((sent.start.line, sent.start.character), (0, 9));
        assert_eq!((sent.end.line, sent.end.character), (1, 2));
        // Out-of-range positions are clamped before they are sent.
        let sent = lsp_position(&text, UTF8, Pos::new(1, 99));
        assert_eq!((sent.line, sent.character), (1, 6));
        let sent = lsp_position(&text, UTF8, Pos::new(42, 0));
        assert_eq!((sent.line, sent.character), (2, 0));
    }

    #[test]
    fn ranges_from_servers_are_clamped_and_ordered() {
        let text = Text::new("ab\ncd");
        let mapper = Mapper::new(Some(&text), UTF16);
        let parse = |value: Value| mapper.range(serde_json::from_value(value).unwrap());
        assert_eq!(parse(lsp_range_json(0, 1, 0, 99)), range(0, 1, 0, 2));
        assert_eq!(parse(lsp_range_json(1, 1, 9, 0)), range(1, 1, 1, 2));
        assert_eq!(parse(lsp_range_json(7, 3, 8, 1)), range(1, 2, 1, 2));
        assert_eq!(parse(lsp_range_json(1, 2, 0, 1)), range(0, 1, 1, 2));
        // Without the text the numbers pass through.
        let blind = Mapper::new(None, UTF16);
        assert_eq!(
            blind.range(serde_json::from_value(lsp_range_json(7, 3, 8, 1)).unwrap()),
            range(7, 3, 8, 1)
        );
    }

    #[test]
    fn plain_text_survives_as_markdown() {
        assert_eq!(plain_to_markdown("simple text"), "simple text");
        assert_eq!(
            plain_to_markdown("a *b* _c_ `d` [e] <f> g|h #i ~j & \\k"),
            "a \\*b\\* \\_c\\_ \\`d\\` \\[e\\] \\<f\\> g\\|h \\#i \\~j \\& \\\\k"
        );
        assert_eq!(
            plain_to_markdown("Args:\n    x: the value\n\ty: other\n\nReturns:\n  1. nothing"),
            "Args:  \n&nbsp;&nbsp;&nbsp;&nbsp;x: the value  \n&nbsp;&nbsp;&nbsp;&nbsp;y: other\n\nReturns:  \n&nbsp;&nbsp;1\\. nothing"
        );
        assert_eq!(
            plain_to_markdown("- item\n+ item\n=====\n12) twelve\n3.14 is not a list"),
            "\\- item  \n\\+ item  \n\\=====  \n12\\) twelve  \n3\\.14 is not a list"
        );
        assert_eq!(plain_to_markdown("a - b + c = d"), "a - b + c = d");
        assert_eq!(plain_to_markdown("one\r\ntwo"), "one  \ntwo");
        assert_eq!(plain_to_markdown(""), "");
    }

    #[test]
    fn hover_contents_come_in_three_shapes() {
        let mapper = Mapper::new(None, UTF16);
        // rust-analyzer and Pyright: Markdown content with a range.
        let ra = hover(
            json!({
                "contents": {"kind": "markdown", "value": "```rust\nfn main()\n```\n\n---\n\nThe entry point."},
                "range": lsp_range_json(0, 3, 0, 7)
            }),
            &mapper,
        )
        .unwrap();
        assert_eq!(
            ra.contents,
            "```rust\nfn main()\n```\n\n---\n\nThe entry point."
        );
        assert_eq!(ra.range, Some(range(0, 3, 0, 7)));

        // The deprecated forms older servers still use.
        let marked = hover(
            json!({"contents": [
                {"language": "python", "value": "def f(x: int) -> str"},
                "Formats *x*.",
                "",
                {"language": "text", "value": "has ``` inside"}
            ]}),
            &mapper,
        )
        .unwrap();
        assert_eq!(
            marked.contents,
            "```python\ndef f(x: int) -> str\n```\n\n---\n\nFormats *x*.\n\n---\n\n````text\nhas ``` inside\n````"
        );
        assert_eq!(marked.range, None);
        let scalar = hover(
            json!({"contents": {"language": "ts", "value": "const x: number"}}),
            &mapper,
        )
        .unwrap();
        assert_eq!(scalar.contents, "```ts\nconst x: number\n```");
        let string = hover(json!({"contents": "**bold** stays bold"}), &mapper).unwrap();
        assert_eq!(string.contents, "**bold** stays bold");

        // Plain text is escaped rather than interpreted.
        let plain = hover(
            json!({"contents": {"kind": "plaintext", "value": "x * y * z"}}),
            &mapper,
        )
        .unwrap();
        assert_eq!(plain.contents, "x \\* y \\* z");

        // Nothing to show is no hover at all.
        for empty in [
            json!(null),
            json!({"contents": ""}),
            json!({"contents": []}),
            json!({"contents": {"kind": "markdown", "value": "  \n"}}),
            json!({"contents": [""]}),
            json!({}),
        ] {
            assert_eq!(hover(empty.clone(), &mapper), None, "{empty}");
        }
    }

    #[test]
    fn rust_analyzer_completion_items_convert() {
        let text = Text::new("fn main() {\n    let s = String::n\n}\n");
        let mapper = Mapper::new(Some(&text), UTF8);
        let raw = json!({
            "label": "new",
            "labelDetails": {"detail": "()", "description": "const fn() -> String"},
            "kind": 3,
            "detail": "const fn() -> String",
            "documentation": {"kind": "markdown", "value": "Creates a new empty `String`."},
            "deprecated": false,
            "sortText": "7fffffff",
            "filterText": "new",
            "insertTextFormat": 2,
            "textEdit": {
                "newText": "new()$0",
                "insert": lsp_range_json(1, 20, 1, 21),
                "replace": lsp_range_json(1, 20, 1, 21)
            },
            "additionalTextEdits": [],
            "data": {"position": {"textDocument": {"uri": "file:///p/src/main.rs"}, "position": {"line": 1, "character": 21}}, "imports": [], "version": 3}
        });
        let item = completion_item(&raw, &mapper, "rust-analyzer").unwrap();
        assert_eq!(
            item,
            CompletionItem {
                label: "new".into(),
                kind: Some(SymbolKind::Function),
                detail: Some("const fn() -> String".into()),
                documentation: Some("Creates a new empty `String`.".into()),
                insert_text: None,
                is_snippet: true,
                edit: Some(TextEdit {
                    range: range(1, 20, 1, 21),
                    text: "new()$0".into()
                }),
                additional_edits: vec![],
                sort_text: Some("7fffffff".into()),
                filter_text: Some("new".into()),
                deprecated: false,
                source: "rust-analyzer".into(),
                resolve: None,
            }
        );

        // A flyimport: the label details say where it comes from.
        let import = json!({
            "label": "HashMap",
            "labelDetails": {"detail": " (use std::collections::HashMap)", "description": "HashMap<K, V, S>"},
            "kind": 22,
            "tags": [1],
            "textEdit": {"newText": "HashMap", "range": lsp_range_json(1, 20, 1, 21)}
        });
        let item = completion_item(&import, &mapper, "rust-analyzer").unwrap();
        assert_eq!(
            item.detail.as_deref(),
            Some("(use std::collections::HashMap) HashMap<K, V, S>")
        );
        assert_eq!(item.kind, Some(SymbolKind::Struct));
        assert!(item.deprecated);
        assert!(!item.is_snippet);

        // … and resolving it brings the import edit.
        let resolved = json!({
            "label": "HashMap",
            "detail": "struct HashMap<K, V, S = RandomState>",
            "documentation": "A hash map.",
            "textEdit": {"newText": "IGNORED", "range": lsp_range_json(0, 0, 0, 0)},
            "additionalTextEdits": [
                {"range": lsp_range_json(0, 0, 0, 0), "newText": "use std::collections::HashMap;\r\n\r\n"}
            ]
        });
        let mut waiting = item.clone();
        waiting.resolve = Some("token".into());
        let done = resolved_completion(waiting, &resolved, &mapper);
        assert_eq!(done.resolve, None);
        assert_eq!(done.edit, item.edit);
        assert_eq!(
            done.detail.as_deref(),
            Some("struct HashMap<K, V, S = RandomState>")
        );
        assert_eq!(done.documentation.as_deref(), Some("A hash map."));
        assert_eq!(
            done.additional_edits,
            [TextEdit {
                range: range(0, 0, 0, 0),
                text: "use std::collections::HashMap;\n\n".into()
            }]
        );
        // A resolve answer that makes no sense leaves the item as it was.
        let mut waiting = item.clone();
        waiting.resolve = Some("token".into());
        assert_eq!(resolved_completion(waiting, &json!(null), &mapper), item);
    }

    #[test]
    fn pyright_and_typescript_completion_items_convert() {
        // UTF-16 columns: the edit sits after an astral character.
        let text = Text::new("s = \"🌍\"; os.pa\n");
        let mapper = Mapper::new(Some(&text), UTF16);
        let pyright = json!({
            "label": "path",
            "kind": 9,
            "sortText": "09.9999.path",
            "data": {"uri": "file:///work/a.py", "position": {"line": 0, "character": 15}, "symbolLabel": "path"}
        });
        let item = completion_item(&pyright, &mapper, "Pyright").unwrap();
        assert_eq!(item.label, "path");
        assert_eq!(item.kind, Some(SymbolKind::Module));
        assert_eq!(item.insert_text, None);
        assert_eq!(item.edit, None);
        assert_eq!(item.detail, None);

        let auto_import = json!({
            "label": "Path",
            "kind": 7,
            "detail": "Auto-import",
            "labelDetails": {"description": "pathlib"},
            "documentation": "```python\nfrom pathlib import Path\n```",
            "textEdit": {"newText": "Path", "range": lsp_range_json(0, 13, 0, 15)},
            "additionalTextEdits": [{"range": lsp_range_json(0, 0, 0, 0), "newText": "from pathlib import Path\n"}]
        });
        let item = completion_item(&auto_import, &mapper, "Pyright").unwrap();
        assert_eq!(item.detail.as_deref(), Some("pathlib"));
        // Columns 13..15 in UTF-16 are chars 12..14.
        assert_eq!(item.edit.as_ref().unwrap().range, range(0, 12, 0, 14));
        // A plain string is plain text: its backticks are not markup.
        assert_eq!(
            item.documentation.as_deref(),
            Some("\\`\\`\\`python  \nfrom pathlib import Path  \n\\`\\`\\`")
        );
        assert_eq!(item.additional_edits.len(), 1);

        let typescript = json!({
            "label": "toString",
            "kind": 2,
            "sortText": "11",
            "labelDetails": {"detail": "?"},
            "insertText": "toString?.()",
            "insertTextFormat": 1,
            "filterText": ".toString",
            "commitCharacters": [".", ",", "("],
            "data": {"file": "/work/a.ts", "line": 1, "offset": 16, "entryNames": ["toString"]}
        });
        let item = completion_item(&typescript, &mapper, "typescript-language-server").unwrap();
        assert_eq!(item.insert_text.as_deref(), Some("toString?.()"));
        assert_eq!(item.detail, None);
        assert_eq!(item.filter_text.as_deref(), Some(".toString"));
        assert_eq!(item.kind, Some(SymbolKind::Method));

        assert_eq!(completion_item(&json!({"label": ""}), &mapper, "x"), None);
        assert_eq!(completion_item(&json!({"kind": 2}), &mapper, "x"), None);
        assert_eq!(completion_item(&json!("label"), &mapper, "x"), None);
        // Unknown kinds and formats are not an error.
        let odd = completion_item(
            &json!({"label": "x", "kind": 99, "insertTextFormat": 7}),
            &mapper,
            "x",
        )
        .unwrap();
        assert_eq!((odd.kind, odd.is_snippet), (None, false));
        let _ = CompletionList::default();
    }

    #[test]
    fn signature_help_parameters_become_char_ranges() {
        // rust-analyzer: offsets into the label.
        let help = signature_help(json!({
            "signatures": [{
                "label": "fn größe(a: &str, b: usize) -> usize",
                "documentation": {"kind": "markdown", "value": "Measures."},
                "parameters": [{"label": [9, 16]}, {"label": [18, 26]}],
                "activeParameter": 1
            }],
            "activeSignature": 0,
            "activeParameter": 0
        }))
        .unwrap();
        assert_eq!(help.active_signature, 0);
        assert_eq!(help.active_parameter, Some(1));
        let signature = &help.signatures[0];
        assert_eq!(signature.documentation.as_deref(), Some("Measures."));
        let label: Vec<char> = signature.label.chars().collect();
        let slice = |p: &ParameterInfo| {
            label[p.start as usize..p.end as usize]
                .iter()
                .collect::<String>()
        };
        assert_eq!(slice(&signature.parameters[0]), "a: &str");
        assert_eq!(slice(&signature.parameters[1]), "b: usize");

        // Offsets are UTF-16 units: an astral character before shifts them.
        let help = signature_help(json!({
            "signatures": [{"label": "f(🌍: A, b: B)", "parameters": [{"label": [2, 7]}, {"label": [9, 13]}]}]
        }))
        .unwrap();
        let signature = &help.signatures[0];
        let label: Vec<char> = signature.label.chars().collect();
        let slice = |p: &ParameterInfo| {
            label[p.start as usize..p.end as usize]
                .iter()
                .collect::<String>()
        };
        assert_eq!(slice(&signature.parameters[0]), "🌍: A");
        assert_eq!(slice(&signature.parameters[1]), "b: B");
        assert_eq!(help.active_parameter, Some(0));

        // Pyright and TypeScript: parameter labels are substrings.
        let help = signature_help(json!({
            "signatures": [
                {"label": "(x: int) -> None", "parameters": [{"label": "x: int"}]},
                {"label": "(a: T, b: T, c) -> T", "parameters": [
                    {"label": "a: T", "documentation": "first"},
                    {"label": "b: T"},
                    {"label": "T"},
                    {"label": "missing"}
                ]}
            ],
            "activeSignature": 1,
            "activeParameter": 2
        }))
        .unwrap();
        assert_eq!(help.active_signature, 1);
        assert_eq!(help.active_parameter, Some(2));
        let parameters = &help.signatures[1].parameters;
        assert_eq!((parameters[0].start, parameters[0].end), (1, 5));
        assert_eq!(parameters[0].documentation.as_deref(), Some("first"));
        assert_eq!((parameters[1].start, parameters[1].end), (7, 11));
        // The bare `T` is looked for after `b: T`: the return type.
        assert_eq!((parameters[2].start, parameters[2].end), (19, 20));
        assert_eq!((parameters[3].start, parameters[3].end), (0, 0));

        // Past the last parameter: nothing is active.
        let help = signature_help(json!({
            "signatures": [{"label": "f(a)", "parameters": [{"label": "a"}]}],
            "activeSignature": 5,
            "activeParameter": 1
        }))
        .unwrap();
        assert_eq!(help.active_signature, 0);
        assert_eq!(help.active_parameter, None);
        assert_eq!(signature_help(json!({"signatures": []})), None);
        assert_eq!(signature_help(Value::Null), None);
    }

    #[test]
    fn locations_map_uris_and_columns() {
        let (main, main_uri) = file("src/main.rs");
        let (lib, lib_uri) = file("src/[gen]/lib rs.rs");
        let mut texts = Texts::new(UTF8);
        texts.insert(
            &main_uri,
            Some(main.clone()),
            Some(Text::new("// é\nfn main() {}\n")),
        );
        texts.insert(
            &lib_uri,
            Some(lib.clone()),
            Some(Text::new("pub fn größe() {}\r\n")),
        );
        texts.insert("untitled:Untitled-1", None, None);
        let found = wire::locations(json!([
            {"uri": main_uri, "range": lsp_range_json(1, 3, 1, 7)},
            // After `ö` (2 bytes) and `ß` (2 bytes): bytes 7..14 are chars 7..12.
            {"targetUri": lib_uri, "targetRange": lsp_range_json(0, 0, 0, 19), "targetSelectionRange": lsp_range_json(0, 7, 0, 14)},
            {"uri": "untitled:Untitled-1", "range": lsp_range_json(0, 0, 0, 1)},
            {"uri": main_uri, "range": lsp_range_json(1, 3, 1, 7)},
            {"uri": main_uri, "range": lsp_range_json(99, 0, 99, 5)}
        ]));
        assert_eq!(
            locations(&found, &texts),
            [
                Location {
                    path: main.clone(),
                    range: range(1, 3, 1, 7)
                },
                Location {
                    path: lib,
                    range: range(0, 7, 0, 12)
                },
                Location {
                    path: main,
                    range: range(2, 0, 2, 0)
                },
            ]
        );
        // A URI nobody resolved beforehand still becomes a path.
        let (other, other_uri) = file("other.rs");
        let found = wire::locations(json!({"uri": other_uri, "range": lsp_range_json(4, 2, 4, 6)}));
        assert_eq!(
            locations(&found, &texts),
            [Location {
                path: other,
                range: range(4, 2, 4, 6)
            }]
        );
        assert!(texts.contains("untitled:Untitled-1"));
        assert!(!texts.contains(&other_uri));
    }

    #[test]
    fn nested_document_symbols_convert() {
        let text = Text::new(
            "struct Point {\n    x: i32,\n}\nimpl Point {\n    fn new() -> Self { todo!() }\n}\n",
        );
        let mapper = Mapper::new(Some(&text), UTF8);
        let symbols = document_symbols(
            json!([
                {
                    "name": "Point", "kind": 23, "detail": "",
                    "range": lsp_range_json(0, 0, 2, 1),
                    "selectionRange": lsp_range_json(0, 7, 0, 12),
                    "children": [{
                        "name": "x", "kind": 8, "detail": "i32",
                        "range": lsp_range_json(1, 4, 1, 10),
                        "selectionRange": lsp_range_json(1, 4, 1, 5)
                    }]
                },
                {
                    "name": "impl Point", "kind": 19,
                    "range": lsp_range_json(3, 0, 5, 1),
                    // Not inside the range: replaced by the range's start.
                    "selectionRange": lsp_range_json(0, 7, 0, 12),
                    "children": [{
                        "name": "", "kind": 6, "tags": [1], "deprecated": true,
                        "range": lsp_range_json(4, 4, 4, 32),
                        "selectionRange": lsp_range_json(4, 7, 4, 10)
                    }]
                }
            ]),
            &mapper,
        );
        assert_eq!(
            symbols,
            [
                DocSymbol {
                    name: "Point".into(),
                    detail: None,
                    kind: SymbolKind::Struct,
                    range: range(0, 0, 2, 1),
                    selection: range(0, 7, 0, 12),
                    children: vec![DocSymbol {
                        name: "x".into(),
                        detail: Some("i32".into()),
                        kind: SymbolKind::Field,
                        range: range(1, 4, 1, 10),
                        selection: range(1, 4, 1, 5),
                        children: vec![],
                    }],
                },
                DocSymbol {
                    name: "impl Point".into(),
                    detail: None,
                    kind: SymbolKind::Object,
                    range: range(3, 0, 5, 1),
                    selection: range(3, 0, 3, 0),
                    children: vec![DocSymbol {
                        name: "(anonymous)".into(),
                        detail: None,
                        kind: SymbolKind::Method,
                        range: range(4, 4, 4, 32),
                        selection: range(4, 7, 4, 10),
                        children: vec![],
                    }],
                },
            ]
        );
        assert!(document_symbols(Value::Null, &mapper).is_empty());
    }

    #[test]
    fn flat_document_symbols_are_nested_by_range() {
        let mapper = Mapper::new(None, UTF16);
        let symbol = |name: &str, kind: i64, sl: u32, el: u32| {
            json!({"name": name, "kind": kind, "containerName": "ignored",
                   "location": {"uri": "file:///m.py", "range": lsp_range_json(sl, 0, el, 0)}})
        };
        // python-lsp-server style, deliberately out of order.
        let symbols = document_symbols(
            json!([
                symbol("method_b", 6, 5, 7),
                symbol("Outer", 5, 0, 8),
                symbol("helper", 12, 9, 11),
                symbol("method_a", 6, 1, 4),
                symbol("local", 13, 2, 3),
                symbol("twin", 13, 9, 11),
            ]),
            &mapper,
        );
        let names =
            |symbols: &[DocSymbol]| symbols.iter().map(|s| s.name.clone()).collect::<Vec<_>>();
        assert_eq!(names(&symbols), ["Outer", "helper", "twin"]);
        assert_eq!(names(&symbols[0].children), ["method_a", "method_b"]);
        assert_eq!(names(&symbols[0].children[0].children), ["local"]);
        assert_eq!(symbols[0].kind, SymbolKind::Class);
        assert_eq!(symbols[0].selection, range(0, 0, 0, 0));
        assert!(symbols[1].children.is_empty());
    }

    #[test]
    fn workspace_symbols_convert_from_both_shapes() {
        let (path, uri) = file("src/lib.rs");
        let mut texts = Texts::new(UTF16);
        texts.insert(&uri, Some(path.clone()), None);
        let found = wire::parse_list::<wire::SymbolInformation>(
            "symbol",
            json!([
                {"name": "parse", "kind": 12, "containerName": "parser",
                 "location": {"uri": uri, "range": lsp_range_json(10, 7, 10, 12)}},
                {"name": "Config", "kind": 23, "containerName": "",
                 "location": {"uri": uri}, "data": 5},
                {"name": "virtual", "kind": 12, "location": {"uri": "jdt://contents/x"}},
                {"name": "broken"}
            ]),
        );
        assert_eq!(
            workspace_symbols(&found, &texts),
            [
                WorkspaceSymbol {
                    name: "parse".into(),
                    kind: SymbolKind::Function,
                    container: Some("parser".into()),
                    location: Location {
                        path: path.clone(),
                        range: range(10, 7, 10, 12)
                    },
                },
                WorkspaceSymbol {
                    name: "Config".into(),
                    kind: SymbolKind::Struct,
                    container: None,
                    location: Location {
                        path,
                        range: range(0, 0, 0, 0)
                    },
                },
            ]
        );
    }

    #[test]
    fn workspace_edits_convert_changes_and_operations() {
        let (a, a_uri) = file("a.rs");
        let (b, b_uri) = file("b.rs");
        let (new, new_uri) = file("new.rs");
        let (gone, gone_uri) = file("gone.rs");
        let mut texts = Texts::new(UTF16);
        texts.insert(
            &a_uri,
            Some(a.clone()),
            Some(Text::new("let 🌍 = old;\nold();\n")),
        );
        for (uri, path) in [(&b_uri, &b), (&new_uri, &new), (&gone_uri, &gone)] {
            texts.insert(uri, Some(path.clone()), None);
        }

        // The `changes` form, as a rename answers.
        let edit = workspace_edit(
            &wire::workspace_edit(json!({"changes": {
                a_uri.clone(): [
                    {"range": lsp_range_json(1, 0, 1, 3), "newText": "new"},
                    {"range": lsp_range_json(0, 9, 0, 12), "newText": "new"}
                ],
                "untitled:1": [{"range": lsp_range_json(0, 0, 0, 0), "newText": "x"}]
            }})),
            &texts,
        );
        assert_eq!(
            edit,
            WorkspaceEdit {
                files: vec![FileEdits {
                    path: a.clone(),
                    edits: vec![
                        // UTF-16 column 9 is char 8: the globe is two units.
                        TextEdit {
                            range: range(0, 8, 0, 11),
                            text: "new".into()
                        },
                        TextEdit {
                            range: range(1, 0, 1, 3),
                            text: "new".into()
                        },
                    ],
                }],
                ops: vec![],
            }
        );

        // `documentChanges` with resource operations, as code actions answer.
        let edit = workspace_edit(
            &wire::workspace_edit(json!({"documentChanges": [
                {"kind": "create", "uri": new_uri},
                {"textDocument": {"uri": new_uri, "version": null}, "edits": [
                    {"range": lsp_range_json(0, 0, 0, 0), "newText": "pub fn moved() {}\n"}
                ]},
                {"textDocument": {"uri": a_uri, "version": 3}, "edits": [
                    {"range": lsp_range_json(1, 0, 2, 0), "newText": ""}
                ]},
                {"textDocument": {"uri": gone_uri, "version": 1}, "edits": [
                    {"range": lsp_range_json(0, 0, 0, 1), "newText": "never applied"}
                ]},
                {"kind": "rename", "oldUri": a_uri, "newUri": b_uri},
                {"kind": "delete", "uri": gone_uri}
            ]})),
            &texts,
        );
        assert_eq!(
            edit,
            WorkspaceEdit {
                files: vec![
                    FileEdits {
                        path: new.clone(),
                        edits: vec![TextEdit {
                            range: range(0, 0, 0, 0),
                            text: "pub fn moved() {}\n".into()
                        }],
                    },
                    // Edited as `a.rs`, then renamed: filed under the new name.
                    FileEdits {
                        path: b.clone(),
                        edits: vec![TextEdit {
                            range: range(1, 0, 2, 0),
                            text: String::new()
                        }],
                    },
                ],
                ops: vec![
                    FileOp::Create { path: new },
                    FileOp::Rename { from: a, to: b },
                    FileOp::Delete { path: gone },
                ],
            }
        );
        assert!(workspace_edit(&[], &texts).is_empty());
    }

    #[test]
    fn successive_edits_of_one_file_are_composed() {
        let (path, uri) = file("main.ts");
        let mut texts = Texts::new(UTF16);
        let original = "import {b} from './b';\nconst x = 1;\nuse(x);\n";
        texts.insert(&uri, Some(path.clone()), Some(Text::new(original)));
        // First step adds an import line, second step edits what is now
        // line 2: its range only makes sense after the first.
        let first = wire::workspace_edit(json!({"documentChanges": [
            {"textDocument": {"uri": uri, "version": 1}, "edits": [
                {"range": lsp_range_json(0, 0, 0, 0), "newText": "import {a} from './a';\n"}
            ]}
        ]}));
        let second = wire::workspace_edit(json!({"changes": {
            uri.clone(): [{"range": lsp_range_json(2, 6, 2, 7), "newText": "renamed"},
                          {"range": lsp_range_json(3, 4, 3, 5), "newText": "renamed"}]
        }}));
        let chained: Vec<wire::Change> = first.into_iter().chain(second).collect();
        let edit = workspace_edit(&chained, &texts);
        assert_eq!(edit.files.len(), 1);
        assert_eq!(edit.files[0].path, path);
        assert_eq!(
            apply_edits(original, &edit.files[0].edits),
            "import {a} from './a';\nimport {b} from './b';\nconst renamed = 1;\nuse(renamed);\n"
        );
        // Still fine-grained: the untouched import line is in no edit.
        assert!(
            edit.files[0]
                .edits
                .iter()
                .all(|e| !e.text.contains("'./b'"))
        );
    }

    #[test]
    fn formatting_edits_are_ordered_and_normalised() {
        let text = Text::new("fn  main( ) {\n}\n");
        let mapper = Mapper::new(Some(&text), UTF8);
        let edits = text_edits(
            json!([
                {"range": lsp_range_json(0, 8, 0, 11), "newText": "()"},
                {"range": lsp_range_json(0, 2, 0, 4), "newText": " "},
                {"range": lsp_range_json(1, 1, 9, 9), "newText": "\r\n"},
                {"newText": "no range"}
            ]),
            &mapper,
        );
        assert_eq!(
            edits,
            [
                TextEdit {
                    range: range(0, 2, 0, 4),
                    text: " ".into()
                },
                TextEdit {
                    range: range(0, 8, 0, 11),
                    text: "()".into()
                },
                TextEdit {
                    range: range(1, 1, 2, 0),
                    text: "\n".into()
                },
            ]
        );
        assert!(text_edits(Value::Null, &mapper).is_empty());
    }

    #[test]
    fn inlay_hints_join_their_label_parts() {
        let text = Text::new("let größe = f(1);\n");
        let mapper = Mapper::new(Some(&text), UTF8);
        let hints = inlay_hints(
            json!([
                {
                    // After `größe`: byte 11 is char 9.
                    "position": {"line": 0, "character": 11},
                    "label": [
                        {"value": ": "},
                        {"value": "Vec", "location": {"uri": "file:///lib/[x].rs", "range": lsp_range_json(1, 0, 1, 3)}},
                        {"value": "<u8>", "tooltip": "bytes"}
                    ],
                    "kind": 1, "paddingLeft": false, "paddingRight": true,
                    "data": {"file_id": 0}
                },
                {"position": {"line": 0, "character": 16}, "label": "x:", "kind": 2},
                {"position": {"line": 0, "character": 0}, "label": "plain"},
                {"position": {"line": 0, "character": 0}, "label": ""},
                {"position": {"line": 0, "character": 0}, "label": 5},
                {"label": "no position, lands at the start"}
            ]),
            &mapper,
        );
        assert_eq!(
            hints,
            [
                InlayHint {
                    pos: Pos::new(0, 9),
                    label: ": Vec<u8>".into(),
                    kind: InlayKind::Type,
                    pad_left: false,
                    pad_right: true
                },
                InlayHint {
                    pos: Pos::new(0, 14),
                    label: "x:".into(),
                    kind: InlayKind::Parameter,
                    pad_left: false,
                    pad_right: false
                },
                InlayHint {
                    pos: Pos::new(0, 0),
                    label: "plain".into(),
                    kind: InlayKind::Other,
                    pad_left: false,
                    pad_right: false
                },
                InlayHint {
                    pos: Pos::new(0, 0),
                    label: "no position, lands at the start".into(),
                    kind: InlayKind::Other,
                    pad_left: false,
                    pad_right: false
                },
            ]
        );
    }

    #[test]
    fn semantic_tokens_are_decoded_with_the_legend() {
        let legend = Legend {
            types: vec![
                "keyword".into(),
                "function".into(),
                "variable".into(),
                "string".into(),
            ],
            modifiers: vec!["declaration".into(), "mutable".into(), "async".into()],
        };
        let text = Text::new("fn größe() {\n    let mut s = \"🌍\";\n}\n");
        // Line 0: `fn` at 0 (len 2), `größe` at byte 3 (7 bytes).
        // Line 1: `let` at 4, `mut` at +4, `s` at +4, the string at +4.
        let data = json!({"resultId": "9", "data": [
            0, 0, 2, 0, 0,
            0, 3, 7, 1, 1,
            1, 4, 3, 0, 0,
            0, 4, 3, 0, 0,
            0, 4, 1, 2, 3,
            0, 4, 6, 3, 0,
            0, 0, 1, 9, 0,
            7, 0, 3, 0, 0
        ]});
        let tokens = semantic_tokens(data.clone(), &legend, &text, UTF8);
        let token = |line, col, len, kind: &str, modifiers: &[&str]| SemanticToken {
            line,
            col,
            len,
            kind: kind.into(),
            modifiers: modifiers.iter().map(|m| (*m).to_owned()).collect(),
        };
        assert_eq!(
            tokens,
            [
                token(0, 0, 2, "keyword", &[]),
                token(0, 3, 5, "function", &["declaration"]),
                token(1, 4, 3, "keyword", &[]),
                token(1, 8, 3, "keyword", &[]),
                token(1, 12, 1, "variable", &["declaration", "mutable"]),
                // Six bytes, three chars: quote, globe, quote.
                token(1, 16, 3, "string", &[]),
                // Type 9 is not in the legend: skipped. The token on line 8
                // is past the end of the document: decoding stops.
            ]
        );

        // The same tokens counted in UTF-16.
        let utf16 = json!({"data": [0, 3, 5, 1, 0, 1, 16, 4, 3, 4]});
        assert_eq!(
            semantic_tokens(utf16, &legend, &text, UTF16),
            [
                token(0, 3, 5, "function", &[]),
                token(1, 16, 3, "string", &["async"])
            ]
        );
        // A token running past the end of its line is cut there; one that
        // starts past it disappears.
        let overlong = json!({"data": [2, 0, 50, 0, 0, 0, 40, 2, 0, 0]});
        assert_eq!(
            semantic_tokens(overlong, &legend, &text, UTF8),
            [token(2, 0, 1, "keyword", &[])]
        );
        assert!(semantic_tokens(json!({"data": [0, 0, 2]}), &legend, &text, UTF8).is_empty());
        assert!(semantic_tokens(Value::Null, &legend, &text, UTF8).is_empty());
        assert!(semantic_tokens(json!({"data": "?"}), &legend, &text, UTF8).is_empty());
    }

    #[test]
    fn prepare_rename_answers_become_targets() {
        let text = Text::new("let größe_2 = wert;\n");
        let at = Pos::new(0, 6);
        let target = |value: Value, encoding| prepare_rename(value, &text, encoding, at);
        // rust-analyzer: a bare range (bytes 4..13 are chars 4..11).
        assert_eq!(
            target(lsp_range_json(0, 4, 0, 13), UTF8),
            Some(RenameTarget {
                range: range(0, 4, 0, 11),
                placeholder: "größe_2".into()
            })
        );
        // Pyright and TypeScript: range and placeholder.
        assert_eq!(
            target(
                json!({"range": lsp_range_json(0, 4, 0, 11), "placeholder": "größe_2"}),
                UTF16
            ),
            Some(RenameTarget {
                range: range(0, 4, 0, 11),
                placeholder: "größe_2".into()
            })
        );
        // "You decide": the identifier under the cursor.
        assert_eq!(
            target(json!({"defaultBehavior": true}), UTF16),
            Some(RenameTarget {
                range: range(0, 4, 0, 11),
                placeholder: "größe_2".into()
            })
        );
        assert_eq!(target(Value::Null, UTF16), None);
        assert_eq!(
            prepare_rename(
                json!({"defaultBehavior": true}),
                &text,
                UTF16,
                Pos::new(0, 12)
            ),
            None
        );
        assert_eq!(
            identifier_at(&text, Pos::new(0, 15)),
            Some(range(0, 14, 0, 18))
        );
        assert_eq!(identifier_at(&text, Pos::new(9, 9)), None);
    }

    #[test]
    fn diagnostics_convert_with_related_information() {
        let (main, main_uri) = file("src/main.rs");
        let (lib, lib_uri) = file("src/lib.rs");
        let mut texts = Texts::new(UTF8);
        texts.insert(
            &main_uri,
            Some(main.clone()),
            Some(Text::new("fn main() {\n    let größe: u32 = \"x\";\n}\n")),
        );
        texts.insert(&lib_uri, Some(lib.clone()), None);
        let raw = json!({
            // Bytes 23..26 on a line with two 2-byte characters: chars 21..24.
            "range": lsp_range_json(1, 23, 1, 26),
            "severity": 1,
            "code": "E0308",
            "codeDescription": {"href": "https://doc.rust-lang.org/error-index.html#E0308"},
            "source": "rustc",
            "message": "mismatched types\nexpected `u32`, found `&str`",
            "relatedInformation": [
                {"location": {"uri": main_uri, "range": lsp_range_json(1, 17, 1, 20)}, "message": "expected due to this"},
                {"location": {"uri": lib_uri, "range": lsp_range_json(3, 0, 3, 4)}, "message": "defined here"},
                {"location": {"uri": "untitled:1", "range": lsp_range_json(0, 0, 0, 0)}, "message": "nowhere"}
            ],
            "data": {"rendered": "error[E0308]: mismatched types"}
        });
        assert_eq!(
            related_uris(std::slice::from_ref(&raw)),
            [main_uri.clone(), lib_uri.clone(), "untitled:1".to_owned()]
        );
        let converted = diagnostic(&raw, &main_uri, &texts, "rust-analyzer").unwrap();
        assert_eq!(
            converted,
            Diagnostic {
                range: range(1, 21, 1, 24),
                severity: Severity::Error,
                message: "mismatched types\nexpected `u32`, found `&str`".into(),
                source: "rustc".into(),
                code: Some("E0308".into()),
                code_href: Some("https://doc.rust-lang.org/error-index.html#E0308".into()),
                tags: vec![],
                related: vec![
                    RelatedInfo {
                        location: Location {
                            path: main,
                            range: range(1, 15, 1, 18)
                        },
                        message: "expected due to this".into()
                    },
                    RelatedInfo {
                        location: Location {
                            path: lib,
                            range: range(3, 0, 3, 4)
                        },
                        message: "defined here".into()
                    },
                ],
            }
        );

        // TypeScript: numeric code, tags, no source of its own.
        let unused = json!({
            "range": lsp_range_json(0, 3, 0, 7), "severity": 4, "code": 6133,
            "message": "'main' is declared but its value is never read.", "tags": [1, 2, 3]
        });
        let converted =
            diagnostic(&unused, &main_uri, &texts, "typescript-language-server").unwrap();
        assert_eq!(converted.severity, Severity::Hint);
        assert_eq!(converted.code.as_deref(), Some("6133"));
        assert_eq!(converted.source, "typescript-language-server");
        assert_eq!(
            converted.tags,
            [DiagnosticTag::Unnecessary, DiagnosticTag::Deprecated]
        );

        // gopls: the analyser (of `go vet`, or a check of staticcheck) is
        // the source, and its placeholder for "no category" is not a code.
        for (source, message) in [
            ("assign", "self-assignment of count"),
            ("SA4018", "self-assignment of count to count"),
        ] {
            let finding = json!({
                "range": lsp_range_json(0, 3, 0, 7), "severity": 2, "code": "default",
                "source": source, "message": message
            });
            let converted = diagnostic(&finding, &main_uri, &texts, "gopls").unwrap();
            assert_eq!((converted.source.as_str(), converted.code), (source, None));
        }

        // What Clippy advises ranks below the compiler's warnings, what it
        // rejects does not.
        for (source, severity, expected) in [
            ("clippy", 2, Severity::Info),
            ("clippy", 1, Severity::Error),
            ("rustc", 2, Severity::Warning),
        ] {
            let finding = json!({
                "range": lsp_range_json(0, 3, 0, 7), "severity": severity, "source": source,
                "code": "needless_return", "message": "unneeded `return` statement"
            });
            let converted = diagnostic(&finding, &main_uri, &texts, "rust-analyzer").unwrap();
            assert_eq!(converted.severity, expected, "{source} {severity}");
        }
        let back = json!({
            "range": lsp_range_json(0, 3, 0, 7), "severity": 4, "source": "rustc",
            "message": "original diagnostic"
        });
        assert_eq!(diagnostic(&back, &main_uri, &texts, "rust-analyzer"), None);
        let help = json!({
            "range": lsp_range_json(0, 3, 0, 7), "severity": 4, "source": "clippy",
            "message": "remove `return`: `sum`",
            "relatedInformation": [{
                "location": { "uri": main_uri, "range": lsp_range_json(0, 3, 0, 7) },
                "message": "original diagnostic"
            }]
        });
        assert_eq!(diagnostic(&help, &main_uri, &texts, "rust-analyzer"), None);
        for (message, shown) in [
            (
                "unused variable: `a`\n`#[warn(unused_variables)]` (part of `#[warn(unused)]`) on by default",
                "unused variable: `a`",
            ),
            (
                "unneeded `return` statement\nfor further information visit https://rust-lang.github.io/\n`#[warn(clippy::needless_return)]` on by default",
                "unneeded `return` statement",
            ),
            (
                "mismatched types\nexpected `u8`",
                "mismatched types\nexpected `u8`",
            ),
        ] {
            let finding = json!({
                "range": lsp_range_json(0, 3, 0, 7), "source": "rustc", "message": message
            });
            let converted = diagnostic(&finding, &main_uri, &texts, "rust-analyzer").unwrap();
            assert_eq!(converted.message, shown);
        }

        // Severity left out: an error. Positions past the end: clamped.
        let vague =
            json!({"range": lsp_range_json(40, 0, 41, 0), "message": "something", "source": ""});
        let converted = diagnostic(&vague, &main_uri, &texts, "ty").unwrap();
        assert_eq!(converted.severity, Severity::Error);
        assert_eq!(converted.range, range(3, 0, 3, 0));
        assert_eq!(converted.source, "ty");
        assert_eq!(
            diagnostic(
                &json!({"range": lsp_range_json(0, 0, 0, 1)}),
                &main_uri,
                &texts,
                "x"
            ),
            None
        );
        assert_eq!(
            diagnostic(&json!({"message": "  "}), &main_uri, &texts, "x"),
            None
        );
        for (severity, expected) in [(2, Severity::Warning), (3, Severity::Info)] {
            let raw = json!({"message": "m", "severity": severity});
            assert_eq!(
                diagnostic(&raw, &main_uri, &texts, "x").unwrap().severity,
                expected
            );
        }
    }

    #[test]
    fn diagnostics_are_matched_to_a_requested_range() {
        let raw = json!({"range": lsp_range_json(2, 4, 2, 9), "message": "m"});
        let wanted = |sl, sc, el, ec| {
            lsp_types::Range::new(
                lsp_types::Position::new(sl, sc),
                lsp_types::Position::new(el, ec),
            )
        };
        assert!(diagnostic_touches(&raw, &wanted(2, 6, 2, 6)));
        assert!(diagnostic_touches(&raw, &wanted(2, 9, 2, 9)));
        assert!(diagnostic_touches(&raw, &wanted(2, 4, 2, 4)));
        assert!(diagnostic_touches(&raw, &wanted(0, 0, 9, 0)));
        assert!(diagnostic_touches(&raw, &wanted(1, 0, 2, 5)));
        assert!(!diagnostic_touches(&raw, &wanted(2, 10, 2, 12)));
        assert!(!diagnostic_touches(&raw, &wanted(2, 0, 2, 3)));
        assert!(!diagnostic_touches(&raw, &wanted(3, 0, 3, 0)));
        assert!(!diagnostic_touches(
            &json!({"message": "no range"}),
            &wanted(0, 0, 9, 0)
        ));
    }

    #[test]
    fn rust_analyzer_runnables_become_tasks() {
        let (main, main_uri) = file("src/main.rs");
        let (other, other_uri) = file("src/other.rs");
        let mut texts = Texts::new(UTF8);
        texts.insert(&main_uri, Some(main.clone()), Some(Text::new("fn main() {}\n\n#[cfg(test)]\nmod tests {\n    #[test]\n    fn größe_works() {}\n}\n")));
        texts.insert(&other_uri, Some(other), None);
        let link = |uri: &str, sl: u32, sc: u32, ec: u32| json!({"targetUri": uri, "targetRange": lsp_range_json(sl, 0, sl + 1, 0), "targetSelectionRange": lsp_range_json(sl, sc, sl, ec)});
        let answer = json!([
            {
                "label": "run demo",
                "location": link(&main_uri, 0, 3, 7),
                "kind": "cargo",
                "args": {"workspaceRoot": "/work", "cwd": "/work", "cargoArgs": ["run", "--package", "demo", "--bin", "demo"], "executableArgs": [], "environment": {"RUSTC_TOOLCHAIN": "/tc"}}
            },
            {
                "label": "test tests::größe_works",
                "location": link(&main_uri, 5, 7, 20),
                "kind": "cargo",
                "args": {"workspaceRoot": "/work", "cwd": "/work/demo", "cargoArgs": ["test", "--package", "demo", "--bin=demo"], "cargoExtraArgs": ["--offline"], "executableArgs": ["tests::größe_works", "--exact", "--show-output"]}
            },
            {
                "label": "test-mod tests",
                "location": link(&main_uri, 3, 4, 9),
                "kind": "cargo",
                "args": {"cwd": "/work", "cargoArgs": ["test", "--package", "demo", "--lib"], "executableArgs": ["tests", "--show-output"]}
            },
            {
                "label": "doctest f",
                "location": link(&main_uri, 0, 3, 7),
                "kind": "cargo",
                "args": {"workspaceRoot": "/work", "cargoArgs": ["test", "--doc", "--package", "demo"], "executableArgs": ["f", "--show-output"]}
            },
            {
                "label": "bench b",
                "location": link(&main_uri, 0, 3, 7),
                "kind": "cargo",
                "args": {"workspaceRoot": "/work", "cargoArgs": ["bench", "--package", "demo", "--bench", "b"], "executableArgs": ["b"], "overrideCargo": "cargo-criterion"}
            },
            {"label": "cargo check -p demo --all-targets", "kind": "cargo", "args": {"workspaceRoot": "/work", "cargoArgs": ["check", "--package", "demo", "--all-targets"], "executableArgs": []}},
            {"label": "cargo test -p demo --all-targets", "kind": "cargo", "args": {"cargoArgs": ["test", "--package", "demo", "--all-targets"], "executableArgs": []}},
            {"label": "elsewhere", "location": link(&other_uri, 0, 0, 1), "kind": "cargo", "args": {"cargoArgs": ["run"], "executableArgs": []}},
            {"label": "a shell thing", "location": link(&main_uri, 0, 0, 1), "kind": "shell", "args": {"program": "make", "args": ["x"], "cwd": "/work"}}
        ]);
        let found = runnables(answer, &main, &texts);
        assert_eq!(found.len(), 5);

        let run = &found[0];
        assert_eq!(
            (run.label.as_str(), run.kind, run.range),
            ("run demo", RunnableKind::Run, range(0, 3, 0, 7))
        );
        assert_eq!(run.task.program, "cargo");
        assert_eq!(run.task.args, ["run", "--package", "demo", "--bin", "demo"]);
        assert_eq!(run.task.cwd.as_deref(), Some("/work"));
        assert_eq!(run.task.kind, TaskKind::Run);
        assert_eq!(run.task.source, "cargo");
        assert_eq!(run.task.label, "run demo");
        assert_eq!(run.task.detail, "cargo run --package demo --bin demo");
        assert_eq!(run.task.env["RUSTC_TOOLCHAIN"], "/tc");
        assert_eq!(run.task.id, "cargo:run demo:0");
        let debug = run.task.debug.as_deref().unwrap();
        assert_eq!(debug.program, "demo");
        assert!(debug.cargo_artifact);
        assert!(debug.args.is_empty());
        assert_eq!(
            debug.pre_command,
            Some((
                "cargo".into(),
                vec![
                    "build".into(),
                    "--package".into(),
                    "demo".into(),
                    "--bin".into(),
                    "demo".into(),
                    "--message-format=json".into()
                ]
            ))
        );
        assert_eq!(debug.env["RUSTC_TOOLCHAIN"], "/tc");

        let test = &found[1];
        // The name is selected: bytes 7..20 are chars 7..18.
        assert_eq!(
            (test.kind, test.range),
            (RunnableKind::Test, range(5, 7, 5, 18))
        );
        assert_eq!(
            test.task.args,
            [
                "test",
                "--package",
                "demo",
                "--bin=demo",
                "--offline",
                "--",
                "tests::größe_works",
                "--exact",
                "--show-output"
            ]
        );
        assert_eq!(test.task.kind, TaskKind::Test);
        assert_eq!(test.task.cwd.as_deref(), Some("/work"));
        let debug = test.task.debug.as_deref().unwrap();
        assert_eq!(debug.program, "demo");
        assert_eq!(
            debug.args,
            ["tests::größe_works", "--exact", "--show-output"]
        );
        assert_eq!(debug.cwd.as_deref(), Some("/work/demo"));
        assert_eq!(
            debug.pre_command.as_ref().unwrap().1,
            [
                "test",
                "--no-run",
                "--package",
                "demo",
                "--bin=demo",
                "--offline",
                "--message-format=json"
            ]
        );

        let module = &found[2];
        assert_eq!(module.task.debug.as_deref().unwrap().program, "lib");
        assert_eq!(module.task.cwd.as_deref(), Some("/work"));

        let doc = &found[3];
        assert_eq!(doc.kind, RunnableKind::Doc);
        assert_eq!(doc.task.kind, TaskKind::Test);
        assert!(doc.task.debug.is_none());

        let bench = &found[4];
        assert_eq!(bench.kind, RunnableKind::Bench);
        assert_eq!(bench.task.program, "cargo-criterion");
        assert!(bench.task.debug.is_none());
        assert!(runnables(Value::Null, &main, &texts).is_empty());
    }
}
