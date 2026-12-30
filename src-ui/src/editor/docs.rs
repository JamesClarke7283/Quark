// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! The open documents: one editing model per file, shared by every view of
//! that file, kept in step with the backend's mirror of it.

use std::collections::HashMap;

use leptos::prelude::*;
use quark_editor::{EditOptions, Editor, detect_indentation};
use quark_protocol::{
    ErrorKind, Language, Pos,
    fs::{Eol, FileKind},
    git::{BlameLine, LineChange},
    lang::{DocChange, DocOpen},
};
use quark_syntax::{Highlighter, TokenKind};
use quark_ui_kit::{prelude::*, state::ActiveDocument, util::sleep};

use super::{
    inlay::{Inlay, Inlays},
    render::Grid,
    rows::{Fold, LineWrap, Rows},
};

/// What a file tab shows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Load {
    Loading,
    /// The text is in the model.
    Text,
    Image,
    /// Not text and not an image: why, in a sentence.
    Unsupported(String),
    Failed(String),
}

/// The editing state of one file.
pub struct Doc {
    pub path: String,
    pub editor: Editor,
    pub highlighter: Highlighter,
    pub language: Language,
    pub eol: Eol,
    pub encoding: String,
    pub bom: bool,
    pub options: EditOptions,
    /// Scroll position, remembered while the tab is in the background.
    pub scroll: (f64, f64),
    /// Lines that differ from the committed version, for the gutter.
    pub changes: Vec<LineChange>,
    /// What the language tools write between the characters.
    pub inlays: Inlays,
    /// Who last changed each line, when that has been asked for: one entry
    /// per line. `None` stands for a line with changes that are in no
    /// commit yet.
    pub blame: Vec<Option<BlameLine>>,
    /// Which rows of the view the lines take: folded blocks, wrapped lines.
    pub rows: Rows,
    /// "Toggle word wrap" for this file alone, against what the settings
    /// say for files of its kind.
    pub wrap_override: Option<bool>,
}

/// The things on a line from left to right, each with the cells it takes
/// and whether a row may end after it: its characters, and the hints drawn
/// between them.
fn units(text: &str, tab: u32, inlays: &[Inlay]) -> Vec<(u32, bool)> {
    let mut out = Vec::new();
    let mut col = 0u32;
    let mut next = 0usize;
    for cluster in quark_editor::clusters(text, tab) {
        while let Some(inlay) = inlays.get(next).filter(|inlay| inlay.col <= col) {
            out.push((inlay.cells, false));
            next += 1;
        }
        out.push((cluster.cells, cluster.space));
        col += cluster.chars;
    }
    out.extend(
        inlays[next.min(inlays.len())..]
            .iter()
            .map(|inlay| (inlay.cells, false)),
    );
    out
}

impl Doc {
    /// What the character before `pos` is, as far as highlighting knows.
    fn kind_before(&mut self, pos: Pos) -> Option<TokenKind> {
        let Doc {
            editor,
            highlighter,
            ..
        } = self;
        let text_of = |line: usize| (line < editor.len_lines()).then(|| editor.line(line));
        // Tokens count bytes, positions characters.
        let at: usize = editor
            .line(pos.line as usize)
            .chars()
            .take(pos.col as usize)
            .map(char::len_utf8)
            .sum();
        let at = at as u32;
        highlighter
            .tokens(pos.line as usize, &text_of)
            .into_iter()
            .find(|token| token.start < at && at <= token.end)
            .map(|token| token.kind)
    }

    /// Whether the text at `pos` is a comment, where nothing should be
    /// suggested while a sentence is typed.
    pub fn in_comment(&mut self, pos: Pos) -> bool {
        matches!(
            self.kind_before(pos),
            Some(TokenKind::Comment | TokenKind::DocComment)
        )
    }

    /// Whether the space just typed before `pos` follows the word after
    /// which only the name of a module or of something in one can come.
    pub fn wants_import(&self, pos: Pos) -> bool {
        let line = self.editor.line(pos.line as usize);
        let before: String = line.chars().take(pos.col as usize).collect();
        let words = before.trim();
        match self.language {
            Language::Rust => {
                words == "use" || (words.starts_with("pub") && words.ends_with(" use"))
            }
            Language::Python => {
                matches!(words, "from" | "import")
                    || (words.starts_with("from ")
                        && (words.ends_with(" import")
                            || (words.ends_with(',') && words.contains(" import "))))
            }
            _ => false,
        }
    }

    /// The text whose other occurrences are worth marking: what is selected
    /// within a line, or the name the cursor is on. With it, whether only
    /// whole words count.
    pub fn sought(&mut self) -> Option<(String, bool)> {
        if self.editor.has_multiple_cursors() {
            return None;
        }
        let primary = self.editor.primary();
        if !primary.is_empty() {
            let text = self.editor.slice(primary.range());
            return (text.trim().chars().count() >= 2 && !text.contains('\n'))
                .then_some((text, false));
        }
        let word = self.editor.word_at(primary.head)?;
        // Keywords are everywhere and the words of a sentence mean nothing.
        if matches!(
            self.kind_before(word.end),
            Some(
                TokenKind::Comment
                    | TokenKind::DocComment
                    | TokenKind::Keyword
                    | TokenKind::ControlKeyword
                    | TokenKind::String
                    | TokenKind::Number
            )
        ) {
            return None;
        }
        let text = self.editor.slice(word);
        text.starts_with(|c: char| c.is_alphabetic() || c == '_')
            .then_some((text, true))
    }

    fn tab(&self) -> u32 {
        u32::from(self.options.tab_size)
    }

    // ---- Rows: folded blocks and wrapped lines ---------------------------

    /// How `line` is broken into rows at `width` cells.
    fn broken(&self, line: usize, width: u32) -> LineWrap {
        let text = self.editor.line(line);
        let tab = self.tab();
        let inlays = self.inlays.of(line as u32);
        // Rows after the first are indented like the line itself, as far
        // as that leaves room for text.
        let indent =
            quark_editor::visual_width(quark_editor::indentation_of(&text), tab).min(width / 2);
        LineWrap {
            breaks: quark_editor::wrap_rows(units(&text, tab, inlays), width, indent),
            indent,
        }
    }

    /// Whether `line` certainly fits on one row of `width` cells, told
    /// without looking at its text: no character is wider than a tab or
    /// two cells.
    fn fits(&self, line: usize, width: u32) -> bool {
        let widest = self.tab().max(2);
        self.editor
            .line_len(line)
            .saturating_mul(widest)
            .saturating_add(self.inlays.width(line as u32))
            <= width
    }

    /// How `line` is broken into rows, when lines are wrapped and it takes
    /// more than one.
    pub fn wrap_of(&self, line: usize) -> Option<LineWrap> {
        let width = self.rows.wrap()?;
        if self.rows.rows_of(line) < 2 || self.fits(line, width) {
            return None;
        }
        let wrap = self.broken(line, width);
        (!wrap.breaks.is_empty()).then_some(wrap)
    }

