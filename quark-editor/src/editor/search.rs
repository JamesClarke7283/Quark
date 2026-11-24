// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! Find and replace, and the "add next occurrence" family of commands.

use quark_protocol::{Range, lang::DocChange};

use super::{Edit, Editor, Place, history::Group};
use crate::{FindQuery, Selection, chars::is_word_char, find};

/// An "add next occurrence" session: what is being looked for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Occurrence {
    text: String,
    /// Set when the session started from a caret: only whole words match.
    whole_word: bool,
}

impl Editor {
    /// All matches of `query` in document order, at most `limit`.
    ///
    /// An empty pattern has no matches; an invalid regular expression is an
    /// error whose message can be shown as is.
    pub fn find(&self, query: &FindQuery, limit: usize) -> Result<Vec<Range>, String> {
        let Some(regex) = find::compile(query)? else {
            return Ok(Vec::new());
        };
        let text = self.buf.text();
        Ok(find::matches(&regex, &text, limit)
            .into_iter()
            .map(|(start, end)| Range::new(self.buf.pos(start), self.buf.pos(end)))
            .collect())
    }

    /// Replace one match, as returned by [`Editor::find`]. Does nothing when
    /// `range` no longer holds a match.
    pub fn replace_match(
        &mut self,
        query: &FindQuery,
        range: Range,
        replacement: &str,
    ) -> Result<Vec<DocChange>, String> {
        let Some(regex) = find::compile(query)? else {
            return Ok(Vec::new());
        };
        self.interrupt();
        let (start, end) = (self.buf.offset(range.start), self.buf.offset(range.end));
        let matched = self.buf.string(start.min(end), start.max(end));
        let whole = regex
            .find(&matched)
            .is_some_and(|found| found.start() == 0 && found.end() == matched.len());
        if !whole || matched.is_empty() {
            return Ok(Vec::new());
        }
        let text = find::expand(&regex, query, &matched, replacement);
        Ok(self.edit(
            vec![Edit::new(start, end, text)],
            &[Place::after(end)],
            Group::Alone,
        ))
    }

    /// Replace every match; returns how many there were and the changes.
    pub fn replace_all(
        &mut self,
        query: &FindQuery,
        replacement: &str,
    ) -> Result<(usize, Vec<DocChange>), String> {
        let Some(regex) = find::compile(query)? else {
            return Ok((0, Vec::new()));
        };
        self.interrupt();
        let text = self.buf.text();
        let found = find::matches(&regex, &text, usize::MAX);
        let edits: Vec<Edit> = found
            .iter()
            .map(|&(start, end)| {
                let matched = self.buf.string(start, end);
                Edit::new(
                    start,
                    end,
                    find::expand(&regex, query, &matched, replacement),
                )
            })
            .collect();
        let old = self.offsets();
        let places: Vec<Place> = old
            .iter()
            .map(|&(anchor, head)| Place::span(anchor, head))
            .collect();
        let count = edits.len();
        Ok((count, self.edit(edits, &places, Group::Alone)))
    }

    /// Whether `start..end` is delimited by non-word characters.
    fn is_whole_word(&self, start: usize, end: usize) -> bool {
        let before = self.buf.char_before(start).is_some_and(is_word_char);
        let after = self.buf.char_at(end).is_some_and(is_word_char);
        !before && !after
    }

    /// Every occurrence of `needle` as char-offset ranges.
    fn occurrences(&self, needle: &str, whole_word: bool) -> Vec<(usize, usize)> {
        if needle.is_empty() {
            return Vec::new();
        }
        let text = self.buf.text();
        let needle_chars = needle.chars().count();
        let mut out = Vec::new();
        let mut chars = 0usize;
        let mut byte = 0usize;
        for (index, _) in text.match_indices(needle) {
            if index < byte {
                continue;
            }
            chars += text[byte..index].chars().count();
            let start = chars;
            chars += needle_chars;
            byte = index + needle.len();
            if !whole_word || self.is_whole_word(start, start + needle_chars) {
                out.push((start, start + needle_chars));
            }
        }
        out
    }

    /// Ctrl+D. With carets: select the words under them. With a selection:
    /// add the next occurrence of the selected text, wrapping around.
    pub(super) fn add_next_occurrence(&mut self) {
        if self.selections.iter().all(Selection::is_empty) {
            let mut list = Vec::new();
            for &sel in &self.selections {
                let offset = self.buf.offset(sel.head);
                match self.word_range_at(offset) {
                    Some((start, end)) => list.push((start, end)),
                    None => list.push((offset, offset)),
                }
            }
            let primary = self.primary_index();
            let word = list
                .get(primary)
                .map(|&(start, end)| self.buf.string(start, end))
                .unwrap_or_default();
            self.set_offsets(list, primary);
            self.occurrence = (!word.is_empty()).then_some(Occurrence {
                text: word,
                whole_word: true,
            });
            return;
        }
        let primary = self.primary();
        let needle = self.slice(primary.range());
        if needle.is_empty() || needle.contains('\n') {
            return;
        }
        let whole_word = self
            .occurrence
            .as_ref()
            .is_some_and(|session| session.whole_word && session.text == needle);
        let taken = self.offsets();
        let is_taken = |range: &(usize, usize)| {
            taken
                .iter()
                .any(|&(anchor, head)| (anchor.min(head), anchor.max(head)) == *range)
        };
        let all = self.occurrences(&needle, whole_word);
        // The first free occurrence after the last selection, else from the top.
        let after = taken
            .iter()
            .map(|&(anchor, head)| anchor.max(head))
            .max()
            .unwrap_or(0);
        let next = all
            .iter()
            .find(|range| range.0 >= after && !is_taken(range))
            .or_else(|| all.iter().find(|range| !is_taken(range)))
            .copied();
        if let Some(range) = next {
            let mut list = taken;
            list.push(range);
            let index = list.len() - 1;
            self.set_offsets(list, index);
            self.occurrence = Some(Occurrence {
                text: needle,
                whole_word,
            });
        }
    }

    /// Ctrl+Shift+L: select every occurrence of the selected text, or of
    /// the word under the caret.
    pub(super) fn select_all_occurrences(&mut self) {
        let primary = self.primary();
        let (needle, whole_word, origin) = if primary.is_empty() {
            let offset = self.buf.offset(primary.head);
            match self.word_range_at(offset) {
                Some((start, end)) => (self.buf.string(start, end), true, start),
                None => return,
            }
        } else {
            (
                self.slice(primary.range()),
                false,
                self.buf.offset(primary.start()),
            )
        };
        if needle.is_empty() || needle.contains('\n') {
            return;
        }
        let all = self.occurrences(&needle, whole_word);
        if all.is_empty() {
            return;
        }
        let index = all.iter().position(|range| range.0 == origin).unwrap_or(0);
        self.set_offsets(all, index);
    }
}
