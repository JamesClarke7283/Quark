// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! Inlay hints: what the language tools write between the characters of a
//! line — the type of a binding, the name of a parameter.
//!
//! They are drawn on the cell grid like the text itself, which they push
//! aside. Everything that turns a column into a place on screen therefore
//! asks here how many cells the hints before it take.

use std::collections::BTreeMap;

use quark_protocol::{Pos, Range, lang::InlayHint};

use super::render;

/// The longest hint shown in full, in characters.
const MAX_CHARS: usize = 48;

/// One hint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Inlay {
    /// The hint stands before the character at this column.
    pub col: u32,
    pub text: String,
    /// The cells its text takes.
    pub cells: u32,
}

/// The hints of a document, by line.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Inlays {
    lines: BTreeMap<u32, Vec<Inlay>>,
}

/// A hint's label as it is drawn: on one line and of a sensible length.
/// (The space the tools ask for around a hint is given by its box, which
/// is a cell wider than its text.)
fn label(hint: &InlayHint) -> String {
    let clean: String = hint
        .label
        .trim()
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    if clean.chars().count() > MAX_CHARS {
        let mut text: String = clean.chars().take(MAX_CHARS - 1).collect();
        text.push('\u{2026}');
        text
    } else {
        clean
    }
}

impl Inlays {
    pub fn is_empty(&self) -> bool {
        self.lines.is_empty()
    }

    pub fn clear(&mut self) {
        self.lines.clear();
    }

    /// The hints on `line`, from left to right.
    pub fn of(&self, line: u32) -> &[Inlay] {
        self.lines.get(&line).map_or(&[], Vec::as_slice)
    }

    /// The cells hints take before a caret at `col` of `line`. A caret at
    /// a hint's own column stands in front of the hint.
    pub fn before(&self, line: u32, col: u32) -> u32 {
        self.of(line)
            .iter()
            .take_while(|inlay| inlay.col < col)
            .map(|inlay| inlay.cells)
            .sum()
    }

    /// The cells all hints of `line` take together.
    pub fn width(&self, line: u32) -> u32 {
        self.of(line).iter().map(|inlay| inlay.cells).sum()
    }

    /// Take `hints` as the truth about lines `first..last`. Returns
    /// whether anything changed.
    pub fn replace(&mut self, first: u32, last: u32, hints: &[InlayHint]) -> bool {
        let mut fresh: BTreeMap<u32, Vec<Inlay>> = BTreeMap::new();
        for hint in hints {
            if hint.pos.line < first || hint.pos.line >= last {
                continue;
            }
            let text = label(hint);
            if text.trim().is_empty() {
                continue;
            }
            fresh.entry(hint.pos.line).or_default().push(Inlay {
                col: hint.pos.col,
                // The hint is drawn smaller than the code, in a box one
                // cell wider than its text would be at full size: room
                // enough for it and for some air on both sides.
                cells: render::cells_of(&text) + 1,
                text,
            });
        }
        for list in fresh.values_mut() {
            list.sort_by_key(|inlay| inlay.col);
        }
        let unchanged = self.lines.range(first..last).eq(fresh.iter());
        if unchanged {
            return false;
        }
        self.lines.retain(|line, _| *line < first || *line >= last);
        self.lines.extend(fresh);
        true
    }

