// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! Integrated terminals.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

pub type TermId = u32;

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct TermOptions {
    /// Working directory. Defaults to the workspace root.
    #[serde(default)]
    pub cwd: Option<String>,
    /// Program to run. Defaults to the user's shell.
    #[serde(default)]
    pub program: Option<String>,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    pub cols: u16,
    pub rows: u16,
    /// Tab title. Defaults to the program name.
    #[serde(default)]
    pub title: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TermInfo {
    pub id: TermId,
    pub title: String,
    pub program: String,
    pub cwd: String,
    /// Operating-system process id, when known.
    #[serde(default)]
    pub pid: Option<u32>,
}

/// Payload of [`crate::events::TERM_DATA`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TermData {
    pub id: TermId,
    /// Raw bytes from the pseudo-terminal, base64-encoded.
    pub base64: String,
}

/// Payload of [`crate::events::TERM_EXIT`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TermExit {
    pub id: TermId,
    #[serde(default)]
    pub code: Option<i32>,
}
