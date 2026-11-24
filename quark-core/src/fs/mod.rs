// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! Files and directories: listing, reading, writing and the explorer's file
//! operations.
//!
//! Everything here is synchronous and touches only the paths it is given.
//! Paths are absolute, platform-native paths; results use the types of
//! [`quark_protocol::fs`].

use std::path::Path;

use quark_protocol::{
    Result,
    fs::{DirEntry, EntryKind},
};

use crate::{natural, rules::IgnoreRules, util};

pub(crate) mod atomic;
mod bytes;
mod kind;
mod ops;
pub(crate) mod text;

pub use bytes::read_bytes;
pub use kind::stat;
pub use ops::{copy_into, create_dir, create_file, delete, rename};
pub use text::{read_text, write_text};

/// What [`read_dir`] leaves out.
#[derive(Debug, Clone, Default)]
pub struct ListOptions {
    /// List dot-files and files carrying the platform's hidden attribute.
    pub show_hidden: bool,
    /// List files matched by the ignore rules (flagged
    /// [`DirEntry::ignored`]).
    pub show_ignored: bool,
    /// Exact names that are never listed, such as `.git` or `.DS_Store`.
    pub hidden_names: Vec<String>,
}

/// List one directory level: directories first (links to directories count
/// as directories), then case-insensitive natural order by name, so `file2`
/// comes before `file10`.
///
/// `root` is the workspace root against which ignore rules are evaluated:
/// `.gitignore` files from the root down to `dir`, `.git/info/exclude`, the
/// user's global excludes and, inside a repository, the rules of the
/// directories between the repository root and `root`. Matching entries have
/// [`DirEntry::ignored`] set and are left out unless
/// [`ListOptions::show_ignored`]. Without a root, or for a `dir` outside it,
/// nothing is ignored.
///
/// Dot-files are [`DirEntry::hidden`], as are files with the hidden attribute
/// on Windows and the hidden flag on macOS; they are left out unless
/// [`ListOptions::show_hidden`]. Names in [`ListOptions::hidden_names`] are
/// always left out.
///
/// [`DirEntry::is_dir_like`] is set for directories as well as for symbolic
/// links that lead to one. [`DirEntry::size`] is the size of a file (through
/// a link, of its target) and zero for directories.
pub fn read_dir(dir: &Path, root: Option<&Path>, options: &ListOptions) -> Result<Vec<DirEntry>> {
    let rules = root
        .filter(|root| dir.starts_with(root))
        .map(IgnoreRules::new);
    list(dir, rules.as_ref(), options)
}

/// [`read_dir`] with ignore rules that are already loaded.
pub(crate) fn list(
    dir: &Path,
    rules: Option<&IgnoreRules>,
    options: &ListOptions,
) -> Result<Vec<DirEntry>> {
    let reader = std::fs::read_dir(dir).map_err(|e| util::io_error("list", dir, &e))?;
    let mut entries = Vec::new();
    for entry in reader {
        // An entry that vanished or cannot be examined is simply not listed.
        let Ok(entry) = entry else { continue };
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        let name = entry.file_name().to_string_lossy().into_owned();
        if is_hidden_name(&name, &options.hidden_names) {
            continue;
        }
        let path = entry.path();
        // Does not follow links; free on Windows, one `lstat` elsewhere.
        let meta = entry.metadata().ok();

        let (kind, is_dir_like, size) = if file_type.is_symlink() {
            match std::fs::metadata(&path) {
                Ok(target) if target.is_dir() => (EntryKind::Symlink, true, 0),
                Ok(target) => (EntryKind::Symlink, false, target.len()),
                // A dangling link.
                Err(_) => (EntryKind::Symlink, false, 0),
            }
        } else if file_type.is_dir() {
            (EntryKind::Dir, true, 0)
        } else {
            (
                EntryKind::File,
                false,
                meta.as_ref().map_or(0, std::fs::Metadata::len),
            )
        };

        let hidden = name.starts_with('.') || meta.as_ref().is_some_and(has_hidden_attribute);
        if hidden && !options.show_hidden {
            continue;
        }
        // To Git a link is a file, whatever it points at: `build/` does not
        // match a link called `build`.
        let ignored = rules.is_some_and(|rules| rules.is_ignored(&path, kind == EntryKind::Dir));
        if ignored && !options.show_ignored {
            continue;
        }
        entries.push(DirEntry {
            name,
            path: util::path_string(&path),
            kind,
            is_dir_like,
            hidden,
            ignored,
            size,
        });
    }
    entries.sort_by(|a, b| {
        b.is_dir_like
            .cmp(&a.is_dir_like)
            .then_with(|| natural::cmp_names(&a.name, &b.name))
    });
    Ok(entries)
}

