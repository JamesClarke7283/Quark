// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! Small helpers shared by the modules of this crate: paths, text and
//! short-lived helper processes.

use std::{
    borrow::Cow,
    io::Read,
    path::{Component, Path, PathBuf},
    process::{Command, Stdio},
    sync::{Arc, mpsc},
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use parking_lot::Mutex;

/// A path as the platform-native string that crosses the IPC bridge.
pub(crate) fn path_str(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

/// Milliseconds since the Unix epoch.
pub(crate) fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Owned strings from literals, for building argument lists.
pub(crate) fn strs(items: &[&str]) -> Vec<String> {
    items.iter().map(|s| (*s).to_owned()).collect()
}

/// Remove `.` components and resolve `..` without touching the file system.
pub(crate) fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                let popped = matches!(out.components().next_back(), Some(Component::Normal(_)))
                    && out.pop();
                if !popped && !out.has_root() {
                    out.push("..");
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    if out.as_os_str().is_empty() {
        out.push(".");
    }
    out
}

/// `path` made absolute against `base` (when it is relative) and normalised.
pub(crate) fn absolute(path: &Path, base: &Path) -> PathBuf {
    if path.is_absolute() {
        normalize(path)
    } else {
        normalize(&base.join(path))
    }
}

/// The canonical form of `path`; for a file that does not exist yet, the
/// canonical form of its directory joined with its name.
fn canonical(path: &Path) -> Option<PathBuf> {
    if let Ok(canonical) = std::fs::canonicalize(path) {
        return Some(canonical);
    }
    let parent = std::fs::canonicalize(path.parent()?).ok()?;
    Some(parent.join(path.file_name()?))
}

/// `path` relative to `base` when it is `base` itself or inside it.
///
/// The comparison is lexical first; when that fails both sides are
/// canonicalised, so that a workspace opened through a symlink still
/// contains its files.
pub(crate) fn rel_to(path: &Path, base: &Path) -> Option<PathBuf> {
    if let Ok(rel) = path.strip_prefix(base) {
        return Some(rel.to_path_buf());
    }
    let path = canonical(path)?;
    let base = canonical(base)?;
    path.strip_prefix(&base).ok().map(Path::to_path_buf)
}

/// True when `path` is `base` or inside it.
pub(crate) fn is_under(path: &Path, base: &Path) -> bool {
    rel_to(path, base).is_some()
}

/// True when both paths name the same file or directory.
pub(crate) fn same_path(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    match (canonical(a), canonical(b)) {
        (Some(a), Some(b)) => a == b,
        _ => false,
    }
}

/// The components of a relative path joined with `/`, whatever the platform.
pub(crate) fn slash(path: &Path) -> String {
    let mut out = String::new();
    for component in path.components() {
        let part = match component {
            Component::Normal(part) => part.to_string_lossy(),
            Component::ParentDir => Cow::Borrowed(".."),
            Component::CurDir => continue,
            Component::RootDir | Component::Prefix(_) => {
                out.push_str(&component.as_os_str().to_string_lossy().replace('\\', "/"));
                continue;
            }
        };
        if !out.is_empty() && !out.ends_with('/') {
            out.push('/');
        }
        out.push_str(&part);
    }
    out
}

/// `path` relative to `base`, `/`-separated; `None` when it is outside.
pub(crate) fn rel_slash(path: &Path, base: &Path) -> Option<String> {
    rel_to(path, base).map(|rel| slash(&rel))
}

/// How `path` is shown to the user: relative to `base` (with `/`) when it is
/// inside, otherwise in full.
pub(crate) fn display_path(path: &Path, base: &Path) -> String {
    match rel_slash(path, base) {
        Some(rel) if rel.is_empty() => ".".to_owned(),
        Some(rel) => rel,
        None => path_str(path),
    }
}

/// `path` as a command-line argument for a process running in `cwd`:
/// relative (native separators) when inside, otherwise absolute.
pub(crate) fn arg_path(path: &Path, cwd: &Path) -> String {
    match rel_to(path, cwd) {
        Some(rel) if !rel.as_os_str().is_empty() => path_str(&rel),
        _ => path_str(path),
    }
}

/// The final component of `path` as text.
pub(crate) fn file_name(path: &Path) -> String {
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| path_str(path))
}

/// The lower-cased extension of `path`, without the dot.
pub(crate) fn extension(path: &Path) -> String {
    path.extension()
        .map(|ext| ext.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default()
}

/// Read a text file of at most `max_bytes`, decoding it leniently, dropping
/// a byte-order mark and normalising line endings to `\n`.
pub(crate) fn read_text(path: &Path, max_bytes: u64) -> Option<String> {
    let meta = std::fs::metadata(path).ok()?;
    if !meta.is_file() || meta.len() > max_bytes {
        return None;
    }
    let bytes = std::fs::read(path).ok()?;
    let text = String::from_utf8_lossy(&bytes);
    let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
    Some(if text.contains('\r') {
        text.replace("\r\n", "\n")
    } else {
        text.to_owned()
    })
}

/// Remove terminal escape sequences (colours, cursor movement, titles).
pub(crate) fn strip_ansi(text: &str) -> Cow<'_, str> {
    if !text.contains('\u{1b}') {
        return Cow::Borrowed(text);
    }
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '\u{1b}' {
            out.push(c);
            continue;
        }
        match chars.next() {
            // Control sequence: parameters, then one final byte in `@`..=`~`.
            Some('[') => {
                for c in chars.by_ref() {
                    if ('@'..='~').contains(&c) {
                        break;
                    }
                }
            }
            // Operating-system command: ends with BEL or `ESC \`.
            Some(']') => {
                while let Some(c) = chars.next() {
                    if c == '\u{7}' {
                        break;
                    }
                    if c == '\u{1b}' {
                        if chars.peek() == Some(&'\\') {
                            chars.next();
                        }
                        break;
                    }
                }
            }
            // Two-character sequences such as `ESC (B`.
            Some('(' | ')' | '#') => {
                chars.next();
            }
            _ => {}
        }
    }
    Cow::Owned(out)
}

