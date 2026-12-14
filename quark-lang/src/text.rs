// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! The text of a document: a rope with an index of its lines.
//!
//! Quark's positions are `(line, char column)` where a line ends at `\n`
//! and nowhere else (see [`quark_protocol::text`]). `ropey` would also break
//! lines at form feeds, vertical tabs and the Unicode separators, which
//! neither the editor nor any language server does, so the line starts are
//! tracked here instead of asking the rope for them.

use std::{borrow::Cow, sync::Arc};

use quark_protocol::{Pos, Range};
use ropey::Rope;

/// A text and the `char` offset at which each of its lines starts.
///
/// Cloning is cheap (the rope and the line table are shared until one of the
/// copies is edited), which is what lets a request keep the exact text it
/// was asked about while the user keeps typing.
#[derive(Debug, Clone)]
pub(crate) struct Text {
    rope: Rope,
    /// `char` offsets of line starts: `0`, then one past every `\n`.
    starts: Arc<Vec<usize>>,
}

impl Text {
    /// Index `text` as it is; see [`normalize_newlines`] for documents that
    /// come from the editor.
    pub(crate) fn new(text: &str) -> Self {
        let mut starts = Vec::with_capacity(text.len() / 32 + 1);
        starts.push(0);
        starts.extend(line_starts_after(text, 0));
        Self {
            rope: Rope::from_str(text),
            starts: Arc::new(starts),
        }
    }

    pub(crate) fn len_bytes(&self) -> usize {
        self.rope.len_bytes()
    }

    /// Number of lines; a trailing `\n` starts a final empty line.
    #[cfg(test)]
    pub(crate) fn len_lines(&self) -> u32 {
        clamp_u32(self.starts.len())
    }

    /// `char` offsets of the content of `line`, without its terminator
    /// (`\n`, and a `\r` just before it or at the very end).
    fn line_bounds(&self, line: usize) -> Option<(usize, usize)> {
        let start = *self.starts.get(line)?;
        let mut end = match self.starts.get(line + 1) {
            Some(next) => next - 1,
            None => self.rope.len_chars(),
        };
        if end > start && self.rope.get_char(end - 1) == Some('\r') {
            end -= 1;
        }
        Some((start, end))
    }

    /// The content of `line` without its terminator, `None` past the end.
    pub(crate) fn line(&self, line: u32) -> Option<Cow<'_, str>> {
        let (start, end) = self.line_bounds(line as usize)?;
        Some(Cow::from(self.rope.slice(start..end)))
    }

    /// The last valid position.
    pub(crate) fn end(&self) -> Pos {
        let line = self.starts.len() - 1;
        let (start, end) = self.line_bounds(line).unwrap_or((0, 0));
        Pos::new(clamp_u32(line), clamp_u32(end - start))
    }

    /// `pos` moved into the text: a line past the end becomes the end of
    /// the text, a column past the end of its line the end of that line.
    pub(crate) fn clamp(&self, pos: Pos) -> Pos {
        match self.line_bounds(pos.line as usize) {
            Some((start, end)) => Pos::new(pos.line, pos.col.min(clamp_u32(end - start))),
            None => self.end(),
        }
    }

    /// `range` with both ends clamped and in order.
    pub(crate) fn clamp_range(&self, range: Range) -> Range {
        let start = self.clamp(range.start);
        let end = self.clamp(range.end);
        if end < start {
            Range::new(end, start)
        } else {
            Range::new(start, end)
        }
    }

    /// The `char` offset of `pos`, clamped like [`Text::clamp`].
    fn offset(&self, pos: Pos) -> usize {
        match self.line_bounds(pos.line as usize) {
            Some((start, end)) => (start + pos.col as usize).min(end),
            None => self.rope.len_chars(),
        }
    }

    /// The text inside `range` (clamped).
    pub(crate) fn slice(&self, range: Range) -> String {
        let range = self.clamp_range(range);
        let (start, end) = (self.offset(range.start), self.offset(range.end));
        String::from(self.rope.slice(start..end))
    }

    /// Replace `range` (clamped) with `text`.
    pub(crate) fn replace(&mut self, range: Range, text: &str) {
        let range = self.clamp_range(range);
        let (start, end) = (self.offset(range.start), self.offset(range.end));
        if start == end && text.is_empty() {
            return;
        }
        if end > start {
            self.rope.remove(start..end);
        }
        if !text.is_empty() {
            self.rope.insert(start, text);
        }

        // A line start `s` exists because of the `\n` at `s - 1`; that
        // newline was removed when `start < s <= end`.
        let starts = Arc::make_mut(&mut self.starts);
        let first = starts.partition_point(|&s| s <= start);
        let last = starts.partition_point(|&s| s <= end);
        let inserted = text.chars().count();
        if inserted >= end - start {
            let grow = inserted - (end - start);
            for s in &mut starts[last..] {
                *s += grow;
            }
        } else {
            let shrink = (end - start) - inserted;
            for s in &mut starts[last..] {
                *s -= shrink;
            }
        }
        starts.splice(first..last, line_starts_after(text, start));
    }

    /// Whether the text is exactly `other`.
    pub(crate) fn is(&self, other: &str) -> bool {
        self.rope.len_bytes() == other.len() && self.rope == other
    }

    /// The whole text as one shared string.
    pub(crate) fn to_arc_str(&self) -> Arc<str> {
        Arc::from(String::from(&self.rope))
    }
}

