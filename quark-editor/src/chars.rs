// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! Character classes: what counts as a word for movement, selection, whole
//! word search and undo grouping.

/// The three kinds of text that word-wise commands tell apart.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum CharClass {
    /// Spaces, tabs and other white space.
    Space,
    /// Letters, digits and the underscore.
    Word,
    /// Everything else: punctuation, symbols, emoji.
    Punct,
}

/// True for the characters identifiers are made of.
pub(crate) fn is_word_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// The class of one character.
pub(crate) fn char_class(c: char) -> CharClass {
    if c.is_whitespace() {
        CharClass::Space
    } else if is_word_char(c) {
        CharClass::Word
    } else {
        CharClass::Punct
    }
}

/// True for the white space that makes up indentation.
pub(crate) fn is_blank(c: char) -> bool {
    c == ' ' || c == '\t'
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classes_cover_unicode() {
        assert_eq!(char_class('a'), CharClass::Word);
        assert_eq!(char_class('_'), CharClass::Word);
        assert_eq!(char_class('9'), CharClass::Word);
        assert_eq!(char_class('é'), CharClass::Word);
        assert_eq!(char_class('日'), CharClass::Word);
        assert_eq!(char_class(' '), CharClass::Space);
        assert_eq!(char_class('\t'), CharClass::Space);
        assert_eq!(char_class('\u{a0}'), CharClass::Space);
        assert_eq!(char_class('-'), CharClass::Punct);
        assert_eq!(char_class('('), CharClass::Punct);
        assert_eq!(char_class('👍'), CharClass::Punct);
        assert!(is_blank('\t') && is_blank(' ') && !is_blank('\u{a0}'));
    }
}
