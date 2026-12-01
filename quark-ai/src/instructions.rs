// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! What a project tells the agents that work on it: `AGENTS.md`.
//!
//! The convention (<https://agents.md>) is a Markdown file at the root of a
//! project, read by a coding agent before it does anything, and further
//! files of the same name in subdirectories, of which the one closest to a
//! file counts for that file. What the user says in the conversation
//! outranks all of them.
//!
//! Quark's own assistant is told the root file with every request
//! ([`Instructions::section`]), where to find the others, and is handed the
//! one that counts the moment it touches a file below it ([`nearest`]). An
//! agent with a harness of its own reads the files itself where its harness
//! does; where it does not, Quark hands them over when the session opens
//! (`crate::acp`).

use std::{
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use parking_lot::Mutex;

/// The file the convention names.
pub(crate) const AGENTS_FILE: &str = "AGENTS.md";
/// What Claude Code calls the same thing: read at the root of a project
/// that has no `AGENTS.md`.
const CLAUDE_FILE: &str = "CLAUDE.md";
/// The most of one instruction file that is passed on: what Codex reads of
/// one, too.
const MAX_INSTRUCTIONS: usize = 32 * 1024;
/// The most files further down that are named.
const MAX_NESTED: usize = 40;
/// How deep below the root files are looked for, and how many entries are
/// looked at: a project is not searched to its last corner for this.
const MAX_DEPTH: usize = 8;
const MAX_VISITED: usize = 40_000;
/// How long the list of files further down is taken to stand.
const NESTED_STANDS: Duration = Duration::from_secs(60);

/// A project's instructions for agents.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Instructions {
    /// The file at the root of the project: its name and what it says.
    pub root: Option<(String, String)>,
    /// The `AGENTS.md` files further down, as paths from the root.
    pub nested: Vec<String>,
}

/// The text of an instruction file, kept to what is passed on.
fn read(path: &Path) -> Option<String> {
    let text = std::fs::read_to_string(path).ok()?;
    let text = text.trim();
    if text.is_empty() {
        return None;
    }
    if text.len() <= MAX_INSTRUCTIONS {
        return Some(text.to_owned());
    }
    let mut cut = MAX_INSTRUCTIONS;
    while !text.is_char_boundary(cut) {
        cut -= 1;
    }
    Some(format!(
        "{}\n… (the rest of the file was left out)",
        &text[..cut]
    ))
}

/// The `AGENTS.md` files below `root`, without the one at the root itself.
/// What Git ignores is not looked at.
fn nested(root: &Path) -> Vec<String> {
    let mut found = Vec::new();
    let walk = ignore::WalkBuilder::new(root)
        .max_depth(Some(MAX_DEPTH))
        .hidden(true)
        // A folder that is not a repository keeps its `.gitignore` all the
        // same, and other people's code is other people's instructions.
        .require_git(false)
        .filter_entry(|entry| {
            !matches!(
                entry.file_name().to_str(),
                Some("node_modules" | "target" | "vendor" | ".venv" | "venv" | "__pycache__")
            )
        })
        .build();
    for entry in walk.take(MAX_VISITED).flatten() {
        if entry.depth() < 2 || entry.file_name() != AGENTS_FILE {
            continue;
        }
        if !entry.file_type().is_some_and(|kind| kind.is_file()) {
            continue;
        }
        if let Ok(inside) = entry.path().strip_prefix(root) {
            found.push(inside.to_string_lossy().replace('\\', "/"));
        }
        if found.len() >= MAX_NESTED {
            break;
        }
    }
    found.sort();
    found
}

/// The files further down, remembered for a while: looking for them walks
/// the project, and the system prompt is written for every request.
#[derive(Default)]
pub(crate) struct Known {
    nested: Mutex<Option<(PathBuf, Instant, Vec<String>)>>,
}

impl Known {
    /// The instructions of the project at `root`, as they stand now. The
    /// root file is read afresh every time; the files further down are
    /// looked for again after a while, or when [`Known::forget`] says so.
    pub(crate) fn of(&self, root: &Path) -> Instructions {
        let root_file = [AGENTS_FILE, CLAUDE_FILE]
            .iter()
            .find_map(|name| Some(((*name).to_owned(), read(&root.join(name))?)));
        let remembered = self.nested.lock().as_ref().and_then(|(known, when, list)| {
            (known == root && when.elapsed() < NESTED_STANDS).then(|| list.clone())
        });
        let nested = remembered.unwrap_or_else(|| {
            let list = nested(root);
            *self.nested.lock() = Some((root.to_owned(), Instant::now(), list.clone()));
            list
        });
        Instructions {
            root: root_file,
            nested,
        }
    }

