// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! Reading and writing text files: character encodings, byte-order marks and
//! line endings.

use std::{fs::File, io::Read, path::Path};

use chardetng::{EncodingDetector, Iso2022JpDetection, Utf8Detection};
use encoding_rs::{Encoding, UTF_8, UTF_16BE, UTF_16LE};
use quark_protocol::{
    Error, ErrorKind, Result,
    fs::{Eol, FileMeta, FileText},
};

use super::{atomic, kind};
use crate::util::io_error;

/// Files larger than this are not opened as text.
pub(crate) const MAX_TEXT_BYTES: u64 = 64 * 1024 * 1024;

const UTF8_BOM: &[u8] = &[0xEF, 0xBB, 0xBF];
const UTF16LE_BOM: &[u8] = &[0xFF, 0xFE];
const UTF16BE_BOM: &[u8] = &[0xFE, 0xFF];

/// The text of a file exactly as stored (line endings untouched), with how it
/// was encoded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Decoded {
    pub text: String,
    pub encoding: &'static Encoding,
    pub bom: bool,
}

/// Why bytes could not be decoded as text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum NotText {
    /// The contents hold NUL characters: a binary file.
    Binary,
    /// The bytes are not valid in the named encoding.
    Undecodable(&'static str),
}

/// Decode the contents of a text file.
///
/// A byte-order mark decides when there is one (UTF-8, UTF-16 LE/BE). Without
/// one, valid UTF-8 is UTF-8 and anything else is identified by `chardetng`.
/// Decoding is strict: where a lossy decoder would substitute replacement
/// characters this returns an error instead, because saving such text would
/// destroy the original bytes.
pub(crate) fn decode(bytes: &[u8]) -> std::result::Result<Decoded, NotText> {
    if let Some(rest) = bytes.strip_prefix(UTF8_BOM)
        && let Ok(text) = std::str::from_utf8(rest)
    {
        return finish(text.to_owned(), UTF_8, true);
    }
    for (mark, encoding) in [(UTF16LE_BOM, UTF_16LE), (UTF16BE_BOM, UTF_16BE)] {
        if let Some(rest) = bytes.strip_prefix(mark) {
            let (text, malformed) = encoding.decode_without_bom_handling(rest);
            if malformed {
                return Err(NotText::Undecodable(encoding.name()));
            }
            return finish(text.into_owned(), encoding, true);
        }
    }
    if bytes.contains(&0) {
        return Err(NotText::Binary);
    }
    if let Ok(text) = std::str::from_utf8(bytes) {
        return finish(text.to_owned(), UTF_8, false);
    }
    let mut detector = EncodingDetector::new(Iso2022JpDetection::Deny);
    detector.feed(bytes, true);
    // The bytes are known not to be UTF-8, so that is not an acceptable guess.
    let encoding = detector.guess(None, Utf8Detection::Deny);
    let (text, malformed) = encoding.decode_without_bom_handling(bytes);
    if malformed {
        return Err(NotText::Undecodable(encoding.name()));
    }
    finish(text.into_owned(), encoding, false)
}

fn finish(
    text: String,
    encoding: &'static Encoding,
    bom: bool,
) -> std::result::Result<Decoded, NotText> {
    if text.contains('\0') {
        return Err(NotText::Binary);
    }
    Ok(Decoded {
        text,
        encoding,
        bom,
    })
}

