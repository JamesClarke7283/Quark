// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! Find and replace across the workspace, on ripgrep's engine: a parallel,
//! gitignore-aware walk feeding a line-oriented regex searcher.

use std::{
    fs,
    path::Path,
    sync::atomic::{AtomicBool, AtomicU32, Ordering},
    time::Instant,
};

use grep_matcher::{Captures as _, Matcher as _};
use grep_regex::{RegexMatcher, RegexMatcherBuilder};
use grep_searcher::{BinaryDetection, SearcherBuilder, sinks::UTF8};
use ignore::{WalkBuilder, WalkState, overrides::OverrideBuilder};
use parking_lot::Mutex;
use quark_protocol::{
    Error, Result,
    search::{ReplaceSummary, SearchFileResult, SearchMatch, SearchQuery, SearchResults},
};

use crate::{
    fs::atomic,
    natural, rules,
    util::{path_string, rel_slash},
};

/// Matches reported when the query does not set a limit.
const DEFAULT_MAX_RESULTS: u32 = 2_000;
/// Roughly how many characters of a line a preview shows.
const PREVIEW_CHARS: usize = 200;
/// Characters of context kept before the match when a long line is cut.
const PREVIEW_LEAD: usize = 40;
/// Files larger than this are not rewritten by replace.
const MAX_REPLACE_BYTES: u64 = 64 * 1024 * 1024;

fn matcher(query: &SearchQuery, whole_buffer: bool) -> Result<RegexMatcher> {
    if query.pattern.is_empty() {
        return Err(Error::invalid("Enter something to search for."));
    }
    let mut builder = RegexMatcherBuilder::new();
    builder
        .case_insensitive(!query.case_sensitive)
        .word(query.whole_word)
        .fixed_strings(!query.is_regex)
        .crlf(true)
        // Matches never span lines.
        .line_terminator(Some(b'\n'));
    if whole_buffer {
        builder.multi_line(true);
    }
    builder
        .build(&query.pattern)
        .map_err(|error| Error::invalid(format!("The search pattern is not valid: {error}")))
}

/// A glob as the user typed it, as gitignore-style patterns: a bare name
/// such as `src` or `*.rs` matches at any depth, and a directory matches
/// everything inside it.
fn expand(glob: &str) -> Vec<String> {
    let glob = glob.trim().trim_start_matches("./");
    if glob.is_empty() {
        return Vec::new();
    }
    let glob = glob.trim_end_matches('/');
    if glob.ends_with("/**") {
        vec![glob.to_owned()]
    } else if glob.contains('/') {
        // A pattern with a slash is relative to the root.
        vec![glob.to_owned(), format!("{glob}/**")]
    } else {
        vec![glob.to_owned(), format!("**/{glob}/**")]
    }
}

fn walker(root: &Path, query: &SearchQuery) -> Result<WalkBuilder> {
    let mut builder = rules::walk_builder(root);
    if query
        .include
        .iter()
        .chain(&query.exclude)
        .any(|glob| !glob.trim().is_empty())
    {
        let mut overrides = OverrideBuilder::new(root);
        let mut add = |pattern: String| {
            overrides.add(&pattern).map(|_| ()).map_err(|error| {
                Error::invalid(format!("“{pattern}” is not a valid file pattern: {error}"))
            })
        };
        for glob in &query.include {
            for pattern in expand(glob) {
                add(pattern)?;
            }
        }
        for glob in &query.exclude {
            for pattern in expand(glob) {
                add(format!("!{pattern}"))?;
            }
        }
        let overrides = overrides
            .build()
            .map_err(|error| Error::invalid(format!("The file patterns are not valid: {error}")))?;
        builder.overrides(overrides);
    }
    let threads = std::thread::available_parallelism().map_or(2, |count| count.get().min(8));
    builder.threads(threads);
    Ok(builder)
}

