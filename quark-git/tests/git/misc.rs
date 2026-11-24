// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! `init`, `git_version`, behaviour outside repositories, and speed.

use std::{
    path::PathBuf,
    time::{Duration, Instant},
};

use quark_protocol::{
    ErrorKind,
    git::{CommitOptions, DiffTarget, GitChange},
};

use crate::support::{Sandbox, require_git};

#[test]
fn the_git_version_is_reported() {
    require_git!();
    let version = quark_git::git_version().expect("git is installed");
    assert!(
        version.chars().next().unwrap().is_ascii_digit(),
        "{version}"
    );
    assert!(version.contains('.'), "{version}");
    assert!(!version.contains("git version"), "{version}");
}

#[test]
fn init_creates_a_repository() {
    require_git!();
    let sandbox = Sandbox::new();
    let dir = sandbox.join("brand/new project");
    assert!(quark_git::repo_root(&dir).is_none());

    quark_git::init(&dir).unwrap();
    let status = quark_git::status(&dir).unwrap();
    assert!(status.is_repo);
    assert_eq!(status.root, dir.to_string_lossy());
    assert_eq!(status.branch.as_deref(), Some("main"));
    assert_eq!(
        quark_git::repo_root(&dir.join("deeper/file.txt")).unwrap(),
        dir
    );

    // Again: harmless, and existing work is untouched.
    std::fs::write(dir.join("a.txt"), "one\n").unwrap();
    quark_git::init(&dir).unwrap();
    assert_eq!(quark_git::status(&dir).unwrap().files.len(), 1);
}

#[test]
fn everything_behaves_outside_a_repository() {
    require_git!();
    let sandbox = Sandbox::new();
    let dir = sandbox.path().to_path_buf();
    let file = dir.join("plain.txt");
    std::fs::write(&file, "just a file\n").unwrap();
    let files = [file.clone()];

    // Reads that have a natural "nothing" answer give it.
    assert!(!quark_git::status(&file).unwrap().is_repo);
    assert_eq!(quark_git::repo_root(&file), None);
    assert_eq!(quark_git::base_text(&file).unwrap(), None);
    assert!(
        quark_git::line_changes(&file, "edited\n")
            .unwrap()
            .is_empty()
    );

    // Everything else says that there is no repository.
    let not_found = [
        quark_git::diff_file(&file, DiffTarget::Head).map(drop),
        quark_git::diff_commit_file(&dir, "HEAD", "plain.txt").map(drop),
        quark_git::commit_files(&dir, "HEAD").map(drop),
        quark_git::stage(&dir, &files),
        quark_git::unstage(&dir, &files),
        quark_git::stage_all(&dir),
        quark_git::unstage_all(&dir),
        quark_git::discard(&dir, &files, false),
        quark_git::commit(
            &dir,
            &CommitOptions {
                message: "x".into(),
                ..Default::default()
            },
        )
        .map(drop),
        quark_git::branches(&dir).map(drop),
        quark_git::checkout(&dir, "main"),
        quark_git::create_branch(&dir, "topic", true),
        quark_git::delete_branch(&dir, "topic", false),
        quark_git::log(&dir, 0, 10, None).map(drop),
        quark_git::blame(&file).map(drop),
        quark_git::stash(&dir, None, false),
        quark_git::stash_pop(&dir),
        quark_git::fetch(&dir).map(drop),
        quark_git::pull(&dir).map(drop),
        quark_git::push(&dir).map(drop),
    ];
    for (index, result) in not_found.into_iter().enumerate() {
        let err = result.expect_err("no repository here");
        assert_eq!(
            err.kind,
            ErrorKind::NotFound,
            "call {index}: {}",
            err.message
        );
        assert!(
            err.message.contains("not inside a Git repository"),
            "call {index}: {}",
            err.message
        );
    }
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "just a file\n");
}

#[test]
fn a_bare_repository_has_no_work_tree_to_show() {
    require_git!();
    let sandbox = Sandbox::new();
    let bare = sandbox.bare("store.git");
    assert!(!quark_git::status(&bare).unwrap().is_repo);
    assert_eq!(quark_git::repo_root(&bare), None);
    assert_eq!(
        quark_git::log(&bare, 0, 10, None).unwrap_err().kind,
        ErrorKind::NotFound
    );
}

#[test]
fn status_of_a_few_thousand_files_takes_milliseconds() {
    require_git!();
    let sandbox = Sandbox::new();
    let repo = sandbox.repo("big");
    let rel_paths: Vec<String> = (0..4000)
        .map(|n| format!("module{:02}/part{}/file{n}.rs", n % 40, n % 7))
        .collect();
    for (n, rel_path) in rel_paths.iter().enumerate() {
        repo.write(
            rel_path,
            format!("// file {n}\nfn item_{n}() -> usize {{\n    {n}\n}}\n"),
        );
    }
    repo.write(".gitignore", "target/\n");
    repo.commit_all("a mid-sized project");
    for n in 0..300 {
        repo.write(&format!("target/debug/artifact{n}.o"), "ignored\n");
    }

    // Clean.
    let mut best = Duration::MAX;
    for _ in 0..5 {
        let started = Instant::now();
        let status = quark_git::status(&repo.root).unwrap();
        best = best.min(started.elapsed());
        assert!(status.files.is_empty());
    }
    eprintln!("status of 4000 clean files: {best:?}");
    assert!(best < Duration::from_millis(1000), "status took {best:?}");

    // With changes of every kind spread over the tree.
    for n in (0..4000).step_by(100) {
        repo.write(&rel_paths[n], "// changed\n");
    }
    for n in (50..4000).step_by(400) {
        repo.remove(&rel_paths[n]);
    }
    for n in 0..20 {
        repo.write(&format!("module{n:02}/new{n}.rs"), "// new\n");
    }
    repo.write("brand-new/dir/file.rs", "// new\n");
    let staged: Vec<PathBuf> = (0..4000)
        .step_by(200)
        .map(|n| repo.path(&rel_paths[n]))
        .collect();
    quark_git::stage(&repo.root, &staged).unwrap();

    let mut best = Duration::MAX;
    let mut files = Vec::new();
    for _ in 0..5 {
        let started = Instant::now();
        let status = quark_git::status(&repo.path("module03/part3")).unwrap();
        best = best.min(started.elapsed());
        files = status.files;
    }
    eprintln!(
        "status of 4000 files with {} changes: {best:?}",
        files.len()
    );
    assert!(best < Duration::from_millis(1000), "status took {best:?}");
    assert_eq!(files.len(), 40 + 10 + 20 + 1);
    assert_eq!(
        files
            .iter()
            .filter(|f| f.staged == Some(GitChange::Modified))
            .count(),
        20
    );
    assert_eq!(
        files
            .iter()
            .filter(|f| f.unstaged == Some(GitChange::Deleted))
            .count(),
        10
    );
    assert_eq!(
        files
            .iter()
            .filter(|f| f.unstaged == Some(GitChange::Untracked))
            .count(),
        21
    );

    // The gutter baseline and a file diff are cheap too.
    let started = Instant::now();
    for n in (0..4000).step_by(100) {
        let path = repo.path(&rel_paths[n]);
        quark_git::line_changes(&path, "// changed\nmore\n").unwrap();
        quark_git::diff_file(&path, DiffTarget::Head).unwrap();
    }
    let elapsed = started.elapsed();
    eprintln!("40 gutter updates and 40 file diffs: {elapsed:?}");
    assert!(elapsed < Duration::from_secs(4), "took {elapsed:?}");
}
