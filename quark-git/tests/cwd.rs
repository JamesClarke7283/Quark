// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! Answers must not depend on the directory Quark happens to run in.
//!
//! Git commands are relative to the current directory by default: run inside
//! `src/`, `git status` and friends look at `src/` first. Quark is told which
//! repository it is asked about and always answers for all of it. This is a
//! test binary of its own because the current directory belongs to the whole
//! process and must not change under other tests.

#[path = "git/support.rs"]
mod support;

use quark_protocol::git::{
    CommitOptions, DiffTarget,
    GitChange::{Deleted, Modified, Renamed, Untracked},
};
use support::{Sandbox, change, require_git};

/// Restores the current directory when dropped, so that it is never left
/// pointing into a directory that is about to be deleted.
struct CurrentDir(std::path::PathBuf);

impl CurrentDir {
    fn change_to(dir: &std::path::Path) -> Self {
        let previous = std::env::current_dir().expect("the current directory");
        std::env::set_current_dir(dir).expect("change the current directory");
        Self(previous)
    }
}

impl Drop for CurrentDir {
    fn drop(&mut self) {
        let _ = std::env::set_current_dir(&self.0);
    }
}

#[test]
fn the_current_directory_does_not_narrow_the_view() {
    require_git!();
    let sandbox = Sandbox::new();
    let repo = sandbox.repo("project");
    repo.write("here/local.txt", "one\n");
    repo.write("there/far.txt", "one\n");
    repo.write(
        "there/old-name.txt",
        "a file with enough content\nto be recognised\nafter a rename\n",
    );
    repo.commit_all("initial");

    repo.write("here/local.txt", "two\n");
    repo.write("there/far.txt", "two\n");
    repo.git(&["add", "there/far.txt"]);
    repo.git(&["mv", "there/old-name.txt", "there/new-name.txt"]);
    repo.write("there/untracked.txt", "new\n");
    let expected = [
        change("here/local.txt", None, Some(Modified)),
        change("there/far.txt", Some(Modified), None),
        change("there/new-name.txt", Some(Renamed), None),
        change("there/untracked.txt", None, Some(Untracked)),
    ];
    assert_eq!(repo.changes(), expected);

    // Everything below runs "inside" one sub-directory of the repository.
    let _cwd = CurrentDir::change_to(&repo.path("here"));
    assert_eq!(repo.changes(), expected);

    // A staged rename outside the current directory is still a rename …
    let renamed =
        quark_git::diff_file(&repo.path("there/new-name.txt"), DiffTarget::Staged).unwrap();
    assert!(
        renamed.hunks.is_empty(),
        "compared with its old self: {:?}",
        renamed.hunks
    );
    assert_eq!(renamed.old_text, renamed.new_text);
    // … and unstaging it unstages both halves.
    quark_git::unstage(&repo.root, &[repo.path("there/new-name.txt")]).unwrap();
    assert_eq!(
        repo.changes(),
        [
            change("here/local.txt", None, Some(Modified)),
            change("there/far.txt", Some(Modified), None),
            change("there/new-name.txt", None, Some(Untracked)),
            change("there/old-name.txt", None, Some(Deleted)),
            change("there/untracked.txt", None, Some(Untracked)),
        ]
    );

    // What is staged elsewhere can be committed.
    let options = CommitOptions {
        message: "Change the far file".into(),
        ..CommitOptions::default()
    };
    let commit = quark_git::commit(&repo.root, &options).unwrap();
    let files = quark_git::commit_files(&repo.root, &commit.id).unwrap();
    assert_eq!(files.len(), 1);
    assert_eq!(files[0].rel_path, "there/far.txt");

    // Paths relative to the repository root mean the root, not this
    // directory.
    quark_git::stage(&repo.root, &[std::path::PathBuf::from("here/local.txt")]).unwrap();
    assert!(
        repo.changes()
            .contains(&change("here/local.txt", Some(Modified), None))
    );
    let history = quark_git::log(
        &repo.root,
        0,
        10,
        Some(std::path::Path::new("there/far.txt")),
    )
    .unwrap();
    assert_eq!(history.len(), 2);
    quark_git::unstage_all(&repo.root).unwrap();
    quark_git::discard(&repo.root, std::slice::from_ref(&repo.root), false).unwrap();
    assert!(repo.changes().is_empty(), "{:?}", repo.changes());
}
