// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! The commit log and what each commit changed.

use std::{collections::HashMap, path::Path};

use gix::{
    ObjectId, bstr::ByteSlice, revision::walk::Sorting, traverse::commit::simple::CommitTimeOrder,
};
use quark_protocol::{
    Error, Result,
    git::{GitChange, GitCommit, GitFileStatus},
};

use crate::{
    refs,
    repo::{Context, Repo, bstr_string, open},
};

/// A change between the trees of two commits.
pub(crate) use gix::object::tree::diff::ChangeDetached as Change;

/// Memory for recently used objects while walking history: the same commits
/// and directory listings are needed again and again.
const OBJECT_CACHE_BYTES: usize = 16 * 1024 * 1024;

/// History of the checked-out branch, newest first.
///
/// `skip` and `limit` page through it. `path` (absolute, or relative to the
/// repository root; a file or a directory) restricts it to commits that
/// changed that path. Every commit lists the branches and tags pointing at
/// it in `refs`. A repository without commits has an empty history.
pub fn log(repo: &Path, skip: usize, limit: usize, path: Option<&Path>) -> Result<Vec<GitCommit>> {
    let mut repo = open(repo)?;
    let filter = match path {
        Some(path) => Some(repo.rel_path(path)?).filter(|rel_path| !rel_path.is_empty()),
        None => None,
    };
    let head = refs::head(&repo.git)?;
    let Some(tip) = head.id else {
        return Ok(Vec::new());
    };
    if limit == 0 {
        return Ok(Vec::new());
    }
    repo.git.object_cache_size_if_unset(OBJECT_CACHE_BYTES);
    let repo = &repo.git;
    let names = refs::names_by_commit(repo, &head)?;

    let context = "Could not read the history";
    let walk = repo
        .rev_walk([tip])
        .sorting(Sorting::ByCommitTime(CommitTimeOrder::NewestFirst))
        .all()
        .context(context)?;

    let mut touched = PathHistory::new(repo, filter);
    let mut commits = Vec::new();
    let mut to_skip = skip;
    for info in walk {
        let info = info.context(context)?;
        if !touched.changed_in(info.id, &info.parent_ids)? {
            continue;
        }
        if to_skip > 0 {
            to_skip -= 1;
            continue;
        }
        commits.push(commit_info(repo, info.id, &names)?);
        if commits.len() >= limit {
            break;
        }
    }
    Ok(commits)
}

/// The files a commit changed compared with its first parent, sorted by
/// path. `staged` carries the kind of change, `unstaged` is always `None`,
/// and `old_rel_path` is set for renames and copies. `commit` is anything
/// Git can resolve to a commit.
pub fn commit_files(repo: &Path, commit: &str) -> Result<Vec<GitFileStatus>> {
    let repo = open(repo)?;
    let commit = resolve_commit(&repo.git, commit)?;
    let mut files: Vec<GitFileStatus> = changes(&repo.git, &commit)?
        .into_iter()
        .filter_map(|change| file_status(&repo, change))
        .collect();
    files.sort_by(|a, b| a.rel_path.cmp(&b.rel_path));
    Ok(files)
}

/// One tree change as a status entry. Directories are skipped: the files in
/// them are reported on their own.
fn file_status(repo: &Repo, change: Change) -> Option<GitFileStatus> {
    let (location, kind, old_rel_path) = match change {
        Change::Addition {
            location,
            entry_mode,
            ..
        } => {
            if entry_mode.is_tree() {
                return None;
            }
            (location, GitChange::Added, None)
        }
        Change::Deletion {
            location,
            entry_mode,
            ..
        } => {
            if entry_mode.is_tree() {
                return None;
            }
            (location, GitChange::Deleted, None)
        }
        Change::Modification {
            location,
            previous_entry_mode,
            entry_mode,
            ..
        } => {
            if entry_mode.is_tree() && previous_entry_mode.is_tree() {
                return None;
            }
            // Executable or not, a file is a file; a file that became a
            // link, a submodule or a directory changed its type.
            let class = |mode: gix::object::tree::EntryMode| {
                (mode.is_tree(), mode.is_commit(), mode.is_link())
            };
            let kind = if class(previous_entry_mode) == class(entry_mode) {
                GitChange::Modified
            } else {
                GitChange::TypeChanged
            };
            (location, kind, None)
        }
        Change::Rewrite {
            source_location,
            location,
            entry_mode,
            copy,
            ..
        } => {
            if entry_mode.is_tree() {
                return None;
            }
            let kind = if copy {
                GitChange::Copied
            } else {
                GitChange::Renamed
            };
            (location, kind, Some(bstr_string(source_location.as_bstr())))
        }
    };
    let rel_path = bstr_string(location.as_bstr());
    Some(GitFileStatus {
        path: repo.abs_string(&rel_path),
        rel_path,
        old_rel_path,
        staged: Some(kind),
        unstaged: None,
    })
}

/// Resolve a revision (`HEAD`, a branch, a tag, a full or abbreviated id) to
/// the commit it names.
pub(crate) fn resolve_commit<'repo>(
    repo: &'repo gix::Repository,
    revision: &str,
) -> Result<gix::Commit<'repo>> {
    let unknown = || Error::not_found(format!("There is no commit named \"{revision}\"."));
    if revision.trim().is_empty() {
        return Err(Error::invalid("No commit was given."));
    }
    let id = repo
        .rev_parse_single(revision.trim())
        .map_err(|_| unknown())?;
    id.object()
        .map_err(|_| unknown())?
        .peel_to_commit()
        .map_err(|_| unknown())
}

