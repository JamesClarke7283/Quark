// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! The [`Editor`]: one document, its cursors and everything that can be done
//! to them.
//!
//! This module holds the state and the plumbing every command shares — reading
//! the text, keeping the selections sorted and merged, dispatching
//! [`Command`]s. The commands themselves live in the submodules, grouped by
//! kind.

mod brackets;
mod edit;
mod external;
mod history;
mod lines;
mod motion;
mod pointer;
mod search;
mod select;
mod snippets;
mod transact;

use quark_protocol::{Pos, Range, lang::DocChange};
use quark_syntax::LanguageConfig;

use crate::buffer::{Buffer, normalize_newlines, to_u32};
use crate::chars::{CharClass, char_class};
use crate::{Command, EditOptions, Selection};
use history::{Cursors, Group, History};
use transact::{Bias, Mapper};

pub(crate) use transact::Edit;

/// A text document with its cursors, undo history and editing behaviour: the
/// model behind one editor tab.
///
/// See the [crate documentation](crate) for the conventions all methods
/// follow.
#[derive(Debug, Clone)]
pub struct Editor {
    buf: Buffer,
    language: &'static LanguageConfig,
    options: EditOptions,

    /// Sorted by position, never overlapping, never empty.
    selections: Vec<Selection>,
    /// For each selection, the visual column vertical movement aims for.
    goals: Vec<Option<u32>>,
    /// Index of the selection to keep in view.
    primary: usize,

    version: i32,
    history: History,
    /// Lines on which Enter left nothing but indentation; the next edit
    /// elsewhere removes it.
    auto_ws_lines: Vec<u32>,
    /// The pointer gesture in progress.
    drag: Option<pointer::Drag>,
    /// The "add next occurrence" session in progress.
    occurrence: Option<search::Occurrence>,
    /// Snippets being filled in, the innermost last.
    snippets: Vec<snippets::Session>,
}

/// One end of a cursor after a batch of edits, expressed in offsets of the
/// document *before* the batch: where `at` ends up, plus `plus` chars.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Mark {
    at: usize,
    bias: Bias,
    plus: usize,
}

impl Mark {
    /// A mark that follows the text behind it.
    pub(crate) fn after(at: usize) -> Self {
        Self {
            at,
            bias: Bias::After,
            plus: 0,
        }
    }

    /// A mark that stays in front of text inserted at its position.
    pub(crate) fn before(at: usize) -> Self {
        Self {
            at,
            bias: Bias::Before,
            plus: 0,
        }
    }

    /// The same mark, `n` chars further on.
    pub(crate) fn plus(mut self, n: usize) -> Self {
        self.plus += n;
        self
    }

    fn resolve(self, mapper: &Mapper) -> usize {
        mapper.map(self.at, self.bias) + self.plus
    }
}

/// Where a cursor goes after a batch of edits.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Place {
    anchor: Mark,
    head: Mark,
}

impl Place {
    /// A caret at `mark`.
    pub(crate) fn caret(mark: Mark) -> Self {
        Self {
            anchor: mark,
            head: mark,
        }
    }

    /// A caret that follows the text behind it.
    pub(crate) fn after(at: usize) -> Self {
        Self::caret(Mark::after(at))
    }

    /// A caret that stays in front of text inserted at its position.
    pub(crate) fn before(at: usize) -> Self {
        Self::caret(Mark::before(at))
    }

    /// A selection between two marks.
    pub(crate) fn marks(anchor: Mark, head: Mark) -> Self {
        Self { anchor, head }
    }

    /// The selection `anchor..head` carried along so that it keeps covering
    /// the same text: insertions at its edges stay outside. A caret follows
    /// the text behind it.
    pub(crate) fn span(anchor: usize, head: usize) -> Self {
        match anchor.cmp(&head) {
            std::cmp::Ordering::Equal => Self::after(head),
            std::cmp::Ordering::Less => Self::marks(Mark::after(anchor), Mark::before(head)),
            std::cmp::Ordering::Greater => Self::marks(Mark::before(anchor), Mark::after(head)),
        }
    }

    /// The selection `anchor..head` carried along so that it also takes in
    /// text inserted at its edges.
    pub(crate) fn growing(anchor: usize, head: usize) -> Self {
        if anchor <= head {
            Self::marks(Mark::before(anchor), Mark::after(head))
        } else {
            Self::marks(Mark::after(anchor), Mark::before(head))
        }
    }

