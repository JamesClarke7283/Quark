// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! What is selected in a terminal, and what the wheel does there.
//!
//! A terminal shows a window onto a buffer: the lines that scrolled away
//! and, below them, the screen. A selection is made of places in that
//! buffer, not of places on screen, so that it stays where it is when the
//! view scrolls, grows while it scrolls, and can be longer than the view.
//! The browser's own selection knows none of that: the view is drawn anew
//! with every change, and what is not in view is not in the page.

use vt100::{MouseProtocolEncoding, MouseProtocolMode, Screen};

/// A place in a terminal's buffer: the line, counted from the oldest one
/// that is kept, and the column before which it lies.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Place {
    pub line: usize,
    pub col: u16,
}

/// What a selection grows by as the pointer moves.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Grain {
    Cells,
    /// By words: begun with a double click.
    Words,
    /// By lines: begun with a triple click.
    Lines,
}

/// A selection: from where it was begun to where the pointer went.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Selection {
    /// What was selected when it began: a place, a word or a line.
    origin: (Place, Place),
    /// What the pointer has reached since, of the same grain.
    reach: (Place, Place),
    grain: Grain,
}

fn dimensions(screen: &Screen) -> (usize, u16) {
    let (rows, cols) = screen.size();
    (usize::from(rows.get()), cols.get())
}

/// The line of the buffer that is at the top of the view.
pub fn top_line(screen: &Screen) -> usize {
    screen.scrollback_len().saturating_sub(screen.scrollback())
}

/// How many lines the buffer has: what scrolled away, and the screen.
pub fn total_lines(screen: &Screen) -> usize {
    screen.scrollback_len() + dimensions(screen).0
}

/// What separates words in a terminal: blanks and the punctuation that
/// stands around paths and names rather than in them.
fn separates(text: &str) -> bool {
    text.is_empty()
        || text.chars().all(|c| {
            c.is_whitespace()
                || matches!(
                    c,
                    '(' | ')'
                        | '['
                        | ']'
                        | '{'
                        | '}'
                        | '<'
                        | '>'
                        | '"'
                        | '\''
                        | '`'
                        | '|'
                        | ','
                        | ';'
                        | '='
                        | '&'
                        | '!'
                        | '*'
                        | '?'
                        | '$'
                        | '\u{2502}'
                )
        })
}

/// The word around `place`, which has to be in view: the run of cells that
/// are, like the one there, part of a word or not.
fn word_at(screen: &Screen, place: Place) -> (Place, Place) {
    let (_, cols) = dimensions(screen);
    let Some(row) = place
        .line
        .checked_sub(top_line(screen))
        .and_then(|row| u16::try_from(row).ok())
    else {
        return (place, place);
    };
    let col = place.col.min(cols.saturating_sub(1));
    let text_at = |col: u16| {
        screen
            .cell(row, col)
            .map(|cell| cell.contents().to_owned())
            .unwrap_or_default()
    };
    // The second half of a wide character belongs to the first.
    let wide_tail = |col: u16| {
        screen
            .cell(row, col)
            .is_some_and(vt100::Cell::is_wide_continuation)
    };
    let kind = |col: u16| {
        let col = if wide_tail(col) {
            col.saturating_sub(1)
        } else {
            col
        };
        separates(&text_at(col))
    };
    let here = kind(col);
    let mut start = col;
    while start > 0 && kind(start - 1) == here {
        start -= 1;
    }
    let mut end = col + 1;
    while end < cols && kind(end) == here {
        end += 1;
    }
    (
        Place {
            line: place.line,
            col: start,
        },
        Place {
            line: place.line,
            col: end,
        },
    )
}

fn line_of(screen: &Screen, place: Place) -> (Place, Place) {
    let (_, cols) = dimensions(screen);
    (
        Place {
            line: place.line,
            col: 0,
        },
        Place {
            line: place.line,
            col: cols,
        },
    )
}

impl Selection {
    /// Begin a selection at `place`, by what `grain` says. For words, the
    /// place has to be in view.
    pub fn begin(screen: &Screen, place: Place, grain: Grain) -> Self {
        let origin = match grain {
            Grain::Cells => (place, place),
            Grain::Words => word_at(screen, place),
            Grain::Lines => line_of(screen, place),
        };
        Self {
            origin,
            reach: origin,
            grain,
        }
    }

    /// Everything the buffer holds.
    pub fn all(screen: &Screen) -> Self {
        let (_, cols) = dimensions(screen);
        let whole = (
            Place { line: 0, col: 0 },
            Place {
                line: total_lines(screen).saturating_sub(1),
                col: cols,
            },
        );
        Self {
            origin: whole,
            reach: whole,
            grain: Grain::Lines,
        }
    }

