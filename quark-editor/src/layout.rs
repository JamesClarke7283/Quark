// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! Monospace layout arithmetic and indentation helpers.
//!
//! Columns come in two flavours: *char columns* (what [`quark_protocol::Pos`]
//! counts) and *visual columns* (cells of a monospace grid, where a tab runs
//! to the next tab stop and a wide character takes two cells). Vertical cursor
//! movement, indentation and the view's hit-testing all convert between them.

use unicode_segmentation::UnicodeSegmentation;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

/// Number of cells one grapheme cluster occupies when it starts at visual
/// column `at`.
fn cluster_width(cluster: &str, at: u32, tab_size: u32) -> u32 {
    let mut chars = cluster.chars();
    match (chars.next(), chars.next()) {
        (Some('\t'), None) => tab_size - at % tab_size,
        // A control character has no width of its own; the view draws a
        // placeholder for it, one cell wide.
        (Some(c), None) if c.is_control() => 1,
        (Some(c), None) => c.width().unwrap_or(0) as u32,
        _ => cluster.width() as u32,
    }
}

/// Visual (monospace-cell) column of char column `col` in `line`: tabs advance
/// to the next multiple of `tab_size`, wide characters take two cells and
/// zero-width characters none.
///
/// A column inside a grapheme cluster has the visual column of the cluster's
/// start; a column past the end of the line has the line's width.
pub fn visual_col(line: &str, col: u32, tab_size: u32) -> u32 {
    let tab_size = tab_size.max(1);
    let mut visual = 0u32;
    let mut chars = 0u32;
    for cluster in line.graphemes(true) {
        let len = cluster.chars().count() as u32;
        if col < chars + len {
            return visual;
        }
        visual = visual.saturating_add(cluster_width(cluster, visual, tab_size));
        chars += len;
    }
    visual
}

/// The char column whose cell contains, or is nearest to, visual column
/// `vcol` — the inverse of [`visual_col`].
///
/// Inside a tab or a wide character the nearer edge wins and a tie goes to the
/// left; a column past the end of the line gives the line's length.
pub fn col_at_visual(line: &str, vcol: u32, tab_size: u32) -> u32 {
    let tab_size = tab_size.max(1);
    let mut visual = 0u32;
    let mut chars = 0u32;
    for cluster in line.graphemes(true) {
        let next = visual.saturating_add(cluster_width(cluster, visual, tab_size));
        let len = cluster.chars().count() as u32;
        if next >= vcol {
            return if next - vcol < vcol.saturating_sub(visual) {
                chars + len
            } else {
                chars
            };
        }
        visual = next;
        chars += len;
    }
    chars
}

/// Width of `line` in monospace cells.
pub fn visual_width(line: &str, tab_size: u32) -> u32 {
    visual_col(line, u32::MAX, tab_size)
}

/// How many indentation guides each of the lines `first..last` shows: one
/// for every `tab_size` cells of its indentation.
///
/// A blank line has no indentation of its own and continues the guides of
/// the block it is in, which the nearest lines with text above and below
/// tell: between two lines of the same depth it has theirs; where the
/// block gets deeper below, it is already inside the deeper block. Where
/// the text below is shallower, a language with closing brackets is still
/// inside the block that the line below closes, while one that delimits
/// blocks by indentation alone (`off_side`: Python) is still in the block
/// above.
///
/// `line` gives the text of a line, `None` past the end of the document.
pub fn guide_levels(
    line: &dyn Fn(usize) -> Option<String>,
    first: usize,
    last: usize,
    tab_size: u32,
    off_side: bool,
) -> Vec<u32> {
    /// How far a blank line looks for text around it.
    const REACH: usize = 400;
    let tab_size = tab_size.max(1);
    // The indentation of a line in cells; `None` when it has no text.
    let indent = |index: usize| -> Option<Option<u32>> {
        let text = line(index)?;
        let lead = indentation_of(&text);
        Some((lead.len() < text.len()).then(|| visual_width(lead, tab_size)))
    };
    let mut levels = Vec::with_capacity(last.saturating_sub(first));
    // The nearest line with text at or before the previous line.
    let mut above: Option<u32> = (first.saturating_sub(REACH)..first)
        .rev()
        .find_map(|index| indent(index).flatten());
    // The nearest line with text after a run of blank lines, found once
    // for the whole run: (the line it was found for, its indentation).
    let mut below: Option<(usize, Option<u32>)> = None;
    for index in first..last {
        let Some(own) = indent(index) else {
            levels.push(0);
            continue;
        };
        if let Some(cells) = own {
            above = Some(cells);
            below = None;
            levels.push(cells.div_ceil(tab_size));
            continue;
        }
        let next = match below {
            Some((until, cells)) if index < until => cells,
            _ => {
                let found = (index + 1..index + 1 + REACH)
                    .map_while(|at| indent(at).map(|cells| (at, cells)))
                    .find_map(|(at, cells)| cells.map(|cells| (at, cells)));
                below = Some((
                    found.map_or(index + 1 + REACH, |(at, _)| at),
                    found.map(|(_, cells)| cells),
                ));
                found.map(|(_, cells)| cells)
            }
        };
        levels.push(match (above, next) {
            (Some(above), Some(next)) if above < next => 1 + above / tab_size,
            (Some(above), Some(next)) if above == next => next.div_ceil(tab_size),
            (Some(above), Some(_)) if off_side => above.div_ceil(tab_size),
            (Some(_), Some(next)) => 1 + next / tab_size,
            _ => 0,
        });
    }
    levels
}

