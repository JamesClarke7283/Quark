// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! What a workspace ignores, decided in one place.
//!
//! The explorer's dimmed entries, "go to file", search, project detection and
//! the file watcher must all agree on which files are ignored. They all get
//! their answer here: [`walk_builder`] configures directory walks and
//! [`IgnoreRules`] answers questions about single paths with the very same
//! configuration (the `ignore` crate evaluates both with one rule engine).
//!
//! # The rules
//!
//! * `.gitignore` files (nested ones too), `.git/info/exclude` and the user's
//!   global excludes file apply, with Git's precedence.
//! * Inside a repository the rules stop at the repository's root, exactly as
//!   they do for Git: a `.gitignore` in an unrelated parent directory (a
//!   dot-files repository in the home directory, say) has no effect.
//! * Outside a repository the `.gitignore` files at and below the root still
//!   apply. A folder that is not under version control yet, or was unpacked
//!   from an archive, should not have its `node_modules` searched either.
//! * `.git` itself is never part of a workspace's content.
//! * Dot-files are *not* ignored and `.ignore` files are not read: they are a
//!   convention of command-line search tools, not of Git.

use std::path::{Component, Path, PathBuf};

use ignore::{IncrementalIgnore, WalkBuilder};
use parking_lot::Mutex;

/// The name of Git's directory (or, in linked work trees, pointer file).
pub(crate) const GIT_DIR: &str = ".git";

/// A directory walk over `root` that honours the workspace's ignore rules.
///
/// `.git` directories are skipped through a filter; callers that install
/// their own [`WalkBuilder::filter_entry`] replace that filter and must keep
/// the `.git` check (see [`is_git_entry`]).
pub(crate) fn walk_builder(root: &Path) -> WalkBuilder {
    let mut builder = base_builder(root);
    builder.filter_entry(|entry| !is_git_entry(entry.file_name()));
    builder
}

/// True for a directory entry called `.git`.
pub(crate) fn is_git_entry(name: &std::ffi::OsStr) -> bool {
    name == GIT_DIR
}

fn base_builder(root: &Path) -> WalkBuilder {
    let in_repository = repository_root(root).is_some();
    let mut builder = WalkBuilder::new(root);
    builder
        .hidden(false)
        .ignore(false)
        .git_ignore(true)
        .git_exclude(true)
        .git_global(true)
        // Parent directories are consulted only up to the repository root,
        // which the walker can find only when it is told to look for one.
        .parents(in_repository)
        .require_git(in_repository)
        .follow_links(false)
        // Anchored patterns of the global excludes file are relative to the
        // work tree, not to wherever the application was started from.
        .current_dir(root);
    builder
}

/// The closest directory at or above `start` that holds a repository marker
/// (`.git` as a directory or pointer file, or Jujutsu's `.jj`).
pub(crate) fn repository_root(start: &Path) -> Option<&Path> {
    start
        .ancestors()
        .find(|dir| dir.join(GIT_DIR).exists() || dir.join(".jj").is_dir())
}

/// Where Git keeps the state of the repository a directory belongs to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct GitLayout {
    /// The directory that contains `.git`.
    pub work_tree: PathBuf,
    /// The directory holding `HEAD` and `index` for this work tree.
    pub git_dir: PathBuf,
    /// The directory holding `refs`, `packed-refs` and `config`. The same as
    /// `git_dir` except in linked work trees.
    pub common_dir: PathBuf,
}

