// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! Snippet sessions: inserting a snippet and walking its tab stops.

use quark_protocol::{Range, TextEdit, lang::DocChange};

use super::{
    Edit, Editor, Mark, Place,
    history::Group,
    transact::{Bias, Mapper, Tx},
};
use crate::{layout::indentation_of, snippet};

/// One numbered tab stop: every place it occurs (they are edited together).
#[derive(Debug, Clone)]
struct Stop {
    number: u32,
    /// Char-offset ranges in the document.
    ranges: Vec<(usize, usize)>,
}

/// A snippet being filled in.
#[derive(Debug, Clone)]
pub(super) struct Session {
    /// In visiting order: 1, 2, … and finally 0.
    stops: Vec<Stop>,
    current: usize,
}

impl Editor {
    /// Whether a snippet is being filled in (Tab then walks its tab stops).
    pub fn snippet_active(&self) -> bool {
        !self.snippets.is_empty()
    }

    /// Stop filling in the snippet; the text stays as it is.
    pub fn exit_snippet(&mut self) {
        self.snippets.clear();
    }

    /// Insert a snippet (LSP syntax) at the primary cursor, replacing its
    /// selection, and select the first tab stop. Other cursors are dropped.
    pub fn insert_snippet(&mut self, snippet: &str) -> Vec<DocChange> {
        self.interrupt();
        let primary = self.primary();
        let (start, end) = (
            self.buf.offset(primary.start()),
            self.buf.offset(primary.end()),
        );
        let mut tx = self.begin();
        self.snippet_into(&mut tx, start, end, snippet);
        self.commit(tx, Group::Alone)
    }

    /// Accept a completion: replace `range` with `text` and apply
    /// `additional` edits (such as an added import), as one undo step. When
    /// `is_snippet`, `text` is a snippet and its first tab stop is selected.
    ///
    /// `range` is on the line of the primary cursor. With several cursors
    /// that all follow the same word, every one of them gets the text (and,
    /// for a snippet, goes to its first tab stop).
    pub fn apply_completion(
        &mut self,
        range: Range,
        text: &str,
        is_snippet: bool,
        additional: &[TextEdit],
    ) -> Vec<DocChange> {
        self.interrupt();
        let (start, end) = (self.buf.offset(range.start), self.buf.offset(range.end));
        let (start, end) = (start.min(end), start.max(end));
        if let Some(places) = self.same_at_every_cursor(start, end) {
            return self.complete_everywhere(&places, text, is_snippet, additional);
        }
        let mut tx = self.begin();
        // The extra edits first; they must not touch the completed range.
        let extra: Vec<Edit> = additional
            .iter()
            .map(|edit| {
                let (from, to) = (
                    self.buf.offset(edit.range.start),
                    self.buf.offset(edit.range.end),
                );
                Edit::new(from.min(to), from.max(to), edit.text.clone())
            })
            .filter(|edit| edit.end <= start || edit.start >= end)
            .collect();
        let (start, end) = if extra.is_empty() {
            (start, end)
        } else {
            let mapper = self.apply(&mut tx, extra);
            (
                mapper.map(start, Bias::After),
                mapper
                    .map(end, Bias::Before)
                    .max(mapper.map(start, Bias::After)),
            )
        };
        if is_snippet {
            self.snippet_into(&mut tx, start, end, text);
        } else {
            let length = text.chars().count();
            self.apply(&mut tx, vec![Edit::new(start, end, text)]);
            self.set_offsets(vec![(start + length, start + length)], 0);
        }
        self.commit(tx, Group::Alone)
    }

    /// What replacing `start..end` at the primary cursor means at each
    /// cursor, when there are several and the text in front of them is the
    /// same.
    fn same_at_every_cursor(&self, start: usize, end: usize) -> Option<Vec<(usize, usize)>> {
        let head = self.buf.offset(self.primary().head);
        if self.selections().len() < 2 || start > head || end < head {
            return None;
        }
        let (before, after) = (head - start, end - head);
        let typed = self.buf.string(start, head);
        self.selections()
            .iter()
            .map(|sel| {
                let at = self.buf.offset(sel.head);
                let from = at.checked_sub(before)?;
                // What is right of the other cursors stays unless it is the
                // same as at the primary one.
                let to = if after > 0
                    && self.buf.string(at, (at + after).min(self.buf.len_chars()))
                        == self.buf.string(head, end)
                {
                    at + after
                } else {
                    at
                };
                (sel.is_empty() && self.buf.string(from, at) == typed).then_some((from, to))
            })
            .collect()
    }

