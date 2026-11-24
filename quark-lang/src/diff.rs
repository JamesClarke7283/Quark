// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! Minimal text edits.
//!
//! Formatters like to answer with a whole new document. Replacing the whole
//! buffer would throw away the editor's cursors, selections and fine-grained
//! undo history, so the answer is diffed against the current text and only
//! the hunks that changed are returned.

use std::time::{Duration, Instant};

use quark_protocol::{Pos, Range, TextEdit, text::LineIndex};
use similar::{Algorithm, DiffOp, capture_diff_slices_deadline};

use crate::text::Text;

/// How long a single diff may search for the smallest edit script before
/// settling for a correct but larger one.
const DIFF_BUDGET: Duration = Duration::from_millis(750);

/// The edits that turn `old` into `new`: one per run of changed lines, each
/// narrowed to the characters that actually differ. Ranges refer to `old`,
/// are in document order and do not overlap.
///
/// Both texts are expected to use `\n` line endings, as everything Quark
/// keeps in memory does.
pub(crate) fn minimal_edits(old: &str, new: &str) -> Vec<TextEdit> {
    if old == new {
        return Vec::new();
    }
    let old_lines: Vec<&str> = old.split_inclusive('\n').collect();
    let new_lines: Vec<&str> = new.split_inclusive('\n').collect();
    let old_starts = line_offsets(&old_lines);
    let new_starts = line_offsets(&new_lines);
    // Patience diff anchors on lines that are unique on both sides, which
    // in source code keeps untouched lines out of the hunks around them.
    let ops = capture_diff_slices_deadline(
        Algorithm::Patience,
        &old_lines,
        &new_lines,
        Instant::now().checked_add(DIFF_BUDGET),
    );

    let index = LineIndex::new(old);
    let mut edits = Vec::new();
    for op in ops {
        if matches!(op, DiffOp::Equal { .. }) {
            continue;
        }
        let (old_range, new_range) = (op.old_range(), op.new_range());
        let removed = &old[old_starts[old_range.start]..old_starts[old_range.end]];
        let inserted = &new[new_starts[new_range.start]..new_starts[new_range.end]];
        let prefix = common_prefix(removed, inserted);
        let suffix = common_suffix(&removed[prefix..], &inserted[prefix..]);
        let start = old_starts[old_range.start] + prefix;
        let end = old_starts[old_range.end] - suffix;
        let text = &inserted[prefix..inserted.len() - suffix];
        if start == end && text.is_empty() {
            continue;
        }
        edits.push(TextEdit {
            range: Range::new(index.pos_at(old, start), index.pos_at(old, end)),
            text: text.to_owned(),
        });
    }
    edits
}

/// Narrow one edit of a formatter that replaced a block of lines wholesale:
/// the block is diffed against its replacement like a whole document would
/// be. Edits within a single line are returned as they are.
pub(crate) fn refine_edit(text: &Text, edit: TextEdit) -> Vec<TextEdit> {
    let range = text.clamp_range(edit.range);
    if range.start.line == range.end.line {
        return vec![TextEdit {
            range,
            text: edit.text,
        }];
    }
    let old = text.slice(range);
    minimal_edits(&old, &edit.text)
        .into_iter()
        .map(|mut hunk| {
            hunk.range.start = rebase(hunk.range.start, range.start);
            hunk.range.end = rebase(hunk.range.end, range.start);
            hunk
        })
        .collect()
}

/// `pos`, which is relative to a fragment starting at `origin`, as a
/// position in the whole document.
fn rebase(pos: Pos, origin: Pos) -> Pos {
    if pos.line == 0 {
        Pos::new(origin.line, origin.col + pos.col)
    } else {
        Pos::new(origin.line + pos.line, pos.col)
    }
}

