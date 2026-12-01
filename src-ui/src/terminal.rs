// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! Terminals: the emulator state (the `vt100` crate, running here in the
//! webview), its view, and the Terminal and Run log panels.

use std::{collections::HashMap, fmt::Write as _, num::NonZeroU16};

use base64::Engine as _;
use leptos::{html, prelude::*};
use quark_protocol::{
    events,
    task::{TaskFinished, TaskRun, TaskSpec},
    term::{TermData, TermExit, TermId, TermOptions},
};
use quark_ui_kit::{
    ipc,
    prelude::*,
    util::{format_duration, use_element_size},
};
use unicode_width::UnicodeWidthStr;

use crate::term_grid::{self, Grain, Place, Selection, Wheel};

/// What a terminal is for.
#[derive(Debug, Clone, PartialEq)]
pub enum TermKind {
    /// An interactive shell in the Terminal panel.
    Shell,
    /// The output of a build or run task, in the Run log.
    Task { run_id: u32, spec: Box<TaskSpec> },
}

#[derive(Debug, Clone, PartialEq)]
pub struct TermMeta {
    pub id: TermId,
    pub title: String,
    pub kind: TermKind,
    /// `Some` once the process has ended, with its exit code if it had one.
    pub exited: Option<Option<i32>>,
    /// For tasks: how long it ran.
    pub duration_ms: Option<u64>,
}

struct Screen {
    parser: vt100::Parser,
    rev: RwSignal<u64>,
    /// What the user has selected: places in the buffer, so that it stays
    /// put while the view scrolls and may reach beyond the view.
    selection: Option<Selection>,
}

impl Screen {
    /// The selected text, as it would be typed.
    fn selected_text(&mut self) -> Option<String> {
        let (start, end) = self.selection.as_ref()?.range()?;
        Some(term_grid::text_between(
            self.parser.screen_mut(),
            start,
            end,
        ))
        .filter(|text| !text.is_empty())
    }

    /// Scroll the view by `lines`, towards what is older when positive.
    /// Returns whether it moved.
    fn scroll(&mut self, lines: isize) -> bool {
        let before = self.parser.screen().scrollback();
        let wanted = (before as isize).saturating_add(lines).max(0) as usize;
        self.parser.screen_mut().set_scrollback(wanted);
        let moved = self.parser.screen().scrollback() != before;
        if moved {
            self.rev.update(|rev| *rev += 1);
        }
        moved
    }
}

/// Every terminal of the window.
#[derive(Clone, Copy)]
pub struct Terms {
    app: App,
    pub list: RwSignal<Vec<TermMeta>>,
    /// The shell shown in the Terminal panel.
    pub active: RwSignal<Option<TermId>>,
    /// The task shown in the Run log.
    pub shown_task: RwSignal<Option<TermId>>,
    /// True once the terminals that outlived a reload of the interface
    /// have been looked for.
    found: RwSignal<bool>,
    /// Terminals that appeared without the user asking (the first shell at
    /// start-up, shells found again after a reload): they do not take the
    /// keyboard from whatever has it.
    quiet: StoredValue<Vec<TermId>>,
    screens: StoredValue<HashMap<TermId, Screen>, LocalStorage>,
    /// Terminals outlive the views that show them, so their signals belong
    /// to the application rather than to whichever view asked first.
    owner: StoredValue<Owner>,
}

pub fn use_terms() -> Terms {
    expect_context::<Terms>()
}

fn size(rows: u16, cols: u16) -> (NonZeroU16, NonZeroU16) {
    (
        NonZeroU16::new(rows.max(2)).unwrap_or(NonZeroU16::MIN),
        NonZeroU16::new(cols.max(2)).unwrap_or(NonZeroU16::MIN),
    )
}

impl Terms {
    pub fn provide(app: App) -> Terms {
        let terms = Terms {
            app,
            list: RwSignal::new(Vec::new()),
            active: RwSignal::new(None),
            shown_task: RwSignal::new(None),
            found: RwSignal::new(false),
            quiet: StoredValue::new(Vec::new()),
            screens: StoredValue::new_local(HashMap::new()),
            owner: StoredValue::new(Owner::current().unwrap_or_default()),
        };
        provide_context(terms);

        ipc::on::<TermData>(events::TERM_DATA, move |data| {
            let Ok(bytes) =
                base64::engine::general_purpose::STANDARD.decode(data.base64.as_bytes())
            else {
                return;
            };
            terms.with_screen(data.id, |screen| {
                // A view that was scrolled up stays on what it shows: the
                // emulator moves it along with the lines that scroll away.
                // Only a buffer that is full loses its oldest lines, and
                // with them the places a selection is made of.
                let state = screen.parser.screen();
                if state.scrollback_len() >= state.scrollback_capacity() {
                    screen.selection = None;
                }
                screen.parser.process(&bytes);
                screen.rev.update(|rev| *rev += 1);
            });
        });
        ipc::on::<TermExit>(events::TERM_EXIT, move |exit| {
            terms.list.update(|list| {
                if let Some(meta) = list.iter_mut().find(|meta| meta.id == exit.id) {
                    meta.exited = Some(exit.code);
                }
            });
        });
        ipc::on::<TaskRun>(events::TASK_STARTED, move |run| {
            let meta = TermMeta {
                id: run.term_id,
                title: run.task.label.clone(),
                kind: TermKind::Task {
                    run_id: run.run_id,
                    spec: Box::new(run.task),
                },
                exited: None,
                duration_ms: None,
            };
            terms.list.update(|list| {
                list.retain(|existing| existing.id != meta.id);
                // Keep the last few runs.
                let tasks: Vec<TermId> = list
                    .iter()
                    .filter(|meta| matches!(meta.kind, TermKind::Task { .. }))
                    .map(|meta| meta.id)
                    .collect();
                if tasks.len() >= 8
                    && let Some(oldest) = tasks.first().copied()
                {
                    list.retain(|existing| existing.id != oldest);
                    terms.screens.update_value(|screens| {
                        screens.remove(&oldest);
                    });
                }
                list.push(meta);
            });
            terms.shown_task.set(Some(run.term_id));
        });
        ipc::on::<TaskFinished>(events::TASK_FINISHED, move |finished| {
            terms.list.update(|list| {
                if let Some(meta) = list.iter_mut().find(|meta| meta.id == finished.term_id) {
                    meta.exited = Some(finished.exit_code);
                    meta.duration_ms = Some(finished.duration_ms);
                }
            });
        });

        // After a reload of the interface the shells and tasks it started
        // are still running in the backend: show them again rather than
        // leave them orphaned. What they printed before is gone; resizing
        // makes a shell draw its prompt anew.
        spawn(async move {
            let (Ok(running), Ok(tasks)) = (api::term_list().await, api::task_running().await)
            else {
                terms.found.set(true);
                return;
            };
            for run in &tasks {
                app.tasks.update(|known| {
                    if !known.iter().any(|task| task.run_id == run.run_id) {
                        known.push(run.clone());
                    }
                });
                terms.list.update(|list| {
                    if !list.iter().any(|meta| meta.id == run.term_id) {
                        list.push(TermMeta {
                            id: run.term_id,
                            title: run.task.label.clone(),
                            kind: TermKind::Task {
                                run_id: run.run_id,
                                spec: Box::new(run.task.clone()),
                            },
                            exited: None,
                            duration_ms: None,
                        });
                    }
                });
                if terms.shown_task.get_untracked().is_none() {
                    terms.shown_task.set(Some(run.term_id));
                }
            }
            for info in running {
                let known = tasks.iter().any(|run| run.term_id == info.id)
                    || terms
                        .list
                        .with_untracked(|list| list.iter().any(|meta| meta.id == info.id));
                if known {
                    continue;
                }
                terms.list.update(|list| {
                    list.push(TermMeta {
                        id: info.id,
                        title: quark_ui_kit::util::file_name(&info.program).to_owned(),
                        kind: TermKind::Shell,
                        exited: None,
                        duration_ms: None,
                    });
                });
                terms.quiet.update_value(|quiet| quiet.push(info.id));
                if terms.active.get_untracked().is_none() {
                    terms.active.set(Some(info.id));
                }
                _ = api::term_resize(info.id, 99, 23).await;
            }
            terms.found.set(true);
        });

        app.register_all([
            Command::new("terminal.new", "Terminal", "New terminal", move || {
                terms
                    .app
                    .reveal_panel(quark_protocol::settings::PanelId::Terminal);
                terms.spawn_shell();
            })
            .icon("add")
            .keys("Ctrl+Shift+`"),
            Command::new(
                "terminal.kill",
                "Terminal",
                "Close the terminal",
                move || {
                    if let Some(id) = terms.active.get_untracked() {
                        terms.kill(id);
                    }
                },
            )
            .icon("delete"),
        ]);
        terms
    }

