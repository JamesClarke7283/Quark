// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! Per-file diffs between `HEAD`, the index and the work tree, and the
//! committed text that the editor gutter compares a buffer against.

use std::path::Path;

use gix::{ObjectId, index::entry::Stage};
use quark_protocol::{
    Error, ErrorKind, Result,
    git::{DiffTarget, FileDiff, LineChange, LineChangeKind},
};

use crate::{
    history, refs,
    repo::{Context, Repo, absolute, discover, open, path_string, rel_bstring},
    status,
    text::{self, MAX_TEXT_BYTES},
};

/// Lines of unchanged text around every change in a file diff.
const CONTEXT_LINES: usize = 3;

/// Diff of one file.
///
/// * [`DiffTarget::Staged`]: `HEAD` → index, what a commit would record.
/// * [`DiffTarget::Unstaged`]: index → work tree, what is not staged yet.
/// * [`DiffTarget::Head`]: `HEAD` → work tree, everything since the last
///   commit.
///
/// A side on which the file does not exist is empty, so untracked and added
/// files show up as all-new and deleted ones as all-removed. A file that is
/// staged as a rename is compared with the file it was renamed from.
/// `binary` is set — and the texts and hunks left empty — when either side is
/// not UTF-8 text or is larger than 4 MiB.
pub fn diff_file(file: &Path, target: DiffTarget) -> Result<FileDiff> {
    let file = absolute(file);
    let mut repo = open(&file)?;
    let mut rel_path = repo.rel_path(&file)?;
    if rel_path.is_empty() {
        // `file` is the root of a work tree. As something to diff it can
        // only be a submodule, and its changes are those of the repository
        // around it.
        let outer = match file.parent() {
            Some(parent) => discover(parent)?,
            None => None,
        };
        let Some(outer) = outer else {
            return Err(Error::invalid(
                "Choose a file to compare: the repository root has no diff of its own.",
            ));
        };
        rel_path = outer.rel_path(&file)?;
        repo = outer;
    }

    let in_head = || head_side(&repo, &rel_path);
    let in_index = || match index_blob(&repo, &rel_path)? {
        Some(blob) => blob_side(&repo.git, blob),
        None => Ok(Side::Missing),
    };
    let on_disk = || worktree_side(&repo, &rel_path);
    let (old, new) = match target {
        DiffTarget::Staged => (in_head()?, in_index()?),
        DiffTarget::Unstaged => (in_index()?, on_disk()?),
        DiffTarget::Head => (in_head()?, on_disk()?),
    };
    if matches!((&old, &new), (Side::Missing, Side::Missing)) && repo.abs_path(&rel_path).is_dir() {
        return Err(Error::invalid(format!(
            "{} is a folder. Choose one of the files inside it to see its changes.",
            file.display()
        )));
    }
    Ok(file_diff(path_string(&file), rel_path, old, new))
}

/// Diff of a file in a commit against its first parent (for the history
/// view). `commit` is anything Git can resolve to a commit: a full or
/// abbreviated id, a branch, a tag. `rel_path` is relative to the repository
/// root; a file the commit renamed is compared with its previous path.
pub fn diff_commit_file(repo: &Path, commit: &str, rel_path: &str) -> Result<FileDiff> {
    let repo = open(repo)?;
    let rel_path = repo.rel_path(Path::new(rel_path))?;
    let commit = history::resolve_commit(&repo.git, commit)?;
    let context = "Could not read the commit";
    let tree = commit.tree().context(context)?;
    let parent_tree = history::first_parent_tree(&repo.git, &commit)?;

    let new = tree_blob(&tree, &rel_path)?;
    let mut old = match &parent_tree {
        Some(parent) => tree_blob(parent, &rel_path)?,
        None => None,
    };
    if old.is_none() && new.is_some() {
        // Added here — or renamed here, in which case the interesting
        // comparison is with the file under its old name.
        old = history::changes(&repo.git, &commit)?
            .into_iter()
            .find_map(|change| match change {
                history::Change::Rewrite {
                    location,
                    source_id,
                    ..
                } if location == rel_path.as_str() => Some(TreeBlob::Blob(source_id)),
                _ => None,
            });
    }
    let side = |blob: Option<TreeBlob>| match blob {
        Some(blob) => blob_side(&repo.git, blob),
        None => Ok(Side::Missing),
    };
    Ok(file_diff(
        repo.abs_string(&rel_path),
        rel_path,
        side(old)?,
        side(new)?,
    ))
}

/// The committed content of `file`: the version in the index or, when the
/// file is not in the index, the one in `HEAD`. This is the baseline the
/// editor gutter compares a buffer against.
///
/// `None` when the file is untracked, when it is not text (or larger than
/// 4 MiB), and outside a repository. Line endings are `\n`.
pub fn base_text(file: &Path) -> Result<Option<String>> {
    Ok(match quiet(base(file))? {
        Some(Side::Text(text)) => Some(text),
        Some(Side::Missing | Side::Binary) | None => None,
    })
}

