// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! Operations that change the index, the work tree or the history. All of
//! them run the user's `git`, so hooks, signing and Git's own safety checks
//! apply exactly as they do on the command line.

use std::{
    collections::BTreeSet,
    ffi::OsString,
    path::{Path, PathBuf},
};

use gix::bstr::ByteSlice;
use quark_protocol::{
    Error, ErrorKind, Result,
    git::{CommitOptions, GitChange, GitCommit, GitFileStatus},
};

use crate::{
    cli::{self, Git, Session, WORKTREE_TIMEOUT},
    history, refs,
    repo::{Context, Repo, absolute},
    status,
};

/// Stage `paths`: additions, modifications and deletions alike, and whole
/// directories recursively.
pub fn stage(repo: &Path, paths: &[PathBuf]) -> Result<()> {
    let session = Session::open(repo)?;
    let rel_paths = rel_paths(&session.repo, paths)?;
    run_on_paths(&session, &["add", "--all"], &rel_paths)
}

/// Take `paths` out of the index again without touching the files: what was
/// staged becomes an ordinary change in the work tree. Works before the
/// first commit too. Unstaging a renamed file also unstages the deletion of
/// its old path.
pub fn unstage(repo: &Path, paths: &[PathBuf]) -> Result<()> {
    let session = Session::open(repo)?;
    let rel_paths = rel_paths(&session.repo, paths)?;
    unstage_rel_paths(&session, rel_paths)
}

/// Stage every change in the repository, untracked files included.
pub fn stage_all(repo: &Path) -> Result<()> {
    let session = Session::open(repo)?;
    session.git().args(["add", "--all"]).run()?;
    Ok(())
}

/// Unstage everything that is staged. Files with merge conflicts are left as
/// they are, and so is a merge that is in progress.
pub fn unstage_all(repo: &Path) -> Result<()> {
    let session = Session::open(repo)?;
    // Naming the staged paths, rather than resetting the whole index, keeps
    // Git from discarding conflict stages and the state of a merge.
    let staged: Vec<String> = status::files(&session.repo)?
        .into_iter()
        .filter(|file| file.staged.is_some())
        .map(|file| file.rel_path)
        .collect();
    unstage_rel_paths(&session, staged)
}

fn unstage_rel_paths(session: &Session, mut rel_paths: Vec<String>) -> Result<()> {
    if rel_paths.is_empty() {
        return Ok(());
    }
    // A staged rename is two entries in the index: the new path and the
    // removal of the old one. Unstaging only the former would leave the file
    // staged for deletion.
    let renames = status::staged_renames(&session.repo)?;
    let sources: Vec<String> = renames
        .into_iter()
        .filter(|rename| rename.is_rename && rel_paths.contains(&rename.to))
        .map(|rename| rename.from)
        .collect();
    for source in sources {
        if !rel_paths.contains(&source) {
            rel_paths.push(source);
        }
    }
    // Without a revision `git reset` resets to HEAD, and before the first
    // commit to "nothing staged", so one command covers both.
    run_on_paths(session, &["reset", "--quiet"], &rel_paths)
}

