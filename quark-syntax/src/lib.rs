// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! Incremental syntax highlighting for the Quark editor.
//!
//! Highlighting is lexical and line-oriented: a line's tokens depend only on
//! its text and on the [`LineState`] at its start (inside a block comment, a
//! multi-line string, a Markdown code fence …). That makes it cheap enough
//! to run on every keystroke on the UI thread, and lets the [`Highlighter`]
//! re-lex only the lines an edit can have affected.
//!
//! Three formats are highlighted by what a parser makes of them instead:
//! TOML, YAML and JSON documents are small, and a parser tells a key from a
//! value by where it stands rather than by what it looks like. The lexers
//! for them remain, for the documents a parser is not given (the very large
//! ones) and for the part of a document it gives up on.
//!
//! The crate is plain Rust without I/O and compiles to WebAssembly: beyond
//! `quark-protocol` it depends on the parsers of those three formats and
//! nothing else. It never panics, whatever the input.

mod code;
mod config;
mod data;
mod markup;
mod parsed;
mod rust;
mod scan;
mod state;
mod token;

pub use config::{LanguageConfig, config};
pub use quark_protocol::Language;
pub use state::LineState;
pub use token::{Token, TokenKind};

/// Lex `src`, which starts `offset` bytes into its line, as `language`,
/// whose frames start at `base` of the state stack.
pub(crate) fn lex(
    language: Language,
    src: &str,
    offset: u32,
    state: &mut LineState,
    base: usize,
    out: &mut Vec<Token>,
) {
    let mut lexer = scan::Lexer::new(language, src, offset, state, base, out);
    match language {
        Language::Rust => rust::lex(&mut lexer),
        Language::Python
        | Language::JavaScript
        | Language::TypeScript
        | Language::Jsx
        | Language::Tsx
        | Language::C
        | Language::Cpp
        | Language::Go
        | Language::Sql
        | Language::Shell => code::lex(&mut lexer),
        Language::Json => data::json(&mut lexer),
        Language::Toml => data::toml(&mut lexer),
        Language::Yaml => data::yaml(&mut lexer),
        Language::Ini => data::ini(&mut lexer),
        Language::Dockerfile => data::dockerfile(&mut lexer),
        Language::Makefile => data::makefile(&mut lexer),
        Language::Diff => data::diff(&mut lexer),
        Language::Html | Language::Xml => markup::html(&mut lexer),
        Language::Css => markup::css(&mut lexer),
        Language::Markdown => markup::markdown(&mut lexer),
        Language::PlainText => {}
    }
}

/// Tokenize one line (without its terminator). Returns the tokens and the
/// state for the next line.
pub fn tokenize_line(language: Language, line: &str, state: &LineState) -> (Vec<Token>, LineState) {
    let mut next = state.clone();
    let mut tokens = Vec::new();
    // Offsets are 32-bit; a line longer than that is not highlighted.
    if u32::try_from(line.len()).is_ok() {
        lex(language, line, 0, &mut next, 0, &mut tokens);
    }
    (tokens, next)
}

/// Tokenize a whole text: one list of tokens per line. Lines are split on
/// `\n`; a trailing `\r` is ignored.
///
/// TOML, YAML and JSON are parsed (see the crate's description); everything
/// else, and what is too large to parse, is read by the lexers.
pub fn highlight(language: Language, text: &str) -> Vec<Vec<Token>> {
    parsed::tokens(language, text).unwrap_or_else(|| lexical(language, text))
}

/// [`highlight`] by the lexers alone.
pub(crate) fn lexical(language: Language, text: &str) -> Vec<Vec<Token>> {
    let mut state = LineState::default();
    text.split('\n')
        .map(|line| {
            let line = line.strip_suffix('\r').unwrap_or(line);
            let (tokens, next) = tokenize_line(language, line, &state);
            state = next;
            tokens
        })
        .collect()
}

/// A per-document cache of line states, so that the editor can ask for the
/// tokens of any line without lexing the document from the top each time.
pub struct Highlighter {
    language: Language,
    /// `entry[i]` is the state at the start of line `i`.
    entry: Vec<LineState>,
    /// Entries `0..known` are valid.
    known: usize,
    /// Entries from here on were valid before the last edit and are again
    /// as soon as a re-lexed line ends in the state stored for the next one.
    tail: usize,
    /// What the parser made of the document as it is since the last edit,
    /// for the languages that are parsed.
    parsed: Parsed,
    #[cfg(test)]
    lexed: usize,
    #[cfg(test)]
    parses: usize,
}

/// What is known of a document that is highlighted by parsing it.
enum Parsed {
    /// Nothing: it was edited, or never asked about.
    Unknown,
    /// The tokens of every line, and how long each line was when it was
    /// parsed.
    Lines(Vec<(u32, Vec<Token>)>),
    /// It is left to the lexer (too large, too deeply nested, or beyond
    /// what the parser can read).
    Lexed,
}

const NO_TAIL: usize = usize::MAX;

impl Highlighter {
    pub fn new(language: Language) -> Self {
        Self {
            language,
            entry: vec![LineState::default()],
            known: 1,
            tail: NO_TAIL,
            parsed: Parsed::Unknown,
            #[cfg(test)]
            lexed: 0,
            #[cfg(test)]
            parses: 0,
        }
    }

    pub fn language(&self) -> Language {
        self.language
    }

    /// Switch language; drops the cache.
    pub fn set_language(&mut self, language: Language) {
        if language != self.language {
            self.language = language;
            self.reset();
        }
    }

    /// Drop everything cached (the whole text was replaced).
    pub fn reset(&mut self) {
        self.entry.clear();
        self.entry.push(LineState::default());
        self.known = 1;
        self.tail = NO_TAIL;
        self.parsed = Parsed::Unknown;
    }