    fn with_screen<R>(&self, id: TermId, f: impl FnOnce(&mut Screen) -> R) -> R {
        let scrollback = self
            .app
            .settings
            .with_untracked(|settings| settings.terminal.scrollback as usize);
        let mut result = None;
        let mut f = Some(f);
        let owner = self.owner.get_value();
        self.screens.update_value(|screens| {
            let screen = screens.entry(id).or_insert_with(|| {
                let (rows, cols) = size(24, 100);
                Screen {
                    parser: vt100::Parser::new(rows, cols, scrollback.clamp(100, 100_000)),
                    rev: owner.with(|| RwSignal::new(0)),
                    selection: None,
                }
            });
            if let Some(f) = f.take() {
                result = Some(f(screen));
            }
        });
        // The closure above always runs.
        result.expect("the screen map is always available")
    }

    fn rev(&self, id: TermId) -> RwSignal<u64> {
        self.with_screen(id, |screen| screen.rev)
    }

    /// Start a shell in the workspace folder.
    pub fn spawn_shell(&self) {
        self.spawn_shell_with(true);
    }

    /// Start a shell in the workspace folder; `focus` says whether its
    /// view takes the keyboard when it appears.
    fn spawn_shell_with(&self, focus: bool) {
        let terms = *self;
        spawn(async move {
            let options = TermOptions {
                cols: 100,
                rows: 24,
                ..TermOptions::default()
            };
            match api::term_spawn(&options).await {
                Ok(info) => {
                    if !focus {
                        terms.quiet.update_value(|quiet| quiet.push(info.id));
                    }
                    let title = quark_ui_kit::util::file_name(&info.program).to_owned();
                    terms.list.update(|list| {
                        list.push(TermMeta {
                            id: info.id,
                            title,
                            kind: TermKind::Shell,
                            exited: None,
                            duration_ms: None,
                        });
                    });
                    terms.active.set(Some(info.id));
                }
                Err(error) => terms.app.error("Could not start a terminal", &error),
            }
        });
    }

    pub fn kill(&self, id: TermId) {
        let terms = *self;
        spawn(async move {
            _ = api::term_kill(id).await;
        });
        terms.list.update(|list| list.retain(|meta| meta.id != id));
        terms.screens.update_value(|screens| {
            screens.remove(&id);
        });
        if terms.active.get_untracked() == Some(id) {
            let next = terms.list.with_untracked(|list| {
                list.iter()
                    .rev()
                    .find(|meta| meta.kind == TermKind::Shell)
                    .map(|meta| meta.id)
            });
            terms.active.set(next);
        }
    }

    fn shells(&self) -> Vec<TermMeta> {
        self.list.with(|list| {
            list.iter()
                .filter(|meta| meta.kind == TermKind::Shell)
                .cloned()
                .collect()
        })
    }
}

