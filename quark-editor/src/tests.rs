// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! Behaviour tests for the editing model.
//!
//! Editor states are written in a small notation: `^` is a caret, `«…^` a
//! selection whose head is at the end, `^…»` one whose head is at the start.
//! Several markers make several cursors.
//!
//! Every operation in every test also checks the change contract: the
//! returned changes, replayed in order on a copy of the previous text, must
//! give the editor's text.

use quark_protocol::{Pos, Range, TextEdit, lang::DocChange, text::LineIndex};

use crate::{Command, EditOptions, Editor, FindQuery, Granularity, Language, Selection, config};

/// An editor with a shadow copy of its text kept in step through the
/// change lists it returns.
struct Harness {
    editor: Editor,
    shadow: String,
}

fn parse(notation: &str) -> (String, Vec<Selection>) {
    let mut text = String::new();
    let mut selections = Vec::new();
    let mut pos = Pos::ZERO;
    let mut anchor: Option<Pos> = None;
    let mut pending_head: Option<Pos> = None;
    for c in notation.chars() {
        match c {
            '«' => anchor = Some(pos),
            '^' => match anchor.take() {
                Some(anchor) => selections.push(Selection::new(anchor, pos)),
                None => {
                    if let Some(head) = pending_head.take() {
                        selections.push(Selection::caret(head));
                    }
                    pending_head = Some(pos);
                }
            },
            '»' => {
                let head = pending_head.take().expect("» needs a ^ before it");
                selections.push(Selection::new(pos, head));
            }
            '\n' => {
                text.push(c);
                pos = Pos::new(pos.line + 1, 0);
            }
            _ => {
                text.push(c);
                pos.col += 1;
            }
        }
    }
    if let Some(head) = pending_head {
        selections.push(Selection::caret(head));
    }
    (text, selections)
}

fn render(editor: &Editor) -> String {
    // Markers by position, inserted back to front.
    let mut marks: Vec<(Pos, u8, char)> = Vec::new();
    for selection in editor.selections() {
        if selection.is_empty() {
            marks.push((selection.head, 1, '^'));
        } else if selection.is_reversed() {
            marks.push((selection.head, 2, '^'));
            marks.push((selection.anchor, 0, '»'));
        } else {
            marks.push((selection.anchor, 2, '«'));
            marks.push((selection.head, 0, '^'));
        }
    }
    marks.sort();
    let text = editor.text();
    let index = LineIndex::new(&text);
    let mut out = text.clone();
    for (pos, _, marker) in marks.into_iter().rev() {
        out.insert(index.offset_at(&text, pos), marker);
    }
    out
}

impl Harness {
    fn new(notation: &str) -> Self {
        Self::with(notation, Language::Rust, EditOptions::default())
    }

    fn with(notation: &str, language: Language, options: EditOptions) -> Self {
        let (text, selections) = parse(notation);
        let mut editor = Editor::new(&text, config(language), options);
        if !selections.is_empty() {
            editor.set_selections(selections);
        }
        let shadow = editor.text();
        Self { editor, shadow }
    }

    /// Replay a change list on the shadow text and compare.
    #[track_caller]
    fn absorb(&mut self, changes: &[DocChange]) {
        for change in changes {
            let index = LineIndex::new(&self.shadow);
            let bytes = index.byte_range(&self.shadow, change.range);
            self.shadow.replace_range(bytes, &change.text);
        }
        assert_eq!(
            self.shadow,
            self.editor.text(),
            "the returned changes do not reproduce the text"
        );
    }

    #[track_caller]
    fn exec(&mut self, command: Command) -> &mut Self {
        let version = self.editor.version();
        let changes = self.editor.exec(command);
        self.absorb(&changes);
        assert_eq!(
            self.editor.version() != version,
            !changes.is_empty(),
            "the version follows the changes"
        );
        self
    }

    #[track_caller]
    fn type_text(&mut self, text: &str) -> &mut Self {
        for c in text.chars() {
            self.exec(Command::Insert(c.to_string()));
        }
        self
    }

    fn state(&self) -> String {
        render(&self.editor)
    }
}

#[track_caller]
fn assert_edit(before: &str, command: Command, after: &str) {
    let mut harness = Harness::new(before);
    harness.exec(command);
    assert_eq!(harness.state(), after);
}

