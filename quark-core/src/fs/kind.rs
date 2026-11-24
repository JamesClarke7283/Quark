// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! What a file is: text, an image or something else, and its MIME type.

use std::{
    fs::{File, Metadata},
    io::{self, Read},
    path::Path,
};

use quark_protocol::{
    Error, Result,
    fs::{FileKind, FileMeta},
};

use crate::util::{io_error, modified_ms, path_string};

/// How much of a file is read to decide what it is.
const SAMPLE_BYTES: u64 = 8 * 1024;

const OCTET_STREAM: &str = "application/octet-stream";
const PLAIN_TEXT: &str = "text/plain";

/// Size, modification time, kind and MIME type of the file at `path`.
///
/// Symbolic links are followed. Directories are an
/// [`ErrorKind::InvalidInput`](quark_protocol::ErrorKind::InvalidInput)
/// error: they are listed with [`read_dir`](crate::fs::read_dir), not opened.
pub fn stat(path: &Path) -> Result<FileMeta> {
    let meta = std::fs::metadata(path).map_err(|e| io_error("open", path, &e))?;
    if meta.is_dir() {
        return Err(Error::invalid(format!(
            "{} is a folder, not a file",
            path.display()
        )));
    }
    if !meta.is_file() {
        // Pipes, sockets and devices: never read them, opening one can block
        // for ever.
        return Ok(file_meta(path, &meta, FileKind::Binary, OCTET_STREAM));
    }
    let sample = read_sample(path).map_err(|e| io_error("read", path, &e))?;
    Ok(describe(path, &meta, &sample))
}

/// Build the [`FileMeta`] of a regular file from its metadata and the
/// beginning of its contents (at least [`SAMPLE_BYTES`] of them, or all).
pub(crate) fn describe(path: &Path, meta: &Metadata, contents: &[u8]) -> FileMeta {
    let sample = &contents[..contents.len().min(SAMPLE_BYTES as usize)];
    let (kind, mime) = classify(path, sample);
    file_meta(path, meta, kind, mime)
}

fn file_meta(path: &Path, meta: &Metadata, kind: FileKind, mime: &str) -> FileMeta {
    FileMeta {
        path: path_string(path),
        kind,
        size: meta.len(),
        modified_ms: modified_ms(meta),
        readonly: is_readonly(path, meta),
        mime: mime.to_owned(),
    }
}

fn read_sample(path: &Path) -> io::Result<Vec<u8>> {
    let mut sample = Vec::with_capacity(SAMPLE_BYTES as usize);
    File::open(path)?
        .take(SAMPLE_BYTES)
        .read_to_end(&mut sample)?;
    Ok(sample)
}

/// Whether the user may not write the file.
///
/// On Unix this asks the kernel, which accounts for ownership, groups, ACLs
/// and read-only mounts where permission bits alone would mislead (a file
/// owned by root with mode 644 is read-only to everyone else).
#[cfg(unix)]
fn is_readonly(path: &Path, meta: &Metadata) -> bool {
    use rustix::{
        fs::{Access, access},
        io::Errno,
    };
    match access(path, Access::WRITE_OK) {
        Ok(()) => false,
        Err(Errno::ACCESS | Errno::PERM | Errno::ROFS | Errno::TXTBSY) => true,
        Err(_) => meta.permissions().readonly(),
    }
}

#[cfg(not(unix))]
fn is_readonly(_path: &Path, meta: &Metadata) -> bool {
    meta.permissions().readonly()
}

/// Decide kind and MIME type from the file name and the first bytes.
///
/// An image is a file with an image extension whose contents are an image
/// too: a text file that was named `logo.png` (a Git LFS pointer, say) opens
/// as the text it is.
pub(crate) fn classify(path: &Path, sample: &[u8]) -> (FileKind, &'static str) {
    let extension = path
        .extension()
        .and_then(|ext| ext.to_str())
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();
    let text = looks_like_text(sample);
    match extension.as_str() {
        // SVG has no magic number; it only has to be text.
        "svg" if text && !sample.is_empty() => return (FileKind::Image, "image/svg+xml"),
        "png" | "jpg" | "jpeg" | "jpe" | "jfif" | "gif" | "webp" | "bmp" | "dib" | "ico"
        | "avif" => {
            // The contents decide which format it really is.
            if let Some(mime) = sniff_image(sample) {
                return (FileKind::Image, mime);
            }
        }
        _ => {
            if let Some(mime) = mime_for_extension(&extension) {
                let kind = if text {
                    FileKind::Text
                } else {
                    FileKind::Binary
                };
                return (kind, mime);
            }
        }
    }
    if text {
        (FileKind::Text, PLAIN_TEXT)
    } else {
        (FileKind::Binary, OCTET_STREAM)
    }
}