    /// The document changed: lines `first_line .. first_line + old_len` were
    /// replaced by `new_len` lines. (An edit within one line is
    /// `edit(line, 1, 1)`.)
    ///
    /// States after the edited region are kept and re-validated lazily:
    /// re-lexing stops as soon as a line's exit state equals the state
    /// cached for the next line, so a typical keystroke re-lexes one line.
    pub fn edit(&mut self, first_line: usize, old_len: usize, new_len: usize) {
        // A parsed document is parsed again when it is next asked about.
        self.parsed = Parsed::Unknown;
        // The state at the start of the first edited line is unaffected;
        // the entries of the lines after each edited line are.
        let start = first_line.saturating_add(1);
        if start >= self.entry.len() {
            self.known = self.known.min(self.entry.len()).min(start);
            return;
        }
        let end = start.saturating_add(old_len).min(self.entry.len());
        // The first surviving entry after the edit that was valid before it.
        let valid_after = if self.known > end {
            Some(end)
        } else if self.tail != NO_TAIL {
            Some(self.tail.max(end))
        } else {
            None
        };
        self.entry.splice(
            start..end,
            std::iter::repeat_n(LineState::default(), new_len),
        );
        self.known = self.known.min(start);
        self.tail = match valid_after {
            Some(index) => {
                let shifted = index - end + start + new_len;
                if shifted < self.entry.len() {
                    shifted
                } else {
                    NO_TAIL
                }
            }
            None => NO_TAIL,
        };
    }

    /// Lex line `index` (whose entry state must be known) and record its
    /// exit state. Returns the tokens, or `None` past the end of the text.
    fn lex_line(
        &mut self,
        index: usize,
        text_of: &dyn Fn(usize) -> Option<String>,
    ) -> Option<Vec<Token>> {
        let text = text_of(index)?;
        let (tokens, exit) = tokenize_line(self.language, &text, self.entry.get(index)?);
        #[cfg(test)]
        {
            self.lexed += 1;
        }
        let next = index + 1;
        if next < self.entry.len() {
            if next < self.known {
                // Already valid; keep it in step should the text have changed
                // without an `edit` call.
                if self.entry[next] != exit {
                    self.entry[next] = exit;
                    self.known = next + 1;
                }
            } else if self.tail != NO_TAIL && next >= self.tail && self.entry[next] == exit {
                // Converged: everything cached from here on is valid again.
                self.known = self.entry.len();
                self.tail = NO_TAIL;
            } else {
                self.entry[next] = exit;
                self.known = next + 1;
                if self.tail != NO_TAIL && next >= self.tail {
                    self.tail = if next + 1 < self.entry.len() {
                        next + 1
                    } else {
                        NO_TAIL
                    };
                }
            }
        } else {
            self.entry.push(exit);
            self.known = next + 1;
        }
        Some(tokens)
    }

    /// Make the entry state of `line` known. Returns whether it is.
    fn advance_to(&mut self, line: usize, text_of: &dyn Fn(usize) -> Option<String>) -> bool {
        while self.known <= line {
            let index = self.known - 1;
            if self.lex_line(index, text_of).is_none() {
                return false;
            }
        }
        true
    }

    /// Parse the document, if its language is one that is parsed.
    fn parse(&mut self, text_of: &dyn Fn(usize) -> Option<String>) {
        let mut text = String::new();
        let mut lengths: Vec<u32> = Vec::new();
        let mut index = 0;
        while let Some(line) = text_of(index) {
            if index > 0 {
                text.push('\n');
            }
            text.push_str(&line);
            lengths.push(u32::try_from(line.len()).unwrap_or(u32::MAX));
            index += 1;
            if text.len() > parsed::MAX_BYTES {
                self.parsed = Parsed::Lexed;
                return;
            }
        }
        #[cfg(test)]
        {
            self.parses += 1;
        }
        self.parsed = match parsed::tokens(self.language, &text) {
            Some(lines) if lines.len() == lengths.len() => {
                Parsed::Lines(lengths.into_iter().zip(lines).collect())
            }
            _ => Parsed::Lexed,
        };
    }

    /// The tokens the parser found on `line`; `None` when the lexer is to
    /// be asked.
    fn parsed_tokens(
        &mut self,
        line: usize,
        text_of: &dyn Fn(usize) -> Option<String>,
    ) -> Option<Vec<Token>> {
        if !parsed::has_parser(self.language) {
            return None;
        }
        // Twice at most: what was parsed may be of a text that has changed
        // without a word (see `lex_line`), which the length of the line
        // that is asked about gives away more often than not.
        for _ in 0..2 {
            if matches!(self.parsed, Parsed::Unknown) {
                self.parse(text_of);
            }
            match &self.parsed {
                Parsed::Lines(lines) => {
                    let now = text_of(line).map(|text| text.len() as u64);
                    match lines.get(line) {
                        Some((length, tokens)) if now == Some(u64::from(*length)) => {
                            return Some(tokens.clone());
                        }
                        None if now.is_none() => return Some(Vec::new()),
                        _ => self.parsed = Parsed::Unknown,
                    }
                }
                Parsed::Lexed | Parsed::Unknown => return None,
            }
        }
        None
    }

    /// Tokens of `line`. `text_of(i)` returns the text of line `i` (without
    /// its terminator), or `None` past the end of the document.
    pub fn tokens(&mut self, line: usize, text_of: &dyn Fn(usize) -> Option<String>) -> Vec<Token> {
        if let Some(tokens) = self.parsed_tokens(line, text_of) {
            return tokens;
        }
        if !self.advance_to(line, text_of) {
            return Vec::new();
        }
        self.lex_line(line, text_of).unwrap_or_default()
    }

    /// The lexer state at the start of `line` — for example to ask whether
    /// the line starts inside a string or comment.
    pub fn state_at(
        &mut self,
        line: usize,
        text_of: &dyn Fn(usize) -> Option<String>,
    ) -> LineState {
        if self.advance_to(line, text_of) {
            self.entry.get(line).cloned().unwrap_or_default()
        } else {
            LineState::default()
        }
    }
}

/// Append `text` to `out` with `& < > " '` escaped for HTML.
pub fn escape_html(text: &str, out: &mut String) {
    let mut rest = text;
    while let Some(index) = rest.find(['&', '<', '>', '"', '\'']) {
        out.push_str(&rest[..index]);
        out.push_str(match rest.as_bytes()[index] {
            b'&' => "&amp;",
            b'<' => "&lt;",
            b'>' => "&gt;",
            b'"' => "&quot;",
            _ => "&#39;",
        });
        rest = &rest[index + 1..];
    }
    out.push_str(rest);
}

/// Append a line as HTML: `<span class="tok-keyword">fn</span> main…`. Text
/// is escaped; unclassified text is emitted bare.
pub fn line_to_html(line: &str, tokens: &[Token], out: &mut String) {
    let mut position = 0usize;
    for token in tokens {
        let (start, end) = (token.start as usize, token.end as usize);
        // Skip anything that does not fit the line rather than panic.
        let (Some(before), Some(inside)) = (line.get(position..start), line.get(start..end)) else {
            continue;
        };
        escape_html(before, out);
        out.push_str("<span class=\"");
        out.push_str(token.kind.css_class());
        out.push_str("\">");
        escape_html(inside, out);
        out.push_str("</span>");
        position = end;
    }
    if let Some(rest) = line.get(position..) {
        escape_html(rest, out);
    }
}

