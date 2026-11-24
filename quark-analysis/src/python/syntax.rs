// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! What the cursor is inside of, read from the token stream.
//!
//! Tokens survive syntax errors far better than the tree does, so the
//! questions completion and signature help ask while code is half typed —
//! "am I in a comment?", "which call's parentheses is this?", "is this an
//! import statement?" — are answered here from tokens alone.

use ruff_python_ast::token::{Token, TokenKind};
use ruff_text_size::{Ranged, TextSize};

use crate::util::primary_before;

/// The kind of source text a position is in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Region {
    Code,
    Comment,
    String,
}

/// Whether `offset` is in code, in a comment or inside a string literal.
pub(crate) fn region_at(tokens: &[Token], text: &str, offset: TextSize) -> Region {
    // Literal text of f-strings is tracked with a stack: replacement fields
    // (`{…}`) are code again.
    #[derive(PartialEq)]
    enum Frame {
        Literal,
        Field,
    }
    let mut stack: Vec<Frame> = Vec::new();
    for token in tokens {
        if token.start() >= offset {
            break;
        }
        let inside = offset < token.end();
        let touches_end = offset == token.end();
        match token.kind() {
            TokenKind::Comment if inside || touches_end => return Region::Comment,
            TokenKind::String if inside => return Region::String,
            // An unterminated string: the lexer gives up on it, and the
            // cursor at its end is still inside it.
            TokenKind::String | TokenKind::Unknown if touches_end || inside => {
                let source = text
                    .get(token.start().to_usize()..token.end().to_usize())
                    .unwrap_or("");
                let body = source.trim_start_matches(|c: char| c.is_ascii_alphabetic());
                let quote = body.chars().next();
                let opened = matches!(quote, Some('"' | '\''));
                let closed = opened
                    && body.len() >= 2
                    && body.ends_with(quote.unwrap_or('"'))
                    && !body.ends_with("\\\"")
                    && !body.ends_with("\\'");
                if opened && (!closed || inside) {
                    return Region::String;
                }
            }
            TokenKind::FStringStart | TokenKind::TStringStart => {
                if inside {
                    return Region::String;
                }
                stack.push(Frame::Literal);
            }
            TokenKind::FStringEnd | TokenKind::TStringEnd => {
                if inside {
                    return Region::String;
                }
                while let Some(frame) = stack.pop() {
                    if frame == Frame::Literal {
                        break;
                    }
                }
            }
            TokenKind::FStringMiddle | TokenKind::TStringMiddle => {
                if (inside || touches_end) && stack.last() == Some(&Frame::Literal) {
                    return Region::String;
                }
            }
            TokenKind::Lbrace if stack.last() == Some(&Frame::Literal) => {
                stack.push(Frame::Field);
            }
            TokenKind::Rbrace if stack.last() == Some(&Frame::Field) => {
                stack.pop();
            }
            _ => {}
        }
    }
    if stack.last() == Some(&Frame::Literal) {
        Region::String
    } else {
        Region::Code
    }
}

/// The tokens that end at or before `offset`. Zero-width tokens at the very
/// end (the newline and dedents the lexer synthesises at the end of input)
/// are left out: they do not mean the line has ended for the person typing.
fn before_cursor(tokens: &[Token], offset: TextSize) -> &[Token] {
    let mut end = tokens.partition_point(|t| t.end() <= offset);
    while end > 0 && tokens[end - 1].range().is_empty() {
        end -= 1;
    }
    &tokens[..end]
}

/// Like [`before_cursor`], without the word the cursor is at the end of.
fn tokens_before(tokens: &[Token], offset: TextSize) -> &[Token] {
    let before = before_cursor(tokens, offset);
    match before.last() {
        Some(last)
            if last.end() == offset
                && (last.kind() == TokenKind::Identifier || last.kind().is_keyword()) =>
        {
            &before[..before.len() - 1]
        }
        _ => before,
    }
}

fn is_trivia(kind: TokenKind) -> bool {
    matches!(kind, TokenKind::Comment | TokenKind::NonLogicalNewline)
}

