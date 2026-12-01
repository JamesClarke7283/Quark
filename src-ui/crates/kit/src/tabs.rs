// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! The open tabs and the two editor groups that show them.
//!
//! The editor area holds one group of tabs, or two side by side. Every tab
//! belongs to one group, each group shows one of its tabs, and one group
//! has the user's attention. A group exists for as long as it has tabs: the
//! second one appears when a tab is moved or opened beside the others, and
//! goes again with its last tab.
//!
//! What is open is unique: a file shows in one group at a time. Opening it
//! where it already is somewhere brings that tab forward instead.

use crate::{
    nav::NavPoint,
    state::{Tab, TabId, TabKind},
};

/// The open tabs, which of them each group shows, and where the user is.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TabSet {
    /// Every tab. The order within a group is the order here.
    pub tabs: Vec<Tab>,
    /// The tab each group shows; `None` for a group that does not exist.
    shown: [Option<TabId>; 2],
    /// The group the user works in.
    focus: u8,
}

impl TabSet {
    /// The set as the interface keeps it: the tabs, the tab the user works
    /// in and the tab the other group shows. Whatever does not fit together
    /// is put right.
    pub fn from_parts(tabs: Vec<Tab>, active: Option<TabId>, side: Option<TabId>) -> Self {
        let mut set = TabSet {
            tabs,
            shown: [None, None],
            focus: 0,
        };
        for tab in &mut set.tabs {
            tab.group = tab.group.min(1);
        }
        set.focus = active.and_then(|id| set.group_of(id)).unwrap_or(0);
        set.shown[usize::from(set.focus)] = active;
        set.shown[usize::from(1 - set.focus)] = side;
        set.settle();
        set
    }

    /// The tab the user works in.
    pub fn active(&self) -> Option<TabId> {
        self.shown[usize::from(self.focus)]
    }

    /// The tab the other group shows, when there are two groups.
    pub fn side(&self) -> Option<TabId> {
        self.shown[usize::from(1 - self.focus)]
    }

    /// The group the user works in.
    pub fn focus(&self) -> u8 {
        self.focus
    }

    /// The tab `group` shows.
    pub fn shown(&self, group: u8) -> Option<TabId> {
        self.shown.get(usize::from(group)).copied().flatten()
    }

    /// Whether two groups are showing.
    pub fn is_split(&self) -> bool {
        self.shown[1].is_some()
    }

    /// The group a tab belongs to.
    pub fn group_of(&self, id: TabId) -> Option<u8> {
        self.tabs
            .iter()
            .find(|tab| tab.id == id)
            .map(|tab| tab.group)
    }

    /// The tabs of one group, in order.
    pub fn in_group(&self, group: u8) -> impl Iterator<Item = &Tab> {
        self.tabs.iter().filter(move |tab| tab.group == group)
    }

    /// The tab that shows `kind`, wherever it is.
    pub fn find(&self, kind: &TabKind) -> Option<TabId> {
        self.tabs
            .iter()
            .find(|tab| tab.kind == *kind)
            .map(|tab| tab.id)
    }

    /// Show a tab in its group and work there.
    pub fn focus_tab(&mut self, id: TabId) {
        if let Some(group) = self.group_of(id) {
            self.shown[usize::from(group)] = Some(id);
            self.focus = group;
        }
    }

    /// Work in `group`. False when there is no such group.
    pub fn focus_group(&mut self, group: u8) -> bool {
        if self.shown(group).is_none() {
            return false;
        }
        self.focus = group;
        true
    }

    /// Open (or bring forward) the tab for `kind`, in the group the user
    /// works in. `id` names the tab if one has to be made. A `preview` tab
    /// takes the place of the group's previous preview; opening the same
    /// thing again for good keeps it.
    pub fn open(&mut self, id: TabId, kind: TabKind, preview: bool) -> TabId {
        if let Some(existing) = self.find(&kind) {
            if !preview {
                self.keep(existing);
            }
            self.focus_tab(existing);
            return existing;
        }
        let group = self.focus;
        let tab = Tab {
            id,
            kind,
            preview,
            pinned: false,
            dirty: false,
            group,
        };
        let reusable = self
            .tabs
            .iter()
            .position(|tab| tab.group == group && tab.preview && !tab.dirty && !tab.pinned);
        match reusable {
            Some(index) if preview => self.tabs[index] = tab,
            _ => {
                // New tabs open next to the one the user is in.
                let at = self
                    .active()
                    .and_then(|active| self.tabs.iter().position(|tab| tab.id == active))
                    .map_or(self.tabs.len(), |index| index + 1);
                self.tabs.insert(at, tab);
            }
        }
        self.shown[usize::from(group)] = Some(id);
        self.settle();
        id
    }