/// At most `max` bytes from the start of `text`, cut at a line or character
/// boundary, with a note when something was dropped.
pub(crate) fn cap_head(text: &str, max: usize) -> String {
    if text.len() <= max {
        return text.to_owned();
    }
    let mut end = max;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    let head = &text[..end];
    let head = match head.rfind('\n') {
        Some(newline) if newline > end / 2 => &head[..newline],
        _ => head,
    };
    format!("{head}\n… (output truncated)")
}

/// At most `max` bytes from the end of `text`, cut at a line or character
/// boundary, with a note when something was dropped.
pub(crate) fn cap_tail(text: &str, max: usize) -> String {
    if text.len() <= max {
        return text.to_owned();
    }
    let mut start = text.len() - max;
    while !text.is_char_boundary(start) {
        start += 1;
    }
    let tail = &text[start..];
    let tail = match tail.find('\n') {
        Some(newline) if newline < tail.len() / 2 => &tail[newline + 1..],
        _ => tail,
    };
    format!("… (output truncated)\n{tail}")
}

/// What a helper process printed and how it ended.
#[derive(Debug, Clone, Default)]
pub(crate) struct Captured {
    pub success: bool,
    pub stdout: String,
    pub stderr: String,
}

/// Run `command` to completion with a deadline, collecting its output.
///
/// Returns `None` when the program cannot be started or does not finish in
/// time (it is killed then). Standard input is closed.
pub(crate) fn run_capture(mut command: Command, timeout: Duration) -> Option<Captured> {
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = command.spawn().ok()?;
    let stdout = drain(child.stdout.take());
    let stderr = drain(child.stderr.take());

    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(4)),
            _ => {
                quark_proc::kill_tree(child.id());
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
        }
    };
    let status = status?;
    Some(Captured {
        success: status.success(),
        stdout: stdout.finish(),
        stderr: stderr.finish(),
    })
}

/// A pipe being read to its end on a background thread.
struct Drain {
    buffer: Arc<Mutex<Vec<u8>>>,
    done: mpsc::Receiver<()>,
}

impl Drain {
    /// Everything read so far. Waits briefly for the end of the stream: a
    /// grandchild that inherited the pipe must not keep the caller waiting.
    fn finish(self) -> String {
        let _ = self.done.recv_timeout(Duration::from_millis(500));
        String::from_utf8_lossy(&self.buffer.lock()).into_owned()
    }
}

