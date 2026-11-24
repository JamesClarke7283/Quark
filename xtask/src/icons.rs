// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! Regenerates the Material Symbols subset font used by the interface.
//!
//! The interface draws its icons with Google's Material Symbols (Rounded)
//! variable font. The complete font is several megabytes, so Quark ships a
//! subset that contains exactly the icons listed in `src-ui/assets/icons.txt`.
//! Google Fonts builds such subsets on request; this command asks for one and
//! stores the result as `src-ui/assets/fonts/MaterialSymbolsRounded.woff2`.
//!
//! The download uses the `curl` executable, which every supported development
//! platform ships. Google Fonts serves WOFF2 only to clients that present
//! themselves as a browser supporting it; the generic signature sent for that
//! purpose is kept in `browser-signature.txt` and identifies nobody.

use std::{collections::BTreeSet, fs, path::Path, process::Command};

use anyhow::{Context, Result, bail, ensure};

const LIST: &str = "src-ui/assets/icons.txt";
const OUTPUT: &str = "src-ui/assets/fonts/MaterialSymbolsRounded.woff2";
/// Optical size, weight, fill and grade stay variable so the interface can
/// animate them (an icon fills in when its item becomes active).
const AXES: &str = "opsz,wght,FILL,GRAD@20..48,100..700,0..1,-50..200";
const SIGNATURE: &str = include_str!("browser-signature.txt");

pub fn generate(root: &Path) -> Result<()> {
    let list =
        fs::read_to_string(root.join(LIST)).with_context(|| format!("Could not read {LIST}"))?;
    let names = parse_names(&list)?;
    ensure!(!names.is_empty(), "{LIST} lists no icons");

    let css_url = stylesheet_url(&names);
    let css =
        download(&css_url).context("Could not fetch the icon stylesheet from Google Fonts")?;
    let css = String::from_utf8(css).context("The icon stylesheet is not UTF-8")?;
    let font_url = font_url(&css).with_context(|| {
        format!(
            "Google Fonts did not return a font. An icon name in {LIST} is probably misspelt.\n\
             Response:\n{}",
            css.chars().take(400).collect::<String>()
        )
    })?;
    let font = download(font_url).context("Could not download the icon font")?;
    ensure!(
        font.starts_with(b"wOF2"),
        "The downloaded icon font is not a WOFF2 file"
    );

    let output = root.join(OUTPUT);
    if let Some(parent) = output.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(&output, &font).with_context(|| format!("Could not write {OUTPUT}"))?;
    println!("{OUTPUT}: {} icons, {} KiB", names.len(), font.len() / 1024);
    Ok(())
}

/// The icon names in the list: one per line, `#` starts a comment.
fn parse_names(list: &str) -> Result<BTreeSet<String>> {
    let mut names = BTreeSet::new();
    for (index, line) in list.lines().enumerate() {
        let name = line.split('#').next().unwrap_or("").trim();
        if name.is_empty() {
            continue;
        }
        if !name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
        {
            bail!("{LIST}:{}: `{name}` is not a valid icon name", index + 1);
        }
        names.insert(name.to_owned());
    }
    Ok(names)
}

/// Google Fonts requires the names sorted, which `BTreeSet` guarantees.
fn stylesheet_url(names: &BTreeSet<String>) -> String {
    let names: Vec<&str> = names.iter().map(String::as_str).collect();
    format!(
        "https://fonts.googleapis.com/css2?family=Material+Symbols+Rounded:{AXES}&icon_names={}&display=block",
        names.join(",")
    )
}

fn font_url(css: &str) -> Option<&str> {
    let start = css.find("url(")? + "url(".len();
    let end = start + css[start..].find(')')?;
    let url = css[start..end].trim_matches(['"', '\'']);
    url.starts_with("https://").then_some(url)
}

fn download(url: &str) -> Result<Vec<u8>> {
    let output = Command::new("curl")
        .args([
            "--silent",
            "--show-error",
            "--fail",
            "--location",
            "--max-time",
            "120",
        ])
        .args(["-A", SIGNATURE.trim()])
        .arg(url)
        .output()
        .context("Could not run curl")?;
    ensure!(
        output.status.success(),
        "curl failed: {}",
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(output.stdout)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_sorted_deduplicated_and_validated() {
        let names = parse_names("# comment\nsearch\n\nadd # trailing\nsearch\n").unwrap();
        assert_eq!(names.into_iter().collect::<Vec<_>>(), ["add", "search"]);
        assert!(parse_names("Not-An-Icon\n").is_err());
        assert!(parse_names("a,b\n").is_err());
    }

    #[test]
    fn the_stylesheet_url_lists_icons_in_order() {
        let names = parse_names("zoom_in\nadd\n").unwrap();
        let url = stylesheet_url(&names);
        assert!(url.contains("icon_names=add,zoom_in&"), "{url}");
        assert!(
            url.contains("Material+Symbols+Rounded:opsz,wght,FILL,GRAD@"),
            "{url}"
        );
    }

    #[test]
    fn the_font_url_is_extracted_from_the_stylesheet() {
        let css = "@font-face {\n  src: url(https://fonts.gstatic.com/l/font?kit=abc&v=1) format('woff2');\n}";
        assert_eq!(
            font_url(css),
            Some("https://fonts.gstatic.com/l/font?kit=abc&v=1")
        );
        assert_eq!(font_url("/* error */"), None);
        assert_eq!(font_url("src: url(data:font/woff2;base64,AAAA)"), None);
    }

    #[test]
    fn the_repository_icon_list_is_valid() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
        let list = fs::read_to_string(root.join(LIST)).unwrap();
        assert!(parse_names(&list).unwrap().len() > 50);
    }
}
