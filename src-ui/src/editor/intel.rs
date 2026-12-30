// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! What the language tools add to the editor: completion, hover, signature
//! help, run markers, rename, code actions and references. The answers come
//! from the backend; this module asks at the right moments and shows them.

use leptos::prelude::*;
use quark_editor::fuzzy_match;
use quark_protocol::{
    FileOp, Pos, Range, Severity, WorkspaceEdit,
    lang::{CompletionItem, Diagnostic, Runnable, SignatureHelp},
};
use quark_ui_kit::{
    prelude::*,
    ui::dialog::prompt,
    util::{file_name, plural, relative_path, sleep, spawn},
};

use super::docs::{DocHandle, Docs};

/// Items shown in the completion list at most.
const MAX_SHOWN: usize = 200;

/// An open completion list.
#[derive(Clone, PartialEq)]
pub struct Completion {
    pub items: Vec<CompletionItem>,
    /// The items that match what has been typed, best first.
    pub shown: Vec<usize>,
    /// What has been typed of the word.
    pub typed: String,
    pub selected: usize,
    /// Where the word being completed starts.
    pub anchor: Pos,
    /// Where the cursor was when the server computed the items' edits.
    pub requested_at: Pos,
    /// The server has more; ask again as the user types.
    pub incomplete: bool,
}

/// What a hover popup shows, and for which stretch of the line.
#[derive(Clone, PartialEq)]
pub struct HoverCard {
    pub crate_update: Option<quark_protocol::lang::CrateUpdate>,
    pub pos: Pos,
    pub range: Option<Range>,
    pub problems: Vec<(Severity, String)>,
    pub html: String,
}

/// The editor's popups and markers.
#[derive(Clone, Copy)]
pub struct Intel {
    pub completion: RwSignal<Option<Completion>>,
    pub hover: RwSignal<Option<HoverCard>>,
    pub signature: RwSignal<Option<SignatureHelp>>,
    pub lenses: RwSignal<Vec<Runnable>>,
    serial: StoredValue<u64>,
    /// The latest item whose details were asked for.
    detail_serial: StoredValue<u64>,
    signature_serial: StoredValue<u64>,
    hover_serial: StoredValue<u64>,
    lens_serial: StoredValue<u64>,
    inlay_serial: StoredValue<u64>,
    /// What the inlay hints were last fetched for: the text's revision and
    /// the lines.
    inlay_known: StoredValue<(u64, u32, u32)>,
}

fn is_word(c: char) -> bool {
    c.is_alphanumeric() || c == '_' || c == '$'
}

/// The start of the identifier that ends at `pos`.
fn word_start(handle: DocHandle, pos: Pos) -> Pos {
    let line = handle
        .with(|doc| doc.editor.line(pos.line as usize))
        .unwrap_or_default();
    let before: Vec<char> = line.chars().take(pos.col as usize).collect();
    let start = before
        .iter()
        .rposition(|c| !is_word(*c))
        .map_or(0, |at| at + 1);
    Pos::new(pos.line, start as u32)
}

fn cursor(handle: DocHandle) -> Option<Pos> {
    handle.with(|doc| doc.editor.primary().head)
}

/// Labels accepted lately, the newest last. What was wanted a moment ago is
/// likely wanted again.
const MAX_RECENT: usize = 40;

thread_local! {
    static RECENT: std::cell::RefCell<Vec<String>> = const { std::cell::RefCell::new(Vec::new()) };
}

fn remember(label: &str) {
    RECENT.with_borrow_mut(|recent| {
        recent.retain(|known| known != label);
        recent.push(label.to_owned());
        if recent.len() > MAX_RECENT {
            recent.remove(0);
        }
    });
}

/// The items that match `typed`, best first: `recent` ones win over others
/// that match equally well, and among the rest the order in which the
/// language tools sent them (already by relevance) stays.
fn filter(items: &[CompletionItem], typed: &str, recent: &[String]) -> Vec<usize> {
    let mut ranked: Vec<(i32, usize, usize)> = items
        .iter()
        .enumerate()
        .filter_map(|(index, item)| {
            let text = item.filter_text.as_deref().unwrap_or(&item.label);
            let text = text.trim_start_matches(|c: char| !is_word(c));
            let score = fuzzy_match(text, typed)?.score;
            // With nothing typed there is no telling which one is meant,
            // and the tools know what fits here.
            let recency = if typed.is_empty() {
                0
            } else {
                recent
                    .iter()
                    .position(|label| *label == item.label)
                    .map_or(0, |at| at + 1)
            };
            Some((score, recency, index))
        })
        .collect();
    ranked.sort_by_key(|(score, recency, index)| {
        (
            std::cmp::Reverse(*score),
            std::cmp::Reverse(*recency),
            *index,
        )
    });
    ranked
        .into_iter()
        .take(MAX_SHOWN)
        .map(|(.., index)| index)
        .collect()
}

