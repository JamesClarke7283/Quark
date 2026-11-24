// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! Conversions between byte offsets, [`Pos`] and the column encodings used by
//! external tools.
//!
//! Quark's own positions count `char`s. Parsers report UTF-8 byte offsets and
//! most language servers count UTF-16 code units, so everything that crosses
//! one of those borders goes through this module.

use std::ops::Range as ByteRange;

use crate::{Pos, Range};

/// An index of line starts over a text, for `O(log n)` offset ↔ position
/// conversion. Lines end at `\n`; a preceding `\r` is not part of the line's
/// content.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LineIndex {
    /// Byte offset at which each line starts. Always contains at least `0`.
    starts: Vec<u32>,
    len: u32,
}

impl LineIndex {
    pub fn new(text: &str) -> Self {
        let mut starts = Vec::with_capacity(text.len() / 32 + 1);
        starts.push(0);
        for (i, b) in text.bytes().enumerate() {
            if b == b'\n' {
                starts.push(i as u32 + 1);
            }
        }
        Self {
            starts,
            len: text.len() as u32,
        }
    }

    /// Number of lines; a trailing newline starts a final empty line.
    pub fn line_count(&self) -> u32 {
        self.starts.len() as u32
    }

    /// Byte offset of the start of `line`, clamped to the end of the text.
    pub fn line_start(&self, line: u32) -> usize {
        self.starts.get(line as usize).copied().unwrap_or(self.len) as usize
    }

    /// Byte range of the content of `line`, without its line terminator.
    pub fn line_range(&self, text: &str, line: u32) -> ByteRange<usize> {
        let start = self.line_start(line);
        let mut end = match self.starts.get(line as usize + 1) {
            Some(next) => *next as usize - 1,
            None => self.len as usize,
        };
        if end > start && text.as_bytes().get(end - 1) == Some(&b'\r') {
            end -= 1;
        }
        start..end.max(start)
    }

    /// The content of `line`, or `""` past the end.
    pub fn line_text<'a>(&self, text: &'a str, line: u32) -> &'a str {
        text.get(self.line_range(text, line)).unwrap_or("")
    }

    /// Zero-based line containing byte `offset`.
    pub fn line_of(&self, offset: usize) -> u32 {
        let offset = offset.min(self.len as usize) as u32;
        match self.starts.binary_search(&offset) {
            Ok(i) => i as u32,
            Err(i) => i as u32 - 1,
        }
    }

    /// Position of byte `offset`. Offsets inside a multi-byte character round
    /// down; offsets past the end clamp to the end.
    pub fn pos_at(&self, text: &str, offset: usize) -> Pos {
        let offset = floor_char_boundary(text, offset.min(text.len()));
        let line = self.line_of(offset);
        let range = self.line_range(text, line);
        let upto = offset.min(range.end).max(range.start);
        let col = text[range.start..upto].chars().count() as u32;
        Pos { line, col }
    }

    /// Byte offset of `pos`, clamped to the line's content and the text.
    pub fn offset_at(&self, text: &str, pos: Pos) -> usize {
        if pos.line >= self.line_count() {
            return text.len();
        }
        let range = self.line_range(text, pos.line);
        let line = &text[range.clone()];
        range.start + utf8_col(line, pos.col) as usize
    }

    pub fn range_at(&self, text: &str, bytes: ByteRange<usize>) -> Range {
        Range {
            start: self.pos_at(text, bytes.start),
            end: self.pos_at(text, bytes.end),
        }
    }

    pub fn byte_range(&self, text: &str, range: Range) -> ByteRange<usize> {
        let start = self.offset_at(text, range.start);
        let end = self.offset_at(text, range.end).max(start);
        start..end
    }

    /// The position just past the last character of the text.
    pub fn end(&self, text: &str) -> Pos {
        self.pos_at(text, text.len())
    }
}

fn floor_char_boundary(text: &str, mut offset: usize) -> usize {
    while offset > 0 && !text.is_char_boundary(offset) {
        offset -= 1;
    }
    offset
}

/// UTF-8 byte column of `char_col` within `line` (clamped).
pub fn utf8_col(line: &str, char_col: u32) -> u32 {
    match line.char_indices().nth(char_col as usize) {
        Some((i, _)) => i as u32,
        None => line.len() as u32,
    }
}

/// `char` column of UTF-8 byte column `byte_col` within `line` (clamped,
/// rounding down inside a character).
pub fn char_col_from_utf8(line: &str, byte_col: u32) -> u32 {
    let upto = floor_char_boundary(line, (byte_col as usize).min(line.len()));
    line[..upto].chars().count() as u32
}

