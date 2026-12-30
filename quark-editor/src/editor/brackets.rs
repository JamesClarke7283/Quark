// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! Bracket matching.
//!
//! Matching is purely textual: brackets inside strings and comments count
//! like any other, because the model knows nothing about tokens.

use quark_protocol::Pos;

use super::Editor;

/// How far, in chars, a search for a partner bracket goes before giving up.
const SEARCH_LIMIT: usize = 50_000;

impl Editor {
    /// The pair `c` belongs to, and whether `c` is its opening half.
    fn bracket_kind(&self, c: char) -> Option<(char, char, bool)> {
        self.language.brackets.iter().find_map(|&(open, close)| {
            if open == close {
                None
            } else if c == open {
                Some((open, close, true))
            } else if c == close {
                Some((open, close, false))
            } else {
                None
            }
        })
    }

    /// The opening bracket that a `close` at `offset` pairs with: the nearest
    /// `open` in front of `offset` that is not closed before it.
    pub(super) fn opener_before(&self, offset: usize, open: char, close: char) -> Option<usize> {
        let mut chars = self.buf.chars_at(offset);
        let mut at = offset.min(self.buf.len_chars());
        let mut depth = 0usize;
        for _ in 0..SEARCH_LIMIT {
            let c = chars.prev()?;
            at -= 1;
            if c == close {
                depth += 1;
            } else if c == open {
                if depth == 0 {
                    return Some(at);
                }
                depth -= 1;
            }
        }
        None
    }

    /// The closing bracket that an `open` just in front of `offset` pairs
    /// with: the nearest `close` at or behind `offset` that does not close a
    /// later `open`.
    fn closer_after(&self, offset: usize, open: char, close: char) -> Option<usize> {
        let mut depth = 0usize;
        for (i, c) in self.buf.chars_at(offset).take(SEARCH_LIMIT).enumerate() {
            if c == open {
                depth += 1;
            } else if c == close {
                if depth == 0 {
                    return Some(offset + i);
                }
                depth -= 1;
            }
        }
        None
    }

    /// Offset of the partner of the bracket at `offset`, honouring nesting.
    fn partner_of(&self, offset: usize) -> Option<usize> {
        let (open, close, opens) = self.bracket_kind(self.buf.char_at(offset)?)?;
        if opens {
            self.closer_after(offset + 1, open, close)
        } else {
            self.opener_before(offset, open, close)
        }
    }

    /// The bracket touching `offset` and its partner. The bracket to the
    /// right of the caret is tried first, then the one to its left.
    fn bracket_pair_at(&self, offset: usize) -> Option<(usize, usize)> {
        [Some(offset), offset.checked_sub(1)]
            .into_iter()
            .flatten()
            .find_map(|bracket| Some((bracket, self.partner_of(bracket)?)))
    }

    /// The innermost balanced bracket pair around `offset`.
    pub(super) fn enclosing_brackets(&self, offset: usize) -> Option<(usize, usize)> {
        let brackets = self.language.brackets;
        let mut depth = vec![0usize; brackets.len()];
        let mut chars = self.buf.chars_at(offset);
        let mut at = offset.min(self.buf.len_chars());
        for _ in 0..SEARCH_LIMIT {
            let c = chars.prev()?;
            at -= 1;
            for (i, &(open, close)) in brackets.iter().enumerate() {
                if open == close {
                    continue;
                }
                if c == close {
                    depth[i] += 1;
                } else if c == open {
                    if depth[i] > 0 {
                        depth[i] -= 1;
                    } else if let Some(partner) = self.closer_after(offset, open, close) {
                        return Some((at, partner));
                    }
                    // An opener that is never closed encloses nothing.
                }
            }
        }
        None
    }

    /// Where "go to bracket" takes a caret at `head`.
    ///
    /// Next to a bracket: just in front of its partner. When extending a
    /// selection instead, far enough to cover both brackets if the caret
    /// started outside the pair, and only what is between them otherwise.
    /// Away from any bracket: in front of the closing bracket of the
    /// enclosing pair.
    pub(super) fn bracket_jump(&self, head: usize, extend: bool) -> Option<usize> {
        let Some((bracket, partner)) = self.bracket_pair_at(head) else {
            return self.enclosing_brackets(head).map(|(_, close)| close);
        };
        if !extend {
            return Some(partner);
        }
        let forward = partner > bracket;
        let outside = if forward {
            head == bracket
        } else {
            head == bracket + 1
        };
        Some(if forward == outside {
            partner + 1
        } else {
            partner
        })
    }

    /// The bracket adjacent to the primary caret and its partner, honouring
    /// nesting; `None` when there is no bracket there, when it is unbalanced
    /// or when its partner is more than about 50,000 chars away.
    ///
    /// The first position is that of the adjacent bracket, the second that of
    /// its partner; each is the position just in front of the bracket
    /// character.
    pub fn matching_brackets(&self) -> Option<(Pos, Pos)> {
        let head = self.buf.offset(self.primary().head);
        let (bracket, partner) = self.bracket_pair_at(head)?;
        Some((self.buf.pos(bracket), self.buf.pos(partner)))
    }
}