#[test]
fn the_notation_round_trips() {
    for state in [
        "^",
        "a^b",
        "«ab^c",
        "^ab»c",
        "a^b\nc^d",
        "«one^ «two^",
        "x\n^y»\n",
    ] {
        assert_eq!(Harness::new(state).state(), state);
    }
}

#[test]
fn movement() {
    assert_edit("ab^c", Command::MoveLeft { extend: false }, "a^bc");
    assert_edit("ab^c", Command::MoveRight { extend: true }, "ab«c^");
    assert_edit("a«bc^", Command::MoveLeft { extend: false }, "a^bc");
    assert_edit(
        "one two^ three",
        Command::MoveWordLeft { extend: false },
        "one ^two three",
    );
    assert_edit(
        "one ^two three",
        Command::MoveWordRight { extend: true },
        "one «two^ three",
    );
    assert_edit(
        "    let x^ = 1;",
        Command::MoveLineStart { extend: false },
        "    ^let x = 1;",
    );
    assert_edit(
        "    ^let x = 1;",
        Command::MoveLineStart { extend: false },
        "^    let x = 1;",
    );
    assert_edit(
        "ab^c\nde",
        Command::MoveLineEnd { extend: false },
        "abc^\nde",
    );
    assert_edit(
        "abc\nd^e",
        Command::MoveDocStart { extend: true },
        "^abc\nd»e",
    );
    assert_edit(
        "a^bc\nde",
        Command::MoveDocEnd { extend: false },
        "abc\nde^",
    );
    // Vertical movement keeps its goal column across a short line.
    let mut harness = Harness::new("abcdef^\nab\nabcdefgh");
    harness.exec(Command::MoveDown { extend: false });
    assert_eq!(harness.state(), "abcdef\nab^\nabcdefgh");
    harness.exec(Command::MoveDown { extend: false });
    assert_eq!(harness.state(), "abcdef\nab\nabcdef^gh");
    // Clusters are one step.
    assert_edit(
        "e\u{301}^x",
        Command::MoveLeft { extend: false },
        "^e\u{301}x",
    );
    assert_edit("^👩‍👩‍👧x", Command::MoveRight { extend: false }, "👩‍👩‍👧^x");
    assert_edit(
        "f(a, ^b)",
        Command::MoveToMatchingBracket { extend: false },
        "f(a, b^)",
    );
}

#[test]
fn typing_closes_and_steps_over_pairs() {
    let mut harness = Harness::new("let v = ^;");
    harness.type_text("(");
    assert_eq!(harness.state(), "let v = (^);");
    harness.type_text("1)");
    assert_eq!(harness.state(), "let v = (1)^;");
    // A selection is wrapped.
    assert_edit("call «arg^", Command::Insert("(".into()), "call («arg^)");
    // Backspace between an empty pair removes both.
    assert_edit("f(^)", Command::Backspace, "f^");
    // No closing in front of a word.
    assert_edit("^word", Command::Insert("(".into()), "(^word");
    let mut plain = Harness::with(
        "^",
        Language::Rust,
        EditOptions {
            auto_close_brackets: false,
            ..EditOptions::default()
        },
    );
    plain.type_text("{");
    assert_eq!(plain.state(), "{^");
}

#[test]
fn newline_indents() {
    assert_edit("fn main() {^}", Command::Newline, "fn main() {\n    ^\n}");
    assert_edit("    let a = 1;^", Command::Newline, "    let a = 1;\n    ^");
    assert_edit("if x {^", Command::Newline, "if x {\n    ^");
    assert_edit("a^b", Command::NewlineBelow, "ab\n^");
    assert_edit("    a^b", Command::NewlineAbove, "    ^\n    ab");
    let mut python = Harness::with("def f():^", Language::Python, EditOptions::default());
    python.exec(Command::Newline);
    assert_eq!(python.state(), "def f():\n    ^");
    // Indentation left on a blank line is cleaned up by the next edit.
    let mut harness = Harness::new("    x;^");
    harness.exec(Command::Newline).exec(Command::Newline);
    assert_eq!(harness.editor.text(), "    x;\n\n    ");
}

