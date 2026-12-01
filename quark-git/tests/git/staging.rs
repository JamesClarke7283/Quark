// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! `stage`, `unstage`, `stage_all`, `unstage_all` and `discard`.

use std::path::PathBuf;

use quark_protocol::{
    ErrorKind,
    git::GitChange::{Added, Conflicted, Deleted, Modified, Renamed, Untracked},
};

use crate::support::{Sandbox, TestRepo, change, nameable, require_git};

fn paths(repo: &TestRepo, rel_paths: &[&str]) -> Vec<PathBuf> {
    rel_paths
        .iter()
        .map(|rel_path| repo.path(rel_path))
        .collect()
}

fn stage(repo: &TestRepo, rel_paths: &[&str]) {
    quark_git::stage(&repo.root, &paths(repo, rel_paths)).unwrap();
}

fn unstage(repo: &TestRepo, rel_paths: &[&str]) {
    quark_git::unstage(&repo.root, &paths(repo, rel_paths)).unwrap();
}

fn discard(repo: &TestRepo, rel_paths: &[&str]) {
    quark_git::discard(&repo.root, &paths(repo, rel_paths), false).unwrap();
}

#[test]
fn staging_and_unstaging_round_trip() {
    require_git!();
    let sandbox = Sandbox::new();
    let repo = sandbox.repo("round-trip");
    repo.write("modified.txt", "one\n");
    repo.write("deleted.txt", "one\n");
    repo.write("other.txt", "one\n");
    repo.commit_all("initial");

    repo.write("modified.txt", "two\n");
    repo.remove("deleted.txt");
    repo.write("new.txt", "new\n");
    repo.write("other.txt", "two\n");
    let before = repo.changes();
    assert_eq!(
        before,
        [
            change("deleted.txt", None, Some(Deleted)),
            change("modified.txt", None, Some(Modified)),
            change("new.txt", None, Some(Untracked)),
            change("other.txt", None, Some(Modified)),
        ]
    );

    stage(&repo, &["modified.txt", "deleted.txt", "new.txt"]);
    assert_eq!(
        repo.changes(),
        [
            change("deleted.txt", Some(Deleted), None),
            change("modified.txt", Some(Modified), None),
            change("new.txt", Some(Added), None),
            change("other.txt", None, Some(Modified)),
        ]
    );

    unstage(&repo, &["modified.txt", "deleted.txt", "new.txt"]);
    assert_eq!(repo.changes(), before);
    // The files themselves were never touched.
    assert_eq!(repo.read("modified.txt"), "two\n");
    assert!(!repo.exists("deleted.txt"));
    assert_eq!(repo.read("new.txt"), "new\n");

    // Staging or unstaging nothing, or something unchanged, is fine.
    stage(&repo, &[]);
    unstage(&repo, &[]);
    unstage(&repo, &["other.txt"]);
    assert_eq!(repo.changes(), before);
}

#[test]
fn staging_works_before_the_first_commit() {
    require_git!();
    let sandbox = Sandbox::new();
    let repo = sandbox.repo("unborn");
    repo.write("a.txt", "one\n");
    repo.write("dir/b.txt", "one\n");

    stage(&repo, &["a.txt"]);
    assert_eq!(
        repo.changes(),
        [
            change("a.txt", Some(Added), None),
            change("dir/", None, Some(Untracked))
        ]
    );

    // Staged, then changed again: unstaging must still work and must not
    // touch the file.
    repo.write("a.txt", "two\n");
    assert_eq!(
        repo.changes()[0],
        change("a.txt", Some(Added), Some(Modified))
    );
    unstage(&repo, &["a.txt"]);
    assert_eq!(
        repo.changes(),
        [
            change("a.txt", None, Some(Untracked)),
            change("dir/", None, Some(Untracked))
        ]
    );
    assert_eq!(repo.read("a.txt"), "two\n");

    quark_git::stage_all(&repo.root).unwrap();
    assert_eq!(
        repo.changes(),
        [
            change("a.txt", Some(Added), None),
            change("dir/b.txt", Some(Added), None)
        ]
    );
    quark_git::unstage_all(&repo.root).unwrap();
    assert_eq!(
        repo.changes(),
        [
            change("a.txt", None, Some(Untracked)),
            change("dir/", None, Some(Untracked))
        ]
    );
}

