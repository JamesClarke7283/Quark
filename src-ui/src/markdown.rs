// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! Rendering Markdown to HTML: for the preview, hover documentation and
//! the assistant's messages.
//!
//! Raw HTML in the source is shown as text, never interpreted, so that a
//! document cannot bring event handlers into the interface. Fenced code is
//! highlighted with `quark-syntax`. Images that are not remote keep their
//! path in `data-src`; the view loads them through the backend.

use std::collections::{HashMap, hash_map::Entry};

use pulldown_cmark::{CodeBlockKind, CowStr, Event, Options, Parser, Tag, TagEnd, html};
use quark_syntax::{escape_html, highlight, language_from_fence, line_to_html};

/// GitHub-style anchor slug for a Markdown heading.
fn heading_slug(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.trim().chars() {
        if c == ' ' || c == '-' {
            out.push('-');
        } else if c == '_' {
            out.push('_');
        } else if c.is_alphanumeric() {
            for lower in c.to_lowercase() {
                out.push(lower);
            }
        }
    }
    out
}

/// Give every heading without an explicit `{#id}` a unique anchor `id` so
/// `#section` links inside the document can scroll to it.
fn assign_heading_ids(events: &mut [Event<'_>]) {
    let mut used: HashMap<String, usize> = HashMap::new();
    for index in 0..events.len() {
        let explicit = match &events[index] {
            Event::Start(Tag::Heading { id, .. }) => id.as_ref().map(|s| s.to_string()),
            _ => continue,
        };
        if let Some(existing) = explicit {
            used.entry(existing).or_insert(0);
            continue;
        }
        let mut plain = String::new();
        for event in &events[index + 1..] {
            match event {
                Event::End(TagEnd::Heading(_)) => break,
                Event::Text(text) | Event::Code(text) => plain.push_str(text),
                Event::SoftBreak | Event::HardBreak => plain.push(' '),
                _ => {}
            }
        }
        let base = heading_slug(&plain);
        if base.is_empty() {
            continue;
        }
        let unique = match used.entry(base.clone()) {
            Entry::Vacant(slot) => {
                slot.insert(0);
                base
            }
            Entry::Occupied(mut slot) => {
                *slot.get_mut() += 1;
                format!("{base}-{}", *slot.get())
            }
        };
        if let Event::Start(Tag::Heading { id, .. }) = &mut events[index] {
            *id = Some(CowStr::from(unique));
        }
    }
}

/// Highlighted HTML for a block of code.
pub fn code_html(language: &str, code: &str) -> String {
    let language = language_from_fence(language);
    let code = code.strip_suffix('\n').unwrap_or(code);
    let mut out = String::with_capacity(code.len() * 2);
    for (index, (line, tokens)) in code.split('\n').zip(highlight(language, code)).enumerate() {
        if index > 0 {
            out.push('\n');
        }
        line_to_html(line, &tokens, &mut out);
    }
    out
}

/// Render Markdown as HTML.
pub fn render(source: &str) -> String {
    render_with(source, false)
}

/// Render the Markdown of a conversation: like [`render`], and every block
/// of code gets a header naming its language, with buttons to copy it and
/// to put it into the editor. The buttons carry `data-code-copy` and
/// `data-code-insert`; clicks on them are handled where the interface
/// starts (`boot::install_code_buttons`).
pub fn render_chat(source: &str) -> String {
    render_with(source, true)
}

fn render_with(source: &str, code_tools: bool) -> String {
    let options = Options::ENABLE_TABLES
        | Options::ENABLE_STRIKETHROUGH
        | Options::ENABLE_TASKLISTS
        | Options::ENABLE_FOOTNOTES
        | Options::ENABLE_HEADING_ATTRIBUTES;
    let mut events: Vec<Event<'_>> = Vec::new();
    // While inside a code block: its info string and the text so far.
    let mut code: Option<(String, String)> = None;
    for event in Parser::new_ext(source, options) {
        match event {
            Event::Start(Tag::CodeBlock(kind)) => {
                let info = match kind {
                    CodeBlockKind::Fenced(info) => info.into_string(),
                    CodeBlockKind::Indented => String::new(),
                };
                code = Some((info, String::new()));
            }
            Event::End(TagEnd::CodeBlock) => {
                if let Some((info, text)) = code.take() {
                    let language = info.split([' ', ',', '{']).next().unwrap_or("").to_owned();
                    let mut block = String::new();
                    if code_tools {
                        block.push_str("<div class=\"code-block\"><div class=\"code-head\"><span>");
                        escape_html(
                            if language.is_empty() {
                                "text"
                            } else {
                                &language
                            },
                            &mut block,
                        );
                        block.push_str(concat!(
                            "</span><span class=\"flex-1\"></span>",
                            "<button type=\"button\" data-code-insert aria-label=\"Insert at the cursor\" data-tip=\"Insert at the cursor\">",
                            "<span class=\"icon\" aria-hidden=\"true\">input</span></button>",
                            "<button type=\"button\" data-code-copy aria-label=\"Copy the code\" data-tip=\"Copy\">",
                            "<span class=\"icon\" aria-hidden=\"true\">content_copy</span></button></div>",
                        ));
                    }
                    block.push_str("<pre><code>");
                    block.push_str(&code_html(&language, &text));
                    block.push_str("</code></pre>");
                    if code_tools {
                        block.push_str("</div>");
                    }
                    events.push(Event::Html(CowStr::from(block)));
                }
            }
            Event::Text(text) if code.is_some() => {
                if let Some((_, buffer)) = code.as_mut() {
                    buffer.push_str(&text);
                }
            }
            // Raw HTML is displayed, not interpreted.
            Event::Html(raw) | Event::InlineHtml(raw) => {
                // Comments simply disappear.
                if !raw.trim_start().starts_with("<!--") {
                    events.push(Event::Text(raw));
                }
            }
            Event::Start(Tag::Image {
                link_type,
                dest_url,
                title,
                id,
            }) => {
                let remote = dest_url.starts_with("http://")
                    || dest_url.starts_with("https://")
                    || dest_url.starts_with("data:image/");
                if remote {
                    events.push(Event::Start(Tag::Image {
                        link_type,
                        dest_url,
                        title,
                        id,
                    }));
                } else {
                    // Loaded by the view; the alt text follows as usual.
                    let mut tag = String::from("<img data-src=\"");
                    escape_html(&dest_url, &mut tag);
                    tag.push_str("\" alt=\"");
                    events.push(Event::Html(CowStr::from(tag)));
                    events.push(Event::Start(Tag::Image {
                        link_type,
                        dest_url: CowStr::from(""),
                        title,
                        id,
                    }));
                }
            }
            other => events.push(other),
        }
    }
    assign_heading_ids(&mut events);
    // Local images were opened as raw `<img data-src=… alt="`; close them
    // where pulldown would have written the image itself.
    let mut out = String::with_capacity(source.len() * 3 / 2);
    let mut pending_local_image = false;
    let mut flushed: Vec<Event<'_>> = Vec::new();
    for event in events {
        match event {
            Event::Start(Tag::Image { ref dest_url, .. }) if dest_url.is_empty() => {
                html::push_html(&mut out, flushed.drain(..));
                pending_local_image = true;
            }
            Event::End(TagEnd::Image) if pending_local_image => {
                pending_local_image = false;
                out.push_str("\">");
            }
            Event::Text(text) if pending_local_image => escape_html(&text, &mut out),
            _ if pending_local_image => {}
            other => flushed.push(other),
        }
    }
    html::push_html(&mut out, flushed.into_iter());
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_usual_markdown() {
        let out = render(
            "# Title\n\nSome *emphasis* and `code`.\n\n- [x] done\n- [ ] todo\n\n| a | b |\n|---|---|\n| 1 | 2 |\n",
        );
        assert!(out.contains("<h1 id=\"title\">Title</h1>"), "{out}");
        assert!(out.contains("<em>emphasis</em>") && out.contains("<code>code</code>"));
        assert!(out.contains("type=\"checkbox\"") && out.contains("<table>"));
    }

    #[test]
    fn fenced_code_is_highlighted() {
        let out = render("```rust\nfn main() {}\n```\n");
        assert!(
            out.contains("<pre><code><span class=\"tok-keyword\">fn</span>"),
            "{out}"
        );
        let plain = render("```\n<b>&\n```\n");
        assert!(plain.contains("&lt;b&gt;&amp;"), "{plain}");
    }

    #[test]
    fn code_in_a_conversation_gets_a_header_with_buttons() {
        let out = render_chat("```rust\nfn main() {}\n```\n\n```\nplain <text>\n```\n");
        assert!(
            out.contains("<div class=\"code-block\"><div class=\"code-head\"><span>rust</span>"),
            "{out}"
        );
        assert!(out.contains("<span>text</span>"), "{out}");
        assert_eq!(out.matches("data-code-copy").count(), 2);
        assert_eq!(out.matches("data-code-insert").count(), 2);
        assert!(out.contains("</code></pre></div>"), "{out}");
        // Outside conversations code stays as it was.
        assert!(!render("```rust\nfn main() {}\n```\n").contains("code-head"));
    }

    #[test]
    fn raw_html_is_inert() {
        let out = render(
            "Hello <img src=x onerror=alert(1)> <script>alert(2)</script>\n\n<div onclick=\"x()\">block</div>\n\n<!-- gone -->\n",
        );
        assert!(
            !out.contains("<img src=x")
                && !out.contains("<script>")
                && !out.contains("<div onclick"),
            "{out}"
        );
        assert!(out.contains("&lt;script&gt;"));
        assert!(!out.contains("gone"));
    }

    #[test]
    fn local_images_are_left_for_the_view() {
        let out = render("![The \"logo\"](assets/logo.svg) ![remote](https://example.com/a.png)");
        assert!(
            out.contains("<img data-src=\"assets/logo.svg\" alt=\"The &quot;logo&quot;\">"),
            "{out}"
        );
        assert!(
            out.contains("<img src=\"https://example.com/a.png\" alt=\"remote\""),
            "{out}"
        );
    }

    #[test]
    fn headings_get_unique_slug_ids() {
        let out = render(
            "# Getting started\n\n## API & `Tools`\n\n## Getting started\n\n## Custom {#explicit}\n",
        );
        assert!(
            out.contains("<h1 id=\"getting-started\">Getting started</h1>"),
            "{out}"
        );
        assert!(
            out.contains("<h2 id=\"api--tools\">API &amp; <code>Tools</code></h2>"),
            "{out}"
        );
        assert!(
            out.contains("<h2 id=\"getting-started-1\">Getting started</h2>"),
            "{out}"
        );
        assert!(out.contains("<h2 id=\"explicit\">Custom</h2>"), "{out}");
    }
}
