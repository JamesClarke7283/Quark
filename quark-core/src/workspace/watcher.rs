// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! Watching a workspace for changes on disk.
//!
//! One `notify` watcher per workspace feeds a worker thread, which turns the
//! raw stream into two events for the UI:
//!
//! * [`FS_CHANGED`](quark_protocol::events::FS_CHANGED) with the distinct
//!   paths that changed. Bursts are coalesced: a batch is sent after 120 ms
//!   of quiet, or 500 ms after its first change at the latest.
//! * [`GIT_CHANGED`](quark_protocol::events::GIT_CHANGED), at most once per
//!   300 ms, when the repository's state may have changed: its `HEAD`, index
//!   or refs, or any working-tree file that was reported.
//!
//! # Filtering early
//!
//! Build output and dependency folders change far more often than sources and
//! can hold more directories than everything else together. Nothing inside an
//! ignored directory is ever reported, and as little work as possible is
//! spent on it:
//!
//! * Raw events are classified in the watcher's own callback, before they are
//!   queued: a path below an ignored directory costs two hash lookups and is
//!   dropped on the spot.
//! * Where the operating system watches a whole tree natively (FSEvents on
//!   macOS, `ReadDirectoryChangesW` on Windows) one recursive watch on the
//!   root is all there is ([`Strategy::Recursive`]).
//! * inotify on Linux needs one watch per directory. A recursive `notify`
//!   watch would walk `target/` and `node_modules/` and spend the user's
//!   limited watches on them, so there each directory that is *not* ignored
//!   gets a watch of its own and the set is kept up to date as directories
//!   come and go ([`Strategy::PerDirectory`]). Events from ignored trees are
//!   then never even generated.
//!
//! Inside `.git` only the files that describe the repository's state are
//! looked at; `objects/` and `logs/` are neither watched (per-directory
//! strategy) nor reported.