/// The language for a Markdown fence's info string or a short name:
/// `rust`, `rs`, `py`, `ts`, `sh`, `json`, `c++` … Unknown names are plain
/// text. Case-insensitive; anything after the first space, comma or `{` is
/// ignored.
pub fn language_from_fence(info: &str) -> Language {
    let name = info
        .trim()
        .split([' ', '\t', ',', '{'])
        .next()
        .unwrap_or("")
        .trim_start_matches('.')
        .to_ascii_lowercase();
    match name.as_str() {
        "rust" | "rs" => Language::Rust,
        "python" | "py" | "python3" | "py3" | "pyi" => Language::Python,
        "javascript" | "js" | "mjs" | "cjs" | "node" => Language::JavaScript,
        "typescript" | "ts" | "mts" | "cts" => Language::TypeScript,
        "jsx" => Language::Jsx,
        "tsx" => Language::Tsx,
        "json" | "jsonc" | "json5" => Language::Json,
        "toml" => Language::Toml,
        "yaml" | "yml" => Language::Yaml,
        "markdown" | "md" => Language::Markdown,
        "html" | "htm" | "xhtml" | "vue" | "svelte" => Language::Html,
        "xml" | "svg" | "plist" => Language::Xml,
        "css" | "scss" | "less" => Language::Css,
        "sh" | "bash" | "shell" | "zsh" | "fish" | "console" | "shellsession" => Language::Shell,
        "c" | "h" => Language::C,
        "cpp" | "c++" | "cc" | "cxx" | "hpp" | "java" | "kotlin" | "kt" | "csharp" | "cs"
        | "swift" => Language::Cpp,
        "go" | "golang" => Language::Go,
        "sql" | "postgres" | "postgresql" | "mysql" | "sqlite" => Language::Sql,
        "diff" | "patch" => Language::Diff,
        "dockerfile" | "docker" => Language::Dockerfile,
        "makefile" | "make" | "mk" => Language::Makefile,
        "ini" | "cfg" | "conf" | "properties" | "env" => Language::Ini,
        _ => Language::PlainText,
    }
}

#[cfg(test)]
mod tests {
    use std::string::String;

    use super::*;
    use TokenKind::{String as Str, *};

    /// The kinds of the first occurrence of each given span, in order.
    #[track_caller]
    fn assert_kinds(language: Language, text: &str, expected: &[(&str, TokenKind)]) {
        assert_kinds_of(highlight(language, text), text, expected);
    }

    /// [`assert_kinds`] of tokens that were made some other way.
    #[track_caller]
    fn assert_kinds_of(tokens: Vec<Vec<Token>>, text: &str, expected: &[(&str, TokenKind)]) {
        let lines: Vec<&str> = text.split('\n').collect();
        let mut search_from = (0usize, 0usize);
        for (span, kind) in expected {
            let mut found = None;
            for (line, text) in lines.iter().enumerate().skip(search_from.0) {
                let from = if line == search_from.0 {
                    search_from.1
                } else {
                    0
                };
                if let Some(index) = text[from..].find(span) {
                    found = Some((line, from + index));
                    break;
                }
            }
            let (line, start) = found.unwrap_or_else(|| panic!("`{span}` not found in order"));
            let end = start + span.len();
            let covering: Vec<&Token> = tokens[line]
                .iter()
                .filter(|token| (token.start as usize) < end && (token.end as usize) > start)
                .collect();
            assert!(
                covering.len() == 1
                    && covering[0].kind == *kind
                    && covering[0].start as usize <= start
                    && covering[0].end as usize >= end,
                "`{span}` on line {line} should be {kind:?}, got {covering:?}\n  line: {}",
                lines[line]
            );
            search_from = (line, end);
        }
    }

    #[track_caller]
    fn assert_plain(language: Language, text: &str, span: &str) {
        let start = text.find(span).expect("span present");
        let end = start + span.len();
        let tokens = &highlight(language, text)[0];
        assert!(
            !tokens
                .iter()
                .any(|token| (token.start as usize) < end && (token.end as usize) > start),
            "`{span}` should have no token: {tokens:?}"
        );
    }

    #[test]
    fn rust() {
        assert_kinds(
            Language::Rust,
            "/// Doc\n#[derive(Debug)]\npub fn count<'a>(items: &'a [Flavor]) -> usize {\n    let label = \"up\\n\"; // note\n    println!(\"{label}\");\n    items.len() * 3 + MAX\n}",
            &[
                ("/// Doc", DocComment),
                ("#[derive(Debug)]", Attribute),
                ("pub", Keyword),
                ("fn", Keyword),
                ("count", Function),
                ("'a", Lifetime),
                ("Flavor", Type),
                ("usize", Type),
                ("let", Keyword),
                ("\"up", Str),
                ("\\n", StringEscape),
                ("// note", Comment),
                ("println!", Macro),
                ("len", Function),
                ("3", Number),
                ("MAX", Constant),
            ],
        );
        assert_kinds(
            Language::Rust,
            "if x { return 'c' } else { loop {} }",
            &[
                ("if", ControlKeyword),
                ("return", ControlKeyword),
                ("'c'", Str),
                ("else", ControlKeyword),
            ],
        );
        // Nested block comments and raw strings span lines.
        let tokens = highlight(
            Language::Rust,
            "/* a /* b */\nstill */ let x = r#\"raw\n\"# ;",
        );
        assert_eq!(tokens[1][0].kind, Comment);
        assert_eq!(tokens[1][1].kind, Keyword);
        assert_eq!(tokens[2][0].kind, Str);
    }

