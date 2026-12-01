// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! Throw-away repositories for the tests.
//!
//! Everything happens in the system's temporary directory and is isolated
//! from the machine the tests run on: Git gets an empty global configuration,
//! no system configuration, no hooks and no identity other than the one a
//! test gives its repository, and nothing inherited from the environment can
//! point it at another repository.

// Shared by several test binaries, each of which uses only part of it.
#![allow(dead_code)]

use std::{
    ffi::OsString,
    path::{Path, PathBuf},
    sync::{
        Mutex, Once,
        atomic::{AtomicU64, Ordering},
    },
};

use quark_protocol::git::{GitChange, GitFileStatus, GitStatus};
use tempfile::TempDir;

/// Skip the calling test, with a message, when Git is not installed.
macro_rules! require_git {
    () => {
        if !$crate::support::git_available() {
            eprintln!("skipped: the git executable is not installed");
            return;
        }
    };
}
pub(crate) use require_git;

/// Variables that must not leak from the environment the tests were started
/// in (a Git hook, a shell with a custom identity …) into the repositories
/// they create.
const SCRUBBED: &[&str] = &[
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_INDEX_FILE",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_COMMON_DIR",
    "GIT_NAMESPACE",
    "GIT_PREFIX",
    "GIT_CONFIG",
    "GIT_CONFIG_SYSTEM",
    "GIT_CONFIG_COUNT",
    "GIT_CONFIG_PARAMETERS",
    "GIT_AUTHOR_NAME",
    "GIT_AUTHOR_EMAIL",
    "GIT_AUTHOR_DATE",
    "GIT_COMMITTER_NAME",
    "GIT_COMMITTER_EMAIL",
    "GIT_COMMITTER_DATE",
    "EMAIL",
    "GIT_TEMPLATE_DIR",
    "GIT_SSH",
    "GIT_SSH_COMMAND",
    "GIT_ASKPASS",
    "SSH_ASKPASS",
    "GIT_EDITOR",
    "GIT_SEQUENCE_EDITOR",
];