    /// Files changed: when one of them is an instruction file, the list of
    /// them is looked for anew.
    pub(crate) fn forget(&self, paths: &[String]) {
        let about_instructions = paths.iter().any(|path| {
            Path::new(path)
                .file_name()
                .is_some_and(|name| name == AGENTS_FILE)
        });
        if about_instructions {
            *self.nested.lock() = None;
        }
    }
}

impl Instructions {
    pub(crate) fn is_empty(&self) -> bool {
        self.root.is_none() && self.nested.is_empty()
    }

    /// What the model is told about them, as a section of a prompt.
    pub(crate) fn section(&self) -> String {
        let mut section = String::new();
        if let Some((name, text)) = &self.root {
            section.push_str(&format!("\n# Project instructions ({name})\n\n{text}\n"));
        }
        if !self.nested.is_empty() {
            section.push_str(if self.root.is_some() {
                "\nSome directories have instructions of their own, which there take precedence \
                 over the ones above:\n"
            } else {
                "\n# Project instructions\n\nSome directories of this project have instructions \
                 for you in a file of their own:\n"
            });
            for path in &self.nested {
                section.push_str(&format!("- {path}\n"));
            }
            section.push_str(
                "Before you change a file below one of these, read that file: for any file, the \
                 closest AGENTS.md above it counts.\n",
            );
        }
        if !section.is_empty() {
            section.push_str(
                "These are standing instructions of the project: follow them. What the user \
                 says in this conversation outranks them.\n",
            );
        }
        section
    }
}

/// The `AGENTS.md` that counts for `file` beyond the one at the root: the
/// closest one in a directory between the root and the file. Returns the
/// directory it is in, as a path from the root, and what it says.
pub(crate) fn nearest(root: &Path, file: &Path) -> Option<(String, String)> {
    let mut dir = file.parent()?;
    while dir != root && dir.starts_with(root) {
        if let Some(text) = read(&dir.join(AGENTS_FILE)) {
            let inside = dir.strip_prefix(root).ok()?;
            return Some((inside.to_string_lossy().replace('\\', "/"), text));
        }
        dir = dir.parent()?;
    }
    None
}

