// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! Native code analysis for Quark: Python via Ruff and JavaScript/TypeScript
//! via oxc, and the syntax of the data formats (JSON, TOML and YAML) by
//! parsers of their own.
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

mod data;
mod index;
mod js;
mod js_format;
mod js_style;
mod python;
mod util;

pub use python::files::python_files;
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
    /// Beside `ruff_select`, check the rules whose findings are suggestions
    /// rather than problems (again only without a Ruff configuration).
    pub suggestions: bool,
    /// Complete the name of a function as a call, parentheses included.
    pub complete_calls: bool,
}

/// A thread-safe cache of what other files in the project define, used for
/// completion, hover and go-to-definition across files.
///
/// It reads files from disk on demand and re-reads them when their
/// modification time changes; unsaved editor buffers are supplied through
/// [`ProjectIndex::set_overlay`].
#[derive(Debug, Default)]
pub struct ProjectIndex {
    inner: index::Inner,
}

impl ProjectIndex {
    pub fn new() -> Self {
        Self::default()
    }

    /// Set (or clear) the workspace root. Changing it drops everything cached.
    pub fn set_root(&self, root: Option<PathBuf>) {
        self.inner.set_root(root);
    }

    /// The interpreter chosen in the settings, whose environment is where
    /// packages are looked for; `None` finds the project's own.
    pub fn set_python(&self, interpreter: Option<PathBuf>) {
        self.inner.set_python(interpreter);
    }

    /// Read what the packages of the project at `root` offer, so that the
    /// first completion does not have to wait for it. Takes a moment: call
    /// it from a thread of its own.
    pub fn warm(&self, root: &Path) {
        python::auto_import::warm(root, &self.inner);
    }

    /// Supply the unsaved text of an open document, or `None` to go back to
    /// what is on disk.
    pub fn set_overlay(&self, path: &Path, text: Option<Arc<str>>) {
        self.inner.set_overlay(path, text);
    }

    /// A file changed on disk.
    pub fn invalidate(&self, path: &Path) {
        self.inner.invalidate(path);
    }
}

fn is_js(language: Language) -> bool {
    language.is_js_family()
}

/// Whether this crate analyses `language` at all.
pub fn supports(language: Language) -> bool {
    matches!(
        language,
        Language::Python | Language::Json | Language::Toml | Language::Yaml
    ) || is_js(language)
}

/// Syntax errors and lint findings.
pub fn diagnostics(source: &Source<'_>, options: &Options) -> Vec<Diagnostic> {
    match source.language {
        Language::Python => python::lint::diagnostics(source, options),
        Language::Json => data::json::diagnostics(source.path, source.text),
        Language::Toml => data::toml::diagnostics(source.text),
        Language::Yaml => data::yaml::diagnostics(source.text),
        language if is_js(language) => js::diagnostics(source),
        _ => Vec::new(),
    }
}

/// The diagnostics of a file that is looked at because it is part of the
/// project, not because it is open: none at all when the project's
/// configuration excludes it.
pub fn project_diagnostics(source: &Source<'_>, options: &Options) -> Vec<Diagnostic> {
    match source.language {
        Language::Python if python::lint::is_excluded(source, options) => Vec::new(),
        _ => diagnostics(source, options),
    }
}

/// Completions at `pos`.
pub fn completions(
    source: &Source<'_>,
    pos: Pos,
    index: &ProjectIndex,
    options: &Options,
) -> CompletionList {
    match source.language {
        Language::Python => python::complete::completions(source, pos, &index.inner, options),
        language if is_js(language) => js::completions(source, pos),
        _ => CompletionList::default(),
    }
}

/// Documentation for the name at `pos`.
pub fn hover(source: &Source<'_>, pos: Pos, index: &ProjectIndex) -> Option<Hover> {
    match source.language {
        Language::Python => python::navigate::hover(source, pos, &index.inner),
        language if is_js(language) => js::hover(source, pos),
        _ => None,
    }
}

/// The signature of the call around `pos`.
pub fn signature_help(
    source: &Source<'_>,
    pos: Pos,
    index: &ProjectIndex,
) -> Option<SignatureHelp> {
    match source.language {
        Language::Python => python::navigate::signature_help(source, pos, &index.inner),
        _ => None,
    }
}

/// Where the name at `pos` is defined.
pub fn definition(source: &Source<'_>, pos: Pos, index: &ProjectIndex) -> Vec<Location> {
    match source.language {
        Language::Python => python::navigate::definition(source, pos, &index.inner),
        language if is_js(language) => js::definition(source, pos),
        _ => Vec::new(),
    }
}

/// Every use of the name at `pos`.
pub fn references(source: &Source<'_>, pos: Pos, index: &ProjectIndex) -> Vec<Location> {
    match source.language {
        Language::Python => python::navigate::references(source, pos, &index.inner),
        _ => Vec::new(),
    }
}