/// The indentation of line `index` in cells: `None` past the end of the
/// document, `Some(None)` for a line without text.
fn indent_cells(
    line: &dyn Fn(usize) -> Option<String>,
    index: usize,
    tab_size: u32,
) -> Option<Option<u32>> {
    let text = line(index)?;
    let lead = indentation_of(&text);
    Some((lead.len() < text.len()).then(|| visual_width(lead, tab_size.max(1))))
}

/// Whether the line `at` heads a block that can be folded away: the next
/// line with text is indented deeper than it is.
///
/// `line` gives the text of a line, `None` past the end of the document.
pub fn heads_block(line: &dyn Fn(usize) -> Option<String>, at: usize, tab_size: u32) -> bool {
    /// How many blank lines may stand between a line and its block.
    const REACH: usize = 100;
    let Some(Some(own)) = indent_cells(line, at, tab_size) else {
        return false;
    };
    (at + 1..at + 1 + REACH)
        .map_while(|index| indent_cells(line, index, tab_size))
        .find_map(|cells| cells)
        .is_some_and(|next| next > own)
}

/// The last line of the block that the line `at` heads: the lines below it
/// that are indented deeper, up to the last of them that has text. A line
/// that closes the block at the header's own depth (`}`) is not part of it,
/// and neither are the blank lines after it. `None` when `at` heads no
/// block.
pub fn block_end(
    line: &dyn Fn(usize) -> Option<String>,
    at: usize,
    tab_size: u32,
) -> Option<usize> {
    let own = indent_cells(line, at, tab_size)??;
    let mut end = None;
    for index in at + 1.. {
        match indent_cells(line, index, tab_size) {
            Some(Some(cells)) if cells > own => end = Some(index),
            // A blank line belongs to the block when deeper text follows.
            Some(None) => {}
            _ => break,
        }
    }
    end
}

/// The line that heads the innermost block `at` is in: the nearest line
/// above it with text that is indented less. `None` at the top level.
pub fn block_start(
    line: &dyn Fn(usize) -> Option<String>,
    at: usize,
    tab_size: u32,
) -> Option<usize> {
    // A blank line is as deep as the text around it: the shallower of the
    // nearest lines with text above and below.
    let own = match indent_cells(line, at, tab_size)? {
        Some(cells) => cells,
        None => {
            let above = (0..at)
                .rev()
                .find_map(|index| indent_cells(line, index, tab_size)?);
            let below = (at + 1..)
                .map_while(|index| indent_cells(line, index, tab_size))
                .find_map(|cells| cells);
            match (above, below) {
                (Some(above), Some(below)) => above.max(below),
                (Some(only), None) | (None, Some(only)) => only,
                (None, None) => return None,
            }
        }
    };
    (0..at).rev().find(|index| {
        indent_cells(line, *index, tab_size)
            .is_some_and(|cells| cells.is_some_and(|cells| cells < own))
    })
}

/// One grapheme cluster of a line, as the cell grid sees it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Cluster {
    /// The `char`s it consists of.
    pub chars: u32,
    /// The cells it takes.
    pub cells: u32,
    /// Whether it is white space, after which a line may be broken.
    pub space: bool,
}