/// The global Git configuration every test runs with.
const GLOBAL_CONFIG: &str = "\
[init]
\tdefaultBranch = main
[core]
\tautocrlf = false
[commit]
\tgpgSign = false
[tag]
\tgpgSign = false
[protocol \"file\"]
\tallow = always
[advice]
\tdetachedHead = false
[gc]
\tauto = 0
[maintenance]
\tauto = false
";

/// The directory holding the configuration, home and trash the tests use
/// instead of the real ones. Its name is fixed for the lifetime of the
/// process because the environment refers to it.
fn fixture_dir() -> PathBuf {
    std::env::temp_dir().join(format!("quark-git-tests-{}", std::process::id()))
}

/// How many [`Sandbox`]es are alive. The fixture directory exists while
/// there is at least one, and is removed with the last.
static SANDBOXES: Mutex<usize> = Mutex::new(0);

fn create_fixture() {
    let dir = fixture_dir();
    for sub in ["home", "xdg-config", "xdg-data"] {
        std::fs::create_dir_all(dir.join(sub)).expect("create the test fixture directory");
    }
    std::fs::write(dir.join("gitconfig"), GLOBAL_CONFIG).expect("write the test Git configuration");
}

/// Point the process — and with it gitoxide, `quark-proc` and every child
/// process — at the fixture. Runs once, before the first repository is
/// created.
fn isolate_environment() {
    static ISOLATE: Once = Once::new();
    ISOLATE.call_once(|| {
        let dir = fixture_dir();
        let set: [(&str, OsString); 8] = [
            ("GIT_CONFIG_GLOBAL", dir.join("gitconfig").into()),
            ("GIT_CONFIG_NOSYSTEM", "1".into()),
            ("XDG_CONFIG_HOME", dir.join("xdg-config").into()),
            ("XDG_DATA_HOME", dir.join("xdg-data").into()),
            ("HOME", dir.join("home").into()),
            // Never look for a repository above the temporary directory.
            ("GIT_CEILING_DIRECTORIES", std::env::temp_dir().into()),
            // `quark-proc` would otherwise start the developer's login shell
            // to learn its PATH.
            ("QUARK_NO_SHELL_ENV", "1".into()),
            ("LC_ALL", "C".into()),
        ];
        // SAFETY: this runs exactly once, under `Once`, at the very start of
        // the first test that needs a repository — before this crate or
        // `quark-proc` have read the environment and before any child
        // process exists. The other test threads are either waiting on the
        // same `Once` or have not touched Git yet, and nothing reads the
        // environment through the C library at this point.
        unsafe {
            for name in SCRUBBED {
                std::env::remove_var(name);
            }
            for (name, value) in set {
                std::env::set_var(name, value);
            }
        }
        // Take the snapshot of the environment that child processes get now
        // that it is clean.
        quark_proc::init();
    });
}

/// Whether the `git` executable can be found.
pub fn git_available() -> bool {
    isolate_environment();
    quark_proc::exists("git")
}

/// A temporary directory that repositories are created in. Dropping it
/// deletes everything.
pub struct Sandbox {
    dir: TempDir,
}

impl Sandbox {
    pub fn new() -> Self {
        {
            let mut alive = SANDBOXES
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            if *alive == 0 {
                create_fixture();
            }
            *alive += 1;
        }
        isolate_environment();
        let dir = tempfile::Builder::new()
            .prefix("quark-git-")
            .tempdir()
            .expect("create a temporary directory");
        let sandbox = Self { dir };
        // The tests run Git commands in here. If the temporary directory
        // were part of a repository they would act on that one.
        assert!(
            quark_git::repo_root(sandbox.path()).is_none(),
            "the temporary directory {} is inside a Git repository; refusing to run",
            sandbox.path().display()
        );
        sandbox
    }

    /// The directory itself.
    pub fn path(&self) -> &Path {
        self.dir.path()
    }

    /// A path below the directory. `name` is written with `/` and spelt
    /// the platform's way in the result, as the paths Quark reports are.
    pub fn join(&self, name: &str) -> PathBuf {
        let mut path = self.path().to_path_buf();
        path.extend(name.split('/'));
        path
    }

    /// A new repository with one identity configured, in the sub-directory
    /// `name`.
    pub fn repo(&self, name: &str) -> TestRepo {
        let root = self.join(name);
        std::fs::create_dir_all(&root).expect("create the repository directory");
        let repo = TestRepo { root };
        repo.git(&["init", "--quiet"]);
        repo.identify();
        repo
    }

    /// A bare repository to push to and fetch from.
    pub fn bare(&self, name: &str) -> PathBuf {
        let root = self.join(name);
        std::fs::create_dir_all(&root).expect("create the bare repository directory");
        run_git(&root, &["init", "--quiet", "--bare"], &[]);
        root
    }

    /// A clone of the repository at `source`, in the sub-directory `name`.
    pub fn clone_of(&self, source: &Path, name: &str) -> TestRepo {
        let root = self.join(name);
        let source = source.to_str().expect("unicode path");
        let target = root.to_str().expect("unicode path");
        run_git(self.path(), &["clone", "--quiet", source, target], &[]);
        let repo = TestRepo { root };
        repo.identify();
        repo
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        let mut alive = SANDBOXES
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        *alive = alive.saturating_sub(1);
        if *alive == 0 {
            let _ = std::fs::remove_dir_all(fixture_dir());
        }
    }
}

/// A repository in a [`Sandbox`], with helpers to set scenes up using the
/// real `git`.
pub struct TestRepo {
    pub root: PathBuf,
}

/// A clock for commits made by the helpers: every commit is a minute later
/// than the one before, so that history has one unambiguous order.
static CLOCK: AtomicU64 = AtomicU64::new(1_700_000_000);

impl TestRepo {
    fn identify(&self) {
        self.git(&["config", "user.name", "Test User"]);
        self.git(&["config", "user.email", "test@example.com"]);
    }

    /// Run `git` in the repository; panics with its output when it fails.
    pub fn git(&self, args: &[&str]) -> String {
        run_git(&self.root, args, &[])
    }

    /// Run `git` in the repository and report whether it succeeded, with
    /// everything it printed.
    pub fn try_git(&self, args: &[&str]) -> (bool, String) {
        try_run_git(&self.root, args, &[])
    }

    /// The absolute path of `rel_path`.
    pub fn path(&self, rel_path: &str) -> PathBuf {
        let mut path = self.root.clone();
        path.extend(rel_path.split('/'));
        path
    }

    /// The absolute path of `rel_path` as the protocol carries it.
    pub fn path_string(&self, rel_path: &str) -> String {
        self.path(rel_path).to_string_lossy().into_owned()
    }

    /// Create or overwrite a file, creating its parent directories.
    pub fn write(&self, rel_path: &str, content: impl AsRef<[u8]>) {
        let path = self.path(rel_path);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("create parent directories");
        }
        std::fs::write(&path, content).expect("write a file");
    }

    pub fn read(&self, rel_path: &str) -> String {
        std::fs::read_to_string(self.path(rel_path)).expect("read a file")
    }

    pub fn remove(&self, rel_path: &str) {
        std::fs::remove_file(self.path(rel_path)).expect("remove a file");
    }

    pub fn exists(&self, rel_path: &str) -> bool {
        std::fs::symlink_metadata(self.path(rel_path)).is_ok()
    }

    /// Stage everything and commit it; returns the id of the new commit.
    pub fn commit_all(&self, message: &str) -> String {
        self.git(&["add", "--all"]);
        self.commit(message)
    }

    /// Commit what is staged; returns the id of the new commit.
    pub fn commit(&self, message: &str) -> String {
        let date = format!("{} +0000", CLOCK.fetch_add(60, Ordering::SeqCst));
        run_git(
            &self.root,
            &["commit", "--quiet", "--allow-empty", "-m", message],
            &[("GIT_AUTHOR_DATE", &date), ("GIT_COMMITTER_DATE", &date)],
        );
        self.head()
    }

    /// The full id of `HEAD`.
    pub fn head(&self) -> String {
        self.git(&["rev-parse", "HEAD"]).trim().to_owned()
    }

    /// `git status --porcelain`, for cross-checking.
    pub fn porcelain(&self) -> String {
        self.git(&["status", "--porcelain"])
    }

    /// The status as this crate reports it.
    pub fn status(&self) -> GitStatus {
        quark_git::status(&self.root).expect("status")
    }

    /// The changed files as `(rel_path, staged, unstaged)`.
    pub fn changes(&self) -> Vec<(String, Option<GitChange>, Option<GitChange>)> {
        summarize(&self.status().files)
    }
}

