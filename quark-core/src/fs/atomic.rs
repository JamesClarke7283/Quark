// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! Replacing a file's contents without ever leaving it half-written.
//!
//! The new contents go to a temporary file next to the target, are flushed to
//! disk, and the temporary file is then renamed over the target. Readers see
//! either the old file or the new one, and a crash or a full disk leaves the
//! old one intact.
//!
//! Renaming creates a *new* file, so care is taken that nothing the old file
//! had is lost on the way:
//!
//! * permissions are copied, and on Unix the owner and group as well;
//! * a symbolic link is followed and its target replaced, the link stays;
//! * a file the user may not write is refused, even though replacing the
//!   directory entry would have worked;
//! * where a rename cannot preserve the file's identity (several hard links,
//!   an owner that cannot be restored, a directory that does not allow new
//!   files) the contents are written in place instead, the way a plain save
//!   would.

use std::{
    fs::{self, File, Metadata, OpenOptions},
    io::{self, Write},
    path::{Path, PathBuf},
};

/// Prefix and suffix of the temporary files created next to a target. The
/// file watcher recognises them and does not report them.
pub(crate) const TEMP_PREFIX: &str = ".quark-";
pub(crate) const TEMP_SUFFIX: &str = ".tmp";

/// True for the name of a temporary file made by [`write`].
pub(crate) fn is_temp_name(name: &std::ffi::OsStr) -> bool {
    name.to_str()
        .is_some_and(|name| name.starts_with(TEMP_PREFIX) && name.ends_with(TEMP_SUFFIX))
}

/// Replace the contents of the file at `path` with `bytes`, creating the file
/// (and missing parent directories) when it does not exist.
pub(crate) fn write(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let target = resolve_links(path);
    match fs::metadata(&target) {
        Ok(existing) => replace(&target, &existing, bytes),
        Err(err) if err.kind() == io::ErrorKind::NotFound => create(&target, bytes),
        Err(err) => Err(err),
    }
}

/// Follow symbolic links so that the file a link points at is replaced, not
/// the link. A dangling link resolves to the path it names.
fn resolve_links(path: &Path) -> PathBuf {
    const MAX_HOPS: usize = 32;

    let mut current = path.to_path_buf();
    for _ in 0..MAX_HOPS {
        let is_link = fs::symlink_metadata(&current).is_ok_and(|meta| meta.is_symlink());
        if !is_link {
            break;
        }
        let Ok(target) = fs::read_link(&current) else {
            break;
        };
        current = match current.parent() {
            // `join` keeps an absolute target as it is.
            Some(parent) => parent.join(target),
            None => target,
        };
    }
    current
}

fn replace(target: &Path, existing: &Metadata, bytes: &[u8]) -> io::Result<()> {
    if existing.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::IsADirectory,
            "it is a folder",
        ));
    }
    if !existing.is_file() {
        // Opening a pipe or a device for writing can block for ever.
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "it is not a regular file",
        ));
    }
    // Replacing a directory entry needs write access to the directory only.
    // Honour the file's own protection the way writing to it would.
    OpenOptions::new().write(true).open(target)?;

    if has_other_links(existing) {
        return write_in_place(target, bytes);
    }
    match write_through_temp(target, Some(existing), bytes) {
        Ok(()) => Ok(()),
        // Not allowed to create a file here, to restore the owner or to
        // rename over the target: the file itself is writable (checked
        // above), so store the contents the plain way.
        Err(err) if err.kind() == io::ErrorKind::PermissionDenied => write_in_place(target, bytes),
        Err(err) => Err(err),
    }
}

fn create(target: &Path, bytes: &[u8]) -> io::Result<()> {
    if let Some(parent) = parent_of(target) {
        fs::create_dir_all(parent)?;
    }
    write_through_temp(target, None, bytes)
}

/// The directory `path` is in, or `None` for a bare file name (the current
/// directory).
fn parent_of(path: &Path) -> Option<&Path> {
    path.parent()
        .filter(|parent| !parent.as_os_str().is_empty())
}

fn write_through_temp(target: &Path, existing: Option<&Metadata>, bytes: &[u8]) -> io::Result<()> {
    let dir = parent_of(target).unwrap_or(Path::new("."));
    let mut builder = tempfile::Builder::new();
    builder.prefix(TEMP_PREFIX).suffix(TEMP_SUFFIX);
    #[cfg(unix)]
    if existing.is_none() {
        // Temporary files are private by default. A new file gets what any
        // newly created file gets: read and write for all, less the umask.
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(fs::Permissions::from_mode(0o666));
    }
    let mut temp = builder.tempfile_in(dir)?;
    temp.write_all(bytes)?;
    if let Some(existing) = existing {
        keep_owner(temp.as_file(), existing)?;
        fs::set_permissions(temp.path(), existing.permissions())?;
    }
    // The data must be on disk before the rename is: otherwise a power cut
    // can leave the new name pointing at an empty file.
    temp.as_file().sync_all()?;
    temp.persist(target).map_err(|err| err.error)?;
    sync_dir(dir);
    Ok(())
}