/// Names are compared exactly, except on the platforms whose file systems
/// ignore case by default, where `thumbs.db` hides `Thumbs.db` too.
fn is_hidden_name(name: &str, hidden_names: &[String]) -> bool {
    if cfg!(any(windows, target_vendor = "apple")) {
        hidden_names
            .iter()
            .any(|hidden| hidden.eq_ignore_ascii_case(name))
    } else {
        hidden_names.iter().any(|hidden| hidden == name)
    }
}

#[cfg(windows)]
fn has_hidden_attribute(meta: &std::fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;
    const FILE_ATTRIBUTE_HIDDEN: u32 = 0x2;
    meta.file_attributes() & FILE_ATTRIBUTE_HIDDEN != 0
}

#[cfg(target_vendor = "apple")]
fn has_hidden_attribute(meta: &std::fs::Metadata) -> bool {
    use std::os::darwin::fs::MetadataExt;
    /// `UF_HIDDEN` from `<sys/stat.h>`: what `chflags hidden` sets.
    const UF_HIDDEN: u32 = 0x8000;
    meta.st_flags() & UF_HIDDEN != 0
}

#[cfg(not(any(windows, target_vendor = "apple")))]
fn has_hidden_attribute(_meta: &std::fs::Metadata) -> bool {
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use quark_protocol::ErrorKind;
    use std::fs;

    fn names(entries: &[DirEntry]) -> Vec<&str> {
        entries.iter().map(|entry| entry.name.as_str()).collect()
    }

    fn show_all() -> ListOptions {
        ListOptions {
            show_hidden: true,
            show_ignored: true,
            hidden_names: Vec::new(),
        }
    }

    #[test]
    fn folders_come_first_then_natural_order() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        for name in [
            "file10.txt",
            "file2.txt",
            "File1.txt",
            "b.rs",
            "A.rs",
            "zeta",
        ] {
            fs::write(root.join(name), "x").unwrap();
        }
        for name in ["src", "Docs", "assets10", "assets9"] {
            fs::create_dir(root.join(name)).unwrap();
        }
        let entries = read_dir(root, None, &show_all()).unwrap();
        assert_eq!(
            names(&entries),
            [
                "assets9",
                "assets10",
                "Docs",
                "src",
                "A.rs",
                "b.rs",
                "File1.txt",
                "file2.txt",
                "file10.txt",
                "zeta",
            ]
        );
        let docs = &entries[2];
        assert_eq!(docs.kind, EntryKind::Dir);
        assert!(docs.is_dir_like);
        assert_eq!(docs.size, 0);
        assert_eq!(docs.path, util::path_string(&root.join("Docs")));
        let file = &entries[4];
        assert_eq!(file.kind, EntryKind::File);
        assert!(!file.is_dir_like);
        assert_eq!(file.size, 1);
        assert!(!file.hidden && !file.ignored);
    }

    #[test]
    fn dot_files_are_hidden_unless_asked_for() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::write(root.join(".env"), "x").unwrap();
        fs::write(root.join("main.rs"), "x").unwrap();
        fs::create_dir(root.join(".github")).unwrap();
        fs::create_dir(root.join(".git")).unwrap();

        let hidden_off = ListOptions::default();
        assert_eq!(
            names(&read_dir(root, None, &hidden_off).unwrap()),
            ["main.rs"]
        );

        let entries = read_dir(root, None, &show_all()).unwrap();
        assert_eq!(names(&entries), [".git", ".github", ".env", "main.rs"]);
        assert!(entries[0].hidden && entries[1].hidden && entries[2].hidden);
        assert!(!entries[3].hidden);

        // Named exclusions win over "show hidden".
        let options = ListOptions {
            hidden_names: vec![".git".into(), "main.rs".into()],
            ..show_all()
        };
        assert_eq!(
            names(&read_dir(root, None, &options).unwrap()),
            [".github", ".env"]
        );
    }

    #[test]
    fn ignored_entries_are_flagged_or_left_out() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::write(
            root.join(".gitignore"),
            "target/\n*.log\n/only-at-root.txt\n",
        )
        .unwrap();
        fs::create_dir_all(root.join("target/debug")).unwrap();
        fs::create_dir_all(root.join("src/nested")).unwrap();
        fs::write(root.join("build.log"), "x").unwrap();
        fs::write(root.join("only-at-root.txt"), "x").unwrap();
        fs::write(root.join("main.rs"), "x").unwrap();
        // A nested file adds rules and takes one back.
        fs::write(
            root.join("src/.gitignore"),
            "generated.rs\n!important.log\n",
        )
        .unwrap();
        for name in [
            "generated.rs",
            "important.log",
            "other.log",
            "lib.rs",
            "only-at-root.txt",
        ] {
            fs::write(root.join("src").join(name), "x").unwrap();
        }
        fs::write(root.join("src/nested/generated.rs"), "x").unwrap();
        fs::write(root.join("src/nested/deep.rs"), "x").unwrap();

        let flagged = |dir: &Path| -> Vec<(String, bool)> {
            read_dir(dir, Some(root), &show_all())
                .unwrap()
                .into_iter()
                .map(|entry| (entry.name, entry.ignored))
                .collect()
        };
        let pairs = |pairs: &[(&str, bool)]| -> Vec<(String, bool)> {
            pairs.iter().map(|(n, i)| ((*n).to_owned(), *i)).collect()
        };
        assert_eq!(
            flagged(root),
            pairs(&[
                ("src", false),
                ("target", true),
                (".gitignore", false),
                ("build.log", true),
                ("main.rs", false),
                ("only-at-root.txt", true),
            ])
        );
        assert_eq!(
            flagged(&root.join("src")),
            pairs(&[
                ("nested", false),
                (".gitignore", false),
                ("generated.rs", true),
                ("important.log", false),
                ("lib.rs", false),
                ("only-at-root.txt", false),
                ("other.log", true),
            ])
        );
        // The nested file's rules reach further down.
        assert_eq!(
            flagged(&root.join("src/nested")),
            pairs(&[("deep.rs", false), ("generated.rs", true)])
        );
        // Everything below an ignored folder is ignored.
        assert_eq!(flagged(&root.join("target")), pairs(&[("debug", true)]));

        let visible = ListOptions {
            show_hidden: true,
            show_ignored: false,
            hidden_names: Vec::new(),
        };
        assert_eq!(
            names(&read_dir(root, Some(root), &visible).unwrap()),
            ["src", ".gitignore", "main.rs"]
        );
        assert!(
            read_dir(&root.join("target"), Some(root), &visible)
                .unwrap()
                .is_empty()
        );
        // Without a root (or outside it) there are no rules to apply.
        assert!(
            read_dir(root, None, &show_all())
                .unwrap()
                .iter()
                .all(|entry| !entry.ignored)
        );
        let elsewhere = tempfile::tempdir().unwrap();
        fs::write(elsewhere.path().join("x.log"), "x").unwrap();
        assert!(
            read_dir(elsewhere.path(), Some(root), &show_all())
                .unwrap()
                .iter()
                .all(|entry| !entry.ignored)
        );
    }

    #[test]
    fn the_local_exclude_file_counts() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join(".git/info")).unwrap();
        fs::write(root.join(".git/info/exclude"), "scratch/\n").unwrap();
        fs::create_dir(root.join("scratch")).unwrap();
        fs::create_dir(root.join("src")).unwrap();
        let entries = read_dir(root, Some(root), &show_all()).unwrap();
        let flags: Vec<(&str, bool)> = entries
            .iter()
            .map(|entry| (entry.name.as_str(), entry.ignored))
            .collect();
        assert_eq!(flags, [(".git", true), ("scratch", true), ("src", false)]);
    }

    #[cfg(unix)]
    #[test]
    fn links_are_listed_with_what_they_lead_to() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::create_dir(root.join("real-dir")).unwrap();
        fs::write(root.join("real-file.txt"), "12345").unwrap();
        symlink("real-dir", root.join("b-link-to-dir")).unwrap();
        symlink("real-file.txt", root.join("a-link-to-file")).unwrap();
        symlink("nowhere", root.join("dangling")).unwrap();

        let entries = read_dir(root, None, &show_all()).unwrap();
        // The link to a folder sorts with the folders.
        assert_eq!(
            names(&entries),
            [
                "b-link-to-dir",
                "real-dir",
                "a-link-to-file",
                "dangling",
                "real-file.txt"
            ]
        );
        let by_name = |name: &str| entries.iter().find(|entry| entry.name == name).unwrap();
        let dir_link = by_name("b-link-to-dir");
        assert_eq!(dir_link.kind, EntryKind::Symlink);
        assert!(dir_link.is_dir_like);
        let file_link = by_name("a-link-to-file");
        assert_eq!(file_link.kind, EntryKind::Symlink);
        assert!(!file_link.is_dir_like);
        assert_eq!(file_link.size, 5);
        let dangling = by_name("dangling");
        assert_eq!(dangling.kind, EntryKind::Symlink);
        assert!(!dangling.is_dir_like);
        assert_eq!(dangling.size, 0);
    }

    #[cfg(unix)]
    #[test]
    fn a_folder_pattern_does_not_ignore_a_link_of_that_name() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::write(root.join(".gitignore"), "out/\n").unwrap();
        fs::create_dir(root.join("real")).unwrap();
        std::os::unix::fs::symlink("real", root.join("out")).unwrap();
        let entries = read_dir(root, Some(root), &show_all()).unwrap();
        let out = entries.iter().find(|entry| entry.name == "out").unwrap();
        assert!(out.is_dir_like);
        assert!(!out.ignored);
    }

    #[test]
    fn listing_fails_for_files_and_missing_folders() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("file.txt");
        fs::write(&file, "x").unwrap();
        let err = read_dir(&file, None, &show_all()).unwrap_err();
        assert_eq!(err.kind, ErrorKind::Io);
        assert!(err.message.starts_with("Could not list"), "{}", err.message);
        let err = read_dir(&dir.path().join("missing"), None, &show_all()).unwrap_err();
        assert_eq!(err.kind, ErrorKind::NotFound);
        let listed = read_dir(dir.path(), None, &ListOptions::default()).unwrap();
        assert_eq!(names(&listed), ["file.txt"]);
    }

    #[test]
    fn hidden_names_match_exactly() {
        let hidden = vec![".DS_Store".to_owned(), "Thumbs.db".to_owned()];
        assert!(is_hidden_name("Thumbs.db", &hidden));
        assert!(is_hidden_name(".DS_Store", &hidden));
        assert!(!is_hidden_name("Thumbs.db.bak", &hidden));
        assert_eq!(
            is_hidden_name("thumbs.db", &hidden),
            cfg!(any(windows, target_vendor = "apple"))
        );
        assert!(!is_hidden_name("anything", &[]));
    }
}
