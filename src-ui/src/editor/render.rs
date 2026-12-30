// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! Turning lines, tokens and selections into HTML for the editor's layers.
//!
//! The editor draws on a monospace cell grid. Text is laid out by the
//! browser, but every character is made to take a whole number of cells:
//! tabs become spaces, and characters outside the bundled font's coverage
//! are wrapped in fixed-width boxes, so that column arithmetic done in Rust
//! and what is on screen always agree.

use std::fmt::Write as _;

use quark_editor::Selection;
use quark_protocol::{Pos, Range};
use quark_syntax::Token;
use unicode_width::UnicodeWidthChar;

use super::{inlay::Inlay, rows::LineWrap};

/// Pixel metrics of the cell grid.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Metrics {
    /// Height of a line.
    pub line: f64,
    /// Width of a cell.
    pub cell: f64,
    /// Width of the gutter (line numbers and markers).
    pub gutter: f64,
    /// Space between the gutter and the text.
    pub pad: f64,
}

impl Metrics {
    /// X of a visual column, relative to the text origin.
    pub fn x(&self, column: u32) -> f64 {
        f64::from(column) * self.cell
    }
    /// Y of a row of the view.
    pub fn y(&self, row: u32) -> f64 {
        f64::from(row) * self.line
    }
}

/// Where the characters of the document are on the cell grid, with
/// whatever is drawn between them (inlay hints) taken into account, and
/// which rows of the view its lines take.
pub trait Grid {
    /// The cell at which a caret before the character at `col` of `line`
    /// stands, counted from the start of the line.
    fn column(&self, line: usize, col: u32) -> u32;
    /// The cells `line` takes.
    fn width(&self, line: usize) -> u32;
    /// The first row of `line`.
    fn row(&self, line: usize) -> u32;
    /// Whether `line` is folded away.
    fn hidden(&self, line: usize) -> bool;
    /// How `line` is broken into rows, when it takes more than one.
    fn wrap(&self, line: usize) -> Option<LineWrap>;
}

/// The rows a wrapped line is drawn on.
pub struct RowBreaks<'a> {
    pub wrap: &'a LineWrap,
    /// Y of the line's first row.
    pub top: f64,
    /// Height of a row.
    pub height: f64,
}

/// Start the next row of a wrapped line where one begins at `cell`: the
/// token that is being written carries on in it.
fn break_row(
    rows: Option<&RowBreaks>,
    cell: u32,
    next: &mut usize,
    open: Option<&str>,
    out: &mut String,
) {
    let Some(rows) = rows else { return };
    while rows.wrap.breaks.get(*next).is_some_and(|at| *at <= cell) {
        *next += 1;
        if open.is_some() {
            out.push_str("</span>");
        }
        _ = write!(
            out,
            "</div><div class=\"ed-line\" style=\"top:{:.1}px;padding-left:{}ch\">",
            rows.top + *next as f64 * rows.height,
            rows.wrap.indent
        );
        if let Some(class) = open {
            out.push_str("<span class=\"");
            out.push_str(class);
            out.push_str("\">");
        }
    }
}

/// Characters the bundled font draws exactly one cell wide.
fn is_plain(c: char) -> bool {
    (c as u32) < 0x0250 || matches!(c as u32, 0x2010..=0x2027 | 0x2030..=0x205E | 0x20AC)
}

/// The cells `text` takes when drawn at the size of the code.
pub fn cells_of(text: &str) -> u32 {
    text.chars()
        .map(|c| {
            if is_plain(c) || c.is_control() {
                1
            } else {
                c.width().unwrap_or(0) as u32
            }
        })
        .sum()
}

/// Append text that is not part of the document (a hint), escaped.
fn push_text(text: &str, out: &mut String) {
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            _ if c.is_control() => out.push(' '),
            _ => out.push(c),
        }
    }
}

