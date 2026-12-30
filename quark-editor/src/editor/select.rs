// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! Commands that change what is selected, and selections set from outside.

use quark_protocol::{Pos, Range};

use super::Editor;
use crate::Selection;
use crate::buffer::to_u32;
use crate::chars::CharClass;

/// One step of growing the selection: what it was, with its primary one,
/// and what it became.
pub(super) type Growth = ((Vec<Selection>, usize), Vec<Selection>);

impl Editor {
    pub(super) fn select_all(&mut self) {
        let all = Selection::new(Pos::ZERO, self.buf.end_pos());
        self.install(vec![(all, None)], 0);
    }

    /// Selects whole lines, line break included. On a selection that already
    /// ends at a line start this takes in one more line, so repeating the
    /// command grows the selection downwards.
    pub(super) fn select_line(&mut self) {
        let last = self.buf.last_line();
        let list = self
            .selections
            .iter()
            .map(|sel| {
                let start = Pos::new(sel.start().line, 0);
                let end_line = sel.end().line as usize;
                let end = if end_line >= last {
                    self.buf.end_pos()
                } else {
                    Pos::new(to_u32(end_line + 1), 0)
                };
                (Selection::new(start, end), None)
            })
            .collect();
        self.install(list, self.primary);
    }

    /// The run of word characters touching `offset` on either side.
    pub(super) fn word_range_at(&self, offset: usize) -> Option<(usize, usize)> {
        let mut start = offset.min(self.buf.len_chars());
        let mut end = start;
        while let Some((prev, CharClass::Word)) = self.class_before(start) {
            start = prev;
        }
        while let Some((next, CharClass::Word)) = self.class_after(end) {
            end = next;
        }
        (start < end).then_some((start, end))
    }

    /// What a double click at `offset` selects: the word touching it; failing
    /// that the run of punctuation there; failing that the white space.
    pub(super) fn click_range_at(&self, offset: usize) -> (usize, usize) {
        if let Some(word) = self.word_range_at(offset) {
            return word;
        }
        // The character under the pointer is the one behind the position.
        let class = match (self.class_after(offset), self.class_before(offset)) {
            (Some((_, c)), _) => c,
            (None, Some((_, c))) => c,
            (None, None) => return (offset, offset),
        };
        let (mut start, mut end) = (offset, offset);
        while let Some((prev, c)) = self.class_before(start) {
            if c != class {
                break;
            }
            start = prev;
        }
        while let Some((next, c)) = self.class_after(end) {
            if c != class {
                break;
            }
            end = next;
        }
        (start, end)
    }

    /// The identifier-like word (letters, digits, underscores) touching
    /// `pos` on either side, if there is one.
    pub fn word_at(&self, pos: Pos) -> Option<Range> {
        let (start, end) = self.word_range_at(self.buf.offset(pos))?;
        Some(Range::new(self.buf.pos(start), self.buf.pos(end)))
    }

    /// The identifier-like word immediately before the primary cursor and
    /// its range, for filtering completions. Empty (with an empty range at
    /// the cursor) when the cursor does not follow a word character.
    pub fn word_before_cursor(&self) -> (Range, String) {
        let head = self.buf.offset(self.primary().head);
        let mut start = head;
        while let Some((prev, CharClass::Word)) = self.class_before(start) {
            start = prev;
        }
        (
            Range::new(self.buf.pos(start), self.buf.pos(head)),
            self.buf.string(start, head),
        )
    }

    /// Turns every caret into a selection of the word it touches. Carets
    /// that touch no word and existing selections stay as they are.
    pub(super) fn expand_to_word(&mut self) {
        let list = self
            .selections
            .iter()
            .zip(&self.goals)
            .map(|(&sel, &goal)| {
                if !sel.is_empty() {
                    return (sel, goal);
                }
                match self.word_at(sel.head) {
                    Some(word) => (Selection::new(word.start, word.end), None),
                    None => (sel, goal),
                }
            })
            .collect();
        self.install(list, self.primary);
    }

    /// Adds, for every cursor, a copy of it one line up or down at the same
    /// visual column. The outermost new cursor becomes the primary one.
    pub(super) fn add_cursor_vertically(&mut self, delta: i64) {
        let mut list = Vec::with_capacity(self.selections.len() * 2);
        for (&sel, &goal) in self.selections.iter().zip(&self.goals) {
            let (head, head_goal) = self.vertical_target(sel.head, goal, delta, false);
            let anchor = if sel.is_empty() {
                head
            } else {
                self.vertical_target(sel.anchor, None, delta, false).0
            };
            let copy = (Selection::new(anchor, head), head_goal);
            let original = (sel, head_goal);
            if delta < 0 {
                list.push(copy);
                list.push(original);
            } else {
                list.push(original);
                list.push(copy);
            }
        }
        let primary = if delta < 0 { 0 } else { list.len() - 1 };
        self.install(list, primary);
    }

    /// Escape: leaves any snippet, drops every cursor but the primary one
    /// and collapses its selection to the caret.
    pub(super) fn collapse_selections(&mut self) {
        self.snippets.clear();
        let head = self.primary().head;
        let goal = self.goals.get(self.primary).copied().flatten();
        self.install(vec![(Selection::caret(head), goal)], 0);
    }

