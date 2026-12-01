// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! Which rows of the view the lines of a document take.
//!
//! As long as nothing is folded and nothing is wrapped, a line is a row and
//! there is nothing to keep. A folded block takes its lines out of view, and
//! a line that is wider than the view is wrapped into several rows: then the
//! first row of every line is kept here, and the view asks where a line is
//! and which line is at a row.

use std::ops::Range;

/// A block that is folded away: the lines after `start`, up to and including
/// `end`, are not shown.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Fold {
    pub start: u32,
    pub end: u32,
}

/// How one wrapped line is broken into rows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LineWrap {
    /// The cell, counted from the start of the line, at which each row
    /// after the first begins.
    pub breaks: Vec<u32>,
    /// The cells the rows after the first are indented by.
    pub indent: u32,
}

impl LineWrap {
    /// The rows the line takes.
    pub fn rows(&self) -> usize {
        self.breaks.len() + 1
    }

    /// The cell at which row `index` begins.
    pub fn start(&self, index: usize) -> u32 {
        match index.checked_sub(1) {
            Some(before) => self.breaks.get(before).copied().unwrap_or(u32::MAX),
            None => 0,
        }
    }

    /// The cell at which row `index` ends: where the next one begins.
    pub fn end(&self, index: usize) -> u32 {
        self.breaks.get(index).copied().unwrap_or(u32::MAX)
    }

    /// The cells row `index` is drawn in from the left edge of the text.
    pub fn indent_of(&self, index: usize) -> u32 {
        if index == 0 { 0 } else { self.indent }
    }

    /// The row a cell of the line is on. A cell at which a row begins
    /// belongs to that row.
    pub fn row_of(&self, cell: u32) -> usize {
        self.breaks.partition_point(|start| *start <= cell)
    }

    /// The row a cell of the line is on, and how far from the left edge of
    /// the text it is drawn there.
    pub fn place(&self, cell: u32) -> (usize, u32) {
        let row = self.row_of(cell);
        (row, cell - self.start(row) + self.indent_of(row))
    }

    /// The cell of the line that is drawn `x` cells from the left edge of
    /// the text on row `index`. A place beyond the row's end is its last
    /// cell: the cell after that is already the next row's first.
    pub fn cell(&self, index: usize, x: u32) -> u32 {
        let index = index.min(self.breaks.len());
        let cell = self
            .start(index)
            .saturating_add(x.saturating_sub(self.indent_of(index)));
        match self.breaks.get(index) {
            Some(end) => cell.min(end.saturating_sub(1)).max(self.start(index)),
            None => cell,
        }
    }
}

/// The row count of a line that has not been measured yet.
const UNKNOWN: u16 = 0;

/// The rows of a document's lines.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Rows {
    /// The cells a row holds, when lines are wrapped.
    wrap: Option<u32>,
    /// The folded blocks, by their first line. A block may hold others.
    folds: Vec<Fold>,
    /// The rows each line takes when it is wrapped; empty without wrapping.
    counts: Vec<u16>,
    /// The first row of every line and, last, the number of rows. Empty as
    /// long as every line is exactly one row.
    starts: Vec<u32>,
}

impl Rows {
    /// The cells a row holds, when lines are wrapped.
    pub fn wrap(&self) -> Option<u32> {
        self.wrap
    }

    /// Whether every line is exactly one row: nothing folded, nothing
    /// wrapped.
    pub fn is_plain(&self) -> bool {
        self.wrap.is_none() && self.folds.is_empty()
    }

    /// The number of rows of a document of `lines` lines.
    pub fn total(&self, lines: usize) -> u32 {
        self.starts.last().copied().unwrap_or(lines as u32)
    }

    /// The first row of `line`. A hidden line is where the next line in
    /// view is.
    pub fn row_of(&self, line: usize) -> u32 {
        match self.starts.len().checked_sub(1) {
            Some(lines) => self.starts[line.min(lines)],
            None => line as u32,
        }
    }

    /// The rows `line` takes: none when it is folded away.
    pub fn rows_of(&self, line: usize) -> u32 {
        match self.starts.len().checked_sub(1) {
            Some(lines) if line < lines => self.starts[line + 1] - self.starts[line],
            Some(_) => 0,
            None => 1,
        }
    }

