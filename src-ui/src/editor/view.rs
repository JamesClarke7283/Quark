// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! The code editor's view.
//!
//! The model (`quark-editor`) knows text and cursors; this draws them and
//! feeds it input. The document scrolls natively inside `.ed-scroll`; on
//! top of a spacer of the document's full size, a handful of absolutely
//! positioned layers hold only the visible lines: highlights, text, carets
//! and the gutter. A hidden `<textarea>` receives typing, composition and
//! clipboard events.

use std::fmt::Write as _;

use leptos::{html, prelude::*};
use quark_editor::{Command, Granularity, Selection};
use quark_protocol::{
    Pos, Range, Severity,
    debug::SourceBreakpoint,
    git::LineChangeKind,
    lang::{Diagnostic, DiagnosticTag},
};
use quark_ui_kit::{
    nav::NavPoint,
    prelude::*,
    state::{Command as UiCommand, CursorInfo},
    util::{is_mac, later, next_frame, use_element_size},
};
use wasm_bindgen::JsCast;

use super::{
    docs::{Doc, DocHandle, use_docs},
    find::{FindState, FindWidget},
    intel::{self, Intel},
    minimap,
    render::{self, Grid, Metrics},
    rows::LineWrap,
};

/// Lines rendered beyond the visible ones, so scrolling does not flash.
const OVERSCAN: usize = 6;

/// How many lines the cursor has to travel in one go for the place it left
/// to be worth coming back to ("Go back").
const FAR_JUMP: u32 = 10;

/// Width of the gutter's column for the marks that fold a block.
const FOLD_COLUMN: f64 = 14.0;

/// Pointer position in the document.
#[derive(Clone, Copy)]
enum Hit {
    Text(Pos),
    /// The gutter beside this line; `marker` when in the breakpoint
    /// column, `run` when in the column of the run markers, `fold` when in
    /// the column of the marks that fold a block.
    Gutter {
        line: u32,
        marker: bool,
        run: bool,
        fold: bool,
    },
}

/// The first line of what a problem says, short enough to stand beside
/// the code.
fn first_line(problem: &Diagnostic) -> String {
    const MOST: usize = 140;
    let line = problem.message.lines().next().unwrap_or_default().trim();
    if line.chars().count() > MOST {
        let start: String = line.chars().take(MOST - 1).collect();
        format!("{}\u{2026}", start.trim_end())
    } else {
        line.to_owned()
    }
}

/// Whether a problem is about blank space, which comes and goes on a line
/// that is being written: underlined and listed, but not spelled out there.
fn is_layout(problem: &Diagnostic) -> bool {
    problem.source == "ruff"
        && problem
            .code
            .as_deref()
            .is_some_and(|code| code.starts_with("W29") || code.starts_with("W39"))
}

/// An item's label in pieces, with whether each was typed: the letters
/// that were stand out in the list.
fn marked(label: &str, typed: &str) -> Vec<(String, bool)> {
    let positions = quark_editor::fuzzy_match(label, typed)
        .map(|found| found.positions)
        .unwrap_or_default();
    let mut pieces: Vec<(String, bool)> = Vec::new();
    for (at, c) in label.chars().enumerate() {
        let hit = positions.contains(&(at as u32));
        match pieces.last_mut() {
            Some((piece, marked)) if *marked == hit => piece.push(c),
            _ => pieces.push((c.to_string(), hit)),
        }
    }
    pieces
}