#[test]
fn directories_and_odd_names_are_staged_literally() {
    require_git!();
    let sandbox = Sandbox::new();
    let repo = sandbox.repo("literal");
    repo.write("seed.txt", "seed\n");
    repo.commit_all("initial");

    // Names Git could take for an option, a pattern or a pathspec with
    // magic. Windows cannot hold the last two, which stay out there.
    let star = nameable("*.txt");
    let names: Vec<&str> = [
        "-dash.txt",
        "--all",
        "with space.txt",
        "ünï cödé/日本語.txt",
        "*.txt",
        ":(top)",
    ]
    .into_iter()
    .filter(|name| nameable(name))
    .collect();
    for name in &names {
        repo.write(name, "one\n");
    }
    repo.write("plain.txt", "one\n");
    repo.write("folder/x.txt", "x\n");
    repo.write("folder/sub/y.txt", "y\n");

    if star {
        // A file called `*.txt` is that file, not a pattern.
        stage(&repo, &["*.txt"]);
        assert_eq!(repo.changes().iter().filter(|c| c.1.is_some()).count(), 1);
        assert!(repo.changes().contains(&change("*.txt", Some(Added), None)));
        assert!(
            repo.changes()
                .contains(&change("plain.txt", None, Some(Untracked)))
        );
    }

    let rest: Vec<&str> = names
        .iter()
        .copied()
        .filter(|name| *name != "*.txt")
        .collect();
    stage(&repo, &rest);
    let staged: Vec<String> = repo
        .changes()
        .into_iter()
        .filter(|c| c.1 == Some(Added))
        .map(|c| c.0)
        .collect();
    // In the order of a status: by the bytes of the path.
    let mut expected = names.clone();
    expected.sort_unstable();
    assert_eq!(staged, expected);
    if star {
        assert_eq!(
            staged,
            [
                "*.txt",
                "--all",
                "-dash.txt",
                ":(top)",
                "with space.txt",
                "ünï cödé/日本語.txt"
            ]
        );
    }

    // A directory stands for everything in it — as reported by status, with
    // its trailing slash, too.
    assert!(
        repo.changes()
            .contains(&change("folder/", None, Some(Untracked)))
    );
    let folder = PathBuf::from(format!("{}/", repo.path("folder").display()));
    quark_git::stage(&repo.root, &[folder]).unwrap();
    assert!(
        repo.changes()
            .contains(&change("folder/sub/y.txt", Some(Added), None))
    );
    assert!(
        repo.changes()
            .contains(&change("folder/x.txt", Some(Added), None))
    );

    let mut dropped = vec!["folder", "--all"];
    if star {
        dropped.push("*.txt");
    }
    unstage(&repo, &dropped);
    assert!(
        repo.changes()
            .contains(&change("folder/", None, Some(Untracked)))
    );
    if star {
        assert!(
            repo.changes()
                .contains(&change("*.txt", None, Some(Untracked)))
        );
    }
    assert!(
        repo.changes()
            .contains(&change("--all", None, Some(Untracked)))
    );
    assert!(
        repo.changes()
            .contains(&change("-dash.txt", Some(Added), None))
    );

    // Paths relative to the repository root are accepted as well.
    quark_git::stage(&repo.root, &[PathBuf::from("plain.txt")]).unwrap();
    assert!(
        repo.changes()
            .contains(&change("plain.txt", Some(Added), None))
    );
}

