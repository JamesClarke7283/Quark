// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! Line diffs between two texts: gutter markers and unified-diff hunks.
//!
//! Both sides are split into lines the way an editor counts them — a line ends
//! at `\n`, an optional `\r` before it belongs to the line ending, and a
//! trailing newline does not start another line. Two texts that differ only
//! in their line endings or in the final newline therefore compare equal,
//! which is what a gutter and a side-by-side view want: Quark's buffers always
//! use `\n`, whatever the file on disk or the blob in Git uses.

use std::{
    borrow::Cow,
    collections::HashMap,
    time::{Duration, Instant},
};

use quark_protocol::git::{DiffHunk, DiffLine, DiffLineKind, LineChange, LineChangeKind};
use similar::{Algorithm, DiffOp};

/// Files larger than this are treated as binary: no text is loaded and no
/// diff is computed for them.
pub(crate) const MAX_TEXT_BYTES: u64 = 4 * 1024 * 1024;

/// How long the diff algorithm may search for a minimal edit script before it
/// settles for a coarser one. Only pathological inputs get anywhere near it.
const DIFF_DEADLINE: Duration = Duration::from_millis(1500);

/// How many leading bytes are inspected for a NUL, as Git does, to tell
/// binary content from text.
const BINARY_SNIFF_BYTES: usize = 8000;

/// Gutter markers: how `current` differs from `base`.
///
/// Lines are zero-based and ranges half-open. Inserted lines are
/// [`Added`](LineChangeKind::Added), replaced lines
/// [`Modified`](LineChangeKind::Modified). Removed lines leave an empty
/// [`Deleted`](LineChangeKind::Deleted) range at the line before which they
/// stood; when they were removed from the end of the text the range sits on
/// the last line the editor shows.
pub fn diff_lines(base: &str, current: &str) -> Vec<LineChange> {
    let old: Vec<&str> = base.lines().collect();
    let new: Vec<&str> = current.lines().collect();
    // The editor shows one more (empty) line after a trailing newline, and one
    // line for an empty buffer, so that is the last index a marker may use.
    let last_editor_line = if current.is_empty() || current.ends_with('\n') {
        new.len()
    } else {
        new.len() - 1
    };
    line_ops(&old, &new)
        .into_iter()
        .filter_map(|op| match op {
            DiffOp::Equal { .. } => None,
            DiffOp::Insert {
                new_index, new_len, ..
            } => Some(LineChange {
                kind: LineChangeKind::Added,
                start: to_u32(new_index),
                end: to_u32(new_index + new_len),
            }),
            DiffOp::Delete { new_index, .. } => {
                let line = to_u32(new_index.min(last_editor_line));
                Some(LineChange {
                    kind: LineChangeKind::Deleted,
                    start: line,
                    end: line,
                })
            }
            DiffOp::Replace {
                new_index, new_len, ..
            } => Some(LineChange {
                kind: LineChangeKind::Modified,
                start: to_u32(new_index),
                end: to_u32(new_index + new_len),
            }),
        })
        .collect()
}

/// Structured hunks between two texts with `context` unchanged lines around
/// each change, as in a unified diff.
///
/// Every line carries its one-based number on the side(s) it exists on, and
/// its text without the line ending. Changes closer together than twice the
/// context share a hunk.
pub fn diff_texts(old: &str, new: &str, context: usize) -> Vec<DiffHunk> {
    let old_lines: Vec<&str> = old.lines().collect();
    let new_lines: Vec<&str> = new.lines().collect();
    let ops = line_ops(&old_lines, &new_lines);
    if ops.iter().all(|op| matches!(op, DiffOp::Equal { .. })) {
        return Vec::new();
    }
    similar::group_diff_ops(ops, context)
        .into_iter()
        .filter_map(|group| hunk(&group, &old_lines, &new_lines))
        .collect()
}

/// Total added and removed lines over `hunks`.
pub(crate) fn count_changes(hunks: &[DiffHunk]) -> (u32, u32) {
    let mut added = 0u32;
    let mut removed = 0u32;
    for line in hunks.iter().flat_map(|hunk| &hunk.lines) {
        match line.kind {
            DiffLineKind::Added => added = added.saturating_add(1),
            DiffLineKind::Removed => removed = removed.saturating_add(1),
            DiffLineKind::Context => {}
        }
    }
    (added, removed)
}

