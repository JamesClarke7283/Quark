// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! The explorer's file operations: create, rename, delete and copy.
//!
//! None of them ever overwrites something that is already there.

use std::{
    fs, io,
    path::{Path, PathBuf},
};

use quark_protocol::{Error, ErrorKind, Result};

use crate::util::{canonical, io_error, io_reason};

/// Create an empty file, and the directories leading to it.
///
/// # Errors
///
/// [`ErrorKind::InvalidInput`] when something with that name exists already.
pub fn create_file(path: &Path) -> Result<()> {
    require_name(path)?;
    create_parent(path)?;
    match fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
    {
        Ok(_) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => Err(already_exists(path)),
        // Windows refuses a file where a folder is with "access is denied",
        // which would keep from the user what is in the way.
        Err(_) if fs::symlink_metadata(path).is_ok() => Err(already_exists(path)),
        Err(err) => Err(io_error("create", path, &err)),
    }
}

/// Create a directory, and the directories leading to it.
///
/// # Errors
///
/// [`ErrorKind::InvalidInput`] when something with that name exists already.
pub fn create_dir(path: &Path) -> Result<()> {
    require_name(path)?;
    create_parent(path)?;
    match fs::create_dir(path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => Err(already_exists(path)),
        Err(err) => Err(io_error("create", path, &err)),
    }
}

/// Rename or move a file or directory. Directories leading to `to` are
/// created.
///
/// Nothing is ever replaced: when `to` exists the call fails with
/// [`ErrorKind::InvalidInput`]. The one exception is a rename that only
/// changes the case of the name on a file system that ignores case, where
/// `to` "exists" because it is `from`.
pub fn rename(from: &Path, to: &Path) -> Result<()> {
    require_name(to)?;
    fs::symlink_metadata(from).map_err(|e| io_error("rename", from, &e))?;
    if from == to {
        return Ok(());
    }
    let case_only = is_case_only_rename(from, to);
    if !case_only && fs::symlink_metadata(to).is_ok() {
        return Err(already_exists(to));
    }
    create_parent(to)?;
    let renamed = if case_only {
        fs::rename(from, to)
    } else {
        rename_without_replacing(from, to)
    };
    match renamed {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => Err(already_exists(to)),
        Err(err) if err.kind() == io::ErrorKind::CrossesDevices => move_across_devices(from, to),
        Err(err) => Err(io_error("rename", from, &err)),
    }
}

/// Delete a file or a directory tree. A symbolic link is removed, never what
/// it points at.
///
/// With `use_trash` the item goes to the system trash. When that is not
/// possible (no trash on this platform or on that volume) the call fails with
/// [`ErrorKind::Unsupported`] and deletes nothing; permanent removal happens
/// only when asked for with `use_trash = false`.
pub fn delete(path: &Path, use_trash: bool) -> Result<()> {
    let meta = fs::symlink_metadata(path).map_err(|e| io_error("delete", path, &e))?;
    if path.parent().is_none() || path.file_name().is_none() {
        return Err(Error::invalid(format!(
            "{} cannot be deleted",
            path.display()
        )));
    }
    if use_trash {
        return move_to_trash(path);
    }
    remove(path, &meta).map_err(|e| io_error("delete", path, &e))
}

/// Copy a file or a directory tree into the directory `to_dir` and return the
/// path of the copy.
///
/// The copy keeps its name when that is free in `to_dir`. Otherwise (always,
/// when duplicating something in place) it becomes `name copy.ext`, then
/// `name copy 2.ext` and so on. Symbolic links are copied as links.
pub fn copy_into(from: &Path, to_dir: &Path) -> Result<PathBuf> {
    let meta = fs::symlink_metadata(from).map_err(|e| io_error("copy", from, &e))?;
    let Some(name) = from.file_name().and_then(|name| name.to_str()) else {
        return Err(Error::invalid(format!(
            "{} cannot be copied: it has no usable name",
            from.display()
        )));
    };
    let dir_meta = fs::metadata(to_dir).map_err(|e| io_error("copy into", to_dir, &e))?;
    if !dir_meta.is_dir() {
        return Err(Error::invalid(format!(
            "{} is not a folder",
            to_dir.display()
        )));
    }
    if meta.is_dir() && canonical(to_dir).starts_with(canonical(from)) {
        return Err(Error::invalid(format!(
            "{} cannot be copied into itself",
            from.display()
        )));
    }
    if !(meta.is_dir() || meta.is_file() || meta.is_symlink()) {
        return Err(Error::invalid(format!(
            "{} is not a regular file and cannot be copied",
            from.display()
        )));
    }

    // Reserving the name and creating the copy are one step, so two copies
    // made at the same moment cannot end up writing to the same file.
    for candidate in copy_names(name).take(MAX_COPY_NAMES) {
        let dest = to_dir.join(candidate);
        match copy_entry(from, &meta, &dest) {
            Ok(()) => return Ok(dest),
            Err(CopyError::NameTaken) => continue,
            Err(CopyError::Failed { path, source }) => {
                // The destination did not exist before: remove what was made.
                if let Ok(partial) = fs::symlink_metadata(&dest) {
                    let _ = remove(&dest, &partial);
                }
                return Err(io_error("copy", &path, &source));
            }
        }
    }
    Err(Error::other(format!(
        "Could not find a free name for a copy of {} in {}",
        from.display(),
        to_dir.display()
    )))
}