#[component]
pub fn CodeEditor(path: String, handle: DocHandle) -> impl IntoView {
    let app = use_app();
    let docs = use_docs();
    let root = NodeRef::<html::Div>::new();
    let scroller = NodeRef::<html::Div>::new();
    let input = NodeRef::<html::Textarea>::new();
    let probe = NodeRef::<html::Span>::new();

    let scroll = RwSignal::new(handle.with(|doc| doc.scroll).unwrap_or((0.0, 0.0)));
    let (width, height) = use_element_size(scroller);
    // The minimap needs room: a narrow editor keeps its width for text.
    let (whole_width, _) = use_element_size(root);
    let show_minimap = Memo::new(move |_| {
        app.settings.with(|settings| settings.editor.minimap) && whole_width.get() >= 560.0
    });
    let focused = RwSignal::new(false);
    let composing = RwSignal::new(false);
    let blink = RwSignal::new(true);
    let activity = StoredValue::new(0u32);
    let cell = RwSignal::new(8.0_f64);
    let find = FindState::new();
    let dragging = StoredValue::new(false);
    // The pointer is over the gutter: the marks that fold a block show.
    let over_gutter = RwSignal::new(false);
    let path = StoredValue::new(path);
    let intel = Intel::new();

    // ---- Metrics -------------------------------------------------------
    let font = Memo::new(move |_| {
        app.settings.with(|settings| {
            let zoom = f64::from(settings.theme.zoom.clamp(0.7, 1.6));
            let size = f64::from(settings.editor.font_size.clamp(8.0, 40.0)) * zoom;
            let line = (size * f64::from(settings.editor.line_height.clamp(1.0, 3.0))).round();
            (
                size,
                line,
                settings.editor.font_family.clone(),
                settings.editor.ligatures,
            )
        })
    });
    let line_count = Memo::new(move |_| {
        handle.text_rev.track();
        handle.with(|doc| doc.editor.len_lines()).unwrap_or(1)
    });
    let show_numbers =
        Memo::new(move |_| app.settings.with(|settings| settings.editor.line_numbers));
    let folding = Memo::new(move |_| app.settings.with(|settings| settings.editor.folding));
    // Room in the gutter for the marks that fold a block.
    let fold_column = move || if folding.get() { FOLD_COLUMN } else { 0.0 };
    let metrics = Memo::new(move |_| {
        let (_, line, ..) = font.get();
        let cell = cell.get().max(1.0);
        let digits = line_count.get().max(1).to_string().len().max(3) as f64;
        // Breakpoints, run markers, numbers, fold marks, change bar.
        let gutter = if show_numbers.get() {
            34.0 + digits * cell + 14.0 + fold_column()
        } else {
            42.0 + fold_column()
        };
        Metrics {
            line,
            cell,
            gutter: gutter.round(),
            pad: 6.0,
        }
    });
    let measure = move || {
        if let Some(span) = probe.get_untracked() {
            let measured = span.get_bounding_client_rect().width() / 100.0;
            if measured > 1.0 && (measured - cell.get_untracked()).abs() > 0.001 {
                cell.set(measured);
            }
        }
    };
    Effect::new(move |_| {
        font.track();
        measure();
        // The font may still be loading on first paint.
        for delay in [120u64, 600, 2000] {
            _ = set_timeout(measure, std::time::Duration::from_millis(delay));
        }
    });

    let line_text = move |line: usize| handle.with(|doc| doc.editor.line(line)).unwrap_or_default();

    // ---- Rows: wrapped lines and folded blocks ------------------------------
    let wrapping = Memo::new(move |_| {
        handle.rev.track();
        let setting = app.settings.with(|settings| settings.editor.word_wrap);
        handle.with(|doc| doc.wraps(setting)).unwrap_or(false)
    });
    // The cells a row holds when lines are wrapped: what fits beside the
    // gutter, less one for the space a row may end with and a little for
    // the scroll bar.
    let wrap_width = Memo::new(move |_| {
        if !wrapping.get() {
            return None;
        }
        let m = metrics.get();
        let room = width.get() - m.gutter - m.pad - 14.0;
        if width.get() < 1.0 {
            // Not measured yet: no telling.
            return handle.with(|doc| doc.rows.wrap()).flatten();
        }
        Some(((room / m.cell).floor() as i64 - 1).max(16) as u32)
    });
    Effect::new(move |_| {
        handle.load.track();
        let wrap = wrap_width.get();
        if handle.update(|doc| doc.set_wrap(wrap)) == Some(true) {
            handle.touch();
        }
    });
    let total_rows = Memo::new(move |_| {
        handle.rev.track();
        handle.with(Doc::total_rows).unwrap_or(1)
    });

    // ---- What is visible ----------------------------------------------------
    let visible = Memo::new(move |_| {
        let m = metrics.get();
        let (top, _) = scroll.get();
        let count = line_count.get();
        let rows = total_rows.get();
        handle.rev.track();
        let over = OVERSCAN as u32;
        let first_row = ((top / m.line).floor() as u32).saturating_sub(over);
        let last_row = (((top + height.get().max(m.line)) / m.line).ceil() as u32 + over).min(rows);
        // The lines on those rows. Lines folded away between them are
        // left out when the rows are drawn.
        handle
            .with(|doc| {
                let first = doc.rows.line_at(first_row).min(count);
                let last = match last_row.checked_sub(1) {
                    Some(row) if row >= first_row => (doc.rows.line_at(row) + 1).min(count),
                    _ => first,
                };
                (first, last.max(first))
            })
            .unwrap_or((0, 0))
    });
    let content_width = Memo::new(move |_| {
        // The longest visible line decides how far one can scroll sideways;
        // it only ever grows while the document stays open. Wrapped lines
        // are never wider than the view.
        if wrap_width.get().is_some() {
            return 0.0;
        }
        handle.rev.track();
        let (first, last) = visible.get();
        let m = metrics.get();
        let widest = handle
            .with(|doc| (first..last).map(|line| doc.width(line)).max().unwrap_or(0))
            .unwrap_or(0);
        m.gutter + m.pad + f64::from(widest + 8) * m.cell
    });
    let max_width = RwSignal::new(0.0_f64);
    Effect::new(move |_| {
        let wanted = content_width.get();
        if wanted > max_width.get_untracked() || wrap_width.get().is_some() {
            max_width.set(wanted);
        }
    });
    let scroll_past_end = Memo::new(move |_| {
        app.settings
            .with(|settings| settings.editor.scroll_past_end)
    });
    let total_height = Memo::new(move |_| {
        let m = metrics.get();
        let lines = f64::from(total_rows.get()) * m.line;
        if scroll_past_end.get() {
            lines + (height.get() - 2.0 * m.line).max(0.0)
        } else {
            lines + m.line
        }
    });

    // ---- Keeping the cursor in view ------------------------------------------------
    let reveal_cursor = move |center: bool| {
        let Some(element) = scroller.get_untracked() else {
            return;
        };
        let Some((row, cell)) = handle.with(|doc| doc.place(doc.editor.primary().head)) else {
            return;
        };
        let m = metrics.get_untracked();
        let x = m.x(cell);
        let y = m.y(row);
        let (view_width, view_height) = (
            f64::from(element.client_width()),
            f64::from(element.client_height()),
        );
        let (mut top, mut left) = (
            f64::from(element.scroll_top()),
            f64::from(element.scroll_left()),
        );
        if center {
            top = (y - view_height / 2.0 + m.line).max(0.0);
        } else if y < top + m.line {
            top = (y - m.line).max(0.0);
        } else if y + 2.0 * m.line > top + view_height {
            top = y + 2.0 * m.line - view_height;
        }
        let text_width = (view_width - m.gutter - m.pad).max(m.cell * 4.0);
        if x < left + m.cell * 2.0 {
            left = (x - m.cell * 6.0).max(0.0);
        } else if x > left + text_width - m.cell * 3.0 {
            left = x - text_width + m.cell * 6.0;
        }
        element.set_scroll_top(top.round() as i32);
        element.set_scroll_left(left.round() as i32);
    };

    let poke = move || {
        // Typing shows a steady caret; it blinks again after a pause.
        blink.set(false);
        let stamp = activity.get_value().wrapping_add(1);
        activity.set_value(stamp);
        later(550, move || {
            if activity.try_get_value() == Some(stamp) {
                blink.try_set(true);
            }
        });
    };

    // The cursor went from `before` to where it is now in one go: when
    // that is far, the place it left is one to come back to.
    let jumped_from = move |before: Pos| {
        let Some(after) = handle.with(|doc| doc.editor.primary().head) else {
            return;
        };
        if before.line.abs_diff(after.line) >= FAR_JUMP {
            app.nav_leave_at(NavPoint::new(path.get_value(), before));
        }
    };

    // Run a command on the model and deal with everything that follows.
    let run = move |command: Command| {
        let leaps = matches!(
            command,
            Command::MoveDocStart { extend: false }
                | Command::MoveDocEnd { extend: false }
                | Command::MoveToMatchingBracket { extend: false }
        );
        let before = handle.with(|doc| doc.editor.primary().head);
        let changes = handle
            .update(|doc| {
                let changes = doc.exec(command);
                // What the cursor is in is never folded away.
                doc.reveal_cursors();
                changes
            })
            .unwrap_or_default();
        docs.changed(handle, changes);
        poke();
        reveal_cursor(false);
        if let Some(before) = before.filter(|_| leaps) {
            jumped_from(before);
        }
    };

    // ---- Restoring scroll, reveal requests, status bar ------------------------------
    Effect::new(move |_| {
        if let (Some(element), Some((top, left))) = (scroller.get(), handle.with(|doc| doc.scroll))
        {
            element.set_scroll_top(top as i32);
            element.set_scroll_left(left as i32);
        }
    });
    on_cleanup(move || {
        let position = scroll.get_untracked();
        handle.update(|doc| doc.scroll = position);
        if app.active_path_untracked().as_deref() != Some(path.get_value().as_str()) {
            return;
        }
        app.editor_focused.set(false);
    });
    Effect::new(move |_| {
        let Some(request) = app.reveal.get() else {
            return;
        };
        if request.path != path.get_value() {
            return;
        }
        // A request without a place is for the keyboard alone: the cursor
        // stays where the user left it.
        if let Some(wanted) = request.range {
            handle.update(|doc| {
                let range =
                    Range::new(doc.editor.clamp(wanted.start), doc.editor.clamp(wanted.end));
                doc.editor.select_range(range);
                doc.reveal_cursors();
            });
            handle.touch();
        }
        app.reveal.set(None);
        // After layout, so the scroller has its size. Clearing the request
        // above runs this effect again, which would cancel a frame callback
        // that belonged to it: hence one that belongs to nobody.
        next_frame(move || {
            // The view may be gone by then (a tab closed at once).
            if scroller.try_get_untracked().flatten().is_none() {
                return;
            }
            if request.range.is_some() {
                reveal_cursor(true);
            }
            if request.focus
                && let Some(element) = input.get_untracked()
            {
                _ = element.focus();
            }
        });
    });
    Effect::new(move |_| {
        handle.rev.track();
        if app.active_path().as_deref() != Some(path.get_value().as_str()) {
            return;
        }
        let info = handle.with(|doc| {
            let primary = doc.editor.primary();
            let selected: usize = doc
                .editor
                .selections()
                .iter()
                .filter(|selection| !selection.is_empty())
                .map(|selection| doc.editor.slice(selection.range()).chars().count())
                .sum();
            CursorInfo {
                path: doc.path.clone(),
                line: primary.head.line,
                col: primary.head.col,
                selected: selected as u32,
                cursors: doc.editor.selections().len() as u32,
                language: doc.language.display_name().to_owned(),
                eol: doc.eol,
                encoding: doc.encoding.clone(),
                insert_spaces: doc.options.insert_spaces,
                tab_size: doc.options.tab_size,
            }
        });
        if app.cursor.with_untracked(|current| *current != info) {
            app.cursor.set(info);
        }
    });

    // ---- Find -------------------------------------------------------------------------
    let refresh_find = move || {
        if !find.open.get_untracked() {
            find.matches.set(Vec::new());
            return;
        }
        let query = find.query();
        match handle.with(|doc| doc.editor.find(&query, 10_000)) {
            Some(Ok(matches)) => {
                find.error.set(None);
                find.matches.set(matches);
            }
            Some(Err(message)) => {
                find.error.set(Some(message));
                find.matches.set(Vec::new());
            }
            None => {}
        }
    };
    Effect::new(move |_| {
        find.open.track();
        find.pattern.track();
        find.case.track();
        find.word.track();
        find.regex.track();
        handle.text_rev.track();
        refresh_find();
    });
    let find_step = move |forward: bool| {
        let matches = find.matches.get_untracked();
        if matches.is_empty() {
            return;
        }
        let Some(primary) = handle.with(|doc| doc.editor.primary()) else {
            return;
        };
        let index = if forward {
            matches
                .iter()
                .position(|found| found.start >= primary.end() && *found != primary.range())
                .unwrap_or(0)
        } else {
            matches
                .iter()
                .rposition(|found| found.end <= primary.start() && *found != primary.range())
                .unwrap_or(matches.len() - 1)
        };
        handle.update(|doc| {
            doc.editor.select_range(matches[index]);
            doc.reveal_cursors();
        });
        handle.touch();
        reveal_cursor(false);
        jumped_from(primary.head);
    };
    let open_find = move |with_replace: bool| {
        // Seed the field with the selection, as other editors do.
        let seed = handle
            .with(|doc| {
                let primary = doc.editor.primary();
                let text = doc.editor.slice(primary.range());
                (!text.is_empty() && !text.contains('\n')).then_some(text)
            })
            .flatten();
        if let Some(seed) = seed {
            find.pattern.set(seed);
        }
        find.replace_open
            .set(with_replace || find.replace_open.get_untracked());
        find.open.set(true);
        // This editor's own field: beside it there may be another editor
        // with a search of its own.
        next_frame(move || {
            let field = root
                .try_get_untracked()
                .flatten()
                .and_then(|root| root.query_selector("[data-find-input]").ok().flatten());
            if let Some(field) = field {
                quark_ui_kit::util::focus(&field);
            }
        });
    };
    let close_find = move || {
        find.open.set(false);
        if let Some(element) = input.get_untracked() {
            _ = element.focus();
        }
    };
    let replace_one = move || {
        let query = find.query();
        let replacement = find.replacement.get_untracked();
        let Some(primary) = handle.with(|doc| doc.editor.primary().range()) else {
            return;
        };
        if find
            .matches
            .with_untracked(|matches| matches.contains(&primary))
        {
            match handle.update(|doc| doc.editor.replace_match(&query, primary, &replacement)) {
                Some(Ok(changes)) => docs.changed(handle, changes),
                Some(Err(message)) => find.error.set(Some(message)),
                None => {}
            }
            refresh_find();
        }
        find_step(true);
    };
    let replace_all = move || {
        let query = find.query();
        let replacement = find.replacement.get_untracked();
        match handle.update(|doc| doc.editor.replace_all(&query, &replacement)) {
            Some(Ok((count, changes))) => {
                docs.changed(handle, changes);
                app.info(format!(
                    "Replaced {}",
                    quark_ui_kit::util::plural(count, "match", "matches")
                ));
            }
            Some(Err(message)) => find.error.set(Some(message)),
            None => {}
        }
    };

    // ---- Commands other parts of the interface can run on this editor ------------------
    // They belong to the editor the user works in. With two editors side
    // by side, each takes them over when the user turns to it and gives
    // them up when the user leaves: registered inside the effect, they go
    // when it runs again.
    let current =
        Memo::new(move |_| app.active_path().as_deref() == Some(path.get_value().as_str()));
    Effect::new(move |_| {
        if !current.get() {
            return;
        }
        let is_me =
            move || app.active_path_untracked().as_deref() == Some(path.get_value().as_str());
        // Where the caret is in the window, for menus that open at it.
        let caret_on_screen = move || -> (f64, f64) {
            let Some(element) = scroller.get_untracked() else {
                return (200.0, 200.0);
            };
            let rect = element.get_bounding_client_rect();
            let m = metrics.get_untracked();
            let (row, cell) = handle
                .with(|doc| doc.place(doc.editor.primary().head))
                .unwrap_or_default();
            (
                rect.left() + m.gutter + m.pad + m.x(cell) - f64::from(element.scroll_left()),
                rect.top() + m.y(row + 1) - f64::from(element.scroll_top()) + 4.0,
            )
        };
        // The editing commands, for the palette. The editor handles their
        // keys itself, so the shortcuts are only shown here.
        let edit = move |id: &'static str,
                         title: &'static str,
                         keys: &'static str,
                         command: fn() -> Command| {
            UiCommand::new(id, "Edit", title, move || {
                if is_me() {
                    run(command());
                    intel.dismiss();
                }
            })
            .shown_keys(keys)
            .when(When::EditorOpen)
        };
        let go = move |target: intel::Target| {
            move || {
                if is_me() {
                    let (x, y) = caret_on_screen();
                    intel::go_to(app, target, path.get_value(), handle, x, y);
                }
            }
        };
        // To the next problem of the file or the one before, and say what
        // it is.
        let go_problem = move |forward: bool| {
            if !is_me() {
                return;
            }
            let Some(before) = handle.with(|doc| doc.editor.primary().head) else {
                return;
            };
            let problems = app
                .diagnostics
                .with_untracked(|store| store.of(&path.get_value()));
            let Some(problem) = intel::neighbour_problem(&problems, before, forward).cloned()
            else {
                return app.info("There are no problems in this file.");
            };
            intel.dismiss();
            let at = problem.range.start;
            handle.update(|doc| {
                doc.editor.set_selections(vec![Selection::caret(at)]);
                doc.reveal_cursors();
            });
            handle.touch();
            reveal_cursor(false);
            jumped_from(before);
            poke();
            // Scrolling closes what floats over the text: let it happen
            // first.
            later(90, move || {
                let there = handle.with(|doc| doc.editor.primary().head) == Some(at);
                if there && intel.hover.try_with_untracked(Option::is_none) == Some(true) {
                    intel.show_problem(&problem);
                }
            });
        };
        // Fold the block the cursor is in, or show it again.
        let fold_at_cursor = move |fold: bool| {
            if !is_me() {
                return;
            }
            let changed = handle.update(|doc| {
                let line = doc.editor.primary().head.line as usize;
                if fold {
                    doc.fold(line)
                } else {
                    doc.unfold(line)
                }
            });
            if changed == Some(true) {
                handle.touch();
                reveal_cursor(false);
            }
        };
        app.register_scoped([
            edit("editor.undo", "Undo", "Mod+Z", || Command::Undo),
            edit("editor.redo", "Redo", "Mod+Shift+Z", || Command::Redo),
            edit("editor.selectAll", "Select all", "Mod+A", || {
                Command::SelectAll
            }),
            edit(
                "editor.toggleLineComment",
                "Toggle line comment",
                "Mod+/",
                || Command::ToggleLineComment,
            ),
            edit(
                "editor.toggleBlockComment",
                "Toggle block comment",
                "Mod+Shift+A",
                || Command::ToggleBlockComment,
            ),
            edit(
                "editor.duplicateLine",
                "Duplicate line",
                "Shift+Alt+Down",
                || Command::CopyLinesDown,
            ),
            edit("editor.moveLineUp", "Move line up", "Alt+Up", || {
                Command::MoveLinesUp
            }),
            edit("editor.moveLineDown", "Move line down", "Alt+Down", || {
                Command::MoveLinesDown
            }),
            edit("editor.deleteLine", "Delete line", "Mod+Shift+K", || {
                Command::DeleteLines
            }),
            edit("editor.joinLines", "Join lines", "", || Command::JoinLines),
            edit("editor.indent", "Indent lines", "Mod+]", || {
                Command::IndentLines
            }),
            edit("editor.outdent", "Outdent lines", "Mod+[", || {
                Command::OutdentLines
            }),
            edit("editor.sortLines", "Sort lines", "", || {
                Command::SortLinesAscending
            }),
            edit("editor.uppercase", "Make upper case", "", || {
                Command::UppercaseSelection
            }),
            edit("editor.lowercase", "Make lower case", "", || {
                Command::LowercaseSelection
            }),
            edit(
                "editor.transpose",
                "Swap the characters around the cursor",
                "",
                || Command::Transpose,
            ),
            edit(
                "editor.trimWhitespace",
                "Trim trailing white space",
                "",
                || Command::TrimTrailingWhitespace,
            ),
            edit("editor.selectLine", "Select line", "Mod+L", || {
                Command::SelectLine
            }),
            edit(
                "editor.addNextOccurrence",
                "Add the next occurrence to the selection",
                "Mod+D",
                || Command::AddNextOccurrence,
            ),
            edit(
                "editor.selectAllOccurrences",
                "Select all occurrences",
                "Mod+Shift+L",
                || Command::SelectAllOccurrences,
            ),
            edit(
                "editor.addCursorAbove",
                "Add a cursor above",
                "Mod+Alt+Up",
                || Command::AddCursorAbove,
            ),
            edit(
                "editor.addCursorBelow",
                "Add a cursor below",
                "Mod+Alt+Down",
                || Command::AddCursorBelow,
            ),
            edit(
                "editor.matchingBracket",
                "Go to the matching bracket",
                "Mod+Shift+\\",
                || Command::MoveToMatchingBracket { extend: false },
            ),
            UiCommand::new(
                "editor.fold",
                "View",
                "Fold the block at the cursor",
                move || fold_at_cursor(true),
            )
            .icon("unfold_less")
            .keys("pc:Ctrl+Shift+[|mac:Cmd+Alt+[")
            .when(When::EditorFocus),
            UiCommand::new(
                "editor.unfold",
                "View",
                "Unfold the block at the cursor",
                move || fold_at_cursor(false),
            )
            .icon("unfold_more")
            .keys("pc:Ctrl+Shift+]|mac:Cmd+Alt+]")
            .when(When::EditorFocus),
            UiCommand::new("editor.foldAll", "View", "Fold all blocks", move || {
                if is_me() && handle.update(Doc::fold_all) == Some(true) {
                    handle.touch();
                    next_frame(move || reveal_cursor(false));
                }
            })
            .icon("unfold_less")
            .when(When::EditorOpen),
            UiCommand::new("editor.unfoldAll", "View", "Unfold all blocks", move || {
                if is_me() && handle.update(Doc::unfold_all) == Some(true) {
                    handle.touch();
                    next_frame(move || reveal_cursor(true));
                }
            })
            .icon("unfold_more")
            .when(When::EditorOpen),
            UiCommand::new(
                "editor.toggleWordWrap",
                "View",
                "Toggle word wrap in this file",
                move || {
                    if !is_me() {
                        return;
                    }
                    let setting = app
                        .settings
                        .with_untracked(|settings| settings.editor.word_wrap);
                    handle.update(|doc| doc.wrap_override = Some(!doc.wraps(setting)));
                    handle.touch();
                    // Once the lines have been laid out again.
                    next_frame(move || next_frame(move || reveal_cursor(false)));
                },
            )
            .icon("wrap_text")
            .keys("Alt+Z")
            .when(When::EditorOpen),
            UiCommand::new("file.save", "File", "Save", move || {
                if let Some(path) = app.active_path_untracked() {
                    docs.save(path, None);
                }
            })
            .icon("save")
            .keys("Mod+S")
            .when(When::EditorOpen),
            UiCommand::new("file.saveAs", "File", "Save as\u{2026}", move || {
                if let Some(path) = app.active_path_untracked() {
                    docs.save_as(path);
                }
            })
            .icon("save_as")
            .keys("Mod+Shift+S")
            .when(When::EditorOpen),
            UiCommand::new("file.saveAll", "File", "Save all", move || docs.save_all())
                .icon("save")
                .keys("Mod+Alt+S"),
            UiCommand::new("editor.find", "Edit", "Find in file", move || {
                if is_me() {
                    open_find(false);
                }
            })
            .icon("search")
            .keys("Mod+F")
            .when(When::EditorOpen),
            UiCommand::new("editor.replace", "Edit", "Replace in file", move || {
                if is_me() {
                    open_find(true);
                }
            })
            .icon("find_replace")
            .keys("Mod+H")
            .when(When::EditorOpen),
            UiCommand::new("editor.format", "Edit", "Format document", move || {
                if !is_me() {
                    return;
                }
                let path = path.get_value();
                let Some((tab, spaces)) =
                    handle.with(|doc| (doc.options.tab_size, doc.options.insert_spaces))
                else {
                    return;
                };
                spawn(async move {
                    match api::lang_format(&path, u32::from(tab), spaces).await {
                        Ok(edits) if edits.is_empty() => {}
                        Ok(edits) => {
                            let changes = handle
                                .update(|doc| doc.editor.apply_edits(&edits))
                                .unwrap_or_default();
                            docs.changed(handle, changes);
                        }
                        Err(error) => app.error("Could not format the document", &error),
                    }
                });
            })
            .icon("format_indent_increase")
            .keys("Shift+Alt+F")
            .when(When::EditorOpen),
            edit(
                "editor.growSelection",
                "Expand selection",
                if is_mac() {
                    "Mod+Ctrl+Shift+Right"
                } else {
                    "Shift+Alt+Right"
                },
                || Command::GrowSelection,
            ),
            edit(
                "editor.shrinkSelection",
                "Shrink selection",
                if is_mac() {
                    "Mod+Ctrl+Shift+Left"
                } else {
                    "Shift+Alt+Left"
                },
                || Command::ShrinkSelection,
            ),
            UiCommand::new("editor.nextProblem", "Go", "Next problem", move || {
                go_problem(true)
            })
            .keys("F8")
            .when(When::EditorOpen),
            UiCommand::new(
                "editor.previousProblem",
                "Go",
                "Previous problem",
                move || go_problem(false),
            )
            .keys("Shift+F8")
            .when(When::EditorOpen),
            UiCommand::new(
                "editor.goToDefinition",
                "Go",
                "Go to definition",
                go(intel::Target::Definition),
            )
            .keys("F12")
            .when(When::EditorOpen),
            UiCommand::new(
                "editor.goToTypeDefinition",
                "Go",
                "Go to type definition",
                go(intel::Target::TypeDefinition),
            )
            .when(When::EditorOpen),
            UiCommand::new(
                "editor.goToImplementation",
                "Go",
                "Go to implementations",
                go(intel::Target::Implementation),
            )
            .keys("Mod+F12")
            .when(When::EditorOpen),
            UiCommand::new(
                "editor.triggerSuggest",
                "Edit",
                "Suggest completions",
                move || {
                    if is_me() {
                        intel.complete(path.get_value(), handle, None);
                    }
                },
            )
            .keys("Ctrl+Space")
            .when(When::EditorFocus),
            UiCommand::new(
                "editor.signatureHelp",
                "Edit",
                "Show the call's parameters",
                move || {
                    if is_me() {
                        intel.signature_help(path.get_value(), handle);
                    }
                },
            )
            .keys("Mod+Shift+Space")
            .when(When::EditorFocus),
            UiCommand::new("editor.rename", "Edit", "Rename symbol", move || {
                if is_me() {
                    intel::rename(app, docs, path.get_value(), handle);
                }
            })
            .icon("edit")
            .keys("F2")
            .when(When::EditorOpen),
            UiCommand::new(
                "editor.codeActions",
                "Edit",
                "Show fixes and refactorings",
                move || {
                    if is_me() {
                        let (x, y) = caret_on_screen();
                        intel::code_actions(app, docs, path.get_value(), handle, x, y);
                    }
                },
            )
            .icon("lightbulb")
            .keys("Mod+.")
            .when(When::EditorOpen),
            UiCommand::new(
                "editor.references",
                "Go",
                "Find all references",
                move || {
                    if is_me() {
                        let (x, y) = caret_on_screen();
                        intel::references(app, path.get_value(), handle, x, y);
                    }
                },
            )
            .keys("Shift+F12")
            .when(When::EditorOpen),
            UiCommand::new(
                "editor.toggleBreakpoint",
                "Debug",
                "Toggle breakpoint",
                move || {
                    if is_me()
                        && let Some(line) = handle.with(|doc| doc.editor.primary().head.line)
                    {
                        toggle_breakpoint(app, &path.get_value(), line);
                    }
                },
            )
            .icon("radio_button_checked")
            .keys("F9")
            .when(When::EditorOpen),
        ]);
    });

    // What can be run in the file, for the markers in the gutter.
    // What the language tools write between the characters, for the lines
    // in view.
    let inlay_hints = Memo::new(move |_| app.settings.with(|settings| settings.editor.inlay_hints));
    // A language server that has just finished starting or indexing knows
    // what it could not say a moment ago: ask again then.
    let tools = Memo::new(move |_| {
        app.servers.with(|servers| {
            servers
                .iter()
                .map(|server| (server.id.clone(), server.state, server.progress.is_some()))
                .collect::<Vec<_>>()
        })
    });
    let tools_changed = RwSignal::new(0u32);
    Effect::new(move |seen: Option<()>| {
        tools.track();
        if seen.is_some() {
            intel.forget_inlays();
            tools_changed.update(|count| *count = count.wrapping_add(1));
        }
    });
    Effect::new(move |_| {
        handle.text_rev.track();
        handle.load.track();
        tools_changed.track();
        let (first, last) = visible.get();
        intel.refresh_inlays(
            path.get_value(),
            handle,
            first as u32,
            last as u32,
            inlay_hints.get(),
        );
    });

    // Who last changed the lines: asked for when the file is opened, when
    // the repository changes (a commit, a checkout) and when the setting
    // is switched; saving asks again by itself.
    let inline_blame = Memo::new(move |_| app.settings.with(|settings| settings.git.inline_blame));
    Effect::new(move |_| {
        inline_blame.track();
        handle.load.track();
        app.git.with(|git| (git.head.clone(), git.is_repo));
        super::docs::refresh_blame(app, handle, path.get_value());
    });

    let code_lens = Memo::new(move |_| app.settings.with(|settings| settings.editor.code_lens));
    Effect::new(move |previous: Option<()>| {
        handle.text_rev.track();
        handle.load.track();
        intel.refresh_lenses(
            path.get_value(),
            if previous.is_some() { 900 } else { 250 },
            code_lens.get(),
        );
    });

    // ---- Pointer --------------------------------------------------------------------------
    let hit = move |event: &web_sys::MouseEvent| -> Option<Hit> {
        let element = scroller.get_untracked()?;
        let rect = element.get_bounding_client_rect();
        let m = metrics.get_untracked();
        let x = f64::from(event.client_x()) - rect.left();
        let y = f64::from(event.client_y()) - rect.top() + f64::from(element.scroll_top());
        let row = (y / m.line).floor().max(0.0) as u32;
        if x < m.gutter {
            let last_line = line_count.get_untracked().saturating_sub(1);
            let line = handle
                .with(|doc| doc.rows.line_at(row))
                .unwrap_or(0)
                .min(last_line);
            return Some(Hit::Gutter {
                line: line as u32,
                marker: x < 17.0,
                run: (17.0..34.0).contains(&x),
                fold: folding.get_untracked() && x >= m.gutter - FOLD_COLUMN - 8.0,
            });
        }
        let text_x = x - m.gutter - m.pad + f64::from(element.scroll_left());
        let cell = (text_x / m.cell).round().max(0.0) as u32;
        let pos = handle.with(|doc| doc.pos_at(row, cell)).unwrap_or_default();
        Some(Hit::Text(pos))
    };
    // The line whose folded block the pointer is on the mark of: the "…"
    // after the line's text.
    let fold_mark_hit = move |event: &web_sys::MouseEvent| -> Option<usize> {
        let element = scroller.get_untracked()?;
        let rect = element.get_bounding_client_rect();
        let m = metrics.get_untracked();
        let x = f64::from(event.client_x()) - rect.left();
        if x < m.gutter {
            return None;
        }
        let y = f64::from(event.client_y()) - rect.top() + f64::from(element.scroll_top());
        let row = (y / m.line).floor().max(0.0) as u32;
        let cell = ((x - m.gutter - m.pad + f64::from(element.scroll_left())) / m.cell).floor();
        handle
            .with(|doc| {
                let line = doc.rows.line_at(row);
                if !doc.is_folded(line) {
                    return None;
                }
                let end = Pos::new(line as u32, doc.editor.line_len(line));
                let (last_row, width) = doc.place(end);
                (row == last_row && cell >= f64::from(width) && cell < f64::from(width + 5))
                    .then_some(line)
            })
            .flatten()
    };
    let on_pointer_down = move |event: web_sys::PointerEvent| {
        if event.button() != 0 {
            return;
        }
        let Some(target) = hit(&event) else { return };
        // Keep focus in the hidden input.
        event.prevent_default();
        if let Some(element) = input.get_untracked() {
            _ = element.focus();
        }
        // The mark of a folded block shows the block again.
        if let Some(line) = fold_mark_hit(&event) {
            if handle.update(|doc| doc.unfold(line)) == Some(true) {
                handle.touch();
            }
            return;
        }
        match target {
            Hit::Gutter {
                line, marker: true, ..
            } => toggle_breakpoint(app, &path.get_value(), line),
            Hit::Gutter {
                line, run: true, ..
            } if intel.lenses.with_untracked(|lenses| {
                lenses.iter().any(|lens| lens.range.start.line == line)
            }) =>
            {
                if let Some(lens) = intel.lenses.with_untracked(|lenses| {
                    lenses
                        .iter()
                        .find(|lens| lens.range.start.line == line)
                        .cloned()
                }) {
                    intel::run_lens(
                        app,
                        lens,
                        f64::from(event.client_x()),
                        f64::from(event.client_y()) + 10.0,
                    );
                }
                return;
            }
            Hit::Gutter {
                line, fold: true, ..
            } if handle
                .with(|doc| doc.is_folded(line as usize) || doc.foldable(line as usize))
                .unwrap_or(false) =>
            {
                if handle.update(|doc| doc.toggle_fold(line as usize)) == Some(true) {
                    handle.touch();
                }
                return;
            }
            Hit::Gutter { line, .. } => {
                handle.update(|doc| {
                    doc.editor.pointer_down(
                        Pos::new(line, 0),
                        Granularity::Line,
                        event.shift_key(),
                        false,
                    )
                });
                dragging.set_value(true);
            }
            Hit::Text(pos) => {
                let granularity = match event.detail() {
                    2 => Granularity::Word,
                    count if count >= 3 => Granularity::Line,
                    _ => Granularity::Char,
                };
                let add = event.alt_key() || (event.ctrl_key() && event.shift_key());
                let before = handle.with(|doc| doc.editor.primary().head);
                handle.update(|doc| {
                    doc.editor
                        .pointer_down(pos, granularity, event.shift_key() && !add, add)
                });
                dragging.set_value(true);
                if let Some(before) = before.filter(|_| !add && !event.shift_key()) {
                    jumped_from(before);
                }
                // Ctrl/Cmd+click jumps to the definition.
                let jump = if is_mac() {
                    event.meta_key()
                } else {
                    event.ctrl_key() && !event.shift_key()
                };
                if jump && event.detail() == 1 {
                    handle.touch();
                    app.exec("editor.goToDefinition");
                }
            }
        }
        if let Some(element) = event
            .current_target()
            .and_then(|target| target.dyn_into::<web_sys::Element>().ok())
        {
            _ = element.set_pointer_capture(event.pointer_id());
        }
        handle.touch();
        poke();
    };
    let on_pointer_move = move |event: web_sys::PointerEvent| {
        if !dragging.get_value() {
            return;
        }
        let pos = match hit(&event) {
            Some(Hit::Text(pos)) => pos,
            Some(Hit::Gutter { line, .. }) => Pos::new(line, 0),
            None => return,
        };
        handle.update(|doc| doc.editor.pointer_drag(pos));
        handle.touch();
        reveal_cursor(false);
    };
    let on_pointer_up = move |event: web_sys::PointerEvent| {
        if dragging.get_value() {
            dragging.set_value(false);
            if let Some(element) = event
                .current_target()
                .and_then(|target| target.dyn_into::<web_sys::Element>().ok())
            {
                _ = element.release_pointer_capture(event.pointer_id());
            }
        }
    };

    // ---- Keyboard ---------------------------------------------------------------------------
    let page = move || {
        let m = metrics.get_untracked();
        ((height.get_untracked() / m.line).floor() as u32)
            .saturating_sub(2)
            .max(1)
    };
    let on_keydown = move |event: web_sys::KeyboardEvent| {
        if event.is_composing() || event.default_prevented() {
            return;
        }
        let shift = event.shift_key();
        let alt = event.alt_key();
        let command_key = if is_mac() {
            event.meta_key()
        } else {
            event.ctrl_key()
        };
        // Word movement is Option on Apple systems, Ctrl elsewhere.
        let word_key = if is_mac() { alt } else { event.ctrl_key() };
        let key = event.key();
        // An open completion list takes the keys that move and choose.
        if intel.completion.with_untracked(Option::is_some) && !alt && !command_key {
            let taken = match key.as_str() {
                "ArrowDown" => Some(1),
                "ArrowUp" => Some(-1),
                "PageDown" => Some(8),
                "PageUp" => Some(-8),
                _ => None,
            };
            if let Some(delta) = taken {
                event.prevent_default();
                event.stop_propagation();
                intel.select(delta);
                return;
            }
            if key == "Enter" || key == "Tab" {
                event.prevent_default();
                event.stop_propagation();
                intel.accept(docs, path.get_value(), handle);
                reveal_cursor(false);
                return;
            }
            if key == "Escape" {
                event.prevent_default();
                event.stop_propagation();
                intel.dismiss();
                return;
            }
        }
        if key == "Escape"
            && (intel.hover.with_untracked(Option::is_some)
                || intel.signature.with_untracked(Option::is_some))
        {
            intel.dismiss();
            intel.signature.set(None);
        }
        // The selection by syntax: more of what is around it, or less.
        let by_syntax = shift
            && if is_mac() {
                command_key && event.ctrl_key() && !alt
            } else {
                alt && !command_key
            };
        let command = match key.as_str() {
            "ArrowRight" if by_syntax => Some(Command::GrowSelection),
            "ArrowLeft" if by_syntax => Some(Command::ShrinkSelection),
            "ArrowLeft" if is_mac() && command_key => {
                Some(Command::MoveLineStart { extend: shift })
            }
            "ArrowRight" if is_mac() && command_key => Some(Command::MoveLineEnd { extend: shift }),
            "ArrowLeft" if word_key => Some(Command::MoveWordLeft { extend: shift }),
            "ArrowRight" if word_key => Some(Command::MoveWordRight { extend: shift }),
            "ArrowLeft" => Some(Command::MoveLeft { extend: shift }),
            "ArrowRight" => Some(Command::MoveRight { extend: shift }),
            "ArrowUp" if command_key && alt => Some(Command::AddCursorAbove),
            "ArrowDown" if command_key && alt => Some(Command::AddCursorBelow),
            "ArrowUp" if alt && shift => Some(Command::CopyLinesUp),
            "ArrowDown" if alt && shift => Some(Command::CopyLinesDown),
            "ArrowUp" if alt => Some(Command::MoveLinesUp),
            "ArrowDown" if alt => Some(Command::MoveLinesDown),
            "ArrowUp" if is_mac() && command_key => Some(Command::MoveDocStart { extend: shift }),
            "ArrowDown" if is_mac() && command_key => Some(Command::MoveDocEnd { extend: shift }),
            "ArrowUp" => Some(Command::MoveUp { extend: shift }),
            "ArrowDown" => Some(Command::MoveDown { extend: shift }),
            "Home" if command_key => Some(Command::MoveDocStart { extend: shift }),
            "End" if command_key => Some(Command::MoveDocEnd { extend: shift }),
            "Home" => Some(Command::MoveLineStart { extend: shift }),
            "End" => Some(Command::MoveLineEnd { extend: shift }),
            "PageUp" => Some(Command::MovePageUp {
                extend: shift,
                lines: page(),
            }),
            "PageDown" => Some(Command::MovePageDown {
                extend: shift,
                lines: page(),
            }),
            "Backspace" if word_key => Some(Command::DeleteWordLeft),
            "Backspace" if is_mac() && command_key => Some(Command::DeleteToLineStart),
            "Backspace" => Some(Command::Backspace),
            "Delete" if word_key => Some(Command::DeleteWordRight),
            "Delete" => Some(Command::Delete),
            "Enter" if command_key && shift => Some(Command::NewlineAbove),
            "Enter" if command_key => Some(Command::NewlineBelow),
            "Enter" => Some(Command::Newline),
            "Tab" if shift => Some(Command::ShiftTab),
            "Tab" if !command_key && !alt => Some(Command::Tab),
            "Escape" => {
                if find.open.get_untracked() {
                    close_find();
                    None
                } else {
                    Some(Command::CollapseSelections)
                }
            }
            _ if command_key && !alt => match (key.to_ascii_lowercase().as_str(), shift) {
                ("a", false) => Some(Command::SelectAll),
                ("z", false) => Some(Command::Undo),
                ("z", true) | ("y", false) => Some(Command::Redo),
                ("d", false) => Some(Command::AddNextOccurrence),
                ("l", true) => Some(Command::SelectAllOccurrences),
                ("l", false) => Some(Command::SelectLine),
                ("/", _) | ("?", _) => Some(Command::ToggleLineComment),
                ("a", true) => Some(Command::ToggleBlockComment),
                ("]", _) | ("}", _) => Some(Command::IndentLines),
                ("[", _) | ("{", _) => Some(Command::OutdentLines),
                ("k", true) => Some(Command::DeleteLines),
                ("\\", true) | ("|", true) => {
                    Some(Command::MoveToMatchingBracket { extend: false })
                }
                ("j", false) if !is_mac() => None,
                _ => None,
            },
            _ => None,
        };
        if let Some(command) = command {
            event.prevent_default();
            event.stop_propagation();
            let erasing = matches!(command, Command::Backspace);
            run(command);
            // Erasing narrows the list less; anything else leaves the word.
            if erasing && intel.completion.with_untracked(Option::is_some) {
                intel.refilter(handle);
            } else {
                intel.dismiss();
            }
        } else if key == "Escape" {
            event.prevent_default();
        } else if key == "F3"
            || (command_key && key.eq_ignore_ascii_case("g")) && find.open.get_untracked()
        {
            event.prevent_default();
            find_step(!shift);
        }
    };

    // The parameters shown are those of the call the cursor is in: they
    // follow it to the next one, and go when it leaves the call.
    let head = Memo::new(move |_| {
        handle.rev.track();
        handle.with(|doc| doc.editor.primary().head)
    });
    Effect::new(move |_| {
        head.get();
        if intel.signature.with_untracked(Option::is_some) {
            intel.signature_help(path.get_value(), handle);
        }
    });

    // What typing sets off: completion while a word grows, on the
    // characters that open a namespace or member list, and signature help
    // inside a call.
    let after_typing = move |text: &str| {
        let mut chars = text.chars();
        let (Some(typed), None) = (chars.next(), chars.next()) else {
            intel.dismiss();
            return;
        };
        // What a card said was about the text before it changed.
        if intel.hover.with_untracked(Option::is_some) {
            intel.hover.set(None);
        }
        if !app
            .settings
            .with_untracked(|settings| settings.editor.suggest_on_type)
        {
            return;
        }
        // A sentence in a comment is not helped by the names of the code.
        let head = handle.with(|doc| doc.editor.primary().head);
        let prose =
            head.is_some_and(|head| handle.update(|doc| doc.in_comment(head)).unwrap_or(false));
        if prose {
            intel.dismiss();
            return;
        }
        let import = typed == ' '
            && head.is_some_and(|head| handle.with(|doc| doc.wants_import(head)).unwrap_or(false));
        if typed.is_alphanumeric() || typed == '_' {
            match intel
                .completion
                .with_untracked(|open| open.as_ref().map(|open| open.incomplete))
            {
                Some(false) => intel.refilter(handle),
                // The server has more than it sent: ask again, and narrow
                // what is shown meanwhile, so that Enter never accepts an
                // entry that no longer matches what was typed.
                Some(true) => {
                    intel.refilter(handle);
                    intel.complete(path.get_value(), handle, None);
                }
                None => intel.complete(path.get_value(), handle, None),
            }
        } else if matches!(typed, '.' | ':' | '/' | '<' | '@' | '"' | '\'') {
            intel.complete(path.get_value(), handle, Some(typed.to_string()));
        } else if import {
            intel.complete(path.get_value(), handle, None);
        } else {
            intel.dismiss();
        }
        match typed {
            '(' | ',' => intel.signature_help(path.get_value(), handle),
            ')' | ';' | '}' => intel.signature.set(None),
            _ => {}
        }
    };
    let take_input = move |element: &web_sys::HtmlTextAreaElement| {
        let text = element.value();
        if text.is_empty() {
            return;
        }
        element.set_value("");
        run(Command::Insert(text.clone()));
        after_typing(&text);
    };
    let on_input = move |event: web_sys::Event| {
        let composing_now = event
            .dyn_ref::<web_sys::InputEvent>()
            .is_some_and(web_sys::InputEvent::is_composing);
        if composing_now || composing.get_untracked() {
            return;
        }
        if let Some(element) = input.get_untracked() {
            take_input(&element);
        }
    };

    let clipboard = move |event: &web_sys::ClipboardEvent, text: &str| {
        if let Some(data) = event.clipboard_data() {
            _ = data.set_data("text/plain", text);
        }
        event.prevent_default();
    };

    // ---- Layers ---------------------------------------------------------------------------------
    let text_html = move || {
        handle.rev.track();
        let (first, last) = visible.get();
        let m = metrics.get();
        let show_whitespace = app
            .settings
            .with(|settings| settings.editor.render_whitespace);
        let mut out = String::with_capacity((last - first) * 96);
        handle.update(|doc| {
            let tab = u32::from(doc.options.tab_size);
            // Where each line in view is: its first row, how it is wrapped,
            // and whether it heads a folded block.
            let placed: Vec<(usize, u32, Option<LineWrap>, bool)> = (first..last)
                .filter(|line| !doc.rows.hidden(*line))
                .map(|line| {
                    (
                        line,
                        doc.rows.row_of(line),
                        doc.wrap_of(line),
                        doc.is_folded(line),
                    )
                })
                .collect();
            let Doc {
                editor,
                highlighter,
                inlays,
                ..
            } = doc;
            let text_of = |line: usize| (line < editor.len_lines()).then(|| editor.line(line));
            for (line, row, wrap, folded) in placed {
                let text = editor.line(line);
                let tokens = highlighter.tokens(line, &text_of);
                let top = m.y(row);
                _ = write!(out, "<div class=\"ed-line\" style=\"top:{top:.1}px\">");
                let rows = wrap.as_ref().map(|wrap| render::RowBreaks {
                    wrap,
                    top,
                    height: m.line,
                });
                render::line_html(
                    &text,
                    &tokens,
                    tab,
                    show_whitespace,
                    inlays.of(line as u32),
                    rows.as_ref(),
                    &mut out,
                );
                if folded {
                    out.push_str("<span class=\"ed-folded\">\u{22ef}</span>");
                }
                out.push_str("</div>");
            }
        });
        out
    };
    // A band behind all the rows of `line`.
    let line_band = move |class: &str, line: usize, m: &Metrics, out: &mut String| {
        let (row, rows) = handle
            .with(|doc| (doc.rows.row_of(line), doc.rows.rows_of(line)))
            .unwrap_or((line as u32, 1));
        if rows > 0 {
            _ = write!(
                out,
                "<div class=\"{class}\" style=\"top:{:.1}px;height:{:.1}px\"></div>",
                m.y(row),
                f64::from(rows) * m.line
            );
        }
    };
    let diagnostics = Memo::new(move |_| app.diagnostics.with(|store| store.of(&path.get_value())));
    let breakpoints = Memo::new(move |_| {
        app.breakpoints
            .with(|all| all.get(&path.get_value()).cloned().unwrap_or_default())
    });
    let breakpoint_statuses = Memo::new(move |_| {
        app.debug.with(|debug| {
            debug
                .is_active()
                .then(|| debug.breakpoints.get(&path.get_value()).cloned())
                .flatten()
        })
    });
    let exec_line = Memo::new(move |_| {
        app.debug.with(|debug| {
            debug
                .stopped
                .as_ref()
                .and_then(|stopped| stopped.frame.as_ref())
                .filter(|frame| frame.path.as_deref() == Some(path.get_value().as_str()))
                .map(|frame| frame.line as usize)
        })
    });
    let highlight_line = Memo::new(move |_| {
        app.settings
            .with(|settings| settings.editor.highlight_current_line)
    });
    let match_brackets = Memo::new(move |_| {
        app.settings
            .with(|settings| settings.editor.bracket_matching)
    });
    let highlight_occurrences = Memo::new(move |_| {
        app.settings
            .with(|settings| settings.editor.highlight_occurrences)
    });
    let suggesting = Memo::new(move |_| intel.completion.with(Option::is_some));
    let inline_problems = Memo::new(move |_| {
        app.settings
            .with(|settings| settings.editor.inline_problems)
    });
    let indent_guides =
        Memo::new(move |_| app.settings.with(|settings| settings.editor.indent_guides));

    let back_html = move || {
        handle.rev.track();
        let (first, last) = visible.get();
        let m = metrics.get();
        let mut out = String::new();
        let Some((selections, primary, brackets)) = handle.with(|doc| {
            let brackets = if match_brackets.get() {
                doc.editor.matching_brackets()
            } else {
                None
            };
            (
                doc.editor.selections().to_vec(),
                doc.editor.primary(),
                brackets,
            )
        }) else {
            return out;
        };
        if let Some(line) = exec_line
            .get()
            .filter(|line| *line >= first && *line < last)
        {
            line_band("ed-exec-line", line, &m, &mut out);
        }
        if highlight_line.get() && primary.is_empty() && selections.len() == 1 {
            let line = primary.head.line as usize;
            if line >= first && line < last {
                line_band("ed-current-line", line, &m, &mut out);
            }
        }
        // Everything below is positioned from the text origin.
        _ = write!(
            out,
            "<div style=\"position:absolute;top:0;left:{:.1}px\">",
            m.gutter + m.pad
        );
        if indent_guides.get() {
            guides_html(
                handle,
                first,
                last,
                primary.head.line as usize,
                &m,
                &mut out,
            );
        }
        // Where else the name at the cursor stands. A search shows matches
        // of its own.
        if highlight_occurrences.get()
            && !find.open.get()
            && let Some((sought, whole)) = handle.update(Doc::sought).flatten()
        {
            let found: Vec<Range> = handle
                .with(|doc| {
                    (first..last.min(doc.editor.len_lines()))
                        .filter(|line| !doc.rows.hidden(*line))
                        .flat_map(|line| {
                            render::occurrences(&doc.editor.line(line), &sought, whole)
                                .into_iter()
                                .map(move |(start, end)| Range::on_line(line as u32, start, end))
                        })
                        .take(500)
                        .collect()
                })
                .unwrap_or_default();
            // The one at the cursor alone says nothing.
            if found.len() > 1 {
                for range in found {
                    render::range_boxes(
                        "ed-word", "", range, false, first, last, &m, &handle, &mut out,
                    );
                }
            }
        }
        let current = primary.range();
        find.matches.with(|matches| {
            let from = matches.partition_point(|found| (found.end.line as usize) < first);
            for found in matches[from..]
                .iter()
                .take_while(|found| (found.start.line as usize) < last)
            {
                let attributes = if *found == current {
                    "data-current"
                } else {
                    ""
                };
                render::range_boxes(
                    "ed-match", attributes, *found, false, first, last, &m, &handle, &mut out,
                );
            }
        });
        render::selections_html(&selections, first, last, &m, &handle, &mut out);
        if let Some((near, far)) = brackets {
            for at in [near, far] {
                let range = Range::new(at, Pos::new(at.line, at.col + 1));
                render::range_boxes(
                    "ed-bracket",
                    "",
                    range,
                    false,
                    first,
                    last,
                    &m,
                    &handle,
                    &mut out,
                );
            }
        }
        out.push_str("</div>");
        out
    };

    let front_html = move || {
        handle.rev.track();
        let (first, last) = visible.get();
        let m = metrics.get();
        let mut out = String::new();
        _ = write!(
            out,
            "<div style=\"position:absolute;top:0;left:{:.1}px\">",
            m.gutter + m.pad
        );
        diagnostics.with(|list| {
            for diagnostic in list {
                let (start, end) = (diagnostic.range.start, diagnostic.range.end);
                if (end.line as usize) < first || (start.line as usize) >= last {
                    continue;
                }
                let severity = match diagnostic.severity {
                    Severity::Error => "error",
                    Severity::Warning => "warning",
                    Severity::Info => "info",
                    Severity::Hint => "hint",
                };
                // An empty range still deserves a visible mark.
                let range = if start == end {
                    Range::new(start, Pos::new(end.line, end.col + 1))
                } else {
                    diagnostic.range
                };
                // Code that is not needed is drawn faded, code that is
                // deprecated struck through; a mere hint about either
                // needs no underline as well.
                let unnecessary = diagnostic.tags.contains(&DiagnosticTag::Unnecessary);
                let deprecated = diagnostic.tags.contains(&DiagnosticTag::Deprecated);
                if unnecessary {
                    render::range_boxes(
                        "ed-fade", "", range, false, first, last, &m, &handle, &mut out,
                    );
                }
                if deprecated {
                    let mut boxes = String::new();
                    render::range_boxes(
                        "ed-strike",
                        "",
                        range,
                        false,
                        first,
                        last,
                        &m,
                        &handle,
                        &mut boxes,
                    );
                    out.push_str(&boxes.replace(
                        "height:",
                        &format!(
                            "margin-top:{:.1}px;max-height:1px;height:",
                            (m.line / 2.0).round()
                        ),
                    ));
                }
                if (unnecessary || deprecated) && diagnostic.severity == Severity::Hint {
                    continue;
                }
                let mut boxes = String::new();
                render::range_boxes(
                    "ed-squiggle",
                    &format!("data-severity=\"{severity}\""),
                    range,
                    false,
                    first,
                    last,
                    &m,
                    &handle,
                    &mut boxes,
                );
                // Squiggles sit at the bottom of their line.
                out.push_str(&boxes.replace(
                    "height:",
                    &format!("margin-top:{:.1}px;max-height:3px;height:", m.line - 3.0),
                ));
            }
        });
        // A note after the text of `line`.
        let note_after = |line: usize, class: &str, note: &str, out: &mut String| {
            if line < first || line >= last {
                return;
            }
            let Some((row, end, folded, wrap)) = handle.with(|doc| {
                let end = Pos::new(line as u32, doc.editor.line_len(line));
                let (row, cell) = doc.place(end);
                (row, cell, doc.is_folded(line), doc.rows.wrap())
            }) else {
                return;
            };
            // After the text, and after the mark of a folded block.
            let at = end + if folded { 8 } else { 3 };
            // A wrapped line leaves the note what is left of its last row.
            let room = wrap.map(|width| width.saturating_sub(at));
            if room.is_none_or(|cells| cells >= 16) {
                _ = write!(
                    out,
                    "<div {class} style=\"top:{:.1}px;left:{:.1}px{}\">",
                    m.y(row),
                    m.x(at),
                    room.map(|cells| format!(";max-width:{cells}ch"))
                        .unwrap_or_default()
                );
                quark_syntax::escape_html(note, out);
                out.push_str("</div>");
            }
        };
        // What is wrong on the line the cursor is on, the worst of it. Not
        // while a name is being completed: half of it is always wrong.
        let problem = (inline_problems.get() && !suggesting.get())
            .then(|| {
                let line = handle.with(|doc| {
                    (!doc.editor.has_multiple_cursors()).then(|| doc.editor.primary().head.line)
                })??;
                diagnostics.with(|list| {
                    list.iter()
                        .filter(|problem| {
                            problem.range.start.line == line
                                && problem.severity != Severity::Hint
                                && !is_layout(problem)
                        })
                        .min_by_key(|problem| problem.severity)
                        .map(|problem| (line as usize, problem.severity, first_line(problem)))
                })
            })
            .flatten();
        if let Some((line, severity, note)) = &problem {
            let severity = match severity {
                Severity::Error => "error",
                Severity::Warning => "warning",
                Severity::Info | Severity::Hint => "info",
            };
            note_after(
                *line,
                &format!("class=\"ed-note\" data-severity=\"{severity}\""),
                note,
                &mut out,
            );
        }
        // Who last changed the line the cursor is on, after its text.
        if problem.is_none()
            && inline_blame.get()
            && let Some((line, note)) = handle
                .with(|doc| {
                    let primary = doc.editor.primary();
                    let line = primary.head.line as usize;
                    if !primary.is_empty() || doc.editor.selections().len() != 1 {
                        return None;
                    }
                    let note = match doc.blame.get(line)? {
                        Some(blame) => format!(
                            "{}, {} \u{b7} {}",
                            blame.author,
                            quark_ui_kit::util::format_ago(blame.time_ms as i64),
                            blame.summary.chars().take(72).collect::<String>()
                        ),
                        None => "You \u{b7} not committed yet".to_owned(),
                    };
                    Some((line, note))
                })
                .flatten()
        {
            note_after(line, "class=\"ed-blame\"", &note, &mut out);
        }
        if let Some(selections) = handle.with(|doc| doc.editor.selections().to_vec()) {
            let blinking =
                blink.get() && app.settings.with(|settings| settings.editor.cursor_blink);
            render::cursors_html(&selections, first, last, &m, blinking, &handle, &mut out);
        }
        out.push_str("</div>");
        out
    };

    let gutter_html = move || {
        handle.rev.track();
        let (first, last) = visible.get();
        let m = metrics.get();
        let mut out = String::new();
        let numbers = show_numbers.get();
        let fold_marks = folding.get();
        let fold_column = fold_column();
        let current = handle
            .with(|doc| doc.editor.primary().head.line as usize)
            .unwrap_or(0);
        // Rows of the view, and the lines in sight that are not folded away.
        let row = |line: usize| handle.row(line);
        let shown = |line: &usize| !handle.hidden(*line);
        if numbers {
            for line in (first..last).filter(shown) {
                _ = write!(
                    out,
                    "<div class=\"ed-ln\"{} style=\"top:{:.1}px;right:{:.0}px\">{}</div>",
                    if line == current { " data-current" } else { "" },
                    m.y(row(line)),
                    14.0 + fold_column,
                    line + 1,
                );
            }
        }
        if fold_marks {
            let size = (m.line * 0.8).min(16.0);
            handle.with(|doc| {
                for line in (first..last).filter(|line| !doc.rows.hidden(*line)) {
                    let folded = doc.is_folded(line);
                    if !folded && !doc.foldable(line) {
                        continue;
                    }
                    _ = write!(
                        out,
                        "<span class=\"icon ed-fold\"{} style=\"top:{:.1}px;right:7px;font-size:{size:.0}px\">{}</span>",
                        if folded { " data-folded" } else { "" },
                        m.y(doc.rows.row_of(line)) + (m.line - size) / 2.0,
                        if folded { "chevron_right" } else { "expand_more" },
                    );
                }
            });
        }
        handle.with(|doc| {
            for change in &doc.changes {
                let (start, end) = (change.start as usize, (change.end as usize).max(change.start as usize + 1));
                if end <= first || start >= last {
                    continue;
                }
                let kind = match change.kind {
                    LineChangeKind::Added => "added",
                    LineChangeKind::Modified => "modified",
                    LineChangeKind::Deleted => "deleted",
                };
                let deleted = change.kind == LineChangeKind::Deleted;
                // The rows the changed lines take; none when they are folded away.
                let rows = doc.rows.row_of(end) - doc.rows.row_of(start);
                if !deleted && rows == 0 {
                    continue;
                }
                _ = write!(
                    out,
                    "<div class=\"ed-change\" data-kind=\"{kind}\" style=\"top:{:.1}px;right:4px;height:{:.1}px\"></div>",
                    m.y(doc.rows.row_of(start)) - if deleted { 4.0 } else { 0.0 },
                    if deleted { 0.0 } else { f64::from(rows) * m.line },
                );
            }
        });
        let size = (m.line * 0.5).clamp(8.0, 14.0);
        let statuses = breakpoint_statuses.get();
        breakpoints.with(|list| {
            for breakpoint in list {
                let line = breakpoint.line as usize;
                if line < first || line >= last || !shown(&line) {
                    continue;
                }
                let unverified = statuses.as_ref().is_some_and(|list| {
                    list.iter()
                        .find(|s| s.requested_line == breakpoint.line || s.line == breakpoint.line)
                        .is_some_and(|s| !s.verified)
                });
                let state = if !breakpoint.enabled {
                    "disabled"
                } else if unverified {
                    "unverified"
                } else if breakpoint.condition.is_some() || breakpoint.log_message.is_some() {
                    "conditional"
                } else {
                    "set"
                };
                _ = write!(
                    out,
                    "<div class=\"ed-breakpoint\" data-state=\"{state}\" style=\"top:{:.1}px;left:5px;width:{size:.1}px;height:{size:.1}px\"></div>",
                    m.y(row(line)) + (m.line - size) / 2.0,
                );
            }
        });
        intel.lenses.with(|lenses| {
            let mut marked = None;
            for lens in lenses {
                let line = lens.range.start.line as usize;
                if line < first || line >= last || marked == Some(line) || !shown(&line) {
                    continue;
                }
                marked = Some(line);
                _ = write!(
                    out,
                    "<span class=\"icon icon-fill ed-run\" style=\"top:{:.1}px;left:17px;font-size:{:.0}px\">play_arrow</span>",
                    m.y(row(line)) + (m.line - m.line * 0.8) / 2.0,
                    m.line * 0.8,
                );
            }
        });
        if let Some(line) = exec_line
            .get()
            .filter(|line| *line >= first && *line < last && shown(line))
        {
            _ = write!(
                out,
                "<span class=\"icon icon-fill\" style=\"position:absolute;top:{:.1}px;left:2px;font-size:{:.0}px;color:var(--color-warning)\">arrow_right</span>",
                m.y(row(line)) + (m.line - m.line * 0.9) / 2.0,
                m.line * 0.9,
            );
        }
        out
    };

    // The hidden input follows the caret so IME windows appear beside it.
    let input_style = move || {
        handle.rev.track();
        let m = metrics.get();
        let Some((row, cell)) = handle.with(|doc| doc.place(doc.editor.primary().head)) else {
            return String::new();
        };
        format!(
            "top:{:.1}px;left:{:.1}px;height:{:.1}px",
            m.y(row),
            m.gutter + m.pad + m.x(cell),
            m.line
        )
    };

    // Resting the pointer on something shows what is known about it: the
    // problems reported there and what the language tools say.
    let hover_delay = move || {
        app.settings
            .with_untracked(|settings| settings.editor.hover_delay_ms.clamp(50, 5000))
    };
    let browser = expect_context::<crate::panels::browser::BrowserStore>();
    let manifest = quark_ui_kit::util::file_name(&path.get_value()) == "Cargo.toml";
    let hover_tip = move |event: web_sys::PointerEvent| {
        if dragging.get_value() || event.buttons() != 0 {
            return;
        }
        let Some(Hit::Text(pos)) = hit(&event) else {
            intel.hover_at(
                path.get_value(),
                Pos::new(u32::MAX, 0),
                Vec::new(),
                false,
                0,
            );
            return;
        };
        let line: Vec<char> = line_text(pos.line as usize).chars().collect();
        let on_word = line
            .get(pos.col as usize)
            .is_some_and(|c| c.is_alphanumeric() || *c == '_' || (manifest && !c.is_whitespace()));
        let problems: Vec<Diagnostic> = diagnostics.with_untracked(|list| {
            list.iter()
                .filter(|diagnostic| diagnostic.range.touches(pos))
                .cloned()
                .collect()
        });
        intel.hover_at(path.get_value(), pos, problems, on_word, hover_delay());
    };

    // Where a popup anchored at `pos` goes, and how tall it may be there.
    // It opens below the line unless it would not fit and there is more
    // room above (or `prefer_up`), is never taller than the room on its
    // side, and stays within the visible width.
    let popup_place = move |pos: Pos, wanted: f64, prefer_up: bool| -> (String, f64) {
        let m = metrics.get();
        let (row, cell) = handle.with(|doc| doc.place(pos)).unwrap_or((pos.line, 0));
        let x = m.gutter + m.pad + m.x(cell);
        let (top, left) = scroll.get();
        let (view_width, view_height) = (width.get(), height.get());
        let line_top = m.y(row);
        let line_bottom = m.y(row + 1);
        let above = (line_top - top - 6.0).max(0.0);
        // Before the first measurement there is no telling: assume room.
        let below = if view_height < 1.0 {
            wanted
        } else {
            (top + view_height - line_bottom - 6.0).max(0.0)
        };
        let up = if prefer_up {
            above >= wanted || above >= below
        } else {
            below < wanted && above > below
        };
        let room = wanted.min(if up { above } else { below }).max(48.0);
        // Upwards it is pinned by its bottom edge, so that its height can
        // change without a transform (which the opening animation uses).
        let vertical = if up {
            format!("bottom:{:.1}px", total_height.get() - line_top + 2.0)
        } else {
            format!("top:{:.1}px", line_bottom + 2.0)
        };
        // From the anchor when a comfortable width fits to its right, else
        // against the right edge of what is visible.
        let view_right = left + view_width;
        let fits = view_right - x - 8.0;
        let horizontal = if fits >= 320.0 || view_width < 360.0 {
            format!(
                "left:{x:.1}px;max-width:min(38rem,{:.0}px)",
                fits.max(200.0)
            )
        } else {
            let sizer = max_width.get().max(view_width);
            format!(
                "right:{:.1}px;max-width:min(38rem,{:.0}px)",
                (sizer - view_right + 8.0).max(0.0),
                (view_width - m.gutter - 16.0).max(200.0)
            )
        };
        (
            format!("{horizontal};{vertical};max-height:{room:.0}px"),
            room,
        )
    };

    view! {
        <div
            node_ref=root
            class="ed code min-h-0 flex-1"
            data-keys="editor"
            data-focused=move || focused.get().then_some("")
            style=move || {
                let (size, line, family, ligatures) = font.get();
                let family = if family.trim().is_empty() { String::new() } else { format!("font-family:\"{}\",var(--font-mono);", family.replace(['"', ';'], "")) };
                format!("font-size:{size}px;line-height:{line}px;{family}--editor-ligatures:{}", u8::from(ligatures))
            }
        >
            <span node_ref=probe class="pointer-events-none invisible absolute whitespace-pre" aria-hidden="true">
                {"0".repeat(100)}
            </span>
            <div
                node_ref=scroller
                class="ed-scroll"
                data-wrap=move || wrap_width.get().is_some().then_some("")
                style:right=move || if show_minimap.get() { format!("{}px", minimap::WIDTH) } else { "0".to_owned() }
                on:scroll=move |event| {
                    if let Some(element) = quark_ui_kit::util::event_element(&event) {
                        scroll.set((f64::from(element.scroll_top()), f64::from(element.scroll_left())));
                    }
                    if intel.hover.with_untracked(Option::is_some) {
                        intel.hover.set(None);
                    }
                }
                on:pointerleave=move |_| {
                    over_gutter.set(false);
                    intel.hover_at(path.get_value(), Pos::new(u32::MAX, 0), Vec::new(), false, 0)
                }
                on:pointerdown=on_pointer_down
                on:pointermove=move |event| {
                    let on_gutter = scroller.get_untracked().is_some_and(|element| {
                        f64::from(event.client_x()) - element.get_bounding_client_rect().left()
                            < metrics.get_untracked().gutter
                    });
                    if over_gutter.get_untracked() != on_gutter {
                        over_gutter.set(on_gutter);
                    }
                    on_pointer_move(event.clone());
                    hover_tip(event);
                }
                on:pointerup=on_pointer_up
                on:pointercancel=on_pointer_up
                on:contextmenu=move |event| {
                    // In the gutter the menu is about breakpoints.
                    if let Some(Hit::Gutter { line, .. }) = hit(&event) {
                        let target = path.get_value();
                        let (toggle, condition, log) = (target.clone(), target.clone(), target);
                        context_menu(
                            app,
                            &event,
                            vec![
                                MenuItem::action("Toggle breakpoint", move || toggle_breakpoint(app, &toggle, line))
                                    .icon("radio_button_checked"),
                                MenuItem::action("Pause here only when\u{2026}", move || edit_breakpoint(app, &condition, line, false)),
                                MenuItem::action("Log a message here\u{2026}", move || edit_breakpoint(app, &log, line, true)),
                            ],
                        );
                        return;
                    }
                    let items = vec![
                        MenuItem::command(app, "editor.goToDefinition"),
                        MenuItem::command(app, "editor.goToTypeDefinition"),
                        MenuItem::command(app, "editor.goToImplementation"),
                        MenuItem::command(app, "editor.references"),
                        MenuItem::command(app, "help.documentation"),
                        MenuItem::Separator,
                        MenuItem::command(app, "editor.rename"),
                        MenuItem::command(app, "editor.codeActions"),
                        MenuItem::command(app, "editor.format"),
                        MenuItem::Separator,
                        MenuItem::action("Cut", move || {
                            let cut = handle.update(|doc| doc.editor.cut());
                            if let Some((text, changes)) = cut {
                                docs.changed(handle, changes);
                                spawn(async move {
                                    _ = api::clipboard_write(&text).await;
                                });
                            }
                        })
                        .icon("content_cut"),
                        MenuItem::action("Copy", move || {
                            if let Some(text) = handle.with(|doc| doc.editor.copy()) {
                                spawn(async move {
                                    _ = api::clipboard_write(&text).await;
                                });
                            }
                        })
                        .icon("content_copy"),
                        MenuItem::action("Paste", move || {
                            spawn(async move {
                                if let Ok(text) = api::clipboard_read().await
                                    && !text.is_empty() {
                                        run(Command::Paste(text));
                                    }
                            });
                        })
                        .icon("content_paste"),
                        MenuItem::Separator,
                        MenuItem::command(app, "editor.find"),
                        MenuItem::command(app, "editor.toggleBreakpoint"),
                    ];
                    context_menu(app, &event, items);
                }
            >
                <div
                    class="ed-sizer"
                    style:height=move || format!("{:.0}px", total_height.get())
                    style:width=move || {
                        if wrap_width.get().is_some() {
                            "100%".to_owned()
                        } else {
                            format!("{:.0}px", max_width.get().max(width.get()))
                        }
                    }
                >
                    <div inner_html=back_html></div>
                    <div
                        class="absolute top-0"
                        style:left=move || {
                            let m = metrics.get();
                            format!("{:.1}px", m.gutter + m.pad)
                        }
                        style:right="0"
                        inner_html=text_html
                    ></div>
                    <div inner_html=front_html></div>
                    <div
                        class="ed-gutter top-0"
                        data-hover=move || over_gutter.get().then_some("")
                        style:width=move || format!("{:.0}px", metrics.get().gutter)
                        style:height=move || format!("{:.0}px", total_height.get())
                        inner_html=gutter_html
                    ></div>
                    <textarea
                        node_ref=input
                        class="ed-input"
                        style=input_style
                        data-composing=move || composing.get().then_some("")
                        aria-label="Code editor"
                        autocomplete="off"
                        autocapitalize="off"
                        spellcheck="false"
                        wrap="off"
                        on:keydown=on_keydown
                        on:input=on_input
                        on:compositionstart=move |_| composing.set(true)
                        on:compositionend=move |_| {
                            composing.set(false);
                            if let Some(element) = input.get_untracked() {
                                take_input(&element);
                            }
                        }
                        on:copy=move |event| {
                            if let Some(text) = handle.with(|doc| doc.editor.copy()) {
                                clipboard(&event, &text);
                            }
                        }
                        on:cut=move |event| {
                            if let Some((text, changes)) = handle.update(|doc| doc.editor.cut()) {
                                clipboard(&event, &text);
                                docs.changed(handle, changes);
                                reveal_cursor(false);
                            }
                        }
                        on:paste=move |event| {
                            event.prevent_default();
                            if let Some(text) = event.clipboard_data().and_then(|data| data.get_data("text/plain").ok())
                                && !text.is_empty() {
                                    run(Command::Paste(text));
                                }
                        }
                        on:focus=move |_| {
                            focused.set(true);
                            app.editor_focused.set(true);
                            // With two editors side by side, the one that
                            // has the keyboard is the one in use.
                            app.focus_file(&path.get_value());
                        }
                        on:blur=move |_| {
                            intel.dismiss();
                            intel.signature.set(None);
                            focused.set(false);
                            app.editor_focused.set(false);
                            handle.update(|doc| doc.editor.break_undo_group());
                            if app.settings.with_untracked(|settings| settings.editor.auto_save)
                                == quark_protocol::settings::AutoSave::OnFocusChange
                                && handle.with(|doc| doc.editor.is_dirty()).unwrap_or(false)
                            {
                                docs.save(path.get_value(), None);
                            }
                        }
                    ></textarea>
                    {move || {
                        let open = intel.completion.get()?;
                        let chosen = open
                            .shown
                            .get(open.selected)
                            .and_then(|index| open.items.get(*index));
                        // A signature too long for its row is given in full below.
                        let signature = chosen
                            .and_then(|item| item.detail.clone())
                            .filter(|detail| detail.chars().count() > 26);
                        let documentation = chosen
                            .and_then(|item| item.documentation.clone())
                            .filter(|text| !text.trim().is_empty());
                        // Row and documentation heights as the style sheet sets them.
                        let row = 1.625 * f64::from(app.settings.with(|settings| settings.theme.zoom.clamp(0.7, 1.6))) * 16.0;
                        let notes = match (&documentation, &signature) {
                            (Some(_), _) => 9.0 * 16.0,
                            (None, Some(_)) => 3.75 * 16.0,
                            (None, None) => 0.0,
                        };
                        let wanted = open.shown.len().clamp(1, 9) as f64 * row + 10.0 + notes;
                        let (style, room) = popup_place(open.anchor, wanted, false);
                        // As many rows as the room allows, the chosen one among them.
                        // Where there is little, the documentation gives way first:
                        // it scrolls.
                        let rows_beside = |notes: f64| ((room - 10.0 - notes) / row).floor() as usize;
                        let fit = rows_beside(notes).max(rows_beside(notes.min(72.0)).min(6)).clamp(3, 9);
                        let rows = open
                            .shown
                            .iter()
                            .enumerate()
                            .skip(open.selected.saturating_sub(fit.saturating_sub(2)))
                            .take(fit)
                            .filter_map(|(row, index)| Some((row, open.items.get(*index)?.clone())))
                            .map(|(row, item)| {
                                let selected = row == open.selected;
                                let detail = item.detail.clone().unwrap_or_default();
                                let label = marked(&item.label, &open.typed)
                                    .into_iter()
                                    .map(|(piece, hit)| {
                                        if hit {
                                            view! { <b class="ed-suggest-hit">{piece}</b> }.into_any()
                                        } else {
                                            piece.into_any()
                                        }
                                    })
                                    .collect_view();
                                view! {
                                    <div
                                        class="ed-suggest-row"
                                        data-selected=selected.then_some("")
                                        class:line-through=item.deprecated
                                        on:pointerdown=move |event: web_sys::PointerEvent| {
                                            event.prevent_default();
                                            event.stop_propagation();
                                            intel.completion.update(|open| {
                                                if let Some(open) = open {
                                                    open.selected = row;
                                                }
                                            });
                                            intel.accept(docs, path.get_value(), handle);
                                        }
                                    >
                                        {item.kind.map(|kind| view! { <SymbolBadge kind=kind /> })}
                                        <span class="min-w-0 flex-none truncate">{label}</span>
                                        <span class="min-w-0 flex-1 truncate text-right text-on-surface-variant">{detail}</span>
                                    </div>
                                }
                            })
                            .collect_view();
                        Some(
                            view! {
                                <div class="ed-popup ed-suggest" style=style>
                                    {rows}
                                    {(signature.is_some() || documentation.is_some())
                                        .then(|| {
                                            view! {
                                                <div class="ed-suggest-doc">
                                                    {signature.map(|text| view! { <p class="ed-suggest-signature">{text}</p> })}
                                                    {documentation
                                                        .map(|text| {
                                                            view! { <div class="prose prose-compact" inner_html=crate::markdown::render(&text)></div> }
                                                        })}
                                                </div>
                                            }
                                        })}
                                </div>
                            },
                        )
                    }}
                    {move || {
                        let card = intel.hover.get()?;
                        if intel.completion.with(Option::is_some) {
                            return None;
                        }
                        let anchor = card.range.map_or(card.pos, |range| range.start);
                        let (style, _) = popup_place(Pos::new(card.pos.line, anchor.col.min(card.pos.col)), 18.0 * 16.0, false);
                        let problems = card
                            .problems
                            .iter()
                            .map(|(severity, text)| {
                                let (icon, tone) = crate::panels::problems::severity_icon(*severity);
                                view! {
                                    <div class="flex items-start gap-2 font-sans text-sm">
                                        <span class=format!("icon icon-fill mt-px flex-none text-[1.0625rem] {tone}") aria-hidden="true">{icon}</span>
                                        <span class="min-w-0 whitespace-pre-wrap">{text.clone()}</span>
                                    </div>
                                }
                            })
                            .collect_view();
                        Some(
                            view! {
                                <div
                                    class="ed-popup ed-hover selectable"
                                    on:click=move |event: web_sys::MouseEvent| {
                                        if let Some(a) = quark_ui_kit::util::event_closest(&event, "a[href]") {
                                            event.prevent_default();
                                            if let Some(url) = a.get_attribute("href")
                                                && (url.starts_with("https://") || url.starts_with("http://"))
                                            {
                                                intel.dismiss();
                                                browser.open(app, url);
                                            }
                                        }
                                    }
                                    style=style
                                    on:pointerenter=move |_| intel.keep_hover()
                                    on:pointerdown=|event: web_sys::PointerEvent| {
                                        event.stop_propagation();
                                        if quark_ui_kit::util::event_closest(&event, "a,button").is_some() {
                                            event.prevent_default();
                                        }
                                    }
                                    on:pointermove=|event: web_sys::PointerEvent| event.stop_propagation()
                                >
                                    {problems}
                                    {(!card.problems.is_empty())
                                        .then(|| {
                                            let pos = card.pos;
                                            view! {
                                                <Button
                                                    label="Show fixes"
                                                    icon="lightbulb"
                                                    kind=ButtonKind::Tonal
                                                    small=true
                                                    class="self-start font-sans"
                                                    on_click=move |event: web_sys::MouseEvent| {
                                                        intel.dismiss();
                                                        intel::code_actions_for(
                                                            app,
                                                            docs,
                                                            path.get_value(),
                                                            Range::point(pos),
                                                            f64::from(event.client_x()),
                                                            f64::from(event.client_y()),
                                                        );
                                                    }
                                                />
                                            }
                                        })}
                                    {(!card.html.is_empty()).then(|| view! { <div class="prose prose-compact" inner_html=card.html.clone()></div> })}
                                    {card.crate_update.map(|update| {
                                        let label = format!("Set requirement to {}", update.edit.text);
                                        view! {
                                            <Button label=label kind=ButtonKind::Tonal class="self-start font-sans" small=true
                                                on_click=move |_| {
                                                    intel.dismiss();
                                                    let changes = handle.update(|doc| {
                                                        (doc.editor.version() == update.version).then(|| {
                                                            doc.editor.apply_edits(std::slice::from_ref(&update.edit))
                                                        })
                                                    }).flatten();
                                                    if let Some(changes) = changes {
                                                        docs.changed(handle, changes);
                                                        if let Some(element) = input.get_untracked() {
                                                            _ = element.focus();
                                                        }
                                                    } else {
                                                        app.info("The manifest changed. Hover again to refresh the version.");
                                                    }
                                                } />
                                        }
                                    })}
                                </div>
                            },
                        )
                    }}
                    {move || {
                        let help = intel.signature.get()?;
                        if intel.completion.with(Option::is_some) {
                            return None;
                        }
                        let head = {
                            handle.rev.track();
                            handle.with(|doc| doc.editor.primary().head)?
                        };
                        let signature = help.signatures.get(help.active_signature as usize).or(help.signatures.first())?.clone();
                        let (style, _) = popup_place(head, 7.0 * 16.0, true);
                        let label: Vec<char> = signature.label.chars().collect();
                        let active = help.active_parameter.and_then(|index| signature.parameters.get(index as usize));
                        let (before, strong, after) = match active {
                            Some(parameter) if (parameter.end as usize) <= label.len() && parameter.start < parameter.end => (
                                label[..parameter.start as usize].iter().collect::<String>(),
                                label[parameter.start as usize..parameter.end as usize].iter().collect::<String>(),
                                label[parameter.end as usize..].iter().collect::<String>(),
                            ),
                            _ => (signature.label.clone(), String::new(), String::new()),
                        };
                        Some(
                            view! {
                                <div class="ed-popup ed-signature" style=style>
                                    <span>{before}</span>
                                    <strong class="text-primary">{strong}</strong>
                                    <span>{after}</span>
                                </div>
                            },
                        )
                    }}
                </div>
            </div>
            <Show when=move || show_minimap.get()>
                <minimap::Minimap
                    handle=handle
                    scroll_top=Signal::derive(move || scroll.get().0)
                    view_height=height
                    viewport=Signal::derive(move || {
                        handle.rev.track();
                        let m = metrics.get();
                        let (top, view) = (scroll.get().0, height.get());
                        handle
                            .with(|doc| {
                                if doc.rows.is_plain() {
                                    return (top / m.line, view / m.line);
                                }
                                // The lines on the first and the last row in sight.
                                let first = doc.rows.line_at((top / m.line).floor() as u32);
                                let last = doc.rows.line_at(((top + view) / m.line).floor() as u32);
                                (first as f64, (last + 1 - first.min(last)) as f64)
                            })
                            .unwrap_or((0.0, 1.0))
                    })
                    content_height=total_height
                    diagnostics=diagnostics
                    on_scroll=Callback::new(move |line: f64| {
                        let Some(element) = scroller.get_untracked() else {
                            return;
                        };
                        // Bring that line to the middle of the editor.
                        let m = metrics.get_untracked();
                        let y = handle
                            .with(|doc| {
                                if doc.rows.is_plain() {
                                    line * m.line
                                } else {
                                    m.y(doc.rows.row_of(line.max(0.0) as usize))
                                }
                            })
                            .unwrap_or(0.0);
                        let top = (y - height.get_untracked() / 2.0).max(0.0);
                        element.set_scroll_top(top.round() as i32);
                    })
                />
            </Show>
            <Show when=move || find.open.get()>
                <FindWidget
                    state=find
                    on_step=Callback::new(move |forward: bool| find_step(forward))
                    on_replace=Callback::new(move |()| replace_one())
                    on_replace_all=Callback::new(move |()| replace_all())
                    on_close=Callback::new(move |()| close_find())
                    current=Signal::derive(move || {
                        handle.rev.track();
                        let primary = handle.with(|doc| doc.editor.primary().range())?;
                        find.matches.with(|matches| matches.iter().position(|found| *found == primary))
                    })
                />
            </Show>
        </div>
    }
}