/// The call whose argument list contains the cursor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CallSite {
    /// The source range of the callee expression.
    pub callee: std::ops::Range<usize>,
    /// The offset of the opening parenthesis.
    pub open: usize,
    /// How many arguments precede the one the cursor is in.
    pub index: usize,
    /// The name of the keyword argument the cursor is in (`name=…`).
    pub keyword: Option<String>,
    /// Keyword arguments already written in this call.
    pub used: Vec<String>,
    /// Whether a keyword or `**` argument precedes the cursor, after which
    /// positional arguments cannot follow.
    pub keywords_only: bool,
}

/// Find the innermost call whose parentheses enclose `offset`.
pub(crate) fn call_site(tokens: &[Token], text: &str, offset: TextSize) -> Option<CallSite> {
    let before = before_cursor(tokens, offset);
    // Walk outwards over enclosing brackets until one is a call.
    let mut depth = 0usize;
    let mut index = before.len();
    let open = loop {
        index = index.checked_sub(1)?;
        let token = &before[index];
        match token.kind() {
            TokenKind::Rpar | TokenKind::Rsqb | TokenKind::Rbrace => depth += 1,
            TokenKind::Lpar | TokenKind::Lsqb | TokenKind::Lbrace => {
                if depth > 0 {
                    depth -= 1;
                    continue;
                }
                if token.kind() != TokenKind::Lpar {
                    continue;
                }
                let previous = before[..index]
                    .iter()
                    .rev()
                    .find(|t| !is_trivia(t.kind()))?;
                let adjacent = previous.end() == token.start();
                let callable = matches!(
                    previous.kind(),
                    TokenKind::Identifier | TokenKind::Rpar | TokenKind::Rsqb
                ) || previous.kind().is_soft_keyword();
                if !(adjacent && callable) {
                    // A grouping parenthesis; keep looking outwards.
                    continue;
                }
                // `def f(` and `class C(` declare rather than call.
                let declared = before[..index]
                    .iter()
                    .rev()
                    .filter(|t| !is_trivia(t.kind()))
                    .nth(1)
                    .is_some_and(|t| matches!(t.kind(), TokenKind::Def | TokenKind::Class));
                if declared && previous.kind() == TokenKind::Identifier {
                    return None;
                }
                break index;
            }
            // The statement began without an open call.
            TokenKind::Newline | TokenKind::Indent | TokenKind::Dedent if depth == 0 => {
                return None;
            }
            _ => {}
        }
    };
    let open_token = &before[open];
    let callee = primary_before(text, open_token.start().to_usize(), false)?;

    // Split what follows the parenthesis into arguments.
    let mut depth = 0usize;
    let mut count = 0usize;
    let mut used = Vec::new();
    let mut current: Option<String> = None;
    let mut keywords_only = false;
    let mut at_start = true;
    let arguments: Vec<&Token> = before[open + 1..]
        .iter()
        .filter(|t| !is_trivia(t.kind()))
        .collect();
    for (i, token) in arguments.iter().enumerate() {
        match token.kind() {
            TokenKind::Lpar | TokenKind::Lsqb | TokenKind::Lbrace => depth += 1,
            TokenKind::Rpar | TokenKind::Rsqb | TokenKind::Rbrace => {
                depth = depth.saturating_sub(1);
            }
            TokenKind::Comma if depth == 0 => {
                count += 1;
                current = None;
                at_start = true;
                continue;
            }
            TokenKind::Identifier if depth == 0 && at_start => {
                if arguments
                    .get(i + 1)
                    .is_some_and(|next| next.kind() == TokenKind::Equal)
                {
                    let name = text
                        .get(token.start().to_usize()..token.end().to_usize())
                        .unwrap_or("")
                        .to_string();
                    used.push(name.clone());
                    current = Some(name);
                    keywords_only = true;
                }
            }
            TokenKind::DoubleStar if depth == 0 && at_start => keywords_only = true,
            _ => {}
        }
        at_start = false;
    }
    Some(CallSite {
        callee,
        open: open_token.start().to_usize(),
        index: count,
        keyword: current,
        used,
        keywords_only,
    })
}