/// Throw away the work-tree changes of `paths`.
///
/// Tracked files are restored from the index — staged changes survive, only
/// what was changed since staging is lost. Untracked files and directories
/// are deleted: moved to the system trash when `use_trash` is set,
/// permanently otherwise. A directory in `paths` stands for every changed
/// file below it. Paths without changes, and ignored files, are left alone.
pub fn discard(repo: &Path, paths: &[PathBuf], use_trash: bool) -> Result<()> {
    let session = Session::open(repo)?;
    let repo = &session.repo;
    let rel_paths = rel_paths(repo, paths)?;
    if rel_paths.is_empty() {
        return Ok(());
    }
    // Is `inner` the path `outer` or something below it?
    let within = |inner: &str, outer: &str| {
        outer.is_empty()
            || inner == outer
            || inner
                .strip_prefix(outer)
                .is_some_and(|rest| rest.starts_with('/'))
    };

    let mut restore: Vec<String> = Vec::new();
    let mut forget: Vec<String> = Vec::new();
    let mut delete: BTreeSet<PathBuf> = BTreeSet::new();
    for file in status::files(repo)? {
        let GitFileStatus {
            rel_path, unstaged, ..
        } = file;
        let rel_path = rel_path.trim_end_matches('/');
        if !rel_paths.iter().any(|chosen| within(rel_path, chosen)) {
            // An untracked directory is one entry; a path chosen inside it
            // (from the file explorer, say) is untracked like the rest.
            if unstaged == Some(GitChange::Untracked) {
                for chosen in rel_paths.iter().filter(|chosen| within(chosen, rel_path)) {
                    delete.insert(repo.abs_path(chosen));
                }
            }
            continue;
        }
        match unstaged {
            None => {}
            Some(GitChange::Untracked) => {
                delete.insert(repo.abs_path(rel_path));
            }
            // Announced with `git add --intent-to-add` but never staged:
            // there is no earlier version to go back to, so the file goes
            // the way of an untracked one.
            Some(GitChange::Added) => {
                delete.insert(repo.abs_path(rel_path));
                forget.push(rel_path.to_owned());
            }
            Some(_) => restore.push(rel_path.to_owned()),
        }
    }

    // Restore first: if Git refuses (an unresolved conflict, say), nothing
    // has been deleted yet.
    run_on_paths_with(
        &session,
        &["checkout", "--quiet"],
        &restore,
        WORKTREE_TIMEOUT,
    )?;
    run_on_paths(&session, &["reset", "--quiet"], &forget)?;
    remove_all(delete.into_iter().collect(), use_trash)
}

/// Record the staged changes as a new commit and return it.
///
/// * An empty message is refused.
/// * Without `all` and `amend` there must be something staged.
/// * `all` stages every change to tracked files first, like `git commit -a`.
/// * `amend` replaces the last commit instead of adding one.
/// * `sign_off` appends a `Signed-off-by` trailer.
///
/// The user's hooks run and their signing configuration applies; when a hook
/// rejects the commit, the error carries what it printed.
pub fn commit(repo: &Path, options: &CommitOptions) -> Result<GitCommit> {
    let session = Session::open(repo)?;
    let repo = &session.repo;
    let message = options.message.trim();
    if message.is_empty() {
        return Err(Error::invalid("Enter a commit message."));
    }
    let context = "Could not check what there is to commit";
    if options.amend {
        if refs::head(&repo.git)?.id.is_none() {
            return Err(Error::invalid(
                "There is no commit to amend yet. Commit without amending first.",
            ));
        }
    } else if repo.git.state() == Some(gix::state::InProgress::Merge) {
        // Concluding a merge is a commit even when the result happens to
        // equal one of the sides.
    } else if options.all {
        if !repo.git.is_dirty().context(context)? {
            return Err(Error::invalid("There are no changes to commit."));
        }
    } else if !status::has_staged_changes(repo)? {
        return Err(Error::invalid(
            "Nothing is staged. Stage the changes you want to commit first.",
        ));
    }
    ensure_identity(&repo.git)?;

    let mut git = session
        .git()
        .timeout(WORKTREE_TIMEOUT)
        // The message travels on standard input: no length limit, and no way
        // for it to be read as an option.
        .args(["commit", "--quiet", "--file=-"])
        .stdin(format!("{message}\n"));
    if options.amend {
        git = git.args(["--amend"]);
    }
    if options.all {
        git = git.args(["--all"]);
    }
    if options.sign_off {
        git = git.args(["--signoff"]);
    }
    let output = git.output()?;
    if !output.success {
        let message = output.failure_message("git commit");
        if is_identity_complaint(&message) {
            return Err(identity_error());
        }
        return Err(Error::other(message));
    }

    // Read the result with a fresh handle: the one opened before the commit
    // may have cached the old state.
    let repo = crate::repo::open(&repo.root)?;
    let head = refs::head(&repo.git)?;
    let id = head.id.ok_or_else(|| {
        Error::other("Git reported success, but the repository still has no commit.")
    })?;
    let names = refs::names_by_commit(&repo.git, &head)?;
    history::commit_info(&repo.git, id, &names)
}