/// The xterm 256-colour palette beyond the first sixteen.
fn indexed_rgb(index: u8) -> (u8, u8, u8) {
    match index {
        16..=231 => {
            let n = index - 16;
            let level = |v: u8| if v == 0 { 0 } else { 55 + v * 40 };
            (level(n / 36), level((n / 6) % 6), level(n % 6))
        }
        _ => {
            let grey = 8 + (index.saturating_sub(232)) * 10;
            (grey, grey, grey)
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
struct Style {
    fg: vt100::Color,
    bg: vt100::Color,
    bold: bool,
    dim: bool,
    italic: bool,
    underline: bool,
    inverse: bool,
    /// The cell is part of what the user selected.
    selected: bool,
}

impl Style {
    fn of(cell: &vt100::Cell) -> Self {
        Self {
            selected: false,
            fg: cell.fgcolor(),
            bg: cell.bgcolor(),
            bold: cell.bold(),
            dim: cell.dim(),
            italic: cell.italic(),
            underline: cell.underline(),
            inverse: cell.inverse(),
        }
    }

    fn is_plain(&self) -> bool {
        self.fg == vt100::Color::Default
            && self.bg == vt100::Color::Default
            && !(self.bold || self.dim || self.italic || self.underline || self.inverse)
            && !self.selected
    }

    /// Open a span for this style.
    fn open(&self, out: &mut String) {
        let (mut fg, mut bg) = (self.fg, self.bg);
        let mut classes = String::new();
        let mut styles = String::new();
        if self.selected {
            // The selection's colour stands in for the cell's own background.
            classes.push_str("sel ");
        }
        if self.inverse && !self.selected {
            if fg == vt100::Color::Default && bg == vt100::Color::Default {
                classes.push_str("t-inv ");
            } else {
                std::mem::swap(&mut fg, &mut bg);
                if bg == vt100::Color::Default {
                    styles.push_str("background:var(--color-on-surface);");
                }
                if fg == vt100::Color::Default {
                    styles.push_str("color:var(--color-pane);");
                }
            }
        }
        if self.selected {
            bg = vt100::Color::Default;
        }
        for (color, class, property) in [(fg, "fg", "color"), (bg, "bg", "background")] {
            match color {
                vt100::Color::Default => {}
                vt100::Color::Idx(index) if index < 16 => _ = write!(classes, "{class}-{index} "),
                vt100::Color::Idx(index) => {
                    let (r, g, b) = indexed_rgb(index);
                    _ = write!(styles, "{property}:rgb({r} {g} {b});");
                }
                vt100::Color::Rgb(r, g, b) => _ = write!(styles, "{property}:rgb({r} {g} {b});"),
            }
        }
        for (on, class) in [
            (self.bold, "t-b "),
            (self.dim, "t-d "),
            (self.italic, "t-i "),
            (self.underline, "t-u "),
        ] {
            if on {
                classes.push_str(class);
            }
        }
        out.push_str("<span");
        if !classes.is_empty() {
            _ = write!(out, " class=\"{}\"", classes.trim_end());
        }
        if !styles.is_empty() {
            _ = write!(out, " style=\"{styles}\"");
        }
        out.push('>');
    }
}

/// The visible screen as HTML: one block per row, runs of equal style as
/// spans. What lies between the two places of `selected` is marked.
fn screen_html(screen: &vt100::Screen, selected: Option<(Place, Place)>) -> String {
    let (rows, cols) = screen.size();
    let (rows, cols) = (rows.get(), cols.get());
    let top = term_grid::top_line(screen);
    let mut out = String::with_capacity(usize::from(rows) * usize::from(cols) * 2);
    for row in 0..rows {
        out.push_str("<div class=\"term-row\">");
        let marked = selected
            .and_then(|range| term_grid::selected_columns(range, top + usize::from(row), cols));
        // Cells after the last one with content or colour are not drawn,
        // unless they are selected: a selection shows where it reaches.
        let last = (0..cols)
            .rev()
            .find(|col| {
                screen
                    .cell(row, *col)
                    .is_some_and(|cell| cell.has_contents() || !Style::of(cell).is_plain())
            })
            .map_or(0, |col| col + 1)
            .max(marked.map_or(0, |(_, to)| to));
        let mut current: Option<Style> = None;
        for col in 0..last {
            let Some(cell) = screen.cell(row, col) else {
                continue;
            };
            if cell.is_wide_continuation() {
                continue;
            }
            let mut style = Style::of(cell);
            style.selected = marked.is_some_and(|(from, to)| (from..to).contains(&col));
            if current != Some(style) {
                if current.is_some_and(|style| !style.is_plain()) {
                    out.push_str("</span>");
                }
                if !style.is_plain() {
                    style.open(&mut out);
                }
                current = Some(style);
            }
            let text = cell.contents();
            match text {
                "" => out.push(' '),
                "&" => out.push_str("&amp;"),
                "<" => out.push_str("&lt;"),
                ">" => out.push_str("&gt;"),
                _ if text.len() == 1 => out.push_str(text),
                _ => {
                    // Anything the font may not draw one cell wide is boxed.
                    let width = if cell.is_wide() {
                        2
                    } else {
                        text.width().clamp(1, 2)
                    };
                    out.push_str("<span class=\"w\" style=\"width:");
                    _ = write!(out, "{width}ch\">");
                    quark_syntax::escape_html(text, &mut out);
                    out.push_str("</span>");
                }
            }
        }
        if current.is_some_and(|style| !style.is_plain()) {
            out.push_str("</span>");
        }
        // An empty block would collapse.
        if last == 0 {
            out.push(' ');
        }
        out.push_str("</div>");
    }
    out
}

/// The bytes a key press sends to the program in the terminal.
/// A file that a line of output mentions, with the place in it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileRef {
    pub path: String,
    /// One-based, as tools print them.
    pub line: Option<u32>,
    pub col: Option<u32>,
}

/// The file reference at character `at` of a line of output, if what is
/// written there looks like one: `src/main.rs:41:9` (compilers),
/// `app.ts(12,5)` (TypeScript), `File "plot.py", line 12` (Python), or a
/// bare path.
pub fn file_ref_at(line: &str, at: usize) -> Option<FileRef> {
    let chars: Vec<char> = line.chars().collect();
    let number = |text: &str| text.parse::<u32>().ok().filter(|n| *n > 0);

    // Python: the whole `File "…", line N` phrase is the reference.
    let text: String = chars.iter().collect();
    if let Some(start) = text.find("File \"") {
        let rest = &text[start + 6..];
        if let Some(close) = rest.find('"') {
            let path = &rest[..close];
            let after = &rest[close + 1..];
            let line_no = after
                .strip_prefix(", line ")
                .map(|tail| {
                    tail.chars()
                        .take_while(char::is_ascii_digit)
                        .collect::<String>()
                })
                .and_then(|digits| number(&digits));
            let from = text[..start].chars().count();
            let length = 6
                + path.chars().count()
                + 1
                + line_no.map_or(0, |n| ", line ".len() + n.to_string().len());
            if (from..from + length).contains(&at) && !path.is_empty() {
                return Some(FileRef {
                    path: path.to_owned(),
                    line: line_no,
                    col: None,
                });
            }
        }
    }

    // Otherwise the run of characters around the pointer that can be part
    // of a path.
    let part = |c: char| !c.is_whitespace() && !"\"'`()<>[]{}|,;".contains(c);
    if !chars.get(at).copied().is_some_and(part) {
        return None;
    }
    let start = (0..at)
        .rev()
        .find(|i| !part(chars[*i]))
        .map_or(0, |i| i + 1);
    let end = (at..chars.len())
        .find(|i| !part(chars[*i]))
        .unwrap_or(chars.len());
    let token: String = chars[start..end].iter().collect();
    let token = token.trim_end_matches([':', '.']);
    if token.contains("://") {
        return None;
    }
    // `path:line:col`, `path:line`. A drive letter's colon is not one of these.
    let mut pieces: Vec<&str> = token.rsplitn(3, ':').collect();
    pieces.reverse();
    let (mut path, mut line_no, mut col) = match pieces.as_slice() {
        [path, line_no, col] if number(line_no).is_some() && number(col).is_some() => {
            ((*path).to_owned(), number(line_no), number(col))
        }
        [first, second, last] if number(last).is_some() => {
            (format!("{first}:{second}"), number(last), None)
        }
        [path, line_no] if number(line_no).is_some() => ((*path).to_owned(), number(line_no), None),
        _ => (token.to_owned(), None, None),
    };
    // TypeScript writes the place in brackets after the path.
    if line_no.is_none() && chars.get(end) == Some(&'(') {
        let inside: String = chars[end + 1..].iter().take_while(|c| **c != ')').collect();
        let mut numbers = inside.split(',').map(|piece| number(piece.trim()));
        if let Some(Some(first)) = numbers.next() {
            line_no = Some(first);
            col = numbers.next().flatten();
        }
    }
    // A path has a folder or an extension; a lone word is just a word.
    let name = path.rsplit(['/', '\\']).next().unwrap_or(&path);
    let has_extension = name.rsplit_once('.').is_some_and(|(stem, extension)| {
        // Extensions begin with a letter: `0.42s` is a duration.
        !stem.is_empty()
            && extension.len() <= 8
            && extension.starts_with(|c: char| c.is_ascii_alphabetic())
            && extension.chars().all(|c| c.is_ascii_alphanumeric())
    });
    if !(has_extension || (path.contains(['/', '\\']) && name != path)) {
        return None;
    }
    // `a/src/main.rs` and `b/src/main.rs`, as diffs name the two sides.
    if let Some(inside) = path.strip_prefix("a/").or_else(|| path.strip_prefix("b/"))
        && line_no.is_none()
    {
        path = inside.to_owned();
    }
    Some(FileRef {
        path,
        line: line_no,
        col,
    })
}

fn key_bytes(event: &web_sys::KeyboardEvent, application_cursor: bool) -> Option<String> {
    let key = event.key();
    let (ctrl, alt, shift) = (event.ctrl_key(), event.alt_key(), event.shift_key());
    let csi = |final_byte: char| {
        let modifier = 1 + u8::from(shift) + 2 * u8::from(alt) + 4 * u8::from(ctrl);
        if modifier > 1 {
            format!("\x1b[1;{modifier}{final_byte}")
        } else if application_cursor {
            format!("\x1bO{final_byte}")
        } else {
            format!("\x1b[{final_byte}")
        }
    };
    let tilde = |number: u8| format!("\x1b[{number}~");
    Some(match key.as_str() {
        "Enter" => "\r".to_owned(),
        "Backspace" if ctrl => "\x08".to_owned(),
        "Backspace" if alt => "\x1b\x7f".to_owned(),
        "Backspace" => "\x7f".to_owned(),
        "Tab" if shift => "\x1b[Z".to_owned(),
        "Tab" => "\t".to_owned(),
        "Escape" => "\x1b".to_owned(),
        "ArrowUp" => csi('A'),
        "ArrowDown" => csi('B'),
        "ArrowRight" => csi('C'),
        "ArrowLeft" => csi('D'),
        "Home" => csi('H'),
        "End" => csi('F'),
        "Insert" => tilde(2),
        "Delete" => tilde(3),
        "PageUp" => tilde(5),
        "PageDown" => tilde(6),
        "F1" => "\x1bOP".to_owned(),
        "F2" => "\x1bOQ".to_owned(),
        "F3" => "\x1bOR".to_owned(),
        "F4" => "\x1bOS".to_owned(),
        "F5" => tilde(15),
        "F6" => tilde(17),
        "F7" => tilde(18),
        "F8" => tilde(19),
        "F9" => tilde(20),
        "F10" => tilde(21),
        "F11" => tilde(23),
        "F12" => tilde(24),
        _ => {
            let mut chars = key.chars();
            let (Some(c), None) = (chars.next(), chars.next()) else {
                return None;
            };
            if ctrl && !alt {
                // Ctrl+letter and friends are control characters.
                let control = match c.to_ascii_lowercase() {
                    letter @ 'a'..='z' => Some((letter as u8 - b'a' + 1) as char),
                    ' ' | '@' | '2' => Some('\0'),
                    '[' | '3' => Some('\x1b'),
                    '\\' | '4' => Some('\x1c'),
                    ']' | '5' => Some('\x1d'),
                    '^' | '6' => Some('\x1e'),
                    '_' | '-' | '7' | '/' => Some('\x1f'),
                    '?' | '8' => Some('\x7f'),
                    _ => None,
                };
                return control.map(String::from);
            }
            if alt && !ctrl {
                return Some(format!("\x1b{c}"));
            }
            // Ordinary characters arrive through the input event.
            return None;
        }
    })
}

/// One terminal. `interactive` terminals take keyboard input.
#[component]
pub fn TerminalView(id: TermId, #[prop(optional)] interactive: bool) -> impl IntoView {
    let app = use_app();
    let terms = use_terms();
    let rev = terms.rev(id);
    let container = NodeRef::<html::Div>::new();
    let input = NodeRef::<html::Textarea>::new();
    let probe = NodeRef::<html::Span>::new();
    let (width, height) = use_element_size(container);
    let cell = RwSignal::new((8.0_f64, 17.0_f64));
    let focused = RwSignal::new(false);

    let font = Memo::new(move |_| {
        app.settings.with(|settings| {
            let zoom = f64::from(settings.theme.zoom.clamp(0.7, 1.6));
            let size = f64::from(settings.terminal.font_size.clamp(8.0, 40.0)) * zoom;
            (size, (size * 1.3).round())
        })
    });
    let measure = move || {
        if let Some(span) = probe.get_untracked() {
            let measured = span.get_bounding_client_rect().width() / 100.0;
            let line = font.get_untracked().1;
            if measured > 1.0 && cell.get_untracked() != (measured, line) {
                cell.set((measured, line));
            }
        }
    };
    Effect::new(move |_| {
        font.track();
        measure();
        for delay in [120u64, 600, 2000] {
            _ = set_timeout(measure, std::time::Duration::from_millis(delay));
        }
    });

    // Fit the grid to the panel.
    Effect::new(move |_| {
        let (cell_width, line) = cell.get();
        let (w, h) = (width.get(), height.get());
        if w < 40.0 || h < 20.0 {
            return;
        }
        let cols = (((w - 16.0) / cell_width).floor() as u16).clamp(20, 500);
        let rows = ((h / line).floor() as u16).clamp(4, 300);
        let changed = terms.with_screen(id, |screen| {
            let (current_rows, current_cols) = screen.parser.screen().size();
            if (current_rows.get(), current_cols.get()) == (rows, cols) {
                return false;
            }
            let (new_rows, new_cols) = size(rows, cols);
            screen.parser.set_size(new_rows, new_cols);
            screen.rev.update(|rev| *rev += 1);
            true
        });
        if changed {
            spawn(async move {
                _ = api::term_resize(id, cols, rows).await;
            });
        }
    });

    // Showing the panel puts the keyboard in the terminal — unless this
    // terminal turned up by itself, in which case it waits to be asked.
    if interactive && let Some(crate::shell::PanelVisible(visible)) = use_context() {
        Effect::new(move |_| {
            if visible.get()
                && let Some(element) = input.get()
            {
                let quiet = terms
                    .quiet
                    .try_update_value(|quiet| {
                        let before = quiet.len();
                        quiet.retain(|known| *known != id);
                        quiet.len() != before
                    })
                    .unwrap_or(false);
                if !quiet {
                    _ = element.focus();
                }
            }
        });
    }

    let send = move |text: String| {
        if text.is_empty() {
            return;
        }
        // Typing while scrolled into history jumps back to the live prompt,
        // and lets go of what was selected.
        terms.with_screen(id, |screen| {
            if screen.parser.screen().scrollback() > 0 || screen.selection.is_some() {
                screen.parser.screen_mut().set_scrollback(0);
                screen.selection = None;
                screen.rev.update(|rev| *rev += 1);
            }
        });
        spawn(async move {
            if let Err(error) = api::term_write(id, &text).await {
                log::debug!("term_write: {error}");
            }
        });
    };
    // What goes to the program without being typed: the wheel, turned into
    // keys or reports. The view and the selection stay as they are.
    let write = move |text: String| {
        spawn(async move {
            if let Err(error) = api::term_write(id, &text).await {
                log::debug!("term_write: {error}");
            }
        });
    };
    // Where in the grid a point of the window is: the row and the column,
    // as fractions, and possibly outside the grid.
    let pointed = move |x: f64, y: f64| -> Option<(f64, f64)> {
        let element = container.get_untracked()?;
        let rect = element.get_bounding_client_rect();
        let (cell_width, line) = cell.get_untracked();
        if cell_width <= 0.0 || line <= 0.0 {
            return None;
        }
        Some((
            (y - rect.top()) / line,
            (x - rect.left() - 8.0) / cell_width,
        ))
    };
    // The place of the buffer at a point of the window, kept to the view.
    // A selection lies between characters, so halfway through a cell counts
    // for the next one (`between`); a word or a line is the one pointed at.
    let place_at = move |x: f64, y: f64, between: bool| -> Option<Place> {
        let (row, col) = pointed(x, y)?;
        Some(terms.with_screen(id, |screen| {
            let state = screen.parser.screen();
            let (rows, cols) = state.size();
            let row = row.floor().clamp(0.0, f64::from(rows.get() - 1)) as usize;
            let col = if between { col.round() } else { col.floor() };
            Place {
                line: term_grid::top_line(state) + row,
                col: col.clamp(0.0, f64::from(cols.get())) as u16,
            }
        }))
    };
    // The selection in progress: whether the pointer is down, where it is,
    // and the clicks that came in quick succession at one place.
    let dragging = StoredValue::new(false);
    let pointer_at = StoredValue::new((0.0_f64, 0.0_f64));
    let clicks = StoredValue::new((0.0_f64, Place { line: 0, col: 0 }, 0u32));
    // Counts the drags: what follows one stops when it ends.
    let drag_serial = StoredValue::new(0u64);
    let wheel = StoredValue::new(Wheel::default());
    // The pointer moved to a point of the window with its button down.
    let drag_to = move |x: f64, y: f64| {
        let grain = terms.with_screen(id, |screen| {
            screen.selection.map(|selection| selection.grain())
        });
        let Some(grain) = grain else { return };
        let Some(place) = place_at(x, y, grain == Grain::Cells) else {
            return;
        };
        terms.with_screen(id, |screen| {
            let state = screen.parser.screen();
            if let Some(selection) = screen.selection.as_mut() {
                let before = selection.range();
                selection.reach(state, place);
                if selection.range() != before {
                    screen.rev.update(|rev| *rev += 1);
                }
            }
        });
    };
    // While the pointer is held beyond the top or the bottom of the view,
    // the view follows it, and the selection with it.
    let follow = move || {
        if !dragging.get_value() {
            return;
        }
        let (x, y) = pointer_at.get_value();
        let Some(rect) = container
            .get_untracked()
            .map(|element| element.get_bounding_client_rect())
        else {
            return;
        };
        let line = cell.get_untracked().1.max(1.0);
        // Faster the further out the pointer is.
        let lines = if y < rect.top() {
            ((rect.top() - y) / line).ceil().min(6.0) as isize
        } else if y > rect.bottom() {
            -(((y - rect.bottom()) / line).ceil().min(6.0) as isize)
        } else {
            return;
        };
        if terms.with_screen(id, |screen| screen.scroll(lines)) {
            drag_to(x, y);
        }
    };
    let end_drag = move || {
        if !dragging.get_value() {
            return;
        }
        dragging.set_value(false);
        // A click that selected nothing leaves nothing selected.
        terms.with_screen(id, |screen| {
            if screen
                .selection
                .is_some_and(|selection| selection.range().is_none())
            {
                screen.selection = None;
                screen.rev.update(|rev| *rev += 1);
            }
        });
    };
    // Looks every moment whether the view has to follow, for as long as
    // the drag that started it lasts. The timer is nobody's: a view that
    // goes away mid-drag ends it by no longer answering.
    fn keep_following(
        serial: u64,
        current: StoredValue<u64>,
        dragging: StoredValue<bool>,
        follow: impl Fn() + Copy + 'static,
    ) {
        quark_ui_kit::util::later(60, move || {
            let still =
                current.try_get_value() == Some(serial) && dragging.try_get_value() == Some(true);
            if still {
                follow();
                keep_following(serial, current, dragging, follow);
            }
        });
    }
    // The file reference under the pointer, if what is written there is one.
    let reference_at = move |event: &web_sys::MouseEvent| -> Option<FileRef> {
        let (row, col) = pointed(f64::from(event.client_x()), f64::from(event.client_y()))?;
        if row < 0.0 || col < 0.0 {
            return None;
        }
        let (row, col) = (row.floor() as usize, col.floor() as usize);
        let text = terms.with_screen(id, |screen| {
            let state = screen.parser.screen();
            let (_, cols) = state.size();
            state.rows(0, cols.get()).nth(row)
        })?;
        file_ref_at(&text, col)
    };
    // Open the file a line of output mentions, at the place it names.
    let open_reference = move |reference: FileRef| {
        spawn(async move {
            let absolute = reference.path.starts_with(['/', '\\'])
                || reference.path.as_bytes().get(1) == Some(&b':');
            let path = if absolute {
                Some(reference.path.clone())
            } else {
                app.workspace.with_untracked(|workspace| {
                    workspace.as_ref().map(|workspace| {
                        quark_ui_kit::util::join_path(
                            &workspace.root,
                            reference.path.trim_start_matches("./"),
                        )
                    })
                })
            };
            let Some(path) = path else { return };
            // A file, not a folder.
            if api::fs_stat(&path).await.is_err() || api::fs_read_dir(&path).await.is_ok() {
                return app.info(format!("{} is not a file in this folder.", reference.path));
            }
            let at = reference.line.map(|line| {
                quark_protocol::Range::point(quark_protocol::Pos::new(
                    line - 1,
                    reference.col.unwrap_or(1).saturating_sub(1),
                ))
            });
            app.open_file(path, at);
        });
    };
    let paste = move |text: String| {
        let bracketed = terms.with_screen(id, |screen| screen.parser.screen().bracketed_paste());
        let text = text.replace("\r\n", "\r").replace('\n', "\r");
        send(if bracketed {
            format!("\x1b[200~{text}\x1b[201~")
        } else {
            text
        });
    };
    // Put what is selected on the clipboard. Returns whether there was
    // anything to put there.
    let copy_selection = move || -> bool {
        let Some(selected) = terms.with_screen(id, Screen::selected_text) else {
            return false;
        };
        spawn(async move {
            if let Err(error) = api::clipboard_write(&selected).await {
                app.error("Could not copy", &error);
            }
        });
        true
    };
    let has_selection = move || {
        terms.with_screen(id, |screen| {
            screen
                .selection
                .is_some_and(|selection| selection.range().is_some())
        })
    };
    let clear_selection = move || {
        terms.with_screen(id, |screen| {
            if screen.selection.take().is_some() {
                screen.rev.update(|rev| *rev += 1);
            }
        });
    };
    let select_all = move || {
        terms.with_screen(id, |screen| {
            screen.selection = Some(Selection::all(screen.parser.screen()));
            screen.rev.update(|rev| *rev += 1);
        });
    };
    // The keys that are the terminal's own whether or not a program reads
    // the keyboard: copying, selecting everything, paging through what
    // scrolled away. Returns whether the key was one of them.
    let own_key = move |event: &web_sys::KeyboardEvent| -> bool {
        let key = event.key().to_ascii_lowercase();
        let (ctrl, shift, meta) = (event.ctrl_key(), event.shift_key(), event.meta_key());
        let command = if quark_ui_kit::util::is_mac() {
            meta
        } else {
            ctrl && shift
        };
        if shift && !ctrl && !event.alt_key() && !meta {
            let pages = match key.as_str() {
                "pageup" => 1isize,
                "pagedown" => -1,
                _ => 0,
            };
            if pages != 0 {
                terms.with_screen(id, |screen| {
                    let (rows, _) = screen.parser.screen().size();
                    let step = (rows.get() as isize).saturating_sub(2).max(1);
                    screen.scroll(pages * step);
                });
                return true;
            }
        }
        match key.as_str() {
            "c" if command => {
                copy_selection();
                true
            }
            // Ctrl+C copies while something is selected, and lets go of
            // it; otherwise it is the program's to have.
            "c" if ctrl && !shift && !event.alt_key() && has_selection() => {
                copy_selection();
                clear_selection();
                true
            }
            "a" if command => {
                select_all();
                true
            }
            _ => false,
        }
    };

    let rows_html = move || {
        rev.get();
        terms.with_screen(id, |screen| {
            let selected = screen.selection.and_then(|selection| selection.range());
            screen_html(screen.parser.screen(), selected)
        })
    };
    // How far the view is through the buffer, for the scrollbar: where its
    // thumb begins and how long it is, as fractions. `None` while nothing
    // has scrolled away.
    let bar = Memo::new(move |_| {
        rev.get();
        terms.with_screen(id, |screen| {
            let state = screen.parser.screen();
            let len = state.scrollback_len();
            if len == 0 || state.alternate_screen() {
                return None;
            }
            let total = term_grid::total_lines(state) as f64;
            let rows = total - len as f64;
            Some((term_grid::top_line(state) as f64 / total, rows / total))
        })
    });
    let bar_drag = StoredValue::new(false);
    // Put the middle of the view where the pointer is on the scrollbar.
    let bar_to = move |event: &web_sys::PointerEvent| {
        let Some(track) = event
            .current_target()
            .and_then(|target| wasm_bindgen::JsCast::dyn_into::<web_sys::Element>(target).ok())
        else {
            return;
        };
        let rect = track.get_bounding_client_rect();
        if rect.height() <= 0.0 {
            return;
        }
        let at = ((f64::from(event.client_y()) - rect.top()) / rect.height()).clamp(0.0, 1.0);
        terms.with_screen(id, |screen| {
            let state = screen.parser.screen();
            let len = state.scrollback_len();
            let total = term_grid::total_lines(state);
            let rows = total - len;
            let top = ((at * total as f64) - rows as f64 / 2.0)
                .round()
                .clamp(0.0, len as f64) as usize;
            let before = state.scrollback();
            screen.parser.screen_mut().set_scrollback(len - top);
            if screen.parser.screen().scrollback() != before {
                screen.rev.update(|rev| *rev += 1);
            }
        });
    };
    let cursor_style = move || {
        rev.get();
        let (cell_width, line) = cell.get();
        terms.with_screen(id, |screen| {
            let state = screen.parser.screen();
            if state.hide_cursor() || state.scrollback() > 0 {
                return "display:none".to_owned();
            }
            let (row, col) = state.cursor_position();
            format!(
                "top:{:.1}px;left:{:.2}px;width:{:.2}px;height:{:.1}px",
                f64::from(row) * line,
                8.0 + f64::from(col) * cell_width,
                cell_width,
                line
            )
        })
    };

    let scrolled_up = Signal::derive(move || {
        rev.get();
        terms.with_screen(id, |screen| screen.parser.screen().scrollback() > 0)
    });
    let cursor_blink =
        Signal::derive(move || app.settings.with(|settings| settings.terminal.cursor_blink));

    view! {
        <div
            node_ref=container
            class="term code min-h-0 min-w-0 flex-1 outline-none"
            data-keys="terminal"
            data-focused=move || focused.get().then_some("")
            // A terminal nobody types into still takes the keyboard, for
            // copying what it shows.
            tabindex=(!interactive).then_some("0")
            style=move || {
                let (size, line) = font.get();
                format!("font-size:{size}px;line-height:{line}px")
            }
            on:click=move |event| {
                // With Ctrl (Command on a Mac), a click on a file's name
                // in the output opens that file.
                let jump = if quark_ui_kit::util::is_mac() { event.meta_key() } else { event.ctrl_key() };
                if jump && let Some(reference) = reference_at(&event) {
                    open_reference(reference);
                }
            }
            on:pointerdown=move |event| {
                if event.button() != 0 {
                    return;
                }
                // The selection is the terminal's own: the page's would be
                // gone with the next line of output.
                event.prevent_default();
                let focus_target: Option<web_sys::HtmlElement> = if interactive {
                    input.get_untracked().map(Into::into)
                } else {
                    container.get_untracked().map(Into::into)
                };
                if let Some(element) = focus_target {
                    _ = element.focus();
                }
                let jump = if quark_ui_kit::util::is_mac() { event.meta_key() } else { event.ctrl_key() };
                if jump {
                    // The click that follows opens what is under it.
                    return;
                }
                let (x, y) = (f64::from(event.client_x()), f64::from(event.client_y()));
                let Some(cell_place) = place_at(x, y, false) else { return };
                // Clicks in quick succession on one cell: a word, then a line.
                let now = js_sys::Date::now();
                let (before, at, count) = clicks.get_value();
                let count = if now - before < 450.0 && at == cell_place { count % 3 + 1 } else { 1 };
                clicks.set_value((now, cell_place, count));
                let grain = match count {
                    2 => Grain::Words,
                    3 => Grain::Lines,
                    _ => Grain::Cells,
                };
                let place = if grain == Grain::Cells { place_at(x, y, true).unwrap_or(cell_place) } else { cell_place };
                let extend = event.shift_key();
                terms.with_screen(id, |screen| {
                    let state = screen.parser.screen();
                    match screen.selection.as_mut() {
                        // With Shift, a click goes on from where the selection began.
                        Some(selection) if extend => selection.reach(state, place),
                        _ => screen.selection = Some(Selection::begin(state, place, grain)),
                    }
                    screen.rev.update(|rev| *rev += 1);
                });
                dragging.set_value(true);
                pointer_at.set_value((x, y));
                if let Some(element) = container.get_untracked() {
                    _ = element.set_pointer_capture(event.pointer_id());
                }
                let serial = drag_serial.get_value() + 1;
                drag_serial.set_value(serial);
                keep_following(serial, drag_serial, dragging, follow);
            }
            on:pointermove=move |event| {
                if dragging.get_value() {
                    let (x, y) = (f64::from(event.client_x()), f64::from(event.client_y()));
                    pointer_at.set_value((x, y));
                    drag_to(x, y);
                }
            }
            on:pointerup=move |event| {
                if !dragging.get_value() {
                    return;
                }
                if let Some(element) = container.get_untracked() {
                    _ = element.release_pointer_capture(event.pointer_id());
                }
                end_drag();
                if app.settings.with_untracked(|settings| settings.terminal.copy_on_select) {
                    copy_selection();
                }
            }
            on:pointercancel=move |_| end_drag()
            on:keydown=move |event| {
                // An interactive terminal's keys go through its input.
                if !interactive && own_key(&event) {
                    event.prevent_default();
                    event.stop_propagation();
                }
            }
            on:wheel=move |event| {
                let (rows, alternate, mode, encoding, application_cursor) = terms.with_screen(id, |screen| {
                    let state = screen.parser.screen();
                    (
                        usize::from(state.size().0.get()),
                        state.alternate_screen(),
                        state.mouse_protocol_mode(),
                        state.mouse_protocol_encoding(),
                        state.application_cursor(),
                    )
                });
                let mut turned = wheel.get_value();
                let lines = turned.lines(event.delta_y(), event.delta_mode(), rows);
                wheel.set_value(turned);
                if lines == 0 {
                    return;
                }
                event.prevent_default();
                let steps = lines.unsigned_abs().min(12);
                if interactive {
                    // A program that asked for the mouse is told; one that
                    // fills the screen (an editor, a pager) has nothing
                    // that scrolled away and gets arrow keys instead.
                    let under = pointed(f64::from(event.client_x()), f64::from(event.client_y()))
                        .map(|(row, col)| (row.max(0.0) as u16, col.max(0.0) as u16));
                    if let Some((row, col)) = under
                        && let Some(report) = term_grid::wheel_report(mode, encoding, lines < 0, col, row)
                    {
                        return write(report.repeat(steps));
                    }
                    if alternate {
                        let key = match (lines < 0, application_cursor) {
                            (true, false) => "\x1b[A",
                            (true, true) => "\x1bOA",
                            (false, false) => "\x1b[B",
                            (false, true) => "\x1bOB",
                        };
                        return write(key.repeat(steps));
                    }
                }
                terms.with_screen(id, |screen| screen.scroll(-lines));
            }
            on:contextmenu=move |event| {
                let mut items = Vec::new();
                // The file named under the pointer, if any.
                if let Some(reference) = reference_at(&event) {
                    let label = match reference.line {
                        Some(line) => format!("Open {}, line {line}", quark_ui_kit::util::file_name(&reference.path)),
                        None => format!("Open {}", quark_ui_kit::util::file_name(&reference.path)),
                    };
                    items.push(
                        MenuItem::action(label, move || open_reference(reference.clone()))
                            .icon("open_in_new")
                            .keys(Some(if quark_ui_kit::util::is_mac() { "\u{2318}+Click".into() } else { "Ctrl+Click".into() })),
                    );
                    items.push(MenuItem::Separator);
                }
                let mac = quark_ui_kit::util::is_mac();
                items.push(
                    MenuItem::action("Copy", move || {
                        copy_selection();
                    })
                    .icon("content_copy")
                    .keys(Some(if mac { "\u{2318}C".into() } else { "Ctrl+Shift+C".into() }))
                    .disabled(!has_selection()),
                );
                items.push(
                    MenuItem::action("Select all", select_all)
                        .icon("select_all")
                        .keys(Some(if mac { "\u{2318}A".into() } else { "Ctrl+Shift+A".into() })),
                );
                if interactive {
                    items.push(
                        MenuItem::action("Paste", move || {
                            spawn(async move {
                                if let Ok(text) = api::clipboard_read().await {
                                    paste(text);
                                }
                            });
                        })
                        .icon("content_paste")
                        .keys(Some("Ctrl+Shift+V".into())),
                    );
                    items.push(MenuItem::Separator);
                    items.push(MenuItem::command(app, "terminal.new"));
                    items.push(MenuItem::command(app, "terminal.kill").danger());
                }
                context_menu(app, &event, items);
            }
        >
            <span node_ref=probe class="pointer-events-none invisible absolute whitespace-pre" aria-hidden="true">
                {"0".repeat(100)}
            </span>
            <div class="px-2" inner_html=rows_html></div>
            // Where the view is in what has scrolled away, and a handle on it.
            <Show when=move || bar.with(Option::is_some)>
                <div
                    class="term-bar"
                    data-dragging=move || bar_drag.get_value().then_some("")
                    on:pointerdown=move |event| {
                        if event.button() != 0 {
                            return;
                        }
                        event.prevent_default();
                        event.stop_propagation();
                        bar_drag.set_value(true);
                        if let Some(track) = event
                            .current_target()
                            .and_then(|target| wasm_bindgen::JsCast::dyn_into::<web_sys::Element>(target).ok())
                        {
                            _ = track.set_pointer_capture(event.pointer_id());
                        }
                        bar_to(&event);
                    }
                    on:pointermove=move |event| {
                        if bar_drag.get_value() {
                            bar_to(&event);
                        }
                    }
                    on:pointerup=move |event| {
                        event.stop_propagation();
                        bar_drag.set_value(false);
                    }
                    on:pointercancel=move |_| bar_drag.set_value(false)
                    on:click=move |event| event.stop_propagation()
                >
                    <div
                        class="term-thumb"
                        style=move || {
                            let (top, length) = bar.get().unwrap_or((0.0, 1.0));
                            format!("top:{:.3}%;height:{:.3}%", top * 100.0, length * 100.0)
                        }
                    ></div>
                </div>
            </Show>
            <div
                class="term-cursor"
                data-blink=move || cursor_blink.get().then_some("")
                style=cursor_style
            ></div>
            <Show when=move || scrolled_up.get()>
                <button
                    type="button"
                    class="btn btn-tonal btn-sm absolute right-3 bottom-2 z-10 shadow-sm"
                    on:click=move |event| {
                        event.stop_propagation();
                        terms.with_screen(id, |screen| {
                            screen.parser.screen_mut().set_scrollback(0);
                            screen.rev.update(|rev| *rev += 1);
                        });
                        if interactive
                            && let Some(element) = input.get_untracked()
                        {
                            _ = element.focus();
                        }
                    }
                >
                    <span class="icon text-[1rem]" aria-hidden="true">"arrow_downward"</span>
                    <span>"Jump to bottom"</span>
                </button>
            </Show>
            {interactive
                .then(|| {
                    view! {
                        <textarea
                            node_ref=input
                            class="ed-input"
                            style="top:0;left:0"
                            aria-label="Terminal input"
                            autocomplete="off"
                            autocapitalize="off"
                            spellcheck="false"
                            on:focus=move |_| focused.set(true)
                            on:blur=move |_| focused.set(false)
                            on:keydown=move |event| {
                                if event.is_composing() {
                                    return;
                                }
                                // Copying, selecting everything and paging through
                                // what scrolled away are the terminal's own.
                                if own_key(&event) {
                                    event.prevent_default();
                                    event.stop_propagation();
                                    return;
                                }
                                // Pasting is the input's: its paste event brings the text.
                                let pastes = if quark_ui_kit::util::is_mac() {
                                    event.meta_key()
                                } else {
                                    event.ctrl_key() && event.shift_key()
                                };
                                if pastes && event.key().eq_ignore_ascii_case("v") {
                                    return;
                                }
                                let application_cursor =
                                    terms.with_screen(id, |screen| screen.parser.screen().application_cursor());
                                if let Some(bytes) = key_bytes(&event, application_cursor) {
                                    event.prevent_default();
                                    event.stop_propagation();
                                    send(bytes);
                                }
                            }
                            on:input=move |event| {
                                let composing = wasm_bindgen::JsCast::dyn_ref::<web_sys::InputEvent>(&event)
                                    .is_some_and(web_sys::InputEvent::is_composing);
                                if composing {
                                    return;
                                }
                                if let Some(element) = input.get_untracked() {
                                    let text = element.value();
                                    element.set_value("");
                                    send(text);
                                }
                            }
                            on:compositionend=move |_| {
                                if let Some(element) = input.get_untracked() {
                                    let text = element.value();
                                    element.set_value("");
                                    send(text);
                                }
                            }
                            on:paste=move |event| {
                                event.prevent_default();
                                if let Some(text) = event.clipboard_data().and_then(|data| data.get_data("text/plain").ok()) {
                                    paste(text);
                                }
                            }
                        ></textarea>
                    }
                })}
        </div>
    }
}

/// The Terminal panel: the shells of this window.
#[component]
pub fn TerminalPanel() -> impl IntoView {
    let app = use_app();
    let terms = use_terms();
    let has_folder_or_home = move || app.info.with(|info| info.desktop);
    // Open a first shell when the panel is first shown — but not before
    // start-up has reopened the folder (the shell starts in it) and the
    // shells that outlived a reload have been found.
    // A panel that is simply there again when Quark starts leaves the
    // keyboard alone; one the user opens gets it.
    let at_startup = app.starting.get_untracked();
    Effect::new(move |done: Option<bool>| {
        if done == Some(true) {
            return true;
        }
        if app.starting.get() || !terms.found.get() {
            return false;
        }
        if terms
            .list
            .with_untracked(|list| !list.iter().any(|meta| meta.kind == TermKind::Shell))
        {
            terms.spawn_shell_with(!at_startup);
        }
        true
    });
    view! {
        <div class="flex min-h-0 flex-1">
            {move || match terms.active.get() {
                Some(id) => view! { <TerminalView id=id interactive=true /> }.into_any(),
                None => {
                    view! {
                        <EmptyState icon="terminal" title="No terminal open" hint="Start a shell in the folder you have open.">
                            <Button
                                label="New terminal"
                                icon="add"
                                kind=quark_ui_kit::ui::button::ButtonKind::Filled
                                disabled=Signal::derive(move || !has_folder_or_home())
                                on_click=move |_| terms.spawn_shell()
                            />
                        </EmptyState>
                    }
                        .into_any()
                }
            }}
            <div class="flex w-44 flex-none flex-col gap-0.5 overflow-y-auto border-l border-hairline p-1.5 font-sans">
                <For each=move || terms.shells() key=|meta| (meta.id, meta.exited) let:meta>
                    {
                        let id = meta.id;
                        view! {
                            <div
                                class="row group cursor-pointer pr-1"
                                role="tab"
                                aria-selected=move || if terms.active.get() == Some(id) { "true" } else { "false" }
                                on:click=move |_| terms.active.set(Some(id))
                            >
                                <span class="icon text-[1.0625rem]" aria-hidden="true">"terminal"</span>
                                <span class="min-w-0 flex-1 truncate text-xs">
                                    {meta.title.clone()}
                                    {meta.exited.map(|_| " (ended)")}
                                </span>
                                <button
                                    type="button"
                                    class="icon-btn icon-btn-sm size-5 text-current opacity-0 group-hover:opacity-100"
                                    aria-label="Close the terminal"
                                    data-tip="Close"
                                    on:click=move |event| {
                                        event.stop_propagation();
                                        terms.kill(id);
                                    }
                                >
                                    <span class="icon" aria-hidden="true">"close"</span>
                                </button>
                            </div>
                        }
                    }
                </For>
                <button type="button" class="row state mt-0.5 text-xs text-on-surface-variant" on:click=move |_| terms.spawn_shell()>
                    <span class="icon text-[1.0625rem]" aria-hidden="true">"add"</span>
                    <span>"New terminal"</span>
                </button>
            </div>
        </div>
    }
}

/// The Run log: the output of build and run tasks.
#[component]
pub fn RunLogPanel() -> impl IntoView {
    let app = use_app();
    let terms = use_terms();
    let tasks = Memo::new(move |_| {
        terms.list.with(|list| {
            list.iter()
                .filter(|meta| matches!(meta.kind, TermKind::Task { .. }))
                .cloned()
                .collect::<Vec<_>>()
        })
    });
    let shown = Memo::new(move |_| {
        let wanted = terms.shown_task.get();
        tasks.with(|tasks| {
            tasks
                .iter()
                .find(|meta| Some(meta.id) == wanted)
                .or(tasks.last())
                .cloned()
        })
    });
    view! {
        {move || match shown.get() {
            None => {
                view! {
                    <EmptyState
                        icon="receipt_long"
                        title="Nothing has run yet"
                        hint="Press Run or Build at the top of the editor; the output appears here."
                    >
                        <Button
                            label="Run"
                            icon="play_arrow"
                            kind=quark_ui_kit::ui::button::ButtonKind::Filled
                            on_click=move |_| {
                                app.exec("run.run");
                            }
                        />
                    </EmptyState>
                }
                    .into_any()
            }
            Some(meta) => {
                let TermKind::Task { run_id, spec } = meta.kind.clone() else { return ().into_any() };
                let label = spec.label.clone();
                let command = spec.detail.clone();
                let (icon, tone, status) = match meta.exited {
                    None => ("", "text-on-surface-variant", "Running".to_owned()),
                    Some(Some(0)) => ("check_circle", "text-success", "Finished".to_owned()),
                    Some(Some(code)) => ("error", "text-error", format!("Failed with exit code {code}")),
                    Some(None) => ("cancel", "text-on-surface-variant", "Stopped".to_owned()),
                };
                let took = meta.duration_ms.map(format_duration);
                let running = meta.exited.is_none();
                view! {
                    <div class="flex h-9 flex-none items-center gap-2 px-3 font-sans text-xs">
                        {if running {
                            view! { <Quarks color=true class="size-3.5" /> }.into_any()
                        } else {
                            view! { <span class=format!("icon icon-fill text-[1.0625rem] {tone}") aria-hidden="true">{icon}</span> }.into_any()
                        }}
                        <span class="font-[640]">{label}</span>
                        <span class=tone>{status}</span>
                        {took.map(|took| view! { <span class="text-on-surface-variant tabular-nums">{took}</span> })}
                        <span class="selectable min-w-0 flex-1 truncate font-mono text-on-surface-variant">{command}</span>
                        {move || {
                            let runs = tasks.get();
                            (runs.len() > 1)
                                .then(|| {
                                    view! {
                                        <button
                                            type="button"
                                            class="btn btn-text btn-sm"
                                            on:click=move |event| {
                                                let items = tasks
                                                    .get_untracked()
                                                    .into_iter()
                                                    .rev()
                                                    .map(|meta| {
                                                        let id = meta.id;
                                                        MenuItem::action(meta.title.clone(), move || terms.shown_task.set(Some(id)))
                                                            .checked(Some(id) == shown.get_untracked().map(|shown| shown.id))
                                                    })
                                                    .collect();
                                                open_menu_for(app, &event, items);
                                            }
                                        >
                                            "Earlier runs"
                                        </button>
                                    }
                                })
                        }}
                        {if running {
                            view! {
                                <Button label="Stop" icon="stop" small=true kind=quark_ui_kit::ui::button::ButtonKind::Tonal on_click=move |_| app.stop_task(run_id) />
                            }
                                .into_any()
                        } else {
                            view! {
                                <Button
                                    label="Run again"
                                    icon="replay"
                                    small=true
                                    kind=quark_ui_kit::ui::button::ButtonKind::Tonal
                                    on_click=move |_| {
                                        app.run_task((*spec).clone());
                                    }
                                />
                            }
                                .into_any()
                        }}
                    </div>
                    <TerminalView id=meta.id />
                }
                    .into_any()
            }
        }}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_references_in_output_are_recognised() {
        let found = |line: &str, needle: &str| {
            let at = line
                .find(needle)
                .map(|byte| line[..byte].chars().count())
                .unwrap();
            file_ref_at(line, at)
        };
        let reference = |path: &str, line: Option<u32>, col: Option<u32>| {
            Some(FileRef {
                path: path.to_owned(),
                line,
                col,
            })
        };
        // Rust and most compilers.
        assert_eq!(
            found("  --> src/main.rs:41:9", "main"),
            reference("src/main.rs", Some(41), Some(9))
        );
        // pytest and grep.
        assert_eq!(
            found("tests/test_x.py:12: AssertionError", "test_x"),
            reference("tests/test_x.py", Some(12), None)
        );
        // Python tracebacks: anywhere in the phrase.
        let traceback = "  File \"/home/ada/plot.py\", line 12, in main";
        assert_eq!(
            found(traceback, "plot"),
            reference("/home/ada/plot.py", Some(12), None)
        );
        assert_eq!(
            found(traceback, "line 12"),
            reference("/home/ada/plot.py", Some(12), None)
        );
        assert_eq!(found(traceback, "in main"), None);
        // Node: in brackets.
        assert_eq!(
            found("    at greet (/srv/app/web/app.js:3:10)", "app.js"),
            reference("/srv/app/web/app.js", Some(3), Some(10))
        );
        // TypeScript.
        assert_eq!(
            found("web/app.ts(12,5): error TS2322: no", "app.ts"),
            reference("web/app.ts", Some(12), Some(5))
        );
        // Windows paths keep their drive.
        assert_eq!(
            found("C:\\work\\app\\main.rs:7:1: warning", "main"),
            reference("C:\\work\\app\\main.rs", Some(7), Some(1))
        );
        // A bare path, and the sides of a diff.
        assert_eq!(
            found("modified:   README.md", "README"),
            reference("README.md", None, None)
        );
        assert_eq!(
            found("+++ b/src/lib.rs", "lib"),
            reference("src/lib.rs", None, None)
        );
        assert_eq!(
            found("Compiling ./target/debug", "target"),
            reference("./target/debug", None, None)
        );
        // Words, versions, addresses and times are not files.
        assert_eq!(found("Finished in 0.42s", "0.42s"), None);
        assert_eq!(found("hadron v0.3.0 built", "v0.3.0"), None);
        assert_eq!(found("see https://example.com/a.html", "example"), None);
        assert_eq!(found("running 1 test", "test"), None);
        assert_eq!(found("at 12:30:01 it stopped", "12:30"), None);
        assert_eq!(file_ref_at("short", 40), None);
    }

    fn html(input: &[u8]) -> String {
        let (rows, cols) = size(3, 20);
        let mut parser = vt100::Parser::new(rows, cols, 100);
        parser.process(input);
        screen_html(parser.screen(), None)
    }

    #[test]
    fn what_is_selected_is_marked_where_it_reaches() {
        let (rows, cols) = size(3, 20);
        let mut parser = vt100::Parser::new(rows, cols, 100);
        parser.process(b"\x1b[31mred\x1b[0m plain\r\n\r\nlast");
        let place = |line, col| Place { line, col };
        // From the middle of the coloured word to the middle of the last line.
        let out = screen_html(parser.screen(), Some((place(0, 1), place(2, 2))));
        let rows: Vec<&str> = out.split("</div>").collect();
        assert_eq!(
            rows[0],
            "<div class=\"term-row\"><span class=\"fg-1\">r</span><span class=\"sel fg-1\">ed</span>\
             <span class=\"sel\"> plain           </span>",
            "the selection reaches to the end of the line"
        );
        // An empty line in the middle shows that it is part of it.
        assert_eq!(
            rows[1],
            format!(
                "<div class=\"term-row\"><span class=\"sel\">{}</span>",
                " ".repeat(20)
            )
        );
        assert_eq!(
            rows[2],
            "<div class=\"term-row\"><span class=\"sel\">la</span>st"
        );
        // A cell with a background of its own shows the selection's instead.
        let mut parser = vt100::Parser::new(size(1, 10).0, size(1, 10).1, 0);
        parser.process(b"\x1b[44mab\x1b[0m");
        let out = screen_html(parser.screen(), Some((place(0, 0), place(0, 1))));
        assert!(
            out.contains("<span class=\"sel\">a</span><span class=\"bg-4\">b</span>"),
            "{out}"
        );
    }

    #[test]
    fn plain_text_and_empty_rows() {
        let out = html(b"hi <there>\r\n");
        assert!(
            out.starts_with("<div class=\"term-row\">hi &lt;there&gt;</div>"),
            "{out}"
        );
        assert_eq!(out.matches("term-row").count(), 3);
    }

    #[test]
    fn colours_and_attributes_become_spans() {
        let out = html(b"\x1b[1;32mok\x1b[0m \x1b[38;5;196mred\x1b[0m \x1b[48;2;1;2;3mbg\x1b[0m \x1b[7minv\x1b[0m");
        assert!(out.contains("<span class=\"fg-2 t-b\">ok</span>"), "{out}");
        assert!(
            out.contains("<span style=\"color:rgb(255 0 0);\">red</span>"),
            "{out}"
        );
        assert!(
            out.contains("<span style=\"background:rgb(1 2 3);\">bg</span>"),
            "{out}"
        );
        assert!(out.contains("<span class=\"t-inv\">inv</span>"), "{out}");
    }

    #[test]
    fn wide_characters_are_boxed() {
        let out = html("日本".as_bytes());
        assert_eq!(out.matches("width:2ch").count(), 2, "{out}");
    }

    #[test]
    fn the_indexed_palette() {
        assert_eq!(indexed_rgb(16), (0, 0, 0));
        assert_eq!(indexed_rgb(231), (255, 255, 255));
        assert_eq!(indexed_rgb(196), (255, 0, 0));
        assert_eq!(indexed_rgb(232), (8, 8, 8));
        assert_eq!(indexed_rgb(255), (238, 238, 238));
    }
}
