// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! The state behind [`ProjectIndex`](crate::ProjectIndex): editor overlays
//! and per-file summaries that are rebuilt when a file changes.
//!
//! Nothing is indexed ahead of time. A summary is computed the first time an
//! analysis asks for a file and is reused until the file's modification time
//! or size changes, or until the editor supplies a different buffer for it.

use std::{
    collections::HashMap,
    hash::Hash,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::SystemTime,
};

use parking_lot::{Mutex, RwLock};

/// Files larger than this are not summarised: they are generated bundles or
/// data, and reading them on a keystroke would stall the editor.
const MAX_FILE_BYTES: u64 = 4 * 1024 * 1024;

/// What identifies one version of a file's contents.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Stamp {
    /// An editor buffer, by the sequence number it was registered with.
    Overlay(u64),
    /// The file on disk.
    Disk(Option<SystemTime>, u64),
}

/// An editor buffer registered for a path.
#[derive(Debug, Clone)]
struct Overlay {
    text: Arc<str>,
    id: u64,
}

/// What the cache holds for one file: the value, and the state of the file
/// it was derived from.
type Entry<T> = (Stamp, Option<Arc<T>>);

/// A cache of values derived from files, each valid for one [`Stamp`].
#[derive(Debug)]
pub(crate) struct FileCache<K, T> {
    entries: Mutex<HashMap<K, Entry<T>>>,
}

impl<K, T> Default for FileCache<K, T> {
    fn default() -> Self {
        Self {
            entries: Mutex::new(HashMap::new()),
        }
    }
}

impl<K: Eq + Hash + Clone, T> FileCache<K, T> {
    pub fn clear(&self) {
        self.entries.lock().clear();
    }

    pub fn remove(&self, key: &K) {
        self.entries.lock().remove(key);
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.entries.lock().len()
    }
}

/// The shared state of a project index.
#[derive(Debug, Default)]
pub(crate) struct Inner {
    root: RwLock<Option<PathBuf>>,
    /// The Python interpreter chosen in the settings.
    interpreter: RwLock<Option<PathBuf>>,
    overlays: RwLock<HashMap<PathBuf, Overlay>>,
    next_overlay: AtomicU64,
    /// Python module summaries by file.
    pub python: FileCache<PathBuf, crate::python::model::Module>,
    /// Detected Python environments by workspace root.
    pub python_envs: crate::python::env::EnvCache,
    /// The Python files of the project, once they have been asked for.
    python_files: Mutex<Option<Arc<Vec<PathBuf>>>>,
}

impl Inner {
    pub fn root(&self) -> Option<PathBuf> {
        self.root.read().clone()
    }

    pub fn set_root(&self, root: Option<PathBuf>) {
        let mut current = self.root.write();
        if *current == root {
            return;
        }
        *current = root;
        drop(current);
        self.python.clear();
        self.python_envs.clear();
        *self.python_files.lock() = None;
    }

    pub fn interpreter(&self) -> Option<PathBuf> {
        self.interpreter.read().clone()
    }

    pub fn set_python(&self, interpreter: Option<PathBuf>) {
        let mut current = self.interpreter.write();
        if *current != interpreter {
            *current = interpreter;
            self.python_envs.clear();
        }
    }

    /// The Python files below the workspace root; `root` has to be it.
    /// Listed once, and again after a file has come or gone.
    pub fn python_files(&self, root: Option<&Path>) -> Arc<Vec<PathBuf>> {
        let Some(root) = root else {
            return Arc::default();
        };
        if let Some(files) = &*self.python_files.lock() {
            return files.clone();
        }
        let files = Arc::new(crate::python::files::python_files(root));
        *self.python_files.lock() = Some(files.clone());
        files
    }

    pub fn set_overlay(&self, path: &Path, text: Option<Arc<str>>) {
        let mut overlays = self.overlays.write();
        match text {
            Some(text) => {
                // Registering the same buffer again keeps its stamp, so
                // summaries stay valid.
                if let Some(existing) = overlays.get(path)
                    && Arc::ptr_eq(&existing.text, &text)
                {
                    return;
                }
                let id = self.next_overlay.fetch_add(1, Ordering::Relaxed) + 1;
                overlays.insert(path.to_path_buf(), Overlay { text, id });
            }
            None => {
                overlays.remove(path);
            }
        }
    }

    pub fn invalidate(&self, path: &Path) {
        let path = path.to_path_buf();
        self.python.remove(&path);
        {
            // A file that was not there before, or is not there any more
            // (or a directory, which can hold any number of either).
            let mut files = self.python_files.lock();
            let known = files.as_ref().is_some_and(|files| files.contains(&path));
            let python = path.extension().is_some_and(|e| e == "py" || e == "pyi");
            if known != path.is_file() && (known || python) || path.extension().is_none() {
                *files = None;
            }
        }
        // Environment markers decide where imports resolve to.
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
        if matches!(name, "pyvenv.cfg" | "pyproject.toml") || name.ends_with(".pth") {
            self.python_envs.clear();
        }
    }

