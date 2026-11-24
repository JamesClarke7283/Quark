// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! A lexical scan of Rust source for entry points, tests and module
//! declarations.
//!
//! This is deliberately not a parser. It tokenises well enough to never be
//! fooled by comments, strings, characters and lifetimes, tracks delimiter
//! nesting to know which inline modules an item is in, and recognises
//! `#[attr] fn name` and `mod name`. That is all the Run button and the
//! Testing tab need, it works on files that do not compile, and it runs in
//! microseconds without rust-analyzer.

use quark_protocol::{
    Range,
    lang::{RunnableKind, RunnableSite},
};

/// A runnable item with what discovery needs beyond the public site.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RustItem {
    pub site: RunnableSite,
    /// The item is an inline module that contains tests.
    pub is_module: bool,
    /// A test function that expands to one test per case (`rstest` cases,
    /// `test_case` …): the tests it produces are named `<path>::<case>`.
    pub parametrised: bool,
}

/// A `mod name;` declaration: the module lives in another file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ModDecl {
    pub name: String,
    /// The inline modules the declaration is nested in, outermost first.
    pub parents: Vec<String>,
    /// The value of a `#[path = "…"]` attribute on the declaration.
    pub path_attr: Option<String>,
}

/// Everything [`scan`] finds in one file.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct RustScan {
    /// Runnable items in source order.
    pub items: Vec<RustItem>,
    pub mods: Vec<ModDecl>,
}

/// Entry points and tests in Rust source, found lexically.
///
/// Reports `fn main` at the top level of the file ([`RunnableKind::Run`]),
/// functions carrying a test-like attribute (`#[test]`, `#[tokio::test]`,
/// `#[rstest]`, `#[test_case(..)]` …) or `#[bench]`, and every inline module
/// that contains tests (`is_suite`). `test_path` is the module path inside
/// the file followed by the item's own name, e.g. `["tests", "parses_empty"]`.
///
/// A test that expands to one test per case (an `rstest` with `#[case]`s, a
/// `#[test_case]` function …) is reported as a suite, because that is how the
/// test harness names its cases: `<path>::<case>`.
pub fn rust_runnable_sites(text: &str) -> Vec<RunnableSite> {
    scan(text).items.into_iter().map(|item| item.site).collect()
}

/// Scan `text`. Never fails: source that does not parse yields whatever could
/// be recognised.
pub(crate) fn scan(text: &str) -> RustScan {
    Scanner::new(text).run()
}

// ---------------------------------------------------------------------------
// Tokens
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tok<'a> {
    Ident(&'a str),
    /// A string literal; the text between its quotes, escapes unprocessed.
    Str(&'a str),
    Punct(char),
    /// Numbers, characters and lifetimes: nothing the scanner looks at.
    Literal,
}

#[derive(Debug, Clone, Copy)]
struct Token<'a> {
    tok: Tok<'a>,
    line: u32,
    /// Column of the first character, in `char`s.
    col: u32,
    /// Length in `char`s (meaningful for identifiers).
    len: u32,
}

struct Lexer<'a> {
    text: &'a str,
    pos: usize,
    line: u32,
    col: u32,
}

fn is_ident_start(c: char) -> bool {
    c == '_' || c.is_alphabetic()
}

fn is_ident_continue(c: char) -> bool {
    c == '_' || c.is_alphanumeric()
}

impl<'a> Lexer<'a> {
    fn peek(&self) -> Option<char> {
        self.text[self.pos..].chars().next()
    }

    fn peek_at(&self, n: usize) -> Option<char> {
        self.text[self.pos..].chars().nth(n)
    }

    fn bump(&mut self) -> Option<char> {
        let c = self.peek()?;
        self.pos += c.len_utf8();
        if c == '\n' {
            self.line += 1;
            self.col = 0;
        } else {
            self.col += 1;
        }
        Some(c)
    }

    fn skip_line(&mut self) {
        while let Some(c) = self.peek() {
            if c == '\n' {
                break;
            }
            self.bump();
        }
    }

    /// Skip a `/* … */` comment, which may nest.
    fn skip_block_comment(&mut self) {
        self.bump();
        self.bump();
        let mut depth = 1u32;
        while depth > 0 {
            match (self.peek(), self.peek_at(1)) {
                (Some('/'), Some('*')) => {
                    self.bump();
                    self.bump();
                    depth += 1;
                }
                (Some('*'), Some('/')) => {
                    self.bump();
                    self.bump();
                    depth -= 1;
                }
                (Some(_), _) => {
                    self.bump();
                }
                (None, _) => break,
            }
        }
    }