    /// Grows every selection to the next larger thing around it: the word,
    /// the text between quotes or brackets, that text with them, the line,
    /// the block of lines around it, and in the end the whole document.
    pub(super) fn grow_selection(&mut self) {
        let before = (self.selections.clone(), self.primary);
        if self
            .grown
            .last()
            .is_none_or(|(_, after)| *after != self.selections)
        {
            self.grown.clear();
        }
        let list: Vec<(Selection, Option<u32>)> = self
            .selections
            .iter()
            .map(|sel| {
                let (start, end) = (self.buf.offset(sel.start()), self.buf.offset(sel.end()));
                let (start, end) = self.larger(start, end);
                (Selection::new(self.buf.pos(start), self.buf.pos(end)), None)
            })
            .collect();
        self.install(list, self.primary);
        if self.selections != before.0 {
            self.grown.push((before, self.selections.clone()));
        }
    }

    /// Takes the last step of [`Editor::grow_selection`] back. Does nothing
    /// once the selection has been changed in another way.
    pub(super) fn shrink_selection(&mut self) {
        match self.grown.pop() {
            Some(((selections, primary), after)) if after == self.selections => {
                let list = selections.into_iter().map(|sel| (sel, None)).collect();
                self.install(list, primary);
            }
            _ => self.grown.clear(),
        }
    }

    /// The smallest thing that contains `start..end` and more.
    fn larger(&self, start: usize, end: usize) -> (usize, usize) {
        let mut candidates: Vec<(usize, usize)> = Vec::new();
        candidates.extend(self.word_range_at(start));
        candidates.extend(self.quoted_around(start, end));
        // Brackets: the innermost pair around the start whose contents
        // reach past the end.
        let mut from = start;
        while let Some((open, close)) = self.enclosing_brackets(from) {
            if close >= end {
                candidates.push((open + 1, close));
                candidates.push((open, close + 1));
                break;
            }
            from = open;
        }
        // Lines: their text, the lines themselves, then the paragraph.
        let (first, last) = (self.buf.line_of(start), self.buf.line_of(end));
        let (line_start, line_end) = (self.buf.line_start(first), self.buf.line_bounds(last).1);
        let indent = self
            .buf
            .slice(line_start, line_end)
            .chars()
            .take_while(|c| *c == ' ' || *c == '\t')
            .count();
        candidates.push((line_start + indent, line_end));
        candidates.push((line_start, line_end));
        let blank = |line: usize| self.buf.line_cow(line).trim().is_empty();
        if !blank(first) && !blank(last) {
            let (mut top, mut bottom) = (first, last);
            while top > 0 && !blank(top - 1) {
                top -= 1;
            }
            while bottom < self.buf.last_line() && !blank(bottom + 1) {
                bottom += 1;
            }
            candidates.push((self.buf.line_start(top), self.buf.line_bounds(bottom).1));
        }
        candidates
            .into_iter()
            .filter(|&(from, to)| from <= start && to >= end && to - from > end - start)
            .min_by_key(|&(from, to)| to - from)
            .unwrap_or((0, self.buf.len_chars()))
    }

    /// The text between the quotes around `start..end` on its line, and the
    /// same with the quotes.
    fn quoted_around(&self, start: usize, end: usize) -> Vec<(usize, usize)> {
        let line = self.buf.line_of(start);
        let (line_start, line_end) = self.buf.line_bounds(line);
        if end > line_end {
            return Vec::new();
        }
        let mut out = Vec::new();
        // The quote that is open, where it opened, and whether the character
        // before was a backslash.
        let mut open: Option<(char, usize)> = None;
        let mut escaped = false;
        for (i, c) in self.buf.slice(line_start, line_end).chars().enumerate() {
            let at = line_start + i;
            if escaped {
                escaped = false;
                continue;
            }
            match (c, open) {
                ('\\', _) => escaped = true,
                ('"' | '\'' | '`', None) => open = Some((c, at)),
                (_, Some((quote, from))) if quote == c => {
                    if from <= start && at + 1 >= end {
                        out.push((from + 1, at));
                        out.push((from, at + 1));
                    }
                    open = None;
                }
                _ => {}
            }
        }
        out
    }

    /// Replaces all selections. The list is normalised: positions are
    /// clamped to the document, selections are sorted, and those that
    /// overlap (or carets that touch a neighbour) are merged. The first
    /// selection given becomes the primary one. An empty list leaves a
    /// single caret where the primary cursor was.
    pub fn set_selections(&mut self, selections: Vec<Selection>) {
        self.set_selections_with_primary(selections, 0);
    }

    /// Like [`Editor::set_selections`], with `primary` naming the selection
    /// (by its index in the list as given) that becomes the primary one.
    /// Use this to restore a saved [`Editor::selections`] /
    /// [`Editor::primary_index`] pair.
    pub fn set_selections_with_primary(&mut self, selections: Vec<Selection>, primary: usize) {
        self.interrupt();
        if selections.is_empty() {
            let head = self.primary().head;
            self.install(vec![(Selection::caret(head), None)], 0);
        } else {
            let list = selections.into_iter().map(|sel| (sel, None)).collect();
            self.install(list, primary);
        }
        self.prune_snippets();
    }

    /// Replaces all selections with one covering `range`, the caret at its
    /// end. Used by "go to" and by find.
    pub fn select_range(&mut self, range: Range) {
        self.set_selections(vec![Selection::new(range.start, range.end)]);
    }
}
