// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! Positions, ranges, edits and the error type shared by every domain.

use serde::{Deserialize, Serialize};

/// A zero-based position in a text document.
///
/// `col` counts Unicode scalar values from the start of the line.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Serialize, Deserialize,
)]
pub struct Pos {
    pub line: u32,
    pub col: u32,
}

impl Pos {
    pub const ZERO: Pos = Pos { line: 0, col: 0 };

    pub const fn new(line: u32, col: u32) -> Self {
        Self { line, col }
    }
}

/// A half-open range `[start, end)` in a text document.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub struct Range {
    pub start: Pos,
    pub end: Pos,
}

impl Range {
    pub const fn new(start: Pos, end: Pos) -> Self {
        Self { start, end }
    }

    /// A zero-width range at `pos`.
    pub const fn point(pos: Pos) -> Self {
        Self {
            start: pos,
            end: pos,
        }
    }

    /// A range covering columns `[start_col, end_col)` of one line.
    pub const fn on_line(line: u32, start_col: u32, end_col: u32) -> Self {
        Self {
            start: Pos::new(line, start_col),
            end: Pos::new(line, end_col),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.start == self.end
    }

    pub fn contains(&self, pos: Pos) -> bool {
        self.start <= pos && pos < self.end
    }

    /// Like [`Range::contains`] but also true at the end position, which is
    /// what "is the cursor touching this range" needs.
    pub fn touches(&self, pos: Pos) -> bool {
        self.start <= pos && pos <= self.end
    }

    /// Where this range is after `replaced` was replaced by `text`: how a
    /// mark on the text (a problem's underline, say) follows an edit.
    ///
    /// The range moves with the text around it and grows or shrinks with
    /// edits inside it, but not with text typed at either edge. `None`
    /// when the edit removed everything the range covered.
    pub fn after_edit(&self, replaced: Range, text: &str) -> Option<Range> {
        self.after_replacing(replaced, end_of(replaced.start, text))
    }

    /// [`Range::after_edit`] for an edit of which only the extent is known:
    /// `replaced` became text that ends at `new_end`.
    pub fn after_replacing(&self, replaced: Range, new_end: Pos) -> Option<Range> {
        // A position at or after the end of what was replaced keeps its
        // distance from that end.
        let moved = |pos: Pos| {
            if pos.line == replaced.end.line {
                Pos::new(new_end.line, new_end.col + (pos.col - replaced.end.col))
            } else {
                Pos::new(pos.line - replaced.end.line + new_end.line, pos.col)
            }
        };
        let start = if self.start < replaced.start {
            self.start
        } else if self.start >= replaced.end {
            moved(self.start)
        } else {
            new_end
        };
        if self.is_empty() {
            return Some(Range::point(start));
        }
        let end = if self.end <= replaced.start {
            self.end
        } else if self.end >= replaced.end {
            moved(self.end)
        } else {
            replaced.start
        };
        (start < end).then_some(Range::new(start, end))
    }
}

/// The position just after `text` when it is inserted at `start`.
pub fn end_of(start: Pos, text: &str) -> Pos {
    match text.rsplit_once('\n') {
        Some((before, last)) => Pos::new(
            start.line + before.matches('\n').count() as u32 + 1,
            last.chars().count() as u32,
        ),
        None => Pos::new(start.line, start.col + text.chars().count() as u32),
    }
}

/// A place in a file.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Location {
    pub path: String,
    pub range: Range,
}

/// Replace `range` with `text`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TextEdit {
    pub range: Range,
    pub text: String,
}

/// All edits for one file. Ranges refer to the document *before* any edit of
/// the batch is applied and never overlap.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileEdits {
    pub path: String,
    pub edits: Vec<TextEdit>,
}

/// A file-system operation that accompanies a [`WorkspaceEdit`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum FileOp {
    Create { path: String },
    Rename { from: String, to: String },
    Delete { path: String },
}

/// A set of changes across the workspace, e.g. the result of a rename.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct WorkspaceEdit {
    #[serde(default)]
    pub files: Vec<FileEdits>,
    #[serde(default)]
    pub ops: Vec<FileOp>,
}

