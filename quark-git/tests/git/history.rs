// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! `log` and `blame`.

use std::path::Path;

use quark_protocol::{ErrorKind, git::GitCommit};

use crate::support::{Sandbox, TestRepo, require_git};

fn summaries(commits: &[GitCommit]) -> Vec<&str> {
    commits
        .iter()
        .map(|commit| commit.summary.as_str())
        .collect()
}

fn log(repo: &TestRepo, skip: usize, limit: usize) -> Vec<GitCommit> {
    quark_git::log(&repo.root, skip, limit, None).unwrap()
}

#[test]
fn history_is_newest_first_and_pages() {
    require_git!();
    let sandbox = Sandbox::new();
    let repo = sandbox.repo("log");
    assert!(log(&repo, 0, 10).is_empty(), "no commits yet");

    let mut ids = Vec::new();
    for n in 1..=7 {
        repo.write("file.txt", format!("version {n}\n"));
        ids.push(repo.commit_all(&format!("commit {n}")));
    }

    let all = log(&repo, 0, 100);
    assert_eq!(
        summaries(&all),
        [
            "commit 7", "commit 6", "commit 5", "commit 4", "commit 3", "commit 2", "commit 1"
        ]
    );
    let newest = &all[0];
    assert_eq!(newest.id, ids[6]);
    assert!(newest.id.starts_with(&newest.short_id));
    assert_eq!(newest.parents, [ids[5].clone()]);
    assert_eq!(newest.author, "Test User");
    assert_eq!(newest.email, "test@example.com");
    assert_eq!(newest.body, "");
    assert!(all[6].parents.is_empty());
    // The helper's clock moves forward in whole minutes.
    let step = all[0].time_ms - all[1].time_ms;
    assert!(step >= 60_000 && step.is_multiple_of(60_000), "{step}");

    assert_eq!(
        summaries(&log(&repo, 0, 3)),
        ["commit 7", "commit 6", "commit 5"]
    );
    assert_eq!(
        summaries(&log(&repo, 3, 3)),
        ["commit 4", "commit 3", "commit 2"]
    );
    assert_eq!(summaries(&log(&repo, 6, 3)), ["commit 1"]);
    assert!(log(&repo, 7, 3).is_empty());
    assert!(log(&repo, 0, 0).is_empty());

    // From anywhere inside the repository.
    let from_file = quark_git::log(&repo.path("file.txt"), 0, 2, None).unwrap();
    assert_eq!(summaries(&from_file), ["commit 7", "commit 6"]);
    assert_eq!(
        quark_git::log(sandbox.path(), 0, 10, None)
            .unwrap_err()
            .kind,
        ErrorKind::NotFound
    );
}

#[test]
fn messages_are_split_into_summary_and_body() {
    require_git!();
    let sandbox = Sandbox::new();
    let repo = sandbox.repo("messages");
    repo.write("a.txt", "one\n");
    repo.git(&["add", "a.txt"]);
    repo.git(&[
        "commit",
        "--quiet",
        "-m",
        "Add the first file",
        "-m",
        "It has one line.\n\nMore lines are\nto follow.",
        "-m",
        "Refs: #42",
    ]);
    let commit = &log(&repo, 0, 1)[0];
    assert_eq!(commit.summary, "Add the first file");
    assert_eq!(
        commit.body,
        "It has one line.\n\nMore lines are\nto follow.\n\nRefs: #42"
    );
}

#[test]
fn history_can_be_restricted_to_a_path() {
    require_git!();
    let sandbox = Sandbox::new();
    let repo = sandbox.repo("paths");
    repo.write("a.txt", "a1\n");
    repo.write("docs/guide.txt", "g1\n");
    repo.commit_all("add both");
    repo.write("a.txt", "a2\n");
    repo.commit_all("change a");
    repo.write("docs/guide.txt", "g2\n");
    repo.commit_all("change guide");
    repo.write("docs/extra.txt", "e1\n");
    repo.commit_all("add extra");
    repo.write("a.txt", "a3\n");
    repo.write("docs/guide.txt", "g3\n");
    repo.commit_all("change both");
    repo.git(&["rm", "--quiet", "a.txt"]);
    repo.commit("remove a");

    let for_path = |path: &Path, skip, limit| {
        let commits = quark_git::log(&repo.root, skip, limit, Some(path)).unwrap();
        commits
            .into_iter()
            .map(|commit| commit.summary)
            .collect::<Vec<_>>()
    };

    // Absolute and repository-relative paths, files that exist and one that
    // was deleted.
    assert_eq!(
        for_path(&repo.path("a.txt"), 0, 100),
        ["remove a", "change both", "change a", "add both"]
    );
    assert_eq!(
        for_path(Path::new("docs/guide.txt"), 0, 100),
        ["change both", "change guide", "add both"]
    );
    // A directory: every commit that changed something below it.
    assert_eq!(
        for_path(&repo.path("docs"), 0, 100),
        ["change both", "add extra", "change guide", "add both"]
    );
    // Paging counts matching commits only.
    assert_eq!(
        for_path(&repo.path("a.txt"), 1, 2),
        ["change both", "change a"]
    );
    assert_eq!(for_path(&repo.path("a.txt"), 3, 2), ["add both"]);
    // Unknown paths have no history; the root has all of it.
    assert!(for_path(Path::new("never/was.txt"), 0, 100).is_empty());
    assert_eq!(for_path(&repo.root, 0, 100).len(), 6);
}

