// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! Highlighting by parsing: what a parser of the format makes of a TOML,
//! YAML or JSON document.
//!
//! The lexers of [`crate::data`] read these formats a line at a time. That
//! is right for a file of many megabytes and close enough the rest of the
//! time, but a parser knows more: that a word is a key because of where it
//! stands in the document, where a YAML block scalar or a plain scalar of
//! several lines ends, which characters cannot be where they are. So a
//! document of these formats is parsed whole, by
//!
//! * [`toml_parser`], the lexer and event parser underneath the `toml`
//!   crate, which recovers from errors and reports them;
//! * [`saphyr_parser`], a parser of YAML 1.2 that reports the scalars and
//!   collections of a document as events, each with its place in the text;
//! * [`jsonc_parser`], which reads JSON with the comments and trailing
//!   commas of JSONC and JSON5.
//!
//! The lexers stay for what a parser cannot give: a document too large to
//! parse again after every keystroke, one nested so deeply that parsing it
//! would be a risk, and the part of a document a parser gives up on. For
//! YAML they do more: its parser says nothing of comments and of most
//! indicators, so a YAML document is read by the lexer first and what the
//! parser knows better is laid over that.
//!
//! The kinds are the lexers' own, token for token, so that a document does
//! not change colour when a keystroke makes it invalid for a moment.

use quark_protocol::Language;

use crate::token::{Token, TokenKind};

/// Documents larger than this are left to the lexers: a document is parsed
/// again after every edit.
pub(crate) const MAX_BYTES: usize = 256 * 1024;

/// How deeply brackets may be nested in a document that is parsed. The
/// parsers descend once per level, and the stack they descend on is small
/// where this runs (in WebAssembly).
const MAX_DEPTH: usize = 48;

/// An error is marked where it is only when it is this short and on one
/// line: an unfinished string reaches to the end of the document, and
/// nobody wants to type in a document that has turned red.
const MAX_ERROR_BYTES: usize = 80;

/// A classified stretch of a document, in bytes from its start.
type Span = (usize, usize, TokenKind);

/// Whether documents of `language` are parsed.
pub(crate) fn has_parser(language: Language) -> bool {
    matches!(language, Language::Toml | Language::Yaml | Language::Json)
}

/// The tokens of every line of `text` as the parser of `language` sees
/// them. `None` for a language that has no parser here and for a document
/// that is left to the lexer (see [`MAX_BYTES`]).
pub(crate) fn tokens(language: Language, text: &str) -> Option<Vec<Vec<Token>>> {
    if !has_parser(language) || text.len() > MAX_BYTES || u32::try_from(text.len()).is_err() {
        return None;
    }
    if bracket_depth(text) > MAX_DEPTH {
        return None;
    }
    match language {
        Language::Toml => Some(by_line(text, toml(text))),
        Language::Json => Some(json(text)),
        Language::Yaml => Some(yaml(text)),
        _ => None,
    }
}

/// How deeply the brackets of `text` nest at most. Brackets inside strings
/// and comments count as well, which errs on the careful side.
fn bracket_depth(text: &str) -> usize {
    let mut depth = 0usize;
    let mut deepest = 0usize;
    for byte in text.bytes() {
        match byte {
            b'[' | b'{' => {
                depth += 1;
                deepest = deepest.max(depth);
            }
            b']' | b'}' => depth = depth.saturating_sub(1),
            _ => {}
        }
    }
    deepest
}

// ---------------------------------------------------------------------------
// From spans of the document to tokens of its lines
// ---------------------------------------------------------------------------

/// The largest char boundary of `text` at or before `at`.
fn floor(text: &str, at: usize) -> usize {
    let mut at = at.min(text.len());
    while !text.is_char_boundary(at) {
        at -= 1;
    }
    at
}

/// The smallest char boundary of `text` at or after `at`.
fn ceil(text: &str, at: usize) -> usize {
    let mut at = at.min(text.len());
    while !text.is_char_boundary(at) {
        at += 1;
    }
    at
}

/// The byte ranges of the lines of `text`, without their terminators.
fn line_ranges(text: &str) -> Vec<(usize, usize)> {
    let mut ranges = Vec::new();
    let mut start = 0;
    for line in text.split('\n') {
        let end = start + line.strip_suffix('\r').unwrap_or(line).len();
        ranges.push((start, end));
        start += line.len() + 1;
    }
    ranges
}

/// Add the part of `span` that lies in the line `range` to that line's
/// tokens, which stay sorted and free of overlaps whatever is given.
fn push(text: &str, tokens: &mut Vec<Token>, range: (usize, usize), span: Span, whole: bool) {
    let (line_start, line_end) = range;
    let (mut start, mut end) = (span.0.max(line_start), span.1.min(line_end));
    if start >= end {
        return;
    }
    if !whole {
        // One line of a span that covers several: without the indentation
        // it starts the line with, and without the blanks it ends the line
        // with, which belong to the layout.
        let part = &text[start..end];
        if start == line_start && span.0 < line_start {
            start += part.len() - part.trim_start().len();
        }
        if end == line_end && span.1 > line_end {
            end -= part.len() - part.trim_end().len();
        }
        if start >= end {
            return;
        }
    }
    let mut start = start - line_start;
    let end = end - line_start;
    if let Some(last) = tokens.last_mut() {
        start = start.max(last.end as usize);
        // Neighbours of one kind are one token, as a lexer would have it.
        if start < end && last.kind == span.2 && last.end as usize == start {
            last.end = end as u32;
            return;
        }
    }
    if start < end {
        tokens.push(Token {
            start: start as u32,
            end: end as u32,
            kind: span.2,
        });
    }
}

