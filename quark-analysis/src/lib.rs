// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! Native code analysis for Quark: Python via Ruff and JavaScript/TypeScript
//! via oxc.
//!
//! Everything here is a synchronous function over source text. Nothing spawns
//! a process, so these analyses are available on every machine, instantly,
//! with no tools installed. `quark-lang` calls them on a worker thread and
//! combines their results with those of external language servers where one
//! is running.
//!
//! The functions at the crate root dispatch on [`Source::language`]; they
//! return empty results for languages [`supports`] does not list.

use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

use quark_protocol::{
    Language, Location, Pos, Range, Result, WorkspaceEdit,
    lang::{
        CodeAction, CompletionList, Diagnostic, DocSymbol, Hover, RenameTarget, RunnableSite,
        SignatureHelp,
    },
};

/// One document to analyse.
#[derive(Debug, Clone, Copy)]
pub struct Source<'a> {
    pub path: &'a Path,
    /// The current contents of the document (`\n` line endings).
    pub text: &'a str,
    pub language: Language,
    /// The workspace root, for resolving imports and reading project
    /// configuration (`pyproject.toml`, `ruff.toml`, `package.json`,
    /// `tsconfig.json`).
    pub root: Option<&'a Path>,
}

/// Analysis options that come from the user's settings.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Options {
    /// Ruff rule selectors to use when the project has no Ruff configuration
    /// of its own, e.g. `["E", "F", "W"]`.
    pub ruff_select: Vec<String>,
}

/// A thread-safe cache of what other files in the project define, used for
/// completion, hover and go-to-definition across files.
///
/// It reads files from disk on demand and re-reads them when their
/// modification time changes; unsaved editor buffers are supplied through
/// [`ProjectIndex::set_overlay`].
#[derive(Debug, Default)]
pub struct ProjectIndex {
    _private: (),
}

impl ProjectIndex {
    pub fn new() -> Self {
        Self::default()
    }

    /// Change the workspace root. Clears everything cached for the old one.
    pub fn set_root(&self, _root: Option<PathBuf>) {}

    /// Use `text` instead of the file on disk for `path` (an open, possibly
    /// unsaved document). `None` removes the overlay.
    pub fn set_overlay(&self, _path: &Path, _text: Option<Arc<str>>) {}

    /// Forget what is cached for `path` (it changed on disk).
    pub fn invalidate(&self, _path: &Path) {}
}

/// Whether Quark has a native analyser for `language`.
pub fn supports(_language: Language) -> bool {
    false
}

/// Syntax errors and lint findings for one document.
pub fn diagnostics(_source: &Source<'_>, _options: &Options) -> Vec<Diagnostic> {
    Vec::new()
}

/// Completions at `pos`.
pub fn completions(_source: &Source<'_>, _pos: Pos, _index: &ProjectIndex) -> CompletionList {
    CompletionList::default()
}

/// Documentation and type information for the symbol at `pos`.
pub fn hover(_source: &Source<'_>, _pos: Pos, _index: &ProjectIndex) -> Option<Hover> {
    None
}

/// The signature of the call `pos` is inside of.
pub fn signature_help(
    _source: &Source<'_>,
    _pos: Pos,
    _index: &ProjectIndex,
) -> Option<SignatureHelp> {
    None
}

/// Where the symbol at `pos` is defined.
pub fn definition(_source: &Source<'_>, _pos: Pos, _index: &ProjectIndex) -> Vec<Location> {
    Vec::new()
}

/// Every reference to the symbol at `pos`, including its definition.
pub fn references(_source: &Source<'_>, _pos: Pos, _index: &ProjectIndex) -> Vec<Location> {
    Vec::new()
}

/// The range and current name of the symbol at `pos`, if it can be renamed.
pub fn prepare_rename(_source: &Source<'_>, _pos: Pos) -> Option<RenameTarget> {
    None
}

/// The edit that renames the symbol at `pos` to `new_name`.
pub fn rename(
    _source: &Source<'_>,
    _pos: Pos,
    _new_name: &str,
    _index: &ProjectIndex,
) -> Option<WorkspaceEdit> {
    None
}

/// The outline of a document.
pub fn document_symbols(_source: &Source<'_>) -> Vec<DocSymbol> {
    Vec::new()
}

/// The whole document, formatted. `Ok(None)` means the language has no
/// native formatter; an error means the document could not be formatted
/// (typically because it does not parse).
pub fn format(_source: &Source<'_>) -> Result<Option<String>> {
    Ok(None)
}

/// Quick fixes and refactorings available for `range`.
pub fn code_actions(
    _source: &Source<'_>,
    _range: Range,
    _options: &Options,
    _index: &ProjectIndex,
) -> Vec<CodeAction> {
    Vec::new()
}

/// Entry points and tests in a document.
pub fn runnable_sites(_source: &Source<'_>) -> Vec<RunnableSite> {
    Vec::new()
}
