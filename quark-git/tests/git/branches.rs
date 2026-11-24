// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! `branches`, `checkout`, `create_branch` and `delete_branch`.

use quark_protocol::{ErrorKind, git::GitBranch};

use crate::support::{Sandbox, TestRepo, require_git};

/// Branches as `(name, is_current, is_remote, upstream)`.
fn listing(repo: &TestRepo) -> Vec<(String, bool, bool, Option<String>)> {
    quark_git::branches(&repo.root)
        .unwrap()
        .into_iter()
        .map(|b: GitBranch| (b.name, b.is_current, b.is_remote, b.upstream))
        .collect()
}

fn local(
    name: &str,
    current: bool,
    upstream: Option<&str>,
) -> (String, bool, bool, Option<String>) {
    (name.to_owned(), current, false, upstream.map(str::to_owned))
}

fn remote(name: &str) -> (String, bool, bool, Option<String>) {
    (name.to_owned(), false, true, None)
}

/// A work repository with one commit, pushed to a bare `origin` that also
/// has the branches `feature/login` and `release`.
fn with_origin(sandbox: &Sandbox) -> TestRepo {
    let origin = sandbox.bare("origin.git");
    let seed = sandbox.repo("seed");
    seed.write("a.txt", "one\n");
    seed.commit_all("initial");
    seed.git(&["remote", "add", "origin", origin.to_str().unwrap()]);
    seed.git(&["push", "--quiet", "--set-upstream", "origin", "main"]);
    for branch in ["feature/login", "release"] {
        seed.git(&["checkout", "--quiet", "-b", branch]);
        seed.write("a.txt", format!("{branch}\n"));
        seed.commit_all(branch);
        seed.git(&["push", "--quiet", "origin", branch]);
    }
    sandbox.clone_of(&origin, "work")
}

#[test]
fn branches_are_listed_current_first_then_remotes() {
    require_git!();
    let sandbox = Sandbox::new();
    let repo = with_origin(&sandbox);
    repo.git(&["branch", "zebra"]);
    repo.git(&["branch", "alpha"]);
    repo.git(&["checkout", "--quiet", "-b", "middle"]);

    assert_eq!(
        listing(&repo),
        [
            local("middle", true, None),
            local("alpha", false, None),
            local("main", false, Some("origin/main")),
            local("zebra", false, None),
            remote("origin/feature/login"),
            remote("origin/main"),
            remote("origin/release"),
        ]
    );
    let branches = quark_git::branches(&repo.root).unwrap();
    let head = repo.head();
    assert!(head.starts_with(branches[0].head.as_deref().unwrap()));
    assert!(branches.iter().all(|branch| branch.head.is_some()));

    // From a sub-directory, and with a detached HEAD: no current branch.
    repo.git(&["checkout", "--quiet", "--detach"]);
    assert!(listing(&repo).iter().all(|branch| !branch.1));
}

#[test]
fn a_repository_without_commits_lists_its_unborn_branch() {
    require_git!();
    let sandbox = Sandbox::new();
    let repo = sandbox.repo("fresh");
    let branches = quark_git::branches(&repo.root).unwrap();
    assert_eq!(branches.len(), 1);
    assert_eq!(branches[0].name, "main");
    assert!(branches[0].is_current && !branches[0].is_remote);
    assert_eq!(branches[0].head, None);

    assert_eq!(
        quark_git::branches(sandbox.path()).unwrap_err().kind,
        ErrorKind::NotFound
    );
}

#[test]
fn creating_and_switching_branches() {
    require_git!();
    let sandbox = Sandbox::new();
    let repo = with_origin(&sandbox);

    quark_git::create_branch(&repo.root, "topic", false).unwrap();
    assert_eq!(repo.status().branch.as_deref(), Some("main"));
    assert!(listing(&repo).contains(&local("topic", false, None)));

    quark_git::create_branch(&repo.root, "feature/new-thing", true).unwrap();
    assert_eq!(repo.status().branch.as_deref(), Some("feature/new-thing"));

    quark_git::checkout(&repo.root, "topic").unwrap();
    assert_eq!(repo.status().branch.as_deref(), Some("topic"));
    quark_git::checkout(&repo.path("a.txt"), "main").unwrap();
    assert_eq!(repo.status().branch.as_deref(), Some("main"));

    // Names Git does not accept, or that already exist.
    for bad in [
        "",
        "  ",
        "-x",
        "--force",
        "has space",
        "double..dot",
        "topic",
    ] {
        let err = quark_git::create_branch(&repo.root, bad, false).unwrap_err();
        assert!(
            matches!(err.kind, ErrorKind::InvalidInput | ErrorKind::Other),
            "{bad:?}: {}",
            err.message
        );
    }
    assert_eq!(
        quark_git::create_branch(&repo.root, "-x", true)
            .unwrap_err()
            .kind,
        ErrorKind::InvalidInput
    );
    let err = quark_git::checkout(&repo.root, "no-such-branch").unwrap_err();
    assert_eq!(err.kind, ErrorKind::Other);
    assert!(err.message.contains("no-such-branch"), "{}", err.message);
    assert_eq!(repo.status().branch.as_deref(), Some("main"));
}

