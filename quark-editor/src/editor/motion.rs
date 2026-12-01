// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! Cursor movement.

use quark_protocol::Pos;

use super::Editor;
use crate::Selection;
use crate::buffer::to_u32;
use crate::chars::CharClass;
use crate::layout::{col_at_visual, visual_col};

impl Editor {
    /// Moves the head of every cursor to wherever `target` says; `extend`
    /// leaves the anchors where they are. `target` also returns the goal
    /// column to remember for the next vertical move.
    fn move_heads(
        &mut self,
        extend: bool,
        target: impl Fn(&Editor, Selection, Option<u32>) -> (Pos, Option<u32>),
    ) {
        let list = self
            .selections
            .iter()
            .zip(&self.goals)
            .map(|(&sel, &goal)| {
                let (head, goal) = target(self, sel, goal);
                let anchor = if extend { sel.anchor } else { head };
                (Selection::new(anchor, head), goal)
            })
            .collect();
        self.install(list, self.primary);
    }

    /// The position one grapheme cluster to the left, crossing to the end of
    /// the previous line at a line start.
    pub(super) fn left_of(&self, offset: usize) -> usize {
        let prev = self.buf.prev_grapheme(offset);
        if prev < offset {
            prev
        } else {
            offset.saturating_sub(1)
        }
    }

    /// The position one grapheme cluster to the right, crossing to the start
    /// of the next line at a line end.
    pub(super) fn right_of(&self, offset: usize) -> usize {
        let next = self.buf.next_grapheme(offset);
        if next > offset {
            next
        } else {
            (offset + 1).min(self.buf.len_chars())
        }
    }

    pub(super) fn move_left(&mut self, extend: bool) {
        self.move_heads(extend, |ed, sel, _| {
            if !extend && !sel.is_empty() {
                return (sel.start(), None);
            }
            let head = ed.buf.offset(sel.head);
            (ed.buf.pos(ed.left_of(head)), None)
        });
    }

    pub(super) fn move_right(&mut self, extend: bool) {
        self.move_heads(extend, |ed, sel, _| {
            if !extend && !sel.is_empty() {
                return (sel.end(), None);
            }
            let head = ed.buf.offset(sel.head);
            (ed.buf.pos(ed.right_of(head)), None)
        });
    }

    /// Where a vertical move of `delta` lines from `from` lands, aiming for
    /// visual column `goal`, and the goal to keep. With `jump_at_edges`, a
    /// move past the first or last line goes to the very start or end of the
    /// document, as arrow keys do.
    pub(super) fn vertical_target(
        &self,
        from: Pos,
        goal: Option<u32>,
        delta: i64,
        jump_at_edges: bool,
    ) -> (Pos, Option<u32>) {
        let tab = self.tab_width();
        let goal = goal
            .unwrap_or_else(|| visual_col(&self.buf.line_cow(from.line as usize), from.col, tab));
        let last = self.buf.last_line();
        let line = i64::from(from.line) + delta;
        if line < 0 || line > last as i64 {
            if !jump_at_edges {
                return (from, Some(goal));
            }
            let edge = if line < 0 {
                Pos::ZERO
            } else {
                self.buf.end_pos()
            };
            // Having been at the edge already, there is nothing to return to.
            let goal = (edge != from).then_some(goal);
            return (edge, goal);
        }
        let line = line as usize;
        let col = col_at_visual(&self.buf.line_cow(line), goal, tab);
        (Pos::new(to_u32(line), col), Some(goal))
    }

    pub(super) fn move_vertically(&mut self, delta: i64, extend: bool) {
        self.move_heads(extend, |ed, sel, goal| {
            // Leaving a selection without extending it starts from the edge
            // in the direction of travel.
            let (from, goal) = if !extend && !sel.is_empty() {
                let edge = if delta < 0 { sel.start() } else { sel.end() };
                (edge, if edge == sel.head { goal } else { None })
            } else {
                (sel.head, goal)
            };
            ed.vertical_target(from, goal, delta, true)
        });
    }

    /// Where a vertical move starts for every cursor, and the goal column
    /// remembered for it: the first half of a vertical move that the view
    /// works out itself, because it does not draw one line per row (a
    /// wrapped line takes several rows, lines folded away take none). The
    /// view says where each move lands and finishes with
    /// [`Editor::move_heads_to`].
    ///
    /// Like [`Command::MoveUp`](crate::Command::MoveUp) and its kin, a move
    /// that does not extend leaves a selection from its edge in the
    /// direction of travel.
    pub fn vertical_origins(&self, down: bool, extend: bool) -> Vec<(Pos, Option<u32>)> {
        self.selections
            .iter()
            .zip(&self.goals)
            .map(|(sel, &goal)| {
                if !extend && !sel.is_empty() {
                    let edge = if down { sel.end() } else { sel.start() };
                    (edge, if edge == sel.head { goal } else { None })
                } else {
                    (sel.head, goal)
                }
            })
            .collect()
    }

