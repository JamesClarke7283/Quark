// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! `status`: every state the Source Control panel has to show.

use quark_protocol::git::GitChange::{Added, Conflicted, Deleted, Modified, Renamed, Untracked};

use crate::support::{Sandbox, change, nameable, require_git};

#[test]
fn a_directory_outside_any_repository_is_not_a_repository() {
    let sandbox = Sandbox::new();
    let status = quark_git::status(sandbox.path()).unwrap();
    assert!(!status.is_repo);
    assert_eq!(status, Default::default());
    assert!(quark_git::repo_root(sandbox.path()).is_none());
    // A path that does not exist is no different.
    let missing = sandbox.join("nowhere/file.txt");
    assert!(!quark_git::status(&missing).unwrap().is_repo);
}

#[test]
fn a_new_repository_has_a_branch_but_no_commit() {
    require_git!();
    let sandbox = Sandbox::new();
    let repo = sandbox.repo("fresh");
    let status = repo.status();
    assert!(status.is_repo);
    assert_eq!(status.root, repo.root.to_string_lossy());
    assert_eq!(status.branch.as_deref(), Some("main"));
    assert_eq!(status.head, None);
    assert_eq!(status.upstream, None);
    assert_eq!((status.ahead, status.behind), (0, 0));
    assert_eq!(status.operation, None);
    assert!(status.files.is_empty());

    repo.write("a.txt", "one\n");
    repo.write("b.txt", "two\n");
    repo.git(&["add", "a.txt"]);
    assert_eq!(
        repo.changes(),
        [
            change("a.txt", Some(Added), None),
            change("b.txt", None, Some(Untracked)),
        ]
    );
}

#[test]
fn a_clean_repository_has_no_changes() {
    require_git!();
    let sandbox = Sandbox::new();
    let repo = sandbox.repo("clean");
    repo.write("a.txt", "one\n");
    repo.write("src/lib.rs", "fn main() {}\n");
    let head = repo.commit_all("initial");

    let status = repo.status();
    assert!(status.files.is_empty());
    assert_eq!(status.branch.as_deref(), Some("main"));
    let short = status.head.expect("a commit");
    assert!(
        short.len() >= 7 && head.starts_with(&short),
        "{short} abbreviates {head}"
    );
}

#[test]
fn modified_staged_and_both() {
    require_git!();
    let sandbox = Sandbox::new();
    let repo = sandbox.repo("changes");
    for name in ["modified.txt", "staged.txt", "both.txt", "untouched.txt"] {
        repo.write(name, "one\n");
    }
    repo.commit_all("initial");

    repo.write("modified.txt", "two\n");
    repo.write("staged.txt", "two\n");
    repo.git(&["add", "staged.txt"]);
    repo.write("both.txt", "two\n");
    repo.git(&["add", "both.txt"]);
    repo.write("both.txt", "three\n");

    assert_eq!(
        repo.changes(),
        [
            change("both.txt", Some(Modified), Some(Modified)),
            change("modified.txt", None, Some(Modified)),
            change("staged.txt", Some(Modified), None),
        ]
    );
    let status = repo.status();
    assert_eq!(status.files[0].path, repo.path_string("both.txt"));
    assert_eq!(status.files[0].old_rel_path, None);
}

#[test]
fn added_and_deleted_files() {
    require_git!();
    let sandbox = Sandbox::new();
    let repo = sandbox.repo("add-delete");
    for name in ["gone-from-disk.txt", "removed.txt", "kept.txt"] {
        repo.write(name, "content\n");
    }
    repo.commit_all("initial");

    repo.write("new.txt", "new\n");
    repo.git(&["add", "new.txt"]);
    repo.remove("gone-from-disk.txt");
    repo.git(&["rm", "--quiet", "removed.txt"]);

    assert_eq!(
        repo.changes(),
        [
            change("gone-from-disk.txt", None, Some(Deleted)),
            change("new.txt", Some(Added), None),
            change("removed.txt", Some(Deleted), None),
        ]
    );

    // Staged for deletion but still on disk: deleted in the index, and the
    // file that is left is untracked.
    repo.git(&["rm", "--quiet", "--cached", "kept.txt"]);
    let changes = repo.changes();
    assert!(
        changes.contains(&change("kept.txt", Some(Deleted), Some(Untracked))),
        "{changes:?}"
    );
}

