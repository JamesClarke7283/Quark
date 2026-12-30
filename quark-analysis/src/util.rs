// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! Helpers shared by every analyser: offset ↔ position conversion, identifier
//! scanning around a cursor, Markdown rendering and completion ranking.

use std::path::Path;

use quark_protocol::{
    FileEdits, Location, Pos, Range, TextEdit, WorkspaceEdit,
    lang::{CompletionItem, SymbolKind},
    text::LineIndex,
};

/// The name the completion popup shows as the producer of native items.
pub(crate) const COMPLETION_SOURCE: &str = "quark";

/// A document together with its line index.
///
/// Parsers report UTF-8 byte offsets while everything that leaves this crate
/// is a [`Pos`]; this is the one place where the two meet.
#[derive(Debug, Clone)]
pub(crate) struct Doc<'a> {
    pub text: &'a str,
    index: LineIndex,
}

impl<'a> Doc<'a> {
    pub fn new(text: &'a str) -> Self {
        Self {
            text,
            index: LineIndex::new(text),
        }
    }

    /// Position of byte `offset` (clamped, rounding down inside a character).
    pub fn pos(&self, offset: usize) -> Pos {
        self.index.pos_at(self.text, offset)
    }

    /// Byte offset of `pos` (clamped to the line and to the text).
    pub fn offset(&self, pos: Pos) -> usize {
        self.index.offset_at(self.text, pos)
    }

    /// The range covering bytes `start..end`.
    pub fn range(&self, start: usize, end: usize) -> Range {
        let end = end.max(start);
        Range::new(self.pos(start), self.pos(end))
    }

    /// Byte offsets covered by `range`.
    #[cfg(test)]
    pub fn byte_range(&self, range: Range) -> std::ops::Range<usize> {
        self.index.byte_range(self.text, range)
    }

    /// Like [`Doc::range`], but never empty: a zero-width range is widened to
    /// the character at that offset, to the one before it at the end of a
    /// line, or to the line break of an empty line.
    pub fn visible_range(&self, start: usize, end: usize) -> Range {
        let len = self.text.len();
        let start = floor_boundary(self.text, start.min(len));
        let end = floor_boundary(self.text, end.min(len)).max(start);
        let range = self.range(start, end);
        if !range.is_empty() {
            return range;
        }
        let at = range.start;
        let line = self.index.line_range(self.text, at.line);
        if start < line.end {
            // A character follows on the same line.
            return Range::new(at, Pos::new(at.line, at.col + 1));
        }
        if at.col > 0 {
            // End of a non-empty line: the last character.
            return Range::new(Pos::new(at.line, at.col - 1), at);
        }
        if at.line + 1 < self.index.line_count() {
            // An empty line: its line break.
            return Range::new(at, Pos::new(at.line + 1, 0));
        }
        if at.line > 0 {
            // The empty last line: the line break before it.
            let previous = self.index.line_range(self.text, at.line - 1);
            return Range::new(self.pos(previous.end), at);
        }
        // An empty document has nothing to point at; report its first cell.
        Range::new(Pos::ZERO, Pos::new(0, 1))
    }

    /// Byte range of the content of the line containing `offset`.
    pub fn line_range_at(&self, offset: usize) -> std::ops::Range<usize> {
        let line = self.index.line_of(offset.min(self.text.len()));
        self.index.line_range(self.text, line)
    }
}

/// The largest char boundary that is `<= offset`.
pub(crate) fn floor_boundary(text: &str, mut offset: usize) -> usize {
    offset = offset.min(text.len());
    while offset > 0 && !text.is_char_boundary(offset) {
        offset -= 1;
    }
    offset
}

/// Whether `c` can start an identifier in Python, JavaScript and TypeScript
/// (`$` is only legal in the latter two, where it matters).
pub(crate) fn is_ident_start(c: char, dollar: bool) -> bool {
    c == '_' || c.is_alphabetic() || (dollar && c == '$')
}

/// Whether `c` can continue an identifier.
pub(crate) fn is_ident_continue(c: char, dollar: bool) -> bool {
    c == '_' || c.is_alphanumeric() || (dollar && c == '$')
}

/// Whether `name` is a plain identifier.
pub(crate) fn is_identifier(name: &str, dollar: bool) -> bool {
    let mut chars = name.chars();
    match chars.next() {
        Some(first) if is_ident_start(first, dollar) => chars.all(|c| is_ident_continue(c, dollar)),
        _ => false,
    }
}

