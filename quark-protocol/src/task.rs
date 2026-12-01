// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! Build and run tasks, including the user's `.quark/tasks.toml`.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::{debug::DebugSpec, term::TermId};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskKind {
    Build,
    #[default]
    Run,
    Test,
    /// Anything else the user defined (lint, docs, deploy …).
    Custom,
}

/// A command Quark can run in a terminal.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct TaskSpec {
    /// Stable identifier, unique within one detection result.
    pub id: String,
    /// What the user sees: `Run quark`, `Test parser::tests::roundtrip` …
    pub label: String,
    /// One line of extra context, usually the command line.
    #[serde(default)]
    pub detail: String,
    #[serde(default)]
    pub kind: TaskKind,
    pub program: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub cwd: Option<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    /// Where the task came from: `cargo`, `python`, `bun`, `node`, `.quark` …
    #[serde(default)]
    pub source: String,
    /// How to debug the same thing, when Quark knows how.
    #[serde(default)]
    pub debug: Option<Box<DebugSpec>>,
}

impl TaskSpec {
    /// The command line as the user would type it.
    pub fn command_line(&self) -> String {
        let mut out = quote_arg(&self.program);
        for arg in &self.args {
            out.push(' ');
            out.push_str(&quote_arg(arg));
        }
        out
    }
}

fn quote_arg(arg: &str) -> String {
    if !arg.is_empty()
        && arg
            .chars()
            .all(|c| c.is_alphanumeric() || "-_./:=@%+,".contains(c))
    {
        arg.to_owned()
    } else {
        format!("'{}'", arg.replace('\'', "'\\''"))
    }
}

/// Everything Quark found to build, run, test or debug in the workspace,
/// most relevant first within each list.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct RunTargets {
    #[serde(default)]
    pub build: Vec<TaskSpec>,
    #[serde(default)]
    pub run: Vec<TaskSpec>,
    #[serde(default)]
    pub test: Vec<TaskSpec>,
    /// Tasks from `.quark/tasks.toml` that are neither build nor run.
    #[serde(default)]
    pub custom: Vec<TaskSpec>,
    /// True when the workspace has a compile step worth a Build button.
    #[serde(default)]
    pub has_build_step: bool,
    /// Problems found while reading `.quark/tasks.toml`.
    #[serde(default)]
    pub config_errors: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskRun {
    pub run_id: u32,
    /// The terminal the task's output is written to.
    pub term_id: TermId,
    pub task: TaskSpec,
    pub started_ms: u64,
}

/// Payload of [`crate::events::TASK_FINISHED`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskFinished {
    pub run_id: u32,
    pub term_id: TermId,
    #[serde(default)]
    pub exit_code: Option<i32>,
    pub duration_ms: u64,
    /// True when the user stopped the task.
    #[serde(default)]
    pub cancelled: bool,
}

// ---------------------------------------------------------------------------
// `.quark/tasks.toml`
// ---------------------------------------------------------------------------

/// The schema of `.quark/tasks.toml`.
///
/// ```toml
/// [build]
/// command = "cargo build --release"
///
/// [run]
/// command = "cargo run --release -- --port 8080"
/// env = { RUST_LOG = "debug" }
///
/// [debug]
/// program = "target/debug/server"
/// args = ["--port", "8080"]
///
/// [[task]]
/// name = "Docs"
/// command = "cargo doc --open"
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TasksFile {
    #[serde(default)]
    pub build: Option<TaskDef>,
    #[serde(default)]
    pub run: Option<TaskDef>,
    #[serde(default)]
    pub test: Option<TaskDef>,
    #[serde(default)]
    pub debug: Option<DebugDef>,
    #[serde(default, rename = "task")]
    pub tasks: Vec<NamedTaskDef>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TaskDef {
    /// A shell-style command line, split into program and arguments by Quark
    /// (no shell is involved unless `shell = true`).
    pub command: String,
    #[serde(default)]
    pub cwd: Option<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    /// Run through the user's shell so that pipes, globs and `&&` work.
    #[serde(default)]
    pub shell: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NamedTaskDef {
    pub name: String,
    pub command: String,
    #[serde(default)]
    pub cwd: Option<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default)]
    pub shell: bool,
    /// `build`, `run`, `test` or `custom` (the default).
    #[serde(default)]
    pub kind: Option<TaskKind>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DebugDef {
    /// The executable or script to debug.
    pub program: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub cwd: Option<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    /// `gdb`, `lldb-dap`, `codelldb`, `debugpy`, `delve`, `node` or `bun`.
    /// Detected from the program when omitted.
    #[serde(default)]
    pub adapter: Option<String>,
    /// A command to run before the debugger starts, e.g. `cargo build`.
    #[serde(default)]
    pub pre_command: Option<String>,
    #[serde(default)]
    pub stop_on_entry: bool,
    /// For Go: debug the tests of the package that `program` names.
    #[serde(default)]
    pub tests: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_lines_are_quoted_when_needed() {
        let task = TaskSpec {
            program: "cargo".into(),
            args: vec!["test".into(), "--".into(), "it works".into(), "a'b".into()],
            ..TaskSpec::default()
        };
        assert_eq!(task.command_line(), "cargo test -- 'it works' 'a'\\''b'");
    }
}
