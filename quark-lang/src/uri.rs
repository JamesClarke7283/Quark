// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! File URIs ↔ platform paths.
//!
//! Language servers name documents by URI, Quark by absolute, platform-native
//! path. The conversion is written out for both path styles instead of
//! leaning on `std::path`, so that the Windows rules (drive letters, UNC
//! shares, verbatim prefixes) are exercised by the tests on every platform.
//!
//! URIs are produced the way Visual Studio Code produces them, because that
//! is the form every language server is tested against: everything outside
//! RFC 3986's *unreserved* set is percent-encoded and Windows drive letters
//! are lower-cased (`file:///c%3A/Users/me/a%20b.rs`). Parsing accepts any
//! spelling a server may answer with.

use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, percent_decode_str, utf8_percent_encode};
use url::Url;

/// How paths are written on a platform.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PathStyle {
    /// `/home/me/main.rs`
    Posix,
    /// `C:\Users\me\main.rs` and `\\server\share\main.rs`
    Windows,
}

impl PathStyle {
    /// The style of the platform Quark is running on.
    pub(crate) const NATIVE: PathStyle = if cfg!(windows) {
        PathStyle::Windows
    } else {
        PathStyle::Posix
    };

    fn separator(self) -> char {
        match self {
            PathStyle::Posix => '/',
            PathStyle::Windows => '\\',
        }
    }

    fn is_separator(self, c: char) -> bool {
        match self {
            PathStyle::Posix => c == '/',
            PathStyle::Windows => c == '\\' || c == '/',
        }
    }
}

/// Everything except RFC 3986 "unreserved" characters is escaped.
const ESCAPED: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'.')
    .remove(b'_')
    .remove(b'~');

fn encode(segment: &str) -> impl std::fmt::Display + '_ {
    utf8_percent_encode(segment, ESCAPED)
}

/// The parts of an absolute Windows path.
struct WindowsPath<'a> {
    /// `Some("server")` for `\\server\share\…`.
    host: Option<&'a str>,
    /// The drive letter of `C:\…`.
    drive: Option<char>,
    /// What follows the prefix, without a leading separator.
    rest: &'a str,
}

fn parse_windows(path: &str) -> Option<WindowsPath<'_>> {
    let is_sep = |c: char| c == '\\' || c == '/';
    let mut path = path;
    let mut unc = false;
    // Verbatim prefixes: `\\?\C:\…` and `\\?\UNC\server\share\…`.
    if let Some(verbatim) = path.strip_prefix(r"\\?\") {
        let head = verbatim.get(..4).unwrap_or("");
        if head.eq_ignore_ascii_case(r"UNC\") {
            path = &verbatim[4..];
            unc = true;
        } else {
            path = verbatim;
        }
    } else if path.starts_with(r"\\.\") {
        // Device namespace: not a file a language server could open.
        return None;
    } else if path.len() >= 2 && path.chars().take(2).all(is_sep) {
        path = &path[2..];
        unc = true;
    }
    if unc {
        let (host, rest) = match path.find(is_sep) {
            Some(at) => (&path[..at], &path[at + 1..]),
            None => (path, ""),
        };
        if host.is_empty() {
            return None;
        }
        return Some(WindowsPath {
            host: Some(host),
            drive: None,
            rest,
        });
    }
    let mut chars = path.chars();
    let drive = chars.next().filter(char::is_ascii_alphabetic)?;
    if chars.next() != Some(':') {
        return None;
    }
    let rest = &path[2..];
    // `C:foo` is relative to the drive's current directory: not absolute.
    let rest = rest.strip_prefix(is_sep)?;
    Some(WindowsPath {
        host: None,
        drive: Some(drive),
        rest,
    })
}

/// The `file:` URI of an absolute path written in `style`, or `None` when
/// the path is not absolute.
pub(crate) fn path_to_uri_with(path: &str, style: PathStyle) -> Option<String> {
    let mut uri = String::with_capacity(path.len() + 16);
    uri.push_str("file://");
    let rest = match style {
        PathStyle::Posix => path.strip_prefix('/')?,
        PathStyle::Windows => {
            let parsed = parse_windows(path)?;
            if let Some(host) = parsed.host {
                uri.push_str(&encode(host).to_string());
            }
            if let Some(drive) = parsed.drive {
                uri.push('/');
                uri.push(drive.to_ascii_lowercase());
                uri.push_str("%3A");
            }
            parsed.rest
        }
    };
    let mut any = false;
    for segment in rest.split(|c| style.is_separator(c)) {
        if segment.is_empty() {
            continue;
        }
        any = true;
        uri.push('/');
        uri.push_str(&encode(segment).to_string());
    }
    // `/` and `C:\` are directories: keep the slash that says so.
    if !any {
        uri.push('/');
    }
    Some(uri)
}

