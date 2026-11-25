// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! The minimap: the document in miniature beside the editor, for seeing
//! where one is in a file and getting somewhere else in it.
//!
//! It is painted on a canvas from the same tokens the editor draws: each
//! run of characters becomes a bar in the token's colour. A long document
//! does not fit; the minimap then scrolls with the editor, proportionally,
//! so that its first line is at the top when the editor is at the top and
//! its last at the bottom when the editor is at the end.

use leptos::{html, prelude::*};
use quark_protocol::{Severity, git::LineChangeKind, lang::Diagnostic};
use quark_syntax::TokenKind;
use quark_ui_kit::{prelude::*, util::next_frame};
use wasm_bindgen::JsCast;

use super::docs::DocHandle;

/// Width of the minimap, in CSS pixels.
pub const WIDTH: f64 = 84.0;
/// Height of a line in the minimap: two pixels of ink and one of air.
const ROW: f64 = 3.0;
const INK: f64 = 2.0;
/// Width of a character cell in the minimap.
const CELL: f64 = 1.25;
/// Where the text starts, leaving room for the change bar.
const LEFT: f64 = 6.0;

/// The colours the minimap paints with, read from the style sheet.
#[derive(Clone, Default, PartialEq)]
struct Palette {
    /// By [`TokenKind`] discriminant.
    tokens: Vec<String>,
    text: String,
    slider: String,
    error: String,
    warning: String,
    added: String,
    modified: String,
    deleted: String,
}

/// How the minimap's lines map to its pixels for the current scroll
/// position.
#[derive(Clone, Copy)]
struct Frame {
    /// Pixels of the miniature document scrolled out at the top.
    offset: f64,
    /// Height of the canvas.
    height: f64,
}

impl Frame {
    fn new(lines: usize, scroll_top: f64, view: f64, content: f64) -> Frame {
        let whole = lines as f64 * ROW;
        let offset = if whole <= view || content <= view {
            0.0
        } else {
            (scroll_top / (content - view)).clamp(0.0, 1.0) * (whole - view)
        };
        Frame {
            offset,
            height: view,
        }
    }

    fn y(&self, line: usize) -> f64 {
        line as f64 * ROW - self.offset
    }

    /// The lines that are (partly) on the canvas.
    fn lines(&self, count: usize) -> std::ops::Range<usize> {
        let first = (self.offset / ROW).floor() as usize;
        let last = ((self.offset + self.height) / ROW).ceil() as usize;
        first.min(count)..last.min(count)
    }

    /// The document line at a height on the canvas.
    fn line_at(&self, y: f64) -> f64 {
        (y + self.offset) / ROW
    }
}

fn palette(root: &web_sys::Element) -> Palette {
    let computed = |element: &web_sys::Element, property: &str| {
        window()
            .get_computed_style(element)
            .ok()
            .flatten()
            .and_then(|style| style.get_property_value(property).ok())
            .map(|value| value.trim().to_owned())
            .unwrap_or_default()
    };
    let variable = |name: &str| computed(root, name);
    // A token's colour is whatever its class resolves to inside the editor.
    let probe = document().create_element("span").ok();
    let tokens = TokenKind::ALL
        .iter()
        .map(|kind| {
            let Some(probe) = &probe else {
                return String::new();
            };
            probe.set_class_name(kind.css_class());
            if root.append_child(probe).is_err() {
                return String::new();
            }
            let color = computed(probe, "color");
            _ = root.remove_child(probe);
            color
        })
        .collect();
    Palette {
        tokens,
        text: computed(root, "color"),
        slider: variable("--color-on-surface"),
        error: variable("--color-error"),
        warning: variable("--color-warning"),
        added: variable("--color-git-added"),
        modified: variable("--color-git-modified"),
        deleted: variable("--color-git-deleted"),
    }
}

/// Everything the painter needs, gathered in one place.
struct Scene<'a> {
    palette: &'a Palette,
    frame: Frame,
    /// The editor's viewport, in document lines: where it starts and how
    /// many it shows.
    viewport: (f64, f64),
    diagnostics: &'a [Diagnostic],
}

