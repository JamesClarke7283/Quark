// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! Completion for documents nothing else knows about: the words that are in
//! them already, the nearest first.

use std::collections::HashMap;

use quark_protocol::{
    Language, Pos,
    lang::{CompletionItem, CompletionList, SymbolKind},
};

use super::Snapshot;

/// Words shorter than this are typed faster than chosen.
const MIN_LENGTH: usize = 3;

/// Words offered at most, and lines looked at in each direction.
const MAX_WORDS: usize = 500;
const MAX_LINES: usize = 5_000;

/// Whether every completion of a document comes from code that understands
/// its language, so that having none to offer means something.
fn understood(language: Language, has_server: bool) -> bool {
    has_server || language == Language::Python || language.is_js_family()
}

/// `list`, or the words of the document when it is empty for want of
/// anything that knows the language. Prose is left alone: a list that pops
/// up at every word is no help in writing sentences.
pub(crate) fn or_words(
    list: CompletionList,
    doc: &Snapshot,
    pos: Pos,
    has_server: bool,
) -> CompletionList {
    if !list.items.is_empty()
        || understood(doc.language, has_server)
        || matches!(doc.language, Language::Markdown | Language::PlainText)
    {
        return list;
    }
    CompletionList {
        items: words(&doc.text.to_string(), pos),
        // A server that is still starting will know better in a moment.
        incomplete: list.incomplete || matches!(doc.language, Language::Rust | Language::Go),
    }
}

fn is_word(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// The words of `text`, those closest to `pos` first, for completing the
/// word that ends there. None when no word does.
fn words(text: &str, pos: Pos) -> Vec<CompletionItem> {
    let lines: Vec<&str> = text.split('\n').collect();
    let at = pos.line as usize;
    let Some(line) = lines.get(at) else {
        return Vec::new();
    };
    let before: String = line.chars().take(pos.col as usize).collect();
    let typed = before.rsplit(|c| !is_word(c)).next().unwrap_or("");
    if !typed.starts_with(|c: char| c.is_alphabetic() || c == '_') {
        return Vec::new();
    }
    // The word at the cursor, whose own letters are no suggestion for it.
    let rest: String = line
        .chars()
        .skip(pos.col as usize)
        .take_while(|c| is_word(*c))
        .collect();
    let own = format!("{typed}{rest}");
    let first = typed.chars().next().map(|c| c.to_ascii_lowercase());

    let mut nearest: HashMap<&str, usize> = HashMap::new();
    let mut own_seen = 0usize;
    let from = at.saturating_sub(MAX_LINES);
    for (index, line) in lines.iter().enumerate().skip(from).take(2 * MAX_LINES) {
        let distance = index.abs_diff(at);
        for word in line.split(|c| !is_word(c)) {
            if word.len() < MIN_LENGTH
                || word.starts_with(|c: char| c.is_numeric())
                || word.chars().next().map(|c| c.to_ascii_lowercase()) != first
            {
                continue;
            }
            if word == own {
                own_seen += 1;
                if own_seen == 1 {
                    continue;
                }
            }
            let known = nearest.entry(word).or_insert(distance);
            *known = (*known).min(distance);
        }
    }
    let mut found: Vec<(usize, &str)> = nearest
        .into_iter()
        .map(|(word, distance)| (distance, word))
        .collect();
    found.sort_unstable();
    found
        .into_iter()
        .take(MAX_WORDS)
        .enumerate()
        .map(|(rank, (_, word))| CompletionItem {
            label: word.to_owned(),
            kind: Some(SymbolKind::Text),
            sort_text: Some(format!("{rank:05}")),
            source: "words".to_owned(),
            ..CompletionItem::default()
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn labels(text: &str, line: u32, col: u32) -> Vec<String> {
        words(text, Pos::new(line, col))
            .into_iter()
            .map(|item| item.label)
            .collect()
    }

    #[test]
    fn the_nearest_words_come_first() {
        let text = "int counter = 0;\nint count_all(void);\nCOUNT it\nco\n";
        assert_eq!(labels(text, 3, 2), ["COUNT", "count_all", "counter"]);
    }

    #[test]
    fn the_word_being_typed_is_not_offered_for_itself() {
        assert_eq!(labels("alpha\nalp", 1, 3), ["alpha"]);
        assert_eq!(labels("alpha", 0, 3), Vec::<String>::new());
        assert_eq!(labels("alpha alpha", 0, 3), ["alpha"]);
    }

    #[test]
    fn nothing_is_offered_away_from_a_word() {
        assert_eq!(labels("alpha = ", 0, 8), Vec::<String>::new());
        assert_eq!(labels("alpha 12", 0, 8), Vec::<String>::new());
        assert_eq!(labels("alpha", 7, 0), Vec::<String>::new());
    }
}