/// The indentation guides of lines `first..last`: one thin line per level,
/// drawn as one box per unbroken run of lines. The guide of the block the
/// cursor is in stands out.
fn guides_html(
    handle: DocHandle,
    first: usize,
    last: usize,
    cursor_line: usize,
    m: &Metrics,
    out: &mut String,
) {
    let Some((levels, tab)) = handle.with(|doc| {
        let tab = u32::from(doc.options.tab_size).max(1);
        let off_side = matches!(
            doc.language,
            quark_protocol::Language::Python | quark_protocol::Language::Yaml
        );
        let lines = doc.editor.len_lines();
        let levels = quark_editor::guide_levels(
            &|line| (line < lines).then(|| doc.editor.line(line)),
            first,
            last,
            tab,
            off_side,
        );
        (levels, tab)
    }) else {
        return;
    };
    // The cursor's block: the deepest guide on its line.
    let active = cursor_line
        .checked_sub(first)
        .and_then(|index| levels.get(index))
        .copied()
        .filter(|level| *level > 0);
    let deepest = levels.iter().copied().max().unwrap_or(0);
    for level in 0..deepest {
        let mut start = 0;
        while start < levels.len() {
            if levels[start] <= level {
                start += 1;
                continue;
            }
            let end = (start..levels.len())
                .find(|index| levels[*index] <= level)
                .unwrap_or(levels.len());
            let around_cursor =
                active == Some(level + 1) && (first + start..first + end).contains(&cursor_line);
            // From the first row of the run to the first row after it: lines
            // folded away take none, wrapped ones several.
            let (top, bottom) = (handle.row(first + start), handle.row(first + end));
            if bottom > top {
                _ = write!(
                    out,
                    "<div class=\"ed-guide\"{} style=\"top:{:.1}px;left:{:.2}px;height:{:.1}px\"></div>",
                    if around_cursor { " data-active" } else { "" },
                    m.y(top),
                    m.x(level * tab),
                    f64::from(bottom - top) * m.line,
                );
            }
            start = end;
        }
    }
}