/// Apply `edits` (ranges referring to `text`, not overlapping) and return
/// the result. Edits at the same position are applied in the order given.
pub(crate) fn apply_edits(text: &str, edits: &[TextEdit]) -> String {
    let index = LineIndex::new(text);
    let mut spans: Vec<(usize, usize, &str)> = edits
        .iter()
        .map(|edit| {
            let bytes = index.byte_range(text, edit.range);
            (bytes.start, bytes.end, edit.text.as_str())
        })
        .collect();
    // A stable sort keeps same-position insertions in their given order.
    spans.sort_by_key(|span| span.0);
    let mut out = String::with_capacity(text.len());
    let mut cursor = 0;
    for (start, end, replacement) in spans {
        // Overlapping edits are invalid; keep going without panicking.
        let start = start.max(cursor);
        let end = end.max(start);
        out.push_str(&text[cursor..start]);
        out.push_str(replacement);
        cursor = end;
    }
    out.push_str(&text[cursor..]);
    out
}

/// Byte offset at which each line starts, plus the total length.
fn line_offsets(lines: &[&str]) -> Vec<usize> {
    let mut offsets = Vec::with_capacity(lines.len() + 1);
    let mut at = 0;
    offsets.push(at);
    for line in lines {
        at += line.len();
        offsets.push(at);
    }
    offsets
}

/// Byte length of the longest common prefix that ends on a `char` boundary
/// of both strings.
fn common_prefix(a: &str, b: &str) -> usize {
    a.char_indices()
        .zip(b.chars())
        .find(|((_, x), y)| x != y)
        .map(|((at, _), _)| at)
        .unwrap_or_else(|| a.len().min(b.len()))
}