#[test]
fn deleting() {
    assert_edit("ab^c", Command::Backspace, "a^c");
    assert_edit("a^bc", Command::Delete, "a^c");
    assert_edit("a«bc^d", Command::Backspace, "a^d");
    assert_edit("one two^", Command::DeleteWordLeft, "one ^");
    assert_edit("^one two", Command::DeleteWordRight, "^ two");
    assert_edit("abc ^def", Command::DeleteToLineStart, "^def");
    assert_edit("abc ^def\nx", Command::DeleteToLineEnd, "abc ^\nx");
    assert_edit("        ^x", Command::Backspace, "    ^x");
    assert_edit("a\n^b", Command::Backspace, "a^b");
    assert_edit("^", Command::Backspace, "^");
    assert_edit("e\u{301}^", Command::Backspace, "^");
}

#[test]
fn tab_and_indentation() {
    assert_edit("a^b", Command::Tab, "a   ^b");
    assert_edit("«a\nb^", Command::Tab, "«    a\n    b^");
    assert_edit("    a^", Command::ShiftTab, "a^");
    assert_edit("      a^", Command::OutdentLines, "    a^");
    assert_edit("a^", Command::IndentLines, "    a^");
    let mut tabs = Harness::with(
        "a^",
        Language::Go,
        EditOptions {
            insert_spaces: false,
            ..EditOptions::default()
        },
    );
    tabs.exec(Command::Tab);
    assert_eq!(tabs.state(), "a\t^");
}

#[test]
fn several_cursors_act_independently_and_merge() {
    assert_edit("a^b\nc^d", Command::Insert("X".into()), "aX^b\ncX^d");
    assert_edit("^a^b", Command::Delete, "^");
    assert_edit("a^b\ncd\nef", Command::AddCursorBelow, "a^b\nc^d\nef");
    assert_edit("ab\nc^d", Command::AddCursorAbove, "a^b\nc^d");
    assert_edit("a^b\nc^d", Command::CollapseSelections, "a^b\ncd");
    let mut harness = Harness::new("x^ x^ x^");
    harness.type_text("yz");
    assert_eq!(harness.state(), "xyz^ xyz^ xyz^");
    harness.exec(Command::Undo);
    assert_eq!(harness.state(), "x^ x^ x^");
}

#[test]
fn occurrences() {
    let mut harness = Harness::new("foo fo^o food foo");
    harness.exec(Command::AddNextOccurrence);
    assert_eq!(harness.state(), "foo «foo^ food foo");
    harness.exec(Command::AddNextOccurrence);
    assert_eq!(
        harness.state(),
        "foo «foo^ food «foo^",
        "whole words only when started from a caret"
    );
    harness.exec(Command::AddNextOccurrence);
    assert_eq!(harness.state(), "«foo^ «foo^ food «foo^", "wraps around");
    assert_edit("a«fo^ foo", Command::AddNextOccurrence, "a«fo^ «fo^o");
    assert_edit(
        "x ab^c x abc xabc",
        Command::SelectAllOccurrences,
        "x «abc^ x «abc^ xabc",
    );
    assert_edit("ab^c", Command::ExpandSelectionToWord, "«abc^");
    assert_edit("a^b\ncd", Command::SelectLine, "«ab\n^cd");
    assert_edit("a^b\ncd", Command::SelectAll, "«ab\ncd^");
}

#[test]
fn line_commands() {
    assert_edit("a\nb^\nc", Command::DeleteLines, "a\n^c");
    assert_edit("a\nb^", Command::DeleteLines, "a^");
    assert_edit("on^ly", Command::DeleteLines, "^");
    assert_edit("a\nb^b\nc", Command::MoveLinesUp, "b^b\na\nc");
    assert_edit("a\nb^b\nc", Command::MoveLinesDown, "a\nc\nb^b");
    assert_edit("a^\nb", Command::MoveLinesUp, "a^\nb");
    assert_edit("a\n«b\nc^\nd", Command::MoveLinesDown, "a\nd\n«b\nc^");
    assert_edit("a^b\nc", Command::CopyLinesDown, "ab\na^b\nc");
    assert_edit("a^b\nc", Command::CopyLinesUp, "a^b\nab\nc");
    assert_edit("a^  \n   b", Command::JoinLines, "a^ b");
    assert_edit("«a\nb\nc^", Command::JoinLines, "«a b c^");
    assert_edit("«b\nC\na^", Command::SortLinesAscending, "«a\nb\nC^");
    assert_edit("a  ^\nb\t\nc", Command::TrimTrailingWhitespace, "a^\nb\nc");
    assert_edit("ab^cd", Command::Transpose, "acb^d");
    assert_edit("«abc^", Command::UppercaseSelection, "«ABC^");
    assert_edit("«ABC^", Command::LowercaseSelection, "«abc^");
}