    /// The pointer went to `place` (in view, for words): the selection
    /// reaches from where it began to there.
    pub fn reach(&mut self, screen: &Screen, place: Place) {
        self.reach = match self.grain {
            Grain::Cells => (place, place),
            Grain::Words => word_at(screen, place),
            Grain::Lines => line_of(screen, place),
        };
    }

    /// From where to where it goes, in the order of the buffer; `None`
    /// when nothing is selected.
    pub fn range(&self) -> Option<(Place, Place)> {
        let start = self.origin.0.min(self.reach.0);
        let end = self.origin.1.max(self.reach.1);
        (start < end).then_some((start, end))
    }

    /// Where it began: with Shift held, a click goes on from there.
    pub fn grain(&self) -> Grain {
        self.grain
    }
}

/// The columns of `line` that a selection from `start` to `end` covers:
/// from the first, up to but not including the second.
pub fn selected_columns(range: (Place, Place), line: usize, cols: u16) -> Option<(u16, u16)> {
    let (start, end) = range;
    if line < start.line || line > end.line {
        return None;
    }
    let from = if line == start.line { start.col } else { 0 };
    let to = if line == end.line { end.col } else { cols };
    let (from, to) = (from.min(cols), to.min(cols));
    (from < to).then_some((from, to))
}

/// The text between two places of the buffer, as it would be typed: a line
/// that ran on into the next is one line, and the blanks at the end of a
/// line are left out. The view is where it was when this returns.
pub fn text_between(screen: &mut Screen, start: Place, end: Place) -> String {
    let (start, end) = if start <= end {
        (start, end)
    } else {
        (end, start)
    };
    let (rows, cols) = dimensions(screen);
    let saved = screen.scrollback();
    let len = screen.scrollback_len();
    let last_line = end.line.min((len + rows).saturating_sub(1));
    let mut out = String::new();
    let mut line = start.line;
    while line <= last_line {
        // The line at the top of the view, or as near as the buffer lets
        // it come: the screen itself does not scroll further up.
        screen.set_scrollback(len.saturating_sub(line));
        let top = len - screen.scrollback();
        let Some(first) = line.checked_sub(top) else {
            break;
        };
        let last = (last_line - top).min(rows - 1);
        for row in first..=last {
            let this = top + row;
            let from = if this == start.line {
                start.col.min(cols)
            } else {
                0
            };
            let to = if this == end.line {
                end.col.min(cols)
            } else {
                cols
            };
            let begins = out.len();
            if to > from
                && let Some(text) = screen.rows(from, to - from).nth(row)
            {
                out.push_str(&text);
            }
            let runs_on = u16::try_from(row).is_ok_and(|row| screen.row_wrapped(row));
            if !runs_on {
                // Programs pad their lines with blanks; nobody wants those.
                let kept = out[begins..].trim_end_matches(' ').len();
                out.truncate(begins + kept);
                if this < last_line {
                    out.push('\n');
                }
            }
        }
        line = top + last + 1;
    }
    screen.set_scrollback(saved);
    out
}

/// Turns the movement of a wheel into whole lines. What is less than a
/// line is kept for the next movement, so that a touchpad, which reports
/// many small ones, scrolls as evenly as a wheel with notches.
#[derive(Debug, Default, Clone, Copy)]
pub struct Wheel {
    rest: f64,
}

/// How far the wheel has to turn for one line, in the pixels it reports:
/// a notch of a mouse wheel is about three lines.
const PIXELS_PER_LINE: f64 = 40.0;

impl Wheel {
    /// The lines to scroll for a wheel event: down when positive. `mode` is
    /// the event's `deltaMode` (pixels, lines or pages), `page` the lines
    /// of the view.
    pub fn lines(&mut self, delta: f64, mode: u32, page: usize) -> isize {
        let pixels = match mode {
            1 => delta * PIXELS_PER_LINE,
            2 => delta * PIXELS_PER_LINE * page.max(1) as f64,
            _ => delta,
        };
        // A change of direction starts afresh.
        if self.rest != 0.0 && self.rest.signum() != pixels.signum() {
            self.rest = 0.0;
        }
        self.rest += pixels;
        let lines = (self.rest / PIXELS_PER_LINE).trunc();
        self.rest -= lines * PIXELS_PER_LINE;
        lines as isize
    }
}

