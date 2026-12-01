// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! What a commit made now would record, put as text: the files, their
//! changes as a unified diff, and how the repository words its messages.
//! It is what a commit message is written from.

use std::path::Path;

use quark_protocol::{
    Error, Result,
    git::{DiffLineKind, DiffTarget, FileDiff, GitChange, GitFileStatus, PendingChanges},
};

use crate::{diff::diff_file, history::log, status::status};

/// The least and the most of the diff one file may take.
const FILE_SHARE: (usize, usize) = (1_500, 9_000);

/// How many of the latest commits lend their subjects.
const RECENT: usize = 10;

/// Files that tools write: that they changed says enough, their lines add
/// nothing.
fn is_generated(rel_path: &str) -> bool {
    let name = rel_path.rsplit('/').next().unwrap_or(rel_path);
    matches!(
        name,
        "Cargo.lock"
            | "package-lock.json"
            | "npm-shrinkwrap.json"
            | "yarn.lock"
            | "pnpm-lock.yaml"
            | "bun.lock"
            | "bun.lockb"
            | "poetry.lock"
            | "uv.lock"
            | "Pipfile.lock"
            | "composer.lock"
            | "Gemfile.lock"
            | "go.sum"
            | "flake.lock"
    ) || name.ends_with(".min.js")
        || name.ends_with(".min.css")
        || name.ends_with(".map")
}

fn letter(change: GitChange) -> char {
    match change {
        GitChange::Added | GitChange::Untracked => 'A',
        GitChange::Modified => 'M',
        GitChange::Deleted => 'D',
        GitChange::Renamed => 'R',
        GitChange::Copied => 'C',
        GitChange::TypeChanged => 'T',
        GitChange::Conflicted => 'U',
    }
}

/// One file's change as a unified diff of at most `room` characters.
/// Returns whether lines were left out.
fn unified(diff: &FileDiff, old_path: &str, room: usize, out: &mut String) -> bool {
    let start = out.len();
    out.push_str(&format!("--- a/{old_path}\n+++ b/{}\n", diff.rel_path));
    let mut left_out = 0usize;
    for hunk in &diff.hunks {
        if left_out > 0 || out.len() - start + hunk.header.len() + 1 > room {
            left_out += hunk.lines.len();
            continue;
        }
        out.push_str(&hunk.header);
        out.push('\n');
        for (index, line) in hunk.lines.iter().enumerate() {
            if out.len() - start + line.text.len() + 2 > room {
                left_out += hunk.lines.len() - index;
                break;
            }
            out.push(match line.kind {
                DiffLineKind::Context => ' ',
                DiffLineKind::Added => '+',
                DiffLineKind::Removed => '-',
            });
            out.push_str(&line.text);
            out.push('\n');
        }
    }
    if left_out > 0 {
        out.push_str(&format!("(… {left_out} more lines of this file)\n"));
    }
    left_out > 0
}

/// What a commit made now in the repository of `path` would record, with
/// the diff kept to about `limit` characters.
///
/// With something staged, that is the staged changes. With nothing staged
/// it is every change to a tracked file — what "Commit all" takes; files
/// Git does not track yet are not part of it. Generated files (lock files,
/// minified bundles) are named without their lines, and so is whatever
/// does not fit: `truncated` says when that happened.
///
/// Fails when `path` is not in a repository.
pub fn pending_changes(path: &Path, limit: usize) -> Result<PendingChanges> {
    let status = status(path)?;
    if !status.is_repo {
        return Err(Error::invalid(
            "This folder is not a Git repository, so there is no commit to write a message for.",
        ));
    }
    let staged: Vec<(&GitFileStatus, GitChange)> = status
        .files
        .iter()
        .filter_map(|file| Some((file, file.staged?)))
        .collect();
    let any_staged = !staged.is_empty();
    let (files, target) = if any_staged {
        (staged, DiffTarget::Staged)
    } else {
        let tracked = status
            .files
            .iter()
            .filter_map(|file| Some((file, file.unstaged?)))
            .filter(|(_, change)| *change != GitChange::Untracked)
            .collect();
        (tracked, DiffTarget::Head)
    };

    let mut pending = PendingChanges {
        staged: any_staged,
        branch: status.branch.clone(),
        ..PendingChanges::default()
    };
    let share = (limit / files.len().max(1)).clamp(FILE_SHARE.0, FILE_SHARE.1);
    let mut skipped = 0usize;
    for (file, change) in &files {
        let rel_path = &file.rel_path;
        let old_path = file.old_rel_path.as_deref().unwrap_or(rel_path);
        pending.files.push(if old_path == rel_path {
            format!("{} {rel_path}", letter(*change))
        } else {
            format!("{} {old_path} -> {rel_path}", letter(*change))
        });
        if pending.diff.len() >= limit {
            skipped += 1;
            continue;
        }
        if is_generated(rel_path) {
            pending
                .diff
                .push_str(&format!("# {rel_path}: generated file, lines left out\n"));
            continue;
        }
        match diff_file(Path::new(&file.path), target) {
            Ok(diff) if diff.binary => {
                pending
                    .diff
                    .push_str(&format!("# {rel_path}: not text, lines left out\n"));
            }
            Ok(diff) => {
                let room = share.min(limit.saturating_sub(pending.diff.len()).max(FILE_SHARE.0));
                pending.truncated |= unified(&diff, old_path, room, &mut pending.diff);
            }
            // A change that has no text to show (a submodule, a folder that
            // took a file's place) is still named in the list above.
            Err(_) => pending
                .diff
                .push_str(&format!("# {rel_path}: no text to compare\n")),
        }
    }
    if skipped > 0 {
        pending.truncated = true;
        pending.diff.push_str(&format!(
            "# (the lines of {skipped} more files are left out; the list of files names them)\n"
        ));
    }
    // A repository without commits has no history yet: nothing to learn from.
    pending.recent = log(path, 0, RECENT, None)
        .unwrap_or_default()
        .into_iter()
        .map(|commit| commit.summary)
        .filter(|summary| !summary.trim().is_empty())
        .collect();
    Ok(pending)
}
