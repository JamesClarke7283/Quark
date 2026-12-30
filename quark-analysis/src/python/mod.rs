// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! Python analysis on top of Ruff's parser, linter and formatter.

use std::{path::Path, sync::Arc};

use quark_protocol::{Pos, Range};
use ruff_python_ast::{ModModule, PySourceType, token::Token};
use ruff_python_parser::{Parsed, parse_expression, parse_unchecked_source};
use ruff_text_size::{TextRange, TextSize};

use crate::{Source, util::Doc};

pub(crate) mod auto_import;
pub(crate) mod complete;
pub(crate) mod env;
pub(crate) mod files;
pub(crate) mod format;
pub(crate) mod infer;
#[cfg(test)]
mod libraries;
pub(crate) mod lint;
pub(crate) mod model;
pub(crate) mod navigate;
pub(crate) mod runnables;
pub(crate) mod scope;
pub(crate) mod settings;
pub(crate) mod symbols;
pub(crate) mod syntax;

use infer::{Engine, LocalEnv, Ty};
use model::{Module, Origin};
use scope::Scopes;

/// Python's keywords, soft keywords included.
pub(crate) const KEYWORDS: &[&str] = &[
    "False", "None", "True", "and", "as", "assert", "async", "await", "break", "case", "class",
    "continue", "def", "del", "elif", "else", "except", "finally", "for", "from", "global", "if",
    "import", "in", "is", "lambda", "match", "nonlocal", "not", "or", "pass", "raise", "return",
    "try", "type", "while", "with", "yield",
];

/// Keywords that are never valid as a name (soft keywords are).
pub(crate) fn is_reserved(word: &str) -> bool {
    KEYWORDS.contains(&word) && !matches!(word, "case" | "match" | "type")
}

/// The module name a file is imported by, as far as its path tells.
pub(crate) fn module_name(path: &Path) -> String {
    let stem = path
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    if stem == "__init__" {
        return path
            .parent()
            .and_then(Path::file_name)
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or(stem);
    }
    stem
}

/// One parsed document and its summary.
pub(crate) struct Analysis<'a> {
    pub source: &'a Source<'a>,
    pub doc: Doc<'a>,
    pub parsed: Parsed<ModModule>,
    pub module: Arc<Module>,
}

impl<'a> Analysis<'a> {
    pub fn new(source: &'a Source<'a>) -> Self {
        let parsed = parse_unchecked_source(source.text, PySourceType::from(source.path));
        let module = Arc::new(model::summarise_ast(
            parsed.syntax(),
            source.text,
            &module_name(source.path),
            Origin::File(source.path.to_path_buf()),
        ));
        Self {
            source,
            doc: Doc::new(source.text),
            parsed,
            module,
        }
    }

    pub fn tokens(&self) -> &[Token] {
        self.parsed.tokens()
    }

    /// The text offset of a position.
    pub fn offset(&self, pos: Pos) -> usize {
        self.doc.offset(pos)
    }

    /// The protocol range of a syntax range.
    pub fn range(&self, range: TextRange) -> Range {
        self.doc
            .range(range.start().to_usize(), range.end().to_usize())
    }
}

/// Everything a position-based request works with.
pub(crate) struct Cx<'e> {
    pub file: &'e Analysis<'e>,
    pub scopes: &'e Scopes<'e>,
    pub engine: &'e Engine<'e>,
}

impl<'e> Cx<'e> {
    /// The name environment at `offset`.
    pub fn env(&self, offset: usize) -> LocalEnv<'e, 'e> {
        let at = text_size(offset);
        LocalEnv {
            module: &self.file.module,
            scopes: self.scopes,
            doc: &self.file.doc,
            scope: self.scopes.scope_at(at, &self.file.doc),
            offset: at,
        }
    }

    /// The type of the expression written in `range` of the document, as
    /// evaluated at `offset`.
    pub fn ty_of(&self, range: std::ops::Range<usize>, offset: usize) -> Ty {
        let Some(source) = self.file.source.text.get(range) else {
            return Ty::Unknown;
        };
        match parse_expression(source) {
            Ok(parsed) => self.engine.eval(parsed.expr(), &self.env(offset), 0),
            Err(_) => Ty::Unknown,
        }
    }
}

/// A byte offset as a text size; offsets beyond what the parser supports
/// clamp to the end.
pub(crate) fn text_size(offset: usize) -> TextSize {
    TextSize::try_from(offset).unwrap_or(TextSize::new(u32::MAX))
}