#[test]
fn a_staged_rename_knows_where_it_came_from() {
    require_git!();
    let sandbox = Sandbox::new();
    let repo = sandbox.repo("rename");
    repo.write(
        "old name.txt",
        "a file with enough content\nto be recognised\nafter a rename\n",
    );
    repo.commit_all("initial");
    repo.git(&["mv", "old name.txt", "new name.txt"]);

    let status = repo.status();
    assert_eq!(status.files.len(), 1, "{:?}", status.files);
    let file = &status.files[0];
    assert_eq!(file.rel_path, "new name.txt");
    assert_eq!(file.old_rel_path.as_deref(), Some("old name.txt"));
    assert_eq!((file.staged, file.unstaged), (Some(Renamed), None));
    assert_eq!(file.path, repo.path_string("new name.txt"));

    // Renamed on disk only: Git sees a deletion and an untracked file.
    let repo = sandbox.repo("rename-unstaged");
    repo.write("before.txt", "content\n");
    repo.commit_all("initial");
    std::fs::rename(repo.path("before.txt"), repo.path("after.txt")).unwrap();
    assert_eq!(
        repo.changes(),
        [
            change("after.txt", None, Some(Untracked)),
            change("before.txt", None, Some(Deleted)),
        ]
    );
}

#[test]
fn untracked_files_and_directories() {
    require_git!();
    let sandbox = Sandbox::new();
    let repo = sandbox.repo("untracked");
    repo.write("tracked/a.txt", "a\n");
    repo.write(".gitignore", "*.log\nbuild/\n");
    repo.commit_all("initial");

    // A file next to tracked files is listed on its own …
    repo.write("tracked/new.txt", "new\n");
    repo.write("top.txt", "top\n");
    // … a directory without any tracked file collapses into one entry …
    repo.write("fresh/one.txt", "1\n");
    repo.write("fresh/deep/two.txt", "2\n");
    // … ignored files are not listed, on their own or in a directory …
    repo.write("debug.log", "noise\n");
    repo.write("build/out.bin", "noise\n");
    repo.write("tracked/trace.log", "noise\n");
    // … and neither is a directory that holds nothing but ignored files,
    // or nothing at all.
    repo.write("logs/only.log", "noise\n");
    std::fs::create_dir_all(repo.path("empty/nested")).unwrap();

    assert_eq!(
        repo.changes(),
        [
            change("fresh/", None, Some(Untracked)),
            change("top.txt", None, Some(Untracked)),
            change("tracked/new.txt", None, Some(Untracked)),
        ]
    );
    let status = repo.status();
    // The path of a directory entry has no trailing separator.
    assert_eq!(status.files[0].path, repo.path_string("fresh"));
}

#[test]
fn status_covers_the_whole_repository_from_any_sub_directory() {
    require_git!();
    let sandbox = Sandbox::new();
    let repo = sandbox.repo("nested");
    repo.write("a/b/c/deep.txt", "deep\n");
    repo.write("top.txt", "top\n");
    repo.commit_all("initial");
    repo.write("top.txt", "changed\n");
    repo.write("a/b/c/deep.txt", "changed\n");

    for start in ["a", "a/b/c", "a/b/c/deep.txt", "a/b/missing.txt"] {
        let status = quark_git::status(&repo.path(start)).unwrap();
        assert_eq!(status.root, repo.root.to_string_lossy(), "from {start}");
        let paths: Vec<&str> = status.files.iter().map(|f| f.rel_path.as_str()).collect();
        assert_eq!(paths, ["a/b/c/deep.txt", "top.txt"], "from {start}");
        assert_eq!(quark_git::repo_root(&repo.path(start)).unwrap(), repo.root);
    }
}