/// Text has no NUL bytes. Empty files are text, and so is UTF-16 with a
/// byte-order mark even though it is full of zero bytes.
pub(crate) fn looks_like_text(sample: &[u8]) -> bool {
    sample.starts_with(&[0xFF, 0xFE]) || sample.starts_with(&[0xFE, 0xFF]) || !sample.contains(&0)
}

/// Recognise the raster image formats the image viewer can show by their
/// magic numbers.
pub(crate) fn sniff_image(sample: &[u8]) -> Option<&'static str> {
    if sample.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("image/png")
    } else if sample.starts_with(&[0xFF, 0xD8, 0xFF]) {
        Some("image/jpeg")
    } else if sample.starts_with(b"GIF87a") || sample.starts_with(b"GIF89a") {
        Some("image/gif")
    } else if sample.len() >= 12 && &sample[..4] == b"RIFF" && &sample[8..12] == b"WEBP" {
        Some("image/webp")
    } else if is_avif(sample) {
        Some("image/avif")
    } else if sample.len() >= 14 && sample.starts_with(b"BM") {
        Some("image/bmp")
    } else if sample.len() >= 6 && sample.starts_with(&[0, 0, 1, 0]) {
        Some("image/x-icon")
    } else {
        None
    }
}

/// AVIF is an ISO base media file whose `ftyp` box names the `avif` (still)
/// or `avis` (sequence) brand, as the major brand or a compatible one.
fn is_avif(sample: &[u8]) -> bool {
    if sample.len() < 12 || &sample[4..8] != b"ftyp" {
        return false;
    }
    let box_len = u32::from_be_bytes([sample[0], sample[1], sample[2], sample[3]]) as usize;
    let end = box_len.clamp(12, sample.len());
    // Major brand at 8..12, minor version at 12..16, then compatible brands.
    let major = &sample[8..12];
    let compatible = sample.get(16..end).unwrap_or(&[]);
    std::iter::once(major)
        .chain(
            compatible
                .as_chunks::<4>()
                .0
                .iter()
                .map(<[u8; 4]>::as_slice),
        )
        .any(|brand| brand == b"avif" || brand == b"avis")
}

