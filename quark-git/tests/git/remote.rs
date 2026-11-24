// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! `fetch`, `pull` and `push`, against a bare repository on disk standing in
//! for a remote.

use std::path::{Path, PathBuf};

use quark_protocol::ErrorKind;

use crate::support::{Sandbox, TestRepo, require_git};

/// A bare `origin` with one commit on `main`, and two clones of it.
fn two_clones(sandbox: &Sandbox) -> (PathBuf, TestRepo, TestRepo) {
    let origin = sandbox.bare("origin.git");
    let seed = sandbox.repo("seed");
    seed.write("a.txt", "one\n");
    seed.commit_all("initial");
    seed.git(&["remote", "add", "origin", origin.to_str().unwrap()]);
    seed.git(&["push", "--quiet", "--set-upstream", "origin", "main"]);
    let mine = sandbox.clone_of(&origin, "mine");
    let theirs = sandbox.clone_of(&origin, "theirs");
    (origin, mine, theirs)
}

fn remote_head(origin: &Path, branch: &str) -> String {
    let repo = TestRepo {
        root: origin.to_path_buf(),
    };
    repo.git(&["rev-parse", &format!("refs/heads/{branch}")])
        .trim()
        .to_owned()
}

#[test]
fn fetch_downloads_without_touching_the_work_tree() {
    require_git!();
    let sandbox = Sandbox::new();
    let (_origin, mine, theirs) = two_clones(&sandbox);
    theirs.write("a.txt", "two\n");
    theirs.commit_all("their change");
    theirs.git(&["push", "--quiet"]);
    theirs.git(&["push", "--quiet", "origin", "main:refs/heads/new-branch"]);

    assert_eq!(mine.status().behind, 0);
    let result = quark_git::fetch(&mine.root).unwrap();
    assert!(result.ok, "{}", result.output);
    assert!(result.output.contains("new-branch"), "{}", result.output);

    let status = mine.status();
    assert_eq!((status.ahead, status.behind), (0, 1));
    assert_eq!(mine.read("a.txt"), "one\n");
    let branches = quark_git::branches(&mine.root).unwrap();
    assert!(
        branches
            .iter()
            .any(|b| b.name == "origin/new-branch" && b.is_remote)
    );

    // Nothing new: still fine, and quiet.
    let again = quark_git::fetch(&mine.path("a.txt")).unwrap();
    assert!(again.ok);
    assert_eq!(again.output, "");
}

#[test]
fn pull_fast_forwards() {
    require_git!();
    let sandbox = Sandbox::new();
    let (_origin, mine, theirs) = two_clones(&sandbox);
    theirs.write("a.txt", "two\n");
    theirs.write("b.txt", "new\n");
    let their_head = theirs.commit_all("their change");
    theirs.git(&["push", "--quiet"]);

    let result = quark_git::pull(&mine.root).unwrap();
    assert!(result.ok, "{}", result.output);
    assert!(result.output.contains("Fast-forward"), "{}", result.output);
    assert_eq!(mine.head(), their_head);
    assert_eq!(mine.read("a.txt"), "two\n");
    assert_eq!(mine.read("b.txt"), "new\n");
    let status = mine.status();
    assert_eq!((status.ahead, status.behind), (0, 0));

    let again = quark_git::pull(&mine.root).unwrap();
    assert!(again.ok);
    assert!(
        again.output.contains("Already up to date"),
        "{}",
        again.output
    );
}

#[test]
fn pull_with_diverged_history_reports_failure_without_an_error() {
    require_git!();
    let sandbox = Sandbox::new();
    let (_origin, mine, theirs) = two_clones(&sandbox);
    theirs.write("b.txt", "theirs\n");
    theirs.commit_all("their change");
    theirs.git(&["push", "--quiet"]);
    mine.write("c.txt", "mine\n");
    let my_head = mine.commit_all("my change");

    let result = quark_git::pull(&mine.root).unwrap();
    assert!(!result.ok);
    assert!(
        result.output.contains("Not possible to fast-forward")
            || result.output.contains("fast-forward"),
        "{}",
        result.output
    );
    // Nothing was merged or rewritten; the fetch half did happen.
    assert_eq!(mine.head(), my_head);
    assert!(!mine.exists("b.txt"));
    let status = mine.status();
    assert_eq!((status.ahead, status.behind), (1, 1));
    assert_eq!(status.operation, None);

    // Once the user has chosen how to reconcile, pull does that.
    mine.git(&["config", "pull.rebase", "true"]);
    let result = quark_git::pull(&mine.root).unwrap();
    assert!(result.ok, "{}", result.output);
    assert!(mine.exists("b.txt") && mine.exists("c.txt"));
    let status = mine.status();
    assert_eq!((status.ahead, status.behind), (1, 0));
}

#[test]
fn pull_with_local_changes_in_the_way_reports_failure() {
    require_git!();
    let sandbox = Sandbox::new();
    let (_origin, mine, theirs) = two_clones(&sandbox);
    theirs.write("a.txt", "theirs\n");
    theirs.commit_all("their change");
    theirs.git(&["push", "--quiet"]);
    mine.write("a.txt", "my unsaved work\n");

    let result = quark_git::pull(&mine.root).unwrap();
    assert!(!result.ok);
    assert!(
        result.output.contains("would be overwritten"),
        "{}",
        result.output
    );
    assert_eq!(mine.read("a.txt"), "my unsaved work\n");
}