/// Deal `spans` out to the lines of `text`.
fn by_line(text: &str, mut spans: Vec<Span>) -> Vec<Vec<Token>> {
    let ranges = line_ranges(text);
    let mut lines: Vec<Vec<Token>> = vec![Vec::new(); ranges.len()];
    // Parsers report in the order of the text; nothing here relies on it.
    spans.sort_by_key(|span| (span.0, span.1));
    for (start, end, kind) in spans {
        let (start, end) = (floor(text, start), ceil(text, end));
        if start >= end {
            continue;
        }
        let first = ranges.partition_point(|range| range.1 < start);
        let whole = ranges.get(first).is_some_and(|range| end <= range.1);
        for (index, range) in ranges.iter().enumerate().skip(first) {
            if range.0 >= end {
                break;
            }
            push(text, &mut lines[index], *range, (start, end, kind), whole);
        }
    }
    lines
}

/// Put `kind` over `range` of a line's tokens, replacing what was there.
fn cover(tokens: &mut Vec<Token>, range: (u32, u32), kind: TokenKind) {
    let (start, end) = range;
    if start >= end {
        return;
    }
    let mut out = Vec::with_capacity(tokens.len() + 2);
    let mut placed = false;
    for token in tokens.iter() {
        if token.end <= start {
            out.push(*token);
            continue;
        }
        if !placed {
            if token.start < start {
                out.push(Token {
                    end: start,
                    ..*token
                });
            }
            out.push(Token { start, end, kind });
            placed = true;
        }
        if token.end > end {
            out.push(Token {
                start: token.start.max(end),
                ..*token
            });
        }
    }
    if !placed {
        out.push(Token { start, end, kind });
    }
    // Neighbours of one kind are one token, as a lexer would have it.
    out.dedup_by(|next, last| {
        let joins = last.kind == next.kind && last.end == next.start;
        if joins {
            last.end = next.end;
        }
        joins
    });
    *tokens = out;
}

/// Mark `start..end` of the document as invalid in `lines`, when it is a
/// short stretch of one line (see [`MAX_ERROR_BYTES`]).
fn mark_invalid(text: &str, lines: &mut [Vec<Token>], start: usize, end: usize) {
    let (start, end) = (floor(text, start), ceil(text, end));
    if start >= end || end - start > MAX_ERROR_BYTES {
        return;
    }
    let ranges = line_ranges(text);
    let index = ranges.partition_point(|range| range.1 < start);
    let Some(&(line_start, line_end)) = ranges.get(index) else {
        return;
    };
    if start < line_start || end > line_end || text[start..end].trim().is_empty() {
        return;
    }
    if let Some(tokens) = lines.get_mut(index) {
        cover(
            tokens,
            ((start - line_start) as u32, (end - line_start) as u32),
            TokenKind::Invalid,
        );
    }
}

/// How a quoted string writes what it cannot write plainly.
#[derive(Clone, Copy, PartialEq)]
enum Escapes {
    /// Not at all.
    None,
    /// With a backslash.
    Backslash,
    /// By doubling its quote.
    Doubled(u8),
}

/// A quoted string from `start` to `end` as spans: `kind`, with its escape
/// sequences set apart.
fn quoted(
    text: &str,
    start: usize,
    end: usize,
    kind: TokenKind,
    escapes: Escapes,
    out: &mut Vec<Span>,
) {
    let bytes = text.as_bytes();
    let end = end.min(bytes.len());
    if escapes == Escapes::None || start >= end {
        out.push((start, end, kind));
        return;
    }
    let mut segment = start;
    // The quotes themselves are no escapes.
    let mut at = start + 1;
    while at < end {
        let length = match (escapes, bytes[at]) {
            (Escapes::Backslash, b'\\') => {
                let hex = |from: usize, most: usize| {
                    bytes[from.min(end)..end]
                        .iter()
                        .take(most)
                        .take_while(|byte| byte.is_ascii_hexdigit())
                        .count()
                };
                match bytes.get(at + 1).filter(|_| at + 1 < end) {
                    Some(b'x') => 2 + hex(at + 2, 2),
                    Some(b'u') if bytes.get(at + 2) == Some(&b'{') => {
                        match bytes[at..end]
                            .iter()
                            .take(12)
                            .position(|byte| *byte == b'}')
                        {
                            Some(close) => close + 1,
                            None => 2,
                        }
                    }
                    Some(b'u') => 2 + hex(at + 2, 4),
                    Some(b'U') => 2 + hex(at + 2, 8),
                    // The backslash that continues a line stands alone.
                    Some(b'\n' | b'\r') | None => 1,
                    Some(_) => {
                        let rest = &text[floor(text, at + 1)..];
                        1 + rest.chars().next().map_or(0, char::len_utf8)
                    }
                }
            }
            (Escapes::Doubled(quote), byte)
                if byte == quote && at + 1 < end - 1 && bytes[at + 1] == quote =>
            {
                2
            }
            _ => 0,
        };
        if length == 0 {
            at += 1;
            continue;
        }
        let stop = (at + length).min(end);
        out.push((segment, at, kind));
        out.push((at, stop, TokenKind::StringEscape));
        segment = stop;
        at = stop;
    }
    out.push((segment, end, kind));
}

// ---------------------------------------------------------------------------
// TOML
// ---------------------------------------------------------------------------

