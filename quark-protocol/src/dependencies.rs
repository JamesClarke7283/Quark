// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! What a Rust, Go or JavaScript project depends on, and what can be done
//! about it. Python has an environment besides; see [`crate::python`].

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Ecosystem {
    #[default]
    Rust,
    Go,
    /// JavaScript and TypeScript, whichever tool looks after the packages.
    JavaScript,
}

impl Ecosystem {
    /// The kind of project a file called `name` describes.
    pub fn of_manifest(name: &str) -> Option<Ecosystem> {
        match name {
            "Cargo.toml" => Some(Ecosystem::Rust),
            "go.mod" => Some(Ecosystem::Go),
            "package.json" => Some(Ecosystem::JavaScript),
            _ => None,
        }
    }

    pub fn manifest(self) -> &'static str {
        match self {
            Ecosystem::Rust => "Cargo.toml",
            Ecosystem::Go => "go.mod",
            Ecosystem::JavaScript => "package.json",
        }
    }
}

/// What a project needs a package for.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Default, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum DependencyGroup {
    #[default]
    Normal,
    /// Tests, examples and tools.
    Dev,
    /// Build scripts.
    Build,
    Optional,
    /// Expected of whoever uses the project.
    Peer,
}

/// A project of the open folder that lists what it depends on.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct DependencyProject {
    pub kind: Ecosystem,
    /// The path of the file with the list, which identifies the project.
    pub manifest: String,
    /// The same, relative to the open folder.
    pub place: String,
    pub name: String,
    /// The program that changes the list: `cargo`, `go`, `bun`, `npm` …
    pub tool: String,
    /// Why that program cannot be used, and how to get it.
    #[serde(default)]
    pub missing: Option<String>,
    /// The groups a package can be added to.
    pub groups: Vec<DependencyGroup>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Dependency {
    pub name: String,
    /// What the project asks for: `^19`, `>=1.2`, or where it comes from
    /// when that is not a registry.
    #[serde(default)]
    pub wanted: String,
    /// The version in use, if that is settled.
    #[serde(default)]
    pub version: Option<String>,
    #[serde(default)]
    pub group: DependencyGroup,
    /// Only for this platform: `cfg(windows)`.
    #[serde(default)]
    pub target: Option<String>,
    /// Another package needs it, not the project itself.
    #[serde(default)]
    pub indirect: bool,
}

/// Something to do with what a project depends on. Each is one command, run
/// as a task in the Run log.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum DependencyAction {
    /// Download what the project lists.
    Install,
    /// Take newer versions, where the project allows them.
    Update,
    /// List what the code imports and nothing else (Go).
    Tidy,
    Add {
        packages: Vec<String>,
        #[serde(default)]
        group: DependencyGroup,
        /// Features to switch on (Rust).
        #[serde(default)]
        features: Vec<String>,
    },
    Remove {
        package: String,
        #[serde(default)]
        group: DependencyGroup,
        #[serde(default)]
        target: Option<String>,
    },
}

/// The identifiers of tasks made from a [`DependencyAction`] begin with this.
pub const DEPENDENCY_TASK: &str = "dependencies:";

/// Split what was typed into the packages it names, separated by spaces or
/// commas. The command a package's page says to run may be pasted whole.
pub fn split_dependencies(typed: &str) -> Vec<String> {
    const COMMANDS: [&[&str]; 9] = [
        &["cargo", "add"],
        &["go", "get"],
        &["bun", "add"],
        &["npm", "install"],
        &["npm", "i"],
        &["pnpm", "add"],
        &["yarn", "add"],
        &["deno", "add"],
        &["bun", "install"],
    ];
    let mut words: Vec<&str> = typed.split_whitespace().collect();
    if let Some(command) = COMMANDS.iter().find(|command| words.starts_with(command)) {
        words.drain(..command.len());
    }
    let mut packages: Vec<String> = Vec::new();
    for word in words {
        let word = word.trim_matches(['"', '\'']);
        for (index, part) in word.split(',').enumerate() {
            match packages.last_mut() {
                // A comma also joins the halves of a range: `>=1,<2`.
                Some(last) if index > 0 && part.starts_with(['<', '>', '=', '~', '^']) => {
                    last.push(',');
                    last.push_str(part);
                }
                _ if part.is_empty() => {}
                _ => packages.push(part.to_owned()),
            }
        }
    }
    packages
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn typed_packages_are_told_apart() {
        assert_eq!(split_dependencies(" serde  tokio@1 "), ["serde", "tokio@1"]);
        assert_eq!(
            split_dependencies("serde, tokio,rand"),
            ["serde", "tokio", "rand"]
        );
        assert_eq!(
            split_dependencies("\"serde@>=1,<2\" rand"),
            ["serde@>=1,<2", "rand"]
        );
        assert_eq!(split_dependencies("cargo add serde"), ["serde"]);
        assert_eq!(
            split_dependencies("bun add react @types/react"),
            ["react", "@types/react"]
        );
        assert_eq!(split_dependencies("cargo"), ["cargo"]);
        assert!(split_dependencies(" , ").is_empty());
    }
}
