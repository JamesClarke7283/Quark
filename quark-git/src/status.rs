// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! Repository status: what is staged, what is modified, what is untracked.
//!
//! Everything is computed in-process. Like `git status` with
//! `GIT_OPTIONAL_LOCKS=0`, nothing is written back: the index is never
//! refreshed and no lock is taken, so a status poll cannot get in the way of
//! a Git command the user is running in a terminal.

use std::{collections::BTreeMap, ops::ControlFlow, path::Path};

use gix::{
    bstr::BStr,
    diff::index::{Change as StagedChange, ChangeRef as StagedChangeRef},
    index::entry::Mode,
    status::{
        Item, Submodule, index_worktree,
        plumbing::index_as_worktree::{Change, EntryStatus},
        tree_index::TrackRenames,
    },
};
use quark_protocol::{
    Result,
    git::{GitChange, GitFileStatus, GitStatus},
};

use crate::{
    refs,
    repo::{Context, Repo, bstr_string, discover, path_string},
};

/// Status of the repository containing `path` (a file or a directory).
///
/// The result always describes the whole repository, whichever of its
/// sub-directories `path` points into. `is_repo` is `false` when `path` is
/// not inside a work tree. Files are sorted by `rel_path`; ignored files are
/// not listed; a directory without any tracked file is reported as a single
/// untracked entry whose `rel_path` ends in `/`.
pub fn status(path: &Path) -> Result<GitStatus> {
    let Some(repo) = discover(path)? else {
        return Ok(GitStatus::default());
    };
    let head = refs::head(&repo.git)?;
    let upstream = head
        .branch
        .as_ref()
        .and_then(|branch| refs::upstream(&repo.git, branch.as_ref()));
    let (ahead, behind) = match (head.id, upstream.as_ref().and_then(|up| up.id)) {
        (Some(local), Some(remote)) => refs::ahead_behind(&repo.git, local, remote)?,
        _ => (0, 0),
    };
    Ok(GitStatus {
        is_repo: true,
        root: path_string(&repo.root),
        branch: head.branch_name(),
        head: head.id.map(|id| refs::short_id(&repo.git, id)),
        upstream: upstream.map(|up| up.name),
        ahead,
        behind,
        files: files(&repo)?,
        operation: operation(&repo.git).map(str::to_owned),
    })
}

/// The operation that is in progress in `repo`, if any, from the state files
/// Git keeps while it waits for the user to continue or abort.
pub(crate) fn operation(repo: &gix::Repository) -> Option<&'static str> {
    use gix::state::InProgress;
    Some(match repo.state()? {
        InProgress::Merge => "merge",
        InProgress::Rebase | InProgress::RebaseInteractive | InProgress::ApplyMailboxRebase => {
            "rebase"
        }
        InProgress::CherryPick | InProgress::CherryPickSequence => "cherry-pick",
        InProgress::Revert | InProgress::RevertSequence => "revert",
        InProgress::Bisect => "bisect",
        InProgress::ApplyMailbox => "am",
    })
}

/// Every changed path of the repository, sorted by `rel_path`.
pub(crate) fn files(repo: &Repo) -> Result<Vec<GitFileStatus>> {
    let context = "Could not read the status of the repository";
    // Refuse an index this cannot be computed from before starting.
    repo.index()?;
    let platform = repo
        .git
        .status(gix::progress::Discard)
        .context(context)?
        // A submodule is one entry; stop looking into it at the first sign
        // of a change instead of listing everything that changed inside.
        .index_worktree_submodules(Submodule::AsConfigured { check_dirty: true })
        // Git does not pair deleted with untracked files either: a rename
        // only becomes one when it is staged.
        .index_worktree_rewrites(None)
        .tree_index_track_renames(TrackRenames::AsConfigured);

    let mut entries: BTreeMap<String, GitFileStatus> = BTreeMap::new();
    let mut conflicted: Vec<String> = Vec::new();

    for item in platform.into_iter(Vec::new()).context(context)? {
        match item.context(context)? {
            Item::TreeIndex(change) => {
                let (kind, old_rel_path) = staged_change(&change);
                let file = slot(&mut entries, repo, bstr_string(change.location()));
                file.staged = Some(kind);
                file.old_rel_path = old_rel_path;
            }
            Item::IndexWorktree(index_worktree::Item::Modification {
                rela_path, status, ..
            }) => {
                let rel_path = bstr_string(rela_path.as_ref());
                let kind = match status {
                    EntryStatus::Conflict { .. } => {
                        conflicted.push(rel_path.clone());
                        GitChange::Conflicted
                    }
                    EntryStatus::Change(Change::Removed) => GitChange::Deleted,
                    EntryStatus::Change(Change::Type { .. }) => GitChange::TypeChanged,
                    EntryStatus::Change(
                        Change::Modification { .. } | Change::SubmoduleModification(_),
                    ) => GitChange::Modified,
                    // `git add --intent-to-add`: tracked, but nothing of it
                    // is staged yet. Git shows it as a new file that is not
                    // staged.
                    EntryStatus::IntentToAdd => GitChange::Added,
                    // Only the cached file times are stale: not a change.
                    EntryStatus::NeedsUpdate(_) => continue,
                };
                slot(&mut entries, repo, rel_path).unstaged = Some(kind);
            }
            Item::IndexWorktree(index_worktree::Item::DirectoryContents {
                entry: found, ..
            }) => {
                if found.status != gix::dir::entry::Status::Untracked {
                    continue;
                }
                let mut rel_path = bstr_string(found.rela_path.as_ref());
                let is_directory = matches!(
                    found.disk_kind,
                    Some(gix::dir::entry::Kind::Directory | gix::dir::entry::Kind::Repository)
                );
                if is_directory && !rel_path.ends_with('/') {
                    rel_path.push('/');
                }
                slot(&mut entries, repo, rel_path).unstaged = Some(GitChange::Untracked);
            }
            // Only produced when work-tree renames are tracked, which they
            // are not. Should that ever change, show the new path as
            // untracked, which is what it is to Git.
            Item::IndexWorktree(index_worktree::Item::Rewrite { dirwalk_entry, .. }) => {
                let rel_path = bstr_string(dirwalk_entry.rela_path.as_ref());
                slot(&mut entries, repo, rel_path).unstaged = Some(GitChange::Untracked);
            }
        }
    }

    // An unmerged path has no single staged version: whatever comparing its
    // stages against HEAD produced is noise next to "this needs resolving".
    for rel_path in conflicted {
        if let Some(file) = entries.get_mut(&rel_path) {
            file.staged = None;
            file.old_rel_path = None;
            file.unstaged = Some(GitChange::Conflicted);
        }
    }
    Ok(entries.into_values().collect())
}