fn toml(text: &str) -> Vec<Span> {
    use toml_parser::{
        ParseError, Source,
        decoder::{Encoding, ScalarKind},
        parser::{Event, EventKind, RecursionGuard, parse_document},
    };

    let source = Source::new(text);
    let tokens = source.lex().into_vec();
    let mut events: Vec<Event> = Vec::with_capacity(tokens.len());
    let mut errors: Vec<ParseError> = Vec::new();
    {
        let mut collect = |event: Event| events.push(event);
        let mut guarded = RecursionGuard::new(&mut collect, MAX_DEPTH as u32);
        parse_document(&tokens, &mut guarded, &mut errors);
    }

    let mut spans: Vec<Span> = Vec::with_capacity(events.len());
    // Between the brackets of `[table]` and `[[array.of.tables]]`.
    let mut in_header = false;
    for event in &events {
        let (start, end) = (event.span().start(), event.span().end());
        let basic = matches!(
            event.encoding(),
            Some(Encoding::BasicString | Encoding::MlBasicString)
        );
        let escapes = if basic {
            Escapes::Backslash
        } else {
            Escapes::None
        };
        let kind = match event.kind() {
            EventKind::StdTableOpen | EventKind::ArrayTableOpen => {
                in_header = true;
                TokenKind::Heading
            }
            EventKind::StdTableClose | EventKind::ArrayTableClose => {
                in_header = false;
                TokenKind::Heading
            }
            EventKind::SimpleKey | EventKind::KeySep if in_header => TokenKind::Heading,
            EventKind::SimpleKey => {
                quoted(text, start, end, TokenKind::Property, escapes, &mut spans);
                continue;
            }
            EventKind::KeyValSep => TokenKind::Operator,
            EventKind::KeySep
            | EventKind::ValueSep
            | EventKind::InlineTableOpen
            | EventKind::InlineTableClose
            | EventKind::ArrayOpen
            | EventKind::ArrayClose => TokenKind::Punctuation,
            EventKind::Comment => TokenKind::Comment,
            EventKind::Scalar => {
                let Some(raw) = source.get(event) else {
                    continue;
                };
                let mut wrong = false;
                let scalar = raw.decode_scalar(&mut (), &mut |_: ParseError| wrong = true);
                match scalar {
                    // A quoted string with a mistake in it is still a
                    // string; a bare word that is nothing is not.
                    ScalarKind::String if event.encoding().is_some() => {
                        quoted(text, start, end, TokenKind::String, escapes, &mut spans);
                        continue;
                    }
                    _ if wrong => TokenKind::Invalid,
                    ScalarKind::String => TokenKind::Invalid,
                    ScalarKind::Boolean(_) => TokenKind::Constant,
                    ScalarKind::DateTime | ScalarKind::Float | ScalarKind::Integer(_) => {
                        TokenKind::Number
                    }
                }
            }
            EventKind::Error => {
                if end - start > MAX_ERROR_BYTES
                    || text[floor(text, start)..ceil(text, end)].contains('\n')
                {
                    continue;
                }
                TokenKind::Invalid
            }
            EventKind::Newline => {
                // A header that was never closed ends with its line.
                in_header = false;
                continue;
            }
            EventKind::Whitespace => continue,
        };
        spans.push((start, end, kind));
    }
    spans
}

// ---------------------------------------------------------------------------
// JSON
// ---------------------------------------------------------------------------

fn json(text: &str) -> Vec<Vec<Token>> {
    use jsonc_parser::{
        CollectOptions, CommentCollectionStrategy, ParseOptions, ast, common::Ranged, parse_to_ast,
        tokens::Token as Json,
    };

    let collect = CollectOptions {
        comments: CommentCollectionStrategy::AsTokens,
        tokens: true,
    };
    // Everything JSONC and JSON5 allow is let through: whether a comment
    // may be in this particular file is for the diagnostics to say.
    let parsed = match parse_to_ast(text, &collect, &ParseOptions::default()) {
        Ok(parsed) => parsed,
        Err(error) => {
            // The lexer reads on where the parser stops, and the place the
            // parser stopped at is marked.
            let mut lines = crate::lexical(Language::Json, text);
            let range = error.range();
            mark_invalid(text, &mut lines, range.start, range.end);
            return lines;
        }
    };

    // Where the names of properties start.
    let mut names: Vec<usize> = Vec::new();
    let mut pending: Vec<&ast::Value<'_>> = parsed.value.iter().collect();
    while let Some(value) = pending.pop() {
        match value {
            ast::Value::Object(object) => {
                for property in &object.properties {
                    names.push(property.name.range().start);
                    pending.push(&property.value);
                }
            }
            ast::Value::Array(array) => pending.extend(array.elements.iter()),
            _ => {}
        }
    }
    names.sort_unstable();

    let mut spans: Vec<Span> = Vec::new();
    for token in parsed.tokens.iter().flatten() {
        let (start, end) = (token.range.start, token.range.end);
        let is_name = names.binary_search(&start).is_ok();
        let kind = match &token.token {
            Json::OpenBrace
            | Json::CloseBrace
            | Json::OpenBracket
            | Json::CloseBracket
            | Json::Comma
            | Json::Colon => TokenKind::Punctuation,
            Json::String(_) => {
                let kind = if is_name {
                    TokenKind::Property
                } else {
                    TokenKind::String
                };
                // Single quotes take the same escapes (JSON5).
                quoted(text, start, end, kind, Escapes::Backslash, &mut spans);
                continue;
            }
            Json::Word(_) if is_name => TokenKind::Property,
            // `Infinity` and `NaN` are numbers to JSON5 and reach here as
            // such; any other bare word is in the wrong place.
            Json::Word(_) => TokenKind::Invalid,
            Json::Number(_) if is_name => TokenKind::Property,
            Json::Number(_) => TokenKind::Number,
            Json::Boolean(_) | Json::Null if is_name => TokenKind::Property,
            Json::Boolean(_) | Json::Null => TokenKind::Constant,
            Json::CommentLine(_) | Json::CommentBlock(_) => TokenKind::Comment,
        };
        spans.push((start, end, kind));
    }
    by_line(text, spans)
}

// ---------------------------------------------------------------------------
// YAML
// ---------------------------------------------------------------------------