/// Byte length of the longest common suffix of both strings.
fn common_suffix(a: &str, b: &str) -> usize {
    a.chars()
        .rev()
        .zip(b.chars().rev())
        .take_while(|(x, y)| x == y)
        .map(|(x, _)| x.len_utf8())
        .sum()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn edit(sl: u32, sc: u32, el: u32, ec: u32, text: &str) -> TextEdit {
        TextEdit {
            range: Range::new(Pos::new(sl, sc), Pos::new(el, ec)),
            text: text.into(),
        }
    }

    /// Diff, check the edits reproduce `new`, and return them.
    fn diff(old: &str, new: &str) -> Vec<TextEdit> {
        let edits = minimal_edits(old, new);
        assert_eq!(apply_edits(old, &edits), new, "edits {edits:?}");
        for pair in edits.windows(2) {
            assert!(
                pair[0].range.end <= pair[1].range.start,
                "ordered: {edits:?}"
            );
        }
        edits
    }

    #[test]
    fn identical_texts_need_no_edit() {
        assert!(diff("fn main() {}\n", "fn main() {}\n").is_empty());
        assert!(diff("", "").is_empty());
    }

    #[test]
    fn a_changed_line_is_narrowed_to_the_changed_characters() {
        let edits = diff(
            "fn main() {\n    let x=1;\n}\n",
            "fn main() {\n    let x = 1;\n}\n",
        );
        // `x=1` became `x = 1`: the common prefix and suffix are kept, so a
        // cursor at the start of the line stays where it is.
        assert_eq!(edits, [edit(1, 9, 1, 10, " = ")]);
    }

    #[test]
    fn separate_hunks_stay_separate() {
        let old = "import b\nimport a\n\n\n\ndef f( x ):\n    return x\n\nprint( f(1) )\n";
        let new = "import a\nimport b\n\n\ndef f(x):\n    return x\n\n\nprint(f(1))\n";
        let edits = diff(old, new);
        assert!(edits.len() >= 3, "one edit per hunk: {edits:?}");
        // The untouched line in the middle is not part of any edit.
        assert!(edits.iter().all(|e| !e.text.contains("return x")));
        assert!(
            edits
                .iter()
                .all(|e| !(e.range.start.line <= 6 && e.range.end.line > 6))
        );
    }

    #[test]
    fn insertions_and_deletions_of_whole_lines() {
        assert_eq!(diff("a\nc\n", "a\nb\nc\n"), [edit(1, 0, 1, 0, "b\n")]);
        assert_eq!(diff("a\nb\nc\n", "a\nc\n"), [edit(1, 0, 2, 0, "")]);
        assert_eq!(diff("", "x\n"), [edit(0, 0, 0, 0, "x\n")]);
        assert_eq!(diff("x\n", ""), [edit(0, 0, 1, 0, "")]);
    }

    #[test]
    fn a_missing_final_newline_is_one_small_edit() {
        assert_eq!(diff("a\nb", "a\nb\n"), [edit(1, 1, 1, 1, "\n")]);
        assert_eq!(diff("a\nb\n\n\n", "a\nb\n"), [edit(2, 0, 4, 0, "")]);
        assert_eq!(diff("a\nb", "a\nb\nc\n"), [edit(1, 1, 1, 1, "\nc\n")]);
    }

    #[test]
    fn multibyte_text_is_addressed_in_chars() {
        let edits = diff("s = \"🌍é\"  \n", "s = \"🌍é\"\n");
        assert_eq!(edits, [edit(0, 8, 0, 10, "")]);
        let edits = diff("a = 'é'\nb=2\n", "a = 'ü'\nb = 2\n");
        assert_eq!(edits.len(), 1);
        assert_eq!(edits[0].range.start, Pos::new(0, 5));
    }

    #[test]
    fn stray_carriage_returns_do_not_panic() {
        // Texts in memory use `\n`; should a `\r\n` slip through, the result
        // is still a list of valid positions.
        let edits = minimal_edits("a\r\nb\n", "a\nb\nc\n");
        assert!(!edits.is_empty());
        assert!(edits.iter().all(|e| e.range.start <= e.range.end));
    }

    #[test]
    fn random_rewrites_round_trip() {
        let mut seed = 0x9e37_79b9_7f4a_7c15_u64;
        let mut next = move |bound: usize| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed % bound.max(1) as u64) as usize
        };
        let words = ["let", "x", "=", "1;", "é", "🌍", "  ", "}", "{", ""];
        let make = |lines: usize, next: &mut dyn FnMut(usize) -> usize| {
            let mut text = String::new();
            for _ in 0..lines {
                for _ in 0..next(4) {
                    text.push_str(words[next(words.len())]);
                    text.push(' ');
                }
                if next(8) != 0 {
                    text.push('\n');
                }
            }
            text
        };
        for _ in 0..300 {
            let old = make(next(12), &mut next);
            // Mutate a few lines to get realistic, mostly-equal inputs.
            let mut lines: Vec<String> = old.split_inclusive('\n').map(str::to_owned).collect();
            for _ in 0..next(4) {
                let at = next(lines.len() + 1);
                match next(3) {
                    0 if at < lines.len() => {
                        lines.remove(at);
                    }
                    1 => lines.insert(at.min(lines.len()), make(1, &mut next)),
                    _ if at < lines.len() => lines[at] = make(1, &mut next),
                    _ => {}
                }
            }
            let new: String = lines.concat();
            diff(&old, &new);
        }
    }

    #[test]
    fn a_block_replacement_is_refined_in_place() {
        let text = Text::new("keep\nfn f( ) {\n    1\n}\nkeep\n");
        // A formatter replaced lines 1..4 wholesale, starting mid-line.
        let whole = edit(1, 3, 4, 0, "f() {\n    1\n}\n");
        let refined = refine_edit(&text, whole.clone());
        assert_eq!(refined, [edit(1, 5, 1, 6, "")]);
        let original = text.to_string();
        assert_eq!(
            apply_edits(&original, &refined),
            apply_edits(&original, &[whole])
        );
        // Single-line edits pass through, clamped.
        let single = edit(0, 0, 0, 99, "kept");
        assert_eq!(refine_edit(&text, single), [edit(0, 0, 0, 4, "kept")]);
    }

    #[test]
    fn edits_apply_in_order_even_at_one_position() {
        let text = "ab\ncd\n";
        let edits = [
            edit(0, 1, 0, 1, "1"),
            edit(1, 0, 1, 2, "CD"),
            edit(0, 1, 0, 1, "2"),
        ];
        assert_eq!(apply_edits(text, &edits), "a12b\nCD\n");
        // Overlap is tolerated rather than a panic.
        let overlapping = [edit(0, 0, 1, 1, "X"), edit(0, 1, 0, 2, "Y")];
        assert_eq!(apply_edits(text, &overlapping), "XYd\n");
    }
}
