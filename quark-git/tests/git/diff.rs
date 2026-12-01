// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! `diff_file`, `diff_commit_file`, `commit_files`, `base_text` and
//! `line_changes`.

use quark_protocol::{
    ErrorKind,
    git::{
        DiffLineKind, DiffTarget, FileDiff, GitChange, LineChange,
        LineChangeKind::{self, Added, Deleted, Modified},
    },
};

use crate::support::{Sandbox, TestRepo, nameable, require_git, summarize};

fn diff(repo: &TestRepo, rel_path: &str, target: DiffTarget) -> FileDiff {
    quark_git::diff_file(&repo.path(rel_path), target).unwrap()
}

/// The changed lines of a diff as `-old` and `+new`.
fn changed_lines(diff: &FileDiff) -> Vec<String> {
    diff.hunks
        .iter()
        .flat_map(|hunk| &hunk.lines)
        .filter_map(|line| match line.kind {
            DiffLineKind::Added => Some(format!("+{}", line.text)),
            DiffLineKind::Removed => Some(format!("-{}", line.text)),
            DiffLineKind::Context => None,
        })
        .collect()
}

fn range(kind: LineChangeKind, start: u32, end: u32) -> LineChange {
    LineChange { kind, start, end }
}

const TEN_LINES: &str = "1\n2\n3\n4\n5\n6\n7\n8\n9\n10\n";

#[test]
fn a_modified_file_per_target() {
    require_git!();
    let sandbox = Sandbox::new();
    let repo = sandbox.repo("modified");
    repo.write("file.txt", TEN_LINES);
    repo.commit_all("initial");
    repo.write("file.txt", TEN_LINES.replace("5\n", "five\n"));

    let unstaged = diff(&repo, "file.txt", DiffTarget::Unstaged);
    assert_eq!(unstaged.rel_path, "file.txt");
    assert_eq!(unstaged.path, repo.path_string("file.txt"));
    assert!(!unstaged.binary);
    assert_eq!(unstaged.old_text, TEN_LINES);
    assert_eq!(unstaged.new_text, TEN_LINES.replace("5\n", "five\n"));
    assert_eq!((unstaged.added, unstaged.removed), (1, 1));
    assert_eq!(unstaged.hunks.len(), 1);
    let hunk = &unstaged.hunks[0];
    assert_eq!(hunk.header, "@@ -2,7 +2,7 @@");
    assert_eq!(
        (
            hunk.old_start,
            hunk.old_lines,
            hunk.new_start,
            hunk.new_lines
        ),
        (2, 7, 2, 7)
    );
    assert_eq!(hunk.lines.len(), 8);
    assert_eq!(changed_lines(&unstaged), ["-5", "+five"]);
    let removed = hunk
        .lines
        .iter()
        .find(|l| l.kind == DiffLineKind::Removed)
        .unwrap();
    assert_eq!((removed.old_line, removed.new_line), (Some(5), None));
    let added = hunk
        .lines
        .iter()
        .find(|l| l.kind == DiffLineKind::Added)
        .unwrap();
    assert_eq!((added.old_line, added.new_line), (None, Some(5)));

    // Nothing is staged, so HEAD → index is empty and HEAD → work tree is
    // the same as index → work tree.
    let staged = diff(&repo, "file.txt", DiffTarget::Staged);
    assert!(staged.hunks.is_empty());
    assert_eq!(staged.old_text, staged.new_text);
    assert_eq!((staged.added, staged.removed), (0, 0));
    assert_eq!(diff(&repo, "file.txt", DiffTarget::Head), unstaged);
}

