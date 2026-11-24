// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! Reading a web page as text.

use std::time::Duration;

use crate::net::HttpClients;

/// The most bytes of a page that are downloaded.
const MAX_BODY: usize = 2 * 1024 * 1024;
const FETCH_TIMEOUT: Duration = Duration::from_secs(30);

/// GET `url` and return what a person would read there.
pub(crate) async fn fetch(http: &HttpClients, url: &str) -> Result<String, String> {
    let parsed = url::Url::parse(url.trim()).map_err(|_| format!("\"{url}\" is not a URL."))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err("Only http and https URLs can be fetched.".to_owned());
    }
    let request = http.for_url(parsed.as_str()).get(parsed.clone()).send();
    let mut response = match tokio::time::timeout(FETCH_TIMEOUT, request).await {
        Err(_) => return Err(format!("{url} did not answer within 30 seconds.")),
        Ok(Err(error)) => {
            return Err(format!(
                "Could not fetch {url}: {}",
                crate::error::error_chain(&error)
            ));
        }
        Ok(Ok(response)) => response,
    };
    let status = response.status();
    let content_type = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase();
    let mut body: Vec<u8> = Vec::new();
    let mut truncated = false;
    let read = async {
        while let Ok(Some(chunk)) = response.chunk().await {
            body.extend_from_slice(&chunk);
            if body.len() > MAX_BODY {
                body.truncate(MAX_BODY);
                truncated = true;
                break;
            }
        }
    };
    if tokio::time::timeout(FETCH_TIMEOUT, read).await.is_err() {
        truncated = true;
    }
    if body.iter().take(4096).any(|byte| *byte == 0) {
        return Err(format!(
            "{url} is not text ({}).",
            if content_type.is_empty() {
                "binary data"
            } else {
                content_type.as_str()
            }
        ));
    }
    let raw = String::from_utf8_lossy(&body);
    let is_html = content_type.contains("html")
        || (content_type.is_empty() && raw.trim_start().starts_with('<'));
    let mut text = if is_html {
        html_to_text(&raw)
    } else {
        raw.into_owned()
    };
    if truncated {
        text.push_str("\n\n(The page is longer; only its beginning was fetched.)");
    }
    if !status.is_success() {
        return Err(format!("{url} answered {status}.\n{text}"));
    }
    Ok(text)
}

/// Elements whose content is not for reading.
const SKIPPED: [&str; 6] = ["script", "style", "noscript", "template", "svg", "head"];
/// Elements that start a new line.
const BLOCKS: [&str; 22] = [
    "p",
    "div",
    "br",
    "li",
    "tr",
    "h1",
    "h2",
    "h3",
    "h4",
    "h5",
    "h6",
    "section",
    "article",
    "header",
    "footer",
    "pre",
    "blockquote",
    "ul",
    "ol",
    "table",
    "title",
    "hr",
];

/// The readable text of an HTML document: markup, scripts and styles are
/// dropped, block elements become line breaks, entities are decoded.
pub(crate) fn html_to_text(html: &str) -> String {
    let mut out = String::with_capacity(html.len() / 2);
    let mut rest = html;
    let mut skipping: Option<&str> = None;
    while let Some(open) = rest.find('<') {
        if let Some(skipped) = skipping {
            // Inside a script or style nothing is markup but its own end.
            let lower = rest.to_ascii_lowercase();
            let Some(end) = lower.find(&format!("</{skipped}")) else {
                rest = "";
                break;
            };
            rest = rest[end..]
                .find('>')
                .map_or("", |close| &rest[end + close + 1..]);
            skipping = None;
            continue;
        }
        push_text(&mut out, &rest[..open]);
        let after = &rest[open + 1..];
        if let Some(comment) = after.strip_prefix("!--") {
            rest = comment.find("-->").map_or("", |end| &comment[end + 3..]);
            continue;
        }
        let Some(close) = after.find('>') else {
            rest = "";
            break;
        };
        let tag = &after[..close];
        rest = &after[close + 1..];
        let closing = tag.starts_with('/');
        let name: String = tag
            .trim_start_matches('/')
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric())
            .collect::<String>()
            .to_ascii_lowercase();
        if !closing
            && !tag.ends_with('/')
            && let Some(skipped) = SKIPPED.iter().find(|skipped| **skipped == name)
        {
            skipping = Some(skipped);
            continue;
        }
        if BLOCKS.contains(&name.as_str()) && !out.ends_with('\n') {
            out.push('\n');
        }
    }
    if skipping.is_none() {
        push_text(&mut out, rest);
    }
    // Collapse the blank lines the markup's indentation leaves behind.
    let mut text = String::with_capacity(out.len());
    let mut blank = 0;
    for line in out.lines() {
        let line = line.trim();
        if line.is_empty() {
            blank += 1;
            continue;
        }
        if !text.is_empty() {
            text.push_str(if blank > 1 { "\n\n" } else { "\n" });
        }
        blank = 0;
        text.push_str(line);
    }
    text
}

