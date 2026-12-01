// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! Lexers for data and configuration formats: JSON, TOML, YAML, INI,
//! Dockerfiles, Makefiles and diffs.

use quark_protocol::Language;

use crate::{
    scan::{Lexer, NumberStyle, is_blank, is_ident_continue, is_ident_start},
    state::{Frame, str_flags},
    token::TokenKind,
};

// ---------------------------------------------------------------------------
// JSON (comments tolerated, as in JSONC)
// ---------------------------------------------------------------------------

pub(crate) fn json(lx: &mut Lexer<'_>) {
    if let Some(Frame::BlockComment { depth, doc }) = lx.top() {
        lx.resume_block_comment(depth, doc, false);
    }
    while !lx.at_end() {
        let c = lx.peek();
        match c {
            _ if is_blank(c) => lx.skip_blanks(),
            b'/' if lx.peek_at(1) == b'/' => lx.emit_rest(TokenKind::Comment),
            b'/' if lx.peek_at(1) == b'*' => lx.open_block_comment(false, false),
            b'"' => {
                // A string followed by a colon is a key.
                let start = lx.pos;
                let mut end = start + 1;
                while end < lx.len() && lx.byte(end) != b'"' {
                    if lx.byte(end) == b'\\' {
                        end += 1;
                    }
                    end += 1;
                }
                let is_key = lx.next_non_blank(end + 1).1 == b':';
                lx.pos += 1;
                lx.quoted(
                    start,
                    b'"',
                    if is_key {
                        TokenKind::Property
                    } else {
                        TokenKind::String
                    },
                    str_flags::ESCAPES,
                );
            }
            b'-' | b'0'..=b'9' => {
                if c == b'-' {
                    lx.emit_byte(TokenKind::Number);
                }
                if lx.peek().is_ascii_digit() {
                    lx.number(NumberStyle::default());
                }
            }
            _ if is_ident_start(c) => {
                let start = lx.pos;
                let word = lx.eat_ident();
                let kind = if matches!(word, "true" | "false" | "null") {
                    TokenKind::Constant
                } else {
                    TokenKind::Invalid
                };
                lx.emit_from(start, kind);
            }
            b'{' | b'}' | b'[' | b']' | b',' | b':' => lx.emit_byte(TokenKind::Punctuation),
            _ => lx.bump_char(),
        }
    }
}

// ---------------------------------------------------------------------------
// TOML
// ---------------------------------------------------------------------------

pub(crate) fn toml(lx: &mut Lexer<'_>) {
    let mut in_value = false;
    if let Some(Frame::Str { quote, flags }) = lx.top() {
        if lx.quoted(lx.pos, quote, TokenKind::String, flags) {
            lx.pop();
        }
        in_value = true;
    } else {
        let (first, byte) = lx.next_non_blank(0);
        if byte == b'[' && lx.stack_len() == lx.base {
            // A table header: `[package]`, `[[bin]]`.
            let end = lx.src.find('#').unwrap_or(lx.len());
            lx.emit(first, lx.src[..end].trim_end().len(), TokenKind::Heading);
            lx.pos = end;
        }
    }
    while !lx.at_end() {
        let c = lx.peek();
        match c {
            _ if is_blank(c) => lx.skip_blanks(),
            b'#' => lx.emit_rest(TokenKind::Comment),
            b'=' => {
                lx.emit_byte(TokenKind::Operator);
                in_value = true;
            }
            b'"' | b'\'' => {
                let start = lx.pos;
                let triple = lx.peek_at(1) == c && lx.peek_at(2) == c;
                let mut flags = if c == b'"' { str_flags::ESCAPES } else { 0 };
                if triple {
                    flags |= str_flags::TRIPLE;
                    lx.pos += 3;
                } else {
                    lx.pos += 1;
                }
                let kind = if in_value {
                    TokenKind::String
                } else {
                    TokenKind::Property
                };
                if !lx.quoted(start, c, kind, flags) && triple {
                    lx.push(Frame::Str { quote: c, flags });
                }
            }
            b'[' | b']' | b'{' | b'}' | b',' | b'.' => lx.emit_byte(TokenKind::Punctuation),
            _ if !in_value && (is_ident_continue(c) || c == b'-') => {
                let start = lx.pos;
                lx.eat_while(|b| is_ident_continue(b) || b == b'-');
                lx.emit_from(start, TokenKind::Property);
            }
            _ if in_value && (c.is_ascii_digit() || matches!(c, b'+' | b'-')) => {
                // Numbers, dates and times.
                let start = lx.pos;
                lx.eat_while(|b| {
                    b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b':' | b'.' | b'_')
                });
                lx.emit_from(start, TokenKind::Number);
            }
            _ if in_value && is_ident_start(c) => {
                let start = lx.pos;
                let word = lx.eat_ident();
                let kind = match word {
                    "true" | "false" => Some(TokenKind::Constant),
                    "inf" | "nan" => Some(TokenKind::Number),
                    // An inline table's key.
                    _ => Some(TokenKind::Property),
                };
                if let Some(kind) = kind {
                    lx.emit_from(start, kind);
                }
            }
            _ => lx.bump_char(),
        }
    }
}