    /// The stamp of the current contents of `path`: its overlay, or the file
    /// on disk. `None` when there is neither, or the file is too large.
    pub fn stamp(&self, path: &Path) -> Option<Stamp> {
        if let Some(overlay) = self.overlays.read().get(path) {
            return Some(Stamp::Overlay(overlay.id));
        }
        let meta = std::fs::metadata(path).ok()?;
        if !meta.is_file() || meta.len() > MAX_FILE_BYTES {
            return None;
        }
        Some(Stamp::Disk(meta.modified().ok(), meta.len()))
    }

    /// The current contents of `path`: its overlay, or the file on disk.
    pub fn read(&self, path: &Path) -> Option<Arc<str>> {
        if let Some(overlay) = self.overlays.read().get(path) {
            return Some(overlay.text.clone());
        }
        let meta = std::fs::metadata(path).ok()?;
        if !meta.is_file() || meta.len() > MAX_FILE_BYTES {
            return None;
        }
        // Source files that are not UTF-8 are read as far as they are.
        let bytes = std::fs::read(path).ok()?;
        let text = match String::from_utf8(bytes) {
            Ok(text) => text,
            Err(error) => String::from_utf8_lossy(error.as_bytes()).into_owned(),
        };
        // Everything downstream assumes `\n` line endings and no BOM.
        let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
        let text = if text.contains('\r') {
            text.replace("\r\n", "\n")
        } else {
            text.to_string()
        };
        Some(Arc::from(text))
    }

    /// The value `build` derives from the contents of `path`, computed once
    /// per version of the file. `None` when the file cannot be read or
    /// `build` gives up on it.
    pub fn derive<K, T>(
        &self,
        cache: &FileCache<K, T>,
        key: K,
        path: &Path,
        build: impl FnOnce(&str) -> Option<T>,
    ) -> Option<Arc<T>>
    where
        K: Eq + Hash + Clone,
    {
        let stamp = self.stamp(path)?;
        if let Some((cached, value)) = cache.entries.lock().get(&key)
            && *cached == stamp
        {
            return value.clone();
        }
        // Built outside the lock: summarising one file must not block the
        // analysis of another.
        let value = self.read(path).and_then(|text| build(&text)).map(Arc::new);
        cache.entries.lock().insert(key, (stamp, value.clone()));
        value
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn derived_values_follow_the_file_and_its_overlay() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.txt");
        std::fs::write(&path, "one").unwrap();
        let inner = Inner::default();
        let cache: FileCache<PathBuf, usize> = FileCache::default();
        let builds = std::cell::Cell::new(0);
        let len = |inner: &Inner| {
            inner
                .derive(&cache, path.clone(), &path, |text| {
                    builds.set(builds.get() + 1);
                    Some(text.len())
                })
                .map(|v| *v)
        };
        assert_eq!(len(&inner), Some(3));
        assert_eq!(len(&inner), Some(3));
        assert_eq!(builds.get(), 1);

        // A longer file has a different stamp.
        std::fs::write(&path, "three").unwrap();
        assert_eq!(len(&inner), Some(5));
        assert_eq!(builds.get(), 2);

        // An overlay wins over the file, and is built once per buffer.
        let buffer: Arc<str> = Arc::from("overlay!");
        inner.set_overlay(&path, Some(buffer.clone()));
        assert_eq!(len(&inner), Some(8));
        inner.set_overlay(&path, Some(buffer));
        assert_eq!(len(&inner), Some(8));
        assert_eq!(builds.get(), 3);
        inner.set_overlay(&path, None);
        assert_eq!(len(&inner), Some(5));

        // Missing files derive nothing, overlays for them still work.
        let missing = dir.path().join("missing.txt");
        assert!(inner.read(&missing).is_none());
        inner.set_overlay(&missing, Some(Arc::from("x")));
        assert_eq!(inner.read(&missing).as_deref(), Some("x"));
    }

    #[test]
    fn files_are_normalised_when_read() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.py");
        std::fs::write(&path, b"\xef\xbb\xbfx = 1\r\ny = 2\r\n").unwrap();
        let inner = Inner::default();
        assert_eq!(inner.read(&path).as_deref(), Some("x = 1\ny = 2\n"));
        std::fs::write(&path, b"ok = 1\n\xff\xfe").unwrap();
        assert_eq!(
            inner.read(&path).as_deref(),
            Some("ok = 1\n\u{fffd}\u{fffd}")
        );
    }

    #[test]
    fn changing_the_root_clears_what_was_cached() {
        let inner = Inner::default();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("m.py");
        std::fs::write(&path, "x = 1\n").unwrap();
        inner.derive(&inner.python, path.clone(), &path, |text| {
            Some(crate::python::model::summarise(
                text,
                "m",
                crate::python::model::Origin::File(path.clone()),
            ))
        });
        assert_eq!(inner.python.len(), 1);
        inner.set_root(Some(dir.path().to_path_buf()));
        assert_eq!(inner.python.len(), 0);
        assert_eq!(inner.root().as_deref(), Some(dir.path()));
    }
}