/// Append character data: entities decoded, runs of white space collapsed.
fn push_text(out: &mut String, raw: &str) {
    let mut rest = raw;
    let mut pending_space = false;
    let push = |out: &mut String, c: char, pending_space: &mut bool| {
        if c.is_whitespace() {
            *pending_space = true;
            return;
        }
        if *pending_space && !out.is_empty() && !out.ends_with('\n') {
            out.push(' ');
        }
        *pending_space = false;
        out.push(c);
    };
    while let Some(c) = rest.chars().next() {
        if c == '&'
            && let Some(end) = rest[1..].find(';').filter(|end| *end <= 10)
            && let Some(decoded) = entity(&rest[1..=end])
        {
            push(out, decoded, &mut pending_space);
            rest = &rest[end + 2..];
            continue;
        }
        push(out, c, &mut pending_space);
        rest = &rest[c.len_utf8()..];
    }
    if pending_space && !out.is_empty() && !out.ends_with('\n') {
        out.push(' ');
    }
}

fn entity(name: &str) -> Option<char> {
    Some(match name {
        "amp" => '&',
        "lt" => '<',
        "gt" => '>',
        "quot" => '"',
        "apos" => '\'',
        "nbsp" => ' ',
        "mdash" => '—',
        "ndash" => '–',
        "hellip" => '…',
        "copy" => '©',
        "laquo" => '«',
        "raquo" => '»',
        _ => {
            let number = name.strip_prefix('#')?;
            let code = match number.strip_prefix(['x', 'X']) {
                Some(hex) => u32::from_str_radix(hex, 16).ok()?,
                None => number.parse().ok()?,
            };
            char::from_u32(code)?
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{MockServer, Reply};

    #[test]
    fn markup_is_reduced_to_what_one_reads() {
        let html = "<!doctype html><html><head><title>T</title><style>p{color:red}</style></head>\
                    <body><!-- hidden --><h1>Hello &amp; welcome</h1>\n<p>One   two\n three.</p>\
                    <script>alert('x < y')</script><ul><li>A&nbsp;B</li><li>&#x41;&#66;</li></ul>\
                    <p>Tom &amp Jerry &unknown; done</p></body></html>";
        assert_eq!(
            html_to_text(html),
            "Hello & welcome\nOne two three.\nA B\nAB\nTom &amp Jerry &unknown; done"
        );
        assert_eq!(html_to_text("plain text"), "plain text");
        assert_eq!(html_to_text("<p>unclosed <b"), "unclosed");
    }

    #[tokio::test]
    async fn pages_are_fetched_as_text() {
        let server = MockServer::start().await;
        let http = HttpClients::new(&Default::default());
        server.enqueue(
            "/page",
            Reply::html(
                200,
                "<html><body><h1>Docs</h1><p>Body text.</p></body></html>",
            ),
        );
        assert_eq!(
            fetch(&http, &server.url("/page")).await.unwrap(),
            "Docs\nBody text."
        );
        server.enqueue("/data", Reply::json(200, serde_json::json!({ "a": 1 })));
        assert_eq!(
            fetch(&http, &server.url("/data")).await.unwrap(),
            "{\"a\":1}"
        );
        server.enqueue("/missing", Reply::text(404, "nothing here"));
        let error = fetch(&http, &server.url("/missing")).await.unwrap_err();
        assert!(
            error.contains("404") && error.contains("nothing here"),
            "{error}"
        );
        server.enqueue(
            "/bin",
            Reply::bytes(200, "application/octet-stream", &[0, 1, 2, 3]),
        );
        assert!(
            fetch(&http, &server.url("/bin"))
                .await
                .unwrap_err()
                .contains("not text")
        );
        assert!(
            fetch(&http, "file:///etc/passwd")
                .await
                .unwrap_err()
                .contains("http")
        );
        assert!(fetch(&http, "not a url").await.is_err());
    }
}