    /// Bring the rows up to date with the text, the hints and the width.
    fn settle_rows(&mut self) {
        let mut rows = std::mem::take(&mut self.rows);
        let lines = self.editor.len_lines();
        match rows.wrap() {
            Some(width) => rows.settle(lines, |line| {
                if self.fits(line, width) {
                    1
                } else {
                    u16::try_from(self.broken(line, width).rows()).unwrap_or(u16::MAX)
                }
            }),
            None => rows.settle(lines, |_| 1),
        }
        self.rows = rows;
    }

    /// Wrap lines at `width` cells, or stop wrapping. Returns whether that
    /// changed anything.
    pub fn set_wrap(&mut self, width: Option<u32>) -> bool {
        let lines = self.editor.len_lines();
        if !self.rows.set_wrap(width, lines) {
            return false;
        }
        self.settle_rows();
        true
    }

    /// The text changed: keep the rows in step.
    fn rows_changed(&mut self, changes: &[DocChange]) {
        if self.rows.is_plain() {
            return;
        }
        for change in changes {
            let first = change.range.start.line as usize;
            let old = (change.range.end.line - change.range.start.line) as usize + 1;
            let new = change.text.matches('\n').count() + 1;
            self.rows.splice(first, old, new);
        }
        self.settle_rows();
        self.reveal_cursors();
    }

    /// The hints of these lines changed, and with them how the lines wrap.
    pub fn hints_changed(&mut self, lines: std::ops::Range<usize>) {
        if self.rows.wrap().is_some() {
            self.rows.forget(lines);
            self.settle_rows();
        }
    }

    /// The rows the document takes.
    pub fn total_rows(&self) -> u32 {
        self.rows.total(self.editor.len_lines())
    }

    /// The row and the cell within it at which a caret at `pos` stands.
    pub fn place(&self, pos: Pos) -> (u32, u32) {
        let line = pos.line as usize;
        let cell = self.column(line, pos.col);
        let row = self.rows.row_of(line);
        match self.wrap_of(line) {
            Some(wrap) => {
                let (index, x) = wrap.place(cell);
                (row + index as u32, x)
            }
            None => (row, cell),
        }
    }

    /// The position whose caret is nearest to cell `x` of `row`: the
    /// inverse of [`Doc::place`].
    pub fn pos_at(&self, row: u32, x: u32) -> Pos {
        let last = self.editor.len_lines().saturating_sub(1);
        let line = self.rows.line_at(row).min(last);
        let cell = match self.wrap_of(line) {
            Some(wrap) => {
                let index = row.saturating_sub(self.rows.row_of(line)) as usize;
                wrap.cell(index, x)
            }
            None => x,
        };
        Pos::new(line as u32, self.col_at(line, cell))
    }

    /// Where a caret at `from` lands when it moves `delta` rows, aiming
    /// for cell `goal` of its row; and the goal to keep. Past the first or
    /// the last row it goes to the very start or end of the document, as
    /// the arrow keys do.
    pub fn vertical(&self, from: Pos, goal: Option<u32>, delta: i64) -> (Pos, Option<u32>) {
        let (row, x) = self.place(from);
        let goal = goal.unwrap_or(x);
        let target = i64::from(row) + delta;
        if target < 0 || target >= i64::from(self.total_rows()) {
            let edge = if target < 0 {
                Pos::ZERO
            } else {
                self.editor.end()
            };
            // Having been at the edge already, there is nothing to return to.
            return (edge, (edge != from).then_some(goal));
        }
        (self.pos_at(target as u32, goal), Some(goal))
    }

    /// The start of the row `pos` is on, when that is not the start of its
    /// line (which Home handles by itself) and the caret is not there yet.
    pub fn row_start(&self, pos: Pos) -> Option<Pos> {
        let line = pos.line as usize;
        let wrap = self.wrap_of(line)?;
        let index = wrap.row_of(self.column(line, pos.col));
        let start = Pos::new(pos.line, self.col_at(line, wrap.start(index)));
        (index > 0 && start != pos).then_some(start)
    }

    /// The end of the row `pos` is on, when that is not the end of its
    /// line (which End handles by itself) and the caret is not there yet.
    pub fn row_end(&self, pos: Pos) -> Option<Pos> {
        let line = pos.line as usize;
        let wrap = self.wrap_of(line)?;
        let index = wrap.row_of(self.column(line, pos.col));
        if index + 1 >= wrap.rows() {
            return None;
        }
        // The caret after a row's last character is the one before the
        // next row's first, and that is where it would be drawn: the end
        // of a row is before its last character (the space, usually, that
        // the line was broken at).
        let end = Pos::new(
            pos.line,
            self.col_at(line, wrap.end(index).saturating_sub(1)),
        );
        (end != pos && end.col >= pos.col).then_some(end)
    }

    /// Where Home takes a caret: to the first character of the line that
    /// is not white space, or to the very start when it is there already.
    fn smart_home(&self, pos: Pos) -> Pos {
        let text = self.editor.line(pos.line as usize);
        let lead = quark_editor::indentation_of(&text);
        let indent = if lead.len() == text.len() {
            0
        } else {
            lead.chars().count() as u32
        };
        Pos::new(pos.line, if pos.col == indent { 0 } else { indent })
    }

    /// Run a command on the model. Where the view does not show one line
    /// per row, movement up and down, by pages, and to the start or the end
    /// of a wrapped row is worked out here, over the rows.
    pub fn exec(&mut self, command: quark_editor::Command) -> Vec<DocChange> {
        use quark_editor::Command::{
            MoveDown, MoveLineEnd, MoveLineStart, MovePageDown, MovePageUp, MoveUp,
        };
        if self.rows.is_plain() {
            return self.editor.exec(command);
        }
        let heads = |doc: &Doc| -> Vec<Pos> {
            doc.editor
                .selections()
                .iter()
                .map(|selection| selection.head)
                .collect()
        };
        let (delta, extend) = match command {
            MoveUp { extend } => (-1, extend),
            MoveDown { extend } => (1, extend),
            MovePageUp { extend, lines } => (-i64::from(lines.max(1)), extend),
            MovePageDown { extend, lines } => (i64::from(lines.max(1)), extend),
            MoveLineStart { extend }
                if heads(self)
                    .iter()
                    .any(|head| self.row_start(*head).is_some()) =>
            {
                let targets: Vec<(Pos, Option<u32>)> = heads(self)
                    .into_iter()
                    .map(|head| {
                        let start = self.row_start(head);
                        (start.unwrap_or_else(|| self.smart_home(head)), None)
                    })
                    .collect();
                self.editor.move_heads_to(extend, &targets);
                return Vec::new();
            }
            MoveLineEnd { extend }
                if heads(self).iter().any(|head| self.row_end(*head).is_some()) =>
            {
                let targets: Vec<(Pos, Option<u32>)> = heads(self)
                    .into_iter()
                    .map(|head| {
                        let end = self.row_end(head).unwrap_or_else(|| {
                            Pos::new(head.line, self.editor.line_len(head.line as usize))
                        });
                        (end, None)
                    })
                    .collect();
                self.editor.move_heads_to(extend, &targets);
                return Vec::new();
            }
            other => return self.editor.exec(other),
        };
        let targets: Vec<(Pos, Option<u32>)> = self
            .editor
            .vertical_origins(delta > 0, extend)
            .into_iter()
            .map(|(from, goal)| self.vertical(from, goal, delta))
            .collect();
        self.editor.move_heads_to(extend, &targets);
        Vec::new()
    }