/// Whether what was just inserted leads on to more: a path or a member
/// access that is to be continued, or a call whose arguments come next.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Follow {
    Nothing,
    Complete(&'static str),
    Signature,
}

fn follow_up(text: &str, is_snippet: bool) -> Follow {
    if text.ends_with("::") {
        Follow::Complete(":")
    } else if text.ends_with('.') {
        Follow::Complete(".")
    } else if is_snippet && text.contains("($") {
        Follow::Signature
    } else {
        Follow::Nothing
    }
}

impl Intel {
    pub fn new() -> Intel {
        Intel {
            completion: RwSignal::new(None),
            hover: RwSignal::new(None),
            signature: RwSignal::new(None),
            lenses: RwSignal::new(Vec::new()),
            serial: StoredValue::new(0),
            detail_serial: StoredValue::new(0),
            signature_serial: StoredValue::new(0),
            hover_serial: StoredValue::new(0),
            lens_serial: StoredValue::new(0),
            inlay_serial: StoredValue::new(0),
            inlay_known: StoredValue::new((u64::MAX, 0, 0)),
        }
    }

    /// Close what only makes sense where the cursor was.
    pub fn dismiss(self) {
        self.serial.update_value(|serial| *serial += 1);
        self.hover_serial.update_value(|serial| *serial += 1);
        if self.completion.with_untracked(Option::is_some) {
            self.completion.set(None);
        }
        if self.hover.with_untracked(Option::is_some) {
            self.hover.set(None);
        }
    }

    /// Ask what could be typed at the cursor. `trigger` is the character
    /// that was just typed when typing it is what asks.
    pub fn complete(self, path: String, handle: DocHandle, trigger: Option<String>) {
        let Some(at) = cursor(handle) else { return };
        let ticket = self.serial.get_value() + 1;
        self.serial.set_value(ticket);
        spawn(async move {
            // A burst of typing asks once, for its last character. (The
            // edit itself needs no head start: the backend applies edits
            // and answers questions in the order they were sent.)
            sleep(20).await;
            if self.serial.get_value() != ticket {
                return;
            }
            let Ok(list) = api::lang_completions(&path, at, trigger.as_deref()).await else {
                return;
            };
            if self.serial.get_value() != ticket {
                return;
            }
            let Some(now) = cursor(handle).filter(|now| now.line == at.line && now.col >= at.col)
            else {
                return;
            };
            let anchor = word_start(handle, now);
            let typed: String = handle
                .with(|doc| doc.editor.line(now.line as usize))
                .unwrap_or_default()
                .chars()
                .skip(anchor.col as usize)
                .take((now.col - anchor.col) as usize)
                .collect();
            let shown = RECENT.with_borrow(|recent| filter(&list.items, &typed, recent));
            // A list that only repeats what is already typed is noise.
            let pointless = shown.len() == 1 && list.items[shown[0]].label == typed;
            self.completion
                .set((!shown.is_empty() && !pointless).then_some(Completion {
                    items: list.items,
                    shown,
                    typed,
                    selected: 0,
                    anchor,
                    requested_at: at,
                    incomplete: list.incomplete,
                }));
            self.describe_selected();
        });
    }

    /// Narrow the open list to what is typed now.
    pub fn refilter(self, handle: DocHandle) {
        let Some(now) = cursor(handle) else { return };
        self.completion.update(|open| {
            let Some(list) = open else { return };
            if now.line != list.anchor.line || now.col < list.anchor.col {
                *open = None;
                return;
            }
            let typed: String = handle
                .with(|doc| doc.editor.line(now.line as usize))
                .unwrap_or_default()
                .chars()
                .skip(list.anchor.col as usize)
                .take((now.col - list.anchor.col) as usize)
                .collect();
            if typed.chars().any(|c| !is_word(c)) {
                *open = None;
                return;
            }
            list.shown = RECENT.with_borrow(|recent| filter(&list.items, &typed, recent));
            list.typed = typed;
            list.selected = 0;
            if list.shown.is_empty() {
                *open = None;
            }
        });
        self.describe_selected();
    }