/// The edit script that turns `old` into `new`, line by line.
pub(crate) fn line_ops(old: &[&str], new: &[&str]) -> Vec<DiffOp> {
    // Comparing small integers is much cheaper than comparing lines over and
    // over, so every distinct line gets a number first.
    let mut ids: HashMap<&str, u32> = HashMap::with_capacity(old.len() + new.len());
    let mut intern = |line| {
        let next = to_u32(ids.len());
        *ids.entry(line).or_insert(next)
    };
    let old_ids: Vec<u32> = old.iter().map(|line| intern(line)).collect();
    let new_ids: Vec<u32> = new.iter().map(|line| intern(line)).collect();
    similar::capture_diff_slices_deadline(
        Algorithm::Myers,
        &old_ids,
        &new_ids,
        Some(Instant::now() + DIFF_DEADLINE),
    )
}

/// One hunk from a group of adjacent edit operations.
fn hunk(group: &[DiffOp], old_lines: &[&str], new_lines: &[&str]) -> Option<DiffHunk> {
    let (first, last) = (group.first()?, group.last()?);
    let old_range = first.old_range().start..last.old_range().end;
    let new_range = first.new_range().start..last.new_range().end;

    let mut lines = Vec::with_capacity(old_range.len().max(new_range.len()));
    let line = |kind, old: Option<usize>, new: Option<usize>, text: &str| DiffLine {
        kind,
        old_line: old.map(|index| to_u32(index + 1)),
        new_line: new.map(|index| to_u32(index + 1)),
        text: text.to_owned(),
    };
    for op in group {
        match *op {
            DiffOp::Equal {
                old_index,
                new_index,
                len,
            } => {
                for offset in 0..len {
                    let (old_at, new_at) = (old_index + offset, new_index + offset);
                    let text = new_lines.get(new_at).copied().unwrap_or_default();
                    lines.push(line(
                        DiffLineKind::Context,
                        Some(old_at),
                        Some(new_at),
                        text,
                    ));
                }
            }
            DiffOp::Delete { .. } | DiffOp::Insert { .. } | DiffOp::Replace { .. } => {
                for old_at in op.old_range() {
                    let text = old_lines.get(old_at).copied().unwrap_or_default();
                    lines.push(line(DiffLineKind::Removed, Some(old_at), None, text));
                }
                for new_at in op.new_range() {
                    let text = new_lines.get(new_at).copied().unwrap_or_default();
                    lines.push(line(DiffLineKind::Added, None, Some(new_at), text));
                }
            }
        }
    }

    // As in `diff -u`: a side without lines is addressed by the line before it.
    let start = |range: &std::ops::Range<usize>| {
        if range.is_empty() {
            to_u32(range.start)
        } else {
            to_u32(range.start + 1)
        }
    };
    let (old_start, old_len) = (start(&old_range), to_u32(old_range.len()));
    let (new_start, new_len) = (start(&new_range), to_u32(new_range.len()));
    Some(DiffHunk {
        old_start,
        old_lines: old_len,
        new_start,
        new_lines: new_len,
        header: format!("@@ -{old_start},{old_len} +{new_start},{new_len} @@"),
        lines,
    })
}

/// Line counts and indices are `u32` in the protocol; a text with more than
/// four billion lines cannot be loaded in the first place, so saturating is
/// only there to avoid a silent wrap.
fn to_u32(value: usize) -> u32 {
    u32::try_from(value).unwrap_or(u32::MAX)
}

/// Decode `bytes` as text for display: valid UTF-8 without NUL bytes near the
/// start, with `\r\n` folded to `\n`. `None` means "treat it as binary".
pub(crate) fn decode(bytes: Vec<u8>) -> Option<String> {
    if bytes.len() as u64 > MAX_TEXT_BYTES || looks_binary(&bytes) {
        return None;
    }
    let text = String::from_utf8(bytes).ok()?;
    Some(match normalize_newlines(&text) {
        Cow::Borrowed(_) => text,
        Cow::Owned(normalized) => normalized,
    })
}

/// Git's heuristic: content with a NUL byte in its first few kilobytes is not
/// text, even when it happens to be valid UTF-8.
fn looks_binary(bytes: &[u8]) -> bool {
    let head = bytes.get(..BINARY_SNIFF_BYTES).unwrap_or(bytes);
    head.contains(&0)
}

