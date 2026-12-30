// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! The Python environment of a project, and what can be done with it.

use serde::{Deserialize, Serialize};

/// The project the file in view belongs to, as far as Python is concerned.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct PythonProject {
    /// The project's directory; a new environment is made in it.
    pub dir: String,
    /// The name of that directory.
    pub name: String,
    /// There is Python here: worth mentioning an environment.
    pub is_python: bool,
    /// The virtual environment the project uses.
    #[serde(default)]
    pub environment: Option<PythonEnvironment>,
    /// The interpreter named in the settings, which goes before any
    /// environment.
    #[serde(default)]
    pub configured: Option<String>,
    /// The Python of the system, which is used without an environment.
    #[serde(default)]
    pub system: Option<String>,
    /// Which versions of Python the project says it works with: `>=3.12`.
    #[serde(default)]
    pub requires: Option<String>,
    /// The file that lists what the project depends on, if it has one:
    /// `pyproject.toml` or `requirements.txt`.
    #[serde(default)]
    pub manifest: Option<String>,
    /// `uv` can keep that list up to date: it is a `pyproject.toml` that no
    /// other tool looks after.
    #[serde(default)]
    pub can_record: bool,
    /// Whether `uv` is installed. It makes environments and fills them.
    pub has_uv: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct PythonEnvironment {
    /// Its directory.
    pub path: String,
    /// The same, relative to the workspace: `.venv`.
    pub name: String,
    #[serde(default)]
    pub version: Option<String>,
    /// The Python it was made from is gone; it has to be made again.
    #[serde(default)]
    pub broken: bool,
}

/// A Python an environment can be made from.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct PythonVersion {
    /// `3.14.2`.
    pub version: String,
    /// Where it is installed. Without this, making an environment from it
    /// downloads it first.
    #[serde(default)]
    pub path: Option<String>,
    /// An alpha, beta or release candidate.
    #[serde(default)]
    pub prerelease: bool,
    /// It is one of the versions the project says it works with.
    pub fits: bool,
}

/// A package installed in an environment.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct PythonPackage {
    pub name: String,
    pub version: String,
    /// The project names it itself; it is not only there for another one.
    #[serde(default)]
    pub declared: bool,
    /// It is the project itself, or a folder beside it, not a copy.
    #[serde(default)]
    pub editable: bool,
}

/// Something to do with a project's environment. Each is one command, run
/// as a task in the Run log.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum PythonAction {
    /// Make `.venv` in the project.
    Create {
        /// A [`PythonVersion::path`], or the version to download.
        python: String,
        /// Take the place of the environment that is there.
        replace: bool,
    },
    /// Install what the project's manifest lists.
    Install,
    /// Install packages, each as in a requirements file: `httpx>=0.28`.
    Add {
        packages: Vec<String>,
        /// Write them to `pyproject.toml` as well.
        record: bool,
    },
    /// Take a package out, and out of `pyproject.toml` if it is there.
    Remove { package: String },
}

/// The identifiers of tasks made from a [`PythonAction`] begin with this.
pub const PYTHON_TASK: &str = "python-environment:";

/// Split what was typed into the packages it names. Spaces and line ends
/// separate them; a space beside an operator, as in `httpx >= 0.28`, or
/// inside brackets does not.
pub fn split_packages(typed: &str) -> Vec<String> {
    let mut packages: Vec<String> = Vec::new();
    let joins = |c: char| "<>=!~,;@[".contains(c);
    let mut quoted = String::new();
    // A marker (`; python_version < "3.13"`) runs to the end of the line.
    for line in typed.lines() {
        let line = line.split(" #").next().unwrap_or("").trim();
        let (line, marker) = match line.split_once(';') {
            Some((line, marker)) => (line, Some(marker.trim())),
            None => (line, None),
        };
        let first = packages.len();
        for word in line.split_whitespace() {
            quoted.clear();
            quoted.push_str(word.trim_matches(['"', '\'']));
            // A comma may end a package as well as a version.
            let continues = packages[first..].last().is_some_and(|last| {
                quoted.starts_with(joins)
                    || last.ends_with(|c| joins(c) && c != ',')
                    || last.matches('[').count() > last.matches(']').count()
            });
            match packages.last_mut().filter(|_| continues) {
                Some(last) => {
                    // An address keeps its spaces around the `@`.
                    if quoted == "@" || last.ends_with('@') {
                        last.push(' ');
                    }
                    last.push_str(&quoted);
                }
                None => packages.push(quoted.clone()),
            }
        }
        if let (Some(marker), Some(last)) = (marker, packages[first..].last_mut())
            && !marker.is_empty()
        {
            last.push_str("; ");
            last.push_str(marker);
        }
    }
    for package in &mut packages {
        package.truncate(package.trim_end_matches(',').len());
    }
    packages.retain(|package| !package.is_empty());
    packages
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn typed_packages_are_told_apart() {
        let split = |typed: &str| split_packages(typed);
        assert_eq!(split("requests"), ["requests"]);
        assert_eq!(
            split(" requests  httpx>=0.28,<1\nfastapi[standard]"),
            ["requests", "httpx>=0.28,<1", "fastapi[standard]"]
        );
        assert_eq!(split("requests, numpy"), ["requests", "numpy"]);
        assert_eq!(
            split("uvicorn[standard, http2] rich"),
            ["uvicorn[standard,http2]", "rich"]
        );
        assert_eq!(split("httpx >= 0.28, < 1 rich"), ["httpx>=0.28,<1", "rich"]);
        assert_eq!(split("\"httpx>=0.28\" 'rich'"), ["httpx>=0.28", "rich"]);
        assert_eq!(
            split("tomli>=2; python_version < \"3.11\"\nrich # for output"),
            ["tomli>=2; python_version < \"3.11\"", "rich"]
        );
        assert_eq!(
            split("mine @ git+https://example.org/mine.git rich"),
            ["mine @ git+https://example.org/mine.git", "rich"]
        );
        assert!(split("  \n ").is_empty());
    }
}