// ---------------------------------------------------------------------------
// YAML
// ---------------------------------------------------------------------------

fn indentation(lx: &Lexer<'_>) -> u16 {
    lx.next_non_blank(0).0.min(u16::MAX as usize) as u16
}

pub(crate) fn yaml(lx: &mut Lexer<'_>) {
    if let Some(Frame::YamlBlock { indent }) = lx.top() {
        // A block scalar lasts while lines are blank or indented further.
        if lx.src.trim().is_empty() || indentation(lx) > indent {
            lx.emit_rest(TokenKind::String);
            return;
        }
        lx.pop();
    }
    let (first, _) = lx.next_non_blank(0);
    lx.pos = first;
    if lx.looking_at("---") || lx.looking_at("...") {
        lx.emit(first, first + 3, TokenKind::Meta);
        lx.pos += 3;
    } else if first == 0 && lx.peek() == b'%' {
        // A directive (`%YAML 1.2`, `%TAG ! tag:example.com,2000:`): no
        // scalar can start with a percent sign.
        let end = lx.src.find(" #").unwrap_or(lx.len());
        lx.emit(0, lx.src[..end].trim_end().len(), TokenKind::Meta);
        lx.pos = end;
    }
    // Whether a key may start here (line start, after `- ` or in a flow map).
    let mut key_position = true;
    while !lx.at_end() {
        let c = lx.peek();
        match c {
            _ if is_blank(c) => lx.skip_blanks(),
            b'#' if lx.pos == 0 || is_blank(lx.byte(lx.pos - 1)) => {
                lx.emit_rest(TokenKind::Comment)
            }
            b'-' if is_blank(lx.peek_at(1)) || lx.pos + 1 == lx.len() => {
                lx.emit_byte(TokenKind::ListMarker)
            }
            b'"' | b'\'' => {
                let start = lx.pos;
                lx.pos += 1;
                let flags = if c == b'"' {
                    str_flags::ESCAPES
                } else {
                    str_flags::DOUBLED
                };
                // A quoted key is still a key.
                let mut probe = start + 1;
                while probe < lx.len() && lx.byte(probe) != c {
                    probe += 1;
                }
                let is_key = key_position && lx.next_non_blank(probe + 1).1 == b':';
                lx.quoted(
                    start,
                    c,
                    if is_key {
                        TokenKind::Property
                    } else {
                        TokenKind::String
                    },
                    flags,
                );
                key_position = false;
            }
            b'&' | b'*' if is_ident_start(lx.peek_at(1)) => {
                let start = lx.pos;
                lx.pos += 1;
                lx.eat_while(|b| is_ident_continue(b) || b == b'-');
                lx.emit_from(start, TokenKind::Variable);
            }
            b'!' => {
                let start = lx.pos;
                lx.eat_while(|b| !is_blank(b));
                lx.emit_from(start, TokenKind::Type);
            }
            b'|' | b'>'
                if lx.src[lx.pos + 1..]
                    .trim_start_matches(['+', '-', '1', '2', '3', '4', '5', '6', '7', '8', '9'])
                    .trim()
                    .is_empty() =>
            {
                lx.emit_rest(TokenKind::Operator);
                let indent = indentation(lx);
                lx.push(Frame::YamlBlock { indent });
                return;
            }
            b'{' | b'[' | b',' => {
                lx.emit_byte(TokenKind::Punctuation);
                key_position = true;
            }
            b'}' | b']' => lx.emit_byte(TokenKind::Punctuation),
            b':' if is_blank(lx.peek_at(1)) || lx.pos + 1 == lx.len() => {
                lx.emit_byte(TokenKind::Punctuation);
                key_position = false;
            }
            _ => {
                // A plain scalar: up to `: `, ` #`, or a flow separator.
                let start = lx.pos;
                let mut end = start;
                let mut is_key = false;
                while end < lx.len() {
                    let b = lx.byte(end);
                    if b == b':' && (is_blank(lx.byte(end + 1)) || end + 1 == lx.len()) {
                        is_key = key_position;
                        break;
                    }
                    if b == b'#' && end > start && is_blank(lx.byte(end - 1)) {
                        break;
                    }
                    if matches!(b, b',' | b'}' | b']') && lx.src[..start].contains(['{', '[']) {
                        break;
                    }
                    end += 1;
                }
                let text = lx.text(start, end).trim_end();
                let end = start + text.len();
                let kind = if is_key {
                    Some(TokenKind::Property)
                } else {
                    match text {
                        "true" | "false" | "null" | "~" | "yes" | "no" | "on" | "off" | "True"
                        | "False" | "Null" => Some(TokenKind::Constant),
                        _ if text.parse::<f64>().is_ok() => Some(TokenKind::Number),
                        _ => Some(TokenKind::String),
                    }
                };
                if let Some(kind) = kind {
                    lx.emit(start, end, kind);
                }
                lx.pos = end.max(start + 1).min(lx.len());
                while !lx.src.is_char_boundary(lx.pos) {
                    lx.pos += 1;
                }
                key_position = false;
            }
        }
    }
}

