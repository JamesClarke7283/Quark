// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! Agents that run in a harness of their own, spoken to through the Agent
//! Client Protocol.
//!
//! Claude Code, Codex, OpenCode, Pi and Oh My Pi come with everything a
//! coding agent is made of: tools, a sandbox, a way to sign in, their own
//! reading of `AGENTS.md`. A provider of the kind
//! [`ProviderKind::Agent`](quark_protocol::ai::ProviderKind) does not ask a
//! model for completions: Quark starts the agent's program ([`launch`]),
//! keeps a connection to it through the protocol's official SDK
//! ([`connection`]), and hands it each message of a conversation ([`turn`]).
//! What the agent does comes back as updates, which become the events every
//! conversation is made of ([`convert`]); what it asks before acting is put
//! to the user, or answered by the approval policy.
//!
//! One process serves all conversations with an agent; each conversation is
//! a session of the agent's, taken up again by its id after a restart where
//! the agent can do that.

mod connection;
mod convert;
pub(crate) mod launch;
#[cfg(test)]
mod tests;
mod turn;

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use agent_client_protocol::{
    Agent,
    v1::{
        ActiveSession,
        schema::{
            CloseSessionRequest, ContentBlock, LoadSessionRequest, NewSessionRequest,
            ResumeSessionRequest, SessionConfigOption, SessionConfigOptionCategory,
            SessionModeState, SystemPrompt, SystemPromptMode, TextContent,
        },
    },
};
use futures::FutureExt;
use parking_lot::Mutex;
use quark_protocol::ai::{AgentStatus, AiCommand, ModelInfo};
use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;

pub(crate) use connection::{Connection, Dialer, program_dialer};
pub(crate) use launch::{Finder, system_finder};
pub(crate) use turn::{Begin, one_shot, run};

use crate::providers::StoredProvider;

/// How long a program gets to say its version.
const VERSION_TIMEOUT: Duration = Duration::from_secs(8);
/// How long an agent gets to open a session.
const SESSION_TIMEOUT: Duration = Duration::from_secs(120);

/// Which session of which agent a conversation is held in, stored with the
/// conversation so that the agent can take it up again.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct AgentLink {
    pub provider_id: String,
    /// The agent's own id of the session.
    pub session_id: String,
}

/// A session of an agent that is open.
pub(crate) struct Live {
    pub session: ActiveSession<'static, Agent>,
    /// The agent's own id of the session.
    pub id: String,
    /// The session's settings, as the agent last told them: the model, how
    /// hard to think, the mode.
    pub options: Vec<SessionConfigOption>,
    pub modes: Option<SessionModeState>,
    /// How hard the agent thought when the session was opened: what "no
    /// level chosen" goes back to where the agent has no word for that.
    pub level: Option<String>,
    /// How many tokens the conversation took when the agent last said so.
    pub used: Option<u64>,
    /// The agent says by itself when it makes the conversation shorter.
    pub tells_compaction: bool,
}

impl Live {
    fn new(
        session: ActiveSession<'static, Agent>,
        id: String,
        options: Option<Vec<SessionConfigOption>>,
        modes: Option<SessionModeState>,
    ) -> Self {
        let options = options.unwrap_or_default();
        let level = convert::select(&options, &SessionConfigOptionCategory::ThoughtLevel)
            .map(|levels| levels.current);
        Self {
            session,
            id,
            options,
            modes,
            level,
            used: None,
            tells_compaction: false,
        }
    }
}

/// An open session between two turns, with the connection it belongs to.
struct Held {
    connection: Arc<Connection>,
    live: Live,
}

/// The place of one agent's connection. The lock is held while the agent
/// starts, so that two turns do not start it twice.
type Slot = Arc<tokio::sync::Mutex<Option<Arc<Connection>>>>;

/// The agents that run, and what is known of the ones this machine has.
pub(crate) struct Agents {
    find: Finder,
    dial: Dialer,
    /// By provider id.
    slots: Mutex<HashMap<String, Slot>>,
    /// The sessions that are open and not in use, by conversation.
    sessions: Mutex<HashMap<String, Held>>,
    /// What was found of the agents Quark knows by name.
    found: Mutex<Vec<AgentStatus>>,
    /// The commands each agent's harness understands, by provider id.
    commands: Mutex<HashMap<String, Vec<AiCommand>>>,
}

/// Why a session could not be opened.
pub(crate) enum OpenError {
    /// The harness wants the user to sign in first.
    SignIn,
    Other(String),
}

impl Agents {
    /// The agents of this machine: programs found on it and started.
    pub(crate) fn of_this_machine() -> Self {
        Self::new(system_finder(), program_dialer())
    }

    pub(crate) fn new(find: Finder, dial: Dialer) -> Self {
        Self {
            find,
            dial,
            slots: Mutex::new(HashMap::new()),
            sessions: Mutex::new(HashMap::new()),
            found: Mutex::new(Vec::new()),
            commands: Mutex::new(HashMap::new()),
        }
    }

    fn slot(&self, provider_id: &str) -> Slot {
        Arc::clone(self.slots.lock().entry(provider_id.to_owned()).or_default())
    }

