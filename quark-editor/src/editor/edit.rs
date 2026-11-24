// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! Typing, deleting, pasting and the clipboard.

use std::cell::Cell;
use std::hash::{DefaultHasher, Hash, Hasher};

use quark_protocol::lang::DocChange;

use super::history::Group;
use super::{Edit, Editor, Mark, Place};
use crate::buffer::normalize_newlines;
use crate::chars::{CharClass, char_class, is_blank, is_word_char};
use crate::layout::{col_at_visual, indentation_of, make_indent, visual_col, visual_width};

thread_local! {
    /// Fingerprint of the text last put on the clipboard by copying or
    /// cutting whole lines without a selection. Pasting exactly that text
    /// inserts it as lines instead of at the caret. The clipboard is shared
    /// by all editors, so this is too.
    static LINE_COPY: Cell<Option<u64>> = const { Cell::new(None) };
}

fn fingerprint(text: &str) -> u64 {
    let mut hasher = DefaultHasher::new();
    text.hash(&mut hasher);
    hasher.finish()
}

/// What typing one character does at one cursor.
enum Typed {
    /// Replace the selection with the character.
    Plain,
    /// The character is already there: step over it.
    Overtype,
    /// Insert the character and its closing partner, caret between them.
    Close(char),
    /// Put the character and its partner around the selection.
    Surround(char),
    /// Replace the line's indentation, then insert the character.
    Reindent { line_start: usize, indent: String },
}

impl Editor {
    // ---- Typing --------------------------------------------------------

    pub(super) fn insert_text(&mut self, text: &str) -> Vec<DocChange> {
        let text = normalize_newlines(text);
        let old = self.offsets();
        // Automatic brackets and indentation apply to single keystrokes.
        let typed = {
            let mut chars = text.chars();
            match (chars.next(), chars.next()) {
                (Some(c), None) if c != '\n' => Some(c),
                _ => None,
            }
        };
        let mut edits = Vec::with_capacity(old.len());
        let mut places = Vec::with_capacity(old.len());
        let mut reindented = None;
        for &(anchor, head) in &old {
            let (start, end) = (anchor.min(head), anchor.max(head));
            let plan = match typed {
                Some(c) => self.typing_plan(c, start, end, &mut reindented),
                None => Typed::Plain,
            };
            match plan {
                Typed::Plain => {
                    edits.push(Edit::new(start, end, text.as_ref()));
                    places.push(Place::after(end));
                }
                Typed::Overtype => places.push(Place::before(start + 1)),
                Typed::Close(close) => {
                    let mut pair = String::from(text.as_ref());
                    pair.push(close);
                    edits.push(Edit::insert(start, pair));
                    places.push(Place::caret(Mark::before(start).plus(1)));
                }
                Typed::Surround(close) => {
                    edits.push(Edit::insert(start, text.as_ref()));
                    edits.push(Edit::insert(end, close.to_string()));
                    places.push(Place::span(anchor, head));
                }
                Typed::Reindent {
                    line_start,
                    mut indent,
                } => {
                    indent.push_str(&text);
                    edits.push(Edit::new(line_start, end, indent));
                    places.push(Place::after(end));
                }
            }
        }
        let group = match typed {
            Some(c) if old.iter().all(|&(a, h)| a == h) => Group::Typing(char_class(c)),
            _ => Group::Alone,
        };
        self.edit(edits, &places, group)
    }

    /// Decides what typing `c` does for the cursor covering `start..end`.
    fn typing_plan(
        &self,
        c: char,
        start: usize,
        end: usize,
        reindented: &mut Option<usize>,
    ) -> Typed {
        let pairs = self.language.auto_pairs;
        if self.options.auto_close_brackets {
            let closer = pairs.iter().find(|p| p.0 == c).map(|p| p.1);
            if start < end {
                return closer.map_or(Typed::Plain, Typed::Surround);
            }
            let next = self.buf.char_at(start);
            let prev = self.buf.char_before(start);
            // A quote right after a backslash is an escaped quote.
            let escaped = closer == Some(c) && prev == Some('\\');
            if !escaped && next == Some(c) && pairs.iter().any(|p| p.1 == c) {
                return Typed::Overtype;
            }
            if let Some(close) = closer
                && !escaped
                && self.may_auto_close(c, close, start, prev, next)
            {
                return Typed::Close(close);
            }
        }
        if start == end
            && self.options.auto_indent
            && let Some(plan) = self.closing_bracket_reindent(c, start, reindented)
        {
            return plan;
        }
        Typed::Plain
    }