// ---------------------------------------------------------------------------
// INI and similar
// ---------------------------------------------------------------------------

pub(crate) fn ini(lx: &mut Lexer<'_>) {
    let (first, byte) = lx.next_non_blank(0);
    lx.pos = first;
    match byte {
        b'#' | b';' => lx.emit_rest(TokenKind::Comment),
        b'[' => {
            let end = lx.src.find(']').map_or(lx.len(), |index| index + 1);
            lx.emit(first, end, TokenKind::Heading);
            lx.pos = end;
            let rest = lx.pos;
            lx.pos = lx.len();
            if lx.text(rest, lx.len()).trim_start().starts_with(['#', ';']) {
                lx.emit(rest, lx.len(), TokenKind::Comment);
            }
        }
        _ => {
            let Some(separator) = lx.src.find(['=', ':']) else {
                return;
            };
            let key_end = lx.src[..separator].trim_end().len();
            lx.emit(first, key_end, TokenKind::Property);
            lx.emit(separator, separator + 1, TokenKind::Operator);
            let (value, _) = lx.next_non_blank(separator + 1);
            let text = lx.text(value, lx.len()).trim_end();
            let kind = match text {
                "true" | "false" | "yes" | "no" | "on" | "off" => TokenKind::Constant,
                _ if text.parse::<f64>().is_ok() => TokenKind::Number,
                _ => TokenKind::String,
            };
            lx.emit(value, value + text.len(), kind);
            lx.pos = lx.len();
        }
    }
}

// ---------------------------------------------------------------------------
// Dockerfile
// ---------------------------------------------------------------------------

