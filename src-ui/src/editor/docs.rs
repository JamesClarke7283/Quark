// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! The open documents: one editing model per file, shared by every view of
//! that file, kept in step with the backend's mirror of it.

use std::collections::HashMap;

use leptos::prelude::*;
use quark_editor::{EditOptions, Editor, detect_indentation};
use quark_protocol::{
    ErrorKind, Language,
    fs::{Eol, FileKind},
    git::{BlameLine, LineChange},
    lang::{DocChange, DocOpen},
};
use quark_syntax::Highlighter;
use quark_ui_kit::{prelude::*, state::ActiveDocument, util::sleep};

use super::{inlay::Inlays, render::Grid};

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
}

impl Doc {
    fn tab(&self) -> u32 {
        u32::from(self.options.tab_size)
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
            (
                doc.path.clone(),
                doc.editor.version(),
                doc.editor.is_dirty(),
            )
        });
        let Some((path, version, dirty)) = sync else {
            return;
        };
        let tab = app.tabs.with_untracked(|tabs| {
            tabs.iter()
                .find(|tab| matches!(&tab.kind, TabKind::File { path: open } if *open == path))
                .map(|tab| tab.id)
        });
        if let Some(tab) = tab {
            app.set_dirty(tab, dirty);
        }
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
                    let tab = app.tabs.with_untracked(|tabs| {
                        tabs.iter().find(|tab| matches!(&tab.kind, TabKind::File { path: open } if *open == path)).map(|tab| tab.id)
                    });
                    if let Some(tab) = tab {
                        app.set_dirty(tab, !clean);
                    }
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
