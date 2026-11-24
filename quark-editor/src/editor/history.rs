// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! Undo and redo.
//!
//! A step stores the *inverse edits* of what it did, never a snapshot of the
//! document, so its cost is the size of the text it removed. The history is
//! bounded both in steps and in bytes.

use std::collections::VecDeque;

use super::transact::Edit;
use crate::{Selection, chars::CharClass};

/// Most undo steps kept.
const MAX_STEPS: usize = 2_000;
/// Most text kept in the undo history, in bytes. The newest step is always
/// kept, however large.
const MAX_BYTES: usize = 64 * 1024 * 1024;

/// The selections at one moment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Cursors {
    pub(crate) selections: Vec<Selection>,
    pub(crate) primary: usize,
}

/// How a step may be merged with its predecessor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Group {
    /// A step of its own.
    Alone,
    /// One typed character of the given class.
    Typing(CharClass),
    /// One Backspace that removed text of the given class.
    Backspace(CharClass),
    /// One Delete that removed text of the given class.
    Delete(CharClass),
}

impl Group {
    /// Whether a step of kind `self` continues a run of kind `prev`.
    fn continues(self, prev: Group) -> bool {
        match (prev, self) {
            // A word, with the spaces in front of it: "one step per word".
            // A space after something else starts the next step.
            (Group::Typing(a), Group::Typing(b)) => a == b || a == CharClass::Space,
            (Group::Backspace(a), Group::Backspace(b)) => a == b,
            (Group::Delete(a), Group::Delete(b)) => a == b,
            _ => false,
        }
    }
}

/// One undoable (or redoable) step.
#[derive(Debug, Clone)]
struct Entry {
    /// Batches of edits that take the document from one side of the step to
    /// the other. They are applied last to first.
    steps: Vec<Vec<Edit>>,
    /// Selections before the step was first made.
    before: Cursors,
    /// Selections after it.
    after: Cursors,
    /// Identity of the document state before the step.
    state_before: u64,
    /// Identity of the document state after the step.
    state_after: u64,
    /// Memory held by `steps`.
    cost: usize,
}

fn cost_of(steps: &[Vec<Edit>]) -> usize {
    steps.iter().flatten().map(Edit::cost).sum()
}

/// What [`History::undo`] and [`History::redo`] hand out: the edits to apply
/// and the selections to restore afterwards.
#[derive(Debug)]
pub(crate) struct Replay {
    pub(crate) steps: Vec<Vec<Edit>>,
    pub(crate) cursors: Cursors,
    entry: Pending,
}

/// The parts of an entry that survive a replay.
#[derive(Debug)]
struct Pending {
    before: Cursors,
    after: Cursors,
    state_before: u64,
    state_after: u64,
}

/// The undo and redo stacks, and the bookkeeping behind
/// [`crate::Editor::is_dirty`].
#[derive(Debug, Clone)]
pub(crate) struct History {
    undo: VecDeque<Entry>,
    redo: Vec<Entry>,
    undo_cost: usize,
    /// Identity of the current document state. Every transaction creates a
    /// fresh one; undo and redo move between remembered ones.
    state: u64,
    next_state: u64,
    /// The state that was current at the last save.
    saved: Option<u64>,
    /// Kind of the newest undo step while it can still absorb more edits.
    open: Option<Group>,
}

impl History {
    pub(crate) fn new() -> Self {
        Self {
            undo: VecDeque::new(),
            redo: Vec::new(),
            undo_cost: 0,
            state: 0,
            next_state: 1,
            saved: Some(0),
            open: None,
        }
    }

    /// True when the document differs from the last saved state.
    pub(crate) fn is_dirty(&self) -> bool {
        self.saved != Some(self.state)
    }

    /// Remembers the current state as the saved one.
    pub(crate) fn mark_saved(&mut self) {
        self.saved = Some(self.state);
        // The saved state must stay reachable by undo as a step boundary.
        self.open = None;
    }

    /// Stops the newest step from absorbing further edits.
    pub(crate) fn close_group(&mut self) {
        self.open = None;
    }

