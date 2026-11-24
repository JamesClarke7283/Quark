// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! Raw file contents for the image viewer.

use std::path::Path;

use base64::Engine as _;
use quark_protocol::{
    Error, Result,
    fs::{FileBytes, FileKind},
};

use super::{
    kind,
    text::{human_size, read_limited},
};

/// Read a file as bytes (base64-encoded for the trip to the UI).
///
/// For images the pixel size is filled in when the header reveals it. Files
/// larger than `max_bytes` are an error rather than a surprise for the
/// webview's memory.
pub fn read_bytes(path: &Path, max_bytes: u64) -> Result<FileBytes> {
    let (bytes, meta) = read_limited(path, max_bytes, |size| {
        Error::other(format!(
            "{} is too large to show here ({}; the limit is {})",
            path.display(),
            human_size(size),
            human_size(max_bytes)
        ))
    })?;
    let meta = kind::describe(path, &meta, &bytes);
    let (width, height) = match meta.kind {
        FileKind::Image => image_size(&meta.mime, &bytes),
        _ => (None, None),
    };
    Ok(FileBytes {
        meta,
        base64: base64::engine::general_purpose::STANDARD.encode(&bytes),
        width,
        height,
    })
}

fn image_size(mime: &str, bytes: &[u8]) -> (Option<u32>, Option<u32>) {
    let size = if mime == "image/svg+xml" {
        std::str::from_utf8(bytes).ok().and_then(svg_size)
    } else {
        imagesize::blob_size(bytes).ok().map(|size| {
            (
                u32::try_from(size.width).unwrap_or(u32::MAX),
                u32::try_from(size.height).unwrap_or(u32::MAX),
            )
        })
    };
    match size {
        Some((width, height)) if width > 0 && height > 0 => (Some(width), Some(height)),
        _ => (None, None),
    }
}

/// The natural size of an SVG image in CSS pixels: its `width` and `height`
/// when both are plain or pixel lengths, otherwise the size of its `viewBox`.
fn svg_size(text: &str) -> Option<(u32, u32)> {
    let tag = svg_root_tag(text)?;
    let length = |name: &str| attribute(tag, name).and_then(parse_px);
    if let (Some(width), Some(height)) = (length("width"), length("height")) {
        return Some((width, height));
    }
    let view_box = attribute(tag, "viewBox")?;
    let mut numbers = view_box
        .split(|c: char| c.is_whitespace() || c == ',')
        .filter(|part| !part.is_empty())
        .map(|part| part.parse::<f64>().ok());
    let (_min_x, _min_y) = (numbers.next()??, numbers.next()??);
    let (width, height) = (numbers.next()??, numbers.next()??);
    Some((round_px(width)?, round_px(height)?))
}

/// The opening tag of the root `<svg>` element, without the angle brackets.
fn svg_root_tag(text: &str) -> Option<&str> {
    let mut rest = text;
    loop {
        let start = rest.find('<')?;
        rest = &rest[start + 1..];
        if let Some(after) = rest.strip_prefix("!--") {
            // A comment may well mention `<svg`.
            rest = &after[after.find("-->")? + 3..];
        } else if let Some(after) = rest.strip_prefix("svg")
            && after.starts_with(|c: char| c.is_whitespace() || c == '>' || c == '/')
        {
            return Some(&after[..after.find('>')?]);
        }
    }
}

/// The value of attribute `name` in the text of a tag.
fn attribute<'a>(tag: &'a str, name: &str) -> Option<&'a str> {
    let mut rest = tag;
    loop {
        let at = rest.find(name)?;
        let before = rest[..at].chars().next_back();
        let after = rest[at + name.len()..].trim_start();
        rest = &rest[at + name.len()..];
        // `width` must not match inside `stroke-width`.
        if !before.is_none_or(|c| c.is_whitespace()) {
            continue;
        }
        let Some(value) = after.strip_prefix('=') else {
            continue;
        };
        let value = value.trim_start();
        let quote = value.chars().next().filter(|c| *c == '"' || *c == '\'')?;
        let value = &value[1..];
        return Some(&value[..value.find(quote)?]);
    }
}

/// `120`, `120px` and `120.5` are pixel lengths; `10em` and `50%` are not.
fn parse_px(value: &str) -> Option<u32> {
    let value = value.trim();
    let number = value.strip_suffix("px").unwrap_or(value).trim_end();
    round_px(number.parse().ok()?)
}

fn round_px(value: f64) -> Option<u32> {
    // The range check also rejects NaN and the infinities.
    (0.5..=f64::from(u32::MAX))
        .contains(&value)
        .then(|| value.round() as u32)
}

#[cfg(test)]
mod tests {
    use super::*;
    use quark_protocol::ErrorKind;
    use std::fs;

