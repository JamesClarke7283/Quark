// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! Source control for Quark: Git status, diffs, history and write operations.
//!
//! This crate is the backend of the Source Control panel. Every function is
//! synchronous and stateless: it takes a path, finds the repository that
//! contains it and does its work, so the shell can call it from any worker
//! thread and after every file-watcher event.
//!
//! # Reads are in-process, writes go through `git`
//!
//! * **Reads** — status, diffs, blobs, history, branches, blame — use
//!   [gitoxide](https://github.com/GitoxideLabs/gitoxide) (`gix`), a pure Rust
//!   implementation of Git. They never start a process, never take a lock and
//!   never modify the repository, and they keep working when Git is not
//!   installed.
//! * **Writes** — staging, committing, switching branches, stashing, fetching,
//!   pulling and pushing — run the user's `git` executable, the way VS Code
//!   does. That honours hooks, commit signing, credential helpers and the SSH
//!   agent exactly as the command line would. Without `git` these functions
//!   fail with [`ErrorKind::MissingTool`](quark_protocol::ErrorKind::MissingTool).
//!
//! # Conventions
//!
//! * Paths given to this crate are absolute and platform-native. Paths inside
//!   a repository (`rel_path`) are relative to its root and `/`-separated.
//! * Text handed to the interface uses `\n` line endings, like every other
//!   text in Quark; `\r\n` in a blob or a file is folded away before it is
//!   compared or returned.
//! * Lines in [`LineChange`](quark_protocol::git::LineChange) and
//!   [`BlameLine`](quark_protocol::git::BlameLine) are zero-based; line numbers
//!   in [`DiffLine`](quark_protocol::git::DiffLine) are one-based, as in a
//!   unified diff.

mod blame;
mod branch;
mod cli;
mod diff;
mod history;
mod pending;
mod refs;
mod remote;
mod repo;
mod status;
mod text;
mod write;

pub use blame::blame;
pub use branch::{branches, checkout, create_branch, delete_branch};
pub use cli::git_version;
pub use diff::{base_text, diff_commit_file, diff_file, line_changes};
pub use history::{commit_files, log};
pub use pending::pending_changes;
pub use remote::{fetch, pull, push};
pub use repo::repo_root;
pub use status::status;
pub use text::{diff_lines, diff_texts};
pub use write::{commit, discard, init, stage, stage_all, stash, stash_pop, unstage, unstage_all};