use std::{
    collections::{BTreeSet, HashSet, VecDeque},
    ffi::OsStr,
    path::{Component, Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
        mpsc::{self, Receiver, RecvTimeoutError, Sender},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use notify::{
    Config, Event, EventKind, EventKindMask, PathOp, RecommendedWatcher, RecursiveMode,
    Watcher as _,
    event::{ModifyKind, RenameMode},
};
use parking_lot::RwLock;

use super::{Shared, projects};
use crate::{
    fs::atomic,
    rules,
    util::{io_reason, path_string},
};

/// A batch is sent once nothing has changed for this long …
const QUIET: Duration = Duration::from_millis(120);
/// … and no later than this after its first change.
const MAX_BATCH: Duration = Duration::from_millis(500);
/// Minimum time between two `GIT_CHANGED` events.
const GIT_THROTTLE: Duration = Duration::from_millis(300);
/// How long [`WatchHandle::start`] waits for the watches to be in place.
const ARM_TIMEOUT: Duration = Duration::from_secs(5);
/// Above this many paths a batch names directories instead of files.
const MAX_PATHS: usize = 500;
/// Queued messages taken in one go before the clock is looked at again.
const DRAIN_LIMIT: usize = 4096;
/// An upper bound on the directories watched one by one, so that one huge
/// workspace cannot use up the watches every program of the user shares.
const MAX_WATCHED_DIRS: usize = 100_000;

/// How the tree below the workspace root is covered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Strategy {
    /// One recursive watch on the root. Events from ignored directories
    /// arrive and are dropped in the callback.
    Recursive,
    /// One watch per directory that is not ignored.
    PerDirectory,
}

impl Strategy {
    /// The right strategy for the platform's watcher backend.
    pub(crate) fn native() -> Self {
        if cfg!(any(target_os = "linux", target_os = "android")) {
            Strategy::PerDirectory
        } else {
            Strategy::Recursive
        }
    }
}

/// A running watcher. Dropping it stops the worker thread and waits for it,
/// so no event is emitted afterwards.
pub(crate) struct WatchHandle {
    tx: Sender<Msg>,
    thread: Option<JoinHandle<()>>,
}

impl WatchHandle {
    /// Start watching `shared.root()`.
    ///
    /// Returns when the watches are in place, so that a change made right
    /// after is not missed (for an enormous tree, after [`ARM_TIMEOUT`] with
    /// the rest of the watches still being added in the background).
    ///
    /// Failing to watch is not an error: the workspace works without live
    /// updates and [`Shared::warn`] records why.
    pub(crate) fn start(shared: Arc<Shared>, strategy: Strategy) -> Self {
        let (tx, rx) = mpsc::channel();
        let (armed_tx, armed_rx) = mpsc::channel();
        let worker_tx = tx.clone();
        let worker_shared = Arc::clone(&shared);
        let spawned = thread::Builder::new()
            .name("quark-watch".into())
            .spawn(move || Worker::new(worker_shared, strategy, worker_tx).run(&rx, &armed_tx));
        let thread = match spawned {
            Ok(thread) => {
                // An error here means the worker ended early; nothing to wait for.
                let _ = armed_rx.recv_timeout(ARM_TIMEOUT);
                Some(thread)
            }
            Err(err) => {
                shared.warn(format!(
                    "File changes are not being watched: {}",
                    io_reason(&err)
                ));
                None
            }
        };
        Self { tx, thread }
    }

    /// The directories watched one by one, for tests.
    #[cfg(test)]
    pub(crate) fn watched_dirs(&self) -> Vec<PathBuf> {
        let (tx, rx) = mpsc::channel();
        if self.tx.send(Msg::Inspect(tx)).is_err() {
            return Vec::new();
        }
        rx.recv_timeout(Duration::from_secs(10)).unwrap_or_default()
    }
}

impl Drop for WatchHandle {
    fn drop(&mut self) {
        let _ = self.tx.send(Msg::Stop);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// What happened to a path, as far as the backend could tell.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Change {
    /// Created, or moved to this name.
    Appeared,
    /// Removed, or moved away from this name.
    Vanished,
    /// Created, removed or renamed; the file system has to be asked which.
    Structural,
    /// Contents or metadata changed.
    Content,
}

/// From the watcher's callback to the worker.
enum Msg {
    /// A working-tree path to report.
    Changed { path: PathBuf, change: Change },
    /// The state of a repository changed. `rules` when it was its exclude
    /// file, which changes what is ignored.
    Git { rules: bool },
    /// Events were lost; anything may have changed.
    Rescan,
    /// The backend reported an error.
    Failed(String),
    Stop,
    #[cfg(test)]
    Inspect(Sender<Vec<PathBuf>>),
}

/// What the callback does with a path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Class {
    /// Not reported at all.
    Drop,
    /// A working-tree path.
    Tree,
    /// A `.git` entry itself (not something inside it).
    GitEntry,
    /// A file inside a Git directory that describes the repository's state.
    Git { rules: bool },
}

/// The state the callback needs to classify paths.
struct Filter {
    shared: Arc<Shared>,
    /// Git directories outside the root that are watched: those of a linked
    /// work tree, or of a repository the workspace is merely a folder of.
    external_git: RwLock<Vec<PathBuf>>,
    /// Incremented with every batch sent, so that the callback can tell a
    /// repeat within a batch from the first change of the next one.
    generation: AtomicU64,
}

impl Filter {
    fn classify(&self, path: &Path) -> Class {
        if let Ok(rel) = path.strip_prefix(self.shared.root()) {
            if let Some(inside) = inside_git_dir(rel) {
                return match inside {
                    None => Class::GitEntry,
                    Some(inside) => git_class(&inside),
                };
            }
            if rel.file_name().is_some_and(atomic::is_temp_name)
                || self.shared.rules().is_inside_ignored_dir(rel)
            {
                return Class::Drop;
            }
            return Class::Tree;
        }
        for git_dir in self.external_git.read().iter() {
            if let Ok(inside) = path.strip_prefix(git_dir) {
                return git_class(inside);
            }
        }
        Class::Drop
    }
}

/// For a path with a `.git` component: what follows that component, or
/// `Some(None)` when `.git` is the last one. `None` when there is none.
fn inside_git_dir(rel: &Path) -> Option<Option<PathBuf>> {
    let mut components = rel.components();
    while let Some(component) = components.next() {
        if matches!(component, Component::Normal(name) if rules::is_git_entry(name)) {
            let rest = components.as_path();
            return Some((!rest.as_os_str().is_empty()).then(|| rest.to_path_buf()));
        }
    }
    None
}

fn git_class(inside: &Path) -> Class {
    if is_git_state_path(inside) {
        Class::Git {
            rules: inside == Path::new("info/exclude"),
        }
    } else {
        Class::Drop
    }
}

/// Whether a path inside a Git directory describes the repository's state as
/// the source-control view shows it: `HEAD`, the index, refs, an operation in
/// progress. Objects, logs, hooks and lock files do not.
fn is_git_state_path(inside: &Path) -> bool {
    let mut parts: Vec<&str> = Vec::new();
    for component in inside.components() {
        match component {
            Component::Normal(name) => match name.to_str() {
                Some(name) => parts.push(name),
                None => return false,
            },
            _ => return false,
        }
    }
    // Submodules and linked work trees keep their own `HEAD` and index in a
    // directory of the same layout further in.
    while parts.len() > 2 && matches!(parts[0], "modules" | "worktrees") {
        parts.drain(..2);
    }
    let Some(last) = parts.last() else {
        return false;
    };
    if last.ends_with(".lock") {
        return false;
    }
    match parts.as_slice() {
        [name] => {
            matches!(
                *name,
                "HEAD" | "index" | "packed-refs" | "config" | "shallow"
            ) || name.ends_with("_HEAD")
                || name.starts_with("BISECT_")
                || matches!(*name, "rebase-merge" | "rebase-apply" | "sequencer")
        }
        ["refs", ..] | ["rebase-merge" | "rebase-apply" | "sequencer", ..] => true,
        ["info", "exclude"] => true,
        _ => false,
    }
}

/// The watcher's callback: classify, drop what is not wanted, queue the rest.
/// Runs on the backend's thread for every raw event, so it stays cheap.
fn forward(
    filter: &Filter,
    tx: &Sender<Msg>,
    last: &mut Option<(u64, PathBuf)>,
    result: notify::Result<Event>,
) {
    let event = match result {
        Ok(event) => event,
        Err(err) => {
            let _ = tx.send(Msg::Failed(describe(&err)));
            return;
        }
    };
    if event.need_rescan() {
        let _ = tx.send(Msg::Rescan);
        return;
    }
    let (first, others) = match event.kind {
        EventKind::Access(_) => return,
        EventKind::Create(_) => (Change::Appeared, Change::Appeared),
        EventKind::Remove(_) => (Change::Vanished, Change::Vanished),
        EventKind::Modify(ModifyKind::Name(mode)) => match mode {
            RenameMode::From => (Change::Vanished, Change::Vanished),
            RenameMode::To => (Change::Appeared, Change::Appeared),
            // Old name first, new name second.
            RenameMode::Both => (Change::Vanished, Change::Appeared),
            _ => (Change::Structural, Change::Structural),
        },
        EventKind::Modify(_) => (Change::Content, Change::Content),
        _ => (Change::Structural, Change::Structural),
    };
    for (i, path) in event.paths.into_iter().enumerate() {
        let change = if i == 0 { first } else { others };
        match filter.classify(&path) {
            Class::Drop => {}
            Class::Git { rules } => {
                let _ = tx.send(Msg::Git { rules });
            }
            // Only its coming and going matters. On some platforms a
            // directory counts as modified whenever its contents change,
            // which for `.git` is all the time.
            Class::GitEntry if change == Change::Content => {}
            Class::GitEntry | Class::Tree => {
                // A file written in many small steps reports every step.
                let generation = filter.generation.load(Ordering::SeqCst);
                if change == Change::Content
                    && last
                        .as_ref()
                        .is_some_and(|(seen, previous)| *seen == generation && *previous == path)
                {
                    continue;
                }
                *last = Some((generation, path.clone()));
                let _ = tx.send(Msg::Changed { path, change });
            }
        }
    }
}

fn describe(err: &notify::Error) -> String {
    match &err.kind {
        notify::ErrorKind::MaxFilesWatch => out_of_watches(),
        notify::ErrorKind::Io(io) => io_reason(io),
        notify::ErrorKind::Generic(message) => message.clone(),
        notify::ErrorKind::PathNotFound => "the folder no longer exists".to_owned(),
        _ => err.to_string(),
    }
}

fn out_of_watches() -> String {
    if cfg!(target_os = "linux") {
        "Changes in some folders will go unnoticed: the system's limit on watched folders is \
         used up. Raise it with `sudo sysctl fs.inotify.max_user_watches=524288`, then reopen \
         the folder."
            .to_owned()
    } else {
        "Changes in some folders will go unnoticed: the system's limit on watched files is \
         used up."
            .to_owned()
    }
}

/// The paths of one batch.
#[derive(Default)]
struct Batch {
    paths: BTreeSet<PathBuf>,
    /// Too many paths arrived: `paths` now holds their directories.
    collapsed: bool,
}

impl Batch {
    fn insert(&mut self, root: &Path, path: PathBuf) {
        if self.collapsed {
            self.paths.insert(parent_within(root, &path));
            return;
        }
        self.paths.insert(path);
        if self.paths.len() > MAX_PATHS {
            self.collapsed = true;
            self.paths = std::mem::take(&mut self.paths)
                .iter()
                .map(|path| parent_within(root, path))
                .collect();
        }
    }

    fn is_empty(&self) -> bool {
        self.paths.is_empty()
    }

    /// The paths to send. After a collapse these are directories, none of
    /// them inside another, and each stands for everything below it.
    fn finish(mut self, root: &Path) -> Vec<String> {
        if self.collapsed {
            reduce(root, &mut self.paths, MAX_PATHS);
        }
        self.paths.iter().map(|path| path_string(path)).collect()
    }
}

/// The directory `path` is in, but never above `root`.
fn parent_within(root: &Path, path: &Path) -> PathBuf {
    match path.parent() {
        Some(parent) if path != root && parent.starts_with(root) => parent.to_path_buf(),
        _ => root.to_path_buf(),
    }
}

/// Shrink a set of directories to at most `limit` by dropping those inside
/// another one of the set and, while there are still too many, replacing
/// directories by their parents.
fn reduce(root: &Path, dirs: &mut BTreeSet<PathBuf>, limit: usize) {
    loop {
        // An ancestor sorts right before its descendants.
        let mut kept: Vec<PathBuf> = Vec::with_capacity(dirs.len());
        for dir in dirs.iter() {
            if !kept.last().is_some_and(|ancestor| dir.starts_with(ancestor)) {
                kept.push(dir.clone());
            }
        }
        *dirs = kept.into_iter().collect();
        if dirs.len() <= limit.max(1) {
            return;
        }
        let lifted: BTreeSet<PathBuf> = dirs.iter().map(|dir| parent_within(root, dir)).collect();
        if lifted == *dirs {
            return;
        }
        *dirs = lifted;
    }
}

/// What a scan of the tree reports about directories it starts to watch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Report {
    Nothing,
    /// The directory itself.
    Folders,
    /// Everything found in it: a directory that just appeared may have been
    /// filled before its watch was in place.
    Entries,
}