#[test]
fn comments() {
    assert_edit(
        "    let a^ = 1;",
        Command::ToggleLineComment,
        "    // let a^ = 1;",
    );
    assert_edit(
        "    // let a^ = 1;",
        Command::ToggleLineComment,
        "    let a^ = 1;",
    );
    assert_edit(
        "«fn f() {\n    body();\n}^",
        Command::ToggleLineComment,
        "«// fn f() {\n//     body();\n// }^",
    );
    assert_edit("«// a\n//b^", Command::ToggleLineComment, "«a\nb^");
    // Mixed: comment everything.
    assert_edit("«a\n// b^", Command::ToggleLineComment, "«// a\n// // b^");
    assert_edit(
        "x = «1 + 2^;",
        Command::ToggleBlockComment,
        "x = /* «1 + 2^ */;",
    );
    assert_edit(
        "x = «/* 1 + 2 */^;",
        Command::ToggleBlockComment,
        "x = «1 + 2^;",
    );
    let mut python = Harness::with("x = 1^", Language::Python, EditOptions::default());
    python.exec(Command::ToggleLineComment);
    assert_eq!(python.state(), "# x = 1^");
    let mut html = Harness::with("<p>^", Language::Html, EditOptions::default());
    html.exec(Command::ToggleLineComment);
    assert_eq!(html.editor.text(), "<!-- <p> -->");
}

#[test]
fn undo_and_redo() {
    let mut harness = Harness::new("^");
    harness.type_text("hello world");
    harness.exec(Command::Undo);
    assert_eq!(
        harness.state(),
        "hello^",
        "typing is undone a word at a time"
    );
    harness.exec(Command::Undo);
    assert_eq!(harness.state(), "^");
    harness.exec(Command::Redo).exec(Command::Redo);
    assert_eq!(harness.state(), "hello world^");
    harness.exec(Command::Redo);
    assert_eq!(harness.state(), "hello world^");

    // Dirty tracking follows the saved state through undo.
    assert!(harness.editor.is_dirty());
    harness.editor.mark_saved();
    assert!(!harness.editor.is_dirty());
    harness.type_text("!");
    assert!(harness.editor.is_dirty());
    harness.exec(Command::Undo);
    assert!(!harness.editor.is_dirty());
}

#[test]
fn clipboard() {
    let mut harness = Harness::new("one\ntw^o\nthree");
    assert_eq!(
        harness.editor.copy(),
        "two\n",
        "an empty selection copies its line"
    );
    let (cut, changes) = harness.editor.cut();
    harness.absorb(&changes);
    assert_eq!(cut, "two\n");
    assert_eq!(harness.editor.text(), "one\nthree");
    harness.exec(Command::Paste("two\n".into()));
    assert_eq!(
        harness.editor.text(),
        "one\ntwo\nthree",
        "a whole line is pasted above the cursor's line"
    );
    assert_edit("a«bc^d", Command::Paste("X\r\nY".into()), "aX\nY^d");
    // As many lines as cursors: one each.
    assert_edit("^\n^", Command::Paste("1\n2".into()), "1^\n2^");
}

#[test]
fn pointer_input() {
    let mut harness = Harness::new("^one two\nthree");
    harness
        .editor
        .pointer_down(Pos::new(0, 5), Granularity::Char, false, false);
    assert_eq!(harness.state(), "one t^wo\nthree");
    harness.editor.pointer_drag(Pos::new(1, 2));
    assert_eq!(harness.state(), "one t«wo\nth^ree");
    harness
        .editor
        .pointer_down(Pos::new(0, 1), Granularity::Word, false, false);
    assert_eq!(harness.state(), "«one^ two\nthree");
    harness.editor.pointer_drag(Pos::new(0, 6));
    assert_eq!(harness.state(), "«one two^\nthree");
    harness
        .editor
        .pointer_down(Pos::new(1, 1), Granularity::Line, false, false);
    assert_eq!(harness.state(), "one two\n«three^");
    harness
        .editor
        .pointer_down(Pos::new(0, 0), Granularity::Char, false, true);
    assert_eq!(harness.editor.selections().len(), 2);
    harness
        .editor
        .pointer_down(Pos::new(0, 3), Granularity::Char, true, false);
    assert!(
        harness
            .editor
            .selections()
            .iter()
            .any(|selection| !selection.is_empty())
    );
    // Positions outside the document are clamped.
    harness
        .editor
        .pointer_down(Pos::new(99, 99), Granularity::Char, false, false);
    assert_eq!(harness.state(), "one two\nthree^");
}

