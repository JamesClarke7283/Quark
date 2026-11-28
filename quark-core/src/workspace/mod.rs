// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! An open folder: what projects it contains, a watcher that reports changes
//! on disk, and the file index behind "go to file".

pub(crate) mod projects;
mod watcher;

use std::{
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use nucleo_matcher::{
    Config, Matcher, Utf32Str,
    pattern::{CaseMatching, Normalization, Pattern},
};
use parking_lot::Mutex;
use quark_protocol::{
    Error, Result,
    events::{self, EventSink},
    fs::{FileMatch, FsChanged, PathMatch, WorkspaceInfo},
};

pub use projects::detect_projects;

use crate::{
    rules::{self, IgnoreRules},
    util::{canonical, display_name, path_string, rel_slash},
};

/// Files indexed for quick open at most. Beyond this the index is cut off
/// (in path order) rather than growing without bound.
const MAX_INDEXED_FILES: usize = 400_000;

/// A file list and the folders worked out from it.
type Folders = (Arc<Vec<String>>, Arc<Vec<String>>);

/// What the watcher and the workspace handle share.
pub(crate) struct Shared {
    root: PathBuf,
    rules: IgnoreRules,
    events: Arc<dyn EventSink>,
    /// Cached [`WorkspaceInfo`]; `None` when a manifest changed.
    info: Mutex<Option<WorkspaceInfo>>,
    /// Workspace-relative, `/`-separated paths of every file that is not
    /// ignored, in path order.
    index: Mutex<Option<Arc<Vec<String>>>>,
    /// The folders that hold indexed files, and the file list they were
    /// worked out from: they are derived again when that list is replaced.
    folders: Mutex<Option<Folders>>,
    index_stale: AtomicBool,
    index_building: AtomicBool,
}

impl Shared {
    pub(crate) fn root(&self) -> &Path {
        &self.root
    }

    pub(crate) fn rules(&self) -> &IgnoreRules {
        &self.rules
    }

    /// Record a problem that degrades the workspace without breaking it.
    pub(crate) fn warn(&self, reason: String) {
        log::warn!("{}: {reason}", self.root.display());
    }

    pub(crate) fn emit_fs_changed(&self, paths: Vec<String>) {
        if !paths.is_empty() {
            events::emit(
                self.events.as_ref(),
                events::FS_CHANGED,
                &FsChanged { paths },
            );
        }
    }

    pub(crate) fn emit_git_changed(&self) {
        self.events
            .emit(events::GIT_CHANGED, serde_json::Value::Null);
    }

    pub(crate) fn invalidate_index(&self) {
        self.index_stale.store(true, Ordering::Release);
    }

    pub(crate) fn invalidate_info(&self) {
        *self.info.lock() = None;
    }

    fn info(&self) -> WorkspaceInfo {
        if let Some(info) = self.info.lock().as_ref() {
            return info.clone();
        }
        let info = WorkspaceInfo {
            root: path_string(&self.root),
            name: display_name(&self.root),
            is_git: rules::git_layout(&self.root).is_some(),
            projects: projects::detect_with(&self.root, &self.rules),
            has_quark_dir: self.root.join(".quark").is_dir(),
        };
        *self.info.lock() = Some(info.clone());
        info
    }

    fn build_index(&self) -> Vec<String> {
        let mut files = Vec::new();
        for entry in self.rules.walk_builder().build().flatten() {
            if !entry.file_type().is_some_and(|kind| kind.is_file()) {
                continue;
            }
            if let Some(rel) = rel_slash(&self.root, entry.path()) {
                files.push(rel);
                if files.len() >= MAX_INDEXED_FILES {
                    break;
                }
            }
        }
        files.sort_by(|a, b| crate::natural::cmp_paths(a, b));
        files
    }

    /// The current file list. The first call builds it; later, a stale list
    /// is served while a fresh one is built in the background.
    fn files(self: &Arc<Self>) -> Arc<Vec<String>> {
        let current = self.index.lock().clone();
        match current {
            None => {
                self.index_stale.store(false, Ordering::Release);
                let built = Arc::new(self.build_index());
                *self.index.lock() = Some(Arc::clone(&built));
                built
            }
            Some(files) => {
                if self.index_stale.swap(false, Ordering::AcqRel)
                    && !self.index_building.swap(true, Ordering::AcqRel)
                {
                    let shared = Arc::clone(self);
                    let spawned = std::thread::Builder::new()
                        .name("quark-index".into())
                        .spawn(move || {
                            let built = Arc::new(shared.build_index());
                            *shared.index.lock() = Some(built);
                            shared.index_building.store(false, Ordering::Release);
                        });
                    if spawned.is_err() {
                        self.index_building.store(false, Ordering::Release);
                        self.index_stale.store(true, Ordering::Release);
                    }
                }
                files
            }
        }
    }

    /// The folders that contain indexed files, in path order, each ending
    /// with `/`.
    fn folders(self: &Arc<Self>, files: &Arc<Vec<String>>) -> Arc<Vec<String>> {
        if let Some((from, folders)) = self.folders.lock().as_ref()
            && Arc::ptr_eq(from, files)
        {
            return Arc::clone(folders);
        }
        let folders = Arc::new(folders_of(files));
        *self.folders.lock() = Some((Arc::clone(files), Arc::clone(&folders)));
        folders
    }
}

/// An open folder. Dropping it stops the watcher.
pub struct Workspace {
    shared: Arc<Shared>,
    _watch: watcher::WatchHandle,
}

impl Workspace {
    /// Open `root`, which must be an existing directory, and start watching
    /// it. Changes are reported through `events`.
    pub fn open(root: &Path, events: Arc<dyn EventSink>) -> Result<Workspace> {
        let root = canonical(root);
        if !root.is_dir() {
            return Err(Error::not_found(format!(
                "{} is not a folder",
                root.display()
            )));
        }
        let shared = Arc::new(Shared {
            rules: IgnoreRules::new(&root),
            root,
            events,
            info: Mutex::new(None),
            index: Mutex::new(None),
            folders: Mutex::new(None),
            index_stale: AtomicBool::new(false),
            index_building: AtomicBool::new(false),
        });
        let watch = watcher::WatchHandle::start(Arc::clone(&shared), watcher::Strategy::native());
        Ok(Workspace {
            shared,
            _watch: watch,
        })
    }

    /// The canonical root directory.
    pub fn root(&self) -> &Path {
        self.shared.root()
    }

    /// What the folder contains. Cached; refreshed when a manifest changes.
    pub fn info(&self) -> WorkspaceInfo {
        self.shared.info()
    }

    /// Fuzzy "go to file": the best `limit` matches for `query`, best first.
    /// An empty query lists the first files in path order.
    pub fn quick_open(&self, query: &str, limit: usize) -> Vec<FileMatch> {
        let files = self.shared.files();
        rank(self.shared.root(), &files, query, limit)
    }

    /// Files and folders for a path that is being typed, best first: what
    /// the assistant offers after an `@`. An empty query lists the top of
    /// the workspace, a query that names a folder (`src/`) lists what is in
    /// it, and anything else is matched fuzzily against every path.
    pub fn find_paths(&self, query: &str, limit: usize) -> Vec<PathMatch> {
        let files = self.shared.files();
        let folders = self.shared.folders(&files);
        rank_paths(&files, &folders, query, limit)
    }

    /// Whether `path` is ignored by the workspace's ignore rules.
    pub fn is_ignored(&self, path: &Path) -> bool {
        self.shared.rules().is_ignored(path, path.is_dir())
    }
}

/// Rank `files` (workspace-relative paths) against a query.
pub(crate) fn rank(root: &Path, files: &[String], query: &str, limit: usize) -> Vec<FileMatch> {
    let to_match = |rel: &String, score: u32, indices: Vec<u32>| FileMatch {
        path: path_string(&root.join(rel)),
        rel_path: rel.clone(),
        score,
        indices,
    };
    let query = query.trim();
    if query.is_empty() || limit == 0 {
        return files
            .iter()
            .take(limit)
            .map(|rel| to_match(rel, 0, Vec::new()))
            .collect();
    }

    let mut matcher = Matcher::new(Config::DEFAULT.match_paths());
    let pattern = Pattern::parse(query, CaseMatching::Smart, Normalization::Smart);
    let mut buffer = Vec::new();
    let mut scored: Vec<(u32, &String)> = Vec::new();
    for rel in files {
        let Some(score) = pattern.score(Utf32Str::new(rel, &mut buffer), &mut matcher) else {
            continue;
        };
        // A match inside the file name is worth more than one spread over
        // the directories leading to it.
        let name = rel.rsplit('/').next().unwrap_or(rel);
        let name_score = pattern
            .score(Utf32Str::new(name, &mut buffer), &mut matcher)
            .unwrap_or(0);
        scored.push((score + 2 * name_score, rel));
    }
    scored.sort_by(|a, b| {
        b.0.cmp(&a.0)
            .then_with(|| a.1.len().cmp(&b.1.len()))
            .then_with(|| a.1.cmp(b.1))
    });
    scored.truncate(limit);

    let mut indices = Vec::new();
    scored
        .into_iter()
        .map(|(score, rel)| {
            indices.clear();
            pattern.indices(Utf32Str::new(rel, &mut buffer), &mut matcher, &mut indices);
            indices.sort_unstable();
            indices.dedup();
            to_match(rel, score, indices.clone())
        })
        .collect()
}

/// Every folder on the way to one of `files`, in path order, each ending
/// with `/`.
fn folders_of(files: &[String]) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    let mut folders = Vec::new();
    let mut last_parent = "";
    for file in files {
        let Some((parent, _)) = file.rsplit_once('/') else {
            continue;
        };
        // Files arrive in path order, so most share the parent before them.
        if parent == last_parent {
            continue;
        }
        last_parent = parent;
        let mut end = 0;
        for part in parent.split('/') {
            end += part.len();
            let folder = &parent[..end];
            if seen.insert(folder) {
                folders.push(format!("{folder}/"));
            }
            end += 1;
        }
    }
    folders.sort_by(|a, b| crate::natural::cmp_paths(a, b));
    folders
}

