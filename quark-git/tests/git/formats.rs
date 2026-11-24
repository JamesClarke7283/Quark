// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! Repository formats and settings off the beaten track.

use quark_protocol::{
    ErrorKind,
    git::{
        DiffTarget,
        GitChange::{Added, Modified, Untracked},
    },
};

use crate::support::{Sandbox, TestRepo, change, require_git};

/// One commit, then a change of every common kind.
fn scene(repo: &TestRepo) {
    repo.write("a.txt", "one\n");
    repo.write("dir/b.txt", "one\n");
    repo.commit_all("initial");
    repo.write("a.txt", "two\n");
    repo.write("new.txt", "new\n");
    repo.write("dir/c.txt", "c\n");
    repo.git(&["add", "dir/c.txt"]);
}

fn scene_changes() -> [(
    String,
    Option<quark_protocol::git::GitChange>,
    Option<quark_protocol::git::GitChange>,
); 3] {
    [
        change("a.txt", None, Some(Modified)),
        change("dir/c.txt", Some(Added), None),
        change("new.txt", None, Some(Untracked)),
    ]
}

/// A repository created with extra `git init` options, or `None` when the
/// installed Git does not know them.
fn init_with(sandbox: &Sandbox, name: &str, option: &str) -> Option<TestRepo> {
    let root = sandbox.join(name);
    std::fs::create_dir_all(&root).unwrap();
    let repo = TestRepo { root };
    let (ok, output) = repo.try_git(&["init", "--quiet", option]);
    if !ok {
        eprintln!("skipped: this git does not support {option}: {output}");
        return None;
    }
    repo.git(&["config", "user.name", "Test User"]);
    repo.git(&["config", "user.email", "test@example.com"]);
    Some(repo)
}

#[test]
fn index_variants_are_read() {
    require_git!();
    let sandbox = Sandbox::new();

    let repo = sandbox.repo("split-index");
    scene(&repo);
    repo.git(&["update-index", "--split-index"]);
    repo.write("dir/d.txt", "d\n");
    repo.git(&["add", "dir/d.txt"]);
    assert_eq!(
        repo.changes(),
        [
            change("a.txt", None, Some(Modified)),
            change("dir/c.txt", Some(Added), None),
            change("dir/d.txt", Some(Added), None),
            change("new.txt", None, Some(Untracked)),
        ]
    );

    let repo = sandbox.repo("index-v4");
    scene(&repo);
    repo.git(&["update-index", "--index-version", "4"]);
    assert_eq!(repo.changes(), scene_changes());

    let repo = sandbox.repo("untracked-cache");
    repo.git(&["config", "core.untrackedCache", "true"]);
    scene(&repo);
    repo.git(&["status"]);
    assert_eq!(repo.changes(), scene_changes());
}

