// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! Turning a [`FindQuery`] into a regular expression.

use regex::{Regex, RegexBuilder};

use crate::FindQuery;

/// The compiled query; `None` for an empty pattern (which matches nothing).
pub(crate) fn compile(query: &FindQuery) -> Result<Option<Regex>, String> {
    if query.pattern.is_empty() {
        return Ok(None);
    }
    let mut pattern = if query.is_regex {
        query.pattern.clone()
    } else {
        regex::escape(&query.pattern)
    };
    if query.whole_word {
        pattern = format!(r"\b(?:{pattern})\b");
    }
    RegexBuilder::new(&pattern)
        .case_insensitive(!query.case_sensitive)
        .multi_line(true)
        .build()
        .map(Some)
        .map_err(|error| match error {
            regex::Error::Syntax(message) => {
                // The last line of the message is the human-readable part.
                let reason = message
                    .lines()
                    .last()
                    .unwrap_or("it is not valid")
                    .trim_start_matches("error: ");
                format!("This is not a valid regular expression: {reason}")
            }
            other => other.to_string(),
        })
}

/// Non-empty matches of `regex` in `text` as char-offset ranges, at most
/// `limit`.
pub(crate) fn matches(regex: &Regex, text: &str, limit: usize) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    let mut chars = 0usize;
    let mut byte = 0usize;
    for found in regex.find_iter(text) {
        if out.len() >= limit {
            break;
        }
        if found.start() == found.end() {
            continue;
        }
        chars += text[byte..found.start()].chars().count();
        let start = chars;
        chars += found.as_str().chars().count();
        byte = found.end();
        out.push((start, chars));
    }
    out
}

/// What replaces `matched`: for regular-expression queries `$1` and
/// `${name}` in `replacement` refer to capture groups.
pub(crate) fn expand(regex: &Regex, query: &FindQuery, matched: &str, replacement: &str) -> String {
    if !query.is_regex {
        return replacement.to_owned();
    }
    match regex.captures(matched) {
        Some(captures) => {
            let mut out = String::new();
            captures.expand(&braced(replacement), &mut out);
            out
        }
        None => replacement.to_owned(),
    }
}

/// `$1abc` means group 1 followed by `abc`, as in other editors, where the
/// regex crate would read a group named `1abc`: rewrite `$N` as `${N}`.
fn braced(replacement: &str) -> String {
    let mut out = String::with_capacity(replacement.len() + 4);
    let mut chars = replacement.chars().peekable();
    while let Some(c) = chars.next() {
        out.push(c);
        if c != '$' {
            continue;
        }
        if chars.peek() == Some(&'$') {
            // An escaped dollar sign.
            out.push('$');
            chars.next();
        } else if chars.peek().is_some_and(char::is_ascii_digit) {
            out.push('{');
            while let Some(digit) = chars.peek().copied().filter(char::is_ascii_digit) {
                out.push(digit);
                chars.next();
            }
            out.push('}');
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbered_groups_are_delimited() {
        assert_eq!(braced("d$1f"), "d${1}f");
        assert_eq!(braced("$12 ${name} $$1 $"), "${12} ${name} $$1 $");
    }
}