    #[test]
    fn python() {
        assert_kinds(
            Language::Python,
            "@dataclass\nclass Quark(Base):\n    def spin(self, n: int = 2) -> float:\n        # half\n        return len(self.name) / n if n else None\nx = f\"{value!r} and {{literal}}\"\nmatch = 3",
            &[
                ("@dataclass", Attribute),
                ("class", Keyword),
                ("Quark", Type),
                ("def", Keyword),
                ("spin", Function),
                ("self", Variable),
                ("int", Type),
                ("2", Number),
                ("float", Type),
                ("# half", Comment),
                ("return", ControlKeyword),
                ("len", Function),
                ("name", Property),
                ("if", ControlKeyword),
                ("None", Constant),
                ("f\"", Str),
                ("{", StringEscape),
                ("}", StringEscape),
                ("{{", StringEscape),
            ],
        );
        assert_plain(Language::Python, "match = 3", "match");
        let tokens = highlight(
            Language::Python,
            "s = \"\"\"doc\nstring\"\"\" + r'\\d'\nx = 1",
        );
        assert_eq!(tokens[1][0].kind, Str);
        assert_eq!(
            tokens[2].iter().map(|token| token.kind).collect::<Vec<_>>(),
            [Operator, Number]
        );
    }

    #[test]
    fn javascript_and_typescript() {
        assert_kinds(
            Language::TypeScript,
            "import { a } from './a';\nexport async function load(id: number): Promise<User> {\n  const re = /ab+c/gi, half = total / 2;\n  return `id ${id + 1} of ${count}`;\n}\nclass Store extends Base { @observable items: string[] = []; }",
            &[
                ("import", Keyword),
                ("from", Keyword),
                ("'./a'", Str),
                ("export", Keyword),
                ("async", Keyword),
                ("function", Keyword),
                ("load", Function),
                ("number", Type),
                ("Promise", Type),
                ("User", Type),
                ("const", Keyword),
                ("/ab+c/gi", Regex),
                ("/", Operator),
                ("2", Number),
                ("return", ControlKeyword),
                ("`id ", Str),
                ("${", StringEscape),
                ("1", Number),
                ("}", StringEscape),
                ("class", Keyword),
                ("Store", Type),
                ("extends", Keyword),
                ("Base", Type),
                ("@observable", Attribute),
                ("string", Type),
            ],
        );
        // A template literal across lines, with a substitution across lines.
        let tokens = highlight(
            Language::JavaScript,
            "const s = `one\ntwo ${a +\n b} three`;\nlet z = 1;",
        );
        assert_eq!(tokens[1][0].kind, Str);
        assert_eq!(tokens[2].last().unwrap().kind, Punctuation);
        assert_eq!(tokens[3][0].kind, Keyword);
    }

    #[test]
    fn jsx() {
        assert_kinds(
            Language::Tsx,
            "const el = <Button kind=\"filled\" onClick={() => go(1)}>Save</Button>;\nif (a < b) { f<T>(x); }",
            &[
                ("Button", Tag),
                ("kind", AttributeName),
                ("\"filled\"", Str),
                ("onClick", AttributeName),
                ("go", Function),
                ("Button", Tag),
                ("if", ControlKeyword),
            ],
        );
        // Comparisons and generics are not tags.
        let line = "if (a < b) { f<T>(x); }";
        assert!(
            !highlight(Language::Tsx, line)[0]
                .iter()
                .any(|token| token.kind == Tag)
        );
    }

    #[test]
    fn c_go_sql_shell() {
        assert_kinds(
            Language::C,
            "#include <stdio.h>\nint main(void) { char c = 'x'; return printf(\"%d\\n\", 0x1F); } /* done */",
            &[
                ("#include <stdio.h>", Macro),
                ("int", Type),
                ("main", Function),
                ("char", Type),
                ("'x'", Str),
                ("return", ControlKeyword),
                ("printf", Function),
                ("0x1F", Number),
                ("/* done */", Comment),
            ],
        );
        assert_kinds(
            Language::Go,
            "package main\nfunc Add(a int, b int) int { return a + b } // sum\nvar s = `raw\nstring`",
            &[
                ("package", Keyword),
                ("main", Namespace),
                ("func", Keyword),
                ("Add", Function),
                ("int", Type),
                ("return", ControlKeyword),
                ("// sum", Comment),
                ("`raw", Str),
                ("string`", Str),
            ],
        );
        assert_kinds(
            Language::Sql,
            "SELECT name, COUNT(*) FROM users WHERE id = 42 AND note = 'it''s' -- all",
            &[
                ("SELECT", Keyword),
                ("COUNT", Function),
                ("FROM", Keyword),
                ("WHERE", Keyword),
                ("42", Number),
                ("AND", Keyword),
                ("'it", Str),
                ("-- all", Comment),
            ],
        );
        assert_kinds(
            Language::Shell,
            "#!/bin/sh\nif [ -n \"$HOME\" ]; then echo \"hi ${USER}\" | grep -q hi; fi # done\nname=value",
            &[
                ("#!/bin/sh", Comment),
                ("if", ControlKeyword),
                ("$HOME", StringEscape),
                ("then", ControlKeyword),
                ("echo", Function),
                ("${USER}", StringEscape),
                ("grep", Function),
                ("fi", ControlKeyword),
                ("# done", Comment),
                ("name", Variable),
            ],
        );
    }

    /// The formats that are parsed have lexers as well, for the documents
    /// that are too large to parse and the parts a parser gives up on.
    #[test]
    fn the_lexers_of_the_parsed_formats_read_them_too() {
        let json =
            "{ \"name\": \"quark\", \"count\": -3.5e2, \"ok\": true, \"none\": null } // note";
        assert_kinds_of(
            lexical(Language::Json, json),
            json,
            &[
                ("\"name\"", Property),
                ("\"quark\"", Str),
                ("\"count\"", Property),
                ("-3.5e2", Number),
                ("true", Constant),
                ("null", Constant),
                ("// note", Comment),
            ],
        );
        let toml = "[package]\nname = \"quark\" # the name\nversion = 1.5\nflags = [true, false]\ntext = \"\"\"multi\nline\"\"\"\nnext = 1";
        assert_kinds_of(
            lexical(Language::Toml, toml),
            toml,
            &[
                ("[package]", Heading),
                ("name", Property),
                ("\"quark\"", Str),
                ("# the name", Comment),
                ("version", Property),
                ("1.5", Number),
                ("true", Constant),
                ("\"\"\"multi", Str),
                ("line\"\"\"", Str),
                ("next", Property),
                ("1", Number),
            ],
        );
        let yaml = "---\nname: quark # note\nitems:\n  - 1\n  - \"two\"\nscript: |\n  echo hi\n  echo there\nok: true";
        assert_kinds_of(
            lexical(Language::Yaml, yaml),
            yaml,
            &[
                ("---", Meta),
                ("name", Property),
                ("quark", Str),
                ("# note", Comment),
                ("items", Property),
                ("-", ListMarker),
                ("1", Number),
                ("\"two\"", Str),
                ("script", Property),
                ("|", Operator),
                ("  echo hi", Str),
                ("  echo there", Str),
                ("ok", Property),
                ("true", Constant),
            ],
        );
        // A document beyond what is parsed is read by them.
        let large = format!("{toml}\n{}", "pad = 1\n".repeat(parsed::MAX_BYTES / 8 + 1));
        assert_eq!(
            highlight(Language::Toml, &large),
            lexical(Language::Toml, &large)
        );
    }

