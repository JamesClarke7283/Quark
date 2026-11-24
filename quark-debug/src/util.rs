// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! Small conversions shared by both debugger back ends: line numbers, file
//! URLs, path spelling and incremental text decoding.

use std::path::{Path, PathBuf};

/// Convert one of Quark's zero-based lines or columns to the one-based value
/// the Debug Adapter Protocol is spoken with.
pub(crate) fn to_one_based(zero_based: u32) -> i64 {
    i64::from(zero_based) + 1
}

/// Convert a one-based line or column from an adapter to Quark's zero-based
/// convention. Adapters report `0` (and occasionally negative numbers) for
/// "unknown"; those map to the first line or column.
pub(crate) fn to_zero_based(one_based: i64) -> u32 {
    u32::try_from(one_based.saturating_sub(1).max(0)).unwrap_or(u32::MAX)
}

/// Clamp a number an adapter reported as zero-based.
pub(crate) fn clamp_u32(value: i64) -> u32 {
    u32::try_from(value.max(0)).unwrap_or(u32::MAX)
}

/// The first line of `text`, trimmed.
pub(crate) fn first_line(text: &str) -> &str {
    text.lines().next().unwrap_or("").trim()
}

/// The last line of `text` that is not blank, trimmed.
pub(crate) fn last_nonblank_line(text: &str) -> &str {
    text.lines()
        .rev()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("")
}

/// `text` shortened to at most `max_chars` characters, with an ellipsis when
/// something was cut.
pub(crate) fn ellipsize(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_owned();
    }
    let mut out: String = text.chars().take(max_chars.saturating_sub(1)).collect();
    out.push('…');
    out
}

/// The `file://` URL of an absolute path, the way JavaScript runtimes spell
/// script URLs. `None` for a relative path.
pub(crate) fn path_to_file_url(path: &Path) -> Option<String> {
    url::Url::from_file_path(path).ok().map(String::from)
}

/// The path a `file://` URL points at; `None` for any other kind of URL
/// (`node:internal/…`, `evalmachine.<anonymous>`, an empty string …).
pub(crate) fn file_url_to_path(url: &str) -> Option<PathBuf> {
    if !url
        .get(..5)
        .is_some_and(|scheme| scheme.eq_ignore_ascii_case("file:"))
    {
        return None;
    }
    url::Url::parse(url).ok()?.to_file_path().ok()
}

/// A regular expression (in the dialect of JavaScript engines) that matches
/// `url` regardless of the case of its ASCII letters.
///
/// Windows file systems ignore case, and runtimes there disagree with editors
/// about the case of drive letters, so breakpoints are bound by pattern
/// rather than by exact URL.
pub(crate) fn case_insensitive_url_regex(url: &str) -> String {
    let mut pattern = String::with_capacity(url.len() * 3 + 2);
    pattern.push('^');
    for c in url.chars() {
        if c.is_ascii_alphabetic() {
            pattern.push('[');
            pattern.push(c.to_ascii_lowercase());
            pattern.push(c.to_ascii_uppercase());
            pattern.push(']');
        } else if "\\^$.*+?()[]{}|/-".contains(c) {
            pattern.push('\\');
            pattern.push(c);
        } else {
            pattern.push(c);
        }
    }
    pattern.push('$');
    pattern
}

/// `path` made absolute against `base` (or the process's working directory)
/// without touching the file system.
pub(crate) fn absolute_path(path: &Path, base: Option<&Path>) -> PathBuf {
    if path.is_absolute() {
        return path.to_path_buf();
    }
    match base {
        Some(base) if base.is_absolute() => base.join(path),
        _ => std::env::current_dir()
            .map(|cwd| cwd.join(path))
            .unwrap_or_else(|_| path.to_path_buf()),
    }
}

/// `std::fs::canonicalize` without the `\\?\` prefix Windows adds, which
/// debuggers and JavaScript runtimes do not understand.
pub(crate) fn canonicalize(path: &Path) -> Option<PathBuf> {
    let canonical = std::fs::canonicalize(path).ok()?;
    #[cfg(windows)]
    {
        let text = canonical.to_string_lossy();
        if let Some(rest) = text.strip_prefix(r"\\?\UNC\") {
            return Some(PathBuf::from(format!(r"\\{rest}")));
        }
        if let Some(rest) = text.strip_prefix(r"\\?\") {
            return Some(PathBuf::from(rest.to_owned()));
        }
    }
    Some(canonical)
}