/// Append one line of text as HTML with its tokens as spans and its inlay
/// hints (sorted by column) between the characters they stand before. The
/// caller has opened the line's element; where the line is wrapped (`rows`),
/// that element is closed and one more opened for every further row.
pub fn line_html(
    text: &str,
    tokens: &[Token],
    tab_size: u32,
    show_whitespace: bool,
    inlays: &[Inlay],
    rows: Option<&RowBreaks>,
    out: &mut String,
) {
    let tab_size = tab_size.max(1);
    // Cells of text written so far (tab stops count from here), and cells
    // of hints.
    let mut column = 0u32;
    let mut hinted = 0u32;
    let mut next_token = 0usize;
    // The token being written: where it ends, and its class.
    let mut open: Option<(u32, &'static str)> = None;
    let mut next_inlay = 0usize;
    let mut next_break = 0usize;
    let mut push_inlays = |before: Option<u32>,
                           column: u32,
                           hinted: &mut u32,
                           next_break: &mut usize,
                           open: Option<&str>,
                           out: &mut String| {
        while let Some(inlay) = inlays
            .get(next_inlay)
            .filter(|inlay| before.is_none_or(|col| inlay.col <= col))
        {
            break_row(rows, column + *hinted, next_break, open, out);
            _ = write!(
                out,
                "<span class=\"ed-inlay\" style=\"width:{}ch\"><span>",
                inlay.cells
            );
            push_text(&inlay.text, out);
            out.push_str("</span></span>");
            *hinted += inlay.cells;
            next_inlay += 1;
        }
    };
    for (count, (index, c)) in text.char_indices().enumerate() {
        let index = index as u32;
        if open.is_some_and(|(end, _)| index >= end) {
            out.push_str("</span>");
            open = None;
        }
        push_inlays(
            Some(count as u32),
            column,
            &mut hinted,
            &mut next_break,
            open.map(|(_, class)| class),
            out,
        );
        // A character without a width of its own joins the cell before
        // it: a row never begins with it.
        let joins = !is_plain(c) && !c.is_control() && c.width() == Some(0);
        if !joins {
            break_row(
                rows,
                column + hinted,
                &mut next_break,
                open.map(|(_, class)| class),
                out,
            );
        }
        while tokens
            .get(next_token)
            .is_some_and(|token| token.end <= index)
        {
            next_token += 1;
        }
        if open.is_none()
            && let Some(token) = tokens.get(next_token).filter(|token| token.start <= index)
        {
            let class = token.kind.css_class();
            out.push_str("<span class=\"");
            out.push_str(class);
            out.push_str("\">");
            open = Some((token.end, class));
            next_token += 1;
        }
        match c {
            '\t' => {
                let width = tab_size - column % tab_size;
                if show_whitespace {
                    out.push_str("<span class=\"ed-ws\">→</span>");
                    for _ in 1..width {
                        out.push(' ');
                    }
                } else {
                    for _ in 0..width {
                        out.push(' ');
                    }
                }
                column += width;
            }
            ' ' if show_whitespace => {
                out.push_str("<span class=\"ed-ws\">·</span>");
                column += 1;
            }
            '&' => {
                out.push_str("&amp;");
                column += 1;
            }
            '<' => {
                out.push_str("&lt;");
                column += 1;
            }
            '>' => {
                out.push_str("&gt;");
                column += 1;
            }
            _ if is_plain(c) && !c.is_control() => {
                out.push(c);
                column += 1;
            }
            _ => {
                let width = c.width().unwrap_or(0) as u32;
                if c.is_control() {
                    // Control characters are shown as a placeholder cell.
                    out.push_str("<span class=\"ed-ws\">␣</span>");
                    column += 1;
                } else if width == 0 {
                    // A combining mark joins the previous cell.
                    out.push(c);
                } else {
                    _ = write!(
                        out,
                        "<span class=\"w\" style=\"width:{width}ch\">{c}</span>"
                    );
                    column += width;
                }
            }
        }
    }
    if open.is_some() {
        out.push_str("</span>");
    }
    // Hints at the end of the line, and any beyond it.
    push_inlays(None, column, &mut hinted, &mut next_break, None, out);
}

/// Rectangles of the non-empty selections on the visible lines.
pub fn selections_html(
    selections: &[Selection],
    first: usize,
    last: usize,
    metrics: &Metrics,
    grid: &dyn Grid,
    out: &mut String,
) {
    for selection in selections.iter().filter(|selection| !selection.is_empty()) {
        range_boxes(
            "ed-sel",
            "",
            selection.range(),
            true,
            first,
            last,
            metrics,
            grid,
            out,
        );
    }
}

/// One box per row of `range`, clipped to the visible lines.
#[allow(clippy::too_many_arguments)]
pub fn range_boxes(
    class: &str,
    attributes: &str,
    range: Range,
    include_line_break: bool,
    first: usize,
    last: usize,
    metrics: &Metrics,
    grid: &dyn Grid,
    out: &mut String,
) {
    let (start, end) = (range.start, range.end);
    let from = (start.line as usize).max(first);
    let to = (end.line as usize).min(last.saturating_sub(1));
    for line in from..=to {
        if line >= last {
            break;
        }
        if grid.hidden(line) {
            continue;
        }
        let start_column = if line == start.line as usize {
            grid.column(line, start.col)
        } else {
            0
        };
        let mut end_column = if line == end.line as usize {
            grid.column(line, end.col)
        } else {
            grid.width(line)
        };
        // A selected line break shows as one more cell.
        if include_line_break && line < end.line as usize {
            end_column += 1;
        }
        if end_column <= start_column {
            continue;
        }
        let row = grid.row(line);
        let mut one = |row: u32, x: u32, cells: u32| {
            _ = write!(
                out,
                "<div class=\"{class}\" {attributes} style=\"top:{:.1}px;left:{:.2}px;width:{:.2}px;height:{:.1}px\"></div>",
                metrics.y(row),
                metrics.x(x),
                metrics.x(cells),
                metrics.line,
            );
        };
        match grid.wrap(line) {
            None => one(row, start_column, end_column - start_column),
            // The part of the range on each of the line's rows.
            Some(wrap) => {
                for index in wrap.row_of(start_column)..=wrap.row_of(end_column - 1) {
                    let from = start_column.max(wrap.start(index));
                    let to = end_column.min(wrap.end(index));
                    if to > from {
                        one(
                            row + index as u32,
                            from - wrap.start(index) + wrap.indent_of(index),
                            to - from,
                        );
                    }
                }
            }
        }
    }
}

/// The carets.
pub fn cursors_html(
    selections: &[Selection],
    first: usize,
    last: usize,
    metrics: &Metrics,
    blink: bool,
    grid: &dyn Grid,
    out: &mut String,
) {
    for selection in selections {
        let Pos { line, col } = selection.head;
        let line = line as usize;
        if line < first || line >= last || grid.hidden(line) {
            continue;
        }
        let (row, x) = place(grid, line, col);
        _ = write!(
            out,
            "<div class=\"ed-cursor\"{} style=\"top:{:.1}px;left:{:.2}px;height:{:.1}px\"></div>",
            if blink { " data-blink" } else { "" },
            metrics.y(row),
            metrics.x(x) - 1.0,
            metrics.line,
        );
    }
}

/// The row and the cell from the left edge of the text at which a caret
/// before the character at `col` of `line` stands.
pub fn place(grid: &dyn Grid, line: usize, col: u32) -> (u32, u32) {
    let cell = grid.column(line, col);
    let row = grid.row(line);
    match grid.wrap(line) {
        Some(wrap) => {
            let (index, x) = wrap.place(cell);
            (row + index as u32, x)
        }
        None => (row, cell),
    }
}

/// Where `sought` stands in `line`, as columns: only where nothing of a
/// name continues on either side when `whole` words are asked for.
pub fn occurrences(line: &str, sought: &str, whole: bool) -> Vec<(u32, u32)> {
    let is_name = |c: char| c.is_alphanumeric() || c == '_';
    let length = sought.chars().count() as u32;
    if length == 0 {
        return Vec::new();
    }
    // Columns are counted along with the search, once over the line.
    let (mut col, mut counted) = (0u32, 0usize);
    line.match_indices(sought)
        .filter_map(|(at, found)| {
            col += line[counted..at].chars().count() as u32;
            counted = at;
            let apart = !whole
                || (!line[..at].ends_with(is_name)
                    && !line[at + found.len()..].starts_with(is_name));
            apart.then_some((col, col + length))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn occurrences_are_found_by_column() {
        assert_eq!(
            occurrences("é = up(up_to, up)", "up", true),
            [(4, 6), (14, 16)]
        );
        assert_eq!(
            occurrences("é = up(up_to, up)", "up", false),
            [(4, 6), (7, 9), (14, 16)]
        );
        assert!(occurrences("anything", "", false).is_empty());
    }
    use quark_syntax::{Language, highlight};

    fn html(text: &str, show_whitespace: bool) -> String {
        let tokens = highlight(Language::Rust, text).remove(0);
        let mut out = String::new();
        line_html(text, &tokens, 4, show_whitespace, &[], None, &mut out);
        out
    }

    /// Lines of plain text on the grid, without hints; wrapped at a width
    /// when one is given, with the lines from `folded.0` to `folded.1`
    /// hidden.
    struct Lines<'a> {
        text: &'a [&'a str],
        width: Option<u32>,
        folded: Option<(usize, usize)>,
    }

    fn plain<'a>(text: &'a [&'a str]) -> Lines<'a> {
        Lines {
            text,
            width: None,
            folded: None,
        }
    }

    impl Lines<'_> {
        fn broken(&self, line: usize) -> LineWrap {
            let units = quark_editor::clusters(self.text[line], 4).map(|c| (c.cells, c.space));
            LineWrap {
                breaks: self
                    .width
                    .map(|width| quark_editor::wrap_rows(units, width, 0))
                    .unwrap_or_default(),
                indent: 0,
            }
        }
    }

    impl Grid for Lines<'_> {
        fn column(&self, line: usize, col: u32) -> u32 {
            quark_editor::visual_col(self.text[line], col, 4)
        }
        fn width(&self, line: usize) -> u32 {
            quark_editor::visual_width(self.text[line], 4)
        }
        fn row(&self, line: usize) -> u32 {
            (0..line)
                .filter(|above| !self.hidden(*above))
                .map(|above| self.broken(above).rows() as u32)
                .sum()
        }
        fn hidden(&self, line: usize) -> bool {
            self.folded
                .is_some_and(|(from, to)| (from..=to).contains(&line))
        }
        fn wrap(&self, line: usize) -> Option<LineWrap> {
            Some(self.broken(line)).filter(|wrap| !wrap.breaks.is_empty())
        }
    }

    #[test]
    fn hints_are_drawn_between_the_characters() {
        let text = "let n = f(1);";
        let tokens = highlight(Language::Rust, text).remove(0);
        let inlay = |col: u32, text: &str| Inlay {
            col,
            text: text.to_owned(),
            cells: cells_of(text),
        };
        let mut out = String::new();
        line_html(
            text,
            &tokens,
            4,
            false,
            &[inlay(5, ": u<8>"), inlay(10, "x: "), inlay(13, " // end")],
            None,
            &mut out,
        );
        assert!(
            out.contains(
                "n<span class=\"ed-inlay\" style=\"width:6ch\"><span>: u&lt;8&gt;</span></span> "
            ),
            "{out}"
        );
        assert!(
            out.contains("<span>x: </span></span><span class=\"tok-number\">1"),
            "{out}"
        );
        assert!(out.ends_with("<span> // end</span></span>"), "{out}");
        assert_eq!(cells_of(": u<8>"), 6);
        assert_eq!(cells_of("日本"), 4);
    }

    #[test]
    fn tokens_become_spans_and_text_is_escaped() {
        let out = html("if a < b { }", false);
        assert!(
            out.starts_with("<span class=\"tok-control-keyword\">if</span> a "),
            "{out}"
        );
        assert!(out.contains("&lt;"));
        assert_eq!(out.matches("<span").count(), out.matches("</span>").count());
    }

    #[test]
    fn tabs_advance_to_tab_stops() {
        let out = html("\ta\tb", false);
        assert_eq!(out, "    a   b");
        assert!(
            html("\tx y", true)
                .starts_with("<span class=\"ed-ws\">→</span>   x<span class=\"ed-ws\">·</span>y")
        );
    }

    #[test]
    fn wide_and_combining_characters_keep_the_grid() {
        let out = html("日e\u{301}", false);
        assert!(
            out.contains("<span class=\"w\" style=\"width:2ch\">日</span>"),
            "{out}"
        );
        assert!(out.ends_with("e\u{301}"), "{out}");
    }

    #[test]
    fn selection_boxes_follow_lines() {
        let lines = ["let a = 1;", "", "end"];
        let metrics = Metrics {
            line: 20.0,
            cell: 8.0,
            gutter: 40.0,
            pad: 8.0,
        };
        let mut out = String::new();
        let selection = Selection::new(Pos::new(0, 4), Pos::new(2, 2));
        selections_html(&[selection], 0, 3, &metrics, &plain(&lines), &mut out);
        assert_eq!(out.matches("ed-sel").count(), 3);
        // First line: from column 4 to the end plus the line break.
        assert!(out.contains("left:32.00px;width:56.00px"), "{out}");
        // The empty line shows its line break.
        assert!(out.contains("top:20.0px;left:0.00px;width:8.00px"), "{out}");
        // Last line: up to the head.
        assert!(
            out.contains("top:40.0px;left:0.00px;width:16.00px"),
            "{out}"
        );
    }
    const METRICS: Metrics = Metrics {
        line: 20.0,
        cell: 8.0,
        gutter: 40.0,
        pad: 8.0,
    };

    #[test]
    fn a_wrapped_line_is_written_row_by_row() {
        let text = "let total = first + second;";
        let tokens = highlight(Language::Rust, text).remove(0);
        let wrap = LineWrap {
            breaks: quark_editor::wrap_rows(
                quark_editor::clusters(text, 4).map(|c| (c.cells, c.space)),
                12,
                0,
            ),
            indent: 2,
        };
        assert_eq!(wrap.breaks, [12, 20]);
        let rows = RowBreaks {
            wrap: &wrap,
            top: 100.0,
            height: 20.0,
        };
        let mut out = String::from("<div>");
        line_html(text, &tokens, 4, false, &[], Some(&rows), &mut out);
        out.push_str("</div>");
        // Three rows, each its own element, the later ones indented.
        assert_eq!(out.matches("<div").count(), 3, "{out}");
        assert_eq!(out.matches("</div>").count(), 3, "{out}");
        assert!(
            out.contains(
                "</div><div class=\"ed-line\" style=\"top:120.0px;padding-left:2ch\">first"
            ),
            "{out}"
        );
        assert!(
            out.contains("top:140.0px;padding-left:2ch\">second<span class=\"tok-punctuation\">;</span></div>"),
            "{out}"
        );
        // Every element is closed in the row it was opened in.
        for row in out.split("</div>") {
            assert_eq!(
                row.matches("<span").count(),
                row.matches("</span>").count(),
                "{row}"
            );
        }
    }

    #[test]
    fn a_token_that_is_cut_by_a_row_carries_on_in_the_next() {
        let text = "\"a string that is long\"";
        let tokens = highlight(Language::Rust, text).remove(0);
        let wrap = LineWrap {
            breaks: vec![10],
            indent: 0,
        };
        let rows = RowBreaks {
            wrap: &wrap,
            top: 0.0,
            height: 20.0,
        };
        let mut out = String::new();
        line_html(text, &tokens, 4, false, &[], Some(&rows), &mut out);
        assert!(
            out.contains("</span></div><div class=\"ed-line\" style=\"top:20.0px;padding-left:0ch\"><span class=\"tok-string\">"),
            "{out}"
        );
        // A combining mark stays with its letter when a row begins after it.
        let wrap = LineWrap {
            breaks: vec![1],
            indent: 0,
        };
        let rows = RowBreaks {
            wrap: &wrap,
            top: 0.0,
            height: 20.0,
        };
        let mut out = String::new();
        line_html("e\u{301}x", &[], 4, false, &[], Some(&rows), &mut out);
        assert!(out.starts_with("e\u{301}</div>"), "{out}");
    }

    #[test]
    fn boxes_and_carets_follow_wrapped_and_folded_lines() {
        let lines = ["aaaa bbbb cccc", "hidden", "dd"];
        let grid = Lines {
            text: &lines,
            width: Some(5),
            folded: Some((1, 1)),
        };
        // The first line takes three rows; the folded one none.
        assert_eq!(grid.row(2), 3);
        let mut out = String::new();
        let selection = Selection::new(Pos::new(0, 2), Pos::new(2, 1));
        selections_html(&[selection], 0, 3, &METRICS, &grid, &mut out);
        // Row 0 from cell 2, rows 1 and 2 whole (the last with the line
        // break), nothing for the hidden line, one cell of the last line.
        assert_eq!(out.matches("ed-sel").count(), 4, "{out}");
        assert!(
            out.contains("top:0.0px;left:16.00px;width:24.00px"),
            "{out}"
        );
        assert!(
            out.contains("top:20.0px;left:0.00px;width:40.00px"),
            "{out}"
        );
        assert!(
            out.contains("top:40.0px;left:0.00px;width:40.00px"),
            "{out}"
        );
        assert!(out.contains("top:60.0px;left:0.00px;width:8.00px"), "{out}");
        // A caret in the middle of the third row of the first line.
        let mut out = String::new();
        let caret = Selection::caret(Pos::new(0, 12));
        cursors_html(&[caret], 0, 3, &METRICS, false, &grid, &mut out);
        assert!(out.contains("top:40.0px;left:15.00px"), "{out}");
        // A caret on a hidden line is not drawn.
        let mut out = String::new();
        cursors_html(
            &[Selection::caret(Pos::new(1, 0))],
            0,
            3,
            &METRICS,
            false,
            &grid,
            &mut out,
        );
        assert!(out.is_empty());
    }
}
