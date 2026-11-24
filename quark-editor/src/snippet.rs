// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! Parsing snippets in the LSP (TextMate) syntax: `$1`, `${1:placeholder}`,
//! `${1|one,two|}`, `$0`, `$NAME`, `${NAME:default}` and the escapes `\$`,
//! `\}` and `\\`.

/// One occurrence of a tab stop in the expanded text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Stop {
    pub number: u32,
    /// Char offsets into [`Parsed::text`].
    pub start: usize,
    pub end: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct Parsed {
    /// The text to insert, placeholders expanded.
    pub text: String,
    /// Every tab stop occurrence, in text order. There is always a `$0`.
    pub stops: Vec<Stop>,
}

/// Expand `snippet`. Every line after the first is prefixed with `indent`,
/// and a tab becomes `unit` (one level of indentation).
pub(crate) fn parse(snippet: &str, indent: &str, unit: &str) -> Parsed {
    let chars: Vec<char> = snippet
        .replace("\r\n", "\n")
        .replace('\r', "\n")
        .chars()
        .collect();
    let mut parser = Parser {
        chars: &chars,
        at: 0,
        out: Parsed::default(),
        len: 0,
        indent,
        unit,
    };
    parser.sequence(false);
    if !parser.out.stops.iter().any(|stop| stop.number == 0) {
        let end = parser.len;
        parser.out.stops.push(Stop {
            number: 0,
            start: end,
            end,
        });
    }
    parser.out
}

struct Parser<'a> {
    chars: &'a [char],
    at: usize,
    out: Parsed,
    /// Length of `out.text` in chars.
    len: usize,
    indent: &'a str,
    unit: &'a str,
}

impl Parser<'_> {
    fn push(&mut self, c: char) {
        match c {
            '\n' => {
                self.out.text.push('\n');
                self.out.text.push_str(self.indent);
                self.len += 1 + self.indent.chars().count();
            }
            '\t' => {
                self.out.text.push_str(self.unit);
                self.len += self.unit.chars().count();
            }
            _ => {
                self.out.text.push(c);
                self.len += 1;
            }
        }
    }

    fn peek(&self, ahead: usize) -> Option<char> {
        self.chars.get(self.at + ahead).copied()
    }

    /// Text and placeholders up to the end, or up to an unescaped `}` when
    /// `nested`.
    fn sequence(&mut self, nested: bool) {
        while let Some(c) = self.peek(0) {
            match c {
                '}' if nested => return,
                '\\' if matches!(self.peek(1), Some('$' | '}' | '\\')) => {
                    self.at += 1;
                    if let Some(escaped) = self.peek(0) {
                        self.push(escaped);
                    }
                    self.at += 1;
                }
                '$' => self.dollar(),
                _ => {
                    self.push(c);
                    self.at += 1;
                }
            }
        }
    }

    fn number(&mut self) -> Option<u32> {
        let start = self.at;
        let mut value = 0u32;
        while let Some(digit) = self.peek(0).and_then(|c| c.to_digit(10)) {
            value = value.saturating_mul(10).saturating_add(digit);
            self.at += 1;
        }
        (self.at > start).then_some(value)
    }

    fn name(&mut self) -> bool {
        let start = self.at;
        while self
            .peek(0)
            .is_some_and(|c| c.is_ascii_alphanumeric() || c == '_')
        {
            self.at += 1;
        }
        self.at > start
    }

    fn dollar(&mut self) {
        let dollar = self.at;
        self.at += 1;
        if let Some(number) = self.number() {
            let here = self.len;
            self.out.stops.push(Stop {
                number,
                start: here,
                end: here,
            });
            return;
        }
        if self
            .peek(0)
            .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        {
            // A variable without a default: empty.
            self.name();
            return;
        }
        if self.peek(0) != Some('{') {
            self.at = dollar + 1;
            self.push('$');
            return;
        }
        self.at += 1;
        let number = self.number();
        if number.is_none() && !self.name() {
            // Not a placeholder after all: `${` is ordinary text.
            self.at = dollar + 1;
            self.push('$');
            return;
        }
        let start = self.len;
        match self.peek(0) {
            Some(':') => {
                self.at += 1;
                self.sequence(true);
            }
            Some('|') => {
                // A choice: take the first option.
                self.at += 1;
                let mut first = true;
                while let Some(c) = self.peek(0) {
                    self.at += 1;
                    match c {
                        '|' => break,
                        ',' => first = false,
                        '\\' => {
                            if let Some(escaped) = self.peek(0) {
                                if first {
                                    self.push(escaped);
                                }
                                self.at += 1;
                            }
                        }
                        _ if first => self.push(c),
                        _ => {}
                    }
                }
            }
            Some('/') => {
                // A transform: skip to the closing brace.
                while self.peek(0).is_some_and(|c| c != '}') {
                    self.at += 1;
                }
            }
            _ => {}
        }
        if self.peek(0) == Some('}') {
            self.at += 1;
        }
        if let Some(number) = number {
            self.out.stops.push(Stop {
                number,
                start,
                end: self.len,
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stops(parsed: &Parsed) -> Vec<(u32, &str)> {
        let chars: Vec<char> = parsed.text.chars().collect();
        parsed
            .stops
            .iter()
            .map(|stop| {
                let text: String = chars[stop.start..stop.end].iter().collect();
                (stop.number, Box::leak(text.into_boxed_str()) as &str)
            })
            .collect()
    }

    #[test]
    fn placeholders_and_the_final_stop() {
        let parsed = parse("for ${1:item} in ${2:items} {\n\t$0\n}", "", "    ");
        assert_eq!(parsed.text, "for item in items {\n    \n}");
        assert_eq!(stops(&parsed), [(1, "item"), (2, "items"), (0, "")]);
    }

    #[test]
    fn a_final_stop_is_added_when_missing() {
        let parsed = parse("println!(\"$1\")", "", "\t");
        assert_eq!(parsed.text, "println!(\"\")");
        assert_eq!(stops(&parsed), [(1, ""), (0, "")]);
        assert_eq!(parsed.stops[1].start, parsed.text.chars().count());
    }

    #[test]
    fn nesting_choices_variables_and_escapes() {
        let parsed = parse(
            "${1:a ${2:b}} ${3|x,y,z|} $TM_FILENAME ${NAME:dflt} \\$5 \\} \\\\ $",
            "",
            "\t",
        );
        assert_eq!(parsed.text, "a b x  dflt $5 } \\ $");
        assert_eq!(stops(&parsed), [(2, "b"), (1, "a b"), (3, "x"), (0, "")]);
    }

    #[test]
    fn linked_stops_and_indentation() {
        let parsed = parse("<$1>\n\t$0\n</$1>", "  ", "    ");
        assert_eq!(parsed.text, "<>\n      \n  </>");
        let numbers: Vec<u32> = parsed.stops.iter().map(|stop| stop.number).collect();
        assert_eq!(numbers, [1, 0, 1]);
    }

    #[test]
    fn malformed_input_is_text() {
        assert_eq!(parse("cost: $ 5 ${ {", "", "\t").text, "cost: $ 5 ${ {");
        assert_eq!(parse("${1:unclosed", "", "\t").text, "unclosed");
        assert_eq!(parse("", "", "\t").stops.len(), 1);
    }
}
