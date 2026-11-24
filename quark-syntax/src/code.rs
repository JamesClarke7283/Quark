// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! One table-driven lexer for the languages that look like code: Python,
//! JavaScript and TypeScript (with JSX), the C family, Go, SQL and shell.
//!
//! A [`Dialect`] says how comments and strings are written and which words
//! mean what; the scanner below does the rest. It is lexical only: names are
//! classified by the keyword before them, the punctuation after them and
//! their capitalisation.

use quark_protocol::Language;

use crate::{
    scan::{
        Lexer, NumberStyle, case_kind, comment_kind, in_sorted, is_blank, is_ident_continue,
        is_ident_start, is_operator_byte, is_punctuation_byte, lower,
    },
    state::{Frame, LineState, str_flags},
    token::{Token, TokenKind},
};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Backtick {
    None,
    /// JavaScript template literal.
    Template,
    /// Go raw string.
    Raw,
    /// SQL quoted identifier.
    Identifier,
    /// Shell command substitution.
    Command,
}

struct Dialect {
    line_comments: &'static [&'static str],
    block_comments: bool,
    /// Sorted tables.
    keywords: &'static [&'static str],
    control: &'static [&'static str],
    types: &'static [&'static str],
    constants: &'static [&'static str],
    /// Functions and commands that are part of the language.
    builtins: &'static [&'static str],
    /// Words such as `self` and `this`.
    receivers: &'static [&'static str],
    /// Keywords that say what the next identifier is.
    definers: &'static [(&'static str, TokenKind)],
    case_insensitive: bool,
    /// `'…'` is a string rather than a character literal.
    single_quoted_strings: bool,
    backtick: Backtick,
    /// `@name` is a decorator or annotation.
    decorators: bool,
    /// A line starting with `#` is a preprocessor directive.
    preprocessor: bool,
    /// `$name`, `${…}` and `$(…)` are variables.
    dollar: bool,
    /// `/…/` may be a regular expression.
    regex: bool,
    /// `"""…"""` strings and string prefixes (`r"…"`, `f"…"`).
    python_strings: bool,
    jsx: bool,
}

const PYTHON: Dialect = Dialect {
    line_comments: &["#"],
    block_comments: false,
    keywords: &[
        "and", "as", "assert", "async", "class", "def", "del", "from", "global", "import", "in",
        "is", "lambda", "nonlocal", "not", "or", "type", "with",
    ],
    control: &[
        "await", "break", "case", "continue", "elif", "else", "except", "finally", "for", "if",
        "match", "pass", "raise", "return", "try", "while", "yield",
    ],
    types: &[
        "bool",
        "bytearray",
        "bytes",
        "complex",
        "dict",
        "float",
        "frozenset",
        "int",
        "list",
        "object",
        "set",
        "str",
        "tuple",
    ],
    constants: &[
        "Ellipsis",
        "False",
        "None",
        "NotImplemented",
        "True",
        "__debug__",
    ],
    builtins: &[
        "abs",
        "all",
        "any",
        "ascii",
        "bin",
        "breakpoint",
        "callable",
        "chr",
        "classmethod",
        "compile",
        "delattr",
        "dir",
        "divmod",
        "enumerate",
        "eval",
        "exec",
        "filter",
        "format",
        "getattr",
        "globals",
        "hasattr",
        "hash",
        "help",
        "hex",
        "id",
        "input",
        "isinstance",
        "issubclass",
        "iter",
        "len",
        "locals",
        "map",
        "max",
        "min",
        "next",
        "oct",
        "open",
        "ord",
        "pow",
        "print",
        "property",
        "range",
        "repr",
        "reversed",
        "round",
        "setattr",
        "slice",
        "sorted",
        "staticmethod",
        "sum",
        "super",
        "vars",
        "zip",
    ],
    receivers: &["cls", "self"],
    definers: &[
        ("class", TokenKind::Type),
        ("def", TokenKind::Function),
        ("from", TokenKind::Namespace),
        ("import", TokenKind::Namespace),
    ],
    case_insensitive: false,
    single_quoted_strings: true,
    backtick: Backtick::None,
    decorators: true,
    preprocessor: false,
    dollar: false,
    regex: false,
    python_strings: true,
    jsx: false,
};

