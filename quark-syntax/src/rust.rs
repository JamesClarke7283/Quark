// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! Rust.

use crate::scan::{
    Lexer, NumberStyle, case_kind, comment_kind, in_sorted, is_blank, is_ident_continue,
    is_ident_start, is_operator_byte, is_punctuation_byte,
};
use crate::state::{Frame, str_flags};
use crate::token::TokenKind;

/// Keywords that steer control flow.
pub(crate) const CONTROL: &[&str] = &[
    "await", "break", "continue", "else", "for", "if", "in", "loop", "match", "return", "try",
    "while", "yield",
];

/// Every other strict or reserved keyword.
pub(crate) const KEYWORDS: &[&str] = &[
    "abstract", "as", "async", "become", "box", "const", "crate", "do", "dyn", "enum", "extern",
    "final", "fn", "gen", "impl", "let", "macro", "mod", "move", "mut", "override", "priv", "pub",
    "ref", "static", "struct", "super", "trait", "type", "typeof", "unsafe", "unsized", "use",
    "virtual", "where",
];

/// The primitive types.
pub(crate) const PRIMITIVES: &[&str] = &[
    "bool", "char", "f128", "f16", "f32", "f64", "i128", "i16", "i32", "i64", "i8", "isize", "str",
    "u128", "u16", "u32", "u64", "u8", "usize",
];

/// What the keyword just before an identifier says the identifier is.
#[derive(Clone, Copy, PartialEq, Eq, Default)]
enum Expect {
    #[default]
    Nothing,
    Function,
    Type,
    Namespace,
    Macro,
    Label,
}

/// Tokenize one line of Rust.
pub(crate) fn lex(lx: &mut Lexer<'_>) {
    match lx.top() {
        None => {}
        Some(Frame::BlockComment { depth, doc }) => lx.resume_block_comment(depth, doc, true),
        Some(Frame::Str { .. }) => {
            if lx.quoted(lx.pos, b'"', TokenKind::String, str_flags::ESCAPES) {
                lx.pop();
            }
        }
        Some(Frame::RawStr { hashes }) => {
            if raw_string_body(lx, lx.pos, hashes) {
                lx.pop();
            }
        }
        Some(Frame::RustAttr { depth, string }) => attribute(lx, lx.pos, depth, string, true),
        Some(_) => lx.truncate(lx.base),
    }
    code(lx);
}

fn code(lx: &mut Lexer<'_>) {
    let mut expect = Expect::Nothing;
    while !lx.at_end() {
        let c = lx.peek();
        if is_blank(c) {
            lx.skip_blanks();
            continue;
        }
        if is_ident_start(c) {
            word(lx, &mut expect);
            continue;
        }
        let expected = std::mem::take(&mut expect);
        match c {
            b'/' if lx.peek_at(1) == b'/' => {
                let doc = match lx.peek_at(2) {
                    b'/' => lx.peek_at(3) != b'/',
                    b'!' => true,
                    _ => false,
                };
                lx.emit_rest(comment_kind(doc));
            }
            b'/' if lx.peek_at(1) == b'*' => {
                let doc = match lx.peek_at(2) {
                    b'*' => !matches!(lx.peek_at(3), b'*' | b'/'),
                    b'!' => true,
                    _ => false,
                };
                lx.open_block_comment(doc, true);
            }
            b'"' => string(lx, lx.pos),
            b'\'' => quote(lx, expected),
            b'#' => hash(lx),
            b'0'..=b'9' => lx.number(NumberStyle::default()),
            b'.' => dot(lx),
            b'$' if is_ident_start(lx.peek_at(1)) => {
                // A macro_rules metavariable.
                let start = lx.pos;
                lx.pos += 1;
                lx.eat_ident();
                lx.emit_from(start, TokenKind::Variable);
            }
            b'@' => lx.emit_byte(TokenKind::Operator),
            _ if is_operator_byte(c) => lx.operator_run(),
            _ if is_punctuation_byte(c) || c == b'$' => lx.emit_byte(TokenKind::Punctuation),
            _ => lx.bump_char(),
        }
    }
}