/// Rank the workspace's `files` and `folders` against a path being typed.
pub(crate) fn rank_paths(
    files: &[String],
    folders: &[String],
    query: &str,
    limit: usize,
) -> Vec<PathMatch> {
    let entry = |rel: &String, is_dir: bool, indices: Vec<u32>| PathMatch {
        rel_path: rel.clone(),
        is_dir,
        indices,
    };
    let query = query.trim().trim_start_matches("./");
    if limit == 0 {
        return Vec::new();
    }
    // Nothing typed, or a folder named in full: show what is directly inside,
    // folders first, as a file browser would.
    let inside = if query.is_empty() {
        Some("")
    } else if query.ends_with('/') && folders.iter().any(|folder| folder == query) {
        Some(query)
    } else {
        None
    };
    if let Some(parent) = inside {
        let direct = |rel: &&String| {
            rel.strip_prefix(parent)
                .is_some_and(|rest| !rest.is_empty() && !rest.trim_end_matches('/').contains('/'))
        };
        let marked: Vec<u32> = (0..parent.chars().count() as u32).collect();
        return folders
            .iter()
            .filter(direct)
            .map(|rel| entry(rel, true, marked.clone()))
            .chain(
                files
                    .iter()
                    .filter(direct)
                    .map(|rel| entry(rel, false, marked.clone())),
            )
            .take(limit)
            .collect();
    }

    let mut matcher = Matcher::new(Config::DEFAULT.match_paths());
    let pattern = Pattern::parse(query, CaseMatching::Smart, Normalization::Smart);
    let mut buffer = Vec::new();
    let mut scored: Vec<(u32, &String, bool)> = Vec::new();
    for (rel, is_dir) in folders
        .iter()
        .map(|rel| (rel, true))
        .chain(files.iter().map(|rel| (rel, false)))
    {
        let Some(score) = pattern.score(Utf32Str::new(rel, &mut buffer), &mut matcher) else {
            continue;
        };
        // As for "go to file": a match in the last name counts for more
        // than one spread over the folders leading to it.
        let name = rel.trim_end_matches('/').rsplit('/').next().unwrap_or(rel);
        let name_score = pattern
            .score(Utf32Str::new(name, &mut buffer), &mut matcher)
            .unwrap_or(0);
        scored.push((score + 2 * name_score, rel, is_dir));
    }
    scored.sort_by(|a, b| {
        b.0.cmp(&a.0)
            .then_with(|| a.1.len().cmp(&b.1.len()))
            .then_with(|| a.1.cmp(b.1))
    });
    scored.truncate(limit);

    let mut indices = Vec::new();
    scored
        .into_iter()
        .map(|(_, rel, is_dir)| {
            indices.clear();
            pattern.indices(Utf32Str::new(rel, &mut buffer), &mut matcher, &mut indices);
            indices.sort_unstable();
            indices.dedup();
            entry(rel, is_dir, indices.clone())
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use std::{
        fs,
        sync::mpsc,
        time::{Duration, Instant},
    };

    use super::*;

    struct Channel(Mutex<mpsc::Sender<(String, serde_json::Value)>>);
    impl EventSink for Channel {
        fn emit(&self, event: &str, payload: serde_json::Value) {
            let _ = self.0.lock().send((event.to_owned(), payload));
        }
    }

    fn files(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn an_empty_query_lists_files_in_order() {
        let all = files(&["a.rs", "b/c.rs", "b/d.rs"]);
        let found = rank(Path::new("/w"), &all, "", 2);
        assert_eq!(
            found
                .iter()
                .map(|m| m.rel_path.as_str())
                .collect::<Vec<_>>(),
            ["a.rs", "b/c.rs"]
        );
        assert!(found[0].path.ends_with("a.rs"));
    }

    #[test]
    fn file_names_beat_directory_names() {
        let all = files(&["main/other.rs", "src/main.rs", "docs/remaining.md"]);
        let found = rank(Path::new("/w"), &all, "main", 10);
        assert_eq!(found[0].rel_path, "src/main.rs");
        // The marked characters are the ones that matched.
        let marked: String = found[0]
            .indices
            .iter()
            .map(|i| found[0].rel_path.chars().nth(*i as usize).unwrap())
            .collect();
        assert_eq!(marked, "main");
    }

    #[test]
    fn matching_is_smart_case() {
        let all = files(&["src/Parser.rs", "src/parser_tests.rs"]);
        assert_eq!(rank(Path::new("/w"), &all, "parser", 10).len(), 2);
        let exact = rank(Path::new("/w"), &all, "Parser", 10);
        assert_eq!(exact.len(), 1);
        assert_eq!(exact[0].rel_path, "src/Parser.rs");
        assert!(rank(Path::new("/w"), &all, "zzz", 10).is_empty());
    }

    #[test]
    fn paths_being_typed_find_folders_and_files() {
        let all = files(&[
            "Cargo.toml",
            "docs/guide/intro.md",
            "src/main.rs",
            "src/tools/files.rs",
            "src/tools/mod.rs",
        ]);
        let folders = folders_of(&all);
        assert_eq!(folders, ["docs/", "docs/guide/", "src/", "src/tools/"]);
        let names = |found: Vec<PathMatch>| -> Vec<String> {
            found.into_iter().map(|found| found.rel_path).collect()
        };
        // Nothing typed: the top of the workspace, folders first.
        assert_eq!(
            names(rank_paths(&all, &folders, "", 10)),
            ["docs/", "src/", "Cargo.toml"]
        );
        // A folder named in full: what is directly inside it.
        let inside = rank_paths(&all, &folders, "src/", 10);
        assert!(inside[0].is_dir && !inside[1].is_dir);
        assert_eq!(inside[0].indices, [0, 1, 2, 3]);
        assert_eq!(names(inside), ["src/tools/", "src/main.rs"]);
        // Anything else is matched fuzzily, over folders and files alike.
        let found = rank_paths(&all, &folders, "tools", 10);
        assert_eq!(found[0].rel_path, "src/tools/");
        assert!(found[0].is_dir);
        assert!(
            found
                .iter()
                .any(|found| found.rel_path == "src/tools/mod.rs")
        );
        assert_eq!(
            names(rank_paths(&all, &folders, "intro", 10)),
            ["docs/guide/intro.md"]
        );
        // A folder that does not exist is just a query.
        assert_eq!(
            names(rank_paths(&all, &folders, "tools/", 10))[0],
            "src/tools/"
        );
        assert!(rank_paths(&all, &folders, "zzz", 10).is_empty());
        assert_eq!(rank_paths(&all, &folders, "", 2).len(), 2);
    }

    #[test]
    fn a_workspace_indexes_reports_and_refreshes() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(
            root.join("Cargo.toml"),
            "[package]\nname = \"demo\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();
        fs::write(root.join("src/main.rs"), "fn main() {}\n").unwrap();
        fs::write(root.join(".gitignore"), "target/\n").unwrap();
        fs::create_dir_all(root.join("target")).unwrap();
        fs::write(root.join("target/junk.rs"), "").unwrap();

        let (tx, rx) = mpsc::channel();
        let workspace = Workspace::open(root, Arc::new(Channel(Mutex::new(tx)))).unwrap();
        let info = workspace.info();
        assert_eq!(info.projects.len(), 1);
        assert_eq!(info.projects[0].name, "demo");
        assert!(!info.has_quark_dir);

        let found = workspace.quick_open("main", 10);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].rel_path, "src/main.rs");
        assert!(
            workspace.quick_open("junk", 10).is_empty(),
            "ignored files are not indexed"
        );
        let top = workspace.find_paths("", 10);
        assert!(
            top.iter()
                .any(|found| found.rel_path == "src/" && found.is_dir)
                && !top.iter().any(|found| found.rel_path.starts_with("target")),
            "{top:?}"
        );
        assert!(workspace.is_ignored(&workspace.root().join("target")));
        assert!(!workspace.is_ignored(&workspace.root().join("src")));

        // A new file is reported and, after that, found.
        fs::write(root.join("src/lib.rs"), "").unwrap();
        let deadline = Instant::now() + Duration::from_secs(20);
        let mut reported = false;
        while Instant::now() < deadline && !reported {
            if let Ok((event, payload)) = rx.recv_timeout(Duration::from_millis(200)) {
                reported = event == events::FS_CHANGED && payload.to_string().contains("lib.rs");
            }
        }
        assert!(reported, "the new file was reported");
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            if !workspace.quick_open("lib", 10).is_empty() {
                break;
            }
            assert!(Instant::now() < deadline, "the index was refreshed");
            std::thread::sleep(Duration::from_millis(50));
        }

        assert!(Workspace::open(&root.join("missing"), Arc::new(events::NullSink)).is_err());
    }
}
