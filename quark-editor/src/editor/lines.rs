// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! Commands that work on whole lines: delete, move, copy, join, sort, trim
//! and the comment toggles.

use quark_protocol::lang::DocChange;

use super::{Edit, Editor, Place, history::Group};
use crate::{
    chars::is_blank,
    layout::{indentation_of, visual_width},
};

impl Editor {
    pub(super) fn delete_lines(&mut self) -> Vec<DocChange> {
        let blocks = self.line_blocks(true);
        let last_line = self.buf.last_line();
        let mut edits = Vec::new();
        for &(first, last) in &blocks {
            let start = self.buf.line_start(first);
            if last < last_line {
                edits.push(Edit::delete(start, self.buf.line_start(last + 1)));
            } else if first > 0 {
                // The block reaches the end: take the line break before it.
                edits.push(Edit::delete(
                    self.buf.line_end(first - 1),
                    self.buf.line_end(last),
                ));
            } else {
                edits.push(Edit::delete(0, self.buf.len_chars()));
            }
        }
        // Each cursor lands at the start of what follows its lines.
        let places: Vec<Place> = self
            .selections
            .iter()
            .map(|&sel| {
                let (first, _) = self.touched_lines(sel);
                Place::after(self.buf.line_start(first))
            })
            .collect();
        self.edit(edits, &places, Group::Alone)
    }

    /// Swap each block of touched lines with the line above or below it.
    pub(super) fn move_lines(&mut self, down: bool) -> Vec<DocChange> {
        let blocks = self.line_blocks(true);
        let last_line = self.buf.last_line();
        let mut edits = Vec::new();
        let mut offsets = self.offsets();
        for &(first, last) in &blocks {
            if (down && last >= last_line) || (!down && first == 0) {
                continue;
            }
            let block_start = self.buf.line_start(first);
            let block_end = self.buf.line_end(last);
            let block = self.buf.string(block_start, block_end);
            let (neighbour, region_start, region_end, shift) = if down {
                let (start, end) = self.buf.line_bounds(last + 1);
                (
                    self.buf.string(start, end),
                    block_start,
                    end,
                    (end - start + 1) as isize,
                )
            } else {
                let (start, end) = self.buf.line_bounds(first - 1);
                (
                    self.buf.string(start, end),
                    start,
                    block_end,
                    -((end - start + 1) as isize),
                )
            };
            let text = if down {
                format!("{neighbour}\n{block}")
            } else {
                format!("{block}\n{neighbour}")
            };
            edits.push(Edit::new(region_start, region_end, text));
            // The cursors travel with their lines.
            for (index, &sel) in self.selections.iter().enumerate() {
                let (sel_first, sel_last) = self.touched_lines(sel);
                if sel_first >= first && sel_last <= last {
                    let (anchor, head) = offsets[index];
                    offsets[index] = (
                        (anchor as isize + shift).max(0) as usize,
                        (head as isize + shift).max(0) as usize,
                    );
                }
            }
        }
        if edits.is_empty() {
            return Vec::new();
        }
        let mut tx = self.begin();
        self.apply(&mut tx, edits);
        self.set_offsets(offsets, self.primary);
        self.commit(tx, Group::Alone)
    }

    /// Duplicate each block of touched lines. `down` leaves the cursors on
    /// the lower copy, otherwise they stay on the upper one.
    pub(super) fn copy_lines(&mut self, down: bool) -> Vec<DocChange> {
        let blocks = self.line_blocks(true);
        let old = self.offsets();
        let mut edits = Vec::new();
        for &(first, last) in &blocks {
            let start = self.buf.line_start(first);
            let end = self.buf.line_end(last);
            let block = self.buf.string(start, end);
            if down {
                // Inserted in front: the original, cursors and all, moves down.
                edits.push(Edit::insert(start, format!("{block}\n")));
            } else {
                edits.push(Edit::insert(end, format!("\n{block}")));
            }
        }
        let places: Vec<Place> = old
            .iter()
            .map(|&(anchor, head)| {
                if down {
                    // Everything at or behind the insertion point follows it.
                    Place::marks(super::Mark::after(anchor), super::Mark::after(head))
                } else {
                    Place::marks(super::Mark::before(anchor), super::Mark::before(head))
                }
            })
            .collect();
        self.edit(edits, &places, Group::Alone)
    }

