// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! The assistant's interface: the chat panel and the Providers page. All
//! of the assistant's logic lives in the backend's `quark-ai` crate; this
//! module shows what it reports and passes on what the user asks for.

mod chat;
mod mcp;
mod mention;
mod providers;
mod skills;

use std::collections::{HashMap, HashSet};

use leptos::prelude::*;
use quark_protocol::{
    ai::{
        AgentStatus, AiAnswer, AiAttachment, AiCheckpoint, AiChoice, AiCommand, AiEvent,
        AiEventEnvelope, AiGoal, AiMessage, AiPart, AiQueued, AiRole, AiSendRequest, AiSession,
        AiSessionSummary, ApprovalPolicy, McpOverview, McpState, ModelInfo, OAuthProgress,
        ProviderConfig, StopReason, TokenUsage, ToolStatus,
    },
    events,
};
use quark_ui_kit::{
    ipc,
    prelude::*,
    util::{plural, spawn},
};

pub use chat::AssistantPanel;
pub use mcp::McpPage;
pub use providers::ProvidersPage;
pub use skills::SkillsPage;

/// One message of the conversation on show. Its parts are a signal of
/// their own, so that a streaming answer redraws only itself.
#[derive(Clone)]
pub struct Message {
    pub id: String,
    pub role: AiRole,
    pub parts: RwSignal<Vec<AiPart>>,
    pub error: RwSignal<Option<String>>,
    /// Written by Quark in the user's place: what sends the assistant back
    /// to work on a goal.
    pub automatic: bool,
}

/// The assistant's state, kept while its panel is hidden.
#[derive(Clone, Copy)]
pub struct Assistant {
    owner: StoredValue<Owner>,
    pub providers: RwSignal<Vec<ProviderConfig>>,
    pub sessions: RwSignal<Vec<AiSessionSummary>>,
    pub session_id: RwSignal<Option<String>>,
    pub title: RwSignal<String>,
    pub messages: RwSignal<Vec<Message>>,
    pub usage: RwSignal<TokenUsage>,
    /// What the assistant changed, turn by turn, for undoing it.
    pub checkpoints: RwSignal<Vec<AiCheckpoint>>,
    /// What the conversation works towards, when a goal was set.
    pub goal: RwSignal<Option<AiGoal>>,
    /// The messages that wait for the assistant to finish.
    pub queued: RwSignal<Vec<AiQueued>>,
    /// Quark was closed while the assistant worked on the conversation on
    /// show, and the work has not been taken up since.
    pub interrupted: RwSignal<bool>,
    pub busy: RwSignal<bool>,
    pub draft: RwSignal<String>,
    /// What other parts of the interface have handed over to go with the
    /// next message: notes pinned to a page, for one.
    pub attached: RwSignal<Vec<AiAttachment>>,
    /// Whether the next message takes the file being edited along.
    pub with_file: RwSignal<bool>,
    pub oauth: RwSignal<Option<OAuthProgress>>,
    /// Per-tool-call open/closed preference so streaming updates never
    /// collapse a card the user expanded.
    pub tool_open: RwSignal<HashMap<String, bool>>,
    /// Reasoning blocks the user expanded, keyed by `(message_id, part_index)`.
    pub reasoning_open: RwSignal<HashSet<(String, usize)>>,
    /// What the user has chosen and written so far in answer to the
    /// assistant's questions, by tool call: kept here so that it outlives
    /// a redraw of the conversation.
    pub answers: RwSignal<HashMap<String, Vec<AiAnswer>>>,
    /// The answers an agent offers for a call that waits, by tool call:
    /// its own words, shown in place of the usual three.
    pub choices: RwSignal<HashMap<String, Vec<AiChoice>>>,
    /// The agents Quark knows how to start, and what was found of each on
    /// this machine.
    pub agents: RwSignal<Vec<AgentStatus>>,
    /// The commands the agent in use understands, called with a slash.
    pub commands: RwSignal<Vec<AiCommand>>,
    /// The MCP servers and how each one is doing, as last reported.
    pub mcp: RwSignal<McpOverview>,
    /// Numbers the questions about the MCP servers: answers can arrive out
    /// of order, and only the answer to the latest question is kept.
    mcp_asked: StoredValue<u64>,
    /// The folder whose servers the user has already been told about.
    mcp_announced: StoredValue<Option<String>>,
}

pub fn use_assistant() -> Assistant {
    expect_context::<Assistant>()
}