/// The part of an import statement the cursor is in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ImportContext {
    /// A module path: `import a.b.<cursor>` or `from ..a.<cursor>`. `parent`
    /// is the dotted path already written before the last dot.
    Module { level: u32, parent: String },
    /// The names after `from module import`.
    Names {
        level: u32,
        module: String,
        /// Names already listed in the statement.
        listed: Vec<String>,
    },
    /// After `from module `, where only the `import` keyword fits.
    ImportKeyword,
    /// Somewhere in an import statement where nothing can be completed
    /// except `as` (after a complete module or name).
    Alias,
}

/// Classify the cursor position when it is inside an import statement.
pub(crate) fn import_context(
    tokens: &[Token],
    text: &str,
    offset: TextSize,
) -> Option<ImportContext> {
    let before = tokens_before(tokens, offset);
    // The tokens of the logical line so far.
    let start = before
        .iter()
        .rposition(|t| {
            matches!(
                t.kind(),
                TokenKind::Newline | TokenKind::Indent | TokenKind::Dedent | TokenKind::Semi
            )
        })
        .map_or(0, |i| i + 1);
    let mut line: Vec<&Token> = before[start..]
        .iter()
        .filter(|t| !is_trivia(t.kind()))
        .collect();
    if line.first().is_some_and(|t| t.kind() == TokenKind::Lazy) {
        line.remove(0);
    }
    let source = |token: &Token| -> &str {
        text.get(token.start().to_usize()..token.end().to_usize())
            .unwrap_or("")
    };
    let first = line.first()?;
    match first.kind() {
        TokenKind::Import => {
            // The clause after the last comma.
            let clause_start = line
                .iter()
                .rposition(|t| t.kind() == TokenKind::Comma)
                .map_or(1, |i| i + 1);
            let clause = &line[clause_start..];
            if clause.iter().any(|t| t.kind() == TokenKind::As) {
                return Some(ImportContext::Alias);
            }
            match clause.last().map(|t| t.kind()) {
                None => Some(ImportContext::Module {
                    level: 0,
                    parent: String::new(),
                }),
                Some(TokenKind::Dot) => Some(ImportContext::Module {
                    level: 0,
                    parent: dotted(clause, source),
                }),
                Some(_) => Some(ImportContext::Alias),
            }
        }
        TokenKind::From => {
            let rest = &line[1..];
            let import_at = rest.iter().position(|t| t.kind() == TokenKind::Import);
            let path = &rest[..import_at.unwrap_or(rest.len())];
            // Leading dots make the import relative.
            let mut level = 0u32;
            let mut names_from = 0;
            for token in path {
                match token.kind() {
                    TokenKind::Dot => level += 1,
                    TokenKind::Ellipsis => level += 3,
                    _ => break,
                }
                names_from += 1;
            }
            let names = &path[names_from..];
            match import_at {
                None => match names.last().map(|t| t.kind()) {
                    None | Some(TokenKind::Dot) => Some(ImportContext::Module {
                        level,
                        parent: dotted(names, source),
                    }),
                    Some(_) => Some(ImportContext::ImportKeyword),
                },
                Some(at) => {
                    let after = &rest[at + 1..];
                    // `from m import a as b, c`: after `as` comes a new name.
                    let clause_start = after
                        .iter()
                        .rposition(|t| t.kind() == TokenKind::Comma)
                        .map_or(0, |i| i + 1);
                    let clause: Vec<&&Token> = after[clause_start..]
                        .iter()
                        .filter(|t| t.kind() != TokenKind::Lpar)
                        .collect();
                    if !clause.is_empty() {
                        return Some(ImportContext::Alias);
                    }
                    let mut listed = Vec::new();
                    let mut expect_name = true;
                    for token in after {
                        match token.kind() {
                            TokenKind::Comma => expect_name = true,
                            TokenKind::Identifier if expect_name => {
                                listed.push(source(token).to_string());
                                expect_name = false;
                            }
                            TokenKind::Lpar => {}
                            _ => expect_name = false,
                        }
                    }
                    Some(ImportContext::Names {
                        level,
                        module: dotted(names, source),
                        listed,
                    })
                }
            }
        }
        _ => None,
    }
}