    /// Whether typing `open` at `at` should insert `close` as well.
    fn may_auto_close(
        &self,
        open: char,
        close: char,
        at: usize,
        prev: Option<char>,
        next: Option<char>,
    ) -> bool {
        // Only in front of white space, punctuation that ends an expression
        // or a closing bracket — never in front of a word.
        let room = match next {
            None | Some('\n') => true,
            Some(n) => {
                n.is_whitespace()
                    || ";:.,=>".contains(n)
                    || self.language.brackets.iter().any(|b| b.1 == n)
                    || self
                        .language
                        .auto_pairs
                        .iter()
                        .any(|p| p.1 == n && p.0 != p.1)
            }
        };
        if !room {
            return false;
        }
        if open == close {
            // A quote after a word is an apostrophe or closes a string.
            if prev.is_some_and(is_word_char) {
                return false;
            }
            // An odd number of the same quote in front of the caret means
            // this one closes a string that is open.
            let line_start = self.buf.line_start(self.buf.line_of(at));
            let mut count = 0usize;
            let mut escaped = false;
            for c in self.buf.slice(line_start, at).chars() {
                if escaped {
                    escaped = false;
                } else if c == '\\' {
                    escaped = true;
                } else if c == open {
                    count += 1;
                }
            }
            if count % 2 == 1 {
                return false;
            }
        }
        true
    }

    /// A closing bracket typed as the first thing on a line moves the line
    /// to the indentation of the line that opened the bracket.
    fn closing_bracket_reindent(
        &self,
        c: char,
        at: usize,
        reindented: &mut Option<usize>,
    ) -> Option<Typed> {
        let &(open, close) = self
            .language
            .brackets
            .iter()
            .find(|b| b.1 == c && b.0 != b.1)?;
        let line = self.buf.line_of(at);
        // Only the first cursor on a line may re-indent it.
        if *reindented == Some(line) {
            return None;
        }
        let line_start = self.buf.line_start(line);
        if !self.buf.slice(line_start, at).chars().all(is_blank) {
            return None;
        }
        let opener = self.opener_before(line_start, open, close)?;
        let indent = {
            let text = self.buf.line_cow(self.buf.line_of(opener));
            indentation_of(&text).to_string()
        };
        *reindented = Some(line);
        if self.buf.matches(line_start, at, &indent) {
            return None;
        }
        Some(Typed::Reindent { line_start, indent })
    }

    // ---- Pasting and the clipboard --------------------------------------

    pub(super) fn paste(&mut self, text: &str) -> Vec<DocChange> {
        let text = normalize_newlines(text);
        if text.is_empty() {
            return Vec::new();
        }
        let old = self.offsets();
        let mut edits = Vec::with_capacity(old.len());
        let mut places = Vec::with_capacity(old.len());
        let carets_only = old.iter().all(|&(a, h)| a == h);
        let whole_lines =
            carets_only && text.ends_with('\n') && LINE_COPY.get() == Some(fingerprint(&text));
        if whole_lines {
            // Lines copied without a selection go above the current line.
            for &(_, head) in &old {
                let line_start = self.buf.line_start(self.buf.line_of(head));
                edits.push(Edit::insert(line_start, text.as_ref()));
                places.push(Place::after(head));
            }
        } else {
            // As many lines as cursors: one line each.
            let body = text.strip_suffix('\n').unwrap_or(&text);
            let spread = old.len() > 1 && body.split('\n').count() == old.len();
            let mut lines = body.split('\n');
            for &(anchor, head) in &old {
                let (start, end) = (anchor.min(head), anchor.max(head));
                let piece = match lines.next() {
                    Some(line) if spread => line,
                    _ => text.as_ref(),
                };
                edits.push(Edit::new(start, end, piece));
                places.push(Place::after(end));
            }
        }
        self.edit(edits, &places, Group::Alone)
    }