const JS_KEYWORDS: &[&str] = &[
    "abstract",
    "as",
    "asserts",
    "async",
    "class",
    "const",
    "constructor",
    "debugger",
    "declare",
    "default",
    "delete",
    "enum",
    "export",
    "extends",
    "from",
    "function",
    "get",
    "implements",
    "import",
    "in",
    "infer",
    "instanceof",
    "interface",
    "is",
    "keyof",
    "let",
    "module",
    "namespace",
    "new",
    "of",
    "override",
    "package",
    "private",
    "protected",
    "public",
    "readonly",
    "satisfies",
    "set",
    "static",
    "type",
    "typeof",
    "var",
    "void",
    "with",
];
const JS_CONTROL: &[&str] = &[
    "await", "break", "case", "catch", "continue", "do", "else", "finally", "for", "if", "return",
    "switch", "throw", "try", "while", "yield",
];
const JS_TYPES: &[&str] = &[
    "any",
    "bigint",
    "boolean",
    "never",
    "number",
    "object",
    "string",
    "symbol",
    "undefined",
    "unknown",
];
const JS_DEFINERS: &[(&str, TokenKind)] = &[
    ("class", TokenKind::Type),
    ("enum", TokenKind::Type),
    ("extends", TokenKind::Type),
    ("function", TokenKind::Function),
    ("implements", TokenKind::Type),
    ("interface", TokenKind::Type),
    ("namespace", TokenKind::Namespace),
    ("new", TokenKind::Type),
    ("type", TokenKind::Type),
];

const fn javascript(jsx: bool) -> Dialect {
    Dialect {
        line_comments: &["//"],
        block_comments: true,
        keywords: JS_KEYWORDS,
        control: JS_CONTROL,
        types: JS_TYPES,
        constants: &["Infinity", "NaN", "false", "null", "true"],
        builtins: &["parseFloat", "parseInt", "require"],
        receivers: &["arguments", "globalThis", "super", "this"],
        definers: JS_DEFINERS,
        case_insensitive: false,
        single_quoted_strings: true,
        backtick: Backtick::Template,
        decorators: true,
        preprocessor: false,
        dollar: false,
        regex: true,
        python_strings: false,
        jsx,
    }
}
const JS: Dialect = javascript(false);
const JSX: Dialect = javascript(true);

/// C, C++ and the languages shaped like them (Java, Kotlin, C#, Swift).
const C_FAMILY: Dialect = Dialect {
    line_comments: &["//"],
    block_comments: true,
    keywords: &[
        "abstract",
        "alignas",
        "alignof",
        "as",
        "auto",
        "class",
        "concept",
        "const",
        "consteval",
        "constexpr",
        "constinit",
        "data",
        "decltype",
        "default",
        "delete",
        "enum",
        "explicit",
        "export",
        "extends",
        "extern",
        "final",
        "friend",
        "fun",
        "func",
        "implements",
        "import",
        "in",
        "inline",
        "interface",
        "internal",
        "is",
        "let",
        "mutable",
        "namespace",
        "new",
        "noexcept",
        "object",
        "operator",
        "override",
        "package",
        "private",
        "protected",
        "public",
        "register",
        "requires",
        "restrict",
        "sealed",
        "sizeof",
        "static",
        "static_assert",
        "struct",
        "template",
        "thread_local",
        "typedef",
        "typename",
        "union",
        "using",
        "val",
        "var",
        "virtual",
        "volatile",
    ],
    control: &[
        "break",
        "case",
        "catch",
        "co_await",
        "co_return",
        "co_yield",
        "continue",
        "do",
        "else",
        "finally",
        "for",
        "goto",
        "guard",
        "if",
        "return",
        "switch",
        "throw",
        "try",
        "when",
        "while",
    ],
    types: &[
        "bool", "byte", "char", "char16_t", "char32_t", "char8_t", "double", "float", "int",
        "int16_t", "int32_t", "int64_t", "int8_t", "long", "short", "signed", "size_t", "ssize_t",
        "uint16_t", "uint32_t", "uint64_t", "uint8_t", "unsigned", "void", "wchar_t",
    ],
    constants: &["NULL", "false", "nil", "null", "nullptr", "true"],
    builtins: &[],
    receivers: &["self", "super", "this"],
    definers: &[
        ("class", TokenKind::Type),
        ("enum", TokenKind::Type),
        ("fun", TokenKind::Function),
        ("func", TokenKind::Function),
        ("interface", TokenKind::Type),
        ("namespace", TokenKind::Namespace),
        ("new", TokenKind::Type),
        ("package", TokenKind::Namespace),
        ("struct", TokenKind::Type),
        ("union", TokenKind::Type),
    ],
    case_insensitive: false,
    single_quoted_strings: false,
    backtick: Backtick::None,
    decorators: true,
    preprocessor: true,
    dollar: false,
    regex: false,
    python_strings: false,
    jsx: false,
};

