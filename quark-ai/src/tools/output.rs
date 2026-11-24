// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! Shaping what tools return: size limits and unified diffs.

use std::time::Duration;

/// How many characters of a tool's output go back to the model.
pub(crate) const MODEL_OUTPUT_LIMIT: usize = 30_000;
/// How many characters of a tool's output the UI is given.
pub(crate) const DISPLAY_OUTPUT_LIMIT: usize = 4_000;
/// Files larger than this are not diffed; the comparison would take longer
/// than anyone would read its result.
const MAX_DIFF_INPUT: usize = 2 * 1024 * 1024;

/// Shorten `text` to roughly `limit` characters by keeping its beginning and
/// its end and replacing the middle with a marker that says how much is gone.
///
/// The cut falls on line boundaries where the text has lines; a single
/// enormous line is cut by characters.
pub(crate) fn cap(text: &str, limit: usize) -> String {
    let total = text.chars().count();
    if total <= limit {
        return text.to_owned();
    }
    // Two thirds for the beginning: commands tend to explain themselves at
    // the top and conclude at the bottom, files start with their context.
    let head_budget = limit * 2 / 3;
    let tail_budget = limit - head_budget;
    let head_end = byte_offset(text, head_budget);
    let tail_start = byte_offset(text, total - tail_budget);

    // Prefer whole lines when that costs at most a quarter of each part.
    let head_cut = text[..head_end]
        .rfind('\n')
        .filter(|cut| *cut + 1 >= head_end - head_end / 4)
        .map_or(head_end, |cut| cut + 1);
    let tail_cut = if text[..tail_start].ends_with('\n') {
        tail_start
    } else {
        text[tail_start..]
            .find('\n')
            .filter(|cut| *cut < (text.len() - tail_start) / 4)
            .map_or(tail_start, |cut| tail_start + cut + 1)
    };

    let head = &text[..head_cut];
    let tail = &text[tail_cut..];
    let omitted = &text[head_cut..tail_cut];
    let lines = omitted.matches('\n').count();
    let marker = if lines > 1 {
        format!("… {lines} lines omitted …")
    } else {
        format!("… {} characters omitted …", omitted.chars().count())
    };
    let mut out = String::with_capacity(head.len() + tail.len() + marker.len() + 2);
    out.push_str(head);
    if !head.is_empty() && !head.ends_with('\n') {
        out.push('\n');
    }
    out.push_str(&marker);
    out.push('\n');
    out.push_str(tail);
    out
}

/// The byte offset of the `chars`-th character of `text`.
fn byte_offset(text: &str, chars: usize) -> usize {
    text.char_indices()
        .nth(chars)
        .map_or(text.len(), |(offset, _)| offset)
}

/// A unified diff of `old` → `new` for `path`, or `None` when nothing changed.
pub(crate) fn unified_diff(path: &str, old: &str, new: &str) -> Option<String> {
    if old == new {
        return None;
    }
    if old.len() + new.len() > MAX_DIFF_INPUT {
        return Some(format!(
            "--- a/{path}\n+++ b/{path}\n(The file is too large to show a diff: {} → {} bytes.)\n",
            old.len(),
            new.len()
        ));
    }
    let diff = similar::TextDiff::configure()
        .timeout(Duration::from_secs(2))
        .diff_lines(old, new);
    let text = diff
        .unified_diff()
        .context_radius(3)
        .header(&format!("a/{path}"), &format!("b/{path}"))
        .to_string();
    Some(text)
}

/// `(added, removed)` line counts of a unified diff.
pub(crate) fn diff_stats(diff: &str) -> (usize, usize) {
    let mut added = 0;
    let mut removed = 0;
    for line in diff.lines() {
        if line.starts_with("+++") || line.starts_with("---") {
            continue;
        }
        if line.starts_with('+') {
            added += 1;
        } else if line.starts_with('-') {
            removed += 1;
        }
    }
    (added, removed)
}