/// Find the Git repository `start` lies in by walking up to the first
/// directory that contains `.git`.
///
/// `.git` may be a directory or, for linked work trees and submodules, a file
/// that points at the real directory.
pub(crate) fn git_layout(start: &Path) -> Option<GitLayout> {
    for dir in start.ancestors() {
        let dot_git = dir.join(GIT_DIR);
        let Ok(meta) = std::fs::metadata(&dot_git) else {
            continue;
        };
        if meta.is_dir() {
            return Some(GitLayout {
                work_tree: dir.to_path_buf(),
                git_dir: dot_git.clone(),
                common_dir: dot_git,
            });
        }
        // A pointer file: `gitdir: <path>`, relative to the work tree.
        let Some(git_dir) = std::fs::read_to_string(&dot_git)
            .ok()
            .and_then(|text| parse_git_pointer(&text))
            .map(|target| crate::util::canonical(&dir.join(target)))
        else {
            // Something unrelated that happens to be called `.git`.
            continue;
        };
        if !git_dir.is_dir() {
            continue;
        }
        // Linked work trees keep shared state in the main repository, named
        // by a `commondir` file relative to their own Git directory.
        let common_dir = std::fs::read_to_string(git_dir.join("commondir"))
            .ok()
            .map(|text| crate::util::canonical(&git_dir.join(text.trim())))
            .filter(|path| path.is_dir())
            .unwrap_or_else(|| git_dir.clone());
        return Some(GitLayout {
            work_tree: dir.to_path_buf(),
            git_dir,
            common_dir,
        });
    }
    None
}

fn parse_git_pointer(text: &str) -> Option<PathBuf> {
    let target = text.lines().next()?.strip_prefix("gitdir:")?.trim();
    (!target.is_empty()).then(|| PathBuf::from(target))
}

/// True when `rel`, a path relative to a workspace root, names `.git` or
/// something inside it at any depth (nested repositories included).
pub(crate) fn in_git_dir(rel: &Path) -> bool {
    rel.components()
        .any(|component| matches!(component, Component::Normal(name) if name == GIT_DIR))
}

/// Answers "is this path ignored?" for one workspace root.
///
/// Rules are read lazily, one directory at a time, and then kept. Call
/// [`IgnoreRules::reload`] when an ignore file changes.
pub(crate) struct IgnoreRules {
    root: PathBuf,
    matcher: Mutex<Option<IncrementalIgnore>>,
}

impl IgnoreRules {
    /// Rules for the workspace rooted at `root` (an absolute path).
    pub(crate) fn new(root: &Path) -> Self {
        Self {
            root: root.to_path_buf(),
            matcher: Mutex::new(build_matcher(root)),
        }
    }

    /// The workspace root the rules belong to.
    pub(crate) fn root(&self) -> &Path {
        &self.root
    }

    /// Forget everything read so far, so that edited ignore files, a new
    /// `.git` directory and the like take effect.
    pub(crate) fn reload(&self) {
        *self.matcher.lock() = build_matcher(&self.root);
    }

    /// A walk over the whole workspace that skips what these rules ignore.
    pub(crate) fn walk_builder(&self) -> WalkBuilder {
        walk_builder(&self.root)
    }

    /// Whether the absolute path `path` is ignored. `is_dir` says what the
    /// path is, because patterns such as `build/` only match directories.
    /// Paths outside the root are never ignored.
    pub(crate) fn is_ignored(&self, path: &Path, is_dir: bool) -> bool {
        match path.strip_prefix(&self.root) {
            Ok(rel) => self.is_ignored_rel(rel, is_dir),
            Err(_) => false,
        }
    }

    /// [`IgnoreRules::is_ignored`] for a path relative to the root.
    pub(crate) fn is_ignored_rel(&self, rel: &Path, is_dir: bool) -> bool {
        if rel.as_os_str().is_empty() {
            return false;
        }
        if in_git_dir(rel) {
            return true;
        }
        match self.matcher.lock().as_mut() {
            Some(matcher) => matcher.matched(rel, is_dir).is_ignore(),
            None => false,
        }
    }

    /// Whether `rel` lies *inside* an ignored directory. The ignored
    /// directory itself, and ignored files in directories that are not
    /// ignored, answer `false`: they are still entries of a listing the user
    /// can see.
    pub(crate) fn is_inside_ignored_dir(&self, rel: &Path) -> bool {
        match rel.parent() {
            Some(parent) => self.is_ignored_rel(parent, true),
            None => false,
        }
    }
}

