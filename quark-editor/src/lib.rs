// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! The text-editing model behind Quark: buffer, cursors, edits, history and search.
//!
//! This crate is the part of a code editor that can be tested without a
//! screen. An [`Editor`] owns the text of one document, its cursors and
//! selections, the undo history and any snippet being filled in; a view feeds
//! it [`Command`]s and pointer events and draws what it reads back. There is
//! no DOM, no I/O, no clock and no thread in here, and it compiles for
//! `wasm32-unknown-unknown` as well as natively.
//!
//! # Conventions
//!
//! * Positions are [`Pos`]: zero-based line and column, the column counting
//!   `char`s. Everything coming from outside is clamped; nothing panics.
//! * Text is stored with `\n` line endings only. Whatever enters the document
//!   — at construction, by typing, pasting or an external edit — has `\r\n`
//!   and lone `\r` converted to `\n`. A document always has at least one line.
//! * Every method that can modify text returns the [`DocChange`]s it made,
//!   **with sequential semantics**: each change's range refers to the document
//!   as it is after the previous changes of the same list, so applying them in
//!   order to the old text gives the new text. This is the shape of an LSP
//!   `textDocument/didChange` notification. An operation that changed nothing
//!   returns an empty list.
//!
//! ```
//! use quark_editor::{Command, EditOptions, Editor, Language, config};
//!
//! let mut editor = Editor::new("fn main() {}", config(Language::Rust), EditOptions::default());
//! editor.exec(Command::MoveLineEnd { extend: false });
//! editor.exec(Command::MoveLeft { extend: false });
//! let changes = editor.exec(Command::Newline);
//! assert_eq!(editor.text(), "fn main() {\n    \n}");
//! assert_eq!(changes.len(), 1);
//! ```

mod buffer;
mod chars;
mod editor;
mod find;
mod fuzzy;
mod layout;
mod snippet;

#[cfg(test)]
mod tests;

pub use editor::Editor;
pub use fuzzy::{Match, fuzzy_match};
pub use layout::{
    Cluster, block_end, block_start, clusters, col_at_visual, detect_indentation, guide_levels,
    heads_block, indentation_of, visual_col, visual_width, wrap_rows,
};
pub use quark_protocol::{Pos, Range, TextEdit, lang::DocChange};
pub use quark_syntax::{Language, LanguageConfig, config};

/// One cursor: `head` is where the caret is, `anchor` where the selection
/// started. The two are equal for a plain caret.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct Selection {
    /// The end that stays put while the selection is extended.
    pub anchor: Pos,
    /// The end that moves: where the caret is drawn.
    pub head: Pos,
}

impl Selection {
    /// A selection from `anchor` to `head`.
    pub const fn new(anchor: Pos, head: Pos) -> Self {
        Self { anchor, head }
    }

    /// An empty selection: just a caret at `pos`.
    pub const fn caret(pos: Pos) -> Self {
        Self {
            anchor: pos,
            head: pos,
        }
    }

    /// The earlier of the two ends.
    pub fn start(&self) -> Pos {
        self.anchor.min(self.head)
    }

    /// The later of the two ends.
    pub fn end(&self) -> Pos {
        self.anchor.max(self.head)
    }

    /// The selected range, ordered.
    pub fn range(&self) -> Range {
        Range::new(self.start(), self.end())
    }

    /// True when nothing is selected.
    pub fn is_empty(&self) -> bool {
        self.anchor == self.head
    }

    /// True when the caret is at the start of the selection.
    pub fn is_reversed(&self) -> bool {
        self.head < self.anchor
    }
}

/// How the editor types: indentation style and the automatic helpers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EditOptions {
    /// Visual width of a tab, and the indentation unit when `insert_spaces`.
    /// Zero is treated as one.
    pub tab_size: u8,
    /// Indent with spaces rather than tab characters.
    pub insert_spaces: bool,
    /// Insert the closing bracket or quote when the opening one is typed,
    /// step over closers that are already there, wrap selections, and delete
    /// empty pairs together.
    pub auto_close_brackets: bool,
    /// Keep and adjust indentation on Enter and when typing a closing bracket.
    pub auto_indent: bool,
    /// Remove indentation-only lines left behind by Enter, as soon as the
    /// next edit happens somewhere else.
    pub trim_auto_whitespace: bool,
}

impl Default for EditOptions {
    /// Four spaces, with every helper switched on.
    fn default() -> Self {
        Self {
            tab_size: 4,
            insert_spaces: true,
            auto_close_brackets: true,
            auto_indent: true,
            trim_auto_whitespace: true,
        }
    }
}

/// What to search for.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct FindQuery {
    /// The text or regular expression to look for.
    pub pattern: String,
    /// Interpret `pattern` as a regular expression (Rust `regex` syntax).
    pub is_regex: bool,
    /// Distinguish upper and lower case.
    pub case_sensitive: bool,
    /// Only accept matches that are not part of a longer word.
    pub whole_word: bool,
}

/// How much a pointer gesture selects at a time, from the click count.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Granularity {
    /// Single click: individual characters.
    Char,
    /// Double click: whole words.
    Word,
    /// Triple click: whole lines.
    Line,
}

