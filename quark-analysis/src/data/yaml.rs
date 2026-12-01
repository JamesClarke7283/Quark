// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! YAML: syntax diagnostics (saphyr-parser, YAML 1.2).

use quark_protocol::{Severity, lang::Diagnostic};
use saphyr_parser::Parser;

use crate::util::Doc;

/// The `source` of YAML diagnostics.
const SOURCE: &str = "yaml";

/// The syntax error of a YAML document, if it has one: the parser stops at
/// the first, which is the one to mend before any other can be judged.
pub(crate) fn diagnostics(text: &str) -> Vec<Diagnostic> {
    let Some(error) = Parser::new_from_str(text).find_map(Result::err) else {
        return Vec::new();
    };
    // The parser counts characters; positions are made from bytes.
    let offset = text
        .char_indices()
        .nth(error.marker().index())
        .map_or(text.len(), |(at, _)| at);
    vec![Diagnostic {
        range: Doc::new(text).visible_range(offset, offset),
        severity: Severity::Error,
        message: sentence(error.info()),
        source: SOURCE.to_string(),
        code: None,
        code_href: None,
        tags: Vec::new(),
        related: Vec::new(),
    }]
}

/// A parser message as a sentence: capitalised and with a full stop.
fn sentence(message: &str) -> String {
    let flat = message.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut chars = flat.chars();
    match chars.next() {
        Some(first) => {
            let mut sentence = first.to_uppercase().collect::<String>() + chars.as_str();
            if !sentence.ends_with(['.', '!', '?']) {
                sentence.push('.');
            }
            sentence
        }
        None => "Invalid YAML.".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn valid_yaml_has_no_diagnostics() {
        let text = "%YAML 1.2\n---\nname: quark # the editor\nitems:\n  - &first one\n  - *first\nflow: {a: 1, b: [x, \"y\"]}\nscript: |\n  echo hi\n...\n---\nsecond: document\n";
        assert_eq!(diagnostics(text), Vec::new());
        assert_eq!(diagnostics(""), Vec::new());
        assert_eq!(diagnostics("# only a comment\n"), Vec::new());
    }

    #[test]
    fn the_first_mistake_is_reported_where_it_is() {
        // A flow sequence that is never closed.
        let found = diagnostics("ok: 1\nlist: [1, 2\nlater: 3\n");
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].severity, Severity::Error);
        assert_eq!(found[0].source, "yaml");
        assert!(found[0].range.start.line >= 1, "{:?}", found[0]);
        assert!(!found[0].range.is_empty());
        assert!(found[0].message.ends_with('.'), "{}", found[0].message);
        assert!(
            found[0]
                .message
                .chars()
                .next()
                .is_some_and(char::is_uppercase),
            "{}",
            found[0].message
        );

        // Indentation that fits nothing.
        let found = diagnostics("a:\n  b: 1\n c: 2\n");
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].range.start.line, 2, "{:?}", found[0]);

        // A tab where indentation is expected, behind text in another script.
        let found = diagnostics("größe: zwölf\nliste:\n\t- eins\n");
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].range.start.line, 2, "{:?}", found[0]);
    }
}
