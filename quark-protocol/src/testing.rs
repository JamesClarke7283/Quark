// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! The test explorer.

use serde::{Deserialize, Serialize};

use crate::Range;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TestNodeKind {
    /// A project (crate, Python package, JS package).
    Project,
    /// A source file that contains tests.
    File,
    /// A module, class or `describe` block.
    Suite,
    Test,
}

/// A node of the test tree. Identifiers are stable across discoveries as long
/// as the test keeps its name and place.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TestNode {
    pub id: String,
    pub label: String,
    pub kind: TestNodeKind,
    /// `cargo`, `pytest`, `unittest`, `bun`, `node`, `vitest` or `jest`.
    pub runner: String,
    #[serde(default)]
    pub path: Option<String>,
    #[serde(default)]
    pub range: Option<Range>,
    #[serde(default)]
    pub children: Vec<TestNode>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TestState {
    Queued,
    Running,
    Passed,
    Failed,
    Skipped,
    /// The runner itself failed (compile error, missing tool …).
    Errored,
}

/// Payload of [`crate::events::TEST_EVENT`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TestEvent {
    pub run_id: u32,
    pub test_id: String,
    pub state: TestState,
    #[serde(default)]
    pub duration_ms: Option<u64>,
    /// Failure message or captured output.
    #[serde(default)]
    pub message: Option<String>,
}

/// Payload of [`crate::events::TEST_OUTPUT`]: raw runner output for the log.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TestOutput {
    pub run_id: u32,
    pub text: String,
}

/// Payload of [`crate::events::TEST_RUN_FINISHED`].
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct TestRunSummary {
    pub run_id: u32,
    pub passed: u32,
    pub failed: u32,
    pub skipped: u32,
    pub errored: u32,
    pub duration_ms: u64,
    #[serde(default)]
    pub cancelled: bool,
}