/// A string literal whose opening quote is at the cursor; the token starts at
/// `start` (which differs for `b"…"` and `c"…"`).
fn string(lx: &mut Lexer<'_>, start: usize) {
    lx.pos += 1;
    if !lx.quoted(start, b'"', TokenKind::String, str_flags::ESCAPES) {
        lx.push(Frame::Str {
            quote: b'"',
            flags: str_flags::ESCAPES,
        });
    }
}

/// Scan a raw string up to `"` followed by `hashes` hash signs. Returns
/// whether it closed on this line.
fn raw_string_body(lx: &mut Lexer<'_>, start: usize, hashes: u8) -> bool {
    let hashes = usize::from(hashes);
    loop {
        lx.eat_while(|b| b != b'"');
        if lx.at_end() {
            lx.emit_from(start, TokenKind::String);
            return false;
        }
        lx.pos += 1;
        if (0..hashes).all(|i| lx.peek_at(i) == b'#') {
            lx.pos += hashes;
            lx.emit_from(start, TokenKind::String);
            return true;
        }
    }
}

/// Try the literals that start like an identifier: `b'x'`, `b"…"`, `c"…"`,
/// `r"…"`, `r#"…"#`, `br"…"`, `cr#"…"#`.
fn prefixed_literal(lx: &mut Lexer<'_>) -> bool {
    let start = lx.pos;
    let first = lx.peek();
    let after_prefix = if matches!(first, b'b' | b'c') {
        start + 1
    } else {
        start
    };
    match lx.byte(after_prefix) {
        b'"' if after_prefix > start => {
            lx.pos = after_prefix;
            string(lx, start);
            true
        }
        b'\'' if first == b'b' && after_prefix > start => {
            lx.pos = after_prefix;
            if char_literal(lx, start) {
                true
            } else {
                lx.pos = start;
                false
            }
        }
        b'r' => {
            let mut quote = after_prefix + 1;
            while lx.byte(quote) == b'#' {
                quote += 1;
            }
            if lx.byte(quote) != b'"' {
                return false;
            }
            let hashes = (quote - after_prefix - 1).min(255) as u8;
            lx.pos = quote + 1;
            if !raw_string_body(lx, start, hashes) {
                lx.push(Frame::RawStr { hashes });
            }
            true
        }
        _ => false,
    }
}

/// Try a character literal whose opening quote is at the cursor; the token
/// starts at `start`. Leaves the cursor alone when it is not one.
fn char_literal(lx: &mut Lexer<'_>, start: usize) -> bool {
    let quote = lx.pos;
    match lx.byte(quote + 1) {
        b'\\' => {
            lx.emit(start, quote + 1, TokenKind::String);
            lx.pos = quote + 1;
            lx.escape();
            if lx.peek() == b'\'' {
                lx.emit_byte(TokenKind::String);
            }
            true
        }
        b'\'' => false,
        _ if quote + 1 >= lx.len() => false,
        _ => {
            // One character, then the closing quote.
            let mut close = quote + 2;
            while (0x80..0xC0).contains(&lx.byte(close)) {
                close += 1;
            }
            if lx.byte(close) != b'\'' {
                return false;
            }
            lx.pos = close + 1;
            lx.emit_from(start, TokenKind::String);
            true
        }
    }
}

/// `'`: a character literal, a lifetime or a loop label.
fn quote(lx: &mut Lexer<'_>, expected: Expect) {
    let start = lx.pos;
    if char_literal(lx, start) {
        return;
    }
    if !is_ident_start(lx.peek_at(1)) {
        lx.pos += 1;
        return;
    }
    lx.pos += 1;
    lx.eat_ident();
    let label = expected == Expect::Label || labels_a_block(lx);
    lx.emit_from(
        start,
        if label {
            TokenKind::Label
        } else {
            TokenKind::Lifetime
        },
    );
}

/// True when the lifetime just scanned is followed by `: loop`, `: while`,
/// `: for` or `: {`, which makes it a label rather than a bounded lifetime.
fn labels_a_block(lx: &Lexer<'_>) -> bool {
    let (colon, c) = lx.next_non_blank(lx.pos);
    if c != b':' || lx.byte(colon + 1) == b':' {
        return false;
    }
    let (at, c) = lx.next_non_blank(colon + 1);
    c == b'{'
        || ["loop", "while", "for"]
            .iter()
            .any(|kw| lx.starts_with_at(at, kw) && !is_ident_continue(lx.byte(at + kw.len())))
}