struct Worker {
    shared: Arc<Shared>,
    strategy: Strategy,
    filter: Arc<Filter>,
    /// `None` when the platform's watcher could not be created.
    watcher: Option<RecommendedWatcher>,
    /// Per-directory strategy: the directories being watched.
    watched: BTreeSet<PathBuf>,
    /// The limit on watches was hit; no more are requested.
    exhausted: bool,

    batch: Batch,
    batch_started: Option<Instant>,
    last_change: Instant,
    /// Something in this batch calls for `GIT_CHANGED`.
    git_dirty: bool,
    /// `GIT_CHANGED` is owed as soon as the throttle allows.
    git_pending: bool,
    last_git: Option<Instant>,
    rules_dirty: bool,
    git_layout_dirty: bool,
    info_dirty: bool,
    index_dirty: bool,
    rescan: bool,
}

impl Worker {
    fn new(shared: Arc<Shared>, strategy: Strategy, tx: Sender<Msg>) -> Self {
        let filter = Arc::new(Filter {
            shared: Arc::clone(&shared),
            external_git: RwLock::new(Vec::new()),
            generation: AtomicU64::new(0),
        });
        let handler = {
            let filter = Arc::clone(&filter);
            let mut last = None;
            move |result: notify::Result<Event>| forward(&filter, &tx, &mut last, result)
        };
        // Reads are of no interest, and links are not followed: what they
        // point at is either inside the tree already or none of its business.
        let config = Config::default()
            .with_event_kinds(EventKindMask::CORE)
            .with_follow_symlinks(false);
        let watcher = match RecommendedWatcher::new(handler, config) {
            Ok(watcher) => Some(watcher),
            Err(err) => {
                shared.warn(format!(
                    "File changes are not being watched: {}",
                    describe(&err)
                ));
                None
            }
        };
        Self {
            shared,
            strategy,
            filter,
            watcher,
            watched: BTreeSet::new(),
            exhausted: false,
            batch: Batch::default(),
            batch_started: None,
            last_change: Instant::now(),
            git_dirty: false,
            git_pending: false,
            last_git: None,
            rules_dirty: false,
            git_layout_dirty: false,
            info_dirty: false,
            index_dirty: false,
            rescan: false,
        }
    }