/// How many names [`copy_into`] tries before giving up.
const MAX_COPY_NAMES: usize = 10_000;

fn require_name(path: &Path) -> Result<()> {
    match path.file_name() {
        Some(_) => Ok(()),
        None => Err(Error::invalid(format!(
            "{} is not a valid file name",
            path.display()
        ))),
    }
}

fn create_parent(path: &Path) -> Result<()> {
    match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => {
            fs::create_dir_all(parent).map_err(|e| io_error("create", parent, &e))
        }
        _ => Ok(()),
    }
}

fn already_exists(path: &Path) -> Error {
    Error::new(
        ErrorKind::InvalidInput,
        format!("{} already exists. Choose another name.", path.display()),
    )
}

/// Whether renaming `from` to `to` merely changes the case of the name of one
/// and the same directory entry, as happens on file systems that ignore case.
fn is_case_only_rename(from: &Path, to: &Path) -> bool {
    let (Some(old), Some(new)) = (from.file_name(), to.file_name()) else {
        return false;
    };
    if old == new || old.to_string_lossy().to_lowercase() != new.to_string_lossy().to_lowercase() {
        return false;
    }
    let same_folder = match (from.parent(), to.parent()) {
        (Some(a), Some(b)) => a == b || canonical(a) == canonical(b),
        _ => false,
    };
    same_folder && is_same_entry(from, to)
}

/// Whether two spellings name the same file, without following links. On a
/// case-sensitive file system `Makefile` and `makefile` are two files.
#[cfg(unix)]
fn is_same_entry(a: &Path, b: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    match (fs::symlink_metadata(a), fs::symlink_metadata(b)) {
        (Ok(a), Ok(b)) => a.dev() == b.dev() && a.ino() == b.ino(),
        _ => false,
    }
}

#[cfg(not(unix))]
fn is_same_entry(a: &Path, b: &Path) -> bool {
    // Windows compares names without regard to case unless a directory was
    // explicitly made case-sensitive, in which case the two names open
    // different files.
    same_file::is_same_file(a, b).unwrap_or(false)
}

/// Rename, failing with `AlreadyExists` instead of replacing `to`.
///
/// Linux and macOS can do that in one step. Elsewhere the caller's check a
/// moment ago is all there is.
#[cfg(any(target_os = "linux", target_os = "android", target_vendor = "apple"))]
fn rename_without_replacing(from: &Path, to: &Path) -> io::Result<()> {
    use rustix::{
        fs::{CWD, RenameFlags, renameat_with},
        io::Errno,
    };
    match renameat_with(CWD, from, CWD, to, RenameFlags::NOREPLACE) {
        Ok(()) => Ok(()),
        // Old kernels and some file systems (network shares, FUSE) do not
        // know the flag.
        Err(Errno::INVAL | Errno::NOSYS | Errno::NOTSUP) => fs::rename(from, to),
        Err(err) => Err(err.into()),
    }
}

#[cfg(not(any(target_os = "linux", target_os = "android", target_vendor = "apple")))]
fn rename_without_replacing(from: &Path, to: &Path) -> io::Result<()> {
    fs::rename(from, to)
}

