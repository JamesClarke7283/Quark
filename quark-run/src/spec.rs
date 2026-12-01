// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! Building [`TaskSpec`]s: stable identifiers and readable command lines.

use std::{collections::HashSet, path::Path};

use quark_protocol::task::{TaskKind, TaskSpec};

use crate::util;

/// The name of a task kind inside identifiers.
pub(crate) fn kind_str(kind: TaskKind) -> &'static str {
    match kind {
        TaskKind::Build => "build",
        TaskKind::Run => "run",
        TaskKind::Test => "test",
        TaskKind::Custom => "custom",
    }
}

/// A command line the way the user would type it.
pub(crate) fn command_line(program: &str, args: &[String]) -> String {
    TaskSpec {
        program: program.to_owned(),
        args: args.to_vec(),
        ..TaskSpec::default()
    }
    .command_line()
}

/// A detected task.
///
/// The identifier is derived from the kind, the command and the working
/// directory, so it is the same on every detection and two tasks that would
/// run the same thing share it (which is how duplicates are recognised).
/// `detail` is the command line, with a program inside the working directory
/// shown relative to it.
pub(crate) fn task(
    root: &Path,
    kind: TaskKind,
    label: impl Into<String>,
    source: &str,
    program: impl Into<String>,
    args: Vec<String>,
    cwd: &Path,
) -> TaskSpec {
    let program = program.into();
    let line = command_line(&program, &args);
    let mut id = format!("{}:{line}", kind_str(kind));
    if !util::same_path(cwd, root) {
        id.push_str(" @ ");
        id.push_str(&util::display_path(cwd, root));
    }
    let program_path = Path::new(&program);
    let shown_program = if program_path.is_absolute() {
        match util::rel_to(program_path, cwd) {
            Some(rel) if !rel.as_os_str().is_empty() => util::path_str(&rel),
            _ => program.clone(),
        }
    } else {
        program.clone()
    };
    TaskSpec {
        id,
        label: label.into(),
        detail: command_line(&shown_program, &args),
        kind,
        program,
        args,
        cwd: Some(util::path_str(cwd)),
        env: Default::default(),
        source: source.to_owned(),
        debug: None,
    }
}

/// Remove tasks whose identifier already occurred earlier in the list.
pub(crate) fn dedupe(tasks: &mut Vec<TaskSpec>) {
    let mut seen: HashSet<String> = HashSet::new();
    tasks.retain(|task| seen.insert(task.id.clone()));
}

/// ` (dir)` for a project that is not at the workspace root, to tell the
/// tasks of several projects apart; empty otherwise.
pub(crate) fn scope_suffix(dir: &Path, root: &Path) -> String {
    if util::same_path(dir, root) {
        String::new()
    } else {
        format!(" ({})", util::display_path(dir, root))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::util::strs;

    /// The folder these tests pretend is open. It has to be absolute on
    /// every platform, and on Windows a path without a drive is not.
    fn work() -> &'static Path {
        Path::new(if cfg!(windows) { r"C:\work" } else { "/work" })
    }

    #[test]
    fn identifiers_come_from_kind_command_and_directory() {
        let root = work();
        let run = task(
            root,
            TaskKind::Run,
            "Run app",
            "cargo",
            "cargo",
            strs(&["run", "--bin", "my app"]),
            root,
        );
        assert_eq!(run.id, "run:cargo run --bin 'my app'");
        assert_eq!(run.detail, "cargo run --bin 'my app'");
        assert_eq!(run.cwd, Some(util::path_str(root)));
        assert_eq!(run.label, "Run app");
        assert_eq!(run.source, "cargo");
        assert_eq!(run.kind, TaskKind::Run);

        // The same command as another kind, or elsewhere, is another task.
        let build = task(
            root,
            TaskKind::Build,
            "x",
            "cargo",
            "cargo",
            strs(&["run"]),
            root,
        );
        let nested = task(
            root,
            TaskKind::Run,
            "x",
            "npm",
            "npm",
            strs(&["run", "dev"]),
            &root.join("web"),
        );
        assert_eq!(build.id, "build:cargo run");
        assert_eq!(nested.id, "run:npm run dev @ web");
        assert_eq!(nested.cwd, Some(util::path_str(&root.join("web"))));
    }

    #[test]
    fn programs_inside_the_working_directory_are_shown_relative() {
        let root = work();
        let venv = root.join(".venv").join("bin").join("python");
        let spec = task(
            root,
            TaskKind::Run,
            "Run main.py",
            "python",
            util::path_str(&venv),
            strs(&["main.py"]),
            root,
        );
        assert_eq!(spec.program, util::path_str(&venv));
        // In quotes on Windows: a backslash is only taken literally there
        // by whatever reads the line back.
        let shown = if cfg!(windows) {
            r"'.venv\bin\python' main.py"
        } else {
            ".venv/bin/python main.py"
        };
        assert_eq!(spec.detail, shown);
        let system = task(
            root,
            TaskKind::Run,
            "x",
            "python",
            "/usr/bin/python3",
            vec![],
            root,
        );
        assert_eq!(system.detail, "/usr/bin/python3");
    }

    #[test]
    fn duplicates_keep_their_first_occurrence() {
        let root = Path::new("/work");
        let make = |label: &str, arg: &str| {
            task(
                root,
                TaskKind::Run,
                label,
                "node",
                "node",
                strs(&[arg]),
                root,
            )
        };
        let mut tasks = vec![
            make("first", "a.js"),
            make("other", "b.js"),
            make("second", "a.js"),
        ];
        dedupe(&mut tasks);
        let labels: Vec<&str> = tasks.iter().map(|t| t.label.as_str()).collect();
        assert_eq!(labels, ["first", "other"]);
    }

    #[test]
    fn projects_below_the_root_are_named_in_labels() {
        let root = Path::new("/work");
        assert_eq!(scope_suffix(root, root), "");
        assert_eq!(
            scope_suffix(&root.join("apps").join("web"), root),
            " (apps/web)"
        );
    }
}