/// Byte offset at which the identifier ending at `offset` starts (`offset`
/// itself when no identifier character precedes it).
pub(crate) fn ident_start_before(text: &str, offset: usize, dollar: bool) -> usize {
    let offset = floor_boundary(text, offset);
    let mut start = offset;
    for (i, c) in text[..offset].char_indices().rev() {
        if is_ident_continue(c, dollar) {
            start = i;
        } else {
            break;
        }
    }
    // An identifier cannot start with a digit: `1abc` is not a word, but the
    // prefix of a completion may still be typed after a number (`x1`), which
    // the loop above already handles by scanning the whole run.
    start
}

/// Byte offset just past the identifier that covers or starts at `offset`.
pub(crate) fn ident_end_after(text: &str, offset: usize, dollar: bool) -> usize {
    let offset = floor_boundary(text, offset);
    let mut end = offset;
    for (i, c) in text[offset..].char_indices() {
        if is_ident_continue(c, dollar) {
            end = offset + i + c.len_utf8();
        } else {
            break;
        }
    }
    end
}

/// The identifier touching `offset`, as a byte range, if there is one.
pub(crate) fn ident_at(text: &str, offset: usize, dollar: bool) -> Option<(usize, usize)> {
    let start = ident_start_before(text, offset, dollar);
    let end = ident_end_after(text, offset, dollar);
    if start == end {
        return None;
    }
    let word = &text[start..end];
    let first = word.chars().next()?;
    is_ident_start(first, dollar).then_some((start, end))
}

/// How far back the textual scanners look. Expressions longer than this are
/// not worth guessing about.
const SCAN_LIMIT: usize = 4000;

fn is_ident_byte(b: u8, dollar: bool) -> bool {
    b == b'_' || b.is_ascii_alphanumeric() || b >= 0x80 || (dollar && b == b'$')
}

/// The offset before any whitespace (line breaks included) that ends at
/// `offset`.
fn skip_space_back(bytes: &[u8], mut offset: usize) -> usize {
    while offset > 0 && bytes[offset - 1].is_ascii_whitespace() {
        offset -= 1;
    }
    offset
}

/// The offset of the quote that opens the string literal closed by the quote
/// at `close`.
fn string_open(bytes: &[u8], close: usize, limit: usize) -> Option<usize> {
    let quote = *bytes.get(close)?;
    let escaped = |at: usize| {
        let mut backslashes = 0;
        let mut i = at;
        while i > 0 && bytes[i - 1] == b'\\' {
            backslashes += 1;
            i -= 1;
        }
        backslashes % 2 == 1
    };
    // Python's triple-quoted strings.
    if quote != b'`' && close >= 5 && bytes[close - 1] == quote && bytes[close - 2] == quote {
        let mut i = close - 2;
        while i >= 3 && i > limit {
            i -= 1;
            if bytes[i] == quote && bytes[i - 1] == quote && bytes[i - 2] == quote {
                return Some(i - 2);
            }
        }
        return None;
    }
    let mut i = close;
    while i > limit {
        i -= 1;
        let b = bytes[i];
        if b == quote && !escaped(i) {
            return Some(i);
        }
        if b == b'\n' && quote != b'`' {
            return None;
        }
    }
    None
}

/// The offset of the bracket that opens the group closed by the bracket at
/// `close`.
fn matching_open(bytes: &[u8], close: usize, limit: usize) -> Option<usize> {
    let mut depth = 1usize;
    let mut i = close;
    while i > limit {
        i -= 1;
        match bytes[i] {
            b')' | b']' | b'}' => depth += 1,
            b'(' | b'[' | b'{' => {
                depth -= 1;
                if depth == 0 {
                    return Some(i);
                }
            }
            b'"' | b'\'' | b'`' => i = string_open(bytes, i, limit)?,
            _ => {}
        }
    }
    None
}