#[test]
fn names_with_spaces_unicode_and_leading_dashes() {
    require_git!();
    let sandbox = Sandbox::new();
    let repo = sandbox.repo("odd names");
    let names: Vec<&str> = [
        "-dash.txt",
        "--option",
        "with space.txt",
        "ünï cödé/日本語.txt",
        "*.txt",
        "tab\there",
    ]
    .into_iter()
    .filter(|name| nameable(name))
    .collect();
    for name in &names {
        repo.write(name, "one\n");
    }
    // A folder that is new is one entry, with a slash at its end.
    let mut expected: Vec<_> = names
        .iter()
        .map(|name| match name.split_once('/') {
            Some((folder, _)) => change(&format!("{folder}/"), None, Some(Untracked)),
            None => change(name, None, Some(Untracked)),
        })
        .collect();
    expected.sort_by(|a, b| a.0.cmp(&b.0));
    assert_eq!(repo.changes(), expected);

    repo.commit_all("initial");
    for name in &names {
        repo.write(name, "two\n");
    }
    let mut expected: Vec<_> = names
        .iter()
        .map(|name| change(name, None, Some(Modified)))
        .collect();
    expected.sort_by(|a, b| a.0.cmp(&b.0));
    assert_eq!(repo.changes(), expected);
    let status = repo.status();
    let unicode = status
        .files
        .iter()
        .find(|f| f.rel_path == "ünï cödé/日本語.txt")
        .unwrap();
    assert_eq!(unicode.path, repo.path_string("ünï cödé/日本語.txt"));
}

#[test]
fn a_merge_conflict_is_conflicted_and_names_the_operation() {
    require_git!();
    let sandbox = Sandbox::new();
    let repo = sandbox.repo("conflict");
    repo.write("file.txt", "base\n");
    repo.write("other.txt", "base\n");
    repo.commit_all("initial");
    repo.git(&["checkout", "--quiet", "-b", "topic"]);
    repo.write("file.txt", "theirs\n");
    repo.write("clean.txt", "merges cleanly\n");
    repo.commit_all("topic change");
    repo.git(&["checkout", "--quiet", "main"]);
    repo.write("file.txt", "ours\n");
    repo.commit_all("main change");

    let (merged, _) = repo.try_git(&["merge", "topic"]);
    assert!(!merged, "the merge must conflict");

    let status = repo.status();
    assert_eq!(status.operation.as_deref(), Some("merge"));
    assert_eq!(
        repo.changes(),
        [
            change("clean.txt", Some(Added), None),
            change("file.txt", None, Some(Conflicted)),
        ]
    );
    assert!(repo.read("file.txt").contains("<<<<<<<"));

    // Resolving and staging turns it into an ordinary staged change; the
    // merge is still in progress until it is committed.
    repo.write("file.txt", "resolved\n");
    repo.git(&["add", "file.txt"]);
    let status = repo.status();
    assert_eq!(status.operation.as_deref(), Some("merge"));
    assert!(
        repo.changes()
            .contains(&change("file.txt", Some(Modified), None))
    );
    repo.commit("merge topic");
    assert_eq!(repo.status().operation, None);
    assert!(repo.changes().is_empty());
}

#[test]
fn delete_modify_conflicts_are_conflicted_too() {
    require_git!();
    let sandbox = Sandbox::new();
    let repo = sandbox.repo("delete-modify");
    repo.write("file.txt", "base\n");
    repo.commit_all("initial");
    repo.git(&["checkout", "--quiet", "-b", "topic"]);
    repo.git(&["rm", "--quiet", "file.txt"]);
    repo.commit("delete it");
    repo.git(&["checkout", "--quiet", "main"]);
    repo.write("file.txt", "changed\n");
    repo.commit_all("change it");
    let (merged, _) = repo.try_git(&["merge", "topic"]);
    assert!(!merged);
    assert_eq!(repo.changes(), [change("file.txt", None, Some(Conflicted))]);
}