#[test]
fn staged_and_modified_again_gives_three_different_diffs() {
    require_git!();
    let sandbox = Sandbox::new();
    let repo = sandbox.repo("three-way");
    repo.write("file.txt", TEN_LINES);
    repo.commit_all("initial");
    repo.write("file.txt", TEN_LINES.replace("2\n", "two\n"));
    repo.git(&["add", "file.txt"]);
    repo.write(
        "file.txt",
        TEN_LINES.replace("2\n", "two\n").replace("9\n", "nine\n"),
    );

    assert_eq!(
        changed_lines(&diff(&repo, "file.txt", DiffTarget::Staged)),
        ["-2", "+two"]
    );
    assert_eq!(
        changed_lines(&diff(&repo, "file.txt", DiffTarget::Unstaged)),
        ["-9", "+nine"]
    );
    let head = diff(&repo, "file.txt", DiffTarget::Head);
    assert_eq!(changed_lines(&head), ["-2", "+two", "-9", "+nine"]);
    assert_eq!((head.added, head.removed), (2, 2));
    // Lines 2 and 9 are close enough to share a hunk with three lines of
    // context each.
    assert_eq!(head.hunks.len(), 1);
    assert_eq!(head.hunks[0].header, "@@ -1,10 +1,10 @@");
}

#[test]
fn added_untracked_and_deleted_files_compare_with_nothing() {
    require_git!();
    let sandbox = Sandbox::new();
    let repo = sandbox.repo("add-delete");
    repo.write("kept.txt", "kept\n");
    repo.write("removed.txt", "a\nb\n");
    repo.write("vanished.txt", "x\ny\nz\n");
    repo.commit_all("initial");

    // Staged new file.
    repo.write("added.txt", "one\ntwo\n");
    repo.git(&["add", "added.txt"]);
    let staged = diff(&repo, "added.txt", DiffTarget::Staged);
    assert_eq!(staged.old_text, "");
    assert_eq!(staged.new_text, "one\ntwo\n");
    assert_eq!(changed_lines(&staged), ["+one", "+two"]);
    assert_eq!(staged.hunks[0].header, "@@ -0,0 +1,2 @@");
    assert_eq!((staged.added, staged.removed), (2, 0));
    assert!(
        diff(&repo, "added.txt", DiffTarget::Unstaged)
            .hunks
            .is_empty()
    );
    assert_eq!(
        changed_lines(&diff(&repo, "added.txt", DiffTarget::Head)),
        ["+one", "+two"]
    );

    // Untracked file.
    repo.write("untracked.txt", "new\n");
    for target in [DiffTarget::Unstaged, DiffTarget::Head] {
        let untracked = diff(&repo, "untracked.txt", target);
        assert_eq!(changed_lines(&untracked), ["+new"]);
        assert_eq!(untracked.old_text, "");
    }
    let staged = diff(&repo, "untracked.txt", DiffTarget::Staged);
    assert!(staged.hunks.is_empty() && staged.new_text.is_empty());

    // Deleted from disk only.
    repo.remove("vanished.txt");
    let unstaged = diff(&repo, "vanished.txt", DiffTarget::Unstaged);
    assert_eq!(changed_lines(&unstaged), ["-x", "-y", "-z"]);
    assert_eq!(unstaged.new_text, "");
    assert_eq!(unstaged.hunks[0].header, "@@ -1,3 +0,0 @@");
    assert_eq!((unstaged.added, unstaged.removed), (0, 3));
    assert!(
        diff(&repo, "vanished.txt", DiffTarget::Staged)
            .hunks
            .is_empty()
    );

    // Deleted with `git rm`: the deletion is staged, nothing is left to
    // compare in the work tree.
    repo.git(&["rm", "--quiet", "removed.txt"]);
    assert_eq!(
        changed_lines(&diff(&repo, "removed.txt", DiffTarget::Staged)),
        ["-a", "-b"]
    );
    let unstaged = diff(&repo, "removed.txt", DiffTarget::Unstaged);
    assert!(unstaged.hunks.is_empty() && unstaged.old_text.is_empty());
    assert_eq!(
        changed_lines(&diff(&repo, "removed.txt", DiffTarget::Head)),
        ["-a", "-b"]
    );
}