    fn run(mut self, rx: &Receiver<Msg>, armed: &Sender<()>) {
        self.arm();
        let _ = armed.send(());
        loop {
            let received = match self.next_deadline() {
                None => rx.recv().map_err(|_| RecvTimeoutError::Disconnected),
                Some(deadline) => {
                    rx.recv_timeout(deadline.saturating_duration_since(Instant::now()))
                }
            };
            match received {
                Ok(Msg::Stop) | Err(RecvTimeoutError::Disconnected) => return,
                Ok(msg) => self.absorb(msg),
                Err(RecvTimeoutError::Timeout) => {}
            }
            // Take what else is queued before looking at the clock, but not
            // without bound: under a steady stream the batch must still go out.
            for _ in 0..DRAIN_LIMIT {
                match rx.try_recv() {
                    Ok(Msg::Stop) => return,
                    Ok(msg) => self.absorb(msg),
                    Err(_) => break,
                }
            }
            self.tick(Instant::now());
        }
    }

    /// Put the initial watches in place.
    fn arm(&mut self) {
        let root = self.shared.root().to_path_buf();
        match self.strategy {
            Strategy::Recursive => {
                if let Some(watcher) = self.watcher.as_mut()
                    && let Err(err) = watcher.watch(&root, RecursiveMode::Recursive)
                {
                    self.shared.warn(format!(
                        "File changes are not being watched: {}",
                        describe(&err)
                    ));
                }
            }
            Strategy::PerDirectory => {
                self.scan(&root, Report::Nothing, None);
            }
        }
        self.sync_git();
    }