    /// Moves the head of every cursor to the place given for it, in the
    /// order of [`Editor::selections`], and remembers the goal column that
    /// comes with it (in whatever unit the view counts) for the next
    /// vertical move. Places are clamped to the document; cursors without a
    /// place stay where they are.
    pub fn move_heads_to(&mut self, extend: bool, targets: &[(Pos, Option<u32>)]) {
        self.interrupt();
        let list = self
            .selections
            .iter()
            .zip(&self.goals)
            .enumerate()
            .map(|(index, (&sel, &goal))| match targets.get(index) {
                Some(&(head, goal)) => {
                    let head = self.clamp(head);
                    let anchor = if extend { sel.anchor } else { head };
                    (Selection::new(anchor, head), goal)
                }
                None => (sel, goal),
            })
            .collect();
        self.install(list, self.primary);
        self.prune_snippets();
    }

    /// The start of the word in front of `offset`, without leaving the line:
    /// white space is skipped, then one run of word characters or one run of
    /// punctuation.
    pub(super) fn word_start_before(&self, offset: usize) -> usize {
        let mut at = offset;
        while let Some((prev, CharClass::Space)) = self.class_before(at) {
            at = prev;
        }
        let Some((_, class)) = self.class_before(at) else {
            return at;
        };
        while let Some((prev, c)) = self.class_before(at) {
            if c != class {
                break;
            }
            at = prev;
        }
        at
    }

    /// The end of the word behind `offset`, without leaving the line.
    pub(super) fn word_end_after(&self, offset: usize) -> usize {
        let mut at = offset;
        while let Some((next, CharClass::Space)) = self.class_after(at) {
            at = next;
        }
        let Some((_, class)) = self.class_after(at) else {
            return at;
        };
        while let Some((next, c)) = self.class_after(at) {
            if c != class {
                break;
            }
            at = next;
        }
        at
    }

    pub(super) fn move_word_left(&mut self, extend: bool) {
        self.move_heads(extend, |ed, sel, _| {
            let mut at = ed.buf.offset(sel.head);
            // At a line start, carry on from the end of the line above.
            if at > 0 && ed.buf.prev_grapheme(at) == at {
                at -= 1;
            }
            (ed.buf.pos(ed.word_start_before(at)), None)
        });
    }

    pub(super) fn move_word_right(&mut self, extend: bool) {
        self.move_heads(extend, |ed, sel, _| {
            let mut at = ed.buf.offset(sel.head);
            // At a line end, carry on from the start of the line below.
            if at < ed.buf.len_chars() && ed.buf.next_grapheme(at) == at {
                at += 1;
            }
            (ed.buf.pos(ed.word_end_after(at)), None)
        });
    }

    pub(super) fn move_line_start(&mut self, extend: bool) {
        self.move_heads(extend, |ed, sel, _| {
            let line = sel.head.line as usize;
            let (start, end) = ed.buf.line_bounds(line);
            let first = ed.first_non_blank(line);
            // A line of nothing but white space has no "first non-blank".
            let indent = if first == end {
                0
            } else {
                to_u32(first - start)
            };
            let col = if sel.head.col == indent { 0 } else { indent };
            (Pos::new(sel.head.line, col), None)
        });
    }

    pub(super) fn move_line_end(&mut self, extend: bool) {
        self.move_heads(extend, |ed, sel, _| {
            let len = ed.buf.line_len(sel.head.line as usize);
            (Pos::new(sel.head.line, to_u32(len)), None)
        });
    }

    pub(super) fn move_doc_start(&mut self, extend: bool) {
        self.move_heads(extend, |_, _, _| (Pos::ZERO, None));
    }

    pub(super) fn move_doc_end(&mut self, extend: bool) {
        self.move_heads(extend, |ed, _, _| (ed.buf.end_pos(), None));
    }

    pub(super) fn move_to_bracket(&mut self, extend: bool) {
        let list = self
            .selections
            .iter()
            .zip(&self.goals)
            .map(|(&sel, &goal)| {
                let head = self.buf.offset(sel.head);
                // A cursor with no bracket to go to is left exactly as it is.
                let Some(target) = self.bracket_jump(head, extend) else {
                    return (sel, goal);
                };
                let head = self.buf.pos(target);
                let anchor = if extend { sel.anchor } else { head };
                (Selection::new(anchor, head), None)
            })
            .collect();
        self.install(list, self.primary);
    }
}
