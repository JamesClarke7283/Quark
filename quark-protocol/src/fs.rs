// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! Workspaces, directory listings and file contents.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EntryKind {
    File,
    Dir,
    Symlink,
}

/// One row of a directory listing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DirEntry {
    pub name: String,
    pub path: String,
    pub kind: EntryKind,
    /// For symlinks: whether the target is a directory.
    #[serde(default)]
    pub is_dir_like: bool,
    /// Dot-files and platform-hidden files.
    #[serde(default)]
    pub hidden: bool,
    /// Matched by `.gitignore` (shown dimmed).
    #[serde(default)]
    pub ignored: bool,
    #[serde(default)]
    pub size: u64,
}

/// How a file should be presented in an editor tab.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FileKind {
    Text,
    Image,
    Binary,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Eol {
    #[default]
    Lf,
    CrLf,
}

impl Eol {
    pub fn as_str(self) -> &'static str {
        match self {
            Eol::Lf => "\n",
            Eol::CrLf => "\r\n",
        }
    }
    pub fn label(self) -> &'static str {
        match self {
            Eol::Lf => "LF",
            Eol::CrLf => "CRLF",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileMeta {
    pub path: String,
    pub kind: FileKind,
    pub size: u64,
    pub modified_ms: u64,
    pub readonly: bool,
    /// Best-effort MIME type, e.g. `image/png`.
    pub mime: String,
}

/// The contents of a text file, normalised to `\n` line endings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileText {
    pub meta: FileMeta,
    pub text: String,
    /// The line ending the file used on disk; restored on save.
    pub eol: Eol,
    /// The encoding the file was decoded from, e.g. `UTF-8`.
    pub encoding: String,
    /// Whether the file started with a byte-order mark.
    #[serde(default)]
    pub bom: bool,
}

/// Raw bytes of a small binary file (images), base64-encoded.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileBytes {
    pub meta: FileMeta,
    pub base64: String,
    /// Pixel size for images when it could be determined.
    #[serde(default)]
    pub width: Option<u32>,
    #[serde(default)]
    pub height: Option<u32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProjectKind {
    Rust,
    /// A Go module.
    Go,
    Python,
    /// A JavaScript or TypeScript package (Bun, Node.js or Deno).
    Node,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JsRuntime {
    Bun,
    Node,
    Deno,
}

impl JsRuntime {
    pub fn program(self) -> &'static str {
        match self {
            JsRuntime::Bun => "bun",
            JsRuntime::Node => "node",
            JsRuntime::Deno => "deno",
        }
    }
}

/// A project discovered inside the workspace.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectInfo {
    pub kind: ProjectKind,
    pub name: String,
    /// The directory that contains the manifest.
    pub root: String,
    /// `Cargo.toml`, `go.mod`, `pyproject.toml`, `package.json` …
    pub manifest: String,
    /// For [`ProjectKind::Node`]: the runtime the project appears to use.
    #[serde(default)]
    pub js_runtime: Option<JsRuntime>,
    /// For [`ProjectKind::Node`]: `bun`, `npm`, `pnpm` or `yarn`.
    #[serde(default)]
    pub package_manager: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceInfo {
    pub root: String,
    pub name: String,
    pub is_git: bool,
    pub projects: Vec<ProjectInfo>,
    /// Whether `.quark/` exists in the root.
    pub has_quark_dir: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecentWorkspace {
    pub path: String,
    pub name: String,
    pub last_opened_ms: u64,
}

/// Payload of [`crate::events::FS_CHANGED`]: paths that were created, changed
/// or removed since the last event. Bursts are coalesced by the backend.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct FsChanged {
    pub paths: Vec<String>,
}

/// A fuzzy match for "go to file".
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileMatch {
    pub path: String,
    /// Path relative to the workspace root, `/`-separated.
    pub rel_path: String,
    pub score: u32,
    /// Indices (in `char`s) into `rel_path` that matched the query.
    pub indices: Vec<u32>,
}

/// A file or folder of the workspace offered while a path is being typed
/// (the assistant's `@` completion).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct PathMatch {
    /// Path relative to the workspace root, `/`-separated. A folder ends
    /// with `/`.
    pub rel_path: String,
    pub is_dir: bool,
    /// Indices (in `char`s) into `rel_path` that matched the query.
    #[serde(default)]
    pub indices: Vec<u32>,
}

/// Static facts about the machine Quark runs on.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppInfo {
    pub version: String,
    /// `linux`, `macos`, `windows`, `android` or `ios`.
    pub os: String,
    pub arch: String,
    pub home_dir: String,
    /// False on mobile, where terminals, debugging and the browser pane are
    /// unavailable.
    pub desktop: bool,
    /// A path passed on the command line to open at startup.
    #[serde(default)]
    pub startup_path: Option<String>,
}
