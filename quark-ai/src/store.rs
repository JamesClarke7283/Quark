// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! Small file helpers shared by the provider registry, the credential store
//! and the session store: atomic writes, JSON files, identifiers and time.

use std::{
    fs,
    io::Write,
    path::Path,
    time::{SystemTime, UNIX_EPOCH},
};

use quark_protocol::{Error, ErrorKind, Result};
use serde::{Serialize, de::DeserializeOwned};

/// Milliseconds since the Unix epoch.
pub(crate) fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

/// A fresh random identifier: `prefix` followed by 32 hexadecimal digits.
pub(crate) fn new_id(prefix: &str) -> String {
    format!("{prefix}{}", uuid::Uuid::new_v4().simple())
}

/// Replace the file at `path` with `bytes` so that a crash at any moment
/// leaves either the old content or the new content, never a mixture.
///
/// The data is written to a temporary file in the same directory, flushed to
/// disk and renamed over the target. Everything this crate stores may contain
/// private data (keys, tokens, conversations), so the file is readable by its
/// owner only on Unix; elsewhere the user profile's access control applies.
pub(crate) fn write_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .ok_or_else(|| {
            Error::invalid(format!(
                "{} has no parent directory to write into",
                path.display()
            ))
        })?;
    fs::create_dir_all(parent).map_err(|e| io_error("create", parent, e))?;
    let mut file =
        tempfile::NamedTempFile::new_in(parent).map_err(|e| io_error("write to", parent, e))?;
    file.write_all(bytes)
        .map_err(|e| io_error("write", path, e))?;
    file.flush().map_err(|e| io_error("write", path, e))?;
    restrict_to_owner(file.path());
    // Durability is best effort: some file systems refuse fsync.
    let _ = file.as_file().sync_all();
    file.persist(path)
        .map_err(|e| io_error("replace", path, e.error))?;
    Ok(())
}

#[cfg(unix)]
fn restrict_to_owner(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    // `NamedTempFile` already creates the file with mode 0600; this makes the
    // intent independent of that detail and of the process umask.
    let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
}

#[cfg(not(unix))]
fn restrict_to_owner(_path: &Path) {}

/// Serialise `value` as pretty JSON and store it with [`write_atomic`].
pub(crate) fn write_json<T: Serialize + ?Sized>(path: &Path, value: &T) -> Result<()> {
    let mut bytes = serde_json::to_vec_pretty(value)
        .map_err(|e| Error::other(format!("Could not serialise {}: {e}", path.display())))?;
    bytes.push(b'\n');
    write_atomic(path, &bytes)
}

/// Read a JSON file. A missing file is `Ok(None)`; a file that exists but
/// cannot be parsed is an error that names it, so that it is never silently
/// replaced by defaults.
pub(crate) fn read_json<T: DeserializeOwned>(path: &Path) -> Result<Option<T>> {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(io_error("read", path, e)),
    };
    serde_json::from_slice(&bytes).map(Some).map_err(|e| {
        Error::new(
            ErrorKind::InvalidInput,
            format!("{} is damaged and could not be read: {e}", path.display()),
        )
    })
}

/// An I/O error with the path and the attempted action in its message.
pub(crate) fn io_error(action: &str, path: &Path, error: std::io::Error) -> Error {
    let kind = if error.kind() == std::io::ErrorKind::NotFound {
        ErrorKind::NotFound
    } else {
        ErrorKind::Io
    };
    Error::new(
        kind,
        format!("Could not {action} {}: {error}", path.display()),
    )
}

/// The date of `ms` (milliseconds since the Unix epoch) in UTC as
/// `YYYY-MM-DD`, for the system prompt.
pub(crate) fn utc_date(ms: u64) -> String {
    // Civil-from-days (Howard Hinnant's algorithm), valid for the whole range
    // of `u64` milliseconds.
    let days = (ms / 86_400_000) as i64;
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!("{year:04}-{month:02}-{day:02}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn atomic_writes_replace_content_and_create_directories() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested").join("file.json");
        write_atomic(&path, b"one").unwrap();
        write_atomic(&path, b"two").unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"two");
        // No temporary files are left behind.
        let names: Vec<_> = fs::read_dir(path.parent().unwrap())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names, ["file.json"]);
    }

    #[cfg(unix)]
    #[test]
    fn written_files_are_private_to_the_owner() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("secret.json");
        write_json(&path, &serde_json::json!({ "key": "value" })).unwrap();
        let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }

    #[test]
    fn json_files_round_trip_and_report_damage() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("data.json");
        assert_eq!(read_json::<Vec<u32>>(&path).unwrap(), None);
        write_json(&path, &vec![1u32, 2, 3]).unwrap();
        assert_eq!(read_json::<Vec<u32>>(&path).unwrap(), Some(vec![1, 2, 3]));
        fs::write(&path, b"{ not json").unwrap();
        let error = read_json::<Vec<u32>>(&path).unwrap_err();
        assert_eq!(error.kind, ErrorKind::InvalidInput);
        assert!(error.message.contains("data.json"), "{}", error.message);
    }

    #[test]
    fn identifiers_are_unique_and_prefixed() {
        let a = new_id("msg_");
        let b = new_id("msg_");
        assert!(a.starts_with("msg_") && a.len() == 36);
        assert_ne!(a, b);
    }

    #[test]
    fn dates_are_formatted_in_utc() {
        assert_eq!(utc_date(0), "1970-01-01");
        assert_eq!(utc_date(951_782_400_000), "2000-02-29");
        assert_eq!(utc_date(1_795_478_400_000), "2026-11-24");
        assert_eq!(utc_date(1_795_564_799_999), "2026-11-24");
        assert_eq!(utc_date(1_795_564_800_000), "2026-11-25");
    }
}
