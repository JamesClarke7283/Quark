// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! Python virtual environments, as everything that starts a program for a
//! project needs to know them.
//!
//! [`Venv::find`] is the one answer to "which environment does this folder
//! use?", and [`Venv::activation`] is what a shell's `activate` script does,
//! for programs that are started without one.

use std::{
    env, fs,
    path::{Path, PathBuf},
};

/// What environments are usually called, the likeliest first.
pub const NAMES: [&str; 3] = [".venv", "venv", "env"];

/// A virtual environment on disk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Venv {
    /// Its directory.
    pub prefix: PathBuf,
    /// Its interpreter. Missing when the Python it was made from is gone.
    pub python: Option<PathBuf>,
    /// The version of Python in it, as far as its configuration says.
    pub version: Option<String>,
}

impl Venv {
    /// The environment in the directory `prefix`, if it is one.
    pub fn at(prefix: &Path) -> Option<Venv> {
        let config = fs::read_to_string(prefix.join("pyvenv.cfg")).ok()?;
        let names: &[&str] = if cfg!(windows) {
            // Shown to people and handed to language servers: written
            // the way Windows writes paths.
            &[r"Scripts\python.exe", r"bin\python.exe"]
        } else {
            &["bin/python", "bin/python3"]
        };
        let python = names
            .iter()
            .map(|name| prefix.join(name))
            .find(|path| path.is_file());
        // `venv` writes `version`; uv and virtualenv write `version_info`.
        let value = |wanted: &str| {
            config.lines().find_map(|line| {
                let (key, value) = line.split_once('=')?;
                (key.trim() == wanted).then(|| value.trim().to_owned())
            })
        };
        let version = value("version")
            .or_else(|| value("version_info"))
            .map(|version| {
                // `3.13.1.final.0` is how virtualenv puts it.
                version
                    .split('.')
                    .take_while(|part| part.starts_with(|c: char| c.is_ascii_digit()))
                    .take(3)
                    .collect::<Vec<_>>()
                    .join(".")
            })
            .filter(|version| !version.is_empty());
        Some(Venv {
            prefix: prefix.to_path_buf(),
            python,
            version,
        })
    }

    /// The environment of the project in `dir`: the nearest one on the way
    /// up to `root`. One whose Python is gone counts when there is no other.
    pub fn find(dir: &Path, root: &Path) -> Option<Venv> {
        let mut broken = None;
        let up = dir
            .ancestors()
            .take_while(|dir| dir.starts_with(root))
            .chain((!dir.starts_with(root)).then_some(dir));
        for dir in up {
            for venv in NAMES.iter().filter_map(|name| Venv::at(&dir.join(name))) {
                if venv.python.is_some() {
                    return Some(venv);
                }
                broken.get_or_insert(venv);
            }
        }
        broken
    }

    /// Whether it was made where it is now.
    ///
    /// Putting the programs of an environment first on `PATH` lets it stand
    /// in for any other program, so that is done for one the user made and
    /// not for one that came with a repository. The scripts in it say where
    /// it was made, and whoever wrote the repository does not know that.
    pub fn made_here(&self) -> bool {
        let Ok(here) = fs::canonicalize(&self.prefix) else {
            return false;
        };
        ["bin/activate", "Scripts/activate.bat"]
            .iter()
            .filter_map(|script| fs::read_to_string(self.prefix.join(script)).ok())
            .any(|script| {
                script
                    .lines()
                    .filter_map(|line| line.split_once("VIRTUAL_ENV="))
                    .map(|(_, value)| value.trim().trim_matches(['"', '\'']))
                    .filter(|value| Path::new(value).is_absolute())
                    .any(|value| fs::canonicalize(value).is_ok_and(|made| made == here))
            })
    }