/// The status entry for `rel_path`, created empty on first use.
fn slot<'a>(
    entries: &'a mut BTreeMap<String, GitFileStatus>,
    repo: &Repo,
    rel_path: String,
) -> &'a mut GitFileStatus {
    entries
        .entry(rel_path)
        .or_insert_with_key(|rel_path| GitFileStatus {
            path: repo.abs_string(rel_path.trim_end_matches('/')),
            rel_path: rel_path.clone(),
            old_rel_path: None,
            staged: None,
            unstaged: None,
        })
}

/// The kind of a HEAD → index change, and the previous path for renames and
/// copies.
fn staged_change(change: &StagedChange) -> (GitChange, Option<String>) {
    match change {
        StagedChange::Addition { .. } => (GitChange::Added, None),
        StagedChange::Deletion { .. } => (GitChange::Deleted, None),
        StagedChange::Modification {
            previous_entry_mode,
            entry_mode,
            ..
        } => {
            let kind = if same_kind(*previous_entry_mode, *entry_mode) {
                GitChange::Modified
            } else {
                GitChange::TypeChanged
            };
            (kind, None)
        }
        StagedChange::Rewrite {
            source_location,
            copy,
            ..
        } => {
            let kind = if *copy {
                GitChange::Copied
            } else {
                GitChange::Renamed
            };
            let source: &BStr = source_location.as_ref();
            (kind, Some(bstr_string(source)))
        }
    }
}

/// Whether two index modes describe the same kind of thing. A file that
/// became executable is still a file; a file that became a symbolic link or
/// a submodule is a type change.
fn same_kind(a: Mode, b: Mode) -> bool {
    let kind = |mode: Mode| {
        if mode.contains(Mode::COMMIT) {
            3
        } else if mode.contains(Mode::SYMLINK) {
            2
        } else if mode.contains(Mode::DIR) && !mode.contains(Mode::FILE) {
            1
        } else {
            0
        }
    };
    kind(a) == kind(b)
}

/// A path that is staged as a rename or a copy: where it came from.
pub(crate) struct StagedRename {
    /// The path in `HEAD`.
    pub from: String,
    /// The path in the index.
    pub to: String,
    /// The blob the path had in `HEAD`.
    pub from_id: gix::ObjectId,
    /// False for a copy, whose source is still there.
    pub is_rename: bool,
}

/// The renames and copies staged in the index (HEAD → index).
///
/// Used where a path only makes sense together with the one it was renamed
/// from: unstaging it, or diffing it against what it used to be.
pub(crate) fn staged_renames(repo: &Repo) -> Result<Vec<StagedRename>> {
    let mut renames = Vec::new();
    for_each_staged_change(repo, TrackRenames::AsConfigured, |change| {
        if let StagedChangeRef::Rewrite {
            source_location,
            source_id,
            location,
            copy,
            ..
        } = &change
        {
            let source: &BStr = source_location.as_ref();
            let destination: &BStr = location.as_ref();
            renames.push(StagedRename {
                from: bstr_string(source),
                to: bstr_string(destination),
                from_id: source_id.as_ref().to_owned(),
                is_rename: !*copy,
            });
        }
        ControlFlow::Continue(())
    })?;
    Ok(renames)
}

/// True when the index differs from `HEAD`: there is something to commit.
pub(crate) fn has_staged_changes(repo: &Repo) -> Result<bool> {
    let mut staged = false;
    for_each_staged_change(repo, TrackRenames::Disabled, |_| {
        staged = true;
        ControlFlow::Break(())
    })?;
    Ok(staged)
}

/// Visit the HEAD → index changes of the whole repository until `visit`
/// breaks.
fn for_each_staged_change(
    repo: &Repo,
    renames: TrackRenames,
    mut visit: impl FnMut(StagedChangeRef<'_, '_>) -> ControlFlow<()>,
) -> Result<()> {
    let context = "Could not compare the index with HEAD";
    let tree = repo.git.head_tree_id_or_empty().context(context)?;
    let index = repo.index()?;
    // Left to itself, gitoxide narrows this comparison to the current
    // directory of the process when that lies inside the work tree, as the
    // `git` command line would. Quark's answers must not depend on where it
    // was started, so match everything explicitly.
    let mut everything = repo
        .git
        .pathspec(
            false,
            None::<&str>,
            false,
            &gix::index::State::new(repo.git.object_hash()),
            gix::worktree::stack::state::attributes::Source::IdMapping,
        )
        .context(context)?;
    repo.git
        .tree_index_status(
            &tree,
            &index,
            Some(&mut everything),
            renames,
            |change, _, _| Ok(visit(change)),
        )
        .context(context)?;
    Ok(())
}