    /// Open (or bring over) the tab for `kind` in the group the user is not
    /// working in, making that group if there is only one, and work there.
    pub fn open_beside(&mut self, id: TabId, kind: TabKind) -> TabId {
        // With nothing open there is nothing to be beside.
        if self.tabs.is_empty() {
            return self.open(id, kind, false);
        }
        let target = 1 - self.focus;
        if let Some(existing) = self.find(&kind) {
            self.keep(existing);
            if self.group_of(existing) == Some(target) {
                self.focus_tab(existing);
            } else {
                self.move_to(existing, target, None);
            }
            return existing;
        }
        self.tabs.push(Tab {
            id,
            kind,
            preview: false,
            pinned: false,
            dirty: false,
            group: target,
        });
        self.shown[usize::from(target)] = Some(id);
        self.focus = target;
        self.settle();
        id
    }

    /// Put a tab into `group`, in front of the tab `before` or after the
    /// group's last, and work in it. The group it leaves shows the tab next
    /// to where it was.
    pub fn move_to(&mut self, id: TabId, group: u8, before: Option<TabId>) {
        let Some(from) = self.tabs.iter().position(|tab| tab.id == id) else {
            return;
        };
        let group = group.min(1);
        let source = self.tabs[from].group;
        if before != Some(id) {
            if source != group && self.shown[usize::from(source)] == Some(id) {
                self.shown[usize::from(source)] = self.neighbour(from);
            }
            let mut tab = self.tabs.remove(from);
            tab.group = group;
            // A tab somebody places is a tab somebody wants to keep.
            tab.preview = false;
            let at = before
                .and_then(|before| self.tabs.iter().position(|tab| tab.id == before))
                .unwrap_or_else(|| {
                    self.tabs
                        .iter()
                        .rposition(|tab| tab.group == group)
                        .map_or(self.tabs.len(), |index| index + 1)
                });
            self.tabs.insert(at, tab);
        }
        self.shown[usize::from(group)] = Some(id);
        self.focus = group;
        self.settle();
    }

    /// Close a tab. Its group shows the tab next to it; a group that is
    /// left without tabs goes, and the user works in the one that remains.
    pub fn close(&mut self, id: TabId) {
        let Some(index) = self.tabs.iter().position(|tab| tab.id == id) else {
            return;
        };
        let group = usize::from(self.tabs[index].group);
        if self.shown[group] == Some(id) {
            self.shown[group] = self.neighbour(index);
        }
        self.tabs.remove(index);
        self.settle();
    }

    /// The tab `step` places after the one the user works in, within its
    /// group and around the ends.
    pub fn step(&self, step: isize) -> Option<TabId> {
        let group: Vec<TabId> = self.in_group(self.focus).map(|tab| tab.id).collect();
        if group.is_empty() {
            return None;
        }
        let index = self
            .active()
            .and_then(|active| group.iter().position(|id| *id == active))
            .unwrap_or(0) as isize;
        Some(group[(index + step).rem_euclid(group.len() as isize) as usize])
    }

    /// Whether moving `id` to the other group would change anything: the
    /// only tab there is has nothing to be beside.
    pub fn can_move_across(&self, id: TabId) -> bool {
        self.group_of(id).is_some() && self.tabs.len() > 1
    }

    fn keep(&mut self, id: TabId) {
        if let Some(tab) = self.tabs.iter_mut().find(|tab| tab.id == id) {
            tab.preview = false;
        }
    }

    /// The tab that takes over when the one at `index` leaves its group:
    /// the next one of the group, or the one before.
    fn neighbour(&self, index: usize) -> Option<TabId> {
        let group = self.tabs.get(index)?.group;
        self.tabs[index + 1..]
            .iter()
            .find(|tab| tab.group == group)
            .or_else(|| {
                self.tabs[..index]
                    .iter()
                    .rev()
                    .find(|tab| tab.group == group)
            })
            .map(|tab| tab.id)
    }

    /// Make the groups fit the tabs: a group without tabs does not exist,
    /// a lone group is the first, and every group shows one of its own.
    fn settle(&mut self) {
        let has = |tabs: &[Tab], group: u8| tabs.iter().any(|tab| tab.group == group);
        if !has(&self.tabs, 1) {
            self.shown[1] = None;
            self.focus = 0;
        } else if !has(&self.tabs, 0) {
            for tab in &mut self.tabs {
                tab.group = 0;
            }
            self.shown = [self.shown[1], None];
            self.focus = 0;
        }
        for group in 0..2u8 {
            let fits =
                self.shown[usize::from(group)].is_some_and(|id| self.group_of(id) == Some(group));
            if !fits {
                let first = self.in_group(group).map(|tab| tab.id).next();
                self.shown[usize::from(group)] = first;
            }
        }
    }
}

