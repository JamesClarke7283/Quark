// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! The vocabulary of the highlighter: what a span of text can be.

/// What a span of text is. Plain identifiers, whitespace and anything
/// unclassified get no token.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum TokenKind {
    /// An ordinary comment.
    Comment,
    /// A documentation comment (`///`, `/** */`, JSDoc …).
    DocComment,
    /// Declarations, modifiers and operators spelled as words.
    Keyword,
    /// Keywords that steer control flow: `if`, `return`, `await` …
    ControlKeyword,
    /// Symbolic operators.
    Operator,
    /// Brackets, separators and other punctuation.
    Punctuation,
    /// String and character literals.
    String,
    /// Escape sequences and interpolation delimiters inside strings.
    StringEscape,
    /// Regular expression literals.
    Regex,
    /// Numeric literals.
    Number,
    /// `true`, `false`, `null` and friends, and `ALL_CAPS` identifiers.
    Constant,
    /// Primitive and built-in types, `UpperCamelCase` identifiers, type
    /// definitions.
    Type,
    /// Function and method names, at definitions and at call sites.
    Function,
    /// Rust `name!`, C preprocessor directives.
    Macro,
    /// Rust `#[…]`, Python and TypeScript decorators, Java-style annotations.
    Attribute,
    /// Member access after `.`, object/JSON/TOML/YAML keys, CSS properties.
    Property,
    /// Path segments before `::`, module names in imports.
    Namespace,
    /// `self`, `this`, `super`, `cls`, shell `$VAR`, CSS `--custom-property`.
    Variable,
    /// Rust lifetimes.
    Lifetime,
    /// Loop and jump labels, YAML anchors, heredoc delimiters.
    Label,
    /// Element names in HTML, XML and JSX.
    Tag,
    /// Attribute names in HTML, XML and JSX; CSS class, id and pseudo
    /// selectors.
    AttributeName,
    /// Markdown headings; TOML tables and INI sections.
    Heading,
    /// Markdown emphasis.
    Emphasis,
    /// Markdown strong emphasis.
    Strong,
    /// Markdown links, images and autolinks.
    Link,
    /// Markdown code spans.
    InlineCode,
    /// Markdown block quotes.
    Quote,
    /// Markdown list markers and task boxes.
    ListMarker,
    /// Added lines in a diff.
    Inserted,
    /// Removed lines in a diff.
    Deleted,
    /// Shebangs, doctypes, diff hunk headers, Markdown fence lines,
    /// front-matter delimiters.
    Meta,
    /// Text that cannot be valid where it stands.
    Invalid,
}

impl TokenKind {
    /// Every kind, in declaration order (the order of the discriminants).
    pub const ALL: &'static [TokenKind] = &[
        TokenKind::Comment,
        TokenKind::DocComment,
        TokenKind::Keyword,
        TokenKind::ControlKeyword,
        TokenKind::Operator,
        TokenKind::Punctuation,
        TokenKind::String,
        TokenKind::StringEscape,
        TokenKind::Regex,
        TokenKind::Number,
        TokenKind::Constant,
        TokenKind::Type,
        TokenKind::Function,
        TokenKind::Macro,
        TokenKind::Attribute,
        TokenKind::Property,
        TokenKind::Namespace,
        TokenKind::Variable,
        TokenKind::Lifetime,
        TokenKind::Label,
        TokenKind::Tag,
        TokenKind::AttributeName,
        TokenKind::Heading,
        TokenKind::Emphasis,
        TokenKind::Strong,
        TokenKind::Link,
        TokenKind::InlineCode,
        TokenKind::Quote,
        TokenKind::ListMarker,
        TokenKind::Inserted,
        TokenKind::Deleted,
        TokenKind::Meta,
        TokenKind::Invalid,
    ];

    /// CSS class used by the UI: `tok-comment`, `tok-doc-comment`,
    /// `tok-control-keyword` …
    pub const fn css_class(self) -> &'static str {
        match self {
            TokenKind::Comment => "tok-comment",
            TokenKind::DocComment => "tok-doc-comment",
            TokenKind::Keyword => "tok-keyword",
            TokenKind::ControlKeyword => "tok-control-keyword",
            TokenKind::Operator => "tok-operator",
            TokenKind::Punctuation => "tok-punctuation",
            TokenKind::String => "tok-string",
            TokenKind::StringEscape => "tok-string-escape",
            TokenKind::Regex => "tok-regex",
            TokenKind::Number => "tok-number",
            TokenKind::Constant => "tok-constant",
            TokenKind::Type => "tok-type",
            TokenKind::Function => "tok-function",
            TokenKind::Macro => "tok-macro",
            TokenKind::Attribute => "tok-attribute",
            TokenKind::Property => "tok-property",
            TokenKind::Namespace => "tok-namespace",
            TokenKind::Variable => "tok-variable",
            TokenKind::Lifetime => "tok-lifetime",
            TokenKind::Label => "tok-label",
            TokenKind::Tag => "tok-tag",
            TokenKind::AttributeName => "tok-attribute-name",
            TokenKind::Heading => "tok-heading",
            TokenKind::Emphasis => "tok-emphasis",
            TokenKind::Strong => "tok-strong",
            TokenKind::Link => "tok-link",
            TokenKind::InlineCode => "tok-inline-code",
            TokenKind::Quote => "tok-quote",
            TokenKind::ListMarker => "tok-list-marker",
            TokenKind::Inserted => "tok-inserted",
            TokenKind::Deleted => "tok-deleted",
            TokenKind::Meta => "tok-meta",
            TokenKind::Invalid => "tok-invalid",
        }
    }
}

/// A classified span of one line. `start..end` are UTF-8 byte offsets into the
/// line, always on char boundaries, with `start < end`. The tokens of a line
/// are sorted and never overlap.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Token {
    /// Byte offset of the first byte of the span.
    pub start: u32,
    /// Byte offset one past the last byte of the span.
    pub end: u32,
    /// What the span is.
    pub kind: TokenKind,
}

impl Token {
    /// The span as a `usize` range, ready to slice the line with.
    pub fn range(&self) -> std::ops::Range<usize> {
        self.start as usize..self.end as usize
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_lists_every_kind_once_in_discriminant_order() {
        for (i, kind) in TokenKind::ALL.iter().enumerate() {
            assert_eq!(*kind as usize, i, "{kind:?} is out of place in ALL");
        }
        assert_eq!(*TokenKind::ALL.last().unwrap(), TokenKind::Invalid);
    }

    #[test]
    fn css_classes_are_unique_kebab_case_with_the_tok_prefix() {
        let mut seen = std::collections::HashSet::new();
        for kind in TokenKind::ALL {
            let class = kind.css_class();
            assert!(class.starts_with("tok-"), "{class}");
            assert!(
                class.bytes().all(|b| b.is_ascii_lowercase() || b == b'-'),
                "{class} is not kebab-case"
            );
            assert!(seen.insert(class), "{class} is used twice");
        }
        assert_eq!(TokenKind::DocComment.css_class(), "tok-doc-comment");
        assert_eq!(TokenKind::ControlKeyword.css_class(), "tok-control-keyword");
        assert_eq!(TokenKind::AttributeName.css_class(), "tok-attribute-name");
    }
}