    /// Fetch what the server left out of the selected item — its
    /// documentation, the import it adds — once the selection rests on it.
    fn describe_selected(self) {
        let ticket = self.detail_serial.get_value() + 1;
        self.detail_serial.set_value(ticket);
        let selected = move || {
            self.completion
                .try_with_untracked(|open| {
                    let open = open.as_ref()?;
                    open.items.get(*open.shown.get(open.selected)?).cloned()
                })
                .flatten()
        };
        if selected().is_none_or(|item| item.resolve.is_none()) {
            return;
        }
        spawn(async move {
            sleep(110).await;
            if self.detail_serial.try_get_value() != Some(ticket) {
                return;
            }
            let Some(item) = selected() else { return };
            let Ok(resolved) = api::lang_resolve_completion(&item).await else {
                return;
            };
            // Tokens are never handed out twice: the item with this one is
            // the item that was asked about, wherever it is by now.
            self.completion.try_update(|open| {
                if let Some(known) = open.as_mut().and_then(|open| {
                    open.items
                        .iter_mut()
                        .find(|known| known.resolve == item.resolve)
                }) {
                    *known = resolved;
                }
            });
        });
    }

    pub fn select(self, delta: i32) {
        self.completion.update(|open| {
            if let Some(list) = open {
                let count = list.shown.len() as i32;
                list.selected = (list.selected as i32 + delta).rem_euclid(count.max(1)) as usize;
            }
        });
        self.describe_selected();
    }

    /// Insert the selected item.
    pub fn accept(self, docs: Docs, path: String, handle: DocHandle) {
        let Some(list) = self.completion.get_untracked() else {
            return;
        };
        self.completion.set(None);
        let Some(item) = list
            .shown
            .get(list.selected)
            .and_then(|index| list.items.get(*index))
            .cloned()
        else {
            return;
        };
        let Some(now) = cursor(handle) else { return };
        // The item's own range was computed at `requested_at`; shift its end
        // by whatever was typed or backspaced since so backspacing never
        // swallows characters to the right of the cursor.
        let (range, text) = match &item.edit {
            Some(edit) if edit.range.start.line == now.line => (
                completion_edit_range(edit.range, list.requested_at, now),
                edit.text.clone(),
            ),
            _ => (
                Range::new(list.anchor, now),
                item.insert_text
                    .clone()
                    .unwrap_or_else(|| item.label.clone()),
            ),
        };
        remember(&item.label);
        let changes = handle
            .update(|doc| {
                doc.editor
                    .apply_completion(range, &text, item.is_snippet, &item.additional_edits)
            })
            .unwrap_or_default();
        docs.changed(handle, changes);
        match follow_up(&text, item.is_snippet) {
            Follow::Complete(trigger) => {
                self.complete(path.clone(), handle, Some(trigger.to_owned()))
            }
            Follow::Signature => self.signature_help(path.clone(), handle),
            Follow::Nothing => {}
        }
        if item.resolve.is_none() {
            return;
        }
        // Accepted before the details were there: imports and the like
        // that come with the item follow.
        spawn(async move {
            let known = item.additional_edits.clone();
            let Ok(resolved) = api::lang_resolve_completion(&item).await else {
                return;
            };
            if resolved.additional_edits.is_empty() || resolved.additional_edits == known {
                return;
            }
            let changes = handle
                .update(|doc| doc.editor.apply_edits(&resolved.additional_edits))
                .unwrap_or_default();
            docs.changed(handle, changes);
        });
    }

    /// Ask for the signature of the call the cursor is in.
    pub fn signature_help(self, path: String, handle: DocHandle) {
        let ticket = self.signature_serial.get_value() + 1;
        self.signature_serial.set_value(ticket);
        let is_latest = move || self.signature_serial.try_get_value() == Some(ticket);
        spawn(async move {
            sleep(60).await;
            let Some(at) = is_latest().then(|| cursor(handle)).flatten() else {
                return;
            };
            let help = api::lang_signature_help(&path, at).await.ok().flatten();
            // The cursor may have moved on, out of the call perhaps: that
            // asks again.
            if is_latest() {
                self.signature
                    .set(help.filter(|help| !help.signatures.is_empty()));
            }
        });
    }

    /// Let the pointer cross the small gap between a word and its popup.
    pub fn keep_hover(self) {
        self.hover_serial.update_value(|serial| *serial += 1);
    }

