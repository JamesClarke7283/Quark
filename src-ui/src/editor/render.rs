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

use super::inlay::Inlay;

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
    pub fn y(&self, line: usize) -> f64 {
        line as f64 * self.line
    }
}

/// Where the characters of the document are on the cell grid, with
/// whatever is drawn between them (inlay hints) taken into account.
pub trait Grid {
    /// The cell at which a caret before the character at `col` of `line`
    /// stands.
    fn column(&self, line: usize, col: u32) -> u32;
    /// The cells `line` takes.
    fn width(&self, line: usize) -> u32;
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
/// hints (sorted by column) between the characters they stand before.
pub fn line_html(
    text: &str,
    tokens: &[Token],
    tab_size: u32,
    show_whitespace: bool,
    inlays: &[Inlay],
    out: &mut String,
) {
    let tab_size = tab_size.max(1);
    let mut column = 0u32;
    let mut next_token = 0usize;
    let mut open: Option<u32> = None;
    let mut next_inlay = 0usize;
    let mut push_inlays = |before: Option<u32>, out: &mut String| {
        while let Some(inlay) = inlays
            .get(next_inlay)
            .filter(|inlay| before.is_none_or(|col| inlay.col <= col))
        {
            _ = write!(
                out,
                "<span class=\"ed-inlay\" style=\"width:{}ch\"><span>",
                inlay.cells
            );
            push_text(&inlay.text, out);
            out.push_str("</span></span>");
            next_inlay += 1;
        }
    };
    for (count, (index, c)) in text.char_indices().enumerate() {
        let index = index as u32;
        if open.is_some_and(|end| index >= end) {
            out.push_str("</span>");
            open = None;
        }
        push_inlays(Some(count as u32), out);
        while tokens
            .get(next_token)
            .is_some_and(|token| token.end <= index)
        {
            next_token += 1;
        }
        if open.is_none()
            && let Some(token) = tokens.get(next_token).filter(|token| token.start <= index)
        {
            out.push_str("<span class=\"");
            out.push_str(token.kind.css_class());
            out.push_str("\">");
            open = Some(token.end);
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
    push_inlays(None, out);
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

/// One box per line of `range`, clipped to the visible lines.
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
        _ = write!(
            out,
            "<div class=\"{class}\" {attributes} style=\"top:{:.1}px;left:{:.2}px;width:{:.2}px;height:{:.1}px\"></div>",
            metrics.y(line),
            metrics.x(start_column),
            metrics.x(end_column - start_column),
            metrics.line,
        );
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
        if line < first || line >= last {
            continue;
        }
        let column = grid.column(line, col);
        _ = write!(
            out,
            "<div class=\"ed-cursor\"{} style=\"top:{:.1}px;left:{:.2}px;height:{:.1}px\"></div>",
            if blink { " data-blink" } else { "" },
            metrics.y(line),
            metrics.x(column) - 1.0,
            metrics.line,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use quark_syntax::{Language, highlight};

    fn html(text: &str, show_whitespace: bool) -> String {
        let tokens = highlight(Language::Rust, text).remove(0);
        let mut out = String::new();
        line_html(text, &tokens, 4, show_whitespace, &[], &mut out);
        out
    }

    /// Lines of plain text on the grid, without hints.
    struct Lines<'a>(&'a [&'a str]);

    impl Grid for Lines<'_> {
        fn column(&self, line: usize, col: u32) -> u32 {
            quark_editor::visual_col(self.0[line], col, 4)
        }
        fn width(&self, line: usize) -> u32 {
            quark_editor::visual_width(self.0[line], 4)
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
        selections_html(&[selection], 0, 3, &metrics, &Lines(&lines), &mut out);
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
}