    fn resolve(self, mapper: &Mapper) -> (usize, usize) {
        (self.anchor.resolve(mapper), self.head.resolve(mapper))
    }
}

impl Editor {
    /// Creates an editor for `text` with a single caret at the start.
    ///
    /// Line endings are normalised to `\n`; use [`Editor::text`] as the source
    /// of truth afterwards.
    pub fn new(text: &str, language: &'static LanguageConfig, options: EditOptions) -> Self {
        Self {
            buf: Buffer::new(&normalize_newlines(text)),
            language,
            options,
            selections: vec![Selection::caret(Pos::ZERO)],
            goals: vec![None],
            primary: 0,
            version: 0,
            history: History::new(),
            auto_ws_lines: Vec::new(),
            drag: None,
            occurrence: None,
            snippets: Vec::new(),
        }
    }

    /// Switches the language whose comment markers, brackets and indentation
    /// rules the editing commands use.
    pub fn set_language(&mut self, language: &'static LanguageConfig) {
        self.language = language;
    }

    /// The language configuration in use.
    pub fn language(&self) -> &'static LanguageConfig {
        self.language
    }

    /// The editing options in use.
    pub fn options(&self) -> &EditOptions {
        &self.options
    }

    /// Replaces the editing options.
    pub fn set_options(&mut self, options: EditOptions) {
        self.options = options;
    }

    // ---- Reading -------------------------------------------------------

    /// The whole document. Linear in its size: prefer [`Editor::line`] or
    /// [`Editor::slice`] for rendering.
    pub fn text(&self) -> String {
        self.buf.text()
    }

    /// Number of lines; at least one.
    pub fn len_lines(&self) -> usize {
        self.buf.len_lines()
    }

    /// Number of `char`s, line breaks included.
    pub fn len_chars(&self) -> usize {
        self.buf.len_chars()
    }

    /// The content of `line` without its terminator; empty past the end.
    pub fn line(&self, line: usize) -> String {
        if line >= self.buf.len_lines() {
            return String::new();
        }
        self.buf.line_cow(line).into_owned()
    }

    /// Length of `line` in `char`s, without its terminator; zero past the end.
    pub fn line_len(&self, line: usize) -> u32 {
        if line >= self.buf.len_lines() {
            return 0;
        }
        to_u32(self.buf.line_len(line))
    }

    /// The text in `range` (clamped to the document).
    pub fn slice(&self, range: Range) -> String {
        let start = self.buf.offset(range.start);
        let end = self.buf.offset(range.end);
        self.buf.string(start.min(end), start.max(end))
    }

    /// `pos` moved onto the nearest position that exists in the document.
    pub fn clamp(&self, pos: Pos) -> Pos {
        self.buf.clamp(pos)
    }

    /// The position just past the last character.
    pub fn end(&self) -> Pos {
        self.buf.end_pos()
    }

    /// Increments by one for every call that changes text, undo and redo
    /// included. Starts at 0. Used as the LSP document version.
    pub fn version(&self) -> i32 {
        self.version
    }

    /// True when the text differs from what it was at the last
    /// [`Editor::mark_saved`] (or at creation).
    pub fn is_dirty(&self) -> bool {
        self.history.is_dirty()
    }

    /// Declares the current text saved. Undoing or redoing back to exactly
    /// this state makes the editor clean again.
    pub fn mark_saved(&mut self) {
        self.history.mark_saved();
    }

    /// Ends the current undo step, so that what is typed next is undone
    /// separately. The view calls this on blur or after a pause.
    pub fn break_undo_group(&mut self) {
        self.history.close_group();
    }

    /// All selections: sorted by position, never overlapping, never empty.
    pub fn selections(&self) -> &[Selection] {
        &self.selections
    }

    /// The selection to keep in view: the one most recently added or moved.
    pub fn primary(&self) -> Selection {
        self.selections
            .get(self.primary)
            .or(self.selections.last())
            .copied()
            .unwrap_or_default()
    }

    /// Index of [`Editor::primary`] in [`Editor::selections`].
    pub fn primary_index(&self) -> usize {
        self.primary.min(self.selections.len().saturating_sub(1))
    }

    /// True when there is more than one cursor.
    pub fn has_multiple_cursors(&self) -> bool {
        self.selections.len() > 1
    }

    /// The text of every non-empty selection, joined by `\n`.
    pub fn selected_text(&self) -> String {
        let mut out = String::new();
        let mut first = true;
        for sel in self.selections.iter().filter(|s| !s.is_empty()) {
            if !first {
                out.push('\n');
            }
            first = false;
            let (start, end) = (self.buf.offset(sel.start()), self.buf.offset(sel.end()));
            out.extend(self.buf.slice(start, end).chunks());
        }
        out
    }

    // ---- Commands ------------------------------------------------------

    /// Runs one command on every cursor and returns the changes it made to
    /// the text (empty for pure movement and for commands that had nothing
    /// to do).
    pub fn exec(&mut self, command: Command) -> Vec<DocChange> {
        use Command::*;
        // While a snippet is being filled in, Tab walks its tab stops.
        let command = match command {
            Tab if self.snippet_active() => NextTabstop,
            ShiftTab if self.snippet_active() => PrevTabstop,
            other => other,
        };
        if !matches!(command, Insert(_) | Backspace | Delete) {
            self.history.close_group();
        }
        if !matches!(command, AddNextOccurrence) {
            self.occurrence = None;
        }
        self.drag = None;

        let changes = match command {
            MoveLeft { extend } => self.moved(|ed| ed.move_left(extend)),
            MoveRight { extend } => self.moved(|ed| ed.move_right(extend)),
            MoveUp { extend } => self.moved(|ed| ed.move_vertically(-1, extend)),
            MoveDown { extend } => self.moved(|ed| ed.move_vertically(1, extend)),
            MoveWordLeft { extend } => self.moved(|ed| ed.move_word_left(extend)),
            MoveWordRight { extend } => self.moved(|ed| ed.move_word_right(extend)),
            MoveLineStart { extend } => self.moved(|ed| ed.move_line_start(extend)),
            MoveLineEnd { extend } => self.moved(|ed| ed.move_line_end(extend)),
            MoveDocStart { extend } => self.moved(|ed| ed.move_doc_start(extend)),
            MoveDocEnd { extend } => self.moved(|ed| ed.move_doc_end(extend)),
            MovePageUp { extend, lines } => {
                self.moved(|ed| ed.move_vertically(-i64::from(lines.max(1)), extend))
            }
            MovePageDown { extend, lines } => {
                self.moved(|ed| ed.move_vertically(i64::from(lines.max(1)), extend))
            }
            MoveToMatchingBracket { extend } => self.moved(|ed| ed.move_to_bracket(extend)),

            SelectAll => self.moved(Self::select_all),
            SelectLine => self.moved(Self::select_line),
            ExpandSelectionToWord => self.moved(Self::expand_to_word),
            AddCursorAbove => self.moved(|ed| ed.add_cursor_vertically(-1)),
            AddCursorBelow => self.moved(|ed| ed.add_cursor_vertically(1)),
            AddNextOccurrence => self.moved(Self::add_next_occurrence),
            SelectAllOccurrences => self.moved(Self::select_all_occurrences),
            CollapseSelections => self.moved(Self::collapse_selections),

            Insert(text) => self.insert_text(&text),
            Paste(text) => self.paste(&text),
            Newline => self.newline(),
            NewlineAbove => self.newline_above(),
            NewlineBelow => self.newline_below(),
            Backspace => self.backspace(),
            Delete => self.delete_forward(),
            DeleteWordLeft => self.delete_word_left(),
            DeleteWordRight => self.delete_word_right(),
            DeleteToLineStart => self.delete_to_line_start(),
            DeleteToLineEnd => self.delete_to_line_end(),
            DeleteLines => self.delete_lines(),
            Tab => self.tab(),
            ShiftTab | OutdentLines => self.shift_lines(false),
            IndentLines => self.shift_lines(true),
            ToggleLineComment => self.toggle_line_comment(),
            ToggleBlockComment => self.toggle_block_comment(),
            MoveLinesUp => self.move_lines(false),
            MoveLinesDown => self.move_lines(true),
            CopyLinesUp => self.copy_lines(false),
            CopyLinesDown => self.copy_lines(true),
            JoinLines => self.join_lines(),
            Transpose => self.transpose(),
            UppercaseSelection => self.change_case(true),
            LowercaseSelection => self.change_case(false),
            SortLinesAscending => self.sort_lines(),
            TrimTrailingWhitespace => self.trim_trailing_whitespace(),
            Undo => self.undo(),
            Redo => self.redo(),

            NextTabstop => self.moved(Self::next_tabstop),
            PrevTabstop => self.moved(Self::prev_tabstop),
        };
        self.prune_snippets();
        changes
    }

    /// Runs a command that only moves cursors.
    fn moved(&mut self, f: impl FnOnce(&mut Self)) -> Vec<DocChange> {
        f(self);
        Vec::new()
    }

    /// Housekeeping shared by everything that is not a keyboard command:
    /// pointer input, selections set from outside, external edits.
    fn interrupt(&mut self) {
        self.history.close_group();
        self.occurrence = None;
        self.drag = None;
    }

    // ---- Undo ----------------------------------------------------------

    fn undo(&mut self) -> Vec<DocChange> {
        let Some(replay) = self.history.undo() else {
            return Vec::new();
        };
        let (changes, inverse) = self.replay(&replay.steps, &replay.cursors);
        self.history.finish_undo(replay, inverse);
        changes
    }

    fn redo(&mut self) -> Vec<DocChange> {
        let Some(replay) = self.history.redo() else {
            return Vec::new();
        };
        let (changes, inverse) = self.replay(&replay.steps, &replay.cursors);
        self.history.finish_redo(replay, inverse);
        changes
    }

    /// Applies the batches of a history step, last to first, and restores
    /// the selections that go with it.
    fn replay(
        &mut self,
        steps: &[Vec<Edit>],
        cursors: &Cursors,
    ) -> (Vec<DocChange>, Vec<Vec<Edit>>) {
        let mut tx = self.begin();
        tx.trim = false;
        for step in steps.iter().rev() {
            self.apply(&mut tx, step.clone());
        }
        self.snippets.clear();
        self.restore(cursors);
        if !tx.steps.is_empty() {
            self.version = self.version.wrapping_add(1);
        }
        (tx.changes, tx.steps)
    }

    // ---- Selections ----------------------------------------------------

    /// A snapshot of the selections, for the undo history.
    fn cursors(&self) -> Cursors {
        Cursors {
            selections: self.selections.clone(),
            primary: self.primary,
        }
    }

    /// Puts a snapshot back.
    fn restore(&mut self, cursors: &Cursors) {
        let list = cursors.selections.iter().map(|&sel| (sel, None)).collect();
        self.install(list, cursors.primary);
    }

    /// Replaces all cursors. The list is clamped to the document, sorted and
    /// merged where cursors touch; `primary` indexes into `list` as given.
    ///
    /// Two selections merge when they overlap; a caret also merges with a
    /// selection or caret it merely touches.
    fn install(&mut self, list: Vec<(Selection, Option<u32>)>, primary: usize) {
        struct Cursor {
            sel: Selection,
            goal: Option<u32>,
            primary: bool,
        }
        let primary = primary.min(list.len().saturating_sub(1));
        let mut cursors: Vec<Cursor> = list
            .into_iter()
            .enumerate()
            .map(|(i, (sel, goal))| Cursor {
                sel: Selection::new(self.buf.clamp(sel.anchor), self.buf.clamp(sel.head)),
                goal,
                primary: i == primary,
            })
            .collect();
        if cursors.is_empty() {
            cursors.push(Cursor {
                sel: Selection::caret(Pos::ZERO),
                goal: None,
                primary: true,
            });
        }
        if !cursors.is_sorted_by_key(|c| (c.sel.start(), c.sel.end())) {
            cursors.sort_by_key(|c| (c.sel.start(), c.sel.end()));
        }

        let mut merged: Vec<Cursor> = Vec::with_capacity(cursors.len());
        for cursor in cursors {
            let Some(last) = merged.last_mut() else {
                merged.push(cursor);
                continue;
            };
            let touching_is_fine = !last.sel.is_empty() && !cursor.sel.is_empty();
            let collide = if touching_is_fine {
                cursor.sel.start() < last.sel.end()
            } else {
                cursor.sel.start() <= last.sel.end()
            };
            if !collide {
                merged.push(cursor);
                continue;
            }
            let start = last.sel.start();
            let end = last.sel.end().max(cursor.sel.end());
            // The primary cursor decides which way the union points; failing
            // that, whichever of the two has a direction to give.
            let (winner, loser) = if cursor.primary {
                (&cursor, &*last)
            } else {
                (&*last, &cursor)
            };
            let reversed = if winner.sel.is_empty() {
                loser.sel.is_reversed()
            } else {
                winner.sel.is_reversed()
            };
            let goal = winner.goal;
            last.sel = if reversed {
                Selection::new(end, start)
            } else {
                Selection::new(start, end)
            };
            last.goal = goal;
            last.primary |= cursor.primary;
        }

        self.primary = merged.iter().position(|c| c.primary).unwrap_or(0);
        self.selections.clear();
        self.goals.clear();
        for cursor in merged {
            self.selections.push(cursor.sel);
            self.goals.push(cursor.goal);
        }
    }

    /// Replaces all cursors with selections given as `(anchor, head)` char
    /// offsets.
    fn set_offsets(&mut self, list: Vec<(usize, usize)>, primary: usize) {
        let list = list
            .into_iter()
            .map(|(anchor, head)| {
                (
                    Selection::new(self.buf.pos(anchor), self.buf.pos(head)),
                    None,
                )
            })
            .collect();
        self.install(list, primary);
    }

    /// Every selection as `(anchor, head)` char offsets.
    fn offsets(&self) -> Vec<(usize, usize)> {
        self.selections
            .iter()
            .map(|s| (self.buf.offset(s.anchor), self.buf.offset(s.head)))
            .collect()
    }

    /// Sets the cursors after a batch of edits: one [`Place`] per cursor, in
    /// the order the cursors had before.
    fn place(&mut self, places: &[Place], mapper: &Mapper) {
        let list = places.iter().map(|p| p.resolve(mapper)).collect();
        self.set_offsets(list, self.primary);
    }

    /// Carries selections given in old offsets through a batch of edits:
    /// every selection keeps covering the text it covered, carets follow the
    /// text behind them.
    fn carry(&mut self, old: &[(usize, usize)], mapper: &Mapper) {
        let places: Vec<Place> = old.iter().map(|&(a, h)| Place::span(a, h)).collect();
        self.place(&places, mapper);
    }

    /// Applies `edits` as one undo step and places the cursors.
    fn edit(&mut self, edits: Vec<Edit>, places: &[Place], group: Group) -> Vec<DocChange> {
        let mut tx = self.begin();
        let mapper = self.apply(&mut tx, edits);
        self.place(places, &mapper);
        self.commit(tx, group)
    }

    // ---- Small helpers shared by the command modules -------------------

    /// One level of indentation.
    fn unit(&self) -> String {
        crate::layout::indent_unit(self.options.insert_spaces, self.tab_width())
    }

    /// The tab size, never zero.
    fn tab_width(&self) -> u32 {
        u32::from(self.options.tab_size.max(1))
    }

    /// The grapheme cluster in front of `offset` on its line: where it starts
    /// and the class of its first character.
    fn class_before(&self, offset: usize) -> Option<(usize, CharClass)> {
        let prev = self.buf.prev_grapheme(offset);
        if prev == offset {
            return None;
        }
        Some((prev, char_class(self.buf.char_at(prev)?)))
    }

    /// The grapheme cluster behind `offset` on its line: where it ends and
    /// the class of its first character.
    fn class_after(&self, offset: usize) -> Option<(usize, CharClass)> {
        let next = self.buf.next_grapheme(offset);
        if next == offset {
            return None;
        }
        Some((next, char_class(self.buf.char_at(offset)?)))
    }

    /// Offset of the first character of `line` that is not a space or tab
    /// (the end of the line when there is none).
    fn first_non_blank(&self, line: usize) -> usize {
        let (start, end) = self.buf.line_bounds(line);
        let blanks = self
            .buf
            .slice(start, end)
            .chars()
            .take_while(|&c| crate::chars::is_blank(c))
            .count();
        start + blanks
    }

    /// The lines a selection touches: from its first line to its last,
    /// leaving out the last when the selection merely ends at its start.
    fn touched_lines(&self, sel: Selection) -> (usize, usize) {
        let (start, end) = (sel.start(), sel.end());
        let first = start.line as usize;
        let mut last = end.line as usize;
        if last > first && end.col == 0 {
            last -= 1;
        }
        (first, last)
    }

    /// The touched lines of all cursors as ascending, disjoint blocks. With
    /// `join_adjacent`, blocks that follow each other without a gap are
    /// merged too.
    fn line_blocks(&self, join_adjacent: bool) -> Vec<(usize, usize)> {
        let mut blocks: Vec<(usize, usize)> = Vec::new();
        for &sel in &self.selections {
            let (first, last) = self.touched_lines(sel);
            match blocks.last_mut() {
                Some(block) if first <= block.1 + usize::from(join_adjacent) => {
                    block.1 = block.1.max(last);
                }
                _ => blocks.push((first, last)),
            }
        }
        blocks
    }
}