fn drain(pipe: Option<impl Read + Send + 'static>) -> Drain {
    let buffer = Arc::new(Mutex::new(Vec::new()));
    let (tx, done) = mpsc::channel();
    if let Some(mut pipe) = pipe {
        let buffer = Arc::clone(&buffer);
        thread::spawn(move || {
            let mut chunk = [0u8; 8192];
            loop {
                match pipe.read(&mut chunk) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => buffer.lock().extend_from_slice(&chunk[..n]),
                }
            }
            let _ = tx.send(());
        });
    }
    Drain { buffer, done }
}

/// Decodes a byte stream that arrives in arbitrary chunks into text without
/// tearing multi-byte characters apart.
#[derive(Debug, Default)]
pub(crate) struct Utf8Stream {
    pending: Vec<u8>,
}

impl Utf8Stream {
    /// Add `bytes` and return the text that is complete so far.
    pub(crate) fn push(&mut self, bytes: &[u8]) -> String {
        self.pending.extend_from_slice(bytes);
        let mut out = String::new();
        let mut rest: &[u8] = &self.pending;
        loop {
            match std::str::from_utf8(rest) {
                Ok(text) => {
                    out.push_str(text);
                    rest = &[];
                    break;
                }
                Err(error) => {
                    let (valid, after) = rest.split_at(error.valid_up_to());
                    // `valid` is valid UTF-8 by construction.
                    out.push_str(&String::from_utf8_lossy(valid));
                    match error.error_len() {
                        Some(len) => {
                            out.push('\u{fffd}');
                            rest = &after[len..];
                        }
                        // An incomplete character at the end: keep it for
                        // the next chunk.
                        None => {
                            rest = after;
                            break;
                        }
                    }
                }
            }
        }
        self.pending = rest.to_vec();
        out
    }

    /// The text for whatever is left when the stream ends.
    pub(crate) fn finish(&mut self) -> String {
        let rest = std::mem::take(&mut self.pending);
        String::from_utf8_lossy(&rest).into_owned()
    }
}

/// Splits streamed text into lines (without their terminators).
#[derive(Debug, Default)]
pub(crate) struct LineBuffer {
    partial: String,
}

impl LineBuffer {
    /// Add `text`; returns the lines it completed.
    pub(crate) fn push(&mut self, text: &str) -> Vec<String> {
        self.partial.push_str(text);
        let mut lines = Vec::new();
        while let Some(newline) = self.partial.find('\n') {
            let mut line: String = self.partial.drain(..=newline).collect();
            line.pop();
            if line.ends_with('\r') {
                line.pop();
            }
            lines.push(line);
        }
        lines
    }

    /// The unterminated last line, if any.
    pub(crate) fn finish(&mut self) -> Option<String> {
        let line = std::mem::take(&mut self.partial);
        (!line.is_empty()).then_some(line)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_are_normalised_lexically() {
        assert_eq!(normalize(Path::new("/a/./b/../c")), PathBuf::from("/a/c"));
        assert_eq!(normalize(Path::new("a/../../b")), PathBuf::from("../b"));
        assert_eq!(normalize(Path::new("./")), PathBuf::from("."));
        assert_eq!(normalize(Path::new("/../a")), PathBuf::from("/a"));
        assert_eq!(
            absolute(Path::new("sub/../x"), Path::new("/root")),
            PathBuf::from("/root/x")
        );
        assert_eq!(
            absolute(Path::new("/abs/x"), Path::new("/root")),
            PathBuf::from("/abs/x")
        );
    }

    #[test]
    fn relative_paths_use_forward_slashes() {
        let base = Path::new("/work/project");
        assert_eq!(
            rel_slash(&base.join("src").join("main.rs"), base).as_deref(),
            Some("src/main.rs")
        );
        assert_eq!(rel_slash(base, base).as_deref(), Some(""));
        assert_eq!(rel_slash(Path::new("/elsewhere/x"), base), None);
        assert_eq!(display_path(base, base), ".");
        assert_eq!(
            display_path(Path::new("/elsewhere/x"), base),
            "/elsewhere/x"
        );
        assert_eq!(arg_path(&base.join("a.py"), base), "a.py");
        assert_eq!(arg_path(Path::new("/elsewhere/a.py"), base), "/elsewhere/a.py");
    }

    #[cfg(unix)]
    #[test]
    fn containment_follows_symlinks() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real");
        std::fs::create_dir_all(real.join("src")).unwrap();
        std::fs::write(real.join("src/a.rs"), "").unwrap();
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        assert_eq!(
            rel_slash(&real.join("src/a.rs"), &link).as_deref(),
            Some("src/a.rs")
        );
        // A file that does not exist yet is located through its directory.
        assert_eq!(
            rel_slash(&real.join("src/new.rs"), &link).as_deref(),
            Some("src/new.rs")
        );
        assert!(same_path(&real, &link));
        assert!(!same_path(&real, dir.path()));
    }