/// Whether the name at `pos` can be renamed, and what it is called now.
pub fn prepare_rename(source: &Source<'_>, pos: Pos) -> Option<RenameTarget> {
    match source.language {
        Language::Python => python::navigate::prepare_rename(source, pos),
        _ => None,
    }
}

/// The edit that renames the name at `pos`.
pub fn rename(
    source: &Source<'_>,
    pos: Pos,
    new_name: &str,
    index: &ProjectIndex,
) -> Option<WorkspaceEdit> {
    match source.language {
        Language::Python => python::navigate::rename(source, pos, new_name, &index.inner),
        _ => None,
    }
}

/// The outline of the document.
pub fn document_symbols(source: &Source<'_>) -> Vec<DocSymbol> {
    match source.language {
        Language::Python => python::symbols::document_symbols(source),
        language if is_js(language) => js::document_symbols(source),
        _ => Vec::new(),
    }
}

/// The formatted document, or `None` when it is already formatted or the
/// language has no formatter here.
pub fn format(source: &Source<'_>) -> Result<Option<String>> {
    match source.language {
        Language::Python => python::format::format(source),
        Language::Json => data::json::format(source.path, source.text),
        Language::Toml => data::toml::format(source.text),
        language if is_js(language) => js_format::format(source),
        _ => Ok(None),
    }
}

/// Quick fixes for the findings in `range`.
pub fn code_actions(
    source: &Source<'_>,
    range: Range,
    options: &Options,
    index: &ProjectIndex,
) -> Vec<CodeAction> {
    match source.language {
        Language::Python => python::lint::code_actions(source, range, options, &index.inner),
        _ => Vec::new(),
    }
}

/// Entry points and tests in the document.
pub fn runnable_sites(source: &Source<'_>) -> Vec<RunnableSite> {
    match source.language {
        Language::Python => python::runnables::runnable_sites(source),
        language if is_js(language) => js::runnable_sites(source),
        _ => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn source<'a>(path: &'a str, text: &'a str) -> Source<'a> {
        Source {
            path: Path::new(path),
            text,
            language: Language::from_path(path),
            root: None,
        }
    }

    #[test]
    fn python_is_linted_outlined_and_formatted() {
        let text = "import os


def greet(name):
    return 'hi ' + nam


class Quark:
    def spin(self):
        return 0.5
";
        let src = source("/w/a.py", text);
        let found = diagnostics(
            &src,
            &Options {
                ruff_select: vec!["E".into(), "F".into()],
                ..Options::default()
            },
        );
        let codes: Vec<&str> = found
            .iter()
            .filter_map(|diagnostic| diagnostic.code.as_deref())
            .collect();
        assert!(codes.contains(&"F401"), "unused import: {codes:?}");
        assert!(codes.contains(&"F821"), "undefined name: {codes:?}");
        let symbols = document_symbols(&src);
        assert_eq!(
            symbols
                .iter()
                .map(|symbol| symbol.name.as_str())
                .collect::<Vec<_>>(),
            ["greet", "Quark"]
        );
        let formatted = format(&source(
            "/w/b.py",
            "x=1
def f( a ):
  return a
",
        ))
        .unwrap()
        .unwrap();
        assert_eq!(
            formatted,
            "x = 1


def f(a):
    return a
"
        );
        assert!(supports(Language::Python) && supports(Language::Tsx) && !supports(Language::Rust));
    }

    #[test]
    fn python_completion_and_navigation() {
        let text = "class Quark:
    def spin(self) -> float:
        \"\"\"Half a unit.\"\"\"
        return 0.5

q = Quark()
q.sp
";
        let src = source("/w/c.py", text);
        let index = ProjectIndex::new();
        let list = completions(&src, Pos::new(6, 4), &index, &Options::default());
        assert!(
            list.items.iter().any(|item| item.label == "spin"),
            "{:?}",
            list.items.iter().map(|i| &i.label).collect::<Vec<_>>()
        );
        let found = definition(&src, Pos::new(5, 5), &index);
        assert_eq!(
            found.first().map(|location| location.range.start.line),
            Some(0)
        );
        assert!(hover(&src, Pos::new(5, 5), &index).is_some());
    }

    #[test]
    fn data_files_are_checked() {
        assert!(
            !diagnostics(&source("/w/a.json", "{ \"a\": 1, }"), &Options::default()).is_empty()
        );
        assert!(diagnostics(&source("/w/a.json", "{ \"a\": 1 }"), &Options::default()).is_empty());
        assert!(!diagnostics(&source("/w/a.toml", "a = \n"), &Options::default()).is_empty());
        assert!(diagnostics(&source("/w/unknown.xyz", "???"), &Options::default()).is_empty());
    }
}
