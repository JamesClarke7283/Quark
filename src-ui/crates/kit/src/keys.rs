// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! Keyboard chords: parsing the notation used in the keymap
//! (`Mod+Shift+P`), recognising them in key events, and naming them for
//! menus and tooltips.

use crate::util::is_mac;

/// A key with modifiers. `Mod` in the textual notation is the platform's
/// main modifier: Command on Apple systems, Control elsewhere.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Chord {
    pub ctrl: bool,
    pub shift: bool,
    pub alt: bool,
    pub meta: bool,
    /// Normalised key name: `A`…`Z`, `0`…`9`, punctuation as typed without
    /// Shift, or a named key (`Enter`, `Escape`, `F5`, `ArrowUp`, `Space` …).
    pub key: String,
}

impl Chord {
    /// Parse `Mod+Shift+P`, `Ctrl+Alt+Delete`, `F5`. Case-insensitive
    /// modifiers; `None` when there is no key or an unknown modifier.
    ///
    /// A chord can be limited to one kind of system by a prefix: `mac:Ctrl+-`
    /// exists on Apple systems only, `pc:Alt+Left` everywhere else. That is
    /// for defaults that would collide with what the other system uses the
    /// keys for.
    pub fn parse(text: &str) -> Option<Chord> {
        Self::parse_for(text, is_mac())
    }

    fn parse_for(text: &str, mac: bool) -> Option<Chord> {
        let text = text.trim();
        let text = match (text.strip_prefix("mac:"), text.strip_prefix("pc:")) {
            (Some(rest), _) if mac => rest,
            (_, Some(rest)) if !mac => rest,
            (None, None) => text,
            _ => return None,
        };
        let mut chord = Chord {
            ctrl: false,
            shift: false,
            alt: false,
            meta: false,
            key: String::new(),
        };
        // A trailing "+" is the plus key itself ("Ctrl++").
        let (text, plus_key) = match text.strip_suffix("++") {
            Some(rest) => (rest, true),
            None if text == "+" => ("", true),
            None => (text, false),
        };
        let mut parts: Vec<&str> = text
            .split('+')
            .map(str::trim)
            .filter(|part| !part.is_empty())
            .collect();
        if plus_key {
            parts.push("+");
        }
        let (key, modifiers) = parts.split_last()?;
        for modifier in modifiers {
            match modifier.to_ascii_lowercase().as_str() {
                "mod" if mac => chord.meta = true,
                "mod" => chord.ctrl = true,
                "ctrl" | "control" => chord.ctrl = true,
                "shift" => chord.shift = true,
                "alt" | "option" | "opt" => chord.alt = true,
                "cmd" | "command" | "meta" | "super" | "win" => chord.meta = true,
                _ => return None,
            }
        }
        chord.key = normalise_key(key);
        (!chord.key.is_empty()).then_some(chord)
    }

    /// The chord a key event represents; `None` for a bare modifier press.
    pub fn from_event(event: &web_sys::KeyboardEvent) -> Option<Chord> {
        let key = key_of(&event.key(), &event.code(), event.shift_key())?;
        Some(Chord {
            ctrl: event.ctrl_key(),
            shift: event.shift_key(),
            alt: event.alt_key(),
            meta: event.meta_key(),
            key,
        })
    }

    /// Whether this chord has no modifier other than Shift (so typing it in
    /// a text field would insert text).
    pub fn is_plain(&self) -> bool {
        !self.ctrl && !self.alt && !self.meta
    }

    /// How the chord is written in menus: `Ctrl+Shift+P`, or `⇧⌘P` on Apple
    /// systems.
    pub fn display(&self) -> String {
        self.display_for(is_mac())
    }

    fn display_for(&self, mac: bool) -> String {
        let key = display_key(&self.key, mac);
        if mac {
            let mut text = String::new();
            for (held, symbol) in [
                (self.ctrl, '⌃'),
                (self.alt, '⌥'),
                (self.shift, '⇧'),
                (self.meta, '⌘'),
            ] {
                if held {
                    text.push(symbol);
                }
            }
            text.push_str(&key);
            text
        } else {
            let mut parts: Vec<&str> = Vec::new();
            for (held, name) in [
                (self.ctrl, "Ctrl"),
                (self.meta, "Super"),
                (self.alt, "Alt"),
                (self.shift, "Shift"),
            ] {
                if held {
                    parts.push(name);
                }
            }
            parts.push(&key);
            parts.join("+")
        }
    }

    /// The portable notation, the inverse of [`Chord::parse`] (using `Ctrl`
    /// and `Cmd` explicitly).
    pub fn notation(&self) -> String {
        let mut parts: Vec<&str> = Vec::new();
        for (held, name) in [
            (self.ctrl, "Ctrl"),
            (self.meta, "Cmd"),
            (self.alt, "Alt"),
            (self.shift, "Shift"),
        ] {
            if held {
                parts.push(name);
            }
        }
        parts.push(&self.key);
        parts.join("+")
    }
}

/// How a chord in keymap notation is shown to the user; the text itself when
/// it cannot be parsed.
pub fn display_chord(notation: &str) -> String {
    Chord::parse(notation)
        .map(|chord| chord.display())
        .unwrap_or_else(|| notation.to_owned())
}

