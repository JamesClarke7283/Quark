// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! Python formatting with Ruff's formatter.

use quark_protocol::{Error, Result};
use ruff_formatter::printer::LineEnding;
use ruff_python_ast::PySourceType;
use ruff_python_formatter::{FormatModuleError, format_module_source};

use super::settings;
use crate::{Options, Source, util::Doc};

/// The formatted document, honouring `line-length` and `[format]` from the
/// project's Ruff configuration.
pub(crate) fn format(source: &Source<'_>) -> Result<Option<String>> {
    let resolved = settings::resolve(source.path, source.root, &Options::default());
    let source_type = PySourceType::from(source.path);
    let options = resolved
        .settings
        .formatter
        .to_format_options(source_type, source.text, Some(source.path))
        // Text in memory always uses `\n`; the editor restores the file's own
        // line ending when it saves.
        .with_line_ending(LineEnding::LineFeed);
    match format_module_source(source.text, options) {
        Ok(printed) => Ok(Some(printed.into_code())),
        Err(FormatModuleError::ParseError(error)) => {
            let doc = Doc::new(source.text);
            let line = doc.pos(error.location.start().to_usize()).line + 1;
            Err(Error::invalid(format!(
                "Cannot format: syntax error on line {line}: {}",
                error.error
            )))
        }
        Err(other) => Err(Error::other(format!(
            "Cannot format this Python document: {other}"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use quark_protocol::{ErrorKind, Language};
    use std::path::Path;

    fn run(path: &Path, text: &str, root: Option<&Path>) -> Result<Option<String>> {
        format(&Source {
            path,
            text,
            language: Language::Python,
            root,
        })
    }

    #[test]
    fn formats_like_ruff() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.py");
        let text = "import os\ndef f( a,b ):\n  x = {'k':1,\n   \"j\" :2}  # keep me\n  return [a\n     ,b , x]\nclass A : pass\n";
        let out = run(&path, text, Some(dir.path())).unwrap().unwrap();
        assert_eq!(
            out,
            "import os\n\n\ndef f(a, b):\n    x = {\"k\": 1, \"j\": 2}  # keep me\n    return [a, b, x]\n\n\nclass A:\n    pass\n"
        );
        // Formatting is idempotent.
        assert_eq!(run(&path, &out, Some(dir.path())).unwrap().unwrap(), out);
    }

    #[test]
    fn honours_project_configuration() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("pyproject.toml"),
            "[tool.ruff]\nline-length = 20\n\n[tool.ruff.format]\nquote-style = \"single\"\nindent-style = \"tab\"\n",
        )
        .unwrap();
        let path = dir.path().join("a.py");
        let out = run(
            &path,
            "def f():\n    return call(\"first\", \"second\")\n",
            Some(dir.path()),
        )
        .unwrap()
        .unwrap();
        assert_eq!(
            out,
            "def f():\n\treturn call(\n\t\t'first',\n\t\t'second',\n\t)\n"
        );
    }

    #[test]
    fn stubs_use_stub_style() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.pyi");
        let out = run(
            &path,
            "def f(x: int) -> str:\n    ...\nclass A:\n    ...\n",
            None,
        )
        .unwrap()
        .unwrap();
        assert_eq!(out, "def f(x: int) -> str: ...\n\nclass A: ...\n");
    }

    #[test]
    fn a_syntax_error_names_its_line() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.py");
        let err = run(&path, "x = 1\ndef f(:\n    pass\n", None).unwrap_err();
        assert_eq!(err.kind, ErrorKind::InvalidInput);
        assert!(err.message.contains("line 2"), "{}", err.message);
    }
}