    /// Whether lines of this file are wrapped, given what the settings say
    /// about files of its kind.
    pub fn wraps(&self, setting: quark_protocol::settings::WordWrap) -> bool {
        use quark_protocol::settings::WordWrap;
        self.wrap_override.unwrap_or(match setting {
            WordWrap::Off => false,
            WordWrap::On => true,
            WordWrap::Prose => matches!(self.language, Language::Markdown | Language::PlainText),
        })
    }

    // ---- Folding ---------------------------------------------------------

    fn line_text(&self) -> impl Fn(usize) -> Option<String> + '_ {
        move |line| (line < self.editor.len_lines()).then(|| self.editor.line(line))
    }

    /// Whether `line` heads a block that can be folded.
    pub fn foldable(&self, line: usize) -> bool {
        quark_editor::heads_block(&self.line_text(), line, self.tab())
    }

    /// Whether `line` heads a block that is folded.
    pub fn is_folded(&self, line: usize) -> bool {
        self.rows.fold_at(line).is_some()
    }

    /// Fold the block that `line` heads or, when it heads none, the block
    /// it is in. Returns whether anything was folded.
    pub fn fold(&mut self, line: usize) -> bool {
        let tab = self.tab();
        let found = {
            let text = self.line_text();
            let mut header = Some(line);
            // Outwards, to the first block that is not folded yet.
            loop {
                let Some(at) = header else { break None };
                match quark_editor::block_end(&text, at, tab) {
                    Some(end) if self.rows.fold_at(at).is_none() => break Some((at, end)),
                    _ => header = quark_editor::block_start(&text, at, tab),
                }
            }
        };
        let Some((start, end)) = found else {
            return false;
        };
        let lines = self.editor.len_lines();
        if !self.rows.fold(start, end, lines) {
            return false;
        }
        self.leave_hidden_lines();
        true
    }

    /// Show the block that `line` heads again or, when it heads no folded
    /// block, the folded blocks it is in.
    pub fn unfold(&mut self, line: usize) -> bool {
        let lines = self.editor.len_lines();
        self.rows.unfold(line, lines) || self.rows.reveal(&[line as u32], lines)
    }

    /// Fold the block `line` heads, or show it again.
    pub fn toggle_fold(&mut self, line: usize) -> bool {
        if self.is_folded(line) {
            self.unfold(line)
        } else if self.foldable(line) {
            self.fold(line)
        } else {
            false
        }
    }

    /// Fold every block of the document.
    pub fn fold_all(&mut self) -> bool {
        let lines = self.editor.len_lines();
        let tab = self.tab();
        let mut folds: Vec<Fold> = Vec::new();
        // The blocks that are open at the line being looked at: their
        // header line and its indentation.
        let mut open: Vec<(usize, u32)> = Vec::new();
        let mut last_text = 0usize;
        let mut close = |open: &mut Vec<(usize, u32)>, down_to: u32, last_text: usize| {
            while let Some((header, _)) = open.pop_if(|(_, indent)| *indent >= down_to) {
                if last_text > header {
                    folds.push(Fold {
                        start: header as u32,
                        end: last_text as u32,
                    });
                }
            }
        };
        for line in 0..lines {
            let text = self.editor.line(line);
            let lead = quark_editor::indentation_of(&text);
            if lead.len() == text.len() {
                continue;
            }
            let indent = quark_editor::visual_width(lead, tab);
            close(&mut open, indent, last_text);
            open.push((line, indent));
            last_text = line;
        }
        close(&mut open, 0, last_text);
        if !self.rows.set_folds(folds, lines) {
            return false;
        }
        self.leave_hidden_lines();
        true
    }

    /// Show every folded block again.
    pub fn unfold_all(&mut self) -> bool {
        let lines = self.editor.len_lines();
        self.rows.set_folds(Vec::new(), lines)
    }

    /// Cursors on lines that have just been folded away go to the line
    /// that heads the block.
    fn leave_hidden_lines(&mut self) {
        let outside = |pos: Pos| -> Pos {
            let mut line = pos.line;
            // The outermost block hiding the line.
            while let Some(fold) = self
                .rows
                .folds()
                .iter()
                .find(|fold| fold.start < line && line <= fold.end)
            {
                line = fold.start;
            }
            if line == pos.line {
                pos
            } else {
                Pos::new(line, self.editor.line_len(line as usize))
            }
        };
        let moved: Vec<quark_editor::Selection> = self
            .editor
            .selections()
            .iter()
            .map(|selection| {
                quark_editor::Selection::new(outside(selection.anchor), outside(selection.head))
            })
            .collect();
        if moved != self.editor.selections() {
            let primary = self.editor.primary_index();
            self.editor.set_selections_with_primary(moved, primary);
        }
    }

    /// Show the folded blocks a cursor has ended up in: what is being
    /// edited or looked at is never hidden.
    pub fn reveal_cursors(&mut self) -> bool {
        if self.rows.folds().is_empty() {
            return false;
        }
        let heads: Vec<u32> = self
            .editor
            .selections()
            .iter()
            .map(|selection| selection.head.line)
            .collect();
        let lines = self.editor.len_lines();
        self.rows.reveal(&heads, lines)
    }

    /// The cell at which a caret before the character at `col` of `line`
    /// stands: tabs, wide characters and inlay hints accounted for.
    pub fn column(&self, line: usize, col: u32) -> u32 {
        quark_editor::visual_col(&self.editor.line(line), col, self.tab())
            + self.inlays.before(line as u32, col)
    }

    /// The cells `line` takes, hints included.
    pub fn width(&self, line: usize) -> u32 {
        quark_editor::visual_width(&self.editor.line(line), self.tab())
            + self.inlays.width(line as u32)
    }

    /// The column whose caret is nearest to cell `cell` of `line`: the
    /// inverse of [`Doc::column`]. A place inside a hint is the hint's own
    /// column.
    pub fn col_at(&self, line: usize, cell: u32) -> u32 {
        let text = self.editor.line(line);
        let tab = self.tab();
        let mut hints = 0u32;
        for inlay in self.inlays.of(line as u32) {
            let start = quark_editor::visual_col(&text, inlay.col, tab) + hints;
            if cell <= start {
                break;
            }
            if cell < start + inlay.cells {
                return inlay.col;
            }
            hints += inlay.cells;
        }
        quark_editor::col_at_visual(&text, cell - hints, tab)
    }
}