impl std::fmt::Display for Text {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        for chunk in self.rope.chunks() {
            f.write_str(chunk)?;
        }
        Ok(())
    }
}

/// `char` offsets of the lines that the newlines of `text` start, when
/// `text` itself begins at `char` offset `base`.
fn line_starts_after(text: &str, base: usize) -> impl Iterator<Item = usize> + '_ {
    text.chars()
        .enumerate()
        .filter(|(_, c)| *c == '\n')
        .map(move |(i, _)| base + i + 1)
}

fn clamp_u32(value: usize) -> u32 {
    u32::try_from(value).unwrap_or(u32::MAX)
}

/// Rewrite Windows line endings as `\n`, the only line terminator Quark
/// keeps in memory. A lone `\r` is left alone: it is ordinary content.
pub(crate) fn normalize_newlines(text: String) -> String {
    if text.contains("\r\n") {
        text.replace("\r\n", "\n")
    } else {
        text
    }
}

/// The identifier touching `col` on `line`, as a `char` column range.
///
/// Used where a server leaves "what would be renamed" to the client.
pub(crate) fn word_at(line: &str, col: u32) -> Option<(u32, u32)> {
    let is_word = |c: char| c.is_alphanumeric() || c == '_';
    let chars: Vec<char> = line.chars().collect();
    let col = (col as usize).min(chars.len());
    let mut start = col;
    while start > 0 && is_word(chars[start - 1]) {
        start -= 1;
    }
    let mut end = col;
    while end < chars.len() && is_word(chars[end]) {
        end += 1;
    }
    (start < end).then(|| (clamp_u32(start), clamp_u32(end)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lines(text: &Text) -> Vec<String> {
        (0..text.len_lines())
            .map(|line| text.line(line).unwrap().into_owned())
            .collect()
    }

    /// The reference the incremental line table is checked against.
    fn assert_consistent(text: &Text) {
        let string = text.to_string();
        let fresh = Text::new(&string);
        assert_eq!(*text.starts, *fresh.starts, "line starts of {string:?}");
        let expected: Vec<&str> = string
            .split('\n')
            .map(|line| line.strip_suffix('\r').unwrap_or(line))
            .collect();
        assert_eq!(lines(text), expected);
    }

    #[test]
    fn lines_end_at_line_feeds_only() {
        let text = Text::new("one\ntwo\r\nthree\u{c}still three\u{2028}and still\n");
        assert_eq!(text.len_lines(), 4);
        assert_eq!(
            lines(&text),
            ["one", "two", "three\u{c}still three\u{2028}and still", ""]
        );
        assert_eq!(text.line(4), None);
        assert_eq!(text.end(), Pos::new(3, 0));
        assert_eq!(Text::new("").len_lines(), 1);
        assert_eq!(Text::new("").end(), Pos::ZERO);
        assert_eq!(Text::new("x\r").line(0).unwrap(), "x");
    }

    #[test]
    fn positions_clamp_into_the_text() {
        let text = Text::new("héllo\nab\n");
        assert_eq!(text.clamp(Pos::new(0, 3)), Pos::new(0, 3));
        assert_eq!(text.clamp(Pos::new(0, 99)), Pos::new(0, 5));
        assert_eq!(text.clamp(Pos::new(1, 3)), Pos::new(1, 2));
        assert_eq!(text.clamp(Pos::new(2, 1)), Pos::new(2, 0));
        assert_eq!(text.clamp(Pos::new(9, 9)), Pos::new(2, 0));
        assert_eq!(
            text.clamp_range(Range::new(Pos::new(5, 0), Pos::new(0, 2))),
            Range::new(Pos::new(0, 2), Pos::new(2, 0))
        );
        // The `\r` of a Windows line ending is not a column.
        let crlf = Text::new("ab\r\ncd");
        assert_eq!(crlf.clamp(Pos::new(0, 9)), Pos::new(0, 2));
        assert_eq!(
            crlf.slice(Range::new(Pos::new(0, 2), Pos::new(1, 0))),
            "\r\n"
        );
    }

    #[test]
    fn edits_keep_the_line_table_in_step() {
        let mut text = Text::new("fn main() {\n    let x = 1;\n}\n");
        // Insert inside a line.
        text.replace(Range::point(Pos::new(1, 8)), "y");
        assert_eq!(text.line(1).unwrap(), "    let yx = 1;");
        assert_consistent(&text);
        // Insert lines.
        text.replace(Range::point(Pos::new(1, 0)), "    a();\n    b();\n");
        assert_eq!(text.len_lines(), 6);
        assert_eq!(text.line(2).unwrap(), "    b();");
        assert_consistent(&text);
        // Delete across lines.
        text.replace(Range::new(Pos::new(1, 4), Pos::new(3, 4)), "");
        assert_eq!(text.to_string(), "fn main() {\n    let yx = 1;\n}\n");
        assert_consistent(&text);
        // Replace several lines by one with different length.
        text.replace(Range::new(Pos::new(0, 3), Pos::new(2, 0)), "f() {");
        assert_eq!(text.to_string(), "fn f() {}\n");
        assert_consistent(&text);
        // Out-of-range edits clamp instead of panicking.
        text.replace(Range::new(Pos::new(7, 7), Pos::new(9, 9)), "// end\n");
        assert_eq!(text.to_string(), "fn f() {}\n// end\n");
        assert_consistent(&text);
        // Reversed ranges are put in order.
        text.replace(Range::new(Pos::new(1, 2), Pos::new(0, 9)), ";");
        assert_eq!(text.to_string(), "fn f() {}; end\n");
        assert_consistent(&text);
        // Deleting everything leaves one empty line.
        text.replace(Range::new(Pos::ZERO, Pos::new(9, 0)), "");
        assert_eq!(text.to_string(), "");
        assert_eq!(text.len_lines(), 1);
        assert_consistent(&text);
    }

    #[test]
    fn columns_count_chars_not_bytes() {
        let mut text = Text::new("let s = \"🌍é\";\n");
        text.replace(Range::on_line(0, 10, 11), "e");
        assert_eq!(text.to_string(), "let s = \"🌍e\";\n");
        assert_eq!(text.slice(Range::on_line(0, 9, 11)), "🌍e");
        assert_consistent(&text);
    }

    #[test]
    fn random_edits_match_a_fresh_index() {
        // A small deterministic generator: no dependency, same run each time.
        let mut seed = 0x2545_f491_4f6c_dd1d_u64;
        let mut next = move |bound: u32| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed % u64::from(bound.max(1))) as u32
        };
        let snippets = [
            "", "x", "\n", "ab\ncd", "\n\n", "é🌍", "end\n", "\r\n", "    ",
        ];
        let mut text = Text::new("alpha\nbeta\n\ngamma");
        for _ in 0..500 {
            let lines = text.len_lines();
            let start = Pos::new(next(lines + 1), next(8));
            let end = Pos::new(next(lines + 1), next(8));
            let insert = snippets[next(snippets.len() as u32) as usize];
            let before = text.to_string();
            let range = text.clamp_range(Range::new(start, end));
            let removed = text.slice(range);
            text.replace(Range::new(start, end), insert);
            assert_consistent(&text);
            assert_eq!(
                text.to_string().chars().count(),
                before.chars().count() - removed.chars().count() + insert.chars().count()
            );
        }
    }

    #[test]
    fn clones_are_snapshots() {
        let mut text = Text::new("a\nb\n");
        let snapshot = text.clone();
        text.replace(Range::point(Pos::new(0, 1)), "\nnew");
        assert_eq!(snapshot.to_string(), "a\nb\n");
        assert_eq!(snapshot.len_lines(), 3);
        assert_eq!(text.len_lines(), 4);
        assert!(text.is("a\nnew\nb\n"));
        assert!(!text.is("a\nb\n"));
        assert_eq!(&*text.to_arc_str(), "a\nnew\nb\n");
    }

    #[test]
    fn windows_line_endings_are_normalised() {
        assert_eq!(normalize_newlines("a\r\nb\rc\n".into()), "a\nb\rc\n");
        assert_eq!(normalize_newlines("plain\n".into()), "plain\n");
    }

    #[test]
    fn words_are_found_around_a_column() {
        assert_eq!(word_at("let größe_2 = x;", 6), Some((4, 11)));
        assert_eq!(word_at("let größe_2 = x;", 4), Some((4, 11)));
        assert_eq!(word_at("let größe_2 = x;", 11), Some((4, 11)));
        assert_eq!(word_at("a + b", 2), None);
        assert_eq!(word_at("", 0), None);
        assert_eq!(word_at("x", 99), Some((0, 1)));
    }
}
