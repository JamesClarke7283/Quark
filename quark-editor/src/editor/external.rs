// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! Edits that come from outside the keyboard: formatters, language servers,
//! the assistant, and files that changed on disk.

use quark_protocol::{TextEdit, lang::DocChange};

use super::{Edit, Editor, Place, history::Group};
use crate::buffer::normalize_newlines;

impl Editor {
    /// Apply edits whose ranges all refer to the current document and do
    /// not overlap, as one undo step. Cursors are carried along: one inside
    /// a replaced range ends up after the inserted text, the others shift.
    pub fn apply_edits(&mut self, edits: &[TextEdit]) -> Vec<DocChange> {
        self.interrupt();
        let edits: Vec<Edit> = edits
            .iter()
            .map(|edit| {
                let (start, end) = (
                    self.buf.offset(edit.range.start),
                    self.buf.offset(edit.range.end),
                );
                Edit::new(start.min(end), start.max(end), edit.text.clone())
            })
            .collect();
        let old = self.offsets();
        let places: Vec<Place> = old
            .iter()
            .map(|&(anchor, head)| Place::span(anchor, head))
            .collect();
        let mut tx = self.begin();
        tx.trim = false;
        let mapper = self.apply(&mut tx, edits);
        self.place(&places, &mapper);
        self.commit(tx, Group::Alone)
    }

    /// Replace the whole text, for example because the file changed on
    /// disk. Only the part between the common prefix and suffix is
    /// replaced, so cursors and the undo history survive where they can.
    pub fn set_text(&mut self, text: &str) -> Vec<DocChange> {
        self.interrupt();
        let new = normalize_newlines(text);
        let old = self.buf.text();
        if old == *new {
            return Vec::new();
        }
        let old_chars: Vec<char> = old.chars().collect();
        let new_chars: Vec<char> = new.chars().collect();
        let prefix = old_chars
            .iter()
            .zip(&new_chars)
            .take_while(|(a, b)| a == b)
            .count();
        let max_suffix = old_chars.len().min(new_chars.len()) - prefix;
        let suffix = old_chars
            .iter()
            .rev()
            .zip(new_chars.iter().rev())
            .take(max_suffix)
            .take_while(|(a, b)| a == b)
            .count();
        let replacement: String = new_chars[prefix..new_chars.len() - suffix].iter().collect();
        self.apply_edits_at(vec![Edit::new(
            prefix,
            old_chars.len() - suffix,
            replacement,
        )])
    }

    fn apply_edits_at(&mut self, edits: Vec<Edit>) -> Vec<DocChange> {
        let old = self.offsets();
        let places: Vec<Place> = old
            .iter()
            .map(|&(anchor, head)| Place::span(anchor, head))
            .collect();
        let mut tx = self.begin();
        tx.trim = false;
        let mapper = self.apply(&mut tx, edits);
        self.place(&places, &mapper);
        self.snippets.clear();
        self.commit(tx, Group::Alone)
    }
}