#[test]
fn unstaging_a_rename_unstages_both_halves() {
    require_git!();
    let sandbox = Sandbox::new();
    let repo = sandbox.repo("rename");
    repo.write("old.txt", "some content\nthat stays\nthe same\n");
    repo.commit_all("initial");
    repo.git(&["mv", "old.txt", "new.txt"]);
    assert_eq!(repo.changes(), [change("new.txt", Some(Renamed), None)]);

    unstage(&repo, &["new.txt"]);
    assert_eq!(
        repo.changes(),
        [
            change("new.txt", None, Some(Untracked)),
            change("old.txt", None, Some(Deleted))
        ]
    );
}

#[test]
fn stage_all_and_unstage_all() {
    require_git!();
    let sandbox = Sandbox::new();
    let repo = sandbox.repo("all");
    repo.write("a.txt", "one\n");
    repo.write("b.txt", "one\n");
    repo.write(".gitignore", "*.log\n");
    repo.commit_all("initial");

    repo.write("a.txt", "two\n");
    repo.remove("b.txt");
    repo.write("new/c.txt", "new\n");
    repo.write("ignored.log", "noise\n");

    // From a sub-directory: still the whole repository.
    quark_git::stage_all(&repo.path("new")).unwrap();
    assert_eq!(
        repo.changes(),
        [
            change("a.txt", Some(Modified), None),
            change("b.txt", Some(Deleted), None),
            change("new/c.txt", Some(Added), None),
        ]
    );
    quark_git::unstage_all(&repo.path("new")).unwrap();
    assert_eq!(
        repo.changes(),
        [
            change("a.txt", None, Some(Modified)),
            change("b.txt", None, Some(Deleted)),
            change("new/", None, Some(Untracked)),
        ]
    );
    // Nothing staged: nothing to do.
    quark_git::unstage_all(&repo.root).unwrap();
}

#[test]
fn unstage_all_leaves_a_merge_and_its_conflicts_alone() {
    require_git!();
    let sandbox = Sandbox::new();
    let repo = sandbox.repo("merge");
    repo.write("file.txt", "base\n");
    repo.commit_all("initial");
    repo.git(&["checkout", "--quiet", "-b", "topic"]);
    repo.write("file.txt", "theirs\n");
    repo.write("clean.txt", "from topic\n");
    repo.commit_all("topic");
    repo.git(&["checkout", "--quiet", "main"]);
    repo.write("file.txt", "ours\n");
    repo.commit_all("main");
    assert!(!repo.try_git(&["merge", "topic"]).0);

    quark_git::unstage_all(&repo.root).unwrap();
    let status = repo.status();
    assert_eq!(status.operation.as_deref(), Some("merge"));
    assert_eq!(
        repo.changes(),
        [
            change("clean.txt", None, Some(Untracked)),
            change("file.txt", None, Some(Conflicted)),
        ]
    );
}

#[test]
fn discarding_restores_tracked_files_from_the_index() {
    require_git!();
    let sandbox = Sandbox::new();
    let repo = sandbox.repo("discard");
    repo.write("modified.txt", "committed\n");
    repo.write("deleted.txt", "committed\n");
    repo.write("staged.txt", "committed\n");
    repo.write("clean.txt", "committed\n");
    repo.write("dir/nested.txt", "committed\n");
    repo.commit_all("initial");

    repo.write("modified.txt", "scribbles\n");
    repo.remove("deleted.txt");
    repo.write("staged.txt", "staged\n");
    repo.git(&["add", "staged.txt"]);
    repo.write("staged.txt", "scribbles on top\n");
    repo.write("dir/nested.txt", "scribbles\n");

    discard(
        &repo,
        &["modified.txt", "deleted.txt", "staged.txt", "clean.txt"],
    );
    assert_eq!(repo.read("modified.txt"), "committed\n");
    assert_eq!(repo.read("deleted.txt"), "committed\n");
    // What was staged survives; only the changes since are gone.
    assert_eq!(repo.read("staged.txt"), "staged\n");
    assert_eq!(repo.read("clean.txt"), "committed\n");
    assert_eq!(
        repo.changes(),
        [
            change("dir/nested.txt", None, Some(Modified)),
            change("staged.txt", Some(Modified), None),
        ]
    );
}

