// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! The lexer state carried from one line to the next.
//!
//! A [`LineState`] is a small, fixed-capacity stack of [`Frame`]s. Each frame
//! is one construct that is still open at the end of a line: a block comment,
//! a multi-line string, a template literal, a Markdown code fence … Languages
//! embedded in another one (code in a Markdown fence, JavaScript in an HTML
//! `<script>`) keep their own frames above the frame of their host, so the
//! whole state of a line is always this one value: 68 bytes, no heap, cheap to
//! clone and to compare.

use quark_protocol::Language;

/// How many constructs can be open at once. Deeper nesting is not an error:
/// the innermost construct is then lexed as if it ended with its line.
pub(crate) const MAX_DEPTH: usize = 8;

/// Flags of [`Frame::Str`].
pub(crate) mod str_flags {
    /// Backslash escapes are recognised.
    pub const ESCAPES: u8 = 1;
    /// The string is closed by its quote character tripled.
    pub const TRIPLE: u8 = 1 << 1;
    /// A doubled quote character stands for itself (SQL, YAML, C# verbatim).
    pub const DOUBLED: u8 = 1 << 2;
    /// `${…}` and `$name` are highlighted as interpolations.
    pub const INTERPOLATED: u8 = 1 << 3;
    /// The literal is a key (JSON, YAML): it is emitted as a property.
    pub const KEY: u8 = 1 << 4;
}

/// Flags of [`Frame::PyStr`].
pub(crate) mod py_flags {
    /// The quote character is `"` (otherwise `'`).
    pub const DOUBLE: u8 = 1;
    /// A triple-quoted literal.
    pub const TRIPLE: u8 = 1 << 1;
    /// A raw literal: backslashes are not escapes.
    pub const RAW: u8 = 1 << 2;
    /// An f-string or t-string: `{…}` holds expressions.
    pub const FORMAT: u8 = 1 << 3;
}

/// Where the lexer is inside a Python string literal ([`Frame::PyStr`]).
pub(crate) mod py_mode {
    /// In the text of the literal.
    pub const BODY: u8 = 0;
    /// In the expression of a replacement field.
    pub const EXPR: u8 = 1;
    /// In the format specification of a replacement field.
    pub const SPEC: u8 = 2;
    /// In the expression of a field nested in a format specification.
    pub const NESTED_EXPR: u8 = 3;
    /// In the format specification of such a nested field.
    pub const NESTED_SPEC: u8 = 4;
}

/// Flags of [`Frame::ShHeredoc`].
pub(crate) mod heredoc_flags {
    /// `<<-`: leading tabs are stripped, also before the delimiter.
    pub const STRIP_TABS: u8 = 1;
    /// The delimiter was quoted: the body is taken literally.
    pub const RAW: u8 = 1 << 1;
}

/// What kind of element an open tag belongs to ([`Frame::MarkupTag`]).
pub(crate) mod tag_kind {
    /// Any element without embedded content.
    pub const OTHER: u8 = 0;
    /// `<script>`.
    pub const SCRIPT: u8 = 1;
    /// `<style>`.
    pub const STYLE: u8 = 2;
}

