// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! Listing, switching, creating and deleting branches.

use std::path::Path;

use gix::bstr::ByteSlice;
use quark_protocol::{Error, Result, git::GitBranch};

use crate::{
    cli::{Session, WORKTREE_TIMEOUT},
    refs::{self, RefKind},
    repo::{Repo, open},
};

/// The branches of the repository: local ones first — the current branch
/// leading, the others by name — then remote-tracking ones by name.
///
/// Local branches carry their upstream (`origin/main`) when one is
/// configured. A freshly initialised repository lists its current branch
/// even though it has no commit yet (`head` is `None` then). The pointer to
/// a remote's default branch (`origin/HEAD`) is not a branch and is left out.
pub fn branches(repo: &Path) -> Result<Vec<GitBranch>> {
    let repo = open(repo)?;
    let repo = &repo.git;
    let head = refs::head(repo)?;
    let current = head.branch_name();

    let mut local = Vec::new();
    let mut remote = Vec::new();
    for reference in refs::branches_and_tags(repo)? {
        let name = reference.short_name();
        let head = Some(refs::short_id(repo, reference.id));
        match reference.kind {
            RefKind::LocalBranch => local.push(GitBranch {
                is_current: current.as_deref() == Some(name.as_str()),
                name,
                is_remote: false,
                upstream: refs::upstream(repo, reference.name.as_ref())
                    .map(|upstream| upstream.name),
                head,
            }),
            RefKind::RemoteBranch => remote.push(GitBranch {
                name,
                is_current: false,
                is_remote: true,
                upstream: None,
                head,
            }),
            RefKind::Tag => {}
        }
    }

    // A branch without a commit has no reference yet, but it is the branch
    // the user is on.
    if let (Some(name), Some(full_name)) = (&current, &head.branch)
        && !local.iter().any(|branch| branch.is_current)
    {
        local.push(GitBranch {
            name: name.clone(),
            is_current: true,
            is_remote: false,
            upstream: refs::upstream(repo, full_name.as_ref()).map(|upstream| upstream.name),
            head: None,
        });
    }

    local.sort_by(|a, b| {
        b.is_current
            .cmp(&a.is_current)
            .then_with(|| a.name.cmp(&b.name))
    });
    remote.sort_by(|a, b| a.name.cmp(&b.name));
    local.extend(remote);
    Ok(local)
}

/// Switch to `name`.
///
/// A local branch is checked out as it is. A remote-tracking branch
/// (`origin/topic`) creates a local branch of the same name that tracks it —
/// or switches to that local branch if it already exists. Anything else Git
/// can resolve (a tag, a commit id) is checked out with a detached `HEAD`.
pub fn checkout(repo: &Path, name: &str) -> Result<()> {
    let session = Session::open(repo)?;
    let repo = &session.repo;
    let name = revision_name(name)?;
    let git = session.git().timeout(WORKTREE_TIMEOUT);

    if has_reference(repo, &format!("refs/heads/{name}")) {
        git.args(["checkout", "--quiet"])
            .value(name)
            .value("--")
            .run()?;
        return Ok(());
    }
    if has_reference(repo, &format!("refs/remotes/{name}"))
        && let Some(local) = local_name_of_remote_branch(repo, name)
    {
        if has_reference(repo, &format!("refs/heads/{local}")) {
            git.args(["checkout", "--quiet"])
                .value(local)
                .value("--")
                .run()?;
        } else {
            git.args(["checkout", "--quiet", "--track"])
                .value(name)
                .value("--")
                .run()?;
        }
        return Ok(());
    }
    // The trailing `--` makes Git read the name as a revision, never as a
    // file to restore.
    git.args(["checkout", "--quiet"])
        .value(name)
        .value("--")
        .run()?;
    Ok(())
}

/// Create the local branch `name` at the current commit and, with
/// `checkout`, switch to it. Creating a branch before the first commit is
/// only possible together with switching to it.
pub fn create_branch(repo: &Path, name: &str, checkout: bool) -> Result<()> {
    let session = Session::open(repo)?;
    let name = revision_name(name)?;
    let git = session.git();
    if checkout {
        git.timeout(WORKTREE_TIMEOUT)
            .args(["checkout", "--quiet", "-b"])
            .value(name)
            .value("--")
            .run()?;
    } else {
        git.args(["branch", "--quiet"]).value(name).run()?;
    }
    Ok(())
}

/// Delete the branch `name`.
///
/// Git refuses to delete a local branch whose commits are not merged
/// anywhere unless `force` is set. For a remote-tracking branch
/// (`origin/topic`) only the local record of it is removed; the branch on
/// the remote is left alone.
pub fn delete_branch(repo: &Path, name: &str, force: bool) -> Result<()> {
    let session = Session::open(repo)?;
    let repo = &session.repo;
    let name = revision_name(name)?;
    let git = session.git().args(["branch", "--quiet"]);
    let git = if force {
        git.args(["--delete", "--force"])
    } else {
        git.args(["--delete"])
    };
    let is_remote = !has_reference(repo, &format!("refs/heads/{name}"))
        && has_reference(repo, &format!("refs/remotes/{name}"));
    let git = if is_remote {
        git.args(["--remotes"])
    } else {
        git
    };
    git.value(name).run()?;
    Ok(())
}

/// A branch or revision name that is safe to hand to Git as an argument:
/// not empty and not something Git would read as an option. Everything else
/// about a name is for Git to judge.
fn revision_name(name: &str) -> Result<&str> {
    let name = name.trim();
    if name.is_empty() {
        return Err(Error::invalid("Enter a branch name."));
    }
    if name.starts_with('-') {
        return Err(Error::invalid(format!(
            "\"{name}\" is not a valid branch name: it must not start with a dash."
        )));
    }
    Ok(name)
}

fn has_reference(repo: &Repo, full_name: &str) -> bool {
    repo.git
        .try_find_reference(full_name)
        .is_ok_and(|reference| reference.is_some())
}

/// The name a local branch for the remote-tracking branch `name`
/// (`origin/topic`) gets: what is left after the remote's name (`topic`).
/// Remote names may contain slashes themselves, so the configured remotes
/// decide where the split is; the longest match wins.
fn local_name_of_remote_branch<'a>(repo: &Repo, name: &'a str) -> Option<&'a str> {
    repo.git
        .remote_names()
        .iter()
        .filter_map(|remote| {
            let remote = remote.to_str().ok()?;
            let rest = name.strip_prefix(remote)?.strip_prefix('/')?;
            (!rest.is_empty()).then_some((remote.len(), rest))
        })
        .max_by_key(|(remote_len, _)| *remote_len)
        .map(|(_, rest)| rest)
        // No remote is configured under that name (it was removed, say):
        // fall back to the usual shape of such names.
        .or_else(|| name.split_once('/').map(|(_, rest)| rest))
        .filter(|rest| !rest.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_that_git_would_read_as_options_are_rejected() {
        assert_eq!(revision_name(" topic ").unwrap(), "topic");
        assert!(revision_name("").is_err());
        assert!(revision_name("   ").is_err());
        assert!(revision_name("--force").is_err());
        assert!(revision_name("-d").is_err());
    }
}