/// `#`: an attribute, a shebang or plain punctuation.
fn hash(lx: &mut Lexer<'_>) {
    let start = lx.pos;
    let bang = lx.peek_at(1) == b'!';
    if lx.byte(start + 1 + usize::from(bang)) == b'[' {
        lx.pos = start + 1 + usize::from(bang);
        attribute(lx, start, 0, 0, false);
    } else if bang && start == 0 && lx.peek_at(2) == b'/' {
        lx.emit_rest(TokenKind::Meta);
    } else {
        lx.emit_byte(TokenKind::Punctuation);
    }
}

/// Scan an attribute from the cursor: the whole of it is one kind. `depth`
/// brackets are open, `string` says whether the cursor is inside a string
/// literal (see [`Frame::RustAttr`]); `resumed` is set when the attribute
/// began on an earlier line.
fn attribute(lx: &mut Lexer<'_>, start: usize, mut depth: u16, mut string: u8, resumed: bool) {
    let mut segment = start;
    let mut closed = false;
    while !lx.at_end() {
        let c = lx.peek();
        if string == 1 {
            match c {
                b'\\' => {
                    lx.pos += 1;
                    lx.bump_char();
                }
                b'"' => {
                    string = 0;
                    lx.pos += 1;
                }
                _ => lx.pos += 1,
            }
        } else if string >= 2 {
            let hashes = usize::from(string - 2);
            lx.pos += 1;
            if c == b'"' && (0..hashes).all(|i| lx.peek_at(i) == b'#') {
                lx.pos += hashes;
                string = 0;
            }
        } else {
            match c {
                b'[' | b'(' | b'{' => {
                    depth = depth.saturating_add(1);
                    lx.pos += 1;
                }
                b']' | b')' | b'}' => {
                    depth = depth.saturating_sub(1);
                    lx.pos += 1;
                    if depth == 0 {
                        closed = true;
                        break;
                    }
                }
                b'"' => {
                    string = 1;
                    lx.pos += 1;
                }
                b'r' if matches!(lx.peek_at(1), b'"' | b'#')
                    && !is_ident_continue(lx.byte(lx.pos.wrapping_sub(1))) =>
                {
                    let mut quote = lx.pos + 1;
                    while lx.byte(quote) == b'#' {
                        quote += 1;
                    }
                    if lx.byte(quote) == b'"' {
                        string = 2 + (quote - lx.pos - 1).min(250) as u8;
                        lx.pos = quote + 1;
                    } else {
                        lx.pos += 1;
                    }
                }
                b'\'' if lx.peek_at(2) == b'\'' => lx.pos += 3,
                b'\'' if lx.peek_at(1) == b'\\' && lx.peek_at(3) == b'\'' => lx.pos += 4,
                b'/' if lx.peek_at(1) == b'/' => {
                    lx.emit(segment, lx.pos, TokenKind::Attribute);
                    lx.emit_rest(TokenKind::Comment);
                    segment = lx.pos;
                }
                _ => lx.pos += 1,
            }
        }
    }
    lx.emit(segment, lx.pos, TokenKind::Attribute);
    // An attribute goes on to the next line only while something inside its
    // outer brackets is open; `#[derive(Debug]` should not swallow the file.
    let goes_on = !closed && (depth >= 2 || string != 0);
    match (resumed, goes_on) {
        (true, true) => lx.set_top(Frame::RustAttr { depth, string }),
        (true, false) => lx.pop(),
        (false, true) => {
            lx.push(Frame::RustAttr { depth, string });
        }
        (false, false) => {}
    }
}

