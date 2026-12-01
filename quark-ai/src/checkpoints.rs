// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! Undoing what the assistant changed.
//!
//! Before a file tool changes, creates, moves or deletes a file, what is
//! there is kept: once per file and turn, so that a turn's changes can be
//! taken back as a whole, however many edits it made. Undoing keeps what it
//! replaces in the same way, so that the changes can be brought back.
//!
//! The turns form a stack: the latest turn that is not undone is the one
//! "Undo" takes back, and the earliest one that is undone is the one "Redo"
//! brings back. A new change after an undo drops what was undone for good,
//! as typing after an undo does in an editor.
//!
//! Only what the file tools do is kept. What a command changes that the
//! assistant ran (a formatter, `git checkout`) is not known here.

use std::path::{Path, PathBuf};

use quark_protocol::{
    Error, Result,
    ai::{AiCheckpoint, AiEvent},
};
use serde::{Deserialize, Serialize};

use crate::{
    service::Inner,
    store::{self, new_id},
    tools::path::Workspace,
};

/// Files larger than this are not kept; undoing leaves them as they are.
const MAX_FILE: u64 = 32 * 1024 * 1024;
/// Turns whose changes are kept per conversation.
const KEEP_TURNS: usize = 40;

/// What was at a path at some moment.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Saved {
    /// Nothing: there was no file.
    Absent,
    /// A file, whose bytes are kept under this name.
    File {
        blob: String,
        /// Its permission bits, on systems that have them.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        mode: Option<u32>,
    },
    /// Something that is not kept (a file too large, a directory): it is
    /// left as it is.
    Skipped,
}

/// One file of a turn: what was there before the turn touched it, and,
/// while the turn is undone, what the undo replaced.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Snapshot {
    pub path: String,
    pub before: Saved,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after: Option<Saved>,
}

/// The kept files, by conversation.
pub(crate) struct Blobs {
    dir: PathBuf,
}

#[cfg(unix)]
fn mode_of(meta: &std::fs::Metadata) -> Option<u32> {
    use std::os::unix::fs::PermissionsExt;
    Some(meta.permissions().mode() & 0o7777)
}

#[cfg(not(unix))]
fn mode_of(_meta: &std::fs::Metadata) -> Option<u32> {
    None
}

#[cfg(unix)]
fn set_mode(path: &Path, mode: Option<u32>) {
    use std::os::unix::fs::PermissionsExt;
    if let Some(mode) = mode {
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode));
    }
}

#[cfg(not(unix))]
fn set_mode(_path: &Path, _mode: Option<u32>) {}

impl Blobs {
    pub(crate) fn new(data_dir: &Path) -> Self {
        Self {
            dir: data_dir.join("checkpoints"),
        }
    }

    fn blob(&self, session: &str, name: &str) -> PathBuf {
        self.dir.join(session).join(name)
    }

    /// Keep what is at `path` now.
    fn save(&self, session: &str, path: &Path) -> Saved {
        let meta = match std::fs::symlink_metadata(path) {
            Ok(meta) => meta,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Saved::Absent,
            Err(_) => return Saved::Skipped,
        };
        if !meta.is_file() || meta.len() > MAX_FILE {
            return Saved::Skipped;
        }
        let blob = new_id("b");
        let kept = std::fs::read(path)
            .map_err(|error| store::io_error("read", path, error))
            .and_then(|bytes| store::write_atomic(&self.blob(session, &blob), &bytes));
        match kept {
            Ok(()) => Saved::File {
                blob,
                mode: mode_of(&meta),
            },
            Err(error) => {
                log::warn!(
                    "{} could not be kept for undoing: {}",
                    path.display(),
                    error.message
                );
                Saved::Skipped
            }
        }
    }

    /// Make `path` what it was when `saved` was taken.
    fn restore(&self, session: &str, path: &Path, saved: &Saved) -> Result<()> {
        match saved {
            Saved::Skipped => Ok(()),
            Saved::Absent => match std::fs::remove_file(path) {
                Ok(()) => Ok(()),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
                Err(error) => Err(store::io_error("remove", path, error)),
            },
            Saved::File { blob, mode } => {
                let source = self.blob(session, blob);
                let bytes = std::fs::read(&source)
                    .map_err(|error| store::io_error("read", &source, error))?;
                if let Some(parent) = path.parent() {
                    std::fs::create_dir_all(parent)
                        .map_err(|error| store::io_error("create", parent, error))?;
                }
                std::fs::write(path, bytes)
                    .map_err(|error| store::io_error("write", path, error))?;
                set_mode(path, *mode);
                Ok(())
            }
        }
    }