    /// The pointer rests on `pos`: after a moment, show what is known
    /// about what is there.
    pub fn hover_at(
        self,
        path: String,
        pos: Pos,
        problems: Vec<Diagnostic>,
        on_word: bool,
        delay_ms: u32,
    ) {
        if self.hover.with_untracked(|shown| {
            shown.as_ref().is_some_and(|card| match card.range {
                Some(range) => range.touches(pos),
                None => card.pos == pos,
            })
        }) {
            self.keep_hover();
            return;
        }
        let ticket = self.hover_serial.get_value() + 1;
        self.hover_serial.set_value(ticket);
        if self.hover.with_untracked(Option::is_some) {
            spawn(async move {
                sleep(160).await;
                if self.hover_serial.try_get_value() == Some(ticket) {
                    self.hover.set(None);
                }
            });
        }
        if !on_word && problems.is_empty() {
            return;
        }
        spawn(async move {
            sleep(delay_ms).await;
            if self.hover_serial.try_get_value() != Some(ticket) {
                return;
            }
            let problem_range = problems.first().map(|problem| problem.range);
            let problems: Vec<(Severity, String)> = problems
                .iter()
                .map(|problem| (problem.severity, describe_fully(problem)))
                .collect();
            let answer = if on_word {
                api::lang_hover(&path, pos).await.ok().flatten()
            } else {
                None
            };
            if self.hover_serial.try_get_value() != Some(ticket) {
                return;
            }
            let (html, range, crate_update) = match answer {
                Some(hover) if !hover.contents.trim().is_empty() => (
                    crate::markdown::render(&hover.contents),
                    hover.range,
                    hover.crate_update,
                ),
                _ => (String::new(), None, None),
            };
            if html.is_empty() && problems.is_empty() {
                return;
            }
            self.keep_hover();
            self.hover.set(Some(HoverCard {
                crate_update,
                pos,
                range: range.or(problem_range),
                problems,
                html,
            }));
        });
    }

    /// Show `problem` where it is, as when the pointer rests on it.
    pub fn show_problem(self, problem: &Diagnostic) {
        self.keep_hover();
        self.hover.set(Some(HoverCard {
            crate_update: None,
            pos: problem.range.start,
            range: Some(problem.range),
            problems: vec![(problem.severity, describe_fully(problem))],
            html: String::new(),
        }));
    }

    /// The inlay hints may be different now although the text is not.
    pub fn forget_inlays(self) {
        self.inlay_known.set_value((u64::MAX, 0, 0));
    }

    /// Fetch the inlay hints for lines `first..last`, once typing and
    /// scrolling have paused. With `wanted` false the hints are taken away
    /// instead.
    pub fn refresh_inlays(
        self,
        path: String,
        handle: DocHandle,
        first: u32,
        last: u32,
        wanted: bool,
    ) {
        /// Lines fetched beyond the visible ones, so that a little
        /// scrolling needs no new question.
        const MARGIN: u32 = 40;
        let ticket = self.inlay_serial.get_value() + 1;
        self.inlay_serial.set_value(ticket);
        if !wanted {
            self.inlay_known.set_value((u64::MAX, 0, 0));
            let had = handle.update(|doc| {
                let had = !doc.inlays.is_empty();
                doc.inlays.clear();
                if had {
                    doc.hints_changed(0..doc.editor.len_lines());
                }
                had
            });
            if had == Some(true) {
                handle.touch();
            }
            return;
        }
        let Some(lines) = handle.with(|doc| doc.editor.len_lines() as u32) else {
            return;
        };
        let revision = handle.text_rev.get_untracked();
        let (known, from, to) = self.inlay_known.get_value();
        if known == revision && from <= first && last.min(lines) <= to {
            return;
        }
        spawn(async move {
            sleep(280).await;
            if self.inlay_serial.get_value() != ticket {
                return;
            }
            let (from, to) = (first.saturating_sub(MARGIN), (last + MARGIN).min(lines));
            if from >= to {
                return;
            }
            let range = Range::new(Pos::new(from, 0), Pos::new(to - 1, 1_000_000));
            let Ok(hints) = api::lang_inlay_hints(&path, range).await else {
                return;
            };
            // The answer is about the text as it was when asked.
            if self.inlay_serial.get_value() != ticket
                || handle.text_rev.get_untracked() != revision
            {
                return;
            }
            self.inlay_known.set_value((revision, from, to));
            let changed = handle.update(|doc| {
                let changed = doc.inlays.replace(from, to, &hints);
                if changed {
                    // Hints take room: the lines may wrap differently.
                    doc.hints_changed(from as usize..to as usize);
                }
                changed
            });
            if changed == Some(true) {
                handle.touch();
            }
        });
    }

    /// Find what can be run in the file, for the markers in the gutter.
    /// With `wanted` false the markers are taken away instead.
    pub fn refresh_lenses(self, path: String, delay: u32, wanted: bool) {
        let ticket = self.lens_serial.get_value() + 1;
        self.lens_serial.set_value(ticket);
        if !wanted {
            if self.lenses.with_untracked(|old| !old.is_empty()) {
                self.lenses.set(Vec::new());
            }
            return;
        }
        spawn(async move {
            sleep(delay).await;
            if self.lens_serial.get_value() != ticket {
                return;
            }
            let found = api::lang_runnables(&path).await.unwrap_or_default();
            if self.lens_serial.get_value() == ticket
                && self.lenses.with_untracked(|old| *old != found)
            {
                self.lenses.set(found);
            }
        });
    }
}