#[test]
fn discarding_deletes_untracked_files_and_directories() {
    require_git!();
    let sandbox = Sandbox::new();
    let repo = sandbox.repo("discard-untracked");
    repo.write("tracked.txt", "committed\n");
    repo.write(".gitignore", "*.log\n");
    repo.commit_all("initial");

    repo.write("new file.txt", "new\n");
    repo.write("-dash.txt", "new\n");
    repo.write("ünï/日本語.txt", "new\n");
    repo.write("folder/a.txt", "a\n");
    repo.write("folder/deep/b.txt", "b\n");
    repo.write("keep.txt", "keep\n");
    repo.write("keep.log", "ignored\n");

    discard(&repo, &["new file.txt", "-dash.txt", "ünï", "folder"]);
    for gone in ["new file.txt", "-dash.txt", "ünï", "folder"] {
        assert!(!repo.exists(gone), "{gone} should be gone");
    }
    assert_eq!(repo.changes(), [change("keep.txt", None, Some(Untracked))]);

    // Ignored files are not changes, so discarding leaves them alone …
    discard(&repo, &["keep.log", "tracked.txt", "never-existed.txt"]);
    assert!(repo.exists("keep.log"));
    assert_eq!(repo.read("tracked.txt"), "committed\n");
    // … and so does discarding everything.
    quark_git::discard(&repo.root, std::slice::from_ref(&repo.root), false).unwrap();
    assert!(repo.exists("keep.log"));
    assert!(!repo.exists("keep.txt"));
    assert!(repo.changes().is_empty());
}

#[test]
fn discarding_a_directory_covers_everything_below_it() {
    require_git!();
    let sandbox = Sandbox::new();
    let repo = sandbox.repo("discard-dir");
    repo.write("src/a.txt", "committed\n");
    repo.write("src/b.txt", "committed\n");
    repo.write("src/inner/c.txt", "committed\n");
    repo.write("docs/readme.txt", "committed\n");
    repo.commit_all("initial");

    repo.write("src/a.txt", "scribbles\n");
    repo.remove("src/inner/c.txt");
    repo.write("src/new.txt", "new\n");
    repo.write("src/fresh/d.txt", "new\n");
    repo.write("docs/readme.txt", "scribbles\n");
    repo.write("srcs.txt", "a sibling whose name starts the same\n");

    discard(&repo, &["src"]);
    assert_eq!(repo.read("src/a.txt"), "committed\n");
    assert_eq!(repo.read("src/inner/c.txt"), "committed\n");
    assert!(!repo.exists("src/new.txt"));
    assert!(!repo.exists("src/fresh"));
    assert_eq!(
        repo.changes(),
        [
            change("docs/readme.txt", None, Some(Modified)),
            change("srcs.txt", None, Some(Untracked)),
        ]
    );

    // One file inside a directory that is untracked as a whole.
    repo.write("scratch/one.txt", "1\n");
    repo.write("scratch/two.txt", "2\n");
    assert!(
        repo.changes()
            .contains(&change("scratch/", None, Some(Untracked)))
    );
    discard(&repo, &["scratch/one.txt"]);
    assert!(!repo.exists("scratch/one.txt"));
    assert!(repo.exists("scratch/two.txt"));
}

#[test]
fn discarding_an_intended_addition_forgets_and_deletes_it() {
    require_git!();
    let sandbox = Sandbox::new();
    let repo = sandbox.repo("intent");
    repo.write("a.txt", "one\n");
    repo.commit_all("initial");
    repo.write("planned.txt", "soon\n");
    repo.git(&["add", "--intent-to-add", "planned.txt"]);

    discard(&repo, &["planned.txt"]);
    assert!(!repo.exists("planned.txt"));
    assert!(repo.changes().is_empty(), "{:?}", repo.changes());
}

