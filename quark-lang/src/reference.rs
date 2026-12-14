// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! Searchable links extracted from official reference indexes. All downloads
//! have fixed origins. Neither editor text nor search queries go to the index.

use std::{collections::BTreeMap, sync::OnceLock, time::Duration};

use quark_protocol::{Error, ErrorKind, Language, Result};
use reqwest::{Client, redirect::Policy};

pub(crate) async fn download(url: &str, limit: usize, seconds: u64) -> Option<Vec<u8>> {
    static CLIENT: OnceLock<Option<Client>> = OnceLock::new();
    let client = CLIENT
        .get_or_init(|| {
            Client::builder()
                .user_agent(concat!(
                    "Quark/",
                    env!("CARGO_PKG_VERSION"),
                    " (",
                    env!("CARGO_PKG_REPOSITORY"),
                    ")"
                ))
                .redirect(Policy::none())
                .build()
                .ok()
        })
        .as_ref()?;
    let mut response = client
        .get(url)
        .timeout(Duration::from_secs(seconds))
        .send()
        .await
        .ok()?;
    if !response.status().is_success() {
        return None;
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.ok()? {
        if bytes.len() + chunk.len() > limit {
            return None;
        }
        bytes.extend_from_slice(&chunk);
    }
    Some(bytes)
}

fn entry(language: Language, href: &str) -> Option<(String, String)> {
    if href.len() > 256
        || href.contains("..")
        || !href
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"/.-_#$@".contains(&b))
    {
        return None;
    }
    match language {
        Language::Python => {
            let (_, name) = href.strip_prefix("library/")?.split_once("#module-")?;
            Some((name.into(), format!("https://docs.python.org/3/{href}")))
        }
        Language::Rust => {
            let path = href.strip_suffix(".html")?;
            let (modules, file) = path.rsplit_once('/').unwrap_or(("", path));
            let (_, name) = file.split_once('.')?;
            let module = if modules.is_empty() {
                String::new()
            } else {
                format!("{}::", modules.replace('/', "::"))
            };
            Some((
                format!("std::{module}{name}"),
                format!("https://doc.rust-lang.org/std/{href}"),
            ))
        }
        Language::Go => {
            let (name, _) = href.strip_prefix('/')?.split_once("@go")?;
            if name.split('/').any(|part| part == "internal") {
                return None;
            }
            Some((name.into(), format!("https://pkg.go.dev/{name}")))
        }
        Language::JavaScript => {
            let name = href.strip_prefix("/reference/bun/")?;
            Some((
                format!("Bun.{}", name.replace('/', ".")),
                format!("https://bun.com{href}"),
            ))
        }
        _ => None,
    }
}

fn links(language: Language, page: &str) -> BTreeMap<String, String> {
    page.split("href=\"")
        .skip(1)
        .filter_map(|part| {
            let (href, _) = part.split_once('"')?;
            entry(language, href)
        })
        .take(10000)
        .collect()
}

fn guides(page: &str) -> impl Iterator<Item = (String, String)> + '_ {
    page.lines().filter_map(|line| {
        let (title, rest) = line.strip_prefix("- [")?.split_once("](")?;
        let (url, _) = rest.split_once(".md)")?;
        (title.len() <= 120 && url.starts_with("https://bun.com/docs/") && url.len() <= 256)
            .then(|| (title.to_owned(), url.to_owned()))
    })
}

/// Fetch module, package and API links for the documentation picker.
pub async fn documentation(language: Language) -> Result<BTreeMap<String, String>> {
    let url = match language {
        Language::Python => "https://docs.python.org/3/py-modindex.html",
        Language::Rust => "https://doc.rust-lang.org/std/all.html",
        Language::Go => "https://pkg.go.dev/std",
        Language::JavaScript => "https://bun.com/reference/bun",
        _ => return Err(Error::invalid("Choose Python, Rust, Bun or Go.")),
    };
    let (page, bun) = tokio::join!(download(url, 4 * 1024 * 1024, 8), async {
        if language == Language::JavaScript {
            download("https://bun.com/llms.txt", 1024 * 1024, 8).await
        } else {
            None
        }
    });
    let mut items = links(
        language,
        &String::from_utf8_lossy(&page.unwrap_or_default()),
    );
    if let Some(bytes) = bun {
        items.extend(guides(&String::from_utf8_lossy(&bytes)));
    }
    if items.is_empty() {
        return Err(Error::new(
            ErrorKind::Remote,
            "Could not load the index. Check your connection or open the reference directly.",
        ));
    }
    Ok(items)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn official_index_links_only() {
        let page = r#"<a href="library/abc.html#module-abc"><a href="vec/struct.Vec.html">
            <a href="/net/http@go1.26"><a href="/internal/foo@go1.26">
            <a href="/reference/bun/serve"><a href="https://other.example/">
            <a href="/reference/bun/../../elsewhere">"#;
        for (lang, label, url) in [
            (
                Language::Python,
                "abc",
                "https://docs.python.org/3/library/abc.html#module-abc",
            ),
            (
                Language::Rust,
                "std::vec::Vec",
                "https://doc.rust-lang.org/std/vec/struct.Vec.html",
            ),
            (Language::Go, "net/http", "https://pkg.go.dev/net/http"),
            (
                Language::JavaScript,
                "Bun.serve",
                "https://bun.com/reference/bun/serve",
            ),
        ] {
            assert_eq!(
                links(lang, page),
                BTreeMap::from([(label.into(), url.into())])
            );
        }
        assert_eq!(
            guides("- [Test](https://bun.com/docs/test.md): Run tests").next(),
            Some(("Test".into(), "https://bun.com/docs/test".into()))
        );
    }
}
