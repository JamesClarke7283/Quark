// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! Which Python files belong to a project.

use std::path::{Path, PathBuf};

/// Files listed at most, and directory entries looked at to find them: the
/// open folder can be anything, a home directory included.
const MAX_FILES: usize = 5_000;
const MAX_ENTRIES: usize = 200_000;

/// Directories that hold what was installed or generated, by name. (Hidden
/// ones, such as `.venv` and `.tox`, are passed over anyway.)
const NOT_SOURCE: &[&str] = &[
    "__pycache__",
    "__pypackages__",
    "_build",
    "buck-out",
    "build",
    "dist",
    "node_modules",
    "site-packages",
    "venv",
];

/// The Python files below `root`, sorted. What `.gitignore` names is left
/// out, and so are virtual environments whatever they are called.
pub fn python_files(root: &Path) -> Vec<PathBuf> {
    let walk = ignore::WalkBuilder::new(root)
        .require_git(false)
        .sort_by_file_name(|a, b| a.cmp(b))
        .filter_entry(|entry| {
            if entry.depth() == 0 || !entry.file_type().is_some_and(|kind| kind.is_dir()) {
                return true;
            }
            !entry
                .file_name()
                .to_str()
                .is_some_and(|name| NOT_SOURCE.contains(&name))
                && !entry.path().join("pyvenv.cfg").is_file()
        })
        .build();
    walk.take(MAX_ENTRIES)
        .flatten()
        .filter(|entry| entry.file_type().is_some_and(|kind| kind.is_file()))
        .filter(|entry| {
            entry
                .path()
                .extension()
                .is_some_and(|extension| extension == "py" || extension == "pyi")
        })
        .take(MAX_FILES)
        .map(ignore::DirEntry::into_path)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_projects_own_files_are_listed() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        for path in [
            "app/__init__.py",
            "app/core.py",
            "app/core.pyi",
            "app/data.json",
            "generated/out.py",
            "myenv/lib/six.py",
            "myenv/pyvenv.cfg",
            ".venv/lib/seven.py",
            "node_modules/x/gyp.py",
            "main.py",
        ] {
            let path = root.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, "").unwrap();
        }
        std::fs::write(root.join(".gitignore"), "generated/\n").unwrap();
        let found: Vec<_> = python_files(root)
            .iter()
            .map(|path| {
                path.strip_prefix(root)
                    .unwrap()
                    .to_string_lossy()
                    .replace('\\', "/")
            })
            .collect();
        assert_eq!(
            found,
            ["app/__init__.py", "app/core.py", "app/core.pyi", "main.py"]
        );
    }
}