    /// Join each cursor's line with the next (or all the lines of a
    /// multi-line selection) with a single space.
    pub(super) fn join_lines(&mut self) -> Vec<DocChange> {
        let last_line = self.buf.last_line();
        let mut edits = Vec::new();
        let mut places = Vec::new();
        let mut joined_up_to: Option<usize> = None;
        for &sel in &self.selections {
            let (first, mut last) = self.touched_lines(sel);
            if last == first {
                last = first + 1;
            }
            let last = last.min(last_line);
            let mut caret = self.buf.offset(sel.head);
            for line in first..last {
                if joined_up_to.is_some_and(|done| line <= done) {
                    continue;
                }
                joined_up_to = Some(line);
                let (start, end) = self.buf.line_bounds(line);
                // Trailing blanks of this line and the indentation of the
                // next give way to one space.
                let text = self.buf.string(start, end);
                let kept = text.trim_end_matches(is_blank).chars().count();
                let from = start + kept;
                let next_content = self.first_non_blank(line + 1);
                let next_is_empty = next_content == self.buf.line_end(line + 1);
                let glue = if kept == 0 || next_is_empty { "" } else { " " };
                edits.push(Edit::new(from, next_content, glue));
                caret = from;
            }
            places.push(if sel.is_empty() {
                Place::before(caret)
            } else {
                Place::span(self.buf.offset(sel.anchor), self.buf.offset(sel.head))
            });
        }
        self.edit(edits, &places, Group::Alone)
    }

    /// Sort the lines of every multi-line selection; without one, the whole
    /// document.
    pub(super) fn sort_lines(&mut self) -> Vec<DocChange> {
        let mut blocks: Vec<(usize, usize)> = self
            .line_blocks(true)
            .into_iter()
            .filter(|(first, last)| last > first)
            .collect();
        if blocks.is_empty() {
            blocks.push((0, self.buf.last_line()));
        }
        let mut edits = Vec::new();
        let mut selected = Vec::new();
        for (first, last) in blocks {
            let start = self.buf.line_start(first);
            let end = self.buf.line_end(last);
            let text = self.buf.string(start, end);
            let mut lines: Vec<&str> = text.split('\n').collect();
            lines.sort_by(|a, b| {
                a.to_lowercase()
                    .cmp(&b.to_lowercase())
                    .then_with(|| a.cmp(b))
            });
            edits.push(Edit::new(start, end, lines.join("\n")));
            selected.push((start, end));
        }
        let mut tx = self.begin();
        self.apply(&mut tx, edits);
        // Sorting keeps lengths, so the blocks are where they were.
        self.set_offsets(selected, 0);
        self.commit(tx, Group::Alone)
    }

    pub(super) fn trim_trailing_whitespace(&mut self) -> Vec<DocChange> {
        let old = self.offsets();
        let mut edits = Vec::new();
        for line in 0..self.buf.len_lines() {
            let (start, end) = self.buf.line_bounds(line);
            if start == end {
                continue;
            }
            let text = self.buf.string(start, end);
            let kept = text.trim_end_matches(is_blank).chars().count();
            if start + kept < end {
                edits.push(Edit::delete(start + kept, end));
            }
        }
        let places: Vec<Place> = old
            .iter()
            .map(|&(anchor, head)| Place::span(anchor, head))
            .collect();
        self.edit(edits, &places, Group::Alone)
    }