fn normalise_key(key: &str) -> String {
    let lower = key.to_ascii_lowercase();
    match lower.as_str() {
        "esc" | "escape" => "Escape".into(),
        "enter" | "return" => "Enter".into(),
        "space" | "spacebar" => "Space".into(),
        "tab" => "Tab".into(),
        "backspace" => "Backspace".into(),
        "del" | "delete" => "Delete".into(),
        "ins" | "insert" => "Insert".into(),
        "home" => "Home".into(),
        "end" => "End".into(),
        "pageup" | "pgup" => "PageUp".into(),
        "pagedown" | "pgdn" => "PageDown".into(),
        "up" | "arrowup" => "ArrowUp".into(),
        "down" | "arrowdown" => "ArrowDown".into(),
        "left" | "arrowleft" => "ArrowLeft".into(),
        "right" | "arrowright" => "ArrowRight".into(),
        "backquote" => "`".into(),
        "plus" => "+".into(),
        "minus" => "-".into(),
        "comma" => ",".into(),
        "period" => ".".into(),
        "slash" => "/".into(),
        "backslash" => "\\".into(),
        _ if lower.len() > 1 && lower.starts_with('f') && lower[1..].parse::<u8>().is_ok() => {
            lower.to_uppercase()
        }
        _ if key.chars().count() == 1 => key.to_uppercase(),
        _ => String::new(),
    }
}

/// Normalised key name from a key event's `key` and `code`.
///
/// A chord is named by what the key says on the user's keyboard wherever
/// that can be told: `Ctrl+S` is the key that types "s", wherever a layout
/// puts it (Dvorak has it where QWERTY has the semicolon), and `Ctrl+,` is
/// the key that types a comma. The position on the keyboard decides only
/// where the produced character cannot: for digits (AZERTY types them with
/// Shift), for punctuation while Shift is held (`~` is `` Shift+` ``) and
/// for layouts without Latin letters.
fn key_of(key: &str, code: &str, shift: bool) -> Option<String> {
    match key {
        "Control" | "Shift" | "Alt" | "Meta" | "AltGraph" | "CapsLock" | "NumLock"
        | "ScrollLock" | "OS" | "Hyper" | "Super" | "Fn" | "Dead" | "Unidentified" | "Process"
        | "Compose" => return None,
        " " => return Some("Space".into()),
        "Esc" => return Some("Escape".into()),
        "Del" => return Some("Delete".into()),
        "Up" => return Some("ArrowUp".into()),
        "Down" => return Some("ArrowDown".into()),
        "Left" => return Some("ArrowLeft".into()),
        "Right" => return Some("ArrowRight".into()),
        _ => {}
    }
    let produced = {
        let mut chars = key.chars();
        match (chars.next(), chars.next()) {
            (Some(c), None) => Some(c),
            _ => None,
        }
    };
    if let Some(letter) = produced.filter(char::is_ascii_alphabetic) {
        return Some(letter.to_ascii_uppercase().to_string());
    }
    if let Some(digit) = code
        .strip_prefix("Digit")
        .or_else(|| code.strip_prefix("Numpad"))
        && digit.len() == 1
        && digit.as_bytes()[0].is_ascii_digit()
    {
        return Some(digit.to_owned());
    }
    match code {
        "NumpadAdd" => return Some("+".into()),
        "NumpadSubtract" => return Some("-".into()),
        _ => {}
    }
    if let Some(mark) = produced.filter(|c| c.is_ascii_punctuation())
        && !shift
    {
        return Some(mark.to_string());
    }
    // Punctuation typed with Shift, or by a layout that puts something
    // else on the key, is named by its place on the keyboard.
    let by_code = match code {
        "Backquote" => Some("`"),
        "Minus" => Some("-"),
        "Equal" => Some("="),
        "BracketLeft" => Some("["),
        "BracketRight" => Some("]"),
        "Backslash" => Some("\\"),
        "Semicolon" => Some(";"),
        "Quote" => Some("'"),
        "Comma" => Some(","),
        "Period" => Some("."),
        "Slash" => Some("/"),
        _ => None,
    };
    if let Some(name) = by_code {
        return Some(name.to_owned());
    }
    // A letter key of a layout without Latin letters.
    if let Some(letter) = code.strip_prefix("Key")
        && letter.len() == 1
    {
        return Some(letter.to_owned());
    }
    match produced {
        Some(c) => Some(c.to_uppercase().collect()),
        None if key.is_empty() => None,
        None => Some(key.to_owned()),
    }
}