/// A problem as one piece of text: message, then where it comes from.
pub fn describe(diagnostic: &Diagnostic) -> String {
    let origin = match (&diagnostic.code, diagnostic.source.is_empty()) {
        (Some(code), false) => format!(" ({} {code})", diagnostic.source),
        (Some(code), true) => format!(" ({code})"),
        (None, false) => format!(" ({})", diagnostic.source),
        (None, true) => String::new(),
    };
    format!("{}{origin}", diagnostic.message)
}

/// The same with the notes that go with it, each on a line of its own: what
/// the compiler suggests, and which other places are involved.
fn describe_fully(diagnostic: &Diagnostic) -> String {
    const MOST: usize = 5;
    let mut text = describe(diagnostic);
    for note in diagnostic.related.iter().take(MOST) {
        let line = note.location.range.start.line;
        text.push_str("\n• ");
        if line != diagnostic.range.start.line {
            text.push_str(&format!("Line {}: ", line + 1));
        }
        text.push_str(note.message.trim());
    }
    text
}

/// Apply an edit that spans files: open documents through their editors
/// (so that it can be undone there), other files on disk.
pub fn apply_workspace_edit(app: App, docs: Docs, edit: WorkspaceEdit) {
    spawn(async move {
        // Files first: what is created must exist before text goes into
        // it, and edits to a file that is renamed apply under its new name.
        let mut renamed: Vec<(String, String)> = Vec::new();
        let (mut created, mut moved, mut deleted) = (0usize, 0usize, 0usize);
        for op in &edit.ops {
            match op {
                FileOp::Create { path } => {
                    // Created already (by an earlier, half-applied attempt,
                    // say) is as good as created now.
                    if api::fs_stat(path).await.is_err() {
                        if let Err(error) = api::fs_create_file(path).await {
                            return app
                                .error(&format!("Could not create {}", file_name(path)), &error);
                        }
                        created += 1;
                    }
                }
                FileOp::Rename { from, to } => {
                    // What is typed but not saved goes along.
                    if docs
                        .get(from)
                        .and_then(|handle| handle.with(|doc| doc.editor.is_dirty()))
                        == Some(true)
                        && !saved(app, from.clone()).await
                    {
                        return;
                    }
                    if let Err(error) = api::fs_rename(from, to).await {
                        return app.error(&format!("Could not rename {}", file_name(from)), &error);
                    }
                    moved += 1;
                    if let Some(tab) = tab_of(app, from) {
                        app.close_tab(tab);
                        app.open_file_with(to.clone(), None, false, false);
                    }
                    renamed.push((from.clone(), to.clone()));
                }
                FileOp::Delete { .. } => {}
            }
        }
        let mut touched = 0;
        for file in edit.files {
            if file.edits.is_empty() {
                continue;
            }
            let path = renamed
                .iter()
                .find(|(from, _)| *from == file.path)
                .map_or(file.path, |(_, to)| to.clone());
            touched += 1;
            if let Some(handle) = docs
                .get(&path)
                .filter(|handle| handle.with(|_| ()).is_some())
            {
                let changes = handle
                    .update(|doc| doc.editor.apply_edits(&file.edits))
                    .unwrap_or_default();
                docs.changed(handle, changes);
                continue;
            }
            // Not open: open it, so the change is visible and undoable.
            let handle = docs.open(&path);
            for _ in 0..100 {
                if handle.with(|_| ()).is_some() {
                    break;
                }
                sleep(30).await;
            }
            if handle.with(|_| ()).is_some() {
                let changes = handle
                    .update(|doc| doc.editor.apply_edits(&file.edits))
                    .unwrap_or_default();
                docs.changed(handle, changes);
                app.open_file_with(path.clone(), None, false, false);
            } else {
                app.toast(Toast::error(format!(
                    "{} could not be opened to apply the change.",
                    file_name(&path)
                )));
            }
        }
        // Deleting comes last: by now nothing refers to the file any more.
        for op in &edit.ops {
            if let FileOp::Delete { path } = op {
                if let Some(tab) = tab_of(app, path) {
                    app.close_tab(tab);
                }
                if let Err(error) = api::fs_delete(path).await {
                    return app.error(&format!("Could not delete {}", file_name(path)), &error);
                }
                deleted += 1;
            }
        }
        let mut done = Vec::new();
        if touched > 1 {
            done.push(format!("changed {}", plural(touched, "file", "files")));
        }
        for (count, verb) in [
            (created, "created"),
            (moved, "renamed"),
            (deleted, "deleted"),
        ] {
            if count > 0 {
                done.push(format!("{verb} {}", plural(count, "file", "files")));
            }
        }
        if !done.is_empty() {
            let mut summary = done.join(", ");
            if let Some(first) = summary.get_mut(..1) {
                first.make_ascii_uppercase();
            }
            let review = if touched > 0 {
                " Review the changes and save."
            } else {
                ""
            };
            app.info(format!("{summary}.{review}"));
        }
    });
}