/// A handle to a document: the model plus the signals views listen to.
#[derive(Clone, Copy)]
pub struct DocHandle {
    pub model: StoredValue<Option<Doc>, LocalStorage>,
    pub load: RwSignal<Load>,
    /// Bumped after anything changed: text, selections, decorations.
    pub rev: RwSignal<u64>,
    /// Bumped after the text changed.
    pub text_rev: RwSignal<u64>,
}

impl DocHandle {
    /// Run `f` on the model, if the text is loaded.
    pub fn with<R>(&self, f: impl FnOnce(&Doc) -> R) -> Option<R> {
        self.model.with_value(|doc| doc.as_ref().map(f))
    }

    /// Mutate the model without recording changes (selections, scroll …).
    pub fn update<R>(&self, f: impl FnOnce(&mut Doc) -> R) -> Option<R> {
        let mut result = None;
        self.model.update_value(|doc| result = doc.as_mut().map(f));
        result
    }

    pub fn touch(&self) {
        self.rev.update(|rev| *rev += 1);
    }
}

impl Grid for DocHandle {
    fn column(&self, line: usize, col: u32) -> u32 {
        self.with(|doc| doc.column(line, col)).unwrap_or(0)
    }

    fn width(&self, line: usize) -> u32 {
        self.with(|doc| doc.width(line)).unwrap_or(0)
    }

    fn row(&self, line: usize) -> u32 {
        self.with(|doc| doc.rows.row_of(line))
            .unwrap_or(line as u32)
    }

    fn hidden(&self, line: usize) -> bool {
        self.with(|doc| doc.rows.hidden(line)).unwrap_or(false)
    }

    fn wrap(&self, line: usize) -> Option<LineWrap> {
        self.with(|doc| doc.wrap_of(line)).flatten()
    }
}

/// Every open document, by path.
#[derive(Clone, Copy)]
pub struct Docs {
    app: App,
    map: StoredValue<HashMap<String, DocHandle>, LocalStorage>,
    /// Documents outlive the views that show them, so their signals belong
    /// to the application rather than to the view that opened them.
    owner: StoredValue<Owner>,
}

pub fn use_docs() -> Docs {
    expect_context::<Docs>()
}

fn edit_options(app: App, text: &str) -> EditOptions {
    app.settings.with_untracked(|settings| {
        let editor = &settings.editor;
        let detected = if editor.detect_indentation {
            detect_indentation(text)
        } else {
            None
        };
        let (insert_spaces, tab_size) = detected.unwrap_or((editor.insert_spaces, editor.tab_size));
        EditOptions {
            tab_size: tab_size.clamp(1, 16),
            insert_spaces,
            auto_close_brackets: editor.auto_close_brackets,
            auto_indent: editor.auto_indent,
            trim_auto_whitespace: true,
        }
    })
}

impl Docs {
    /// Create the store, provide it, and connect it to the shared state.
    pub fn provide(app: App) -> Docs {
        let docs = Docs {
            app,
            map: StoredValue::new_local(HashMap::new()),
            owner: StoredValue::new(Owner::current().unwrap_or_default()),
        };
        provide_context(docs);

        app.install_hooks(|hooks| {
            hooks.active_document = Callback::new(move |()| docs.active_document());
            hooks.save_all = Callback::new(move |done: Option<Callback<bool>>| {
                docs.save_all_then(done);
            });
            hooks.save = Callback::new(move |(path, done): (String, Callback<bool>)| {
                docs.save(path, Some(done))
            });
            hooks.insert = Callback::new(move |text: String| docs.insert(text));
        });

        // Documents whose tabs are gone are closed.
        Effect::new(move |_| {
            let open: Vec<String> = app.tabs.with(|tabs| {
                tabs.iter()
                    .filter_map(|tab| tab.path().map(str::to_owned))
                    .collect()
            });
            let stale: Vec<String> = docs.map.with_value(|map| {
                map.keys()
                    .filter(|path| !open.contains(path))
                    .cloned()
                    .collect()
            });
            for path in stale {
                docs.close(&path);
            }
        });

        // Files changed on disk: reload the ones without unsaved changes.
        let fs_seen = StoredValue::new(0u64);
        Effect::new(move |_| {
            let mut seen = fs_seen.get_value();
            let changed = app.fs_changed.with(|log| log.since(&mut seen));
            fs_seen.set_value(seen);
            for path in changed {
                if let Some(handle) = docs.get(&path)
                    && handle.load.get_untracked() == Load::Text
                {
                    docs.reload_from_disk(&path, handle);
                }
            }
        });

        // Editing options follow the settings.
        Effect::new(move |previous: Option<()>| {
            let (close, indent, tab_size, insert_spaces, detect) = app.settings.with(|settings| {
                (
                    settings.editor.auto_close_brackets,
                    settings.editor.auto_indent,
                    settings.editor.tab_size.clamp(1, 16),
                    settings.editor.insert_spaces,
                    settings.editor.detect_indentation,
                )
            });
            if previous.is_none() {
                return;
            }
            docs.map.with_value(|map| {
                for handle in map.values() {
                    let changed = handle.update(|doc| {
                        let detected = if detect {
                            detect_indentation(&doc.editor.text())
                        } else {
                            None
                        };
                        let (spaces, size) = detected.unwrap_or((insert_spaces, tab_size));
                        let size = size.clamp(1, 16);
                        let diff = doc.options.auto_close_brackets != close
                            || doc.options.auto_indent != indent
                            || doc.options.insert_spaces != spaces
                            || doc.options.tab_size != size;
                        doc.options.auto_close_brackets = close;
                        doc.options.auto_indent = indent;
                        doc.options.insert_spaces = spaces;
                        doc.options.tab_size = size;
                        doc.editor.set_options(doc.options.clone());
                        diff
                    });
                    if changed == Some(true) {
                        handle.touch();
                    }
                }
            });
        });

        // Git gutter change bars follow the setting.
        Effect::new(move |previous: Option<()>| {
            let gutter = app.settings.with(|settings| settings.git.gutter);
            if previous.is_none() {
                return;
            }
            docs.map.with_value(|map| {
                for (path, handle) in map {
                    if !gutter {
                        if handle.update(|doc| !std::mem::take(&mut doc.changes).is_empty())
                            == Some(true)
                        {
                            handle.touch();
                        }
                    } else if handle.load.get_untracked() == Load::Text {
                        refresh_changes(app, *handle, path.clone());
                    }
                }
            });
        });
        docs
    }

    pub fn get(&self, path: &str) -> Option<DocHandle> {
        self.map.with_value(|map| map.get(path).copied())
    }