    fn ident(&mut self) -> &'a str {
        let start = self.pos;
        while self.peek().is_some_and(is_ident_continue) {
            self.bump();
        }
        &self.text[start..self.pos]
    }

    /// The body of a `"…"` string whose opening quote has been consumed.
    fn string_body(&mut self) -> &'a str {
        let start = self.pos;
        loop {
            match self.peek() {
                Some('"') => {
                    let body = &self.text[start..self.pos];
                    self.bump();
                    return body;
                }
                Some('\\') => {
                    self.bump();
                    self.bump();
                }
                Some(_) => {
                    self.bump();
                }
                None => return &self.text[start..],
            }
        }
    }

    /// A raw string positioned at its `#`s or opening quote (after the `r`).
    /// Consumes nothing and returns `None` when this is not a raw string.
    fn raw_string(&mut self) -> Option<&'a str> {
        let hashes = self.text[self.pos..]
            .chars()
            .take_while(|&c| c == '#')
            .count();
        if self.peek_at(hashes) != Some('"') {
            return None;
        }
        for _ in 0..=hashes {
            self.bump();
        }
        let start = self.pos;
        loop {
            match self.peek() {
                Some('"') => {
                    let end = self.pos;
                    self.bump();
                    let closing = self.text[self.pos..]
                        .chars()
                        .take_while(|&c| c == '#')
                        .take(hashes)
                        .count();
                    if closing == hashes {
                        for _ in 0..hashes {
                            self.bump();
                        }
                        return Some(&self.text[start..end]);
                    }
                }
                Some(_) => {
                    self.bump();
                }
                None => return Some(&self.text[start..]),
            }
        }
    }

    /// A `'`: a character literal, or a lifetime or loop label.
    fn quote(&mut self) {
        match (self.peek_at(1), self.peek_at(2)) {
            (Some('\\'), _) => {
                self.bump();
                self.bump();
                self.bump();
                // The rest of the escape (`\u{1F600}` at most) and the quote.
                for _ in 0..12 {
                    match self.bump() {
                        Some('\'') | Some('\n') | None => break,
                        Some(_) => {}
                    }
                }
            }
            (Some(c), Some('\'')) if c != '\'' => {
                self.bump();
                self.bump();
                self.bump();
            }
            _ => {
                self.bump();
                while self.peek().is_some_and(is_ident_continue) {
                    self.bump();
                }
            }
        }
    }

    fn number(&mut self) {
        while let Some(c) = self.peek() {
            let part_of_number = is_ident_continue(c)
                || (c == '.' && self.peek_at(1).is_some_and(|d| d.is_ascii_digit()));
            if !part_of_number {
                break;
            }
            self.bump();
        }
    }

    fn next_token(&mut self) -> Option<Token<'a>> {
        loop {
            let c = self.peek()?;
            if c.is_whitespace() {
                self.bump();
            } else if c == '/' && self.peek_at(1) == Some('/') {
                self.skip_line();
            } else if c == '/' && self.peek_at(1) == Some('*') {
                self.skip_block_comment();
            } else {
                break;
            }
        }
        let c = self.peek()?;
        let (line, col) = (self.line, self.col);
        let mut len = 1;
        let tok = if c == '"' {
            self.bump();
            Tok::Str(self.string_body())
        } else if c == '\'' {
            self.quote();
            Tok::Literal
        } else if is_ident_start(c) {
            let start = self.pos;
            let ident = self.ident();
            let tok = match (ident, self.peek()) {
                ("b" | "c", Some('"')) => {
                    self.bump();
                    Tok::Str(self.string_body())
                }
                ("b", Some('\'')) => {
                    self.quote();
                    Tok::Literal
                }
                ("r" | "br" | "cr", Some('"' | '#')) => match self.raw_string() {
                    Some(body) => Tok::Str(body),
                    // `r#name`: a raw identifier, kept with its prefix.
                    None if ident == "r" && self.peek_at(1).is_some_and(is_ident_start) => {
                        self.bump();
                        self.ident();
                        Tok::Ident(&self.text[start..self.pos])
                    }
                    None => Tok::Ident(ident),
                },
                _ => Tok::Ident(ident),
            };
            if let Tok::Ident(name) = tok {
                len = name.chars().count() as u32;
            }
            tok
        } else if c.is_ascii_digit() {
            self.number();
            Tok::Literal
        } else {
            self.bump();
            Tok::Punct(c)
        };
        Some(Token {
            tok,
            line,
            col,
            len,
        })
    }
}