    /// Whether `line` is inside a folded block.
    pub fn hidden(&self, line: usize) -> bool {
        !self.folds.is_empty() && self.rows_of(line) == 0
    }

    /// The line that is drawn on `row`; the last line in view for a row
    /// past the end.
    pub fn line_at(&self, row: u32) -> usize {
        let Some(lines) = self.starts.len().checked_sub(1) else {
            return row as usize;
        };
        let last_row = self.starts[lines].saturating_sub(1);
        self.starts[..lines]
            .partition_point(|start| *start <= row.min(last_row))
            .saturating_sub(1)
    }

    // ---- Folding ---------------------------------------------------------

    /// The folded blocks, by their first line.
    pub fn folds(&self) -> &[Fold] {
        &self.folds
    }

    /// The folded block that `line` heads.
    pub fn fold_at(&self, line: usize) -> Option<Fold> {
        self.folds
            .binary_search_by_key(&(line as u32), |fold| fold.start)
            .ok()
            .map(|index| self.folds[index])
    }

    /// Fold the lines after `start` up to and including `end`. Returns
    /// whether that changed anything.
    pub fn fold(&mut self, start: usize, end: usize, lines: usize) -> bool {
        let end = end.min(lines.saturating_sub(1));
        if end <= start {
            return false;
        }
        let fold = Fold {
            start: start as u32,
            end: end as u32,
        };
        match self
            .folds
            .binary_search_by_key(&fold.start, |fold| fold.start)
        {
            Ok(index) if self.folds[index] == fold => return false,
            Ok(index) => self.folds[index] = fold,
            Err(index) => self.folds.insert(index, fold),
        }
        self.lay_out(lines);
        true
    }

    /// Show the block that `line` heads again.
    pub fn unfold(&mut self, line: usize, lines: usize) -> bool {
        let Ok(index) = self
            .folds
            .binary_search_by_key(&(line as u32), |fold| fold.start)
        else {
            return false;
        };
        self.folds.remove(index);
        self.lay_out(lines);
        true
    }

    /// Show every block that hides one of `targets`.
    pub fn reveal(&mut self, targets: &[u32], lines: usize) -> bool {
        if self.folds.is_empty() {
            return false;
        }
        let before = self.folds.len();
        self.folds.retain(|fold| {
            !targets
                .iter()
                .any(|line| fold.start < *line && *line <= fold.end)
        });
        if self.folds.len() == before {
            return false;
        }
        self.lay_out(lines);
        true
    }

    /// Replace the folded blocks.
    pub fn set_folds(&mut self, mut folds: Vec<Fold>, lines: usize) -> bool {
        folds.retain(|fold| fold.end > fold.start && (fold.end as usize) < lines);
        folds.sort_by_key(|fold| fold.start);
        folds.dedup_by_key(|fold| fold.start);
        if folds == self.folds {
            return false;
        }
        self.folds = folds;
        self.lay_out(lines);
        true
    }

    // ---- Wrapping --------------------------------------------------------

    /// Wrap lines at `width` cells, or stop wrapping. Every line has to be
    /// measured again: finish with [`Rows::settle`].
    pub fn set_wrap(&mut self, width: Option<u32>, lines: usize) -> bool {
        if self.wrap == width {
            return false;
        }
        self.wrap = width;
        self.counts.clear();
        if width.is_some() {
            self.counts.resize(lines, UNKNOWN);
        }
        true
    }

    /// The rows of these lines may have changed (what is drawn between
    /// their characters did): finish with [`Rows::settle`].
    pub fn forget(&mut self, lines: Range<usize>) {
        let end = lines.end.min(self.counts.len());
        if let Some(counts) = self.counts.get_mut(lines.start.min(end)..end) {
            counts.fill(UNKNOWN);
        }
    }