    /// What Ctrl+C should put on the clipboard: the selected text or, when
    /// every selection is empty, the whole current line(s) including the
    /// line break. Several selections are joined by `\n`.
    ///
    /// The editor remembers a copy of whole lines, so that pasting it back
    /// with [`Command::Paste`](crate::Command::Paste) inserts lines rather
    /// than text in the middle of one.
    pub fn copy(&self) -> String {
        let mut out = String::new();
        let line_text = |out: &mut String, line: usize| {
            let (start, end) = self.buf.line_bounds(line);
            out.extend(self.buf.slice(start, end).chunks());
        };
        if self.selections.iter().all(|s| s.is_empty()) {
            let mut last = None;
            for sel in &self.selections {
                let line = sel.head.line as usize;
                if last != Some(line) {
                    line_text(&mut out, line);
                    out.push('\n');
                }
                last = Some(line);
            }
            LINE_COPY.set(Some(fingerprint(&out)));
            return out;
        }
        // A caret among selections contributes its line, without the break.
        let mut last = None;
        let mut first = true;
        for sel in &self.selections {
            let line = sel.start().line as usize;
            let repeated = sel.is_empty() && last == Some(line);
            last = Some(line);
            if repeated {
                continue;
            }
            if !first {
                out.push('\n');
            }
            first = false;
            if sel.is_empty() {
                line_text(&mut out, line);
            } else {
                let (start, end) = (self.buf.offset(sel.start()), self.buf.offset(sel.end()));
                out.extend(self.buf.slice(start, end).chunks());
            }
        }
        LINE_COPY.set(None);
        out
    }

    /// What Ctrl+X should do: returns what [`Editor::copy`] would and
    /// removes it — each selection, and the whole line of each caret.
    pub fn cut(&mut self) -> (String, Vec<DocChange>) {
        self.interrupt();
        let text = self.copy();
        let last = self.buf.last_line();
        let ranges: Vec<(usize, usize)> = self
            .offsets()
            .into_iter()
            .map(|(anchor, head)| {
                if anchor != head {
                    return (anchor.min(head), anchor.max(head));
                }
                let line = self.buf.line_of(head);
                let (start, end) = self.buf.line_bounds(line);
                if line < last {
                    (start, end + 1)
                } else {
                    // The last line takes the break in front of it along.
                    (start.saturating_sub(1), end)
                }
            })
            .collect();
        let changes = self.delete_ranges(&ranges, Group::Alone);
        self.prune_snippets();
        (text, changes)
    }

    // ---- Enter ---------------------------------------------------------

    pub(super) fn newline(&mut self) -> Vec<DocChange> {
        let targets = self
            .offsets()
            .into_iter()
            .map(|(anchor, head)| (anchor.min(head), anchor.max(head)))
            .collect();
        self.open_lines(targets)
    }

    pub(super) fn newline_below(&mut self) -> Vec<DocChange> {
        let mut targets: Vec<(usize, usize)> = Vec::with_capacity(self.selections.len());
        for sel in &self.selections {
            let end = self.buf.line_end(sel.head.line as usize);
            targets.push((end, end));
        }
        self.open_lines(targets)
    }

    pub(super) fn newline_above(&mut self) -> Vec<DocChange> {
        let mut targets: Vec<Option<usize>> = Vec::with_capacity(self.selections.len());
        for sel in &self.selections {
            // Enter at the end of the line above; the first line has none.
            let line = sel.head.line as usize;
            targets.push(line.checked_sub(1).map(|above| self.buf.line_end(above)));
        }
        if targets.iter().all(Option::is_some) {
            let targets = targets.into_iter().flatten().map(|t| (t, t)).collect();
            return self.open_lines(targets);
        }
        // With a cursor on the first line there is no line to press Enter
        // on: a plain line break goes in front of the document instead.
        let mut edits = Vec::new();
        let mut places = Vec::new();
        let mut seen = None;
        for target in targets {
            match target {
                Some(at) => {
                    let (edit, plus) = self.newline_edit(at, at);
                    places.push(Place::caret(Mark::before(at).plus(plus)));
                    if seen != Some(at) {
                        edits.push(edit);
                    }
                    seen = Some(at);
                }
                None => {
                    // The new first line takes the indentation of the old one.
                    let first = self.line(0);
                    let indent = crate::layout::indentation_of(&first).to_owned();
                    places.push(Place::caret(Mark::before(0).plus(indent.chars().count())));
                    if seen != Some(0) {
                        edits.push(Edit::insert(0, format!("{indent}\n")));
                    }
                    seen = Some(0);
                }
            }
        }
        self.edit(edits, &places, Group::Alone)
    }