impl Assistant {
    /// Create the state and follow the assistant's events.
    pub fn provide(app: App) -> Assistant {
        let assistant = Assistant {
            owner: StoredValue::new(Owner::current().unwrap_or_default()),
            providers: RwSignal::new(Vec::new()),
            sessions: RwSignal::new(Vec::new()),
            session_id: RwSignal::new(None),
            title: RwSignal::new(String::new()),
            messages: RwSignal::new(Vec::new()),
            usage: RwSignal::new(TokenUsage::default()),
            checkpoints: RwSignal::new(Vec::new()),
            goal: RwSignal::new(None),
            queued: RwSignal::new(Vec::new()),
            interrupted: RwSignal::new(false),
            busy: RwSignal::new(false),
            draft: RwSignal::new(String::new()),
            attached: RwSignal::new(Vec::new()),
            with_file: RwSignal::new(false),
            oauth: RwSignal::new(None),
            tool_open: RwSignal::new(HashMap::new()),
            reasoning_open: RwSignal::new(HashSet::new()),
            answers: RwSignal::new(HashMap::new()),
            choices: RwSignal::new(HashMap::new()),
            agents: RwSignal::new(Vec::new()),
            commands: RwSignal::new(Vec::new()),
            mcp: RwSignal::new(McpOverview::default()),
            mcp_asked: StoredValue::new(0),
            mcp_announced: StoredValue::new(None),
        };
        provide_context(assistant);
        ipc::on::<AiEventEnvelope>(events::AI_EVENT, move |envelope| {
            if assistant
                .session_id
                .with_untracked(|current| current.as_deref() == Some(envelope.session_id.as_str()))
            {
                assistant.apply(app, envelope.event);
            }
        });
        // The agents found on this machine are told with the providers:
        // one that was just found has just become one.
        ipc::on::<serde_json::Value>(events::AI_PROVIDERS_CHANGED, move |_| {
            assistant.load_providers();
            assistant.load_agents();
        });
        // The backend says so whenever a server is added, starts or fails.
        ipc::on::<serde_json::Value>(events::AI_MCP_CHANGED, move |_| assistant.load_mcp());
        // A folder that brings MCP servers of its own is pointed out once:
        // they stay off until the user allows them. The servers are known
        // from an event and the folder from the reply to a command, and
        // either can come first, so this waits for both.
        Effect::new(move |_| {
            let folder = app
                .workspace
                .with(|workspace| workspace.as_ref().map(|workspace| workspace.root.clone()));
            let waiting = assistant.mcp.with(|overview| {
                overview
                    .servers
                    .iter()
                    .filter(|server| server.state == McpState::NeedsApproval && !server.shadowed)
                    .count()
            });
            if waiting == 0 || folder.is_none() || assistant.mcp_announced.get_value() == folder {
                return;
            }
            assistant.mcp_announced.set_value(folder);
            // On the page that shows them there is nothing to point out.
            if app
                .overlay
                .with_untracked(|overlay| *overlay == Overlay::Settings(SettingsSection::Mcp))
            {
                return;
            }
            app.toast(
                Toast::info(format!(
                    "This folder defines {}. {} off until you allow {}.",
                    plural(waiting, "MCP server", "MCP servers"),
                    if waiting == 1 {
                        "It stays"
                    } else {
                        "They stay"
                    },
                    if waiting == 1 { "it" } else { "them" },
                ))
                .action("Review", move || {
                    app.overlay.set(Overlay::Settings(SettingsSection::Mcp))
                }),
            );
        });
        ipc::on::<OAuthProgress>(events::AI_OAUTH, move |progress| {
            match &progress {
                OAuthProgress::Success { account, .. } => app.success(match account {
                    Some(account) => format!("Signed in to ChatGPT as {account}."),
                    None => "Signed in to ChatGPT.".to_owned(),
                }),
                OAuthProgress::Failed { message, .. } => {
                    app.toast(Toast::error(format!("ChatGPT sign-in failed: {message}")))
                }
                OAuthProgress::Waiting { .. } => {}
            }
            assistant.oauth.set(match progress {
                OAuthProgress::Waiting { .. } => Some(progress),
                _ => None,
            });
        });
        assistant.load_providers();
        assistant.load_agents();
        // What the agent may do unasked follows the setting at once, also in
        // a turn that is already running: switching to YOLO mode while a
        // call waits for an answer lets it go ahead.
        let approval = Memo::new(move |_| app.settings.with(|settings| settings.ai.approval));
        Effect::new(move |before: Option<ApprovalPolicy>| {
            let policy = approval.get();
            if before.is_some_and(|before| before != policy)
                && assistant.busy.get_untracked()
                && let Some(id) = assistant.session_id.get_untracked()
            {
                spawn(async move {
                    _ = api::ai_set_approval(&id, policy).await;
                });
            }
            policy
        });
        // The conversation on show is remembered with the folder
        // (`workspace::snapshot`), and put back when the folder comes back:
        // the workspace says which it was, a moment after it has opened.
        Effect::new(move |_| {
            let shown = assistant.session_id.get();
            if app.conversation.with_untracked(|known| *known != shown) {
                app.conversation.set(shown);
            }
        });
        Effect::new(move |_| {
            let wanted = app.conversation.get();
            if let Some(id) = wanted
                && assistant
                    .session_id
                    .with_untracked(|shown| shown.as_deref() != Some(id.as_str()))
            {
                assistant.restore(app, id);
            }
        });
        // Conversations belong to the folder they were held in.
        Effect::new(move |_| {
            app.workspace.track();
            if assistant.busy.get_untracked()
                && let Some(id) = assistant.session_id.get_untracked()
            {
                spawn(async move {
                    _ = api::ai_cancel(&id).await;
                });
            }
            assistant.show(None);
            assistant.load_sessions();
            // Another folder has other servers. Without a folder nothing is
            // asked: asking is what starts the servers, and they would only
            // be started again, in the folder, a moment later.
            if app.workspace.with_untracked(Option::is_some) {
                assistant.load_mcp();
            }
        });
        assistant
    }