/// One construct that is still open at the end of a line.
///
/// Every variant fits in eight bytes; a test pins that down.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum Frame {
    /// An unused slot of the stack.
    #[default]
    Empty,

    // ---- shared ---------------------------------------------------------
    /// A block comment. `depth` counts nesting where the language nests
    /// comments (Rust) and is 1 elsewhere.
    BlockComment { depth: u16, doc: bool },
    /// A quoted literal closed by `quote`; see [`str_flags`].
    Str { quote: u8, flags: u8 },

    // ---- Rust -----------------------------------------------------------
    /// A raw string closed by `"` followed by `hashes` hash signs.
    RawStr { hashes: u8 },
    /// An attribute `#[…]` with `depth` brackets open. `string` is 0 outside
    /// string literals, 1 inside an ordinary one and `2 + hashes` inside a
    /// raw one.
    RustAttr { depth: u16, string: u8 },

    // ---- Python ---------------------------------------------------------
    /// A string literal; see [`py_flags`] and [`py_mode`]. `depth` counts the
    /// brackets open inside the current replacement field, the field's own
    /// brace included.
    PyStr { flags: u8, mode: u8, depth: u16 },

    // ---- JavaScript and TypeScript --------------------------------------
    /// A template literal. `braces` is 0 in its text and counts the braces
    /// open inside a `${…}` substitution otherwise.
    JsTemplate { braces: u16 },
    /// JSX. `elems` counts the elements whose children enclose the current
    /// position, `tag` is set between `<name` and `>`, and `braces` is 0 in
    /// markup and counts the braces open inside an `{…}` expression
    /// otherwise.
    Jsx { elems: u16, braces: u16, tag: bool },

    // ---- C family -------------------------------------------------------
    /// A C++ raw string `R"delim(…)delim"`, known by the length and hash of
    /// its delimiter.
    CppRawStr { hash: u32, len: u8 },

    // ---- Shell ----------------------------------------------------------
    /// A double-quoted string.
    ShDouble,
    /// A command substitution `$(…)` with `parens` further parentheses open.
    ShSubst { parens: u16 },
    /// A backquoted command substitution.
    ShBacktick,
    /// A here-document, known by the hash of its delimiter; see
    /// [`heredoc_flags`].
    ShHeredoc { hash: u32, flags: u8 },

    // ---- Markdown -------------------------------------------------------
    /// Past the first line of the document. `para` is set when the previous
    /// line was paragraph text, which makes a following `---` a heading
    /// underline rather than a rule.
    MdBody { para: bool },
    /// A fenced code block opened by `len` characters `ch`; the frames above
    /// belong to `lang`. `quoted` is set when the fence sits in a block quote.
    MdFence { ch: u8, len: u8, lang: Language, quoted: bool },
    /// Front matter: YAML between `---` lines or TOML between `+++` lines.
    MdFrontMatter { toml: bool },

    // ---- HTML and XML ---------------------------------------------------
    /// `<!-- … -->`.
    MarkupComment,
    /// `<![CDATA[ … ]]>`.
    MarkupCdata,
    /// `<!DOCTYPE … >` and other declarations.
    MarkupDecl,
    /// Between `<name` and `>`; see [`tag_kind`]. `lang` is the language the
    /// element's content will be in, `quote` the quote of an attribute value
    /// that is still open (0 for none).
    MarkupTag { kind: u8, lang: Language, quote: u8 },
    /// The content of `<script>` or `<style>`; the frames above belong to
    /// `lang`.
    MarkupEmbed { lang: Language, style: bool },

    // ---- CSS ------------------------------------------------------------
    /// `depth` blocks are open; `value` is set inside a declaration's value.
    Css { depth: u16, value: bool },

    // ---- TOML -----------------------------------------------------------
    /// `depth` arrays and inline tables are open; bit `i` of `kinds` is set
    /// when the `i`-th of them (counted from the outermost) is a table.
    TomlNest { depth: u8, kinds: u16 },

    // ---- YAML -----------------------------------------------------------
    /// A block scalar (`|` or `>`) that lasts while lines are indented by
    /// more than `indent` columns.
    YamlBlock { indent: u16 },
    /// `depth` flow collections (`[…]`, `{…}`) are open.
    YamlFlow { depth: u16 },

    // ---- Dockerfile -----------------------------------------------------
    /// A shell-form instruction continued on this line; the frames above
    /// belong to the shell lexer.
    DockerShell,
    /// Any other instruction continued on this line.
    DockerArgs,

    // ---- Makefile -------------------------------------------------------
    /// A recipe line continued on this line; the frames above belong to the
    /// shell lexer.
    MakeRecipe,
    /// An assignment or prerequisite list continued on this line.
    MakeCont,

    // ---- Diff -----------------------------------------------------------
    /// Inside a hunk with `old` lines of the old file and `new` lines of the
    /// new file still to come.
    DiffHunk { old: u16, new: u16 },
}

/// Lexer state at the start of a line: inside a (nested) block comment, a
/// multi-line string, a template literal, a Markdown code fence (with the
/// embedded language's own state), an HTML `<script>` or `<style>` element …
///
/// `Default` is the state at the start of a file. The value is small (no heap
/// allocation) and cheap to clone and compare.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct LineState {
    // Invariant: slots at `len` and beyond are `Frame::Empty`, so that the
    // derived equality compares exactly the live frames.
    frames: [Frame; MAX_DEPTH],
    len: u8,
}

impl LineState {
    /// True when the line starts inside a multi-line string or comment
    /// (bracket matching and auto-indent skip such lines).
    pub fn in_string_or_comment(&self) -> bool {
        let Some(top) = self.top(0) else { return false };
        match top {
            Frame::BlockComment { .. }
            | Frame::Str { .. }
            | Frame::RawStr { .. }
            | Frame::CppRawStr { .. }
            | Frame::ShDouble
            | Frame::ShHeredoc { .. }
            | Frame::MarkupComment
            | Frame::MarkupCdata
            | Frame::YamlBlock { .. } => true,
            Frame::RustAttr { string, .. } => string != 0,
            Frame::PyStr { mode, .. } => {
                !matches!(mode, py_mode::EXPR | py_mode::NESTED_EXPR)
            }
            Frame::JsTemplate { braces } => braces == 0,
            Frame::MarkupTag { quote, .. } => quote != 0,
            _ => false,
        }
    }