/// A key under which two spellings of the same path compare equal: as is on
/// case-sensitive systems, lower-cased on Windows.
pub(crate) fn path_key(path: &Path) -> String {
    let text = path.to_string_lossy();
    if cfg!(windows) {
        text.to_lowercase().replace('/', "\\")
    } else {
        text.into_owned()
    }
}

/// Translates between the way the editor spells paths and the way debuggers
/// do.
///
/// Compilers and runtimes record *real* paths, while the workspace may have
/// been opened through a symbolic link (`/home` on Fedora Silverblue, `/tmp`
/// on macOS …). Breakpoints would then never bind and stack frames would open
/// a second copy of a file. Only the workspace prefix is rewritten, so links
/// inside the project keep the spelling the compiler saw.
#[derive(Debug, Clone, Default)]
pub(crate) struct PathMapper {
    /// `(as the editor spells it, as the file system resolves it)`.
    root: Option<(PathBuf, PathBuf)>,
}

impl PathMapper {
    /// A mapper for a workspace opened at `workspace_root`.
    pub(crate) fn new(workspace_root: Option<&Path>) -> Self {
        let root = workspace_root.and_then(|shown| {
            let real = canonicalize(shown)?;
            (real != shown).then(|| (shown.to_path_buf(), real))
        });
        Self { root }
    }

    /// A mapper with an explicit prefix pair, for tests.
    #[cfg(test)]
    pub(crate) fn with_roots(shown: &Path, real: &Path) -> Self {
        Self {
            root: Some((shown.to_path_buf(), real.to_path_buf())),
        }
    }

    /// The spelling to hand to a debugger.
    pub(crate) fn to_debugger(&self, path: &str) -> String {
        if let Some((shown, real)) = &self.root
            && let Ok(rest) = Path::new(path).strip_prefix(shown)
        {
            return join_nonempty(real, rest);
        }
        path.to_owned()
    }

    /// The spelling to show in the editor.
    pub(crate) fn to_editor(&self, path: &str) -> String {
        if let Some((shown, real)) = &self.root
            && let Ok(rest) = Path::new(path).strip_prefix(real)
        {
            return join_nonempty(shown, rest);
        }
        path.to_owned()
    }
}

fn join_nonempty(base: &Path, rest: &Path) -> String {
    if rest.as_os_str().is_empty() {
        base.to_string_lossy().into_owned()
    } else {
        base.join(rest).to_string_lossy().into_owned()
    }
}

/// Decodes a byte stream into text chunk by chunk.
///
/// A multi-byte character split across two reads is held back until it is
/// complete, invalid bytes become U+FFFD, and Windows line endings are
/// normalised so the UI only ever sees `\n`.
#[derive(Debug, Default)]
pub(crate) struct Utf8Chunker {
    pending: Vec<u8>,
    /// The previous chunk ended in `\r` that may be half of a `\r\n`.
    held_cr: bool,
}

impl Utf8Chunker {
    /// Decode the next chunk; the result may be empty.
    pub(crate) fn push(&mut self, bytes: &[u8]) -> String {
        self.pending.extend_from_slice(bytes);
        let mut out = String::new();
        if self.held_cr {
            out.push('\r');
            self.held_cr = false;
        }
        let mut consumed = 0;
        loop {
            match std::str::from_utf8(&self.pending[consumed..]) {
                Ok(valid) => {
                    out.push_str(valid);
                    consumed = self.pending.len();
                    break;
                }
                Err(error) => {
                    let valid_up_to = consumed + error.valid_up_to();
                    // Invariant: `from_utf8` vouched for this prefix.
                    out.push_str(&String::from_utf8_lossy(
                        &self.pending[consumed..valid_up_to],
                    ));
                    match error.error_len() {
                        Some(len) => {
                            out.push('\u{FFFD}');
                            consumed = valid_up_to + len;
                        }
                        None => {
                            // An incomplete character at the end: wait for
                            // the rest of it.
                            consumed = valid_up_to;
                            break;
                        }
                    }
                }
            }
        }
        self.pending.drain(..consumed);
        self.normalise(out)
    }