    /// Hand the assistant something to take along with the next message,
    /// and bring its panel forward with the keyboard in the message box.
    /// An attachment with the same label replaces the one before.
    pub fn attach(self, app: App, attachment: AiAttachment) {
        let label = |attachment: &AiAttachment| match attachment {
            AiAttachment::Text { label, .. } => Some(label.clone()),
            _ => None,
        };
        let new = label(&attachment);
        self.attached.update(|attached| {
            if new.is_some() {
                attached.retain(|known| label(known) != new);
            }
            attached.push(attachment);
        });
        app.reveal_panel(quark_protocol::settings::PanelId::Assistant);
        quark_ui_kit::util::focus_later("[aria-label='Message']");
    }

    pub fn load_providers(self) {
        spawn(async move {
            match api::ai_providers().await {
                Ok(providers) => self.providers.set(providers),
                Err(error) => log::warn!("Could not list the providers: {error}"),
            }
        });
    }

    /// Ask what was found of the agents Quark knows how to start.
    pub fn load_agents(self) {
        spawn(async move {
            match api::ai_agents().await {
                Ok(agents) => self.agents.set(agents),
                Err(error) => log::warn!("Could not list the agents: {error}"),
            }
        });
    }

    /// Ask which commands the agent of `provider_id` understands. An agent
    /// says so once a conversation with it has begun.
    pub fn load_commands(self, provider_id: String) {
        spawn(async move {
            if let Ok(commands) = api::ai_agent_commands(&provider_id).await {
                self.commands.set(commands);
            }
        });
    }

    /// Ask how the MCP servers are doing.
    pub fn load_mcp(self) {
        let ticket = self.mcp_asked.get_value() + 1;
        self.mcp_asked.set_value(ticket);
        spawn(async move {
            match api::ai_mcp_servers().await {
                // Answers can overtake one another: the latest question's
                // answer is the one that stands.
                Ok(overview) if self.mcp_asked.get_value() == ticket => self.mcp.set(overview),
                Ok(_) => {}
                Err(error) => log::warn!("Could not list the MCP servers: {error}"),
            }
        });
    }

    pub fn load_sessions(self) {
        spawn(async move {
            if let Ok(sessions) = api::ai_sessions().await {
                self.sessions.set(sessions);
            }
        });
    }

    fn message(self, message: AiMessage) -> Message {
        self.owner.get_value().with(|| Message {
            id: message.id,
            role: message.role,
            parts: RwSignal::new(message.parts),
            error: RwSignal::new(message.error),
            automatic: message.automatic,
        })
    }