/// Encode `text` for writing. `label` is an encoding name as reported by
/// [`read_text`]; an unknown label means UTF-8. A byte-order mark is written
/// for the Unicode encodings when `bom` is set.
///
/// Returns the name of the encoding when `text` holds a character it cannot
/// represent.
pub(crate) fn encode(
    text: &str,
    label: &str,
    bom: bool,
) -> std::result::Result<Vec<u8>, &'static str> {
    let encoding = Encoding::for_label(label.trim().as_bytes()).unwrap_or(UTF_8);
    if encoding == UTF_16LE || encoding == UTF_16BE {
        // `encoding_rs` follows the web platform, which never *encodes*
        // UTF-16, so this one is done by hand.
        let little_endian = encoding == UTF_16LE;
        let mut bytes = Vec::with_capacity(text.len() * 2 + 2);
        if bom {
            bytes.extend_from_slice(if little_endian {
                UTF16LE_BOM
            } else {
                UTF16BE_BOM
            });
        }
        for unit in text.encode_utf16() {
            bytes.extend_from_slice(&if little_endian {
                unit.to_le_bytes()
            } else {
                unit.to_be_bytes()
            });
        }
        return Ok(bytes);
    }
    if encoding == UTF_8 {
        let mut bytes = Vec::with_capacity(text.len() + 3);
        if bom {
            bytes.extend_from_slice(UTF8_BOM);
        }
        bytes.extend_from_slice(text.as_bytes());
        return Ok(bytes);
    }
    let (bytes, used, unmappable) = encoding.encode(text);
    if unmappable || used != encoding {
        // The encoder would have written `&#1234;` in place of the character.
        return Err(encoding.name());
    }
    Ok(bytes.into_owned())
}

/// Replace every `\r\n` by `\n` and report which line ending dominated.
/// A lone `\r` is content, not a line ending, and is left alone; so does
/// every tool that counts lines (Git, compilers, the search in this crate).
pub(crate) fn normalize_eol(text: String) -> (String, Eol) {
    let crlf = text.matches("\r\n").count();
    if crlf == 0 {
        return (text, Eol::Lf);
    }
    let lf = text.matches('\n').count() - crlf;
    let eol = if crlf > lf { Eol::CrLf } else { Eol::Lf };
    (text.replace("\r\n", "\n"), eol)
}

/// Give `text` the line ending `eol`. Text that already contains `\r\n` is
/// normalised first so that no `\r\r\n` can appear.
pub(crate) fn apply_eol(text: &str, eol: Eol) -> std::borrow::Cow<'_, str> {
    use std::borrow::Cow;

    let normalised: Cow<'_, str> = if text.contains("\r\n") {
        Cow::Owned(text.replace("\r\n", "\n"))
    } else {
        Cow::Borrowed(text)
    };
    match eol {
        Eol::Lf => normalised,
        Eol::CrLf if normalised.contains('\n') => Cow::Owned(normalised.replace('\n', "\r\n")),
        Eol::CrLf => normalised,
    }
}

/// Decode a text file: UTF-8 (with or without byte-order mark), UTF-16 LE/BE
/// with byte-order mark, otherwise whatever `chardetng` detects.
///
/// Line endings are normalised to `\n` and the dominant original one is
/// reported in [`FileText::eol`] (`\n` when the file has none or as many of
/// each). A `\r` that is not followed by `\n` is kept as an ordinary
/// character.
///
/// # Errors
///
/// [`ErrorKind::NotText`] for binary content (NUL characters, or bytes that
/// are invalid in the detected encoding) and for files over 64 MiB; the
/// message says which.
pub fn read_text(path: &Path) -> Result<FileText> {
    let (bytes, meta) = read_limited(path, MAX_TEXT_BYTES, |size| {
        Error::new(
            ErrorKind::NotText,
            format!(
                "{} is too large to open as text ({}; the limit is {})",
                path.display(),
                human_size(size),
                human_size(MAX_TEXT_BYTES)
            ),
        )
    })?;
    let decoded = decode(&bytes).map_err(|reason| not_text(path, reason))?;
    let (text, eol) = normalize_eol(decoded.text);
    Ok(FileText {
        meta: kind::describe(path, &meta, &bytes),
        text,
        eol,
        encoding: decoded.encoding.name().to_owned(),
        bom: decoded.bom,
    })
}

