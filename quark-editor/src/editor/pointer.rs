// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! Pointer input: clicks, multi-clicks and drags.

use quark_protocol::Pos;

use super::Editor;
use crate::{Granularity, Selection};

/// A pointer gesture in progress: what the click that started it selected,
/// and how much a drag adds at a time. Dragging modifies the primary
/// selection.
#[derive(Debug, Clone, Copy)]
pub(super) struct Drag {
    granularity: Granularity,
    /// Char offsets of the unit first selected (equal for a plain click).
    origin: (usize, usize),
}

impl Editor {
    /// The char offset a pointer position refers to: clamped to the document
    /// and never inside a grapheme cluster.
    fn pointer_offset(&self, pos: Pos) -> usize {
        self.buf.snap_to_grapheme(self.buf.offset(pos))
    }

    /// The whole of the line containing `offset`, line break included.
    fn line_unit(&self, offset: usize) -> (usize, usize) {
        let line = self.buf.line_of(offset);
        (self.buf.line_start(line), self.buf.line_start(line + 1))
    }

    /// What a click at `offset` selects by itself.
    fn unit_at(&self, offset: usize, granularity: Granularity) -> (usize, usize) {
        match granularity {
            Granularity::Char => (offset, offset),
            Granularity::Word => self.click_range_at(offset),
            Granularity::Line => self.line_unit(offset),
        }
    }

    /// Mouse down at `pos`.
    ///
    /// `granularity` comes from the click count (1 → [`Granularity::Char`],
    /// 2 → [`Granularity::Word`], 3 → [`Granularity::Line`]). With `extend`
    /// (Shift held) the primary selection is extended to the click and the
    /// other cursors are dropped. With `add` (Alt or Ctrl held) a new cursor
    /// is added — or, when the click hits an existing cursor and there are
    /// several, that cursor is removed. Otherwise the click leaves a single
    /// cursor.
    pub fn pointer_down(&mut self, pos: Pos, granularity: Granularity, extend: bool, add: bool) {
        self.interrupt();
        let offset = self.pointer_offset(pos);
        if extend {
            let anchor = self.buf.offset(self.primary().anchor);
            self.install(vec![(self.primary(), None)], 0);
            self.drag = Some(Drag {
                granularity,
                origin: (anchor, anchor),
            });
            self.pointer_drag(pos);
        } else {
            let unit = self.unit_at(offset, granularity);
            let clicked = self.buf.pos(offset);
            let hit = self
                .selections
                .iter()
                .position(|s| s.start() <= clicked && clicked <= s.end());
            match hit {
                Some(index)
                    if add && granularity == Granularity::Char && self.selections.len() > 1 =>
                {
                    let mut list: Vec<_> = self.selections.iter().map(|&s| (s, None)).collect();
                    list.remove(index);
                    let primary = if self.primary > index {
                        self.primary - 1
                    } else {
                        self.primary.min(list.len() - 1)
                    };
                    self.install(list, primary);
                }
                _ => {
                    let new = Selection::new(self.buf.pos(unit.0), self.buf.pos(unit.1));
                    let mut list: Vec<_> = if add {
                        self.selections.iter().map(|&s| (s, None)).collect()
                    } else {
                        Vec::new()
                    };
                    list.push((new, None));
                    let primary = list.len() - 1;
                    self.install(list, primary);
                    self.drag = Some(Drag {
                        granularity,
                        origin: unit,
                    });
                }
            }
        }
        self.prune_snippets();
    }

    /// Mouse drag to `pos` after [`Editor::pointer_down`]: extends the
    /// selection that the gesture started from its original anchor, by whole
    /// words or lines when it started with a double or triple click.
    ///
    /// Without a gesture in progress the primary selection is simply
    /// extended to `pos`.
    pub fn pointer_drag(&mut self, pos: Pos) {
        self.history.close_group();
        self.occurrence = None;
        let offset = self.pointer_offset(pos);
        let (anchor, head) = match self.drag {
            None => (self.buf.offset(self.primary().anchor), offset),
            Some(Drag {
                granularity,
                origin,
            }) => match granularity {
                Granularity::Char => (origin.0, offset),
                Granularity::Word => {
                    let word = self.word_range_at(offset).unwrap_or((offset, offset));
                    if offset < origin.0 {
                        (origin.1, word.0.min(offset))
                    } else if offset > origin.1 {
                        (origin.0, word.1.max(offset))
                    } else {
                        origin
                    }
                }
                Granularity::Line => {
                    let line = self.line_unit(offset);
                    if offset < origin.0 {
                        (origin.1, line.0)
                    } else if origin.0 == origin.1 || offset >= origin.1 {
                        // Below the line the gesture started on (or extending
                        // a plain selection, which has no line of its own).
                        (origin.0, line.1)
                    } else {
                        origin
                    }
                }
            },
        };
        let drag = self.drag;
        let mut list: Vec<_> = self.selections.iter().map(|&s| (s, None)).collect();
        let new = Selection::new(self.buf.pos(anchor), self.buf.pos(head));
        let primary = self.primary.min(list.len().saturating_sub(1));
        match list.get_mut(primary) {
            Some(slot) => *slot = (new, None),
            None => list.push((new, None)),
        }
        self.install(list, primary);
        self.drag = drag;
        self.prune_snippets();
    }
}