    #[test]
    fn a_parsed_document_is_parsed_once_for_every_edit() {
        let mut lines: Vec<String> = "[package]\nname = \"quark\"\nversion = \"0.2.0\"\n\n[dependencies]\nserde = { version = \"1\", features = [\"derive\"] }"
            .split('\n')
            .map(str::to_owned)
            .collect();
        let mut highlighter = Highlighter::new(Language::Toml);
        let all = |highlighter: &mut Highlighter, lines: &Vec<String>| -> Vec<Vec<Token>> {
            let text_of = |index: usize| lines.get(index).cloned();
            (0..lines.len())
                .map(|index| highlighter.tokens(index, &text_of))
                .collect()
        };
        assert_eq!(
            all(&mut highlighter, &lines),
            highlight(Language::Toml, &lines.join("\n"))
        );
        assert_eq!(
            all(&mut highlighter, &lines),
            highlight(Language::Toml, &lines.join("\n"))
        );
        assert_eq!(
            highlighter.parses, 1,
            "the second pass is answered from the first"
        );
        assert_eq!(highlighter.lexed, 0, "the lexer is not asked");

        // A key that is being typed: the document does not parse cleanly
        // for a moment, and is highlighted all the same.
        lines.insert(3, "edit".to_owned());
        highlighter.edit(3, 0, 1);
        let tokens = all(&mut highlighter, &lines);
        assert_eq!(tokens, highlight(Language::Toml, &lines.join("\n")));
        assert_eq!(tokens[3][0].kind, Property);
        assert_eq!(tokens[5][0].kind, Heading);
        assert_eq!(highlighter.parses, 2);

        // A text that changed without a word about it is noticed by the
        // line that is asked for.
        lines[1] = "name = \"hadron\" # renamed".to_owned();
        let text_of = |index: usize| lines.get(index).cloned();
        assert_eq!(
            highlighter.tokens(1, &text_of),
            highlight(Language::Toml, &lines.join("\n"))[1]
        );
        assert_eq!(highlighter.parses, 3);
        assert!(highlighter.tokens(lines.len() + 2, &text_of).is_empty());

        // Too large to parse: the lexer's, line by line, as before.
        let mut large = Highlighter::new(Language::Yaml);
        let many: Vec<String> = (0..40_000)
            .map(|index| format!("key_{index}: {index}"))
            .collect();
        let text_of = |index: usize| many.get(index).cloned();
        assert_eq!(large.tokens(39_999, &text_of)[0].kind, Property);
        assert_eq!(large.parses, 0);
        assert!(large.lexed >= 40_000);

        // Another language: nothing is parsed.
        let mut rust = Highlighter::new(Language::Rust);
        rust.tokens(0, &|index| (index == 0).then(|| "fn main() {}".to_owned()));
        assert_eq!(rust.parses, 0);
        rust.set_language(Language::Json);
        assert_eq!(
            rust.tokens(0, &|index| (index == 0).then(|| "{\"a\": 1}".to_owned()))[1].kind,
            Property
        );
        assert_eq!(rust.parses, 1);
    }

    #[test]
    fn the_highlighter_agrees_with_a_full_pass_for_parsed_formats() {
        let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
        let pieces: [&[&str]; 3] = [
            &[
                "[table]",
                "key = \"value\"",
                "n = [1, 2.5, true]",
                "# note",
                "d = 1979-05-27",
                "bad = ",
                "s = \"\"\"",
                "\"\"\"",
                "",
            ],
            &[
                "key: value",
                "  nested: [1, two, \"three\"]",
                "- item",
                "text: |",
                "    more",
                "# note",
                "---",
                "? odd",
                "{",
                "",
            ],
            &[
                "{",
                "  \"a\": [1, true, null],",
                "  \"b\": \"c\",",
                "}",
                "// note",
                "[",
                "]",
                "oops",
                "",
            ],
        ];
        for (language, pieces) in [Language::Toml, Language::Yaml, Language::Json]
            .into_iter()
            .zip(pieces)
        {
            let pick = |rng: &mut Rng| pieces[rng.below(pieces.len())].to_owned();
            let mut lines: Vec<String> = (0..12).map(|_| pick(&mut rng)).collect();
            let mut highlighter = Highlighter::new(language);
            for _ in 0..300 {
                let at = rng.below(lines.len());
                match rng.below(3) {
                    0 => {
                        lines[at] = pick(&mut rng);
                        highlighter.edit(at, 1, 1);
                    }
                    1 => {
                        lines.insert(at, pick(&mut rng));
                        highlighter.edit(at, 0, 1);
                    }
                    _ if lines.len() > 3 => {
                        lines.remove(at);
                        highlighter.edit(at, 1, 0);
                    }
                    _ => {}
                }
                let expected = highlight(language, &lines.join("\n"));
                let text_of = |index: usize| lines.get(index).cloned();
                for (index, tokens) in expected.iter().enumerate() {
                    assert_eq!(
                        &highlighter.tokens(index, &text_of),
                        tokens,
                        "{language:?} line {index} of {lines:#?}"
                    );
                }
            }
        }
    }