/// The path, written in `style`, that a `file:` URI names. `None` for other
/// schemes and for URIs that cannot be a path on such a platform.
pub(crate) fn uri_to_path_with(uri: &str, style: PathStyle) -> Option<String> {
    let url = Url::parse(uri).ok()?;
    if url.scheme() != "file" {
        return None;
    }
    let host = url
        .host_str()
        .filter(|host| !host.is_empty() && !host.eq_ignore_ascii_case("localhost"));
    let mut segments = Vec::new();
    for raw in url.path_segments()? {
        if raw.is_empty() {
            continue;
        }
        let segment = percent_decode_str(raw).decode_utf8().ok()?;
        // An encoded separator cannot be part of a file name.
        if segment.contains(|c| style.is_separator(c)) || segment.contains('\0') {
            return None;
        }
        segments.push(segment);
    }
    let sep = style.separator();
    let mut path = String::with_capacity(uri.len());
    match style {
        PathStyle::Posix => {
            if host.is_some() {
                return None;
            }
            if segments.is_empty() {
                path.push('/');
            }
        }
        PathStyle::Windows => {
            if let Some(host) = host {
                path.push_str(r"\\");
                path.push_str(&percent_decode_str(host).decode_utf8().ok()?);
            } else if let Some(first) = segments.first() {
                let mut chars = first.chars();
                let drive = chars.next().filter(char::is_ascii_alphabetic);
                match (drive, chars.next(), chars.next()) {
                    // The URL standard also reads the legacy `C|` as a drive.
                    (Some(drive), Some(':' | '|'), None) => {
                        path.push(drive.to_ascii_uppercase());
                        path.push(':');
                        segments.remove(0);
                        if segments.is_empty() {
                            path.push(sep);
                        }
                    }
                    _ => {}
                }
            } else {
                path.push(sep);
            }
        }
    }
    for segment in &segments {
        path.push(sep);
        path.push_str(segment);
    }
    Some(path)
}

/// A normalised form of `path` for comparing paths that name the same file
/// but were spelled by different programs.
///
/// On Windows this lower-cases the path (file names are case-insensitive and
/// servers disagree on the case of the drive letter), unifies the separators
/// and drops verbatim prefixes; on other platforms only redundant separators
/// are removed. The file system is never consulted.
pub(crate) fn path_key_with(path: &str, style: PathStyle) -> String {
    match style {
        PathStyle::Posix => {
            if !path.starts_with('/') {
                // Not absolute: compare it as it is.
                return path.to_owned();
            }
            let mut key = String::with_capacity(path.len());
            for segment in path.split('/').filter(|s| !s.is_empty()) {
                key.push('/');
                key.push_str(segment);
            }
            if key.is_empty() {
                key.push('/');
            }
            key
        }
        PathStyle::Windows => {
            let Some(parsed) = parse_windows(path) else {
                return path.replace('/', "\\").to_lowercase();
            };
            let mut key = String::with_capacity(path.len());
            if let Some(host) = parsed.host {
                key.push_str(r"\\");
                key.push_str(&host.to_lowercase());
            }
            if let Some(drive) = parsed.drive {
                key.push(drive.to_ascii_lowercase());
                key.push(':');
            }
            let before = key.len();
            for segment in parsed
                .rest
                .split(['\\', '/'])
                .filter(|segment| !segment.is_empty())
            {
                key.push('\\');
                key.push_str(&segment.to_lowercase());
            }
            if key.len() == before && parsed.drive.is_some() {
                key.push('\\');
            }
            key
        }
    }
}

/// What remains of `path_key` below the directory `root_key`, without the
/// leading separator. Both arguments are [`path_key_with`] results.
#[cfg(test)]
pub(crate) fn key_below<'a>(
    path_key: &'a str,
    root_key: &str,
    style: PathStyle,
) -> Option<&'a str> {
    let sep = style.separator();
    let root = root_key.strip_suffix(sep).unwrap_or(root_key);
    let rest = path_key.strip_prefix(root)?;
    if rest.is_empty() {
        return Some("");
    }
    rest.strip_prefix(sep)
}

/// [`path_to_uri_with`] for the platform Quark runs on.
pub(crate) fn path_to_uri(path: &str) -> Option<String> {
    path_to_uri_with(path, PathStyle::NATIVE)
}

/// [`uri_to_path_with`] for the platform Quark runs on.
pub(crate) fn uri_to_path(uri: &str) -> Option<String> {
    uri_to_path_with(uri, PathStyle::NATIVE)
}

/// [`path_key_with`] for the platform Quark runs on.
pub(crate) fn path_key(path: &str) -> String {
    path_key_with(path, PathStyle::NATIVE)
}