/// `rename` cannot move between file systems: copy, then remove the original.
fn move_across_devices(from: &Path, to: &Path) -> Result<()> {
    let meta = fs::symlink_metadata(from).map_err(|e| io_error("move", from, &e))?;
    match copy_entry(from, &meta, to) {
        Ok(()) => {}
        Err(CopyError::NameTaken) => return Err(already_exists(to)),
        Err(CopyError::Failed { path, source }) => {
            if let Ok(partial) = fs::symlink_metadata(to) {
                let _ = remove(to, &partial);
            }
            return Err(io_error("move", &path, &source));
        }
    }
    remove(from, &meta).map_err(|err| {
        Error::new(
            ErrorKind::Io,
            format!(
                "{} was copied to {} but the original could not be removed: {}",
                from.display(),
                to.display(),
                io_reason(&err)
            ),
        )
    })
}

/// Remove `path` for good. `meta` must not have followed symbolic links.
fn remove(path: &Path, meta: &fs::Metadata) -> io::Result<()> {
    match remove_once(path, meta) {
        Err(err) if err.kind() == io::ErrorKind::PermissionDenied && clear_read_only(path) => {
            remove_once(path, meta)
        }
        result => result,
    }
}

fn remove_once(path: &Path, meta: &fs::Metadata) -> io::Result<()> {
    if meta.is_dir() {
        return fs::remove_dir_all(path);
    }
    #[cfg(windows)]
    {
        // A link to a directory is itself a directory entry on Windows.
        use std::os::windows::fs::FileTypeExt;
        if meta.file_type().is_symlink_dir() {
            return fs::remove_dir(path);
        }
    }
    fs::remove_file(path)
}

/// Windows refuses to delete files carrying the read-only attribute, which
/// Git sets on everything in `.git/objects`. Clear it below `path` and say
/// whether a second attempt is worth it.
#[cfg(windows)]
fn clear_read_only(path: &Path) -> bool {
    fn clear(path: &Path) {
        let Ok(meta) = fs::symlink_metadata(path) else {
            return;
        };
        let mut permissions = meta.permissions();
        if permissions.readonly() {
            // On Windows this only clears the attribute.
            #[allow(clippy::permissions_set_readonly_false)]
            permissions.set_readonly(false);
            let _ = fs::set_permissions(path, permissions);
        }
        // Not through links: `is_dir` is false for them here.
        if meta.is_dir()
            && let Ok(entries) = fs::read_dir(path)
        {
            for entry in entries.flatten() {
                clear(&entry.path());
            }
        }
    }
    clear(path);
    true
}

#[cfg(not(windows))]
fn clear_read_only(_path: &Path) -> bool {
    false
}

#[cfg(not(any(target_os = "android", target_os = "ios")))]
fn move_to_trash(path: &Path) -> Result<()> {
    let target = crate::util::absolute(path);
    // A thread of its own: on Windows the trash is reached through COM, which
    // is set up per thread in a mode that an earlier user of the calling
    // thread may have chosen differently. A fresh thread has no such history,
    // and a failure inside a platform binding cannot take the caller down.
    let outcome = std::thread::Builder::new()
        .name("quark-trash".into())
        .spawn(move || trash_context().delete(&target))
        .map_err(|err| trash_failed(path, &io_reason(&err)))?
        .join();
    match outcome {
        Ok(Ok(())) => Ok(()),
        Ok(Err(err)) => Err(trash_failed(path, &trash_reason(&err))),
        Err(_) => Err(trash_failed(path, "the system trash is not responding")),
    }
}

#[cfg(any(target_os = "android", target_os = "ios"))]
fn move_to_trash(path: &Path) -> Result<()> {
    Err(trash_failed(path, "there is no trash on this platform"))
}

fn trash_failed(path: &Path, reason: &str) -> Error {
    Error::new(
        ErrorKind::Unsupported,
        format!(
            "Could not move {} to the trash: {reason}. It can still be deleted permanently.",
            path.display()
        ),
    )
}

#[cfg(all(
    not(target_os = "macos"),
    not(any(target_os = "android", target_os = "ios"))
))]
fn trash_context() -> trash::TrashContext {
    trash::TrashContext::default()
}

/// On macOS the default asks Finder through AppleScript, which starts a
/// program, plays a sound and needs the user's permission to automate Finder.
/// The file manager API does the same job in-process.
#[cfg(target_os = "macos")]
fn trash_context() -> trash::TrashContext {
    use trash::macos::{DeleteMethod, TrashContextExtMacos};
    let mut context = trash::TrashContext::default();
    context.set_delete_method(DeleteMethod::NsFileManager);
    context
}