/// What a plain (unquoted) YAML scalar that is not a key is.
fn plain_scalar(text: &str) -> TokenKind {
    let text = text.trim();
    let digits = text.trim_start_matches(['+', '-']);
    let is_number = text.parse::<f64>().is_ok_and(|_| {
        // `parse` takes "inf", "nan" and "infinity", which are words in
        // YAML; its own spellings of them start with a dot.
        digits.starts_with(|c: char| c.is_ascii_digit() || c == '.')
    }) || matches!(digits.to_ascii_lowercase().as_str(), ".inf" | ".nan")
        || [("0x", 16), ("0o", 8)].into_iter().any(|(prefix, radix)| {
            text.strip_prefix(prefix)
                .is_some_and(|rest| !rest.is_empty() && rest.chars().all(|c| c.is_digit(radix)))
        });
    match text {
        "true" | "false" | "null" | "~" | "yes" | "no" | "on" | "off" | "True" | "False"
        | "Null" | "TRUE" | "FALSE" | "NULL" => TokenKind::Constant,
        _ if is_number => TokenKind::Number,
        _ => TokenKind::String,
    }
}

/// Lay `span` over the tokens of the lines it covers, replacing what the
/// lexer saw there.
fn lay_over(text: &str, ranges: &[(usize, usize)], lines: &mut [Vec<Token>], span: Span) {
    let (start, end) = (floor(text, span.0), ceil(text, span.1));
    if start >= end {
        return;
    }
    let first = ranges.partition_point(|range| range.1 < start);
    for (index, &(line_start, line_end)) in ranges.iter().enumerate().skip(first) {
        if line_start >= end {
            break;
        }
        let (mut from, mut to) = (start.max(line_start), end.min(line_end));
        if from >= to {
            continue;
        }
        // As in `push`: a line of a span of several lines is taken without
        // its indentation and the blanks it ends with.
        let part = &text[from..to];
        if from == line_start && start < line_start {
            from += part.len() - part.trim_start().len();
        }
        if to == line_end && end > line_end {
            to -= part.len() - part.trim_end().len();
        }
        if from < to {
            cover(
                &mut lines[index],
                ((from - line_start) as u32, (to - line_start) as u32),
                span.2,
            );
        }
    }
}

/// Where the characters of a text are, for a parser that counts them.
struct Characters {
    /// How many bytes the text has.
    bytes: usize,
    /// The byte each character starts at; `None` for a text of ASCII, in
    /// which a character is a byte.
    starts: Option<Vec<u32>>,
}

impl Characters {
    fn of(text: &str) -> Self {
        Self {
            bytes: text.len(),
            starts: (!text.is_ascii())
                .then(|| text.char_indices().map(|(at, _)| at as u32).collect()),
        }
    }

    /// The byte at which character number `index` starts.
    fn byte(&self, index: usize) -> usize {
        match &self.starts {
            None => index.min(self.bytes),
            Some(starts) => starts.get(index).map_or(self.bytes, |at| *at as usize),
        }
    }
}

/// The anchor and tag in front of a node (`&name`, `!tag`), which the
/// parser reports as part of it. Returns where the node itself starts.
fn yaml_properties(text: &str, start: usize, end: usize, out: &mut Vec<Span>) -> usize {
    let mut at = start;
    while at < end {
        let rest = &text[at..end];
        let kind = match rest.as_bytes()[0] {
            b'&' => TokenKind::Variable,
            b'!' => TokenKind::Type,
            _ => break,
        };
        let length = rest.find(char::is_whitespace).unwrap_or(rest.len());
        out.push((at, at + length, kind));
        at += length;
        // The node may follow on the next line.
        at += text[at..end].len() - text[at..end].trim_start().len();
    }
    at
}

/// Where the quoted scalar that opens at `start` closes, looking no
/// further than `limit`: the byte after its closing quote.
fn closing_quote(text: &str, start: usize, limit: usize) -> Option<usize> {
    let bytes = text.as_bytes();
    let quote = *bytes.get(start)?;
    let mut at = start + 1;
    while at < limit.min(bytes.len()) {
        match bytes[at] {
            b'\\' if quote == b'"' => at += 2,
            byte if byte == quote => {
                // Doubled, a single quote stands for itself.
                if quote == b'\'' && bytes.get(at + 1) == Some(&quote) {
                    at += 2;
                } else {
                    return Some(at + 1);
                }
            }
            _ => at += 1,
        }
    }
    None
}

/// Where the text of the block scalar whose indicator is at `start` ends,
/// looking no further than `limit`: the lines after the indicator's that
/// are blank or indented as far as the first of them that is not.
fn block_scalar_end(text: &str, start: usize, limit: usize) -> usize {
    let limit = limit.min(text.len());
    let Some(first) = text[start..limit]
        .find('\n')
        .map(|newline| start + newline + 1)
    else {
        return start;
    };
    let mut indent: Option<usize> = None;
    let mut end = first;
    let mut at = first;
    for line in text[first..limit].split_inclusive('\n') {
        let content = line.trim_end_matches(['\n', '\r']);
        let blanks = content.len() - content.trim_start_matches(' ').len();
        if !content.trim().is_empty() {
            match indent {
                None => indent = Some(blanks),
                Some(indent) if blanks < indent => break,
                Some(_) => {}
            }
            end = at + content.len();
        }
        at += line.len();
    }
    end
}