    /// The handle for `path`, loading the file on first use.
    pub fn open(&self, path: &str) -> DocHandle {
        if let Some(handle) = self.get(path) {
            return handle;
        }
        let handle = self.owner.get_value().with(|| DocHandle {
            model: StoredValue::new_local(None),
            load: RwSignal::new(Load::Loading),
            rev: RwSignal::new(0),
            text_rev: RwSignal::new(0),
        });
        self.map.update_value(|map| {
            map.insert(path.to_owned(), handle);
        });
        let app = self.app;
        let docs = *self;
        let path = path.to_owned();
        spawn(async move {
            match api::fs_read_text(&path).await {
                Ok(file) => {
                    // The tab may have closed while the file was being read.
                    if docs
                        .get(&path)
                        .is_none_or(|current| current.rev != handle.rev)
                    {
                        return;
                    }
                    let language = Language::from_path(&path);
                    let options = edit_options(app, &file.text);
                    let editor =
                        Editor::new(&file.text, quark_syntax::config(language), options.clone());
                    let open = DocOpen {
                        path: path.clone(),
                        language,
                        version: editor.version(),
                        text: editor.text(),
                    };
                    handle.model.set_value(Some(Doc {
                        path: path.clone(),
                        editor,
                        highlighter: Highlighter::new(language),
                        language,
                        eol: file.eol,
                        encoding: file.encoding,
                        bom: file.bom,
                        options,
                        scroll: (0.0, 0.0),
                        changes: Vec::new(),
                        inlays: Inlays::default(),
                        blame: Vec::new(),
                        rows: Rows::default(),
                        wrap_override: None,
                    }));
                    handle.load.set(Load::Text);
                    handle.touch();
                    if let Err(error) = api::lang_did_open(&open).await {
                        log::debug!("lang_did_open({path}): {error}");
                    }
                    refresh_changes(app, handle, path);
                }
                Err(error) if error.kind == ErrorKind::NotText => match api::fs_stat(&path).await {
                    Ok(meta) if meta.kind == FileKind::Image => handle.load.set(Load::Image),
                    _ => handle.load.set(Load::Unsupported(error.message)),
                },
                Err(error) => handle.load.set(Load::Failed(error.message)),
            }
        });
        handle
    }

    fn close(&self, path: &str) {
        let removed = self.map.try_update_value(|map| map.remove(path)).flatten();
        if let Some(handle) = removed
            && handle.load.get_untracked() == Load::Text
        {
            let path = path.to_owned();
            spawn(async move {
                _ = api::lang_did_close(&path).await;
            });
        }
    }

    /// Record changes the model reported: re-highlight, tell the backend,
    /// update the tab's dirty mark.
    pub fn changed(&self, handle: DocHandle, changes: Vec<DocChange>) {
        if changes.is_empty() {
            handle.touch();
            return;
        }
        let app = self.app;
        let sync = handle.update(|doc| {
            for change in &changes {
                let first = change.range.start.line as usize;
                let old_lines = (change.range.end.line - change.range.start.line) as usize + 1;
                let new_lines = change.text.matches('\n').count() + 1;
                doc.highlighter.edit(first, old_lines, new_lines);
                doc.inlays.shift(change.range, &change.text);
                // The lines an edit touches are nobody's but the user's now.
                if first < doc.blame.len() {
                    let end = (first + old_lines).min(doc.blame.len());
                    doc.blame
                        .splice(first..end, std::iter::repeat_n(None, new_lines));
                }
            }
            doc.rows_changed(&changes);
            (
                doc.path.clone(),
                doc.editor.version(),
                doc.editor.is_dirty(),
            )
        });
        let Some((path, version, dirty)) = sync else {
            return;
        };
        app.set_dirty(&path, dirty);
        // Breakpoints stay on their lines as lines come and go above them.
        let last_line = handle
            .with(|doc| doc.editor.len_lines().saturating_sub(1) as u32)
            .unwrap_or(0);
        let moved = app.breakpoints.with_untracked(|all| {
            let list = all.get(&path)?;
            let mut lines: Vec<u32> = list.iter().map(|breakpoint| breakpoint.line).collect();
            for change in &changes {
                for line in &mut lines {
                    if let Some(now) =
                        quark_protocol::Range::point(quark_protocol::Pos::new(*line, 0))
                            .after_edit(change.range, &change.text)
                    {
                        *line = now.start.line;
                    }
                }
            }
            for line in &mut lines {
                *line = (*line).min(last_line);
            }
            list.iter()
                .zip(&lines)
                .any(|(breakpoint, line)| breakpoint.line != *line)
                .then_some(lines)
        });
        if let Some(lines) = moved {
            app.breakpoints.update(|all| {
                if let Some(list) = all.get_mut(&path) {
                    for (breakpoint, line) in list.iter_mut().zip(lines) {
                        breakpoint.line = line;
                    }
                    list.sort_by_key(|breakpoint| breakpoint.line);
                    list.dedup_by_key(|breakpoint| breakpoint.line);
                }
            });
        }
        // Problems stay on the text they are about until the tools have
        // looked at the new text.
        if app.diagnostics.with_untracked(|store| store.has(&path)) {
            app.diagnostics.update(|store| {
                for change in &changes {
                    store.shift(&path, change.range, &change.text);
                }
            });
        }
        handle.text_rev.update(|rev| *rev += 1);
        handle.touch();
        let change_path = path.clone();
        spawn(async move {
            if let Err(error) = api::lang_did_change(&change_path, version, &changes).await {
                log::debug!("lang_did_change({change_path}): {error}");
            }
        });
        // Gutter markers and auto-save follow a moment after typing stops.
        let stamp = handle.text_rev.get_untracked();
        let docs = *self;
        spawn(async move {
            sleep(350).await;
            if handle.text_rev.get_untracked() != stamp {
                return;
            }
            refresh_changes(app, handle, path.clone());
            let (mode, delay) = app.settings.with_untracked(|settings| {
                (
                    settings.editor.auto_save,
                    settings.editor.auto_save_delay_ms,
                )
            });
            if mode == quark_protocol::settings::AutoSave::AfterDelay {
                sleep(delay.saturating_sub(350)).await;
                if handle.text_rev.get_untracked() == stamp
                    && handle.with(|doc| doc.editor.is_dirty()) == Some(true)
                {
                    docs.save(path, None);
                }
            }
        });
    }