const GO: Dialect = Dialect {
    line_comments: &["//"],
    block_comments: true,
    keywords: &[
        "chan",
        "const",
        "func",
        "import",
        "interface",
        "map",
        "package",
        "struct",
        "type",
        "var",
    ],
    control: &[
        "break",
        "case",
        "continue",
        "default",
        "defer",
        "else",
        "fallthrough",
        "for",
        "go",
        "goto",
        "if",
        "range",
        "return",
        "select",
        "switch",
    ],
    types: &[
        "any",
        "bool",
        "byte",
        "complex128",
        "complex64",
        "error",
        "float32",
        "float64",
        "int",
        "int16",
        "int32",
        "int64",
        "int8",
        "rune",
        "string",
        "uint",
        "uint16",
        "uint32",
        "uint64",
        "uint8",
        "uintptr",
    ],
    constants: &["false", "iota", "nil", "true"],
    builtins: &[
        "append", "cap", "clear", "close", "complex", "copy", "delete", "imag", "len", "make",
        "max", "min", "new", "panic", "print", "println", "real", "recover",
    ],
    receivers: &[],
    definers: &[
        ("func", TokenKind::Function),
        ("package", TokenKind::Namespace),
        ("type", TokenKind::Type),
    ],
    case_insensitive: false,
    single_quoted_strings: false,
    backtick: Backtick::Raw,
    decorators: false,
    preprocessor: false,
    dollar: false,
    regex: false,
    python_strings: false,
    jsx: false,
};

const SQL: Dialect = Dialect {
    line_comments: &["--"],
    block_comments: true,
    keywords: &[
        "add",
        "all",
        "alter",
        "and",
        "any",
        "as",
        "asc",
        "between",
        "by",
        "cascade",
        "check",
        "column",
        "commit",
        "constraint",
        "create",
        "cross",
        "database",
        "default",
        "delete",
        "desc",
        "distinct",
        "drop",
        "exists",
        "foreign",
        "from",
        "full",
        "grant",
        "group",
        "having",
        "in",
        "index",
        "inner",
        "insert",
        "intersect",
        "into",
        "is",
        "join",
        "key",
        "left",
        "like",
        "limit",
        "not",
        "offset",
        "on",
        "or",
        "order",
        "outer",
        "primary",
        "references",
        "returning",
        "revoke",
        "right",
        "rollback",
        "schema",
        "select",
        "set",
        "table",
        "transaction",
        "trigger",
        "truncate",
        "union",
        "unique",
        "update",
        "using",
        "values",
        "view",
        "where",
        "with",
    ],
    control: &[
        "begin", "case", "else", "end", "if", "loop", "return", "then", "when", "while",
    ],
    types: &[
        "bigint",
        "blob",
        "boolean",
        "char",
        "date",
        "datetime",
        "decimal",
        "double",
        "float",
        "int",
        "integer",
        "json",
        "jsonb",
        "numeric",
        "real",
        "serial",
        "smallint",
        "text",
        "time",
        "timestamp",
        "uuid",
        "varchar",
    ],
    constants: &["false", "null", "true"],
    builtins: &[
        "avg",
        "coalesce",
        "concat",
        "count",
        "length",
        "lower",
        "max",
        "min",
        "now",
        "nullif",
        "round",
        "substring",
        "sum",
        "trim",
        "upper",
    ],
    receivers: &[],
    definers: &[],
    case_insensitive: true,
    single_quoted_strings: true,
    backtick: Backtick::Identifier,
    decorators: false,
    preprocessor: false,
    dollar: false,
    regex: false,
    python_strings: false,
    jsx: false,
};

const SHELL: Dialect = Dialect {
    line_comments: &["#"],
    block_comments: false,
    keywords: &[
        "declare", "export", "function", "in", "local", "readonly", "typeset", "unset",
    ],
    control: &[
        "break", "case", "continue", "do", "done", "elif", "else", "esac", "exit", "fi", "for",
        "if", "return", "select", "then", "until", "while",
    ],
    types: &[],
    constants: &[],
    builtins: &[
        "alias", "bg", "cat", "cd", "command", "cp", "echo", "eval", "exec", "false", "fg",
        "getopts", "grep", "kill", "ls", "mkdir", "mv", "popd", "printf", "pushd", "pwd", "read",
        "rm", "sed", "set", "shift", "source", "test", "trap", "true", "type", "ulimit", "umask",
        "wait",
    ],
    receivers: &[],
    definers: &[("function", TokenKind::Function)],
    case_insensitive: false,
    single_quoted_strings: true,
    backtick: Backtick::Command,
    decorators: false,
    preprocessor: false,
    dollar: true,
    regex: false,
    python_strings: false,
    jsx: false,
};

