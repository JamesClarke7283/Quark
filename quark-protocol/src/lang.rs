// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! Language intelligence: diagnostics, completion, navigation and refactoring.

use serde::{Deserialize, Serialize};

use crate::{Language, Location, Pos, Range, Severity, TextEdit, WorkspaceEdit, task::TaskSpec};

/// One incremental change to an open document. `range` refers to the document
/// before the change; changes in a batch are applied in order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DocChange {
    pub range: Range,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DocOpen {
    pub path: String,
    pub language: Language,
    pub version: i32,
    pub text: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiagnosticTag {
    /// Unused code: rendered faded.
    Unnecessary,
    /// Deprecated code: rendered struck through.
    Deprecated,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RelatedInfo {
    pub location: Location,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Diagnostic {
    pub range: Range,
    pub severity: Severity,
    pub message: String,
    /// Who reported it: `rustc`, `rust-analyzer`, `ruff`, `oxc`, `typescript` …
    #[serde(default)]
    pub source: String,
    /// Rule or error code, e.g. `E0308` or `F401`.
    #[serde(default)]
    pub code: Option<String>,
    /// A URL documenting `code`.
    #[serde(default)]
    pub code_href: Option<String>,
    #[serde(default)]
    pub tags: Vec<DiagnosticTag>,
    #[serde(default)]
    pub related: Vec<RelatedInfo>,
}

/// Payload of [`crate::events::LANG_DIAGNOSTICS`]: the complete set of
/// diagnostics one source has for one file. An empty list clears them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileDiagnostics {
    pub path: String,
    /// Diagnostics from different producers are merged by the UI keyed on this
    /// (`native`, `rust-analyzer`, `typescript-language-server` …).
    pub producer: String,
    /// Document version the diagnostics were computed for, if known.
    #[serde(default)]
    pub version: Option<i32>,
    pub diagnostics: Vec<Diagnostic>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SymbolKind {
    File,
    Module,
    Namespace,
    Package,
    Class,
    Method,
    Property,
    Field,
    Constructor,
    Enum,
    Interface,
    Function,
    Variable,
    Constant,
    String,
    Number,
    Boolean,
    Array,
    Object,
    Key,
    Null,
    EnumMember,
    Struct,
    Event,
    Operator,
    TypeParameter,
    Macro,
    Keyword,
    Snippet,
    Text,
    Unit,
    Value,
    Color,
    Reference,
    Folder,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct CompletionItem {
    pub label: String,
    #[serde(default)]
    pub kind: Option<SymbolKind>,
    /// Short type or signature shown to the right of the label.
    #[serde(default)]
    pub detail: Option<String>,
    /// Markdown documentation.
    #[serde(default)]
    pub documentation: Option<String>,
    /// Text to insert when no `edit` is given. Defaults to `label`.
    #[serde(default)]
    pub insert_text: Option<String>,
    /// Whether the inserted text uses snippet syntax (`$1`, `${2:name}`, `$0`).
    #[serde(default)]
    pub is_snippet: bool,
    /// Replace this range instead of the word before the cursor.
    #[serde(default)]
    pub edit: Option<TextEdit>,
    /// Extra edits elsewhere in the file, e.g. an auto-import.
    #[serde(default)]
    pub additional_edits: Vec<TextEdit>,
    #[serde(default)]
    pub sort_text: Option<String>,
    #[serde(default)]
    pub filter_text: Option<String>,
    #[serde(default)]
    pub deprecated: bool,
    /// Which engine produced the item (shown subtly in the popup).
    #[serde(default)]
    pub source: String,
    /// Opaque token for `lang_resolve_completion`, present when more detail
    /// can be fetched lazily.
    #[serde(default)]
    pub resolve: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct CompletionList {
    pub items: Vec<CompletionItem>,
    /// When true the list must be re-requested as the user keeps typing.
    #[serde(default)]
    pub incomplete: bool,
}

/// An available update to a plain Cargo version requirement.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CrateUpdate {
    /// Editor version for which the edit is valid.
    pub version: i32,
    /// Replaces just the numeric requirement inside its original quotes.
    pub edit: TextEdit,
}

/// Documentation and optional actions at the pointer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Hover {
    /// An explicit, undoable Cargo dependency update.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub crate_update: Option<CrateUpdate>,
    /// Markdown.
    pub contents: String,
    #[serde(default)]
    pub range: Option<Range>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ParameterInfo {
    /// `char` range of the parameter inside the signature label.
    pub start: u32,
    pub end: u32,
    #[serde(default)]
    pub documentation: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SignatureInfo {
    pub label: String,
    #[serde(default)]
    pub documentation: Option<String>,
    #[serde(default)]
    pub parameters: Vec<ParameterInfo>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct SignatureHelp {
    pub signatures: Vec<SignatureInfo>,
    #[serde(default)]
    pub active_signature: u32,
    #[serde(default)]
    pub active_parameter: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DocSymbol {
    pub name: String,
    #[serde(default)]
    pub detail: Option<String>,
    pub kind: SymbolKind,
    /// The whole definition.
    pub range: Range,
    /// Just the name.
    pub selection: Range,
    #[serde(default)]
    pub children: Vec<DocSymbol>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceSymbol {
    pub name: String,
    pub kind: SymbolKind,
    #[serde(default)]
    pub container: Option<String>,
    pub location: Location,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CodeAction {
    pub title: String,
    /// `quickfix`, `refactor.extract`, `source.organizeImports` …
    #[serde(default)]
    pub kind: Option<String>,
    #[serde(default)]
    pub preferred: bool,
    /// The edit, when it is already known.
    #[serde(default)]
    pub edit: Option<WorkspaceEdit>,
    /// Opaque token for `lang_run_code_action`, when the action has to be
    /// resolved or executed by its server first.
    #[serde(default)]
    pub token: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InlayKind {
    Type,
    Parameter,
    Other,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InlayHint {
    pub pos: Pos,
    pub label: String,
    pub kind: InlayKind,
    #[serde(default)]
    pub pad_left: bool,
    #[serde(default)]
    pub pad_right: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RenameTarget {
    pub range: Range,
    pub placeholder: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunnableKind {
    Run,
    Test,
    Bench,
    Doc,
}

/// A place in a source file that can be executed, before Quark has decided
/// *how* to execute it. Produced by source analysis; `quark-run` turns it into
/// a [`Runnable`] by choosing the interpreter, test runner and arguments.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunnableSite {
    /// `main`, a test function's name, a `describe` title …
    pub label: String,
    pub kind: RunnableKind,
    /// The line(s) the code lens belongs to (the item's name or header).
    pub range: Range,
    /// For tests: the names that lead to the test, outermost first. A Rust
    /// module path (`["parser", "tests", "roundtrip"]`), a Python class and
    /// method (`["TestParser", "test_roundtrip"]`), or JavaScript `describe`
    /// titles followed by the test title. Empty for [`RunnableKind::Run`].
    #[serde(default)]
    pub test_path: Vec<String>,
    /// True for a suite (module, class, `describe` block) rather than a
    /// single test.
    #[serde(default)]
    pub is_suite: bool,
}

/// Something in a source file that can be executed: a `main` function, a
/// test, a script … Rendered as a code lens above `range`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Runnable {
    pub label: String,
    pub kind: RunnableKind,
    pub range: Range,
    pub task: TaskSpec,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ServerState {
    /// The executable was not found; `message` says how to install it.
    Missing,
    Starting,
    /// Indexing or checking; `progress` may carry a percentage.
    Busy,
    Ready,
    Stopped,
    Failed,
}

/// Payload of [`crate::events::LANG_STATUS`] and the rows of `lang_servers`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ServerStatus {
    /// Stable identifier, e.g. `rust-analyzer`.
    pub id: String,
    /// Display name.
    pub name: String,
    pub languages: Vec<Language>,
    pub state: ServerState,
    #[serde(default)]
    pub message: Option<String>,
    /// 0–100 while `state` is [`ServerState::Busy`].
    #[serde(default)]
    pub progress: Option<f32>,
    /// The resolved executable, when found.
    #[serde(default)]
    pub command: Option<String>,
    /// While the server is missing: the command that installs it here, for
    /// the user to run or not.
    #[serde(default)]
    pub install: Option<String>,
    /// True for analysers compiled into Quark (they are always ready).
    #[serde(default)]
    pub native: bool,
}

/// Payload of [`crate::events::LANG_APPLY_EDIT`]: a language server asks the
/// editor to apply an edit (the tail end of some code actions).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApplyEdit {
    #[serde(default)]
    pub label: Option<String>,
    pub edit: WorkspaceEdit,
}

/// A semantic highlighting token, layered over lexical highlighting.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SemanticToken {
    pub line: u32,
    pub col: u32,
    pub len: u32,
    /// LSP token type, e.g. `function`, `parameter`, `macro`.
    pub kind: String,
    /// LSP modifiers, e.g. `mutable`, `declaration`, `async`.
    #[serde(default)]
    pub modifiers: Vec<String>,
}