/// Create a repository in `dir`, creating the directory if necessary.
/// Initialising a directory that already is a repository is harmless.
pub fn init(dir: &Path) -> Result<()> {
    let dir = absolute(dir);
    // Look for Git before creating anything.
    let git = Git::new(&dir)?;
    std::fs::create_dir_all(&dir).map_err(|err| {
        Error::new(
            ErrorKind::Io,
            format!("Could not create {}: {err}", dir.display()),
        )
    })?;
    git.args(["init", "--quiet"]).run()?;
    Ok(())
}

/// Put the current changes aside (`git stash push`), with an optional
/// description. `include_untracked` also stashes untracked files.
pub fn stash(repo: &Path, message: Option<&str>, include_untracked: bool) -> Result<()> {
    let session = Session::open(repo)?;
    let mut git = session
        .git()
        .timeout(WORKTREE_TIMEOUT)
        .args(["stash", "push"]);
    if include_untracked {
        git = git.args(["--include-untracked"]);
    }
    if let Some(message) = message.map(str::trim).filter(|message| !message.is_empty()) {
        git = git.args(["--message"]).value(message);
    }
    let output = git.run()?;
    // Git treats an empty stash as success; to the user who asked for one
    // it is not.
    if output.stdout_text().contains("No local changes to save") {
        return Err(Error::invalid("There are no changes to stash."));
    }
    Ok(())
}

/// Bring back the most recently stashed changes and drop them from the
/// stash. When they conflict with the work tree, Git keeps the stash entry
/// and the error says so.
pub fn stash_pop(repo: &Path) -> Result<()> {
    let session = Session::open(repo)?;
    session
        .git()
        .timeout(WORKTREE_TIMEOUT)
        .args(["stash", "pop", "--quiet"])
        .run()?;
    Ok(())
}

/// `paths` relative to the repository root, without duplicates.
fn rel_paths(repo: &Repo, paths: &[PathBuf]) -> Result<Vec<String>> {
    let mut rel_paths = Vec::with_capacity(paths.len());
    for path in paths {
        // A trailing separator marks a directory in status entries; Git
        // does not need it.
        let path = if path.is_absolute() {
            absolute(path)
        } else {
            path.clone()
        };
        let rel_path = repo.rel_path(&path)?;
        if !rel_paths.contains(&rel_path) {
            rel_paths.push(rel_path);
        }
    }
    Ok(rel_paths)
}

/// Run `git <args> -- <paths>` in the root of the repository.
fn run_on_paths(session: &Session, args: &[&str], rel_paths: &[String]) -> Result<()> {
    run_on_paths_with(session, args, rel_paths, cli::LOCAL_TIMEOUT)
}

/// [`run_on_paths`] with a time limit of the caller's choosing.
///
/// Paths are taken literally — a file may be called `*.txt` or `:top` — and
/// follow a `--`, so that a name starting with a dash is a name. Long lists
/// are split over several runs to stay within the command-line limit.
fn run_on_paths_with(
    session: &Session,
    args: &[&str],
    rel_paths: &[String],
    timeout: std::time::Duration,
) -> Result<()> {
    if rel_paths.is_empty() {
        return Ok(());
    }
    let values: Vec<OsString> = rel_paths
        .iter()
        // The repository root itself is spelled `.`.
        .map(|path| OsString::from(if path.is_empty() { "." } else { path.as_str() }))
        .collect();
    for batch in cli::batches(&values) {
        session
            .git()
            .timeout(timeout)
            .literal_pathspecs()
            .args(args)
            .value("--")
            .values(batch)
            .run()?;
    }
    Ok(())
}

/// Delete files and directories, to the trash or for good.
fn remove_all(paths: Vec<PathBuf>, use_trash: bool) -> Result<()> {
    if paths.is_empty() {
        return Ok(());
    }
    if use_trash {
        return move_to_trash(paths);
    }
    for path in paths {
        let removed = match std::fs::symlink_metadata(&path) {
            // Never follow a link: the link is what is untracked.
            Ok(metadata) if metadata.is_dir() => std::fs::remove_dir_all(&path),
            Ok(_) => std::fs::remove_file(&path),
            Err(err) => Err(err),
        };
        match removed {
            Ok(()) => {}
            // Already gone: that is what was asked for.
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => {
                return Err(Error::new(
                    ErrorKind::Io,
                    format!("Could not delete {}: {err}", path.display()),
                ));
            }
        }
    }
    Ok(())
}

