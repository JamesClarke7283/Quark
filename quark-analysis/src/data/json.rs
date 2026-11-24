// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! JSON and JSON-with-comments: syntax diagnostics and formatting.

use std::path::Path;

use biome_formatter::{IndentStyle, IndentWidth};
use biome_json_formatter::{context::JsonFormatOptions, format_node};
use biome_json_parser::{JsonParserOptions, parse_json};
use quark_protocol::{Error, Result, Severity, lang::Diagnostic};

use crate::util::Doc;

/// The `source` of JSON diagnostics.
const SOURCE: &str = "json";

/// Whether `path` names a file in which tools accept comments and trailing
/// commas (`tsconfig.json`, VS Code settings, `.jsonc` …).
pub(crate) fn allows_comments(path: &Path) -> bool {
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    let extension = name.rsplit_once('.').map(|(_, e)| e).unwrap_or("");
    if matches!(extension, "jsonc" | "json5" | "code-workspace") {
        return true;
    }
    if matches!(
        name.as_str(),
        ".babelrc"
            | ".eslintrc"
            | ".eslintrc.json"
            | ".swcrc"
            | ".jshintrc"
            | ".hintrc"
            | ".oxlintrc.json"
            | "bun.lock"
            | "deno.json"
            | "devcontainer.json"
            | ".devcontainer.json"
            | "turbo.json"
            | "nx.json"
            | "api-extractor.json"
            | "typedoc.json"
            | "biome.json"
            | "rush.json"
            | "language-configuration.json"
            | "jsconfig.json"
            | "tsconfig.json"
    ) {
        return true;
    }
    // `tsconfig.build.json`, `jsconfig.app.json` …
    if (name.starts_with("tsconfig.") || name.starts_with("jsconfig.")) && extension == "json" {
        return true;
    }
    // Editor configuration: `.vscode/settings.json`, `.zed/tasks.json` …
    let parent = path
        .parent()
        .and_then(Path::file_name)
        .map(|n| n.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    matches!(
        parent.as_str(),
        ".vscode" | ".zed" | ".devcontainer" | ".quark"
    )
}

fn parser_options(path: &Path) -> JsonParserOptions {
    if allows_comments(path) {
        JsonParserOptions::default()
            .with_allow_comments()
            .with_allow_trailing_commas()
    } else {
        JsonParserOptions::default()
    }
}

/// Syntax errors of a JSON document.
pub(crate) fn diagnostics(path: &Path, text: &str) -> Vec<Diagnostic> {
    if text.trim().is_empty() {
        // An empty buffer is a document someone has not started yet.
        return Vec::new();
    }
    let doc = Doc::new(text);
    let parsed = parse_json(text, parser_options(path));
    parsed
        .diagnostics()
        .iter()
        .map(|diagnostic| {
            let (start, end) = match diagnostic.span() {
                Some(span) => (usize::from(span.start()), usize::from(span.end())),
                None => (0, 0),
            };
            Diagnostic {
                range: doc.visible_range(start, end),
                severity: Severity::Error,
                message: sentence(&diagnostic.message.to_string()),
                source: SOURCE.to_string(),
                code: None,
                code_href: None,
                tags: Vec::new(),
                related: Vec::new(),
            }
        })
        .collect()
}

/// The formatted document, or an error naming the first syntax error.
pub(crate) fn format(path: &Path, text: &str) -> Result<Option<String>> {
    if text.trim().is_empty() {
        return Ok(Some(String::new()));
    }
    let parsed = parse_json(text, parser_options(path));
    if let Some(first) = parsed.diagnostics().first() {
        let doc = Doc::new(text);
        let offset = first.span().map(|s| usize::from(s.start())).unwrap_or(0);
        let line = doc.pos(offset).line + 1;
        return Err(Error::invalid(format!(
            "Cannot format: syntax error on line {line}: {}",
            sentence(&first.message.to_string())
        )));
    }
    let options = JsonFormatOptions::new()
        .with_indent_style(IndentStyle::Space)
        .with_indent_width(IndentWidth::default());
    let formatted = format_node(options, &parsed.syntax())
        .map_err(|e| Error::other(format!("Cannot format this JSON document: {e}")))?;
    let printed = formatted
        .print()
        .map_err(|e| Error::other(format!("Cannot format this JSON document: {e}")))?;
    Ok(Some(printed.into_code()))
}

/// Parser messages as one line ending without trailing whitespace.
fn sentence(message: &str) -> String {
    message.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use quark_protocol::{ErrorKind, Range};

    #[test]
    fn valid_json_has_no_diagnostics() {
        let text = "{\n  \"name\": \"quark\",\n  \"list\": [1, 2.5e3, true, null]\n}\n";
        assert!(diagnostics(Path::new("/p/package.json"), text).is_empty());
        assert!(diagnostics(Path::new("/p/empty.json"), "  \n").is_empty());
    }

    #[test]
    fn syntax_errors_have_precise_ranges() {
        let text = "{\n  \"a\": 1,\n  \"b\": oops\n}\n";
        let found = diagnostics(Path::new("/p/data.json"), text);
        assert!(!found.is_empty());
        let first = &found[0];
        assert_eq!(first.severity, Severity::Error);
        assert_eq!(first.source, "json");
        assert_eq!(first.range, Range::on_line(2, 7, 11), "{first:?}");
        assert!(!first.message.is_empty());
    }

    #[test]
    fn comments_are_errors_only_in_strict_json() {
        let text = "{\n  // why\n  \"strict\": true,\n}\n";
        let strict = diagnostics(Path::new("/p/data.json"), text);
        assert!(!strict.is_empty());
        assert_eq!(strict[0].range.start.line, 1);
        for name in [
            "/p/tsconfig.json",
            "/p/tsconfig.app.json",
            "/p/settings.jsonc",
            "/p/.vscode/launch.json",
            "/p/bun.lock",
        ] {
            assert!(diagnostics(Path::new(name), text).is_empty(), "{name}");
        }
    }

    #[test]
    fn formatting_keeps_comments_and_uses_two_spaces() {
        let text = "{\"a\":1, // one\n\"b\":[1,2,3],\"c\":{\"d\":null}}";
        let out = format(Path::new("/p/tsconfig.json"), text)
            .expect("formats")
            .expect("supported");
        assert_eq!(
            out,
            "{\n  \"a\": 1, // one\n  \"b\": [1, 2, 3],\n  \"c\": { \"d\": null }\n}\n"
        );
        // Formatting is idempotent.
        assert_eq!(
            format(Path::new("/p/tsconfig.json"), &out)
                .unwrap()
                .unwrap(),
            out
        );
    }

    #[test]
    fn formatting_broken_json_names_the_line() {
        let err = format(Path::new("/p/x.json"), "{\n  \"a\": \n}\n").unwrap_err();
        assert_eq!(err.kind, ErrorKind::InvalidInput);
        assert!(err.message.contains("line 3"), "{}", err.message);
    }
}
