// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! The embedded browser pane.

use serde::{Deserialize, Serialize};

/// Where the native webview sits, in logical pixels relative to the window's
/// content area.
#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize, Deserialize)]
pub struct BrowserBounds {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

/// Payload of [`crate::events::BROWSER_STATE`].
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct BrowserState {
    /// False until the pane has been opened once.
    pub open: bool,
    pub url: String,
    pub title: String,
    pub loading: bool,
}

/// One line captured from the page's console.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConsoleEntry {
    /// `log`, `info`, `warn`, `error` or `exception`.
    pub level: String,
    pub text: String,
    pub time_ms: u64,
}

/// A note the user pinned to something on a page in the browser pane.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct PageAnnotation {
    /// The number on its mark, counted from 1 for as long as the pane lives.
    pub number: u32,
    /// What the user wrote.
    pub note: String,
    /// The address of the page it is on.
    #[serde(default)]
    pub url: String,
    /// A CSS selector that finds the element it is pinned to.
    #[serde(default)]
    pub selector: String,
    /// The element in short: its tag with id and classes, as in
    /// `button#save.primary`.
    #[serde(default)]
    pub element: String,
    /// What the element says, shortened.
    #[serde(default)]
    pub text: String,
}

/// The notes pinned to pages in the browser pane, and whether the pane is
/// taking more.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Annotations {
    /// A click on the page pins a note, rather than doing what clicks do.
    pub picking: bool,
    #[serde(default)]
    pub notes: Vec<PageAnnotation>,
}

impl Annotations {
    /// The notes as the assistant is given them. What an element is called
    /// and says comes from the page; the notes are the user's.
    pub fn for_assistant(&self) -> String {
        let mut out = String::from(
            "Notes the user pinned to elements of a page in the browser pane. Each names the \
             element (as the page describes it) and a CSS selector that finds it.\n",
        );
        let mut page = "";
        for note in &self.notes {
            if note.url != page {
                page = &note.url;
                out.push_str(&format!("\nPage: {page}\n"));
            }
            out.push_str(&format!("{}. {}\n", note.number, note.note.trim()));
            let said = if note.text.is_empty() {
                String::new()
            } else {
                format!(" \u{201c}{}\u{201d}", note.text)
            };
            out.push_str(&format!(
                "   on {}{said}\n   selector: {}\n",
                note.element, note.selector
            ));
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn notes_are_told_page_by_page() {
        let note = |number: u32, url: &str, note: &str, text: &str| PageAnnotation {
            number,
            note: note.into(),
            url: url.into(),
            selector: format!("#e{number}"),
            element: "button.primary".into(),
            text: text.into(),
        };
        let told = Annotations {
            picking: false,
            notes: vec![
                note(1, "http://localhost:3000/", " make this blue ", "Save"),
                note(2, "http://localhost:3000/", "too close to the edge", ""),
                note(3, "http://localhost:3000/settings", "wrong label", "Sav"),
            ],
        }
        .for_assistant();
        assert_eq!(told.matches("Page: ").count(), 2, "{told}");
        assert!(
            told.contains(
                "1. make this blue\n   on button.primary \u{201c}Save\u{201d}\n   selector: #e1\n"
            ),
            "{told}"
        );
        assert!(
            told.contains("2. too close to the edge\n   on button.primary\n"),
            "{told}"
        );
        assert!(
            told.contains("\nPage: http://localhost:3000/settings\n3. wrong label"),
            "{told}"
        );
    }
}