/// The matches of one line. `line` has no terminator.
fn line_matches(matcher: &RegexMatcher, line_number: u32, line: &str, out: &mut Vec<SearchMatch>) {
    let mut spans = Vec::new();
    let _ = matcher.find_iter(line.as_bytes(), |found| {
        if found.start() < found.end() {
            spans.push((found.start(), found.end()));
        }
        true
    });
    if spans.is_empty() {
        return;
    }
    let indent_chars = line.chars().take_while(|c| c.is_whitespace()).count();
    let total_chars = line.chars().count();
    for (start, end) in spans {
        let (Some(before), Some(matched)) = (line.get(..start), line.get(start..end)) else {
            continue;
        };
        let col_start = before.chars().count();
        let col_end = col_start + matched.chars().count();
        // The preview drops the indentation and, for long lines, shows a
        // window that begins a little before the match.
        let mut from = indent_chars.min(col_start);
        if total_chars - from > PREVIEW_CHARS && col_start > from + PREVIEW_LEAD {
            from = col_start - PREVIEW_LEAD;
        }
        let to = (from + PREVIEW_CHARS)
            .max(col_end.min(from + 2 * PREVIEW_CHARS))
            .min(total_chars);
        let preview: String = line.chars().skip(from).take(to - from).collect();
        out.push(SearchMatch {
            line: line_number,
            col_start: col_start as u32,
            col_end: col_end as u32,
            preview,
            preview_start: (col_start - from) as u32,
            preview_end: (col_end.min(to) - from) as u32,
        });
    }
}

/// Search the files below `root`.
///
/// Hidden files are searched, `.git` and ignored files are not, binary files
/// are skipped. Stops at `query.max_results` matches (2,000 when 0) and when
/// `cancel` is set.
pub fn search(root: &Path, query: &SearchQuery, cancel: &AtomicBool) -> Result<SearchResults> {
    let started = Instant::now();
    let matcher = matcher(query, false)?;
    let walker = walker(root, query)?;
    let limit = if query.max_results == 0 {
        DEFAULT_MAX_RESULTS
    } else {
        query.max_results
    };

    let files = Mutex::new(Vec::<SearchFileResult>::new());
    let found = AtomicU32::new(0);
    let truncated = AtomicBool::new(false);

    walker.build_parallel().run(|| {
        let matcher = matcher.clone();
        let mut searcher = SearcherBuilder::new()
            .binary_detection(BinaryDetection::quit(b'\x00'))
            .line_number(true)
            .build();
        let (files, found, truncated) = (&files, &found, &truncated);
        Box::new(move |entry| {
            if cancel.load(Ordering::Relaxed) || truncated.load(Ordering::Relaxed) {
                return WalkState::Quit;
            }
            let Ok(entry) = entry else {
                return WalkState::Continue;
            };
            if !entry.file_type().is_some_and(|kind| kind.is_file()) {
                return WalkState::Continue;
            }
            let mut matches = Vec::new();
            let searched = searcher.search_path(
                &matcher,
                entry.path(),
                UTF8(|number, line| {
                    let line = line.trim_end_matches(['\n', '\r']);
                    line_matches(
                        &matcher,
                        number.saturating_sub(1) as u32,
                        line,
                        &mut matches,
                    );
                    Ok(!cancel.load(Ordering::Relaxed) && (matches.len() as u32) < limit)
                }),
            );
            // Unreadable and non-UTF-8 files are simply not results.
            if searched.is_err() && matches.is_empty() {
                return WalkState::Continue;
            }
            if matches.is_empty() {
                return WalkState::Continue;
            }
            let count = matches.len() as u32;
            let rel_path =
                rel_slash(root, entry.path()).unwrap_or_else(|| path_string(entry.path()));
            files.lock().push(SearchFileResult {
                path: path_string(entry.path()),
                rel_path,
                matches,
            });
            if found.fetch_add(count, Ordering::Relaxed) + count >= limit {
                truncated.store(true, Ordering::Relaxed);
                return WalkState::Quit;
            }
            WalkState::Continue
        })
    });

    if cancel.load(Ordering::Relaxed) {
        return Err(Error::cancelled());
    }

    let mut files = files.into_inner();
    files.sort_by(|a, b| natural::cmp_paths(&a.rel_path, &b.rel_path));
    // Workers may overshoot the limit together: cut back to it.
    let mut total = 0u32;
    let mut truncated = truncated.into_inner();
    files.retain_mut(|file| {
        if total >= limit {
            truncated = true;
            return false;
        }
        let room = (limit - total) as usize;
        if file.matches.len() > room {
            file.matches.truncate(room);
            truncated = true;
        }
        total += file.matches.len() as u32;
        true
    });

    Ok(SearchResults {
        files,
        total_matches: total,
        truncated,
        elapsed_ms: started.elapsed().as_millis() as u32,
    })
}