fn lex(text: &str) -> Vec<Token<'_>> {
    let mut lexer = Lexer {
        text,
        pos: 0,
        line: 0,
        col: 0,
    };
    let mut tokens = Vec::new();
    while let Some(token) = lexer.next_token() {
        tokens.push(token);
    }
    tokens
}

// ---------------------------------------------------------------------------
// Items
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Delim {
    Brace,
    Paren,
    Bracket,
}

#[derive(Debug)]
enum Scope {
    /// An inline module; `item` is its entry in `Scanner::items`.
    Module {
        name: String,
        item: usize,
    },
    Other(Delim),
}

impl Scope {
    fn delim(&self) -> Delim {
        match self {
            Scope::Module { .. } => Delim::Brace,
            Scope::Other(delim) => *delim,
        }
    }
}

/// One `#[…]` attribute: the index range of the tokens between its brackets.
#[derive(Debug, Clone, Copy)]
struct Attr {
    start: usize,
    end: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FnKind {
    Test,
    Bench,
    Plain,
}

/// Attributes whose function expands to a module of generated cases.
const CASE_ATTRIBUTES: &[&str] = &[
    "test_case",
    "test_matrix",
    "test_casing",
    "parameterized",
    "case",
    "values",
    "files",
];

/// Whether an attribute with this name (the last segment of its path) marks
/// a test function.
fn is_test_attribute(name: &str) -> bool {
    matches!(name, "quickcheck" | "proptest" | "parameterized")
        // What rust-analyzer does too: `test`, `rstest`, `test_case`,
        // `tokio::test`, `wasm_bindgen_test` … all start or end with it.
        || name.starts_with("test")
        || name.ends_with("test")
}

struct Scanner<'a> {
    tokens: Vec<Token<'a>>,
    stack: Vec<Scope>,
    items: Vec<RustItem>,
    /// Parallel to `items`: false for modules no test was found in (yet).
    keep: Vec<bool>,
    mods: Vec<ModDecl>,
}

impl<'a> Scanner<'a> {
    fn new(text: &'a str) -> Self {
        Self {
            tokens: lex(text),
            stack: Vec::new(),
            items: Vec::new(),
            keep: Vec::new(),
            mods: Vec::new(),
        }
    }