    /// Forget kept bytes that nothing refers to any more.
    fn discard<'a>(&self, session: &str, saved: impl IntoIterator<Item = &'a Saved>) {
        for saved in saved {
            if let Saved::File { blob, .. } = saved {
                let _ = std::fs::remove_file(self.blob(session, blob));
            }
        }
    }

    /// Forget everything kept for a conversation.
    pub(crate) fn delete_session(&self, session: &str) {
        let _ = std::fs::remove_dir_all(self.dir.join(session));
    }
}

fn blobs_of(snapshots: &[Snapshot]) -> impl Iterator<Item = &Saved> {
    snapshots
        .iter()
        .flat_map(|snapshot| std::iter::once(&snapshot.before).chain(snapshot.after.as_ref()))
}

/// The turn a tool call belongs to: where it keeps what it is about to
/// change.
#[derive(Clone)]
pub(crate) struct Journal {
    pub inner: std::sync::Arc<Inner>,
    pub session: String,
    /// The user message the turn began with.
    pub turn: String,
}

impl Journal {
    /// Keep what the file is now, unless this turn has kept it already: a
    /// tool is about to change it. `path` is the file as the IDE names it,
    /// `real` where it was found to be, inside the open folder.
    pub(crate) async fn keep(&self, path: &Path, real: &Path) {
        let key = path.to_string_lossy().into_owned();
        let inner = &self.inner;
        let known = inner.sessions.get(&self.session).is_ok_and(|stored| {
            stored
                .snapshots
                .get(&self.turn)
                .is_some_and(|list| list.iter().any(|snapshot| snapshot.path == key))
        });
        if known {
            return;
        }
        let saved = {
            let (task, session, path) = (
                std::sync::Arc::clone(inner),
                self.session.clone(),
                real.to_owned(),
            );
            tokio::task::spawn_blocking(move || task.blobs.save(&session, &path))
                .await
                .unwrap_or(Saved::Skipped)
        };
        let updated = inner.sessions.update(&self.session, |stored| {
            let mut dropped: Vec<Snapshot> = Vec::new();
            // A change after an undo: what was undone is gone for good.
            let undone: Vec<String> = stored
                .session
                .checkpoints
                .iter()
                .filter(|point| point.undone)
                .map(|point| point.turn.clone())
                .collect();
            stored.session.checkpoints.retain(|point| !point.undone);
            // And the oldest turns make room for new ones.
            let mut gone = undone;
            let turns = stored.session.checkpoints.len()
                + usize::from(
                    !stored
                        .session
                        .checkpoints
                        .iter()
                        .any(|point| point.turn == self.turn),
                );
            if turns > KEEP_TURNS {
                gone.extend(
                    stored
                        .session
                        .checkpoints
                        .drain(..turns - KEEP_TURNS)
                        .map(|point| point.turn),
                );
            }
            for turn in gone {
                dropped.extend(stored.snapshots.remove(&turn).unwrap_or_default());
            }
            if !stored
                .session
                .checkpoints
                .iter()
                .any(|point| point.turn == self.turn)
            {
                stored.session.checkpoints.push(AiCheckpoint {
                    turn: self.turn.clone(),
                    files: Vec::new(),
                    undone: false,
                });
            }
            if let Some(point) = stored
                .session
                .checkpoints
                .iter_mut()
                .find(|point| point.turn == self.turn)
                && !point.files.contains(&key)
            {
                point.files.push(key.clone());
            }
            stored
                .snapshots
                .entry(self.turn.clone())
                .or_default()
                .push(Snapshot {
                    path: key.clone(),
                    before: saved.clone(),
                    after: None,
                });
            (dropped, stored.session.checkpoints.clone())
        });
        match updated {
            Ok((dropped, checkpoints)) => {
                inner.blobs.discard(&self.session, blobs_of(&dropped));
                inner.emit_ai(&self.session, AiEvent::Checkpoints { checkpoints });
            }
            Err(error) => {
                inner.blobs.discard(&self.session, [&saved]);
                log::error!("the conversation could not be saved: {}", error.message);
            }
        }
    }
}

/// What a step back or forward did.
struct Step {
    point: AiCheckpoint,
    /// The files that could not be put back, and why.
    failed: Vec<String>,
}

fn busy(inner: &Inner, session: &str) -> Result<()> {
    if inner.active.lock().contains_key(session) {
        return Err(Error::invalid(
            "The assistant is still working. Wait for it to finish, or stop it, first.",
        ));
    }
    Ok(())
}

