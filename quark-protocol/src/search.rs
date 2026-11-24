// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! Find and replace across the workspace.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct SearchQuery {
    pub pattern: String,
    #[serde(default)]
    pub is_regex: bool,
    #[serde(default)]
    pub case_sensitive: bool,
    #[serde(default)]
    pub whole_word: bool,
    /// Glob patterns a file must match, e.g. `src/**/*.rs`. Empty means all.
    #[serde(default)]
    pub include: Vec<String>,
    /// Glob patterns that exclude files, in addition to `.gitignore`.
    #[serde(default)]
    pub exclude: Vec<String>,
    /// Stop after this many matches (0 = backend default).
    #[serde(default)]
    pub max_results: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchMatch {
    pub line: u32,
    pub col_start: u32,
    pub col_end: u32,
    /// The matching line, trimmed and shortened for display.
    pub preview: String,
    /// `char` range of the match inside `preview`.
    pub preview_start: u32,
    pub preview_end: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchFileResult {
    pub path: String,
    pub rel_path: String,
    pub matches: Vec<SearchMatch>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct SearchResults {
    pub files: Vec<SearchFileResult>,
    pub total_matches: u32,
    pub truncated: bool,
    pub elapsed_ms: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ReplaceSummary {
    pub files_changed: u32,
    pub replacements: u32,
}