/// Remove ANSI escape sequences (colours, cursor movement) and stray control
/// characters from program output, and reduce carriage-return progress bars
/// to their final state.
pub(crate) fn strip_terminal_codes(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\u{1b}' => match chars.peek() {
                // CSI: parameters, then a final byte in @..~
                Some('[') => {
                    chars.next();
                    for c in chars.by_ref() {
                        if ('@'..='~').contains(&c) {
                            break;
                        }
                    }
                }
                // OSC: up to BEL or ESC \
                Some(']') => {
                    chars.next();
                    while let Some(c) = chars.next() {
                        if c == '\u{7}' {
                            break;
                        }
                        if c == '\u{1b}' {
                            chars.next_if_eq(&'\\');
                            break;
                        }
                    }
                }
                // Two-character sequences.
                Some(_) => {
                    chars.next();
                }
                None => {}
            },
            '\r' => {
                if chars.peek() == Some(&'\n') {
                    continue;
                }
                // A lone carriage return rewrites the current line.
                match out.rfind('\n') {
                    Some(start) => out.truncate(start + 1),
                    None => out.clear(),
                }
            }
            '\n' | '\t' => out.push(c),
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_text_is_returned_unchanged() {
        assert_eq!(cap("hello\nworld\n", 100), "hello\nworld\n");
        assert_eq!(cap("", 10), "");
        let exact = "x".repeat(50);
        assert_eq!(cap(&exact, 50), exact);
    }

    #[test]
    fn long_text_keeps_head_and_tail_on_line_boundaries() {
        let text: String = (1..=1000).map(|n| format!("line {n:04}\n")).collect();
        let capped = cap(&text, 600);
        assert!(capped.chars().count() < 700, "{}", capped.len());
        assert!(capped.starts_with("line 0001\nline 0002\n"));
        assert!(capped.ends_with("line 0999\nline 1000\n"));
        let marker = capped.lines().find(|line| line.starts_with('…')).unwrap();
        let omitted: usize = marker.split_whitespace().nth(1).unwrap().parse().unwrap();
        let kept = capped
            .lines()
            .filter(|line| line.starts_with("line "))
            .count();
        assert_eq!(kept + omitted, 1000, "{marker}");
        // Every kept line is whole.
        assert!(
            capped
                .lines()
                .all(|line| line.starts_with('…') || line.len() == 9),
            "{capped}"
        );
    }

    #[test]
    fn a_single_huge_line_is_cut_by_characters() {
        let text = "é".repeat(10_000);
        let capped = cap(&text, 300);
        assert!(capped.contains("… 9700 characters omitted …"), "{capped}");
        assert_eq!(capped.matches('é').count(), 300);
    }

    #[test]
    fn diffs_are_unified_with_headers() {
        let old = "one\ntwo\nthree\n";
        let new = "one\n2\nthree\nfour\n";
        let diff = unified_diff("src/x.rs", old, new).unwrap();
        assert!(
            diff.starts_with("--- a/src/x.rs\n+++ b/src/x.rs\n@@ -1,3 +1,4 @@\n"),
            "{diff}"
        );
        assert!(diff.contains("-two\n+2\n"));
        assert!(diff.contains("+four\n"));
        assert_eq!(diff_stats(&diff), (2, 1));
        assert_eq!(unified_diff("x", old, old), None);
        // A new file is all additions.
        let created = unified_diff("new.txt", "", "a\nb\n").unwrap();
        assert_eq!(diff_stats(&created), (2, 0));
    }

    #[test]
    fn terminal_codes_are_removed() {
        assert_eq!(
            strip_terminal_codes("\u{1b}[1;32mok\u{1b}[0m done"),
            "ok done"
        );
        assert_eq!(strip_terminal_codes("a\r\nb\r\n"), "a\nb\n");
        assert_eq!(
            strip_terminal_codes("first\n 10%\r 50%\r100%\ndone"),
            "first\n100%\ndone"
        );
        assert_eq!(
            strip_terminal_codes("\u{1b}]0;title\u{7}text\u{8}\u{0}"),
            "text"
        );
        assert_eq!(strip_terminal_codes("tab\there"), "tab\there");
    }
}