    /// Presses Enter at each of `targets` (ranges to replace, ascending),
    /// once per distinct range, and puts the cursors on the new lines.
    fn open_lines(&mut self, targets: Vec<(usize, usize)>) -> Vec<DocChange> {
        let mut edits = Vec::with_capacity(targets.len());
        let mut places = Vec::with_capacity(targets.len());
        // Per cursor: the caret, and whether Enter emptied the line it was on.
        let mut noted: Vec<(Mark, bool)> = Vec::with_capacity(targets.len());
        let mut seen = None;
        for &(start, end) in &targets {
            let (edit, plus) = self.newline_edit(start, end);
            let line_start = self.buf.line_start(self.buf.line_of(start));
            let emptied = start > line_start
                && self.buf.slice(line_start, start).chars().all(is_blank)
                && (end > start || self.buf.char_at(end).is_some_and(|c| c != '\n'));
            let base = Mark::before(edit.start);
            noted.push((base, emptied));
            places.push(Place::caret(base.plus(plus)));
            if seen != Some((start, end)) {
                edits.push(edit);
            }
            seen = Some((start, end));
        }
        let mut tx = self.begin();
        let mapper = self.apply(&mut tx, edits);
        self.place(&places, &mapper);
        // Remember the lines left with nothing but indentation: the next
        // edit elsewhere cleans them up.
        if self.options.trim_auto_whitespace {
            let mut lines: Vec<u32> = Vec::new();
            for sel in &self.selections {
                lines.push(sel.head.line);
            }
            for (base, emptied) in noted {
                if emptied {
                    lines.push(self.buf.pos(base.resolve(&mapper)).line);
                }
            }
            lines.sort_unstable();
            lines.dedup();
            lines.retain(|&line| {
                let (start, end) = self.buf.line_bounds(line as usize);
                start < end && self.buf.slice(start, end).chars().all(is_blank)
            });
            self.auto_ws_lines = lines;
        }
        self.commit(tx, Group::Alone)
    }

    /// The edit Enter makes when it replaces `start..end`, and how far into
    /// the inserted text the caret goes.
    fn newline_edit(&self, start: usize, end: usize) -> (Edit, usize) {
        if !self.options.auto_indent {
            return (Edit::new(start, end, "\n"), 1);
        }
        let line_start = self.buf.line_start(self.buf.line_of(start));
        let before = self.buf.string(line_start, start);
        let indent = indentation_of(&before);
        let code = before.trim_end_matches(is_blank);
        let unit = self.unit();

        // Between a bracket pair: the closer gets a line of its own.
        let mut after = end;
        while self.buf.char_at(after).is_some_and(is_blank) {
            after += 1;
        }
        let closer = code.chars().next_back().and_then(|last| {
            self.language
                .brackets
                .iter()
                .find(|b| b.0 == last && b.0 != b.1)
                .map(|b| b.1)
        });
        if closer.is_some() && self.buf.char_at(after) == closer {
            let text = format!("\n{indent}{unit}\n{indent}");
            let plus = 1 + indent.chars().count() + unit.chars().count();
            return (Edit::new(start, after, text), plus);
        }

        let text = if self.indents_after(code) {
            format!("\n{indent}{unit}")
        } else if self.ends_block(code) {
            format!("\n{}", self.outdented(indent))
        } else {
            format!("\n{indent}")
        };
        let plus = text.chars().count();
        (Edit::new(start, end, text), plus)
    }

    /// True when a line whose code is `code` indents the line after it.
    fn indents_after(&self, code: &str) -> bool {
        self.language.indent_after.iter().any(|trigger| {
            let Some(rest) = code.strip_suffix(trigger) else {
                return false;
            };
            // A keyword must stand on its own: `do`, not `sudo`.
            let keyword = trigger.chars().next().is_some_and(is_word_char);
            !(keyword && rest.chars().next_back().is_some_and(is_word_char))
        })
    }

