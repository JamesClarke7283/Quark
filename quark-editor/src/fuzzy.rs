// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! Matching what was typed against the names in a completion list.
//!
//! The letters typed have to occur in the name in order. Where they do
//! decides how good the match is: at the start of the name, at the start of
//! the words in it (`gtd` for `go_to_definition`, `hm` for `HashMap`), next
//! to one another. A name in which they are merely strewn about is no match
//! at all unless the first one begins a word.

/// How well a name matches, and which of its characters did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Match {
    /// Higher is better. Only comparable between matches of the same typed
    /// text.
    pub score: i32,
    /// The characters of the name that matched, in order (`char` indices).
    pub positions: Vec<u32>,
}

/// Names and typed texts are looked at up to these lengths.
const MAX_NAME: usize = 128;
const MAX_TYPED: usize = 48;

const LETTER: i32 = 16;
/// The letter begins a word of the name.
const BEGINS_WORD: i32 = 14;
/// The letter follows the one matched before it.
const ADJACENT: i32 = 12;
/// What skipping letters costs, however many.
const SKIPPED: i32 = 6;
/// The letter has the case it was typed in.
const SAME_CASE: i32 = 1;
/// The letter is neither: it was found somewhere inside a word.
const STREWN: i32 = -14;
/// The name starts with what was typed.
const PREFIX: i32 = 40;
/// The name is what was typed.
const WHOLE: i32 = 60;

/// Marks a state that cannot be reached.
const NEVER: i32 = i32::MIN / 2;

fn fold(c: char) -> char {
    c.to_lowercase().next().unwrap_or(c)
}

/// Whether a word of the name begins at `at`: after a separator, at a
/// capital after a small letter, at the last capital of a run (`HTTPServer`)
/// and at the first digit of a number.
fn begins_word(name: &[char], at: usize) -> bool {
    let Some(&c) = name.get(at) else {
        return false;
    };
    let Some(&before) = at.checked_sub(1).and_then(|at| name.get(at)) else {
        return true;
    };
    if !c.is_alphanumeric() {
        return false;
    }
    !before.is_alphanumeric()
        || c.is_uppercase()
            && (!before.is_uppercase() || name.get(at + 1).is_some_and(|next| next.is_lowercase()))
        || c.is_numeric() && !before.is_numeric()
}