fn write_in_place(target: &Path, bytes: &[u8]) -> io::Result<()> {
    let mut file = OpenOptions::new().write(true).truncate(true).open(target)?;
    file.write_all(bytes)?;
    file.sync_all()
}

/// Whether other directory entries share the file's contents. Renaming a new
/// file over one of them would silently split them apart.
#[cfg(unix)]
fn has_other_links(meta: &Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    meta.nlink() > 1
}

#[cfg(not(unix))]
fn has_other_links(_meta: &Metadata) -> bool {
    false
}

/// Give the temporary file the owner and group of the file it will replace.
/// Fails with a permission error when the user may not do that.
#[cfg(unix)]
fn keep_owner(temp: &File, existing: &Metadata) -> io::Result<()> {
    use std::os::unix::fs::{MetadataExt, fchown};

    let created = temp.metadata()?;
    let uid = (created.uid() != existing.uid()).then(|| existing.uid());
    let gid = (created.gid() != existing.gid()).then(|| existing.gid());
    if uid.is_none() && gid.is_none() {
        return Ok(());
    }
    fchown(temp, uid, gid)
}

#[cfg(not(unix))]
fn keep_owner(_temp: &File, _existing: &Metadata) -> io::Result<()> {
    Ok(())
}

/// Flush the directory so that the rename itself survives a power cut. Best
/// effort: not every file system supports it and the data is safe either way.
#[cfg(unix)]
fn sync_dir(dir: &Path) {
    if let Ok(dir) = File::open(dir) {
        let _ = dir.sync_all();
    }
}