#[test]
fn operations_in_progress_are_named() {
    require_git!();
    let sandbox = Sandbox::new();

    // Two branches that change the same line, to make things stop.
    let diverged = |name: &str| {
        let repo = sandbox.repo(name);
        repo.write("file.txt", "base\n");
        repo.commit_all("initial");
        repo.git(&["checkout", "--quiet", "-b", "topic"]);
        repo.write("file.txt", "topic\n");
        repo.commit_all("topic change");
        repo.git(&["checkout", "--quiet", "main"]);
        repo.write("file.txt", "main\n");
        repo.commit_all("main change");
        repo
    };

    let repo = diverged("rebase");
    let (ok, _) = repo.try_git(&["rebase", "topic"]);
    assert!(!ok);
    let status = repo.status();
    assert_eq!(status.operation.as_deref(), Some("rebase"));
    // During a rebase HEAD is detached.
    assert_eq!(status.branch, None);
    assert!(status.head.is_some());
    assert_eq!(repo.changes(), [change("file.txt", None, Some(Conflicted))]);
    repo.git(&["rebase", "--abort"]);
    assert_eq!(repo.status().operation, None);

    let repo = diverged("cherry-pick");
    let (ok, _) = repo.try_git(&["cherry-pick", "topic"]);
    assert!(!ok);
    assert_eq!(repo.status().operation.as_deref(), Some("cherry-pick"));

    let repo = diverged("revert");
    // Reverting the first commit of main conflicts with the second.
    repo.write("file.txt", "main again\n");
    repo.commit_all("another change");
    let (ok, _) = repo.try_git(&["revert", "--no-edit", "HEAD~1"]);
    assert!(!ok);
    assert_eq!(repo.status().operation.as_deref(), Some("revert"));

    let repo = diverged("bisect");
    repo.git(&["bisect", "start"]);
    assert_eq!(repo.status().operation.as_deref(), Some("bisect"));
    repo.git(&["bisect", "reset"]);
    assert_eq!(repo.status().operation, None);
}

#[test]
fn a_detached_head_has_no_branch() {
    require_git!();
    let sandbox = Sandbox::new();
    let repo = sandbox.repo("detached");
    repo.write("a.txt", "one\n");
    let first = repo.commit_all("first");
    repo.write("a.txt", "two\n");
    repo.commit_all("second");
    repo.git(&["checkout", "--quiet", &first]);

    let status = repo.status();
    assert_eq!(status.branch, None);
    assert!(first.starts_with(status.head.as_deref().unwrap()));
    assert_eq!(status.upstream, None);
    assert!(status.files.is_empty());
}