fn dialect(language: Language) -> &'static Dialect {
    match language {
        Language::Python => &PYTHON,
        Language::Jsx | Language::Tsx => &JSX,
        Language::Go => &GO,
        Language::Sql => &SQL,
        Language::Shell => &SHELL,
        Language::C | Language::Cpp => &C_FAMILY,
        _ => &JS,
    }
}

/// Tokenize one line of a code-like language.
pub(crate) fn lex(lx: &mut Lexer<'_>) {
    let dialect = dialect(lx.lang);
    match lx.top() {
        None => {}
        Some(Frame::BlockComment { depth, doc }) => lx.resume_block_comment(depth, doc, false),
        Some(Frame::Str { quote, flags }) => {
            if lx.quoted(lx.pos, quote, TokenKind::String, flags) {
                lx.pop();
            }
        }
        Some(Frame::JsTemplate { braces: 0 }) => {
            if template_text(lx) {
                lx.pop();
            }
        }
        Some(Frame::JsTemplate { braces }) => {
            // Inside `${ … }` that began on an earlier line.
            match closing_brace(lx, lx.pos, braces) {
                Ok(end) => {
                    fragment(lx, lx.pos, end);
                    lx.emit(end, end + 1, TokenKind::StringEscape);
                    lx.pos = end + 1;
                    lx.set_top(Frame::JsTemplate { braces: 0 });
                    if template_text(lx) {
                        lx.pop();
                    }
                }
                Err(open) => {
                    lx.set_top(Frame::JsTemplate { braces: open });
                    let end = lx.len();
                    fragment(lx, lx.pos, end);
                    lx.pos = end;
                    return;
                }
            }
        }
        Some(_) => lx.truncate(lx.base),
    }
    code(lx, dialect);
}

/// Lex `start..end` as code of the same language with a scratch state, for
/// expressions embedded in strings and markup.
fn fragment(lx: &mut Lexer<'_>, start: usize, end: usize) {
    if start >= end {
        return;
    }
    let lang = lx.lang;
    let mut tokens = Vec::new();
    let mut state = LineState::default();
    {
        let mut inner = Lexer::new(lang, lx.text(start, end), 0, &mut state, 0, &mut tokens);
        code(&mut inner, dialect(lang));
    }
    for Token {
        start: from,
        end: to,
        kind,
    } in tokens
    {
        lx.emit(start + from as usize, start + to as usize, kind);
    }
}

/// The index of the `}` that closes `open` braces, scanning from `from` and
/// skipping string literals; `Err` with the number still open when the line
/// ends first.
fn closing_brace(lx: &Lexer<'_>, from: usize, open: u16) -> Result<usize, u16> {
    let mut depth = open;
    let mut index = from;
    while index < lx.len() {
        match lx.byte(index) {
            b'{' => depth = depth.saturating_add(1),
            b'}' => {
                depth -= 1;
                if depth == 0 {
                    return Ok(index);
                }
            }
            quote @ (b'"' | b'\'') => {
                index += 1;
                while index < lx.len() && lx.byte(index) != quote {
                    if lx.byte(index) == b'\\' {
                        index += 1;
                    }
                    index += 1;
                }
            }
            _ => {}
        }
        index += 1;
    }
    Err(depth.max(1))
}

/// The text of a template literal from the cursor; returns whether it closed.
/// A substitution that does not close on this line leaves its frame updated.
fn template_text(lx: &mut Lexer<'_>) -> bool {
    let mut segment = lx.pos;
    loop {
        lx.eat_while(|b| b != b'`' && b != b'\\' && b != b'$');
        if lx.at_end() {
            lx.emit(segment, lx.pos, TokenKind::String);
            return false;
        }
        match lx.peek() {
            b'`' => {
                lx.pos += 1;
                lx.emit(segment, lx.pos, TokenKind::String);
                return true;
            }
            b'\\' => {
                lx.emit(segment, lx.pos, TokenKind::String);
                lx.escape();
                segment = lx.pos;
            }
            _ if lx.peek_at(1) == b'{' => {
                lx.emit(segment, lx.pos, TokenKind::String);
                lx.emit(lx.pos, lx.pos + 2, TokenKind::StringEscape);
                lx.pos += 2;
                match closing_brace(lx, lx.pos, 1) {
                    Ok(end) => {
                        fragment(lx, lx.pos, end);
                        lx.emit(end, end + 1, TokenKind::StringEscape);
                        lx.pos = end + 1;
                        segment = lx.pos;
                    }
                    Err(open) => {
                        let end = lx.len();
                        fragment(lx, lx.pos, end);
                        lx.pos = end;
                        // Remember that we are inside the substitution.
                        match lx.top() {
                            Some(Frame::JsTemplate { .. }) => {
                                lx.set_top(Frame::JsTemplate { braces: open })
                            }
                            _ => {
                                lx.push(Frame::JsTemplate { braces: open });
                            }
                        }
                        return false;
                    }
                }
            }
            _ => lx.pos += 1,
        }
    }
}