    /// A complete 3×2 PNG (one colour channel, no compression tricks).
    const PNG_3X2: &[u8] = &[
        0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, // signature
        0, 0, 0, 13, b'I', b'H', b'D', b'R', // IHDR chunk, 13 bytes
        0, 0, 0, 3, 0, 0, 0, 2, // width 3, height 2
        8, 0, 0, 0, 0, // 8-bit greyscale
        0x1B, 0xCB, 0x3F, 0x4A, // CRC (not checked by the size reader)
    ];

    #[test]
    fn images_come_with_their_size() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pixel.png");
        fs::write(&path, PNG_3X2).unwrap();
        let read = read_bytes(&path, 1024).unwrap();
        assert_eq!(read.meta.kind, FileKind::Image);
        assert_eq!(read.meta.mime, "image/png");
        assert_eq!((read.width, read.height), (Some(3), Some(2)));
        assert_eq!(
            base64::engine::general_purpose::STANDARD
                .decode(&read.base64)
                .unwrap(),
            PNG_3X2
        );
    }

    #[test]
    fn a_gif_header_is_enough() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("anim.gif");
        // Signature, then width 640 and height 480 as little-endian words.
        fs::write(&path, b"GIF89a\x80\x02\xe0\x01\0\0\0").unwrap();
        let read = read_bytes(&path, 1024).unwrap();
        assert_eq!(read.meta.mime, "image/gif");
        assert_eq!((read.width, read.height), (Some(640), Some(480)));
    }

    #[test]
    fn other_files_have_no_size_but_their_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("data.bin");
        fs::write(&path, [0u8, 1, 2, 255]).unwrap();
        let read = read_bytes(&path, 4).unwrap();
        assert_eq!(read.meta.kind, FileKind::Binary);
        assert_eq!(read.base64, "AAEC/w==");
        assert_eq!((read.width, read.height), (None, None));

        let empty = dir.path().join("empty");
        fs::write(&empty, b"").unwrap();
        let read = read_bytes(&empty, 0).unwrap();
        assert_eq!(read.base64, "");

        // An image whose header is cut short still loads, without a size.
        let broken = dir.path().join("broken.png");
        fs::write(&broken, &PNG_3X2[..12]).unwrap();
        let read = read_bytes(&broken, 1024).unwrap();
        assert_eq!(read.meta.kind, FileKind::Image);
        assert_eq!((read.width, read.height), (None, None));
    }

    #[test]
    fn files_over_the_limit_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("big.png");
        fs::write(&path, vec![7u8; 2048]).unwrap();
        let err = read_bytes(&path, 2047).unwrap_err();
        assert_eq!(err.kind, ErrorKind::Other);
        assert!(err.message.contains("too large"), "{}", err.message);
        assert!(err.message.contains("2 KB"), "{}", err.message);
        assert!(read_bytes(&path, 2048).is_ok());

        assert_eq!(
            read_bytes(dir.path(), 1024).unwrap_err().kind,
            ErrorKind::InvalidInput
        );
        assert_eq!(
            read_bytes(&dir.path().join("none.png"), 1024)
                .unwrap_err()
                .kind,
            ErrorKind::NotFound
        );
    }

    #[test]
    fn svg_sizes_come_from_the_root_element() {
        let size = |text: &str| svg_size(text);
        assert_eq!(
            size(r#"<svg xmlns="http://www.w3.org/2000/svg" width="120" height="80"/>"#),
            Some((120, 80))
        );
        assert_eq!(
            size(
                "<?xml version='1.0'?>\n<!-- <svg width=\"1\" height=\"1\"> -->\n<svg\n  height = '48px'\n  width='24.4px'>"
            ),
            Some((24, 48))
        );
        // Relative lengths say nothing about pixels: fall back to the view box.
        assert_eq!(
            size(r#"<svg width="100%" height="100%" viewBox="0 0 640 480">"#),
            Some((640, 480))
        );
        assert_eq!(size(r#"<svg viewBox="0,0,16.6,16">"#), Some((17, 16)));
        // `stroke-width` is not `width`.
        assert_eq!(
            size(r#"<svg stroke-width="3" height="10" viewBox="0 0 7 9">"#),
            Some((7, 9))
        );
        assert_eq!(size("<svg>"), None);
        assert_eq!(size(r#"<svg width="0" height="10">"#), None);
        assert_eq!(size(r#"<svg viewBox="0 0 10">"#), None);
        assert_eq!(size(r#"<svgfoo width="1" height="1">"#), None);
        assert_eq!(size("plain text"), None);
        assert_eq!(size("<!-- never closed <svg width='1' height='1'>"), None);
        assert_eq!(size(r#"<svg width="10" height="#), None);
    }

    #[test]
    fn svg_files_report_their_size() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("icon.svg");
        fs::write(
            &path,
            r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24"><path d="M0 0h24v24H0z"/></svg>"#,
        )
        .unwrap();
        let read = read_bytes(&path, 4096).unwrap();
        assert_eq!(read.meta.kind, FileKind::Image);
        assert_eq!(read.meta.mime, "image/svg+xml");
        assert_eq!((read.width, read.height), (Some(24), Some(24)));
    }
}
