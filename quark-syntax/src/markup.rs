// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! Lexers for markup: HTML and XML (with embedded scripts and styles), CSS
//! and Markdown (with fenced code in other languages).

use quark_protocol::Language;

use crate::{
    scan::{Lexer, NumberStyle, find_ignore_case, is_blank, is_ident_continue, is_ident_start},
    state::{Frame, str_flags, tag_kind},
    token::TokenKind,
};

// ---------------------------------------------------------------------------
// HTML and XML
// ---------------------------------------------------------------------------

pub(crate) fn html(lx: &mut Lexer<'_>) {
    loop {
        // HTML keeps at most one frame of its own, at the bottom of its part
        // of the stack; an embedded language's frames sit above it.
        match lx.frame(lx.base) {
            Some(Frame::MarkupComment) => {
                let start = lx.pos;
                match lx.src[start..].find("-->") {
                    Some(end) => {
                        lx.pos = start + end + 3;
                        lx.emit(start, lx.pos, TokenKind::Comment);
                        lx.truncate(lx.base);
                    }
                    None => return lx.emit_rest(TokenKind::Comment),
                }
            }
            Some(Frame::MarkupCdata) => {
                let start = lx.pos;
                match lx.src[start..].find("]]>") {
                    Some(end) => {
                        lx.pos = start + end + 3;
                        lx.emit(start, lx.pos, TokenKind::String);
                        lx.truncate(lx.base);
                    }
                    None => return lx.emit_rest(TokenKind::String),
                }
            }
            Some(Frame::MarkupDecl) => {
                let start = lx.pos;
                match lx.src[start..].find('>') {
                    Some(end) => {
                        lx.pos = start + end + 1;
                        lx.emit(start, lx.pos, TokenKind::Meta);
                        lx.truncate(lx.base);
                    }
                    None => return lx.emit_rest(TokenKind::Meta),
                }
            }
            Some(Frame::MarkupTag { kind, lang, quote }) => {
                if !tag_rest(lx, kind, lang, quote) {
                    return;
                }
            }
            Some(Frame::MarkupEmbed { lang, style }) => {
                // The content of <script> or <style>, up to its closing tag.
                let closing: &[u8] = if style { b"</style" } else { b"</script" };
                let start = lx.pos;
                let end = find_ignore_case(lx.bytes, start, closing);
                // The embedded language's frames sit above this one.
                let base = lx.base + 1;
                lx.embed(lang, start, end.unwrap_or(lx.len()), base);
                match end {
                    Some(end) => {
                        lx.truncate(lx.base);
                        lx.pos = end;
                    }
                    None => {
                        lx.pos = lx.len();
                        return;
                    }
                }
            }
            _ => {}
        }
        if lx.at_end() {
            return;
        }
        // Text up to the next tag.
        let start = lx.pos;
        let next = lx.src[start..]
            .find('<')
            .map_or(lx.len(), |index| start + index);
        entities(lx, start, next);
        lx.pos = next;
        if lx.at_end() {
            return;
        }
        if lx.looking_at("<!--") {
            lx.push(Frame::MarkupComment);
        } else if lx.looking_at("<![CDATA[") {
            lx.push(Frame::MarkupCdata);
        } else if lx.looking_at("<!") || lx.looking_at("<?") {
            lx.push(Frame::MarkupDecl);
        } else {
            tag_open(lx);
        }
    }
}

/// Colour `&name;` references in text.
fn entities(lx: &mut Lexer<'_>, start: usize, end: usize) {
    let mut index = start;
    while index < end {
        if lx.byte(index) == b'&' {
            let stop = (index + 1..end.min(index + 12)).find(|i| lx.byte(*i) == b';');
            if let Some(stop) = stop
                && (index + 1..stop)
                    .all(|i| lx.byte(i).is_ascii_alphanumeric() || lx.byte(i) == b'#')
            {
                lx.emit(index, stop + 1, TokenKind::StringEscape);
                index = stop + 1;
                continue;
            }
        }
        index += 1;
    }
}

