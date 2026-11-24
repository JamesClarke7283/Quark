// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! Text storage: a rope whose lines end at `\n` and nowhere else.
//!
//! [`ropey`] does the heavy lifting, but which characters it counts as line
//! breaks is decided by Cargo features, and features are unified across a
//! workspace build: another crate asking for ropey's defaults silently turns
//! on Unicode line breaks (vertical tab, form feed, NEL, U+2028, U+2029) for
//! everybody. The rest of Quark — the backend's line index, language servers,
//! the highlighter — splits lines at `\n` only, so [`Buffer`] keeps a small
//! overlay of the positions where ropey sees a break that is not `\n` and
//! corrects every line computation with it. Which characters need the
//! correction is probed at run time, so the result is the same whichever way
//! ropey was built. `\r` never needs it: text is normalised with
//! [`normalize_newlines`] before it reaches a buffer.

use std::borrow::Cow;
use std::sync::OnceLock;

use quark_protocol::Pos;
use ropey::iter::Chars;
use ropey::{Rope, RopeSlice};
use unicode_segmentation::{GraphemeCursor, GraphemeIncomplete};

/// Characters other than `\n` and `\r` that ropey can be built to treat as
/// line breaks.
const BREAK_CANDIDATES: [char; 5] = ['\u{000B}', '\u{000C}', '\u{0085}', '\u{2028}', '\u{2029}'];

/// Which of [`BREAK_CANDIDATES`] this build of ropey treats as line breaks.
fn ropey_breaks() -> &'static [bool; 5] {
    static FLAGS: OnceLock<[bool; 5]> = OnceLock::new();
    FLAGS.get_or_init(|| {
        let mut flags = [false; 5];
        let mut utf8 = [0u8; 4];
        for (flag, c) in flags.iter_mut().zip(BREAK_CANDIDATES) {
            *flag = Rope::from_str(c.encode_utf8(&mut utf8)).len_lines() > 1;
        }
        flags
    })
}

/// True when ropey counts `c` as a line break although Quark does not.
fn is_extra_break(c: char) -> bool {
    match BREAK_CANDIDATES.iter().position(|&b| b == c) {
        Some(i) => ropey_breaks()[i],
        None => false,
    }
}

/// True when `text` may contain a character for which [`is_extra_break`]
/// holds. Cheap for the common all-ASCII case.
fn may_contain_extra_break(text: &str) -> bool {
    if !ropey_breaks().iter().any(|&b| b) {
        return false;
    }
    text.bytes()
        .any(|b| b == 0x0B || b == 0x0C || b == 0xC2 || b == 0xE2)
}

/// Converts `\r\n` and lone `\r` to `\n`, borrowing when there is nothing to
/// convert. Everything that enters a [`Buffer`] goes through this first.
pub(crate) fn normalize_newlines(text: &str) -> Cow<'_, str> {
    if !text.as_bytes().contains(&b'\r') {
        return Cow::Borrowed(text);
    }
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\r' {
            if chars.peek() == Some(&'\n') {
                chars.next();
            }
            out.push('\n');
        } else {
            out.push(c);
        }
    }
    Cow::Owned(out)
}

/// Saturating conversion for line and column numbers.
pub(crate) fn to_u32(n: usize) -> u32 {
    u32::try_from(n).unwrap_or(u32::MAX)
}

/// The document text with `O(log n)` conversions between char offsets and
/// `(line, column)` positions.
///
/// All offsets are in `char`s. Every method clamps its arguments, so no call
/// can panic whatever it is given.
#[derive(Debug, Clone)]
pub(crate) struct Buffer {
    rope: Rope,
    /// Char offsets, ascending, of the characters that ropey counts as line
    /// breaks but that are not `\n`. Empty for nearly every document.
    extra_breaks: Vec<usize>,
}