impl WorkspaceEdit {
    pub fn is_empty(&self) -> bool {
        self.files.iter().all(|f| f.edits.is_empty()) && self.ops.is_empty()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Severity {
    Error,
    Warning,
    Info,
    Hint,
}

/// The error every backend command returns.
///
/// `kind` lets the UI react to specific situations (offer to install a tool,
/// ask for confirmation …) while `message` is always fit to show as is.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Error {
    pub kind: ErrorKind,
    pub message: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorKind {
    /// The file, session, process … does not exist (any more).
    NotFound,
    /// The request itself is malformed.
    InvalidInput,
    /// An I/O error from the operating system.
    Io,
    /// A required external program is not installed.
    MissingTool,
    /// The operation is not available on this platform or in this state.
    Unsupported,
    /// The operation was cancelled.
    Cancelled,
    /// A remote service refused or failed the request.
    Remote,
    /// The file is not text, or too large to edit.
    NotText,
    /// Anything else.
    Other,
}

impl Error {
    pub fn new(kind: ErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
        }
    }
    pub fn other(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::Other, message)
    }
    pub fn not_found(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::NotFound, message)
    }
    pub fn invalid(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::InvalidInput, message)
    }
    pub fn missing_tool(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::MissingTool, message)
    }
    pub fn unsupported(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::Unsupported, message)
    }
    pub fn cancelled() -> Self {
        Self::new(ErrorKind::Cancelled, "Cancelled")
    }
    pub fn remote(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::Remote, message)
    }
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for Error {}

impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Self {
        let kind = if e.kind() == std::io::ErrorKind::NotFound {
            ErrorKind::NotFound
        } else {
            ErrorKind::Io
        };
        Self::new(kind, e.to_string())
    }
}

impl From<serde_json::Error> for Error {
    fn from(e: serde_json::Error) -> Self {
        Self::new(ErrorKind::InvalidInput, e.to_string())
    }
}

/// The result type of every backend command.
pub type Result<T, E = Error> = std::result::Result<T, E>;

/// The programming languages Quark has first-class support for, plus the
/// formats it can highlight.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Language {
    Rust,
    Python,
    JavaScript,
    TypeScript,
    Jsx,
    Tsx,
    Json,
    Toml,
    Yaml,
    Markdown,
    Html,
    Css,
    Shell,
    C,
    Cpp,
    Go,
    Sql,
    Xml,
    Diff,
    Dockerfile,
    Makefile,
    Ini,
    PlainText,
}

impl Language {
    /// Guess the language from a file name (not a full path necessarily).
    pub fn from_path(path: &str) -> Language {
        let name = path.rsplit(['/', '\\']).next().unwrap_or(path);
        let lower = name.to_ascii_lowercase();
        match lower.as_str() {
            "dockerfile" | "containerfile" => return Language::Dockerfile,
            "makefile" | "gnumakefile" | "justfile" => return Language::Makefile,
            "cargo.lock" | "uv.lock" | "poetry.lock" | "pipfile" => return Language::Toml,
            ".bashrc" | ".zshrc" | ".profile" | ".bash_profile" | ".zprofile" | ".envrc" => {
                return Language::Shell;
            }
            ".gitignore" | ".gitattributes" | ".dockerignore" | ".npmrc" | ".editorconfig"
            | ".taurignore" | ".prettierignore" => return Language::Ini,
            "bun.lock" | ".babelrc" | ".eslintrc" | ".prettierrc" | "tsconfig.json"
            | "jsconfig.json" => {
                return Language::Json;
            }
            _ => {}
        }
        if lower.starts_with("dockerfile.") || lower.ends_with(".dockerfile") {
            return Language::Dockerfile;
        }
        if lower.starts_with(".env") {
            return Language::Ini;
        }
        let ext = match lower.rsplit_once('.') {
            Some((_, ext)) => ext,
            None => return Language::PlainText,
        };
        match ext {
            "rs" => Language::Rust,
            "py" | "pyi" | "pyw" => Language::Python,
            "js" | "mjs" | "cjs" => Language::JavaScript,
            "ts" | "mts" | "cts" => Language::TypeScript,
            "jsx" => Language::Jsx,
            "tsx" => Language::Tsx,
            "json" | "jsonc" | "json5" | "webmanifest" | "ipynb" | "map" => Language::Json,
            "toml" => Language::Toml,
            "yaml" | "yml" => Language::Yaml,
            "md" | "markdown" | "mdx" => Language::Markdown,
            "html" | "htm" | "xhtml" | "vue" | "svelte" | "astro" => Language::Html,
            "css" | "scss" | "sass" | "less" => Language::Css,
            "sh" | "bash" | "zsh" | "fish" | "ksh" | "ps1" | "bat" | "cmd" => Language::Shell,
            "c" | "h" => Language::C,
            "cc" | "cpp" | "cxx" | "hpp" | "hh" | "hxx" | "ino" | "java" | "kt" | "kts" | "cs"
            | "swift" | "zig" | "dart" | "scala" | "groovy" | "gradle" | "php" | "m" | "mm" => {
                Language::Cpp
            }
            "go" => Language::Go,
            "sql" => Language::Sql,
            "xml" | "svg" | "plist" | "xsd" | "xsl" | "rss" | "csproj" => Language::Xml,
            "diff" | "patch" => Language::Diff,
            "mk" | "mak" => Language::Makefile,
            "ini" | "cfg" | "conf" | "properties" | "desktop" | "service" | "editorconfig" => {
                Language::Ini
            }
            _ => Language::PlainText,
        }
    }