/// The files of tabs that were closed and where the cursor was in them,
/// newest last, for opening them again.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ClosedTabs {
    places: Vec<NavPoint>,
}

impl ClosedTabs {
    /// How many are remembered.
    const KEEP: usize = 24;

    /// A tab showing a file was closed with the cursor at `place`.
    pub fn closed(&mut self, place: NavPoint) {
        self.places.retain(|known| known.path != place.path);
        self.places.push(place);
        if self.places.len() > Self::KEEP {
            let excess = self.places.len() - Self::KEEP;
            self.places.drain(..excess);
        }
    }

    /// The file closed last that `is_open` does not hold already. It is
    /// forgotten, along with those skipped on the way.
    pub fn reopen(&mut self, is_open: impl Fn(&str) -> bool) -> Option<NavPoint> {
        while let Some(place) = self.places.pop() {
            if !is_open(&place.path) {
                return Some(place);
            }
        }
        None
    }

    /// `from` is called `to` now (a file, or a folder with everything in it).
    pub fn renamed(&mut self, from: &str, to: &str) {
        let from = from.trim_end_matches(['/', '\\']);
        for place in &mut self.places {
            if crate::util::is_within(from, &place.path) {
                place.path = format!("{to}{}", &place.path[from.len()..]);
            }
        }
    }

    /// Forget the files at or below `path`: they are gone.
    pub fn forget(&mut self, path: &str) {
        self.places
            .retain(|known| !crate::util::is_within(path, &known.path));
    }

    pub fn clear(&mut self) {
        self.places.clear();
    }