#[test]
fn binary_files_have_no_text() {
    require_git!();
    let sandbox = Sandbox::new();
    let repo = sandbox.repo("binary");
    repo.write("image.bin", [0u8, 159, 146, 150, 0, 1, 2, 3]);
    repo.write("latin1.txt", b"caf\xe9\n");
    repo.write("text.txt", "text\n");
    repo.commit_all("initial");

    // Binary on both sides.
    repo.write("image.bin", [0u8, 1, 2, 3, 4, 5]);
    let image = diff(&repo, "image.bin", DiffTarget::Unstaged);
    assert!(image.binary);
    assert!(image.hunks.is_empty());
    assert_eq!((image.old_text.as_str(), image.new_text.as_str()), ("", ""));
    assert_eq!((image.added, image.removed), (0, 0));
    assert_eq!(image.rel_path, "image.bin");

    // Not UTF-8 is not text either.
    repo.write("latin1.txt", b"caf\xe9 au lait\n");
    assert!(diff(&repo, "latin1.txt", DiffTarget::Unstaged).binary);

    // Text that became binary.
    repo.write("text.txt", b"\x00\x01\x02");
    assert!(diff(&repo, "text.txt", DiffTarget::Unstaged).binary);
    assert!(diff(&repo, "text.txt", DiffTarget::Head).binary);
    // The staged side still compares text with text.
    assert!(!diff(&repo, "text.txt", DiffTarget::Staged).binary);

    // Too large to show.
    repo.write("huge.txt", "0123456789abcdef\n".repeat(260_000));
    let huge = diff(&repo, "huge.txt", DiffTarget::Unstaged);
    assert!(huge.binary && huge.new_text.is_empty());
    repo.git(&["add", "huge.txt"]);
    assert!(diff(&repo, "huge.txt", DiffTarget::Staged).binary);

    assert_eq!(quark_git::base_text(&repo.path("image.bin")).unwrap(), None);
    assert!(
        quark_git::line_changes(&repo.path("image.bin"), "text now\n")
            .unwrap()
            .is_empty()
    );
}

#[test]
fn a_renamed_file_is_compared_with_its_old_self() {
    require_git!();
    let sandbox = Sandbox::new();
    let repo = sandbox.repo("renamed");
    repo.write("old.txt", TEN_LINES);
    repo.commit_all("initial");
    repo.git(&["mv", "old.txt", "new.txt"]);
    repo.write("new.txt", TEN_LINES.replace("7\n", "seven\n"));
    repo.git(&["add", "new.txt"]);

    let staged = diff(&repo, "new.txt", DiffTarget::Staged);
    assert_eq!(staged.rel_path, "new.txt");
    assert_eq!(staged.old_text, TEN_LINES);
    assert_eq!(changed_lines(&staged), ["-7", "+seven"]);
    assert_eq!(
        changed_lines(&diff(&repo, "new.txt", DiffTarget::Head)),
        ["-7", "+seven"]
    );
    assert!(
        diff(&repo, "new.txt", DiffTarget::Unstaged)
            .hunks
            .is_empty()
    );

    // The old path is simply gone.
    let old = diff(&repo, "old.txt", DiffTarget::Staged);
    assert_eq!(old.removed, 10);
    assert_eq!(old.new_text, "");
}

#[test]
fn line_endings_are_folded_before_comparing() {
    require_git!();
    let sandbox = Sandbox::new();
    let repo = sandbox.repo("crlf");
    repo.write("dos.txt", "one\r\ntwo\r\nthree\r\n");
    repo.commit_all("initial");

    // Saved with Unix line endings and one real change.
    repo.write("dos.txt", "one\nTWO\nthree\n");
    let unstaged = diff(&repo, "dos.txt", DiffTarget::Unstaged);
    assert_eq!(unstaged.old_text, "one\ntwo\nthree\n");
    assert_eq!(unstaged.new_text, "one\nTWO\nthree\n");
    assert_eq!(changed_lines(&unstaged), ["-two", "+TWO"]);

    assert_eq!(
        quark_git::base_text(&repo.path("dos.txt"))
            .unwrap()
            .as_deref(),
        Some("one\ntwo\nthree\n")
    );
    assert_eq!(
        quark_git::line_changes(&repo.path("dos.txt"), "one\nTWO\nthree\n").unwrap(),
        [range(Modified, 1, 2)]
    );
    assert!(
        quark_git::line_changes(&repo.path("dos.txt"), "one\ntwo\nthree\n")
            .unwrap()
            .is_empty()
    );
}