#[test]
fn a_merge_that_only_took_one_side_did_not_change_the_file() {
    require_git!();
    let sandbox = Sandbox::new();
    let repo = sandbox.repo("merges");
    repo.write("a.txt", "a1\n");
    repo.write("b.txt", "b1\n");
    repo.commit_all("base");
    repo.git(&["checkout", "--quiet", "-b", "topic"]);
    repo.write("a.txt", "a2\n");
    repo.commit_all("topic changes a");
    repo.git(&["checkout", "--quiet", "main"]);
    repo.write("b.txt", "b2\n");
    repo.commit_all("main changes b");
    repo.git(&["merge", "--quiet", "--no-ff", "-m", "merge topic", "topic"]);

    let all = log(&repo, 0, 10);
    assert_eq!(all[0].summary, "merge topic");
    assert_eq!(all[0].parents.len(), 2);
    assert_eq!(all.len(), 4);

    let for_a = quark_git::log(&repo.root, 0, 10, Some(Path::new("a.txt"))).unwrap();
    assert_eq!(summaries(&for_a), ["topic changes a", "base"]);
    let for_b = quark_git::log(&repo.root, 0, 10, Some(Path::new("b.txt"))).unwrap();
    assert_eq!(summaries(&for_b), ["main changes b", "base"]);
}

#[test]
fn commits_carry_the_names_pointing_at_them() {
    require_git!();
    let sandbox = Sandbox::new();
    let origin = sandbox.bare("origin.git");
    let repo = sandbox.repo("refs");
    repo.write("a.txt", "one\n");
    let first = repo.commit_all("first");
    repo.git(&["tag", "v0.1"]);
    repo.write("a.txt", "two\n");
    repo.commit_all("second");
    repo.git(&["tag", "--annotate", "-m", "the release", "v1.0"]);
    repo.git(&["branch", "also-here"]);
    repo.git(&["remote", "add", "origin", origin.to_str().unwrap()]);
    repo.git(&["push", "--quiet", "--set-upstream", "origin", "main"]);
    repo.write("a.txt", "three\n");
    repo.commit_all("third");

    let commits = log(&repo, 0, 10);
    assert_eq!(summaries(&commits), ["third", "second", "first"]);
    assert_eq!(commits[0].refs, ["main"]);
    // Local branches, then remote ones, then tags (annotated ones resolved
    // to the commit they tag).
    assert_eq!(commits[1].refs, ["also-here", "origin/main", "v1.0"]);
    assert_eq!(commits[2].refs, ["v0.1"]);

    // The current branch leads, and a detached HEAD is named as such.
    repo.git(&["branch", "aaa-first-by-name"]);
    assert_eq!(log(&repo, 0, 1)[0].refs, ["main", "aaa-first-by-name"]);
    repo.git(&["checkout", "--quiet", &first]);
    let detached = log(&repo, 0, 10);
    assert_eq!(summaries(&detached), ["first"]);
    assert_eq!(detached[0].refs, ["HEAD", "v0.1"]);
}

/// Blame as `(line, summary)`.
fn blamed(repo: &TestRepo, rel_path: &str) -> Vec<(u32, String)> {
    quark_git::blame(&repo.path(rel_path))
        .unwrap()
        .into_iter()
        .map(|line| (line.line, line.summary))
        .collect()
}

#[test]
fn blame_names_the_commit_behind_every_line() {
    require_git!();
    let sandbox = Sandbox::new();
    let repo = sandbox.repo("blame");
    repo.write(
        "poem.txt",
        "roses are red\nviolets are blue\nsugar is sweet\n",
    );
    let first = repo.commit_all("first draft");
    repo.write(
        "poem.txt",
        "roses are red\nviolets are violet\nsugar is sweet\nand so are you\n",
    );
    let second = repo.commit_all("fix the colour, add an ending");
    repo.write(
        "poem.txt",
        "a poem\nroses are red\nviolets are violet\nsugar is sweet\nand so are you\n",
    );
    let third = repo.commit_all("add a title");

    let lines = quark_git::blame(&repo.path("poem.txt")).unwrap();
    let owners: Vec<(u32, &str)> = lines.iter().map(|l| (l.line, l.commit.as_str())).collect();
    assert_eq!(
        owners,
        [
            (0, third.as_str()),
            (1, first.as_str()),
            (2, second.as_str()),
            (3, first.as_str()),
            (4, second.as_str()),
        ]
    );
    assert_eq!(lines[0].summary, "add a title");
    assert_eq!(lines[0].author, "Test User");
    assert_eq!(lines[1].summary, "first draft");
    // Author dates, in the order the commits were made.
    assert!(lines[0].time_ms > lines[2].time_ms && lines[2].time_ms > lines[1].time_ms);
    assert_eq!(lines[1].time_ms % 60_000, 1_700_000_000_000 % 60_000);
}