    /// Records a finished transaction. `steps` are its inverse batches in
    /// the order they were applied.
    pub(crate) fn record(
        &mut self,
        steps: Vec<Vec<Edit>>,
        before: Cursors,
        after: Cursors,
        group: Group,
    ) {
        self.redo.clear();
        let state_before = self.state;
        self.state = self.next_state;
        self.next_state += 1;

        let added = cost_of(&steps);
        let merge = self.open.is_some_and(|open| group.continues(open));
        if merge && let Some(last) = self.undo.back_mut() {
            last.steps.extend(steps);
            last.after = after;
            last.state_after = self.state;
            last.cost += added;
        } else {
            self.undo.push_back(Entry {
                steps,
                before,
                after,
                state_before,
                state_after: self.state,
                cost: added,
            });
        }
        self.undo_cost += added;
        self.open = (group != Group::Alone).then_some(group);

        while self.undo.len() > MAX_STEPS || (self.undo_cost > MAX_BYTES && self.undo.len() > 1) {
            if let Some(dropped) = self.undo.pop_front() {
                self.undo_cost = self.undo_cost.saturating_sub(dropped.cost);
            }
        }
    }

    /// Takes the newest undo step off its stack.
    pub(crate) fn undo(&mut self) -> Option<Replay> {
        self.open = None;
        let entry = self.undo.pop_back()?;
        self.undo_cost = self.undo_cost.saturating_sub(entry.cost);
        Some(Replay {
            steps: entry.steps,
            cursors: entry.before.clone(),
            entry: Pending {
                before: entry.before,
                after: entry.after,
                state_before: entry.state_before,
                state_after: entry.state_after,
            },
        })
    }

    /// Takes the newest redo step off its stack.
    pub(crate) fn redo(&mut self) -> Option<Replay> {
        self.open = None;
        let entry = self.redo.pop()?;
        Some(Replay {
            steps: entry.steps,
            cursors: entry.after.clone(),
            entry: Pending {
                before: entry.before,
                after: entry.after,
                state_before: entry.state_before,
                state_after: entry.state_after,
            },
        })
    }

    /// Completes an undo: `inverse` are the inverse batches produced while
    /// replaying, in the order they were produced.
    pub(crate) fn finish_undo(&mut self, replay: Replay, inverse: Vec<Vec<Edit>>) {
        let Pending {
            before,
            after,
            state_before,
            state_after,
        } = replay.entry;
        self.state = state_before;
        let cost = cost_of(&inverse);
        self.redo.push(Entry {
            steps: inverse,
            before,
            after,
            state_before,
            state_after,
            cost,
        });
    }

    /// Completes a redo, the mirror image of [`History::finish_undo`].
    pub(crate) fn finish_redo(&mut self, replay: Replay, inverse: Vec<Vec<Edit>>) {
        let Pending {
            before,
            after,
            state_before,
            state_after,
        } = replay.entry;
        self.state = state_after;
        let cost = cost_of(&inverse);
        self.undo_cost += cost;
        self.undo.push_back(Entry {
            steps: inverse,
            before,
            after,
            state_before,
            state_after,
            cost,
        });
    }

    /// Number of steps that can be undone.
    #[cfg(test)]
    pub(crate) fn undo_depth(&self) -> usize {
        self.undo.len()
    }