#[test]
fn odd_names_and_nested_paths_diff_like_any_other() {
    require_git!();
    let sandbox = Sandbox::new();
    let repo = sandbox.repo("names");
    let names: Vec<&str> = [
        "-dash.txt",
        "with space.txt",
        "ünï/日本語.txt",
        "a/b/c/deep.txt",
        "*.txt",
    ]
    .into_iter()
    .filter(|name| nameable(name))
    .collect();
    for name in &names {
        repo.write(name, "old\n");
    }
    repo.commit_all("initial");
    for &name in &names {
        repo.write(name, "new\n");
        let unstaged = diff(&repo, name, DiffTarget::Unstaged);
        assert_eq!(unstaged.rel_path, name);
        assert_eq!(unstaged.path, repo.path_string(name));
        assert_eq!(changed_lines(&unstaged), ["-old", "+new"], "{name}");
    }
}

#[test]
fn diffs_need_a_file_in_a_repository() {
    require_git!();
    let sandbox = Sandbox::new();
    let outside = sandbox.join("outside.txt");
    std::fs::write(&outside, "text\n").unwrap();
    let err = quark_git::diff_file(&outside, DiffTarget::Unstaged).unwrap_err();
    assert_eq!(err.kind, ErrorKind::NotFound);
    assert!(
        err.message.contains("not inside a Git repository"),
        "{}",
        err.message
    );

    let repo = sandbox.repo("dirs");
    repo.write("folder/file.txt", "x\n");
    let err = quark_git::diff_file(&repo.path("folder"), DiffTarget::Unstaged).unwrap_err();
    assert_eq!(err.kind, ErrorKind::InvalidInput);
    assert!(err.message.contains("is a folder"), "{}", err.message);
    let err = quark_git::diff_file(&repo.root, DiffTarget::Head).unwrap_err();
    assert_eq!(err.kind, ErrorKind::InvalidInput);

    // A path that is neither tracked nor on disk is an empty comparison.
    let nothing = diff(&repo, "never/existed.txt", DiffTarget::Head);
    assert!(nothing.hunks.is_empty() && !nothing.binary);
}

#[test]
fn a_conflicted_file_is_compared_with_our_side() {
    require_git!();
    let sandbox = Sandbox::new();
    let repo = sandbox.repo("conflict");
    repo.write("file.txt", "base\n");
    repo.commit_all("initial");
    repo.git(&["checkout", "--quiet", "-b", "topic"]);
    repo.write("file.txt", "theirs\n");
    repo.commit_all("topic");
    repo.git(&["checkout", "--quiet", "main"]);
    repo.write("file.txt", "ours\n");
    repo.commit_all("main");
    assert!(!repo.try_git(&["merge", "topic"]).0);

    let unstaged = diff(&repo, "file.txt", DiffTarget::Unstaged);
    assert_eq!(unstaged.old_text, "ours\n");
    assert!(unstaged.new_text.contains("<<<<<<<") && unstaged.new_text.contains("theirs"));
    assert!(unstaged.added >= 4);
    assert_eq!(
        quark_git::base_text(&repo.path("file.txt"))
            .unwrap()
            .as_deref(),
        Some("ours\n")
    );
}