/// A Python string whose prefix starts at `start` and whose quote is at the
/// cursor.
fn python_string(lx: &mut Lexer<'_>, start: usize) {
    let prefix = lx.text(start, lx.pos).to_ascii_lowercase();
    let raw = prefix.contains('r');
    let format = prefix.contains('f') || prefix.contains('t');
    let quote = lx.peek();
    let triple = lx.peek_at(1) == quote && lx.peek_at(2) == quote;
    let mut flags = if raw { 0 } else { str_flags::ESCAPES };
    if triple {
        flags |= str_flags::TRIPLE;
        lx.pos += 3;
    } else {
        lx.pos += 1;
    }
    let closed = if format {
        format_string(lx, start, quote, triple, raw)
    } else {
        lx.quoted(start, quote, TokenKind::String, flags)
    };
    if !closed && triple {
        lx.push(Frame::Str { quote, flags });
    }
}

/// The body of an f-string: text with `{expression}` fields.
fn format_string(lx: &mut Lexer<'_>, start: usize, quote: u8, triple: bool, raw: bool) -> bool {
    let mut segment = start;
    loop {
        lx.eat_while(|b| b != quote && b != b'{' && b != b'}' && (raw || b != b'\\'));
        if lx.at_end() {
            lx.emit(segment, lx.pos, TokenKind::String);
            return false;
        }
        match lx.peek() {
            b'\\' => {
                lx.emit(segment, lx.pos, TokenKind::String);
                lx.escape();
                segment = lx.pos;
            }
            brace @ (b'{' | b'}') if lx.peek_at(1) == brace => {
                lx.emit(segment, lx.pos, TokenKind::String);
                lx.emit(lx.pos, lx.pos + 2, TokenKind::StringEscape);
                lx.pos += 2;
                segment = lx.pos;
            }
            b'{' => {
                lx.emit(segment, lx.pos, TokenKind::String);
                lx.emit_byte(TokenKind::StringEscape);
                // The field ends at its brace, or at the string's quote.
                let mut end = lx.pos;
                let mut depth = 1u16;
                while end < lx.len() {
                    match lx.byte(end) {
                        b'{' | b'[' | b'(' => depth += 1,
                        b'}' if depth == 1 => break,
                        b'}' | b']' | b')' => depth = depth.saturating_sub(1).max(1),
                        b if b == quote && depth == 1 => break,
                        _ => {}
                    }
                    end += 1;
                }
                fragment(lx, lx.pos, end);
                lx.pos = end;
                if lx.peek() == b'}' {
                    lx.emit_byte(TokenKind::StringEscape);
                }
                segment = lx.pos;
            }
            b'}' => lx.pos += 1,
            _ => {
                // The quote.
                if triple {
                    if lx.peek_at(1) == quote && lx.peek_at(2) == quote {
                        lx.pos += 3;
                        lx.emit(segment, lx.pos, TokenKind::String);
                        return true;
                    }
                    lx.pos += 1;
                } else {
                    lx.pos += 1;
                    lx.emit(segment, lx.pos, TokenKind::String);
                    return true;
                }
            }
        }
    }
}

/// A regular-expression literal whose `/` is at the cursor, if the rest of
/// the line has its end. Returns whether one was emitted.
fn regex(lx: &mut Lexer<'_>) -> bool {
    let start = lx.pos;
    let mut index = start + 1;
    let mut in_class = false;
    loop {
        match lx.byte(index) {
            0 if index >= lx.len() => return false,
            b'\\' => index += 1,
            b'[' => in_class = true,
            b']' => in_class = false,
            b'/' if !in_class => break,
            _ => {}
        }
        index += 1;
    }
    if index == start + 1 {
        return false;
    }
    index += 1;
    while lx.byte(index).is_ascii_alphabetic() {
        index += 1;
    }
    lx.pos = index.min(lx.len());
    lx.emit(start, lx.pos, TokenKind::Regex);
    true
}