impl Buffer {
    /// Creates a buffer. `text` must already be free of `\r`.
    pub(crate) fn new(text: &str) -> Self {
        debug_assert!(!text.contains('\r'), "text must be normalised first");
        let mut extra_breaks = Vec::new();
        if may_contain_extra_break(text) {
            extra_breaks.extend(
                text.chars()
                    .enumerate()
                    .filter(|&(_, c)| is_extra_break(c))
                    .map(|(i, _)| i),
            );
        }
        Self {
            rope: Rope::from_str(text),
            extra_breaks,
        }
    }

    /// Number of `char`s in the document.
    pub(crate) fn len_chars(&self) -> usize {
        self.rope.len_chars()
    }

    /// Number of lines: one more than the number of `\n`.
    pub(crate) fn len_lines(&self) -> usize {
        self.rope
            .len_lines()
            .saturating_sub(self.extra_breaks.len())
            .max(1)
    }

    /// Index of the last line.
    pub(crate) fn last_line(&self) -> usize {
        self.len_lines() - 1
    }

    /// The line containing char `offset`.
    pub(crate) fn line_of(&self, offset: usize) -> usize {
        let offset = offset.min(self.len_chars());
        let raw = self.rope.char_to_line(offset);
        // Every extra break before `offset` made ropey start a line that is
        // not one of ours.
        raw.saturating_sub(self.extra_breaks.partition_point(|&e| e < offset))
    }

    /// Char offset at which `line` starts; the end of the document for lines
    /// past the last one.
    pub(crate) fn line_start(&self, line: usize) -> usize {
        if line >= self.len_lines() {
            return self.len_chars();
        }
        if self.extra_breaks.is_empty() {
            return self.rope.line_to_char(line);
        }
        // Count the extra breaks that lie on lines before `line`: the i-th
        // extra break sits on our line `ropey_line(break) - i`, and that
        // sequence never decreases, so it can be searched.
        let (mut lo, mut hi) = (0, self.extra_breaks.len());
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            let on_line = self
                .rope
                .char_to_line(self.extra_breaks[mid])
                .saturating_sub(mid);
            if on_line < line {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        self.rope
            .line_to_char((line + lo).min(self.rope.len_lines()))
    }

    /// Char offset just past the content of `line`, before its `\n`.
    pub(crate) fn line_end(&self, line: usize) -> usize {
        if line + 1 >= self.len_lines() {
            self.len_chars()
        } else {
            self.line_start(line + 1).saturating_sub(1)
        }
    }

    /// `(start, end)` char offsets of the content of `line`.
    pub(crate) fn line_bounds(&self, line: usize) -> (usize, usize) {
        let start = self.line_start(line);
        (start, self.line_end(line).max(start))
    }

    /// Length of `line` in chars, without its terminator.
    pub(crate) fn line_len(&self, line: usize) -> usize {
        let (start, end) = self.line_bounds(line);
        end - start
    }

    /// The position of char `offset` (clamped to the document).
    pub(crate) fn pos(&self, offset: usize) -> Pos {
        let offset = offset.min(self.len_chars());
        let line = self.line_of(offset);
        Pos::new(to_u32(line), to_u32(offset - self.line_start(line)))
    }

    /// The char offset of `pos`, clamped to its line and to the document.
    pub(crate) fn offset(&self, pos: Pos) -> usize {
        let line = pos.line as usize;
        if line >= self.len_lines() {
            return self.len_chars();
        }
        let (start, end) = self.line_bounds(line);
        start + (pos.col as usize).min(end - start)
    }

    /// `pos` moved onto the nearest valid position.
    pub(crate) fn clamp(&self, pos: Pos) -> Pos {
        let last = self.last_line();
        if pos.line as usize > last {
            return self.end_pos();
        }
        Pos::new(
            pos.line,
            pos.col.min(to_u32(self.line_len(pos.line as usize))),
        )
    }

    /// The position just past the last character.
    pub(crate) fn end_pos(&self) -> Pos {
        let last = self.last_line();
        Pos::new(to_u32(last), to_u32(self.line_len(last)))
    }

    /// The char at `offset`, if there is one.
    pub(crate) fn char_at(&self, offset: usize) -> Option<char> {
        self.rope.get_char(offset)
    }

    /// The char just before `offset`, if there is one.
    pub(crate) fn char_before(&self, offset: usize) -> Option<char> {
        offset.checked_sub(1).and_then(|i| self.rope.get_char(i))
    }

    /// A bidirectional char iterator positioned at `offset`.
    pub(crate) fn chars_at(&self, offset: usize) -> Chars<'_> {
        self.rope.chars_at(offset.min(self.len_chars()))
    }