#[cfg(unix)]
#[test]
fn a_symbolic_link_is_the_path_it_points_to() {
    require_git!();
    let sandbox = Sandbox::new();
    let repo = sandbox.repo("links");
    repo.write("target-a.txt", "a\n");
    repo.write("target-b.txt", "b\n");
    std::os::unix::fs::symlink("target-a.txt", repo.path("link")).unwrap();
    repo.commit_all("initial");
    repo.remove("link");
    std::os::unix::fs::symlink("target-b.txt", repo.path("link")).unwrap();

    let unstaged = diff(&repo, "link", DiffTarget::Unstaged);
    assert_eq!(unstaged.old_text, "target-a.txt");
    assert_eq!(unstaged.new_text, "target-b.txt");
    assert_eq!(changed_lines(&unstaged), ["-target-a.txt", "+target-b.txt"]);
}

#[test]
fn a_submodule_is_the_commit_it_is_pinned_to() {
    require_git!();
    let sandbox = Sandbox::new();
    let library = sandbox.repo("library");
    library.write("lib.txt", "v1\n");
    let first = library.commit_all("v1");
    let repo = sandbox.repo("app");
    repo.write("app.txt", "app\n");
    repo.commit_all("initial");
    repo.git(&[
        "submodule",
        "--quiet",
        "add",
        library.root.to_str().unwrap(),
        "lib",
    ]);
    repo.commit("add lib");

    // Move the submodule to a new commit of its own.
    let inner = TestRepo {
        root: repo.path("lib"),
    };
    inner.git(&["config", "user.name", "Test User"]);
    inner.git(&["config", "user.email", "test@example.com"]);
    inner.write("lib.txt", "v2\n");
    let second = inner.commit_all("v2");

    let unstaged = diff(&repo, "lib", DiffTarget::Unstaged);
    assert!(!unstaged.binary);
    assert_eq!(unstaged.old_text, format!("Subproject commit {first}\n"));
    assert_eq!(unstaged.new_text, format!("Subproject commit {second}\n"));
    assert_eq!((unstaged.added, unstaged.removed), (1, 1));
}

#[test]
fn base_text_is_the_index_version_else_the_head_version() {
    require_git!();
    let sandbox = Sandbox::new();
    let repo = sandbox.repo("base");
    let file = repo.path("file.txt");

    // Outside a repository, untracked, and before the first commit.
    assert_eq!(
        quark_git::base_text(&sandbox.join("elsewhere.txt")).unwrap(),
        None
    );
    repo.write("file.txt", "v1\n");
    assert_eq!(quark_git::base_text(&file).unwrap(), None);
    repo.git(&["add", "file.txt"]);
    assert_eq!(
        quark_git::base_text(&file).unwrap().as_deref(),
        Some("v1\n")
    );

    repo.commit("initial");
    repo.write("file.txt", "v2\n");
    assert_eq!(
        quark_git::base_text(&file).unwrap().as_deref(),
        Some("v1\n")
    );
    // Staging moves the baseline: the gutter shows what is not staged yet.
    repo.git(&["add", "file.txt"]);
    assert_eq!(
        quark_git::base_text(&file).unwrap().as_deref(),
        Some("v2\n")
    );
    repo.write("file.txt", "v3\n");
    assert_eq!(
        quark_git::base_text(&file).unwrap().as_deref(),
        Some("v2\n")
    );

    // Taken out of the index but still in HEAD: the HEAD version.
    repo.git(&["rm", "--quiet", "--cached", "--force", "file.txt"]);
    assert_eq!(
        quark_git::base_text(&file).unwrap().as_deref(),
        Some("v1\n")
    );

    // The file does not have to exist on disk.
    repo.git(&["reset", "--quiet", "--hard"]);
    repo.remove("file.txt");
    assert_eq!(
        quark_git::base_text(&file).unwrap().as_deref(),
        Some("v1\n")
    );
    assert_eq!(
        quark_git::base_text(&repo.path("missing.txt")).unwrap(),
        None
    );
    assert_eq!(quark_git::base_text(&repo.root).unwrap(), None);
}