/// Parse a URI string into the type `lsp-types` uses in message shapes.
///
/// `lsp-types` accepts only strict RFC 3986 syntax; [`path_to_uri_with`]
/// always produces it.
pub(crate) fn lsp_uri(uri: &str) -> Option<lsp_types::Uri> {
    uri.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn posix(path: &str) -> String {
        path_to_uri_with(path, PathStyle::Posix).unwrap()
    }

    fn windows(path: &str) -> String {
        path_to_uri_with(path, PathStyle::Windows).unwrap()
    }

    #[test]
    fn posix_paths_become_file_uris() {
        assert_eq!(posix("/home/me/main.rs"), "file:///home/me/main.rs");
        assert_eq!(posix("/"), "file:///");
        assert_eq!(posix("/a//b/"), "file:///a/b");
        assert_eq!(
            posix("/tmp/a b/c#d?e%f.rs"),
            "file:///tmp/a%20b/c%23d%3Fe%25f.rs"
        );
        assert_eq!(
            posix("/srv/app/[slug]/päge.tsx"),
            "file:///srv/app/%5Bslug%5D/p%C3%A4ge.tsx"
        );
        assert_eq!(posix("/x/🌍.py"), "file:///x/%F0%9F%8C%8D.py");
        assert_eq!(path_to_uri_with("relative/x.rs", PathStyle::Posix), None);
        assert_eq!(path_to_uri_with("", PathStyle::Posix), None);
    }

    #[test]
    fn windows_drive_paths_become_file_uris() {
        assert_eq!(
            windows(r"C:\Users\me\main.rs"),
            "file:///c%3A/Users/me/main.rs"
        );
        assert_eq!(windows("d:/work/a b.ts"), "file:///d%3A/work/a%20b.ts");
        assert_eq!(windows(r"C:\"), "file:///c%3A/");
        assert_eq!(
            windows(r"\\?\C:\Users\me\x.rs"),
            "file:///c%3A/Users/me/x.rs"
        );
        assert_eq!(path_to_uri_with(r"C:relative.rs", PathStyle::Windows), None);
        assert_eq!(path_to_uri_with(r"\rooted\x.rs", PathStyle::Windows), None);
        assert_eq!(path_to_uri_with(r"\\.\COM1", PathStyle::Windows), None);
        assert_eq!(path_to_uri_with("x.rs", PathStyle::Windows), None);
    }

    #[test]
    fn windows_unc_paths_become_file_uris_with_a_host() {
        assert_eq!(
            windows(r"\\server\share\dir\x.rs"),
            "file://server/share/dir/x.rs"
        );
        assert_eq!(
            windows(r"\\?\UNC\server\c$\x y.rs"),
            "file://server/c%24/x%20y.rs"
        );
        assert_eq!(
            windows(r"\\wsl.localhost\Ubuntu\home\me\a.py"),
            "file://wsl.localhost/Ubuntu/home/me/a.py"
        );
        assert_eq!(path_to_uri_with(r"\\", PathStyle::Windows), None);
    }

    #[test]
    fn every_produced_uri_is_strict_enough_for_lsp_types() {
        for uri in [
            posix("/srv/app/[slug]/a^b|c{d}.tsx"),
            posix("/tmp/with space/and'quote\"/`tick`.py"),
            windows(r"C:\Program Files (x86)\a&b\c=d;e,f.rs"),
            windows(r"\\server\share$\x.rs"),
        ] {
            assert!(lsp_uri(&uri).is_some(), "{uri} must parse");
        }
    }

    #[test]
    fn file_uris_become_posix_paths() {
        let path = |uri: &str| uri_to_path_with(uri, PathStyle::Posix);
        assert_eq!(
            path("file:///home/me/main.rs").as_deref(),
            Some("/home/me/main.rs")
        );
        assert_eq!(
            path("file:///tmp/a%20b/c%23d%3Fe%25f.rs").as_deref(),
            Some("/tmp/a b/c#d?e%f.rs")
        );
        // Servers built on the `url` crate leave brackets unescaped.
        assert_eq!(
            path("file:///srv/app/[slug]/p%C3%A4ge.tsx").as_deref(),
            Some("/srv/app/[slug]/päge.tsx")
        );
        assert_eq!(
            path("file://localhost/etc/hosts").as_deref(),
            Some("/etc/hosts")
        );
        assert_eq!(path("file:///").as_deref(), Some("/"));
        assert_eq!(path("FILE:///x/y").as_deref(), Some("/x/y"));
        assert_eq!(path("file:///x/y?query#fragment").as_deref(), Some("/x/y"));
        assert_eq!(path("file://server/share/x"), None);
        assert_eq!(path("file:///a%2Fb"), None);
        assert_eq!(path("untitled:Untitled-1"), None);
        assert_eq!(path("https://example.org/x.rs"), None);
        assert_eq!(path("not a uri"), None);
    }

    #[test]
    fn file_uris_become_windows_paths() {
        let path = |uri: &str| uri_to_path_with(uri, PathStyle::Windows);
        // Visual Studio Code's spelling, rust-analyzer's and the `url` crate's.
        for uri in [
            "file:///c%3A/Users/me/main.rs",
            "file:///c:/Users/me/main.rs",
            "file:///C:/Users/me/main.rs",
            "file:///C%3a/Users/me/main.rs",
            "file:///C|/Users/me/main.rs",
        ] {
            assert_eq!(path(uri).as_deref(), Some(r"C:\Users\me\main.rs"), "{uri}");
        }
        assert_eq!(path("file:///c%3A/").as_deref(), Some(r"C:\"));
        assert_eq!(path("file:///c%3A").as_deref(), Some(r"C:\"));
        assert_eq!(
            path("file:///d%3A/a%20b/%5Bid%5D.ts").as_deref(),
            Some(r"D:\a b\[id].ts")
        );
        assert_eq!(
            path("file://server/share/dir/x.rs").as_deref(),
            Some(r"\\server\share\dir\x.rs")
        );
        assert_eq!(
            path("file://wsl.localhost/Ubuntu/home/me/a.py").as_deref(),
            Some(r"\\wsl.localhost\Ubuntu\home\me\a.py")
        );
        assert_eq!(path("file:///c%3A/a%5Cb"), None);
        assert_eq!(path("file:///rooted/x").as_deref(), Some(r"\rooted\x"));
    }

    #[test]
    fn paths_survive_the_round_trip() {
        for path in ["/", "/a", "/home/me/a b/ü🌍/[x]/%41.rs", "/weird/a:b@c!.py"] {
            let uri = posix(path);
            assert_eq!(
                uri_to_path_with(&uri, PathStyle::Posix).as_deref(),
                Some(path),
                "{uri}"
            );
        }
        for path in [
            r"C:\",
            r"C:\a",
            r"Z:\Users\Jörg\My Documents\a#b%20.rs",
            r"\\server\share",
            r"\\server\share\x\y.ts",
        ] {
            let uri = windows(path);
            assert_eq!(
                uri_to_path_with(&uri, PathStyle::Windows).as_deref(),
                Some(path),
                "{uri}"
            );
        }
    }

    #[test]
    fn keys_unify_the_spellings_of_one_path() {
        let key = |path: &str| path_key_with(path, PathStyle::Windows);
        assert_eq!(key(r"C:\Users\Me\Main.rs"), r"c:\users\me\main.rs");
        assert_eq!(key("c:/Users/Me//Main.rs"), r"c:\users\me\main.rs");
        assert_eq!(key(r"\\?\C:\Users\Me\Main.rs\"), r"c:\users\me\main.rs");
        assert_eq!(key(r"C:\"), r"c:\");
        assert_eq!(key(r"\\Server\Share\X"), r"\\server\share\x");
        assert_eq!(key(r"\\?\UNC\Server\Share\X"), r"\\server\share\x");
        assert_eq!(key("relative/Path"), r"relative\path");

        let key = |path: &str| path_key_with(path, PathStyle::Posix);
        assert_eq!(key("/Home/Me/a.rs"), "/Home/Me/a.rs");
        assert_eq!(key("/home//me/a.rs/"), "/home/me/a.rs");
        assert_eq!(key("/"), "/");
        assert_eq!(key("relative/x"), "relative/x");
    }

    #[test]
    fn keys_tell_what_is_below_a_directory() {
        fn below<'a>(path: &'a str, root: &str) -> Option<&'a str> {
            key_below(path, root, PathStyle::Posix)
        }
        assert_eq!(below("/w/src/a.rs", "/w"), Some("src/a.rs"));
        assert_eq!(below("/w", "/w"), Some(""));
        assert_eq!(below("/work/a.rs", "/w"), None);
        assert_eq!(below("/a.rs", "/"), Some("a.rs"));
        assert_eq!(below("/x/a.rs", "/w"), None);

        fn below_windows<'a>(path: &'a str, root: &str) -> Option<&'a str> {
            key_below(path, root, PathStyle::Windows)
        }
        assert_eq!(below_windows(r"c:\w\src\a.rs", r"c:\w"), Some(r"src\a.rs"));
        assert_eq!(below_windows(r"c:\a.rs", r"c:\"), Some("a.rs"));
        assert_eq!(below_windows(r"c:\work\a.rs", r"c:\w"), None);
    }
}
