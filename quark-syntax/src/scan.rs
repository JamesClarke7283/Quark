// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! The cursor every language lexer is written against, and the scanners they
//! share: identifiers, numbers, escapes, quoted literals, block comments.
//!
//! Scanning is done on bytes. Every byte that delimits anything is ASCII, and
//! bytes of multi-byte characters are only ever consumed in whole runs or
//! with [`Lexer::bump_char`], so positions stay on `char` boundaries;
//! [`Lexer::emit`] refuses a span that is not.

use quark_protocol::Language;

use crate::state::{Frame, LineState, str_flags};
use crate::token::{Token, TokenKind};

/// True for a byte that can start an identifier. Every non-ASCII character
/// counts as a letter.
#[inline]
pub(crate) fn is_ident_start(b: u8) -> bool {
    b.is_ascii_alphabetic() || b == b'_' || b >= 0x80
}

/// True for a byte that can continue an identifier.
#[inline]
pub(crate) fn is_ident_continue(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b >= 0x80
}

/// True for the whitespace that can occur inside a line.
#[inline]
pub(crate) fn is_blank(b: u8) -> bool {
    matches!(b, b' ' | b'\t' | b'\r' | 0x0b | 0x0c)
}

/// True for the characters most languages build their operators from.
#[inline]
pub(crate) fn is_operator_byte(b: u8) -> bool {
    matches!(
        b,
        b'+' | b'-'
            | b'*'
            | b'/'
            | b'%'
            | b'^'
            | b'!'
            | b'&'
            | b'|'
            | b'='
            | b'<'
            | b'>'
            | b'~'
            | b'?'
    )
}

/// True for brackets and separators.
#[inline]
pub(crate) fn is_punctuation_byte(b: u8) -> bool {
    matches!(
        b,
        b'(' | b')' | b'[' | b']' | b'{' | b'}' | b',' | b';' | b':' | b'.'
    )
}

/// Whether `word` is in `table`, which must be sorted (each table has a test).
#[inline]
pub(crate) fn in_sorted(table: &[&str], word: &str) -> bool {
    table.binary_search(&word).is_ok()
}

/// `word` in ASCII lower case, for case-insensitive keyword lookup. `None`
/// when it is longer than any keyword.
pub(crate) fn lower<'b>(word: &str, buf: &'b mut [u8; 32]) -> Option<&'b str> {
    let bytes = word.as_bytes();
    let target = buf.get_mut(..bytes.len())?;
    for (to, from) in target.iter_mut().zip(bytes) {
        *to = from.to_ascii_lowercase();
    }
    std::str::from_utf8(target).ok()
}

/// What the capitalisation of an identifier suggests: `ALL_CAPS` is a
/// constant, `UpperCamelCase` (or a lone capital such as `T`) a type.
pub(crate) fn case_kind(word: &str) -> Option<TokenKind> {
    let bytes = word.trim_start_matches('_').as_bytes();
    if !bytes.first()?.is_ascii_uppercase() {
        return None;
    }
    if bytes.iter().any(u8::is_ascii_lowercase) {
        return Some(TokenKind::Type);
    }
    let capitals = bytes.iter().filter(|b| b.is_ascii_uppercase()).count();
    Some(if capitals >= 2 {
        TokenKind::Constant
    } else {
        TokenKind::Type
    })
}

/// 32-bit FNV-1a, used to remember a delimiter (here-document, C++ raw
/// string) in a fixed-size state.
#[cfg(test)]
pub(crate) fn fnv1a(bytes: &[u8]) -> u32 {
    bytes.iter().fold(0x811c_9dc5_u32, |hash, b| {
        (hash ^ u32::from(*b)).wrapping_mul(0x0100_0193)
    })
}

/// Position of the ASCII `needle` in `haystack` at or after `from`, ignoring
/// ASCII case.
pub(crate) fn find_ignore_case(haystack: &[u8], from: usize, needle: &[u8]) -> Option<usize> {
    let tail = haystack.get(from..)?;
    tail.windows(needle.len())
        .position(|window| window.eq_ignore_ascii_case(needle))
        .map(|at| at + from)
}

/// How numeric literals are spelled in a language.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct NumberStyle {
    /// `'` may separate digits (C++).
    pub quote_separator: bool,
    /// `1.` is a complete literal.
    pub trailing_dot: bool,
}