/// The dotted name spelled by `tokens`, without a trailing dot.
fn dotted<'t>(tokens: &[&Token], source: impl Fn(&Token) -> &'t str) -> String {
    let mut out = String::new();
    for token in tokens {
        match token.kind() {
            TokenKind::Dot => {}
            _ => {
                if !out.is_empty() {
                    out.push('.');
                }
                out.push_str(source(token));
            }
        }
    }
    out
}

/// Whether the word at the cursor introduces a new name — after `def`,
/// `class` or `as`, or as a parameter of a `def` or `lambda` — so that
/// existing names should not be suggested for it.
pub(crate) fn declares_name(tokens: &[Token], offset: TextSize) -> bool {
    let before: Vec<&Token> = tokens_before(tokens, offset)
        .iter()
        .filter(|t| !is_trivia(t.kind()))
        .collect();
    let Some(previous) = before.last() else {
        return false;
    };
    match previous.kind() {
        TokenKind::Def | TokenKind::Class | TokenKind::As | TokenKind::Lambda => return true,
        TokenKind::Lpar | TokenKind::Comma | TokenKind::Star | TokenKind::DoubleStar => {}
        _ => return false,
    }
    // A parameter position, if the enclosing parenthesis belongs to a `def`
    // (or the list follows `lambda`).
    let mut depth = 0usize;
    let mut index = before.len();
    while index > 0 {
        index -= 1;
        match before[index].kind() {
            TokenKind::Rpar | TokenKind::Rsqb | TokenKind::Rbrace => depth += 1,
            TokenKind::Lsqb | TokenKind::Lbrace => {
                if depth == 0 {
                    return false;
                }
                depth -= 1;
            }
            TokenKind::Lpar => {
                if depth > 0 {
                    depth -= 1;
                    continue;
                }
                // `def name(` or `def name[T](`.
                let mut name = index;
                if name > 0 && before[name - 1].kind() == TokenKind::Rsqb {
                    let mut nesting = 0usize;
                    while name > 0 {
                        name -= 1;
                        match before[name].kind() {
                            TokenKind::Rsqb => nesting += 1,
                            TokenKind::Lsqb => {
                                nesting -= 1;
                                if nesting == 0 {
                                    break;
                                }
                            }
                            _ => {}
                        }
                    }
                }
                return name >= 2
                    && before[name - 1].kind() == TokenKind::Identifier
                    && before[name - 2].kind() == TokenKind::Def;
            }
            TokenKind::Lambda if depth == 0 => return true,
            TokenKind::Colon | TokenKind::Newline | TokenKind::Indent | TokenKind::Dedent
                if depth == 0 =>
            {
                return false;
            }
            _ => {}
        }
    }
    false
}

/// Whether the cursor is where a statement starts: only whitespace precedes
/// the word being typed on its line (or a `;`/`:` separates it from an
/// earlier statement).
pub(crate) fn at_statement_start(text: &str, word_start: usize) -> bool {
    let line_start = text[..word_start].rfind('\n').map_or(0, |i| i + 1);
    let before = text[line_start..word_start].trim();
    if before.is_empty() || before.ends_with(';') {
        return true;
    }
    // `if x: <statement>` — but not a colon inside a display or a lambda.
    before.ends_with(':')
        && !before.contains('[')
        && !before.contains('{')
        && !before.contains("lambda")
}

#[cfg(test)]
mod tests {
    use super::*;
    use ruff_python_ast::PySourceType;
    use ruff_python_parser::parse_unchecked_source;

