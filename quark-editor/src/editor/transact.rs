// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! The single path by which text changes: batches of edits, the change lists
//! reported for them, and the mapping of positions through them.

use quark_protocol::{Range, lang::DocChange};

use super::{Editor, history::Cursors};
use crate::buffer::normalize_newlines;

/// Replace the chars in `start..end` (offsets into the document as it is
/// before the batch this edit belongs to) with `text`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Edit {
    pub(crate) start: usize,
    pub(crate) end: usize,
    pub(crate) text: String,
}

impl Edit {
    pub(crate) fn new(start: usize, end: usize, text: impl Into<String>) -> Self {
        Self {
            start,
            end,
            text: text.into(),
        }
    }

    /// Insert `text` at `at`.
    pub(crate) fn insert(at: usize, text: impl Into<String>) -> Self {
        Self::new(at, at, text)
    }

    /// Delete `start..end`.
    pub(crate) fn delete(start: usize, end: usize) -> Self {
        Self::new(start, end, String::new())
    }

    /// Rough memory footprint, for bounding the undo history.
    pub(crate) fn cost(&self) -> usize {
        self.text.len() + std::mem::size_of::<Self>()
    }
}

/// Which side of text inserted exactly at a position that position belongs
/// to once the text is there.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Bias {
    /// Stay in front of the inserted text.
    Before,
    /// Move behind the inserted text.
    After,
}

/// What one applied edit did, in old and new coordinates.
#[derive(Debug, Clone, Copy)]
struct Span {
    old_start: usize,
    old_end: usize,
    new_start: usize,
    new_len: usize,
}

/// Maps char offsets of the document before a batch of edits to offsets
/// after it.
#[derive(Debug, Clone, Default)]
pub(crate) struct Mapper {
    /// Ascending and non-overlapping in both coordinate systems.
    spans: Vec<Span>,
}

impl Mapper {
    /// True when the batch changed nothing.
    pub(crate) fn is_empty(&self) -> bool {
        self.spans.is_empty()
    }

    /// Where `pos` ends up.
    ///
    /// A position before an edit stays, one after it shifts, one strictly
    /// inside a replaced range lands at the end of the replacement. `bias`
    /// only matters when text was inserted exactly at `pos`.
    pub(crate) fn map(&self, pos: usize, bias: Bias) -> usize {
        // Spans before `first` end strictly before `pos`.
        let first = self.spans.partition_point(|s| s.old_end < pos);
        let shift = |s: &Span| (s.new_start + s.new_len) as isize - s.old_end as isize;
        let mut delta = match first.checked_sub(1).and_then(|i| self.spans.get(i)) {
            Some(span) => shift(span),
            None => 0,
        };
        for span in &self.spans[first..] {
            if pos < span.old_start {
                break;
            }
            if span.old_start == span.old_end {
                // Text inserted exactly at `pos`.
                if bias == Bias::Before {
                    break;
                }
            } else if pos == span.old_start {
                break;
            } else if pos < span.old_end {
                return span.new_start + span.new_len;
            }
            delta = shift(span);
        }
        (pos as isize + delta).max(0) as usize
    }

    /// True when the batch inserted text exactly at `pos` without replacing
    /// anything there — the only case in which [`Bias`] matters.
    #[cfg(test)]
    pub(crate) fn inserts_at(&self, pos: usize) -> bool {
        let first = self.spans.partition_point(|s| s.old_end < pos);
        self.spans[first..]
            .iter()
            .take_while(|s| s.old_start <= pos)
            .any(|s| s.old_start == s.old_end)
    }

    /// True when an edit of the batch replaced or deleted a range that
    /// covers all of the non-empty range `start..end`.
    #[cfg(test)]
    pub(crate) fn replaces(&self, start: usize, end: usize) -> bool {
        if start >= end {
            return false;
        }
        let first = self.spans.partition_point(|s| s.old_end < end);
        self.spans
            .get(first)
            .is_some_and(|s| s.old_start <= start && s.old_start < s.old_end)
    }
}

/// Bookkeeping for one public mutating call: everything it changed, so that
/// the whole call becomes one change list and one undo step.
#[derive(Debug)]
pub(crate) struct Tx {
    /// The changes made so far, in the order they must be replayed.
    pub(crate) changes: Vec<DocChange>,
    /// One batch of inverse edits per applied batch.
    pub(crate) steps: Vec<Vec<Edit>>,
    /// The selections before the call, for undo.
    pub(crate) before: Cursors,
    /// Whether indentation left on blank lines by Enter may be cleaned up by
    /// the edits of this call.
    pub(crate) trim: bool,
}