    /// Save one document. `done` is told whether it worked.
    pub fn save(&self, path: String, done: Option<Callback<bool>>) {
        let app = self.app;
        let docs = *self;
        let Some(handle) = self.get(&path) else {
            if let Some(done) = done {
                done.run(true);
            }
            return;
        };
        spawn(async move {
            let (format, trim, final_newline) = app.settings.with_untracked(|settings| {
                (
                    settings.editor.format_on_save,
                    settings.files.trim_trailing_whitespace,
                    settings.files.insert_final_newline,
                )
            });
            if format {
                let options = handle.with(|doc| (doc.options.tab_size, doc.options.insert_spaces));
                if let Some((tab_size, insert_spaces)) = options
                    && let Ok(edits) =
                        api::lang_format(&path, u32::from(tab_size), insert_spaces).await
                    && !edits.is_empty()
                {
                    let changes = handle
                        .update(|doc| doc.editor.apply_edits(&edits))
                        .unwrap_or_default();
                    docs.changed(handle, changes);
                }
            }
            if trim {
                let changes = handle
                    .update(|doc| {
                        doc.editor
                            .exec(quark_editor::Command::TrimTrailingWhitespace)
                    })
                    .unwrap_or_default();
                docs.changed(handle, changes);
            }
            if final_newline {
                let needs_newline = handle.with(|doc| {
                    let text = doc.editor.text();
                    if !text.is_empty() && !text.ends_with('\n') {
                        let last = doc.editor.len_lines().saturating_sub(1);
                        let col = doc.editor.line(last).chars().count() as u32;
                        Some(quark_protocol::Pos::new(last as u32, col))
                    } else {
                        None
                    }
                });
                if let Some(Some(end)) = needs_newline {
                    let edit = quark_protocol::TextEdit {
                        range: quark_protocol::Range::point(end),
                        text: "\n".to_owned(),
                    };
                    let changes = handle
                        .update(|doc| doc.editor.apply_edits(&[edit]))
                        .unwrap_or_default();
                    docs.changed(handle, changes);
                }
            }
            let snapshot = handle.with(|doc| {
                (
                    doc.editor.text(),
                    doc.eol,
                    doc.encoding.clone(),
                    doc.bom,
                    doc.editor.version(),
                )
            });
            let Some((text, eol, encoding, bom, version)) = snapshot else {
                if let Some(done) = done {
                    done.run(false);
                }
                return;
            };
            match api::fs_write_text(&path, &text, eol, &encoding, bom).await {
                Ok(_) => {
                    // Only clean if nothing was typed while saving.
                    let clean = handle
                        .update(|doc| {
                            if doc.editor.version() == version {
                                doc.editor.mark_saved();
                            }
                            !doc.editor.is_dirty()
                        })
                        .unwrap_or(true);
                    app.set_dirty(&path, !clean);
                    handle.touch();
                    _ = api::lang_did_save(&path, Some(&text)).await;
                    refresh_changes(app, handle, path.clone());
                    refresh_blame(app, handle, path.clone());
                    app.refresh_git();
                    if let Some(done) = done {
                        done.run(true);
                    }
                }
                Err(error) => {
                    app.error(
                        &format!("Could not save {}", quark_ui_kit::util::file_name(&path)),
                        &error,
                    );
                    if let Some(done) = done {
                        done.run(false);
                    }
                }
            }
        });
    }

    /// Put `text` into the focused document at its cursor, in place of the
    /// selection. False when no document is open.
    fn insert(&self, text: String) -> bool {
        let Some(handle) = self
            .app
            .active_path_untracked()
            .and_then(|path| self.get(&path))
        else {
            return false;
        };
        let Some(changes) =
            handle.update(|doc| doc.editor.exec(quark_editor::Command::Paste(text)))
        else {
            return false;
        };
        self.changed(handle, changes);
        true
    }

    /// Save a document under another name, chosen by the user, and go on
    /// editing that file. The original keeps what it has on disk.
    pub fn save_as(&self, path: String) {
        let app = self.app;
        let docs = *self;
        let Some(handle) = self.get(&path) else {
            return;
        };
        spawn(async move {
            let Ok(Some(target)) = api::dialog_save_file(&path).await else {
                return;
            };
            if target == path {
                return docs.save(path, None);
            }
            let Some((text, eol, encoding, bom)) =
                handle.with(|doc| (doc.editor.text(), doc.eol, doc.encoding.clone(), doc.bom))
            else {
                return;
            };
            match api::fs_write_text(&target, &text, eol, &encoding, bom).await {
                Ok(_) => {
                    let old = app.tabs.with_untracked(|tabs| {
                        tabs.iter()
                            .find(|tab| tab.path() == Some(path.as_str()))
                            .map(|tab| tab.id)
                    });
                    app.open_file(target, None);
                    if let Some(old) = old {
                        app.close_tab(old);
                    }
                    app.refresh_git();
                }
                Err(error) => app.error("Could not save the file", &error),
            }
        });
    }

    /// Save every document with unsaved changes.
    pub fn save_all(&self) {
        self.save_all_then(None);
    }

    /// Save every document with unsaved changes, then tell `done` whether
    /// every save succeeded.
    pub fn save_all_then(&self, done: Option<Callback<bool>>) {
        let dirty: Vec<String> = self.map.with_value(|map| {
            map.iter()
                .filter(|(_, handle)| handle.with(|doc| doc.editor.is_dirty()).unwrap_or(false))
                .map(|(path, _)| path.clone())
                .collect()
        });
        if dirty.is_empty() {
            if let Some(done) = done {
                done.run(true);
            }
            return;
        }
        let Some(done) = done else {
            for path in dirty {
                self.save(path, None);
            }
            return;
        };
        let state = std::sync::Arc::new(std::sync::Mutex::new((dirty.len(), true)));
        let owner = self.owner.get_value();
        for path in dirty {
            let state = std::sync::Arc::clone(&state);
            let each = owner.with(|| {
                Callback::new(move |ok: bool| {
                    let finished = state.lock().ok().and_then(|mut guard| {
                        guard.1 &= ok;
                        guard.0 = guard.0.saturating_sub(1);
                        (guard.0 == 0).then_some(guard.1)
                    });
                    if let Some(all_ok) = finished {
                        done.run(all_ok);
                    }
                })
            });
            self.save(path, Some(each));
        }
    }

    fn reload_from_disk(&self, path: &str, handle: DocHandle) {
        let app = self.app;
        let docs = *self;
        let path = path.to_owned();
        spawn(async move {
            let Ok(file) = api::fs_read_text(&path).await else {
                return;
            };
            let current = handle.with(|doc| (doc.editor.text(), doc.editor.is_dirty()));
            let Some((text, dirty)) = current else { return };
            if text == file.text {
                return;
            }
            if dirty {
                let name = quark_ui_kit::util::file_name(&path).to_owned();
                app.toast(
                    Toast::warning(format!(
                        "{name} changed on disk while it has unsaved changes here."
                    ))
                    .action("Load from disk", move || {
                        let path = path.clone();
                        spawn(async move {
                            if let Ok(file) = api::fs_read_text(&path).await {
                                let changes = handle
                                    .update(|doc| {
                                        let changes = doc.editor.set_text(&file.text);
                                        doc.editor.mark_saved();
                                        changes
                                    })
                                    .unwrap_or_default();
                                docs.changed(handle, changes);
                                docs.matches_disk(path, file.text);
                            }
                        });
                    }),
                );
                return;
            }
            let changes = handle
                .update(|doc| {
                    let changes = doc.editor.set_text(&file.text);
                    doc.editor.mark_saved();
                    doc.eol = file.eol;
                    changes
                })
                .unwrap_or_default();
            docs.changed(handle, changes);
            docs.matches_disk(path, file.text);
        });
    }

    /// The document was just loaded from disk again. Language tools check a
    /// project when its files are saved (`cargo check`, for one), and to
    /// them this is the same event: without it their findings about the old
    /// content would stay until the next save.
    fn matches_disk(&self, path: String, text: String) {
        spawn(async move {
            _ = api::lang_did_save(&path, Some(&text)).await;
        });
    }