/// A JSX tag whose `<` is at the cursor. Returns whether it was one.
fn jsx_tag(lx: &mut Lexer<'_>) -> bool {
    let start = lx.pos;
    let mut index = start + 1;
    if lx.byte(index) == b'/' {
        index += 1;
    }
    let name_start = index;
    if !(is_ident_start(lx.byte(index)) || lx.byte(index) == b'>') {
        return false;
    }
    while is_ident_continue(lx.byte(index)) || matches!(lx.byte(index), b'.' | b'-' | b':') {
        index += 1;
    }
    // `a < b` and `x<y` in ordinary code: a tag name is followed by a space,
    // `>` or `/`.
    if !matches!(lx.byte(index), b' ' | b'\t' | b'>' | b'/' | 0) {
        return false;
    }
    lx.emit(start, name_start, TokenKind::Punctuation);
    lx.emit(name_start, index, TokenKind::Tag);
    lx.pos = index;
    loop {
        lx.skip_blanks();
        if lx.at_end() {
            return true;
        }
        match lx.peek() {
            b'>' => {
                lx.emit_byte(TokenKind::Punctuation);
                return true;
            }
            b'/' if lx.peek_at(1) == b'>' => {
                lx.emit(lx.pos, lx.pos + 2, TokenKind::Punctuation);
                lx.pos += 2;
                return true;
            }
            b'=' => lx.emit_byte(TokenKind::Operator),
            quote @ (b'"' | b'\'') => {
                let from = lx.pos;
                lx.pos += 1;
                lx.quoted(from, quote, TokenKind::String, 0);
            }
            b'{' => {
                lx.emit_byte(TokenKind::Punctuation);
                match closing_brace(lx, lx.pos, 1) {
                    Ok(end) => {
                        fragment(lx, lx.pos, end);
                        lx.pos = end;
                        lx.emit_byte(TokenKind::Punctuation);
                    }
                    Err(_) => {
                        let end = lx.len();
                        fragment(lx, lx.pos, end);
                        lx.pos = end;
                        return true;
                    }
                }
            }
            c if is_ident_start(c) => {
                let from = lx.pos;
                lx.eat_while(|b| is_ident_continue(b) || b == b'-' || b == b':');
                lx.emit_from(from, TokenKind::AttributeName);
            }
            _ => lx.bump_char(),
        }
    }
}