    /// Whether the agent of `provider` runs already.
    pub(crate) fn is_running(&self, provider: &StoredProvider) -> bool {
        self.slot(&provider.id).try_lock().is_ok_and(|slot| {
            slot.as_ref()
                .is_some_and(|connection| !connection.is_gone())
        })
    }

    /// The connection to the agent of `provider`, started in `cwd` when it
    /// does not run yet. An error with an empty message means `cancel`
    /// fired.
    pub(crate) async fn connect(
        &self,
        provider: &StoredProvider,
        cwd: &Path,
        runtime: &tokio::runtime::Handle,
        cancel: &CancellationToken,
    ) -> Result<Arc<Connection>, String> {
        let launch = launch::resolve(provider, &self.find)?;
        let slot = self.slot(&provider.id);
        let mut slot = tokio::select! {
            slot = slot.lock() => slot,
            () = cancel.cancelled() => return Err(String::new()),
        };
        if let Some(running) = slot.as_ref() {
            if !running.is_gone() && running.command == launch.shown() {
                return Ok(Arc::clone(running));
            }
            // Gone, or started by a command that is no longer the one.
            running.stop();
            self.drop_sessions_of(running);
        }
        *slot = None;
        let connection =
            Connection::start(&provider.name, &launch, cwd, &self.dial, runtime, cancel).await?;
        *slot = Some(Arc::clone(&connection));
        Ok(connection)
    }

    fn drop_sessions_of(&self, connection: &Arc<Connection>) {
        self.sessions
            .lock()
            .retain(|_, held| !Arc::ptr_eq(&held.connection, connection));
    }

    /// Open the agent's session for a conversation: the one that is open
    /// already, else the one the conversation was held in before (`link`),
    /// taken up again where the agent can do that, else a new one. The flag
    /// says whether the session is new to the agent: then it knows nothing
    /// of what was said before.
    pub(crate) async fn open(
        &self,
        connection: &Arc<Connection>,
        conversation: &str,
        link: Option<&AgentLink>,
        cwd: &Path,
        told: Option<&str>,
    ) -> Result<(Live, bool), OpenError> {
        if let Some(held) = self.sessions.lock().remove(conversation)
            && Arc::ptr_eq(&held.connection, connection)
        {
            return Ok((held.live, false));
        }
        let cx = &connection.cx;
        let capabilities = &connection.info.agent_capabilities;
        // What Quark adds to the agent's own instructions: a project's
        // `AGENTS.md`, for a harness that does not read it itself.
        let system = || {
            told.map(|text| {
                SystemPrompt::new(vec![ContentBlock::Text(TextContent::new(text))])
                    .mode(SystemPromptMode::Append)
            })
        };
        if let Some(link) = link {
            let id = link.session_id.clone();
            if capabilities.session_capabilities.resume.is_some() {
                let resumed = tokio::time::timeout(
                    SESSION_TIMEOUT,
                    cx.resume_session_from(
                        ResumeSessionRequest::new(id.clone(), cwd).system_prompt(system()),
                    )
                    .block_task()
                    .start_session(),
                )
                .await;
                if let Ok(Ok(setup)) = resumed {
                    let live = Live::new(
                        setup.session,
                        id,
                        setup.response.config_options,
                        setup.response.modes,
                    );
                    return Ok((live, false));
                }
            } else if capabilities.load_session {
                let loaded = tokio::time::timeout(
                    SESSION_TIMEOUT,
                    cx.load_session_from(
                        LoadSessionRequest::new(id.clone(), cwd).system_prompt(system()),
                    )
                    .block_task()
                    .start_session(),
                )
                .await;
                if let Ok(Ok(setup)) = loaded {
                    let mut session = setup.session;
                    // Loading replays the conversation as updates. Quark has
                    // its own record of it: what is queued is passed over.
                    while let Some(Ok(_)) = session.read_update().now_or_never() {}
                    let live = Live::new(
                        session,
                        id,
                        setup.response.config_options,
                        setup.response.modes,
                    );
                    return Ok((live, false));
                }
            }
            // The agent no longer has that session: a new one it is.
        }
        let opened = tokio::time::timeout(
            SESSION_TIMEOUT,
            cx.build_session_from(NewSessionRequest::new(cwd).system_prompt(system()))
                .block_task()
                .start_session(),
        )
        .await;
        match opened {
            Ok(Ok(setup)) => Ok((
                Live::new(
                    setup.session,
                    setup.response.session_id.0.to_string(),
                    setup.response.config_options,
                    setup.response.modes,
                ),
                true,
            )),
            Ok(Err(error)) if error.code == agent_client_protocol::ErrorCode::AUTH_REQUIRED => {
                Err(OpenError::SignIn)
            }
            Ok(Err(error)) => Err(OpenError::Other(error.message)),
            Err(_) => Err(OpenError::Other(format!(
                "{} did not open a session in time.",
                connection.name
            ))),
        }
    }

