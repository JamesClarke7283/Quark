// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! Rendering Markdown to HTML: for the preview, hover documentation and
//! the assistant's messages.
//!
//! Raw HTML in the source is shown as text, never interpreted, so that a
//! document cannot bring event handlers into the interface. Fenced code is
//! highlighted with `quark-syntax`. Images that are not remote keep their
//! path in `data-src`; the view loads them through the backend.

use pulldown_cmark::{CodeBlockKind, CowStr, Event, Options, Parser, Tag, TagEnd, html};
use quark_syntax::{escape_html, highlight, language_from_fence, line_to_html};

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
                    let mut block = String::from("<pre><code>");
                    block.push_str(&code_html(&language, &text));
                    block.push_str("</code></pre>");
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
        assert!(out.contains("<h1>Title</h1>"), "{out}");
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
}