    /// Whatever is still buffered once the stream has ended.
    pub(crate) fn finish(&mut self) -> String {
        let mut out = String::new();
        if self.held_cr {
            out.push('\r');
            self.held_cr = false;
        }
        if !self.pending.is_empty() {
            out.push_str(&String::from_utf8_lossy(&self.pending));
            self.pending.clear();
        }
        out.replace("\r\n", "\n")
    }

    fn normalise(&mut self, mut text: String) -> String {
        if text.ends_with('\r') {
            text.pop();
            self.held_cr = true;
        }
        if text.contains("\r\n") {
            text = text.replace("\r\n", "\n");
        }
        text
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lines_convert_between_zero_and_one_based() {
        assert_eq!(to_one_based(0), 1);
        assert_eq!(to_one_based(41), 42);
        assert_eq!(to_one_based(u32::MAX), i64::from(u32::MAX) + 1);
        assert_eq!(to_zero_based(1), 0);
        assert_eq!(to_zero_based(42), 41);
        // GDB reports column 0 and line 0 for "unknown".
        assert_eq!(to_zero_based(0), 0);
        assert_eq!(to_zero_based(-7), 0);
        assert_eq!(to_zero_based(i64::MAX), u32::MAX);
        assert_eq!(clamp_u32(-1), 0);
        assert_eq!(clamp_u32(12), 12);
        assert_eq!(clamp_u32(i64::MAX), u32::MAX);
    }

    #[test]
    fn text_helpers_pick_the_right_line() {
        assert_eq!(
            first_line("TypeError: boom\n    at x (file.js:1:1)"),
            "TypeError: boom"
        );
        assert_eq!(first_line(""), "");
        assert_eq!(
            last_nonblank_line(
                "Traceback (most recent call last):\n  File \"<string>\"\nNameError: nope\n\n"
            ),
            "NameError: nope"
        );
        assert_eq!(ellipsize("short", 10), "short");
        assert_eq!(ellipsize("0123456789abc", 10), "012345678…");
        assert_eq!(ellipsize("héllo wörld", 6), "héllo…");
    }

    #[cfg(unix)]
    #[test]
    fn file_urls_round_trip_on_unix() {
        let url = path_to_file_url(Path::new("/home/me/my project/a#b.js")).unwrap();
        assert_eq!(url, "file:///home/me/my%20project/a%23b.js");
        assert_eq!(
            file_url_to_path(&url).unwrap(),
            PathBuf::from("/home/me/my project/a#b.js")
        );
        assert_eq!(
            file_url_to_path("FILE:///tmp/x.mjs").unwrap(),
            PathBuf::from("/tmp/x.mjs")
        );
        assert!(path_to_file_url(Path::new("relative/a.js")).is_none());
    }

    #[cfg(windows)]
    #[test]
    fn file_urls_round_trip_on_windows() {
        let url = path_to_file_url(Path::new(r"C:\Users\me\my project\a.js")).unwrap();
        assert_eq!(url, "file:///C:/Users/me/my%20project/a.js");
        assert_eq!(
            file_url_to_path("file:///c:/Users/me/a.js").unwrap(),
            PathBuf::from(r"c:\Users\me\a.js")
        );
    }

    #[test]
    fn urls_that_are_not_files_have_no_path() {
        for url in [
            "",
            "node:internal/modules/cjs/loader",
            "node:fs",
            "evalmachine.<anonymous>",
            "https://example.com/app.js",
            "wasm://wasm/1234",
            "internal:bun",
        ] {
            assert!(file_url_to_path(url).is_none(), "{url}");
        }
    }

    #[test]
    fn url_patterns_ignore_case_and_escape_metacharacters() {
        assert_eq!(
            case_insensitive_url_regex("file:///C:/a.b/x+1.js"),
            r"^[fF][iI][lL][eE]:\/\/\/[cC]:\/[aA]\.[bB]\/[xX]\+1\.[jJ][sS]$"
        );
    }

    #[test]
    fn relative_paths_are_resolved_against_a_base() {
        let base = if cfg!(windows) { r"C:\work" } else { "/work" };
        let joined = absolute_path(Path::new("src/main.py"), Some(Path::new(base)));
        assert_eq!(joined, Path::new(base).join("src/main.py"));
        let absolute = Path::new(base).join("x");
        assert_eq!(
            absolute_path(&absolute, Some(Path::new("/elsewhere"))),
            absolute
        );
        assert!(absolute_path(Path::new("x"), None).is_absolute());
    }

    #[test]
    fn the_path_mapper_rewrites_only_the_workspace_prefix() {
        let (shown, real) = if cfg!(windows) {
            (Path::new(r"C:\link\proj"), Path::new(r"D:\real\proj"))
        } else {
            (Path::new("/home/me/proj"), Path::new("/var/home/me/proj"))
        };
        let mapper = PathMapper::with_roots(shown, real);
        let inside_shown = shown.join("src").join("main.rs");
        let inside_real = real.join("src").join("main.rs");
        assert_eq!(
            mapper.to_debugger(&inside_shown.to_string_lossy()),
            inside_real.to_string_lossy()
        );
        assert_eq!(
            mapper.to_editor(&inside_real.to_string_lossy()),
            inside_shown.to_string_lossy()
        );
        assert_eq!(
            mapper.to_editor(&real.to_string_lossy()),
            shown.to_string_lossy()
        );
        // Paths outside the workspace are left alone, in both directions.
        let outside = if cfg!(windows) {
            r"C:\other\x.rs"
        } else {
            "/usr/lib/x.rs"
        };
        assert_eq!(mapper.to_debugger(outside), outside);
        assert_eq!(mapper.to_editor(outside), outside);
        // Without a workspace nothing changes.
        let identity = PathMapper::default();
        assert_eq!(identity.to_debugger(outside), outside);
        assert_eq!(identity.to_editor(outside), outside);
    }

    #[cfg(unix)]
    #[test]
    fn the_path_mapper_detects_a_symlinked_workspace() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real");
        std::fs::create_dir_all(real.join("src")).unwrap();
        std::fs::write(real.join("src/app.js"), "").unwrap();
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();

        let mapper = PathMapper::new(Some(&link));
        let real_root = canonicalize(&real).unwrap();
        let shown_file = link.join("src/app.js");
        let real_file = real_root.join("src/app.js");
        assert_eq!(
            mapper.to_debugger(&shown_file.to_string_lossy()),
            real_file.to_string_lossy()
        );
        assert_eq!(
            mapper.to_editor(&real_file.to_string_lossy()),
            shown_file.to_string_lossy()
        );
        // A workspace that is not behind a link needs no mapping at all.
        let plain = PathMapper::new(Some(&real_root));
        assert_eq!(
            plain.to_debugger(&real_file.to_string_lossy()),
            real_file.to_string_lossy()
        );
    }

