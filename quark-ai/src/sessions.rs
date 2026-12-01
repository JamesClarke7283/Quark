// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! Conversations on disk: one JSON file per session.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
};

use parking_lot::Mutex;
use quark_protocol::{
    Error, Result,
    ai::{AiMode, AiSession, AiSessionSummary, TokenUsage},
};
use serde::{Deserialize, Serialize};

use crate::{
    acp::AgentLink,
    checkpoints::Snapshot,
    store::{self, new_id, now_ms},
    wire::Replay,
};

/// A session as it is stored: what the interface shows, plus what providers
/// need to see again when the conversation continues.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct StoredSession {
    #[serde(flatten)]
    pub session: AiSession,
    /// Provider-specific material by assistant message id.
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub replay: HashMap<String, Replay>,
    /// The attachments of each user message as the model was given them,
    /// by message id.
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub context: HashMap<String, String>,
    /// What each tool call returned to the model, by call id. The results
    /// shown in the interface are shorter.
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub tool_outputs: HashMap<String, String>,
    /// What the files a turn changed were before it, for undoing: by the
    /// id of the user message the turn began with. The files themselves
    /// are kept beside the conversations (`checkpoints`).
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub snapshots: HashMap<String, Vec<Snapshot>>,
    /// A turn is under way. It is written with the turn's first message and
    /// taken back when the turn ends, so a session found with it after a
    /// start of Quark is one whose work was cut off.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub running: bool,
    /// The session of an agent the conversation is held in, when it is held
    /// with one: by its id the agent takes the conversation up again.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<AgentLink>,
}

/// The sessions directory, with the sessions touched so far kept in memory.
pub(crate) struct SessionStore {
    dir: PathBuf,
    loaded: Mutex<HashMap<String, StoredSession>>,
}

fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 80
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

fn not_found() -> Error {
    Error::not_found("This conversation no longer exists.")
}

impl SessionStore {
    pub(crate) fn new(data_dir: &Path) -> Self {
        Self {
            dir: data_dir.join("sessions"),
            loaded: Mutex::new(HashMap::new()),
        }
    }

    fn path(&self, id: &str) -> PathBuf {
        self.dir.join(format!("{id}.json"))
    }

    /// Start an empty conversation.
    pub(crate) fn create(&self, workspace: Option<String>) -> Result<AiSession> {
        let now = now_ms();
        let session = AiSession {
            id: new_id("s"),
            title: "New chat".into(),
            created_ms: now,
            updated_ms: now,
            workspace,
            provider_id: None,
            model: None,
            mode: AiMode::default(),
            messages: Vec::new(),
            usage: TokenUsage::default(),
            checkpoints: Vec::new(),
            goal: None,
            queued: Vec::new(),
            interrupted: false,
        };
        let stored = StoredSession {
            session: session.clone(),
            replay: HashMap::new(),
            context: HashMap::new(),
            tool_outputs: HashMap::new(),
            snapshots: HashMap::new(),
            running: false,
            agent: None,
        };
        store::write_json(&self.path(&session.id), &stored)?;
        self.loaded.lock().insert(session.id.clone(), stored);
        Ok(session)
    }

    /// Read a session, from memory when it has been used already.
    pub(crate) fn get(&self, id: &str) -> Result<StoredSession> {
        if !valid_id(id) {
            return Err(not_found());
        }
        if let Some(found) = self.loaded.lock().get(id) {
            return Ok(found.clone());
        }
        let stored: StoredSession = store::read_json(&self.path(id))?.ok_or_else(not_found)?;
        self.loaded.lock().insert(id.to_owned(), stored.clone());
        Ok(stored)
    }

    /// Change a session and write it to disk.
    pub(crate) fn update<T>(
        &self,
        id: &str,
        change: impl FnOnce(&mut StoredSession) -> T,
    ) -> Result<T> {
        let mut stored = self.get(id)?;
        let out = change(&mut stored);
        stored.session.updated_ms = now_ms();
        store::write_json(&self.path(id), &stored)?;
        self.loaded.lock().insert(id.to_owned(), stored);
        Ok(out)
    }

    pub(crate) fn delete(&self, id: &str) -> Result<()> {
        if !valid_id(id) {
            return Err(not_found());
        }
        self.loaded.lock().remove(id);
        match std::fs::remove_file(self.path(id)) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(store::io_error("delete", &self.path(id), error)),
        }
    }

    /// The sessions on disk, newest first; only those of `workspace` when
    /// one is given.
    pub(crate) fn list(&self, workspace: Option<&str>) -> Vec<AiSessionSummary> {
        let Ok(entries) = std::fs::read_dir(&self.dir) else {
            return Vec::new();
        };
        let mut sessions: Vec<AiSession> = Vec::new();
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|extension| extension.to_str()) != Some("json") {
                continue;
            }
            let Some(id) = path
                .file_stem()
                .and_then(|stem| stem.to_str())
                .filter(|id| valid_id(id))
            else {
                continue;
            };
            match self.get(id) {
                Ok(stored) => sessions.push(stored.session),
                Err(error) => log::warn!(
                    "skipping the conversation in {}: {}",
                    path.display(),
                    error.message
                ),
            }
        }
        sessions.retain(|session| match workspace {
            Some(workspace) => session.workspace.as_deref() == Some(workspace),
            None => true,
        });
        sessions.sort_by(|a, b| {
            b.updated_ms
                .cmp(&a.updated_ms)
                .then_with(|| b.id.cmp(&a.id))
        });
        sessions
            .into_iter()
            .map(|session| AiSessionSummary {
                message_count: u32::try_from(session.messages.len()).unwrap_or(u32::MAX),
                id: session.id,
                title: session.title,
                updated_ms: session.updated_ms,
                provider_id: session.provider_id,
                model: session.model,
            })
            .collect()
    }
}