/// The primary expression that ends at `end`: a name, an attribute chain, a
/// call, a subscript, a literal or a parenthesised expression — whatever a
/// member access or a call can directly follow (`a.b`, `f(x)[0].c`,
/// `"text"`, `[1, 2]`, `(a + b)`).
///
/// This works on text alone so that it gives the same answer in a document
/// that does not parse. `dollar` enables `$` in identifiers and `?.` chains.
pub(crate) fn primary_before(
    text: &str,
    end: usize,
    dollar: bool,
) -> Option<std::ops::Range<usize>> {
    let end = floor_boundary(text, end);
    let bytes = text.as_bytes();
    let limit = end.saturating_sub(SCAN_LIMIT);
    let continues =
        |b: u8| matches!(b, b')' | b']' | b'}' | b'"' | b'\'' | b'`') || is_ident_byte(b, dollar);
    let mut i = end;
    loop {
        if i == 0 || i <= limit {
            break;
        }
        match bytes[i - 1] {
            b')' | b']' | b'}' => {
                i = matching_open(bytes, i - 1, limit)?;
                // A call or subscript follows its callee directly.
                if i > 0 && continues(bytes[i - 1]) {
                    continue;
                }
                break;
            }
            b'"' | b'\'' | b'`' => {
                i = string_open(bytes, i - 1, limit)?;
                // String prefixes (`r"…"`, `b'…'`, `f"…"`).
                let mut prefix = i;
                while prefix > 0
                    && i - prefix < 3
                    && matches!(
                        bytes[prefix - 1].to_ascii_lowercase(),
                        b'r' | b'b' | b'f' | b'u' | b't'
                    )
                {
                    prefix -= 1;
                }
                if prefix == 0 || !is_ident_byte(bytes[prefix - 1], dollar) {
                    i = prefix;
                }
                break;
            }
            b if is_ident_byte(b, dollar) => {
                i = ident_start_before(text, i, dollar);
                let before = skip_space_back(bytes, i);
                if before == 0 || bytes[before - 1] != b'.' {
                    break;
                }
                let mut dot = before - 1;
                if dollar && dot > 0 && bytes[dot - 1] == b'?' {
                    dot -= 1;
                }
                if dot > 0 && bytes[dot - 1] == b'.' {
                    // `..`: a spread or an ellipsis, not a member access.
                    break;
                }
                let object = skip_space_back(bytes, dot);
                if object == 0 || !continues(bytes[object - 1]) {
                    break;
                }
                i = object;
            }
            _ => break,
        }
    }
    (i < end && text.is_char_boundary(i)).then_some(i..end)
}