/// Gutter markers: how `current_text` (the editor buffer, `\n` endings)
/// differs from [`base_text`]`(file)`.
///
/// An untracked file is one [`Added`](LineChangeKind::Added) range covering
/// every line. A file outside a repository, or one whose committed version
/// is not text, has no markers. See [`diff_lines`](crate::diff_lines) for how
/// changes are classified.
pub fn line_changes(file: &Path, current_text: &str) -> Result<Vec<LineChange>> {
    Ok(match quiet(base(file))? {
        Some(Side::Text(base)) => text::diff_lines(&base, current_text),
        Some(Side::Binary) | None => Vec::new(),
        Some(Side::Missing) => {
            let lines = u32::try_from(current_text.lines().count()).unwrap_or(u32::MAX);
            vec![LineChange {
                kind: LineChangeKind::Added,
                start: 0,
                end: lines.max(1),
            }]
        }
    })
}

/// The gutter is refreshed on every keystroke. A repository in a format this
/// crate cannot read is reported once, by [`status`](crate::status); here it
/// simply has no baseline.
fn quiet<T>(result: Result<Option<T>>) -> Result<Option<T>> {
    match result {
        Err(err) if err.kind == ErrorKind::Unsupported => Ok(None),
        other => other,
    }
}

/// The index-else-`HEAD` version of `file`. `None` outside a repository.
fn base(file: &Path) -> Result<Option<Side>> {
    let Some(repo) = discover(file)? else {
        return Ok(None);
    };
    // A path that cannot be expressed relative to the root (it was reached
    // through a link that leads elsewhere, say) is simply not tracked here.
    let Ok(rel_path) = repo.rel_path(&absolute(file)) else {
        return Ok(Some(Side::Missing));
    };
    if rel_path.is_empty() {
        return Ok(Some(Side::Missing));
    }
    Ok(Some(match index_blob(&repo, &rel_path)? {
        Some(blob) => blob_side(&repo.git, blob)?,
        None => head_side_exact(&repo, &rel_path)?,
    }))
}

/// One side of a comparison.
pub(crate) enum Side {
    /// The file does not exist on this side.
    Missing,
    /// The file's text, with `\n` line endings.
    Text(String),
    /// The file is not text, or too large to show.
    Binary,
}

/// What a path refers to in a tree or in the index.
#[derive(Clone, Copy)]
pub(crate) enum TreeBlob {
    /// A file or a symbolic link, stored as a blob.
    Blob(ObjectId),
    /// A submodule, stored as the commit it is pinned to.
    Submodule(ObjectId),
}

/// Assemble the protocol's diff from two sides.
fn file_diff(path: String, rel_path: String, old: Side, new: Side) -> FileDiff {
    let (old_text, new_text) = match (old, new) {
        (Side::Binary, _) | (_, Side::Binary) => {
            return FileDiff {
                path,
                rel_path,
                binary: true,
                ..FileDiff::default()
            };
        }
        (old, new) => (old.into_text(), new.into_text()),
    };
    let hunks = text::diff_texts(&old_text, &new_text, CONTEXT_LINES);
    let (added, removed) = text::count_changes(&hunks);
    FileDiff {
        path,
        rel_path,
        old_text,
        new_text,
        hunks,
        binary: false,
        added,
        removed,
    }
}

impl Side {
    fn into_text(self) -> String {
        match self {
            Side::Text(text) => text,
            Side::Missing | Side::Binary => String::new(),
        }
    }
}

/// How Git itself renders a submodule in a diff.
fn submodule_text(id: ObjectId) -> String {
    format!("Subproject commit {id}\n")
}

/// Load what a tree or index entry points at.
fn blob_side(repo: &gix::Repository, blob: TreeBlob) -> Result<Side> {
    let id = match blob {
        TreeBlob::Blob(id) => id,
        TreeBlob::Submodule(id) => return Ok(Side::Text(submodule_text(id))),
    };
    let context = "Could not read the file from the repository";
    // Look at the size first: a huge blob is not worth inflating.
    let header = repo.find_header(id).context(context)?;
    if header.size() > MAX_TEXT_BYTES {
        return Ok(Side::Binary);
    }
    let mut object = repo.find_object(id).context(context)?;
    Ok(match text::decode(std::mem::take(&mut object.data)) {
        Some(text) => Side::Text(text),
        None => Side::Binary,
    })
}

/// The entry at `rel_path` in `tree`, if it is something with content.
pub(crate) fn tree_blob(tree: &gix::Tree<'_>, rel_path: &str) -> Result<Option<TreeBlob>> {
    let entry = tree
        .lookup_entry(rel_path.split('/'))
        .context("Could not read the directory listing from the repository")?;
    Ok(entry.and_then(|entry| {
        let mode = entry.mode();
        if mode.is_commit() {
            Some(TreeBlob::Submodule(entry.object_id()))
        } else if mode.is_blob_or_symlink() {
            Some(TreeBlob::Blob(entry.object_id()))
        } else {
            None
        }
    }))
}

