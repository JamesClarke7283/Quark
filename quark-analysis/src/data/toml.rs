// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! TOML: syntax diagnostics (the `toml` crate, TOML 1.1) and formatting
//! (taplo).

use quark_protocol::{Error, Result, Severity, lang::Diagnostic};
use toml::de::DeTable;

use crate::util::Doc;

/// The `source` of TOML diagnostics.
const SOURCE: &str = "toml";

/// Syntax errors of a TOML document, including duplicate keys and tables.
pub(crate) fn diagnostics(text: &str) -> Vec<Diagnostic> {
    let doc = Doc::new(text);
    let (_, errors) = DeTable::parse_recoverable(text);
    let mut out: Vec<Diagnostic> = Vec::with_capacity(errors.len());
    for error in &errors {
        let span = error.span().unwrap_or(0..0);
        let diagnostic = Diagnostic {
            range: doc.visible_range(span.start, span.end),
            severity: Severity::Error,
            message: sentence(error.message()),
            source: SOURCE.to_string(),
            code: None,
            code_href: None,
            tags: Vec::new(),
            related: Vec::new(),
        };
        // The recovering parser can report one mistake several times.
        if !out
            .iter()
            .any(|d| d.range == diagnostic.range && d.message == diagnostic.message)
        {
            out.push(diagnostic);
        }
    }
    out
}

/// The formatted document; `Ok(None)` when taplo cannot read a document that
/// is nevertheless valid (TOML 1.1 syntax it does not know yet).
pub(crate) fn format(text: &str) -> Result<Option<String>> {
    let (_, errors) = DeTable::parse_recoverable(text);
    if let Some(first) = errors.first() {
        let doc = Doc::new(text);
        let offset = first.span().map(|s| s.start).unwrap_or(0);
        let line = doc.pos(offset).line + 1;
        return Err(Error::invalid(format!(
            "Cannot format: syntax error on line {line}: {}",
            sentence(first.message())
        )));
    }
    let parsed = taplo::parser::parse(text);
    if !parsed.errors.is_empty() {
        return Ok(None);
    }
    let options = taplo::formatter::Options::default();
    Ok(Some(taplo::formatter::format_syntax(
        parsed.into_syntax(),
        options,
    )))
}

/// Parser messages as one line: the `toml` crate ends some with a newline
/// and lists expectations on separate lines.
fn sentence(message: &str) -> String {
    let flat = message.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut chars = flat.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
        None => "Invalid TOML".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use quark_protocol::{ErrorKind, Range};

    #[test]
    fn valid_toml_has_no_diagnostics() {
        let text = "[package]\nname = \"quark\"\nversion = \"0.1.0\"\n\n[dependencies]\nserde = { version = \"1\", features = [\"derive\"] }\n\n[[bin]]\nname = \"a\"\n";
        assert_eq!(diagnostics(text), Vec::new());
        assert_eq!(diagnostics(""), Vec::new());
    }

    #[test]
    fn syntax_errors_have_precise_ranges() {
        let text = "[package]\nname = \nversion = \"1\"\n";
        let found = diagnostics(text);
        assert!(!found.is_empty());
        assert_eq!(found[0].severity, Severity::Error);
        assert_eq!(found[0].source, "toml");
        assert_eq!(found[0].range.start.line, 1, "{:?}", found[0]);
        assert!(!found[0].range.is_empty());
    }

    #[test]
    fn duplicate_keys_are_reported_on_the_second_key() {
        let text = "a = 1\nb = 2\na = 3\n";
        let found = diagnostics(text);
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].range, Range::on_line(2, 0, 1));
        assert!(found[0].message.to_lowercase().contains("duplicate"));
    }

    #[test]
    fn formatting_normalises_spacing() {
        let text = "[a]\nx=1\ny    =   \"two\"\nlist=[1,2,\n3]\n\n\n\n\n[b]\nz = true";
        let out = format(text).expect("formats").expect("supported");
        assert_eq!(
            out,
            "[a]\nx = 1\ny = \"two\"\nlist = [1, 2, 3]\n\n\n[b]\nz = true\n"
        );
        assert_eq!(format(&out).unwrap().unwrap(), out);
    }

    #[test]
    fn formatting_keeps_comments() {
        let text = "# top\n[a] # table\nx = 1 # one\n";
        let out = format(text).unwrap().unwrap();
        assert!(out.contains("# top"));
        assert!(out.contains("# table"));
        assert!(out.contains("# one"));
    }

    #[test]
    fn formatting_broken_toml_names_the_line() {
        let err = format("a = 1\nb = [1,\n").unwrap_err();
        assert_eq!(err.kind, ErrorKind::InvalidInput);
        assert!(err.message.contains("line "), "{}", err.message);
    }
}