/// Replace every match below `root`.
///
/// Each file is rewritten atomically and keeps its line endings and byte
/// order mark. For regular-expression queries `$1` and `${name}` in
/// `replacement` refer to capture groups. Files that are not UTF-8 are left
/// alone.
pub fn replace(
    root: &Path,
    query: &SearchQuery,
    replacement: &str,
    cancel: &AtomicBool,
) -> Result<ReplaceSummary> {
    let matcher = matcher(query, true)?;
    let mut walker = walker(root, query)?;
    walker.threads(1);
    let mut summary = ReplaceSummary {
        files_changed: 0,
        replacements: 0,
    };
    let mut captures = matcher
        .new_captures()
        .map_err(|error| Error::other(error.to_string()))?;

    for entry in walker.build().flatten() {
        if cancel.load(Ordering::Relaxed) {
            return Err(Error::cancelled());
        }
        if !entry.file_type().is_some_and(|kind| kind.is_file()) {
            continue;
        }
        let path = entry.path();
        if fs::metadata(path).map_or(true, |meta| meta.len() > MAX_REPLACE_BYTES) {
            continue;
        }
        let Ok(bytes) = fs::read(path) else { continue };
        if bytes.contains(&0) || std::str::from_utf8(&bytes).is_err() {
            continue;
        }
        let mut output = Vec::with_capacity(bytes.len());
        let mut count = 0u32;
        let replaced = matcher.replace_with_captures(
            &bytes,
            &mut captures,
            &mut output,
            |captures, output| {
                count += 1;
                if query.is_regex {
                    captures.interpolate(
                        |name| matcher.capture_index(name),
                        &bytes,
                        replacement.as_bytes(),
                        output,
                    );
                } else {
                    output.extend_from_slice(replacement.as_bytes());
                }
                true
            },
        );
        if replaced.is_err() || count == 0 || output == bytes {
            continue;
        }
        atomic::write(path, &output)
            .map_err(|error| crate::util::io_error("Could not write", path, &error))?;
        summary.files_changed += 1;
        summary.replacements += count;
    }
    Ok(summary)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn query(pattern: &str) -> SearchQuery {
        SearchQuery {
            pattern: pattern.to_owned(),
            case_sensitive: true,
            ..SearchQuery::default()
        }
    }

    fn tree() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join("src/nested")).unwrap();
        fs::create_dir_all(root.join("target")).unwrap();
        fs::create_dir_all(root.join(".git")).unwrap();
        fs::write(root.join(".gitignore"), "target/\n").unwrap();
        fs::write(
            root.join("src/main.rs"),
            "fn main() {\n    let total = add(1, 2); // add twice: add\n}\n",
        )
        .unwrap();
        fs::write(
            root.join("src/nested/lib.rs"),
            "pub fn add(a: i32, b: i32) -> i32 { a + b }\n",
        )
        .unwrap();
        fs::write(
            root.join("notes.md"),
            "Größe: we Add things.\r\nadd more\r\n",
        )
        .unwrap();
        fs::write(root.join("target/out.rs"), "fn add() {}\n").unwrap();
        fs::write(root.join(".git/config"), "add = here\n").unwrap();
        fs::write(root.join("blob.bin"), b"add\x00add").unwrap();
        dir
    }

    fn run(root: &Path, query: &SearchQuery) -> SearchResults {
        search(root, query, &AtomicBool::new(false)).unwrap()
    }

    #[test]
    fn literal_search_respects_ignore_rules_and_skips_binaries() {
        let dir = tree();
        let results = run(dir.path(), &query("add"));
        let paths: Vec<_> = results
            .files
            .iter()
            .map(|file| file.rel_path.as_str())
            .collect();
        assert_eq!(paths, ["notes.md", "src/main.rs", "src/nested/lib.rs"]);
        assert!(!results.truncated);
        // Several matches on one line are separate, in order.
        let main = &results.files[1];
        assert_eq!(main.matches.len(), 3);
        assert!(main.matches.iter().all(|found| found.line == 1));
        assert_eq!(main.matches[0].col_start, 16);
        assert_eq!(
            main.matches[0].preview,
            "let total = add(1, 2); // add twice: add"
        );
        assert_eq!(&main.matches[0].preview[12..15], "add");
        assert_eq!(
            (main.matches[0].preview_start, main.matches[0].preview_end),
            (12, 15)
        );
        assert_eq!(results.total_matches, 5);
    }

    #[test]
    fn case_word_and_regex_options() {
        let dir = tree();
        let mut q = query("add");
        q.case_sensitive = false;
        assert_eq!(run(dir.path(), &q).total_matches, 6, "also matches “Add”");

        let mut q = query("ad");
        q.whole_word = true;
        assert_eq!(run(dir.path(), &q).total_matches, 0);

        let mut q = query(r"fn (\w+)\(");
        q.is_regex = true;
        assert_eq!(run(dir.path(), &q).total_matches, 2);

        let mut q = query("(unclosed");
        q.is_regex = true;
        let error = search(dir.path(), &q, &AtomicBool::new(false)).unwrap_err();
        assert_eq!(error.kind, quark_protocol::ErrorKind::InvalidInput);
        // The same text is fine as a literal.
        assert_eq!(run(dir.path(), &query("(unclosed")).total_matches, 0);
    }

    #[test]
    fn columns_count_characters() {
        let dir = tree();
        let results = run(dir.path(), &query("we"));
        let found = &results.files[0].matches[0];
        assert_eq!((found.line, found.col_start, found.col_end), (0, 7, 9));
    }

    #[test]
    fn include_and_exclude_globs() {
        let dir = tree();
        let mut q = query("add");
        q.include = vec!["*.rs".into()];
        assert_eq!(run(dir.path(), &q).files.len(), 2);
        q.include = vec!["nested".into()];
        assert_eq!(run(dir.path(), &q).files.len(), 1);
        q.include = Vec::new();
        q.exclude = vec!["src".into()];
        assert_eq!(run(dir.path(), &q).files.len(), 1);
    }

    #[test]
    fn limits_and_cancellation() {
        let dir = tree();
        let mut q = query("add");
        q.max_results = 2;
        let results = run(dir.path(), &q);
        assert_eq!(results.total_matches, 2);
        assert!(results.truncated);

        let error = search(dir.path(), &query("add"), &AtomicBool::new(true)).unwrap_err();
        assert_eq!(error.kind, quark_protocol::ErrorKind::Cancelled);
    }

    #[test]
    fn long_lines_get_a_window_around_the_match() {
        let dir = tempfile::tempdir().unwrap();
        let line = format!("{}needle{}", "x".repeat(500), "y".repeat(500));
        fs::write(dir.path().join("long.txt"), &line).unwrap();
        let results = run(dir.path(), &query("needle"));
        let found = &results.files[0].matches[0];
        assert_eq!(found.col_start, 500);
        assert!(found.preview.chars().count() <= PREVIEW_CHARS);
        let marked: String = found
            .preview
            .chars()
            .skip(found.preview_start as usize)
            .take((found.preview_end - found.preview_start) as usize)
            .collect();
        assert_eq!(marked, "needle");
    }

    #[test]
    fn replace_literal_and_with_captures() {
        let dir = tree();
        let summary = replace(dir.path(), &query("add"), "sum", &AtomicBool::new(false)).unwrap();
        assert_eq!(
            summary,
            ReplaceSummary {
                files_changed: 3,
                replacements: 5
            }
        );
        assert_eq!(
            fs::read_to_string(dir.path().join("src/nested/lib.rs")).unwrap(),
            "pub fn sum(a: i32, b: i32) -> i32 { a + b }\n"
        );
        // Line endings survive, ignored and binary files are untouched.
        assert_eq!(
            fs::read(dir.path().join("notes.md")).unwrap(),
            "Größe: we Add things.\r\nsum more\r\n".as_bytes()
        );
        assert_eq!(
            fs::read_to_string(dir.path().join("target/out.rs")).unwrap(),
            "fn add() {}\n"
        );
        assert_eq!(
            fs::read(dir.path().join("blob.bin")).unwrap(),
            b"add\x00add"
        );

        let mut q = query(r"fn (\w+)\((?P<args>[^)]*)\)");
        q.is_regex = true;
        replace(
            dir.path(),
            &q,
            "fn ${1}_v2(${args})",
            &AtomicBool::new(false),
        )
        .unwrap();
        assert!(
            fs::read_to_string(dir.path().join("src/main.rs"))
                .unwrap()
                .starts_with("fn main_v2() {")
        );

        // A literal replacement is not interpolated.
        replace(dir.path(), &query("sum"), "$1", &AtomicBool::new(false)).unwrap();
        assert!(
            fs::read_to_string(dir.path().join("src/nested/lib.rs"))
                .unwrap()
                .contains("fn $1_v2(")
        );
    }
}