    /// Split `marked` at `|`, returning the text and the cursor offset.
    fn cursor(marked: &str) -> (String, TextSize) {
        let offset = marked.find('|').expect("a cursor");
        let text = marked.replacen('|', "", 1);
        (text, TextSize::try_from(offset).unwrap())
    }

    fn region(marked: &str) -> Region {
        let (text, offset) = cursor(marked);
        let parsed = parse_unchecked_source(&text, PySourceType::Python);
        region_at(parsed.tokens(), &text, offset)
    }

    fn call(marked: &str) -> Option<(String, usize, Option<String>)> {
        let (text, offset) = cursor(marked);
        let parsed = parse_unchecked_source(&text, PySourceType::Python);
        call_site(parsed.tokens(), &text, offset).map(|site| {
            (
                text[site.callee.clone()].to_string(),
                site.index,
                site.keyword,
            )
        })
    }

    fn import(marked: &str) -> Option<ImportContext> {
        let (text, offset) = cursor(marked);
        let parsed = parse_unchecked_source(&text, PySourceType::Python);
        import_context(parsed.tokens(), &text, offset)
    }

    #[test]
    fn comments_and_strings_are_recognised() {
        assert_eq!(region("x = 1  # note|"), Region::Comment);
        assert_eq!(region("x = 1  # no|te\ny = 2"), Region::Comment);
        assert_eq!(region("x = 1|  # note"), Region::Code);
        assert_eq!(region("x = 'ab|c'"), Region::String);
        assert_eq!(region("x = 'abc'|"), Region::Code);
        assert_eq!(region("x = |'abc'"), Region::Code);
        assert_eq!(region("x = 'unterminated|"), Region::String);
        assert_eq!(region("x = \"\"\"doc\nmore|\n\"\"\""), Region::String);
        assert_eq!(region("x = f'a|b{y}c'"), Region::String);
        assert_eq!(region("x = f'ab{y|}c'"), Region::Code);
        assert_eq!(region("x = f'ab{y.|}c'"), Region::Code);
        assert_eq!(region("x = f'ab{y}c|'"), Region::String);
        assert_eq!(region("x = f'|'"), Region::String);
        assert_eq!(region("x = f'{a}' + b|"), Region::Code);
        assert_eq!(region("x = f'{d['k|']}'"), Region::String);
        assert_eq!(region("|"), Region::Code);
    }

    #[test]
    fn call_sites_are_found_through_nesting() {
        assert_eq!(call("f(|"), Some(("f".into(), 0, None)));
        assert_eq!(call("f(a, |"), Some(("f".into(), 1, None)));
        assert_eq!(call("f(a, b|, c)"), Some(("f".into(), 1, None)));
        assert_eq!(
            call("obj.method(1, g(2, 3), |)"),
            Some(("obj.method".into(), 2, None))
        );
        assert_eq!(call("obj.method(1, g(2, |3))"), Some(("g".into(), 1, None)));
        assert_eq!(call("f(a, [1, 2, |"), Some(("f".into(), 1, None)));
        assert_eq!(
            call("f(a, key=|"),
            Some(("f".into(), 1, Some("key".into())))
        );
        assert_eq!(
            call("f(a, key=1, other=x|)"),
            Some(("f".into(), 2, Some("other".into())))
        );
        assert_eq!(call("f('a, b', |)"), Some(("f".into(), 1, None)));
        assert_eq!(
            call("f(\n    a,\n    # c, d\n    |\n)"),
            Some(("f".into(), 1, None))
        );
        assert_eq!(call("x = (a, |"), None);
        assert_eq!(call("def f(a, |"), None);
        assert_eq!(call("class C(Base, |"), None);
        assert_eq!(call("f(a)\ng|"), None);
        assert_eq!(call("items[0](|"), Some(("items[0]".into(), 0, None)));
        assert_eq!(call("print(|"), Some(("print".into(), 0, None)));
        let (text, offset) = cursor("f(1, a=2, b=3, |");
        let parsed = parse_unchecked_source(&text, PySourceType::Python);
        let site = call_site(parsed.tokens(), &text, offset).unwrap();
        assert_eq!(site.used, ["a", "b"]);
        assert!(site.keywords_only);
        assert_eq!(site.open, 1);
    }