/// Everything the keyboard can ask of an [`Editor`]; run with
/// [`Editor::exec`].
///
/// Every command acts on all cursors, each independently; cursors that end up
/// touching are merged.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    // ---- Movement: `extend` keeps the anchor (Shift held) ----
    /// One grapheme cluster left; a selection collapses to its start instead.
    MoveLeft { extend: bool },
    /// One grapheme cluster right; a selection collapses to its end instead.
    MoveRight { extend: bool },
    /// One line up, keeping the goal visual column across short lines.
    MoveUp { extend: bool },
    /// One line down, keeping the goal visual column across short lines.
    MoveDown { extend: bool },
    /// To the start of the previous word.
    MoveWordLeft { extend: bool },
    /// To the end of the next word.
    MoveWordRight { extend: bool },
    /// "Smart home": to the first non-blank character, or to column 0 when
    /// already there.
    MoveLineStart { extend: bool },
    /// To the end of the line.
    MoveLineEnd { extend: bool },
    /// To the start of the document.
    MoveDocStart { extend: bool },
    /// To the end of the document.
    MoveDocEnd { extend: bool },
    /// `lines` lines up (the view passes the number of visible lines).
    MovePageUp { extend: bool, lines: u32 },
    /// `lines` lines down.
    MovePageDown { extend: bool, lines: u32 },
    /// To the partner of the bracket next to the caret, or to the closing
    /// bracket of the enclosing pair.
    MoveToMatchingBracket { extend: bool },

    // ---- Selection ----
    /// Select the whole document.
    SelectAll,
    /// Select the current line(s) including the line break; repeat to add
    /// the next line.
    SelectLine,
    /// Select the word under each caret.
    ExpandSelectionToWord,
    /// Add a cursor on the line above each cursor, at the goal column.
    AddCursorAbove,
    /// Add a cursor on the line below each cursor, at the goal column.
    AddCursorBelow,
    /// Ctrl+D: with a caret, select the word under it; otherwise also select
    /// the next occurrence of the selected text, wrapping around.
    AddNextOccurrence,
    /// Ctrl+Shift+L: select every occurrence of the selected text or word.
    SelectAllOccurrences,
    /// Escape: leave a snippet, keep only the primary cursor and collapse its
    /// selection to the caret.
    CollapseSelections,
    /// Select the next larger thing around each selection: word, quoted
    /// text, brackets, line, paragraph, document.
    GrowSelection,
    /// Take back the last [`Command::GrowSelection`].
    ShrinkSelection,

    // ---- Editing ----
    /// Typed text: replaces each selection, with automatic brackets and
    /// indentation when the text is a single character.
    Insert(String),
    /// Pasted text: replaces each selection; spreads one line per cursor when
    /// the counts match; a line copied without a selection goes above the
    /// current line.
    Paste(String),
    /// Enter.
    Newline,
    /// Ctrl+Shift+Enter: open a line above the current one.
    NewlineAbove,
    /// Ctrl+Enter: open a line below the current one.
    NewlineBelow,
    /// Delete the selection, an empty bracket pair, one indentation step or
    /// one grapheme cluster to the left.
    Backspace,
    /// Delete the selection or one grapheme cluster to the right.
    Delete,
    /// Delete back to the start of the previous word.
    DeleteWordLeft,
    /// Delete up to the end of the next word.
    DeleteWordRight,
    /// Delete from the start of the line to the caret.
    DeleteToLineStart,
    /// Delete from the caret to the end of the line.
    DeleteToLineEnd,
    /// Ctrl+Shift+K: delete the touched lines entirely.
    DeleteLines,
    /// Tab: next tab stop of a snippet, or indent the lines of a multi-line
    /// selection, or insert a tab's worth of whitespace.
    Tab,
    /// Shift+Tab: previous tab stop of a snippet, or outdent the touched
    /// lines.
    ShiftTab,
    /// Indent the touched lines by one level.
    IndentLines,
    /// Outdent the touched lines by one level.
    OutdentLines,
    /// Comment the touched lines out, or back in when all of them are
    /// commented.
    ToggleLineComment,
    /// Wrap each selection in a block comment, or remove the one around it.
    ToggleBlockComment,
    /// Move the touched lines one line up.
    MoveLinesUp,
    /// Move the touched lines one line down.
    MoveLinesDown,
    /// Duplicate the touched lines, leaving the cursors on the upper copy.
    CopyLinesUp,
    /// Duplicate the touched lines, moving the cursors to the lower copy.
    CopyLinesDown,
    /// Join the next line (or all selected lines) onto the current one.
    JoinLines,
    /// Swap the characters around each caret.
    Transpose,
    /// Upper-case each selection, or the word under each caret.
    UppercaseSelection,
    /// Lower-case each selection, or the word under each caret.
    LowercaseSelection,
    /// Sort the selected lines, or all lines when nothing is selected.
    SortLinesAscending,
    /// Remove trailing spaces and tabs from every line.
    TrimTrailingWhitespace,
    /// Undo the last step, restoring text and selections.
    Undo,
    /// Redo the step that was last undone.
    Redo,

    // ---- Snippets ----
    /// Go to the next tab stop of the active snippet.
    NextTabstop,
    /// Go to the previous tab stop of the active snippet.
    PrevTabstop,
}
