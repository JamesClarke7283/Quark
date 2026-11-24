// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! Source control.

use serde::{Deserialize, Serialize};

/// What happened to a path, in the index or in the working tree.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GitChange {
    Added,
    Modified,
    Deleted,
    Renamed,
    Copied,
    TypeChanged,
    Untracked,
    Conflicted,
}

impl GitChange {
    /// The one-letter badge shown next to a file.
    pub fn letter(self) -> &'static str {
        match self {
            GitChange::Added => "A",
            GitChange::Modified => "M",
            GitChange::Deleted => "D",
            GitChange::Renamed => "R",
            GitChange::Copied => "C",
            GitChange::TypeChanged => "T",
            GitChange::Untracked => "U",
            GitChange::Conflicted => "!",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            GitChange::Added => "Added",
            GitChange::Modified => "Modified",
            GitChange::Deleted => "Deleted",
            GitChange::Renamed => "Renamed",
            GitChange::Copied => "Copied",
            GitChange::TypeChanged => "Type changed",
            GitChange::Untracked => "Untracked",
            GitChange::Conflicted => "Conflicted",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitFileStatus {
    /// Path relative to the repository root, `/`-separated.
    pub rel_path: String,
    /// Absolute path.
    pub path: String,
    /// For renames: the previous relative path.
    #[serde(default)]
    pub old_rel_path: Option<String>,
    /// Change staged in the index (HEAD → index).
    #[serde(default)]
    pub staged: Option<GitChange>,
    /// Change in the working tree (index → worktree).
    #[serde(default)]
    pub unstaged: Option<GitChange>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct GitStatus {
    pub is_repo: bool,
    /// Absolute path of the repository's working tree.
    #[serde(default)]
    pub root: String,
    /// Current branch, or `None` when HEAD is detached.
    #[serde(default)]
    pub branch: Option<String>,
    /// Abbreviated commit id of HEAD, if any commit exists.
    #[serde(default)]
    pub head: Option<String>,
    #[serde(default)]
    pub upstream: Option<String>,
    #[serde(default)]
    pub ahead: u32,
    #[serde(default)]
    pub behind: u32,
    #[serde(default)]
    pub files: Vec<GitFileStatus>,
    /// Set while a merge, rebase, cherry-pick … is in progress.
    #[serde(default)]
    pub operation: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitBranch {
    pub name: String,
    pub is_current: bool,
    pub is_remote: bool,
    #[serde(default)]
    pub upstream: Option<String>,
    /// Abbreviated id of the commit the branch points at.
    #[serde(default)]
    pub head: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitCommit {
    pub id: String,
    pub short_id: String,
    pub summary: String,
    #[serde(default)]
    pub body: String,
    pub author: String,
    pub email: String,
    pub time_ms: u64,
    #[serde(default)]
    pub parents: Vec<String>,
    /// Branch and tag names pointing at this commit.
    #[serde(default)]
    pub refs: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiffLineKind {
    Context,
    Added,
    Removed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiffLine {
    pub kind: DiffLineKind,
    /// One-based line number in the old file, if the line exists there.
    #[serde(default)]
    pub old_line: Option<u32>,
    /// One-based line number in the new file, if the line exists there.
    #[serde(default)]
    pub new_line: Option<u32>,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiffHunk {
    pub old_start: u32,
    pub old_lines: u32,
    pub new_start: u32,
    pub new_lines: u32,
    /// The `@@ … @@` header.
    pub header: String,
    pub lines: Vec<DiffLine>,
}

/// A two-sided view of one file's change.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct FileDiff {
    pub path: String,
    pub rel_path: String,
    #[serde(default)]
    pub old_text: String,
    #[serde(default)]
    pub new_text: String,
    #[serde(default)]
    pub hunks: Vec<DiffHunk>,
    /// Set when either side is not text.
    #[serde(default)]
    pub binary: bool,
    #[serde(default)]
    pub added: u32,
    #[serde(default)]
    pub removed: u32,
}

/// Which side of the index a diff compares.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiffTarget {
    /// HEAD → index: what would be committed.
    Staged,
    /// index → working tree: what is not staged yet.
    Unstaged,
    /// HEAD → working tree.
    Head,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LineChangeKind {
    Added,
    Modified,
    Deleted,
}

/// A change marker for the editor gutter: lines `[start, end)` of the current
/// buffer differ from the committed version. For deletions the range is empty
/// and marks the line *before which* text was removed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct LineChange {
    pub kind: LineChangeKind,
    pub start: u32,
    pub end: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct CommitOptions {
    pub message: String,
    #[serde(default)]
    pub amend: bool,
    /// Stage every tracked change first (`git commit -a`).
    #[serde(default)]
    pub all: bool,
    #[serde(default)]
    pub sign_off: bool,
}

/// One line of `git blame`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlameLine {
    pub line: u32,
    pub commit: String,
    pub author: String,
    pub time_ms: u64,
    pub summary: String,
}

/// The textual result of a Git command that talks to the user (push, pull …).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct GitOutput {
    pub ok: bool,
    pub output: String,
}