fn code(lx: &mut Lexer<'_>, dialect: &Dialect) {
    // What the keyword before an identifier says the identifier is.
    let mut expect: Option<TokenKind> = None;
    // Whether the previous token was a value, which decides what `/` and
    // `<` mean.
    let mut after_value = false;
    // Whether a command may start here (shell).
    let mut command_start = true;

    if dialect.preprocessor && lx.pos == 0 {
        let (first, byte) = lx.next_non_blank(0);
        if byte == b'#' {
            lx.pos = first;
            // The directive, up to a trailing comment.
            let end = lx
                .src
                .find("//")
                .or_else(|| lx.src.find("/*"))
                .unwrap_or(lx.len());
            lx.emit(first, end, TokenKind::Macro);
            lx.pos = end;
        }
    }

    while !lx.at_end() {
        let c = lx.peek();
        if is_blank(c) {
            lx.skip_blanks();
            continue;
        }
        if dialect
            .line_comments
            .iter()
            .any(|marker| lx.looking_at(marker))
        {
            // In shell, `#` only starts a comment at the start of a word.
            let allowed = !dialect.dollar
                || lx.pos == 0
                || matches!(lx.byte(lx.pos - 1), b' ' | b'\t' | b';');
            if allowed {
                let doc = !dialect.dollar && (lx.looking_at("///") || lx.looking_at("//!"));
                lx.emit_rest(comment_kind(doc));
                break;
            }
        }
        if dialect.block_comments && c == b'/' && lx.peek_at(1) == b'*' {
            let doc = lx.peek_at(2) == b'*' && !matches!(lx.peek_at(3), b'*' | b'/');
            lx.open_block_comment(doc, false);
            continue;
        }

        if is_ident_start(c) {
            let start = lx.pos;
            let word = lx.eat_ident();
            // Python string prefixes: r"…", b'…', f"…".
            if dialect.python_strings && word.len() <= 2 && matches!(lx.peek(), b'"' | b'\'') {
                let lowered = word.to_ascii_lowercase();
                if lowered
                    .bytes()
                    .all(|b| matches!(b, b'r' | b'b' | b'f' | b'u' | b't'))
                {
                    python_string(lx, start);
                    after_value = true;
                    expect = None;
                    continue;
                }
            }
            let kind = classify(lx, dialect, word, start, expect.take(), command_start);
            expect = dialect
                .definers
                .iter()
                .find(|(keyword, _)| *keyword == word)
                .map(|(_, kind)| *kind);
            if let Some(kind) = kind {
                lx.emit(start, lx.pos, kind);
            }
            after_value = !matches!(kind, Some(TokenKind::Keyword | TokenKind::ControlKeyword));
            command_start = dialect.dollar && matches!(kind, Some(TokenKind::ControlKeyword));
            continue;
        }

        expect = None;
        command_start = false;
        match c {
            b'"' => {
                let start = lx.pos;
                if dialect.python_strings {
                    python_string(lx, start);
                } else {
                    lx.pos += 1;
                    let mut flags = str_flags::ESCAPES;
                    if dialect.dollar {
                        flags |= str_flags::INTERPOLATED;
                    }
                    if dialect.case_insensitive {
                        // SQL: a quoted identifier.
                        lx.quoted(start, b'"', TokenKind::Property, str_flags::DOUBLED);
                    } else {
                        lx.quoted(start, b'"', TokenKind::String, flags);
                    }
                }
                after_value = true;
            }
            b'\'' => {
                let start = lx.pos;
                if dialect.python_strings {
                    python_string(lx, start);
                } else if dialect.single_quoted_strings {
                    lx.pos += 1;
                    let flags = if dialect.case_insensitive {
                        str_flags::DOUBLED
                    } else if dialect.dollar {
                        0
                    } else {
                        str_flags::ESCAPES
                    };
                    lx.quoted(start, b'\'', TokenKind::String, flags);
                } else {
                    // A character literal: 'a', '\n', '\u{1F600}'.
                    lx.pos += 1;
                    lx.quoted(start, b'\'', TokenKind::String, str_flags::ESCAPES);
                }
                after_value = true;
            }
            b'`' if dialect.backtick != Backtick::None => {
                let start = lx.pos;
                lx.pos += 1;
                match dialect.backtick {
                    Backtick::Template => {
                        // The opening quote belongs to the first segment.
                        lx.emit(start, lx.pos, TokenKind::String);
                        let depth = lx.stack_len();
                        if !template_text(lx) && lx.stack_len() == depth {
                            lx.push(Frame::JsTemplate { braces: 0 });
                        }
                    }
                    Backtick::Raw => {
                        if !lx.quoted(start, b'`', TokenKind::String, 0) {
                            lx.push(Frame::Str {
                                quote: b'`',
                                flags: 0,
                            });
                        }
                    }
                    Backtick::Identifier => {
                        lx.quoted(start, b'`', TokenKind::Property, 0);
                    }
                    Backtick::Command | Backtick::None => {
                        lx.quoted(start, b'`', TokenKind::StringEscape, 0);
                    }
                }
                after_value = true;
            }
            b'0'..=b'9' => {
                lx.number(NumberStyle::default());
                after_value = true;
            }
            b'.' if lx.peek_at(1).is_ascii_digit() => {
                lx.number(NumberStyle::default());
                after_value = true;
            }
            b'@' if dialect.decorators && is_ident_start(lx.peek_at(1)) => {
                let start = lx.pos;
                lx.pos += 1;
                lx.eat_while(|b| is_ident_continue(b) || b == b'.');
                lx.emit_from(start, TokenKind::Attribute);
                after_value = true;
            }
            b'$' if dialect.dollar => {
                let start = lx.pos;
                let end = lx.interpolation_end(start);
                if end > start {
                    lx.pos = end;
                } else if lx.peek_at(1) == b'(' {
                    // `$(command)`: colour the opener, lex the command.
                    lx.pos += 2;
                    command_start = true;
                } else {
                    // `$?`, `$@`, `$1` …
                    lx.pos += 1;
                    if !lx.at_end() && !is_blank(lx.peek()) {
                        lx.bump_char();
                    }
                }
                lx.emit_from(start, TokenKind::Variable);
                after_value = true;
            }
            b'/' if dialect.regex && !after_value && regex(lx) => after_value = true,
            b'<' if dialect.jsx
                && (!after_value || (lx.peek_at(1) == b'/' && is_ident_start(lx.peek_at(2))))
                && jsx_tag(lx) =>
            {
                after_value = false;
            }
            b'-' if dialect.dollar && (is_ident_start(lx.peek_at(1)) || lx.peek_at(1) == b'-') => {
                // A command-line option: leave it uncoloured.
                lx.eat_while(|b| {
                    !is_blank(b) && b != b';' && b != b')' && b != b'|' && b != b'=' && b < 0x80
                });
                after_value = true;
            }
            _ if is_operator_byte(c) => {
                lx.operator_run();
                after_value = false;
                command_start = dialect.dollar;
            }
            b')' | b']' | b'}' => {
                lx.emit_byte(TokenKind::Punctuation);
                after_value = true;
            }
            _ if is_punctuation_byte(c) => {
                lx.emit_byte(TokenKind::Punctuation);
                after_value = false;
                command_start = dialect.dollar && matches!(c, b';' | b'(' | b'{');
            }
            _ => {
                lx.bump_char();
                after_value = true;
            }
        }
    }
}

