// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! Small helpers shared by the modules of this crate: path conversions,
//! error construction and time.

use std::{
    fs::Metadata,
    io,
    path::{Component, Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

use quark_protocol::{Error, ErrorKind};

/// The platform-native string form of `path` that crosses the IPC bridge.
pub(crate) fn path_string(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

/// `path` made absolute against the current directory without resolving
/// symbolic links, so that the spelling the user chose is kept.
pub(crate) fn absolute(path: &Path) -> PathBuf {
    std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf())
}

/// The canonical form of `path` (symbolic links resolved, and on Windows
/// without the `\\?\` prefix wherever that is safe). Falls back to the
/// absolute path when the file does not exist.
pub(crate) fn canonical(path: &Path) -> PathBuf {
    dunce::canonicalize(path).unwrap_or_else(|_| absolute(path))
}

/// `rel` as a `/`-separated string, the form relative paths have in the
/// protocol whatever the platform.
pub(crate) fn slash_path(rel: &Path) -> String {
    let mut out = String::new();
    for component in rel.components() {
        if let Component::Normal(name) = component {
            if !out.is_empty() {
                out.push('/');
            }
            out.push_str(&name.to_string_lossy());
        }
    }
    out
}

/// The `/`-separated path of `path` below `root`, or `None` when it is not
/// inside `root`.
pub(crate) fn rel_slash(root: &Path, path: &Path) -> Option<String> {
    path.strip_prefix(root).ok().map(slash_path)
}

/// The last component of `path` for display, falling back to the whole path
/// for roots such as `/` or `C:\`.
pub(crate) fn display_name(path: &Path) -> String {
    match path.file_name() {
        Some(name) => name.to_string_lossy().into_owned(),
        None => path_string(path),
    }
}

/// The operating system's description of `err` without the trailing
/// "(os error N)", which means nothing to a user.
pub(crate) fn io_reason(err: &io::Error) -> String {
    let text = err.to_string();
    match text.rfind(" (os error ") {
        Some(at) if text.ends_with(')') => text[..at].to_owned(),
        _ => text,
    }
}

/// An error for a failed file-system operation: "Could not `action` `path`:
/// reason". The kind is [`ErrorKind::NotFound`] when the file is missing and
/// [`ErrorKind::Io`] otherwise.
pub(crate) fn io_error(action: &str, path: &Path, err: &io::Error) -> Error {
    let kind = if err.kind() == io::ErrorKind::NotFound {
        ErrorKind::NotFound
    } else {
        ErrorKind::Io
    };
    Error::new(
        kind,
        format!(
            "Could not {action} {}: {}",
            path.display(),
            io_reason(err)
        ),
    )
}

/// Milliseconds since the Unix epoch.
pub(crate) fn now_ms() -> u64 {
    millis(SystemTime::now())
}

/// The modification time of a file in milliseconds since the Unix epoch, or
/// zero on file systems that do not record one.
pub(crate) fn modified_ms(meta: &Metadata) -> u64 {
    meta.modified().map(millis).unwrap_or(0)
}

fn millis(time: SystemTime) -> u64 {
    time.duration_since(UNIX_EPOCH)
        .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

/// 64-bit FNV-1a. Unlike `DefaultHasher` its output never changes between
/// Rust versions, which makes it fit for naming files on disk.
pub(crate) fn fnv1a64(bytes: &[u8]) -> u64 {
    const OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;
    const PRIME: u64 = 0x0000_0100_0000_01b3;
    bytes.iter().fold(OFFSET_BASIS, |hash, byte| {
        (hash ^ u64::from(*byte)).wrapping_mul(PRIME)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fnv1a64_matches_the_reference_vectors() {
        // Test vectors from the FNV reference implementation.
        assert_eq!(fnv1a64(b""), 0xcbf2_9ce4_8422_2325);
        assert_eq!(fnv1a64(b"a"), 0xaf63_dc4c_8601_ec8c);
        assert_eq!(fnv1a64(b"foobar"), 0x8594_4171_f739_67e8);
    }

    #[test]
    fn relative_paths_use_forward_slashes() {
        let root = Path::new("/work/project");
        let file = root.join("src").join("main.rs");
        assert_eq!(rel_slash(root, &file).as_deref(), Some("src/main.rs"));
        assert_eq!(rel_slash(root, root).as_deref(), Some(""));
        assert_eq!(rel_slash(root, Path::new("/elsewhere/x")), None);
        assert_eq!(slash_path(Path::new("./a/./b")), "a/b");
    }

    #[test]
    fn io_errors_keep_their_kind_and_lose_the_errno() {
        let missing = io::Error::from_raw_os_error(2);
        let err = io_error("read", Path::new("/x/y"), &missing);
        assert_eq!(err.kind, ErrorKind::NotFound);
        assert!(err.message.starts_with("Could not read /x/y: "));
        assert!(!err.message.contains("os error"), "{}", err.message);

        let denied = io::Error::new(io::ErrorKind::PermissionDenied, "nope");
        let err = io_error("write", Path::new("/x/y"), &denied);
        assert_eq!(err.kind, ErrorKind::Io);
        assert_eq!(err.message, "Could not write /x/y: nope");
    }

    #[test]
    fn display_names_fall_back_to_the_path() {
        assert_eq!(display_name(Path::new("/a/b/project")), "project");
        assert_eq!(display_name(Path::new("/")), "/");
    }
}