    /// True for the state at the start of a file.
    pub fn is_initial(&self) -> bool {
        self.len == 0
    }

    /// How many frames are on the stack.
    pub(crate) fn len(&self) -> usize {
        self.len as usize
    }

    /// The frame at `index`, counted from the bottom of the stack.
    pub(crate) fn get(&self, index: usize) -> Option<Frame> {
        if index < self.len() { self.frames.get(index).copied() } else { None }
    }

    /// The innermost frame, unless the stack holds no frame above `base`.
    pub(crate) fn top(&self, base: usize) -> Option<Frame> {
        let len = self.len();
        if len > base { self.frames.get(len - 1).copied() } else { None }
    }

    /// Open a construct. Returns `false`, leaving the stack untouched, when
    /// it is full.
    pub(crate) fn push(&mut self, frame: Frame) -> bool {
        let len = self.len();
        match self.frames.get_mut(len) {
            Some(slot) => {
                *slot = frame;
                self.len += 1;
                true
            }
            None => false,
        }
    }

    /// Close the innermost construct, unless the stack holds no frame above
    /// `base`.
    pub(crate) fn pop(&mut self, base: usize) {
        let len = self.len();
        if len > base {
            if let Some(slot) = self.frames.get_mut(len - 1) {
                *slot = Frame::Empty;
            }
            self.len -= 1;
        }
    }

    /// Replace the innermost frame, unless the stack holds no frame above
    /// `base`.
    pub(crate) fn set_top(&mut self, base: usize, frame: Frame) {
        let len = self.len();
        if len > base
            && let Some(slot) = self.frames.get_mut(len - 1)
        {
            *slot = frame;
        }
    }

    /// Replace the frame at `index`, if there is one.
    pub(crate) fn set(&mut self, index: usize, frame: Frame) {
        if index < self.len()
            && let Some(slot) = self.frames.get_mut(index)
        {
            *slot = frame;
        }
    }

    /// Drop every frame at `len` and above.
    pub(crate) fn truncate(&mut self, len: usize) {
        while self.len() > len {
            self.pop(len);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_frame_is_eight_bytes_and_a_state_has_no_heap_part() {
        assert_eq!(std::mem::size_of::<Frame>(), 8);
        assert!(std::mem::size_of::<LineState>() <= 8 * MAX_DEPTH + 8);
    }

    #[test]
    fn the_stack_respects_its_base_and_its_capacity() {
        let mut state = LineState::default();
        assert!(state.is_initial());
        assert_eq!(state.top(0), None);
        for depth in 0..MAX_DEPTH {
            assert!(state.push(Frame::JsTemplate { braces: depth as u16 }));
        }
        assert!(!state.push(Frame::ShDouble), "a full stack refuses a frame");
        assert_eq!(state.len(), MAX_DEPTH);
        assert_eq!(state.top(0), Some(Frame::JsTemplate { braces: 7 }));
        assert_eq!(state.top(MAX_DEPTH), None, "nothing above the base");
        state.pop(MAX_DEPTH);
        assert_eq!(state.len(), MAX_DEPTH, "a pop never reaches below the base");
        state.set_top(0, Frame::ShBacktick);
        assert_eq!(state.top(0), Some(Frame::ShBacktick));
        assert_eq!(state.get(0), Some(Frame::JsTemplate { braces: 0 }));
        assert_eq!(state.get(MAX_DEPTH), None);
        state.truncate(0);
        assert_eq!(state, LineState::default(), "popped slots are cleared");
    }

    #[test]
    fn strings_and_comments_are_reported_but_code_inside_them_is_not() {
        let with = |frame| {
            let mut state = LineState::default();
            state.push(frame);
            state
        };
        assert!(!LineState::default().in_string_or_comment());
        assert!(with(Frame::BlockComment { depth: 1, doc: false }).in_string_or_comment());
        assert!(with(Frame::RawStr { hashes: 2 }).in_string_or_comment());
        assert!(with(Frame::JsTemplate { braces: 0 }).in_string_or_comment());
        assert!(!with(Frame::JsTemplate { braces: 1 }).in_string_or_comment());
        assert!(!with(Frame::MdBody { para: true }).in_string_or_comment());
        assert!(
            !with(Frame::MdFence { ch: b'`', len: 3, lang: Language::Rust, quoted: false })
                .in_string_or_comment()
        );
        let mut nested = with(Frame::MdFence {
            ch: b'`',
            len: 3,
            lang: Language::Rust,
            quoted: false,
        });
        nested.push(Frame::BlockComment { depth: 2, doc: true });
        assert!(nested.in_string_or_comment(), "the innermost frame decides");
    }
}