/// `.`: a range operator, or a member access.
fn dot(lx: &mut Lexer<'_>) {
    if lx.peek_at(1) == b'.' {
        let start = lx.pos;
        lx.eat_while(|b| b == b'.');
        if lx.peek() == b'=' {
            lx.pos += 1;
        }
        lx.emit_from(start, TokenKind::Operator);
        return;
    }
    lx.emit_byte(TokenKind::Punctuation);
    let start = lx.pos;
    let c = lx.peek();
    if c.is_ascii_digit() {
        // A tuple field: `pair.0`.
        lx.eat_while(|b| b.is_ascii_digit());
        lx.emit_from(start, TokenKind::Property);
    } else if is_ident_start(c) {
        let name = lx.eat_ident();
        if name == "r" && lx.peek() == b'#' && is_ident_start(lx.peek_at(1)) {
            lx.pos += 1;
            lx.eat_ident();
        }
        let kind = if name == "await" {
            TokenKind::ControlKeyword
        } else if lx.peek() == b'(' || lx.looking_at("::<") {
            TokenKind::Function
        } else {
            TokenKind::Property
        };
        lx.emit_from(start, kind);
    }
}

/// An identifier, keyword or prefixed literal at the cursor.
fn word(lx: &mut Lexer<'_>, expect: &mut Expect) {
    let start = lx.pos;
    if matches!(lx.peek(), b'b' | b'c' | b'r') && prefixed_literal(lx) {
        *expect = Expect::Nothing;
        return;
    }
    let word = lx.eat_ident();
    let expected = std::mem::take(expect);
    if word == "r" && lx.peek() == b'#' && is_ident_start(lx.peek_at(1)) {
        // A raw identifier is never a keyword.
        lx.pos += 1;
        let name = lx.eat_ident();
        if let Some(kind) = identifier(lx, name, expected) {
            lx.emit_from(start, kind);
        }
        return;
    }
    let kind = if in_sorted(CONTROL, word) {
        if matches!(word, "break" | "continue") {
            *expect = Expect::Label;
        }
        Some(TokenKind::ControlKeyword)
    } else if in_sorted(KEYWORDS, word) {
        *expect = match word {
            "fn" => Expect::Function,
            "struct" | "enum" | "trait" | "type" => Expect::Type,
            "mod" => Expect::Namespace,
            _ => Expect::Nothing,
        };
        Some(TokenKind::Keyword)
    } else {
        match word {
            "self" if lx.looking_at("::") => Some(TokenKind::Keyword),
            "self" => Some(TokenKind::Variable),
            "Self" => Some(TokenKind::Type),
            "true" | "false" | "None" => Some(TokenKind::Constant),
            "union" if is_blank(lx.peek()) && is_ident_start(lx.next_non_blank(lx.pos).1) => {
                *expect = Expect::Type;
                Some(TokenKind::Keyword)
            }
            "macro_rules" if lx.peek() == b'!' => {
                lx.pos += 1;
                *expect = Expect::Macro;
                Some(TokenKind::Macro)
            }
            _ if in_sorted(PRIMITIVES, word) => Some(TokenKind::Type),
            _ => identifier(lx, word, expected),
        }
    };
    if let Some(kind) = kind {
        lx.emit_from(start, kind);
    }
}

/// Classify an identifier that is not a keyword from what surrounds it. May
/// consume the `!` of a macro invocation.
fn identifier(lx: &mut Lexer<'_>, word: &str, expected: Expect) -> Option<TokenKind> {
    match expected {
        Expect::Function => return Some(TokenKind::Function),
        Expect::Type => return Some(TokenKind::Type),
        Expect::Namespace => return Some(TokenKind::Namespace),
        Expect::Macro => return Some(TokenKind::Macro),
        Expect::Label | Expect::Nothing => {}
    }
    let by_case = case_kind(word);
    match lx.peek() {
        b'!' if lx.peek_at(1) != b'=' => {
            lx.pos += 1;
            Some(TokenKind::Macro)
        }
        // `Some(x)` and `Point(1, 2)` construct values of a type.
        b'(' => Some(if by_case == Some(TokenKind::Type) {
            TokenKind::Type
        } else {
            TokenKind::Function
        }),
        b':' if lx.peek_at(1) == b':' => Some(match by_case {
            Some(kind) => kind,
            // `collect::<Vec<_>>()` is a call, `std::` a path segment.
            None if lx.peek_at(2) == b'<' => TokenKind::Function,
            None => TokenKind::Namespace,
        }),
        _ => by_case,
    }
}