#[test]
fn ahead_and_behind_are_counted_against_the_upstream() {
    require_git!();
    let sandbox = Sandbox::new();
    let origin = sandbox.bare("origin.git");
    let repo = sandbox.repo("work");
    repo.write("a.txt", "one\n");
    repo.commit_all("first");
    repo.git(&["remote", "add", "origin", origin.to_str().unwrap()]);

    // No upstream yet.
    let status = repo.status();
    assert_eq!(status.upstream, None);
    assert_eq!((status.ahead, status.behind), (0, 0));

    repo.git(&["push", "--quiet", "--set-upstream", "origin", "main"]);
    let status = repo.status();
    assert_eq!(status.upstream.as_deref(), Some("origin/main"));
    assert_eq!((status.ahead, status.behind), (0, 0));

    // Two local commits: ahead by two.
    for n in 0..2 {
        repo.write("a.txt", format!("local {n}\n"));
        repo.commit_all("local");
    }
    let status = repo.status();
    assert_eq!((status.ahead, status.behind), (2, 0));

    // Somebody else pushes three commits; after a fetch we are behind too.
    let other = sandbox.clone_of(&origin, "other");
    for n in 0..3 {
        other.write("b.txt", format!("remote {n}\n"));
        other.commit_all("remote");
    }
    other.git(&["push", "--quiet"]);
    assert_eq!((repo.status().ahead, repo.status().behind), (2, 0));
    repo.git(&["fetch", "--quiet"]);
    let status = repo.status();
    assert_eq!((status.ahead, status.behind), (2, 3));
    assert_eq!(status.upstream.as_deref(), Some("origin/main"));

    // After merging there is nothing left to pull.
    repo.git(&["merge", "--quiet", "--no-edit", "origin/main"]);
    let status = repo.status();
    assert_eq!((status.ahead, status.behind), (3, 0));

    // An upstream that is another local branch works the same way.
    repo.git(&["checkout", "--quiet", "-b", "topic", "--track", "main"]);
    repo.write("c.txt", "c\n");
    repo.commit_all("topic");
    let status = repo.status();
    assert_eq!(status.upstream.as_deref(), Some("main"));
    assert_eq!((status.ahead, status.behind), (1, 0));
}

#[test]
fn a_submodule_is_a_single_entry() {
    require_git!();
    let sandbox = Sandbox::new();
    let library = sandbox.repo("library");
    library.write("lib.txt", "library\n");
    library.write("more/files.txt", "more\n");
    library.commit_all("library");

    let repo = sandbox.repo("app");
    repo.write("app.txt", "app\n");
    repo.commit_all("initial");
    repo.git(&[
        "submodule",
        "--quiet",
        "add",
        library.root.to_str().unwrap(),
        "vendor/library",
    ]);
    assert_eq!(
        repo.changes(),
        [
            change(".gitmodules", Some(Added), None),
            change("vendor/library", Some(Added), None),
        ]
    );
    repo.commit("add the library");
    assert!(repo.changes().is_empty(), "{:?}", repo.changes());

    // Changes inside the submodule show up as one modified entry, however
    // many files they touch.
    repo.write("vendor/library/lib.txt", "patched\n");
    repo.write("vendor/library/more/files.txt", "patched\n");
    repo.write("vendor/library/untracked.txt", "new\n");
    assert_eq!(
        repo.changes(),
        [change("vendor/library", None, Some(Modified))]
    );
    assert_eq!(
        repo.status().files[0].path,
        repo.path_string("vendor/library")
    );

    // The submodule is a repository of its own with its own status.
    let inner = quark_git::status(&repo.path("vendor/library/lib.txt")).unwrap();
    assert_eq!(inner.root, repo.path_string("vendor/library"));
    assert_eq!(inner.files.len(), 3);
}

#[test]
fn a_linked_work_tree_has_its_own_status() {
    require_git!();
    let sandbox = Sandbox::new();
    let repo = sandbox.repo("main-tree");
    repo.write("a.txt", "one\n");
    repo.commit_all("initial");
    let linked = sandbox.join("linked tree");
    repo.git(&[
        "worktree",
        "add",
        "--quiet",
        "-b",
        "side",
        linked.to_str().unwrap(),
    ]);

    std::fs::write(linked.join("a.txt"), "changed in the linked tree\n").unwrap();
    std::fs::write(linked.join("new.txt"), "new\n").unwrap();

    let status = quark_git::status(&linked).unwrap();
    assert!(status.is_repo);
    assert_eq!(status.root, linked.to_string_lossy());
    assert_eq!(status.branch.as_deref(), Some("side"));
    let files: Vec<_> = status
        .files
        .iter()
        .map(|f| (f.rel_path.as_str(), f.unstaged))
        .collect();
    assert_eq!(
        files,
        [("a.txt", Some(Modified)), ("new.txt", Some(Untracked))]
    );
    assert_eq!(status.files[0].path, linked.join("a.txt").to_string_lossy());

    // The main work tree is unaffected.
    let status = repo.status();
    assert_eq!(status.branch.as_deref(), Some("main"));
    assert!(status.files.is_empty());
}