    fn next_deadline(&self) -> Option<Instant> {
        let batch = self
            .batch_started
            .map(|started| (self.last_change + QUIET).min(started + MAX_BATCH));
        let git = self
            .git_pending
            .then(|| self.last_git.map_or_else(Instant::now, |at| at + GIT_THROTTLE));
        match (batch, git) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }

    fn tick(&mut self, now: Instant) {
        if let Some(started) = self.batch_started
            && (now >= self.last_change + QUIET || now >= started + MAX_BATCH)
        {
            self.flush();
        }
        if self.git_pending && self.last_git.is_none_or(|at| now >= at + GIT_THROTTLE) {
            self.git_pending = false;
            self.last_git = Some(now);
            self.shared.emit_git_changed();
        }
    }

    /// Note that the current batch has something in it.
    fn touch(&mut self) {
        let now = Instant::now();
        self.batch_started.get_or_insert(now);
        self.last_change = now;
    }

    fn absorb(&mut self, msg: Msg) {
        match msg {
            Msg::Changed { path, change } => self.changed(path, change),
            Msg::Git { rules } => {
                self.touch();
                self.git_dirty = true;
                self.rules_dirty |= rules;
            }
            Msg::Rescan => {
                self.touch();
                self.rescan = true;
            }
            Msg::Failed(reason) => self.shared.warn(reason),
            Msg::Stop => {}
            #[cfg(test)]
            Msg::Inspect(reply) => {
                let _ = reply.send(self.watched.iter().cloned().collect());
            }
        }
    }

    fn changed(&mut self, path: PathBuf, change: Change) {
        self.touch();
        // Any change to the working tree can change what Git reports.
        self.git_dirty = true;
        let structural = change != Change::Content;
        let top_level = path.parent() == Some(self.shared.root());
        if let Some(name) = path.file_name().and_then(OsStr::to_str) {
            if name == ".gitignore" {
                self.rules_dirty = true;
            }
            if projects::MANIFEST_NAMES.contains(&name) {
                self.info_dirty = true;
            }
            if structural {
                if name == rules::GIT_DIR || name == ".jj" {
                    // A repository appeared or went away: other rules apply,
                    // and there is (no longer) repository state to watch.
                    self.rules_dirty = true;
                    self.git_layout_dirty = true;
                    self.info_dirty = true;
                } else if top_level && (name == ".quark" || projects::is_python_file(name)) {
                    self.info_dirty = true;
                }
            }
        }
        if structural {
            self.index_dirty = true;
            if self.strategy == Strategy::PerDirectory {
                self.follow(&path, change);
            }
        }
        self.batch.insert(self.shared.root(), path);
    }

    /// Per-directory strategy: keep the watches in step with a path that
    /// appeared or vanished.
    fn follow(&mut self, path: &Path, change: Change) {
        let is_dir = || std::fs::symlink_metadata(path).is_ok_and(|meta| meta.is_dir());
        let appeared = match change {
            Change::Appeared => is_dir(),
            Change::Structural => is_dir(),
            Change::Vanished | Change::Content => false,
        };
        // Whatever was watched at or below this name belonged to something
        // that is gone or has been replaced; the backend has dropped those
        // watches already.
        self.forget(path);
        if !appeared {
            return;
        }
        if path.file_name().is_some_and(rules::is_git_entry) {
            self.watch_git_dir(path);
            return;
        }
        if self.shared.rules().is_ignored(path, true) {
            return;
        }
        let root = self.shared.root().to_path_buf();
        for found in self.scan(path, Report::Entries, None) {
            self.batch.insert(&root, found);
        }
    }

    /// Drop `path` and everything below it from the set of watched
    /// directories.
    fn forget(&mut self, path: &Path) {
        if self.watched.is_empty() {
            return;
        }
        // Paths order by component, so a directory is directly followed by
        // everything inside it.
        let gone: Vec<PathBuf> = self
            .watched
            .range::<Path, _>((std::ops::Bound::Included(path), std::ops::Bound::Unbounded))
            .take_while(|dir| dir.starts_with(path))
            .cloned()
            .collect();
        for dir in gone {
            self.watched.remove(&dir);
        }
    }