const DOCKER_INSTRUCTIONS: &[&str] = &[
    "ADD",
    "ARG",
    "CMD",
    "COPY",
    "ENTRYPOINT",
    "ENV",
    "EXPOSE",
    "FROM",
    "HEALTHCHECK",
    "LABEL",
    "MAINTAINER",
    "ONBUILD",
    "RUN",
    "SHELL",
    "STOPSIGNAL",
    "USER",
    "VOLUME",
    "WORKDIR",
];

pub(crate) fn dockerfile(lx: &mut Lexer<'_>) {
    let continued = matches!(lx.top(), Some(Frame::DockerArgs | Frame::DockerShell));
    let shell = matches!(lx.top(), Some(Frame::DockerShell));
    if continued {
        lx.pop();
    }
    let (first, byte) = lx.next_non_blank(0);
    lx.pos = first;
    if byte == b'#' {
        lx.emit_rest(TokenKind::Comment);
        if continued {
            lx.push(if shell {
                Frame::DockerShell
            } else {
                Frame::DockerArgs
            });
        }
        return;
    }
    let mut runs_shell = shell;
    if !continued {
        let start = lx.pos;
        let word = lx.eat_ident();
        if DOCKER_INSTRUCTIONS.contains(&word.to_ascii_uppercase().as_str()) {
            lx.emit_from(start, TokenKind::Keyword);
            runs_shell = word.eq_ignore_ascii_case("RUN");
        } else {
            lx.pos = start;
        }
    }
    let continues = lx.src.trim_end().ends_with('\\');
    if runs_shell && lx.next_non_blank(lx.pos).1 != b'[' {
        let (from, to) = (lx.pos, lx.len());
        let base = lx.stack_len();
        lx.embed(Language::Shell, from, to, base);
        lx.truncate(base);
        lx.pos = to;
    } else {
        while !lx.at_end() {
            let c = lx.peek();
            match c {
                b'"' | b'\'' => {
                    let start = lx.pos;
                    lx.pos += 1;
                    lx.quoted(
                        start,
                        c,
                        TokenKind::String,
                        if c == b'"' {
                            str_flags::ESCAPES | str_flags::INTERPOLATED
                        } else {
                            0
                        },
                    );
                }
                b'$' => {
                    let end = lx.interpolation_end(lx.pos);
                    if end > lx.pos {
                        lx.emit(lx.pos, end, TokenKind::Variable);
                        lx.pos = end;
                    } else {
                        lx.pos += 1;
                    }
                }
                _ if is_ident_start(c) => {
                    let start = lx.pos;
                    let word = lx.eat_ident();
                    if word.eq_ignore_ascii_case("as") && start > 0 && is_blank(lx.byte(start - 1))
                    {
                        lx.emit_from(start, TokenKind::Keyword);
                    }
                }
                b'[' | b']' | b',' | b'=' => lx.emit_byte(TokenKind::Punctuation),
                _ => lx.bump_char(),
            }
        }
    }
    if continues {
        lx.push(if runs_shell {
            Frame::DockerShell
        } else {
            Frame::DockerArgs
        });
    }
}

// ---------------------------------------------------------------------------
// Makefile
// ---------------------------------------------------------------------------

const MAKE_DIRECTIVES: &[&str] = &[
    "define", "else", "endef", "endif", "export", "ifdef", "ifeq", "ifndef", "ifneq", "include",
    "override", "sinclude", "undefine", "unexport", "vpath",
];

/// Colour `$(…)`, `${…}` and `$@`-style references in `start..end`.
fn make_variables(lx: &mut Lexer<'_>, start: usize, end: usize) {
    let mut index = start;
    while index < end {
        if lx.byte(index) == b'$' {
            let close = match lx.byte(index + 1) {
                b'(' => Some(b')'),
                b'{' => Some(b'}'),
                _ => None,
            };
            let stop = match close {
                Some(close) => (index + 2..end)
                    .find(|i| lx.byte(*i) == close)
                    .map_or(end, |i| i + 1),
                None => (index + 2).min(end),
            };
            if lx.src.is_char_boundary(stop) {
                lx.emit(index, stop, TokenKind::Variable);
            }
            index = stop;
        } else {
            index += 1;
        }
    }
}