    fn tok(&self, index: usize) -> Option<Tok<'a>> {
        self.tokens.get(index).map(|t| t.tok)
    }

    fn ident(&self, index: usize) -> Option<&'a str> {
        match self.tok(index) {
            Some(Tok::Ident(ident)) => Some(ident),
            _ => None,
        }
    }

    fn is_punct(&self, index: usize, c: char) -> bool {
        self.tok(index) == Some(Tok::Punct(c))
    }

    /// The enclosing inline modules, or `None` when the position is inside
    /// anything else (a function body, an `impl`, a macro invocation …).
    fn module_path(&self) -> Option<Vec<String>> {
        self.stack
            .iter()
            .map(|scope| match scope {
                Scope::Module { name, .. } => Some(name.clone()),
                Scope::Other(_) => None,
            })
            .collect()
    }

    fn run(mut self) -> RustScan {
        let mut i = 0;
        while i < self.tokens.len() {
            i = self.step(i);
        }
        let mut keep = self.keep.into_iter();
        self.items.retain(|_| keep.next().unwrap_or(false));
        RustScan {
            items: self.items,
            mods: self.mods,
        }
    }

    /// Handle the token at `i`; returns the index to continue from, which is
    /// always greater than `i`.
    fn step(&mut self, i: usize) -> usize {
        match self.tokens[i].tok {
            Tok::Punct('#') => self.attributes(i),
            Tok::Ident("fn") => self.function(i, &[]),
            Tok::Ident("mod") => self.module(i, &[]),
            Tok::Punct('{') => self.open(Delim::Brace, i),
            Tok::Punct('(') => self.open(Delim::Paren, i),
            Tok::Punct('[') => self.open(Delim::Bracket, i),
            Tok::Punct('}') => self.close(Delim::Brace, i),
            Tok::Punct(')') => self.close(Delim::Paren, i),
            Tok::Punct(']') => self.close(Delim::Bracket, i),
            _ => i + 1,
        }
    }

    fn open(&mut self, delim: Delim, i: usize) -> usize {
        self.stack.push(Scope::Other(delim));
        i + 1
    }

    /// Close the innermost scope opened with `delim`. Scopes opened after it
    /// were left unclosed by the source (code being typed): they end here
    /// too. A closer that nothing opened is ignored.
    fn close(&mut self, delim: Delim, i: usize) -> usize {
        if let Some(open) = self.stack.iter().rposition(|scope| scope.delim() == delim) {
            self.stack.truncate(open);
        }
        i + 1
    }

    /// The index of the closer matching the opener at `open` (the end of
    /// the tokens when it is never closed).
    fn matching(&self, open: usize, opener: char, closer: char) -> usize {
        let mut depth = 0usize;
        for (offset, token) in self.tokens[open..].iter().enumerate() {
            if token.tok == Tok::Punct(opener) {
                depth += 1;
            } else if token.tok == Tok::Punct(closer) {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return open + offset;
                }
            }
        }
        self.tokens.len()
    }

    /// The last segment of an attribute's path: `test` for `#[tokio::test]`.
    fn attr_name(&self, attr: Attr) -> Option<&'a str> {
        let mut name = None;
        for index in attr.start..attr.end {
            match self.tok(index) {
                Some(Tok::Ident(ident)) => name = Some(ident),
                Some(Tok::Punct(':')) => {}
                _ => break,
            }
        }
        name
    }

    /// Whether the attribute's arguments mention `ident` anywhere.
    fn attr_mentions(&self, attr: Attr, ident: &str) -> bool {
        (attr.start..attr.end).any(|index| self.ident(index) == Some(ident))
    }

    /// The string in `#[name = "value"]`.
    fn attr_string(&self, attr: Attr) -> Option<&'a str> {
        if attr.end - attr.start < 3 || !self.is_punct(attr.start + 1, '=') {
            return None;
        }
        match self.tok(attr.start + 2) {
            Some(Tok::Str(value)) => Some(value),
            _ => None,
        }
    }

    /// One or more attributes starting at the `#` at `i`, then the item they
    /// belong to.
    fn attributes(&mut self, mut i: usize) -> usize {
        let start = i;
        let mut attrs: Vec<Attr> = Vec::new();
        loop {
            if self.is_punct(i, '#') && self.is_punct(i + 1, '[') {
                let close = self.matching(i + 1, '[', ']');
                attrs.push(Attr {
                    start: i + 2,
                    end: close.max(i + 2),
                });
                i = (close + 1).min(self.tokens.len());
            } else if self.is_punct(i, '#')
                && self.is_punct(i + 1, '!')
                && self.is_punct(i + 2, '[')
            {
                // An inner attribute (`#![…]`) belongs to the enclosing
                // item, not to the next one.
                let close = self.matching(i + 2, '[', ']');
                i = (close + 1).min(self.tokens.len());
            } else {
                break;
            }
        }
        if attrs.is_empty() {
            // Only inner attributes, or a lone `#` (a shebang line, a macro
            // fragment …) that is skipped by itself.
            return i.max(start + 1);
        }
        // Visibility and qualifiers between the attributes and the keyword.
        let mut j = i;
        loop {
            match self.tok(j) {
                Some(Tok::Ident("pub")) => {
                    j += 1;
                    if self.is_punct(j, '(') {
                        j = (self.matching(j, '(', ')') + 1).min(self.tokens.len());
                    }
                }
                Some(Tok::Ident("async" | "const" | "unsafe" | "default" | "safe")) => j += 1,
                Some(Tok::Ident("extern")) => {
                    j += 1;
                    if matches!(self.tok(j), Some(Tok::Str(_))) {
                        j += 1;
                    }
                }
                _ => break,
            }
        }
        match self.tok(j) {
            Some(Tok::Ident("fn")) => self.function(j, &attrs),
            Some(Tok::Ident("mod")) => self.module(j, &attrs),
            // Attributes on anything else are of no interest; the tokens
            // after them are handled as usual.
            _ => i,
        }
    }

    /// `fn` at `i`, with the attributes in front of it.
    fn function(&mut self, i: usize, attrs: &[Attr]) -> usize {
        let Some(name) = self.ident(i + 1) else {
            // A function pointer type (`fn(u8) -> u8`).
            return i + 1;
        };
        let name_token = self.tokens[i + 1];
        let mut kind = FnKind::Plain;
        for attr in attrs {
            match self.attr_name(*attr) {
                Some(attr_name) if is_test_attribute(attr_name) => {
                    kind = FnKind::Test;
                    break;
                }
                Some("bench") => kind = FnKind::Bench,
                _ => {}
            }
        }
        let Some(mut path) = self.module_path() else {
            // Inside a function body, an `impl` or a macro: not something
            // the test harness can address by path.
            return i + 2;
        };
        match kind {
            FnKind::Plain => {
                if name == "main" && path.is_empty() {
                    self.push_item(
                        RunnableSite {
                            label: "main".to_owned(),
                            kind: RunnableKind::Run,
                            range: token_range(&name_token),
                            test_path: Vec::new(),
                            is_suite: false,
                        },
                        false,
                        false,
                    );
                }
            }
            FnKind::Test | FnKind::Bench => {
                let parametrised = kind == FnKind::Test && self.is_parametrised(i + 2, attrs);
                path.push(name.to_owned());
                self.push_item(
                    RunnableSite {
                        label: name.to_owned(),
                        kind: if kind == FnKind::Test {
                            RunnableKind::Test
                        } else {
                            RunnableKind::Bench
                        },
                        range: token_range(&name_token),
                        test_path: path,
                        is_suite: parametrised,
                    },
                    false,
                    parametrised,
                );
                if kind == FnKind::Test {
                    for scope in &self.stack {
                        if let Scope::Module { item, .. } = scope {
                            self.keep[*item] = true;
                        }
                    }
                }
            }
        }
        i + 2
    }

    /// Whether the test function whose signature starts at `after_name`
    /// expands to several generated cases.
    fn is_parametrised(&self, after_name: usize, attrs: &[Attr]) -> bool {
        for attr in attrs {
            let Some(name) = self.attr_name(*attr) else {
                continue;
            };
            if CASE_ATTRIBUTES.contains(&name) {
                return true;
            }
            // The compact form: `#[rstest(a, case(1), case(2))]` or
            // `#[rstest(a => [1, 2])]`.
            if name == "rstest"
                && (self.attr_mentions(*attr, "case")
                    || (attr.start..attr.end)
                        .any(|k| self.is_punct(k, '=') && self.is_punct(k + 1, '>')))
            {
                return true;
            }
        }
        // `#[case]`, `#[values(..)]` or `#[files(..)]` on a parameter.
        let mut depth = 0usize;
        for k in after_name..self.tokens.len().min(after_name + 4096) {
            match self.tokens[k].tok {
                Tok::Punct('(') => depth += 1,
                Tok::Punct(')') => {
                    depth = depth.saturating_sub(1);
                    if depth == 0 {
                        break;
                    }
                }
                Tok::Punct('{' | ';') if depth == 0 => break,
                Tok::Punct('#') if depth > 0 && self.is_punct(k + 1, '[') => {
                    if matches!(self.ident(k + 2), Some("case" | "values" | "files")) {
                        return true;
                    }
                }
                _ => {}
            }
        }
        false
    }

    /// `mod` at `i`, with the attributes in front of it.
    fn module(&mut self, i: usize, attrs: &[Attr]) -> usize {
        let Some(name) = self.ident(i + 1) else {
            return i + 1;
        };
        let name_token = self.tokens[i + 1];
        let Some(parents) = self.module_path() else {
            // A module inside a function body: its `{` is just a block.
            return i + 2;
        };
        match self.tok(i + 2) {
            Some(Tok::Punct(';')) => {
                let path_attr = attrs
                    .iter()
                    .filter(|attr| self.attr_name(**attr) == Some("path"))
                    .find_map(|attr| self.attr_string(*attr))
                    .map(str::to_owned);
                self.mods.push(ModDecl {
                    name: name.to_owned(),
                    parents,
                    path_attr,
                });
                i + 3
            }
            Some(Tok::Punct('{')) => {
                let mut path = parents;
                path.push(name.to_owned());
                let item = self.items.len();
                self.push_item(
                    RunnableSite {
                        label: name.to_owned(),
                        kind: RunnableKind::Test,
                        range: token_range(&name_token),
                        test_path: path,
                        is_suite: true,
                    },
                    true,
                    false,
                );
                // Kept only once a test turns up inside.
                self.keep[item] = false;
                self.stack.push(Scope::Module {
                    name: name.to_owned(),
                    item,
                });
                i + 3
            }
            _ => i + 2,
        }
    }

    fn push_item(&mut self, site: RunnableSite, is_module: bool, parametrised: bool) {
        self.items.push(RustItem {
            site,
            is_module,
            parametrised,
        });
        self.keep.push(true);
    }
}