    /// True when a line whose code is `code` ends its block (`return …`).
    fn ends_block(&self, code: &str) -> bool {
        let code = code.trim_start();
        let end = code.find(|c: char| !is_word_char(c)).unwrap_or(code.len());
        let word = &code[..end];
        !word.is_empty() && self.language.block_end_keywords.contains(&word)
    }

    /// `indent` with one level taken off.
    fn outdented(&self, indent: &str) -> String {
        let tab = self.tab_width();
        let width = visual_width(indent, tab);
        let target = width.saturating_sub(1) / tab * tab;
        let keep = col_at_visual(indent, target, tab) as usize;
        let mut out: String = indent.chars().take(keep).collect();
        let have = visual_width(&out, tab);
        if have > target {
            // A tab straddles the target: rebuild the indentation instead.
            return make_indent(target, self.options.insert_spaces, tab);
        }
        out.push_str(&" ".repeat((target - have) as usize));
        out
    }

    // ---- Deleting ------------------------------------------------------

    /// Deletes one range per cursor (possibly empty) and leaves each cursor
    /// where its range was.
    pub(super) fn delete_ranges(
        &mut self,
        ranges: &[(usize, usize)],
        group: Group,
    ) -> Vec<DocChange> {
        let edits = ranges
            .iter()
            .filter(|r| r.0 < r.1)
            .map(|&(start, end)| Edit::delete(start, end))
            .collect();
        let places: Vec<Place> = ranges.iter().map(|&(s, _)| Place::before(s)).collect();
        self.edit(edits, &places, group)
    }

    /// One range per cursor: the selection, or what `caret` says for a caret.
    fn deletion_ranges(
        &self,
        caret: impl Fn(&Self, usize) -> (usize, usize),
    ) -> Vec<(usize, usize)> {
        self.offsets()
            .into_iter()
            .map(|(anchor, head)| {
                if anchor != head {
                    (anchor.min(head), anchor.max(head))
                } else {
                    caret(self, head)
                }
            })
            .collect()
    }

    /// How a single-step deletion merges into the undo history: by the class
    /// of what the primary caret removed. Deleting a selection or a line
    /// break is always a step of its own.
    fn deletion_group(&self, ranges: &[(usize, usize)], kind: fn(CharClass) -> Group) -> Group {
        if self.selections.iter().any(|s| !s.is_empty()) {
            return Group::Alone;
        }
        match ranges.get(self.primary) {
            Some(&(start, end)) if start < end => match self.buf.char_at(start) {
                Some(c) if c != '\n' => kind(char_class(c)),
                _ => Group::Alone,
            },
            _ => Group::Alone,
        }
    }

    pub(super) fn backspace(&mut self) -> Vec<DocChange> {
        let ranges = self.deletion_ranges(Self::backspace_range);
        let group = self.deletion_group(&ranges, Group::Backspace);
        self.delete_ranges(&ranges, group)
    }

    /// What Backspace removes in front of a caret at `at`.
    fn backspace_range(&self, at: usize) -> (usize, usize) {
        if at == 0 {
            return (0, 0);
        }
        let prev = self.buf.prev_grapheme(at);
        if prev == at {
            return (at - 1, at); // the line break
        }
        let before = self.buf.char_before(at);
        // An empty pair goes as a whole.
        if self.options.auto_close_brackets
            && let (Some(open), Some(close)) = (before, self.buf.char_at(at))
            && self.language.auto_pairs.contains(&(open, close))
        {
            return (at - 1, at + 1);
        }
        // In the indentation: back to the previous indentation stop.
        if self.options.insert_spaces && before.is_some_and(is_blank) {
            let line_start = self.buf.line_start(self.buf.line_of(at));
            let indent = self.buf.string(line_start, at);
            if indent.chars().all(is_blank) {
                let tab = self.tab_width();
                let width = visual_width(&indent, tab);
                let target = width.saturating_sub(1) / tab * tab;
                let col = col_at_visual(&indent, target, tab) as usize;
                if line_start + col < at {
                    return (line_start + col, at);
                }
            }
        }
        (prev, at)
    }