    /// The text changed: the `old` lines from `first` on became `new`
    /// lines. Folded blocks below move along; a block the change reached
    /// into from outside is shown again. Finish with [`Rows::settle`].
    pub fn splice(&mut self, first: usize, old: usize, new: usize) {
        let (old, new) = (old.max(1), new.max(1));
        if self.wrap.is_some() {
            let start = first.min(self.counts.len());
            let end = (first + old).min(self.counts.len());
            self.counts
                .splice(start..end, std::iter::repeat_n(UNKNOWN, new));
        }
        if self.folds.is_empty() {
            return;
        }
        let (a, b) = (first as u32, (first + old - 1) as u32);
        let shift = |line: u32| (i64::from(line) + new as i64 - old as i64).max(0) as u32;
        self.folds.retain_mut(|fold| {
            if fold.end < a {
                // Above the change.
                true
            } else if fold.start > b {
                fold.start = shift(fold.start);
                fold.end = shift(fold.end);
                true
            } else if fold.start < a && b <= fold.end {
                // Inside what is hidden: the block grows or shrinks.
                fold.end = shift(fold.end);
                fold.end > fold.start
            } else {
                // The header line itself changed: the block stays folded
                // as long as the line stayed one line.
                fold.start == a && old == 1 && new == 1
            }
        });
    }

    /// Measure the lines that are not measured (`count` gives the rows a
    /// line takes at the wrapping width) and lay the rows out again.
    pub fn settle(&mut self, lines: usize, count: impl Fn(usize) -> u16) {
        if self.wrap.is_some() {
            self.counts.resize(lines, UNKNOWN);
            for (line, rows) in self.counts.iter_mut().enumerate() {
                if *rows == UNKNOWN {
                    *rows = count(line).max(1);
                }
            }
        }
        self.folds
            .retain(|fold| (fold.end as usize) < lines && fold.end > fold.start);
        self.lay_out(lines);
    }