    /// The focused document and its selection, for other parts of the
    /// interface (the assistant's attachments, for instance).
    fn active_document(&self) -> Option<ActiveDocument> {
        let path = self.app.active_path_untracked()?;
        let handle = self.get(&path)?;
        handle.with(|doc| {
            let primary = doc.editor.primary();
            let selection =
                (!primary.is_empty()).then(|| (primary.range(), doc.editor.slice(primary.range())));
            ActiveDocument {
                path: doc.path.clone(),
                text: doc.editor.text(),
                selection,
            }
        })
    }
}

/// Ask who last changed each line of the file, for the note beside the
/// cursor's line. The answer is about the file on disk, so it is asked for
/// when the document has no unsaved changes; edits made since are tracked
/// by the document itself.
pub fn refresh_blame(app: App, handle: DocHandle, path: String) {
    let wanted = app
        .settings
        .with_untracked(|settings| settings.git.inline_blame)
        && app.git.with_untracked(|git| git.is_repo);
    if !wanted {
        if handle.update(|doc| !std::mem::take(&mut doc.blame).is_empty()) == Some(true) {
            handle.touch();
        }
        return;
    }
    if handle.with(|doc| doc.editor.is_dirty()) != Some(false) {
        return;
    }
    let version = handle.with(|doc| doc.editor.version());
    spawn(async move {
        let lines = api::git_blame(&path).await.unwrap_or_default();
        // Typed in meanwhile: the next save asks again.
        if handle.with(|doc| doc.editor.version()) != version {
            return;
        }
        let blame: Vec<Option<BlameLine>> = lines
            .into_iter()
            .map(|line| (!line.commit.bytes().all(|digit| digit == b'0')).then_some(line))
            .collect();
        if handle.update(|doc| {
            let changed = doc.blame != blame;
            doc.blame = blame;
            changed
        }) == Some(true)
        {
            handle.touch();
        }
    });
}