#[test]
fn checking_out_a_remote_branch_creates_a_tracking_branch() {
    require_git!();
    let sandbox = Sandbox::new();
    let repo = with_origin(&sandbox);

    quark_git::checkout(&repo.root, "origin/feature/login").unwrap();
    let status = repo.status();
    assert_eq!(status.branch.as_deref(), Some("feature/login"));
    assert_eq!(status.upstream.as_deref(), Some("origin/feature/login"));
    assert_eq!(repo.read("a.txt"), "feature/login\n");
    assert!(listing(&repo).contains(&local("feature/login", true, Some("origin/feature/login"))));

    // Asking again, from another branch, switches to the local branch that
    // now exists instead of failing.
    quark_git::checkout(&repo.root, "main").unwrap();
    repo.write("local-only.txt", "kept\n");
    quark_git::checkout(&repo.root, "origin/feature/login").unwrap();
    assert_eq!(repo.status().branch.as_deref(), Some("feature/login"));
    assert!(
        repo.exists("local-only.txt"),
        "untracked files travel along"
    );

    // A tag or a commit id detaches HEAD.
    repo.git(&["tag", "v1.0", "origin/release"]);
    quark_git::checkout(&repo.root, "v1.0").unwrap();
    let status = repo.status();
    assert_eq!(status.branch, None);
    assert_eq!(repo.read("a.txt"), "release\n");
}

#[test]
fn a_checkout_that_would_lose_changes_is_refused() {
    require_git!();
    let sandbox = Sandbox::new();
    let repo = with_origin(&sandbox);
    repo.write("a.txt", "precious local edit\n");
    let err = quark_git::checkout(&repo.root, "origin/release").unwrap_err();
    assert_eq!(err.kind, ErrorKind::Other);
    assert!(
        err.message.contains("would be overwritten"),
        "{}",
        err.message
    );
    assert_eq!(repo.read("a.txt"), "precious local edit\n");
    assert_eq!(repo.status().branch.as_deref(), Some("main"));
}

#[test]
fn deleting_branches() {
    require_git!();
    let sandbox = Sandbox::new();
    let repo = with_origin(&sandbox);
    repo.git(&["branch", "merged"]);
    repo.git(&["checkout", "--quiet", "-b", "unmerged"]);
    repo.write("a.txt", "work nobody has\n");
    repo.commit_all("unmerged work");
    repo.git(&["checkout", "--quiet", "main"]);

    quark_git::delete_branch(&repo.root, "merged", false).unwrap();
    assert!(!listing(&repo).iter().any(|branch| branch.0 == "merged"));

    // Unmerged work needs force.
    let err = quark_git::delete_branch(&repo.root, "unmerged", false).unwrap_err();
    assert_eq!(err.kind, ErrorKind::Other);
    assert!(err.message.contains("not fully merged"), "{}", err.message);
    quark_git::delete_branch(&repo.root, "unmerged", true).unwrap();
    assert!(!listing(&repo).iter().any(|branch| branch.0 == "unmerged"));

    // The branch that is checked out cannot go.
    let err = quark_git::delete_branch(&repo.root, "main", true).unwrap_err();
    assert_eq!(err.kind, ErrorKind::Other);
    assert_eq!(repo.status().branch.as_deref(), Some("main"));

    // A remote-tracking branch is only forgotten locally.
    quark_git::delete_branch(&repo.root, "origin/release", false).unwrap();
    assert!(!listing(&repo).contains(&remote("origin/release")));
    let on_remote = repo.git(&["ls-remote", "--heads", "origin", "release"]);
    assert!(
        on_remote.contains("refs/heads/release"),
        "still on the remote: {on_remote}"
    );

    for bad in ["", "-D", "missing"] {
        assert!(
            quark_git::delete_branch(&repo.root, bad, false).is_err(),
            "{bad:?}"
        );
    }
}

#[test]
fn a_branch_can_be_created_before_the_first_commit() {
    require_git!();
    let sandbox = Sandbox::new();
    let repo = sandbox.repo("fresh");
    quark_git::create_branch(&repo.root, "develop", true).unwrap();
    assert_eq!(repo.status().branch.as_deref(), Some("develop"));
    // Without switching there is nothing for the new branch to point at.
    assert!(quark_git::create_branch(&repo.root, "other", false).is_err());
}