/// UTF-16 code-unit column of `char_col` within `line` (clamped).
pub fn utf16_col(line: &str, char_col: u32) -> u32 {
    line.chars()
        .take(char_col as usize)
        .map(|c| c.len_utf16() as u32)
        .sum()
}

/// `char` column of UTF-16 column `utf16_col` within `line` (clamped; a
/// column inside a surrogate pair rounds down).
pub fn char_col_from_utf16(line: &str, utf16_col: u32) -> u32 {
    let mut units = 0u32;
    let mut col = 0u32;
    for c in line.chars() {
        let next = units + c.len_utf16() as u32;
        if next > utf16_col {
            break;
        }
        units = next;
        col += 1;
    }
    col
}

/// Number of `char`s in `line`.
pub fn char_len(line: &str) -> u32 {
    line.chars().count() as u32
}

#[cfg(test)]
mod tests {
    use super::*;

    const TEXT: &str = "fn main() {\r\n    let s = \"héllo 🌍\";\n}\n";

    #[test]
    fn lines_are_indexed_without_terminators() {
        let idx = LineIndex::new(TEXT);
        assert_eq!(idx.line_count(), 4);
        assert_eq!(idx.line_text(TEXT, 0), "fn main() {");
        assert_eq!(idx.line_text(TEXT, 1), "    let s = \"héllo 🌍\";");
        assert_eq!(idx.line_text(TEXT, 2), "}");
        assert_eq!(idx.line_text(TEXT, 3), "");
        assert_eq!(idx.line_text(TEXT, 9), "");
    }

    #[test]
    fn offsets_and_positions_round_trip() {
        let idx = LineIndex::new(TEXT);
        for (offset, _) in TEXT.char_indices() {
            let pos = idx.pos_at(TEXT, offset);
            let back = idx.offset_at(TEXT, pos);
            // `\r` belongs to the terminator, so it maps to the line's end.
            if TEXT.as_bytes()[offset] == b'\r' || TEXT.as_bytes()[offset] == b'\n' {
                assert!(back <= offset);
            } else {
                assert_eq!(back, offset, "offset {offset} -> {pos:?}");
            }
        }
        assert_eq!(idx.pos_at(TEXT, TEXT.len()), Pos::new(3, 0));
        assert_eq!(idx.offset_at(TEXT, Pos::new(99, 0)), TEXT.len());
        assert_eq!(
            idx.offset_at(TEXT, Pos::new(2, 99)),
            idx.line_range(TEXT, 2).end
        );
    }

    #[test]
    fn offsets_inside_characters_round_down() {
        let text = "aé🌍";
        let idx = LineIndex::new(text);
        assert_eq!(idx.pos_at(text, 2), Pos::new(0, 1)); // inside `é`
        assert_eq!(idx.pos_at(text, 5), Pos::new(0, 2)); // inside the globe
        assert_eq!(idx.pos_at(text, 99), Pos::new(0, 3));
    }

    #[test]
    fn column_encodings_convert() {
        let line = "a🌍é";
        assert_eq!(utf16_col(line, 2), 3);
        assert_eq!(char_col_from_utf16(line, 3), 2);
        assert_eq!(char_col_from_utf16(line, 2), 1); // inside the surrogate pair
        assert_eq!(char_col_from_utf16(line, 99), 3);
        assert_eq!(utf8_col(line, 2), 5);
        assert_eq!(char_col_from_utf8(line, 5), 2);
        assert_eq!(char_col_from_utf8(line, 3), 1);
        assert_eq!(utf8_col(line, 99), line.len() as u32);
        assert_eq!(char_len(line), 3);
    }

    #[test]
    fn ranges_convert_both_ways() {
        let idx = LineIndex::new(TEXT);
        let start = TEXT.find("héllo").unwrap();
        let end = start + "héllo".len();
        let range = idx.range_at(TEXT, start..end);
        assert_eq!(range, Range::on_line(1, 13, 18));
        assert_eq!(idx.byte_range(TEXT, range), start..end);
    }

    #[test]
    fn empty_text_has_one_line() {
        let idx = LineIndex::new("");
        assert_eq!(idx.line_count(), 1);
        assert_eq!(idx.pos_at("", 0), Pos::ZERO);
        assert_eq!(idx.offset_at("", Pos::new(0, 5)), 0);
        assert_eq!(idx.end(""), Pos::ZERO);
    }
}