    pub(super) fn delete_forward(&mut self) -> Vec<DocChange> {
        let ranges = self.deletion_ranges(|ed, at| (at, ed.right_of(at)));
        let group = self.deletion_group(&ranges, Group::Delete);
        self.delete_ranges(&ranges, group)
    }

    pub(super) fn delete_word_left(&mut self) -> Vec<DocChange> {
        let ranges = self.deletion_ranges(|ed, at| {
            if ed.buf.prev_grapheme(at) == at {
                return (at.saturating_sub(1), at); // the line break
            }
            // Two or more spaces: only the white space goes.
            let mut space = at;
            while let Some((prev, CharClass::Space)) = ed.class_before(space) {
                space = prev;
            }
            if at - space >= 2 {
                (space, at)
            } else {
                (ed.word_start_before(at), at)
            }
        });
        self.delete_ranges(&ranges, Group::Alone)
    }

    pub(super) fn delete_word_right(&mut self) -> Vec<DocChange> {
        let ranges = self.deletion_ranges(|ed, at| {
            if ed.buf.next_grapheme(at) == at {
                // The line break, and the indentation of the line it joins.
                let mut end = (at + 1).min(ed.buf.len_chars());
                while ed.buf.char_at(end).is_some_and(is_blank) {
                    end += 1;
                }
                return (at, end);
            }
            let mut space = at;
            while let Some((next, CharClass::Space)) = ed.class_after(space) {
                space = next;
            }
            if space - at >= 2 {
                (at, space)
            } else {
                (at, ed.word_end_after(at))
            }
        });
        self.delete_ranges(&ranges, Group::Alone)
    }

    pub(super) fn delete_to_line_start(&mut self) -> Vec<DocChange> {
        let ranges: Vec<(usize, usize)> = self
            .offsets()
            .into_iter()
            .map(|(anchor, head)| {
                let (start, end) = (anchor.min(head), anchor.max(head));
                let line_start = self.buf.line_start(self.buf.line_of(start));
                if start == end && start == line_start {
                    (start.saturating_sub(1), start) // join with the line above
                } else {
                    (line_start, end)
                }
            })
            .collect();
        self.delete_ranges(&ranges, Group::Alone)
    }

    pub(super) fn delete_to_line_end(&mut self) -> Vec<DocChange> {
        let ranges = self.deletion_ranges(|ed, at| {
            let line_end = ed.buf.line_end(ed.buf.line_of(at));
            if at == line_end {
                (at, (at + 1).min(ed.buf.len_chars())) // join the line below
            } else {
                (at, line_end)
            }
        });
        self.delete_ranges(&ranges, Group::Alone)
    }

    // ---- Tab and indentation ---------------------------------------------

    pub(super) fn tab(&mut self) -> Vec<DocChange> {
        let old = self.offsets();
        let tab = self.tab_width();
        let mut edits = Vec::with_capacity(old.len());
        let mut places = Vec::with_capacity(old.len());
        let mut shifted = None;
        for (&(anchor, head), &sel) in old.iter().zip(&self.selections) {
            if sel.start().line != sel.end().line {
                let (first, last) = self.touched_lines(sel);
                self.push_shift_edits(first, last, true, &mut shifted, &mut edits);
                places.push(shift_place(anchor, head));
                continue;
            }
            let (start, end) = (anchor.min(head), anchor.max(head));
            let text = if self.options.insert_spaces {
                let line = self.buf.line_cow(sel.start().line as usize);
                let column = visual_col(&line, sel.start().col, tab);
                " ".repeat((tab - column % tab) as usize)
            } else {
                String::from("\t")
            };
            edits.push(Edit::new(start, end, text));
            places.push(Place::after(end));
        }
        self.edit(edits, &places, Group::Alone)
    }

    /// Indents or outdents every touched line by one level.
    pub(super) fn shift_lines(&mut self, indent: bool) -> Vec<DocChange> {
        let old = self.offsets();
        let mut edits = Vec::new();
        let mut places = Vec::with_capacity(old.len());
        let mut shifted = None;
        for (&(anchor, head), &sel) in old.iter().zip(&self.selections) {
            let (first, last) = self.touched_lines(sel);
            self.push_shift_edits(first, last, indent, &mut shifted, &mut edits);
            places.push(shift_place(anchor, head));
        }
        self.edit(edits, &places, Group::Alone)
    }