    /// Put a conversation on show; `None` clears the panel for a new one.
    fn show(self, session: Option<AiSession>) {
        match session {
            Some(session) => {
                let messages: Vec<Message> = session
                    .messages
                    .into_iter()
                    .map(|message| self.message(message))
                    .collect();
                self.session_id.set(Some(session.id));
                self.title.set(session.title);
                self.usage.set(session.usage);
                self.checkpoints.set(session.checkpoints);
                self.goal.set(session.goal);
                self.queued.set(session.queued);
                self.interrupted.set(session.interrupted);
                self.messages.set(messages);
            }
            None => {
                self.session_id.set(None);
                self.title.set(String::new());
                self.usage.set(TokenUsage::default());
                self.checkpoints.set(Vec::new());
                self.goal.set(None);
                self.queued.set(Vec::new());
                self.interrupted.set(false);
                self.messages.set(Vec::new());
            }
        }
        self.tool_open.set(HashMap::new());
        self.reasoning_open.set(HashSet::new());
        self.answers.set(HashMap::new());
        self.choices.set(HashMap::new());
        self.busy.set(false);
    }

    pub fn new_chat(self) {
        if !self.busy.get_untracked() {
            self.show(None);
        }
    }

    pub fn open(self, app: App, id: String) {
        if self.busy.get_untracked() {
            app.toast(Toast::info(
                "Wait for the answer to finish, or stop it, before switching conversations.",
            ));
            return;
        }
        spawn(async move {
            match api::ai_session(&id).await {
                Ok(session) => self.show(Some(session)),
                Err(error) => app.error("Could not open the conversation", &error),
            }
        });
    }

    /// Put the conversation that was on show when the folder was last open
    /// back, and take its work up again if closing Quark cut it off.
    fn restore(self, app: App, id: String) {
        spawn(async move {
            let session = match api::ai_session(&id).await {
                Ok(session) => session,
                // Deleted since: a new chat it is.
                Err(_) => return app.conversation.set(None),
            };
            // The user may have begun something else while it loaded.
            if self.busy.get_untracked()
                || app
                    .conversation
                    .with_untracked(|wanted| wanted.as_deref() != Some(id.as_str()))
            {
                return;
            }
            let cut_off = session.interrupted;
            self.show(Some(session));
            if cut_off && app.settings.with_untracked(|settings| settings.ai.resume) {
                self.resume(app);
            }
        });
    }

    /// Take up the work of the conversation on show, which closing Quark
    /// cut off: with the model that was at work as long as it is still
    /// there, and with what the assistant may do unasked as it is set now.
    pub fn resume(self, app: App) {
        let Some(id) = self.session_id.get_untracked() else {
            return;
        };
        if self.busy.get_untracked() {
            return;
        }
        self.busy.set(true);
        spawn(async move {
            let stored = api::ai_session(&id).await.ok();
            let providers = api::ai_providers().await.unwrap_or_default();
            let same = stored.as_ref().and_then(|session| {
                providers
                    .iter()
                    .find(|provider| {
                        provider.enabled && Some(&provider.id) == session.provider_id.as_ref()
                    })
                    .zip(session.model.clone())
                    .map(|(provider, model)| (provider.id.clone(), model))
            });
            let chosen = same.or_else(|| {
                untrack(|| self.selection(app)).map(|(provider, model)| (provider.id, model.id))
            });
            let Some((provider_id, model)) = chosen.filter(|(_, model)| !model.is_empty()) else {
                self.busy.set(false);
                return app.toast(Toast::info(
                    "Add a provider first, in Settings under Providers: then the work can go on.",
                ));
            };
            let (mode, approval) = (
                stored.map(|session| session.mode).unwrap_or_default(),
                app.settings.with_untracked(|settings| settings.ai.approval),
            );
            let request = AiSendRequest {
                session_id: id.clone(),
                text: String::new(),
                attachments: Vec::new(),
                provider_id,
                model,
                mode,
                approval,
                effort: None,
                active_file: app.active_path_untracked(),
            };
            match api::ai_resume(&request).await {
                Ok(()) => {
                    self.interrupted.set(false);
                    app.toast(
                        Toast::info(
                            "The assistant is taking up the work that closing Quark cut off.",
                        )
                        .action("Stop", move || {
                            let id = id.clone();
                            spawn(async move {
                                _ = api::ai_cancel(&id).await;
                            });
                        }),
                    );
                }
                Err(error) => {
                    self.busy.set(false);
                    app.error("Could not take up the interrupted work", &error);
                }
            }
        });
    }