/// Encode `text` and write it to `path` atomically: the bytes go to a
/// temporary file in the same directory which then replaces the target, so a
/// crash never leaves a half-written file behind.
///
/// `eol` is the line ending to store, `encoding` a label as reported by
/// [`read_text`] (an unknown label means UTF-8) and `bom` whether to write a
/// byte-order mark (Unicode encodings only). An existing file keeps its
/// permissions; a symbolic link is followed and its target replaced. Missing
/// parent directories are created.
///
/// # Errors
///
/// [`ErrorKind::InvalidInput`] when the text contains a character the
/// encoding cannot represent; nothing is written then.
pub fn write_text(
    path: &Path,
    text: &str,
    eol: Eol,
    encoding: &str,
    bom: bool,
) -> Result<FileMeta> {
    let text = apply_eol(text, eol);
    let bytes = encode(&text, encoding, bom).map_err(|name| {
        Error::invalid(format!(
            "{} contains characters that cannot be saved as {name}. \
             Save the file as UTF-8 instead.",
            path.display()
        ))
    })?;
    atomic::write(path, &bytes).map_err(|e| io_error("save", path, &e))?;
    kind::stat(path)
}

/// Read a whole regular file, refusing files larger than `limit`.
pub(crate) fn read_limited(
    path: &Path,
    limit: u64,
    too_large: impl Fn(u64) -> Error,
) -> Result<(Vec<u8>, std::fs::Metadata)> {
    let meta = std::fs::metadata(path).map_err(|e| io_error("open", path, &e))?;
    if meta.is_dir() {
        return Err(Error::invalid(format!(
            "{} is a folder, not a file",
            path.display()
        )));
    }
    if !meta.is_file() {
        return Err(Error::invalid(format!(
            "{} is not a regular file and cannot be opened",
            path.display()
        )));
    }
    if meta.len() > limit {
        return Err(too_large(meta.len()));
    }
    let file = File::open(path).map_err(|e| io_error("open", path, &e))?;
    let mut bytes = Vec::with_capacity(usize::try_from(meta.len()).unwrap_or(0));
    // The file may have grown since it was measured: never read past the
    // limit, whatever its size claims to be.
    file.take(limit.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|e| io_error("read", path, &e))?;
    if bytes.len() as u64 > limit {
        return Err(too_large(bytes.len() as u64));
    }
    Ok((bytes, meta))
}

fn not_text(path: &Path, reason: NotText) -> Error {
    let message = match reason {
        NotText::Binary => format!(
            "{} is a binary file and cannot be opened as text",
            path.display()
        ),
        NotText::Undecodable(encoding) => format!(
            "{} cannot be opened as text: its contents are not valid {encoding}",
            path.display()
        ),
    };
    Error::new(ErrorKind::NotText, message)
}