/// Ask how the buffer differs from the committed file, for the gutter.
fn refresh_changes(app: App, handle: DocHandle, path: String) {
    if !app.settings.with_untracked(|settings| settings.git.gutter)
        || !app.git.with_untracked(|git| git.is_repo)
    {
        return;
    }
    let Some(text) = handle.with(|doc| doc.editor.text()) else {
        return;
    };
    spawn(async move {
        if let Ok(changes) = api::git_line_changes(&path, &text).await {
            let changed = handle.update(|doc| {
                let changed = doc.changes != changes;
                doc.changes = changes;
                changed
            });
            if changed == Some(true) {
                handle.touch();
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use quark_editor::{Command, Selection};
    use quark_protocol::settings::WordWrap;

    fn doc(text: &str, language: Language) -> Doc {
        let options = EditOptions::default();
        Doc {
            path: "/w/file".to_owned(),
            editor: Editor::new(text, quark_syntax::config(language), options.clone()),
            highlighter: Highlighter::new(language),
            language,
            eol: Eol::Lf,
            encoding: "UTF-8".to_owned(),
            bom: false,
            options,
            scroll: (0.0, 0.0),
            changes: Vec::new(),
            inlays: Inlays::default(),
            blame: Vec::new(),
            rows: Rows::default(),
            wrap_override: None,
        }
    }

    fn caret(doc: &mut Doc, line: u32, col: u32) {
        doc.editor
            .set_selections(vec![Selection::caret(Pos::new(line, col))]);
    }

    fn head(doc: &Doc) -> (u32, u32) {
        let head = doc.editor.primary().head;
        (head.line, head.col)
    }

    const CODE: &str = "fn a() {\n    if x {\n        y;\n    }\n}\n\nfn b() {\n    z;\n}\n";

    #[test]
    fn a_block_folds_from_its_header_or_from_inside() {
        let mut doc = doc(CODE, Language::Rust);
        assert!(doc.foldable(0) && doc.foldable(1) && doc.foldable(6));
        assert!(!doc.foldable(2) && !doc.foldable(4) && !doc.foldable(5));
        // From a line inside a block: the block around it, and the cursor
        // moves to the line that heads it.
        caret(&mut doc, 2, 4);
        assert!(doc.fold(2));
        assert_eq!(doc.rows.folds(), [Fold { start: 1, end: 2 }]);
        assert_eq!(head(&doc), (1, 10));
        assert_eq!(doc.total_rows(), 9);
        assert!(doc.is_folded(1) && doc.rows.hidden(2) && !doc.rows.hidden(3));
        // Again from the header: the next block out.
        assert!(doc.fold(1));
        assert_eq!(doc.rows.folds().len(), 2);
        assert_eq!(head(&doc), (0, 8));
        assert!(!doc.fold(0), "nothing further out");
        // Unfolding shows the outer block; the inner one stays folded.
        assert!(doc.unfold(0));
        assert_eq!(doc.rows.folds(), [Fold { start: 1, end: 2 }]);
        assert!(doc.toggle_fold(1));
        assert!(doc.rows.is_plain());
        assert!(!doc.toggle_fold(2), "the line heads nothing");
    }

    #[test]
    fn every_block_can_be_folded_at_once() {
        let mut doc = doc(CODE, Language::Rust);
        caret(&mut doc, 7, 2);
        assert!(doc.fold_all());
        assert_eq!(
            doc.rows.folds(),
            [
                Fold { start: 0, end: 3 },
                Fold { start: 1, end: 2 },
                Fold { start: 6, end: 7 }
            ]
        );
        // Lines 0, 4, 5, 6, 8 and the empty last one.
        assert_eq!(doc.total_rows(), 6);
        assert_eq!(head(&doc), (6, 8), "the cursor left the folded block");
        assert!(doc.unfold_all());
        assert!(doc.rows.is_plain());
        assert!(!doc.unfold_all());
    }

    #[test]
    fn the_cursor_steps_over_a_folded_block_and_what_it_enters_unfolds() {
        let mut doc = doc(CODE, Language::Rust);
        assert!(doc.fold(0));
        caret(&mut doc, 0, 3);
        doc.exec(Command::MoveDown { extend: false });
        assert_eq!(head(&doc), (4, 1), "the line after the block");
        doc.exec(Command::MoveUp { extend: false });
        assert_eq!(head(&doc), (0, 3), "and back, at the column it came from");
        // Shift+Down selects the hidden lines with the header.
        doc.exec(Command::MoveDown { extend: true });
        assert_eq!(
            doc.editor.selected_text(),
            "a() {\n    if x {\n        y;\n    }\n}"
        );
        // Walking into the block from its header shows it.
        caret(&mut doc, 0, 8);
        doc.exec(Command::MoveRight { extend: false });
        assert_eq!(head(&doc), (1, 0));
        assert!(doc.reveal_cursors());
        assert!(doc.rows.is_plain());
        // Past the last row the cursor goes to the end of the document.
        doc.fold(6);
        caret(&mut doc, 8, 0);
        doc.exec(Command::MovePageDown {
            extend: false,
            lines: 30,
        });
        assert_eq!(head(&doc), (9, 0));
        doc.exec(Command::MovePageUp {
            extend: false,
            lines: 30,
        });
        assert_eq!(head(&doc), (0, 0));
    }

    #[test]
    fn typing_keeps_the_folds_where_their_blocks_are() {
        let mut doc = doc(CODE, Language::Rust);
        doc.fold(6);
        // A line goes in above the folded block.
        caret(&mut doc, 4, 1);
        let changes = doc.exec(Command::Newline);
        doc.rows_changed(&changes);
        assert_eq!(doc.rows.folds(), [Fold { start: 7, end: 8 }]);
        // Text typed on the header line keeps the block folded.
        caret(&mut doc, 7, 2);
        let changes = doc.exec(Command::Insert("n".into()));
        doc.rows_changed(&changes);
        assert_eq!(doc.rows.folds(), [Fold { start: 7, end: 8 }]);
        // Joining the header with what it hides shows the block.
        caret(&mut doc, 7, 9);
        let changes = doc.exec(Command::Delete);
        doc.rows_changed(&changes);
        assert!(doc.rows.is_plain());
    }

    const PROSE: &str =
        "The quick brown fox jumps over the lazy dog.\n\n    An indented line that is long.\nEnd";

    #[test]
    fn prose_is_wrapped_unless_the_settings_or_the_user_say_otherwise() {
        let mut markdown = doc(PROSE, Language::Markdown);
        let mut rust = doc(CODE, Language::Rust);
        assert!(markdown.wraps(WordWrap::Prose) && !rust.wraps(WordWrap::Prose));
        assert!(markdown.wraps(WordWrap::On) && rust.wraps(WordWrap::On));
        assert!(!markdown.wraps(WordWrap::Off) && !rust.wraps(WordWrap::Off));
        // "Toggle word wrap" wins for the file it was used in.
        markdown.wrap_override = Some(false);
        rust.wrap_override = Some(true);
        assert!(!markdown.wraps(WordWrap::On) && rust.wraps(WordWrap::Off));
    }

    #[test]
    fn wrapped_lines_are_rows_one_can_walk() {
        let mut doc = doc(PROSE, Language::Markdown);
        assert!(doc.set_wrap(Some(20)));
        assert!(!doc.set_wrap(Some(20)));
        // "The quick brown fox " / "jumps over the lazy " / "dog."
        assert_eq!(doc.rows.rows_of(0), 3);
        assert_eq!(doc.rows.rows_of(1), 1);
        // "    An indented line " / "that is long." (indented by four)
        assert_eq!(doc.rows.rows_of(2), 2);
        assert_eq!(doc.total_rows(), 7);
        assert_eq!(doc.wrap_of(0).unwrap().breaks, [20, 40]);
        assert_eq!(doc.wrap_of(2).unwrap().indent, 4);
        assert!(doc.wrap_of(1).is_none() && doc.wrap_of(3).is_none());

        // Places: the row, and the cell within it.
        assert_eq!(doc.place(Pos::new(0, 4)), (0, 4));
        assert_eq!(doc.place(Pos::new(0, 20)), (1, 0));
        assert_eq!(doc.place(Pos::new(0, 43)), (2, 3));
        assert_eq!(doc.place(Pos::new(2, 21)), (5, 4), "after the indent");
        assert_eq!(doc.place(Pos::new(3, 1)), (6, 1));
        // And back.
        assert_eq!(doc.pos_at(1, 6), Pos::new(0, 26));
        assert_eq!(
            doc.pos_at(2, 30),
            Pos::new(0, 44),
            "past the end of the line"
        );
        assert_eq!(doc.pos_at(0, 30), Pos::new(0, 19), "past the end of a row");
        assert_eq!(doc.pos_at(5, 0), Pos::new(2, 21), "inside the indent");
        assert_eq!(doc.pos_at(99, 2), Pos::new(3, 2), "below the last row");

        // Down and up walk the rows and keep their column.
        caret(&mut doc, 0, 6);
        doc.exec(Command::MoveDown { extend: false });
        assert_eq!(head(&doc), (0, 26));
        doc.exec(Command::MoveDown { extend: false });
        assert_eq!(head(&doc), (0, 44), "a short row: its end");
        doc.exec(Command::MoveDown { extend: false });
        assert_eq!(head(&doc), (1, 0));
        doc.exec(Command::MoveDown { extend: false });
        assert_eq!(head(&doc), (2, 6), "the column is remembered");
        doc.exec(Command::MoveUp { extend: false });
        doc.exec(Command::MoveUp { extend: false });
        doc.exec(Command::MoveUp { extend: false });
        assert_eq!(head(&doc), (0, 26));

        // Home and End stay on the row; a second press goes on to the
        // line's own start or end.
        doc.exec(Command::MoveLineStart { extend: false });
        assert_eq!(head(&doc), (0, 20));
        doc.exec(Command::MoveLineStart { extend: false });
        assert_eq!(head(&doc), (0, 0));
        caret(&mut doc, 0, 26);
        doc.exec(Command::MoveLineEnd { extend: false });
        assert_eq!(head(&doc), (0, 39), "before the space the row ends with");
        doc.exec(Command::MoveLineEnd { extend: false });
        assert_eq!(head(&doc), (0, 44));
        // On a line that is not wrapped they are what they always were.
        caret(&mut doc, 3, 1);
        doc.exec(Command::MoveLineEnd { extend: false });
        assert_eq!(head(&doc), (3, 3));
    }

    #[test]
    fn wrapping_follows_the_text_and_the_hints() {
        let mut doc = doc("short\nshort", Language::PlainText);
        doc.set_wrap(Some(10));
        assert_eq!(doc.total_rows(), 2);
        // Typing makes the first line too long for one row.
        caret(&mut doc, 0, 5);
        let changes = doc.exec(Command::Insert(" and longer".into()));
        doc.rows_changed(&changes);
        assert_eq!(doc.rows.rows_of(0), 2);
        assert_eq!(doc.total_rows(), 3);
        // A hint takes cells too.
        doc.inlays.replace(
            1,
            2,
            &[quark_protocol::lang::InlayHint {
                pos: Pos::new(1, 5),
                label: ": a type".to_owned(),
                kind: quark_protocol::lang::InlayKind::Type,
                pad_left: false,
                pad_right: false,
            }],
        );
        doc.hints_changed(1..2);
        assert_eq!(doc.rows.rows_of(1), 2);
        // A fold hides wrapped rows like any others.
        let mut doc = self::doc("a:\n  one two three four five six\nb", Language::Yaml);
        doc.set_wrap(Some(12));
        assert_eq!(doc.total_rows(), 5);
        assert!(doc.fold(0));
        assert_eq!(doc.total_rows(), 2);
        assert_eq!(doc.place(Pos::new(2, 0)), (1, 0));
        // Without wrapping again, the fold remains.
        assert!(doc.set_wrap(None));
        assert_eq!(doc.total_rows(), 2);
    }
}