/// What an identifier is. The cursor is just past it.
fn classify(
    lx: &Lexer<'_>,
    dialect: &Dialect,
    word: &str,
    start: usize,
    expected: Option<TokenKind>,
    command_start: bool,
) -> Option<TokenKind> {
    let mut buffer = [0u8; 32];
    let lookup = if dialect.case_insensitive {
        lower(word, &mut buffer).unwrap_or(word)
    } else {
        word
    };
    let after_dot =
        start > 0 && lx.byte(start - 1) == b'.' && !(start > 1 && lx.byte(start - 2) == b'.');
    let (next_index, next) = lx.next_non_blank(lx.pos);
    let called = next == b'(';

    if !after_dot {
        if in_sorted(dialect.control, lookup) {
            // Python's soft keywords are keywords only where a statement
            // starts and a block follows: `match x:` but not `match = 3`.
            if matches!(lookup, "match" | "case") && dialect.python_strings {
                let code = lx.src.split('#').next().unwrap_or(lx.src).trim_end();
                if !lx.src[..start].trim().is_empty()
                    || !code.ends_with(':')
                    || matches!(next, b'=' | b'.' | b',')
                {
                    return None;
                }
            }
            return Some(TokenKind::ControlKeyword);
        }
        if in_sorted(dialect.keywords, lookup) {
            if lookup == "type"
                && dialect.python_strings
                && (!lx.src[..start].trim().is_empty() || !is_ident_start(next))
            {
                return if called {
                    Some(TokenKind::Function)
                } else {
                    None
                };
            }
            // Contextual keywords used as names: `get(…)`, `type = …`.
            let contextual = matches!(
                lookup,
                "get" | "set" | "type" | "of" | "from" | "as" | "is" | "module" | "package"
            );
            if contextual
                && !dialect.case_insensitive
                && (called || matches!(next, b'=' | b':' | b',' | b')' | b'.' | b';'))
            {
                return if called {
                    Some(TokenKind::Function)
                } else {
                    None
                };
            }
            return Some(TokenKind::Keyword);
        }
        if in_sorted(dialect.constants, lookup) {
            return Some(TokenKind::Constant);
        }
        if in_sorted(dialect.receivers, lookup) {
            return Some(TokenKind::Variable);
        }
        if let Some(kind) = expected {
            return Some(kind);
        }
        if in_sorted(dialect.types, lookup) {
            return Some(TokenKind::Type);
        }
        if in_sorted(dialect.builtins, lookup) && (called || (dialect.dollar && command_start)) {
            return Some(TokenKind::Function);
        }
    }
    if dialect.dollar {
        // `name=value` and `name() {`.
        return match next {
            b'=' if next_index == lx.pos => Some(TokenKind::Variable),
            b'(' if next_index == lx.pos && lx.byte(next_index + 1) == b')' => {
                Some(TokenKind::Function)
            }
            _ => None,
        };
    }
    if called {
        return Some(match case_kind(word) {
            Some(TokenKind::Type) if !after_dot => TokenKind::Type,
            _ => TokenKind::Function,
        });
    }
    if next == b':' && lx.byte(next_index + 1) == b':' {
        return Some(TokenKind::Namespace);
    }
    if after_dot {
        return Some(match case_kind(word) {
            Some(TokenKind::Constant) => TokenKind::Constant,
            _ => TokenKind::Property,
        });
    }
    case_kind(word)
}
