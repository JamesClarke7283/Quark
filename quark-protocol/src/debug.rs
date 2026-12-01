// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! Debugging.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

pub type DebugSessionId = u32;

/// How to start a debug session.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct DebugSpec {
    /// Display name of the session.
    pub name: String,
    /// `gdb`, `lldb-dap`, `codelldb`, `debugpy`, `delve`, `node` or `bun`.
    /// Empty means "pick one for `program`".
    #[serde(default)]
    pub adapter: String,
    /// The executable or script to debug. For Go it may also be the
    /// directory of a package, or one of its source files: Delve builds it.
    pub program: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub cwd: Option<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default)]
    pub stop_on_entry: bool,
    /// A command to run to completion before launching, typically the build.
    /// `(program, args)`.
    #[serde(default)]
    pub pre_command: Option<(String, Vec<String>)>,
    /// For Cargo builds: take the program path from the build's JSON output
    /// (the artifact whose name or kind matches `program`).
    #[serde(default)]
    pub cargo_artifact: bool,
    /// For Go: debug the tests of the package `program` names instead of
    /// its program. `args` then go to the test binary (`-test.run`, …).
    #[serde(default)]
    pub tests: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DebugAdapterInfo {
    pub id: String,
    pub name: String,
    /// What it debugs, for display: `Rust, C, C++`.
    pub languages: String,
    pub available: bool,
    /// The resolved executable, or how to install it when unavailable.
    pub detail: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct SourceBreakpoint {
    /// Zero-based line.
    pub line: u32,
    #[serde(default)]
    pub condition: Option<String>,
    #[serde(default)]
    pub hit_condition: Option<String>,
    /// When set the breakpoint logs this message instead of stopping.
    #[serde(default)]
    pub log_message: Option<String>,
    #[serde(default = "enabled_default")]
    pub enabled: bool,
}

fn enabled_default() -> bool {
    true
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BreakpointStatus {
    /// The line the user asked for.
    pub requested_line: u32,
    /// The line the debugger actually bound the breakpoint to.
    pub line: u32,
    pub verified: bool,
    #[serde(default)]
    pub message: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DebugThread {
    pub id: i64,
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StackFrame {
    pub id: i64,
    pub name: String,
    /// Source file, when the frame has one on disk.
    #[serde(default)]
    pub path: Option<String>,
    /// Zero-based.
    pub line: u32,
    pub col: u32,
    /// Frames without sources (library code) are shown dimmed.
    #[serde(default)]
    pub subtle: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Scope {
    pub name: String,
    pub variables_ref: i64,
    #[serde(default)]
    pub expensive: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Variable {
    pub name: String,
    pub value: String,
    #[serde(default)]
    pub type_name: Option<String>,
    /// Non-zero when the variable has children to fetch.
    #[serde(default)]
    pub variables_ref: i64,
    /// An expression that evaluates to this variable, for watches.
    #[serde(default)]
    pub evaluate_name: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EvalResult {
    pub result: String,
    #[serde(default)]
    pub type_name: Option<String>,
    #[serde(default)]
    pub variables_ref: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OutputCategory {
    Console,
    Stdout,
    Stderr,
    Important,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionState {
    /// Running the pre-launch command or starting the adapter.
    Starting,
    Running,
    Stopped,
    Ended,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DebugSessionInfo {
    pub id: DebugSessionId,
    pub name: String,
    pub adapter: String,
    pub state: SessionState,
}

/// Payload of [`crate::events::DEBUG_EVENT`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DebugEventEnvelope {
    pub session: DebugSessionId,
    pub event: DebugEvent,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum DebugEvent {
    /// The session exists; the adapter is being started.
    Started { info: DebugSessionInfo },
    /// The debuggee is running (after launch or after a continue/step).
    Running {
        #[serde(default)]
        thread: Option<i64>,
    },
    /// Execution stopped. The UI should fetch threads and the stack.
    Stopped {
        /// `breakpoint`, `step`, `exception`, `pause`, `entry` …
        reason: String,
        #[serde(default)]
        description: Option<String>,
        #[serde(default)]
        thread: Option<i64>,
        /// Where execution stopped, if the adapter could tell right away.
        #[serde(default)]
        frame: Option<StackFrame>,
    },
    Output {
        category: OutputCategory,
        text: String,
    },
    /// The debugger moved or (un)verified breakpoints of a file.
    Breakpoints {
        path: String,
        breakpoints: Vec<BreakpointStatus>,
    },
    /// The debuggee exited.
    Exited {
        #[serde(default)]
        code: Option<i32>,
    },
    /// The session is over and its id is no longer valid.
    Ended,
    /// Something went wrong; the session may or may not survive.
    Error { message: String },
}
