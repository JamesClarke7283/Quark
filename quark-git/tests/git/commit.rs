// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! `commit`, `stash` and `stash_pop`.

use std::time::{SystemTime, UNIX_EPOCH};

use quark_protocol::{
    ErrorKind,
    git::{CommitOptions, GitChange::Modified, GitChange::Untracked},
};

use crate::support::{Sandbox, TestRepo, change, require_git};

fn message(message: &str) -> CommitOptions {
    CommitOptions {
        message: message.to_owned(),
        ..CommitOptions::default()
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64
}

fn with_one_commit(sandbox: &Sandbox, name: &str) -> TestRepo {
    let repo = sandbox.repo(name);
    repo.write("a.txt", "one\n");
    repo.commit_all("initial");
    repo
}

#[test]
fn committing_staged_changes_returns_the_new_commit() {
    require_git!();
    let sandbox = Sandbox::new();
    let repo = with_one_commit(&sandbox, "commit");
    let parent = repo.head();
    repo.write("a.txt", "two\n");
    repo.write("unstaged.txt", "left alone\n");
    repo.git(&["add", "a.txt"]);

    let before = now_ms();
    let commit = quark_git::commit(
        &repo.root,
        &message("Change a\n\nA body with\ntwo lines.\n"),
    )
    .unwrap();

    assert_eq!(commit.id, repo.head());
    assert_eq!(commit.id.len(), 40);
    assert!(commit.id.starts_with(&commit.short_id) && commit.short_id.len() >= 7);
    assert_eq!(commit.summary, "Change a");
    assert_eq!(commit.body, "A body with\ntwo lines.");
    assert_eq!(commit.author, "Test User");
    assert_eq!(commit.email, "test@example.com");
    assert_eq!(commit.parents, [parent]);
    assert_eq!(commit.refs, ["main"]);
    assert!(commit.time_ms + 5_000 >= before && commit.time_ms <= now_ms() + 5_000);

    // Only what was staged went in.
    assert_eq!(
        repo.changes(),
        [change("unstaged.txt", None, Some(Untracked))]
    );
    assert_eq!(
        repo.git(&["show", "--format=%B", "--no-patch"]).trim_end(),
        "Change a\n\nA body with\ntwo lines."
    );
}

#[test]
fn the_first_commit_of_a_repository() {
    require_git!();
    let sandbox = Sandbox::new();
    let repo = sandbox.repo("first");
    repo.write("a.txt", "one\n");
    quark_git::stage_all(&repo.root).unwrap();
    let commit = quark_git::commit(&repo.root, &message("Initial commit")).unwrap();
    assert!(commit.parents.is_empty());
    assert_eq!(commit.summary, "Initial commit");
    assert_eq!(commit.body, "");
    assert_eq!(commit.refs, ["main"]);
    assert_eq!(
        repo.status().head.as_deref(),
        Some(commit.short_id.as_str())
    );
}

#[test]
fn messages_are_taken_literally() {
    require_git!();
    let sandbox = Sandbox::new();
    let repo = with_one_commit(&sandbox, "messages");
    for (n, text) in [
        "--amend is not an option here",
        "-m sneaky",
        "# not a comment",
        "Ünïcödé ✓ 日本語",
        "\"quoted\" 'and' $HOME `backticks` %s",
    ]
    .into_iter()
    .enumerate()
    {
        repo.write("a.txt", format!("version {n}\n"));
        repo.git(&["add", "a.txt"]);
        let commit = quark_git::commit(&repo.root, &message(text)).unwrap();
        assert_eq!(commit.summary, text);
    }
    assert_eq!(repo.git(&["rev-list", "--count", "HEAD"]).trim(), "6");
}

#[test]
fn an_empty_message_or_an_empty_index_is_refused() {
    require_git!();
    let sandbox = Sandbox::new();
    let repo = with_one_commit(&sandbox, "refused");
    let head = repo.head();
    repo.write("a.txt", "two\n");

    // Nothing staged.
    let err = quark_git::commit(&repo.root, &message("Change")).unwrap_err();
    assert_eq!(err.kind, ErrorKind::InvalidInput);
    assert!(
        err.message.starts_with("Nothing is staged"),
        "{}",
        err.message
    );

    // No message, whatever is staged.
    repo.git(&["add", "a.txt"]);
    for empty in ["", "   ", "\n\t\n"] {
        let err = quark_git::commit(&repo.root, &message(empty)).unwrap_err();
        assert_eq!(err.kind, ErrorKind::InvalidInput);
        assert!(err.message.contains("commit message"), "{}", err.message);
    }
    assert_eq!(repo.head(), head, "nothing was committed");

    // `all` with a clean work tree.
    repo.git(&["reset", "--quiet", "--hard"]);
    let all = CommitOptions {
        all: true,
        ..message("Everything")
    };
    let err = quark_git::commit(&repo.root, &all).unwrap_err();
    assert_eq!(err.kind, ErrorKind::InvalidInput);
    assert!(
        err.message.contains("no changes to commit"),
        "{}",
        err.message
    );

    // Outside a repository.
    let err = quark_git::commit(sandbox.path(), &message("Nowhere")).unwrap_err();
    assert_eq!(err.kind, ErrorKind::NotFound);
}

#[test]
fn commit_all_stages_tracked_changes_first() {
    require_git!();
    let sandbox = Sandbox::new();
    let repo = with_one_commit(&sandbox, "all");
    repo.write("b.txt", "tracked\n");
    repo.commit_all("add b");
    repo.write("a.txt", "changed\n");
    repo.remove("b.txt");
    repo.write("untracked.txt", "stays untracked\n");

    let all = CommitOptions {
        all: true,
        ..message("Everything tracked")
    };
    let commit = quark_git::commit(&repo.root, &all).unwrap();
    assert_eq!(commit.summary, "Everything tracked");
    assert_eq!(
        repo.changes(),
        [change("untracked.txt", None, Some(Untracked))]
    );
    let files = quark_git::commit_files(&repo.root, &commit.id).unwrap();
    assert_eq!(files.len(), 2);
}

#[test]
fn amending_replaces_the_last_commit() {
    require_git!();
    let sandbox = Sandbox::new();
    let repo = with_one_commit(&sandbox, "amend");
    repo.write("a.txt", "two\n");
    let second = repo.commit_all("Secnd comit");
    let first = repo.git(&["rev-parse", "HEAD~1"]).trim().to_owned();

    // Only the message.
    let amend = CommitOptions {
        amend: true,
        ..message("Second commit")
    };
    let amended = quark_git::commit(&repo.root, &amend).unwrap();
    assert_ne!(amended.id, second);
    assert_eq!(amended.summary, "Second commit");
    assert_eq!(amended.parents, std::slice::from_ref(&first));
    assert_eq!(repo.git(&["rev-list", "--count", "HEAD"]).trim(), "2");

    // With more staged changes folded in.
    repo.write("forgotten.txt", "oops\n");
    repo.git(&["add", "forgotten.txt"]);
    let amended = quark_git::commit(&repo.root, &amend).unwrap();
    assert_eq!(amended.parents, [first]);
    let files = quark_git::commit_files(&repo.root, &amended.id).unwrap();
    let names: Vec<&str> = files.iter().map(|f| f.rel_path.as_str()).collect();
    assert_eq!(names, ["a.txt", "forgotten.txt"]);
    assert!(repo.changes().is_empty());

    // There must be a commit to amend.
    let fresh = sandbox.repo("fresh");
    fresh.write("a.txt", "one\n");
    fresh.git(&["add", "a.txt"]);
    let err = quark_git::commit(&fresh.root, &amend).unwrap_err();
    assert_eq!(err.kind, ErrorKind::InvalidInput);
    assert!(
        err.message.contains("no commit to amend"),
        "{}",
        err.message
    );
}

#[test]
fn sign_off_adds_the_trailer() {
    require_git!();
    let sandbox = Sandbox::new();
    let repo = with_one_commit(&sandbox, "signoff");
    repo.write("a.txt", "two\n");
    repo.git(&["add", "a.txt"]);
    let signed = CommitOptions {
        sign_off: true,
        ..message("Signed change")
    };
    let commit = quark_git::commit(&repo.root, &signed).unwrap();
    assert_eq!(commit.summary, "Signed change");
    assert_eq!(commit.body, "Signed-off-by: Test User <test@example.com>");
}

#[test]
fn a_missing_identity_explains_how_to_set_one() {
    require_git!();
    let sandbox = Sandbox::new();
    let repo = with_one_commit(&sandbox, "anonymous");
    repo.git(&["config", "--unset", "user.name"]);
    repo.git(&["config", "--unset", "user.email"]);
    repo.write("a.txt", "two\n");
    repo.git(&["add", "a.txt"]);
    let head = repo.head();

    let err = quark_git::commit(&repo.root, &message("Who am I")).unwrap_err();
    assert!(
        err.message.contains("git config --global user.name"),
        "{}",
        err.message
    );
    assert!(
        err.message.contains("git config --global user.email"),
        "{}",
        err.message
    );
    assert_eq!(repo.head(), head);

    // Half an identity is not enough either.
    repo.git(&["config", "user.name", "Only A Name"]);
    let err = quark_git::commit(&repo.root, &message("Who am I")).unwrap_err();
    assert!(
        err.message.contains("git config --global user.email"),
        "{}",
        err.message
    );

    repo.git(&["config", "user.email", "name@example.com"]);
    let commit = quark_git::commit(&repo.root, &message("Now I know")).unwrap();
    assert_eq!(
        (commit.author.as_str(), commit.email.as_str()),
        ("Only A Name", "name@example.com")
    );
}

#[cfg(unix)]
#[test]
fn hooks_run_and_their_refusal_is_reported() {
    use std::os::unix::fs::PermissionsExt;
    require_git!();
    let sandbox = Sandbox::new();
    let repo = with_one_commit(&sandbox, "hooks");
    let hook = repo.path(".git/hooks/pre-commit");
    std::fs::write(
        &hook,
        "#!/bin/sh\necho 'lint: trailing whitespace in a.txt' >&2\nexit 1\n",
    )
    .unwrap();
    std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
    repo.write("a.txt", "two \n");
    repo.git(&["add", "a.txt"]);
    let head = repo.head();

    let err = quark_git::commit(&repo.root, &message("Sloppy")).unwrap_err();
    assert_eq!(err.kind, ErrorKind::Other);
    assert_eq!(err.message, "lint: trailing whitespace in a.txt");
    assert_eq!(repo.head(), head);

    // A hook that passes lets the commit through, and may edit the message.
    std::fs::write(&hook, "#!/bin/sh\nexit 0\n").unwrap();
    let commit_msg = repo.path(".git/hooks/commit-msg");
    std::fs::write(
        &commit_msg,
        "#!/bin/sh\nprintf '\\nReviewed-by: Hook\\n' >> \"$1\"\n",
    )
    .unwrap();
    std::fs::set_permissions(&commit_msg, std::fs::Permissions::from_mode(0o755)).unwrap();
    let commit = quark_git::commit(&repo.root, &message("Tidy")).unwrap();
    assert_eq!(commit.summary, "Tidy");
    assert_eq!(commit.body, "Reviewed-by: Hook");
}

#[test]
fn committing_concludes_a_merge() {
    require_git!();
    let sandbox = Sandbox::new();
    let repo = with_one_commit(&sandbox, "merge");
    repo.git(&["checkout", "--quiet", "-b", "topic"]);
    repo.write("a.txt", "theirs\n");
    repo.commit_all("topic");
    let theirs = repo.head();
    repo.git(&["checkout", "--quiet", "main"]);
    repo.write("a.txt", "ours\n");
    repo.commit_all("main");
    let ours = repo.head();
    assert!(!repo.try_git(&["merge", "topic"]).0);

    // Unresolved: Git refuses, and says why.
    let err = quark_git::commit(&repo.root, &message("Merge topic")).unwrap_err();
    assert_eq!(err.kind, ErrorKind::Other);
    assert!(err.message.contains("unmerged"), "{}", err.message);

    // Resolved in favour of our side: nothing differs from HEAD, yet the
    // merge still has to be recorded.
    repo.write("a.txt", "ours\n");
    repo.git(&["add", "a.txt"]);
    let commit = quark_git::commit(&repo.root, &message("Merge topic")).unwrap();
    assert_eq!(commit.parents, [ours, theirs]);
    assert_eq!(repo.status().operation, None);
}

#[test]
fn stash_and_pop() {
    require_git!();
    let sandbox = Sandbox::new();
    let repo = with_one_commit(&sandbox, "stash");

    // Nothing to stash.
    let err = quark_git::stash(&repo.root, None, false).unwrap_err();
    assert_eq!(err.kind, ErrorKind::InvalidInput);
    assert!(
        err.message.contains("no changes to stash"),
        "{}",
        err.message
    );
    // Nothing to pop.
    let err = quark_git::stash_pop(&repo.root).unwrap_err();
    assert_eq!(err.kind, ErrorKind::Other);
    assert!(
        err.message.contains("No stash entries found"),
        "{}",
        err.message
    );

    repo.write("a.txt", "work in progress\n");
    repo.write("new.txt", "untracked\n");

    // Without untracked files they stay where they are.
    quark_git::stash(&repo.root, Some("-m is not an option: wip"), false).unwrap();
    assert_eq!(repo.read("a.txt"), "one\n");
    assert_eq!(repo.changes(), [change("new.txt", None, Some(Untracked))]);
    assert!(
        repo.git(&["stash", "list"])
            .contains("-m is not an option: wip")
    );

    quark_git::stash_pop(&repo.root).unwrap();
    assert_eq!(repo.read("a.txt"), "work in progress\n");
    assert_eq!(repo.git(&["stash", "list"]), "");

    // With untracked files everything goes, and comes back.
    quark_git::stash(&repo.root, None, true).unwrap();
    assert!(repo.changes().is_empty());
    assert!(!repo.exists("new.txt"));
    quark_git::stash_pop(&repo.root).unwrap();
    assert_eq!(
        repo.changes(),
        [
            change("a.txt", None, Some(Modified)),
            change("new.txt", None, Some(Untracked))
        ]
    );

    // A pop that conflicts fails and keeps the stash.
    quark_git::stash(&repo.root, None, false).unwrap();
    repo.write("a.txt", "something else\n");
    repo.commit_all("diverge");
    let err = quark_git::stash_pop(&repo.root).unwrap_err();
    assert_eq!(err.kind, ErrorKind::Other);
    assert!(!repo.git(&["stash", "list"]).is_empty());
}