/// A cursor over one line (or the part of a line that belongs to an embedded
/// language), the token list being built and the state being updated.
pub(crate) struct Lexer<'a> {
    /// The text being lexed.
    pub src: &'a str,
    /// The same text as bytes.
    pub bytes: &'a [u8],
    /// The current position in `src`.
    pub pos: usize,
    /// The language (dialect) being lexed.
    pub lang: Language,
    /// Index of the first frame of the state stack that belongs to this
    /// lexer; the frames below are its hosts'.
    pub base: usize,
    offset: u32,
    state: &'a mut LineState,
    out: &'a mut Vec<Token>,
}

impl<'a> Lexer<'a> {
    /// A lexer for `src`, whose first byte is `offset` bytes into the line.
    pub fn new(
        lang: Language,
        src: &'a str,
        offset: u32,
        state: &'a mut LineState,
        base: usize,
        out: &'a mut Vec<Token>,
    ) -> Self {
        Self {
            src,
            bytes: src.as_bytes(),
            pos: 0,
            lang,
            base,
            offset,
            state,
            out,
        }
    }

    // ---- reading ---------------------------------------------------------

    /// Length of the text.
    #[inline]
    pub fn len(&self) -> usize {
        self.bytes.len()
    }

    /// True once everything has been consumed.
    #[inline]
    pub fn at_end(&self) -> bool {
        self.pos >= self.bytes.len()
    }

    /// The byte at `index`, or 0 past the end.
    #[inline]
    pub fn byte(&self, index: usize) -> u8 {
        self.bytes.get(index).copied().unwrap_or(0)
    }

    /// The byte at the cursor, or 0 at the end.
    #[inline]
    pub fn peek(&self) -> u8 {
        self.byte(self.pos)
    }

    /// The byte `n` places after the cursor, or 0 past the end.
    #[inline]
    pub fn peek_at(&self, n: usize) -> u8 {
        self.byte(self.pos + n)
    }

    /// True when the text at the cursor starts with `prefix`.
    #[inline]
    pub fn looking_at(&self, prefix: &str) -> bool {
        self.starts_with_at(self.pos, prefix)
    }

    /// True when the text at `index` starts with `prefix`.
    #[inline]
    pub fn starts_with_at(&self, index: usize, prefix: &str) -> bool {
        self.bytes
            .get(index..)
            .is_some_and(|rest| rest.starts_with(prefix.as_bytes()))
    }