#[cfg(all(unix, not(target_os = "macos")))]
#[test]
fn discarding_to_the_trash_keeps_the_files_recoverable() {
    require_git!();
    let sandbox = Sandbox::new();
    let repo = sandbox.repo("trash");
    repo.write("tracked.txt", "committed\n");
    repo.commit_all("initial");
    repo.write("tracked.txt", "scribbles\n");
    repo.write("precious draft.txt", "do not lose me\n");
    repo.write("folder/inner.txt", "me neither\n");

    quark_git::discard(
        &repo.root,
        &paths(&repo, &["tracked.txt", "precious draft.txt", "folder"]),
        true,
    )
    .unwrap();
    assert_eq!(repo.read("tracked.txt"), "committed\n");
    assert!(!repo.exists("precious draft.txt"));
    assert!(!repo.exists("folder"));
    assert!(repo.changes().is_empty());

    // The test environment points the trash at a directory of its own.
    let trash = PathBuf::from(std::env::var_os("XDG_DATA_HOME").unwrap()).join("Trash/files");
    let trashed: Vec<String> = std::fs::read_dir(&trash)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert!(
        trashed
            .iter()
            .any(|name| name.starts_with("precious draft")),
        "{trashed:?}"
    );
    assert!(
        trashed.iter().any(|name| name.starts_with("folder")),
        "{trashed:?}"
    );
    let draft = trashed
        .iter()
        .find(|name| name.starts_with("precious draft"))
        .unwrap();
    assert_eq!(
        std::fs::read_to_string(trash.join(draft)).unwrap(),
        "do not lose me\n"
    );
}

#[test]
fn paths_outside_the_repository_are_refused() {
    require_git!();
    let sandbox = Sandbox::new();
    let repo = sandbox.repo("inside");
    repo.write("a.txt", "one\n");
    let outside = sandbox.join("outside.txt");
    std::fs::write(&outside, "elsewhere\n").unwrap();

    for result in [
        quark_git::stage(&repo.root, std::slice::from_ref(&outside)),
        quark_git::unstage(&repo.root, std::slice::from_ref(&outside)),
        quark_git::discard(&repo.root, std::slice::from_ref(&outside), false),
        quark_git::stage(&repo.root, &[PathBuf::from("../outside.txt")]),
    ] {
        let err = result.unwrap_err();
        assert_eq!(err.kind, ErrorKind::InvalidInput, "{}", err.message);
        assert!(
            err.message.contains("outside the repository"),
            "{}",
            err.message
        );
    }
    assert!(outside.exists());

    // Not in a repository at all.
    let err = quark_git::stage_all(sandbox.path()).unwrap_err();
    assert_eq!(err.kind, ErrorKind::NotFound);
}

#[test]
fn thousands_of_paths_are_staged_in_batches() {
    require_git!();
    let sandbox = Sandbox::new();
    let repo = sandbox.repo("many");
    let rel_paths: Vec<String> = (0..2500)
        .map(|n| {
            format!(
                "a-rather-long-directory-name-{}/file-number-{n}.txt",
                n % 25
            )
        })
        .collect();
    for rel_path in &rel_paths {
        repo.write(rel_path, "x\n");
    }
    let absolute: Vec<PathBuf> = rel_paths
        .iter()
        .map(|rel_path| repo.path(rel_path))
        .collect();
    quark_git::stage(&repo.root, &absolute).unwrap();
    let status = repo.status();
    assert_eq!(status.files.len(), 2500);
    assert!(status.files.iter().all(|file| file.staged == Some(Added)));

    quark_git::unstage(&repo.root, &absolute).unwrap();
    assert!(repo.status().files.iter().all(|file| file.staged.is_none()));
}