#[cfg(not(unix))]
fn sync_dir(_dir: &Path) {}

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

    #[test]
    fn contents_are_replaced_and_no_temporary_file_is_left() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.txt");
        fs::write(&path, "old contents, rather long").unwrap();
        write(&path, b"new").unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"new");
        write(&path, b"").unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"");
        assert_eq!(names(dir.path()), ["a.txt"]);
    }

    #[test]
    fn new_files_and_their_folders_are_created() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a/b/c.txt");
        write(&path, b"hello").unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"hello");
        assert_eq!(names(&dir.path().join("a/b")), ["c.txt"]);
    }

    #[test]
    fn folders_cannot_be_overwritten() {
        let dir = tempfile::tempdir().unwrap();
        let err = write(dir.path(), b"x").unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::IsADirectory);
    }

    #[test]
    fn temporary_names_are_recognised() {
        use std::ffi::OsStr;
        assert!(is_temp_name(OsStr::new(".quark-a1B2c3.tmp")));
        assert!(!is_temp_name(OsStr::new("notes.tmp")));
        assert!(!is_temp_name(OsStr::new(".quark-settings")));

        // The names really used match.
        let dir = tempfile::tempdir().unwrap();
        let temp = tempfile::Builder::new()
            .prefix(TEMP_PREFIX)
            .suffix(TEMP_SUFFIX)
            .tempfile_in(dir.path())
            .unwrap();
        assert!(is_temp_name(temp.path().file_name().unwrap()));
    }

    #[cfg(unix)]
    mod unix {
        use super::*;
        use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};

        fn mode(path: &Path) -> u32 {
            fs::metadata(path).unwrap().permissions().mode() & 0o7777
        }

        /// True when permission bits do not stop this process (the superuser).
        fn privileged(dir: &Path) -> bool {
            let probe = dir.join("probe");
            fs::write(&probe, "x").unwrap();
            fs::set_permissions(&probe, fs::Permissions::from_mode(0o444)).unwrap();
            let writable = OpenOptions::new().write(true).open(&probe).is_ok();
            fs::remove_file(&probe).unwrap();
            writable
        }

        #[test]
        fn permissions_survive_a_save() {
            let dir = tempfile::tempdir().unwrap();
            for wanted in [0o755, 0o640, 0o600, 0o664] {
                let path = dir.path().join(format!("file-{wanted:o}"));
                fs::write(&path, "#!/bin/sh\n").unwrap();
                fs::set_permissions(&path, fs::Permissions::from_mode(wanted)).unwrap();
                let inode = fs::metadata(&path).unwrap().ino();
                write(&path, b"#!/bin/sh\necho hi\n").unwrap();
                assert_eq!(mode(&path), wanted, "mode {wanted:o}");
                assert_eq!(fs::read(&path).unwrap(), b"#!/bin/sh\necho hi\n");
                // It really was replaced by a new file, not rewritten.
                assert_ne!(fs::metadata(&path).unwrap().ino(), inode);
            }
        }

        #[test]
        fn new_files_get_the_default_permissions() {
            let dir = tempfile::tempdir().unwrap();
            let reference = dir.path().join("reference");
            File::create(&reference).unwrap();
            let path = dir.path().join("new.txt");
            write(&path, b"x").unwrap();
            assert_eq!(mode(&path), mode(&reference));
        }

        #[test]
        fn symbolic_links_are_followed_and_kept() {
            let dir = tempfile::tempdir().unwrap();
            fs::create_dir(dir.path().join("real")).unwrap();
            let target = dir.path().join("real/target.txt");
            fs::write(&target, "old").unwrap();
            fs::set_permissions(&target, fs::Permissions::from_mode(0o640)).unwrap();

            // A relative link, reached through a second link.
            let link = dir.path().join("link.txt");
            symlink("real/target.txt", &link).unwrap();
            let outer = dir.path().join("outer.txt");
            symlink(&link, &outer).unwrap();

            write(&outer, b"new").unwrap();
            assert!(fs::symlink_metadata(&outer).unwrap().is_symlink());
            assert!(fs::symlink_metadata(&link).unwrap().is_symlink());
            assert!(!fs::symlink_metadata(&target).unwrap().is_symlink());
            assert_eq!(fs::read(&target).unwrap(), b"new");
            assert_eq!(mode(&target), 0o640);
            assert_eq!(names(&dir.path().join("real")), ["target.txt"]);
        }

        #[test]
        fn a_dangling_link_gets_its_target_created() {
            let dir = tempfile::tempdir().unwrap();
            let link = dir.path().join("link.txt");
            symlink("missing/target.txt", &link).unwrap();
            write(&link, b"made").unwrap();
            assert!(fs::symlink_metadata(&link).unwrap().is_symlink());
            assert_eq!(
                fs::read(dir.path().join("missing/target.txt")).unwrap(),
                b"made"
            );
        }

        #[test]
        fn link_loops_end_in_an_error_not_a_hang() {
            let dir = tempfile::tempdir().unwrap();
            let a = dir.path().join("a");
            let b = dir.path().join("b");
            symlink(&b, &a).unwrap();
            symlink(&a, &b).unwrap();
            assert!(write(&a, b"x").is_err());
        }

        #[test]
        fn hard_links_keep_sharing_their_contents() {
            let dir = tempfile::tempdir().unwrap();
            let first = dir.path().join("first.txt");
            let second = dir.path().join("second.txt");
            fs::write(&first, "old").unwrap();
            fs::hard_link(&first, &second).unwrap();
            write(&first, b"new for both").unwrap();
            assert_eq!(fs::read(&second).unwrap(), b"new for both");
            assert_eq!(
                fs::metadata(&first).unwrap().ino(),
                fs::metadata(&second).unwrap().ino()
            );
        }

        #[test]
        fn read_only_files_are_refused_and_left_alone() {
            let dir = tempfile::tempdir().unwrap();
            if privileged(dir.path()) {
                eprintln!("skipped: running with privileges that ignore permission bits");
                return;
            }
            let path = dir.path().join("locked.txt");
            fs::write(&path, "keep me").unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o444)).unwrap();
            let err = write(&path, b"overwritten").unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
            assert_eq!(fs::read(&path).unwrap(), b"keep me");
            assert_eq!(mode(&path), 0o444);
            assert_eq!(names(dir.path()), ["locked.txt"]);
        }

        #[test]
        fn a_writable_file_in_a_read_only_folder_is_written_in_place() {
            let dir = tempfile::tempdir().unwrap();
            let folder = dir.path().join("frozen");
            fs::create_dir(&folder).unwrap();
            let path = folder.join("file.txt");
            fs::write(&path, "old").unwrap();
            let inode = fs::metadata(&path).unwrap().ino();
            fs::set_permissions(&folder, fs::Permissions::from_mode(0o555)).unwrap();

            let result = write(&path, b"new");
            // Let the temporary directory be removed again, whatever happened.
            fs::set_permissions(&folder, fs::Permissions::from_mode(0o755)).unwrap();
            result.unwrap();
            assert_eq!(fs::read(&path).unwrap(), b"new");
            assert_eq!(names(&folder), ["file.txt"]);
            if !privileged(dir.path()) {
                assert_eq!(fs::metadata(&path).unwrap().ino(), inode);
            }
        }

        #[test]
        fn special_files_are_refused() {
            let dir = tempfile::tempdir().unwrap();
            let socket = dir.path().join("socket");
            let _listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
            let err = write(&socket, b"x").unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        }
    }
}