#[test]
fn find_and_replace() {
    let mut harness = Harness::new("^Foo foo\nfood FOO");
    let query = |pattern: &str| FindQuery {
        pattern: pattern.into(),
        ..FindQuery::default()
    };
    assert_eq!(
        harness.editor.find(&query("foo"), 100).unwrap().len(),
        4,
        "case-insensitive by default"
    );
    let exact = FindQuery {
        case_sensitive: true,
        ..query("foo")
    };
    let found = harness.editor.find(&exact, 100).unwrap();
    assert_eq!(found, [Range::on_line(0, 4, 7), Range::on_line(1, 0, 3)]);
    let word = FindQuery {
        whole_word: true,
        case_sensitive: true,
        ..query("foo")
    };
    assert_eq!(harness.editor.find(&word, 100).unwrap().len(), 1);
    assert_eq!(harness.editor.find(&query("foo"), 2).unwrap().len(), 2);
    assert!(harness.editor.find(&query(""), 10).unwrap().is_empty());
    let regex = FindQuery {
        is_regex: true,
        ..query(r"f(o+)d")
    };
    assert_eq!(
        harness.editor.find(&regex, 10).unwrap(),
        [Range::on_line(1, 0, 4)]
    );
    assert!(
        harness
            .editor
            .find(
                &FindQuery {
                    is_regex: true,
                    ..query("(")
                },
                10
            )
            .is_err()
    );

    let changes = harness
        .editor
        .replace_match(&regex, Range::on_line(1, 0, 4), "d$1f")
        .unwrap();
    harness.absorb(&changes);
    assert_eq!(harness.editor.text(), "Foo foo\ndoof FOO");
    // A range that is not a match is left alone.
    assert!(
        harness
            .editor
            .replace_match(&exact, Range::on_line(0, 0, 3), "x")
            .unwrap()
            .is_empty()
    );

    let (count, changes) = harness.editor.replace_all(&query("foo"), "bar").unwrap();
    harness.absorb(&changes);
    assert_eq!(count, 3);
    assert_eq!(harness.editor.text(), "bar bar\ndoof bar");
    harness.exec(Command::Undo);
    assert_eq!(harness.editor.text(), "Foo foo\ndoof FOO", "one undo step");
}

#[test]
fn external_edits_carry_the_cursor() {
    let mut harness = Harness::new("let a = 1;\nlet b^ = 2;");
    let changes = harness.editor.apply_edits(&[
        TextEdit {
            range: Range::on_line(0, 0, 0),
            text: "// first\n".into(),
        },
        TextEdit {
            range: Range::on_line(1, 8, 9),
            text: "20".into(),
        },
    ]);
    harness.absorb(&changes);
    assert_eq!(harness.state(), "// first\nlet a = 1;\nlet b^ = 20;");
    harness.exec(Command::Undo);
    assert_eq!(harness.state(), "let a = 1;\nlet b^ = 2;");

    let changes = harness.editor.set_text("let a = 1;\nlet bee = 2;\n");
    harness.absorb(&changes);
    assert_eq!(changes.len(), 1, "a minimal change");
    assert_eq!(harness.editor.text(), "let a = 1;\nlet bee = 2;\n");
    assert!(
        harness
            .editor
            .set_text("let a = 1;\nlet bee = 2;\n")
            .is_empty()
    );
}