    #[test]
    fn data_formats() {
        assert_kinds(
            Language::Json,
            "{ \"name\": \"quark\", \"count\": -3.5e2, \"ok\": true, \"none\": null } // note",
            &[
                ("\"name\"", Property),
                ("\"quark\"", Str),
                ("\"count\"", Property),
                ("-3.5e2", Number),
                ("true", Constant),
                ("null", Constant),
                ("// note", Comment),
            ],
        );
        assert_kinds(
            Language::Toml,
            "[package]\nname = \"quark\" # the name\nversion = 1.5\nflags = [true, false]\ntext = \"\"\"multi\nline\"\"\"\nnext = 1",
            &[
                ("[package]", Heading),
                ("name", Property),
                ("\"quark\"", Str),
                ("# the name", Comment),
                ("version", Property),
                ("1.5", Number),
                ("true", Constant),
                ("\"\"\"multi", Str),
                ("line\"\"\"", Str),
                ("next", Property),
                ("1", Number),
            ],
        );
        assert_kinds(
            Language::Yaml,
            "---\nname: quark # note\nitems:\n  - 1\n  - \"two\"\nscript: |\n  echo hi\n  echo there\nok: true",
            &[
                ("---", Meta),
                ("name", Property),
                ("quark", Str),
                ("# note", Comment),
                ("items", Property),
                ("-", ListMarker),
                ("1", Number),
                ("\"two\"", Str),
                ("script", Property),
                ("|", Operator),
                ("echo hi", Str),
                ("echo there", Str),
                ("ok", Property),
                ("true", Constant),
            ],
        );
        assert_kinds(
            Language::Ini,
            "[core]\n; comment\neditor = vim",
            &[
                ("[core]", Heading),
                ("; comment", Comment),
                ("editor", Property),
                ("vim", Str),
            ],
        );
        assert_kinds(
            Language::Diff,
            "--- a/x\n+++ b/x\n@@ -1 +1 @@\n-old\n+new\n same",
            &[
                ("--- a/x", Meta),
                ("+++ b/x", Meta),
                ("@@ -1 +1 @@", Meta),
                ("-old", Deleted),
                ("+new", Inserted),
            ],
        );
        assert_kinds(
            Language::Dockerfile,
            "# build\nFROM rust:1 AS build\nRUN cargo build \\\n    --release\nCOPY [\"a\", \"b\"]",
            &[
                ("# build", Comment),
                ("FROM", Keyword),
                ("AS", Keyword),
                ("RUN", Keyword),
                ("COPY", Keyword),
                ("\"a\"", Str),
            ],
        );
        assert_kinds(
            Language::Makefile,
            "CC := gcc\n.PHONY: clean\nall: main.o\n\t$(CC) -o app main.o # link\ninclude rules.mk",
            &[
                ("CC", Variable),
                (":=", Operator),
                (".PHONY", Keyword),
                ("all", Function),
                ("$(CC)", Variable),
                ("# link", Comment),
                ("include", Keyword),
            ],
        );
    }

    #[test]
    fn markup() {
        assert_kinds(
            Language::Html,
            "<!DOCTYPE html>\n<!-- note\n more --><div class=\"a\" hidden>x &amp; y</div>\n<script>\nconst n = 1; // js\n</script>\n<style>\n.a { color: #fff; }\n</style><p>",
            &[
                ("<!DOCTYPE html>", Meta),
                ("<!-- note", Comment),
                (" more -->", Comment),
                ("div", Tag),
                ("class", AttributeName),
                ("\"a\"", Str),
                ("hidden", AttributeName),
                ("&amp;", StringEscape),
                ("div", Tag),
                ("script", Tag),
                ("const", Keyword),
                ("// js", Comment),
                ("script", Tag),
                ("style", Tag),
                (".a", Type),
                ("color", Property),
                ("#fff", Constant),
                ("style", Tag),
                ("p", Tag),
            ],
        );
        assert_kinds(
            Language::Css,
            "@media (min-width: 40rem) {\n  a:hover > .btn { margin: 0 auto !important; --gap: 4px; color: var(--gap); }\n}\n/* done */",
            &[
                ("@media", Keyword),
                ("40rem", Number),
                ("a", Tag),
                (":hover", Attribute),
                (".btn", Type),
                ("margin", Property),
                ("0", Number),
                ("!important", Keyword),
                ("--gap", Variable),
                ("4px", Number),
                ("var", Function),
                ("/* done */", Comment),
            ],
        );
        assert_kinds(
            Language::Markdown,
            "# Title\n\nSome *emphasis*, **strong**, `code` and [a link](https://x.y).\n\n- item\n1. first\n> quoted\n\n```rust\nfn main() {}\n```\nafter\n\nSetext\n======",
            &[
                ("# Title", Heading),
                ("*emphasis*", Emphasis),
                ("**strong**", Strong),
                ("`code`", InlineCode),
                ("[a link](https://x.y)", Link),
                ("-", ListMarker),
                ("1.", ListMarker),
                (">", Quote),
                ("```rust", Meta),
                ("fn", Keyword),
                ("main", Function),
                ("```", Meta),
                ("======", Heading),
            ],
        );
        // Text after a closed fence is Markdown again.
        let tokens = highlight(Language::Markdown, "```\nlet x = 1;\n```\nfn *not code*");
        assert!(tokens[1].is_empty());
        assert_eq!(tokens[3][0].kind, Emphasis);
        // Front matter.
        let tokens = highlight(Language::Markdown, "---\ntitle: Hi\n---\n# Heading");
        assert_eq!(tokens[1][0].kind, Property);
        assert_eq!(tokens[3][0].kind, Heading);
    }

    #[test]
    fn html_is_rendered_escaped() {
        let line = "if a < b && c > \"d\" { 'e' }";
        let tokens = highlight(Language::Rust, line).remove(0);
        let mut html = String::new();
        line_to_html(line, &tokens, &mut html);
        assert!(
            html.contains("<span class=\"tok-control-keyword\">if</span>"),
            "{html}"
        );
        assert!(
            html.contains("&lt;")
                && html.contains("&amp;&amp;")
                && html.contains("&quot;d&quot;")
                && html.contains("&#39;e&#39;"),
            "{html}"
        );
        // The text content survives.
        let mut text = String::new();
        let mut inside_tag = false;
        for c in html.chars() {
            match c {
                '<' => inside_tag = true,
                '>' => inside_tag = false,
                _ if !inside_tag => text.push(c),
                _ => {}
            }
        }
        let unescaped = text
            .replace("&lt;", "<")
            .replace("&gt;", ">")
            .replace("&quot;", "\"")
            .replace("&#39;", "'")
            .replace("&amp;", "&");
        assert_eq!(unescaped, line);
    }

    #[test]
    fn fence_names() {
        assert_eq!(language_from_fence("rust"), Language::Rust);
        assert_eq!(language_from_fence("RS"), Language::Rust);
        assert_eq!(language_from_fence("python title=\"x\""), Language::Python);
        assert_eq!(language_from_fence("ts {1,3}"), Language::TypeScript);
        assert_eq!(language_from_fence("c++"), Language::Cpp);
        assert_eq!(language_from_fence(""), Language::PlainText);
        assert_eq!(language_from_fence("klingon"), Language::PlainText);
    }