    /// The text between two positions; empty if they are not valid.
    #[inline]
    pub fn text(&self, start: usize, end: usize) -> &'a str {
        self.src.get(start..end).unwrap_or("")
    }

    /// Index of the first byte at or after `from` that is not blank, and that
    /// byte (0 at the end).
    pub fn next_non_blank(&self, from: usize) -> (usize, u8) {
        let mut index = from;
        while is_blank(self.byte(index)) {
            index += 1;
        }
        (index, self.byte(index))
    }

    // ---- moving ----------------------------------------------------------

    /// Step over one whole character.
    #[inline]
    pub fn bump_char(&mut self) {
        if self.pos < self.bytes.len() {
            self.pos += 1;
            while self
                .bytes
                .get(self.pos)
                .is_some_and(|b| (0x80..0xC0).contains(b))
            {
                self.pos += 1;
            }
        }
    }

    /// Step over the bytes that satisfy `keep`. `keep` must accept either
    /// every byte of a multi-byte character or none.
    #[inline]
    pub fn eat_while(&mut self, keep: impl Fn(u8) -> bool) {
        while self.bytes.get(self.pos).is_some_and(|b| keep(*b)) {
            self.pos += 1;
        }
    }

    /// Step over spaces and tabs.
    #[inline]
    pub fn skip_blanks(&mut self) {
        self.eat_while(is_blank);
    }

    /// Step over an identifier and return it.
    #[inline]
    pub fn eat_ident(&mut self) -> &'a str {
        let start = self.pos;
        self.eat_while(is_ident_continue);
        self.text(start, self.pos)
    }

    /// Where the identifier starting at `from` ends.
    #[inline]
    pub fn ident_end(&self, from: usize) -> usize {
        let mut index = from;
        while is_ident_continue(self.byte(index)) && index < self.bytes.len() {
            index += 1;
        }
        index
    }

    // ---- emitting --------------------------------------------------------

    /// Record that `start..end` is a `kind`. Empty spans are dropped; a span
    /// that touches the previous token of the same kind extends it.
    #[inline]
    pub fn emit(&mut self, start: usize, end: usize, kind: TokenKind) {
        if start >= end || !self.src.is_char_boundary(start) || !self.src.is_char_boundary(end) {
            debug_assert!(
                start >= end,
                "token {start}..{end} is not on char boundaries in {:?} {:?}",
                self.lang,
                self.src
            );
            return;
        }
        let mut from = start as u32 + self.offset;
        let to = end as u32 + self.offset;
        if let Some(last) = self.out.last_mut() {
            if last.end > from {
                // Lexers only move forwards, so this cannot happen; clamp
                // rather than hand out overlapping tokens if it ever does.
                debug_assert!(
                    false,
                    "token {start}..{end} overlaps the previous one in {:?} {:?}",
                    self.lang, self.src
                );
                if last.end >= to {
                    return;
                }
                from = last.end;
            }
            if last.kind == kind && last.end == from {
                last.end = to;
                return;
            }
        }
        self.out.push(Token {
            start: from,
            end: to,
            kind,
        });
    }

    /// Record that everything from `start` to the cursor is a `kind`.
    #[inline]
    pub fn emit_from(&mut self, start: usize, kind: TokenKind) {
        self.emit(start, self.pos, kind);
    }

    /// Record that the rest of the text is a `kind` and consume it.
    pub fn emit_rest(&mut self, kind: TokenKind) {
        let start = self.pos;
        self.pos = self.bytes.len();
        self.emit(start, self.pos, kind);
    }

    /// Consume one ASCII byte and record it as a `kind`.
    #[inline]
    pub fn emit_byte(&mut self, kind: TokenKind) {
        let start = self.pos;
        self.pos += 1;
        self.emit(start, self.pos, kind);
    }

    // ---- state -----------------------------------------------------------

    /// The innermost open construct of this lexer.
    #[inline]
    pub fn top(&self) -> Option<Frame> {
        self.state.top(self.base)
    }

    /// Open a construct; `false` when the state is full.
    #[inline]
    pub fn push(&mut self, frame: Frame) -> bool {
        self.state.push(frame)
    }

    /// Close the innermost construct of this lexer.
    #[inline]
    pub fn pop(&mut self) {
        self.state.pop(self.base);
    }

    /// Replace the innermost construct of this lexer.
    #[inline]
    pub fn set_top(&mut self, frame: Frame) {
        self.state.set_top(self.base, frame);
    }

    /// The frame at `index` of the whole state stack.
    #[inline]
    pub fn frame(&self, index: usize) -> Option<Frame> {
        self.state.get(index)
    }

    /// How many frames the whole state stack holds.
    #[inline]
    pub fn stack_len(&self) -> usize {
        self.state.len()
    }

    /// Replace the frame at `index` of the whole state stack.
    #[inline]
    pub fn set_frame(&mut self, index: usize, frame: Frame) {
        self.state.set(index, frame);
    }

    /// Drop the frames at `len` and above.
    #[inline]
    pub fn truncate(&mut self, len: usize) {
        self.state.truncate(len);
    }

    /// Lex `start..end` as `lang`, whose frames start at `base` of the state
    /// stack.
    pub fn embed(&mut self, lang: Language, start: usize, end: usize, base: usize) {
        if let Some(part) = self.src.get(start..end) {
            crate::lex(
                lang,
                part,
                self.offset + start as u32,
                self.state,
                base,
                self.out,
            );
        }
    }

    // ---- shared scanners -------------------------------------------------

    /// Scan a numeric literal. The cursor is on a digit, or on a `.` that a
    /// digit follows.
    pub fn number(&mut self, style: NumberStyle) {
        let start = self.pos;
        let mut i = start;
        let marker = self.byte(i + 1) | 0x20;
        let radix = self.byte(i) == b'0' && matches!(marker, b'x' | b'o' | b'b');
        let hex = radix && marker == b'x';
        if radix {
            i += 2;
        }
        let (mut seen_dot, mut seen_exponent) = (false, false);
        loop {
            let c = self.byte(i);
            if c.is_ascii_alphanumeric() || c == b'_' {
                i += 1;
                let lower = c | 0x20;
                let exponent = (lower == b'e' && !hex) || (lower == b'p' && hex);
                if exponent
                    && matches!(self.byte(i), b'+' | b'-')
                    && self.byte(i + 1).is_ascii_digit()
                {
                    i += 1;
                    seen_exponent = true;
                }
            } else if c == b'\''
                && style.quote_separator
                && i > start
                && self.byte(i + 1).is_ascii_alphanumeric()
            {
                i += 1;
            } else if c == b'.' && !seen_dot && !seen_exponent && (hex || !radix) {
                let next = self.byte(i + 1);
                let fraction = next.is_ascii_digit()
                    || (style.trailing_dot && next != b'.' && !is_ident_start(next));
                if !fraction {
                    break;
                }
                seen_dot = true;
                i += 1;
            } else {
                break;
            }
        }
        self.pos = i.max(start + 1).min(self.bytes.len());
        self.emit(start, self.pos, TokenKind::Number);
    }

    /// Scan a backslash escape. The cursor is on the backslash.
    pub fn escape(&mut self) {
        let start = self.pos;
        self.pos += 1;
        if self.at_end() {
            // A backslash that ends the line continues the literal.
            self.emit(start, self.pos, TokenKind::StringEscape);
            return;
        }
        let hex = |lexer: &mut Self, most: usize| {
            let limit = lexer.pos + most;
            while lexer.pos < limit && lexer.peek().is_ascii_hexdigit() {
                lexer.pos += 1;
            }
        };
        match self.peek() {
            b'x' => {
                self.pos += 1;
                hex(self, 2);
            }
            b'u' | b'N' if self.peek_at(1) == b'{' => {
                // `\u{1F600}` and Python's `\N{BULLET}`.
                let close = (self.pos + 2..self.len().min(self.pos + 80))
                    .find(|i| !is_name_byte(self.byte(*i)));
                match close {
                    Some(at) if self.byte(at) == b'}' => self.pos = at + 1,
                    _ => self.pos += 1,
                }
            }
            b'u' => {
                self.pos += 1;
                hex(self, 4);
            }
            b'U' => {
                self.pos += 1;
                hex(self, 8);
            }
            b'0'..=b'7' => {
                let limit = self.pos + 3;
                while self.pos < limit && matches!(self.peek(), b'0'..=b'7') {
                    self.pos += 1;
                }
            }
            _ => self.bump_char(),
        }
        self.emit(start, self.pos, TokenKind::StringEscape);
    }

    /// Scan the rest of a quoted literal whose pending segment starts at
    /// `start` (the opening quote, or the cursor when the literal began on an
    /// earlier line). Emits `kind` around the escapes and interpolations that
    /// `flags` ([`str_flags`]) enable, and returns whether the closing quote
    /// was found on this line.
    pub fn quoted(&mut self, start: usize, quote: u8, kind: TokenKind, flags: u8) -> bool {
        let escapes = flags & str_flags::ESCAPES != 0;
        let interpolated = flags & str_flags::INTERPOLATED != 0;
        let mut segment = start;
        loop {
            self.eat_while(|b| {
                b != quote && !(escapes && b == b'\\') && !(interpolated && b == b'$')
            });
            if self.at_end() {
                self.emit(segment, self.pos, kind);
                return false;
            }
            let c = self.peek();
            if c == quote {
                if flags & str_flags::DOUBLED != 0 && self.peek_at(1) == quote {
                    self.emit(segment, self.pos, kind);
                    self.emit(self.pos, self.pos + 2, TokenKind::StringEscape);
                    self.pos += 2;
                    segment = self.pos;
                } else if flags & str_flags::TRIPLE != 0 {
                    if self.peek_at(1) == quote && self.peek_at(2) == quote {
                        self.pos += 3;
                        // Up to two more quotes may belong to the content.
                        while self.peek() == quote {
                            self.pos += 1;
                        }
                        self.emit(segment, self.pos, kind);
                        return true;
                    }
                    self.pos += 1;
                } else {
                    self.pos += 1;
                    self.emit(segment, self.pos, kind);
                    return true;
                }
            } else if c == b'\\' {
                self.emit(segment, self.pos, kind);
                self.escape();
                segment = self.pos;
            } else {
                // `$`: an interpolation, or just a dollar sign.
                let end = self.interpolation_end(self.pos);
                if end > self.pos {
                    self.emit(segment, self.pos, kind);
                    self.emit(self.pos, end, TokenKind::StringEscape);
                    self.pos = end;
                    segment = end;
                } else {
                    self.pos += 1;
                }
            }
        }
    }

    /// Where the interpolation starting with the `$` at `at` ends: after the
    /// matching brace of `${…}` or the name of `$name`. Returns `at` when the
    /// dollar sign is just a dollar sign.
    pub fn interpolation_end(&self, at: usize) -> usize {
        let next = self.byte(at + 1);
        if next == b'{' {
            let mut depth = 0usize;
            for i in at + 1..self.len() {
                match self.byte(i) {
                    b'{' => depth += 1,
                    b'}' => {
                        depth -= 1;
                        if depth == 0 {
                            return i + 1;
                        }
                    }
                    _ => {}
                }
            }
            at
        } else if is_ident_start(next) && next < 0x80 {
            self.ident_end(at + 1)
        } else {
            at
        }
    }

    /// Scan a block comment from the cursor until it closes or the text ends,
    /// emitting `start..` as `kind`. `depth` comments are open on entry;
    /// returns how many still are (0 when the comment closed). `nested` is
    /// set for languages whose block comments nest.
    pub fn block_comment_body(
        &mut self,
        start: usize,
        mut depth: u16,
        nested: bool,
        kind: TokenKind,
    ) -> u16 {
        while self.pos < self.bytes.len() && depth > 0 {
            match (self.peek(), self.peek_at(1)) {
                (b'*', b'/') => {
                    self.pos += 2;
                    depth -= 1;
                }
                (b'/', b'*') if nested => {
                    self.pos += 2;
                    depth = depth.saturating_add(1);
                }
                _ => self.pos += 1,
            }
        }
        self.emit(start, self.pos, kind);
        depth
    }

    /// Scan a block comment whose `/*` is at the cursor, remembering it in
    /// the state when it does not close on this line.
    pub fn open_block_comment(&mut self, doc: bool, nested: bool) {
        let start = self.pos;
        self.pos = (self.pos + 2).min(self.len());
        let depth = self.block_comment_body(start, 1, nested, comment_kind(doc));
        if depth > 0 {
            self.push(Frame::BlockComment { depth, doc });
        }
    }

    /// Continue the block comment the state says this line starts in.
    pub fn resume_block_comment(&mut self, depth: u16, doc: bool, nested: bool) {
        let depth = self.block_comment_body(self.pos, depth.max(1), nested, comment_kind(doc));
        if depth == 0 {
            self.pop();
        } else {
            self.set_top(Frame::BlockComment { depth, doc });
        }
    }

    /// Scan a run of operator characters, stopping before a comment opener.
    pub fn operator_run(&mut self) {
        let start = self.pos;
        while is_operator_byte(self.peek()) {
            if self.peek() == b'/' && matches!(self.peek_at(1), b'/' | b'*') && self.pos > start {
                break;
            }
            self.pos += 1;
        }
        self.emit(start, self.pos, TokenKind::Operator);
    }
}