fn paint(
    context: &web_sys::CanvasRenderingContext2d,
    handle: DocHandle,
    scene: &Scene<'_>,
) -> Option<()> {
    let Scene {
        palette,
        frame,
        viewport,
        diagnostics,
    } = scene;
    context.clear_rect(0.0, 0.0, WIDTH, frame.height);
    // The part of the document the editor shows.
    context.set_global_alpha(0.09);
    context.set_fill_style_str(&palette.slider);
    context.fill_rect(
        0.0,
        frame.y(0) + viewport.0 * ROW,
        WIDTH,
        (viewport.1 * ROW).max(8.0),
    );
    let columns = ((WIDTH - LEFT - 4.0) / CELL) as u32;
    handle.update(|doc| {
        let tab = u32::from(doc.options.tab_size).max(1);
        let count = doc.editor.len_lines();
        let (editor, highlighter) = (&doc.editor, &mut doc.highlighter);
        let text_of = |line: usize| (line < count).then(|| editor.line(line));
        context.set_global_alpha(0.72);
        for line in frame.lines(count) {
            let text = editor.line(line);
            if text.trim().is_empty() {
                continue;
            }
            let tokens = highlighter.tokens(line, &text_of);
            let y = frame.y(line);
            let mut token = 0usize;
            let mut column = 0u32;
            // A run of ink: where it starts, and in which colour.
            let mut run: Option<(u32, usize)> = None;
            let flush = |run: &mut Option<(u32, usize)>, end: u32| {
                if let Some((start, color)) = run.take() {
                    let color = palette
                        .tokens
                        .get(color)
                        .filter(|color| !color.is_empty())
                        .unwrap_or(&palette.text);
                    context.set_fill_style_str(color);
                    context.fill_rect(
                        LEFT + f64::from(start) * CELL,
                        y,
                        f64::from(end - start) * CELL,
                        INK,
                    );
                }
            };
            for (index, c) in text.char_indices() {
                if column >= columns {
                    break;
                }
                while tokens
                    .get(token)
                    .is_some_and(|known| known.end <= index as u32)
                {
                    token += 1;
                }
                // `usize::MAX` stands for text that is no token.
                let color = tokens
                    .get(token)
                    .filter(|known| known.start <= index as u32)
                    .map_or(usize::MAX, |known| known.kind as usize);
                let width = match c {
                    '\t' => tab - column % tab,
                    _ => 1,
                };
                if c.is_whitespace() {
                    flush(&mut run, column);
                } else if run.is_none_or(|(_, current)| current != color) {
                    flush(&mut run, column);
                    run = Some((column, color));
                }
                column += width;
            }
            flush(&mut run, column.min(columns));
        }
        // Lines that differ from the last commit, along the left edge.
        context.set_global_alpha(0.9);
        for change in &doc.changes {
            let (color, lines) = match change.kind {
                LineChangeKind::Added => (&palette.added, change.end.saturating_sub(change.start)),
                LineChangeKind::Modified => {
                    (&palette.modified, change.end.saturating_sub(change.start))
                }
                LineChangeKind::Deleted => (&palette.deleted, 1),
            };
            context.set_fill_style_str(color);
            context.fill_rect(
                0.0,
                frame.y(change.start as usize),
                2.0,
                (f64::from(lines.max(1)) * ROW).max(ROW),
            );
        }
    })?;
    // Problems, along the right edge: errors over warnings.
    context.set_global_alpha(0.95);
    for severity in [Severity::Warning, Severity::Error] {
        context.set_fill_style_str(if severity == Severity::Error {
            &palette.error
        } else {
            &palette.warning
        });
        for diagnostic in diagnostics
            .iter()
            .filter(|found| found.severity == severity)
        {
            let lines = diagnostic.range.end.line - diagnostic.range.start.line + 1;
            context.fill_rect(
                WIDTH - 4.0,
                frame.y(diagnostic.range.start.line as usize),
                4.0,
                (f64::from(lines) * ROW).max(ROW),
            );
        }
    }
    context.set_global_alpha(1.0);
    Some(())
}