    /// The identifier used by the Language Server Protocol.
    pub fn lsp_id(self) -> &'static str {
        match self {
            Language::Rust => "rust",
            Language::Python => "python",
            Language::JavaScript => "javascript",
            Language::TypeScript => "typescript",
            Language::Jsx => "javascriptreact",
            Language::Tsx => "typescriptreact",
            Language::Json => "json",
            Language::Toml => "toml",
            Language::Yaml => "yaml",
            Language::Markdown => "markdown",
            Language::Html => "html",
            Language::Css => "css",
            Language::Shell => "shellscript",
            Language::C => "c",
            Language::Cpp => "cpp",
            Language::Go => "go",
            Language::Sql => "sql",
            Language::Xml => "xml",
            Language::Diff => "diff",
            Language::Dockerfile => "dockerfile",
            Language::Makefile => "makefile",
            Language::Ini => "ini",
            Language::PlainText => "plaintext",
        }
    }

    /// A human-readable name for the status bar.
    pub fn display_name(self) -> &'static str {
        match self {
            Language::Rust => "Rust",
            Language::Python => "Python",
            Language::JavaScript => "JavaScript",
            Language::TypeScript => "TypeScript",
            Language::Jsx => "JavaScript JSX",
            Language::Tsx => "TypeScript JSX",
            Language::Json => "JSON",
            Language::Toml => "TOML",
            Language::Yaml => "YAML",
            Language::Markdown => "Markdown",
            Language::Html => "HTML",
            Language::Css => "CSS",
            Language::Shell => "Shell",
            Language::C => "C",
            Language::Cpp => "C-like",
            Language::Go => "Go",
            Language::Sql => "SQL",
            Language::Xml => "XML",
            Language::Diff => "Diff",
            Language::Dockerfile => "Dockerfile",
            Language::Makefile => "Makefile",
            Language::Ini => "Config",
            Language::PlainText => "Plain text",
        }
    }

    /// True for the JavaScript family (JS, TS and their JSX dialects).
    pub fn is_js_family(self) -> bool {
        matches!(
            self,
            Language::JavaScript | Language::TypeScript | Language::Jsx | Language::Tsx
        )
    }

    /// True for the three language families with full IDE support.
    pub fn is_first_class(self) -> bool {
        matches!(self, Language::Rust | Language::Python) || self.is_js_family()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn languages_are_detected_from_file_names() {
        assert_eq!(Language::from_path("/a/b/main.rs"), Language::Rust);
        assert_eq!(Language::from_path("C:\\x\\app.TSX"), Language::Tsx);
        assert_eq!(Language::from_path("Dockerfile"), Language::Dockerfile);
        assert_eq!(Language::from_path("Cargo.lock"), Language::Toml);
        assert_eq!(Language::from_path(".env.local"), Language::Ini);
        assert_eq!(Language::from_path("notes"), Language::PlainText);
        assert_eq!(Language::from_path("types.d.ts"), Language::TypeScript);
    }

    #[test]
    fn range_containment_is_half_open() {
        let r = Range::on_line(2, 4, 8);
        assert!(r.contains(Pos::new(2, 4)));
        assert!(!r.contains(Pos::new(2, 8)));
        assert!(r.touches(Pos::new(2, 8)));
        assert!(Range::point(Pos::ZERO).is_empty());
    }

    fn range(a: (u32, u32), b: (u32, u32)) -> Range {
        Range::new(Pos::new(a.0, a.1), Pos::new(b.0, b.1))
    }

    #[test]
    fn a_mark_follows_the_text_around_it() {
        let mark = range((4, 10), (4, 15));
        // Typing before it on the same line pushes it along.
        assert_eq!(
            mark.after_edit(range((4, 2), (4, 2)), "abc"),
            Some(range((4, 13), (4, 18)))
        );
        // A new line above moves it down; one below leaves it alone.
        assert_eq!(
            mark.after_edit(range((1, 0), (1, 0)), "x\ny\n"),
            Some(range((6, 10), (6, 15)))
        );
        assert_eq!(mark.after_edit(range((5, 0), (5, 0)), "x\n"), Some(mark));
        // Splitting its line before it carries it to the new line.
        assert_eq!(
            mark.after_edit(range((4, 8), (4, 8)), "\n    "),
            Some(range((5, 6), (5, 11)))
        );
        // Joining the line above with its own brings it up.
        assert_eq!(
            mark.after_edit(range((3, 7), (4, 0)), ""),
            Some(range((3, 17), (3, 22)))
        );
        // Deleting text before it on its line pulls it back.
        assert_eq!(
            mark.after_edit(range((4, 0), (4, 4)), ""),
            Some(range((4, 6), (4, 11)))
        );
    }

    #[test]
    fn a_mark_changes_with_edits_inside_it_but_not_at_its_edges() {
        let mark = range((2, 4), (2, 9));
        // Inside: it grows and shrinks.
        assert_eq!(
            mark.after_edit(range((2, 6), (2, 6)), "xy"),
            Some(range((2, 4), (2, 11)))
        );
        assert_eq!(
            mark.after_edit(range((2, 5), (2, 7)), ""),
            Some(range((2, 4), (2, 7)))
        );
        // Typed just before it: it moves, it does not grow.
        assert_eq!(
            mark.after_edit(range((2, 4), (2, 4)), "z"),
            Some(range((2, 5), (2, 10)))
        );
        // Typed just after it: nothing changes.
        assert_eq!(mark.after_edit(range((2, 9), (2, 9)), "z"), Some(mark));
        // An edit that swallows its start keeps what is left of it.
        assert_eq!(
            mark.after_edit(range((2, 2), (2, 6)), "ab"),
            Some(range((2, 4), (2, 7)))
        );
        // And one that swallows its end.
        assert_eq!(
            mark.after_edit(range((2, 7), (2, 12)), ""),
            Some(range((2, 4), (2, 7)))
        );
    }

    #[test]
    fn a_mark_whose_text_is_gone_is_gone_too() {
        let mark = range((2, 4), (2, 9));
        assert_eq!(mark.after_edit(range((2, 4), (2, 9)), ""), None);
        assert_eq!(
            mark.after_edit(range((1, 0), (3, 0)), "replacement\n"),
            None
        );
        assert_eq!(mark.after_edit(range((2, 0), (2, 20)), "other"), None);
    }

    #[test]
    fn an_empty_mark_stays_a_point() {
        let point = Range::point(Pos::new(3, 5));
        assert_eq!(
            point.after_edit(range((3, 5), (3, 5)), "ab"),
            Some(Range::point(Pos::new(3, 7)))
        );
        assert_eq!(point.after_edit(range((3, 6), (3, 8)), ""), Some(point));
        assert_eq!(
            point.after_edit(range((3, 2), (3, 9)), ""),
            Some(Range::point(Pos::new(3, 2)))
        );
    }
}