/// The tab showing the file at `path`.
fn tab_of(app: App, path: &str) -> Option<TabId> {
    app.tabs.with_untracked(|tabs| {
        tabs.iter()
            .find(|tab| tab.path() == Some(path))
            .map(|tab| tab.id)
    })
}

/// Save a document and wait for it; `false` when saving failed (the user
/// has been told why).
async fn saved(app: App, path: String) -> bool {
    let (done, wait) = futures::channel::oneshot::channel::<bool>();
    let done = std::sync::Mutex::new(Some(done));
    app.hooks().save.run((
        path,
        Callback::new(move |ok: bool| {
            if let Some(done) = done.lock().ok().and_then(|mut done| done.take()) {
                _ = done.send(ok);
            }
        }),
    ));
    wait.await.unwrap_or(false)
}

/// Rename the symbol at the cursor everywhere.
pub fn rename(app: App, docs: Docs, path: String, handle: DocHandle) {
    let Some(at) = cursor(handle) else { return };
    spawn(async move {
        let target = match api::lang_prepare_rename(&path, at).await {
            Ok(Some(target)) => target,
            Ok(None) => return app.info("This cannot be renamed."),
            Err(error) => return app.error("Could not rename", &error),
        };
        let old = target.placeholder.clone();
        prompt(
            app,
            format!("Rename {old}"),
            "New name",
            old.clone(),
            "Rename",
            None,
            move |name| {
                let name = name.trim().to_owned();
                if name.is_empty() || name == old {
                    return;
                }
                let path = path.clone();
                spawn(async move {
                    match api::lang_rename(&path, at, &name).await {
                        Ok(edit) if edit.is_empty() => app.info("Nothing needed renaming."),
                        Ok(edit) => apply_workspace_edit(app, docs, edit),
                        Err(error) => app.error("Could not rename", &error),
                    }
                });
            },
        );
    });
}

/// The problem to go to from `at`: the next one in the file, or the one
/// before it, starting over at the end. Mere hints are passed over.
pub fn neighbour_problem(problems: &[Diagnostic], at: Pos, forward: bool) -> Option<&Diagnostic> {
    let mut stops: Vec<&Diagnostic> = problems
        .iter()
        .filter(|problem| problem.severity != Severity::Hint)
        .collect();
    stops.sort_by_key(|problem| (problem.range.start, problem.severity as u8));
    if forward {
        stops
            .iter()
            .find(|problem| problem.range.start > at)
            .or(stops.first())
            .copied()
    } else {
        let start = stops
            .iter()
            .rev()
            .find(|problem| problem.range.start < at)
            .or(stops.last())?
            .range
            .start;
        // The worst of those that start there.
        stops
            .iter()
            .find(|problem| problem.range.start == start)
            .copied()
    }
}

/// Offer the fixes and refactorings for the selection.
pub fn code_actions(app: App, docs: Docs, path: String, handle: DocHandle, x: f64, y: f64) {
    let Some(range) = handle.with(|doc| doc.editor.primary().range()) else {
        return;
    };
    code_actions_for(app, docs, path, range, x, y);
}

/// Offer the fixes and refactorings for `range`, in a menu at `(x, y)`.
pub fn code_actions_for(app: App, docs: Docs, path: String, range: Range, x: f64, y: f64) {
    spawn(async move {
        let actions = match api::lang_code_actions(&path, range).await {
            Ok(actions) => actions,
            Err(error) => return app.error("Could not look for fixes", &error),
        };
        if actions.is_empty() {
            return app.info("There are no fixes or refactorings here.");
        }
        let items = actions
            .into_iter()
            .take(30)
            .map(|action| {
                let title = action.title.clone();
                let icon = if action.preferred {
                    "auto_fix_high"
                } else {
                    "lightbulb"
                };
                MenuItem::action(title, move || {
                    let action = action.clone();
                    spawn(async move {
                        let edit = match (action.edit, action.token) {
                            (Some(edit), _) => Some(edit),
                            (None, Some(token)) => match api::lang_run_code_action(&token).await {
                                Ok(edit) => edit,
                                Err(error) => return app.error("Could not apply the fix", &error),
                            },
                            (None, None) => None,
                        };
                        if let Some(edit) = edit {
                            apply_workspace_edit(app, docs, edit);
                        }
                    });
                })
                .icon(icon)
            })
            .collect();
        open_menu_at(app, x, y, items);
    });
}