impl Editor {
    /// Starts a transaction, remembering the selections for undo.
    pub(crate) fn begin(&self) -> Tx {
        Tx {
            changes: Vec::new(),
            steps: Vec::new(),
            before: self.cursors(),
            trim: self.options.trim_auto_whitespace,
        }
    }

    /// Applies a batch of edits whose ranges all refer to the current
    /// document.
    ///
    /// The batch is put in order; overlapping deletions are united, of other
    /// overlapping edits only the first survives, and edits that change
    /// nothing are dropped. The changes are recorded in `tx` back to front,
    /// so that their original ranges satisfy the sequential contract.
    ///
    /// Selections are *not* touched: the caller places them afterwards with
    /// the returned [`Mapper`]. Snippet tab stops are carried along here.
    pub(crate) fn apply(&mut self, tx: &mut Tx, mut edits: Vec<Edit>) -> Mapper {
        let len = self.buf.len_chars();
        for edit in &mut edits {
            edit.end = edit.end.min(len);
            edit.start = edit.start.min(len);
            if edit.end < edit.start {
                std::mem::swap(&mut edit.start, &mut edit.end);
            }
            if edit.text.contains('\r') {
                edit.text = normalize_newlines(&edit.text).into_owned();
            }
        }
        if tx.trim {
            self.push_trim_edits(&mut edits);
        }
        self.auto_ws_lines.clear();
        // Stable, so inserts at one position keep the order they were given
        // in, and an insert sorts before a replacement starting there.
        edits.sort_by_key(|e| (e.start, e.end));

        let mut batch: Vec<Edit> = Vec::with_capacity(edits.len());
        for edit in edits {
            if let Some(last) = batch.last_mut()
                && edit.start < last.end
            {
                // Overlapping deletions (two cursors eating into the same
                // text) unite. Any other overlap is a conflict, and the
                // earlier edit wins.
                if last.text.is_empty() && edit.text.is_empty() {
                    last.end = last.end.max(edit.end);
                }
                continue;
            }
            batch.push(edit);
        }
        batch.retain(|e| {
            let same_len = e.text.chars().count() == e.end - e.start;
            !(same_len && self.buf.matches(e.start, e.end, &e.text))
        });
        if batch.is_empty() {
            return Mapper::default();
        }

        let mut spans = Vec::with_capacity(batch.len());
        let mut delta = 0isize;
        for edit in &batch {
            let new_len = edit.text.chars().count();
            spans.push(Span {
                old_start: edit.start,
                old_end: edit.end,
                new_start: (edit.start as isize + delta) as usize,
                new_len,
            });
            delta += new_len as isize - (edit.end - edit.start) as isize;
        }

        let mut inverse = Vec::with_capacity(batch.len());
        tx.changes.reserve(batch.len());
        for (edit, span) in batch.into_iter().zip(&spans).rev() {
            // Later edits are already applied, but they lie behind this one,
            // so its positions are still those of the original document.
            let range = Range::new(self.buf.pos(edit.start), self.buf.pos(edit.end));
            let removed = self.buf.string(edit.start, edit.end);
            self.buf.replace(edit.start, edit.end, &edit.text);
            inverse.push(Edit::new(
                span.new_start,
                span.new_start + span.new_len,
                removed,
            ));
            tx.changes.push(DocChange {
                range,
                text: edit.text,
            });
        }
        inverse.reverse();
        tx.steps.push(inverse);

        let mapper = Mapper { spans };
        self.map_snippets(&mapper);
        self.drag = None;
        mapper
    }

    /// Adds deletions for the whitespace-only lines that Enter left behind,
    /// unless an edit of the batch works on such a line.
    fn push_trim_edits(&self, edits: &mut Vec<Edit>) {
        if self.auto_ws_lines.is_empty() || edits.is_empty() {
            return;
        }
        let mut trims = Vec::new();
        for &line in &self.auto_ws_lines {
            let line = line as usize;
            if line >= self.buf.len_lines() {
                continue;
            }
            let (start, end) = self.buf.line_bounds(line);
            if start == end
                || !self
                    .buf
                    .slice(start, end)
                    .chars()
                    .all(crate::chars::is_blank)
            {
                continue;
            }
            let disturbed = edits.iter().any(|e| {
                if e.end < start || e.start > end {
                    return false;
                }
                let opens_line_after =
                    e.start == e.end && e.start == end && e.text.starts_with('\n');
                let opens_line_before =
                    e.start == e.end && e.start == start && e.text.ends_with('\n');
                !(opens_line_after || opens_line_before)
            });
            if !disturbed {
                trims.push(Edit::delete(start, end));
            }
        }
        edits.append(&mut trims);
    }

