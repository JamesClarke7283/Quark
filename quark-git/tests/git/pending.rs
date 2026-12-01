// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! `pending_changes`: what a commit made now would record, as text.

use quark_protocol::ErrorKind;

use crate::support::{Sandbox, require_git};

#[test]
fn the_staged_changes_are_what_a_commit_would_record() {
    require_git!();
    let sandbox = Sandbox::new();
    let repo = sandbox.repo("staged");
    repo.write("src/lib.rs", "pub fn one() -> u32 {\n    1\n}\n");
    repo.write("notes.txt", "first\n");
    repo.commit_all("Add the library");
    repo.write("src/lib.rs", "pub fn one() -> u32 {\n    2\n}\n");
    repo.write("notes.txt", "first\nsecond\n");
    repo.write("new.txt", "fresh\n");
    repo.git(&["add", "src/lib.rs", "new.txt"]);

    let pending = quark_git::pending_changes(repo.path("").as_path(), 20_000).unwrap();
    assert!(pending.staged);
    assert_eq!(pending.files, ["A new.txt", "M src/lib.rs"]);
    assert!(
        pending
            .diff
            .contains("--- a/src/lib.rs\n+++ b/src/lib.rs\n@@"),
        "{}",
        pending.diff
    );
    assert!(
        pending.diff.contains("-    1\n+    2\n"),
        "{}",
        pending.diff
    );
    assert!(pending.diff.contains("+fresh\n"), "{}", pending.diff);
    // What is not staged is not part of the commit.
    assert!(!pending.diff.contains("second"), "{}", pending.diff);
    assert!(!pending.truncated);
    assert_eq!(pending.recent, ["Add the library"]);
    assert!(pending.branch.is_some());
}

#[test]
fn with_nothing_staged_it_is_every_change_to_a_tracked_file() {
    require_git!();
    let sandbox = Sandbox::new();
    let repo = sandbox.repo("all");
    repo.write("a.txt", "one\n");
    repo.write("gone.txt", "bye\n");
    repo.commit_all("Start");
    repo.write("a.txt", "one\ntwo\n");
    repo.remove("gone.txt");
    repo.write("untracked.txt", "not yet\n");

    let pending = quark_git::pending_changes(repo.path("").as_path(), 20_000).unwrap();
    assert!(!pending.staged);
    assert_eq!(pending.files, ["M a.txt", "D gone.txt"]);
    assert!(pending.diff.contains("+two\n"), "{}", pending.diff);
    assert!(pending.diff.contains("-bye\n"), "{}", pending.diff);
    assert!(!pending.diff.contains("not yet"), "{}", pending.diff);

    // Nothing changed: nothing to describe, and no error either.
    repo.git(&["checkout", "--", "."]);
    repo.remove("untracked.txt");
    let clean = quark_git::pending_changes(repo.path("").as_path(), 20_000).unwrap();
    assert!(clean.files.is_empty() && clean.diff.is_empty());
}

#[test]
fn long_and_generated_changes_are_named_but_not_spelt_out() {
    require_git!();
    let sandbox = Sandbox::new();
    let repo = sandbox.repo("long");
    repo.write("Cargo.lock", "version = 3\n");
    repo.write("big.txt", "start\n");
    repo.write("small.txt", "start\n");
    repo.commit_all("Start");
    let many: String = (0..2_000).map(|n| format!("line number {n}\n")).collect();
    repo.write("big.txt", &many);
    repo.write("Cargo.lock", "version = 4\n# a thousand packages\n");
    repo.write("small.txt", "start\nand more\n");
    repo.git(&["add", "-A"]);

    let pending = quark_git::pending_changes(repo.path("").as_path(), 4_000).unwrap();
    assert_eq!(pending.files, ["M Cargo.lock", "M big.txt", "M small.txt"]);
    assert!(pending.truncated);
    assert!(
        pending
            .diff
            .contains("# Cargo.lock: generated file, lines left out\n"),
        "{}",
        pending.diff
    );
    assert!(!pending.diff.contains("a thousand packages"));
    assert!(
        pending.diff.contains("more lines of this file)"),
        "{}",
        pending.diff
    );
    // The long file does not crowd the short one out.
    assert!(pending.diff.contains("+and more\n"), "{}", pending.diff);
    assert!(pending.diff.len() < 8_000, "{}", pending.diff.len());
}

#[test]
fn a_folder_that_is_no_repository_has_no_commit_to_describe() {
    let sandbox = Sandbox::new();
    let plain = sandbox.join("plain");
    std::fs::create_dir_all(&plain).unwrap();
    let error = quark_git::pending_changes(&plain, 1_000).unwrap_err();
    assert_eq!(error.kind, ErrorKind::InvalidInput, "{error}");
}
