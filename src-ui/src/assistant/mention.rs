// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! Completing what a message points at while it is typed: `@` for a file or
//! a folder of the workspace, `$` for a skill.
//!
//! This is a convenience and nothing more. What a message points at is
//! worked out by the backend from the text that is sent, so a mention typed
//! by hand counts exactly like one picked from the list.

use leptos::prelude::*;
use quark_protocol::{ai::AiSkill, fs::PathMatch};

/// What a mention names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// `@`: a file or folder.
    Path,
    /// `$`: a skill.
    Skill,
}

/// The mention the caret is in: its sign, and what has been typed after it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Trigger {
    pub kind: Kind,
    /// Where the sign is in the draft, in bytes.
    pub start: usize,
    /// Where the caret is, in bytes.
    pub end: usize,
    /// What follows the sign up to the caret, without an opening quote.
    pub query: String,
    /// The mention was opened as `@"`, for a path with spaces in it.
    pub quoted: bool,
}

/// One entry of the list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Item {
    Path(PathMatch),
    Skill(AiSkill),
}

/// The longest mention that is still completed; longer and it is prose.
const MAX_QUERY: usize = 200;

/// The byte index in `text` of the UTF-16 offset `units`, which is how a
/// text field counts its caret.
pub fn byte_index(text: &str, units: usize) -> usize {
    let mut seen = 0;
    for (index, c) in text.char_indices() {
        if seen >= units {
            return index;
        }
        seen += c.len_utf16();
    }
    text.len()
}

/// The UTF-16 offset of the byte index `byte` of `text`.
pub fn utf16_index(text: &str, byte: usize) -> usize {
    text[..byte.min(text.len())].encode_utf16().count()
}

/// Whether a mention can start after `before`: at the beginning, after white
/// space or after an opening bracket or quote. The backend applies the same
/// rule to the message.
fn can_start(before: Option<char>) -> bool {
    before
        .is_none_or(|c| c.is_whitespace() || matches!(c, '(' | '[' | '{' | '<' | '"' | '\'' | '`'))
}

/// The mention that the caret, at byte `caret` of `text`, is typing.
pub fn trigger(text: &str, caret: usize) -> Option<Trigger> {
    let before = text.get(..caret)?;
    // The word the caret is at the end of.
    let word_start = before
        .char_indices()
        .rev()
        .find(|(_, c)| c.is_whitespace())
        .map(|(index, c)| index + c.len_utf8())
        .unwrap_or(0);
    let word = &before[word_start..];
    let plain = word.char_indices().find_map(|(offset, sign)| {
        let kind = match sign {
            '@' => Kind::Path,
            '$' => Kind::Skill,
            _ => return None,
        };
        let start = word_start + offset;
        if !can_start(before[..start].chars().next_back()) {
            return None;
        }
        let query = &before[start + 1..];
        let fits = match kind {
            Kind::Path => !query.starts_with('"'),
            Kind::Skill => query
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | ':')),
        };
        fits.then(|| Trigger {
            kind,
            start,
            end: caret,
            query: query.to_owned(),
            quoted: false,
        })
    });
    // `@"` opens a path that may hold spaces, up to the closing quote.
    let quoted = || {
        let line_start = before.rfind('\n').map(|index| index + 1).unwrap_or(0);
        let start = line_start + before[line_start..].rfind("@\"")?;
        let query = &before[start + 2..];
        (!query.contains('"') && can_start(before[..start].chars().next_back())).then(|| Trigger {
            kind: Kind::Path,
            start,
            end: caret,
            query: query.to_owned(),
            quoted: true,
        })
    };
    plain
        .or_else(quoted)
        .filter(|trigger| trigger.query.len() <= MAX_QUERY)
}