/// What a turn of the wheel sends to a program that asked to be told about
/// the mouse (`less`, an editor, a multiplexer), for the cell under the
/// pointer. `None` when the program did not ask.
pub fn wheel_report(
    mode: MouseProtocolMode,
    encoding: MouseProtocolEncoding,
    up: bool,
    col: u16,
    row: u16,
) -> Option<String> {
    if mode == MouseProtocolMode::None {
        return None;
    }
    // Wheel up and wheel down are buttons 64 and 65; positions count from one.
    let button: u32 = if up { 64 } else { 65 };
    let (x, y) = (u32::from(col) + 1, u32::from(row) + 1);
    Some(match encoding {
        MouseProtocolEncoding::Sgr => format!("\x1b[<{button};{x};{y}M"),
        _ => {
            // The original encoding: one byte each, offset by 32, which
            // stops at column 223.
            let byte = |value: u32| char::from_u32((value + 32).min(255)).unwrap_or(' ');
            format!("\x1b[M{}{}{}", byte(button), byte(x), byte(y))
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::num::NonZeroU16;

    fn terminal(rows: u16, cols: u16, text: &str) -> vt100::Parser {
        let mut parser = vt100::Parser::new(
            NonZeroU16::new(rows).unwrap(),
            NonZeroU16::new(cols).unwrap(),
            100,
        );
        parser.process(text.as_bytes());
        parser
    }

    fn at(line: usize, col: u16) -> Place {
        Place { line, col }
    }

    #[test]
    fn text_is_taken_from_the_buffer_not_from_the_view() {
        // Ten lines through a view of four: six have scrolled away.
        let lines: Vec<String> = (0..10).map(|n| format!("line {n}")).collect();
        let mut parser = terminal(4, 20, &lines.join("\r\n"));
        let screen = parser.screen_mut();
        assert_eq!((screen.scrollback_len(), total_lines(screen)), (6, 10));
        assert_eq!(top_line(screen), 6);
        // From the middle of a line that is out of view to the middle of
        // one on screen.
        let text = text_between(screen, at(1, 5), at(8, 4));
        assert_eq!(
            text,
            "1\nline 2\nline 3\nline 4\nline 5\nline 6\nline 7\nline"
        );
        assert_eq!(screen.scrollback(), 0, "the view is where it was");
        // The order of the two places does not matter, and what lies past
        // the end of the buffer is not there.
        assert_eq!(text_between(screen, at(9, 6), at(9, 0)), "line 9");
        assert_eq!(text_between(screen, at(8, 0), at(40, 20)), "line 8\nline 9");
        // Scrolled up, it is the same text, and the view stays scrolled up.
        screen.set_scrollback(5);
        assert_eq!(top_line(screen), 1);
        assert_eq!(text_between(screen, at(0, 0), at(1, 20)), "line 0\nline 1");
        assert_eq!(screen.scrollback(), 5);
    }

    #[test]
    fn a_line_that_ran_on_is_one_line_and_padding_is_left_out() {
        // Five lines through a view of four: the first has scrolled away.
        let mut parser = terminal(4, 10, "abcdefghijKLMNO\r\nxy   \r\n\r\nend");
        let screen = parser.screen_mut();
        assert_eq!(total_lines(screen), 5);
        // The first line wrapped at the tenth column; the blanks after "xy"
        // are no part of what is copied.
        assert_eq!(
            text_between(screen, at(0, 0), at(4, 10)),
            "abcdefghijKLMNO\nxy\n\nend"
        );
        // Blanks inside the selection's last line are kept up to its end.
        assert_eq!(text_between(screen, at(2, 0), at(2, 4)), "xy");
        // A selection that starts in the blank part of a line starts with
        // the blanks before what follows.
        let mut parser = terminal(2, 12, "a    b");
        assert_eq!(
            text_between(parser.screen_mut(), at(0, 2), at(0, 12)),
            "   b"
        );
    }

    #[test]
    fn a_selection_knows_which_columns_of_a_line_it_covers() {
        let range = (at(2, 5), at(4, 3));
        assert_eq!(selected_columns(range, 1, 80), None);
        assert_eq!(selected_columns(range, 2, 80), Some((5, 80)));
        assert_eq!(selected_columns(range, 3, 80), Some((0, 80)));
        assert_eq!(selected_columns(range, 4, 80), Some((0, 3)));
        assert_eq!(selected_columns(range, 5, 80), None);
        // On one line, and nothing where it would be empty.
        assert_eq!(selected_columns((at(2, 5), at(2, 9)), 2, 80), Some((5, 9)));
        assert_eq!(selected_columns((at(2, 5), at(3, 0)), 3, 80), None);
    }

    #[test]
    fn a_selection_grows_from_where_it_began_in_either_direction() {
        let parser = terminal(4, 40, "cargo test --lib src/main.rs:12 (ok)");
        let screen = parser.screen();
        let mut selection = Selection::begin(screen, at(0, 6), Grain::Cells);
        assert_eq!(selection.range(), None, "a click selects nothing");
        selection.reach(screen, at(0, 10));
        assert_eq!(selection.range(), Some((at(0, 6), at(0, 10))));
        selection.reach(screen, at(0, 2));
        assert_eq!(selection.range(), Some((at(0, 2), at(0, 6))));
        selection.reach(screen, at(2, 1));
        assert_eq!(selection.range(), Some((at(0, 6), at(2, 1))));
    }

    #[test]
    fn a_double_click_takes_the_word_and_a_path_is_one_word() {
        let mut parser = terminal(4, 40, "cargo test --lib src/main.rs:12 (ok)");
        let text = |parser: &mut vt100::Parser, selection: Selection| {
            let (start, end) = selection.range().unwrap();
            text_between(parser.screen_mut(), start, end)
        };
        let word = Selection::begin(parser.screen(), at(0, 20), Grain::Words);
        assert_eq!(text(&mut parser, word), "src/main.rs:12");
        let flag = Selection::begin(parser.screen(), at(0, 12), Grain::Words);
        assert_eq!(text(&mut parser, flag), "--lib");
        // Brackets are not part of what they stand around.
        let bracketed = Selection::begin(parser.screen(), at(0, 34), Grain::Words);
        assert_eq!(text(&mut parser, bracketed), "ok");
        // Dragging on takes whole words, in either direction.
        let mut dragged = Selection::begin(parser.screen(), at(0, 7), Grain::Words);
        dragged.reach(parser.screen(), at(0, 19));
        assert_eq!(text(&mut parser, dragged), "test --lib src/main.rs:12");
        dragged.reach(parser.screen(), at(0, 1));
        assert_eq!(text(&mut parser, dragged), "cargo test");
        // A triple click takes the line, and everything takes everything.
        let line = Selection::begin(parser.screen(), at(0, 3), Grain::Lines);
        assert_eq!(line.range(), Some((at(0, 0), at(0, 40))));
        assert_eq!(
            text(&mut parser, line),
            "cargo test --lib src/main.rs:12 (ok)"
        );
        let all = Selection::all(parser.screen());
        assert_eq!(all.range(), Some((at(0, 0), at(3, 40))));
    }

    #[test]
    fn a_wide_character_is_one_piece_of_a_word() {
        let mut parser = terminal(2, 20, "ab \u{4f60}\u{597d}x cd");
        let word = Selection::begin(parser.screen(), at(0, 6), Grain::Words);
        let (start, end) = word.range().unwrap();
        assert_eq!((start.col, end.col), (3, 8));
        assert_eq!(
            text_between(parser.screen_mut(), start, end),
            "\u{4f60}\u{597d}x"
        );
    }

    #[test]
    fn small_movements_of_the_wheel_add_up_to_lines() {
        let mut wheel = Wheel::default();
        // A notch of a mouse wheel: three lines at once.
        assert_eq!(wheel.lines(120.0, 0, 24), 3);
        // A touchpad: many small movements, a line now and then.
        let scrolled: isize = (0..10).map(|_| wheel.lines(10.0, 0, 24)).sum();
        assert_eq!(scrolled, 2);
        assert_eq!(wheel.lines(20.0, 0, 24), 1, "what was left over counts");
        // Turning back does not have to make up for what was left over.
        assert_eq!(wheel.lines(30.0, 0, 24), 0);
        assert_eq!(wheel.lines(-45.0, 0, 24), -1);
        // Wheels that report lines or pages.
        let mut wheel = Wheel::default();
        assert_eq!(wheel.lines(3.0, 1, 24), 3);
        assert_eq!(wheel.lines(-1.0, 2, 24), -24);
    }

    #[test]
    fn a_program_that_asked_is_told_about_the_wheel() {
        use MouseProtocolEncoding::{Default as Plain, Sgr};
        assert_eq!(wheel_report(MouseProtocolMode::None, Sgr, true, 0, 0), None);
        assert_eq!(
            wheel_report(MouseProtocolMode::PressRelease, Sgr, true, 4, 9).as_deref(),
            Some("\x1b[<64;5;10M")
        );
        assert_eq!(
            wheel_report(MouseProtocolMode::AnyMotion, Sgr, false, 0, 0).as_deref(),
            Some("\x1b[<65;1;1M")
        );
        assert_eq!(
            wheel_report(MouseProtocolMode::Press, Plain, true, 0, 0).as_deref(),
            Some("\x1b[M`!!")
        );
    }
}
