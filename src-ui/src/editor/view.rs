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
use quark_editor::{Command, Granularity, col_at_visual, visual_col};
use quark_protocol::{
    Pos, Range, Severity, debug::SourceBreakpoint, git::LineChangeKind, lang::Diagnostic,
};
use quark_ui_kit::{
    prelude::*,
    state::{Command as UiCommand, CursorInfo},
    util::{is_mac, use_element_size},
};
use wasm_bindgen::JsCast;

use super::{
    docs::{Doc, DocHandle, use_docs},
    find::{FindState, FindWidget},
    intel::{self, Intel},
    render::{self, Metrics},
};

/// Lines rendered beyond the visible ones, so scrolling does not flash.
const OVERSCAN: usize = 6;

/// Pointer position in the document.
#[derive(Clone, Copy)]
enum Hit {
    Text(Pos),
    /// The gutter beside this line; `marker` when in the breakpoint
    /// column, `run` when in the column of the run markers.
    Gutter {
        line: u32,
        marker: bool,
        run: bool,
    },
}

#[component]
pub fn CodeEditor(path: String, handle: DocHandle) -> impl IntoView {
    let app = use_app();
    let docs = use_docs();
    let root = NodeRef::<html::Div>::new();
    let scroller = NodeRef::<html::Div>::new();
    let input = NodeRef::<html::Textarea>::new();
    let probe = NodeRef::<html::Span>::new();

    let scroll = RwSignal::new((0.0_f64, 0.0_f64));
    let (width, height) = use_element_size(scroller);
    let focused = RwSignal::new(false);
    let composing = RwSignal::new(false);
    let blink = RwSignal::new(true);
    let activity = StoredValue::new(0u32);
    let cell = RwSignal::new(8.0_f64);
    let find = FindState::new();
    let dragging = StoredValue::new(false);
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
    let metrics = Memo::new(move |_| {
        let (_, line, ..) = font.get();
        let cell = cell.get().max(1.0);
        let digits = line_count.get().max(1).to_string().len().max(3) as f64;
        // Marker column, numbers, change bar.
        // Breakpoints, run markers, numbers, change bar.
        let gutter = if show_numbers.get() {
            34.0 + digits * cell + 14.0
        } else {
            42.0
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

    let tab_size = move || {
        handle
            .with(|doc| u32::from(doc.options.tab_size))
            .unwrap_or(4)
    };
    let line_text = move |line: usize| handle.with(|doc| doc.editor.line(line)).unwrap_or_default();

    // ---- What is visible ----------------------------------------------------
    let visible = Memo::new(move |_| {
        let m = metrics.get();
        let (top, _) = scroll.get();
        let count = line_count.get();
        let first = ((top / m.line).floor() as usize)
            .saturating_sub(OVERSCAN)
            .min(count);
        let last =
            (((top + height.get().max(m.line)) / m.line).ceil() as usize + OVERSCAN).min(count);
        (first, last.max(first))
    });
    let content_width = Memo::new(move |_| {
        // The longest visible line decides how far one can scroll sideways;
        // it only ever grows while the document stays open.
        handle.rev.track();
        let (first, last) = visible.get();
        let m = metrics.get();
        let tab = tab_size();
        let widest = handle
            .with(|doc| {
                (first..last)
                    .map(|line| quark_editor::visual_width(&doc.editor.line(line), tab))
                    .max()
                    .unwrap_or(0)
            })
            .unwrap_or(0);
        m.gutter + m.pad + f64::from(widest + 8) * m.cell
    });
    let max_width = RwSignal::new(0.0_f64);
    Effect::new(move |_| {
        let wanted = content_width.get();
        if wanted > max_width.get_untracked() {
            max_width.set(wanted);
        }
    });
    let scroll_past_end = Memo::new(move |_| {
        app.settings
            .with(|settings| settings.editor.scroll_past_end)
    });
    let total_height = Memo::new(move |_| {
        let m = metrics.get();
        let lines = line_count.get() as f64 * m.line;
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
        let Some(head) = handle.with(|doc| doc.editor.primary().head) else {
            return;
        };
        let m = metrics.get_untracked();
        let tab = tab_size();
        let x = m.x(visual_col(&line_text(head.line as usize), head.col, tab));
        let y = m.y(head.line as usize);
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
        _ = set_timeout(
            move || {
                if activity.get_value() == stamp {
                    blink.set(true);
                }
            },
            std::time::Duration::from_millis(550),
        );
    };

    // Run a command on the model and deal with everything that follows.
    let run = move |command: Command| {
        let changes = handle
            .update(|doc| doc.editor.exec(command))
            .unwrap_or_default();
        docs.changed(handle, changes);
        poke();
        reveal_cursor(false);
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
        handle.update(|doc| {
            let range = Range::new(
                doc.editor.clamp(request.range.start),
                doc.editor.clamp(request.range.end),
            );
            doc.editor.select_range(range);
        });
        handle.touch();
        app.reveal.set(None);
        // After layout, so the scroller has its size.
        _ = request_animation_frame(move || {
            reveal_cursor(true);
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
        handle.update(|doc| doc.editor.select_range(matches[index]));
        handle.touch();
        reveal_cursor(false);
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
        quark_ui_kit::util::focus_later("[data-find-input]");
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
    {
        let is_me =
            move || app.active_path_untracked().as_deref() == Some(path.get_value().as_str());
        // Where the caret is in the window, for menus that open at it.
        let caret_on_screen = move || -> (f64, f64) {
            let Some(element) = scroller.get_untracked() else {
                return (200.0, 200.0);
            };
            let rect = element.get_bounding_client_rect();
            let m = metrics.get_untracked();
            let head = handle
                .with(|doc| doc.editor.primary().head)
                .unwrap_or_default();
            let column = visual_col(
                &handle
                    .with(|doc| doc.editor.line(head.line as usize))
                    .unwrap_or_default(),
                head.col,
                4,
            );
            (
                rect.left() + m.gutter + m.pad + m.x(column) - f64::from(element.scroll_left()),
                rect.top() + m.y(head.line as usize + 1) - f64::from(element.scroll_top()) + 4.0,
            )
        };
        app.register_all([
            UiCommand::new("file.save", "File", "Save", move || {
                if let Some(path) = app.active_path_untracked() {
                    docs.save(path, None);
                }
            })
            .icon("save")
            .keys("Mod+S")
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
            UiCommand::new(
                "editor.goToDefinition",
                "Go",
                "Go to definition",
                move || {
                    if !is_me() {
                        return;
                    }
                    let path = path.get_value();
                    let Some(at) = handle.with(|doc| doc.editor.primary().head) else {
                        return;
                    };
                    spawn(async move {
                        match api::lang_definition(&path, at).await {
                            Ok(locations) => match locations.into_iter().next() {
                                Some(location) => app.open_file(
                                    location.path,
                                    Some(Range::point(location.range.start)),
                                ),
                                None => app.info("No definition found for the name at the cursor."),
                            },
                            Err(error) => app.error("Could not look up the definition", &error),
                        }
                    });
                },
            )
            .keys("F12")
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
    }

    // What can be run in the file, for the markers in the gutter.
    Effect::new(move |previous: Option<()>| {
        handle.text_rev.track();
        handle.load.track();
        intel.refresh_lenses(path.get_value(), if previous.is_some() { 900 } else { 250 });
    });

    // ---- Pointer --------------------------------------------------------------------------
    let hit = move |event: &web_sys::MouseEvent| -> Option<Hit> {
        let element = scroller.get_untracked()?;
        let rect = element.get_bounding_client_rect();
        let m = metrics.get_untracked();
        let x = f64::from(event.client_x()) - rect.left();
        let y = f64::from(event.client_y()) - rect.top() + f64::from(element.scroll_top());
        let last_line = line_count.get_untracked().saturating_sub(1);
        let line = ((y / m.line).floor().max(0.0) as usize).min(last_line);
        if x < m.gutter {
            return Some(Hit::Gutter {
                line: line as u32,
                marker: x < 17.0,
                run: (17.0..34.0).contains(&x),
            });
        }
        let text_x = x - m.gutter - m.pad + f64::from(element.scroll_left());
        let column = (text_x / m.cell).round().max(0.0) as u32;
        let col = col_at_visual(&line_text(line), column, tab_size());
        Some(Hit::Text(Pos::new(line as u32, col)))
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
                handle.update(|doc| {
                    doc.editor
                        .pointer_down(pos, granularity, event.shift_key() && !add, add)
                });
                dragging.set_value(true);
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
        let command = match key.as_str() {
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

    // What typing sets off: completion while a word grows, on the
    // characters that open a namespace or member list, and signature help
    // inside a call.
    let after_typing = move |text: &str| {
        let mut chars = text.chars();
        let (Some(typed), None) = (chars.next(), chars.next()) else {
            intel.dismiss();
            return;
        };
        if !app
            .settings
            .with_untracked(|settings| settings.editor.suggest_on_type)
        {
            return;
        }
        if typed.is_alphanumeric() || typed == '_' {
            match intel
                .completion
                .with_untracked(|open| open.as_ref().map(|open| open.incomplete))
            {
                Some(false) => intel.refilter(handle),
                _ => intel.complete(path.get_value(), handle, None),
            }
        } else if matches!(typed, '.' | ':' | '/' | '<' | '@' | '"' | '\'') {
            intel.complete(path.get_value(), handle, Some(typed.to_string()));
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
            let Doc {
                editor,
                highlighter,
                ..
            } = doc;
            let text_of = |line: usize| (line < editor.len_lines()).then(|| editor.line(line));
            for line in first..last {
                let text = editor.line(line);
                let tokens = highlighter.tokens(line, &text_of);
                _ = write!(
                    out,
                    "<div class=\"ed-line\" style=\"top:{:.1}px\">",
                    m.y(line)
                );
                render::line_html(&text, &tokens, tab, show_whitespace, &mut out);
                out.push_str("</div>");
            }
        });
        out
    };
    let diagnostics = Memo::new(move |_| app.diagnostics.with(|store| store.of(&path.get_value())));
    let breakpoints = Memo::new(move |_| {
        app.breakpoints
            .with(|all| all.get(&path.get_value()).cloned().unwrap_or_default())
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

    let back_html = move || {
        handle.rev.track();
        let (first, last) = visible.get();
        let m = metrics.get();
        let tab = tab_size();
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
            _ = write!(
                out,
                "<div class=\"ed-exec-line\" style=\"top:{:.1}px;height:{:.1}px\"></div>",
                m.y(line),
                m.line
            );
        }
        if highlight_line.get() && primary.is_empty() && selections.len() == 1 {
            let line = primary.head.line as usize;
            if line >= first && line < last {
                _ = write!(
                    out,
                    "<div class=\"ed-current-line\" style=\"top:{:.1}px;height:{:.1}px\"></div>",
                    m.y(line),
                    m.line
                );
            }
        }
        // Everything below is positioned from the text origin.
        _ = write!(
            out,
            "<div style=\"position:absolute;top:0;left:{:.1}px\">",
            m.gutter + m.pad
        );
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
                    "ed-match", attributes, *found, false, first, last, &m, tab, &line_text,
                    &mut out,
                );
            }
        });
        render::selections_html(&selections, first, last, &m, tab, &line_text, &mut out);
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
                    tab,
                    &line_text,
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
        let tab = tab_size();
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
                let mut boxes = String::new();
                render::range_boxes(
                    "ed-squiggle",
                    &format!("data-severity=\"{severity}\""),
                    range,
                    false,
                    first,
                    last,
                    &m,
                    tab,
                    &line_text,
                    &mut boxes,
                );
                // Squiggles sit at the bottom of their line.
                out.push_str(&boxes.replace(
                    "height:",
                    &format!("margin-top:{:.1}px;max-height:3px;height:", m.line - 3.0),
                ));
            }
        });
        if let Some(selections) = handle.with(|doc| doc.editor.selections().to_vec()) {
            let blinking =
                blink.get() && app.settings.with(|settings| settings.editor.cursor_blink);
            render::cursors_html(
                &selections,
                first,
                last,
                &m,
                tab,
                blinking,
                &line_text,
                &mut out,
            );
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
        let current = handle
            .with(|doc| doc.editor.primary().head.line as usize)
            .unwrap_or(0);
        if numbers {
            for line in first..last {
                _ = write!(
                    out,
                    "<div class=\"ed-ln\"{} style=\"top:{:.1}px;right:14px\">{}</div>",
                    if line == current { " data-current" } else { "" },
                    m.y(line),
                    line + 1,
                );
            }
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
                let lines = if change.kind == LineChangeKind::Deleted { 0 } else { end - start };
                _ = write!(
                    out,
                    "<div class=\"ed-change\" data-kind=\"{kind}\" style=\"top:{:.1}px;right:4px;height:{:.1}px\"></div>",
                    m.y(start) - if change.kind == LineChangeKind::Deleted { 4.0 } else { 0.0 },
                    lines as f64 * m.line,
                );
            }
        });
        let size = (m.line * 0.5).clamp(8.0, 14.0);
        breakpoints.with(|list| {
            for breakpoint in list {
                let line = breakpoint.line as usize;
                if line < first || line >= last {
                    continue;
                }
                let state = if !breakpoint.enabled {
                    "disabled"
                } else if breakpoint.condition.is_some() || breakpoint.log_message.is_some() {
                    "conditional"
                } else {
                    "set"
                };
                _ = write!(
                    out,
                    "<div class=\"ed-breakpoint\" data-state=\"{state}\" style=\"top:{:.1}px;left:5px;width:{size:.1}px;height:{size:.1}px\"></div>",
                    m.y(line) + (m.line - size) / 2.0,
                );
            }
        });
        intel.lenses.with(|lenses| {
            let mut marked = None;
            for lens in lenses {
                let line = lens.range.start.line as usize;
                if line < first || line >= last || marked == Some(line) {
                    continue;
                }
                marked = Some(line);
                _ = write!(
                    out,
                    "<span class=\"icon icon-fill ed-run\" style=\"top:{:.1}px;left:17px;font-size:{:.0}px\">play_arrow</span>",
                    m.y(line) + (m.line - m.line * 0.8) / 2.0,
                    m.line * 0.8,
                );
            }
        });
        if let Some(line) = exec_line
            .get()
            .filter(|line| *line >= first && *line < last)
        {
            _ = write!(
                out,
                "<span class=\"icon icon-fill\" style=\"position:absolute;top:{:.1}px;left:2px;font-size:{:.0}px;color:var(--color-warning)\">arrow_right</span>",
                m.y(line) + (m.line - m.line * 0.9) / 2.0,
                m.line * 0.9,
            );
        }
        out
    };

    // The hidden input follows the caret so IME windows appear beside it.
    let input_style = move || {
        handle.rev.track();
        let m = metrics.get();
        let Some(head) = handle.with(|doc| doc.editor.primary().head) else {
            return String::new();
        };
        let x = m.gutter
            + m.pad
            + m.x(visual_col(
                &line_text(head.line as usize),
                head.col,
                tab_size(),
            ));
        format!(
            "top:{:.1}px;left:{:.1}px;height:{:.1}px",
            m.y(head.line as usize),
            x,
            m.line
        )
    };

    // Resting the pointer on something shows what is known about it: the
    // problems reported there and what the language tools say.
    let hover_tip = move |event: web_sys::PointerEvent| {
        if dragging.get_value() || event.buttons() != 0 {
            return;
        }
        let Some(Hit::Text(pos)) = hit(&event) else {
            intel.hover_at(path.get_value(), Pos::new(u32::MAX, 0), Vec::new(), false);
            return;
        };
        let line: Vec<char> = line_text(pos.line as usize).chars().collect();
        let on_word = line
            .get(pos.col as usize)
            .is_some_and(|c| c.is_alphanumeric() || *c == '_');
        let problems: Vec<Diagnostic> = diagnostics.with_untracked(|list| {
            list.iter()
                .filter(|diagnostic| diagnostic.range.touches(pos))
                .cloned()
                .collect()
        });
        intel.hover_at(path.get_value(), pos, problems, on_word);
    };

    // Where a popup anchored at `pos` goes, and whether it opens upwards
    // because there is no room below.
    let popup_place = move |pos: Pos, room: f64| -> (String, bool) {
        let m = metrics.get();
        let x = m.gutter
            + m.pad
            + m.x(visual_col(
                &line_text(pos.line as usize),
                pos.col,
                tab_size(),
            ));
        let (top, _) = scroll.get();
        let below = m.y(pos.line as usize + 1);
        let up = below + room > top + height.get() && m.y(pos.line as usize) - top > room;
        let style = if up {
            format!(
                "left:{x:.1}px;top:{:.1}px;transform:translateY(-100%)",
                m.y(pos.line as usize) - 2.0
            )
        } else {
            format!("left:{x:.1}px;top:{:.1}px", below + 2.0)
        };
        (style, up)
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
                on:scroll=move |event| {
                    if let Some(element) = quark_ui_kit::util::event_element(&event) {
                        scroll.set((f64::from(element.scroll_top()), f64::from(element.scroll_left())));
                    }
                    if intel.hover.with_untracked(Option::is_some) {
                        intel.hover.set(None);
                    }
                }
                on:pointerleave=move |_| intel.hover_at(path.get_value(), Pos::new(u32::MAX, 0), Vec::new(), false)
                on:pointerdown=on_pointer_down
                on:pointermove=move |event| {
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
                    style:width=move || format!("{:.0}px", max_width.get().max(width.get()))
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
                        let (style, _) = popup_place(open.anchor, 220.0);
                        let rows = open
                            .shown
                            .iter()
                            .enumerate()
                            .skip(open.selected.saturating_sub(6))
                            .take(12)
                            .filter_map(|(row, index)| Some((row, open.items.get(*index)?.clone())))
                            .map(|(row, item)| {
                                let selected = row == open.selected;
                                let detail = item.detail.clone().unwrap_or_default();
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
                                        <span class="min-w-0 flex-none truncate">{item.label.clone()}</span>
                                        <span class="min-w-0 flex-1 truncate text-right text-on-surface-variant">{detail}</span>
                                    </div>
                                }
                            })
                            .collect_view();
                        let documentation = open
                            .shown
                            .get(open.selected)
                            .and_then(|index| open.items.get(*index))
                            .and_then(|item| item.documentation.clone())
                            .filter(|text| !text.trim().is_empty());
                        Some(
                            view! {
                                <div class="ed-popup ed-suggest" style=style>
                                    {rows}
                                    {documentation
                                        .map(|text| {
                                            view! { <div class="prose prose-compact ed-suggest-doc" inner_html=crate::markdown::render(&text)></div> }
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
                        let (style, _) = popup_place(Pos::new(card.pos.line, anchor.col.min(card.pos.col)), 180.0);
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
                                    style=style
                                    on:pointerdown=|event: web_sys::PointerEvent| event.stop_propagation()
                                    on:pointermove=|event: web_sys::PointerEvent| event.stop_propagation()
                                >
                                    {problems}
                                    {(!card.html.is_empty()).then(|| view! { <div class="prose prose-compact" inner_html=card.html.clone()></div> })}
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
                        let m = metrics.get();
                        let x = m.gutter + m.pad + m.x(visual_col(&line_text(head.line as usize), head.col, tab_size()));
                        let style = format!("left:{x:.1}px;top:{:.1}px;transform:translateY(-100%)", m.y(head.line as usize) - 2.0);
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

/// Add or remove the breakpoint on a line, and tell the debugger.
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
    quark_ui_kit::ui::dialog::prompt(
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
                all.insert(path.clone(), list.clone());
            });
            spawn(async move {
                if let Err(error) = api::debug_set_breakpoints(&path, &list).await {
                    app.error("Could not set the breakpoint", &error);
                }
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
    app.breakpoints.update(|all| {
        if list.is_empty() {
            all.remove(&path);
        } else {
            all.insert(path.clone(), list.clone());
        }
    });
    spawn(async move {
        if let Err(error) = api::debug_set_breakpoints(&path, &list).await {
            log::debug!("debug_set_breakpoints: {error}");
        }
    });
}