    /// Follow an edit: `replaced` became `text`. Hints move with the text
    /// around them; those inside what was replaced go with it.
    pub fn shift(&mut self, replaced: Range, text: &str) {
        if self.lines.range(replaced.start.line..).next().is_none() {
            return;
        }
        let moved: Vec<(u32, Inlay)> = self
            .lines
            .split_off(&replaced.start.line)
            .into_iter()
            .flat_map(|(line, list)| list.into_iter().map(move |inlay| (line, inlay)))
            .filter_map(|(line, inlay)| {
                let at = Pos::new(line, inlay.col);
                if replaced.start < at && at < replaced.end {
                    return None;
                }
                let now = Range::point(at).after_edit(replaced, text)?.start;
                Some((
                    now.line,
                    Inlay {
                        col: now.col,
                        ..inlay
                    },
                ))
            })
            .collect();
        for (line, inlay) in moved {
            self.lines.entry(line).or_default().push(inlay);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use quark_protocol::lang::InlayKind;

    fn hint(line: u32, col: u32, label: &str) -> InlayHint {
        InlayHint {
            pos: Pos::new(line, col),
            label: label.to_owned(),
            kind: InlayKind::Type,
            pad_left: false,
            pad_right: false,
        }
    }

    #[test]
    fn hints_push_what_follows_them() {
        let mut inlays = Inlays::default();
        assert!(inlays.replace(
            0,
            10,
            &[hint(2, 9, ": u32"), hint(2, 4, "n:"), hint(5, 0, "x")]
        ));
        // Sorted by column, whatever order they came in.
        assert_eq!(inlays.of(2)[0].text, "n:");
        // A caret at the hint's column stands before it.
        assert_eq!(inlays.before(2, 4), 0);
        assert_eq!(inlays.before(2, 5), 3);
        assert_eq!(inlays.before(2, 9), 3);
        assert_eq!(inlays.before(2, 10), 9);
        assert_eq!(inlays.width(2), 9);
        assert_eq!(inlays.before(3, 80), 0);
        // The same answer again changes nothing.
        assert!(!inlays.replace(
            0,
            10,
            &[hint(2, 4, "n:"), hint(2, 9, ": u32"), hint(5, 0, "x")]
        ));
        // A new answer for some lines leaves the others alone.
        assert!(inlays.replace(0, 4, &[]));
        assert!(inlays.of(2).is_empty());
        assert_eq!(inlays.of(5).len(), 1);
    }

    #[test]
    fn labels_are_kept_on_one_short_line() {
        let mut inlays = Inlays::default();
        let long = "x".repeat(200);
        let mut padded = hint(0, 3, " name: ");
        padded.pad_right = true;
        inlays.replace(
            0,
            1,
            &[
                hint(0, 1, "a\nb"),
                padded,
                hint(0, 9, &long),
                hint(0, 12, "  "),
            ],
        );
        let texts: Vec<&str> = inlays
            .of(0)
            .iter()
            .map(|inlay| inlay.text.as_str())
            .collect();
        assert_eq!(texts[0], "a b");
        assert_eq!(texts[1], "name:");
        assert_eq!(inlays.of(0)[1].cells, 6);
        assert_eq!(texts[2].chars().count(), MAX_CHARS);
        assert!(texts[2].ends_with('\u{2026}'));
        // The blank one is dropped.
        assert_eq!(texts.len(), 3);
    }

    #[test]
    fn hints_follow_edits() {
        let mut inlays = Inlays::default();
        inlays.replace(
            0,
            10,
            &[hint(1, 3, "a"), hint(4, 10, ": T"), hint(6, 2, "b")],
        );
        // Typing before a hint on its line moves it along; a hint at the
        // typing position stays behind what was typed.
        inlays.shift(Range::point(Pos::new(4, 2)), "xy");
        assert_eq!(inlays.of(4)[0].col, 12);
        inlays.shift(Range::point(Pos::new(4, 12)), "z");
        assert_eq!(inlays.of(4)[0].col, 13);
        // A new line above moves the hints below it down.
        inlays.shift(Range::point(Pos::new(2, 0)), "\n");
        assert!(inlays.of(4).is_empty());
        assert_eq!(inlays.of(5)[0].col, 13);
        assert_eq!(inlays.of(7)[0].text, "b");
        assert_eq!(inlays.of(1)[0].col, 3);
        // Deleting the text a hint is in removes the hint.
        inlays.shift(Range::new(Pos::new(5, 0), Pos::new(5, 20)), "");
        assert!(inlays.of(5).is_empty());
        assert_eq!(inlays.of(7).len(), 1);
    }
}