/// The grapheme clusters of `line` with the cells each of them takes.
pub fn clusters(line: &str, tab_size: u32) -> impl Iterator<Item = Cluster> + '_ {
    let tab_size = tab_size.max(1);
    let mut visual = 0u32;
    line.graphemes(true).map(move |cluster| {
        let cells = cluster_width(cluster, visual, tab_size);
        visual = visual.saturating_add(cells);
        Cluster {
            chars: cluster.chars().count() as u32,
            cells,
            space: cluster.chars().all(char::is_whitespace),
        }
    })
}

/// Where a line that is wider than `width` cells is broken into rows: the
/// cell, counted from the start of the line, at which each row after the
/// first begins. Empty when the line fits.
///
/// `units` are the things on the line from left to right, each with the
/// cells it takes and whether a row may end after it (white space). A row
/// is broken after the last white space that fits; a word longer than a row
/// is broken where the row ends. One space may hang over the edge, so that a
/// row never starts with the space that separated two words. Rows after the
/// first are `indent` cells narrower (they are drawn indented).
pub fn wrap_rows(
    units: impl IntoIterator<Item = (u32, bool)>,
    width: u32,
    indent: u32,
) -> Vec<u32> {
    let width = width.max(1);
    // An indented row keeps at least half the width, however deep the line.
    let indent = indent.min(width / 2);
    let mut breaks = Vec::new();
    let mut row_start = 0u32;
    let mut room = width;
    // The cell after the last white space of the row, where it may end.
    let mut after_space: Option<u32> = None;
    let mut cell = 0u32;
    let mut previous_was_space = false;
    for (cells, space) in units {
        let hangs = space && !previous_was_space && cells == 1;
        if cell + cells > row_start + room && cell > row_start && !hangs {
            let at = after_space.filter(|at| *at > row_start).unwrap_or(cell);
            breaks.push(at);
            row_start = at;
            room = width - indent;
            after_space = None;
            // What was carried over from the old row may itself be too long
            // for the new one: then it is cut where the row ends.
            while cell + cells > row_start + room && cell > row_start {
                breaks.push(cell);
                row_start = cell;
            }
        }
        cell = cell.saturating_add(cells);
        if space {
            after_space = Some(cell);
        }
        previous_was_space = space;
    }
    breaks
}

/// The leading whitespace (spaces and tabs) of `line`.
pub fn indentation_of(line: &str) -> &str {
    let end = line
        .find(|c: char| c != ' ' && c != '\t')
        .unwrap_or(line.len());
    &line[..end]
}

/// One level of indentation for the given settings.
pub(crate) fn indent_unit(insert_spaces: bool, tab_size: u32) -> String {
    if insert_spaces {
        " ".repeat(tab_size.max(1) as usize)
    } else {
        String::from("\t")
    }
}

/// Whitespace that is `width` cells wide, in the style the settings ask for.
pub(crate) fn make_indent(width: u32, insert_spaces: bool, tab_size: u32) -> String {
    let tab_size = tab_size.max(1);
    if insert_spaces {
        " ".repeat(width as usize)
    } else {
        let mut indent = "\t".repeat((width / tab_size) as usize);
        indent.push_str(&" ".repeat((width % tab_size) as usize));
        indent
    }
}

/// How many lines [`detect_indentation`] looks at.
const DETECT_MAX_LINES: usize = 10_000;

/// The indentation step between two consecutive non-blank lines.
struct Step {
    spaces: usize,
    /// The difference looks like alignment under the previous line rather
    /// than a level of nesting.
    alignment: bool,
}

/// Compares the indentation of two lines, given as char vectors with the
/// index of their first non-blank character.
fn indentation_step(prev: &[char], prev_indent: usize, line: &[char], indent: usize) -> Step {
    let mut step = Step {
        spaces: 0,
        alignment: false,
    };
    let common = prev[..prev_indent]
        .iter()
        .zip(&line[..indent])
        .take_while(|(a, b)| a == b)
        .count();
    let count = |chars: &[char]| {
        let spaces = chars.iter().filter(|&&c| c == ' ').count();
        (spaces, chars.len() - spaces)
    };
    let (prev_spaces, prev_tabs) = count(&prev[common..prev_indent]);
    let (spaces, tabs) = count(&line[common..indent]);
    if (prev_spaces > 0 && prev_tabs > 0) || (spaces > 0 && tabs > 0) {
        return step;
    }
    let tabs_diff = prev_tabs.abs_diff(tabs);
    let spaces_diff = prev_spaces.abs_diff(spaces);
    if tabs_diff == 0 {
        step.spaces = spaces_diff;
        // `const a = 1,` followed by `      b = 2;` aligns, it does not nest.
        if spaces_diff > 0
            && spaces >= 1
            && spaces - 1 < prev.len()
            && spaces < line.len()
            && line[spaces] != ' '
            && prev[spaces - 1] == ' '
            && prev.last() == Some(&',')
        {
            step.alignment = true;
        }
        return step;
    }
    if spaces_diff % tabs_diff == 0 {
        step.spaces = spaces_diff / tabs_diff;
    }
    step
}