#[cfg(not(any(target_os = "android", target_os = "ios")))]
fn move_to_trash(paths: Vec<PathBuf>) -> Result<()> {
    let existing: Vec<PathBuf> = paths
        .into_iter()
        .filter(|path| std::fs::symlink_metadata(path).is_ok())
        .collect();
    if existing.is_empty() {
        return Ok(());
    }
    trash::delete_all(&existing).map_err(|err| {
        Error::new(
            ErrorKind::Io,
            format!(
                "Could not move the files to the trash: {err}. Nothing else was changed; turn \
                 off \"Move deleted files to the trash\" in the settings to delete them \
                 permanently instead."
            ),
        )
    })
}

#[cfg(any(target_os = "android", target_os = "ios"))]
fn move_to_trash(_paths: Vec<PathBuf>) -> Result<()> {
    Err(Error::unsupported(
        "This device has no trash to move files to. Turn off \"Move deleted files to the \
         trash\" in the settings to delete them permanently instead.",
    ))
}

/// Refuse to commit when Git has not been told who the author is.
///
/// Git would fall back to the login name and the machine's host name, which
/// is rarely what anyone wants in their history — and fail in a much less
/// readable way where it cannot make something up.
fn ensure_identity(repo: &gix::Repository) -> Result<()> {
    let config = repo.config_snapshot();
    let configured = |keys: &[&str], variables: &[&str]| {
        keys.iter().any(|key| {
            config
                .string(*key)
                .is_some_and(|value| !value.trim().is_empty())
        }) || variables
            .iter()
            .any(|name| std::env::var_os(name).is_some_and(|value| !value.is_empty()))
    };
    let author = configured(&["author.name", "user.name"], &["GIT_AUTHOR_NAME"])
        && configured(
            &["author.email", "user.email"],
            &["GIT_AUTHOR_EMAIL", "EMAIL"],
        );
    let committer = configured(&["committer.name", "user.name"], &["GIT_COMMITTER_NAME"])
        && configured(
            &["committer.email", "user.email"],
            &["GIT_COMMITTER_EMAIL", "EMAIL"],
        );
    if author && committer {
        Ok(())
    } else {
        Err(identity_error())
    }
}

fn identity_error() -> Error {
    Error::invalid(
        "Git does not know who you are yet. Run these two commands in a terminal with your own \
         name and email address, then commit again:\n\n\
         git config --global user.name \"Your Name\"\n\
         git config --global user.email \"you@example.com\"",
    )
}

/// Whether Git's own complaint is about a missing author identity.
fn is_identity_complaint(message: &str) -> bool {
    [
        "Please tell me who you are",
        "unable to auto-detect email address",
        "empty ident name",
        "no email was given and auto-detection is disabled",
        "no name was given and auto-detection is disabled",
    ]
    .iter()
    .any(|needle| message.contains(needle))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gits_identity_complaints_are_recognised() {
        assert!(is_identity_complaint(
            "Author identity unknown\n\n*** Please tell me who you are.\n"
        ));
        assert!(is_identity_complaint(
            "fatal: unable to auto-detect email address (got 'me@box.(none)')"
        ));
        assert!(!is_identity_complaint("error: pathspec 'x' did not match"));
    }

    #[test]
    fn deleting_missing_paths_is_not_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("f.txt");
        let folder = dir.path().join("d");
        std::fs::write(&file, "x").unwrap();
        std::fs::create_dir_all(folder.join("nested")).unwrap();
        std::fs::write(folder.join("nested").join("g.txt"), "y").unwrap();
        remove_all(
            vec![file.clone(), folder.clone(), dir.path().join("gone")],
            false,
        )
        .unwrap();
        assert!(!file.exists());
        assert!(!folder.exists());
    }
}