    /// A small deterministic generator (xorshift).
    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }
        fn below(&mut self, bound: usize) -> usize {
            (self.next() % bound.max(1) as u64) as usize
        }
    }

    const ALL: [Language; 23] = [
        Language::Rust,
        Language::Python,
        Language::JavaScript,
        Language::TypeScript,
        Language::Jsx,
        Language::Tsx,
        Language::Json,
        Language::Toml,
        Language::Yaml,
        Language::Markdown,
        Language::Html,
        Language::Css,
        Language::Shell,
        Language::C,
        Language::Cpp,
        Language::Go,
        Language::Sql,
        Language::Xml,
        Language::Diff,
        Language::Dockerfile,
        Language::Makefile,
        Language::Ini,
        Language::PlainText,
    ];

    fn soup(rng: &mut Rng, length: usize) -> String {
        const PIECES: [&str; 48] = [
            "\"", "'", "`", "\\", "/*", "*/", "//", "#", "<", ">", "</", "<!--", "-->", "{", "}",
            "(", ")", "[", "]", "${", "$(", "```", "~~~", "---", "\"\"\"", "'''", "=", ":", ";",
            ",", ".", "-", "+", "@", "!", "&", "|", " ", "\t", "fn", "x1", "é", "日本", "🦀",
            "0x1f", "1.5e3", "r#\"", "<script>",
        ];
        (0..length)
            .map(|_| PIECES[rng.below(PIECES.len())])
            .collect()
    }

    #[test]
    fn any_input_gives_valid_tokens_in_every_language() {
        let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
        for round in 0..300 {
            let lines: Vec<String> = (0..6).map(|_| soup(&mut rng, 1 + round % 24)).collect();
            for language in ALL {
                let mut state = LineState::default();
                for line in &lines {
                    let (tokens, next) = tokenize_line(language, line, &state);
                    let mut previous_end = 0u32;
                    for token in &tokens {
                        assert!(
                            token.start < token.end,
                            "{language:?} {line:?}: empty token {token:?}"
                        );
                        assert!(
                            token.start >= previous_end,
                            "{language:?} {line:?}: overlap at {token:?}"
                        );
                        assert!(
                            token.end as usize <= line.len(),
                            "{language:?} {line:?}: out of bounds {token:?}"
                        );
                        assert!(
                            line.is_char_boundary(token.start as usize)
                                && line.is_char_boundary(token.end as usize),
                            "{language:?} {line:?}: not on a char boundary {token:?}"
                        );
                        previous_end = token.end;
                    }
                    state = next;
                }
            }
        }
    }

    #[test]
    fn the_highlighter_agrees_with_a_full_pass_after_random_edits() {
        let mut rng = Rng(0xD1B5_4A32_D192_ED03);
        for language in [
            Language::Rust,
            Language::Python,
            Language::JavaScript,
            Language::Markdown,
            Language::Html,
            Language::Css,
        ] {
            let mut lines: Vec<String> = (0..40).map(|_| soup(&mut rng, 6)).collect();
            let mut highlighter = Highlighter::new(language);
            for _ in 0..200 {
                let at = rng.below(lines.len());
                match rng.below(3) {
                    0 => {
                        lines[at] = soup(&mut rng, 5);
                        highlighter.edit(at, 1, 1);
                    }
                    1 => {
                        let count = 1 + rng.below(3);
                        for offset in 0..count {
                            lines.insert(at + offset, soup(&mut rng, 4));
                        }
                        highlighter.edit(at, 0, count);
                    }
                    _ if lines.len() > 4 => {
                        let count = (1 + rng.below(3)).min(lines.len() - at);
                        lines.drain(at..at + count);
                        highlighter.edit(at, count, 0);
                    }
                    _ => {}
                }
                let expected = highlight(language, &lines.join("\n"));
                // Ask for a few lines in arbitrary order, then all of them.
                let text_of = |index: usize| lines.get(index).cloned();
                for _ in 0..3 {
                    let probe = rng.below(lines.len());
                    assert_eq!(
                        highlighter.tokens(probe, &text_of),
                        expected[probe],
                        "{language:?} line {probe}"
                    );
                }
                for (index, tokens) in expected.iter().enumerate() {
                    assert_eq!(
                        &highlighter.tokens(index, &text_of),
                        tokens,
                        "{language:?} line {index}"
                    );
                }
                assert!(highlighter.tokens(lines.len() + 3, &text_of).is_empty());
            }
        }
    }

    #[test]
    fn a_one_line_edit_relexes_a_handful_of_lines() {
        let mut lines: Vec<String> = (0..5_000)
            .map(|index| format!("let value_{index} = {index}; // ok"))
            .collect();
        let mut highlighter = Highlighter::new(Language::Rust);
        let last = lines.len() - 1;
        {
            let text_of = |index: usize| lines.get(index).cloned();
            highlighter.tokens(last, &text_of);
        }
        assert!(highlighter.lexed >= lines.len());

        // An ordinary edit in the middle.
        highlighter.lexed = 0;
        lines[2_500] = "let changed = 1;".to_owned();
        highlighter.edit(2_500, 1, 1);
        {
            let text_of = |index: usize| lines.get(index).cloned();
            highlighter.tokens(2_500, &text_of);
            highlighter.tokens(last, &text_of);
        }
        assert!(
            highlighter.lexed <= 4,
            "re-lexed {} lines",
            highlighter.lexed
        );

        // Opening a block comment changes everything below, and closing it
        // changes it back.
        highlighter.lexed = 0;
        lines[10] = "/* open".to_owned();
        highlighter.edit(10, 1, 1);
        {
            let text_of = |index: usize| lines.get(index).cloned();
            assert_eq!(highlighter.tokens(last, &text_of)[0].kind, Comment);
            assert!(highlighter.state_at(last, &text_of).in_string_or_comment());
        }
        assert!(highlighter.lexed > 4_000);
        lines[10] = "/* closed */".to_owned();
        highlighter.edit(10, 1, 1);
        {
            let text_of = |index: usize| lines.get(index).cloned();
            assert_eq!(highlighter.tokens(last, &text_of)[0].kind, Keyword);
            assert!(!highlighter.state_at(20, &text_of).in_string_or_comment());
        }
    }

    #[test]
    fn large_files_are_fast() {
        let text =
            "pub fn example(value: &str) -> Option<usize> { value.find(\"needle\") } // comment\n"
                .repeat(10_000);
        let started = std::time::Instant::now();
        let tokens = highlight(Language::Rust, &text);
        assert_eq!(tokens.len(), 10_001);
        // Generous: this takes a few milliseconds in release builds.
        assert!(started.elapsed().as_secs() < 5);
    }

    /// A document of each parsed format, larger than what is parsed.
    fn large_documents() -> [(Language, String); 3] {
        let toml: String = (0..6_000)
            .map(|index| {
                format!("[package.\"p{index}\"]\nname = \"p{index}\" # c\nfeatures = [\"a\", 1.5, true]\n\n")
            })
            .collect();
        let yaml: String = (0..6_000)
            .map(|index| {
                format!("job_{index}:\n  runs-on: ubuntu # c\n  steps:\n    - run: |\n        echo {index}\n")
            })
            .collect();
        let json = format!(
            "[\n{}\n]",
            (0..6_000)
                .map(|index| format!(
                    "  {{\"id\": {index}, \"name\": \"n\\u00e9\", \"tags\": [true, null]}}"
                ))
                .collect::<Vec<_>>()
                .join(",\n")
        );
        [
            (Language::Toml, toml),
            (Language::Yaml, yaml),
            (Language::Json, json),
        ]
    }

    #[test]
    fn large_parsed_documents_are_fast() {
        for (language, text) in large_documents() {
            // As much of it as is still parsed, cut where an entry ends.
            let entry = match language {
                Language::Toml => "\n[package.",
                Language::Yaml => "\njob_",
                _ => ",\n",
            };
            let cut = text[..parsed::MAX_BYTES - 16].rfind(entry).unwrap_or(0);
            let mut text = text[..cut].to_owned();
            if language == Language::Json {
                text.push_str("\n]");
            }
            assert!(text.len() > parsed::MAX_BYTES / 2, "{language:?} is large");
            let started = std::time::Instant::now();
            let lines = highlight(language, &text);
            let took = started.elapsed();
            assert_eq!(lines.len(), text.split('\n').count());
            assert_eq!(
                Some(&lines),
                parsed::tokens(language, &text).as_ref(),
                "{language:?} was parsed"
            );
            // Generous: a few milliseconds in release builds.
            assert!(took.as_secs() < 5, "{language:?} took {took:?}");
        }
    }

    /// Every way a keystroke can break a document, many times over: the
    /// parsers are other people's, and the promise that nothing here panics
    /// is ours. Slow, so it runs when asked to (`--ignored`), which it is
    /// worth doing when a parser's version changes.
    #[test]
    #[ignore = "a soak test: minutes, not seconds"]
    fn parsers_survive_a_long_soak() {
        let mut rng = Rng(0xA076_1D64_78BD_642F);
        let seeds: [(Language, &str); 3] = [
            (
                Language::Toml,
                "# c\n[a.\"b\"]\nk = \"v\\u00e9\" # c\nd = 1979-05-27T07:32:00Z\nm = \"\"\"\n é \\\n\"\"\"\n[[t]]\nx = { a = [1, 2.0, true], 'q' = '''l''' }\ni = 0x1f\nf = -1e3\n",
            ),
            (
                Language::Json,
                "{\n  // c\n  \"a\": [1, -2.5e3, true, null, \"é\\n\\u00e9\"], /* b */\n  'b': { c: 0x1F, d: +.5, },\n  \"e\": {\"f\": [[], {}]}\n}\n",
            ),
            (
                Language::Yaml,
                "%TAG !e! tag:example.com,2000:\n%YAML 1.2\n--- # c\na: &x [1, \"é\\n\", 'it''s']\n? complex\n: !e!t value\nb: |+2\n    text é\n\nc: >-\n  folded\n  text\nd: *x\ne: {f: ~, g: !!str yes, ? h : i}\nl:\n  - - nested\n    - !<tag:x> v\n  - k: v\n    m: n\n...\n---\nplain\n  more\n",
            ),
        ];
        let alphabet = [
            "\"",
            "'",
            "[",
            "]",
            "{",
            "}",
            ":",
            ": ",
            "- ",
            "? ",
            ",",
            "#",
            " #",
            "\n",
            "\r\n",
            "\\",
            "|",
            ">",
            "&a",
            "*a",
            "!",
            "!!",
            "%",
            "=",
            ".",
            "\t",
            " ",
            "  ",
            "é",
            "\u{feff}",
            "\u{c}",
            "\u{b}",
            "---",
            "...",
            "\"\"\"",
            "'''",
            "0x",
            "1e",
            "-",
            "+",
            "~",
            "<<",
            "\u{2028}",
            "\0",
            "𝄞",
            "                                                                ",
        ];
        for (language, seed) in seeds {
            for round in 0..250_000 {
                let mut text = seed.to_owned();
                for _ in 0..1 + rng.below(6) {
                    let mut at = rng.below(text.len() + 1);
                    while !text.is_char_boundary(at) {
                        at -= 1;
                    }
                    match rng.below(4) {
                        0 => text.insert_str(at, alphabet[rng.below(alphabet.len())]),
                        1 => {
                            let mut end = (at + 1 + rng.below(12)).min(text.len());
                            while !text.is_char_boundary(end) {
                                end += 1;
                            }
                            text.replace_range(at..end, "");
                        }
                        2 => {
                            // A piece of the document, somewhere else.
                            let mut from = rng.below(text.len() + 1);
                            while !text.is_char_boundary(from) {
                                from -= 1;
                            }
                            let mut to = (from + rng.below(24)).min(text.len());
                            while !text.is_char_boundary(to) {
                                to += 1;
                            }
                            let piece = text[from..to].to_owned();
                            text.insert_str(at, &piece);
                        }
                        _ => text.truncate(at),
                    }
                }
                let lines = highlight(language, &text);
                assert_eq!(
                    lines.len(),
                    text.split('\n').count(),
                    "{language:?} round {round}"
                );
                for (line, tokens) in text.split('\n').zip(lines) {
                    let line = line.strip_suffix('\r').unwrap_or(line);
                    let mut end = 0u32;
                    for token in tokens {
                        assert!(
                            token.start >= end
                                && token.start < token.end
                                && token.end as usize <= line.len()
                                && line.is_char_boundary(token.start as usize)
                                && line.is_char_boundary(token.end as usize),
                            "{language:?} round {round}: {token:?} in {line:?} of {text:?}"
                        );
                        end = token.end;
                    }
                }
            }
        }
    }
}