fn build_matcher(root: &Path) -> Option<IncrementalIgnore> {
    // One root was configured, so exactly one matcher comes back.
    base_builder(root).build_matchers().pop()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn write(path: &Path, text: &str) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, text).unwrap();
    }

    #[test]
    fn gitignore_files_apply_without_a_repository() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write(&root.join(".gitignore"), "target/\n*.log\n");
        write(&root.join("sub/.gitignore"), "local.txt\n!keep.log\n");
        fs::create_dir_all(root.join("target/debug")).unwrap();

        let rules = IgnoreRules::new(root);
        assert!(rules.is_ignored(&root.join("target"), true));
        // `target/` only matches directories.
        assert!(!rules.is_ignored(&root.join("target"), false));
        assert!(rules.is_ignored(&root.join("target/debug/app"), false));
        assert!(rules.is_ignored(&root.join("build.log"), false));
        assert!(rules.is_ignored(&root.join("sub/local.txt"), false));
        assert!(!rules.is_ignored(&root.join("local.txt"), false));
        // A nested file can re-include what a parent ignores.
        assert!(!rules.is_ignored(&root.join("sub/keep.log"), false));
        assert!(rules.is_ignored(&root.join("sub/other.log"), false));
        assert!(!rules.is_ignored(&root.join("src/main.rs"), false));
        assert!(!rules.is_ignored(root, true));
        assert!(!rules.is_ignored(Path::new("/somewhere/else.log"), false));
    }

    #[test]
    fn dot_files_are_not_ignored_but_git_is() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join(".git/objects")).unwrap();
        let rules = IgnoreRules::new(root);
        assert!(!rules.is_ignored(&root.join(".github/workflows/ci.yml"), false));
        assert!(!rules.is_ignored(&root.join(".env"), false));
        assert!(rules.is_ignored(&root.join(".git"), true));
        assert!(rules.is_ignored(&root.join(".git/HEAD"), false));
        assert!(rules.is_ignored(&root.join("vendor/lib/.git/config"), false));
    }

    #[test]
    fn the_local_exclude_file_and_parent_directories_apply_inside_a_repository() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        write(&repo.join(".git/info/exclude"), "secret.txt\n");
        write(&repo.join(".gitignore"), "dist/\n");
        let root = repo.join("packages/app");
        fs::create_dir_all(&root).unwrap();

        let rules = IgnoreRules::new(&root);
        // Rules of the repository root reach a workspace opened below it.
        assert!(rules.is_ignored(&root.join("dist"), true));
        assert!(rules.is_ignored(&root.join("dist/bundle.txt"), false));
        assert!(rules.is_ignored(&root.join("secret.txt"), false));
        assert!(!rules.is_ignored(&root.join("src/index.txt"), false));
    }

    #[test]
    fn rules_stop_at_the_repository_root() {
        let dir = tempfile::tempdir().unwrap();
        // An ignore-everything file above the repository, as people who keep
        // their home directory in Git have.
        write(&dir.path().join(".gitignore"), "*\n");
        let repo = dir.path().join("repo");
        fs::create_dir_all(repo.join(".git")).unwrap();
        write(&repo.join("main.txt"), "x");

        let rules = IgnoreRules::new(&repo);
        assert!(!rules.is_ignored(&repo.join("main.txt"), false));
    }

    #[test]
    fn parent_directories_are_not_consulted_outside_a_repository() {
        let dir = tempfile::tempdir().unwrap();
        write(&dir.path().join(".gitignore"), "*\n");
        let root = dir.path().join("plain");
        write(&root.join("main.txt"), "x");
        // The temporary directory itself may live inside some repository on
        // a developer's machine; only assert when it does not.
        if repository_root(&root).is_none() {
            let rules = IgnoreRules::new(&root);
            assert!(!rules.is_ignored(&root.join("main.txt"), false));
        }
    }

    #[test]
    fn reloading_picks_up_edited_rules() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write(&root.join(".gitignore"), "a.txt\n");
        let rules = IgnoreRules::new(root);
        assert!(rules.is_ignored(&root.join("a.txt"), false));
        assert!(!rules.is_ignored(&root.join("b.txt"), false));

        write(&root.join(".gitignore"), "b.txt\n");
        // Still the old answer: rules are kept until asked to reload.
        assert!(rules.is_ignored(&root.join("a.txt"), false));
        rules.reload();
        assert!(!rules.is_ignored(&root.join("a.txt"), false));
        assert!(rules.is_ignored(&root.join("b.txt"), false));
    }

    #[test]
    fn only_paths_below_an_ignored_directory_count_as_inside() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write(&root.join(".gitignore"), "out/\n*.tmp\n");
        fs::create_dir_all(root.join("out/deep")).unwrap();
        let rules = IgnoreRules::new(root);
        assert!(!rules.is_inside_ignored_dir(Path::new("out")));
        assert!(rules.is_inside_ignored_dir(Path::new("out/a.txt")));
        assert!(rules.is_inside_ignored_dir(Path::new("out/deep/a.txt")));
        assert!(!rules.is_inside_ignored_dir(Path::new("scratch.tmp")));
        assert!(!rules.is_inside_ignored_dir(Path::new("src/scratch.tmp")));
        assert!(rules.is_inside_ignored_dir(Path::new(".git/HEAD")));
        assert!(!rules.is_inside_ignored_dir(Path::new(".git")));
    }

    #[test]
    fn walks_skip_ignored_files_and_git_but_keep_dot_files() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write(&root.join(".gitignore"), "node_modules/\n");
        write(&root.join("node_modules/pkg/index.txt"), "x");
        write(&root.join(".git/HEAD"), "ref: refs/heads/main\n");
        write(&root.join(".config/settings.txt"), "x");
        write(&root.join("src/main.txt"), "x");

        let mut seen: Vec<String> = walk_builder(root)
            .build()
            .filter_map(|entry| entry.ok())
            .filter(|entry| entry.file_type().is_some_and(|t| t.is_file()))
            .filter_map(|entry| crate::util::rel_slash(root, entry.path()))
            .collect();
        seen.sort();
        assert_eq!(
            seen,
            [".config/settings.txt", ".gitignore", "src/main.txt"]
        );
    }

    #[test]
    fn git_layouts_are_found_for_plain_and_linked_work_trees() {
        let dir = tempfile::tempdir().unwrap();
        let base = crate::util::canonical(dir.path());

        // A plain repository, seen from a subdirectory.
        let repo = base.join("repo");
        fs::create_dir_all(repo.join(".git/refs")).unwrap();
        fs::create_dir_all(repo.join("src/deep")).unwrap();
        let layout = git_layout(&repo.join("src/deep")).unwrap();
        assert_eq!(layout.work_tree, repo);
        assert_eq!(layout.git_dir, repo.join(".git"));
        assert_eq!(layout.common_dir, repo.join(".git"));

        // A linked work tree: `.git` is a file, shared state lives in the
        // main repository.
        let linked_git = repo.join(".git/worktrees/feature");
        fs::create_dir_all(&linked_git).unwrap();
        fs::write(linked_git.join("commondir"), "../..\n").unwrap();
        let tree = base.join("feature");
        fs::create_dir_all(&tree).unwrap();
        fs::write(
            tree.join(".git"),
            format!("gitdir: {}\n", linked_git.display()),
        )
        .unwrap();
        let layout = git_layout(&tree).unwrap();
        assert_eq!(layout.work_tree, tree);
        assert_eq!(layout.git_dir, linked_git);
        assert_eq!(layout.common_dir, repo.join(".git"));

        // No repository at all (unless the temporary directory is in one).
        let plain = base.join("plain");
        fs::create_dir_all(&plain).unwrap();
        if repository_root(&base).is_none() {
            assert_eq!(git_layout(&plain), None);
        }
    }

    #[test]
    fn git_pointer_files_are_parsed() {
        assert_eq!(
            parse_git_pointer("gitdir: ../.git/modules/lib\n"),
            Some(PathBuf::from("../.git/modules/lib"))
        );
        assert_eq!(parse_git_pointer("gitdir:\n"), None);
        assert_eq!(parse_git_pointer("not a pointer"), None);
        assert_eq!(parse_git_pointer(""), None);
    }
}