#[test]
fn sha256_repositories_work() {
    require_git!();
    let sandbox = Sandbox::new();
    let Some(repo) = init_with(&sandbox, "sha256", "--object-format=sha256") else {
        return;
    };
    scene(&repo);
    assert_eq!(repo.changes(), scene_changes());
    let head = repo.head();
    assert_eq!(head.len(), 64);

    let commits = quark_git::log(&repo.root, 0, 10, None).unwrap();
    assert_eq!(commits[0].id, head);
    let diff = quark_git::diff_file(&repo.path("a.txt"), DiffTarget::Head).unwrap();
    assert_eq!((diff.added, diff.removed), (1, 1));
    let blame = quark_git::blame(&repo.path("dir/b.txt")).unwrap();
    assert_eq!(blame[0].commit, head);
    let uncommitted = quark_git::blame(&repo.path("a.txt")).unwrap();
    assert_eq!(uncommitted[0].commit, "0".repeat(64));

    quark_git::stage_all(&repo.root).unwrap();
    let commit = quark_git::commit(
        &repo.root,
        &quark_protocol::git::CommitOptions {
            message: "second".into(),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(commit.id.len(), 64);
    assert_eq!(commit.parents, [head]);
}

#[test]
fn reftable_repositories_are_refused_with_a_way_out() {
    require_git!();
    let sandbox = Sandbox::new();
    let Some(repo) = init_with(&sandbox, "reftable", "--ref-format=reftable") else {
        return;
    };
    scene(&repo);

    let err = quark_git::status(&repo.root).unwrap_err();
    assert_eq!(err.kind, ErrorKind::Unsupported);
    assert!(err.message.contains("reftable"), "{}", err.message);
    assert!(
        err.message.contains("git refs migrate --ref-format=files"),
        "{}",
        err.message
    );
    assert_eq!(
        quark_git::log(&repo.root, 0, 1, None).unwrap_err().kind,
        ErrorKind::Unsupported
    );
    assert_eq!(
        quark_git::stage_all(&repo.root).unwrap_err().kind,
        ErrorKind::Unsupported
    );
    // It is a repository all the same, and the gutter stays quiet about it.
    assert_eq!(
        quark_git::repo_root(&repo.path("a.txt")).unwrap(),
        repo.root
    );
    assert_eq!(quark_git::base_text(&repo.path("a.txt")).unwrap(), None);
    assert!(
        quark_git::line_changes(&repo.path("a.txt"), "x\n")
            .unwrap()
            .is_empty()
    );
}

#[test]
fn sparse_checkouts_work_unless_the_index_is_sparse_too() {
    require_git!();
    let sandbox = Sandbox::new();
    let repo = sandbox.repo("sparse");
    repo.write("a.txt", "one\n");
    repo.write("kept/b.txt", "one\n");
    repo.write("dropped/c.txt", "one\n");
    repo.commit_all("initial");
    let (ok, output) = repo.try_git(&[
        "sparse-checkout",
        "set",
        "--cone",
        "--no-sparse-index",
        "kept",
    ]);
    if !ok {
        eprintln!("skipped: this git has no cone-mode sparse checkout: {output}");
        return;
    }
    assert!(!repo.exists("dropped/c.txt"));
    assert!(repo.changes().is_empty(), "{:?}", repo.changes());
    repo.write("kept/b.txt", "two\n");
    assert_eq!(repo.changes(), [change("kept/b.txt", None, Some(Modified))]);

    let (ok, _) = repo.try_git(&["sparse-checkout", "reapply", "--sparse-index"]);
    if !ok {
        return;
    }
    let err = quark_git::status(&repo.root).unwrap_err();
    assert_eq!(err.kind, ErrorKind::Unsupported);
    assert!(err.message.contains("sparse index"), "{}", err.message);
    assert!(
        err.message
            .contains("git sparse-checkout reapply --no-sparse-index"),
        "{}",
        err.message
    );
    assert_eq!(
        quark_git::base_text(&repo.path("kept/b.txt")).unwrap(),
        None
    );
    // History does not involve the index.
    assert_eq!(quark_git::log(&repo.root, 0, 10, None).unwrap().len(), 1);

    // The advice works.
    repo.git(&["sparse-checkout", "reapply", "--no-sparse-index"]);
    assert_eq!(repo.changes(), [change("kept/b.txt", None, Some(Modified))]);
}

#[test]
fn the_users_status_settings_are_respected() {
    require_git!();
    let sandbox = Sandbox::new();
    let repo = sandbox.repo("settings");
    scene(&repo);
    repo.write("fresh/deep/x.txt", "x\n");

    // By default an untracked directory is one entry.
    assert!(
        repo.changes()
            .contains(&change("fresh/", None, Some(Untracked)))
    );

    repo.git(&["config", "status.showUntrackedFiles", "all"]);
    assert!(
        repo.changes()
            .contains(&change("fresh/deep/x.txt", None, Some(Untracked)))
    );

    repo.git(&["config", "status.showUntrackedFiles", "no"]);
    assert_eq!(
        repo.changes(),
        [
            change("a.txt", None, Some(Modified)),
            change("dir/c.txt", Some(Added), None)
        ]
    );

    // Files the user told Git not to look at are not reported.
    repo.git(&["config", "--unset", "status.showUntrackedFiles"]);
    repo.git(&["update-index", "--assume-unchanged", "a.txt"]);
    assert!(!repo.changes().iter().any(|c| c.0 == "a.txt"));
    repo.git(&["update-index", "--no-assume-unchanged", "a.txt"]);
    repo.git(&["update-index", "--skip-worktree", "a.txt"]);
    assert!(!repo.changes().iter().any(|c| c.0 == "a.txt"));
}

#[test]
fn line_ending_conversion_does_not_make_files_look_modified() {
    require_git!();
    let sandbox = Sandbox::new();
    let repo = sandbox.repo("autocrlf");
    repo.git(&["config", "core.autocrlf", "true"]);
    repo.write("a.txt", "one\r\ntwo\r\n");
    repo.commit_all("stored with unix line endings");
    assert_eq!(repo.git(&["cat-file", "-p", "HEAD:a.txt"]), "one\ntwo\n");
    assert!(repo.changes().is_empty(), "{:?}", repo.changes());

    repo.write("a.txt", "one\r\nTWO\r\n");
    assert_eq!(repo.changes(), [change("a.txt", None, Some(Modified))]);
    let diff = quark_git::diff_file(&repo.path("a.txt"), DiffTarget::Unstaged).unwrap();
    assert_eq!((diff.added, diff.removed), (1, 1));
    assert_eq!(
        (diff.old_text.as_str(), diff.new_text.as_str()),
        ("one\ntwo\n", "one\nTWO\n")
    );
}

#[test]
fn a_repository_inside_another_is_one_untracked_entry() {
    require_git!();
    let sandbox = Sandbox::new();
    let repo = sandbox.repo("outer");
    repo.write("a.txt", "one\n");
    repo.commit_all("initial");
    let inner = sandbox.repo("outer/inner");
    inner.write("x.txt", "x\n");
    inner.commit_all("inner");
    inner.write("y.txt", "y\n");

    assert_eq!(repo.changes(), [change("inner/", None, Some(Untracked))]);
    // Seen from inside, it is its own repository.
    let status = quark_git::status(&inner.path("x.txt")).unwrap();
    assert_eq!(status.root, inner.root.to_string_lossy());
    assert_eq!(status.files.len(), 1);
}

#[test]
fn a_damaged_repository_is_an_error_not_a_crash() {
    require_git!();
    let sandbox = Sandbox::new();
    let repo = sandbox.repo("damaged-index");
    scene(&repo);
    std::fs::write(repo.path(".git/index"), b"garbage").unwrap();
    let err = quark_git::status(&repo.root).unwrap_err();
    assert_eq!(err.kind, ErrorKind::Other);
    assert!(
        err.message.starts_with("Could not read the index"),
        "{}",
        err.message
    );
    assert!(quark_git::diff_file(&repo.path("a.txt"), DiffTarget::Unstaged).is_err());
    // What does not need the index still works.
    assert_eq!(quark_git::log(&repo.root, 0, 10, None).unwrap().len(), 1);
    assert_eq!(quark_git::branches(&repo.root).unwrap().len(), 1);

    let repo = sandbox.repo("damaged-head");
    scene(&repo);
    std::fs::write(repo.path(".git/HEAD"), b"garbage").unwrap();
    // Without a HEAD, Git itself no longer sees a repository here.
    let status = quark_git::status(&repo.root);
    assert!(
        matches!(&status, Ok(status) if !status.is_repo) || status.is_err(),
        "{status:?}"
    );

    let repo = sandbox.repo("missing-object");
    scene(&repo);
    let head = repo.head();
    let object = repo.path(&format!(".git/objects/{}/{}", &head[..2], &head[2..]));
    std::fs::remove_file(object).unwrap();
    assert!(quark_git::log(&repo.root, 0, 10, None).is_err());
    assert!(quark_git::status(&repo.root).is_err());
}

#[cfg(unix)]
#[test]
fn a_project_reached_through_a_symbolic_link_keeps_its_spelling() {
    require_git!();
    let sandbox = Sandbox::new();
    let real = sandbox.repo("real-location");
    real.write("src/a.txt", "one\n");
    real.commit_all("initial");
    let link = sandbox.join("link");
    std::os::unix::fs::symlink(&real.root, &link).unwrap();
    let linked = TestRepo { root: link.clone() };
    linked.write("src/a.txt", "two\n");
    linked.write("src/new.txt", "new\n");

    // The interface compares paths as text, so they come back the way they
    // went in.
    let status = quark_git::status(&link.join("src/a.txt")).unwrap();
    assert_eq!(status.root, link.to_string_lossy());
    assert_eq!(
        status.files[0].path,
        link.join("src/a.txt").to_string_lossy()
    );
    assert_eq!(quark_git::repo_root(&link.join("src")).unwrap(), link);

    let diff = quark_git::diff_file(&link.join("src/a.txt"), DiffTarget::Unstaged).unwrap();
    assert_eq!(diff.rel_path, "src/a.txt");
    assert_eq!(diff.path, link.join("src/a.txt").to_string_lossy());

    // Mixing the two spellings of the same place is fine.
    quark_git::stage(&link, &[real.path("src/a.txt"), link.join("src/new.txt")]).unwrap();
    assert_eq!(
        linked.changes(),
        [
            change("src/a.txt", Some(Modified), None),
            change("src/new.txt", Some(Added), None)
        ]
    );
    quark_git::unstage(&real.root, &[link.join("src/a.txt")]).unwrap();
    assert!(
        linked
            .changes()
            .contains(&change("src/a.txt", None, Some(Modified)))
    );
    assert_eq!(
        quark_git::base_text(&link.join("src/a.txt"))
            .unwrap()
            .as_deref(),
        Some("one\n")
    );
}