    #[test]
    fn the_chunker_holds_back_split_characters() {
        let mut chunker = Utf8Chunker::default();
        let bytes = "naïve ✓".as_bytes();
        // Split in the middle of `ï` (2 bytes) and of `✓` (3 bytes).
        assert_eq!(chunker.push(&bytes[..3]), "na");
        assert_eq!(chunker.push(&bytes[3..8]), "ïve ");
        assert_eq!(chunker.push(&bytes[8..9]), "");
        assert_eq!(chunker.push(&bytes[9..]), "✓");
        assert_eq!(chunker.finish(), "");
    }

    #[test]
    fn the_chunker_replaces_invalid_bytes_and_flushes_at_the_end() {
        let mut chunker = Utf8Chunker::default();
        assert_eq!(chunker.push(b"ok\xFFgo"), "ok\u{FFFD}go");
        // A truncated character at end of stream is still reported.
        assert_eq!(chunker.push(b"x\xE2\x9C"), "x");
        assert_eq!(chunker.finish(), "\u{FFFD}");
        assert_eq!(chunker.finish(), "");
    }

    #[test]
    fn the_chunker_normalises_line_endings_across_chunks() {
        let mut chunker = Utf8Chunker::default();
        assert_eq!(chunker.push(b"one\r\ntwo\r"), "one\ntwo");
        assert_eq!(chunker.push(b"\nthree\rfour"), "\nthree\rfour");
        assert_eq!(chunker.push(b"\r"), "");
        // A lone carriage return at the very end is kept.
        assert_eq!(chunker.finish(), "\r");
    }
}