/// The minimap of the document behind `handle`.
///
/// `scroll_top`, `view_height`, `line_height` and `content_height` describe
/// the editor's scrolling; `on_scroll` asks it to scroll to a position.
#[component]
pub fn Minimap(
    handle: DocHandle,
    #[prop(into)] scroll_top: Signal<f64>,
    #[prop(into)] view_height: Signal<f64>,
    #[prop(into)] line_height: Signal<f64>,
    #[prop(into)] content_height: Signal<f64>,
    #[prop(into)] diagnostics: Signal<Vec<Diagnostic>>,
    on_scroll: Callback<f64>,
) -> impl IntoView {
    let app = use_app();
    let canvas = NodeRef::<html::Canvas>::new();
    let colors = StoredValue::new_local(Palette::default());
    let scheduled = StoredValue::new(false);
    let dragging = StoredValue::new(false);
    // Bumped when the colours have been read anew.
    let repaint = RwSignal::new(0u32);

    let frame = move || {
        let lines = handle.with(|doc| doc.editor.len_lines()).unwrap_or(1);
        Frame::new(
            lines,
            scroll_top.get_untracked(),
            view_height.get_untracked(),
            content_height.get_untracked(),
        )
    };

    let draw = move || {
        scheduled.try_set_value(false);
        let Some(element) = canvas.try_get_untracked().flatten() else {
            return;
        };
        let height = view_height.get_untracked();
        if height < 1.0 {
            return;
        }
        // The backing store has the display's pixels, so the bars are crisp.
        let ratio = window().device_pixel_ratio().max(1.0);
        let (wide, high) = (
            (WIDTH * ratio).round() as u32,
            (height * ratio).round() as u32,
        );
        if element.width() != wide || element.height() != high {
            element.set_width(wide);
            element.set_height(high);
        }
        let Some(context) = element
            .get_context("2d")
            .ok()
            .flatten()
            .and_then(|context| context.dyn_into::<web_sys::CanvasRenderingContext2d>().ok())
        else {
            return;
        };
        _ = context.set_transform(ratio, 0.0, 0.0, ratio, 0.0, 0.0);
        let line = line_height.get_untracked().max(1.0);
        colors.with_value(|palette| {
            diagnostics.with_untracked(|diagnostics| {
                paint(
                    &context,
                    handle,
                    &Scene {
                        palette,
                        frame: frame(),
                        viewport: (scroll_top.get_untracked() / line, height / line),
                        diagnostics,
                    },
                );
            });
        });
    };
    // At most one repaint per frame, however many things changed.
    let schedule = move || {
        if scheduled.try_get_value() == Some(false) {
            scheduled.set_value(true);
            next_frame(draw);
        }
    };

    // The colours follow the theme. The style sheet's variables are set by
    // another effect; reading them a frame later sees the new ones.
    Effect::new(move |_| {
        app.settings.with(|settings| {
            (
                settings.theme.mode,
                settings.theme.accent.clone(),
                settings.theme.style,
                settings.theme.contrast,
            )
        });
        app.system_dark.track();
        canvas.track();
        next_frame(move || {
            let Some(root) = canvas
                .try_get_untracked()
                .flatten()
                .and_then(|canvas| canvas.parent_element())
            else {
                return;
            };
            colors.try_set_value(palette(&root));
            repaint.try_update(|count| *count = count.wrapping_add(1));
        });
    });
    Effect::new(move |_| {
        handle.rev.track();
        scroll_top.track();
        view_height.track();
        line_height.track();
        content_height.track();
        diagnostics.track();
        repaint.track();
        schedule();
    });

    // Pressing or dragging on the minimap brings that place to the middle
    // of the editor.
    let go = move |event: &web_sys::PointerEvent| {
        let Some(element) = canvas.get_untracked() else {
            return;
        };
        let y = f64::from(event.client_y()) - element.get_bounding_client_rect().top();
        let line = frame().line_at(y);
        let wanted = line * line_height.get_untracked() - view_height.get_untracked() / 2.0;
        on_scroll.run(wanted.max(0.0));
    };

    view! {
        <canvas
            node_ref=canvas
            class="ed-minimap"
            aria-hidden="true"
            style=format!("width:{WIDTH}px")
            on:pointerdown=move |event: web_sys::PointerEvent| {
                if event.button() != 0 {
                    return;
                }
                event.prevent_default();
                dragging.set_value(true);
                if let Some(element) = canvas.get_untracked() {
                    _ = element.set_pointer_capture(event.pointer_id());
                }
                go(&event);
            }
            on:pointermove=move |event: web_sys::PointerEvent| {
                if dragging.get_value() {
                    go(&event);
                }
            }
            on:pointerup=move |event: web_sys::PointerEvent| {
                dragging.set_value(false);
                if let Some(element) = canvas.get_untracked() {
                    _ = element.release_pointer_capture(event.pointer_id());
                }
            }
            on:pointercancel=move |_| dragging.set_value(false)
        ></canvas>
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_short_document_is_shown_whole_from_the_top() {
        let frame = Frame::new(100, 250.0, 600.0, 2100.0);
        assert_eq!(frame.offset, 0.0);
        assert_eq!(frame.y(10), 30.0);
        assert_eq!(frame.lines(100), 0..100);
        assert_eq!(frame.line_at(30.0), 10.0);
    }

    #[test]
    fn a_long_document_scrolls_in_proportion() {
        // 1000 lines of 20 px in a 600 px view: the miniature is 3000 px.
        let content = 1000.0 * 20.0;
        let top = Frame::new(1000, 0.0, 600.0, content);
        assert_eq!(top.offset, 0.0);
        assert_eq!(top.lines(1000), 0..200);
        let end = Frame::new(1000, content - 600.0, 600.0, content);
        assert_eq!(end.offset, 2400.0);
        assert_eq!(end.lines(1000), 800..1000);
        // The last line sits at the bottom edge.
        assert_eq!(end.y(999), 597.0);
        let middle = Frame::new(1000, (content - 600.0) / 2.0, 600.0, content);
        assert_eq!(middle.offset, 1200.0);
        assert_eq!(middle.line_at(300.0), 500.0);
        // Scrolling past the end (the editor allows it) changes nothing more.
        let beyond = Frame::new(1000, content, 600.0, content);
        assert_eq!(beyond.offset, 2400.0);
    }
}