/// The path of a document as it crosses the IPC bridge.
pub(crate) fn path_string(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

/// A location in `path`.
pub(crate) fn location(path: &Path, range: Range) -> Location {
    Location {
        path: path_string(path),
        range,
    }
}

/// A workspace edit that touches a single file. Edits are sorted and
/// overlapping ones are dropped so the result honours the protocol's
/// "never overlap" contract.
pub(crate) fn single_file_edit(path: &Path, mut edits: Vec<TextEdit>) -> WorkspaceEdit {
    edits.sort_by_key(|e| (e.range.start, e.range.end));
    let mut kept: Vec<TextEdit> = Vec::with_capacity(edits.len());
    for edit in edits {
        match kept.last() {
            Some(last) if edit.range.start < last.range.end => {}
            Some(last) if edit.range == last.range && edit.text == last.text => {}
            _ => kept.push(edit),
        }
    }
    WorkspaceEdit {
        files: vec![FileEdits {
            path: path_string(path),
            edits: kept,
        }],
        ops: Vec::new(),
    }
}

/// A fenced Markdown code block.
pub(crate) fn code_block(language: &str, code: &str) -> String {
    let fence = if code.contains("```") { "````" } else { "```" };
    format!("{fence}{language}\n{}\n{fence}", code.trim_end())
}

/// A hover body: a code block followed by documentation.
pub(crate) fn hover_markdown(language: &str, code: &str, doc: Option<&str>) -> String {
    let mut out = code_block(language, code);
    if let Some(doc) = doc.map(str::trim).filter(|d| !d.is_empty()) {
        out.push_str("\n\n");
        out.push_str(doc);
    }
    out
}

/// Remove the common leading indentation of a docstring's lines (the first
/// line is handled separately, as Python's `inspect.cleandoc` does) and trim
/// blank lines at both ends.
pub(crate) fn clean_doc(raw: &str) -> String {
    let mut lines: Vec<&str> = raw.lines().collect();
    let indent = lines
        .iter()
        .skip(1)
        .filter(|l| !l.trim().is_empty())
        .map(|l| l.len() - l.trim_start().len())
        .min()
        .unwrap_or(0);
    let mut out: Vec<String> = Vec::with_capacity(lines.len());
    for (i, line) in lines.drain(..).enumerate() {
        if i == 0 {
            out.push(line.trim().to_string());
        } else if line.len() >= indent && line.is_char_boundary(indent) {
            out.push(line[indent..].trim_end().to_string());
        } else {
            out.push(line.trim().to_string());
        }
    }
    while out.last().is_some_and(|l| l.is_empty()) {
        out.pop();
    }
    while out.first().is_some_and(|l| l.is_empty()) {
        out.remove(0);
    }
    out.join("\n")
}

/// Shorten `text` to at most `max` characters, ending with an ellipsis.
pub(crate) fn ellipsize(text: &str, max: usize) -> String {
    let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() <= max {
        return flat;
    }
    let mut out: String = flat.chars().take(max.saturating_sub(1)).collect();
    out.push('…');
    out
}

/// Collects completion items, dropping duplicates by label and assigning
/// sort keys by tier: items added to a lower tier rank first.
#[derive(Debug, Default)]
pub(crate) struct Completions {
    items: Vec<CompletionItem>,
    seen: std::collections::HashSet<String>,
}

impl Completions {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    /// Whether a name (rather than a snippet) with this label was added.
    pub fn has(&self, label: &str) -> bool {
        self.seen.contains(label)
    }

    /// Add `item` in `tier` as what `origin` has to offer under its label:
    /// several origins may offer the same label.
    pub fn push_from(&mut self, tier: u8, origin: &str, mut item: CompletionItem) {
        if !self
            .seen
            .insert(format!("{}\u{0}from {origin}", item.label))
        {
            return;
        }
        item.sort_text = Some(sort_key(tier, &item.label));
        item.source = COMPLETION_SOURCE.to_string();
        self.items.push(item);
    }

    /// Add `item` in `tier` unless an item with the same label exists.
    /// Returns whether it was added.
    pub fn push(&mut self, tier: u8, mut item: CompletionItem) -> bool {
        if item.label.is_empty() || !self.seen.insert(item.label.clone()) {
            return false;
        }
        if item.sort_text.is_none() {
            item.sort_text = Some(sort_key(tier, &item.label));
        }
        if item.source.is_empty() {
            item.source = COMPLETION_SOURCE.to_string();
        }
        self.items.push(item);
        true
    }

    /// Add a plain name.
    pub fn name(
        &mut self,
        tier: u8,
        label: &str,
        kind: SymbolKind,
        detail: Option<String>,
        documentation: Option<String>,
    ) -> bool {
        self.push(
            tier,
            CompletionItem {
                label: label.to_string(),
                kind: Some(kind),
                detail,
                documentation,
                ..CompletionItem::default()
            },
        )
    }

    /// Add a snippet that is offered next to the keyword it expands.
    pub fn snippet(&mut self, tier: u8, label: &str, detail: &str, body: &str) -> bool {
        // Snippets share the popup with the plain keyword of the same name,
        // so they are keyed separately from it.
        let key = format!("{label}\u{0}snippet");
        if !self.seen.insert(key) {
            return false;
        }
        self.items.push(CompletionItem {
            label: label.to_string(),
            kind: Some(SymbolKind::Snippet),
            detail: Some(detail.to_string()),
            insert_text: Some(body.to_string()),
            is_snippet: true,
            sort_text: Some(sort_key(tier, label)),
            filter_text: Some(label.to_string()),
            source: COMPLETION_SOURCE.to_string(),
            ..CompletionItem::default()
        });
        true
    }

    pub fn into_items(self) -> Vec<CompletionItem> {
        self.items
    }
}

/// Sort key that orders by tier first, then puts private (`_x`) and dunder
/// (`__x__`) names after public ones, then alphabetically ignoring case.
pub(crate) fn sort_key(tier: u8, label: &str) -> String {
    let privacy = if label.starts_with("__") {
        2
    } else if label.starts_with('_') {
        1
    } else {
        0
    };
    format!("{tier:02}{privacy}{}", label.to_lowercase())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn visible_ranges_are_never_empty() {
        let doc = Doc::new("ab\n\ncd");
        assert_eq!(doc.visible_range(0, 0), Range::on_line(0, 0, 1));
        assert_eq!(doc.visible_range(2, 2), Range::on_line(0, 1, 2));
        assert_eq!(
            doc.visible_range(3, 3),
            Range::new(Pos::new(1, 0), Pos::new(2, 0))
        );
        assert_eq!(doc.visible_range(6, 6), Range::on_line(2, 1, 2));
        assert_eq!(doc.visible_range(0, 2), Range::on_line(0, 0, 2));
        assert_eq!(doc.visible_range(99, 120), Range::on_line(2, 1, 2));

        let trailing = Doc::new("ab\n");
        assert_eq!(
            trailing.visible_range(3, 3),
            Range::new(Pos::new(0, 2), Pos::new(1, 0))
        );
        let empty = Doc::new("");
        assert!(!empty.visible_range(0, 0).is_empty());
    }

    #[test]
    fn identifiers_are_found_around_the_cursor() {
        let text = "foo.bar_baz(x1, $el)";
        assert_eq!(ident_at(text, 5, false), Some((4, 11)));
        assert_eq!(ident_at(text, 4, false), Some((4, 11)));
        assert_eq!(ident_at(text, 11, false), Some((4, 11)));
        assert_eq!(ident_at(text, 3, false), Some((0, 3)));
        assert_eq!(ident_at(text, 16, false), None);
        assert_eq!(ident_at(text, 17, true), Some((16, 19)));
        assert_eq!(ident_start_before(text, 7, false), 4);
        assert!(is_identifier("_private1", false));
        assert!(!is_identifier("1abc", false));
        assert!(!is_identifier("", false));
        assert!(is_identifier("$scope", true));
        assert!(!is_identifier("$scope", false));
    }

    #[test]
    fn primary_expressions_are_found_before_an_offset() {
        fn primary(text: &str) -> Option<&str> {
            primary_before(text, text.len(), true).map(|r| &text[r])
        }
        assert_eq!(primary("x = foo"), Some("foo"));
        assert_eq!(primary("x = foo.bar.baz"), Some("foo.bar.baz"));
        assert_eq!(
            primary("return self.items[0].name"),
            Some("self.items[0].name")
        );
        assert_eq!(primary("y = f(a, (b, c))[i]"), Some("f(a, (b, c))[i]"));
        assert_eq!(primary("print(\"a.b)\".upper()"), Some("\"a.b)\".upper()"));
        assert_eq!(primary("x = rb'raw'"), Some("rb'raw'"));
        assert_eq!(primary("crumb'raw'"), Some("'raw'"));
        assert_eq!(primary("z = [1, 2]"), Some("[1, 2]"));
        assert_eq!(primary("w = (a + b)"), Some("(a + b)"));
        assert_eq!(primary("a + b"), Some("b"));
        assert_eq!(primary("q = a?.b"), Some("a?.b"));
        assert_eq!(
            primary("fetch(url)\n  .then(r => r.json())\n  .then(show)"),
            Some("fetch(url)\n  .then(r => r.json())\n  .then(show)")
        );
        assert_eq!(primary("[...items"), Some("items"));
        assert_eq!(primary("s = \"\"\"doc\"\"\""), Some("\"\"\"doc\"\"\""));
        assert_eq!(primary("x = 1.5"), Some("1.5"));
        assert_eq!(primary("x = "), None);
        assert_eq!(primary("x = )"), None);
        assert_eq!(primary("x = 'unterminated"), Some("unterminated"));
        assert_eq!(primary(""), None);
        // Offsets inside multi-byte characters and unbalanced text are fine.
        assert_eq!(primary_before("é.x", 1, false), None);
        assert_eq!(primary("naïve.café"), Some("naïve.café"));
        assert_eq!(primary("]]]"), None);
    }

    #[test]
    fn docstrings_are_dedented() {
        let raw = "Summary line.\n\n        Details here.\n          indented more\n    ";
        assert_eq!(
            clean_doc(raw),
            "Summary line.\n\nDetails here.\n  indented more"
        );
        assert_eq!(clean_doc("\n  one\n  two\n"), "one\ntwo");
    }

    #[test]
    fn completions_rank_by_tier_and_drop_duplicates() {
        let mut list = Completions::new();
        assert!(list.name(2, "zeta", SymbolKind::Variable, None, None));
        assert!(list.name(1, "_hidden", SymbolKind::Variable, None, None));
        assert!(list.name(1, "alpha", SymbolKind::Function, None, None));
        assert!(!list.name(0, "alpha", SymbolKind::Variable, None, None));
        assert!(list.snippet(3, "alpha", "snippet", "alpha($0)"));
        let mut items = list.into_items();
        items.sort_by(|a, b| a.sort_text.cmp(&b.sort_text));
        let labels: Vec<_> = items.iter().map(|i| i.label.as_str()).collect();
        assert_eq!(labels, ["alpha", "_hidden", "zeta", "alpha"]);
        assert!(items.iter().all(|i| i.source == COMPLETION_SOURCE));
    }

    #[test]
    fn single_file_edits_never_overlap() {
        let edit = |a: u32, b: u32, t: &str| TextEdit {
            range: Range::on_line(0, a, b),
            text: t.to_string(),
        };
        let out = single_file_edit(
            Path::new("/x.py"),
            vec![edit(4, 6, "b"), edit(0, 2, "a"), edit(1, 3, "c")],
        );
        let ranges: Vec<_> = out.files[0].edits.iter().map(|e| e.range).collect();
        assert_eq!(ranges, [Range::on_line(0, 0, 2), Range::on_line(0, 4, 6)]);
    }
}