pub(crate) fn makefile(lx: &mut Lexer<'_>) {
    let continued = lx.top();
    if continued.is_some() {
        lx.pop();
    }
    let continues = lx.src.trim_end().ends_with('\\');
    let recipe = lx.src.starts_with('\t') || matches!(continued, Some(Frame::MakeRecipe));
    if recipe {
        // A command for the shell. `$(NAME)` here is still a Make variable,
        // so the line is not handed to the shell lexer.
        let comment = lx.src.find(" #").map_or(lx.len(), |index| index + 1);
        make_variables(lx, 0, comment);
        lx.pos = comment;
        if !lx.at_end() {
            lx.emit_rest(TokenKind::Comment);
        }
        if continues {
            lx.push(Frame::MakeRecipe);
        }
        return;
    }
    let (first, byte) = lx.next_non_blank(0);
    let comment = lx.src.find('#').unwrap_or(lx.len());
    if byte == b'#' {
        lx.pos = first;
        lx.emit_rest(TokenKind::Comment);
        return;
    }
    if matches!(continued, Some(Frame::MakeCont)) {
        make_variables(lx, 0, comment);
    } else {
        let head = lx.text(first, comment);
        let word_end = first + head.find(|c: char| c.is_whitespace()).unwrap_or(head.len());
        let word = lx.text(first, word_end);
        if MAKE_DIRECTIVES.contains(&word) {
            lx.emit(first, word_end, TokenKind::Keyword);
            make_variables(lx, word_end, comment);
        } else if let Some(assign) = head
            .find('=')
            .filter(|at| !head[..*at].contains(':') || head[..*at].ends_with(':'))
        {
            // NAME = value, NAME := value, NAME ?= value, NAME += value
            let name_end = first
                + head[..assign]
                    .trim_end_matches([':', '?', '+', '!'])
                    .trim_end()
                    .len();
            lx.emit(first, name_end, TokenKind::Variable);
            lx.emit(
                name_end
                    + (lx.text(name_end, first + assign).len()
                        - lx.text(name_end, first + assign).trim_start().len()),
                first + assign + 1,
                TokenKind::Operator,
            );
            make_variables(lx, first + assign + 1, comment);
        } else if let Some(colon) = head.find(':') {
            let target_end = first + head[..colon].trim_end().len();
            let kind = if word.starts_with('.') {
                TokenKind::Keyword
            } else {
                TokenKind::Function
            };
            lx.emit(first, target_end, kind);
            lx.emit(first + colon, first + colon + 1, TokenKind::Punctuation);
            make_variables(lx, first + colon + 1, comment);
        } else {
            make_variables(lx, first, comment);
        }
    }
    lx.pos = comment;
    if !lx.at_end() {
        lx.emit_rest(TokenKind::Comment);
    }
    if continues {
        lx.push(Frame::MakeCont);
    }
}

// ---------------------------------------------------------------------------
// Diff
// ---------------------------------------------------------------------------

pub(crate) fn diff(lx: &mut Lexer<'_>) {
    let kind = if lx.looking_at("+++") || lx.looking_at("---") || lx.looking_at("@@") {
        Some(TokenKind::Meta)
    } else if lx.looking_at("+") {
        Some(TokenKind::Inserted)
    } else if lx.looking_at("-") {
        Some(TokenKind::Deleted)
    } else if [
        "diff ",
        "index ",
        "new file",
        "deleted file",
        "similarity ",
        "rename ",
        "Binary files",
        "\\ No newline",
    ]
    .iter()
    .any(|prefix| lx.looking_at(prefix))
    {
        Some(TokenKind::Meta)
    } else {
        None
    };
    if let Some(kind) = kind {
        lx.emit_rest(kind);
    }
}