    /// Ends a transaction: bumps the version, records the undo step and hands
    /// back the change list.
    pub(crate) fn commit(&mut self, tx: Tx, group: super::history::Group) -> Vec<DocChange> {
        if tx.steps.is_empty() {
            return Vec::new();
        }
        self.version = self.version.wrapping_add(1);
        let after = self.cursors();
        self.history.record(tx.steps, tx.before, after, group);
        tx.changes
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mapper(edits: &[(usize, usize, usize)]) -> Mapper {
        let mut spans = Vec::new();
        let mut delta = 0isize;
        for &(old_start, old_end, new_len) in edits {
            spans.push(Span {
                old_start,
                old_end,
                new_start: (old_start as isize + delta) as usize,
                new_len,
            });
            delta += new_len as isize - (old_end - old_start) as isize;
        }
        Mapper { spans }
    }

    #[test]
    fn an_empty_mapper_is_the_identity() {
        let m = Mapper::default();
        assert!(m.is_empty());
        assert_eq!(m.map(7, Bias::Before), 7);
        assert_eq!(m.map(7, Bias::After), 7);
        assert!(!m.inserts_at(7));
    }

    #[test]
    fn insertions_respect_the_bias() {
        let m = mapper(&[(5, 5, 3)]);
        assert_eq!(m.map(4, Bias::After), 4);
        assert_eq!(m.map(5, Bias::Before), 5);
        assert_eq!(m.map(5, Bias::After), 8);
        assert_eq!(m.map(6, Bias::Before), 9);
        assert!(m.inserts_at(5));
        assert!(!m.inserts_at(4));
        assert!(!m.inserts_at(6));
    }

    #[test]
    fn replacements_collapse_what_was_inside() {
        // Replace 2..6 with three chars.
        let m = mapper(&[(2, 6, 3)]);
        for bias in [Bias::Before, Bias::After] {
            assert_eq!(m.map(1, bias), 1);
            assert_eq!(m.map(2, bias), 2);
            assert_eq!(m.map(3, bias), 5);
            assert_eq!(m.map(5, bias), 5);
            assert_eq!(m.map(6, bias), 5);
            assert_eq!(m.map(9, bias), 8);
        }
        assert!(!m.inserts_at(2));
        assert!(m.replaces(2, 6));
        assert!(m.replaces(3, 5));
        assert!(!m.replaces(1, 5));
        assert!(!m.replaces(3, 3));
    }

    #[test]
    fn deletions_pull_later_positions_back() {
        let m = mapper(&[(2, 4, 0), (6, 9, 0)]);
        assert_eq!(m.map(0, Bias::After), 0);
        assert_eq!(m.map(3, Bias::After), 2);
        assert_eq!(m.map(4, Bias::After), 2);
        assert_eq!(m.map(5, Bias::After), 3);
        assert_eq!(m.map(8, Bias::After), 4);
        assert_eq!(m.map(9, Bias::After), 4);
        assert_eq!(m.map(12, Bias::After), 7);
    }

    #[test]
    fn several_edits_at_one_position_keep_their_order() {
        // Two insertions at 5, then a replacement starting at 5.
        let m = mapper(&[(5, 5, 1), (5, 5, 2), (5, 8, 4)]);
        assert_eq!(m.map(5, Bias::Before), 5);
        // Behind both insertions, in front of the replacement.
        assert_eq!(m.map(5, Bias::After), 8);
        assert_eq!(m.map(6, Bias::After), 12);
        assert_eq!(m.map(8, Bias::Before), 12);
        assert_eq!(m.map(9, Bias::Before), 13);
    }

    #[test]
    fn an_insertion_right_after_a_replacement_respects_the_bias() {
        let m = mapper(&[(2, 5, 1), (5, 5, 2)]);
        assert_eq!(m.map(5, Bias::Before), 3);
        assert_eq!(m.map(5, Bias::After), 5);
        assert!(m.inserts_at(5));
    }
}
