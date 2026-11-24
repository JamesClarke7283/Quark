// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! Confining the assistant's file access to the open workspace.
//!
//! Every path a model names is resolved here before anything touches the file
//! system. A path is accepted only if, after removing `.` and `..` and after
//! following every symbolic link on the way, it still lies inside the
//! workspace root. That stops `../../etc/passwd`, absolute paths elsewhere,
//! and links inside the workspace that point out of it.

use std::path::{Component, Path, PathBuf};

/// The workspace the tools may work in.
#[derive(Debug, Clone)]
pub(crate) struct Workspace {
    /// The root as the IDE knows it.
    root: PathBuf,
    /// The root with every symbolic link resolved.
    canonical_root: PathBuf,
}

/// A path that has been checked to lie inside the workspace.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Resolved {
    /// The path for file-system operations: fully resolved, so that a link
    /// swapped in later cannot redirect them to an unchecked place.
    pub real: PathBuf,
    /// The path as the IDE names the file (below its own idea of the root);
    /// used to talk to the host and in results.
    pub ide: PathBuf,
    /// The path relative to the workspace root with `/` separators, for
    /// messages. `.` for the root itself.
    pub relative: String,
}

impl Workspace {
    /// The workspace at `root`, or an explanation of why file tools cannot work.
    pub(crate) fn open(root: Option<PathBuf>) -> Result<Self, String> {
        let root = root.ok_or_else(|| {
            "No folder is open in the IDE, so there is no workspace to work in. Ask the user to \
             open a folder."
                .to_owned()
        })?;
        let canonical_root = root.canonicalize().map_err(|error| {
            format!(
                "The workspace folder {} cannot be accessed: {error}",
                root.display()
            )
        })?;
        Ok(Self {
            root,
            canonical_root,
        })
    }

    /// The root with symbolic links resolved.
    pub(crate) fn real_root(&self) -> &Path {
        &self.canonical_root
    }

    /// Check `input` (relative to the root, or absolute) and resolve it. The
    /// path need not exist.
    pub(crate) fn resolve(&self, input: &str) -> Result<Resolved, String> {
        let typed = input.trim();
        if typed.is_empty() {
            return Err("The path is empty.".to_owned());
        }
        if typed.contains('\0') {
            return Err("The path contains a NUL character.".to_owned());
        }
        let given = Path::new(typed);
        let joined = if given.is_absolute() {
            given.to_path_buf()
        } else {
            // Relative paths are relative to the workspace root; resolve them
            // against the real root so that the comparison below is exact.
            self.canonical_root.join(given)
        };
        let lexical = normalize(&joined);
        let real = resolve_links(&lexical).map_err(|error| match error.kind() {
            std::io::ErrorKind::NotFound => {
                format!("{typed} is a broken symbolic link.")
            }
            _ => format!("{typed} cannot be accessed: {error}"),
        })?;
        // An absolute path may name the workspace by the IDE's root or by the
        // real one; both are the same place.
        let inside = real
            .strip_prefix(&self.canonical_root)
            .ok()
            .map(Path::to_path_buf);
        let Some(inside) = inside else {
            return Err(format!(
                "{typed} is outside the workspace ({}). The assistant's file tools only work \
                 inside the open folder.",
                self.root.display()
            ));
        };
        let relative = if inside.as_os_str().is_empty() {
            ".".to_owned()
        } else {
            inside
                .components()
                .map(|component| component.as_os_str().to_string_lossy().into_owned())
                .collect::<Vec<_>>()
                .join("/")
        };
        Ok(Resolved {
            ide: self.root.join(&inside),
            real,
            relative,
        })
    }

    /// `path` relative to the workspace root for display, with `/` separators;
    /// the path itself when it is not inside.
    pub(crate) fn display(&self, path: &Path) -> String {
        let inside = path
            .strip_prefix(&self.canonical_root)
            .or_else(|_| path.strip_prefix(&self.root))
            .ok();
        match inside {
            Some(inside) if inside.as_os_str().is_empty() => ".".to_owned(),
            Some(inside) => inside
                .components()
                .map(|component| component.as_os_str().to_string_lossy().into_owned())
                .collect::<Vec<_>>()
                .join("/"),
            None => path.display().to_string(),
        }
    }
}

