// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! Per-language editing configuration: comment markers, brackets, pairs that
//! close automatically and the rules behind automatic indentation.
//!
//! The editing model (`quark-editor`) is language-agnostic and takes one of
//! these to behave appropriately for the file at hand.

use quark_protocol::Language;

/// How an editor should treat a language's surface syntax.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LanguageConfig {
    /// Marker that comments out the rest of a line, e.g. `//`.
    pub line_comment: Option<&'static str>,
    /// Opening and closing markers of a block comment, e.g. `/*` and `*/`.
    pub block_comment: Option<(&'static str, &'static str)>,
    /// Bracket pairs, for matching and for jump-to-bracket.
    pub brackets: &'static [(char, char)],
    /// Typing the first character inserts the second (brackets and quotes).
    pub auto_pairs: &'static [(char, char)],
    /// A line whose code ends with one of these indents the next line.
    pub indent_after: &'static [&'static str],
    /// A line whose first word is one of these ends its block: the next line
    /// is dedented (Python's `return`, `pass`, `break` …).
    pub block_end_keywords: &'static [&'static str],
}

const BRACKETS: &[(char, char)] = &[('(', ')'), ('[', ']'), ('{', '}')];
const PAIRS_DOUBLE: &[(char, char)] = &[('(', ')'), ('[', ']'), ('{', '}'), ('"', '"')];
const PAIRS_BOTH: &[(char, char)] = &[('(', ')'), ('[', ']'), ('{', '}'), ('"', '"'), ('\'', '\'')];
const PAIRS_JS: &[(char, char)] = &[
    ('(', ')'),
    ('[', ']'),
    ('{', '}'),
    ('"', '"'),
    ('\'', '\''),
    ('`', '`'),
];
const OPENERS: &[&str] = &["{", "(", "["];

const C_LIKE: LanguageConfig = LanguageConfig {
    line_comment: Some("//"),
    block_comment: Some(("/*", "*/")),
    brackets: BRACKETS,
    auto_pairs: PAIRS_BOTH,
    indent_after: OPENERS,
    block_end_keywords: &[],
};

const RUST: LanguageConfig = LanguageConfig {
    // No automatic `'…'`: a lone apostrophe is a lifetime far more often than
    // the start of a character literal.
    auto_pairs: PAIRS_DOUBLE,
    ..C_LIKE
};

const JAVASCRIPT: LanguageConfig = LanguageConfig {
    auto_pairs: PAIRS_JS,
    ..C_LIKE
};

const PYTHON: LanguageConfig = LanguageConfig {
    line_comment: Some("#"),
    block_comment: None,
    brackets: BRACKETS,
    auto_pairs: PAIRS_BOTH,
    indent_after: &[":", "{", "(", "["],
    block_end_keywords: &["return", "pass", "break", "continue", "raise"],
};

const HASH: LanguageConfig = LanguageConfig {
    line_comment: Some("#"),
    block_comment: None,
    brackets: BRACKETS,
    auto_pairs: PAIRS_BOTH,
    indent_after: OPENERS,
    block_end_keywords: &[],
};

const YAML: LanguageConfig = LanguageConfig {
    indent_after: &[":", "{", "["],
    ..HASH
};

const SHELL: LanguageConfig = LanguageConfig {
    auto_pairs: PAIRS_JS,
    indent_after: &["{", "(", "then", "do", "else"],
    ..HASH
};

const MARKUP: LanguageConfig = LanguageConfig {
    line_comment: None,
    block_comment: Some(("<!--", "-->")),
    brackets: BRACKETS,
    auto_pairs: PAIRS_BOTH,
    indent_after: &[],
    block_end_keywords: &[],
};

const MARKDOWN: LanguageConfig = LanguageConfig {
    auto_pairs: &[('(', ')'), ('[', ']'), ('{', '}'), ('"', '"'), ('`', '`')],
    ..MARKUP
};

const CSS: LanguageConfig = LanguageConfig {
    line_comment: None,
    block_comment: Some(("/*", "*/")),
    brackets: BRACKETS,
    auto_pairs: PAIRS_BOTH,
    indent_after: OPENERS,
    block_end_keywords: &[],
};

const SQL: LanguageConfig = LanguageConfig {
    line_comment: Some("--"),
    block_comment: Some(("/*", "*/")),
    brackets: BRACKETS,
    auto_pairs: PAIRS_BOTH,
    indent_after: &["("],
    block_end_keywords: &[],
};

const PLAIN: LanguageConfig = LanguageConfig {
    line_comment: None,
    block_comment: None,
    brackets: BRACKETS,
    auto_pairs: PAIRS_DOUBLE,
    indent_after: &[],
    block_end_keywords: &[],
};

/// The editing configuration for `language`.
pub fn config(language: Language) -> &'static LanguageConfig {
    match language {
        Language::Rust => &RUST,
        Language::Python => &PYTHON,
        Language::JavaScript | Language::TypeScript | Language::Jsx | Language::Tsx => &JAVASCRIPT,
        // JSON proper has no comments, but its many dialects (tsconfig,
        // settings files) do, and toggling one is always deliberate.
        Language::Json | Language::C | Language::Cpp | Language::Go => &C_LIKE,
        Language::Toml | Language::Dockerfile | Language::Makefile | Language::Ini => &HASH,
        Language::Yaml => &YAML,
        Language::Shell => &SHELL,
        Language::Html | Language::Xml => &MARKUP,
        Language::Markdown => &MARKDOWN,
        Language::Css => &CSS,
        Language::Sql => &SQL,
        Language::Diff | Language::PlainText => &PLAIN,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn first_class_languages_have_the_expected_comment_markers() {
        assert_eq!(config(Language::Rust).line_comment, Some("//"));
        assert_eq!(config(Language::Python).line_comment, Some("#"));
        assert_eq!(config(Language::Python).block_comment, None);
        assert_eq!(config(Language::Tsx).block_comment, Some(("/*", "*/")));
        assert_eq!(config(Language::Html).block_comment, Some(("<!--", "-->")));
        assert_eq!(config(Language::PlainText).line_comment, None);
    }

    #[test]
    fn rust_does_not_auto_close_apostrophes_but_javascript_closes_backticks() {
        assert!(!config(Language::Rust).auto_pairs.contains(&('\'', '\'')));
        assert!(
            config(Language::JavaScript)
                .auto_pairs
                .contains(&('`', '`'))
        );
        assert!(config(Language::Python).indent_after.contains(&":"));
        assert!(
            config(Language::Python)
                .block_end_keywords
                .contains(&"return")
        );
    }
}