#[test]
fn blame_follows_the_file_on_disk() {
    require_git!();
    let sandbox = Sandbox::new();
    let repo = sandbox.repo("blame-dirty");
    repo.write("list.txt", "one\ntwo\nthree\nfour\n");
    let commit = repo.commit_all("the list");

    // Edited but not committed: untouched lines keep their commit, the rest
    // is not committed yet.
    repo.write("list.txt", "zero\none\nTWO\nthree\nfour\nfive\n");
    let lines = quark_git::blame(&repo.path("list.txt")).unwrap();
    assert_eq!(lines.len(), 6);
    let zero = "0".repeat(40);
    let owners: Vec<&str> = lines.iter().map(|l| l.commit.as_str()).collect();
    assert_eq!(
        owners,
        [&zero, &commit, &zero, &commit, &commit, &zero].map(String::as_str)
    );
    assert_eq!(lines[0].author, "Not committed yet");
    assert_eq!(lines[0].summary, "Uncommitted changes");
    assert!(lines[0].time_ms > lines[1].time_ms);
    assert_eq!(lines[1].summary, "the list");

    // Staging does not make a line committed.
    repo.git(&["add", "list.txt"]);
    assert_eq!(
        quark_git::blame(&repo.path("list.txt")).unwrap()[0].commit,
        zero
    );

    // A file that was never committed is uncommitted from top to bottom.
    repo.write("new.txt", "a\nb\n");
    assert_eq!(
        blamed(&repo, "new.txt"),
        [
            (0, "Uncommitted changes".to_owned()),
            (1, "Uncommitted changes".to_owned())
        ]
    );

    // Deleted from disk: the committed version is what there is to show.
    repo.git(&["reset", "--quiet", "--hard"]);
    repo.remove("list.txt");
    assert_eq!(quark_git::blame(&repo.path("list.txt")).unwrap().len(), 4);
}

#[test]
fn blame_follows_renames() {
    require_git!();
    let sandbox = Sandbox::new();
    let repo = sandbox.repo("blame-rename");
    repo.write("old-name.txt", "alpha\nbeta\ngamma\ndelta\nepsilon\n");
    let first = repo.commit_all("write the alphabet");
    repo.git(&["mv", "old-name.txt", "new-name.txt"]);
    repo.commit("rename the file");
    repo.write("new-name.txt", "alpha\nbeta\nGAMMA\ndelta\nepsilon\n");
    let third = repo.commit_all("shout gamma");

    let lines = quark_git::blame(&repo.path("new-name.txt")).unwrap();
    let owners: Vec<&str> = lines.iter().map(|l| l.commit.as_str()).collect();
    assert_eq!(
        owners,
        [&first, &first, &third, &first, &first].map(String::as_str)
    );
}

#[test]
fn blame_needs_a_text_file_in_a_repository() {
    require_git!();
    let sandbox = Sandbox::new();
    let outside = sandbox.join("outside.txt");
    std::fs::write(&outside, "text\n").unwrap();
    assert_eq!(
        quark_git::blame(&outside).unwrap_err().kind,
        ErrorKind::NotFound
    );

    let repo = sandbox.repo("blame-errors");
    repo.write("dir/file.txt", "x\n");
    repo.write("image.bin", [0u8, 1, 2, 3]);
    repo.commit_all("initial");
    assert_eq!(
        quark_git::blame(&repo.path("dir")).unwrap_err().kind,
        ErrorKind::InvalidInput
    );
    assert_eq!(
        quark_git::blame(&repo.path("image.bin")).unwrap_err().kind,
        ErrorKind::NotText
    );
    // Neither tracked nor on disk: nothing to blame, nothing to complain
    // about.
    assert!(
        quark_git::blame(&repo.path("ghost.txt"))
            .unwrap()
            .is_empty()
    );
    // Before the first commit everything is uncommitted.
    let fresh = sandbox.repo("fresh");
    fresh.write("a.txt", "one\n");
    assert_eq!(
        blamed(&fresh, "a.txt"),
        [(0, "Uncommitted changes".to_owned())]
    );
}