    /// The text between two char offsets as a rope slice.
    pub(crate) fn slice(&self, start: usize, end: usize) -> RopeSlice<'_> {
        let end = end.min(self.len_chars());
        let start = start.min(end);
        self.rope.slice(start..end)
    }

    /// The text between two char offsets.
    pub(crate) fn string(&self, start: usize, end: usize) -> String {
        String::from(self.slice(start, end))
    }

    /// The content of `line` without its terminator; borrowed when the line
    /// lies within one chunk of the rope.
    pub(crate) fn line_cow(&self, line: usize) -> Cow<'_, str> {
        let (start, end) = self.line_bounds(line);
        Cow::from(self.slice(start, end))
    }

    /// The whole document.
    pub(crate) fn text(&self) -> String {
        String::from(&self.rope)
    }

    /// True when the text in `start..end` is exactly `text`.
    pub(crate) fn matches(&self, start: usize, end: usize, text: &str) -> bool {
        self.slice(start, end) == text
    }

    /// Replaces the chars in `start..end` with `text`, which must be free of
    /// `\r`.
    pub(crate) fn replace(&mut self, start: usize, end: usize, text: &str) {
        debug_assert!(!text.contains('\r'), "text must be normalised first");
        let end = end.min(self.len_chars());
        let start = start.min(end);
        if start < end {
            self.rope.remove(start..end);
        }
        if !text.is_empty() {
            self.rope.insert(start, text);
        }
        let scan = may_contain_extra_break(text);
        if self.extra_breaks.is_empty() && !scan {
            return;
        }
        let lo = self.extra_breaks.partition_point(|&e| e < start);
        let hi = self.extra_breaks.partition_point(|&e| e < end);
        let inserted = text.chars().count();
        let mut tail: Vec<usize> = self.extra_breaks[hi..]
            .iter()
            .map(|&e| e - (end - start) + inserted)
            .collect();
        self.extra_breaks.truncate(lo);
        if scan {
            self.extra_breaks.extend(
                text.chars()
                    .enumerate()
                    .filter(|&(_, c)| is_extra_break(c))
                    .map(|(i, _)| start + i),
            );
        }
        self.extra_breaks.append(&mut tail);
    }

    /// The end of the grapheme cluster that starts at or contains `offset`.
    /// Never crosses a line end: returns `offset` there.
    pub(crate) fn next_grapheme(&self, offset: usize) -> usize {
        let len = self.len_chars();
        if offset >= len {
            return len;
        }
        let mut chars = self.rope.chars_at(offset);
        let first = chars.next();
        if first == Some('\n') {
            return offset;
        }
        // Two ASCII neighbours never form a cluster (there is no `\r` here).
        let second = chars.next();
        if first.is_some_and(|c| c.is_ascii()) && second.is_none_or(|c| c.is_ascii()) {
            return offset + 1;
        }
        let (start, end) = self.line_bounds(self.line_of(offset));
        start + next_boundary(self.rope.slice(start..end), offset - start)
    }

    /// The start of the grapheme cluster that ends at or contains `offset`.
    /// Never crosses a line start: returns `offset` there.
    pub(crate) fn prev_grapheme(&self, offset: usize) -> usize {
        let offset = offset.min(self.len_chars());
        if offset == 0 {
            return 0;
        }
        let mut chars = self.rope.chars_at(offset);
        let last = chars.prev();
        if last == Some('\n') {
            return offset;
        }
        let before = chars.prev();
        if last.is_some_and(|c| c.is_ascii()) && before.is_none_or(|c| c.is_ascii()) {
            return offset - 1;
        }
        let (start, end) = self.line_bounds(self.line_of(offset));
        start + prev_boundary(self.rope.slice(start..end), offset - start)
    }

    /// `offset` moved back to the start of its grapheme cluster when it lies
    /// inside one.
    pub(crate) fn snap_to_grapheme(&self, offset: usize) -> usize {
        let offset = offset.min(self.len_chars());
        let Some(c) = self.char_at(offset) else {
            return offset;
        };
        // An ASCII character always starts a cluster unless a prepending
        // mark precedes it, which the slow path sorts out.
        if c == '\n' || (c.is_ascii() && self.char_before(offset).is_none_or(|p| p.is_ascii())) {
            return offset;
        }
        let back = self.prev_grapheme(offset);
        if back < offset && self.next_grapheme(back) > offset {
            back
        } else {
            offset
        }
    }
}