#[test]
fn snippets_and_completions() {
    let mut harness = Harness::new("    ^");
    let changes = harness
        .editor
        .insert_snippet("for ${1:item} in ${2:items} {\n\t$0\n}");
    harness.absorb(&changes);
    assert_eq!(
        harness.state(),
        "    for «item^ in items {\n        \n    }"
    );
    assert!(harness.editor.snippet_active());
    harness.type_text("x");
    harness.exec(Command::Tab);
    assert_eq!(harness.state(), "    for x in «items^ {\n        \n    }");
    harness.exec(Command::ShiftTab);
    assert_eq!(harness.state(), "    for «x^ in items {\n        \n    }");
    harness.exec(Command::Tab).exec(Command::Tab);
    assert_eq!(harness.state(), "    for x in items {\n        ^\n    }");
    assert!(
        !harness.editor.snippet_active(),
        "the final stop ends the session"
    );
    harness.exec(Command::Undo);

    // Linked stops are typed together.
    let mut harness = Harness::with("^", Language::Html, EditOptions::default());
    let changes = harness.editor.insert_snippet("<$1>$0</$1>");
    harness.absorb(&changes);
    harness.type_text("div");
    assert_eq!(harness.editor.text(), "<div></div>");
    harness.exec(Command::CollapseSelections);
    assert!(!harness.editor.snippet_active());

    // A completion replaces the typed prefix and applies extra edits.
    let mut harness = Harness::new("fn f() {\n    Hash^\n}");
    let (range, prefix) = harness.editor.word_before_cursor();
    assert_eq!(prefix, "Hash");
    let import = TextEdit {
        range: Range::on_line(0, 0, 0),
        text: "use std::collections::HashMap;\n".into(),
    };
    let changes = harness
        .editor
        .apply_completion(range, "HashMap::new($1)$0", true, &[import]);
    harness.absorb(&changes);
    assert_eq!(
        harness.state(),
        "use std::collections::HashMap;\nfn f() {\n    HashMap::new(^)\n}"
    );
    harness.exec(Command::Undo);
    assert_eq!(
        harness.editor.text(),
        "fn f() {\n    Hash\n}",
        "one undo step"
    );
}

#[test]
fn brackets_and_words() {
    let harness = Harness::new("call(a, [b, c^])");
    let (near, far) = harness.editor.matching_brackets().unwrap();
    assert_eq!(
        (near.min(far), near.max(far)),
        (Pos::new(0, 8), Pos::new(0, 13))
    );
    assert_eq!(
        Harness::new("no brackets^").editor.matching_brackets(),
        None
    );
    let harness = Harness::new("let some_name = 1;^");
    assert_eq!(
        harness.editor.word_at(Pos::new(0, 6)),
        Some(Range::on_line(0, 4, 13))
    );
    assert_eq!(
        harness.editor.word_at(Pos::new(0, 3)),
        Some(Range::on_line(0, 0, 3))
    );
    assert_eq!(harness.editor.slice(Range::on_line(0, 4, 13)), "some_name");
    assert_eq!(harness.editor.line(0), "let some_name = 1;");
    assert_eq!(harness.editor.line(7), "");
    assert_eq!(harness.editor.len_lines(), 1);
}

/// A small deterministic generator (xorshift).
struct Rng(u64);
impl Rng {
    fn below(&mut self, bound: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % bound.max(1) as u64) as usize
    }
}

fn random_command(rng: &mut Rng) -> Command {
    let extend = rng.below(3) == 0;
    match rng.below(40) {
        0 => Command::MoveLeft { extend },
        1 => Command::MoveRight { extend },
        2 => Command::MoveUp { extend },
        3 => Command::MoveDown { extend },
        4 => Command::MoveWordLeft { extend },
        5 => Command::MoveWordRight { extend },
        6 => Command::MoveLineStart { extend },
        7 => Command::MoveLineEnd { extend },
        8 => Command::AddCursorBelow,
        9 => Command::AddCursorAbove,
        10 => Command::AddNextOccurrence,
        11 => Command::CollapseSelections,
        12 => Command::Newline,
        13 => Command::Backspace,
        14 => Command::Delete,
        15 => Command::DeleteWordLeft,
        16 => Command::DeleteLines,
        17 => Command::Tab,
        18 => Command::ShiftTab,
        19 => Command::ToggleLineComment,
        20 => Command::ToggleBlockComment,
        21 => Command::MoveLinesUp,
        22 => Command::MoveLinesDown,
        23 => Command::CopyLinesDown,
        24 => Command::JoinLines,
        25 => Command::Transpose,
        26 => Command::UppercaseSelection,
        27 => Command::SortLinesAscending,
        28 => Command::TrimTrailingWhitespace,
        29 => Command::Paste("pasted\ntext\n".into()),
        30 => Command::NewlineBelow,
        31 => Command::SelectLine,
        32 => Command::Undo,
        33 => Command::Redo,
        _ => {
            const PIECES: [&str; 12] = [
                "a", "b", " ", "(", ")", "{", "}", "\"", "é", "🦀", ";", "x1",
            ];
            Command::Insert(PIECES[rng.below(PIECES.len())].to_owned())
        }
    }
}