/// The tree of the first parent of `commit`. `None` for a root commit, and
/// for the oldest commit of a shallow clone, whose parent was not fetched.
pub(crate) fn first_parent_tree<'repo>(
    repo: &'repo gix::Repository,
    commit: &gix::Commit<'repo>,
) -> Result<Option<gix::Tree<'repo>>> {
    let Some(parent) = commit.parent_ids().next() else {
        return Ok(None);
    };
    let context = "Could not read the parent commit";
    let Some(parent) = repo.try_find_object(parent).context(context)? else {
        return Ok(None);
    };
    let tree = parent
        .peel_to_commit()
        .context(context)?
        .tree()
        .context(context)?;
    Ok(Some(tree))
}

/// What `commit` changed compared with its first parent, with renames
/// detected the way the user configured Git to (`diff.renames`).
pub(crate) fn changes(repo: &gix::Repository, commit: &gix::Commit<'_>) -> Result<Vec<Change>> {
    let context = "Could not compare the commit with its parent";
    let tree = commit.tree().context(context)?;
    let parent_tree = first_parent_tree(repo, commit)?;
    repo.diff_tree_to_tree(parent_tree.as_ref(), Some(&tree), None)
        .context(context)
}

/// Read commit `id` into the protocol's form.
pub(crate) fn commit_info(
    repo: &gix::Repository,
    id: ObjectId,
    names: &HashMap<ObjectId, Vec<String>>,
) -> Result<GitCommit> {
    let context = "Could not read a commit";
    let commit = repo.find_commit(id).context(context)?;
    let message = commit.message().context(context)?;
    let author = commit.author().context(context)?.trim();
    Ok(GitCommit {
        id: id.to_string(),
        short_id: refs::short_id(repo, id),
        summary: bstr_string(message.summary().as_ref()),
        body: message
            .body
            .map(|body| bstr_string(body).trim_end().replace("\r\n", "\n"))
            .unwrap_or_default(),
        author: bstr_string(author.name),
        email: bstr_string(author.email),
        time_ms: time_ms(author.seconds()),
        parents: commit.parent_ids().map(|id| id.to_string()).collect(),
        refs: names.get(&id).cloned().unwrap_or_default(),
    })
}

/// Seconds since the Unix epoch as the protocol's milliseconds. Dates before
/// 1970 (they exist in imported histories) are clamped to the epoch.
pub(crate) fn time_ms(seconds: i64) -> u64 {
    u64::try_from(seconds).unwrap_or(0).saturating_mul(1000)
}

/// Decides, commit by commit, whether a path was changed.
struct PathHistory<'repo> {
    repo: &'repo gix::Repository,
    /// The path to follow, split into its components. `None` follows
    /// everything.
    path: Option<Vec<String>>,
    /// What the path was in the commits looked at so far. Every commit is
    /// asked about twice: as itself and as the parent of its child.
    seen: HashMap<ObjectId, Option<ObjectId>>,
}

impl<'repo> PathHistory<'repo> {
    fn new(repo: &'repo gix::Repository, rel_path: Option<String>) -> Self {
        Self {
            repo,
            path: rel_path.map(|path| path.split('/').map(str::to_owned).collect()),
            seen: HashMap::new(),
        }
    }

    /// True when the commit changed the path compared with every one of its
    /// parents — or introduced it, for a commit without parents. A merge
    /// that merely took one side's version did not change anything itself.
    fn changed_in(&mut self, commit: ObjectId, parents: &[ObjectId]) -> Result<bool> {
        if self.path.is_none() {
            return Ok(true);
        }
        let here = self.entry_in(commit)?;
        let mut compared = false;
        for parent in parents {
            // A parent that was not fetched (shallow clone) cannot be
            // compared with; without any, the commit counts as a root.
            let Some(there) = self.try_entry_in(*parent)? else {
                continue;
            };
            compared = true;
            if there == here {
                return Ok(false);
            }
        }
        Ok(compared || here.is_some())
    }

    /// The object the path points to in `commit`.
    fn entry_in(&mut self, commit: ObjectId) -> Result<Option<ObjectId>> {
        Ok(self.try_entry_in(commit)?.flatten())
    }

    /// Like [`Self::entry_in`]; the outer `None` means the commit itself is
    /// not available.
    fn try_entry_in(&mut self, commit: ObjectId) -> Result<Option<Option<ObjectId>>> {
        if let Some(known) = self.seen.get(&commit) {
            return Ok(Some(*known));
        }
        let Some(path) = &self.path else {
            return Ok(Some(None));
        };
        let context = "Could not read the history of the file";
        let Some(object) = self.repo.try_find_object(commit).context(context)? else {
            return Ok(None);
        };
        let tree = object
            .peel_to_commit()
            .context(context)?
            .tree()
            .context(context)?;
        let entry = tree
            .lookup_entry(path.iter().map(String::as_str))
            .context(context)?
            .map(|entry| entry.object_id());
        self.seen.insert(commit, entry);
        Ok(Some(entry))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn commit_times_become_milliseconds() {
        assert_eq!(time_ms(1_700_000_000), 1_700_000_000_000);
        assert_eq!(time_ms(0), 0);
        assert_eq!(time_ms(-5), 0);
        assert_eq!(time_ms(i64::MAX), u64::MAX);
    }
}