/// A size for messages: `512 bytes`, `1.5 MB`.
pub(crate) fn human_size(bytes: u64) -> String {
    const UNITS: [&str; 4] = ["KB", "MB", "GB", "TB"];
    if bytes < 1024 {
        return format!("{bytes} bytes");
    }
    let mut value = bytes as f64 / 1024.0;
    let mut unit = 0;
    while value >= 1024.0 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    if value >= 100.0 || value.fract() < 0.05 {
        format!("{value:.0} {}", UNITS[unit])
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use quark_protocol::fs::FileKind;
    use std::fs;

    fn utf16(text: &str, little_endian: bool) -> Vec<u8> {
        let mut bytes = if little_endian {
            UTF16LE_BOM.to_vec()
        } else {
            UTF16BE_BOM.to_vec()
        };
        for unit in text.encode_utf16() {
            bytes.extend(if little_endian {
                unit.to_le_bytes()
            } else {
                unit.to_be_bytes()
            });
        }
        bytes
    }

    /// Write `bytes`, read them as text, save the text back with what was
    /// reported, and expect the very same bytes.
    fn round_trip(bytes: &[u8]) -> FileText {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("file.txt");
        fs::write(&path, bytes).unwrap();
        let read = read_text(&path).unwrap();
        assert!(!read.text.contains("\r\n"), "line endings are normalised");
        write_text(&path, &read.text, read.eol, &read.encoding, read.bom).unwrap();
        assert_eq!(fs::read(&path).unwrap(), bytes, "{read:?}");
        read
    }

    #[test]
    fn utf8_round_trips() {
        let read = round_trip("fn main() {\n    println!(\"héllo 🌍\");\n}\n".as_bytes());
        assert_eq!(read.encoding, "UTF-8");
        assert!(!read.bom);
        assert_eq!(read.eol, Eol::Lf);
        assert_eq!(read.text, "fn main() {\n    println!(\"héllo 🌍\");\n}\n");
        assert_eq!(read.meta.kind, FileKind::Text);

        let empty = round_trip(b"");
        assert_eq!(empty.text, "");
        assert_eq!(empty.encoding, "UTF-8");
        assert_eq!(empty.eol, Eol::Lf);
        assert_eq!(empty.meta.size, 0);
    }

    #[test]
    fn utf8_with_a_byte_order_mark_round_trips() {
        let mut bytes = UTF8_BOM.to_vec();
        bytes.extend_from_slice("naïve\n".as_bytes());
        let read = round_trip(&bytes);
        assert_eq!(read.encoding, "UTF-8");
        assert!(read.bom);
        assert_eq!(read.text, "naïve\n", "the mark is not part of the text");

        // Only a mark.
        let read = round_trip(UTF8_BOM);
        assert!(read.bom);
        assert_eq!(read.text, "");
    }

    #[test]
    fn utf16_round_trips_in_both_byte_orders() {
        let text = "wide ✓ 🌍\r\nsecond line\r\n";
        let read = round_trip(&utf16(text, true));
        assert_eq!(read.encoding, "UTF-16LE");
        assert!(read.bom);
        assert_eq!(read.eol, Eol::CrLf);
        assert_eq!(read.text, "wide ✓ 🌍\nsecond line\n");
        assert_eq!(read.meta.kind, FileKind::Text);

        let read = round_trip(&utf16(text, false));
        assert_eq!(read.encoding, "UTF-16BE");
        assert!(read.bom);
        assert_eq!(read.text, "wide ✓ 🌍\nsecond line\n");
    }

    #[test]
    fn legacy_single_byte_encodings_round_trip() {
        // "Élan café – naïve façade, 10 €" with the bytes of Windows-1252;
        // the dash and the euro sign do not exist in ISO-8859-1.
        let bytes = b"\xc9lan caf\xe9 \x96 na\xefve fa\xe7ade, 10 \x80\n\
                      Les \xe9l\xe8ves fran\xe7ais ont d\xe9j\xe0 mang\xe9 \xe0 l'\xe9cole.\n";
        let read = round_trip(bytes);
        assert_eq!(read.encoding, "windows-1252");
        assert!(!read.bom);
        assert_eq!(
            read.text,
            "Élan café – naïve façade, 10 €\nLes élèves français ont déjà mangé à l'école.\n"
        );

        // Plain Latin-1 text decodes to the same characters (the web
        // platform, and so `encoding_rs`, reads ISO-8859-1 as Windows-1252).
        let read = round_trip(b"Gr\xfc\xdfe aus K\xf6ln, sch\xf6ne Stra\xdfe\n");
        assert_eq!(read.text, "Grüße aus Köln, schöne Straße\n");
        assert_eq!(read.encoding, "windows-1252");
    }

    #[test]
    fn crlf_line_endings_are_restored_on_save() {
        let read = round_trip(b"one\r\ntwo\r\nthree\r\n");
        assert_eq!(read.text, "one\ntwo\nthree\n");
        assert_eq!(read.eol, Eol::CrLf);

        // No trailing line break.
        let read = round_trip(b"one\r\ntwo");
        assert_eq!(read.text, "one\ntwo");
        assert_eq!(read.eol, Eol::CrLf);
    }

    #[test]
    fn mixed_line_endings_report_the_dominant_one() {
        let (text, eol) = normalize_eol("a\r\nb\r\nc\nd".to_owned());
        assert_eq!((text.as_str(), eol), ("a\nb\nc\nd", Eol::CrLf));
        let (text, eol) = normalize_eol("a\nb\nc\r\nd".to_owned());
        assert_eq!((text.as_str(), eol), ("a\nb\nc\nd", Eol::Lf));
        // A tie, and no line ending at all, mean `\n`.
        assert_eq!(normalize_eol("a\r\nb\nc".to_owned()).1, Eol::Lf);
        assert_eq!(normalize_eol("abc".to_owned()).1, Eol::Lf);
        assert_eq!(normalize_eol(String::new()).1, Eol::Lf);
        // A lone carriage return is content.
        let (text, eol) = normalize_eol("progress 1\rprogress 2\r\n".to_owned());
        assert_eq!(
            (text.as_str(), eol),
            ("progress 1\rprogress 2\n", Eol::CrLf)
        );

        // Saving a mixed file makes it uniform.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mixed.txt");
        fs::write(&path, "a\r\nb\r\nc\nd").unwrap();
        let read = read_text(&path).unwrap();
        assert_eq!(read.text, "a\nb\nc\nd");
        assert_eq!(read.eol, Eol::CrLf);
        write_text(&path, &read.text, read.eol, &read.encoding, read.bom).unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"a\r\nb\r\nc\r\nd");
    }

    #[test]
    fn line_endings_are_applied_without_doubling() {
        assert_eq!(apply_eol("a\nb\n", Eol::Lf), "a\nb\n");
        assert_eq!(apply_eol("a\nb\n", Eol::CrLf), "a\r\nb\r\n");
        // Text that already has `\r\n` does not end up with `\r\r\n`.
        assert_eq!(apply_eol("a\r\nb\n", Eol::CrLf), "a\r\nb\r\n");
        assert_eq!(apply_eol("a\r\nb\n", Eol::Lf), "a\nb\n");
        assert_eq!(apply_eol("a\rb", Eol::CrLf), "a\rb");
        assert_eq!(apply_eol("", Eol::CrLf), "");
    }

    #[test]
    fn binary_files_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("app.bin");
        fs::write(&path, b"\x7fELF\x02\x01\x01\0\0\0").unwrap();
        let err = read_text(&path).unwrap_err();
        assert_eq!(err.kind, ErrorKind::NotText);
        assert!(err.message.contains("binary file"), "{}", err.message);

        // A NUL anywhere, even after megabytes of text.
        let mut late = vec![b'x'; 300_000];
        late.push(0);
        fs::write(&path, &late).unwrap();
        assert_eq!(read_text(&path).unwrap_err().kind, ErrorKind::NotText);

        // UTF-16 that decodes to NUL characters is binary too.
        fs::write(&path, [0xFF, 0xFE, b'a', 0, 0, 0]).unwrap();
        let err = read_text(&path).unwrap_err();
        assert!(err.message.contains("binary file"), "{}", err.message);
    }

    #[test]
    fn undecodable_files_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("broken.txt");
        // An unpaired surrogate in UTF-16LE.
        fs::write(&path, [0xFF, 0xFE, b'a', 0, 0x00, 0xD8, b'b', 0]).unwrap();
        let err = read_text(&path).unwrap_err();
        assert_eq!(err.kind, ErrorKind::NotText);
        assert!(
            err.message.contains("not valid UTF-16LE"),
            "{}",
            err.message
        );

        // Half a UTF-16 code unit at the end.
        fs::write(&path, [0xFE, 0xFF, 0, b'a', 0]).unwrap();
        let err = read_text(&path).unwrap_err();
        assert!(
            err.message.contains("not valid UTF-16BE"),
            "{}",
            err.message
        );
    }

    #[test]
    fn oversized_files_are_refused_with_their_size() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("huge.log");
        // A sparse file: no disk space is used for the 64 MiB + 1 byte.
        let file = File::create(&path).unwrap();
        file.set_len(MAX_TEXT_BYTES + 1).unwrap();
        drop(file);
        let err = read_text(&path).unwrap_err();
        assert_eq!(err.kind, ErrorKind::NotText);
        assert!(err.message.contains("too large"), "{}", err.message);
        assert!(err.message.contains("64 MB"), "{}", err.message);

        // The limit itself is checked on what is read, not only on the size
        // the file system reported.
        let small = dir.path().join("small.txt");
        fs::write(&small, "0123456789").unwrap();
        let err = read_limited(&small, 4, |size| Error::other(format!("{size}"))).unwrap_err();
        assert_eq!(err.message, "10");
        assert_eq!(
            read_limited(&small, 10, |_| Error::other("no")).unwrap().0,
            b"0123456789"
        );
    }

    #[test]
    fn folders_and_missing_files_are_not_text() {
        let dir = tempfile::tempdir().unwrap();
        let err = read_text(dir.path()).unwrap_err();
        assert_eq!(err.kind, ErrorKind::InvalidInput);
        let err = read_text(&dir.path().join("nope.txt")).unwrap_err();
        assert_eq!(err.kind, ErrorKind::NotFound);
    }

    #[test]
    fn unknown_encoding_labels_mean_utf8() {
        assert_eq!(
            encode("héllo", "no-such-charset", false).unwrap(),
            "héllo".as_bytes()
        );
        assert_eq!(encode("héllo", "", false).unwrap(), "héllo".as_bytes());
        assert_eq!(encode("a", "utf-8", true).unwrap(), b"\xEF\xBB\xBFa");
        // Labels are matched as the Encoding Standard says: any case, and
        // with surrounding white space.
        assert_eq!(encode("é", " WINDOWS-1252 ", false).unwrap(), b"\xe9");
        assert_eq!(encode("é", "latin1", false).unwrap(), b"\xe9");
        assert_eq!(encode("a", "UTF-16LE", false).unwrap(), b"a\0");
        assert_eq!(encode("a", "UTF-16BE", true).unwrap(), b"\xFE\xFF\0a");
        // A mark makes no sense for legacy encodings and is not written.
        assert_eq!(encode("a", "windows-1252", true).unwrap(), b"a");
    }

    #[test]
    fn unrepresentable_characters_are_an_error_and_nothing_is_written() {
        assert_eq!(
            encode("smile 🙂", "windows-1252", false),
            Err("windows-1252")
        );

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("legacy.txt");
        fs::write(&path, b"caf\xe9\n").unwrap();
        let err = write_text(&path, "café 🙂\n", Eol::Lf, "windows-1252", false).unwrap_err();
        assert_eq!(err.kind, ErrorKind::InvalidInput);
        assert!(err.message.contains("windows-1252"), "{}", err.message);
        assert!(err.message.contains("UTF-8"), "{}", err.message);
        assert_eq!(fs::read(&path).unwrap(), b"caf\xe9\n");
    }

    #[test]
    fn multi_byte_legacy_encodings_are_detected() {
        // 「こんにちは、世界。日本語のテキストです。」 in Shift_JIS.
        let (bytes, _, unmappable) =
            encoding_rs::SHIFT_JIS.encode("こんにちは、世界。日本語のテキストです。\n");
        assert!(!unmappable);
        let read = round_trip(&bytes);
        assert_eq!(read.encoding, "Shift_JIS");
        assert_eq!(read.text, "こんにちは、世界。日本語のテキストです。\n");
    }

    #[test]
    fn sizes_are_readable() {
        assert_eq!(human_size(0), "0 bytes");
        assert_eq!(human_size(1023), "1023 bytes");
        assert_eq!(human_size(1024), "1 KB");
        assert_eq!(human_size(1536), "1.5 KB");
        assert_eq!(human_size(MAX_TEXT_BYTES), "64 MB");
        assert_eq!(human_size(MAX_TEXT_BYTES + 1), "64 MB");
        assert_eq!(human_size(5 * 1024 * 1024 * 1024), "5 GB");
        assert_eq!(human_size(u64::MAX), "16777216 TB");
    }

    #[test]
    fn saving_creates_missing_folders_and_reports_the_new_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("new/deep/file.rs");
        let meta = write_text(&path, "fn main() {}\n", Eol::Lf, "UTF-8", false).unwrap();
        assert_eq!(meta.size, 13);
        assert_eq!(meta.kind, FileKind::Text);
        assert_eq!(meta.mime, "text/x-rust");
        assert_eq!(fs::read_to_string(&path).unwrap(), "fn main() {}\n");
    }
}