/// A scalar the parser found from `start` to `end`.
///
/// Where it starts is exact. Where it ends is not always: the parser reads
/// on past a quoted scalar to the end of its line, comment included. So
/// the end is looked for here, and the parser's is the furthest it can be.
fn yaml_scalar(
    text: &str,
    start: usize,
    end: usize,
    style: saphyr_parser::ScalarStyle,
    is_key: bool,
    out: &mut Vec<Span>,
) {
    use saphyr_parser::ScalarStyle;

    let at = yaml_properties(text, start, end, out);
    if at >= end {
        // A node that is nothing but its anchor or tag.
        return;
    }
    let first = text.as_bytes()[at];
    let quoted_kind = if is_key {
        TokenKind::Property
    } else {
        TokenKind::String
    };
    match style {
        ScalarStyle::Plain => {
            // A comment ends a plain scalar, wherever the parser stopped.
            let scalar = &text[at..end];
            let scalar = scalar
                .find(" #")
                .map_or(scalar, |comment| &scalar[..comment]);
            let scalar = scalar.trim_end();
            let kind = if is_key {
                TokenKind::Property
            } else {
                plain_scalar(scalar)
            };
            out.push((at, at + scalar.len(), kind));
        }
        ScalarStyle::SingleQuoted | ScalarStyle::DoubleQuoted => {
            let escapes = match first {
                b'"' => Escapes::Backslash,
                b'\'' => Escapes::Doubled(b'\''),
                // Not where a quoted scalar starts: the lexer's reading
                // stands.
                _ => return,
            };
            if let Some(close) = closing_quote(text, at, end) {
                quoted(text, at, close, quoted_kind, escapes, out);
            }
        }
        ScalarStyle::Literal | ScalarStyle::Folded => {
            if !matches!(first, b'|' | b'>') {
                return;
            }
            // `|` or `>` with what says how to indent and how to end, then
            // the text from the next line on. What else is on the first
            // line is a comment, which is the lexer's.
            let header = text[at..end]
                .bytes()
                .take_while(|byte| matches!(byte, b'|' | b'>' | b'+' | b'-' | b'0'..=b'9'))
                .count();
            out.push((at, at + header, TokenKind::Operator));
            let close = block_scalar_end(text, at, end);
            if let Some(newline) = text[at..close].find('\n') {
                // Whole lines, as the lexer has them.
                for (line_start, line) in lines_from(text, at + newline + 1, close) {
                    out.push((line_start, line_start + line.len(), TokenKind::String));
                }
            }
        }
    }
}

/// The lines of `text` from `start` (the start of a line) to `end`, each
/// with the byte it starts at and without its terminator.
fn lines_from(text: &str, start: usize, end: usize) -> impl Iterator<Item = (usize, &str)> {
    let mut at = start;
    text[start..end.max(start)].split('\n').map(move |line| {
        let line_start = at;
        at += line.len() + 1;
        (line_start, line.strip_suffix('\r').unwrap_or(line))
    })
}