    /// Keep a session open for the conversation's next turn.
    pub(crate) fn keep(&self, conversation: &str, connection: &Arc<Connection>, live: Live) {
        if connection.is_gone() {
            return;
        }
        self.sessions.lock().insert(
            conversation.to_owned(),
            Held {
                connection: Arc::clone(connection),
                live,
            },
        );
    }

    /// Close an agent's session that is not needed any more.
    pub(crate) fn close(connection: &Arc<Connection>, live: Live) {
        if connection
            .info
            .agent_capabilities
            .session_capabilities
            .close
            .is_some()
            && !connection.is_gone()
        {
            let closing = connection
                .cx
                .send_request(CloseSessionRequest::new(live.id.clone()));
            // Nothing depends on the answer.
            closing.detach();
        }
    }

    /// A conversation is gone: so is its session.
    pub(crate) fn forget(&self, conversation: &str) {
        if let Some(held) = self.sessions.lock().remove(conversation) {
            Self::close(&held.connection, held.live);
        }
    }

    /// Stop the agent of a provider that was removed, switched off or
    /// changed.
    pub(crate) fn stop(&self, provider_id: &str) {
        let slot = self.slots.lock().remove(provider_id);
        self.commands.lock().remove(provider_id);
        let Some(slot) = slot else {
            return;
        };
        // A start in progress keeps the lock; its connection ends when the
        // turn that wanted it lets go of it.
        if let Ok(mut slot) = slot.try_lock()
            && let Some(connection) = slot.take()
        {
            connection.stop();
            self.drop_sessions_of(&connection);
        }
    }

    /// Stop every agent. Call it before the application exits.
    pub(crate) fn shutdown(&self) {
        self.sessions.lock().clear();
        let slots: Vec<Slot> = self.slots.lock().drain().map(|(_, slot)| slot).collect();
        for slot in slots {
            if let Ok(mut slot) = slot.try_lock()
                && let Some(connection) = slot.take()
            {
                connection.stop();
            }
        }
    }

    /// The commands the harness of `provider_id` understands, as it last
    /// said.
    pub(crate) fn commands(&self, provider_id: &str) -> Vec<AiCommand> {
        self.commands
            .lock()
            .get(provider_id)
            .cloned()
            .unwrap_or_default()
    }

    pub(crate) fn set_commands(&self, provider_id: &str, commands: Vec<AiCommand>) {
        self.commands
            .lock()
            .insert(provider_id.to_owned(), commands);
    }

    /// What was found of the agents Quark knows by name, as last looked
    /// for.
    pub(crate) fn found(&self) -> Vec<AgentStatus> {
        self.found.lock().clone()
    }

    /// Look for the agents Quark knows by name: their own programs, what
    /// they say their version is, and how each would be started.
    pub(crate) async fn detect(&self) -> Vec<AgentStatus> {
        let looks = launch::KNOWN.iter().map(|agent| async move {
            let program = (self.find)(agent.program);
            // A program that only shares the harness's name is not it.
            let (find, version): (Finder, _) = match program {
                Some(program) if is_the_harness(agent, &program).await => {
                    (Arc::clone(&self.find), version_of(&program).await)
                }
                Some(_) => (self.finder_without(agent.program), None),
                None => (Arc::clone(&self.find), None),
            };
            launch::status(agent, &find, version)
        });
        let found = futures::future::join_all(looks).await;
        self.found.lock().clone_from(&found);
        found
    }

    /// Finds what is on this machine, except `other`.
    fn finder_without(&self, other: &'static str) -> Finder {
        let find = Arc::clone(&self.find);
        Arc::new(move |program: &str| (program != other).then(|| find(program)).flatten())
    }
}

/// Whether `program` is the harness of `agent` and not some other software
/// that goes by the same name.
async fn is_the_harness(agent: &launch::KnownAgent, program: &Path) -> bool {
    if agent.says.is_none() {
        return true;
    }
    launch::is_harness(
        agent,
        &answer_of(program, "--help").await.unwrap_or_default(),
    )
}

/// What `program --version` prints, when it answers in time.
async fn version_of(program: &Path) -> Option<String> {
    launch::version_in(&answer_of(program, "--version").await?)
}

/// What `program` prints when it is asked `question` and nothing else.
async fn answer_of(program: &Path, question: &str) -> Option<String> {
    let mut command = quark_proc::tokio_command(program);
    command
        .arg(question)
        .kill_on_drop(true)
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    let output = tokio::time::timeout(VERSION_TIMEOUT, command.output())
        .await
        .ok()?
        .ok()?;
    Some(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// The folder an agent works in: the open one. Without one there is
/// nothing for a coding agent to work on.
pub(crate) fn workplace(root: Option<PathBuf>, agent: &str) -> Result<PathBuf, String> {
    root.filter(|root| root.is_absolute())
        .ok_or_else(|| format!("Open a folder first: {agent} works on the files of a project."))
}

/// The models to offer for an agent whose session settings are `options`.
pub(crate) fn models_of(options: &[SessionConfigOption]) -> Vec<ModelInfo> {
    let models = convert::models(options);
    if models.is_empty() {
        launch::placeholder_models()
    } else {
        models
    }
}
