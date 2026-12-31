// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! One turn of a conversation with an agent: the message is handed over,
//! and what the agent does until it answers is told as the events every
//! conversation is made of.
//!
//! The agent decides in its own harness when to ask before it acts; which
//! of its modes it works in follows what the user allows ([`wanted_mode`]).
//! What it still asks is answered by the approval policy where that says
//! yes, and put to the user otherwise, with the answers the agent offers.

use std::{collections::HashMap, path::PathBuf, sync::Arc, time::Duration};

use agent_client_protocol::{
    Responder,
    schema::MaybeUndefined,
    util::MatchDispatch,
    v1::{
        SessionMessage,
        schema::{
            CancelNotification, CompactionStatus, CompactionUpdate, ContentBlock, PlanEntry,
            PlanUpdateContent, PromptResponse, ReadTextFileRequest, ReadTextFileResponse,
            RequestPermissionOutcome, RequestPermissionRequest, RequestPermissionResponse,
            SelectedPermissionOutcome, SessionConfigOptionCategory, SessionConfigValueId,
            SessionNotification, SessionUpdate, SetSessionConfigOptionRequest,
            SetSessionModeRequest, TextContent, ToolCallContent, ToolCallLocation, ToolCallStatus,
            ToolCallUpdateFields, ToolKind, WriteTextFileRequest, WriteTextFileResponse,
        },
    },
};
use futures::{StreamExt, stream::FuturesUnordered};
use quark_protocol::{
    Error, Result,
    ai::{
        AGENT_CLAUDE, AGENT_PLAN_TOOL, AiChoice, AiCommand, AiCompaction, AiEvent, AiMessage,
        AiMode, AiPart, AiRole, AiSendRequest, ApprovalPolicy, ChoiceKind, CompactionState,
        StopReason, ToolResult, ToolStatus,
    },
};
use serde_json::Value;
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

use super::{AgentLink, Agents, Connection, Live, OpenError, convert, launch, workplace};
use crate::{
    checkpoints::Journal,
    instructions::{self, AGENTS_FILE, Instructions},
    providers::StoredProvider,
    service::{Inner, Waiting},
    sessions::StoredSession,
    store::{new_id, now_ms},
};

/// Deltas are gathered for this long before they are passed on.
const COALESCE: Duration = Duration::from_millis(30);
/// How often the turn looks whether the user changed what it may do.
const POLICY_CHECK: Duration = Duration::from_millis(400);
/// How long an agent gets to wind down after it was told to stop.
const CANCEL_GRACE: Duration = Duration::from_secs(20);
/// How long an agent gets to change a setting of its session.
const SETTING_TIMEOUT: Duration = Duration::from_secs(30);
/// How much of an earlier conversation an agent that is new to it is told.
const PRIMER_LIMIT: usize = 24_000;
/// How much of a file an agent may read in one go through Quark.
const READ_LIMIT: usize = 4 * 1024 * 1024;

/// What an agent is told when it takes up a conversation it was not part of.
const PRIMER: &str = "[Note from the IDE: this conversation began before your session. What was \
                      said so far follows, oldest first; the user's new message comes after it.]";
/// What an agent is told when its work was cut off by closing Quark.
const RESUME_NOTE: &str = "[Note from the IDE: Quark was closed while you were working on the \
                           last message. Check where things stand and carry on from there.]";

/// How a turn begins.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Begin {
    /// With the message the turn is named after, just recorded.
    Message,
    /// With that message once more: the turn before ended in an error.
    Retry,
    /// Without a message: closing Quark cut the work off.
    Resume,
}

/// The mode of an agent that matches what the user allows it: one of the
/// ids in `offered`, or `None` when the agent has no mode that fits (then
/// it stays as it is, and what it asks is answered by the policy).
pub(crate) fn wanted_mode(
    offered: &[String],
    mode: AiMode,
    policy: ApprovalPolicy,
) -> Option<&str> {
    // The names Claude Code and Codex give their modes first, then what
    // other agents call the same. An agent that has no mode for editing or
    // for doing everything unasked works in its usual one, `default` or
    // `build`, and is answered by the policy: it must not be left in the
    // mode for looking only.
    let candidates: &[&str] = match (mode, policy) {
        (AiMode::Ask, _) => &["plan", "read-only", "readonly", "ask", "chat"],
        (AiMode::Agent, ApprovalPolicy::Ask) => &[
            "default",
            "read-only",
            "ask",
            "manual",
            "supervised",
            "build",
        ],
        (AiMode::Agent, ApprovalPolicy::AutoEdit) => &[
            "acceptEdits",
            "workspace-write",
            "accept-edits",
            "auto-edit",
            "autoEdit",
            "default",
            "build",
        ],
        (AiMode::Agent, ApprovalPolicy::Auto) => &[
            "bypassPermissions",
            "agent-full-access",
            "full-access",
            "danger-full-access",
            "yolo",
            "bypass",
            "default",
            "build",
        ],
    };
    candidates
        .iter()
        .find_map(|candidate| offered.iter().find(|id| id == candidate))
        .map(String::as_str)
}

/// Whether the approval policy answers a request of the agent with yes, so
/// that the user is not asked.
pub(crate) fn allowed_unasked(mode: AiMode, policy: ApprovalPolicy, kind: ToolKind) -> bool {
    match (mode, policy) {
        // Answers only: nothing happens that the user did not say yes to.
        (AiMode::Ask, _) => false,
        (AiMode::Agent, ApprovalPolicy::Auto) => true,
        (AiMode::Agent, ApprovalPolicy::AutoEdit) => {
            matches!(kind, ToolKind::Edit | ToolKind::Delete | ToolKind::Move)
        }
        (AiMode::Agent, ApprovalPolicy::Ask) => false,
    }
}

/// Whether a conversation that took `before` tokens and now takes `now` was
/// made shorter in between. Some agents (Oh My Pi is one) say nothing when
/// they do that, but tell how full the window is: a conversation that filled
/// half of it or more and is suddenly less than half as long was summed up.
pub(crate) fn shrank(before: u64, now: u64, window: u64) -> bool {
    window > 0 && before >= window / 2 && now < before / 2
}

/// Why an agent is not set to work: it acts without asking first, and the
/// user has not said that nothing is to be asked. `None` for an agent that
/// asks, and for one Quark does not know.
fn unasked_problem(
    provider: &StoredProvider,
    mode: AiMode,
    policy: ApprovalPolicy,
) -> Option<String> {
    let agent = launch::known_for(provider)?;
    let allowed = mode == AiMode::Agent && policy == ApprovalPolicy::Auto;
    (!agent.asks && !allowed).then(|| {
        format!(
            "{name} changes files and runs commands without asking first, so Quark lets it work \
             only in agent mode with \"Never ask (YOLO mode)\". Choose both below the message \
             box if that is what you want, or use another agent.",
            name = provider.name
        )
    })
}

/// What is known of one tool call of the agent.
struct Call {
    kind: ToolKind,
    title: String,
    status: ToolCallStatus,
    content: Vec<ToolCallContent>,
    locations: Vec<ToolCallLocation>,
    raw_input: Option<Value>,
    raw_output: Option<Value>,
    /// The user said no to it.
    denied: bool,
    /// It waits for the user's answer.
    waiting: bool,
}

impl Call {
    fn new() -> Self {
        Self {
            kind: ToolKind::Other,
            title: String::new(),
            status: ToolCallStatus::Pending,
            content: Vec::new(),
            locations: Vec::new(),
            raw_input: None,
            raw_output: None,
            denied: false,
            waiting: false,
        }
    }