#[test]
fn line_changes_compare_the_buffer_with_the_committed_text() {
    require_git!();
    let sandbox = Sandbox::new();
    let repo = sandbox.repo("gutter");
    repo.write("file.txt", TEN_LINES);
    repo.commit_all("initial");
    let file = repo.path("file.txt");
    let changes = |buffer: &str| quark_git::line_changes(&file, buffer).unwrap();

    // The buffer, not the file on disk, is what counts.
    assert!(changes(TEN_LINES).is_empty());
    assert_eq!(changes(&format!("0\n{TEN_LINES}")), [range(Added, 0, 1)]);
    assert_eq!(
        changes(&TEN_LINES.replace("5\n", "5\n5.1\n5.2\n")),
        [range(Added, 5, 7)]
    );
    assert_eq!(
        changes(&format!("{TEN_LINES}11\n12\n")),
        [range(Added, 10, 12)]
    );
    assert_eq!(
        changes(&TEN_LINES.replace("1\n2\n", "")),
        [range(Deleted, 0, 0)]
    );
    assert_eq!(
        changes(&TEN_LINES.replace("5\n6\n", "")),
        [range(Deleted, 4, 4)]
    );
    assert_eq!(
        changes(&TEN_LINES.replace("9\n10\n", "")),
        [range(Deleted, 8, 8)]
    );
    assert_eq!(
        changes(&TEN_LINES.replace("5\n", "five\n")),
        [range(Modified, 4, 5)]
    );
    assert_eq!(
        changes(
            &TEN_LINES
                .replace("2\n", "two\n")
                .replace("6\n7\n", "")
                .replace("10\n", "10\n11\n")
        ),
        [
            range(Modified, 1, 2),
            range(Deleted, 5, 5),
            range(Added, 8, 9)
        ]
    );
    assert_eq!(changes(""), [range(Deleted, 0, 0)]);

    // Untracked: everything is new. Outside a repository: nothing to say.
    repo.write("new.txt", "a\nb\nc\n");
    assert_eq!(
        quark_git::line_changes(&repo.path("new.txt"), "a\nb\nc\n").unwrap(),
        [range(Added, 0, 3)]
    );
    assert_eq!(
        quark_git::line_changes(&repo.path("new.txt"), "").unwrap(),
        [range(Added, 0, 1)]
    );
    assert!(
        quark_git::line_changes(&sandbox.join("elsewhere.txt"), "a\n")
            .unwrap()
            .is_empty()
    );
}

#[test]
fn a_commit_is_compared_with_its_first_parent() {
    require_git!();
    let sandbox = Sandbox::new();
    let repo = sandbox.repo("history");
    repo.write("file.txt", TEN_LINES);
    repo.write("doomed.txt", "bye\n");
    repo.write("moving.txt", "a file\nthat will\nbe renamed\nlater on\n");
    let first = repo.commit_all("first");

    repo.write("file.txt", TEN_LINES.replace("3\n", "three\n"));
    repo.write("dir/added.txt", "hello\n");
    repo.remove("doomed.txt");
    repo.git(&["mv", "moving.txt", "moved.txt"]);
    repo.write("moved.txt", "a file\nthat was\nbe renamed\nlater on\n");
    let second = repo.commit_all("second");

    let commit_diff = |commit: &str, rel_path: &str| {
        quark_git::diff_commit_file(&repo.root, commit, rel_path).unwrap()
    };

    let modified = commit_diff(&second, "file.txt");
    assert_eq!(modified.rel_path, "file.txt");
    assert_eq!(modified.path, repo.path_string("file.txt"));
    assert_eq!(changed_lines(&modified), ["-3", "+three"]);
    assert_eq!(modified.old_text, TEN_LINES);

    assert_eq!(
        changed_lines(&commit_diff(&second, "dir/added.txt")),
        ["+hello"]
    );
    assert_eq!(changed_lines(&commit_diff(&second, "doomed.txt")), ["-bye"]);
    // Renamed in this commit: compared with the old path.
    assert_eq!(
        changed_lines(&commit_diff(&second, "moved.txt")),
        ["-that will", "+that was"]
    );
    // An untouched file has no changes.
    let repo_rel = commit_diff(&first, "file.txt");
    assert_eq!(repo_rel.added, 10, "the first commit adds everything");
    assert_eq!(repo_rel.old_text, "");

    // Any way of naming the commit works, from any directory inside.
    let by_name = quark_git::diff_commit_file(&repo.path("dir"), "HEAD", "file.txt").unwrap();
    assert_eq!(by_name, modified);
    let short = &second[..10];
    assert_eq!(commit_diff(short, "file.txt"), modified);
    assert_eq!(commit_diff("main", "file.txt"), modified);

    let err = quark_git::diff_commit_file(&repo.root, "no-such-revision", "file.txt").unwrap_err();
    assert_eq!(err.kind, ErrorKind::NotFound);
    let err = quark_git::diff_commit_file(&repo.root, "", "file.txt").unwrap_err();
    assert_eq!(err.kind, ErrorKind::InvalidInput);
}