    /// Comment or uncomment the touched lines with the language's line
    /// comment marker (falling back to block comments around each line).
    pub(super) fn toggle_line_comment(&mut self) -> Vec<DocChange> {
        let Some(marker) = self.language.line_comment else {
            return self.toggle_block_comment();
        };
        let marker_len = marker.chars().count();
        let tab = self.tab_width();
        let mut lines: Vec<usize> = Vec::new();
        for (first, last) in self.line_blocks(true) {
            lines.extend(first..=last);
        }
        let content: Vec<(usize, String)> = lines
            .iter()
            .map(|&line| (line, self.line(line)))
            .filter(|(_, text)| !text.trim().is_empty())
            .collect();
        let old = self.offsets();
        let mut edits = Vec::new();
        if content.is_empty() {
            // Only blank lines: start a comment on the first.
            if let Some(&line) = lines.first() {
                edits.push(Edit::insert(self.buf.line_end(line), format!("{marker} ")));
            }
        } else if content
            .iter()
            .all(|(_, text)| text.trim_start().starts_with(marker))
        {
            for (line, text) in &content {
                let indent = indentation_of(text).chars().count();
                let start = self.buf.line_start(*line) + indent;
                let after: String = text.chars().skip(indent + marker_len).take(1).collect();
                let extra = usize::from(after == " ");
                edits.push(Edit::delete(start, start + marker_len + extra));
            }
        } else {
            // All markers line up at the shallowest indentation.
            let shallowest = content
                .iter()
                .map(|(_, text)| visual_width(indentation_of(text), tab))
                .min()
                .unwrap_or(0);
            for (line, text) in &content {
                let column = crate::layout::col_at_visual(text, shallowest, tab) as usize;
                edits.push(Edit::insert(
                    self.buf.line_start(*line) + column,
                    format!("{marker} "),
                ));
            }
        }
        // A selection keeps covering its lines, markers included; a caret
        // stays behind the text it was behind.
        let places: Vec<Place> = old
            .iter()
            .map(|&(anchor, head)| {
                if anchor == head {
                    Place::after(head)
                } else {
                    Place::growing(anchor, head)
                }
            })
            .collect();
        self.edit(edits, &places, Group::Alone)
    }

    /// Wrap each selection in the language's block comment, or unwrap it
    /// when it already is one. An empty selection means its line's content.
    pub(super) fn toggle_block_comment(&mut self) -> Vec<DocChange> {
        let Some((open, close)) = self.language.block_comment else {
            return Vec::new();
        };
        let (open_len, close_len) = (open.chars().count(), close.chars().count());
        let mut edits = Vec::new();
        let mut places = Vec::new();
        for &sel in &self.selections {
            let (mut start, mut end) = (self.buf.offset(sel.start()), self.buf.offset(sel.end()));
            let was_empty = start == end;
            if was_empty {
                let line = sel.head.line as usize;
                start = self.first_non_blank(line);
                let text = self.line(line);
                end = self.buf.line_start(line) + text.trim_end_matches(is_blank).chars().count();
                if end < start {
                    end = start;
                }
            }
            let text = self.buf.string(start, end);
            let inner = text
                .strip_prefix(open)
                .and_then(|rest| rest.strip_suffix(close));
            if let Some(inner) = inner.filter(|_| text.chars().count() >= open_len + close_len) {
                let lead = usize::from(inner.starts_with(' '));
                let trail = usize::from(inner.ends_with(' ') && inner.len() > 1);
                edits.push(Edit::delete(start, start + open_len + lead));
                edits.push(Edit::delete(end - close_len - trail, end));
            } else {
                edits.push(Edit::insert(start, format!("{open} ")));
                edits.push(Edit::insert(end, format!(" {close}")));
            }
            let (anchor, head) = (self.buf.offset(sel.anchor), self.buf.offset(sel.head));
            places.push(if was_empty {
                Place::after(head)
            } else {
                Place::span(anchor, head)
            });
        }
        self.edit(edits, &places, Group::Alone)
    }
}