fn display_key(key: &str, mac: bool) -> String {
    match key {
        "ArrowUp" => "↑".into(),
        "ArrowDown" => "↓".into(),
        "ArrowLeft" => "←".into(),
        "ArrowRight" => "→".into(),
        "Enter" if mac => "↩".into(),
        "Backspace" if mac => "⌫".into(),
        "Delete" if mac => "⌦".into(),
        "Escape" => "Esc".into(),
        "PageUp" => "PgUp".into(),
        "PageDown" => "PgDn".into(),
        other => other.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chord(text: &str) -> Chord {
        Chord::parse_for(text, false).unwrap()
    }

    #[test]
    fn parsing() {
        let c = chord("Mod+Shift+P");
        assert!(c.ctrl && c.shift && !c.alt && !c.meta);
        assert_eq!(c.key, "P");
        let c = Chord::parse_for("Mod+Shift+P", true).unwrap();
        assert!(c.meta && !c.ctrl);
        assert_eq!(chord("ctrl+`").key, "`");
        assert_eq!(chord("F5").key, "F5");
        assert_eq!(chord("shift+f12").key, "F12");
        assert_eq!(chord("Alt+Up").key, "ArrowUp");
        assert_eq!(chord("Ctrl+,").key, ",");
        assert_eq!(chord("Ctrl++").key, "+");
        assert_eq!(chord("Ctrl+Space").key, "Space");
        assert_eq!(chord("esc").key, "Escape");
        assert!(Chord::parse_for("", false).is_none());
        assert!(Chord::parse_for("Hyper+X", false).is_none());
        assert!(Chord::parse_for("Ctrl+NotAKey", false).is_none());
    }

    #[test]
    fn a_chord_can_belong_to_one_kind_of_system() {
        assert_eq!(
            Chord::parse_for("pc:Alt+Left", false),
            Some(chord("Alt+Left"))
        );
        assert!(Chord::parse_for("pc:Alt+Left", true).is_none());
        assert!(Chord::parse_for("mac:Ctrl+-", false).is_none());
        let mac = Chord::parse_for("mac:Ctrl+-", true).unwrap();
        assert!(mac.ctrl && !mac.meta);
        assert_eq!(mac.key, "-");
    }

    #[test]
    fn events() {
        assert_eq!(key_of("p", "KeyP", false).as_deref(), Some("P"));
        assert_eq!(key_of("P", "KeyP", true).as_deref(), Some("P"));
        assert_eq!(key_of("з", "KeyP", false).as_deref(), Some("P"));
        assert_eq!(key_of("~", "Backquote", true).as_deref(), Some("`"));
        assert_eq!(key_of("!", "Digit1", true).as_deref(), Some("1"));
        assert_eq!(key_of("?", "Slash", true).as_deref(), Some("/"));
        assert_eq!(key_of(" ", "Space", false).as_deref(), Some("Space"));
        assert_eq!(key_of("Enter", "Enter", false).as_deref(), Some("Enter"));
        assert_eq!(key_of("F5", "F5", false).as_deref(), Some("F5"));
        assert_eq!(
            key_of("ArrowUp", "ArrowUp", false).as_deref(),
            Some("ArrowUp")
        );
        assert_eq!(key_of("Shift", "ShiftLeft", true), None);
        assert_eq!(key_of("Control", "ControlLeft", false), None);
    }

    #[test]
    fn chords_follow_the_keyboard_layout() {
        // Dvorak types "s" where QWERTY has the semicolon.
        assert_eq!(key_of("s", "Semicolon", false).as_deref(), Some("S"));
        // AZERTY: "m" on the semicolon key, a comma on the M key, digits
        // only with Shift.
        assert_eq!(key_of("m", "Semicolon", false).as_deref(), Some("M"));
        assert_eq!(key_of(",", "KeyM", false).as_deref(), Some(","));
        assert_eq!(key_of("&", "Digit1", false).as_deref(), Some("1"));
        // QWERTZ: the minus is where QWERTY has the slash, the plus needs
        // no Shift.
        assert_eq!(key_of("-", "Slash", false).as_deref(), Some("-"));
        assert_eq!(key_of("+", "BracketRight", false).as_deref(), Some("+"));
        // US: the plus is Shift+=.
        assert_eq!(key_of("+", "Equal", true).as_deref(), Some("="));
        assert_eq!(key_of("=", "Equal", false).as_deref(), Some("="));
        assert_eq!(key_of("+", "NumpadAdd", false).as_deref(), Some("+"));
        // Option on Apple keyboards types symbols: the key keeps its name.
        assert_eq!(key_of("∫", "KeyB", false).as_deref(), Some("B"));
        // A key whose position is not known is named by what it types.
        assert_eq!(key_of(".", "", false).as_deref(), Some("."));
        assert_eq!(key_of("é", "", false).as_deref(), Some("É"));
    }

    #[test]
    fn display() {
        assert_eq!(chord("Mod+Shift+P").display_for(false), "Ctrl+Shift+P");
        assert_eq!(
            Chord::parse_for("Mod+Shift+P", true)
                .unwrap()
                .display_for(true),
            "⇧⌘P"
        );
        assert_eq!(chord("Alt+Up").display_for(false), "Alt+↑");
        assert_eq!(chord("Escape").display_for(false), "Esc");
        assert_eq!(chord("Ctrl+Shift+P").notation(), "Ctrl+Shift+P");
        assert_eq!(
            Chord::parse_for(&chord("Ctrl+Alt+F5").notation(), false),
            Some(chord("Ctrl+Alt+F5"))
        );
    }
}
