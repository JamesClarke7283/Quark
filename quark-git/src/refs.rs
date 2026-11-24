// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! `HEAD`, branches, upstreams and the names that point at commits.

use std::collections::HashMap;

use gix::{
    ObjectId,
    bstr::ByteSlice,
    refs::{FullName, FullNameRef},
    remote::Direction,
};
use quark_protocol::Result;

use crate::repo::{Context, bstr_string};

/// Where `HEAD` is.
pub(crate) struct Head {
    /// The full name of the checked-out branch (`refs/heads/main`), also when
    /// it has no commit yet. `None` when `HEAD` is detached.
    pub branch: Option<FullName>,
    /// The commit `HEAD` resolves to, if there is one.
    pub id: Option<ObjectId>,
}

impl Head {
    /// The short name of the checked-out branch (`main`).
    pub fn branch_name(&self) -> Option<String> {
        self.branch
            .as_ref()
            .map(|name| bstr_string(name.as_ref().shorten()))
    }
}

/// Read `HEAD`.
pub(crate) fn head(repo: &gix::Repository) -> Result<Head> {
    let mut head = repo.head().context("Could not read HEAD")?;
    let branch = head.referent_name().map(FullNameRef::to_owned);
    let id = head
        .try_peel_to_id()
        .context("Could not resolve HEAD to a commit")?
        .map(gix::Id::detach);
    Ok(Head { branch, id })
}

/// The abbreviated form of `id`: as short as the repository's
/// `core.abbrev` setting allows while staying unambiguous.
pub(crate) fn short_id(repo: &gix::Repository, id: ObjectId) -> String {
    use gix::prelude::ObjectIdExt;
    id.attach(repo).shorten_or_id().to_string()
}

/// The upstream of a local branch.
pub(crate) struct Upstream {
    /// Its short name, as `git status` prints it (`origin/main`).
    pub name: String,
    /// The commit the tracking reference points at. `None` when it does not
    /// exist (yet, or any more).
    pub id: Option<ObjectId>,
}

/// The upstream configured for the local branch `branch`
/// (`branch.<name>.remote` and `branch.<name>.merge`), if any.
pub(crate) fn upstream(repo: &gix::Repository, branch: &FullNameRef) -> Option<Upstream> {
    let remote = repo.branch_remote_name(branch.shorten(), Direction::Fetch)?;
    let tracking = if remote.as_bstr() == "." {
        // The upstream is another local branch.
        repo.branch_remote_ref_name(branch, Direction::Fetch)?
            .ok()?
    } else {
        repo.branch_remote_tracking_ref_name(branch, Direction::Fetch)?
            .ok()?
    };
    let id = repo
        .try_find_reference(tracking.as_ref())
        .ok()
        .flatten()
        .and_then(|mut reference| reference.peel_to_id().ok())
        .map(gix::Id::detach);
    Some(Upstream {
        name: bstr_string(tracking.as_ref().shorten()),
        id,
    })
}

/// How many commits `local` has that `upstream` lacks (ahead) and the other
/// way round (behind).
///
/// Both histories are walked from their tips, newest commit first, only until
/// everything still queued is known to be shared, so the cost depends on how
/// far the two have diverged and not on the size of the history.
pub(crate) fn ahead_behind(
    repo: &gix::Repository,
    local: ObjectId,
    upstream: ObjectId,
) -> Result<(u32, u32)> {
    const LOCAL: u8 = 1;
    const UPSTREAM: u8 = 2;
    const BOTH: u8 = LOCAL | UPSTREAM;

    if local == upstream {
        return Ok((0, 0));
    }
    let context = "Could not compare the branch with its upstream";
    let cache = repo.commit_graph_if_enabled().ok().flatten();
    let mut graph = repo.revision_graph::<gix::revwalk::graph::Commit<u8>>(cache.as_ref());
    // Generation numbers (from a commit-graph file) order commits exactly;
    // commit times are the fallback and almost always agree with them.
    type Key = (u32, i64);
    let key = |commit: &gix::revwalk::graph::Commit<u8>| -> Key {
        (commit.generation.unwrap_or(u32::MAX), commit.commit_time)
    };
    let mut queue = gix::revwalk::PriorityQueue::<Key, ObjectId>::new();
    for (tip, flag) in [(local, LOCAL), (upstream, UPSTREAM)] {
        graph
            .get_or_insert_full_commit(tip, |commit| {
                commit.data |= flag;
                queue.insert(key(commit), tip);
            })
            .context(context)?;
    }

    // Stop as soon as every queued commit is reachable from both sides:
    // everything behind those is shared history.
    while queue
        .iter_unordered()
        .any(|id| graph.get(id).is_some_and(|commit| commit.data != BOTH))
    {
        let Some((_, id)) = queue.pop() else { break };
        let Some(commit) = graph.get(&id) else {
            continue;
        };
        let flags = commit.data;
        for parent in commit.parents.clone() {
            // A parent that is missing (a shallow clone ends there) is skipped.
            graph
                .get_or_insert_full_commit(parent, |commit| {
                    if commit.data & flags != flags {
                        commit.data |= flags;
                        queue.insert(key(commit), parent);
                    }
                })
                .context(context)?;
        }
    }

    let (mut ahead, mut behind) = (0u32, 0u32);
    for commit in graph.detach().into_values() {
        match commit.data {
            LOCAL => ahead = ahead.saturating_add(1),
            UPSTREAM => behind = behind.saturating_add(1),
            _ => {}
        }
    }
    Ok((ahead, behind))
}