/// The draft once the mention at `trigger` names `item`, and where the caret
/// belongs then. A folder is left open, so that what is in it can be picked
/// next; everything else is closed off with a space.
pub fn complete(text: &str, trigger: &Trigger, item: &Item) -> (String, usize) {
    let mut end = trigger.end.min(text.len());
    // A quote that closes the mention being replaced goes with it.
    if trigger.quoted && text[end..].starts_with('"') {
        end += 1;
    }
    let after = &text[end..];
    let (mention, open) = match item {
        Item::Skill(skill) => (format!("${}", skill.name), false),
        Item::Path(found) => {
            let spaced = found.rel_path.contains(char::is_whitespace);
            match (spaced, found.is_dir) {
                (false, is_dir) => (format!("@{}", found.rel_path), is_dir),
                (true, false) => (format!("@\"{}\"", found.rel_path), false),
                // The caret stays inside the quotes of a folder.
                (true, true) => (format!("@\"{}", found.rel_path), true),
            }
        }
    };
    let mut next = String::with_capacity(text.len() + mention.len() + 2);
    next.push_str(&text[..trigger.start]);
    next.push_str(&mention);
    let caret;
    if open {
        caret = next.len();
        if mention.starts_with("@\"") {
            next.push('"');
        }
    } else {
        if !after.starts_with(char::is_whitespace) {
            next.push(' ');
            caret = next.len();
        } else {
            caret = next.len() + after.chars().next().map_or(0, char::len_utf8);
        }
    }
    next.push_str(after);
    (next, caret)
}

/// The skills whose name or description has `query` in it, those whose name
/// starts with it first.
pub fn matching_skills(skills: Vec<AiSkill>, query: &str, limit: usize) -> Vec<Item> {
    let needle = query.to_lowercase();
    let mut found: Vec<(u8, AiSkill)> = skills
        .into_iter()
        .filter_map(|skill| {
            let name = skill.name.to_lowercase();
            let rank = if name.starts_with(&needle) {
                0
            } else if name.contains(&needle) {
                1
            } else if skill.description.to_lowercase().contains(&needle) {
                2
            } else {
                return None;
            };
            Some((rank, skill))
        })
        .collect();
    found.sort_by(|a, b| (a.0, &a.1.name).cmp(&(b.0, &b.1.name)));
    found
        .into_iter()
        .take(limit)
        .map(|(_, skill)| Item::Skill(skill))
        .collect()
}

/// `text` with the characters at `marks` emphasised.
fn marked(text: &str, first: u32, marks: &[u32]) -> impl IntoView + use<> {
    let mut parts: Vec<(String, bool)> = Vec::new();
    for (index, c) in text.chars().enumerate() {
        let strong = marks.binary_search(&(first + index as u32)).is_ok();
        match parts.last_mut() {
            Some((run, was_strong)) if *was_strong == strong => run.push(c),
            _ => parts.push((c.to_string(), strong)),
        }
    }
    parts
        .into_iter()
        .map(|(run, strong)| {
            if strong {
                view! { <b class="font-[720] text-primary">{run}</b> }.into_any()
            } else {
                run.into_any()
            }
        })
        .collect_view()
}

/// One row of the list: a path with its folder set back, or a skill with
/// what it is for.
fn row(item: &Item) -> impl IntoView + use<> {
    match item {
        Item::Path(found) => {
            let path = found.rel_path.trim_end_matches('/');
            let (parent, name) = match path.rsplit_once('/') {
                Some((parent, name)) => (format!("{parent}/"), name.to_owned()),
                None => (String::new(), path.to_owned()),
            };
            let name_start = parent.chars().count() as u32;
            view! {
                <span class="icon" aria-hidden="true">{if found.is_dir { "folder" } else { "description" }}</span>
                <span class="min-w-0 flex-none truncate">{marked(&name, name_start, &found.indices)}</span>
                <span class="min-w-0 flex-1 truncate text-xs text-on-surface-variant">{marked(&parent, 0, &found.indices)}</span>
                {found
                    .is_dir
                    .then(|| view! { <span class="icon flex-none text-[1rem]" aria-hidden="true">"chevron_right"</span> })}
            }
            .into_any()
        }
        Item::Skill(skill) => view! {
            <span class="icon" aria-hidden="true">"menu_book"</span>
            <span class="flex-none font-mono text-[0.8125rem]">{format!("${}", skill.name)}</span>
            <span class="min-w-0 flex-1 truncate text-xs text-on-surface-variant">{skill.description.clone()}</span>
        }
        .into_any(),
    }
}