    fn complete_everywhere(
        &mut self,
        places: &[(usize, usize)],
        text: &str,
        is_snippet: bool,
        additional: &[TextEdit],
    ) -> Vec<DocChange> {
        let (text, (from, to)) = if is_snippet {
            let parsed = snippet::parse(text, "", &self.unit());
            let first = parsed
                .stops
                .iter()
                .min_by_key(|stop| {
                    if stop.number == 0 {
                        u32::MAX
                    } else {
                        stop.number
                    }
                })
                .map_or((0, 0), |stop| (stop.start, stop.end));
            (parsed.text, first)
        } else {
            let end = text.chars().count();
            (text.to_owned(), (end, end))
        };
        let mut edits: Vec<Edit> = additional
            .iter()
            .map(|edit| {
                let (from, to) = (
                    self.buf.offset(edit.range.start),
                    self.buf.offset(edit.range.end),
                );
                Edit::new(from.min(to), from.max(to), edit.text.clone())
            })
            .filter(|edit| {
                places
                    .iter()
                    .all(|&(start, end)| edit.end <= start || edit.start >= end)
            })
            .collect();
        let mut carets = Vec::with_capacity(places.len());
        for &(start, end) in places {
            edits.push(Edit::new(start, end, text.clone()));
            carets.push(Place::marks(
                Mark::before(start).plus(from),
                Mark::before(start).plus(to),
            ));
        }
        self.edit(edits, &carets, Group::Alone)
    }

    /// Replace `start..end` with the expansion of `snippet` and start a
    /// session for its tab stops.
    fn snippet_into(&mut self, tx: &mut Tx, start: usize, end: usize, snippet: &str) {
        let line = self.buf.line_of(start);
        let line_text = self.line(line);
        let indent = indentation_of(&line_text).to_owned();
        let parsed = snippet::parse(snippet, &indent, &self.unit());
        self.apply(tx, vec![Edit::new(start, end, parsed.text.clone())]);

        let mut stops: Vec<Stop> = Vec::new();
        for stop in &parsed.stops {
            let range = (start + stop.start, start + stop.end);
            match stops
                .iter_mut()
                .find(|existing| existing.number == stop.number)
            {
                Some(existing) => existing.ranges.push(range),
                None => stops.push(Stop {
                    number: stop.number,
                    ranges: vec![range],
                }),
            }
        }
        // 1, 2, 3 … then the final position.
        stops.sort_by_key(|stop| {
            if stop.number == 0 {
                u32::MAX
            } else {
                stop.number
            }
        });
        let only_final = stops.len() == 1;
        self.snippets.clear();
        self.snippets.push(Session { stops, current: 0 });
        self.select_stop();
        if only_final {
            self.snippets.clear();
        }
    }

    /// Select the current tab stop of the innermost session; reaching the
    /// final one ends the session.
    fn select_stop(&mut self) {
        let Some(session) = self.snippets.last() else {
            return;
        };
        let Some(stop) = session.stops.get(session.current) else {
            self.snippets.clear();
            return;
        };
        let is_final = stop.number == 0;
        let ranges = stop.ranges.clone();
        self.set_offsets(ranges, 0);
        if is_final {
            self.snippets.clear();
        }
    }

    pub(super) fn next_tabstop(&mut self) {
        let Some(session) = self.snippets.last_mut() else {
            return;
        };
        session.current += 1;
        self.select_stop();
    }

    pub(super) fn prev_tabstop(&mut self) {
        let Some(session) = self.snippets.last_mut() else {
            return;
        };
        if session.current > 0 {
            session.current -= 1;
            self.select_stop();
        }
    }

    /// Carry the tab stops through a batch of edits. Text typed at a stop's
    /// edges becomes part of it.
    pub(super) fn map_snippets(&mut self, mapper: &Mapper) {
        if mapper.is_empty() {
            return;
        }
        for session in &mut self.snippets {
            for stop in &mut session.stops {
                for range in &mut stop.ranges {
                    let start = mapper.map(range.0, Bias::Before);
                    let end = mapper.map(range.1, Bias::After).max(start);
                    *range = (start, end);
                }
            }
        }
    }

    /// End the session when the primary cursor has left every tab stop.
    pub(super) fn prune_snippets(&mut self) {
        let Some(session) = self.snippets.last() else {
            return;
        };
        let primary = self.primary();
        let (start, end) = (
            self.buf.offset(primary.start()),
            self.buf.offset(primary.end()),
        );
        let inside = session
            .stops
            .iter()
            .flat_map(|stop| &stop.ranges)
            .any(|&(stop_start, stop_end)| start >= stop_start && end <= stop_end);
        if !inside {
            self.snippets.clear();
        }
    }
}