    #[test]
    fn escape_sequences_are_removed() {
        assert_eq!(strip_ansi("plain"), "plain");
        assert_eq!(
            strip_ansi("\u{1b}[1m\u{1b}[32m   Compiling\u{1b}[0m x"),
            "   Compiling x"
        );
        assert_eq!(strip_ansi("a\u{1b}]0;title\u{7}b\u{1b}(Bc"), "abc");
        assert_eq!(strip_ansi("tail\u{1b}"), "tail");
    }

    #[test]
    fn long_text_is_capped_at_line_boundaries() {
        let text = "first line\nsecond line\nthird line\n";
        assert_eq!(cap_head(text, 100), text);
        assert_eq!(cap_head(text, 25), "first line\nsecond line\n… (output truncated)");
        assert_eq!(cap_tail(text, 100), text);
        assert_eq!(cap_tail(text, 14), "… (output truncated)\nthird line\n");
        // Never splits a character.
        assert!(cap_head("ééééé", 3).starts_with('é'));
        assert!(cap_tail("ééééé", 3).ends_with('é'));
    }

    #[test]
    fn streamed_bytes_decode_without_tearing_characters() {
        let mut stream = Utf8Stream::default();
        let bytes = "héllo ✓".as_bytes();
        let mut out = String::new();
        for chunk in bytes.chunks(1) {
            out.push_str(&stream.push(chunk));
        }
        out.push_str(&stream.finish());
        assert_eq!(out, "héllo ✓");

        let mut stream = Utf8Stream::default();
        assert_eq!(stream.push(b"a\xffb"), "a\u{fffd}b");
        assert_eq!(stream.push(b"\xe2\x9c"), "");
        assert_eq!(stream.finish(), "\u{fffd}");
    }

    #[test]
    fn lines_are_split_across_chunks() {
        let mut lines = LineBuffer::default();
        assert_eq!(lines.push("one\ntw"), vec!["one"]);
        assert_eq!(lines.push("o\r\nthree"), vec!["two"]);
        assert_eq!(lines.finish().as_deref(), Some("three"));
        assert_eq!(lines.finish(), None);
    }

    #[cfg(unix)]
    #[test]
    fn helper_processes_are_captured_and_time_out() {
        let mut command = quark_proc::command("sh");
        command.args(["-c", "echo out; echo err >&2; exit 3"]);
        let captured = run_capture(command, Duration::from_secs(10)).unwrap();
        assert!(!captured.success);
        assert_eq!(captured.stdout, "out\n");
        assert_eq!(captured.stderr, "err\n");

        let mut command = quark_proc::command("sh");
        command.args(["-c", "sleep 30"]);
        let started = Instant::now();
        assert!(run_capture(command, Duration::from_millis(150)).is_none());
        assert!(started.elapsed() < Duration::from_secs(10));

        assert!(
            run_capture(
                quark_proc::command("quark-no-such-program"),
                Duration::from_secs(1)
            )
            .is_none()
        );
    }

    #[test]
    fn text_files_are_read_leniently() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.txt");
        std::fs::write(&path, b"\xef\xbb\xbfone\r\ntwo\n").unwrap();
        assert_eq!(read_text(&path, 1024).as_deref(), Some("one\ntwo\n"));
        assert_eq!(read_text(&path, 3), None);
        assert_eq!(read_text(&dir.path().join("missing"), 1024), None);
        assert_eq!(read_text(dir.path(), 1024), None);
    }
}