/// Whether a file can be called `name` (or, with `/`, be at that path) on
/// this system. Windows has no file names with `* ? " < > |`, a colon or a
/// control character in them, so the tests about such names leave them out
/// there.
pub fn nameable(name: &str) -> bool {
    !cfg!(windows)
        || !name
            .chars()
            .any(|c| c.is_control() || r#"*?"<>|:"#.contains(c))
}

/// Status entries as `(rel_path, staged, unstaged)`.
pub fn summarize(files: &[GitFileStatus]) -> Vec<(String, Option<GitChange>, Option<GitChange>)> {
    files
        .iter()
        .map(|file| (file.rel_path.clone(), file.staged, file.unstaged))
        .collect()
}

/// One expected status entry.
pub fn change(
    rel_path: &str,
    staged: Option<GitChange>,
    unstaged: Option<GitChange>,
) -> (String, Option<GitChange>, Option<GitChange>) {
    (rel_path.to_owned(), staged, unstaged)
}

fn run_git(dir: &Path, args: &[&str], env: &[(&str, &str)]) -> String {
    let (ok, output) = try_run_git(dir, args, env);
    assert!(ok, "git {args:?} failed in {}:\n{output}", dir.display());
    output
}

fn try_run_git(dir: &Path, args: &[&str], env: &[(&str, &str)]) -> (bool, String) {
    isolate_environment();
    let output = quark_proc::command("git")
        .current_dir(dir)
        .args(args)
        .envs(env.iter().copied())
        .stdin(std::process::Stdio::null())
        .output()
        .expect("start git");
    let mut text = String::from_utf8_lossy(&output.stdout).into_owned();
    if !output.status.success() {
        text.push_str(&String::from_utf8_lossy(&output.stderr));
    }
    (output.status.success(), text)
}