    pub fn is_empty(&self) -> bool {
        self.places.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(name: &str) -> TabKind {
        TabKind::File {
            path: format!("/w/{name}"),
        }
    }

    /// A set with one tab per name, opened in order; ids count from 1.
    fn set(names: &[&str]) -> TabSet {
        let mut set = TabSet::default();
        for (index, name) in names.iter().enumerate() {
            set.open(index as TabId + 1, file(name), false);
        }
        set
    }

    /// The tabs of each group by id, with the shown one in brackets and a
    /// star on the group the user works in: `*1 [2] | [3]`.
    fn picture(set: &TabSet) -> String {
        let mut groups = Vec::new();
        for group in 0..2u8 {
            if set.shown(group).is_none() {
                continue;
            }
            let tabs: Vec<String> = set
                .in_group(group)
                .map(|tab| {
                    if set.shown(group) == Some(tab.id) {
                        format!("[{}]", tab.id)
                    } else {
                        tab.id.to_string()
                    }
                })
                .collect();
            let star = if set.focus() == group { "*" } else { "" };
            groups.push(format!("{star}{}", tabs.join(" ")));
        }
        groups.join(" | ")
    }

    #[test]
    fn tabs_open_next_to_the_one_in_use_and_only_once() {
        let mut tabs = set(&["a", "b", "c"]);
        assert_eq!(picture(&tabs), "*1 2 [3]");
        tabs.focus_tab(1);
        tabs.open(4, file("d"), false);
        assert_eq!(picture(&tabs), "*1 [4] 2 3");
        // What is open already comes forward instead of opening twice.
        assert_eq!(tabs.open(5, file("b"), false), 2);
        assert_eq!(picture(&tabs), "*1 4 [2] 3");
        assert_eq!(tabs.tabs.len(), 4);
    }

    #[test]
    fn a_preview_gives_way_to_the_next_preview() {
        let mut tabs = set(&["a"]);
        tabs.open(2, file("b"), true);
        tabs.open(3, file("c"), true);
        assert_eq!(picture(&tabs), "*1 [3]");
        assert!(tabs.tabs[1].preview);
        // Opened again for good, it stays.
        tabs.open(4, file("c"), false);
        tabs.open(5, file("d"), true);
        assert_eq!(picture(&tabs), "*1 3 [5]");
        assert!(!tabs.tabs[1].preview);
    }

    #[test]
    fn a_tab_moved_across_makes_the_second_group() {
        let mut tabs = set(&["a", "b", "c"]);
        tabs.move_to(3, 1, None);
        assert_eq!(picture(&tabs), "1 [2] | *[3]");
        assert!(tabs.is_split());
        assert_eq!((tabs.active(), tabs.side()), (Some(3), Some(2)));
        // New tabs open where the user works.
        tabs.open(4, file("d"), false);
        assert_eq!(picture(&tabs), "1 [2] | *3 [4]");
        // A tab that is open on the other side is shown there.
        tabs.open(5, file("a"), false);
        assert_eq!(picture(&tabs), "*[1] 2 | 3 [4]");
        // Moving back in front of a certain tab.
        tabs.move_to(4, 0, Some(1));
        assert_eq!(picture(&tabs), "*[4] 1 2 | [3]");
    }

    #[test]
    fn a_group_goes_with_its_last_tab() {
        let mut tabs = set(&["a", "b", "c"]);
        tabs.move_to(3, 1, None);
        tabs.close(3);
        assert_eq!(picture(&tabs), "*1 [2]");
        assert!(!tabs.is_split());
        // Emptying the first group leaves the second as the only one.
        tabs.move_to(1, 1, None);
        assert_eq!(picture(&tabs), "[2] | *[1]");
        tabs.close(2);
        assert_eq!(picture(&tabs), "*[1]");
        assert_eq!(tabs.tabs[0].group, 0);
        tabs.close(1);
        assert_eq!(picture(&tabs), "");
        assert_eq!(tabs.active(), None);
    }

    #[test]
    fn closing_shows_the_neighbour_in_the_same_group() {
        let mut tabs = set(&["a", "b", "c", "d"]);
        tabs.move_to(2, 1, None);
        tabs.move_to(4, 1, None);
        assert_eq!(picture(&tabs), "1 [3] | *2 [4]");
        // The last of a group falls back on the one before it.
        tabs.close(4);
        assert_eq!(picture(&tabs), "1 [3] | *[2]");
        tabs.focus_tab(1);
        // The one in the middle hands over to the next.
        tabs.close(1);
        assert_eq!(picture(&tabs), "*[3] | [2]");
        // Closing what the other group shows leaves the user where they are.
        tabs.close(2);
        assert_eq!(picture(&tabs), "*[3]");
    }

    #[test]
    fn opening_beside_uses_the_other_group() {
        let mut tabs = TabSet::default();
        // The very first tab has nothing to be beside.
        tabs.open_beside(1, file("a"));
        assert_eq!(picture(&tabs), "*[1]");
        tabs.open_beside(2, file("b"));
        assert_eq!(picture(&tabs), "[1] | *[2]");
        // From the second group, "beside" is the first.
        tabs.open_beside(3, file("c"));
        assert_eq!(picture(&tabs), "*1 [3] | [2]");
        // A file that is open comes over rather than opening twice.
        tabs.open_beside(4, file("a"));
        assert_eq!(picture(&tabs), "[3] | *2 [1]");
        assert_eq!(tabs.tabs.len(), 3);
        // The only tab cannot be beside itself.
        let mut one = set(&["a"]);
        assert!(!one.can_move_across(1));
        one.open_beside(2, file("a"));
        assert_eq!(picture(&one), "*[1]");
    }

    #[test]
    fn stepping_stays_in_the_group() {
        let mut tabs = set(&["a", "b", "c", "d"]);
        tabs.move_to(4, 1, None);
        tabs.focus_tab(1);
        assert_eq!(tabs.step(1), Some(2));
        assert_eq!(tabs.step(-1), Some(3));
        tabs.focus_group(1);
        assert_eq!(tabs.step(1), Some(4));
        assert!(!set(&["a"]).focus_group(1));
    }

    #[test]
    fn parts_that_do_not_fit_are_put_right() {
        let tabs = set(&["a", "b"]).tabs;
        // A tab that is gone cannot be the one in use.
        let repaired = TabSet::from_parts(tabs.clone(), Some(9), Some(7));
        assert_eq!(picture(&repaired), "*[1] 2");
        // Both groups come back as they were.
        let mut split = tabs;
        split[1].group = 1;
        let restored = TabSet::from_parts(split, Some(2), Some(1));
        assert_eq!(picture(&restored), "[1] | *[2]");
        assert_eq!((restored.active(), restored.side()), (Some(2), Some(1)));
    }

    #[test]
    fn closed_files_come_back_newest_first() {
        use quark_protocol::Pos;
        let at = |path: &str, line: u32| NavPoint::new(path, Pos::new(line, 0));
        let mut closed = ClosedTabs::default();
        closed.closed(at("/w/a.rs", 1));
        closed.closed(at("/w/b.rs", 2));
        closed.closed(at("/w/a.rs", 3));
        closed.closed(at("/w/dir/c.rs", 40));
        closed.renamed("/w/dir", "/w/src");
        // Where the cursor was comes back with the file.
        assert_eq!(closed.reopen(|_| false), Some(at("/w/src/c.rs", 40)));
        // One that has been opened by hand since is passed over.
        assert_eq!(
            closed.reopen(|path| path == "/w/a.rs"),
            Some(at("/w/b.rs", 2))
        );
        assert!(closed.is_empty());
        closed.closed(at("/w/gone/x.rs", 0));
        closed.forget("/w/gone");
        assert_eq!(closed.reopen(|_| false), None);
    }
}