fn token_range(token: &Token<'_>) -> Range {
    Range::on_line(token.line, token.col, token.col + token.len)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `(label, kind, path, is_suite)` for every site.
    fn summary(text: &str) -> Vec<(String, RunnableKind, String, bool)> {
        rust_runnable_sites(text)
            .into_iter()
            .map(|s| (s.label, s.kind, s.test_path.join("::"), s.is_suite))
            .collect()
    }

    fn row(
        label: &str,
        kind: RunnableKind,
        path: &str,
        suite: bool,
    ) -> (String, RunnableKind, String, bool) {
        (label.to_owned(), kind, path.to_owned(), suite)
    }

    const SAMPLE: &str = r#"//! A crate.
#![allow(dead_code)]

use std::fmt;

pub fn add(a: i32, b: i32) -> i32 { a + b }

fn main() {
    println!("{}", add(1, 2));
}

#[test]
fn top_level() {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_empty() {
        assert_eq!(add(0, 0), 0);
    }

    #[tokio::test(flavor = "multi_thread")]
    pub(crate) async fn fetches() {}

    #[test]
    #[ignore = "slow"]
    #[should_panic(expected = "boom")]
    fn panics() { panic!("boom") }

    mod nested {
        #[test]
        fn deep() {}
    }

    mod helpers {
        pub fn helper() {}
    }

    #[bench]
    fn bench_add(b: &mut Bencher) {}
}
"#;

    #[test]
    fn finds_main_tests_benches_and_suites() {
        use RunnableKind::{Bench, Run, Test};
        assert_eq!(
            summary(SAMPLE),
            vec![
                row("main", Run, "", false),
                row("top_level", Test, "top_level", false),
                row("tests", Test, "tests", true),
                row("parses_empty", Test, "tests::parses_empty", false),
                row("fetches", Test, "tests::fetches", false),
                row("panics", Test, "tests::panics", false),
                row("nested", Test, "tests::nested", true),
                row("deep", Test, "tests::nested::deep", false),
                row("bench_add", Bench, "tests::bench_add", false),
            ]
        );
    }

    #[test]
    fn ranges_point_at_the_item_name() {
        let sites = rust_runnable_sites(SAMPLE);
        let main = &sites[0];
        assert_eq!(main.range, Range::on_line(7, 3, 7));
        let tests = sites.iter().find(|s| s.label == "tests").unwrap();
        assert_eq!(tests.range, Range::on_line(15, 4, 9));
        let fetches = sites.iter().find(|s| s.label == "fetches").unwrap();
        assert_eq!(fetches.range, Range::on_line(24, 24, 31));
    }

    #[test]
    fn columns_count_characters_not_bytes() {
        let text = "/* é✓ */ #[test] fn naïve() {}\n";
        let sites = rust_runnable_sites(text);
        assert_eq!(sites.len(), 1);
        assert_eq!(sites[0].label, "naïve");
        assert_eq!(sites[0].range, Range::on_line(0, 20, 25));
    }

    #[test]
    fn comments_strings_and_characters_do_not_fool_it() {
        let text = r##"
// #[test] fn in_line_comment() {}
/* #[test] fn in_block() {} /* nested #[test] fn deeper() {} */ still comment */
/// Doc: #[test] fn in_doc() {}
const A: &str = "#[test] fn in_string() {} \" still string { ";
const B: &str = r#"#[test] fn in_raw() {} " { "#;
const C: &[u8] = b"#[test] fn in_bytes() {} {";
const D: &[u8] = br#"{ "#;
const E: &std::ffi::CStr = c"{";
const F: char = '{';
const G: char = '\'';
const H: char = '\u{7b}';
const I: u8 = b'{';
fn lifetimes<'a>(x: &'a str) -> &'a str { 'outer: loop { break 'outer; } x }

#[test]
fn real() {}
"##;
        assert_eq!(
            summary(text),
            vec![row("real", RunnableKind::Test, "real", false)]
        );
    }

    #[test]
    fn main_is_only_reported_at_the_top_level() {
        let text = r#"
mod inner { fn main() {} }
struct S;
impl S { fn main(&self) {} }
trait T { fn main(); }
macro_rules! m { () => { fn main() {} } }
fn outer() { fn main() {} }
"#;
        assert_eq!(summary(text), vec![]);
        // Attributes and qualifiers in front of it are fine.
        let text = "#[tokio::main]\npub async fn main() -> Result<()> { Ok(()) }\n";
        assert_eq!(
            summary(text),
            vec![row("main", RunnableKind::Run, "", false)]
        );
        // A test called `main` is a test.
        assert_eq!(
            summary("#[test] fn main() {}"),
            vec![row("main", RunnableKind::Test, "main", false)]
        );
    }

    #[test]
    fn tests_outside_modules_are_not_addressable() {
        let text = r#"
fn outer() {
    #[test]
    fn inner() {}
    mod m { #[test] fn x() {} }
}
impl S {
    #[test]
    fn method() {}
}
some_macro! {
    #[test]
    fn generated() {}
}
other_macro!(#[test] fn in_parens() {});
"#;
        assert_eq!(summary(text), vec![]);
    }

    #[test]
    fn test_like_attributes_are_recognised() {
        use RunnableKind::Test;
        let text = r#"
#[rstest]
fn with_fixture(db: Db) {}
#[wasm_bindgen_test]
fn in_browser() {}
#[test_log::test]
fn logged() {}
#[sqlx::test(migrations = "./migrations")]
async fn with_pool(pool: PgPool) {}
#[quickcheck]
fn property(xs: Vec<u8>) -> bool { true }
#[cfg(test)]
fn not_a_test() {}
#[cfg_attr(test, allow(unused))]
fn not_a_test_either() {}
#[fixture]
fn db() -> Db { Db }
#[inline]
#[must_use]
fn plain() {}
#[divan::bench]
fn fast() {}
"#;
        assert_eq!(
            summary(text),
            vec![
                row("with_fixture", Test, "with_fixture", false),
                row("in_browser", Test, "in_browser", false),
                row("logged", Test, "logged", false),
                row("with_pool", Test, "with_pool", false),
                row("property", Test, "property", false),
                row("fast", RunnableKind::Bench, "fast", false),
            ]
        );
    }

    #[test]
    fn parametrised_tests_are_suites_of_generated_cases() {
        let text = r#"
mod tests {
    #[rstest]
    #[case(1, 2)]
    #[case(3, 4)]
    fn cases(#[case] a: u32, #[case] b: u32) {}

    #[rstest]
    fn matrix(#[values(1, 2)] a: u32) {}

    #[rstest(a, case(1), case(2))]
    fn compact(a: u32) {}

    #[rstest(a => [1, 2])]
    fn compact_values(a: u32) {}

    #[test_case(1, 2 ; "one and two")]
    #[test_case(3, 4)]
    fn tc(a: u32, b: u32) {}

    #[rstest]
    fn files(#[files("data/*.txt")] path: PathBuf) {}

    #[rstest]
    fn plain(fixture: u32) {}

    #[tokio::test]
    async fn also_plain() {}
}
"#;
        let scan = scan(text);
        let flags: Vec<(String, bool, bool)> = scan
            .items
            .iter()
            .map(|i| (i.site.label.clone(), i.parametrised, i.site.is_suite))
            .collect();
        assert_eq!(
            flags,
            vec![
                ("tests".to_owned(), false, true),
                ("cases".to_owned(), true, true),
                ("matrix".to_owned(), true, true),
                ("compact".to_owned(), true, true),
                ("compact_values".to_owned(), true, true),
                ("tc".to_owned(), true, true),
                ("files".to_owned(), true, true),
                ("plain".to_owned(), false, false),
                ("also_plain".to_owned(), false, false),
            ]
        );
        assert!(scan.items[0].is_module);
        assert!(scan.items[1..].iter().all(|i| !i.is_module));
    }

    #[test]
    fn modules_without_tests_are_not_suites() {
        let text = r#"
mod empty {}
mod helpers { pub fn f() {} }
mod benches { #[bench] fn b(b: &mut Bencher) {} }
mod outer { mod inner { #[test] fn t() {} } mod sibling { fn f() {} } }
"#;
        use RunnableKind::{Bench, Test};
        assert_eq!(
            summary(text),
            vec![
                row("b", Bench, "benches::b", false),
                row("outer", Test, "outer", true),
                row("inner", Test, "outer::inner", true),
                row("t", Test, "outer::inner::t", false),
            ]
        );
    }

    #[test]
    fn module_declarations_are_collected() {
        let text = r#"
mod plain;
pub mod public;
pub(crate) mod restricted;
#[cfg(test)]
mod tests;
#[path = "elsewhere/impl.rs"]
mod moved;
#[cfg(unix)]
#[path = "unix.rs"]
mod platform;
mod inline {
    mod child;
    pub mod deeper { mod grandchild; }
}
fn f() { mod local; }
"#;
        let mods = scan(text).mods;
        let got: Vec<(String, String, Option<String>)> = mods
            .into_iter()
            .map(|m| (m.name, m.parents.join("::"), m.path_attr))
            .collect();
        let want = |name: &str, parents: &str, path: Option<&str>| {
            (name.to_owned(), parents.to_owned(), path.map(str::to_owned))
        };
        assert_eq!(
            got,
            vec![
                want("plain", "", None),
                want("public", "", None),
                want("restricted", "", None),
                want("tests", "", None),
                want("moved", "", Some("elsewhere/impl.rs")),
                want("platform", "", Some("unix.rs")),
                want("child", "inline", None),
                want("grandchild", "inline::deeper", None),
            ]
        );
    }

    #[test]
    fn raw_identifiers_and_function_pointers() {
        let text = r#"
type Callback = fn(u8) -> u8;
#[test]
fn r#match() {}
mod r#mod { #[test] fn inside() {} }
"#;
        use RunnableKind::Test;
        assert_eq!(
            summary(text),
            vec![
                row("r#match", Test, "r#match", false),
                row("r#mod", Test, "r#mod", true),
                row("inside", Test, "r#mod::inside", false),
            ]
        );
        assert_eq!(rust_runnable_sites(text)[0].range, Range::on_line(3, 3, 10));
    }

    #[test]
    fn unfinished_code_recovers_at_the_next_closing_brace() {
        // An unclosed parenthesis inside a function body must not hide the
        // tests that follow it.
        let text = r#"
fn broken() {
    let x = foo(1, [2, 3;
}

mod tests {
    #[test]
    fn still_found() {}
}
"#;
        assert_eq!(
            summary(text),
            vec![
                row("tests", RunnableKind::Test, "tests", true),
                row(
                    "still_found",
                    RunnableKind::Test,
                    "tests::still_found",
                    false
                ),
            ]
        );
        // Stray closers are ignored.
        assert_eq!(
            summary("} ) ] #[test] fn t() {}"),
            vec![row("t", RunnableKind::Test, "t", false)]
        );
    }

    #[test]
    fn inner_attributes_and_stray_hashes_are_skipped() {
        let text = "#!/usr/bin/env run-cargo-script\n#![feature(test)]\n#![cfg_attr(a, b)]\n#[test]\nfn t() {}\n# # #[";
        assert_eq!(
            summary(text),
            vec![row("t", RunnableKind::Test, "t", false)]
        );
        // An inner attribute between an outer one and the item does not
        // detach the outer one.
        assert_eq!(summary("#[test] #[unknown").len(), 0);
    }

    #[test]
    fn never_panics_on_truncated_or_mangled_input() {
        let samples = [
            SAMPLE,
            "r#\"unterminated",
            "'",
            "b'",
            "r#",
            "/* open",
            "\"open",
            "#[",
            "#![",
            "mod",
            "fn",
            "mod x",
            "#[test] fn",
            "'\\u{1F600}' '\\",
            "0..10 1.5e-3 0x_ff 1.max(2)",
        ];
        for sample in samples {
            for (end, _) in sample.char_indices() {
                let _ = scan(&sample[..end]);
                let _ = scan(&sample[end..]);
            }
            let _ = scan(sample);
            // Remove every third character.
            let mangled: String = sample
                .chars()
                .enumerate()
                .filter(|(i, _)| i % 3 != 0)
                .map(|(_, c)| c)
                .collect();
            let _ = scan(&mangled);
            let reversed: String = sample.chars().rev().collect();
            let _ = scan(&reversed);
        }
    }

    #[test]
    fn empty_input_yields_nothing() {
        assert_eq!(scan(""), RustScan::default());
        assert_eq!(scan("   \n\t"), RustScan::default());
    }
}