/// The entry at `rel_path` in the tree of `HEAD`. `None` when there is no
/// commit yet or the path is not part of it.
fn head_blob(repo: &Repo, rel_path: &str) -> Result<Option<TreeBlob>> {
    let Some(head) = refs::head(&repo.git)?.id else {
        return Ok(None);
    };
    let context = "Could not read the last commit";
    let tree = repo
        .git
        .find_commit(head)
        .context(context)?
        .tree()
        .context(context)?;
    tree_blob(&tree, rel_path)
}

/// The `HEAD` version of exactly `rel_path`.
fn head_side_exact(repo: &Repo, rel_path: &str) -> Result<Side> {
    match head_blob(repo, rel_path)? {
        Some(blob) => blob_side(&repo.git, blob),
        None => Ok(Side::Missing),
    }
}

/// The `HEAD` version of `rel_path`, following a staged rename back to the
/// path the file had in `HEAD`.
fn head_side(repo: &Repo, rel_path: &str) -> Result<Side> {
    if let Some(blob) = head_blob(repo, rel_path)? {
        return blob_side(&repo.git, blob);
    }
    // Not in HEAD under this name. Only a path that is in the index can be
    // the destination of a staged rename.
    if index_blob(repo, rel_path)?.is_none() {
        return Ok(Side::Missing);
    }
    let renamed_from = status::staged_renames(repo)?
        .into_iter()
        .find(|rename| rename.to == rel_path);
    match renamed_from {
        Some(rename) => blob_side(&repo.git, TreeBlob::Blob(rename.from_id)),
        None => Ok(Side::Missing),
    }
}

/// The entry at `rel_path` in the index. For a path with merge conflicts
/// there is no single staged version; "ours" stands in for it, then "theirs",
/// then the common ancestor.
fn index_blob(repo: &Repo, rel_path: &str) -> Result<Option<TreeBlob>> {
    let index = repo.index()?;
    let path = rel_bstring(rel_path);
    let entry = [Stage::Unconflicted, Stage::Ours, Stage::Theirs, Stage::Base]
        .into_iter()
        .find_map(|stage| index.entry_by_path_and_stage(path.as_ref(), stage));
    Ok(entry.and_then(|entry| {
        use gix::index::entry::Mode;
        if entry.mode.contains(Mode::COMMIT) {
            Some(TreeBlob::Submodule(entry.id))
        } else if entry.mode.intersects(Mode::FILE | Mode::SYMLINK) {
            Some(TreeBlob::Blob(entry.id))
        } else {
            // A sparse-checkout directory placeholder has no content.
            None
        }
    }))
}

/// The work-tree version of `rel_path`.
fn worktree_side(repo: &Repo, rel_path: &str) -> Result<Side> {
    let path = repo.abs_path(rel_path);
    let metadata = match std::fs::symlink_metadata(&path) {
        Ok(metadata) => metadata,
        // Nothing there, or a parent that is a file: deleted either way.
        Err(err)
            if matches!(
                err.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
            ) =>
        {
            return Ok(Side::Missing);
        }
        Err(err) => return Err(read_failure(&path, &err)),
    };
    let file_type = metadata.file_type();
    if file_type.is_symlink() {
        // Git stores a link as the path it points to.
        let target = std::fs::read_link(&path).map_err(|err| read_failure(&path, &err))?;
        return Ok(match target.to_str() {
            Some(target) => Side::Text(target.replace('\\', "/")),
            None => Side::Binary,
        });
    }
    if file_type.is_dir() {
        // A checked-out submodule is its current commit; any other
        // directory in place of a file means the file is gone.
        return Ok(match submodule_head(&path) {
            Some(id) => Side::Text(submodule_text(id)),
            None => Side::Missing,
        });
    }
    if !file_type.is_file() || metadata.len() > MAX_TEXT_BYTES {
        return Ok(Side::Binary);
    }
    let bytes = std::fs::read(&path).map_err(|err| read_failure(&path, &err))?;
    Ok(match text::decode(bytes) {
        Some(text) => Side::Text(text),
        None => Side::Binary,
    })
}

/// The commit checked out in the repository at `path`, if `path` is one.
fn submodule_head(path: &Path) -> Option<ObjectId> {
    if !path.join(".git").exists() {
        return None;
    }
    let repo = gix::open(path).ok()?;
    refs::head(&repo).ok()?.id
}

fn read_failure(path: &Path, err: &std::io::Error) -> Error {
    Error::new(
        ErrorKind::Io,
        format!("Could not read {}: {err}", path.display()),
    )
}
