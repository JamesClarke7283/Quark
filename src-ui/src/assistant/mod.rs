// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! The assistant's interface: the chat panel and the Providers page. All
//! of the assistant's logic lives in the backend's `quark-ai` crate; this
//! module shows what it reports and passes on what the user asks for.

mod chat;
mod providers;

use std::collections::{HashMap, HashSet};

use leptos::prelude::*;
use quark_protocol::{
    ai::{
        AiEvent, AiEventEnvelope, AiMessage, AiPart, AiRole, AiSession, AiSessionSummary,
        ModelInfo, OAuthProgress, ProviderConfig, StopReason, TokenUsage, ToolStatus,
    },
    events,
};
use quark_ui_kit::{ipc, prelude::*, util::spawn};

pub use chat::AssistantPanel;
pub use providers::ProvidersPage;

/// One message of the conversation on show. Its parts are a signal of
/// their own, so that a streaming answer redraws only itself.
#[derive(Clone)]
pub struct Message {
    pub id: String,
    pub role: AiRole,
    pub parts: RwSignal<Vec<AiPart>>,
    pub error: RwSignal<Option<String>>,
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
    pub busy: RwSignal<bool>,
    pub draft: RwSignal<String>,
    /// Whether the next message takes the file being edited along.
    pub with_file: RwSignal<bool>,
    pub oauth: RwSignal<Option<OAuthProgress>>,
    /// Per-tool-call open/closed preference so streaming updates never
    /// collapse a card the user expanded.
    pub tool_open: RwSignal<HashMap<String, bool>>,
    /// Reasoning blocks the user expanded, keyed by `(message_id, part_index)`.
    pub reasoning_open: RwSignal<HashSet<(String, usize)>>,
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
            busy: RwSignal::new(false),
            draft: RwSignal::new(String::new()),
            with_file: RwSignal::new(false),
            oauth: RwSignal::new(None),
            tool_open: RwSignal::new(HashMap::new()),
            reasoning_open: RwSignal::new(HashSet::new()),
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
        ipc::on::<serde_json::Value>(events::AI_PROVIDERS_CHANGED, move |_| {
            assistant.load_providers()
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
        });
        assistant
    }

    pub fn load_providers(self) {
        spawn(async move {
            match api::ai_providers().await {
                Ok(providers) => self.providers.set(providers),
                Err(error) => log::warn!("Could not list the providers: {error}"),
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
                self.messages.set(messages);
            }
            None => {
                self.session_id.set(None);
                self.title.set(String::new());
                self.usage.set(TokenUsage::default());
                self.messages.set(Vec::new());
            }
        }
        self.tool_open.set(HashMap::new());
        self.reasoning_open.set(HashSet::new());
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
            AiEvent::TurnFinished { reason, error } => {
                self.busy.set(false);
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