fn yaml(text: &str) -> Vec<Vec<Token>> {
    use saphyr_parser::{Event, Parser};

    let characters = Characters::of(text);
    let mut spans: Vec<Span> = Vec::new();
    // The collections the parser is inside of, innermost last: for a
    // mapping, whether what comes next is a key.
    let mut inside: Vec<Option<bool>> = Vec::new();
    // A node stands where a key or a value is expected: which one?
    fn takes_place(inside: &mut [Option<bool>]) -> bool {
        match inside.last_mut() {
            Some(Some(key_next)) => {
                let is_key = *key_next;
                *key_next = !is_key;
                is_key
            }
            _ => false,
        }
    }
    // The parser stops at the first mistake. What it read until then is
    // right, and from there on the lexer's reading stands.
    for (event, span) in Parser::new_from_str(text).map_while(Result::ok) {
        let start = characters.byte(span.start.index());
        let end = characters.byte(span.end.index());
        if start > end || !text.is_char_boundary(start) || !text.is_char_boundary(end) {
            continue;
        }
        // The bracket of a collection in flow style, after its properties.
        let bracket = |spans: &mut Vec<Span>| {
            let at = yaml_properties(text, start, end, spans);
            if at < end && matches!(text.as_bytes()[at], b'[' | b']' | b'{' | b'}') {
                spans.push((at, end, TokenKind::Punctuation));
            }
        };
        match event {
            Event::DocumentStart(_) | Event::DocumentEnd => {
                spans.push((start, end, TokenKind::Meta));
            }
            Event::Alias(_) => {
                takes_place(&mut inside);
                spans.push((start, end, TokenKind::Variable));
            }
            Event::Scalar(_, style, _, _) => {
                let is_key = takes_place(&mut inside);
                yaml_scalar(text, start, end, style, is_key, &mut spans);
            }
            Event::SequenceStart(..) => {
                takes_place(&mut inside);
                inside.push(None);
                bracket(&mut spans);
            }
            Event::MappingStart(..) => {
                takes_place(&mut inside);
                inside.push(Some(true));
                bracket(&mut spans);
            }
            Event::SequenceEnd | Event::MappingEnd => {
                inside.pop();
                bracket(&mut spans);
            }
            Event::StreamStart | Event::StreamEnd | Event::Nothing => {}
        }
    }

    let ranges = line_ranges(text);
    let mut lines = crate::lexical(Language::Yaml, text);
    for span in spans {
        lay_over(text, &ranges, &mut lines, span);
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::TokenKind as K;

    /// The tokens of `text` as `(text, kind)`, line by line.
    fn read(language: Language, text: &str) -> Vec<Vec<(String, TokenKind)>> {
        let lines = tokens(language, text).expect("the document is parsed");
        assert_eq!(lines.len(), text.split('\n').count(), "one list per line");
        text.split('\n')
            .zip(lines)
            .map(|(line, tokens)| {
                let mut end = 0;
                tokens
                    .iter()
                    .map(|token| {
                        assert!(token.start < token.end, "{token:?} in {line:?}");
                        assert!(token.start >= end, "overlap at {token:?} in {line:?}");
                        end = token.end;
                        (line[token.range()].to_owned(), token.kind)
                    })
                    .collect()
            })
            .collect()
    }

    fn line(language: Language, text: &str) -> Vec<(String, TokenKind)> {
        let mut lines = read(language, text);
        assert_eq!(lines.len(), 1, "{text:?}");
        lines.remove(0)
    }

    fn pairs(expected: &[(&str, TokenKind)]) -> Vec<(String, TokenKind)> {
        expected
            .iter()
            .map(|(text, kind)| ((*text).to_owned(), *kind))
            .collect()
    }

    #[test]
    fn toml_keys_values_and_tables() {
        assert_eq!(
            line(Language::Toml, "[package]"),
            pairs(&[("[package]", K::Heading)])
        );
        assert_eq!(
            line(Language::Toml, "[[bin.\"odd name\"]] # two"),
            pairs(&[("[[bin.\"odd name\"]]", K::Heading), ("# two", K::Comment)])
        );
        assert_eq!(
            line(Language::Toml, "name = \"quark\\n\""),
            pairs(&[
                ("name", K::Property),
                ("=", K::Operator),
                ("\"quark", K::String),
                ("\\n", K::StringEscape),
                ("\"", K::String),
            ])
        );
        // A literal string has no escapes; a dotted key is two keys.
        assert_eq!(
            line(Language::Toml, "a.'b c' = 'C:\\n'"),
            pairs(&[
                ("a", K::Property),
                (".", K::Punctuation),
                ("'b c'", K::Property),
                ("=", K::Operator),
                ("'C:\\n'", K::String),
            ])
        );
        assert_eq!(
            line(Language::Toml, "at = 1979-05-27T07:32:00Z"),
            pairs(&[
                ("at", K::Property),
                ("=", K::Operator),
                ("1979-05-27T07:32:00Z", K::Number),
            ])
        );
        assert_eq!(
            line(Language::Toml, "x = { on = true, n = [0xff, -1.5e3, inf] }"),
            pairs(&[
                ("x", K::Property),
                ("=", K::Operator),
                ("{", K::Punctuation),
                ("on", K::Property),
                ("=", K::Operator),
                ("true", K::Constant),
                (",", K::Punctuation),
                ("n", K::Property),
                ("=", K::Operator),
                ("[", K::Punctuation),
                ("0xff", K::Number),
                (",", K::Punctuation),
                ("-1.5e3", K::Number),
                (",", K::Punctuation),
                ("inf", K::Number),
                ("]", K::Punctuation),
                ("}", K::Punctuation),
            ])
        );
    }

    #[test]
    fn toml_strings_of_several_lines_and_mistakes() {
        let lines = read(
            Language::Toml,
            "text = \"\"\"\n  one \\u00e9\n  two\"\"\"\nnext = 1",
        );
        assert_eq!(
            lines[0],
            pairs(&[
                ("text", K::Property),
                ("=", K::Operator),
                ("\"\"\"", K::String)
            ])
        );
        // The indentation of a line inside the string is not part of it.
        assert_eq!(
            lines[1],
            pairs(&[("one ", K::String), ("\\u00e9", K::StringEscape)])
        );
        assert_eq!(lines[2], pairs(&[("two\"\"\"", K::String)]));
        assert_eq!(
            lines[3],
            pairs(&[("next", K::Property), ("=", K::Operator), ("1", K::Number)])
        );

        // A value that is nothing is marked, and the lines around it are
        // read all the same.
        let lines = read(Language::Toml, "ok = true\nbad = tru\nlater = 2");
        assert_eq!(lines[1].last(), Some(&("tru".to_owned(), K::Invalid)));
        assert_eq!(lines[2].last(), Some(&("2".to_owned(), K::Number)));
        // A header that is never closed does not make headings of the rest.
        let lines = read(Language::Toml, "[package\nname = 1");
        assert_eq!(lines[1][0], ("name".to_owned(), K::Property));
        // An unfinished string is a string, not an alarm.
        let lines = read(Language::Toml, "a = \"unfinished\nb = 2");
        assert!(
            lines[0].iter().all(|(_, kind)| *kind != K::Invalid),
            "{lines:?}"
        );
    }

    #[test]
    fn json_names_values_and_comments() {
        let lines = read(
            Language::Json,
            "{\n  // settings\n  \"name\": \"qu\\u0061rk\",\n  \"n\": [1, -2.5e3, true, null],\n}",
        );
        assert_eq!(lines[0], pairs(&[("{", K::Punctuation)]));
        assert_eq!(lines[1], pairs(&[("// settings", K::Comment)]));
        assert_eq!(
            lines[2],
            pairs(&[
                ("\"name\"", K::Property),
                (":", K::Punctuation),
                ("\"qu", K::String),
                ("\\u0061", K::StringEscape),
                ("rk\"", K::String),
                (",", K::Punctuation),
            ])
        );
        assert_eq!(
            lines[3],
            pairs(&[
                ("\"n\"", K::Property),
                (":", K::Punctuation),
                ("[", K::Punctuation),
                ("1", K::Number),
                (",", K::Punctuation),
                ("-2.5e3", K::Number),
                (",", K::Punctuation),
                ("true", K::Constant),
                (",", K::Punctuation),
                ("null", K::Constant),
                ("],", K::Punctuation),
            ])
        );
        // A string that holds what looks like a name and a colon is a string.
        assert_eq!(
            line(Language::Json, "[\"a\", \"b: c\"]"),
            pairs(&[
                ("[", K::Punctuation),
                ("\"a\"", K::String),
                (",", K::Punctuation),
                ("\"b: c\"", K::String),
                ("]", K::Punctuation),
            ])
        );
        // JSON5: names without quotes.
        assert_eq!(
            line(Language::Json, "{ unquoted: 'single' }")[1],
            ("unquoted".to_owned(), K::Property)
        );
    }

    #[test]
    fn json_with_a_mistake_is_read_by_the_lexer_and_marked() {
        let text = "{\n  \"a\": 1,\n  \"b\": oops,\n  \"c\": \"still read\"\n}";
        let lines = read(Language::Json, text);
        assert_eq!(lines[1][0], ("\"a\"".to_owned(), K::Property));
        assert!(
            lines[2].contains(&("oops".to_owned(), K::Invalid)),
            "{lines:?}"
        );
        assert_eq!(lines[3][0], ("\"c\"".to_owned(), K::Property));
        assert_eq!(lines[3][2], ("\"still read\"".to_owned(), K::String));
        // Valid and not: the same colours for what both can read.
        let valid = read(Language::Json, &text.replace("oops", "0"));
        assert_eq!(valid[1], lines[1]);
        assert_eq!(valid[3], lines[3]);
    }

    #[test]
    fn yaml_keys_scalars_and_indicators() {
        let lines = read(
            Language::Yaml,
            "%YAML 1.2\n---\nname: quark # the editor\nversion: 0.2\n\"quoted key\": 'it''s'\non: true\nitems:\n  - &first one\n  - *first\n  - !!str 3\nflow: {a: 1, b: [x, \"y\\n\"]}\n...",
        );
        assert_eq!(lines[0], pairs(&[("%YAML 1.2", K::Meta)]));
        assert_eq!(lines[1], pairs(&[("---", K::Meta)]));
        assert_eq!(
            lines[2],
            pairs(&[
                ("name", K::Property),
                (":", K::Punctuation),
                ("quark", K::String),
                ("# the editor", K::Comment),
            ])
        );
        assert_eq!(
            lines[3],
            pairs(&[
                ("version", K::Property),
                (":", K::Punctuation),
                ("0.2", K::Number)
            ])
        );
        assert_eq!(
            lines[4],
            pairs(&[
                ("\"quoted key\"", K::Property),
                (":", K::Punctuation),
                ("'it", K::String),
                ("''", K::StringEscape),
                ("s'", K::String),
            ])
        );
        assert_eq!(
            lines[5],
            pairs(&[
                ("on", K::Property),
                (":", K::Punctuation),
                ("true", K::Constant)
            ])
        );
        assert_eq!(
            lines[7],
            pairs(&[
                ("-", K::ListMarker),
                ("&first", K::Variable),
                ("one", K::String)
            ])
        );
        assert_eq!(
            lines[8],
            pairs(&[("-", K::ListMarker), ("*first", K::Variable)])
        );
        assert_eq!(
            lines[9],
            pairs(&[("-", K::ListMarker), ("!!str", K::Type), ("3", K::Number)])
        );
        assert_eq!(
            lines[10],
            pairs(&[
                ("flow", K::Property),
                (":", K::Punctuation),
                ("{", K::Punctuation),
                ("a", K::Property),
                (":", K::Punctuation),
                ("1", K::Number),
                (",", K::Punctuation),
                ("b", K::Property),
                (":", K::Punctuation),
                ("[", K::Punctuation),
                ("x", K::String),
                (",", K::Punctuation),
                ("\"y", K::String),
                ("\\n", K::StringEscape),
                ("\"", K::String),
                ("]}", K::Punctuation),
            ])
        );
        assert_eq!(lines[11], pairs(&[("...", K::Meta)]));
    }

    #[test]
    fn yaml_scalars_of_several_lines_end_where_they_end() {
        // What a lexer cannot know: the second line belongs to the string,
        // colon and all, and the block scalar ends with its indentation.
        let text = "about: \"a string\n  that goes on: and on\"\nplain: one\n  two\nscript: |-\n  echo \"hi\" # no comment\n  key: no key\nafter: 1";
        let lines = read(Language::Yaml, text);
        assert_eq!(
            lines[0],
            pairs(&[
                ("about", K::Property),
                (":", K::Punctuation),
                ("\"a string", K::String)
            ])
        );
        assert_eq!(lines[1], pairs(&[("that goes on: and on\"", K::String)]));
        assert_eq!(lines[3], pairs(&[("two", K::String)]));
        assert_eq!(
            lines[4],
            pairs(&[
                ("script", K::Property),
                (":", K::Punctuation),
                ("|-", K::Operator)
            ])
        );
        // Whole lines, indentation and all, as the lexer has them.
        assert_eq!(
            lines[5],
            pairs(&[("  echo \"hi\" # no comment", K::String)])
        );
        assert_eq!(lines[6], pairs(&[("  key: no key", K::String)]));
        assert_eq!(
            lines[7],
            pairs(&[
                ("after", K::Property),
                (":", K::Punctuation),
                ("1", K::Number)
            ])
        );
        // The lexer, for comparison, takes the second line for a mapping.
        assert_eq!(crate::lexical(Language::Yaml, text)[1][0].kind, K::Property);
    }

    #[test]
    fn plain_yaml_scalars_are_told_apart() {
        for number in [
            "1", "-2", "+3.5", "1e9", "0x1F", "0o17", ".inf", "-.Inf", ".NaN", ".5",
        ] {
            assert_eq!(plain_scalar(number), K::Number, "{number}");
        }
        for constant in ["true", "False", "null", "~", "yes", "off"] {
            assert_eq!(plain_scalar(constant), K::Constant, "{constant}");
        }
        for word in [
            "inf", "nan", "infinity", "1.2.3", "0x", "v1", "-", "truthy", "",
        ] {
            assert_eq!(plain_scalar(word), K::String, "{word:?}");
        }
    }

    #[test]
    fn yaml_with_a_mistake_keeps_what_the_parser_read() {
        let text = "first:\n  text: |\n    a: b\nsecond: [1, 2\nthird: 3";
        let lines = read(Language::Yaml, text);
        // Read by the parser: the block scalar's text is text.
        assert_eq!(lines[2], pairs(&[("    a: b", K::String)]));
        // Where the parser stopped, the lexer's reading stands.
        assert_eq!(lines[3][0], ("second".to_owned(), K::Property));
        assert_eq!(lines[4][0], ("third".to_owned(), K::Property));
        // A document that is one mistake from its first line on is the
        // lexer's altogether.
        assert_eq!(
            tokens(Language::Yaml, "[1, 2\n# note"),
            Some(crate::lexical(Language::Yaml, "[1, 2\n# note"))
        );
        // A key that is being typed: nothing above or below changes colour.
        let before = read(Language::Yaml, "a: 1\nb: two\nc: [x, y]");
        let typing = read(Language::Yaml, "a: 1\nb: two\nne\nc: [x, y]");
        assert_eq!(before[0], typing[0]);
        assert_eq!(before[1], typing[1]);
        assert_eq!(before[2], typing[3]);
    }

    #[test]
    fn yaml_in_other_scripts_is_placed_by_the_byte() {
        // The parser counts characters; tokens are bytes of a line.
        let lines = read(
            Language::Yaml,
            "größe: \"zwölf\\n\" # ü\nnamen:\n  - &erste Zoë\n  - 日本語: !!str 東京",
        );
        assert_eq!(
            lines[0],
            pairs(&[
                ("größe", K::Property),
                (":", K::Punctuation),
                ("\"zwölf", K::String),
                ("\\n", K::StringEscape),
                ("\"", K::String),
                ("# ü", K::Comment),
            ])
        );
        assert_eq!(
            lines[2],
            pairs(&[
                ("-", K::ListMarker),
                ("&erste", K::Variable),
                ("Zoë", K::String)
            ])
        );
        assert_eq!(
            lines[3],
            pairs(&[
                ("-", K::ListMarker),
                ("日本語", K::Property),
                (":", K::Punctuation),
                ("!!str", K::Type),
                ("東京", K::String),
            ])
        );
    }

    #[test]
    fn what_is_too_large_or_too_deep_is_left_to_the_lexer() {
        assert_eq!(tokens(Language::Rust, "fn main() {}"), None);
        let large = format!("a = \"{}\"", "x".repeat(MAX_BYTES));
        assert_eq!(tokens(Language::Toml, &large), None);
        let deep = format!(
            "{}1{}",
            "[".repeat(MAX_DEPTH + 1),
            "]".repeat(MAX_DEPTH + 1)
        );
        assert_eq!(tokens(Language::Json, &deep), None);
        assert_eq!(tokens(Language::Yaml, &format!("a: {deep}")), None);
        assert_eq!(tokens(Language::Toml, &format!("a = {deep}")), None);
        // At the limit it is parsed, on a small stack as well.
        let at_limit = format!("{}1{}", "[".repeat(MAX_DEPTH), "]".repeat(MAX_DEPTH));
        // Block collections nest without brackets, as deep as one likes.
        let yaml_at_limit = format!("{}a\nb:\n{}c: 1", "- ".repeat(400), " ".repeat(300));
        std::thread::Builder::new()
            .stack_size(512 * 1024)
            .spawn(move || {
                assert!(tokens(Language::Json, &at_limit).is_some());
                assert!(tokens(Language::Yaml, &format!("a: {at_limit}")).is_some());
                assert!(tokens(Language::Toml, &format!("a = {at_limit}")).is_some());
                assert!(tokens(Language::Yaml, &yaml_at_limit).is_some());
            })
            .unwrap()
            .join()
            .unwrap();
    }

    #[test]
    fn nothing_panics_on_truncated_or_mangled_documents() {
        let samples = [
            (
                Language::Toml,
                "# c\n[a.\"b\"]\nk = \"v\\u00e9\" # c\nd = 1979-05-27T07:32:00Z\nm = \"\"\"\n é \\\n\"\"\"\n[[t]]\nx = { a = [1, 2.0, true], 'q' = '''l''' }\n",
            ),
            (
                Language::Json,
                "{\n  // c\n  \"a\": [1, -2.5e3, true, null, \"é\\n\\u00e9\"], /* b */\n  'b': { c: 0x1F, },\n}\n",
            ),
            (
                Language::Yaml,
                "%TAG !e! tag:example.com,2000:\n--- # c\na: &x [1, \"é\\n\", 'it''s']\n? complex\n: !e!t value\nb: |+2\n    text é\n\nc: >-\n  folded\n  text\nd: *x\ne: {f: ~, g: !!str yes}\n- oops\n...\n",
            ),
        ];
        for (language, sample) in samples {
            let check = |text: &str| {
                if let Some(lines) = tokens(language, text) {
                    assert_eq!(lines.len(), text.split('\n').count());
                    for (line, tokens) in text.split('\n').zip(lines) {
                        let line = line.strip_suffix('\r').unwrap_or(line);
                        let mut end = 0u32;
                        for token in tokens {
                            assert!(token.start >= end && token.start < token.end);
                            assert!(line.is_char_boundary(token.start as usize));
                            assert!(
                                line.is_char_boundary(token.end as usize),
                                "{line:?} {token:?}"
                            );
                            assert!(token.end as usize <= line.len());
                            end = token.end;
                        }
                    }
                }
            };
            // Cut anywhere, a character taken out anywhere, a character
            // put in anywhere, and with the line ends of another system.
            for (at, _) in sample.char_indices() {
                check(&sample[..at]);
                check(&sample[at..]);
                let mut without = sample.to_owned();
                without.remove(at);
                check(&without);
                for inserted in [
                    "\"",
                    "'",
                    "[",
                    "{",
                    "}",
                    ":",
                    "\n",
                    "\\",
                    "#",
                    "\u{feff}",
                    "é",
                    "- ",
                    "? ",
                    "|",
                    ">",
                    "&",
                    "*",
                    "!",
                    "%",
                    ",",
                    "=",
                    ".",
                    "\t",
                    "\r",
                    "\u{c}",
                    "\n\n",
                    "                                                            ",
                ] {
                    let mut with = sample.to_owned();
                    with.insert_str(at, inserted);
                    check(&with);
                }
            }
            check(&sample.replace('\n', "\r\n"));
            check(&format!("\u{feff}{sample}"));
        }
    }
}