#[test]
fn random_commands_keep_every_invariant_and_undo_restores_everything() {
    let mut rng = Rng(0x2545_F491_4F6C_DD1D);
    for round in 0..60 {
        let original =
            "fn main() {\n    let total = add(1, 2);\n    println!(\"{total}\");\n}\n\n// done\n";
        let mut harness = Harness::new(original);
        let start = harness.state();
        for step in 0..120 {
            let command = random_command(&mut rng);
            // Undo and redo are exercised at the end; here they would make
            // "undo everything" ambiguous.
            if matches!(command, Command::Undo | Command::Redo) && step % 2 == 0 {
                continue;
            }
            let label = format!("round {round}, step {step}: {command:?}");
            harness.exec(command);
            let selections = harness.editor.selections();
            assert!(!selections.is_empty(), "{label}");
            for pair in selections.windows(2) {
                assert!(
                    pair[0].end() <= pair[1].start(),
                    "{label}: selections overlap or are unsorted"
                );
            }
            for selection in selections {
                assert_eq!(
                    harness.editor.clamp(selection.head),
                    selection.head,
                    "{label}"
                );
                assert_eq!(
                    harness.editor.clamp(selection.anchor),
                    selection.anchor,
                    "{label}"
                );
            }
            assert!(harness.editor.len_lines() >= 1, "{label}");
        }
        for _ in 0..400 {
            harness.exec(Command::Undo);
        }
        assert_eq!(
            harness.editor.text(),
            original,
            "round {round}: undoing everything restores the text"
        );
        let _ = start;
    }
}

#[test]
fn large_documents_stay_fast() {
    let text = "let value = compute(input, 42);\n".repeat(50_000);
    let mut editor = Editor::new(&text, config(Language::Rust), EditOptions::default());
    editor.set_selections(vec![Selection::caret(Pos::new(25_000, 4))]);
    let started = std::time::Instant::now();
    for _ in 0..2_000 {
        editor.exec(Command::Insert("x".into()));
        editor.exec(Command::MoveDown { extend: false });
    }
    assert_eq!(editor.len_lines(), 50_001);
    // Generous for debug builds; in release this takes a few milliseconds.
    assert!(started.elapsed().as_secs() < 20, "{:?}", started.elapsed());
}

#[test]
fn a_view_moves_the_cursors_over_its_own_rows() {
    // A view that shows the lines three characters to a row.
    fn step(editor: &mut Editor, down: bool, extend: bool) -> Vec<Option<u32>> {
        let origins = editor.vertical_origins(down, extend);
        let targets: Vec<(Pos, Option<u32>)> = origins
            .iter()
            .map(|&(pos, goal)| {
                let goal = goal.unwrap_or(pos.col % 3);
                let col = if down {
                    pos.col / 3 * 3 + 3 + goal
                } else {
                    (pos.col / 3 * 3 + goal).saturating_sub(3)
                };
                (Pos::new(pos.line, col), Some(goal))
            })
            .collect();
        editor.move_heads_to(extend, &targets);
        origins.into_iter().map(|(_, goal)| goal).collect()
    }
    let mut harness = Harness::new("a^bcdefgh\nxy");
    assert_eq!(step(&mut harness.editor, true, false), [None]);
    assert_eq!(harness.state(), "abcd^efgh\nxy");
    // The goal the view gave comes back with the next move, and a place
    // past the end of the line is clamped to it.
    assert_eq!(step(&mut harness.editor, true, false), [Some(1)]);
    assert_eq!(step(&mut harness.editor, true, false), [Some(1)]);
    assert_eq!(harness.state(), "abcdefgh^\nxy");
    // Extending keeps the anchor; any other movement forgets the goal.
    step(&mut harness.editor, false, true);
    assert_eq!(harness.state(), "abcd^efgh»\nxy");
    harness.exec(Command::MoveLeft { extend: false });
    assert_eq!(step(&mut harness.editor, true, false), [None]);
    // Leaving a selection without extending starts at its edge in the
    // direction of travel.
    let harness = Harness::new("«abc^defgh");
    assert_eq!(
        harness.editor.vertical_origins(false, false),
        [(Pos::ZERO, None)]
    );
    assert_eq!(
        harness.editor.vertical_origins(true, false),
        [(Pos::new(0, 3), None)]
    );
    assert_eq!(
        harness.editor.vertical_origins(false, true),
        [(Pos::new(0, 3), None)]
    );
    // Heads go where the view says, clamped to the document; a cursor
    // without a place stays.
    let mut harness = Harness::new("ab^c\nd^ef\ng^");
    harness
        .editor
        .move_heads_to(true, &[(Pos::new(0, 99), None), (Pos::new(1, 99), None)]);
    assert_eq!(harness.state(), "ab«c^\nd«ef^\ng^");
    harness
        .editor
        .move_heads_to(false, &[(Pos::new(7, 0), None); 3]);
    assert_eq!(harness.state(), "abc\ndef\ng^");
}