/// Whether the project's `CLAUDE.md` already brings its `AGENTS.md` along:
/// by naming it, as an import (`@AGENTS.md`) or in words. Then Claude Code
/// has it, and handing it over as well would say everything twice.
pub(crate) fn claude_file_covers_agents(root: &Path) -> bool {
    [
        root.join(CLAUDE_FILE),
        root.join(".claude").join(CLAUDE_FILE),
    ]
    .iter()
    .filter_map(|path| std::fs::read_to_string(path).ok())
    .any(|text| text.contains(AGENTS_FILE))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(root: &Path, path: &str, text: &str) {
        let path = root.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    #[test]
    fn the_root_file_and_the_ones_further_down_are_found() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let known = Known::default();
        assert!(known.of(root).is_empty());
        assert_eq!(known.of(root).section(), "");

        write(root, "AGENTS.md", "\nRun `cargo fmt`.\n\n");
        write(root, "CLAUDE.md", "For Claude only.");
        write(root, "web/AGENTS.md", "Use tabs here.");
        write(root, "crates/core/AGENTS.md", "No unsafe.");
        write(root, "docs/empty/AGENTS.md", "   ");
        write(root, "web/src/main.ts", "");
        // What Git ignores is nobody's instruction.
        std::fs::create_dir_all(root.join(".git")).unwrap();
        write(root, ".gitignore", "node_modules/\n");
        write(root, "node_modules/dep/AGENTS.md", "From a dependency.");
        known.forget(&[root.join("web/AGENTS.md").to_string_lossy().into_owned()]);
        let found = known.of(root);
        assert_eq!(
            found.root,
            Some(("AGENTS.md".to_owned(), "Run `cargo fmt`.".to_owned())),
            "AGENTS.md goes before CLAUDE.md"
        );
        assert_eq!(
            found.nested,
            [
                "crates/core/AGENTS.md",
                "docs/empty/AGENTS.md",
                "web/AGENTS.md"
            ]
        );
        let section = found.section();
        assert!(section.starts_with("\n# Project instructions (AGENTS.md)\n\nRun `cargo fmt`.\n"));
        assert!(
            section.contains("- crates/core/AGENTS.md\n- docs/empty/AGENTS.md\n- web/AGENTS.md\n")
        );
        assert!(section.contains("the closest AGENTS.md above it counts"));
        assert!(section.ends_with("What the user says in this conversation outranks them.\n"));
    }

    #[test]
    fn the_list_stands_until_an_instruction_file_changes() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write(root, "AGENTS.md", "One.");
        let known = Known::default();
        assert!(known.of(root).nested.is_empty());
        write(root, "a/AGENTS.md", "Two.");
        // The root file is read every time, the walk is not made again…
        write(root, "AGENTS.md", "One, changed.");
        let again = known.of(root);
        assert_eq!(again.root.unwrap().1, "One, changed.");
        assert!(again.nested.is_empty());
        // …until the IDE says an instruction file changed.
        known.forget(&["/elsewhere/README.md".to_owned()]);
        assert!(known.of(root).nested.is_empty());
        known.forget(&[root.join("a/AGENTS.md").to_string_lossy().into_owned()]);
        assert_eq!(known.of(root).nested, ["a/AGENTS.md"]);
        // Another folder is another list.
        let other = tempfile::tempdir().unwrap();
        assert!(known.of(other.path()).is_empty());
    }

    #[test]
    fn a_project_without_agents_md_is_read_by_its_claude_md() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "CLAUDE.md", "Be brief.");
        let found = Known::default().of(dir.path());
        assert_eq!(
            found.root,
            Some(("CLAUDE.md".to_owned(), "Be brief.".to_owned()))
        );
        assert!(
            found
                .section()
                .contains("# Project instructions (CLAUDE.md)")
        );
        // Only files further down, no root file: they are still pointed out.
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "api/AGENTS.md", "Version every route.");
        let section = Known::default().of(dir.path()).section();
        assert!(
            section.starts_with("\n# Project instructions\n\nSome directories"),
            "{section}"
        );
        assert!(section.contains("- api/AGENTS.md\n"));
    }

    #[test]
    fn the_closest_file_above_a_file_counts() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write(root, "AGENTS.md", "Root.");
        write(root, "web/AGENTS.md", "Web.");
        write(root, "web/app/AGENTS.md", "App.");
        let at = |path: &str| nearest(root, &root.join(path));
        assert_eq!(
            at("web/app/src/main.ts"),
            Some(("web/app".to_owned(), "App.".to_owned()))
        );
        assert_eq!(
            at("web/index.html"),
            Some(("web".to_owned(), "Web.".to_owned()))
        );
        // The root's own file is told with every request already.
        assert_eq!(at("src/main.rs"), None);
        assert_eq!(at("README.md"), None);
        // Nothing outside the project is anybody's business here.
        assert_eq!(nearest(root, Path::new("/somewhere/else/file.txt")), None);
    }

    #[test]
    fn long_files_are_cut_and_say_so() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "AGENTS.md", &"é".repeat(MAX_INSTRUCTIONS));
        let (_, text) = Known::default().of(dir.path()).root.unwrap();
        assert!(text.len() < MAX_INSTRUCTIONS + 80);
        assert!(text.ends_with("(the rest of the file was left out)"));
    }

    #[test]
    fn a_claude_file_that_names_agents_md_brings_it_along() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        assert!(!claude_file_covers_agents(root));
        write(root, "CLAUDE.md", "Use British spelling.");
        assert!(!claude_file_covers_agents(root));
        write(root, "CLAUDE.md", "@AGENTS.md\n\nAnd use British spelling.");
        assert!(claude_file_covers_agents(root));
        let dir = tempfile::tempdir().unwrap();
        write(
            dir.path(),
            ".claude/CLAUDE.md",
            "See AGENTS.md for the rules.",
        );
        assert!(claude_file_covers_agents(dir.path()));
    }
}
