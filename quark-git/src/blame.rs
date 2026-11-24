// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! Who last changed each line of a file.

use std::{
    collections::{HashMap, hash_map::Entry},
    path::Path,
    time::{SystemTime, UNIX_EPOCH},
};

use gix::ObjectId;
use quark_protocol::{Error, ErrorKind, Result, git::BlameLine};
use similar::DiffOp;

use crate::{
    history, refs,
    repo::{Context, absolute, bstr_string, open, rel_bstring},
    text,
};

/// The `author` of lines that are not part of any commit yet.
const UNCOMMITTED_AUTHOR: &str = "Not committed yet";
/// The `summary` of lines that are not part of any commit yet.
const UNCOMMITTED_SUMMARY: &str = "Uncommitted changes";

/// Blame for every line of `file` as it is on disk right now.
///
/// There is one entry per line, in order, with zero-based `line` numbers.
/// Lines that come from a commit carry its full id, author, author date and
/// summary; renames of the file are followed. Lines that were added or
/// changed since the last commit — all of them, for a file that was never
/// committed — carry the all-zero id, the author `"Not committed yet"` and
/// the current time, as `git blame` reports them.
pub fn blame(file: &Path) -> Result<Vec<BlameLine>> {
    let repo = open(file)?;
    let file = absolute(file);
    let rel_path = repo.rel_path(&file)?;
    if rel_path.is_empty() || file.is_dir() {
        return Err(Error::invalid(format!(
            "{} is a folder. Blame works on single files.",
            file.display()
        )));
    }

    // Blame the committed version, then carry the result over to the lines
    // of the file on disk.
    let committed = match refs::head(&repo.git)?.id {
        Some(head) => committed_blame(&repo.git, head, &rel_path)?,
        None => None,
    };
    let (committed_text, owners) = committed.unwrap_or_default();
    let current_text = match std::fs::read(&file) {
        Ok(bytes) => text::decode(bytes).ok_or_else(|| {
            Error::new(
                ErrorKind::NotText,
                format!(
                    "{} is not a text file, so it has no line history.",
                    file.display()
                ),
            )
        })?,
        // Deleted from disk: the committed version is all there is to show.
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => committed_text.clone(),
        Err(err) => {
            return Err(Error::new(
                ErrorKind::Io,
                format!("Could not read {}: {err}", file.display()),
            ));
        }
    };

    let old_lines: Vec<&str> = committed_text.lines().collect();
    let new_lines: Vec<&str> = current_text.lines().collect();
    let mut owner_of_line: Vec<Option<ObjectId>> = vec![None; new_lines.len()];
    for op in text::line_ops(&old_lines, &new_lines) {
        if let DiffOp::Equal {
            old_index,
            new_index,
            len,
        } = op
        {
            for offset in 0..len {
                if let (Some(slot), Some(owner)) = (
                    owner_of_line.get_mut(new_index + offset),
                    owners.get(old_index + offset),
                ) {
                    *slot = *owner;
                }
            }
        }
    }

    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0);
    let null_id = ObjectId::null(repo.git.object_hash()).to_string();
    let mut commits: HashMap<ObjectId, CommitSummary> = HashMap::new();
    let mut lines = Vec::with_capacity(owner_of_line.len());
    for (line, owner) in owner_of_line.into_iter().enumerate() {
        let line = u32::try_from(line).unwrap_or(u32::MAX);
        let entry = match owner {
            Some(id) => {
                let commit = match commits.entry(id) {
                    Entry::Occupied(known) => known.into_mut(),
                    Entry::Vacant(unknown) => unknown.insert(commit_summary(&repo.git, id)?),
                };
                BlameLine {
                    line,
                    commit: id.to_string(),
                    author: commit.author.clone(),
                    time_ms: commit.time_ms,
                    summary: commit.summary.clone(),
                }
            }
            None => BlameLine {
                line,
                commit: null_id.clone(),
                author: UNCOMMITTED_AUTHOR.to_owned(),
                time_ms: now_ms,
                summary: UNCOMMITTED_SUMMARY.to_owned(),
            },
        };
        lines.push(entry);
    }
    Ok(lines)
}

/// What a blame line shows about its commit.
struct CommitSummary {
    author: String,
    time_ms: u64,
    summary: String,
}

fn commit_summary(repo: &gix::Repository, id: ObjectId) -> Result<CommitSummary> {
    let context = "Could not read a commit";
    let commit = repo.find_commit(id).context(context)?;
    let author = commit.author().context(context)?.trim();
    let message = commit.message().context(context)?;
    Ok(CommitSummary {
        author: bstr_string(author.name),
        time_ms: history::time_ms(author.seconds()),
        summary: bstr_string(message.summary().as_ref()),
    })
}

/// Blame of `rel_path` as committed in `head`: its text, and for each of its
/// lines the commit that introduced it. `None` when the path is not a text
/// file in that commit.
fn committed_blame(
    repo: &gix::Repository,
    head: ObjectId,
    rel_path: &str,
) -> Result<Option<(String, Vec<Option<ObjectId>>)>> {
    let context = "Could not read the last commit";
    let tree = repo
        .find_commit(head)
        .context(context)?
        .tree()
        .context(context)?;
    let is_file = tree
        .lookup_entry(rel_path.split('/'))
        .context(context)?
        .is_some_and(|entry| entry.mode().is_blob());
    if !is_file {
        return Ok(None);
    }

    let options = gix::repository::blame_file::Options {
        // Follow the file through renames, as `git blame` does.
        rewrites: Some(gix::diff::Rewrites::default()),
        ..Default::default()
    };
    let outcome = repo
        .blame_file(rel_bstring(rel_path).as_ref(), head, options)
        .context("Could not compute the line history of the file")?;
    let Some(text) = text::decode(outcome.blob) else {
        return Ok(None);
    };
    let mut owners: Vec<Option<ObjectId>> = vec![None; text.lines().count()];
    for entry in outcome.entries {
        let start = entry.start_in_blamed_file as usize;
        let len = entry.len.get() as usize;
        for slot in owners.iter_mut().skip(start).take(len) {
            *slot = Some(entry.commit_id);
        }
    }
    Ok(Some((text, owners)))
}