/// Remove `.` and resolve `..` without consulting the file system.
fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                // `..` at the root stays at the root, as the kernel has it.
                if matches!(out.components().next_back(), Some(Component::Normal(_))) {
                    out.pop();
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// Resolve every symbolic link of `path`. The part of the path that does not
/// exist yet (a file about to be created, with its directories) is kept as it
/// is: it cannot contain links, and `normalize` removed its `..`.
fn resolve_links(path: &Path) -> std::io::Result<PathBuf> {
    let mut existing = path;
    let mut missing: Vec<&std::ffi::OsStr> = Vec::new();
    loop {
        // `symlink_metadata` also succeeds for a link whose target is gone,
        // which `canonicalize` below then reports.
        match std::fs::symlink_metadata(existing) {
            Ok(_) => break,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                match (existing.file_name(), existing.parent()) {
                    (Some(name), Some(parent)) => {
                        missing.push(name);
                        existing = parent;
                    }
                    _ => return Err(error),
                }
            }
            Err(error) => return Err(error),
        }
    }
    let mut resolved = existing.canonicalize()?;
    for name in missing.into_iter().rev() {
        resolved.push(name);
    }
    Ok(resolved)
}

/// A workspace-relative rendering of a path a model supplied, for one-line
/// summaries. Purely textual: the path is not checked or resolved.
pub(crate) fn summary_path(root: Option<&Path>, input: &str) -> String {
    let typed = input.trim();
    if typed.is_empty() || typed == "." {
        return ".".to_owned();
    }
    let path = Path::new(typed);
    let shown = root
        .and_then(|root| path.strip_prefix(root).ok())
        .map(|inside| inside.to_string_lossy().into_owned())
        .unwrap_or_else(|| typed.to_owned());
    let shown = shown.trim_start_matches("./").replace('\\', "/");
    if shown.is_empty() {
        ".".to_owned()
    } else {
        crate::error::clip(&shown, 80)
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    fn workspace() -> (tempfile::TempDir, Workspace) {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("src/nested")).unwrap();
        fs::write(dir.path().join("src/main.rs"), "fn main() {}\n").unwrap();
        let workspace = Workspace::open(Some(dir.path().to_path_buf())).unwrap();
        (dir, workspace)
    }

    #[test]
    fn a_workspace_needs_an_existing_folder() {
        assert!(
            Workspace::open(None)
                .unwrap_err()
                .contains("No folder is open")
        );
        let dir = tempfile::tempdir().unwrap();
        let gone = dir.path().join("gone");
        assert!(
            Workspace::open(Some(gone))
                .unwrap_err()
                .contains("cannot be accessed")
        );
    }

    #[test]
    fn relative_and_absolute_paths_inside_resolve() {
        let (dir, workspace) = workspace();
        let real_root = dir.path().canonicalize().unwrap();

        let file = workspace.resolve("src/main.rs").unwrap();
        assert_eq!(file.real, real_root.join("src/main.rs"));
        assert_eq!(file.ide, dir.path().join("src/main.rs"));
        assert_eq!(file.relative, "src/main.rs");

        assert_eq!(workspace.resolve("./src/../src/./main.rs").unwrap(), file);
        assert_eq!(
            workspace
                .resolve(&dir.path().join("src/main.rs").to_string_lossy())
                .unwrap(),
            file
        );
        assert_eq!(
            workspace
                .resolve(&real_root.join("src/main.rs").to_string_lossy())
                .unwrap(),
            file
        );
        assert_eq!(workspace.resolve("  src/main.rs ").unwrap(), file);

        assert_eq!(workspace.resolve(".").unwrap().relative, ".");
        assert_eq!(workspace.resolve("src/..").unwrap().relative, ".");

        // Paths that do not exist yet resolve too, with their missing directories.
        let new = workspace.resolve("src/new/dir/file.rs").unwrap();
        assert_eq!(new.real, real_root.join("src/new/dir/file.rs"));
        assert_eq!(new.relative, "src/new/dir/file.rs");
    }

    #[test]
    fn paths_that_escape_are_refused() {
        let (dir, workspace) = workspace();
        let outside = dir.path().parent().unwrap().join("elsewhere.txt");
        for escape in [
            "..",
            "../",
            "../elsewhere.txt",
            "src/../../elsewhere.txt",
            "src/nested/../../../x",
            "/etc/passwd",
            "/",
            &outside.to_string_lossy(),
        ] {
            let error = workspace.resolve(escape).unwrap_err();
            assert!(error.contains("outside the workspace"), "{escape}: {error}");
        }
        assert!(workspace.resolve("").unwrap_err().contains("empty"));
        assert!(workspace.resolve("   ").unwrap_err().contains("empty"));
        assert!(workspace.resolve("a\0b").unwrap_err().contains("NUL"));
    }

    #[cfg(unix)]
    #[test]
    fn symbolic_links_out_of_the_workspace_are_refused() {
        use std::os::unix::fs::symlink;
        let (dir, workspace) = workspace();
        let outside = tempfile::tempdir().unwrap();
        fs::write(outside.path().join("secret.txt"), "secret").unwrap();

        // A link to a directory outside, a link to a file outside, and a
        // path through such a link to something that does not exist yet.
        symlink(outside.path(), dir.path().join("out")).unwrap();
        symlink(
            outside.path().join("secret.txt"),
            dir.path().join("src/leak.txt"),
        )
        .unwrap();
        for escape in [
            "out",
            "out/secret.txt",
            "out/new-file.txt",
            "out/a/b/c.txt",
            "src/leak.txt",
        ] {
            let error = workspace.resolve(escape).unwrap_err();
            assert!(error.contains("outside the workspace"), "{escape}: {error}");
        }

        // A link that stays inside is followed.
        symlink(dir.path().join("src"), dir.path().join("alias")).unwrap();
        let through = workspace.resolve("alias/main.rs").unwrap();
        assert_eq!(through.relative, "src/main.rs");

        // A link to nowhere cannot be written through.
        symlink(
            dir.path().join("missing-target"),
            dir.path().join("dangling"),
        )
        .unwrap();
        assert!(
            workspace
                .resolve("dangling")
                .unwrap_err()
                .contains("broken symbolic link")
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_workspace_reached_through_a_link_works() {
        use std::os::unix::fs::symlink;
        let real = tempfile::tempdir().unwrap();
        fs::write(real.path().join("a.txt"), "a").unwrap();
        let links = tempfile::tempdir().unwrap();
        let linked_root = links.path().join("project");
        symlink(real.path(), &linked_root).unwrap();

        let workspace = Workspace::open(Some(linked_root.clone())).unwrap();
        let file = workspace.resolve("a.txt").unwrap();
        assert_eq!(
            file.ide,
            linked_root.join("a.txt"),
            "the IDE's spelling of the root is kept"
        );
        assert_eq!(file.real, real.path().canonicalize().unwrap().join("a.txt"));
        assert_eq!(
            workspace
                .resolve(&linked_root.join("a.txt").to_string_lossy())
                .unwrap(),
            file
        );
        assert_eq!(workspace.display(&file.real), "a.txt");
        assert_eq!(workspace.display(&file.ide), "a.txt");
    }

    #[test]
    fn lexical_normalisation_handles_dots() {
        assert_eq!(normalize(Path::new("/a/./b/../c")), Path::new("/a/c"));
        assert_eq!(normalize(Path::new("/a/../..")), Path::new("/"));
        assert_eq!(normalize(Path::new("/../x")), Path::new("/x"));
    }

    #[test]
    fn summaries_show_paths_relative_to_the_root() {
        let root = Path::new("/work/project");
        assert_eq!(
            summary_path(Some(root), "/work/project/src/main.rs"),
            "src/main.rs"
        );
        assert_eq!(summary_path(Some(root), "./src/lib.rs"), "src/lib.rs");
        assert_eq!(summary_path(Some(root), "/work/project"), ".");
        assert_eq!(summary_path(Some(root), ""), ".");
        assert_eq!(summary_path(None, "a\\b.rs"), "a/b.rs");
        assert_eq!(summary_path(Some(root), "/etc/passwd"), "/etc/passwd");
    }
}