/// Upper bound on chunk hops while looking for one grapheme boundary; only a
/// corrupt rope could need more.
const MAX_CHUNK_HOPS: usize = 4096;

/// Next grapheme boundary after char `index` of `slice`, as a char index.
fn next_boundary(slice: RopeSlice<'_>, index: usize) -> usize {
    let len_chars = slice.len_chars();
    if index >= len_chars {
        return len_chars;
    }
    let len_bytes = slice.len_bytes();
    let byte = slice.char_to_byte(index);
    let (mut chunk, mut chunk_byte, mut chunk_char, _) = slice.chunk_at_byte(byte);
    let mut cursor = GraphemeCursor::new(byte, len_bytes, true);
    for _ in 0..MAX_CHUNK_HOPS {
        match cursor.next_boundary(chunk, chunk_byte) {
            Ok(None) => return len_chars,
            Ok(Some(boundary)) => {
                let within = boundary.saturating_sub(chunk_byte);
                let head = chunk.get(..within).unwrap_or(chunk);
                return (chunk_char + head.chars().count()).min(len_chars);
            }
            Err(GraphemeIncomplete::NextChunk) => {
                chunk_byte += chunk.len();
                if chunk_byte >= len_bytes {
                    return len_chars;
                }
                (chunk, chunk_byte, chunk_char, _) = slice.chunk_at_byte(chunk_byte);
            }
            Err(GraphemeIncomplete::PreContext(end)) => {
                let Some(last) = end.checked_sub(1) else {
                    break;
                };
                let (context, context_byte, _, _) = slice.chunk_at_byte(last);
                let context = context.get(..end - context_byte).unwrap_or(context);
                cursor.provide_context(context, context_byte);
            }
            Err(_) => break,
        }
    }
    (index + 1).min(len_chars)
}