/// What "go to …" looks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Target {
    Definition,
    TypeDefinition,
    Implementation,
}

/// Go to where the symbol at the cursor is defined, where its type is, or
/// where it is implemented. One place is opened; several are offered in a
/// menu at `(x, y)`.
pub fn go_to(app: App, target: Target, path: String, handle: DocHandle, x: f64, y: f64) {
    let Some(at) = cursor(handle) else { return };
    let (what, many) = match target {
        Target::Definition => ("definition", "definitions"),
        Target::TypeDefinition => ("type definition", "type definitions"),
        Target::Implementation => ("implementation", "implementations"),
    };
    spawn(async move {
        let found = match target {
            Target::Definition => api::lang_definition(&path, at).await,
            Target::TypeDefinition => api::lang_type_definition(&path, at).await,
            Target::Implementation => api::lang_implementation(&path, at).await,
        };
        let mut found = match found {
            Ok(found) => found,
            Err(error) => return app.error(&format!("Could not look up the {what}"), &error),
        };
        found.dedup();
        match found.len() {
            0 => app.info(format!("No {what} found for the name at the cursor.")),
            1 => {
                let location = found.remove(0);
                app.open_file(location.path, Some(Range::point(location.range.start)));
            }
            total => {
                let root = app.workspace.with_untracked(|workspace| {
                    workspace
                        .as_ref()
                        .map(|w| w.root.clone())
                        .unwrap_or_default()
                });
                let mut items = vec![MenuItem::label(format!("{total} {many}"))];
                items.extend(found.into_iter().take(40).map(|location| {
                    let label = format!(
                        "{}:{}",
                        relative_path(&root, &location.path),
                        location.range.start.line + 1
                    );
                    MenuItem::action(label, move || {
                        app.open_file(
                            location.path.clone(),
                            Some(Range::point(location.range.start)),
                        )
                    })
                }));
                open_menu_at(app, x, y, items);
            }
        }
    });
}

/// List every use of the symbol at the cursor.
pub fn references(app: App, path: String, handle: DocHandle, x: f64, y: f64) {
    let Some(at) = cursor(handle) else { return };
    spawn(async move {
        let found = match api::lang_references(&path, at).await {
            Ok(found) => found,
            Err(error) => return app.error("Could not look for references", &error),
        };
        if found.is_empty() {
            return app.info("No references were found.");
        }
        let root = app.workspace.with_untracked(|workspace| {
            workspace
                .as_ref()
                .map(|w| w.root.clone())
                .unwrap_or_default()
        });
        let total = found.len();
        let mut items = vec![MenuItem::label(format!("{total} references"))];
        items.extend(found.into_iter().take(40).map(|location| {
            let label = format!(
                "{}:{}",
                relative_path(&root, &location.path),
                location.range.start.line + 1
            );
            MenuItem::action(label, move || {
                app.open_file(location.path.clone(), Some(location.range))
            })
        }));
        open_menu_at(app, x, y, items);
    });
}

/// Run what a gutter marker stands for, or offer to debug it.
pub fn run_lens(app: App, runnable: Runnable, x: f64, y: f64) {
    let task = runnable.task.clone();
    if task.debug.is_none() {
        app.run_task(task);
        return;
    }
    let debug = task.debug.clone();
    open_menu_at(
        app,
        x,
        y,
        vec![
            MenuItem::action(format!("Run {}", runnable.label), move || {
                app.run_task(task.clone())
            })
            .icon("play_arrow"),
            MenuItem::action(format!("Debug {}", runnable.label), move || {
                let Some(spec) = debug.clone() else { return };
                spawn(async move {
                    if !app.save_all().await {
                        return;
                    }
                    if let Err(error) = api::debug_start(&spec).await {
                        app.error("Could not start debugging", &error);
                    }
                });
            })
            .icon("bug_report"),
        ],
    );
}