/// A best-effort MIME type for the file types a developer meets most.
fn mime_for_extension(extension: &str) -> Option<&'static str> {
    Some(match extension {
        "txt" | "text" | "log" | "ini" | "cfg" | "conf" | "env" | "lock" | "gitignore" => {
            PLAIN_TEXT
        }
        "md" | "markdown" | "mdx" => "text/markdown",
        "html" | "htm" | "xhtml" => "text/html",
        "css" => "text/css",
        "scss" | "sass" | "less" => "text/x-scss",
        "js" | "mjs" | "cjs" | "jsx" => "text/javascript",
        "ts" | "mts" | "cts" | "tsx" => "text/typescript",
        "json" | "jsonc" | "json5" | "map" | "webmanifest" | "ipynb" => "application/json",
        "toml" => "application/toml",
        "yaml" | "yml" => "application/yaml",
        "xml" | "xsd" | "xsl" | "plist" | "csproj" => "application/xml",
        "csv" => "text/csv",
        "tsv" => "text/tab-separated-values",
        "rs" => "text/x-rust",
        "py" | "pyi" | "pyw" => "text/x-python",
        "c" | "h" => "text/x-c",
        "cc" | "cpp" | "cxx" | "hpp" | "hh" | "hxx" => "text/x-c++",
        "go" => "text/x-go",
        "java" => "text/x-java",
        "kt" | "kts" => "text/x-kotlin",
        "swift" => "text/x-swift",
        "rb" => "text/x-ruby",
        "php" => "text/x-php",
        "sh" | "bash" | "zsh" | "fish" => "application/x-sh",
        "sql" => "application/sql",
        "diff" | "patch" => "text/x-diff",
        "tif" | "tiff" => "image/tiff",
        "pdf" => "application/pdf",
        "zip" => "application/zip",
        "gz" | "tgz" => "application/gzip",
        "tar" => "application/x-tar",
        "7z" => "application/x-7z-compressed",
        "wasm" => "application/wasm",
        "woff" => "font/woff",
        "woff2" => "font/woff2",
        "ttf" => "font/ttf",
        "otf" => "font/otf",
        "mp3" => "audio/mpeg",
        "wav" => "audio/wav",
        "ogg" | "oga" => "audio/ogg",
        "flac" => "audio/flac",
        "mp4" | "m4v" => "video/mp4",
        "webm" => "video/webm",
        "mov" => "video/quicktime",
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use quark_protocol::ErrorKind;

    const PNG: &[u8] = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR";
    const JPEG: &[u8] = &[0xFF, 0xD8, 0xFF, 0xE0, 0, 0x10, b'J', b'F', b'I', b'F'];

    fn kind_of(name: &str, contents: &[u8]) -> (FileKind, &'static str) {
        classify(Path::new(name), contents)
    }

    #[test]
    fn images_need_an_image_extension_and_image_contents() {
        assert_eq!(kind_of("a.png", PNG), (FileKind::Image, "image/png"));
        assert_eq!(kind_of("A.PNG", PNG), (FileKind::Image, "image/png"));
        assert_eq!(kind_of("a.jpg", JPEG), (FileKind::Image, "image/jpeg"));
        assert_eq!(kind_of("a.jpeg", JPEG), (FileKind::Image, "image/jpeg"));
        assert_eq!(
            kind_of("a.gif", b"GIF89a\x01\0\x01\0"),
            (FileKind::Image, "image/gif")
        );
        assert_eq!(
            kind_of("a.webp", b"RIFF\x24\0\0\0WEBPVP8 "),
            (FileKind::Image, "image/webp")
        );
        assert_eq!(
            kind_of("a.bmp", b"BM\x46\0\0\0\0\0\0\0\x36\0\0\0\x28\0"),
            (FileKind::Image, "image/bmp")
        );
        assert_eq!(
            kind_of("a.ico", &[0, 0, 1, 0, 1, 0, 16, 16]),
            (FileKind::Image, "image/x-icon")
        );
        assert_eq!(
            kind_of("a.avif", b"\0\0\0\x1cftypavif\0\0\0\0avifmif1miaf"),
            (FileKind::Image, "image/avif")
        );
        // The brand may be listed as a compatible one only.
        assert_eq!(
            kind_of("a.avif", b"\0\0\0\x1cftypmif1\0\0\0\0miafavifMA1B"),
            (FileKind::Image, "image/avif")
        );
        assert_eq!(
            kind_of("a.svg", b"<svg xmlns=\"http://www.w3.org/2000/svg\"/>"),
            (FileKind::Image, "image/svg+xml")
        );

        // The contents win over a wrong image extension …
        assert_eq!(kind_of("a.png", JPEG), (FileKind::Image, "image/jpeg"));
        // … a text file with an image name is text …
        assert_eq!(
            kind_of("a.png", b"version https://git-lfs.github.com/spec/v1\n"),
            (FileKind::Text, "text/plain")
        );
        // … and image bytes without an image extension are just binary.
        assert_eq!(
            kind_of("a.dat", PNG),
            (FileKind::Binary, "application/octet-stream")
        );
        assert_eq!(
            kind_of("a.heif", b"\0\0\0\x18ftypheic\0\0\0\0heicmif1"),
            (FileKind::Binary, "application/octet-stream")
        );
    }

    #[test]
    fn text_is_anything_without_nul_bytes() {
        assert_eq!(
            kind_of("main.rs", b"fn main() {}\n"),
            (FileKind::Text, "text/x-rust")
        );
        assert_eq!(kind_of("notes", b"hello"), (FileKind::Text, "text/plain"));
        assert_eq!(kind_of("empty", b""), (FileKind::Text, "text/plain"));
        assert_eq!(kind_of("empty.svg", b""), (FileKind::Text, "text/plain"));
        assert_eq!(
            kind_of("Cargo.toml", b"[package]\n"),
            (FileKind::Text, "application/toml")
        );
        assert_eq!(
            kind_of("data.json", b"{}"),
            (FileKind::Text, "application/json")
        );
        // Latin-1 has no NUL bytes either.
        assert_eq!(
            kind_of("latin.txt", b"caf\xe9"),
            (FileKind::Text, "text/plain")
        );
        // UTF-16 with a byte-order mark is text despite its zero bytes.
        assert_eq!(
            kind_of("wide.txt", &[0xFF, 0xFE, b'h', 0, b'i', 0]),
            (FileKind::Text, "text/plain")
        );
        assert_eq!(
            kind_of("app.bin", &[1, 2, 0, 3]),
            (FileKind::Binary, "application/octet-stream")
        );
        // A known extension keeps its MIME type even when the file is binary.
        assert_eq!(
            kind_of("doc.pdf", b"%PDF-1.7\n\0\0"),
            (FileKind::Binary, "application/pdf")
        );
        assert_eq!(
            kind_of("module.wasm", b"\0asm\x01\0\0\0"),
            (FileKind::Binary, "application/wasm")
        );
    }

    #[test]
    fn only_the_sample_decides() {
        let dir = tempfile::tempdir().unwrap();
        // A NUL byte far beyond the sample does not make the file binary for
        // `stat` (reading it as text will still refuse it).
        let mut late_nul = vec![b'a'; 2 * SAMPLE_BYTES as usize];
        late_nul.push(0);
        let path = dir.path().join("late.txt");
        std::fs::write(&path, &late_nul).unwrap();
        let meta = stat(&path).unwrap();
        assert_eq!(meta.kind, FileKind::Text);
        assert_eq!(meta.size, late_nul.len() as u64);
        assert_eq!(meta.mime, "text/plain");
    }

    #[test]
    fn stat_reports_size_time_and_path() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("image.png");
        std::fs::write(&path, PNG).unwrap();
        let before = crate::util::now_ms();
        let meta = stat(&path).unwrap();
        assert_eq!(meta.path, path_string(&path));
        assert_eq!(meta.kind, FileKind::Image);
        assert_eq!(meta.mime, "image/png");
        assert_eq!(meta.size, PNG.len() as u64);
        assert!(!meta.readonly);
        // Written a moment ago; allow for coarse file-system timestamps.
        assert!(meta.modified_ms > 0);
        assert!(meta.modified_ms <= before + 5_000, "{meta:?}");
        assert!(meta.modified_ms + 60_000 >= before, "{meta:?}");
    }

    #[test]
    fn stat_rejects_folders_and_missing_files() {
        let dir = tempfile::tempdir().unwrap();
        let err = stat(dir.path()).unwrap_err();
        assert_eq!(err.kind, ErrorKind::InvalidInput);
        assert!(err.message.contains("is a folder"), "{}", err.message);

        let err = stat(&dir.path().join("missing.txt")).unwrap_err();
        assert_eq!(err.kind, ErrorKind::NotFound);
        assert!(err.message.contains("missing.txt"), "{}", err.message);
    }

    #[cfg(unix)]
    #[test]
    fn stat_follows_symlinks_and_sees_read_only_files() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("target.txt");
        std::fs::write(&target, "hello").unwrap();
        let link = dir.path().join("link.txt");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        let meta = stat(&link).unwrap();
        assert_eq!(meta.size, 5);
        assert_eq!(meta.kind, FileKind::Text);
        assert_eq!(meta.path, path_string(&link));

        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o444)).unwrap();
        // The superuser may write anything, so there is nothing to see then.
        let privileged = std::fs::OpenOptions::new()
            .write(true)
            .open(&target)
            .is_ok();
        assert_eq!(stat(&target).unwrap().readonly, !privileged);

        let dangling = dir.path().join("dangling");
        std::os::unix::fs::symlink(dir.path().join("nowhere"), &dangling).unwrap();
        assert_eq!(stat(&dangling).unwrap_err().kind, ErrorKind::NotFound);
    }

    #[cfg(unix)]
    #[test]
    fn stat_does_not_open_special_files() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("socket");
        let _listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        let meta = stat(&socket).unwrap();
        assert_eq!(meta.kind, FileKind::Binary);
        assert_eq!(meta.mime, "application/octet-stream");
    }
}