    /// Work out the first row of every line.
    fn lay_out(&mut self, lines: usize) {
        self.starts.clear();
        if self.is_plain() {
            return;
        }
        self.starts.reserve(lines + 1);
        let mut row = 0u32;
        // The last hidden line of the folded blocks in force.
        let mut hidden_to: Option<u32> = None;
        let mut next = 0usize;
        for line in 0..lines {
            self.starts.push(row);
            if hidden_to.is_none_or(|end| line as u32 > end) {
                row += u32::from(self.counts.get(line).copied().unwrap_or(1).max(1));
            }
            while let Some(fold) = self
                .folds
                .get(next)
                .filter(|fold| fold.start as usize <= line)
            {
                if fold.start as usize == line {
                    hidden_to = Some(hidden_to.map_or(fold.end, |end| end.max(fold.end)));
                }
                next += 1;
            }
        }
        self.starts.push(row);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_plain_document_is_a_row_per_line() {
        let rows = Rows::default();
        assert!(rows.is_plain());
        assert_eq!(rows.total(7), 7);
        assert_eq!(rows.row_of(4), 4);
        assert_eq!(rows.line_at(4), 4);
        assert_eq!(rows.rows_of(4), 1);
        assert!(!rows.hidden(4));
    }

    #[test]
    fn a_folded_block_takes_its_lines_out_of_view() {
        let mut rows = Rows::default();
        assert!(rows.fold(1, 3, 6));
        assert!(!rows.fold(1, 3, 6), "folded already");
        assert!(!rows.fold(4, 4, 6), "nothing to hide");
        assert_eq!(rows.total(6), 4);
        assert_eq!(
            (0..6).map(|line| rows.row_of(line)).collect::<Vec<_>>(),
            [0, 1, 2, 2, 2, 3]
        );
        assert_eq!(
            (0..6).map(|line| rows.hidden(line)).collect::<Vec<_>>(),
            [false, false, true, true, false, false]
        );
        assert_eq!(
            (0..5).map(|row| rows.line_at(row)).collect::<Vec<_>>(),
            [0, 1, 4, 5, 5]
        );
        assert_eq!(rows.fold_at(1), Some(Fold { start: 1, end: 3 }));
        assert_eq!(rows.fold_at(2), None);
        // A block inside a folded one stays folded when the outer one opens.
        assert!(rows.fold(2, 3, 6));
        assert_eq!(rows.total(6), 4);
        assert!(rows.unfold(1, 6));
        assert_eq!(rows.total(6), 5);
        assert!(rows.hidden(3) && !rows.hidden(2));
        // Showing a line opens every block around it.
        assert!(rows.fold(0, 5, 6));
        assert_eq!(rows.total(6), 1);
        assert_eq!(rows.line_at(9), 0, "the last line in view");
        assert!(rows.reveal(&[3], 6));
        assert!(rows.is_plain());
        assert!(!rows.reveal(&[3], 6));
    }

    #[test]
    fn folded_blocks_follow_the_text() {
        let mut rows = Rows::default();
        rows.fold(4, 8, 20);
        rows.fold(12, 15, 20);
        // Two lines go in above both.
        rows.splice(1, 1, 3);
        rows.settle(22, |_| 1);
        assert_eq!(
            rows.folds(),
            [Fold { start: 6, end: 10 }, Fold { start: 14, end: 17 }]
        );
        // A line inside the first block is deleted: the block shrinks.
        rows.splice(7, 2, 1);
        rows.settle(21, |_| 1);
        assert_eq!(rows.folds()[0], Fold { start: 6, end: 9 });
        assert_eq!(rows.folds()[1], Fold { start: 13, end: 16 });
        // Typing on a header line keeps its block folded; breaking the line
        // shows it.
        rows.splice(6, 1, 1);
        rows.settle(21, |_| 1);
        assert_eq!(rows.folds().len(), 2);
        rows.splice(6, 1, 2);
        rows.settle(22, |_| 1);
        assert_eq!(rows.folds(), [Fold { start: 14, end: 17 }]);
        // A change that reaches into a block from above shows it.
        rows.splice(13, 3, 1);
        rows.settle(20, |_| 1);
        assert!(rows.is_plain());
        // A block the document no longer has room for goes.
        rows.fold(2, 9, 20);
        rows.settle(6, |_| 1);
        assert!(rows.is_plain());
    }

    #[test]
    fn wrapped_lines_take_the_rows_they_need() {
        let mut rows = Rows::default();
        assert!(rows.set_wrap(Some(40), 4));
        assert!(!rows.set_wrap(Some(40), 4));
        rows.settle(4, |line| [1, 3, 1, 2][line]);
        assert!(!rows.is_plain());
        assert_eq!(rows.total(4), 7);
        assert_eq!(
            (0..4).map(|line| rows.row_of(line)).collect::<Vec<_>>(),
            [0, 1, 4, 5]
        );
        assert_eq!(
            (0..8).map(|row| rows.line_at(row)).collect::<Vec<_>>(),
            [0, 1, 1, 1, 2, 3, 3, 3]
        );
        // A line is typed in after the first: only it is measured.
        rows.splice(0, 1, 2);
        rows.settle(5, |line| {
            assert_eq!(line.min(1), line, "lines {line} was measured again");
            2
        });
        assert_eq!(rows.total(5), 10);
        // Lines whose hints changed are measured again.
        rows.forget(2..3);
        rows.settle(5, |line| {
            assert_eq!(line, 2);
            1
        });
        assert_eq!(rows.total(5), 8);
        // Folding and wrapping together.
        rows.fold(2, 3, 5);
        assert_eq!(rows.total(5), 7);
        assert_eq!(rows.row_of(4), 5);
        // Without wrapping, the fold is all that is left.
        assert!(rows.set_wrap(None, 5));
        rows.settle(5, |_| unreachable!());
        assert_eq!(rows.total(5), 4);
    }

    #[test]
    fn a_wrapped_line_knows_where_its_cells_are() {
        let wrap = LineWrap {
            breaks: vec![10, 18],
            indent: 4,
        };
        assert_eq!(wrap.rows(), 3);
        assert_eq!(wrap.place(0), (0, 0));
        assert_eq!(wrap.place(9), (0, 9));
        // A cell at which a row begins is on that row, after its indent.
        assert_eq!(wrap.place(10), (1, 4));
        assert_eq!(wrap.place(17), (1, 11));
        assert_eq!(wrap.place(30), (2, 16));
        // And back.
        assert_eq!(wrap.cell(0, 9), 9);
        assert_eq!(wrap.cell(1, 4), 10);
        assert_eq!(wrap.cell(1, 0), 10, "inside the indent is the row's start");
        assert_eq!(wrap.cell(2, 16), 30);
        // Beyond the end of a row that is not the last: its last cell.
        assert_eq!(wrap.cell(0, 50), 9);
        assert_eq!(wrap.cell(1, 50), 17);
        assert_eq!(wrap.cell(2, 50), 64);
        assert_eq!(wrap.cell(9, 5), 19, "a row past the last is the last");
    }
}