/// Match `typed` against `name`; `None` when it does not match. Everything
/// matches when nothing was typed.
pub fn fuzzy_match(name: &str, typed: &str) -> Option<Match> {
    if typed.is_empty() {
        return Some(Match {
            score: 0,
            positions: Vec::new(),
        });
    }
    let name: Vec<char> = name.chars().take(MAX_NAME).collect();
    let typed: Vec<char> = typed.chars().take(MAX_TYPED).collect();
    let folded: Vec<char> = name.iter().copied().map(fold).collect();
    let wanted: Vec<char> = typed.iter().copied().map(fold).collect();

    // Most names do not match: find that out cheaply.
    let mut rest = folded.iter();
    if !wanted.iter().all(|c| rest.any(|letter| letter == c)) {
        return None;
    }

    let width = name.len();
    // `best[i * width + j]`: the best score with typed letter `i` matched to
    // letter `j` of the name; `from` says where letter `i - 1` was then.
    let mut best = vec![NEVER; wanted.len() * width];
    let mut from = vec![usize::MAX; wanted.len() * width];
    // Letters typed in one piece may be found inside a word as well:
    // `size` in `resize`.
    let in_one_piece = |at: usize| {
        wanted.len() >= 3
            && folded
                .get(at..at + wanted.len())
                .is_some_and(|piece| piece == wanted)
    };
    for (i, &c) in wanted.iter().enumerate() {
        // The best way to have matched the letters before, up to `j - 2`.
        let mut earlier = (NEVER, usize::MAX);
        for j in i..width {
            if i > 0 && j >= 2 {
                let score = best[(i - 1) * width + j - 2];
                if score > earlier.0 {
                    earlier = (score, j - 2);
                }
            }
            if folded[j] != c {
                continue;
            }
            let begins = begins_word(&name, j);
            let base = LETTER + if name[j] == typed[i] { SAME_CASE } else { 0 };
            let (score, previous) = if i == 0 {
                let place = if begins {
                    BEGINS_WORD
                } else if in_one_piece(j) {
                    0
                } else {
                    continue;
                };
                // The nearer to the start the better, up to a point.
                (base + place - (j.min(9) / 3) as i32, usize::MAX)
            } else {
                let adjacent = match j.checked_sub(1).map(|at| best[(i - 1) * width + at]) {
                    Some(score) if score > NEVER => score + ADJACENT,
                    _ => NEVER,
                };
                let apart = if earlier.0 > NEVER {
                    earlier.0
                        + if begins {
                            BEGINS_WORD - SKIPPED
                        } else {
                            STREWN
                        }
                } else {
                    NEVER
                };
                if adjacent == NEVER && apart == NEVER {
                    continue;
                }
                if adjacent >= apart {
                    (base + adjacent, j - 1)
                } else {
                    (base + apart, earlier.1)
                }
            };
            best[i * width + j] = score;
            from[i * width + j] = previous;
        }
    }

    let last = wanted.len() - 1;
    let (mut at, mut score) = (0..width)
        .map(|j| (j, best[last * width + j]))
        .filter(|(_, score)| *score > NEVER)
        // The earliest of equally good ones.
        .fold(
            None,
            |chosen: Option<(usize, i32)>, (j, score)| match chosen {
                Some((_, known)) if known >= score => chosen,
                _ => Some((j, score)),
            },
        )?;
    let mut positions = vec![at as u32];
    for i in (1..=last).rev() {
        at = from[i * width + at];
        positions.push(at as u32);
    }
    positions.reverse();

    if folded.starts_with(&wanted) {
        score += PREFIX;
        if folded.len() == wanted.len() {
            score += WHOLE;
        }
        // However good the rest of the name may look: it was typed from
        // the start.
        positions = (0..wanted.len() as u32).collect();
    }
    Some(Match { score, positions })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn positions(name: &str, typed: &str) -> Option<Vec<u32>> {
        fuzzy_match(name, typed).map(|found| found.positions)
    }

    /// The names that match, best first.
    fn ranked<'a>(typed: &str, names: &[&'a str]) -> Vec<&'a str> {
        let mut found: Vec<(i32, &str)> = names
            .iter()
            .filter_map(|name| Some((fuzzy_match(name, typed)?.score, *name)))
            .collect();
        found.sort_by_key(|(score, _)| std::cmp::Reverse(*score));
        found.into_iter().map(|(_, name)| name).collect()
    }

    #[test]
    fn letters_match_at_the_start_of_words() {
        assert_eq!(positions("go_to_definition", "gtd"), Some(vec![0, 3, 6]));
        assert_eq!(positions("HashMap", "hm"), Some(vec![0, 4]));
        assert_eq!(positions("HTTPServer", "hs"), Some(vec![0, 4]));
        assert_eq!(positions("to_string", "tostr"), Some(vec![0, 1, 3, 4, 5]));
        assert_eq!(positions("from_utf8", "f8"), Some(vec![0, 8]));
    }

    #[test]
    fn letters_strewn_about_do_not_match() {
        assert_eq!(positions("resize", "sz"), None);
        assert_eq!(positions("abstract", "bst"), Some(vec![1, 2, 3]));
        assert_eq!(positions("abstract", "bat"), None);
        assert_eq!(positions("print", "prinz"), None);
        assert_eq!(positions("", "a"), None);
        assert_eq!(positions("anything", ""), Some(vec![]));
        // The first letter begins a word: a match, if not a good one.
        assert_eq!(positions("to_string", "tsg"), Some(vec![0, 3, 8]));
    }

    #[test]
    fn better_matches_rank_higher() {
        assert_eq!(
            ranked("in", &["min", "is_none", "Into", "in", "insert"]),
            ["in", "insert", "Into", "is_none"]
        );
        assert_eq!(
            ranked("push", &["extend_push", "push_str", "push", "PushError"]),
            ["push", "push_str", "PushError", "extend_push"]
        );
        assert_eq!(
            ranked("len", &["is_empty_len", "le_ne", "len"]),
            ["len", "is_empty_len", "le_ne"]
        );
        // Names that start alike are equally good: whoever made the list
        // knows better which is meant.
        let score = |name: &str| fuzzy_match(name, "ite").unwrap().score;
        assert_eq!(score("iter"), score("iter_mut"));
    }

    #[test]
    fn any_text_can_be_matched() {
        assert_eq!(positions("größe", "grö"), Some(vec![0, 1, 2]));
        assert_eq!(positions("İstanbul", "i"), Some(vec![0]));
        let long = "x".repeat(400);
        assert!(fuzzy_match(&long, &long).is_some());
        assert!(fuzzy_match(&long, "xx").is_some());
    }
}