/// Adjust a server-computed completion edit range for characters typed or
/// backspaced on the same line since `requested_at`.
fn completion_edit_range(edit_range: Range, requested_at: Pos, now: Pos) -> Range {
    if edit_range.end.line != now.line || requested_at.line != now.line {
        return Range::new(edit_range.start, now.max(edit_range.end));
    }
    let delta = i64::from(now.col) - i64::from(requested_at.col);
    let shifted = (i64::from(edit_range.end.col) + delta)
        .max(i64::from(now.col))
        .max(i64::from(edit_range.start.col)) as u32;
    Range::new(edit_range.start, Pos::new(now.line, shifted))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn items(labels: &[&str]) -> Vec<CompletionItem> {
        labels
            .iter()
            .map(|label| CompletionItem {
                label: (*label).to_owned(),
                ..CompletionItem::default()
            })
            .collect()
    }

    fn shown<'a>(labels: &[&'a str], typed: &str, recent: &[&str]) -> Vec<&'a str> {
        let recent: Vec<String> = recent.iter().map(|label| (*label).to_owned()).collect();
        filter(&items(labels), typed, &recent)
            .into_iter()
            .map(|index| labels[index])
            .collect()
    }

    #[test]
    fn completions_are_ranked_by_match_then_use_then_relevance() {
        let labels = ["push_str", "push", "is_push", "pop", "put"];
        assert_eq!(shown(&labels, "", &["pop"]), labels);
        assert_eq!(shown(&labels, "pus", &[]), ["push_str", "push", "is_push"]);
        assert_eq!(shown(&labels, "push", &[])[0], "push");
        // The one used last comes first among equals, and only there.
        assert_eq!(
            shown(&labels, "p", &["put", "pop"]),
            ["pop", "put", "push_str", "push", "is_push"]
        );
        assert_eq!(shown(&labels, "pus", &["is_push"])[0], "push_str");
    }

    #[test]
    fn what_was_inserted_leads_on() {
        assert_eq!(follow_up("std::", false), Follow::Complete(":"));
        assert_eq!(follow_up("push(${1:value})$0", true), Follow::Signature);
        assert_eq!(follow_up("clear();$0", true), Follow::Nothing);
        assert_eq!(follow_up("len", false), Follow::Nothing);
    }

    #[test]
    fn problems_are_walked_in_a_circle() {
        let problem = |line: u32, severity| Diagnostic {
            range: Range::on_line(line, 2, 4),
            severity,
            message: String::new(),
            source: String::new(),
            code: None,
            code_href: None,
            tags: Vec::new(),
            related: Vec::new(),
        };
        let all = [
            problem(3, Severity::Info),
            problem(3, Severity::Error),
            problem(8, Severity::Warning),
            problem(9, Severity::Hint),
        ];
        let next = |line, forward| {
            neighbour_problem(&all, Pos::new(line, 2), forward)
                .map(|problem| (problem.range.start.line, problem.severity))
        };
        assert_eq!(next(0, true), Some((3, Severity::Error)));
        assert_eq!(next(3, true), Some((8, Severity::Warning)));
        assert_eq!(next(8, true), Some((3, Severity::Error)));
        assert_eq!(next(8, false), Some((3, Severity::Error)));
        assert_eq!(next(3, false), Some((8, Severity::Warning)));
        assert_eq!(neighbour_problem(&[], Pos::ZERO, true), None);
    }

    #[test]
    fn completion_range_handles_typing_and_backspacing() {
        // `foo|()`: requested at col 3, server replaces 0..3.
        let edit = Range::new(Pos::new(0, 0), Pos::new(0, 3));
        let req = Pos::new(0, 3);
        // Unchanged.
        assert_eq!(completion_edit_range(edit, req, Pos::new(0, 3)), edit);
        // Typed `b` -> `foob|()`: replaces 0..4, keeps `()`.
        assert_eq!(
            completion_edit_range(edit, req, Pos::new(0, 4)),
            Range::new(Pos::new(0, 0), Pos::new(0, 4))
        );
        // Backspaced `o` -> `fo|()`: replaces 0..2, does NOT eat `(`.
        assert_eq!(
            completion_edit_range(edit, req, Pos::new(0, 2)),
            Range::new(Pos::new(0, 0), Pos::new(0, 2))
        );
        // Mid-word `fo|o()`: server replaces 0..3, user backspaces to `f|o()`.
        let mid_req = Pos::new(0, 2);
        assert_eq!(
            completion_edit_range(edit, mid_req, Pos::new(0, 1)),
            Range::new(Pos::new(0, 0), Pos::new(0, 2))
        );
        // Mid-word `fo|o()`: user types `x` -> `fox|o()`, replaces 0..4.
        assert_eq!(
            completion_edit_range(edit, mid_req, Pos::new(0, 3)),
            Range::new(Pos::new(0, 0), Pos::new(0, 4))
        );
    }
}