/// Ask for the condition under which the breakpoint on `line` pauses the
/// program, or for the message it logs instead of pausing (`log`). The
/// breakpoint is created when the line has none; an empty answer makes it
/// an ordinary breakpoint again.
pub fn edit_breakpoint(app: App, path: &str, line: u32, log: bool) {
    let current = app.breakpoints.with_untracked(|all| {
        all.get(path).and_then(|list| {
            list.iter()
                .find(|breakpoint| breakpoint.line == line)
                .cloned()
        })
    });
    let initial = current
        .as_ref()
        .and_then(|breakpoint| {
            if log {
                breakpoint.log_message.clone()
            } else {
                breakpoint.condition.clone()
            }
        })
        .unwrap_or_default();
    let path = path.to_owned();
    let (title, label) = if log {
        (
            "Log a message instead of pausing",
            "Message; put expressions in {braces}",
        )
    } else {
        (
            "Pause only when this is true",
            "Expression in the program's language",
        )
    };
    quark_ui_kit::ui::dialog::prompt_optional(
        app,
        title,
        label,
        initial,
        "Set breakpoint",
        None,
        move |text| {
            let text = text.trim().to_owned();
            let value = (!text.is_empty()).then_some(text);
            let mut list: Vec<SourceBreakpoint> = app
                .breakpoints
                .with_untracked(|all| all.get(&path).cloned().unwrap_or_default());
            let at = match list.iter().position(|breakpoint| breakpoint.line == line) {
                Some(at) => at,
                None => {
                    list.push(SourceBreakpoint {
                        line,
                        enabled: true,
                        ..SourceBreakpoint::default()
                    });
                    list.sort_by_key(|breakpoint| breakpoint.line);
                    list.iter()
                        .position(|breakpoint| breakpoint.line == line)
                        .unwrap_or(0)
                }
            };
            if log {
                list[at].log_message = value;
            } else {
                list[at].condition = value;
            }
            let path = path.clone();
            app.breakpoints.update(|all| {
                all.insert(path, list);
            });
        },
    );
}

pub fn toggle_breakpoint(app: App, path: &str, line: u32) {
    let mut list: Vec<SourceBreakpoint> = app
        .breakpoints
        .with_untracked(|all| all.get(path).cloned().unwrap_or_default());
    match list.iter().position(|breakpoint| breakpoint.line == line) {
        Some(index) => {
            list.remove(index);
        }
        None => {
            list.push(SourceBreakpoint {
                line,
                enabled: true,
                ..SourceBreakpoint::default()
            });
            list.sort_by_key(|breakpoint| breakpoint.line);
        }
    }
    let path = path.to_owned();
    // The debugger is told by the store's own watcher (`Debugger::provide`).
    app.breakpoints.update(|all| {
        if list.is_empty() {
            all.remove(&path);
        } else {
            all.insert(path, list);
        }
    });
}