#[cfg(not(any(target_os = "android", target_os = "ios")))]
fn trash_reason(err: &trash::Error) -> String {
    match err {
        trash::Error::Unknown { description } | trash::Error::Os { description, .. } => {
            description.trim_end_matches('.').to_owned()
        }
        #[cfg(all(unix, not(target_os = "macos")))]
        trash::Error::FileSystem { source, .. } => io_reason(source),
        trash::Error::TargetedRoot => "the root of a volume cannot be trashed".to_owned(),
        trash::Error::CouldNotAccess { .. } | trash::Error::CanonicalizePath { .. } => {
            "it does not exist or cannot be accessed".to_owned()
        }
        other => format!("{other:?}"),
    }
}

/// Why copying one entry failed.
enum CopyError {
    /// The destination name is in use; nothing was changed.
    NameTaken,
    /// Copying `path` failed after the destination had been created.
    Failed { path: PathBuf, source: io::Error },
}

impl CopyError {
    fn at(path: &Path) -> impl FnOnce(io::Error) -> CopyError + '_ {
        move |source| CopyError::Failed {
            path: path.to_path_buf(),
            source,
        }
    }
}

/// Copy `from` (described by `meta`, links not followed) to the new path
/// `dest`, which must not exist.
fn copy_entry(from: &Path, meta: &fs::Metadata, dest: &Path) -> std::result::Result<(), CopyError> {
    let reserve = |result: io::Result<()>| match result {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => Err(CopyError::NameTaken),
        Err(source) => Err(CopyError::Failed {
            path: dest.to_path_buf(),
            source,
        }),
    };
    if meta.is_symlink() {
        let target = fs::read_link(from).map_err(CopyError::at(from))?;
        reserve(copy_link(from, &target, dest))
    } else if meta.is_dir() {
        reserve(fs::create_dir(dest))?;
        copy_dir_contents(from, dest)?;
        // Last, so that a read-only source directory can still be filled.
        fs::set_permissions(dest, meta.permissions()).map_err(CopyError::at(dest))
    } else {
        reserve(
            fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(dest)
                .map(drop),
        )?;
        fs::copy(from, dest).map(drop).map_err(CopyError::at(from))
    }
}

fn copy_dir_contents(from: &Path, dest: &Path) -> std::result::Result<(), CopyError> {
    for entry in fs::read_dir(from).map_err(CopyError::at(from))? {
        let entry = entry.map_err(CopyError::at(from))?;
        let source = entry.path();
        let meta = fs::symlink_metadata(&source).map_err(CopyError::at(&source))?;
        if !(meta.is_dir() || meta.is_file() || meta.is_symlink()) {
            // Sockets, pipes and devices have no contents to copy.
            log::debug!("not copying special file {}", source.display());
            continue;
        }
        let target = dest.join(entry.file_name());
        match copy_entry(&source, &meta, &target) {
            Ok(()) => {}
            // `dest` was created empty a moment ago, so a taken name means
            // somebody else is writing into it.
            Err(CopyError::NameTaken) => {
                return Err(CopyError::Failed {
                    path: target,
                    source: io::Error::from(io::ErrorKind::AlreadyExists),
                });
            }
            Err(failed) => return Err(failed),
        }
    }
    Ok(())
}

#[cfg(unix)]
fn copy_link(_from: &Path, target: &Path, dest: &Path) -> io::Result<()> {
    std::os::unix::fs::symlink(target, dest)
}

#[cfg(windows)]
fn copy_link(from: &Path, target: &Path, dest: &Path) -> io::Result<()> {
    use std::os::windows::fs::{symlink_dir, symlink_file};
    // Whether the link is a file link or a directory link is a property of
    // the link itself, even when its target is gone.
    let is_dir = fs::metadata(from).is_ok_and(|meta| meta.is_dir());
    if is_dir {
        symlink_dir(target, dest)
    } else {
        symlink_file(target, dest)
    }
}

#[cfg(not(any(unix, windows)))]
fn copy_link(_from: &Path, _target: &Path, _dest: &Path) -> io::Result<()> {
    Err(io::Error::from(io::ErrorKind::Unsupported))
}