/// The kind of a comment that is or is not documentation.
#[inline]
pub(crate) fn comment_kind(doc: bool) -> TokenKind {
    if doc {
        TokenKind::DocComment
    } else {
        TokenKind::Comment
    }
}

/// Bytes allowed between the braces of `\u{…}` and `\N{…}`.
fn is_name_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b' ' | b'-' | b'_')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capitalisation_tells_types_from_constants() {
        assert_eq!(case_kind("Vec"), Some(TokenKind::Type));
        assert_eq!(case_kind("T"), Some(TokenKind::Type));
        assert_eq!(case_kind("T1"), Some(TokenKind::Type));
        assert_eq!(case_kind("_Private"), Some(TokenKind::Type));
        assert_eq!(case_kind("MAX_LEN"), Some(TokenKind::Constant));
        assert_eq!(case_kind("PI"), Some(TokenKind::Constant));
        assert_eq!(case_kind("HTTP2"), Some(TokenKind::Constant));
        assert_eq!(case_kind("snake_case"), None);
        assert_eq!(case_kind("_"), None);
        assert_eq!(case_kind(""), None);
        assert_eq!(case_kind("éa"), None);
    }

    #[test]
    fn lower_folds_ascii_and_rejects_overlong_words() {
        let mut buf = [0u8; 32];
        assert_eq!(lower("SeLeCt", &mut buf), Some("select"));
        // Only ASCII letters are folded; other characters pass through.
        assert_eq!(lower("ÉCOLE", &mut buf), Some("École"));
        assert_eq!(lower(&"x".repeat(33), &mut buf), None);
    }

    #[test]
    fn find_ignore_case_finds_closing_tags() {
        let text = b"a = 1; </SCRIPT> </script>";
        assert_eq!(find_ignore_case(text, 0, b"</script"), Some(7));
        assert_eq!(find_ignore_case(text, 8, b"</script"), Some(17));
        assert_eq!(find_ignore_case(text, 18, b"</script"), None);
        assert_eq!(find_ignore_case(text, 99, b"</script"), None);
    }

    #[test]
    fn delimiters_hash_differently() {
        assert_ne!(fnv1a(b"EOF"), fnv1a(b"EOT"));
        assert_eq!(fnv1a(b""), 0x811c_9dc5);
    }
}
