// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! Where the user has been, for "Go back" and "Go forward".
//!
//! The history works like a browser's: jumping somewhere leaves the place
//! one came from behind, going back makes the place one left the way
//! forward again, and jumping anew forgets the way forward.

use quark_protocol::Pos;

/// A place in a file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NavPoint {
    pub path: String,
    pub pos: Pos,
}

impl NavPoint {
    pub fn new(path: impl Into<String>, pos: Pos) -> Self {
        Self {
            path: path.into(),
            pos,
        }
    }

    /// Whether `other` is so close that going there would not be going
    /// anywhere: the same line of the same file.
    fn is_near(&self, other: &NavPoint) -> bool {
        self.path == other.path && self.pos.line == other.pos.line
    }
}

/// The places behind and ahead of where the user is now.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct NavHistory {
    back: Vec<NavPoint>,
    forward: Vec<NavPoint>,
}

impl NavHistory {
    /// Places remembered in each direction.
    const KEEP: usize = 80;

    /// The user is jumping away from `from`: it becomes the place "Go
    /// back" returns to, and whatever lay ahead is forgotten.
    pub fn leave(&mut self, from: NavPoint) {
        self.forward.clear();
        Self::push(&mut self.back, from);
    }

    fn push(list: &mut Vec<NavPoint>, point: NavPoint) {
        match list.last_mut() {
            // Leaving the same line twice is one place, at its latest column.
            Some(top) if top.is_near(&point) => *top = point,
            _ => list.push(point),
        }
        if list.len() > Self::KEEP {
            let excess = list.len() - Self::KEEP;
            list.drain(..excess);
        }
    }

    /// Step in one direction from `here` (the place the user is at, when
    /// that is a place in a file): the place to show, if there is one.
    fn step(
        from: &mut Vec<NavPoint>,
        onto: &mut Vec<NavPoint>,
        here: Option<NavPoint>,
    ) -> Option<NavPoint> {
        // Places that are where the user already is lead nowhere.
        while from
            .last()
            .is_some_and(|top| here.as_ref().is_some_and(|here| top.is_near(here)))
        {
            from.pop();
        }
        let target = from.pop()?;
        if let Some(here) = here {
            Self::push(onto, here);
        }
        Some(target)
    }

    /// The place to go back to from `here`.
    pub fn go_back(&mut self, here: Option<NavPoint>) -> Option<NavPoint> {
        Self::step(&mut self.back, &mut self.forward, here)
    }

    /// The place to go forward to from `here`.
    pub fn go_forward(&mut self, here: Option<NavPoint>) -> Option<NavPoint> {
        Self::step(&mut self.forward, &mut self.back, here)
    }

    pub fn can_go_back(&self) -> bool {
        !self.back.is_empty()
    }

    pub fn can_go_forward(&self) -> bool {
        !self.forward.is_empty()
    }

    /// A file or a folder was renamed or moved: the places in it follow.
    pub fn renamed(&mut self, from: &str, to: &str) {
        let from = from.trim_end_matches(['/', '\\']);
        for point in self.back.iter_mut().chain(&mut self.forward) {
            if crate::util::is_within(from, &point.path) {
                point.path = format!("{to}{}", &point.path[from.len()..]);
            }
        }
    }

    pub fn clear(&mut self) {
        self.back.clear();
        self.forward.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(path: &str, line: u32) -> NavPoint {
        NavPoint::new(path, Pos::new(line, 0))
    }

    #[test]
    fn going_back_and_forward_retraces_the_jumps() {
        let mut history = NavHistory::default();
        assert!(history.go_back(Some(at("a.rs", 1))).is_none());
        // a.rs:1 → b.rs:20 → c.rs:300
        history.leave(at("a.rs", 1));
        history.leave(at("b.rs", 20));
        assert!(history.can_go_back() && !history.can_go_forward());

        assert_eq!(history.go_back(Some(at("c.rs", 300))), Some(at("b.rs", 20)));
        assert_eq!(history.go_back(Some(at("b.rs", 20))), Some(at("a.rs", 1)));
        assert!(history.go_back(Some(at("a.rs", 1))).is_none());

        assert_eq!(
            history.go_forward(Some(at("a.rs", 1))),
            Some(at("b.rs", 20))
        );
        assert_eq!(
            history.go_forward(Some(at("b.rs", 20))),
            Some(at("c.rs", 300))
        );
        assert!(history.go_forward(Some(at("c.rs", 300))).is_none());
        // And back again, all the way.
        assert_eq!(history.go_back(Some(at("c.rs", 300))), Some(at("b.rs", 20)));
    }

    #[test]
    fn a_new_jump_forgets_the_way_forward() {
        let mut history = NavHistory::default();
        history.leave(at("a.rs", 1));
        assert_eq!(history.go_back(Some(at("b.rs", 5))), Some(at("a.rs", 1)));
        assert!(history.can_go_forward());
        history.leave(at("a.rs", 1));
        assert!(!history.can_go_forward());
    }

    #[test]
    fn the_place_one_is_at_is_not_a_place_to_go_back_to() {
        let mut history = NavHistory::default();
        history.leave(at("a.rs", 1));
        // Leaving the same line again (another column) is still one place.
        history.leave(NavPoint::new("a.rs", Pos::new(1, 7)));
        history.leave(at("b.rs", 9));
        // Back from b.rs:9 itself: the entry for it is skipped.
        assert_eq!(
            history.go_back(Some(at("b.rs", 9))),
            Some(NavPoint::new("a.rs", Pos::new(1, 7)))
        );
        assert!(!history.can_go_back());
    }

    #[test]
    fn going_back_from_a_view_without_a_cursor_keeps_no_way_forward() {
        let mut history = NavHistory::default();
        history.leave(at("a.rs", 1));
        assert_eq!(history.go_back(None), Some(at("a.rs", 1)));
        assert!(!history.can_go_forward());
    }

    #[test]
    fn the_history_is_bounded_and_follows_renames() {
        let mut history = NavHistory::default();
        for line in 0..500 {
            history.leave(at("a.rs", line));
        }
        assert_eq!(history.back.len(), NavHistory::KEEP);
        history.renamed("a.rs", "b.rs");
        assert_eq!(history.go_back(None), Some(at("b.rs", 499)));
        history.clear();
        assert!(!history.can_go_back());
        // A renamed folder takes the places in its files along.
        history.leave(at("/w/src/a.rs", 3));
        history.leave(at("/w/srcs/a.rs", 4));
        history.renamed("/w/src", "/w/lib");
        assert_eq!(history.go_back(None), Some(at("/w/srcs/a.rs", 4)));
        assert_eq!(history.go_back(None), Some(at("/w/lib/a.rs", 3)));
    }
}