#[test]
fn the_files_of_a_commit_are_listed_with_their_kind_of_change() {
    require_git!();
    let sandbox = Sandbox::new();
    let repo = sandbox.repo("files");
    repo.write("kept.txt", TEN_LINES);
    repo.write("doomed.txt", "bye\n");
    repo.write("moving.txt", "a file\nthat will\nbe renamed\nlater on\n");
    let first = repo.commit_all("first");

    let files = quark_git::commit_files(&repo.root, &first).unwrap();
    assert_eq!(
        summarize(&files),
        [
            ("doomed.txt".to_owned(), Some(GitChange::Added), None),
            ("kept.txt".to_owned(), Some(GitChange::Added), None),
            ("moving.txt".to_owned(), Some(GitChange::Added), None),
        ]
    );
    assert_eq!(files[0].path, repo.path_string("doomed.txt"));

    repo.write("kept.txt", TEN_LINES.replace("3\n", "three\n"));
    repo.write("new dir/deep/added.txt", "hello\n");
    repo.remove("doomed.txt");
    repo.git(&["mv", "moving.txt", "moved.txt"]);
    let second = repo.commit_all("second");

    let files = quark_git::commit_files(&repo.root, &second).unwrap();
    assert_eq!(
        summarize(&files),
        [
            ("doomed.txt".to_owned(), Some(GitChange::Deleted), None),
            ("kept.txt".to_owned(), Some(GitChange::Modified), None),
            ("moved.txt".to_owned(), Some(GitChange::Renamed), None),
            (
                "new dir/deep/added.txt".to_owned(),
                Some(GitChange::Added),
                None
            ),
        ]
    );
    let moved = files.iter().find(|f| f.rel_path == "moved.txt").unwrap();
    assert_eq!(moved.old_rel_path.as_deref(), Some("moving.txt"));
    assert_eq!(files[3].path, repo.path_string("new dir/deep/added.txt"));

    // A merge is shown against its first parent: what it brought in.
    repo.git(&["checkout", "--quiet", "-b", "topic", &first]);
    repo.write("topic.txt", "topic\n");
    repo.commit_all("topic work");
    repo.git(&["checkout", "--quiet", "main"]);
    repo.git(&["merge", "--quiet", "--no-ff", "--no-edit", "topic"]);
    let files = quark_git::commit_files(&repo.root, "HEAD").unwrap();
    assert_eq!(
        summarize(&files),
        [("topic.txt".to_owned(), Some(GitChange::Added), None)]
    );

    assert_eq!(
        quark_git::commit_files(&repo.root, "nope")
            .unwrap_err()
            .kind,
        ErrorKind::NotFound
    );
}