/// Guess `(insert_spaces, tab_size)` from a file's contents; `None` when
/// there is no evidence either way (no indented lines, or as many indented
/// with tabs as with spaces).
///
/// Looks at the first 10,000 lines. For a file indented with tabs there is
/// nothing to measure a width from: the size reported is then `4`, and
/// callers with a preferred tab width should keep their own.
pub fn detect_indentation(text: &str) -> Option<(bool, u8)> {
    const GUESSES: [usize; 7] = [2, 4, 6, 8, 3, 5, 7];
    let mut with_tabs = 0usize;
    let mut with_spaces = 0usize;
    let mut step_counts = [0usize; 9];
    let mut prev: Vec<char> = Vec::new();
    let mut prev_indent = 0usize;
    let mut line: Vec<char> = Vec::new();

    for raw in text.split('\n').take(DETECT_MAX_LINES) {
        let raw = raw.strip_suffix('\r').unwrap_or(raw);
        let Some(indent_bytes) = raw.find(|c: char| c != ' ' && c != '\t') else {
            continue; // blank
        };
        let leading = &raw[..indent_bytes];
        let tabs = leading.bytes().filter(|&b| b == b'\t').count();
        let spaces = leading.len() - tabs;
        if tabs > 0 {
            with_tabs += 1;
        } else if spaces > 1 {
            with_spaces += 1;
        }
        line.clear();
        line.extend(raw.chars());
        let indent = leading.len(); // ASCII only, so bytes are chars
        let step = indentation_step(&prev, prev_indent, &line, indent);
        if step.alignment {
            continue;
        }
        if step.spaces < step_counts.len() {
            step_counts[step.spaces] += 1;
        }
        std::mem::swap(&mut prev, &mut line);
        prev_indent = indent;
    }

    if with_tabs == with_spaces {
        return None;
    }
    if with_tabs > with_spaces {
        return Some((false, 4));
    }
    let mut size = 4usize;
    let mut best = 0usize;
    for guess in GUESSES {
        if step_counts[guess] > best {
            best = step_counts[guess];
            size = guess;
        }
    }
    // Deeply nested two-space files step by four often enough to look like
    // four-space files; let two win when it is well represented.
    if size == 4 && step_counts[4] > 0 && step_counts[2] > 0 && step_counts[2] >= step_counts[4] / 2
    {
        size = 2;
    }
    Some((true, size as u8))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn levels(text: &str, off_side: bool) -> Vec<u32> {
        let lines: Vec<&str> = text.split('\n').collect();
        guide_levels(
            &|index| lines.get(index).map(|line| (*line).to_owned()),
            0,
            lines.len(),
            4,
            off_side,
        )
    }

    #[test]
    fn guides_follow_the_indentation() {
        let code = "fn a() {\n    if x {\n        y;\n    }\n}";
        assert_eq!(levels(code, false), [0, 1, 2, 1, 0]);
        // Tabs count by their width; a partial level still gets its guide.
        assert_eq!(levels("a\n\tb\n\t\tc\n      d", false), [0, 1, 2, 2]);
    }

    #[test]
    fn blank_lines_continue_the_block_they_are_in() {
        // Between two lines of one depth.
        assert_eq!(levels("    a;\n\n    b;", false), [1, 1, 1]);
        // Where the block gets deeper below.
        assert_eq!(levels("fn a() {\n\n    b;", false), [0, 1, 1]);
        // Before the bracket that closes the block.
        assert_eq!(
            levels("    if x {\n        y;\n\n    }", false),
            [1, 2, 2, 1]
        );
        // Python: the blank line after a block still belongs to it.
        assert_eq!(levels("def a():\n    b\n\nc", true), [0, 1, 1, 0]);
        assert_eq!(levels("def a():\n    b\n\nc", false), [0, 1, 1, 0]);
        assert_eq!(levels("    if x:\n        y\n\n    z", true), [1, 2, 2, 1]);
        // Whitespace alone is blank too; several blank lines agree.
        assert_eq!(levels("    a;\n    \n\n\n    b;", false), [1, 1, 1, 1, 1]);
        // Nothing above or nothing below: no guide.
        assert_eq!(levels("\n    a;\n", false), [0, 1, 0]);
    }

    #[test]
    fn guides_can_be_asked_for_part_of_a_document() {
        let lines = ["{", "    a", "", "    b", "}"];
        let got = guide_levels(
            &|index| lines.get(index).map(|line| (*line).to_owned()),
            2,
            4,
            4,
            false,
        );
        assert_eq!(got, [1, 1]);
        // Lines past the end have none.
        let got = guide_levels(
            &|index| lines.get(index).map(|line| (*line).to_owned()),
            3,
            7,
            4,
            false,
        );
        assert_eq!(got, [1, 0, 0, 0]);
    }

    fn text_of<'a>(lines: &'a [&'a str]) -> impl Fn(usize) -> Option<String> + 'a {
        move |index| lines.get(index).map(|line| (*line).to_owned())
    }

    #[test]
    fn a_block_is_the_deeper_lines_below_its_header() {
        let code = [
            "fn a() {",   // 0
            "    if x {", // 1
            "        y;", // 2
            "",           // 3
            "        z;", // 4
            "    }",      // 5
            "",           // 6
            "}",          // 7
            "",           // 8
            "fn b() {}",  // 9
        ];
        let line = text_of(&code);
        assert!(heads_block(&line, 0, 4));
        assert!(heads_block(&line, 1, 4));
        assert!(!heads_block(&line, 2, 4));
        assert!(!heads_block(&line, 3, 4), "a blank line heads nothing");
        assert!(!heads_block(&line, 5, 4));
        assert!(!heads_block(&line, 7, 4));
        assert!(!heads_block(&line, 9, 4));
        assert!(!heads_block(&line, 99, 4));
        // The closing bracket and the blank lines after the block stay.
        assert_eq!(block_end(&line, 0, 4), Some(5));
        assert_eq!(block_end(&line, 1, 4), Some(4));
        assert_eq!(block_end(&line, 2, 4), None);
        assert_eq!(block_end(&line, 9, 4), None);
        // Where a line is, by the line that heads its block.
        assert_eq!(block_start(&line, 2, 4), Some(1));
        assert_eq!(block_start(&line, 3, 4), Some(1));
        assert_eq!(block_start(&line, 5, 4), Some(0));
        assert_eq!(block_start(&line, 1, 4), Some(0));
        assert_eq!(block_start(&line, 0, 4), None);
        assert_eq!(block_start(&line, 7, 4), None);
    }

    #[test]
    fn a_block_delimited_by_indentation_alone_ends_with_its_last_line() {
        let code = [
            "def a():", "    b", "", "    c", "", "", "d", "\te:", "\t\tf",
        ];
        let line = text_of(&code);
        assert_eq!(block_end(&line, 0, 4), Some(3));
        assert!(heads_block(&line, 7, 4));
        assert_eq!(block_end(&line, 7, 4), Some(8));
        // The last block runs to the end of the document.
        let open = ["a:", "  b", "  c"];
        assert_eq!(block_end(&text_of(&open), 0, 2), Some(2));
    }

    fn rows(text: &str, width: u32, indent: u32) -> Vec<String> {
        let units: Vec<Cluster> = clusters(text, 4).collect();
        let breaks = wrap_rows(
            units.iter().map(|unit| (unit.cells, unit.space)),
            width,
            indent,
        );
        let mut out = Vec::new();
        let mut cell = 0u32;
        let mut row = String::new();
        let mut next = 0usize;
        let mut chars = text.chars();
        for unit in &units {
            if breaks.get(next) == Some(&cell) {
                out.push(std::mem::take(&mut row));
                next += 1;
            }
            row.extend(chars.by_ref().take(unit.chars as usize));
            cell += unit.cells;
        }
        out.push(row);
        assert_eq!(
            next,
            breaks.len(),
            "every break is at the start of a cluster"
        );
        out
    }

    #[test]
    fn a_line_is_broken_after_the_last_word_that_fits() {
        assert_eq!(rows("short", 10, 0), ["short"]);
        assert_eq!(rows("", 10, 0), [""]);
        assert_eq!(rows("exactly 10", 10, 0), ["exactly 10"]);
        assert_eq!(
            rows("the quick brown fox jumps", 10, 0),
            ["the quick ", "brown fox ", "jumps"]
        );
        // The space between two words hangs over the edge rather than start
        // the next row.
        assert_eq!(rows("aaaaaaaaaa bb", 10, 0), ["aaaaaaaaaa ", "bb"]);
        // More than one space is broken like anything else.
        assert_eq!(rows("aaaaaaaaaa  bb", 10, 0), ["aaaaaaaaaa ", " bb"]);
    }

    #[test]
    fn a_word_longer_than_a_row_is_cut_where_the_row_ends() {
        assert_eq!(
            rows("abcdefghijklmnopqrstuvwxy", 10, 0),
            ["abcdefghij", "klmnopqrst", "uvwxy"]
        );
        assert_eq!(
            rows("see abcdefghijklmnopqrstuvwxy now", 10, 0),
            ["see ", "abcdefghij", "klmnopqrst", "uvwxy now"]
        );
        // Wide characters are never split, and never overhang.
        assert_eq!(
            rows("日本語日本語日本語", 5, 0),
            ["日本", "語日", "本語", "日本", "語"]
        );
    }

    #[test]
    fn rows_after_the_first_are_narrower_by_their_indentation() {
        assert_eq!(
            rows("    let value = compute(first, second);", 20, 4),
            ["    let value = ", "compute(first, ", "second);"]
        );
        // However deep the line is, half the width stays for text.
        assert_eq!(
            rows("abcdefghijklmnopqrstuvwxyz", 10, 9),
            ["abcdefghij", "klmno", "pqrst", "uvwxy", "z"]
        );
        // A width of nothing is treated as one cell.
        assert_eq!(rows("abc", 0, 0), ["a", "b", "c"]);
    }

    #[test]
    fn clusters_know_their_cells() {
        let got: Vec<(u32, u32, bool)> = clusters("a\t日e\u{301} ", 4)
            .map(|cluster| (cluster.chars, cluster.cells, cluster.space))
            .collect();
        assert_eq!(
            got,
            [
                (1, 1, false),
                (1, 3, true),
                (1, 2, false),
                (2, 1, false),
                (1, 1, true)
            ]
        );
    }

    #[test]
    fn control_characters_take_the_cell_their_placeholder_is_drawn_in() {
        assert_eq!(visual_col("a\u{7}b", 2, 4), 2);
        assert_eq!(visual_width("\u{0}\u{1b}x", 4), 3);
    }

    #[test]
    fn visual_columns_expand_tabs() {
        assert_eq!(visual_col("\tx", 0, 4), 0);
        assert_eq!(visual_col("\tx", 1, 4), 4);
        assert_eq!(visual_col("\tx", 2, 4), 5);
        assert_eq!(visual_col("ab\tx", 3, 4), 4);
        assert_eq!(visual_col("abcd\tx", 5, 4), 8);
        assert_eq!(visual_col("a\tb", 2, 8), 8);
        assert_eq!(visual_width("\t\t", 4), 8);
        assert_eq!(visual_width("", 4), 0);
    }

    #[test]
    fn visual_columns_count_wide_and_zero_width_characters() {
        assert_eq!(visual_width("日本語", 4), 6);
        assert_eq!(visual_col("日本語", 2, 4), 4);
        // e + combining acute is one cell.
        assert_eq!(visual_width("e\u{301}x", 4), 2);
        // A column inside the cluster sits at the cluster's start.
        assert_eq!(visual_col("e\u{301}x", 1, 4), 0);
        assert_eq!(visual_col("e\u{301}x", 2, 4), 1);
        // A family emoji is one wide cell pair, not three.
        assert_eq!(visual_width("👨\u{200D}👩\u{200D}👧", 4), 2);
        // Zero-width space.
        assert_eq!(visual_width("a\u{200B}b", 4), 2);
    }

    #[test]
    fn a_column_past_the_end_has_the_line_width() {
        assert_eq!(visual_col("abc", 99, 4), 3);
        assert_eq!(col_at_visual("abc", 99, 4), 3);
        assert_eq!(col_at_visual("", 5, 4), 0);
    }

    #[test]
    fn a_zero_tab_size_is_treated_as_one() {
        assert_eq!(visual_col("\t\tx", 2, 0), 2);
        assert_eq!(col_at_visual("\t\tx", 2, 0), 2);
    }

    #[test]
    fn char_columns_come_back_from_visual_columns() {
        assert_eq!(col_at_visual("abc", 0, 4), 0);
        assert_eq!(col_at_visual("abc", 2, 4), 2);
        // Inside a tab: the nearer edge, ties to the left.
        assert_eq!(col_at_visual("\tx", 1, 4), 0);
        assert_eq!(col_at_visual("\tx", 2, 4), 0);
        assert_eq!(col_at_visual("\tx", 3, 4), 1);
        assert_eq!(col_at_visual("\tx", 4, 4), 1);
        assert_eq!(col_at_visual("\tx", 5, 4), 2);
        // Inside a wide character.
        assert_eq!(col_at_visual("日本", 1, 4), 0);
        assert_eq!(col_at_visual("日本", 2, 4), 1);
        assert_eq!(col_at_visual("日本", 3, 4), 1);
        // Never inside a cluster.
        assert_eq!(col_at_visual("e\u{301}x", 1, 4), 2);
    }

    #[test]
    fn visual_and_char_columns_round_trip_on_cluster_starts() {
        let line = "a\tbc\t日e\u{301}本\tz";
        let mut col = 0u32;
        for cluster in line.graphemes(true) {
            let visual = visual_col(line, col, 4);
            assert_eq!(col_at_visual(line, visual, 4), col, "column {col}");
            col += cluster.chars().count() as u32;
        }
    }

    #[test]
    fn leading_whitespace_is_the_indentation() {
        assert_eq!(indentation_of("    foo"), "    ");
        assert_eq!(indentation_of("\t  foo bar"), "\t  ");
        assert_eq!(indentation_of("foo"), "");
        assert_eq!(indentation_of("   "), "   ");
        assert_eq!(indentation_of(""), "");
        assert_eq!(indentation_of("\u{a0}x"), "");
    }

    #[test]
    fn indentation_strings_follow_the_settings() {
        assert_eq!(indent_unit(true, 2), "  ");
        assert_eq!(indent_unit(false, 2), "\t");
        assert_eq!(make_indent(6, true, 4), "      ");
        assert_eq!(make_indent(6, false, 4), "\t  ");
        assert_eq!(make_indent(0, false, 4), "");
    }

    #[test]
    fn detects_spaces_and_their_size() {
        let four = "fn main() {\n    let a = 1;\n    if a > 0 {\n        go();\n    }\n}\n";
        assert_eq!(detect_indentation(four), Some((true, 4)));
        let two = "a:\n  b:\n    c: 1\n  d:\n    e: 2\n    f:\n      g: 3\n";
        assert_eq!(detect_indentation(two), Some((true, 2)));
        let three = "x\n   y\n      z\n   w\n";
        assert_eq!(detect_indentation(three), Some((true, 3)));
    }

    #[test]
    fn detects_tabs() {
        let tabs = "func main() {\n\tx := 1\n\tif x > 0 {\n\t\tgo()\n\t}\n}\n";
        assert_eq!(detect_indentation(tabs), Some((false, 4)));
    }

    #[test]
    fn no_indentation_is_no_evidence() {
        assert_eq!(detect_indentation(""), None);
        assert_eq!(detect_indentation("a\nb\nc\n"), None);
        assert_eq!(detect_indentation("\n\n   \n"), None);
        // One line each way is a tie.
        assert_eq!(detect_indentation("a\n\tb\nc\n    d\n"), None);
    }

    #[test]
    fn alignment_is_not_mistaken_for_nesting() {
        let aligned =
            "const a = 1,\n      b = 2;\nfunction f() {\n  return a;\n}\nif (a) {\n  f();\n}\n";
        assert_eq!(detect_indentation(aligned), Some((true, 2)));
    }

    #[test]
    fn carriage_returns_do_not_confuse_detection() {
        let text = "a {\r\n    b;\r\n    c {\r\n        d;\r\n    }\r\n}\r\n";
        assert_eq!(detect_indentation(text), Some((true, 4)));
    }
}
