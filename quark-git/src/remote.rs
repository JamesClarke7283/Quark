// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! Talking to remotes: fetch, pull and push.
//!
//! These run the user's `git`, so credential helpers, the SSH agent and any
//! `askpass` program work as they do in a terminal. A transfer that fails is
//! not an error of the function: what Git printed comes back in
//! [`GitOutput`] for the interface to show. `Err` is kept for the cases where
//! Git could not be run at all.

use std::path::Path;

use gix::{bstr::ByteSlice, remote::Direction};
use quark_protocol::{Result, git::GitOutput};

use crate::{
    cli::{Git, NETWORK_TIMEOUT, Session},
    refs,
    repo::Repo,
};

/// Download new commits and branches from the default remote without
/// touching the work tree.
pub fn fetch(repo: &Path) -> Result<GitOutput> {
    let session = Session::open(repo)?;
    if let Some(refusal) = without_remote(&session.repo) {
        return Ok(refusal);
    }
    transfer(session.git().args(["fetch"]), "git fetch")
}

/// Fetch and integrate the upstream of the current branch.
///
/// Unless the user told Git how to reconcile diverged branches
/// (`pull.rebase`, `pull.ff` or `branch.<name>.rebase`), only a
/// fast-forward is attempted: a pull never creates a merge commit or rewrites
/// local commits behind the user's back. When the histories have diverged,
/// the result says so and nothing is changed.
pub fn pull(repo: &Path) -> Result<GitOutput> {
    let session = Session::open(repo)?;
    if let Some(refusal) = without_remote(&session.repo) {
        return Ok(refusal);
    }
    let git = session.git().args(["pull"]);
    let git = if pull_strategy_is_configured(&session.repo) {
        git
    } else {
        git.args(["--ff-only"])
    };
    transfer(git, "git pull")
}

/// Upload the commits of the current branch.
///
/// A branch that has no upstream yet is published: pushed under its own name
/// to the remote (`remote.pushDefault` if set, else `origin`, else the only
/// remote there is) and set up to track it.
pub fn push(repo: &Path) -> Result<GitOutput> {
    let session = Session::open(repo)?;
    let repo = &session.repo;
    if let Some(refusal) = without_remote(repo) {
        return Ok(refusal);
    }
    let head = refs::head(&repo.git)?;
    let git = session.git().args(["push"]);
    let git = match &head.branch {
        Some(branch) if refs::upstream(&repo.git, branch.as_ref()).is_none() => {
            let Some(remote) = publish_remote(repo, branch.as_ref()) else {
                return Ok(GitOutput {
                    ok: false,
                    output: String::from(
                        "This repository has several remotes and none of them is called \
                         \"origin\", so Quark cannot tell where to publish the branch. Push it \
                         once from a terminal with: git push --set-upstream <remote> <branch>",
                    ),
                });
            };
            // Both sides spelled out: unambiguous even when a tag has the
            // same name as the branch.
            let refspec = format!("{}:{}", branch.as_bstr(), branch.as_bstr());
            git.args(["--set-upstream"]).value(remote).value(refspec)
        }
        // With an upstream, or on a detached HEAD, Git's own rules decide
        // (and explain themselves when there is nothing they can do).
        _ => git,
    };
    transfer(git, "git push")
}

/// Run a network command and wrap what it printed.
fn transfer(git: Git, what: &str) -> Result<GitOutput> {
    let output = git.timeout(NETWORK_TIMEOUT).combined().output()?;
    let mut text = output.stdout_text().trim().to_owned();
    if output.timed_out.is_some() {
        if !text.is_empty() {
            text.push_str("\n\n");
        }
        text.push_str(&output.failure_message(what));
    }
    Ok(GitOutput {
        ok: output.success,
        output: text,
    })
}

/// The answer for a repository that has nowhere to transfer to or from.
fn without_remote(repo: &Repo) -> Option<GitOutput> {
    repo.git.remote_names().is_empty().then(|| GitOutput {
        ok: false,
        output: String::from(
            "This repository has no remote yet. Add one from a terminal with: \
             git remote add origin <url>",
        ),
    })
}

/// Whether the user has told Git how `git pull` should combine histories.
fn pull_strategy_is_configured(repo: &Repo) -> bool {
    let config = repo.git.config_snapshot();
    let branch_rebase = refs::head(&repo.git)
        .ok()
        .and_then(|head| head.branch_name())
        .is_some_and(|branch| {
            config
                .plumbing()
                .string_by("branch", Some(branch.as_str().into()), "rebase")
                .is_some()
        });
    branch_rebase || config.string("pull.rebase").is_some() || config.string("pull.ff").is_some()
}

/// The remote a branch without an upstream is published to.
fn publish_remote(repo: &Repo, branch: &gix::refs::FullNameRef) -> Option<String> {
    let names = repo.git.remote_names();
    let known = |name: &str| names.iter().any(|known| known.as_bstr() == name);
    // `branch.<name>.pushRemote`, then `remote.pushDefault`.
    if let Some(configured) = repo
        .git
        .branch_remote_name(branch.shorten(), Direction::Push)
        .and_then(|name| name.as_symbol().map(str::to_owned))
        .filter(|name| known(name))
    {
        return Some(configured);
    }
    if known("origin") {
        return Some(String::from("origin"));
    }
    match names.len() {
        1 => names
            .first()
            .and_then(|name| name.to_str().ok())
            .map(str::to_owned),
        _ => None,
    }
}