    /// Per-directory strategy: watch `top` and every directory below it that
    /// is not ignored, and return what `report` asks for about the
    /// directories that were not watched before.
    fn scan(
        &mut self,
        top: &Path,
        report: Report,
        mut visited: Option<&mut BTreeSet<PathBuf>>,
    ) -> Vec<PathBuf> {
        let mut found = Vec::new();
        let mut level = vec![top.to_path_buf()];
        while !level.is_empty() {
            // Watch first, list second: what appears in between is reported
            // by the new watch or seen by the listing, possibly by both, but
            // never by neither.
            let fresh: Vec<PathBuf> = level
                .iter()
                .filter(|dir| !self.watched.contains(*dir))
                .cloned()
                .collect();
            let added = self.watch_folders(fresh);
            let mut next = Vec::new();
            for dir in level {
                let is_new = added.contains(&dir);
                if !is_new && !self.watched.contains(&dir) {
                    // Could not be watched: gone again, or out of watches.
                    continue;
                }
                if let Some(visited) = visited.as_deref_mut() {
                    visited.insert(dir.clone());
                }
                if is_new && report == Report::Folders {
                    found.push(dir.clone());
                }
                let Ok(reader) = std::fs::read_dir(&dir) else {
                    continue;
                };
                for entry in reader.flatten() {
                    let Ok(file_type) = entry.file_type() else {
                        continue;
                    };
                    let name = entry.file_name();
                    let path = entry.path();
                    if is_new && report == Report::Entries && !atomic::is_temp_name(&name) {
                        found.push(path.clone());
                    }
                    if !file_type.is_dir() {
                        continue;
                    }
                    if rules::is_git_entry(&name) {
                        self.watch_git_dir(&path);
                    } else if !self.shared.rules().is_ignored(&path, true) {
                        next.push(path);
                    }
                }
            }
            level = next;
        }
        found
    }

    /// Watch each of `dirs` (not their subdirectories) and return those for
    /// which that worked.
    fn watch_folders(&mut self, dirs: Vec<PathBuf>) -> HashSet<PathBuf> {
        let mut added = HashSet::new();
        if dirs.is_empty() || self.exhausted {
            return added;
        }
        let Some(watcher) = self.watcher.as_mut() else {
            return added;
        };
        let mut queue: VecDeque<PathBuf> = dirs.into();
        let room = MAX_WATCHED_DIRS.saturating_sub(self.watched.len());
        if queue.len() > room {
            queue.truncate(room);
            self.exhausted = true;
            self.shared.warn(format!(
                "This folder has more than {MAX_WATCHED_DIRS} folders. Changes in the rest of \
                 them will go unnoticed."
            ));
        }
        while !queue.is_empty() {
            let batch = queue
                .iter()
                .map(|dir| PathOp::watch_non_recursive(dir.clone()))
                .collect();
            let Err(err) = watcher.update_paths(batch) else {
                added.extend(queue.drain(..));
                break;
            };
            // Everything before the failed operation was applied; what came
            // after it was not attempted.
            if err.origin.is_none() {
                self.shared.warn(format!(
                    "File changes are not being watched: {}",
                    describe(&err.source)
                ));
                break;
            }
            let applied = queue.len().saturating_sub(err.remaining.len() + 1);
            added.extend(queue.drain(..applied));
            let failed = queue.pop_front();
            if matches!(err.source.kind, notify::ErrorKind::MaxFilesWatch) {
                self.exhausted = true;
                self.shared.warn(out_of_watches());
                break;
            }
            // Typically a directory that was removed again before it could
            // be watched.
            log::debug!("not watching {failed:?}: {}", err.source);
        }
        self.watched.extend(added.iter().cloned());
        added
    }

    /// Per-directory strategy: bring the watches in line with the tree as it
    /// is now, after the ignore rules changed or events were lost. Returns
    /// the directories that are newly watched.
    fn resync(&mut self) -> Vec<PathBuf> {
        let root = self.shared.root().to_path_buf();
        // Register everything again rather than trust the bookkeeping: after
        // lost events it may no longer match what the backend has.
        let before = std::mem::take(&mut self.watched);
        let mut visited = BTreeSet::new();
        self.scan(&root, Report::Nothing, Some(&mut visited));
        if let Some(watcher) = self.watcher.as_mut() {
            for dir in before.difference(&visited) {
                // Ignored now, or gone (then the backend dropped it already).
                let _ = watcher.unwatch(dir);
            }
        }
        visited.difference(&before).cloned().collect()
    }