    /// Take over what an update says. Returns whether the card's heading
    /// (its name, title or arguments) changed.
    fn apply(&mut self, fields: ToolCallUpdateFields) -> bool {
        let mut heading = false;
        if let Some(kind) = fields.kind
            && kind != self.kind
        {
            self.kind = kind;
            heading = true;
        }
        if let Some(title) = fields.title
            && title != self.title
        {
            self.title = title;
            heading = true;
        }
        if let Some(input) = fields.raw_input
            && Some(&input) != self.raw_input.as_ref()
        {
            self.raw_input = Some(input);
            heading = true;
        }
        if let Some(status) = fields.status {
            self.status = status;
        }
        if let Some(content) = fields.content {
            self.content = content;
        }
        if let Some(locations) = fields.locations {
            self.locations = locations;
        }
        if let Some(output) = fields.raw_output {
            self.raw_output = Some(output);
        }
        heading
    }

    fn summary(&self) -> String {
        let title = self.title.trim();
        if !title.is_empty() {
            return title.lines().next().unwrap_or(title).to_owned();
        }
        match self.kind {
            ToolKind::Read => "Read",
            ToolKind::Edit => "Edit",
            ToolKind::Delete => "Delete",
            ToolKind::Move => "Move",
            ToolKind::Search => "Search",
            ToolKind::Execute => "Run a command",
            ToolKind::Think => "Think",
            ToolKind::Fetch => "Fetch",
            ToolKind::SwitchMode => "Switch mode",
            _ => "Use a tool",
        }
        .to_owned()
    }

    fn shown_status(&self) -> ToolStatus {
        if self.denied {
            ToolStatus::Denied
        } else if self.waiting {
            ToolStatus::AwaitingApproval
        } else {
            convert::status(self.status)
        }
    }
}

/// A request of the agent that waits for the user's answer.
struct Asked {
    responder: Responder<RequestPermissionResponse>,
    choices: Vec<AiChoice>,
}

/// What came in for the session.
enum Incoming {
    Update(Box<SessionNotification>),
    Permission(
        Box<RequestPermissionRequest>,
        Responder<RequestPermissionResponse>,
    ),
    Read(ReadTextFileRequest, Responder<ReadTextFileResponse>),
    Write(WriteTextFileRequest, Responder<WriteTextFileResponse>),
}

/// The turn's connection to the conversation it runs in.
struct Turn<'a> {
    inner: &'a Arc<Inner>,
    request: &'a AiSendRequest,
    /// The id of the user message the turn answers.
    id: &'a str,
    provider: &'a StoredProvider,
    cancel: &'a CancellationToken,
    root: PathBuf,
    /// The assistant message everything of this turn goes into.
    message_id: String,
    parts: Vec<AiPart>,
    calls: HashMap<String, Call>,
    /// Text that has not been passed on yet.
    text: String,
    reasoning: String,
    /// The card the agent's plan is shown in, once it has one.
    plan: Option<String>,
    /// The policy the agent's mode was last set for.
    policy: ApprovalPolicy,
    title: Option<String>,
}

fn text_block(text: impl Into<String>) -> ContentBlock {
    ContentBlock::Text(TextContent::new(text))
}