/// The names a copy of `name` may take, in order of preference: the name
/// itself, `name copy.ext`, `name copy 2.ext`, …
///
/// Copying something that is a copy already continues its numbering:
/// `notes copy.txt` yields `notes copy 2.txt`, not `notes copy copy.txt`.
fn copy_names(name: &str) -> impl Iterator<Item = String> + '_ {
    let (stem, extension) = split_extension(name);
    let (base, first) = match parse_copy_suffix(stem) {
        Some((base, number)) => (base, number.saturating_add(1)),
        None => (stem, 1),
    };
    std::iter::once(name.to_owned()).chain((first..).map(move |n| {
        if n == 1 {
            format!("{base} copy{extension}")
        } else {
            format!("{base} copy {n}{extension}")
        }
    }))
}

/// Split `archive.tar.gz` into `archive.tar` and `.gz`. Dot-files such as
/// `.gitignore` have no extension.
fn split_extension(name: &str) -> (&str, &str) {
    match name.rfind('.') {
        Some(dot) if dot > 0 && dot + 1 < name.len() => name.split_at(dot),
        _ => (name, ""),
    }
}

/// `notes copy` → (`notes`, 1); `notes copy 7` → (`notes`, 7).
fn parse_copy_suffix(stem: &str) -> Option<(&str, u32)> {
    const MARK: &str = " copy";
    if let Some(base) = stem.strip_suffix(MARK) {
        return (!base.is_empty()).then_some((base, 1));
    }
    let (rest, number) = stem.rsplit_once(' ')?;
    let base = rest.strip_suffix(MARK)?;
    if base.is_empty() || number.starts_with('0') {
        return None;
    }
    let number: u32 = number.parse().ok()?;
    (number >= 2).then_some((base, number))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    fn first_names(name: &str, count: usize) -> Vec<String> {
        copy_names(name).take(count).collect()
    }

    #[test]
    fn files_are_created_with_their_folders_but_never_over_something() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("src/deep/mod.rs");
        create_file(&path).unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"");

        fs::write(&path, "content").unwrap();
        let err = create_file(&path).unwrap_err();
        assert_eq!(err.kind, ErrorKind::InvalidInput);
        assert!(err.message.contains("already exists"), "{}", err.message);
        assert_eq!(fs::read(&path).unwrap(), b"content", "left untouched");

        // A folder of that name is in the way just the same.
        let err = create_file(&dir.path().join("src")).unwrap_err();
        assert_eq!(err.kind, ErrorKind::InvalidInput);
        assert!(err.message.contains("already exists"), "{}", err.message);

        let err = create_file(Path::new("/")).unwrap_err();
        assert_eq!(err.kind, ErrorKind::InvalidInput);
    }

    #[test]
    fn folders_are_created_with_their_parents_but_never_twice() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a/b/c");
        create_dir(&path).unwrap();
        assert!(path.is_dir());
        let err = create_dir(&path).unwrap_err();
        assert_eq!(err.kind, ErrorKind::InvalidInput);

        fs::write(dir.path().join("file"), "x").unwrap();
        let err = create_dir(&dir.path().join("file")).unwrap_err();
        assert_eq!(err.kind, ErrorKind::InvalidInput);
        // A file where a parent folder should be is a real failure.
        let err = create_dir(&dir.path().join("file/sub")).unwrap_err();
        assert_eq!(err.kind, ErrorKind::Io);
    }

    #[test]
    fn renaming_moves_files_and_folders() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::write(root.join("a.txt"), "a").unwrap();
        rename(&root.join("a.txt"), &root.join("b.txt")).unwrap();
        assert_eq!(names(root), ["b.txt"]);

        // Into a folder that does not exist yet.
        rename(&root.join("b.txt"), &root.join("new/place/c.txt")).unwrap();
        assert_eq!(fs::read(root.join("new/place/c.txt")).unwrap(), b"a");

        // A whole tree.
        rename(&root.join("new"), &root.join("moved")).unwrap();
        assert_eq!(fs::read(root.join("moved/place/c.txt")).unwrap(), b"a");
        assert_eq!(names(root), ["moved"]);

        // Onto itself: nothing to do.
        rename(&root.join("moved"), &root.join("moved")).unwrap();
        assert!(root.join("moved").is_dir());
    }

    #[test]
    fn renaming_never_replaces() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::write(root.join("a.txt"), "a").unwrap();
        fs::write(root.join("b.txt"), "b").unwrap();
        fs::create_dir(root.join("folder")).unwrap();
        fs::create_dir(root.join("empty")).unwrap();

        for target in ["b.txt", "folder", "empty"] {
            let err = rename(&root.join("a.txt"), &root.join(target)).unwrap_err();
            assert_eq!(err.kind, ErrorKind::InvalidInput, "{target}");
            assert!(err.message.contains("already exists"), "{}", err.message);
        }
        // POSIX would happily replace an empty directory by another one.
        let err = rename(&root.join("folder"), &root.join("empty")).unwrap_err();
        assert_eq!(err.kind, ErrorKind::InvalidInput);

        assert_eq!(fs::read(root.join("a.txt")).unwrap(), b"a");
        assert_eq!(fs::read(root.join("b.txt")).unwrap(), b"b");

        let err = rename(&root.join("missing"), &root.join("x")).unwrap_err();
        assert_eq!(err.kind, ErrorKind::NotFound);
        assert_eq!(names(root), ["a.txt", "b.txt", "empty", "folder"]);
    }

    #[test]
    fn the_kernel_refuses_to_replace_even_without_our_check() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::write(root.join("a.txt"), "a").unwrap();
        fs::write(root.join("b.txt"), "b").unwrap();
        match rename_without_replacing(&root.join("a.txt"), &root.join("b.txt")) {
            Err(err) => {
                assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);
                assert_eq!(fs::read(root.join("b.txt")).unwrap(), b"b");
            }
            // A platform or file system without the atomic form.
            Ok(()) => eprintln!("skipped: no rename-without-replace here"),
        }
    }

    #[test]
    fn a_rename_that_differs_only_in_case() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::write(root.join("readme.md"), "x").unwrap();

        // Where case matters these are two names and both may exist.
        let case_sensitive = !root.join("README.md").exists();
        if case_sensitive {
            fs::write(root.join("README.md"), "other").unwrap();
            assert!(!is_case_only_rename(
                &root.join("readme.md"),
                &root.join("README.md")
            ));
            let err = rename(&root.join("readme.md"), &root.join("README.md")).unwrap_err();
            assert_eq!(err.kind, ErrorKind::InvalidInput);
            assert_eq!(fs::read(root.join("README.md")).unwrap(), b"other");
            fs::remove_file(root.join("README.md")).unwrap();
        } else {
            assert!(is_case_only_rename(
                &root.join("readme.md"),
                &root.join("README.md")
            ));
        }
        // Either way the rename itself works and keeps the contents.
        rename(&root.join("readme.md"), &root.join("README.md")).unwrap();
        assert_eq!(names(root), ["README.md"]);
        assert_eq!(fs::read(root.join("README.md")).unwrap(), b"x");
    }

    #[test]
    fn deleting_removes_files_and_whole_trees() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::write(root.join("a.txt"), "a").unwrap();
        fs::create_dir_all(root.join("tree/deep/deeper")).unwrap();
        fs::write(root.join("tree/deep/deeper/f.txt"), "f").unwrap();

        delete(&root.join("a.txt"), false).unwrap();
        delete(&root.join("tree"), false).unwrap();
        assert!(names(root).is_empty());

        let err = delete(&root.join("a.txt"), false).unwrap_err();
        assert_eq!(err.kind, ErrorKind::NotFound);
        // A missing file is reported before the trash is even tried.
        let err = delete(&root.join("a.txt"), true).unwrap_err();
        assert_eq!(err.kind, ErrorKind::NotFound);

        let err = delete(Path::new("/"), false).unwrap_err();
        assert_eq!(err.kind, ErrorKind::InvalidInput);
    }

    #[cfg(unix)]
    #[test]
    fn deleting_a_link_keeps_its_target() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::create_dir(root.join("real")).unwrap();
        fs::write(root.join("real/keep.txt"), "keep").unwrap();
        std::os::unix::fs::symlink(root.join("real"), root.join("link")).unwrap();
        std::os::unix::fs::symlink(root.join("nowhere"), root.join("dangling")).unwrap();

        delete(&root.join("link"), false).unwrap();
        delete(&root.join("dangling"), false).unwrap();
        assert_eq!(names(root), ["real"]);
        assert_eq!(fs::read(root.join("real/keep.txt")).unwrap(), b"keep");
    }

    #[test]
    fn copies_keep_their_name_when_it_is_free() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::write(root.join("a.txt"), "a").unwrap();
        fs::create_dir(root.join("dest")).unwrap();

        let copy = copy_into(&root.join("a.txt"), &root.join("dest")).unwrap();
        assert_eq!(copy, root.join("dest/a.txt"));
        assert_eq!(fs::read(&copy).unwrap(), b"a");
        assert_eq!(
            fs::read(root.join("a.txt")).unwrap(),
            b"a",
            "the original stays"
        );
    }

    #[test]
    fn duplicates_are_numbered() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::write(root.join("notes.txt"), "n").unwrap();

        let first = copy_into(&root.join("notes.txt"), root).unwrap();
        assert_eq!(first, root.join("notes copy.txt"));
        let second = copy_into(&root.join("notes.txt"), root).unwrap();
        assert_eq!(second, root.join("notes copy 2.txt"));
        let third = copy_into(&root.join("notes.txt"), root).unwrap();
        assert_eq!(third, root.join("notes copy 3.txt"));
        // Duplicating a copy continues the series instead of nesting.
        let of_copy = copy_into(&first, root).unwrap();
        assert_eq!(of_copy, root.join("notes copy 4.txt"));
        for path in [&first, &second, &third, &of_copy] {
            assert_eq!(fs::read(path).unwrap(), b"n");
        }

        // A freed name is used again.
        fs::remove_file(&second).unwrap();
        assert_eq!(
            copy_into(&root.join("notes.txt"), root).unwrap(),
            root.join("notes copy 2.txt")
        );
    }

    #[test]
    fn copy_names_follow_the_file_manager_convention() {
        assert_eq!(
            first_names("a.txt", 4),
            ["a.txt", "a copy.txt", "a copy 2.txt", "a copy 3.txt"]
        );
        assert_eq!(
            first_names("Makefile", 3),
            ["Makefile", "Makefile copy", "Makefile copy 2"]
        );
        assert_eq!(
            first_names(".gitignore", 2),
            [".gitignore", ".gitignore copy"]
        );
        assert_eq!(
            first_names("archive.tar.gz", 2),
            ["archive.tar.gz", "archive.tar copy.gz"]
        );
        assert_eq!(
            first_names("a copy.txt", 3),
            ["a copy.txt", "a copy 2.txt", "a copy 3.txt"]
        );
        assert_eq!(
            first_names("a copy 9.txt", 2),
            ["a copy 9.txt", "a copy 10.txt"]
        );
        // Not our numbering: left alone.
        assert_eq!(
            first_names("a copy 0.txt", 2),
            ["a copy 0.txt", "a copy 0 copy.txt"]
        );
        assert_eq!(
            first_names("a copy 1.txt", 2),
            ["a copy 1.txt", "a copy 1 copy.txt"]
        );
        assert_eq!(first_names(" copy", 2), [" copy", " copy copy"]);
        assert_eq!(first_names("trailing.", 2), ["trailing.", "trailing. copy"]);
    }

    #[test]
    fn whole_trees_are_copied() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join("src/nested/empty")).unwrap();
        fs::write(root.join("src/main.rs"), "fn main() {}").unwrap();
        fs::write(root.join("src/nested/lib.rs"), "pub fn f() {}").unwrap();

        let copy = copy_into(&root.join("src"), root).unwrap();
        assert_eq!(copy, root.join("src copy"));
        assert_eq!(names(&copy), ["main.rs", "nested"]);
        assert_eq!(names(&copy.join("nested")), ["empty", "lib.rs"]);
        assert_eq!(
            fs::read(copy.join("nested/lib.rs")).unwrap(),
            b"pub fn f() {}"
        );
        assert!(copy.join("nested/empty").is_dir());

        let again = copy_into(&root.join("src"), root).unwrap();
        assert_eq!(again, root.join("src copy 2"));
    }

    #[test]
    fn a_folder_cannot_be_copied_into_itself() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join("a/b")).unwrap();
        for target in ["a", "a/b"] {
            let err = copy_into(&root.join("a"), &root.join(target)).unwrap_err();
            assert_eq!(err.kind, ErrorKind::InvalidInput, "{target}");
            assert!(err.message.contains("into itself"), "{}", err.message);
        }
        assert_eq!(names(&root.join("a")), ["b"]);
        assert!(names(&root.join("a/b")).is_empty());
        // A sibling whose name merely starts the same way is fine.
        fs::create_dir(root.join("ab")).unwrap();
        assert_eq!(
            copy_into(&root.join("a"), &root.join("ab")).unwrap(),
            root.join("ab/a")
        );
    }

    #[test]
    fn copying_needs_an_existing_source_and_a_folder_to_copy_into() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::write(root.join("a.txt"), "a").unwrap();
        let err = copy_into(&root.join("missing"), root).unwrap_err();
        assert_eq!(err.kind, ErrorKind::NotFound);
        let err = copy_into(&root.join("a.txt"), &root.join("nowhere")).unwrap_err();
        assert_eq!(err.kind, ErrorKind::NotFound);
        let err = copy_into(&root.join("a.txt"), &root.join("a.txt")).unwrap_err();
        assert_eq!(err.kind, ErrorKind::InvalidInput);
        assert_eq!(names(root), ["a.txt"]);
    }

    #[cfg(unix)]
    #[test]
    fn copies_keep_permissions_and_links() {
        use std::os::unix::fs::{PermissionsExt, symlink};

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::create_dir(root.join("tree")).unwrap();
        fs::write(root.join("tree/run.sh"), "#!/bin/sh\n").unwrap();
        fs::set_permissions(root.join("tree/run.sh"), fs::Permissions::from_mode(0o755)).unwrap();
        symlink("run.sh", root.join("tree/link")).unwrap();
        symlink("gone", root.join("tree/dangling")).unwrap();
        let _socket = std::os::unix::net::UnixListener::bind(root.join("tree/socket")).unwrap();
        // A folder that cannot be written to must still be copyable.
        fs::create_dir(root.join("tree/frozen")).unwrap();
        fs::write(root.join("tree/frozen/f.txt"), "f").unwrap();
        fs::set_permissions(root.join("tree/frozen"), fs::Permissions::from_mode(0o555)).unwrap();

        let result = copy_into(&root.join("tree"), root);
        let thaw = |path: PathBuf| {
            let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o755));
        };
        let copy = match result {
            Ok(copy) => copy,
            Err(err) => {
                thaw(root.join("tree/frozen"));
                panic!("{err}");
            }
        };
        let mode = |path: PathBuf| fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(copy.join("run.sh")), 0o755);
        assert_eq!(mode(copy.join("frozen")), 0o555);
        assert_eq!(fs::read(copy.join("frozen/f.txt")).unwrap(), b"f");
        assert_eq!(
            fs::read_link(copy.join("link")).unwrap(),
            Path::new("run.sh")
        );
        assert_eq!(
            fs::read_link(copy.join("dangling")).unwrap(),
            Path::new("gone")
        );
        assert!(!copy.join("socket").exists(), "special files are skipped");
        thaw(root.join("tree/frozen"));
        thaw(copy.join("frozen"));

        // A link on its own is copied as a link too.
        let link_copy = copy_into(&root.join("tree/link"), root).unwrap();
        assert_eq!(fs::read_link(&link_copy).unwrap(), Path::new("run.sh"));
    }

    #[test]
    fn moving_across_devices_copies_then_removes() {
        // Exercised directly: two file systems are not available in a test.
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join("from/sub")).unwrap();
        fs::write(root.join("from/sub/f.txt"), "f").unwrap();
        move_across_devices(&root.join("from"), &root.join("to")).unwrap();
        assert_eq!(names(root), ["to"]);
        assert_eq!(fs::read(root.join("to/sub/f.txt")).unwrap(), b"f");

        fs::write(root.join("taken"), "t").unwrap();
        let err = move_across_devices(&root.join("to"), &root.join("taken")).unwrap_err();
        assert_eq!(err.kind, ErrorKind::InvalidInput);
        assert_eq!(fs::read(root.join("taken")).unwrap(), b"t");
        assert!(root.join("to/sub/f.txt").exists());
    }

    /// Moving to the real trash touches the user's trash folder, so it only
    /// runs on request: `cargo test -p quark-core -- --ignored trash`.
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    #[test]
    #[ignore = "moves a file into the user's real trash"]
    fn trashing_moves_the_file_away() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("quark-core-trash-test.txt");
        fs::write(&path, "trash me").unwrap();
        match delete(&path, true) {
            Ok(()) => assert!(!path.exists()),
            Err(err) => {
                assert_eq!(err.kind, ErrorKind::Unsupported);
                assert!(path.exists(), "nothing is deleted when the trash fails");
            }
        }
    }
}