#[test]
fn a_completion_reaches_every_cursor() {
    let mut harness = Harness::new("a.pu^\nb.pu^\n");
    let head = harness.editor.primary().head;
    let range = Range::new(Pos::new(head.line, 2), head);
    let import = TextEdit {
        range: Range::point(Pos::ZERO),
        text: "use x;\n".into(),
    };
    let changes = harness
        .editor
        .apply_completion(range, "push(${1:value})$0", true, &[import]);
    harness.absorb(&changes);
    assert_eq!(
        harness.state(),
        "use x;\na.push(«value^)\nb.push(«value^)\n"
    );
    harness.exec(Command::Undo);
    assert_eq!(harness.state(), "a.pu^\nb.pu^\n");

    // Cursors that follow different words: only the primary one completes.
    let mut harness = Harness::new("a.pu^\nb.xx^\n");
    let changes = harness
        .editor
        .apply_completion(Range::on_line(0, 2, 4), "push", false, &[]);
    harness.absorb(&changes);
    assert_eq!(harness.state(), "a.push^\nb.xx\n");
}

#[test]
fn selections_grow_and_shrink() {
    let mut harness = Harness::new("fn a() {\n    call(one, \"two th^ree\");\n    b();\n}\n\nend");
    let steps = [
        "fn a() {\n    call(one, \"two «three^\");\n    b();\n}\n\nend",
        "fn a() {\n    call(one, \"«two three^\");\n    b();\n}\n\nend",
        "fn a() {\n    call(one, «\"two three\"^);\n    b();\n}\n\nend",
        "fn a() {\n    call(«one, \"two three\"^);\n    b();\n}\n\nend",
        "fn a() {\n    call«(one, \"two three\")^;\n    b();\n}\n\nend",
        "fn a() {\n    «call(one, \"two three\");^\n    b();\n}\n\nend",
        "fn a() {\n«    call(one, \"two three\");^\n    b();\n}\n\nend",
        "fn a() {«\n    call(one, \"two three\");\n    b();\n^}\n\nend",
        "fn a() «{\n    call(one, \"two three\");\n    b();\n}^\n\nend",
        "«fn a() {\n    call(one, \"two three\");\n    b();\n}^\n\nend",
        "«fn a() {\n    call(one, \"two three\");\n    b();\n}\n\nend^",
    ];
    for step in steps {
        harness.exec(Command::GrowSelection);
        assert_eq!(harness.state(), step);
    }
    // Nothing larger than everything.
    harness.exec(Command::GrowSelection);
    for step in steps.iter().rev().skip(1) {
        harness.exec(Command::ShrinkSelection);
        assert_eq!(harness.state(), *step);
    }
    harness.exec(Command::ShrinkSelection);
    assert_eq!(
        harness.state(),
        "fn a() {\n    call(one, \"two th^ree\");\n    b();\n}\n\nend"
    );
    // A selection made in another way is not taken back.
    harness.exec(Command::SelectAll);
    let all = harness.state();
    harness.exec(Command::ShrinkSelection);
    assert_eq!(harness.state(), all);
}