/// The conversation so far, for an agent that was not part of it: what was
/// said, without what was done. The latest is kept when it is too long.
fn primer(stored: &StoredSession, before: &str) -> Option<String> {
    let mut lines: Vec<String> = Vec::new();
    for message in &stored.session.messages {
        if message.id == before {
            break;
        }
        let said: String = message
            .parts
            .iter()
            .filter_map(|part| match part {
                AiPart::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("");
        let said = said.trim();
        if said.is_empty() || message.automatic {
            continue;
        }
        let who = match message.role {
            AiRole::User => "User",
            AiRole::Assistant => "Assistant",
        };
        lines.push(format!("{who}: {said}"));
    }
    if lines.is_empty() {
        return None;
    }
    let mut kept: Vec<String> = Vec::new();
    let mut size = 0;
    for line in lines.into_iter().rev() {
        size += line.len();
        if size > PRIMER_LIMIT && !kept.is_empty() {
            kept.push("(Earlier messages were left out.)".to_owned());
            break;
        }
        kept.push(line);
    }
    kept.reverse();
    Some(format!("{PRIMER}\n\n{}", kept.join("\n\n")))
}

impl Turn<'_> {
    fn agents(&self) -> &Agents {
        &self.inner.agents
    }

    fn emit(&self, event: AiEvent) {
        self.inner.emit_ai(&self.request.session_id, event);
    }

    /// Pass on the text gathered so far.
    fn flush(&mut self) {
        if !self.reasoning.is_empty() {
            let text = std::mem::take(&mut self.reasoning);
            self.emit(AiEvent::ReasoningDelta {
                message_id: self.message_id.clone(),
                text,
            });
        }
        if !self.text.is_empty() {
            let text = std::mem::take(&mut self.text);
            self.emit(AiEvent::TextDelta {
                message_id: self.message_id.clone(),
                text,
            });
        }
    }

    fn say(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        // Keep the order in which thinking and answer alternate.
        if !self.reasoning.is_empty() {
            self.flush();
        }
        match self.parts.last_mut() {
            Some(AiPart::Text { text: existing }) => existing.push_str(text),
            _ => self.parts.push(AiPart::Text {
                text: text.to_owned(),
            }),
        }
        self.text.push_str(text);
    }

    fn think(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        if !self.text.is_empty() {
            self.flush();
        }
        match self.parts.last_mut() {
            Some(AiPart::Reasoning { text: existing }) => existing.push_str(text),
            _ => self.parts.push(AiPart::Reasoning {
                text: text.to_owned(),
            }),
        }
        self.reasoning.push_str(text);
    }

    /// Write the turn's message into the stored conversation as it stands.
    fn persist(&self, error: Option<String>) {
        if self.parts.is_empty() && error.is_none() {
            return;
        }
        let message = AiMessage {
            id: self.message_id.clone(),
            role: AiRole::Assistant,
            parts: self.parts.clone(),
            created_ms: now_ms(),
            model: Some(self.request.model.clone()),
            usage: None,
            error,
            automatic: false,
        };
        let saved = self
            .inner
            .sessions
            .update(&self.request.session_id, |stored| {
                match stored
                    .session
                    .messages
                    .iter_mut()
                    .find(|known| known.id == message.id)
                {
                    Some(known) => {
                        known.parts = message.parts;
                        known.error = message.error;
                    }
                    None => stored.session.messages.push(message),
                }
            });
        if let Err(error) = saved {
            log::error!("the conversation could not be saved: {}", error.message);
        }
    }

    fn part_mut(&mut self, call_id: &str) -> Option<&mut AiPart> {
        self.parts
            .iter_mut()
            .find(|part| matches!(part, AiPart::ToolCall { call_id: id, .. } if id == call_id))
    }

    /// Show a card for a call, or bring the one it has up to date: its
    /// heading when `heading` says that changed, and what it produced.
    fn show_call(&mut self, call_id: &str, heading: bool) {
        let Some(call) = self.calls.get(call_id) else {
            return;
        };
        let name = convert::tool_name(call.kind);
        let summary = call.summary();
        let args = convert::arguments(call.raw_input.as_ref());
        let status = call.shown_status();
        let produced = convert::result(
            call.status != ToolCallStatus::Failed && !call.denied,
            &call.content,
            &call.locations,
            call.raw_output.as_ref(),
            Some(&self.root),
        );
        let has_result = !produced.output.is_empty()
            || produced.diff.is_some()
            || !produced.paths.is_empty()
            || status.is_final();
        let result = has_result.then_some(produced);
        let known = self.part_mut(call_id).is_some();
        self.flush();
        if !known || heading {
            self.emit(AiEvent::ToolCall {
                message_id: self.message_id.clone(),
                call_id: call_id.to_owned(),
                name: name.clone(),
                args: args.clone(),
                summary: summary.clone(),
                status,
            });
        }
        match &result {
            // The heading just sent took the result off the card.
            Some(result) => self.emit(AiEvent::ToolResult {
                call_id: call_id.to_owned(),
                status,
                result: result.clone(),
            }),
            None if known && !heading => self.emit(AiEvent::ToolStatus {
                call_id: call_id.to_owned(),
                status,
            }),
            None => {}
        }
        let part = AiPart::ToolCall {
            call_id: call_id.to_owned(),
            name,
            args,
            summary,
            status,
            result,
        };
        match self.part_mut(call_id) {
            Some(existing) => *existing = part,
            None => self.parts.push(part),
        }
    }

    /// A card of the turn's own: the agent being started, its plan.
    fn show_card(
        &mut self,
        call_id: &str,
        name: &str,
        summary: String,
        status: ToolStatus,
        output: String,
    ) {
        self.flush();
        self.emit(AiEvent::ToolCall {
            message_id: self.message_id.clone(),
            call_id: call_id.to_owned(),
            name: name.to_owned(),
            args: "{}".to_owned(),
            summary: summary.clone(),
            status,
        });
        let result = (!output.is_empty() || status.is_final()).then(|| ToolResult {
            ok: status != ToolStatus::Failed,
            output,
            diff: None,
            paths: Vec::new(),
        });
        if let Some(result) = &result {
            self.emit(AiEvent::ToolResult {
                call_id: call_id.to_owned(),
                status,
                result: result.clone(),
            });
        }
        let part = AiPart::ToolCall {
            call_id: call_id.to_owned(),
            name: name.to_owned(),
            args: "{}".to_owned(),
            summary,
            status,
            result,
        };
        match self.part_mut(call_id) {
            Some(existing) => *existing = part,
            None => self.parts.push(part),
        }
    }

    fn compaction_mut(&mut self, id: &str) -> Option<&mut AiCompaction> {
        self.parts.iter_mut().find_map(|part| match part {
            AiPart::Compaction { compaction } if compaction.id == id => Some(compaction),
            _ => None,
        })
    }

    /// Show where making the conversation shorter stands.
    fn show_compaction(&mut self, compaction: AiCompaction) {
        self.flush();
        self.emit(AiEvent::Compaction {
            message_id: self.message_id.clone(),
            compaction: compaction.clone(),
        });
        match self.compaction_mut(&compaction.id) {
            Some(known) => *known = compaction,
            None => self.parts.push(AiPart::Compaction { compaction }),
        }
        self.persist(None);
    }

    fn compaction_update(&mut self, update: CompactionUpdate) {
        let id = update.compaction_id.0.to_string();
        let mut compaction = self.compaction_mut(&id).cloned().unwrap_or(AiCompaction {
            id,
            ..AiCompaction::default()
        });
        compaction.state = match update.status {
            CompactionStatus::Completed => CompactionState::Done,
            CompactionStatus::Failed => CompactionState::Failed,
            CompactionStatus::Cancelled => CompactionState::Cancelled,
            // A status of the future: it has not said that it is over.
            _ => CompactionState::Running,
        };
        match update.summary {
            MaybeUndefined::Undefined => {}
            MaybeUndefined::Null => compaction.text.clear(),
            MaybeUndefined::Value(blocks) => {
                compaction.text = blocks.iter().map(convert::text_of).collect();
            }
        }
        if let (CompactionState::Failed, MaybeUndefined::Value(error)) =
            (compaction.state, update.error)
        {
            compaction.text = error;
        }
        self.show_compaction(compaction);
    }

    fn show_plan(&mut self, list: String, done: usize, total: usize) {
        let call_id = self
            .plan
            .get_or_insert_with(|| format!("plan-{}", self.message_id))
            .clone();
        let status = if total > 0 && done == total {
            ToolStatus::Done
        } else {
            ToolStatus::Running
        };
        let summary = match total {
            0 => "Plan".to_owned(),
            _ => format!("Plan: {done} of {total} done"),
        };
        self.show_card(
            &call_id,
            AGENT_PLAN_TOOL,
            summary,
            status,
            list.trim_end().to_owned(),
        );
    }

    fn plan_entries(&mut self, entries: &[PlanEntry]) {
        let (list, done, total) = convert::plan(entries);
        self.show_plan(list, done, total);
    }

    /// What the user allows now: they may have changed it since the
    /// message was sent.
    fn policy_now(&self) -> ApprovalPolicy {
        self.inner
            .active
            .lock()
            .get(&self.request.session_id)
            .map_or(self.request.approval, |turn| turn.approval)
    }

    /// Bring the agent's mode in line with what the user allows.
    async fn settle_mode(&mut self, connection: &Connection, live: &mut Live) {
        let policy = self.policy_now();
        self.policy = policy;
        let as_setting = convert::select(&live.options, &SessionConfigOptionCategory::Mode);
        let (offered, current): (Vec<String>, String) = match (&live.modes, &as_setting) {
            (Some(modes), _) => (
                modes
                    .available_modes
                    .iter()
                    .map(|mode| mode.id.0.to_string())
                    .collect(),
                modes.current_mode_id.0.to_string(),
            ),
            (None, Some(setting)) => (
                setting.values.iter().map(|(id, _, _)| id.clone()).collect(),
                setting.current.clone(),
            ),
            (None, None) => return,
        };
        let Some(wanted) = wanted_mode(&offered, self.request.mode, policy) else {
            return;
        };
        if wanted == current {
            return;
        }
        let wanted = wanted.to_owned();
        let changed = if live.modes.is_some() {
            let request = SetSessionModeRequest::new(live.id.clone(), wanted.clone());
            tokio::time::timeout(
                SETTING_TIMEOUT,
                connection.cx.send_request(request).block_task(),
            )
            .await
            .is_ok_and(|answer| answer.is_ok())
        } else if let Some(setting) = &as_setting {
            self.set_option(connection, live, &setting.id, &wanted)
                .await
        } else {
            false
        };
        match (changed, live.modes.as_mut()) {
            (true, Some(modes)) => modes.current_mode_id = wanted.into(),
            (true, None) => {}
            // The agent keeps its mode; what it asks is answered here.
            (false, _) => log::info!(
                "{} did not switch to its mode \"{wanted}\"",
                connection.name
            ),
        }
    }

    /// Set one of the session's settings. Returns whether the agent took it.
    async fn set_option(
        &self,
        connection: &Connection,
        live: &mut Live,
        id: &str,
        value: &str,
    ) -> bool {
        let request = SetSessionConfigOptionRequest::new(
            live.id.clone(),
            id.to_owned(),
            SessionConfigValueId::new(value),
        );
        match tokio::time::timeout(
            SETTING_TIMEOUT,
            connection.cx.send_request(request).block_task(),
        )
        .await
        {
            Ok(Ok(answer)) => {
                live.options = answer.config_options;
                true
            }
            Ok(Err(error)) => {
                log::info!(
                    "{} did not take the setting \"{id}\": {}",
                    connection.name,
                    error.message
                );
                false
            }
            Err(_) => false,
        }
    }

    /// Choose the model and how hard it thinks, as the message asks.
    async fn settle_model(&self, connection: &Connection, live: &mut Live) {
        if let Some(models) = convert::select(&live.options, &SessionConfigOptionCategory::Model)
            && models.offers(&self.request.model)
            && models.current != self.request.model
        {
            self.set_option(connection, live, &models.id, &self.request.model)
                .await;
        }
        // The levels on offer follow the model, so they are read afresh.
        let Some(levels) =
            convert::select(&live.options, &SessionConfigOptionCategory::ThoughtLevel)
        else {
            return;
        };
        // Without a wish of the user's nothing is chosen for the agent: it
        // goes back to its own default where it has a word for that, else to
        // what it had before the user chose anything.
        let wanted = match &self.request.effort {
            Some(effort) => effort.clone(),
            None if levels.offers("default") => "default".to_owned(),
            None => live.level.clone().unwrap_or_default(),
        };
        if levels.offers(&wanted) && levels.current != wanted {
            self.set_option(connection, live, &levels.id, &wanted).await;
        }
    }

    /// Remember the models the agent offers, for the model picker.
    fn remember_models(&self, live: &Live) {
        let models = super::models_of(&live.options);
        match self
            .inner
            .registry
            .set_discovered(&self.provider.id, models)
        {
            Ok(true) => self.inner.providers_changed(),
            Ok(false) => {}
            Err(error) => log::warn!("the model list could not be saved: {}", error.message),
        }
    }

    /// What the agent is sent: what the conversation was so far when the
    /// agent is new to it, then the message and what it brings along.
    fn prompt(&self, stored: &StoredSession, fresh: bool, begin: Begin) -> Vec<ContentBlock> {
        let mut blocks = Vec::new();
        if fresh && let Some(primer) = primer(stored, self.id) {
            blocks.push(text_block(primer));
        }
        if begin == Begin::Resume {
            // A session taken up again knows the message; a new one was
            // just told the conversation, which ends with it.
            if fresh && let Some(text) = self.message_text(stored) {
                blocks.push(text_block(text));
            }
            blocks.push(text_block(RESUME_NOTE));
            return blocks;
        }
        if let Some(text) = self.message_text(stored) {
            blocks.push(text_block(text));
        }
        if let Some(context) = stored
            .context
            .get(self.id)
            .filter(|context| !context.is_empty())
        {
            blocks.push(text_block(context.clone()));
        }
        if blocks.is_empty() {
            blocks.push(text_block(self.request.text.clone()));
        }
        blocks
    }

    /// The words of the message the turn answers.
    fn message_text(&self, stored: &StoredSession) -> Option<String> {
        let message = stored
            .session
            .messages
            .iter()
            .find(|message| message.id == self.id)?;
        let text: String = message
            .parts
            .iter()
            .filter_map(|part| match part {
                AiPart::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("");
        (!text.trim().is_empty()).then_some(text)
    }

    fn journal(&self) -> Journal {
        Journal {
            inner: Arc::clone(self.inner),
            session: self.request.session_id.clone(),
            turn: self.id.to_owned(),
        }
    }

    /// The agent reads a file through Quark: what is in the editor wins
    /// over what is on disk.
    async fn read_file(
        &self,
        request: &ReadTextFileRequest,
    ) -> std::result::Result<String, String> {
        let path = request.path.as_path();
        if !path.is_absolute() {
            return Err("The path has to be absolute.".to_owned());
        }
        let text = match self.inner.host.open_document_text(path).await {
            Some(text) => text,
            None => {
                let bytes = tokio::fs::read(path)
                    .await
                    .map_err(|error| format!("{} could not be read: {error}.", path.display()))?;
                if bytes.len() > READ_LIMIT {
                    return Err(format!("{} is too large to read whole.", path.display()));
                }
                if bytes.iter().take(8192).any(|byte| *byte == 0) {
                    return Err(format!("{} is not a text file.", path.display()));
                }
                String::from_utf8_lossy(&bytes).into_owned()
            }
        };
        if request.line.is_none() && request.limit.is_none() {
            return Ok(text);
        }
        // Lines are counted from one.
        let skip = request
            .line
            .map_or(0, |line| line.saturating_sub(1) as usize);
        let take = request.limit.map_or(usize::MAX, |limit| limit as usize);
        Ok(text
            .split_inclusive('\n')
            .skip(skip)
            .take(take)
            .collect::<String>())
    }

    /// The agent writes a file through Quark: what was there is kept, so
    /// that the turn's changes can be undone, and editors are told.
    async fn write_file(&self, request: &WriteTextFileRequest) -> std::result::Result<(), String> {
        let path = request.path.as_path();
        if !path.is_absolute() {
            return Err("The path has to be absolute.".to_owned());
        }
        self.journal().keep(path, path).await;
        if let Some(parent) = path.parent() {
            tokio::fs::create_dir_all(parent)
                .await
                .map_err(|error| format!("{} could not be created: {error}.", parent.display()))?;
        }
        tokio::fs::write(path, request.content.as_bytes())
            .await
            .map_err(|error| format!("{} could not be written: {error}.", path.display()))?;
        self.inner.host.files_changed(&[path.to_owned()]).await;
        Ok(())
    }

    /// Fold one update of the agent into the conversation.
    async fn update(&mut self, connection: &Connection, live: &mut Live, update: SessionUpdate) {
        match update {
            SessionUpdate::AgentMessageChunk(chunk) => self.say(&convert::text_of(&chunk.content)),
            SessionUpdate::AgentThoughtChunk(chunk) => {
                self.think(&convert::text_of(&chunk.content))
            }
            SessionUpdate::ToolCall(call) => {
                let id = call.tool_call_id.0.to_string();
                let known = self.calls.entry(id.clone()).or_insert_with(Call::new);
                known.kind = call.kind;
                known.title = call.title;
                known.status = call.status;
                known.content = call.content;
                known.locations = call.locations;
                known.raw_input = call.raw_input;
                known.raw_output = call.raw_output;
                self.show_call(&id, true);
                self.persist(None);
            }
            SessionUpdate::ToolCallUpdate(update) => {
                let id = update.tool_call_id.0.to_string();
                let call = self.calls.entry(id.clone()).or_insert_with(Call::new);
                let before = call.status;
                let heading = call.apply(update.fields);
                let (status, kind) = (call.status, call.kind);
                self.show_call(&id, heading);
                let ended = matches!(status, ToolCallStatus::Completed | ToolCallStatus::Failed);
                if ended && before != status {
                    self.persist(None);
                    // Editors that show a file the agent changed load it again.
                    let changes =
                        matches!(kind, ToolKind::Edit | ToolKind::Delete | ToolKind::Move);
                    if changes && status == ToolCallStatus::Completed {
                        let paths = self.paths_of(&id);
                        if !paths.is_empty() {
                            self.inner.host.files_changed(&paths).await;
                        }
                    }
                }
            }
            SessionUpdate::Plan(plan) => self.plan_entries(&plan.entries),
            SessionUpdate::PlanUpdate(update) => match update.plan {
                PlanUpdateContent::Items(items) => self.plan_entries(&items.entries),
                PlanUpdateContent::Markdown(text) => self.show_plan(text.content, 0, 0),
                _ => {}
            },
            SessionUpdate::PlanRemoved(_) => {
                if let Some(call_id) = self.plan.take() {
                    self.finish_card(&call_id);
                }
            }
            SessionUpdate::AvailableCommandsUpdate(update) => {
                let commands = update
                    .available_commands
                    .into_iter()
                    .map(|command| AiCommand {
                        name: command.name.trim_start_matches('/').to_owned(),
                        description: command.description,
                        hint: command
                            .input
                            .map(|input| {
                                match input {
                            agent_client_protocol::v1::schema::AvailableCommandInput::Unstructured(
                                input,
                            ) => input.hint,
                            _ => String::new(),
                        }
                            })
                            .filter(|hint| !hint.is_empty()),
                    })
                    .collect();
                self.agents().set_commands(&self.provider.id, commands);
            }
            SessionUpdate::CurrentModeUpdate(update) => {
                if let Some(modes) = live.modes.as_mut() {
                    modes.current_mode_id = update.current_mode_id;
                }
            }
            SessionUpdate::ConfigOptionUpdate(update) => {
                live.options = update.config_options;
                self.remember_models(live);
            }
            SessionUpdate::SessionInfoUpdate(update) => {
                if let Some(title) = update.title.take().filter(|title| !title.trim().is_empty()) {
                    self.title = Some(title);
                }
            }
            SessionUpdate::CompactionUpdate(update) => {
                live.tells_compaction = true;
                self.compaction_update(update);
            }
            SessionUpdate::CompactionSummaryChunk(chunk) => {
                let text = convert::text_of(&chunk.content);
                if let Some(compaction) = self.compaction_mut(&chunk.compaction_id.0) {
                    compaction.text.push_str(&text);
                    // While it goes on the summary is only gathered: it is
                    // shown once it is complete.
                    if compaction.state != CompactionState::Running {
                        let compaction = compaction.clone();
                        self.show_compaction(compaction);
                    }
                }
            }
            // Nothing at all is not a length: it was not counted yet.
            SessionUpdate::UsageUpdate(usage) if usage.used > 0 => {
                let before = live.used.replace(usage.used);
                if !live.tells_compaction
                    && before.is_some_and(|before| shrank(before, usage.used, usage.size))
                {
                    self.show_compaction(AiCompaction {
                        id: new_id("compaction"),
                        ..AiCompaction::default()
                    });
                }
            }
            SessionUpdate::Notice(notice) => {
                // What the harness has to tell the user is part of what was said.
                let mut told = format!("\n\n> **{}**", notice.title.trim());
                if let Some(description) = notice.description.filter(|text| !text.trim().is_empty())
                {
                    told.push_str(&format!(" {}", description.trim().replace('\n', "\n> ")));
                }
                told.push_str("\n\n");
                self.say(&told);
            }
            // What the user said comes back when a session is loaded; the
            // rest is the harness's own business.
            _ => {}
        }
        let _ = connection;
    }

    fn paths_of(&self, call_id: &str) -> Vec<PathBuf> {
        let Some(call) = self.calls.get(call_id) else {
            return Vec::new();
        };
        let mut paths: Vec<PathBuf> = Vec::new();
        let from_content = call.content.iter().filter_map(|content| match content {
            ToolCallContent::Diff(change) => Some(change.path.clone()),
            _ => None,
        });
        for path in from_content.chain(call.locations.iter().map(|location| location.path.clone()))
        {
            if !paths.contains(&path) {
                paths.push(path);
            }
        }
        paths
    }

    /// A card of the turn's own that still says "running" is done.
    fn finish_card(&mut self, call_id: &str) {
        let Some(AiPart::ToolCall { status, result, .. }) = self.part_mut(call_id) else {
            return;
        };
        if status.is_final() {
            return;
        }
        *status = ToolStatus::Done;
        let result = result.get_or_insert_with(|| ToolResult {
            ok: true,
            ..ToolResult::default()
        });
        let result = result.clone();
        self.emit(AiEvent::ToolResult {
            call_id: call_id.to_owned(),
            status: ToolStatus::Done,
            result,
        });
    }

    /// Nothing of the turn goes on: the calls that never said how they
    /// ended are closed, as done or as given up.
    fn close_calls(&mut self, reason: StopReason) {
        if let Some(plan) = self.plan.clone() {
            self.finish_card(&plan);
        }
        let running: Vec<AiCompaction> = self
            .parts
            .iter()
            .filter_map(|part| match part {
                AiPart::Compaction { compaction }
                    if compaction.state == CompactionState::Running =>
                {
                    Some(compaction.clone())
                }
                _ => None,
            })
            .collect();
        for mut compaction in running {
            compaction.state = match reason {
                StopReason::Complete => CompactionState::Done,
                _ => CompactionState::Cancelled,
            };
            self.show_compaction(compaction);
        }
        let open: Vec<String> = self
            .calls
            .iter()
            .filter(|(_, call)| !call.shown_status().is_final())
            .map(|(id, _)| id.clone())
            .collect();
        for id in open {
            if let Some(call) = self.calls.get_mut(&id) {
                call.waiting = false;
                if reason == StopReason::Complete {
                    call.status = ToolCallStatus::Completed;
                } else {
                    call.status = ToolCallStatus::Failed;
                    if call.content.is_empty() && reason == StopReason::Cancelled {
                        call.raw_output = Some(Value::String(
                            "The user cancelled before this finished.".into(),
                        ));
                    }
                }
            }
            self.show_call(&id, false);
        }
    }

    /// The agent asks before it acts.
    fn ask(
        &mut self,
        request: RequestPermissionRequest,
        responder: Responder<RequestPermissionResponse>,
        asked: &mut HashMap<String, Asked>,
        answers: &mut FuturesUnordered<
            futures::future::BoxFuture<'static, (String, Option<String>)>,
        >,
    ) {
        let id = request.tool_call.tool_call_id.0.to_string();
        let call = self.calls.entry(id.clone()).or_insert_with(Call::new);
        let heading = call.apply(request.tool_call.fields);
        let kind = call.kind;
        let choices = convert::choices(&request.options);
        let unasked = allowed_unasked(self.request.mode, self.policy_now(), kind)
            .then(|| {
                convert::choice_of(&choices, &[ChoiceKind::AllowOnce, ChoiceKind::AllowAlways])
            })
            .flatten()
            .map(|choice| choice.id.clone());
        if let Some(choice) = unasked {
            self.show_call(&id, heading);
            answer(responder, Some(choice));
            return;
        }
        let (send, receive) = oneshot::channel::<Option<String>>();
        if let Some(turn) = self.inner.active.lock().get_mut(&self.request.session_id) {
            turn.pending.insert(
                id.clone(),
                Waiting::Choice {
                    choices: choices.clone(),
                    changes: matches!(kind, ToolKind::Edit | ToolKind::Delete | ToolKind::Move),
                    answer: send,
                },
            );
        }
        if let Some(call) = self.calls.get_mut(&id) {
            call.waiting = true;
        }
        self.show_call(&id, heading);
        self.emit(AiEvent::Choices {
            call_id: id.clone(),
            choices: choices.clone(),
        });
        self.persist(None);
        asked.insert(id.clone(), Asked { responder, choices });
        answers.push(Box::pin(async move {
            // A sender that went away without a word: the turn was stopped.
            (id, receive.await.ok().flatten())
        }));
    }

    /// The user answered what the agent asked (`None`: not at all).
    fn answered(&mut self, id: &str, choice: Option<String>, asked: &mut HashMap<String, Asked>) {
        if let Some(turn) = self.inner.active.lock().get_mut(&self.request.session_id) {
            turn.pending.remove(id);
        }
        let Some(Asked { responder, choices }) = asked.remove(id) else {
            return;
        };
        let chosen = choice
            .as_deref()
            .and_then(|choice| choices.iter().find(|known| known.id == choice));
        if let Some(call) = self.calls.get_mut(id) {
            call.waiting = false;
            call.denied = !chosen.is_some_and(|choice| choice.kind.allows());
            if !call.denied {
                call.status = ToolCallStatus::InProgress;
            }
        }
        answer(responder, chosen.map(|choice| choice.id.clone()));
        self.show_call(id, false);
        self.persist(None);
    }

    /// Hand the message to the agent and follow what it does until it
    /// answers. Returns why the turn ended.
    async fn converse(
        &mut self,
        connection: &Arc<Connection>,
        live: &mut Live,
        blocks: Vec<ContentBlock>,
    ) -> (StopReason, Option<String>) {
        if let Err(error) = live.session.send_prompt_blocks(blocks) {
            return (StopReason::Error, Some(error.message));
        }
        let mut asked: HashMap<String, Asked> = HashMap::new();
        let mut answers: FuturesUnordered<
            futures::future::BoxFuture<'static, (String, Option<String>)>,
        > = FuturesUnordered::new();
        let mut tick = tokio::time::interval(COALESCE);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut check = tokio::time::interval(POLICY_CHECK);
        check.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        // Fires when the agent is to stop: because the user says so, or
        // because it does not ask and the user wants to be asked again.
        let halt = self.cancel.child_token();
        let mut refused = None;
        // Set once the agent was told to stop: the moment it is given up on.
        let mut deadline: Option<tokio::time::Instant> = None;
        let ended = loop {
            let stopping = deadline.is_some();
            let give_up = async {
                match deadline {
                    Some(at) => tokio::time::sleep_until(at).await,
                    None => std::future::pending().await,
                }
            };
            tokio::select! {
                biased;
                () = halt.cancelled(), if !stopping => {
                    deadline = Some(tokio::time::Instant::now() + CANCEL_GRACE);
                    let told = live
                        .session
                        .connection()
                        .send_notification(CancelNotification::new(live.id.clone()));
                    if told.is_err() {
                        break Ended::Lost;
                    }
                    // Nobody answers what the agent asked any more.
                    let waiting: Vec<String> = asked.keys().cloned().collect();
                    for id in waiting {
                        self.answered(&id, None, &mut asked);
                    }
                }
                () = give_up => break Ended::Abandoned,
                () = connection.gone() => break Ended::Lost,
                Some((id, choice)) = answers.next(), if !answers.is_empty() => {
                    self.answered(&id, choice, &mut asked);
                }
                message = live.session.read_update() => {
                    let message = match message {
                        Ok(message) => message,
                        Err(_) => break Ended::Lost,
                    };
                    match message {
                        SessionMessage::PromptResponse(response) => break Ended::Answered(response),
                        SessionMessage::Message(dispatch) => {
                            match sort(dispatch).await {
                                Some(Incoming::Update(notification)) => {
                                    self.update(connection, live, notification.update).await;
                                }
                                Some(Incoming::Permission(request, responder)) => {
                                    if stopping {
                                        answer(responder, None);
                                    } else {
                                        self.ask(*request, responder, &mut asked, &mut answers);
                                    }
                                }
                                Some(Incoming::Read(request, responder)) => {
                                    let outcome = match self.read_file(&request).await {
                                        Ok(text) => responder.respond(ReadTextFileResponse::new(text)),
                                        Err(problem) => responder.respond_with_internal_error(problem),
                                    };
                                    drop(outcome);
                                }
                                Some(Incoming::Write(request, responder)) => {
                                    let outcome = match self.write_file(&request).await {
                                        Ok(()) => responder.respond(WriteTextFileResponse::new()),
                                        Err(problem) => responder.respond_with_internal_error(problem),
                                    };
                                    drop(outcome);
                                }
                                None => {}
                            }
                        }
                        _ => {}
                    }
                }
                _ = tick.tick(), if !self.text.is_empty() || !self.reasoning.is_empty() => self.flush(),
                _ = check.tick(), if !stopping => {
                    let policy = self.policy_now();
                    if policy != self.policy {
                        self.settle_mode(connection, live).await;
                        refused = unasked_problem(self.provider, self.request.mode, policy);
                        if refused.is_some() {
                            halt.cancel();
                        }
                    }
                }
            }
        };
        // Whatever still waited for an answer gets none.
        let waiting: Vec<String> = asked.keys().cloned().collect();
        for id in waiting {
            self.answered(&id, None, &mut asked);
        }
        self.flush();
        if refused.is_some() && !self.cancel.is_cancelled() {
            return (StopReason::Error, refused);
        }
        match ended {
            Ended::Answered(Ok(response)) => {
                convert::stop_reason(response.stop_reason, &connection.name)
            }
            Ended::Answered(Err(error)) => {
                if self.cancel.is_cancelled()
                    || error.code == agent_client_protocol::ErrorCode::REQUEST_CANCELLED
                {
                    (StopReason::Cancelled, None)
                } else if agent_client_protocol::is_incoming_transport_closed(&error)
                    || agent_client_protocol::is_connection_terminated(&error)
                {
                    (StopReason::Error, Some(connection.obituary()))
                } else if error.code == agent_client_protocol::ErrorCode::AUTH_REQUIRED {
                    (StopReason::Error, Some(sign_in(self.provider, connection)))
                } else {
                    (
                        StopReason::Error,
                        Some(format!(
                            "{} could not go on: {}",
                            connection.name, error.message
                        )),
                    )
                }
            }
            Ended::Abandoned => (StopReason::Cancelled, None),
            Ended::Lost if self.cancel.is_cancelled() => (StopReason::Cancelled, None),
            Ended::Lost => (StopReason::Error, Some(connection.obituary())),
        }
    }

    /// The project's `AGENTS.md`, for an agent whose harness does not read
    /// it by itself and takes instructions from the client.
    fn handed_over(&self, connection: &Connection) -> Option<String> {
        connection
            .info
            .agent_capabilities
            .session_capabilities
            .system_prompt
            .as_ref()?;
        match launch::known_for(self.provider) {
            Some(agent) if agent.reads_agents_md => return None,
            // A `CLAUDE.md` that names the file brings it along already.
            Some(agent)
                if agent.id == AGENT_CLAUDE
                    && instructions::claude_file_covers_agents(&self.root) =>
            {
                return None;
            }
            _ => {}
        }
        let project = self.inner.project.of(&self.root);
        // Only what the convention names: another file at the root is the
        // harness's own to read.
        let agents = Instructions {
            root: project.root.filter(|(name, _)| name == AGENTS_FILE),
            nested: project.nested,
        };
        (!agents.is_empty()).then(|| {
            format!(
                "The project you work on keeps its instructions for coding agents in AGENTS.md \
                 files. Quark, the IDE you were started from, passes them on to you:\n{}",
                agents.section()
            )
        })
    }

    /// The whole turn. Returns why it ended.
    async fn run(&mut self, begin: Begin) -> (StopReason, Option<String>) {
        self.emit(AiEvent::MessageStarted {
            message_id: self.message_id.clone(),
            model: self.request.model.clone(),
        });
        if let Some(problem) = unasked_problem(self.provider, self.request.mode, self.policy_now())
        {
            return (StopReason::Error, Some(problem));
        }
        let agents = Arc::clone(&self.inner.agents);
        // An agent that has to be started first says so: fetching its
        // adapter can take a while the first time.
        let start_card =
            (!agents.is_running(self.provider)).then(|| format!("start-{}", self.message_id));
        if let Some(card) = &start_card {
            self.show_card(
                card,
                "agent_start",
                format!("Starting {}", self.provider.name),
                ToolStatus::Running,
                String::new(),
            );
        }
        let connection = match agents
            .connect(self.provider, &self.root, &self.inner.runtime, self.cancel)
            .await
        {
            Ok(connection) => connection,
            Err(problem) => {
                if let Some(card) = &start_card {
                    self.show_card(
                        card,
                        "agent_start",
                        format!("Starting {}", self.provider.name),
                        ToolStatus::Failed,
                        String::new(),
                    );
                }
                return match problem.is_empty() {
                    true => (StopReason::Cancelled, None),
                    false => (StopReason::Error, Some(problem)),
                };
            }
        };
        if let Some(card) = &start_card {
            let told = match &connection.info.agent_info {
                Some(info) => format!(
                    "{} {}, started with `{}`.",
                    info.title.as_deref().unwrap_or(&info.name),
                    info.version,
                    connection.command
                ),
                None => format!("Started with `{}`.", connection.command),
            };
            self.show_card(
                card,
                "agent_start",
                format!("Started {}", self.provider.name),
                ToolStatus::Done,
                told,
            );
        }
        let stored = match self.inner.sessions.get(&self.request.session_id) {
            Ok(stored) => stored,
            Err(error) => return (StopReason::Error, Some(error.message)),
        };
        let link = stored
            .agent
            .as_ref()
            .filter(|link| link.provider_id == self.provider.id);
        let handed_over = self.handed_over(&connection);
        let opened = tokio::select! {
            opened = agents.open(
                &connection,
                &self.request.session_id,
                link,
                &self.root,
                handed_over.as_deref(),
            ) => opened,
            () = self.cancel.cancelled() => return (StopReason::Cancelled, None),
        };
        let (mut live, fresh) = match opened {
            Ok(opened) => opened,
            Err(OpenError::SignIn) => {
                return (StopReason::Error, Some(sign_in(self.provider, &connection)));
            }
            Err(OpenError::Other(problem)) => {
                return (
                    StopReason::Error,
                    Some(format!(
                        "{} could not open a session: {problem}",
                        connection.name
                    )),
                );
            }
        };
        let link = AgentLink {
            provider_id: self.provider.id.clone(),
            session_id: live.id.clone(),
        };
        if stored.agent.as_ref() != Some(&link) {
            let saved = self
                .inner
                .sessions
                .update(&self.request.session_id, |stored| stored.agent = Some(link));
            if let Err(error) = saved {
                log::warn!("the conversation could not be saved: {}", error.message);
            }
        }
        self.settle_mode(&connection, &mut live).await;
        self.settle_model(&connection, &mut live).await;
        self.remember_models(&live);
        let blocks = self.prompt(&stored, fresh, begin);
        let (reason, error) = self.converse(&connection, &mut live, blocks).await;
        self.close_calls(reason);
        // An agent that was given up on is in a state nobody knows: its
        // session is opened afresh the next time.
        if reason == StopReason::Cancelled && self.cancel.is_cancelled() && connection.is_gone() {
            drop(live);
        } else {
            agents.keep(&self.request.session_id, &connection, live);
        }
        (reason, error)
    }
}

/// How following the agent ended.
enum Ended {
    /// It answered the prompt.
    Answered(std::result::Result<PromptResponse, agent_client_protocol::Error>),
    /// It was told to stop and did not say that it had.
    Abandoned,
    /// The connection is gone.
    Lost,
}

/// Answer a request of the agent: with the chosen answer, or with none.
fn answer(responder: Responder<RequestPermissionResponse>, choice: Option<String>) {
    let outcome = match choice {
        Some(id) => RequestPermissionOutcome::Selected(SelectedPermissionOutcome::new(id)),
        None => RequestPermissionOutcome::Cancelled,
    };
    // The agent may be gone in this very moment.
    let _ = responder.respond(RequestPermissionResponse::new(outcome));
}

/// Tell what kind of message came in for the session. What Quark has no
/// answer to is refused, as the protocol asks.
async fn sort(dispatch: agent_client_protocol::v1::Dispatch) -> Option<Incoming> {
    let mut incoming = None;
    let matcher = MatchDispatch::new(dispatch.into_raw());
    let matcher = matcher
        .if_notification(async |notification: SessionNotification| {
            incoming = Some(Incoming::Update(Box::new(notification)));
            Ok(())
        })
        .await;
    let matcher = matcher
        .if_request(async |request: RequestPermissionRequest, responder| {
            incoming = Some(Incoming::Permission(Box::new(request), responder));
            Ok(())
        })
        .await;
    let matcher = matcher
        .if_request(async |request: ReadTextFileRequest, responder| {
            incoming = Some(Incoming::Read(request, responder));
            Ok(())
        })
        .await;
    let matcher = matcher
        .if_request(async |request: WriteTextFileRequest, responder| {
            incoming = Some(Incoming::Write(request, responder));
            Ok(())
        })
        .await;
    if let Err(error) = matcher.otherwise_ignore() {
        log::debug!(
            "a message of the agent could not be read: {}",
            error.message
        );
    }
    incoming
}

/// What to tell a user whose agent wants them to sign in.
fn sign_in(provider: &StoredProvider, connection: &Connection) -> String {
    let how = match launch::known_for(provider) {
        Some(agent) => agent.sign_in.to_owned(),
        None => {
            let methods: Vec<String> = connection
                .info
                .auth_methods
                .iter()
                .map(|method| method.name().to_owned())
                .collect();
            match methods.is_empty() {
                true => "Sign in with the agent's own program.".to_owned(),
                false => format!(
                    "Sign in with the agent's own program ({}).",
                    methods.join(", ")
                ),
            }
        }
    };
    format!(
        "{} is not signed in. {how} Then send the message again.",
        connection.name
    )
}

/// Run a turn with an agent to its end. Returns why it ended, and the
/// title the agent gave the conversation, when it gave one.
pub(crate) async fn run(
    inner: &Arc<Inner>,
    request: &AiSendRequest,
    id: &str,
    provider: &StoredProvider,
    cancel: &CancellationToken,
    begin: Begin,
) -> (StopReason, Option<String>, Option<String>) {
    let root = match workplace(inner.host.workspace_root(), &provider.name) {
        Ok(root) => root,
        Err(problem) => return (StopReason::Error, Some(problem), None),
    };
    let mut turn = Turn {
        inner,
        request,
        id,
        provider,
        cancel,
        root,
        message_id: new_id("m"),
        parts: Vec::new(),
        calls: HashMap::new(),
        text: String::new(),
        reasoning: String::new(),
        plan: None,
        policy: request.approval,
        title: None,
    };
    let (reason, error) = turn.run(begin).await;
    turn.flush();
    turn.persist(error.clone());
    turn.emit(AiEvent::MessageFinished {
        message_id: turn.message_id.clone(),
        usage: None,
    });
    (reason, error, turn.title)
}

/// Put one question to an agent and return what it answers, without
/// letting it act: for errands such as writing a commit message. The
/// session is the errand's own and is closed after it.
pub(crate) async fn one_shot(
    inner: &Arc<Inner>,
    provider: &StoredProvider,
    model: &str,
    question: String,
    cancel: &CancellationToken,
) -> Result<String> {
    if launch::known_for(provider).is_some_and(|agent| !agent.asks) {
        return Err(Error::invalid(format!(
            "{} acts without asking first, so it is not used for this. Choose another model.",
            provider.name
        )));
    }
    let root = workplace(inner.host.workspace_root(), &provider.name).map_err(Error::invalid)?;
    let agents = &inner.agents;
    let connection = agents
        .connect(provider, &root, &inner.runtime, cancel)
        .await
        .map_err(|problem| match problem.is_empty() {
            true => Error::cancelled(),
            false => Error::other(problem),
        })?;
    let errand = new_id("errand");
    let (mut live, _) = match agents.open(&connection, &errand, None, &root, None).await {
        Ok(opened) => opened,
        Err(OpenError::SignIn) => return Err(Error::other(sign_in(provider, &connection))),
        Err(OpenError::Other(problem)) => {
            return Err(Error::other(format!(
                "{} could not open a session: {problem}",
                connection.name
            )));
        }
    };
    // Looking only: the mode in which the agent changes nothing.
    let request = AiSendRequest {
        session_id: errand,
        text: String::new(),
        attachments: Vec::new(),
        provider_id: provider.id.clone(),
        model: model.to_owned(),
        mode: AiMode::Ask,
        approval: ApprovalPolicy::Ask,
        effort: None,
        active_file: None,
    };
    let mut turn = Turn {
        inner,
        request: &request,
        id: "",
        provider,
        cancel,
        root,
        message_id: String::new(),
        parts: Vec::new(),
        calls: HashMap::new(),
        text: String::new(),
        reasoning: String::new(),
        plan: None,
        policy: ApprovalPolicy::Ask,
        title: None,
    };
    turn.settle_mode(&connection, &mut live).await;
    turn.settle_model(&connection, &mut live).await;
    let outcome = quiet(&connection, &mut live, question, cancel).await;
    Agents::close(&connection, live);
    outcome
}

/// Follow an agent's answer to one question, saying no to whatever it asks
/// to do. Nothing of it is told to the interface.
async fn quiet(
    connection: &Arc<Connection>,
    live: &mut Live,
    question: String,
    cancel: &CancellationToken,
) -> Result<String> {
    live.session
        .send_prompt_blocks(vec![text_block(question)])
        .map_err(|error| Error::other(error.message))?;
    let mut said = String::new();
    loop {
        let message = tokio::select! {
            () = cancel.cancelled() => {
                let _ = live
                    .session
                    .connection()
                    .send_notification(CancelNotification::new(live.id.clone()));
                return Err(Error::cancelled());
            }
            () = connection.gone() => return Err(Error::other(connection.obituary())),
            message = live.session.read_update() => {
                message.map_err(|_| Error::other(connection.obituary()))?
            }
        };
        match message {
            SessionMessage::PromptResponse(Ok(_)) => return Ok(said),
            SessionMessage::PromptResponse(Err(error)) => {
                return Err(Error::other(format!(
                    "{} could not answer: {}",
                    connection.name, error.message
                )));
            }
            SessionMessage::Message(dispatch) => match sort(dispatch).await {
                Some(Incoming::Update(notification)) => {
                    if let SessionUpdate::AgentMessageChunk(chunk) = notification.update {
                        said.push_str(&convert::text_of(&chunk.content));
                    }
                }
                Some(Incoming::Permission(_, responder)) => answer(responder, None),
                Some(Incoming::Read(_, responder)) => {
                    let _ = responder.respond_with_internal_error("Not during this errand.");
                }
                Some(Incoming::Write(_, responder)) => {
                    let _ = responder.respond_with_internal_error("Not during this errand.");
                }
                None => {}
            },
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ids(list: &[&str]) -> Vec<String> {
        list.iter().map(|id| (*id).to_owned()).collect()
    }

    #[test]
    fn the_agents_mode_follows_what_the_user_allows() {
        let claude = ids(&[
            "default",
            "acceptEdits",
            "plan",
            "auto",
            "bypassPermissions",
        ]);
        let codex = ids(&["read-only", "workspace-write", "agent", "agent-full-access"]);
        let cases = [
            (AiMode::Ask, ApprovalPolicy::Auto, "plan", "read-only"),
            (AiMode::Agent, ApprovalPolicy::Ask, "default", "read-only"),
            (
                AiMode::Agent,
                ApprovalPolicy::AutoEdit,
                "acceptEdits",
                "workspace-write",
            ),
            (
                AiMode::Agent,
                ApprovalPolicy::Auto,
                "bypassPermissions",
                "agent-full-access",
            ),
        ];
        for (mode, policy, for_claude, for_codex) in cases {
            assert_eq!(
                wanted_mode(&claude, mode, policy),
                Some(for_claude),
                "{mode:?} {policy:?}"
            );
            assert_eq!(
                wanted_mode(&codex, mode, policy),
                Some(for_codex),
                "{mode:?} {policy:?}"
            );
        }
        // An agent without a mode for the rest works in its usual one.
        let omp = ids(&["default", "plan"]);
        let opencode = ids(&["build", "plan"]);
        for policy in [
            ApprovalPolicy::Ask,
            ApprovalPolicy::AutoEdit,
            ApprovalPolicy::Auto,
        ] {
            assert_eq!(wanted_mode(&omp, AiMode::Agent, policy), Some("default"));
            assert_eq!(wanted_mode(&opencode, AiMode::Agent, policy), Some("build"));
            assert_eq!(wanted_mode(&omp, AiMode::Ask, policy), Some("plan"));
            assert_eq!(wanted_mode(&opencode, AiMode::Ask, policy), Some("plan"));
        }
        // An agent with modes of other names keeps the one it is in.
        let other = ids(&["careful", "fast"]);
        assert_eq!(
            wanted_mode(&other, AiMode::Agent, ApprovalPolicy::Auto),
            None
        );
        assert_eq!(wanted_mode(&[], AiMode::Ask, ApprovalPolicy::Ask), None);
    }

    #[test]
    fn the_policy_answers_only_what_it_covers() {
        use ApprovalPolicy::{Ask, Auto, AutoEdit};
        // Never ask: everything goes ahead.
        assert!(allowed_unasked(AiMode::Agent, Auto, ToolKind::Execute));
        assert!(allowed_unasked(AiMode::Agent, Auto, ToolKind::SwitchMode));
        // Edits freely, commands asked for.
        assert!(allowed_unasked(AiMode::Agent, AutoEdit, ToolKind::Edit));
        assert!(allowed_unasked(AiMode::Agent, AutoEdit, ToolKind::Delete));
        assert!(!allowed_unasked(AiMode::Agent, AutoEdit, ToolKind::Execute));
        assert!(!allowed_unasked(AiMode::Agent, AutoEdit, ToolKind::Fetch));
        // What an agent asks about reading is out of the ordinary: asked.
        assert!(!allowed_unasked(AiMode::Agent, AutoEdit, ToolKind::Read));
        assert!(!allowed_unasked(AiMode::Agent, Ask, ToolKind::Edit));
        // Answers only: nothing is waved through, whatever the policy.
        assert!(!allowed_unasked(AiMode::Ask, Auto, ToolKind::Edit));
    }

    #[test]
    fn a_call_takes_over_what_updates_say() {
        let mut call = Call::new();
        assert_eq!(call.summary(), "Use a tool");
        let fields: ToolCallUpdateFields = serde_json::from_value(serde_json::json!({
            "kind": "execute", "title": "cargo test\nsecond line", "status": "in_progress",
            "rawInput": { "command": "cargo test" }
        }))
        .unwrap();
        assert!(call.apply(fields), "the heading changed");
        assert_eq!(call.summary(), "cargo test");
        assert_eq!(call.shown_status(), ToolStatus::Running);
        // The same again changes nothing of the heading.
        let again: ToolCallUpdateFields = serde_json::from_value(serde_json::json!({
            "kind": "execute", "title": "cargo test\nsecond line", "status": "completed"
        }))
        .unwrap();
        assert!(!call.apply(again));
        assert_eq!(call.shown_status(), ToolStatus::Done);
        call.waiting = true;
        assert_eq!(call.shown_status(), ToolStatus::AwaitingApproval);
        call.denied = true;
        assert_eq!(call.shown_status(), ToolStatus::Denied);
    }
}