    /// Number of steps that can be redone.
    #[cfg(test)]
    pub(crate) fn redo_depth(&self) -> usize {
        self.redo.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use quark_protocol::Pos;

    fn cursors() -> Cursors {
        Cursors {
            selections: vec![Selection::caret(Pos::ZERO)],
            primary: 0,
        }
    }

    fn step(text: &str) -> Vec<Vec<Edit>> {
        vec![vec![Edit::new(0, 1, text)]]
    }

    #[test]
    fn a_fresh_history_is_clean_and_empty() {
        let mut history = History::new();
        assert!(!history.is_dirty());
        assert!(history.undo().is_none());
        assert!(history.redo().is_none());
    }

    #[test]
    fn undoing_back_to_the_saved_state_is_clean_again() {
        let mut history = History::new();
        history.record(step("a"), cursors(), cursors(), Group::Alone);
        assert!(history.is_dirty());
        history.mark_saved();
        assert!(!history.is_dirty());
        history.record(step("b"), cursors(), cursors(), Group::Alone);
        assert!(history.is_dirty());

        let replay = history.undo().expect("one step to undo");
        history.finish_undo(replay, step("b"));
        assert!(!history.is_dirty());

        let replay = history.undo().expect("another step to undo");
        history.finish_undo(replay, step("a"));
        assert!(history.is_dirty());

        let replay = history.redo().expect("a step to redo");
        history.finish_redo(replay, step("a"));
        assert!(!history.is_dirty());
    }

    #[test]
    fn a_new_edit_after_undo_never_reaches_the_saved_state_again() {
        let mut history = History::new();
        history.record(step("a"), cursors(), cursors(), Group::Alone);
        history.mark_saved();
        let replay = history.undo().expect("a step to undo");
        history.finish_undo(replay, step("a"));
        history.record(step("c"), cursors(), cursors(), Group::Alone);
        assert!(history.is_dirty());
        assert_eq!(history.redo_depth(), 0);
        let replay = history.undo().expect("a step to undo");
        history.finish_undo(replay, step("c"));
        assert!(history.is_dirty());
    }

    #[test]
    fn typing_merges_by_word() {
        use CharClass::{Punct, Space, Word};
        let mut history = History::new();
        for class in [Word, Word, Word] {
            history.record(step("x"), cursors(), cursors(), Group::Typing(class));
        }
        assert_eq!(history.undo_depth(), 1);
        // A space after a word starts a new step; the next word joins it.
        history.record(step("x"), cursors(), cursors(), Group::Typing(Space));
        assert_eq!(history.undo_depth(), 2);
        history.record(step("x"), cursors(), cursors(), Group::Typing(Word));
        assert_eq!(history.undo_depth(), 2);
        // Punctuation after a word is a different class.
        history.record(step("x"), cursors(), cursors(), Group::Typing(Punct));
        assert_eq!(history.undo_depth(), 3);
        history.record(step("x"), cursors(), cursors(), Group::Alone);
        assert_eq!(history.undo_depth(), 4);
        history.record(step("x"), cursors(), cursors(), Group::Typing(Punct));
        assert_eq!(history.undo_depth(), 5);
    }

    #[test]
    fn closing_the_group_or_saving_stops_merging() {
        use CharClass::Word;
        let mut history = History::new();
        history.record(step("x"), cursors(), cursors(), Group::Typing(Word));
        history.close_group();
        history.record(step("x"), cursors(), cursors(), Group::Typing(Word));
        assert_eq!(history.undo_depth(), 2);
        history.mark_saved();
        history.record(step("x"), cursors(), cursors(), Group::Typing(Word));
        assert_eq!(history.undo_depth(), 3);
    }

    #[test]
    fn deletions_merge_only_with_their_own_kind() {
        use CharClass::Word;
        let mut history = History::new();
        history.record(step("x"), cursors(), cursors(), Group::Backspace(Word));
        history.record(step("x"), cursors(), cursors(), Group::Backspace(Word));
        assert_eq!(history.undo_depth(), 1);
        history.record(step("x"), cursors(), cursors(), Group::Delete(Word));
        assert_eq!(history.undo_depth(), 2);
        history.record(step("x"), cursors(), cursors(), Group::Typing(Word));
        assert_eq!(history.undo_depth(), 3);
    }

    #[test]
    fn the_history_is_bounded() {
        let mut history = History::new();
        for _ in 0..MAX_STEPS + 50 {
            history.record(step("x"), cursors(), cursors(), Group::Alone);
        }
        assert_eq!(history.undo_depth(), MAX_STEPS);

        let mut history = History::new();
        let big = "x".repeat(MAX_BYTES / 2 + 1);
        for _ in 0..3 {
            history.record(step(&big), cursors(), cursors(), Group::Alone);
        }
        assert_eq!(history.undo_depth(), 1);
    }
}