    #[test]
    fn import_statements_are_classified() {
        let module = |level, parent: &str| {
            Some(ImportContext::Module {
                level,
                parent: parent.to_string(),
            })
        };
        assert_eq!(import("import |"), module(0, ""));
        assert_eq!(import("import o|"), module(0, ""));
        assert_eq!(import("import os.|"), module(0, "os"));
        assert_eq!(import("import os.pa|"), module(0, "os"));
        assert_eq!(import("import os, sy|"), module(0, ""));
        assert_eq!(import("import a.b.c, d.e.|"), module(0, "d.e"));
        assert_eq!(import("import os |"), Some(ImportContext::Alias));
        assert_eq!(import("import os as |"), Some(ImportContext::Alias));
        assert_eq!(import("from |"), module(0, ""));
        assert_eq!(import("from o|"), module(0, ""));
        assert_eq!(import("from os.|"), module(0, "os"));
        assert_eq!(import("from .|"), module(1, ""));
        assert_eq!(import("from ..pkg.|"), module(2, "pkg"));
        assert_eq!(import("from ...|"), module(3, ""));
        assert_eq!(import("from os |"), Some(ImportContext::ImportKeyword));
        assert_eq!(import("from os imp|"), Some(ImportContext::ImportKeyword));
        assert_eq!(
            import("from os import |"),
            Some(ImportContext::Names {
                level: 0,
                module: "os".into(),
                listed: vec![]
            })
        );
        assert_eq!(
            import("from .pkg.mod import (a,\n    b as c,\n    d|"),
            Some(ImportContext::Names {
                level: 1,
                module: "pkg.mod".into(),
                listed: vec!["a".into(), "b".into()]
            })
        );
        assert_eq!(import("from os import path |"), Some(ImportContext::Alias));
        assert_eq!(
            import("from os import path as |"),
            Some(ImportContext::Alias)
        );
        assert_eq!(import("x = 1; import |"), module(0, ""));
        assert_eq!(
            import("if x:\n    from . import |"),
            Some(ImportContext::Names {
                level: 1,
                module: String::new(),
                listed: vec![]
            })
        );
        assert_eq!(import("x = imp|"), None);
        assert_eq!(import("important.|"), None);
    }

    #[test]
    fn new_names_are_not_completed() {
        let declares = |marked: &str| {
            let (text, offset) = cursor(marked);
            let parsed = parse_unchecked_source(&text, PySourceType::Python);
            declares_name(parsed.tokens(), offset)
        };
        assert!(declares("def |"));
        assert!(declares("def na|"));
        assert!(declares("class |"));
        assert!(declares("import os as |"));
        assert!(declares("with open(p) as |"));
        assert!(declares("def f(|"));
        assert!(declares("def f(a, b|"));
        assert!(declares("def f[T](a, *|"));
        assert!(declares("async def f(self, |"));
        assert!(declares("g = lambda |"));
        assert!(declares("g = lambda a, |"));
        assert!(!declares("def f(a: |"));
        assert!(!declares("def f(a=|"));
        assert!(!declares("def f(a: Dict[str, |"));
        assert!(!declares("def f(a, b=g(1, |"));
        assert!(!declares("f(|"));
        assert!(!declares("f(a, |"));
        assert!(!declares("x = (a, |"));
        assert!(!declares("g = lambda a: (a, |"));
        assert!(!declares("x = |"));
        assert!(!declares("|"));
    }

    #[test]
    fn statement_starts_are_detected() {
        let at = |marked: &str| {
            let (text, offset) = cursor(marked);
            at_statement_start(&text, offset.to_usize())
        };
        assert!(at("|"));
        assert!(at("x = 1\n    |"));
        assert!(at("if x: |"));
        assert!(at("x = 1; |"));
        assert!(!at("x = |"));
        assert!(!at("d = {'a': |"));
        assert!(!at("f(|"));
    }
}