    pub fn delete(self, app: App, id: String) {
        spawn(async move {
            if let Err(error) = api::ai_delete_session(&id).await {
                return app.error("Could not delete the conversation", &error);
            }
            if self
                .session_id
                .with_untracked(|current| current.as_deref() == Some(id.as_str()))
            {
                self.show(None);
            }
            self.load_sessions();
        });
    }

    /// Give a conversation a title of the user's choosing.
    pub fn rename(self, app: App, id: String, title: String) {
        let title = title.trim().to_owned();
        if title.is_empty() {
            return;
        }
        spawn(async move {
            if let Err(error) = api::ai_rename_session(&id, &title).await {
                return app.error("Could not rename the conversation", &error);
            }
            if self
                .session_id
                .with_untracked(|current| current.as_deref() == Some(id.as_str()))
            {
                self.title.set(title);
            }
            self.load_sessions();
        });
    }

    /// The provider and model to use: the remembered choice when it still
    /// exists, else the first provider that is switched on.
    pub fn selection(self, app: App) -> Option<(ProviderConfig, ModelInfo)> {
        let (wanted_provider, wanted_model) = app
            .settings
            .with(|settings| (settings.ai.provider_id.clone(), settings.ai.model.clone()));
        self.providers.with(|providers| {
            let enabled = || providers.iter().filter(|provider| provider.enabled);
            let provider = wanted_provider
                .and_then(|id| enabled().find(|provider| provider.id == id))
                .or_else(|| enabled().find(|provider| !provider.models.is_empty()))
                .or_else(|| enabled().next())?
                .clone();
            let model = wanted_model
                .and_then(|id| provider.models.iter().find(|model| model.id == id))
                .or_else(|| {
                    provider
                        .default_model
                        .as_ref()
                        .and_then(|id| provider.models.iter().find(|model| &model.id == id))
                })
                .or_else(|| provider.models.first())
                .cloned()
                .unwrap_or_else(|| ModelInfo {
                    id: provider.default_model.clone().unwrap_or_default(),
                    ..ModelInfo::default()
                });
            Some((provider, model))
        })
    }

