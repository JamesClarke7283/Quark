// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! Finding and opening repositories, and converting between the paths the
//! rest of Quark uses and the ones Git stores.

use std::path::{Component, Path, PathBuf};

use gix::bstr::{BStr, BString, ByteSlice};
use quark_protocol::{Error, ErrorKind, Result};

/// An open repository together with the root of its work tree.
pub(crate) struct Repo {
    /// The gitoxide handle. Reads go through it.
    pub git: gix::Repository,
    /// Absolute path of the work tree.
    pub root: PathBuf,
}

/// The root of the work tree containing `path`.
///
/// `path` may be a file or a directory and does not have to exist: the search
/// starts at its closest existing ancestor. Returns `None` when `path` is not
/// inside a repository, or inside a bare one.
pub fn repo_root(path: &Path) -> Option<PathBuf> {
    find(path).ok().flatten().map(|repo| repo.root)
}

/// Find the repository whose work tree contains `path` and make sure it is
/// one this crate can read.
///
/// `Ok(None)` means there is none; errors are reserved for repositories that
/// exist but cannot be read.
pub(crate) fn discover(path: &Path) -> Result<Option<Repo>> {
    let Some(repo) = find(path)? else {
        return Ok(None);
    };
    // gitoxide reads the classic reference store only. Say so plainly
    // instead of failing later with something obscure.
    let ref_storage = repo.git.config_snapshot().string("extensions.refStorage");
    if ref_storage.is_some_and(|format| !format.eq_ignore_ascii_case(b"files")) {
        return Err(Error::unsupported(format!(
            "The repository at {} stores its branches in Git's \"reftable\" format, which Quark \
             cannot read yet. To use it in Quark, convert it once from a terminal with: \
             git refs migrate --ref-format=files",
            repo.root.display()
        )));
    }
    Ok(Some(repo))
}

/// Find the repository whose work tree contains `path`.
fn find(path: &Path) -> Result<Option<Repo>> {
    let Some(start) = search_start(path) else {
        return Ok(None);
    };
    let git = match gix::discover(&start) {
        Ok(git) => git,
        Err(err) => {
            // "There is no repository here" is an answer, not a failure.
            if err
                .downcast_any_ref::<gix::discover::upwards::Error>()
                .is_some()
            {
                return Ok(None);
            }
            return Err(read_error(
                format!("Could not open the Git repository at {}", start.display()),
                err,
            ));
        }
    };
    // A bare repository has no files to show, stage or diff.
    let Some(root) = git.workdir().map(Path::to_path_buf) else {
        return Ok(None);
    };
    let root = absolute(&root);
    Ok(Some(Repo { git, root }))
}

/// Like [`discover`], but a missing repository is an error the user can read.
pub(crate) fn open(path: &Path) -> Result<Repo> {
    discover(path)?.ok_or_else(|| {
        Error::not_found(format!(
            "{} is not inside a Git repository.",
            path.display()
        ))
    })
}

/// The directory the upward search for a repository starts in: `path` itself
/// when it is a directory, otherwise its closest ancestor that exists. A
/// deleted file still belongs to the repository its folder is in.
fn search_start(path: &Path) -> Option<PathBuf> {
    let path = absolute(path);
    path.ancestors()
        .find(|candidate| candidate.is_dir())
        .map(Path::to_path_buf)
}

/// `path` made absolute against the current directory, without touching the
/// file system and without resolving symbolic links: the interface compares
/// the paths it gets back with the ones it knows.
pub(crate) fn absolute(path: &Path) -> PathBuf {
    std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf())
}

impl Repo {
    /// The index, or an empty one when nothing was ever staged.
    ///
    /// A sparse index — one that stores whole directories as single entries —
    /// is refused: gitoxide cannot compare such an index with a commit or
    /// look files up in it, and guessing would show wrong changes.
    pub fn index(&self) -> Result<gix::worktree::Index> {
        let index = self
            .git
            .index_or_empty()
            .context("Could not read the index")?;
        if index.is_sparse() {
            return Err(Error::unsupported(format!(
                "The repository at {} uses a sparse index, which Quark cannot read yet. To use it \
                 in Quark, switch to a full index from a terminal with: \
                 git sparse-checkout reapply --no-sparse-index",
                self.root.display()
            )));
        }
        Ok(index)
    }

