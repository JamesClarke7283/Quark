// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! Position encodings.
//!
//! Quark counts columns in `char`s. A language server counts them in
//! whatever was negotiated during `initialize`: UTF-8 bytes, UTF-16 code
//! units (the protocol's default) or UTF-32 code units, which are `char`s.
//! Converting a column therefore needs the text of its line.

use lsp_types::PositionEncodingKind;
use quark_protocol::text::{
    char_col_from_utf8, char_col_from_utf16, char_len, utf8_col, utf16_col,
};

/// The unit a server counts columns in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum PositionEncoding {
    /// UTF-8 bytes.
    Utf8,
    /// UTF-16 code units: what a server uses unless it says otherwise.
    #[default]
    Utf16,
    /// Unicode scalar values, the unit of [`quark_protocol::Pos`].
    Utf32,
}

impl PositionEncoding {
    /// What Quark offers in `general.positionEncodings`, most preferred
    /// first. UTF-8 leads because it is what most servers use natively.
    pub(crate) fn offered() -> Vec<PositionEncodingKind> {
        vec![
            PositionEncodingKind::UTF8,
            PositionEncodingKind::UTF32,
            PositionEncodingKind::UTF16,
        ]
    }

    /// The encoding a server announced in `capabilities.positionEncoding`.
    /// Absent or unknown values mean the protocol default.
    pub(crate) fn from_capability(value: Option<&str>) -> Self {
        match value {
            Some("utf-8") => PositionEncoding::Utf8,
            Some("utf-32") => PositionEncoding::Utf32,
            _ => PositionEncoding::Utf16,
        }
    }

    /// The column, in this encoding, of the `char` column `col` of `line`.
    /// Columns past the end of the line clamp to its end.
    pub(crate) fn encode(self, line: &str, col: u32) -> u32 {
        match self {
            PositionEncoding::Utf8 => utf8_col(line, col),
            PositionEncoding::Utf16 => utf16_col(line, col),
            PositionEncoding::Utf32 => col.min(char_len(line)),
        }
    }

    /// The `char` column of `line` that `units` of this encoding point at.
    /// Columns past the end clamp to it; a column inside a character rounds
    /// down to the character's start.
    pub(crate) fn decode(self, line: &str, units: u32) -> u32 {
        match self {
            PositionEncoding::Utf8 => char_col_from_utf8(line, units),
            PositionEncoding::Utf16 => char_col_from_utf16(line, units),
            PositionEncoding::Utf32 => units.min(char_len(line)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `a`, an astral character (4 UTF-8 bytes, 2 UTF-16 units), `é`
    /// (2 UTF-8 bytes, 1 UTF-16 unit) and `z`.
    const LINE: &str = "a🌍éz";

    #[test]
    fn char_columns_are_encoded() {
        let cases = [
            (PositionEncoding::Utf8, [0, 1, 5, 7, 8]),
            (PositionEncoding::Utf16, [0, 1, 3, 4, 5]),
            (PositionEncoding::Utf32, [0, 1, 2, 3, 4]),
        ];
        for (encoding, expected) in cases {
            for (col, units) in expected.into_iter().enumerate() {
                assert_eq!(
                    encoding.encode(LINE, col as u32),
                    units,
                    "{encoding:?} {col}"
                );
                assert_eq!(
                    encoding.decode(LINE, units),
                    col as u32,
                    "{encoding:?} {units}"
                );
            }
        }
    }

    #[test]
    fn columns_past_the_end_clamp() {
        assert_eq!(PositionEncoding::Utf8.encode(LINE, 99), 8);
        assert_eq!(PositionEncoding::Utf16.encode(LINE, 99), 5);
        assert_eq!(PositionEncoding::Utf32.encode(LINE, 99), 4);
        assert_eq!(PositionEncoding::Utf8.decode(LINE, 99), 4);
        assert_eq!(PositionEncoding::Utf16.decode(LINE, 99), 4);
        assert_eq!(PositionEncoding::Utf32.decode(LINE, 99), 4);
        assert_eq!(PositionEncoding::Utf16.decode("", 3), 0);
    }

    #[test]
    fn columns_inside_a_character_round_down() {
        // Bytes 2, 3 and 4 are inside the globe; so is UTF-16 unit 2.
        for inside in [2, 3, 4] {
            assert_eq!(PositionEncoding::Utf8.decode(LINE, inside), 1);
        }
        assert_eq!(PositionEncoding::Utf16.decode(LINE, 2), 1);
        // Byte 6 is inside `é`.
        assert_eq!(PositionEncoding::Utf8.decode(LINE, 6), 2);
    }

    #[test]
    fn the_servers_choice_is_honoured() {
        assert_eq!(
            PositionEncoding::from_capability(Some("utf-8")),
            PositionEncoding::Utf8
        );
        assert_eq!(
            PositionEncoding::from_capability(Some("utf-32")),
            PositionEncoding::Utf32
        );
        assert_eq!(
            PositionEncoding::from_capability(Some("utf-16")),
            PositionEncoding::Utf16
        );
        assert_eq!(
            PositionEncoding::from_capability(None),
            PositionEncoding::Utf16
        );
        assert_eq!(
            PositionEncoding::from_capability(Some("ebcdic")),
            PositionEncoding::Utf16
        );
        let offered: Vec<String> = PositionEncoding::offered()
            .iter()
            .map(|kind| kind.as_str().to_owned())
            .collect();
        assert_eq!(offered, ["utf-8", "utf-32", "utf-16"]);
    }
}