#[cfg(unix)]
#[test]
fn a_file_replaced_by_a_link_changed_its_type() {
    use quark_protocol::git::GitChange::TypeChanged;

    require_git!();
    let sandbox = Sandbox::new();
    let repo = sandbox.repo("types");
    repo.write("file.txt", "content\n");
    repo.write("script.sh", "#!/bin/sh\n");
    repo.commit_all("initial");

    repo.remove("file.txt");
    std::os::unix::fs::symlink("script.sh", repo.path("file.txt")).unwrap();
    assert_eq!(
        repo.changes(),
        [change("file.txt", None, Some(TypeChanged))]
    );
    repo.git(&["add", "file.txt"]);
    assert_eq!(
        repo.changes(),
        [change("file.txt", Some(TypeChanged), None)]
    );

    // Becoming executable is a modification, not a type change.
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(
        repo.path("script.sh"),
        std::fs::Permissions::from_mode(0o755),
    )
    .unwrap();
    assert!(
        repo.changes()
            .contains(&change("script.sh", None, Some(Modified)))
    );
}

#[test]
fn intent_to_add_is_an_unstaged_addition() {
    require_git!();
    let sandbox = Sandbox::new();
    let repo = sandbox.repo("intent");
    repo.write("a.txt", "one\n");
    repo.commit_all("initial");
    repo.write("planned.txt", "soon\n");
    repo.git(&["add", "--intent-to-add", "planned.txt"]);
    assert_eq!(repo.changes(), [change("planned.txt", None, Some(Added))]);
}

#[test]
fn status_agrees_with_git_on_a_busy_work_tree() {
    require_git!();
    let sandbox = Sandbox::new();
    let repo = sandbox.repo("busy");
    for n in 0..40 {
        repo.write(
            &format!("dir{}/file{n}.txt", n % 4),
            format!("content {n}\nmore\nlines\n"),
        );
    }
    repo.write(".gitignore", "*.tmp\n");
    repo.commit_all("initial");

    for n in (0..40).step_by(3) {
        repo.write(&format!("dir{}/file{n}.txt", n % 4), "changed\n");
    }
    for n in (1..40).step_by(7) {
        repo.remove(&format!("dir{}/file{n}.txt", n % 4));
    }
    repo.git(&["add", "dir0"]);
    repo.write("dir0/file0.txt", "changed again\n");
    repo.write("dir1/new.txt", "new\n");
    repo.write("scratch.tmp", "ignored\n");
    repo.write("newdir/a.txt", "a\n");
    repo.git(&["mv", "dir2/file2.txt", "dir2/moved.txt"]);

    // Compare with `git status --porcelain`, entry by entry.
    let mut expected: Vec<(String, char, char)> = repo
        .porcelain()
        .lines()
        .map(|line| {
            let mut chars = line.chars();
            let (x, y) = (chars.next().unwrap(), chars.next().unwrap());
            let path = line[3..]
                .rsplit(" -> ")
                .next()
                .unwrap()
                .trim_matches('"')
                .to_owned();
            (path, x, y)
        })
        .collect();
    expected.sort();
    let letter = |change: Option<quark_protocol::git::GitChange>, untracked: bool| match change {
        None if untracked => '?',
        None => ' ',
        Some(Untracked) => '?',
        Some(change) => change.letter().chars().next().unwrap(),
    };
    let actual: Vec<(String, char, char)> = repo
        .status()
        .files
        .iter()
        .map(|file| {
            let untracked = file.unstaged == Some(Untracked) && file.staged.is_none();
            (
                file.rel_path.clone(),
                letter(file.staged, untracked),
                letter(file.unstaged, false),
            )
        })
        .collect();
    assert_eq!(actual, expected);
}