    /// The path of `path` relative to the repository root, `/`-separated, as
    /// Git stores it. The root itself is the empty string.
    ///
    /// `path` may be absolute or relative to the root. Paths outside the work
    /// tree are an [`ErrorKind::InvalidInput`] error.
    pub fn rel_path(&self, path: &Path) -> Result<String> {
        let relative = if path.is_absolute() {
            self.strip_root(path).ok_or_else(|| {
                Error::invalid(format!(
                    "{} is outside the repository at {}.",
                    path.display(),
                    self.root.display()
                ))
            })?
        } else {
            path.to_path_buf()
        };
        let mut parts: Vec<String> = Vec::new();
        for component in relative.components() {
            match component {
                Component::Normal(part) => match part.to_str() {
                    Some(part) => parts.push(part.to_owned()),
                    None => {
                        return Err(Error::invalid(format!(
                            "{} has a name that is not valid Unicode, which Quark cannot address.",
                            path.display()
                        )));
                    }
                },
                Component::CurDir => {}
                Component::ParentDir => {
                    if parts.pop().is_none() {
                        return Err(Error::invalid(format!(
                            "{} is outside the repository at {}.",
                            path.display(),
                            self.root.display()
                        )));
                    }
                }
                Component::RootDir | Component::Prefix(_) => {
                    return Err(Error::invalid(format!(
                        "{} is not a path inside the repository.",
                        path.display()
                    )));
                }
            }
        }
        Ok(parts.join("/"))
    }

    /// `path` with the repository root removed, trying the path as given
    /// first and its symlink-free form second (the root may have been reached
    /// through a link, or the two may differ in case on a case-insensitive
    /// file system).
    fn strip_root(&self, path: &Path) -> Option<PathBuf> {
        if let Ok(relative) = path.strip_prefix(&self.root) {
            return Some(relative.to_path_buf());
        }
        let root = self.root.canonicalize().ok()?;
        let resolved = canonicalize_lenient(path)?;
        resolved.strip_prefix(&root).ok().map(Path::to_path_buf)
    }

    /// The absolute, platform-native path of a repository-relative one.
    pub fn abs_path(&self, rel_path: &str) -> PathBuf {
        let mut path = self.root.clone();
        path.extend(rel_path.split('/').filter(|part| !part.is_empty()));
        path
    }

    /// [`Repo::abs_path`] as the string the protocol carries.
    pub fn abs_string(&self, rel_path: &str) -> String {
        path_string(&self.abs_path(rel_path))
    }
}

/// Resolve symbolic links in `path` even when its last components do not
/// exist (a deleted file, say): the deepest existing ancestor is resolved and
/// the rest appended unchanged.
fn canonicalize_lenient(path: &Path) -> Option<PathBuf> {
    let mut missing: Vec<&std::ffi::OsStr> = Vec::new();
    let mut current = path;
    loop {
        if let Ok(resolved) = current.canonicalize() {
            let mut resolved = resolved;
            resolved.extend(missing.iter().rev());
            return Some(resolved);
        }
        missing.push(current.file_name()?);
        current = current.parent()?;
    }
}

/// A path as the string the protocol carries.
pub(crate) fn path_string(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

/// A path as Git stores it, for display and for the protocol.
pub(crate) fn bstr_string(path: &BStr) -> String {
    path.to_str_lossy().into_owned()
}

/// A repository-relative path in the form gitoxide's lookups expect.
pub(crate) fn rel_bstring(rel_path: &str) -> BString {
    BString::from(rel_path)
}

/// Turn a gitoxide error into one the interface can show: `context` says what
/// Quark was doing, the error chain says why it failed.
pub(crate) fn read_error(context: impl std::fmt::Display, err: gix::Error) -> Error {
    let kind = if err.is_not_found() {
        ErrorKind::NotFound
    } else {
        ErrorKind::Other
    };
    Error::new(kind, format!("{context}: {err:#}"))
}

/// Shorthand for mapping a gitoxide result with [`read_error`].
pub(crate) trait Context<T> {
    /// Attach `context` to the error, if any.
    fn context(self, context: &str) -> Result<T>;
}

impl<T> Context<T> for std::result::Result<T, gix::Error> {
    fn context(self, context: &str) -> Result<T> {
        self.map_err(|err| read_error(context, err))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_paths_start_the_search_at_an_existing_ancestor() {
        let dir = tempfile::tempdir().unwrap();
        let gone = dir.path().join("no").join("such").join("file.txt");
        assert_eq!(search_start(&gone).unwrap(), dir.path());
        assert_eq!(search_start(dir.path()).unwrap(), dir.path());
        let file = dir.path().join("f.txt");
        std::fs::write(&file, "x").unwrap();
        assert_eq!(search_start(&file).unwrap(), dir.path());
    }

    #[test]
    fn lenient_canonicalisation_keeps_missing_components() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().canonicalize().unwrap();
        let gone = dir.path().join("a").join("b.txt");
        assert_eq!(
            canonicalize_lenient(&gone).unwrap(),
            real.join("a").join("b.txt")
        );
    }
}