/// Take back or bring back the changes of one turn.
fn step(inner: &Inner, session: &str, undo: bool) -> Result<Step> {
    busy(inner, session)?;
    let stored = inner.sessions.get(session)?;
    let point = if undo {
        stored.session.undoable()
    } else {
        stored.session.redoable()
    }
    .cloned()
    .ok_or_else(|| {
        Error::not_found(if undo {
            "There are no changes of the assistant left to undo."
        } else {
            "There are no undone changes to bring back."
        })
    })?;
    let mut snapshots = stored
        .snapshots
        .get(&point.turn)
        .cloned()
        .unwrap_or_default();
    // Files are written where they are found to be now, and only inside
    // the open folder: as the tools that changed them were held to.
    let space = Workspace::open(inner.host.workspace_root()).map_err(Error::invalid)?;
    let mut failed = Vec::new();
    let mut spent: Vec<Saved> = Vec::new();
    if undo {
        // Backwards, so that a file that was moved is back before what
        // took its place is dealt with.
        for snapshot in snapshots.iter_mut().rev() {
            let real = match space.resolve(&snapshot.path) {
                Ok(file) => file.real,
                Err(message) => {
                    failed.push(message);
                    continue;
                }
            };
            snapshot.after = Some(inner.blobs.save(session, &real));
            if let Err(error) = inner.blobs.restore(session, &real, &snapshot.before) {
                failed.push(error.message);
            }
        }
    } else {
        for snapshot in &mut snapshots {
            let Some(after) = snapshot.after.take() else {
                continue;
            };
            match space.resolve(&snapshot.path) {
                Ok(file) => {
                    if let Err(error) = inner.blobs.restore(session, &file.real, &after) {
                        failed.push(error.message);
                    }
                }
                Err(message) => failed.push(message),
            }
            spent.push(after);
        }
    }
    let checkpoints = inner.sessions.update(session, |stored| {
        if let Some(stored_point) = stored
            .session
            .checkpoints
            .iter_mut()
            .find(|stored_point| stored_point.turn == point.turn)
        {
            stored_point.undone = undo;
        }
        stored.snapshots.insert(point.turn.clone(), snapshots);
        stored.session.checkpoints.clone()
    })?;
    inner.blobs.discard(session, &spent);
    inner.emit_ai(session, AiEvent::Checkpoints { checkpoints });
    Ok(Step {
        point: AiCheckpoint {
            undone: undo,
            ..point
        },
        failed,
    })
}

/// Take back the changes of the latest turn that is not undone, or bring
/// back those of the earliest turn that is. Editors showing the files are
/// told to load them again.
pub(crate) async fn travel(
    inner: &std::sync::Arc<Inner>,
    session: &str,
    undo: bool,
) -> Result<AiCheckpoint> {
    let (task, id) = (std::sync::Arc::clone(inner), session.to_owned());
    let step = tokio::task::spawn_blocking(move || step(&task, &id, undo))
        .await
        .map_err(|_| Error::other("Undoing stopped unexpectedly."))??;
    let paths: Vec<PathBuf> = step.point.files.iter().map(PathBuf::from).collect();
    inner.host.files_changed(&paths).await;
    if !step.failed.is_empty() {
        return Err(Error::other(format!(
            "Some files could not be put back. {}",
            step.failed.join(" ")
        )));
    }
    Ok(step.point)
}

/// The conversation goes on: what is undone now stays undone. The turns
/// that are undone are forgotten, and what the model has to be told about
/// them comes back (nothing when no turn was undone), to go with the
/// message that is being sent.
pub(crate) fn settle(inner: &Inner, session: &str) -> Option<String> {
    let stored = inner.sessions.get(session).ok()?;
    let undone: Vec<AiCheckpoint> = stored
        .session
        .checkpoints
        .iter()
        .filter(|point| point.undone)
        .cloned()
        .collect();
    if undone.is_empty() {
        return None;
    }
    // As the model names them: relative to the open folder.
    let root = inner.host.workspace_root();
    let mut names: Vec<String> = Vec::new();
    for file in undone.iter().flat_map(|point| &point.files) {
        let path = Path::new(file);
        let name = root
            .as_deref()
            .and_then(|root| path.strip_prefix(root).ok())
            .unwrap_or(path)
            .to_string_lossy()
            .replace('\\', "/");
        if !names.contains(&name) {
            names.push(name);
        }
    }
    let note = format!(
        "[Note from the IDE: before sending this message, the user undid the changes you made \
         to these files in the last {}. They are as they were before: {}. Read a file again \
         before you rely on what is in it.]",
        if undone.len() == 1 {
            "turn".to_owned()
        } else {
            format!("{} turns", undone.len())
        },
        names.join(", ")
    );
    let updated = inner.sessions.update(session, |stored| {
        stored.session.checkpoints.retain(|point| !point.undone);
        let dropped: Vec<Snapshot> = undone
            .iter()
            .flat_map(|point| stored.snapshots.remove(&point.turn).unwrap_or_default())
            .collect();
        (dropped, stored.session.checkpoints.clone())
    });
    match updated {
        Ok((dropped, checkpoints)) => {
            inner.blobs.discard(session, blobs_of(&dropped));
            inner.emit_ai(session, AiEvent::Checkpoints { checkpoints });
        }
        Err(error) => log::error!("the conversation could not be saved: {}", error.message),
    }
    Some(note)
}