    /// Watch the files of a Git directory inside the tree that describe the
    /// repository's state. Its objects and logs are not watched.
    fn watch_git_dir(&mut self, git_dir: &Path) {
        if self.strategy != Strategy::PerDirectory {
            return;
        }
        let Some(watcher) = self.watcher.as_mut() else {
            return;
        };
        watch_git_state(watcher, git_dir, git_dir);
    }

    /// Find the repository the workspace belongs to and watch its state.
    fn sync_git(&mut self) {
        let root = self.shared.root();
        let mut external = Vec::new();
        if let Some(layout) = rules::git_layout(root) {
            if layout.git_dir.starts_with(root) {
                // Covered by the recursive watch on the root, or watched
                // here. (Nested repositories are found by the scan.)
                self.watch_git_dir(&layout.git_dir);
            } else if let Some(watcher) = self.watcher.as_mut() {
                // A linked work tree, or a workspace that is a folder inside
                // a repository: the state lives outside the root.
                watch_git_state(watcher, &layout.git_dir, &layout.common_dir);
                external.push(layout.git_dir.clone());
                if layout.common_dir != layout.git_dir {
                    external.push(layout.common_dir);
                }
            }
        }
        let mut current = self.filter.external_git.write();
        if let Some(watcher) = self.watcher.as_mut() {
            for stale in current.iter().filter(|dir| !external.contains(dir)) {
                let _ = watcher.unwatch(stale);
                let _ = watcher.unwatch(&stale.join("refs"));
            }
        }
        *current = external;
    }

    /// Send the batch.
    fn flush(&mut self) {
        let root = self.shared.root().to_path_buf();
        self.batch_started = None;
        let rescan = std::mem::take(&mut self.rescan);
        if rescan {
            // Events were lost: everything may have changed.
            self.batch = Batch::default();
            self.batch.insert(&root, root.clone());
            self.rules_dirty = true;
            self.git_layout_dirty = true;
            self.git_dirty = true;
        }
        let rules_changed = std::mem::take(&mut self.rules_dirty);
        if rules_changed {
            self.shared.rules().reload();
            self.info_dirty = true;
            self.index_dirty = true;
        }
        if std::mem::take(&mut self.git_layout_dirty) {
            self.sync_git();
        }
        if rules_changed && self.strategy == Strategy::PerDirectory {
            // Folders that are no longer ignored were not watched: whoever
            // shows them should look again.
            for dir in self.resync() {
                self.batch.insert(&root, dir);
            }
        }
        // Stale before the event goes out, so that whoever reacts to it gets
        // fresh answers.
        if std::mem::take(&mut self.info_dirty) {
            self.shared.invalidate_info();
        }
        if std::mem::take(&mut self.index_dirty) {
            self.shared.invalidate_index();
        }
        let batch = std::mem::take(&mut self.batch);
        self.filter.generation.fetch_add(1, Ordering::SeqCst);
        if !batch.is_empty() {
            self.shared.emit_fs_changed(batch.finish(&root));
        }
        if std::mem::take(&mut self.git_dirty) {
            self.git_pending = true;
        }
    }
}