#[test]
fn push_uploads_and_publishes_new_branches() {
    require_git!();
    let sandbox = Sandbox::new();
    let (origin, mine, _theirs) = two_clones(&sandbox);

    // With an upstream: a plain push.
    mine.write("a.txt", "two\n");
    let head = mine.commit_all("my change");
    assert_eq!(mine.status().ahead, 1);
    let result = quark_git::push(&mine.root).unwrap();
    assert!(result.ok, "{}", result.output);
    assert_eq!(remote_head(&origin, "main"), head);
    assert_eq!(mine.status().ahead, 0);

    // A new branch has no upstream: pushing publishes it and sets one.
    quark_git::create_branch(&mine.root, "feature/shiny", true).unwrap();
    mine.write("b.txt", "shiny\n");
    let head = mine.commit_all("shiny work");
    assert_eq!(mine.status().upstream, None);
    let result = quark_git::push(&mine.path("b.txt")).unwrap();
    assert!(result.ok, "{}", result.output);
    assert_eq!(remote_head(&origin, "feature/shiny"), head);
    let status = mine.status();
    assert_eq!(status.upstream.as_deref(), Some("origin/feature/shiny"));
    assert_eq!((status.ahead, status.behind), (0, 0));

    // Up to date: nothing to do, and that is not a failure.
    let again = quark_git::push(&mine.root).unwrap();
    assert!(again.ok, "{}", again.output);
}

#[test]
fn a_rejected_push_reports_failure_without_an_error() {
    require_git!();
    let sandbox = Sandbox::new();
    let (origin, mine, theirs) = two_clones(&sandbox);
    theirs.write("b.txt", "theirs\n");
    let their_head = theirs.commit_all("their change");
    theirs.git(&["push", "--quiet"]);
    mine.write("c.txt", "mine\n");
    mine.commit_all("my change");

    let result = quark_git::push(&mine.root).unwrap();
    assert!(!result.ok);
    assert!(result.output.contains("rejected"), "{}", result.output);
    assert_eq!(remote_head(&origin, "main"), their_head);
}

#[test]
fn the_first_push_of_a_new_repository_sets_the_upstream() {
    require_git!();
    let sandbox = Sandbox::new();
    let origin = sandbox.bare("origin.git");
    let repo = sandbox.repo("new");
    repo.write("a.txt", "one\n");
    let head = repo.commit_all("initial");

    // No remote at all: say so instead of failing obscurely.
    for result in [
        quark_git::push(&repo.root).unwrap(),
        quark_git::pull(&repo.root).unwrap(),
        quark_git::fetch(&repo.root).unwrap(),
    ] {
        assert!(!result.ok);
        assert!(result.output.contains("no remote"), "{}", result.output);
    }

    repo.git(&["remote", "add", "origin", origin.to_str().unwrap()]);
    let result = quark_git::push(&repo.root).unwrap();
    assert!(result.ok, "{}", result.output);
    assert_eq!(remote_head(&origin, "main"), head);
    assert_eq!(repo.status().upstream.as_deref(), Some("origin/main"));

    // A remote under another name is used when it is the only one.
    let other = sandbox.repo("other-name");
    other.write("a.txt", "one\n");
    let head = other.commit_all("initial");
    let upstream = sandbox.bare("upstream.git");
    other.git(&["remote", "add", "upstream", upstream.to_str().unwrap()]);
    let result = quark_git::push(&other.root).unwrap();
    assert!(result.ok, "{}", result.output);
    assert_eq!(remote_head(&upstream, "main"), head);
    assert_eq!(other.status().upstream.as_deref(), Some("upstream/main"));
}

#[test]
fn an_unreachable_remote_is_a_failed_transfer_not_an_error() {
    require_git!();
    let sandbox = Sandbox::new();
    let repo = sandbox.repo("lonely");
    repo.write("a.txt", "one\n");
    repo.commit_all("initial");
    let missing = sandbox.join("does-not-exist.git");
    repo.git(&["remote", "add", "origin", missing.to_str().unwrap()]);

    for result in [
        quark_git::fetch(&repo.root).unwrap(),
        quark_git::pull(&repo.root).unwrap(),
        quark_git::push(&repo.root).unwrap(),
    ] {
        assert!(!result.ok);
        assert!(!result.output.is_empty());
    }

    // Not in a repository: that is an error.
    assert_eq!(
        quark_git::fetch(sandbox.path()).unwrap_err().kind,
        ErrorKind::NotFound
    );
    assert_eq!(
        quark_git::pull(sandbox.path()).unwrap_err().kind,
        ErrorKind::NotFound
    );
    assert_eq!(
        quark_git::push(sandbox.path()).unwrap_err().kind,
        ErrorKind::NotFound
    );
}

#[test]
fn pushing_a_detached_head_is_left_to_git_to_explain() {
    require_git!();
    let sandbox = Sandbox::new();
    let (_origin, mine, _theirs) = two_clones(&sandbox);
    mine.git(&["checkout", "--quiet", "--detach"]);
    let result = quark_git::push(&mine.root).unwrap();
    assert!(!result.ok);
    assert!(!result.output.is_empty());
}