    /// Fold one event of the running turn into the conversation.
    fn apply(self, app: App, event: AiEvent) {
        let part_of = |call: &str| {
            self.messages.with_untracked(|messages| {
                messages.iter().rev().find_map(|message| {
                    message
                        .parts
                        .with_untracked(|parts| {
                            parts.iter().any(|part| matches!(part, AiPart::ToolCall { call_id, .. } if call_id == call))
                        })
                        .then_some(message.parts)
                })
            })
        };
        let parts_of = |id: &str| {
            self.messages.with_untracked(|messages| {
                messages
                    .iter()
                    .rev()
                    .find(|message| message.id == id)
                    .map(|message| message.parts)
            })
        };
        match event {
            AiEvent::UserMessage { message } => {
                let message = self.message(message);
                self.messages.update(|messages| messages.push(message));
                self.busy.set(true);
                self.interrupted.set(false);
            }
            AiEvent::MessageStarted { message_id, model } => {
                let message = self.message(AiMessage {
                    id: message_id,
                    role: AiRole::Assistant,
                    parts: Vec::new(),
                    created_ms: 0,
                    model: Some(model),
                    usage: None,
                    error: None,
                    automatic: false,
                });
                self.messages.update(|messages| messages.push(message));
                self.busy.set(true);
            }
            AiEvent::TextDelta { message_id, text } => {
                if let Some(parts) = parts_of(&message_id) {
                    parts.update(|parts| match parts.last_mut() {
                        Some(AiPart::Text { text: existing }) => existing.push_str(&text),
                        _ => parts.push(AiPart::Text { text }),
                    });
                }
            }
            AiEvent::ReasoningDelta { message_id, text } => {
                if let Some(parts) = parts_of(&message_id) {
                    parts.update(|parts| match parts.last_mut() {
                        Some(AiPart::Reasoning { text: existing }) => existing.push_str(&text),
                        _ => parts.push(AiPart::Reasoning { text }),
                    });
                }
            }
            AiEvent::ToolCallStarted {
                message_id,
                call_id,
                name,
            } => {
                if let Some(parts) = parts_of(&message_id) {
                    parts.update(|parts| {
                        parts.push(AiPart::ToolCall {
                            call_id,
                            summary: name.replace('_', " "),
                            name,
                            args: String::new(),
                            status: ToolStatus::Pending,
                            result: None,
                        });
                    });
                }
            }
            AiEvent::ToolCall {
                message_id,
                call_id,
                name,
                args,
                summary,
                status,
            } => {
                if let Some(parts) = parts_of(&message_id) {
                    parts.update(|parts| {
                        let call = AiPart::ToolCall { call_id: call_id.clone(), name, args, summary, status, result: None };
                        match parts.iter_mut().find(|part| matches!(part, AiPart::ToolCall { call_id: id, .. } if *id == call_id)) {
                            Some(existing) => *existing = call,
                            None => parts.push(call),
                        }
                    });
                }
            }
            AiEvent::ToolStatus {
                call_id,
                status: new_status,
            } => {
                if let Some(parts) = part_of(&call_id) {
                    parts.update(|parts| {
                        for part in parts {
                            if let AiPart::ToolCall {
                                call_id: id,
                                status,
                                ..
                            } = part
                                && *id == call_id
                            {
                                *status = new_status;
                            }
                        }
                    });
                }
                if new_status == ToolStatus::AwaitingApproval {
                    app.reveal_panel(protocol::settings::PanelId::Assistant);
                }
            }
            AiEvent::ToolResult {
                call_id,
                status: new_status,
                result: new_result,
            } => {
                if let Some(parts) = part_of(&call_id) {
                    parts.update(|parts| {
                        for part in parts {
                            if let AiPart::ToolCall {
                                call_id: id,
                                status,
                                result,
                                ..
                            } = part
                                && *id == call_id
                            {
                                *status = new_status;
                                *result = Some(new_result.clone());
                            }
                        }
                    });
                }
            }
            AiEvent::Compaction {
                message_id,
                compaction,
            } => {
                if let Some(parts) = parts_of(&message_id) {
                    parts.update(|parts| {
                        let known = parts.iter_mut().find_map(|part| match part {
                            AiPart::Compaction { compaction: known }
                                if known.id == compaction.id =>
                            {
                                Some(known)
                            }
                            _ => None,
                        });
                        match known {
                            Some(known) => *known = compaction,
                            None => parts.push(AiPart::Compaction { compaction }),
                        }
                    });
                }
            }
            AiEvent::MessageFinished { message_id, usage } => {
                if let Some(usage) = usage {
                    self.usage.update(|total| total.add(usage));
                }
                // A round that said nothing leaves no bubble behind.
                self.messages.update(|messages| {
                    messages.retain(|message| {
                        message.id != message_id
                            || !message.parts.with_untracked(Vec::is_empty)
                            || message.error.with_untracked(Option::is_some)
                    });
                });
            }
            AiEvent::TitleChanged { title } => {
                self.title.set(title);
                self.load_sessions();
            }
            AiEvent::Checkpoints { checkpoints } => self.checkpoints.set(checkpoints),
            AiEvent::MessagesRemoved { message_ids } => {
                self.messages.update(|messages| {
                    messages.retain(|message| !message_ids.contains(&message.id))
                });
            }
            AiEvent::Goal { goal } => self.goal.set(goal),
            AiEvent::Queue { queued } => self.queued.set(queued),
            AiEvent::Choices { call_id, choices } => {
                self.choices.update(|known| {
                    known.insert(call_id, choices);
                });
                app.reveal_panel(protocol::settings::PanelId::Assistant);
            }
            AiEvent::TurnFinished {
                reason,
                error,
                next,
            } => {
                // With another turn at its heels the assistant is not idle:
                // a message that waited, or more work on the goal.
                self.busy.set(next);
                if let Some(error) = error {
                    let last = self.messages.with_untracked(|messages| {
                        messages
                            .last()
                            .filter(|message| message.role == AiRole::Assistant)
                            .cloned()
                    });
                    match last {
                        Some(message) => message.error.set(Some(error)),
                        None => {
                            let message = self.message(AiMessage {
                                id: format!("error-{}", app.next_id()),
                                role: AiRole::Assistant,
                                parts: Vec::new(),
                                created_ms: 0,
                                model: None,
                                usage: None,
                                error: Some(error),
                                automatic: false,
                            });
                            self.messages.update(|messages| messages.push(message));
                        }
                    }
                } else if reason == StopReason::Length {
                    app.toast(Toast::info(
                        "The answer was cut off at the model's output limit. Ask it to continue.",
                    ));
                }
                self.load_sessions();
            }
        }
    }
}