/// Watch what describes a repository's state: `HEAD` and the index in
/// `git_dir`, and `packed-refs`, `config` and the refs in `common_dir` (the
/// same directory except for linked work trees).
fn watch_git_state(watcher: &mut RecommendedWatcher, git_dir: &Path, common_dir: &Path) {
    let mut watch = |path: &Path, mode: RecursiveMode| {
        if let Err(err) = watcher.watch(path, mode) {
            log::debug!("not watching {}: {err}", path.display());
        }
    };
    watch(git_dir, RecursiveMode::NonRecursive);
    if common_dir != git_dir {
        watch(common_dir, RecursiveMode::NonRecursive);
    }
    let refs = common_dir.join("refs");
    if refs.is_dir() {
        watch(&refs, RecursiveMode::Recursive);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state(path: &str) -> bool {
        is_git_state_path(Path::new(path))
    }

    #[test]
    fn repository_state_files_are_recognised() {
        for path in [
            "HEAD",
            "index",
            "packed-refs",
            "config",
            "MERGE_HEAD",
            "ORIG_HEAD",
            "FETCH_HEAD",
            "CHERRY_PICK_HEAD",
            "REVERT_HEAD",
            "BISECT_LOG",
            "shallow",
            "rebase-merge",
            "rebase-merge/done",
            "rebase-apply/next",
            "sequencer/todo",
            "refs/heads/main",
            "refs/heads/feature/login",
            "refs/remotes/origin/main",
            "refs/tags/v1.0.0",
            "refs/stash",
            "info/exclude",
            // Submodules and linked work trees.
            "modules/lib/HEAD",
            "modules/lib/index",
            "modules/outer/modules/inner/refs/heads/main",
            "worktrees/feature/HEAD",
        ] {
            assert!(state(path), "{path}");
        }
    }

    #[test]
    fn everything_else_in_a_git_directory_is_noise() {
        for path in [
            "",
            "index.lock",
            "HEAD.lock",
            "refs/heads/main.lock",
            "config.lock",
            "objects/ab/cdef0123",
            "objects/pack/pack-1.pack",
            "logs/HEAD",
            "logs/refs/heads/main",
            "hooks/pre-commit",
            "COMMIT_EDITMSG",
            "description",
            "info",
            "info/attributes",
            "lfs/objects/aa/bb/cc",
            "modules",
            "modules/lib",
            "modules/lib/objects/ab/cd",
            "worktrees/feature/index.lock",
            "gitk.cache",
        ] {
            assert!(!state(path), "{path}");
        }
    }

    #[test]
    fn git_components_are_found_at_any_depth() {
        let inside = |path: &str| inside_git_dir(Path::new(path));
        assert_eq!(inside("src/main.rs"), None);
        assert_eq!(inside(".github/workflows/ci.yml"), None);
        assert_eq!(inside(".gitignore"), None);
        assert_eq!(inside(".git"), Some(None));
        assert_eq!(inside("vendor/lib/.git"), Some(None));
        assert_eq!(inside(".git/HEAD"), Some(Some(PathBuf::from("HEAD"))));
        assert_eq!(
            inside("vendor/lib/.git/refs/heads/main"),
            Some(Some(PathBuf::from("refs/heads/main")))
        );
    }

    #[test]
    fn small_batches_keep_their_paths() {
        let root = Path::new("/w");
        let mut batch = Batch::default();
        assert!(batch.is_empty());
        for name in ["b.txt", "a.txt", "b.txt", "src/c.txt"] {
            batch.insert(root, root.join(name));
        }
        assert_eq!(
            batch.finish(root),
            ["/w/a.txt", "/w/b.txt", "/w/src/c.txt"]
        );
    }

    #[test]
    fn large_batches_name_folders_instead() {
        let root = Path::new("/w");
        let mut batch = Batch::default();
        for i in 0..MAX_PATHS {
            batch.insert(root, root.join(format!("gen/a/file{i}.txt")));
        }
        assert!(!batch.collapsed, "exactly the limit still fits");
        batch.insert(root, root.join("gen/b/one-more.txt"));
        assert!(batch.collapsed);
        // Later arrivals are folded in too, without growing the set.
        batch.insert(root, root.join("gen/a/late.txt"));
        batch.insert(root, root.join("top.txt"));
        batch.insert(root, root.join("docs/deep/er/x.md"));
        assert_eq!(
            batch.finish(root),
            ["/w"],
            "`/w` (for `top.txt`) covers the other folders"
        );

        let mut batch = Batch::default();
        for i in 0..=MAX_PATHS {
            batch.insert(root, root.join(format!("gen/a/file{i}.txt")));
        }
        batch.insert(root, root.join("gen/b/x.txt"));
        batch.insert(root, root.join("gen/a/sub/y.txt"));
        assert_eq!(batch.finish(root), ["/w/gen/a", "/w/gen/b"]);
    }

    #[test]
    fn too_many_folders_are_replaced_by_their_parents() {
        let root = Path::new("/w");
        let mut dirs: BTreeSet<PathBuf> = (0..40)
            .flat_map(|i| (0..40).map(move |j| root.join(format!("pkg{i}/mod{j}"))))
            .collect();
        assert_eq!(dirs.len(), 1600);
        reduce(root, &mut dirs, 500);
        assert_eq!(dirs.len(), 40);
        assert!(dirs.contains(&root.join("pkg7")));

        reduce(root, &mut dirs, 10);
        assert_eq!(dirs.into_iter().collect::<Vec<_>>(), [root.to_path_buf()]);

        // A set that cannot shrink further ends the loop.
        let mut only_root: BTreeSet<PathBuf> = [root.to_path_buf()].into();
        reduce(root, &mut only_root, 0);
        assert_eq!(only_root.len(), 1);
    }

    #[test]
    fn parents_never_leave_the_root() {
        let root = Path::new("/w/root");
        assert_eq!(parent_within(root, Path::new("/w/root/a/b")), root.join("a"));
        assert_eq!(parent_within(root, Path::new("/w/root/a")), root);
        assert_eq!(parent_within(root, root), root);
        assert_eq!(parent_within(root, Path::new("/elsewhere/x")), root);
    }

    #[test]
    fn the_native_strategy_matches_the_backend() {
        let expected = if cfg!(any(target_os = "linux", target_os = "android")) {
            Strategy::PerDirectory
        } else {
            Strategy::Recursive
        };
        assert_eq!(Strategy::native(), expected);
    }
}