/// `<name` or `</name` at the cursor.
fn tag_open(lx: &mut Lexer<'_>) {
    let start = lx.pos;
    lx.pos += 1;
    let closing = lx.peek() == b'/';
    if closing {
        lx.pos += 1;
    }
    if !is_ident_start(lx.peek()) {
        // A stray `<`.
        lx.pos = start + 1;
        return;
    }
    lx.emit(start, lx.pos, TokenKind::Punctuation);
    let name_start = lx.pos;
    lx.eat_while(|b| is_ident_continue(b) || matches!(b, b'-' | b':' | b'.'));
    let name = lx.text(name_start, lx.pos);
    lx.emit_from(name_start, TokenKind::Tag);
    let (kind, lang) = if closing || lx.lang == Language::Xml {
        (tag_kind::OTHER, Language::PlainText)
    } else if name.eq_ignore_ascii_case("script") {
        (tag_kind::SCRIPT, Language::JavaScript)
    } else if name.eq_ignore_ascii_case("style") {
        (tag_kind::STYLE, Language::Css)
    } else {
        (tag_kind::OTHER, Language::PlainText)
    };
    lx.push(Frame::MarkupTag {
        kind,
        lang,
        quote: 0,
    });
}

/// The attributes of a tag, up to `>`. Returns whether the tag closed.
fn tag_rest(lx: &mut Lexer<'_>, kind: u8, mut lang: Language, quote: u8) -> bool {
    if quote != 0 {
        if !lx.quoted(lx.pos, quote, TokenKind::String, 0) {
            return false;
        }
        lx.set_top(Frame::MarkupTag {
            kind,
            lang,
            quote: 0,
        });
    }
    let mut last_name: &str = "";
    loop {
        lx.skip_blanks();
        if lx.at_end() {
            lx.set_top(Frame::MarkupTag {
                kind,
                lang,
                quote: 0,
            });
            return false;
        }
        let c = lx.peek();
        match c {
            b'>' => {
                lx.emit_byte(TokenKind::Punctuation);
                lx.pop();
                match kind {
                    tag_kind::SCRIPT => {
                        lx.push(Frame::MarkupEmbed { lang, style: false });
                    }
                    tag_kind::STYLE => {
                        lx.push(Frame::MarkupEmbed { lang, style: true });
                    }
                    _ => {}
                }
                return true;
            }
            b'/' | b'?' => lx.emit_byte(TokenKind::Punctuation),
            b'=' => lx.emit_byte(TokenKind::Operator),
            b'"' | b'\'' => {
                let start = lx.pos;
                lx.pos += 1;
                let closed = lx.quoted(start, c, TokenKind::String, 0);
                if kind == tag_kind::SCRIPT && last_name.eq_ignore_ascii_case("type") {
                    let value = lx.text(start, lx.pos).to_ascii_lowercase();
                    if value.contains("json") {
                        lang = Language::Json;
                    } else if value.contains("typescript") {
                        lang = Language::TypeScript;
                    }
                }
                if !closed {
                    lx.set_top(Frame::MarkupTag {
                        kind,
                        lang,
                        quote: c,
                    });
                    return false;
                }
            }
            _ if is_ident_start(c) || matches!(c, b'@' | b':' | b'#' | b'*' | b'(' | b'[') => {
                let start = lx.pos;
                lx.pos += 1;
                lx.eat_while(|b| {
                    is_ident_continue(b) || matches!(b, b'-' | b':' | b'.' | b'@' | b')' | b']')
                });
                last_name = lx.text(start, lx.pos);
                lx.emit_from(start, TokenKind::AttributeName);
            }
            _ => {
                // An unquoted value or stray character.
                let start = lx.pos;
                lx.eat_while(|b| !is_blank(b) && b != b'>');
                if lx.pos == start {
                    lx.bump_char();
                } else if lx.src.is_char_boundary(lx.pos) {
                    lx.emit_from(start, TokenKind::String);
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// CSS
// ---------------------------------------------------------------------------

pub(crate) fn css(lx: &mut Lexer<'_>) {
    let (mut depth, mut value) = match lx.top() {
        Some(Frame::BlockComment { depth, doc }) => {
            lx.resume_block_comment(depth, doc, false);
            match lx.top() {
                Some(Frame::Css { depth, value }) => (depth, value),
                _ => (0, false),
            }
        }
        Some(Frame::Css { depth, value }) => (depth, value),
        _ => (0, false),
    };
    if matches!(lx.top(), Some(Frame::BlockComment { .. })) {
        return;
    }
    if let Some(Frame::Css { .. }) = lx.top() {
        lx.pop();
    }
    while !lx.at_end() {
        let c = lx.peek();
        match c {
            _ if is_blank(c) => lx.skip_blanks(),
            b'/' if lx.peek_at(1) == b'*' => {
                // Keep our own frame below the comment's.
                lx.push(Frame::Css { depth, value });
                lx.open_block_comment(false, false);
                if matches!(lx.top(), Some(Frame::BlockComment { .. })) {
                    return;
                }
                lx.pop();
            }
            b'/' if lx.peek_at(1) == b'/' => lx.emit_rest(TokenKind::Comment),
            b'"' | b'\'' => {
                let start = lx.pos;
                lx.pos += 1;
                lx.quoted(start, c, TokenKind::String, str_flags::ESCAPES);
            }
            b'{' => {
                depth = depth.saturating_add(1);
                value = false;
                lx.emit_byte(TokenKind::Punctuation);
            }
            b'}' => {
                depth = depth.saturating_sub(1);
                value = false;
                lx.emit_byte(TokenKind::Punctuation);
            }
            b';' => {
                value = false;
                lx.emit_byte(TokenKind::Punctuation);
            }
            b':' if depth > 0 && !value => {
                // A declaration's colon, unless this is a nested selector
                // such as `&:hover {`.
                let rest = &lx.src[lx.pos..];
                let brace = rest.find('{');
                let semicolon = rest.find(';');
                let nested = match (brace, semicolon) {
                    (Some(brace), Some(semicolon)) => brace < semicolon,
                    (Some(_), None) => true,
                    _ => false,
                };
                if nested {
                    selector_part(lx);
                } else {
                    value = true;
                    lx.emit_byte(TokenKind::Punctuation);
                }
            }
            b'@' => {
                let start = lx.pos;
                lx.pos += 1;
                lx.eat_while(|b| is_ident_continue(b) || b == b'-');
                lx.emit_from(start, TokenKind::Keyword);
            }
            b'#' if value || depth == 0 => {
                let start = lx.pos;
                lx.pos += 1;
                lx.eat_while(|b| is_ident_continue(b) || b == b'-');
                // A colour in a value, an id in a selector.
                lx.emit_from(start, TokenKind::Constant);
            }
            b'!' if value => {
                let start = lx.pos;
                lx.pos += 1;
                lx.eat_while(is_ident_continue);
                lx.emit_from(start, TokenKind::Keyword);
            }
            b'0'..=b'9' | b'.' if c != b'.' || lx.peek_at(1).is_ascii_digit() => {
                lx.number(NumberStyle::default());
                // The unit joins the number's token.
                let unit = lx.pos;
                lx.eat_while(|b| b.is_ascii_alphabetic() || b == b'%');
                lx.emit_from(unit, TokenKind::Number);
            }
            b'-' if lx.peek_at(1) == b'-' => {
                let start = lx.pos;
                lx.eat_while(|b| is_ident_continue(b) || b == b'-');
                lx.emit_from(start, TokenKind::Variable);
            }
            _ if !value && depth == 0 => selector_part(lx),
            _ if is_ident_start(c) || c == b'-' => {
                let start = lx.pos;
                lx.pos += 1;
                lx.eat_while(|b| is_ident_continue(b) || b == b'-');
                let kind = if lx.peek() == b'(' {
                    Some(TokenKind::Function)
                } else if value {
                    None
                } else {
                    // A property — or, in nested rules, a selector, which is
                    // followed by a block rather than a semicolon.
                    let (_, next) = lx.next_non_blank(lx.pos);
                    let rest = &lx.src[lx.pos..];
                    let selector = match (rest.find('{'), rest.find(';')) {
                        (Some(brace), Some(semicolon)) => brace < semicolon,
                        (Some(_), None) => true,
                        _ => false,
                    };
                    Some(if next == b':' && !selector {
                        TokenKind::Property
                    } else {
                        TokenKind::Tag
                    })
                };
                if let Some(kind) = kind {
                    lx.emit_from(start, kind);
                }
            }
            b'.' | b'&' | b'*' | b'>' | b'+' | b'~' | b'[' if !value => selector_part(lx),
            b'(' | b')' | b',' | b'[' | b']' => lx.emit_byte(TokenKind::Punctuation),
            _ => lx.bump_char(),
        }
    }
    if depth > 0 || value {
        lx.push(Frame::Css { depth, value });
    }
}

/// One piece of a selector at the cursor.
fn selector_part(lx: &mut Lexer<'_>) {
    let c = lx.peek();
    let start = lx.pos;
    match c {
        b'.' => {
            lx.pos += 1;
            lx.eat_while(|b| is_ident_continue(b) || b == b'-' || b == b'\\');
            lx.emit_from(start, TokenKind::Type);
        }
        b':' => {
            lx.eat_while(|b| b == b':');
            lx.eat_while(|b| is_ident_continue(b) || b == b'-');
            lx.emit_from(start, TokenKind::Attribute);
        }
        b'[' => {
            lx.eat_while(|b| b != b']' && b < 0x80);
            if lx.peek() == b']' {
                lx.pos += 1;
            }
            lx.emit_from(start, TokenKind::AttributeName);
        }
        b'>' | b'+' | b'~' | b'*' | b'&' => lx.emit_byte(TokenKind::Operator),
        b',' | b'(' | b')' => lx.emit_byte(TokenKind::Punctuation),
        _ if is_ident_start(c) => {
            lx.eat_while(|b| is_ident_continue(b) || b == b'-');
            lx.emit_from(start, TokenKind::Tag);
        }
        _ => lx.bump_char(),
    }
}

// ---------------------------------------------------------------------------
// Markdown
// ---------------------------------------------------------------------------

/// The run of `ch` at the start of `text` (after up to three spaces), as
/// `(indent, length)`, when it is long enough to be a code fence.
fn fence(text: &str) -> Option<(usize, u8, u8)> {
    let indent = text.len() - text.trim_start_matches(' ').len();
    if indent > 3 {
        return None;
    }
    let rest = &text.as_bytes()[indent..];
    let ch = *rest.first()?;
    if ch != b'`' && ch != b'~' {
        return None;
    }
    let len = rest.iter().take_while(|b| **b == ch).count();
    (len >= 3).then_some((indent, ch, len.min(255) as u8))
}

pub(crate) fn markdown(lx: &mut Lexer<'_>) {
    let first_line = lx.stack_len() == lx.base;
    if first_line {
        lx.push(Frame::MdBody { para: false });
        if lx.src.trim_end() == "---" || lx.src.trim_end() == "+++" {
            lx.emit_rest(TokenKind::Meta);
            lx.push(Frame::MdFrontMatter {
                toml: lx.src.starts_with('+'),
            });
            return;
        }
    }
    // Frames: [MdBody] then optionally [MdFrontMatter | MdFence, embedded…].
    let own = lx.frame(lx.base + 1);
    match own {
        Some(Frame::MdFrontMatter { toml }) => {
            let closer = if toml { "+++" } else { "---" };
            if lx.src.trim_end() == closer {
                lx.truncate(lx.base + 1);
                lx.emit_rest(TokenKind::Meta);
            } else {
                let base = lx.base + 2;
                let end = lx.len();
                lx.embed(
                    if toml { Language::Toml } else { Language::Yaml },
                    0,
                    end,
                    base,
                );
                lx.pos = end;
            }
            return;
        }
        Some(Frame::MdFence { ch, len, lang, .. }) => {
            if let Some((_, closing_ch, closing_len)) = fence(lx.src) {
                let rest = lx
                    .src
                    .trim_start_matches(' ')
                    .trim_start_matches(char::from(ch))
                    .trim();
                if closing_ch == ch && closing_len >= len && rest.is_empty() {
                    lx.truncate(lx.base + 1);
                    lx.emit_rest(TokenKind::Meta);
                    return;
                }
            }
            let base = lx.base + 2;
            let end = lx.len();
            lx.embed(lang, 0, end, base);
            lx.pos = end;
            return;
        }
        _ => lx.truncate(lx.base + 1),
    }
    let was_paragraph = matches!(lx.frame(lx.base), Some(Frame::MdBody { para: true }));
    let mut paragraph = false;

    let trimmed = lx.src.trim_start();
    let indent = lx.len() - trimmed.len();
    lx.pos = indent;

    if let Some((_, ch, len)) = fence(lx.src) {
        let info = trimmed.trim_start_matches(char::from(ch)).trim();
        // An opening backtick fence cannot contain backticks in its info.
        if ch == b'~' || !info.contains('`') {
            lx.emit_rest(TokenKind::Meta);
            lx.push(Frame::MdFence {
                ch,
                len,
                lang: crate::language_from_fence(info),
                quoted: false,
            });
            lx.set_frame(lx.base, Frame::MdBody { para: false });
            return;
        }
    }
    if trimmed.is_empty() {
        lx.set_frame(lx.base, Frame::MdBody { para: false });
        return;
    }
    let bytes = trimmed.as_bytes();
    // Headings.
    if bytes[0] == b'#' && indent <= 3 {
        let level = bytes.iter().take_while(|b| **b == b'#').count();
        if level <= 6 && matches!(bytes.get(level), None | Some(b' ' | b'\t')) {
            lx.emit_rest(TokenKind::Heading);
            lx.set_frame(lx.base, Frame::MdBody { para: false });
            return;
        }
    }
    // Setext underlines and rules.
    let only = |ch: u8| {
        trimmed.trim_end().bytes().all(|b| b == ch || b == b' ')
            && trimmed.bytes().filter(|b| *b == ch).count() >= 3
    };
    if was_paragraph
        && indent <= 3
        && (trimmed.trim_end().bytes().all(|b| b == b'=')
            || trimmed.trim_end().bytes().all(|b| b == b'-'))
    {
        lx.emit_rest(TokenKind::Heading);
        lx.set_frame(lx.base, Frame::MdBody { para: false });
        return;
    }
    if indent <= 3 && (only(b'-') || only(b'*') || only(b'_')) {
        lx.emit_rest(TokenKind::Meta);
        lx.set_frame(lx.base, Frame::MdBody { para: false });
        return;
    }
    // Block quotes.
    while lx.peek() == b'>' {
        lx.emit_byte(TokenKind::Quote);
        lx.skip_blanks();
    }
    // List markers.
    let c = lx.peek();
    if matches!(c, b'-' | b'*' | b'+') && is_blank(lx.peek_at(1)) {
        lx.emit_byte(TokenKind::ListMarker);
        lx.skip_blanks();
        // Task list boxes.
        if lx.looking_at("[ ]") || lx.looking_at("[x]") || lx.looking_at("[X]") {
            lx.emit(lx.pos, lx.pos + 3, TokenKind::ListMarker);
            lx.pos += 3;
        }
    } else if c.is_ascii_digit() {
        let start = lx.pos;
        lx.eat_while(|b| b.is_ascii_digit());
        if matches!(lx.peek(), b'.' | b')') && (is_blank(lx.peek_at(1)) || lx.pos + 1 == lx.len()) {
            lx.pos += 1;
            lx.emit_from(start, TokenKind::ListMarker);
        } else {
            lx.pos = start;
        }
        paragraph = true;
    } else {
        paragraph = true;
    }
    inline(lx);
    lx.set_frame(lx.base, Frame::MdBody { para: paragraph });
}

/// Inline Markdown from the cursor to the end of the line.
fn inline(lx: &mut Lexer<'_>) {
    while !lx.at_end() {
        let c = lx.peek();
        match c {
            b'\\' => {
                let start = lx.pos;
                lx.pos += 1;
                lx.bump_char();
                lx.emit_from(start, TokenKind::StringEscape);
            }
            b'`' => {
                let start = lx.pos;
                let ticks = lx.bytes[start..].iter().take_while(|b| **b == b'`').count();
                let closer = "`".repeat(ticks);
                match lx.src[start + ticks..].find(&closer) {
                    Some(end) => {
                        lx.pos = start + ticks + end + ticks;
                        lx.emit_from(start, TokenKind::InlineCode);
                    }
                    None => lx.pos += ticks,
                }
            }
            b'*' | b'_' => {
                let start = lx.pos;
                let run = lx.bytes[start..]
                    .iter()
                    .take_while(|b| **b == c)
                    .count()
                    .min(3);
                // Underscores inside words are not emphasis.
                let inside_word =
                    c == b'_' && start > 0 && lx.byte(start - 1).is_ascii_alphanumeric();
                let opener_ok =
                    !is_blank(lx.byte(start + run)) && start + run < lx.len() && !inside_word;
                let marker = &lx.src[start..start + run];
                let closing = opener_ok
                    .then(|| lx.src[start + run..].find(marker))
                    .flatten();
                match closing {
                    Some(end) if end > 0 => {
                        lx.pos = start + run + end + run;
                        lx.emit_from(
                            start,
                            if run >= 2 {
                                TokenKind::Strong
                            } else {
                                TokenKind::Emphasis
                            },
                        );
                    }
                    _ => lx.pos += run,
                }
            }
            b'~' if lx.peek_at(1) == b'~' => {
                let start = lx.pos;
                match lx.src[start + 2..].find("~~") {
                    Some(end) => {
                        lx.pos = start + 2 + end + 2;
                        lx.emit_from(start, TokenKind::Deleted);
                    }
                    None => lx.pos += 2,
                }
            }
            b'!' if lx.peek_at(1) == b'[' => lx.pos += 1,
            b'[' => {
                let start = lx.pos;
                // [text](target) or [text][reference]
                let close = lx.src[start..].find(']').map(|index| start + index);
                match close {
                    Some(close) if matches!(lx.byte(close + 1), b'(' | b'[') => {
                        let closer = if lx.byte(close + 1) == b'(' { ')' } else { ']' };
                        match lx.src[close + 1..].find(closer) {
                            Some(end) => {
                                lx.pos = close + 1 + end + 1;
                                lx.emit_from(start, TokenKind::Link);
                            }
                            None => lx.pos += 1,
                        }
                    }
                    Some(close)
                        if lx.byte(close + 1) == b':' && lx.src[..start].trim().is_empty() =>
                    {
                        // A link reference definition.
                        lx.emit_rest(TokenKind::Link);
                    }
                    _ => lx.pos += 1,
                }
            }
            b'<' => {
                let start = lx.pos;
                if lx.looking_at("<!--") {
                    match lx.src[start..].find("-->") {
                        Some(end) => {
                            lx.pos = start + end + 3;
                            lx.emit_from(start, TokenKind::Comment);
                        }
                        None => lx.emit_rest(TokenKind::Comment),
                    }
                } else {
                    let close = lx.src[start..].find('>').map(|index| start + index);
                    match close {
                        Some(close)
                            if lx.text(start + 1, close).contains("://")
                                || lx.text(start + 1, close).contains('@') =>
                        {
                            lx.pos = close + 1;
                            lx.emit_from(start, TokenKind::Link);
                        }
                        Some(close)
                            if is_ident_start(lx.byte(start + 1)) || lx.byte(start + 1) == b'/' =>
                        {
                            lx.pos = close + 1;
                            lx.emit_from(start, TokenKind::Tag);
                        }
                        _ => lx.pos += 1,
                    }
                }
            }
            b'h' if lx.looking_at("http://") || lx.looking_at("https://") => {
                let start = lx.pos;
                lx.eat_while(|b| {
                    !is_blank(b) && !matches!(b, b')' | b'>' | b'"' | b'\'') && b < 0x80
                });
                lx.emit_from(start, TokenKind::Link);
            }
            _ => lx.bump_char(),
        }
    }
}