/// Fold `\r\n` line endings to `\n`.
pub(crate) fn normalize_newlines(text: &str) -> Cow<'_, str> {
    if text.contains("\r\n") {
        Cow::Owned(text.replace("\r\n", "\n"))
    } else {
        Cow::Borrowed(text)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn change(kind: LineChangeKind, start: u32, end: u32) -> LineChange {
        LineChange { kind, start, end }
    }

    #[test]
    fn identical_texts_have_no_changes() {
        assert!(diff_lines("a\nb\n", "a\nb\n").is_empty());
        assert!(diff_lines("", "").is_empty());
        assert!(diff_texts("a\nb\n", "a\nb\n", 3).is_empty());
    }

    #[test]
    fn line_endings_and_the_final_newline_do_not_count() {
        assert!(diff_lines("a\r\nb\r\n", "a\nb\n").is_empty());
        assert!(diff_lines("a\nb", "a\nb\n").is_empty());
        assert!(diff_texts("a\r\nb\r\n", "a\nb", 3).is_empty());
    }

    #[test]
    fn insertions_are_added_ranges() {
        use LineChangeKind::Added;
        assert_eq!(diff_lines("b\nc\n", "a\nb\nc\n"), [change(Added, 0, 1)]);
        assert_eq!(diff_lines("a\nd\n", "a\nb\nc\nd\n"), [change(Added, 1, 3)]);
        assert_eq!(diff_lines("a\nb\n", "a\nb\nc\n"), [change(Added, 2, 3)]);
        assert_eq!(diff_lines("a\nb\n", "a\nb\nc"), [change(Added, 2, 3)]);
        assert_eq!(diff_lines("", "a\nb\n"), [change(Added, 0, 2)]);
        // An added blank line is a line like any other.
        assert_eq!(diff_lines("a\nb\n", "a\nb\n\n"), [change(Added, 2, 3)]);
    }

    #[test]
    fn deletions_are_empty_ranges_where_the_text_stood() {
        use LineChangeKind::Deleted;
        // At the start: before the first remaining line.
        assert_eq!(diff_lines("a\nb\nc\n", "b\nc\n"), [change(Deleted, 0, 0)]);
        // In the middle: before the line that followed.
        assert_eq!(
            diff_lines("a\nb\nc\nd\n", "a\nd\n"),
            [change(Deleted, 1, 1)]
        );
        // At the end of a text with a trailing newline the editor still has
        // an empty last line to carry the marker.
        assert_eq!(diff_lines("a\nb\nc\n", "a\nb\n"), [change(Deleted, 2, 2)]);
        // Without one, the marker moves to the last line.
        assert_eq!(diff_lines("a\nb\nc", "a\nb"), [change(Deleted, 1, 1)]);
        // Everything removed: the single empty line of an empty buffer.
        assert_eq!(diff_lines("a\nb\n", ""), [change(Deleted, 0, 0)]);
    }

    #[test]
    fn replacements_are_modified_ranges() {
        use LineChangeKind::Modified;
        assert_eq!(
            diff_lines("a\nb\nc\n", "a\nB\nc\n"),
            [change(Modified, 1, 2)]
        );
        // Two lines replaced by three: all three are modified.
        assert_eq!(
            diff_lines("a\nb\nc\nd\n", "a\nX\nY\nZ\nd\n"),
            [change(Modified, 1, 4)]
        );
        // Three lines replaced by one.
        assert_eq!(
            diff_lines("a\nb\nc\nd\ne\n", "a\nX\ne\n"),
            [change(Modified, 1, 2)]
        );
    }

    #[test]
    fn mixed_edits_are_reported_in_order() {
        use LineChangeKind::{Added, Deleted, Modified};
        let base = "one\ntwo\nthree\nfour\nfive\nsix\nseven\neight\n";
        let current = "zero\none\ntwo\nTHREE\nfour\nsix\nseven\neight\nnine\n";
        assert_eq!(
            diff_lines(base, current),
            [
                change(Added, 0, 1),
                change(Modified, 3, 4),
                change(Deleted, 5, 5),
                change(Added, 8, 9),
            ]
        );
    }

    #[test]
    fn hunks_carry_context_line_numbers_and_a_header() {
        let old = "1\n2\n3\n4\n5\n6\n7\n8\n9\n10\n";
        let new = "1\n2\n3\n4\nfive\n6\n7\n8\n9\n10\n";
        let hunks = diff_texts(old, new, 3);
        assert_eq!(hunks.len(), 1);
        let hunk = &hunks[0];
        assert_eq!(hunk.header, "@@ -2,7 +2,7 @@");
        assert_eq!(
            (
                hunk.old_start,
                hunk.old_lines,
                hunk.new_start,
                hunk.new_lines
            ),
            (2, 7, 2, 7)
        );
        let rendered: Vec<(DiffLineKind, Option<u32>, Option<u32>, &str)> = hunk
            .lines
            .iter()
            .map(|l| (l.kind, l.old_line, l.new_line, l.text.as_str()))
            .collect();
        assert_eq!(
            rendered,
            [
                (DiffLineKind::Context, Some(2), Some(2), "2"),
                (DiffLineKind::Context, Some(3), Some(3), "3"),
                (DiffLineKind::Context, Some(4), Some(4), "4"),
                (DiffLineKind::Removed, Some(5), None, "5"),
                (DiffLineKind::Added, None, Some(5), "five"),
                (DiffLineKind::Context, Some(6), Some(6), "6"),
                (DiffLineKind::Context, Some(7), Some(7), "7"),
                (DiffLineKind::Context, Some(8), Some(8), "8"),
            ]
        );
        assert_eq!(count_changes(&hunks), (1, 1));
    }

    #[test]
    fn distant_changes_get_separate_hunks_and_near_ones_share_one() {
        let old: String = (1..=30).map(|n| format!("{n}\n")).collect();
        let far = old
            .replace("\n3\n", "\nthree\n")
            .replace("\n27\n", "\ntwenty-seven\n");
        let hunks = diff_texts(&old, &far, 3);
        assert_eq!(hunks.len(), 2);
        assert_eq!(hunks[0].header, "@@ -1,6 +1,6 @@");
        assert_eq!(hunks[1].header, "@@ -24,7 +24,7 @@");

        let near = old
            .replace("\n3\n", "\nthree\n")
            .replace("\n8\n", "\neight\n");
        let hunks = diff_texts(&old, &near, 3);
        assert_eq!(hunks.len(), 1);
        assert_eq!(hunks[0].header, "@@ -1,11 +1,11 @@");

        // Without context every change stands alone.
        assert_eq!(diff_texts(&old, &near, 0).len(), 2);
    }

    #[test]
    fn a_side_without_lines_is_addressed_by_the_line_before_it() {
        let added = diff_texts("", "a\nb\n", 3);
        assert_eq!(added.len(), 1);
        assert_eq!(added[0].header, "@@ -0,0 +1,2 @@");
        assert_eq!(count_changes(&added), (2, 0));
        assert!(added[0].lines.iter().all(|l| l.old_line.is_none()));

        let removed = diff_texts("a\nb\n", "", 3);
        assert_eq!(removed[0].header, "@@ -1,2 +0,0 @@");
        assert_eq!(count_changes(&removed), (0, 2));

        // A pure insertion without context sits after old line 2.
        let inserted = diff_texts("1\n2\n3\n", "1\n2\nnew\n3\n", 0);
        assert_eq!(inserted[0].header, "@@ -2,0 +3,1 @@");
    }

    #[test]
    fn lines_keep_their_text_without_the_line_ending() {
        let hunks = diff_texts("a\r\nb\r\n", "a\r\nc\r\n", 1);
        let texts: Vec<&str> = hunks[0].lines.iter().map(|l| l.text.as_str()).collect();
        assert_eq!(texts, ["a", "b", "c"]);
    }

    #[test]
    fn text_is_decoded_and_binary_content_is_refused() {
        assert_eq!(decode(b"a\r\nb\r\n".to_vec()).as_deref(), Some("a\nb\n"));
        assert_eq!(
            decode("héllo ✓\n".as_bytes().to_vec()).as_deref(),
            Some("héllo ✓\n")
        );
        assert_eq!(decode(Vec::new()).as_deref(), Some(""));
        assert!(decode(vec![0xff, 0xfe, 0x00]).is_none());
        assert!(decode(b"PNG\0\0data".to_vec()).is_none());
        assert!(decode(vec![b'a'; MAX_TEXT_BYTES as usize + 1]).is_none());
    }

    #[test]
    fn large_texts_diff_quickly() {
        let old: String = (0..40_000).map(|n| format!("line {n}\n")).collect();
        let new = old.replace("line 20000\n", "line twenty thousand\n") + "tail\n";
        let started = Instant::now();
        let changes = diff_lines(&old, &new);
        assert_eq!(
            changes,
            [
                change(LineChangeKind::Modified, 20_000, 20_001),
                change(LineChangeKind::Added, 40_000, 40_001),
            ]
        );
        assert!(started.elapsed() < Duration::from_secs(2));
    }
}