/// The kinds of reference the interface shows.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum RefKind {
    /// `refs/heads/…`
    LocalBranch,
    /// `refs/remotes/…`
    RemoteBranch,
    /// `refs/tags/…`
    Tag,
}

/// A branch or tag and the commit it leads to.
pub(crate) struct NamedRef {
    /// What kind of reference it is.
    pub kind: RefKind,
    /// The full name (`refs/heads/main`).
    pub name: FullName,
    /// The object it points at; for an annotated tag, the object the tag is
    /// attached to.
    pub id: ObjectId,
}

impl NamedRef {
    /// The name as it is shown (`main`, `origin/main`, `v1.0`).
    pub fn short_name(&self) -> String {
        bstr_string(self.name.as_ref().shorten())
    }
}

/// Every branch and tag of the repository, in no particular order.
///
/// Symbolic references — `origin/HEAD`, the pointer to a remote's default
/// branch — are aliases of branches that are listed anyway and are left out.
/// So is a reference that cannot be read: one broken file must not hide all
/// the others.
pub(crate) fn branches_and_tags(repo: &gix::Repository) -> Result<Vec<NamedRef>> {
    let context = "Could not list the references";
    let platform = repo.references().context(context)?;
    let mut tags = Vec::new();
    let mut found = Vec::new();
    for reference in platform.all().context(context)? {
        let Ok(reference) = reference else { continue };
        let Some(id) = reference.try_id() else {
            continue;
        };
        let name = reference.name();
        let kind = match name.category() {
            Some(gix::refs::Category::LocalBranch) => RefKind::LocalBranch,
            Some(gix::refs::Category::RemoteBranch) if !is_remote_head(name) => {
                RefKind::RemoteBranch
            }
            Some(gix::refs::Category::Tag) => {
                // Resolved below, once the listing no longer holds on to
                // the reference store.
                tags.push(reference);
                continue;
            }
            _ => continue,
        };
        found.push(NamedRef {
            kind,
            name: name.to_owned(),
            id: id.detach(),
        });
    }
    for mut tag in tags {
        // An annotated tag is an object of its own; what it decorates is
        // the object it is attached to.
        let Ok(id) = tag.peel_to_id() else { continue };
        found.push(NamedRef {
            kind: RefKind::Tag,
            name: tag.name().to_owned(),
            id: id.detach(),
        });
    }
    Ok(found)
}

/// The names of the branches and tags pointing at each commit, for
/// decorating history: local branches first (the current one leading), then
/// remote-tracking branches, then tags, each group sorted by name. A detached
/// `HEAD` is listed as `HEAD` before all of them.
pub(crate) fn names_by_commit(
    repo: &gix::Repository,
    head: &Head,
) -> Result<HashMap<ObjectId, Vec<String>>> {
    // (group, name) sorts into the documented order.
    let mut entries: Vec<(ObjectId, u8, String)> = Vec::new();
    if let (None, Some(id)) = (&head.branch, head.id) {
        entries.push((id, 0, String::from("HEAD")));
    }
    for reference in branches_and_tags(repo)? {
        let group = match reference.kind {
            RefKind::LocalBranch if head.branch.as_ref() == Some(&reference.name) => 1,
            RefKind::LocalBranch => 2,
            RefKind::RemoteBranch => 3,
            RefKind::Tag => 4,
        };
        entries.push((reference.id, group, reference.short_name()));
    }
    entries.sort_by(|a, b| (a.1, &a.2).cmp(&(b.1, &b.2)));
    let mut names: HashMap<ObjectId, Vec<String>> = HashMap::new();
    for (id, _, name) in entries {
        names.entry(id).or_default().push(name);
    }
    Ok(names)
}

/// True for `refs/remotes/<remote>/HEAD`, the pointer to a remote's default
/// branch: it is not a branch anyone can check out or push to.
fn is_remote_head(name: &FullNameRef) -> bool {
    name.as_bstr().ends_with_str("/HEAD")
}