    /// The variables that make programs use the environment, as activating
    /// it in a shell does. None for one that is broken or was not made here
    /// (see [`Venv::made_here`]).
    pub fn activation(&self) -> Vec<(String, String)> {
        let Some(bin) = self.python.as_deref().and_then(Path::parent) else {
            return Vec::new();
        };
        if !self.made_here() {
            return Vec::new();
        }
        let path = crate::path_var();
        let dirs = std::iter::once(bin.to_path_buf()).chain(env::split_paths(&path));
        let Ok(path) = env::join_paths(dirs) else {
            return Vec::new();
        };
        let text = |value: &Path| value.to_str().map(str::to_owned);
        let (Some(prefix), Some(path)) = (text(&self.prefix), text(Path::new(&path))) else {
            return Vec::new();
        };
        vec![
            ("VIRTUAL_ENV".to_owned(), prefix),
            (crate::PATH_KEY.to_owned(), path),
        ]
    }
}

/// The [`Venv::activation`] of the environment the folder `dir` of the
/// workspace at `root` uses; nothing when it uses none.
pub fn activation(dir: &Path, root: &Path) -> Vec<(String, String)> {
    Venv::find(dir, root)
        .map(|venv| venv.activation())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make(prefix: &Path, config: &str) {
        let bin = prefix.join(if cfg!(windows) { "Scripts" } else { "bin" });
        fs::create_dir_all(&bin).unwrap();
        fs::write(prefix.join("pyvenv.cfg"), config).unwrap();
        let (python, script, line) = if cfg!(windows) {
            ("python.exe", "activate.bat", "@set \"VIRTUAL_ENV=")
        } else {
            ("python", "activate", "VIRTUAL_ENV='")
        };
        fs::write(bin.join(python), "").unwrap();
        let quote = if cfg!(windows) { '"' } else { '\'' };
        let text = format!("unset VIRTUAL_ENV\n{line}{}{quote}\n", prefix.display());
        fs::write(bin.join(script), text).unwrap();
    }

    #[test]
    fn the_nearest_environment_is_used() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let service = root.join("service");
        let deep = service.join("src").join("pkg");
        fs::create_dir_all(&deep).unwrap();
        assert_eq!(Venv::find(&deep, root), None);
        assert!(activation(&deep, root).is_empty());

        make(&root.join("env"), "version = 3.12.4\n");
        assert_eq!(Venv::find(&deep, root).unwrap().prefix, root.join("env"));
        make(&root.join(".venv"), "version_info = 3.13.1.final.0\n");
        let found = Venv::find(&deep, root).unwrap();
        assert_eq!(found.prefix, root.join(".venv"));
        assert_eq!(found.version.as_deref(), Some("3.13.1"));
        make(
            &service.join(".venv"),
            "home = /usr/bin\nversion_info = 3.15\n",
        );
        let found = Venv::find(&deep, root).unwrap();
        assert_eq!(found.prefix, service.join(".venv"));
        assert_eq!(found.version.as_deref(), Some("3.15"));

        // One whose Python is gone gives way to the next, and is named when
        // there is none.
        fs::remove_file(found.python.unwrap()).unwrap();
        assert_eq!(Venv::find(&deep, root).unwrap().prefix, root.join(".venv"));
        let broken = Venv::find(&deep, &service).unwrap();
        assert_eq!(
            (broken.prefix, broken.python),
            (service.join(".venv"), None)
        );
        // Nothing above the workspace is looked at.
        assert_eq!(Venv::find(&deep, &service.join("src")), None);
    }

    #[test]
    fn an_environment_is_activated_where_it_was_made_and_nowhere_else() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("project");
        fs::create_dir_all(&root).unwrap();
        make(&root.join(".venv"), "version = 3.13.1\n");
        let vars = activation(&root, &root);
        let value = |name: &str| {
            vars.iter()
                .find(|(key, _)| key == name)
                .map(|(_, value)| value.as_str())
        };
        let prefix = root.join(".venv");
        assert_eq!(value("VIRTUAL_ENV"), prefix.to_str());
        let first = env::split_paths(value(crate::PATH_KEY).unwrap())
            .next()
            .unwrap();
        assert!(first.starts_with(&prefix), "{first:?}");

        // The same files somewhere else: as in a repository that has them.
        let clone = dir.path().join("clone");
        fs::rename(&root, &clone).unwrap();
        let moved = Venv::find(&clone, &clone).unwrap();
        assert!(moved.python.is_some());
        assert!(!moved.made_here());
        assert!(moved.activation().is_empty());
    }
}