/// The list of what the mention being typed could name. It sits above the
/// composer, inside the assistant's panel, so that it is never covered by the
/// browser pane next to it.
#[component]
pub fn MentionList(
    /// The entries, best first.
    #[prop(into)]
    items: Signal<Vec<Item>>,
    /// The entry that Enter takes.
    #[prop(into)]
    selected: Signal<usize>,
    kind: Kind,
    /// Called with the index of the entry that was picked.
    #[prop(into)]
    on_pick: Callback<usize>,
) -> impl IntoView {
    let label = match kind {
        Kind::Path => "Files and folders",
        Kind::Skill => "Skills",
    };
    view! {
        <div
            class="menu absolute right-0 bottom-full left-0 z-10 mb-1.5 max-h-80 max-w-none"
            style="--menu-origin: bottom left"
            role="listbox"
            aria-label=label
            // Picking with the pointer must not take the caret out of the
            // message.
            on:mousedown=|event| event.prevent_default()
        >
            {move || {
                items
                    .get()
                    .into_iter()
                    .enumerate()
                    .map(|(index, item)| {
                        view! {
                            <button
                                type="button"
                                class="menu-item state"
                                role="option"
                                tabindex="-1"
                                aria-selected=move || if selected.get() == index { "true" } else { "false" }
                                on:click=move |_| on_pick.run(index)
                            >
                                {row(&item)}
                            </button>
                        }
                    })
                    .collect_view()
            }}
        </div>
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at_end(text: &str) -> Option<Trigger> {
        trigger(text, text.len())
    }

    fn path(rel: &str, is_dir: bool) -> Item {
        Item::Path(PathMatch {
            rel_path: rel.to_owned(),
            is_dir,
            indices: Vec::new(),
        })
    }

    fn skill(name: &str, description: &str) -> AiSkill {
        AiSkill {
            name: name.to_owned(),
            description: description.to_owned(),
            ..AiSkill::default()
        }
    }

    #[test]
    fn the_mention_under_the_caret_is_found() {
        let found = at_end("Explain @src/ma").unwrap();
        assert_eq!(
            (found.kind, found.start, found.query.as_str()),
            (Kind::Path, 8, "src/ma")
        );
        assert!(!found.quoted);
        assert_eq!(at_end("@").unwrap().query, "");
        assert_eq!(at_end("see (@README").unwrap().query, "README");
        let skill = at_end("use $rel").unwrap();
        assert_eq!(
            (skill.kind, skill.start, skill.query.as_str()),
            (Kind::Skill, 4, "rel")
        );
        assert_eq!(at_end("$").unwrap().kind, Kind::Skill);
        // A path may hold a dollar sign, and the other way round.
        assert_eq!(at_end("@a$b").unwrap().query, "a$b");
        // Only up to the caret counts, and the caret must be in the mention.
        let middle = trigger("@src/main.rs and more", 4).unwrap();
        assert_eq!((middle.query.as_str(), middle.end), ("src", 4));
        assert_eq!(trigger("@src and more", 9), None);
        // Not mentions.
        for text in [
            "mail me@example",
            "price$5",
            "plain text",
            "",
            "echo $(pwd",
            "$HOME/x",
            "a @ b",
        ] {
            assert_eq!(at_end(text), None, "{text}");
        }
        // Quoted paths run over spaces until their closing quote.
        let quoted = at_end("open @\"my docs/pl").unwrap();
        assert_eq!(
            (quoted.start, quoted.query.as_str(), quoted.quoted),
            (5, "my docs/pl", true)
        );
        assert_eq!(at_end("open @\"my docs/plan.md\" now"), None);
        assert_eq!(at_end("first line @\"a\nsecond b"), None);
        assert_eq!(at_end(&format!("@{}", "x".repeat(300))), None);
        // Positions are bytes, also after text that is not ASCII.
        let accented = at_end("café @src").unwrap();
        assert_eq!(accented.start, "café ".len());
    }

    #[test]
    fn carets_are_converted_between_bytes_and_utf16() {
        let text = "a😀é@x";
        assert_eq!(byte_index(text, 0), 0);
        assert_eq!(byte_index(text, 1), 1);
        assert_eq!(byte_index(text, 3), 5);
        assert_eq!(byte_index(text, 4), 7);
        assert_eq!(byte_index(text, 99), text.len());
        for byte in [0, 1, 5, 7, 8, text.len()] {
            assert_eq!(byte_index(text, utf16_index(text, byte)), byte);
        }
    }

    #[test]
    fn a_pick_replaces_what_was_typed() {
        let complete_at_end = |text: &str, item: &Item| {
            let found = at_end(text).unwrap();
            complete(text, &found, item)
        };
        // A file is closed off with a space, the caret behind it.
        assert_eq!(
            complete_at_end("Explain @src/ma", &path("src/main.rs", false)),
            ("Explain @src/main.rs ".to_owned(), 21)
        );
        // A folder stays open for what is in it.
        assert_eq!(
            complete_at_end("@sr", &path("src/", true)),
            ("@src/".to_owned(), 5)
        );
        // In the middle of a message the rest stays, without a second space.
        let text = "Read @REA and report";
        let found = trigger(text, 9).unwrap();
        assert_eq!(
            complete(text, &found, &path("README.md", false)),
            ("Read @README.md and report".to_owned(), 16)
        );
        // Names with spaces are quoted; inside a quoted folder the caret
        // stays before the closing quote, which the next pick replaces.
        assert_eq!(
            complete_at_end("@pl", &path("my docs/plan v2.md", false)),
            ("@\"my docs/plan v2.md\" ".to_owned(), 22)
        );
        let (opened, caret) = complete_at_end("@my", &path("my docs/", true));
        assert_eq!((opened.as_str(), caret), ("@\"my docs/\"", 10));
        let inside = trigger(&opened, caret).unwrap();
        assert_eq!((inside.query.as_str(), inside.quoted), ("my docs/", true));
        assert_eq!(
            complete(&opened, &inside, &path("my docs/plan v2.md", false)),
            ("@\"my docs/plan v2.md\" ".to_owned(), 22)
        );
        // A skill.
        assert_eq!(
            complete_at_end("use $rel", &Item::Skill(skill("release-notes", ""))),
            ("use $release-notes ".to_owned(), 19)
        );
    }

    #[test]
    fn skills_are_matched_by_name_first() {
        let all = vec![
            skill("pdf-forms", "Fill in PDF forms."),
            skill("release-notes", "Write notes; can export a pdf."),
            skill("tidy", "Sort the imports."),
            skill("my-pdf", "Mine."),
        ];
        let names = |query: &str| -> Vec<String> {
            matching_skills(all.clone(), query, 10)
                .into_iter()
                .map(|item| match item {
                    Item::Skill(skill) => skill.name,
                    Item::Path(_) => unreachable!("only skills are matched"),
                })
                .collect()
        };
        assert_eq!(names(""), ["my-pdf", "pdf-forms", "release-notes", "tidy"]);
        assert_eq!(names("PDF"), ["pdf-forms", "my-pdf", "release-notes"]);
        assert_eq!(names("zzz"), Vec::<String>::new());
        assert_eq!(matching_skills(all.clone(), "", 2).len(), 2);
    }
}