    /// Adds the edits that move lines `first..=last` one indentation level
    /// in or out. `shifted` is the last line already dealt with, so that a
    /// line shared by two cursors moves once.
    ///
    /// Indentation always lands on a multiple of the tab size and is
    /// rewritten in the configured style. Empty lines are not indented,
    /// unless the line is the only one touched.
    fn push_shift_edits(
        &self,
        first: usize,
        last: usize,
        indent: bool,
        shifted: &mut Option<usize>,
        edits: &mut Vec<Edit>,
    ) {
        let tab = self.tab_width();
        for line in first..=last {
            if shifted.is_some_and(|done| line <= done) {
                continue;
            }
            *shifted = Some(line);
            let (start, end) = self.buf.line_bounds(line);
            let content = self.first_non_blank(line);
            if (indent && start == end && first != last) || (!indent && content == start) {
                continue;
            }
            let current = self.buf.string(start, content);
            let width = visual_width(&current, tab);
            let width = if indent {
                (width / tab + 1) * tab
            } else {
                width.saturating_sub(1) / tab * tab
            };
            let wanted = make_indent(width, self.options.insert_spaces, tab);
            // The smallest edit keeps cursors where one expects them.
            if let Some(added) = wanted.strip_prefix(current.as_str()) {
                edits.push(Edit::insert(content, added));
            } else if current.starts_with(wanted.as_str()) {
                edits.push(Edit::delete(start + wanted.chars().count(), content));
            } else {
                edits.push(Edit::new(start, content, wanted));
            }
        }
    }

    // ---- Small transformations -------------------------------------------

    pub(super) fn transpose(&mut self) -> Vec<DocChange> {
        let old = self.offsets();
        let mut edits = Vec::new();
        let mut places = Vec::with_capacity(old.len());
        let mut busy_until = 0;
        for &(anchor, head) in &old {
            places.push(Place::span(anchor, head));
            if anchor != head {
                continue;
            }
            // At a line end the two characters in front swap; elsewhere the
            // ones on either side of the caret.
            let line_end = self.buf.line_end(self.buf.line_of(head));
            let end = if head == line_end {
                head
            } else {
                self.right_of(head)
            };
            let middle = self.left_of(end);
            let begin = self.left_of(middle);
            if begin == middle || middle == end || begin < busy_until {
                continue;
            }
            busy_until = end;
            let mut swapped = self.buf.string(middle, end);
            swapped.push_str(&self.buf.string(begin, middle));
            edits.push(Edit::new(begin, end, swapped));
            places.pop();
            places.push(Place::after(end));
        }
        self.edit(edits, &places, Group::Alone)
    }

    pub(super) fn change_case(&mut self, upper: bool) -> Vec<DocChange> {
        let old = self.offsets();
        let mut edits = Vec::new();
        let mut places = Vec::with_capacity(old.len());
        for &(anchor, head) in &old {
            let range = if anchor != head {
                Some((anchor.min(head), anchor.max(head)))
            } else {
                self.word_range_at(head)
            };
            let Some((start, end)) = range else {
                places.push(Place::after(head));
                continue;
            };
            let text = self.buf.string(start, end);
            let changed = if upper {
                text.to_uppercase()
            } else {
                text.to_lowercase()
            };
            if anchor != head {
                places.push(Place::growing(anchor, head));
            } else {
                // The caret keeps its place inside the word.
                let within = (head - start).min(changed.chars().count());
                places.push(Place::caret(Mark::before(start).plus(within)));
            }
            if changed != text {
                edits.push(Edit::new(start, end, changed));
            }
        }
        self.edit(edits, &places, Group::Alone)
    }
}

/// How a cursor follows a shift of its lines' indentation: carets and
/// selection ends move with the text, while a selection that starts in the
/// indentation keeps starting at the same column.
fn shift_place(anchor: usize, head: usize) -> Place {
    if anchor == head {
        Place::after(head)
    } else {
        Place::growing(anchor, head)
    }
}