/// Previous grapheme boundary before char `index` of `slice`, as a char index.
fn prev_boundary(slice: RopeSlice<'_>, index: usize) -> usize {
    let len_chars = slice.len_chars();
    let index = index.min(len_chars);
    if index == 0 {
        return 0;
    }
    let len_bytes = slice.len_bytes();
    let byte = slice.char_to_byte(index);
    let (mut chunk, mut chunk_byte, mut chunk_char, _) = slice.chunk_at_byte(byte);
    let mut cursor = GraphemeCursor::new(byte, len_bytes, true);
    for _ in 0..MAX_CHUNK_HOPS {
        match cursor.prev_boundary(chunk, chunk_byte) {
            Ok(None) => return 0,
            Ok(Some(boundary)) => {
                let within = boundary.saturating_sub(chunk_byte);
                let head = chunk.get(..within).unwrap_or(chunk);
                return chunk_char + head.chars().count();
            }
            Err(GraphemeIncomplete::PrevChunk) => {
                let Some(last) = chunk_byte.checked_sub(1) else {
                    return 0;
                };
                (chunk, chunk_byte, chunk_char, _) = slice.chunk_at_byte(last);
            }
            Err(GraphemeIncomplete::PreContext(end)) => {
                let Some(last) = end.checked_sub(1) else {
                    break;
                };
                let (context, context_byte, _, _) = slice.chunk_at_byte(last);
                let context = context.get(..end - context_byte).unwrap_or(context);
                cursor.provide_context(context, context_byte);
            }
            Err(_) => break,
        }
    }
    index - 1
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A reference implementation over a plain string.
    fn line_starts(text: &str) -> Vec<usize> {
        let mut starts = vec![0];
        for (i, c) in text.chars().enumerate() {
            if c == '\n' {
                starts.push(i + 1);
            }
        }
        starts
    }

    fn check_against_reference(buffer: &Buffer, text: &str) {
        assert_eq!(buffer.text(), text);
        let starts = line_starts(text);
        let len = text.chars().count();
        assert_eq!(buffer.len_chars(), len);
        assert_eq!(buffer.len_lines(), starts.len());
        for (line, &start) in starts.iter().enumerate() {
            let end = starts.get(line + 1).map_or(len, |next| next - 1);
            assert_eq!(buffer.line_start(line), start, "start of line {line}");
            assert_eq!(buffer.line_end(line), end, "end of line {line}");
            assert_eq!(buffer.line_len(line), end - start);
            for offset in start..=end {
                assert_eq!(buffer.line_of(offset), line, "line of offset {offset}");
                let pos = Pos::new(line as u32, (offset - start) as u32);
                assert_eq!(buffer.pos(offset), pos);
                assert_eq!(buffer.offset(pos), offset);
            }
        }
        assert_eq!(buffer.line_start(starts.len() + 3), len);
    }

    #[test]
    fn normalizes_carriage_returns() {
        assert_eq!(normalize_newlines("a\r\nb\rc\n\r\n"), "a\nb\nc\n\n");
        assert!(matches!(normalize_newlines("plain\n"), Cow::Borrowed(_)));
        assert_eq!(normalize_newlines("\r"), "\n");
        assert_eq!(normalize_newlines("\r\r\n"), "\n\n");
    }

    #[test]
    fn empty_buffer_has_one_empty_line() {
        let buffer = Buffer::new("");
        check_against_reference(&buffer, "");
        assert_eq!(buffer.end_pos(), Pos::ZERO);
        assert_eq!(buffer.clamp(Pos::new(4, 4)), Pos::ZERO);
        assert_eq!(buffer.char_at(0), None);
        assert_eq!(buffer.next_grapheme(0), 0);
        assert_eq!(buffer.prev_grapheme(0), 0);
    }

    #[test]
    fn lines_split_at_line_feeds() {
        for text in ["a", "a\n", "\n", "\n\n", "ab\ncd\n\nef", "héllo\nwörld\n"] {
            check_against_reference(&Buffer::new(text), text);
        }
    }

    #[test]
    fn only_line_feeds_end_lines_whatever_ropey_thinks() {
        let text = "a\u{2028}b\nc\u{000C}\u{000B}d\u{0085}\n\u{2029}\ne\u{2028}";
        let buffer = Buffer::new(text);
        check_against_reference(&buffer, text);
        assert_eq!(buffer.len_lines(), 4);
        assert_eq!(buffer.line_cow(0), "a\u{2028}b");
        assert_eq!(buffer.line_cow(3), "e\u{2028}");
    }

    #[test]
    fn edits_keep_the_line_index_exact() {
        let mut text = String::from("one\u{2028}two\nthree\u{000C}\nfour");
        let mut buffer = Buffer::new(&text);
        let edits: [(usize, usize, &str); 8] = [
            (0, 0, "\u{2029}x\n"),
            (3, 8, ""),
            (2, 2, "\u{000B}\u{000B}"),
            (0, 3, "plain"),
            (4, 9, "a\nb\u{0085}c\n"),
            (0, 0, ""),
            (7, 7, "\n\n"),
            (1, 400, "\u{2028}"),
        ];
        for (start, end, insert) in edits {
            let len = text.chars().count();
            let (start, end) = (start.min(len), end.min(len));
            let byte = |i: usize| text.char_indices().nth(i).map_or(text.len(), |(b, _)| b);
            let (bs, be) = (byte(start), byte(end));
            text.replace_range(bs..be, insert);
            buffer.replace(start, end, insert);
            check_against_reference(&buffer, &text);
        }
    }

    #[test]
    fn positions_clamp_to_the_document() {
        let buffer = Buffer::new("ab\ncde");
        assert_eq!(buffer.clamp(Pos::new(0, 9)), Pos::new(0, 2));
        assert_eq!(buffer.clamp(Pos::new(7, 0)), Pos::new(1, 3));
        assert_eq!(buffer.offset(Pos::new(0, 9)), 2);
        assert_eq!(buffer.offset(Pos::new(9, 0)), 6);
        assert_eq!(buffer.pos(99), Pos::new(1, 3));
        assert_eq!(buffer.string(4, 99), "de");
        assert_eq!(buffer.string(5, 2), "");
    }

    #[test]
    fn grapheme_steps_respect_clusters() {
        // e + combining acute, a family emoji, a flag, plain ASCII.
        let text = "e\u{301}👨\u{200D}👩\u{200D}👧🇬🇧ab";
        let buffer = Buffer::new(text);
        let mut stops = vec![0];
        while let Some(&last) = stops.last() {
            let next = buffer.next_grapheme(last);
            if next == last {
                break;
            }
            stops.push(next);
        }
        assert_eq!(stops, vec![0, 2, 7, 9, 10, 11]);
        let mut back = vec![buffer.len_chars()];
        while let Some(&last) = back.last() {
            let prev = buffer.prev_grapheme(last);
            if prev == last {
                break;
            }
            back.push(prev);
        }
        back.reverse();
        assert_eq!(back, stops);
        // From inside a cluster, both directions leave it.
        assert_eq!(buffer.next_grapheme(4), 7);
        assert_eq!(buffer.prev_grapheme(4), 2);
        assert_eq!(buffer.snap_to_grapheme(4), 2);
        assert_eq!(buffer.snap_to_grapheme(1), 0);
        assert_eq!(buffer.snap_to_grapheme(9), 9);
        assert_eq!(buffer.snap_to_grapheme(99), 11);
    }

    #[test]
    fn grapheme_steps_stop_at_line_ends() {
        let buffer = Buffer::new("ab\ncd");
        assert_eq!(buffer.next_grapheme(2), 2);
        assert_eq!(buffer.prev_grapheme(3), 3);
        assert_eq!(buffer.next_grapheme(3), 4);
        assert_eq!(buffer.prev_grapheme(2), 1);
    }

    #[test]
    fn grapheme_steps_work_across_rope_chunks() {
        // Long enough that ropey splits it into many chunks, with clusters
        // everywhere so that some straddle chunk borders.
        let unit = "a\u{301}👍🏽";
        let text = unit.repeat(2000);
        let buffer = Buffer::new(&text);
        let mut offset = 0;
        let mut count = 0;
        while offset < buffer.len_chars() {
            let next = buffer.next_grapheme(offset);
            assert_eq!(next - offset, 2, "cluster at {offset}");
            assert_eq!(buffer.prev_grapheme(next), offset);
            offset = next;
            count += 1;
        }
        assert_eq!(count, 4000);
    }
}
