// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! The agent loop: ask the model, run the tools it calls, feed the results
//! back, until it answers without calling any.

use std::{collections::BTreeSet, sync::Arc, time::Duration};

use futures::future::join_all;
use quark_protocol::{
    ai::{
        ASK_TOOL, AiCompaction, AiEvent, AiMessage, AiMode, AiPart, AiQuestion, AiRole,
        AiSendRequest, CompactionState, GoalState, ProviderKind, StopReason, TokenUsage,
        ToolDecision, ToolResult, ToolStatus,
    },
    settings::credit_line,
};
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;

use crate::{
    acp::{self, Begin},
    checkpoints::Journal,
    error::{Failure, FailureKind, OptionalField},
    instructions, net,
    prompt::{self, DECLINED},
    providers::StoredProvider,
    service::{Inner, Waiting},
    sessions::StoredSession,
    skills,
    store::{new_id, now_ms},
    tools::{self, Class, ToolContext, ToolOutcome},
    turns,
    wire::{self, Completion, Endpoint, Finish, ModelRequest, StreamEvent, WireCall, WireMessage},
};

/// Model rounds per turn before the loop is taken to be running away.
const MAX_ROUNDS: usize = 50;
/// Repeats of a request that failed before any output arrived.
const MAX_RETRIES: u32 = 3;
/// Times a conversation the server found too long is cut down and sent
/// again, and what is left of it each time, in tenths.
const MAX_SQUEEZES: u32 = 4;
const SQUEEZE_TO: usize = 6;
/// A conversation shorter than this is not cut down further.
const SQUEEZE_FLOOR: usize = 6000;
/// Deltas are gathered for this long before they are passed on.
const COALESCE: Duration = Duration::from_millis(30);
/// How long a tool gets to wind down after the user cancelled.
const CANCEL_GRACE: Duration = Duration::from_secs(3);
const TITLE_TIMEOUT: Duration = Duration::from_secs(30);
/// How long a turn waits for MCP servers that are still starting before it
/// goes ahead without their tools; they join in a later round.
const MCP_WAIT: Duration = Duration::from_secs(8);
/// Model rounds a subagent gets for its task.
const SUB_ROUNDS: usize = 40;
/// How many of a subagent's steps its card lists: the latest ones.
const SUB_STEPS_SHOWN: usize = 12;
/// What a subagent is told when it wants to do what needs the user's word.
const SUB_NEEDS_CONSENT: &str = "This needs the user's consent, which a subagent cannot ask \
                                 for. Do without it, or say in your report what you would have \
                                 done.";

/// A title from the user's first message: its first line, shortened.
pub(crate) fn quick_title(text: &str) -> Option<String> {
    let line = text.lines().map(str::trim).find(|line| !line.is_empty())?;
    Some(shorten(line, 60))
}

/// `text` cut to `limit` characters at a word boundary.
fn shorten(text: &str, limit: usize) -> String {
    if text.chars().count() <= limit {
        return text.to_owned();
    }
    let cut: String = text.chars().take(limit).collect();
    let cut = match cut.rfind(' ') {
        Some(space) if space > limit / 2 => &cut[..space],
        _ => cut.as_str(),
    };
    format!("{}…", cut.trim_end_matches(|c: char| !c.is_alphanumeric()))
}

/// Whether the user is to be told that `left_out` parts of the conversation
/// are kept from the model, when they were last told of `told`.
fn worth_telling(told: Option<u32>, left_out: u32) -> bool {
    match told {
        None => left_out > 0,
        Some(told) => left_out >= told.saturating_mul(2).max(told.saturating_add(10)),
    }
}

/// One tool call of a round.
#[derive(Debug, Clone)]
struct Call {
    index: usize,
    call_id: String,
    name: String,
    /// The raw arguments, once the call is complete.
    args: Option<String>,
}

/// What a model round has produced so far.
#[derive(Debug, Default)]
struct Round {
    text: String,
    reasoning: String,
    calls: Vec<Call>,
    /// Said above what the model answered: it no longer gets everything.
    shortened: Option<AiCompaction>,
}

impl Round {
    /// Whether anything of this round has reached the user.
    fn started(&self) -> bool {
        !self.text.is_empty() || !self.reasoning.is_empty() || !self.calls.is_empty()
    }

    fn complete_calls(&self) -> Vec<(String, String, String)> {
        self.calls
            .iter()
            .filter_map(|call| {
                let args = call.args.clone()?;
                Some((call.call_id.clone(), call.name.clone(), args))
            })
            .collect()
    }
}

/// The turn's connection to the session it runs in.
struct Turn<'a> {
    inner: &'a Arc<Inner>,
    request: &'a AiSendRequest,
    /// The id of the user message the turn answers.
    id: &'a str,
    provider: &'a StoredProvider,
    cancel: &'a CancellationToken,
    /// The directories whose own `AGENTS.md` the model has been handed.
    told: tools::Told,
}

impl Turn<'_> {
    fn emit(&self, event: AiEvent) {
        self.inner.emit_ai(&self.request.session_id, event);
    }

    fn root(&self) -> Option<std::path::PathBuf> {
        self.inner.host.workspace_root()
    }

    /// Store the round as an assistant message of the session.
    fn persist(
        &self,
        message_id: &str,
        round: &Round,
        completion: Option<&Completion>,
        error: Option<String>,
    ) {
        let root = self.root();
        let mut parts = Vec::new();
        if let Some(compaction) = &round.shortened {
            parts.push(AiPart::Compaction {
                compaction: compaction.clone(),
            });
        }
        if !round.reasoning.is_empty() {
            parts.push(AiPart::Reasoning {
                text: round.reasoning.clone(),
            });
        }
        if !round.text.is_empty() {
            parts.push(AiPart::Text {
                text: round.text.clone(),
            });
        }
        for (call_id, name, args) in round.complete_calls() {
            parts.push(AiPart::ToolCall {
                summary: tools::summarize(&name, &args, root.as_deref()),
                call_id,
                name,
                args,
                status: ToolStatus::Pending,
                result: None,
            });
        }
        if parts.is_empty() && error.is_none() {
            return;
        }
        let usage = completion.and_then(|completion| completion.usage);
        let message = AiMessage {
            id: message_id.to_owned(),
            role: AiRole::Assistant,
            parts,
            created_ms: now_ms(),
            model: Some(self.request.model.clone()),
            usage,
            error,
            automatic: false,
        };
        let replay = completion.and_then(|completion| completion.replay.clone());
        let saved = self
            .inner
            .sessions
            .update(&self.request.session_id, |stored| {
                stored.session.messages.push(message);
                if let Some(replay) = replay {
                    stored.replay.insert(message_id.to_owned(), replay);
                }
                if let Some(usage) = usage {
                    stored.session.usage.add(usage);
                }
            });
        if let Err(error) = saved {
            log::error!("the conversation could not be saved: {}", error.message);
        }
    }

    /// Tell the user that the model no longer gets the whole conversation.
    /// `known` is what was told in this very message already. Said once, and
    /// again only when a good deal more has gone: a long conversation is
    /// shortened anew for every request.
    fn tell_shortened(
        &self,
        message_id: &str,
        stored: &StoredSession,
        known: Option<AiCompaction>,
        left_out: usize,
    ) -> Option<AiCompaction> {
        let left_out = u32::try_from(left_out).unwrap_or(u32::MAX);
        let told = known.as_ref().map(|known| known.left_out).or_else(|| {
            let parts = stored.session.messages.iter().rev();
            parts
                .flat_map(|message| &message.parts)
                .find_map(|part| match part {
                    AiPart::Compaction { compaction }
                        if compaction.state == CompactionState::Shortened =>
                    {
                        Some(compaction.left_out)
                    }
                    _ => None,
                })
        });
        if !worth_telling(told, left_out) {
            return known;
        }
        let compaction = AiCompaction {
            id: format!("shortened-{message_id}"),
            state: CompactionState::Shortened,
            text: String::new(),
            left_out,
        };
        self.emit(AiEvent::Compaction {
            message_id: message_id.to_owned(),
            compaction: compaction.clone(),
        });
        Some(compaction)
    }

    /// Record and announce where a tool call stands.
    fn set_status(&self, call_id: &str, status: ToolStatus) {
        self.update_call(call_id, status, None, None);
        self.emit(AiEvent::ToolStatus {
            call_id: call_id.to_owned(),
            status,
        });
    }

    /// Record and announce what a tool call came to.
    fn finish_call(&self, call_id: &str, status: ToolStatus, outcome: ToolOutcome) {
        self.update_call(
            call_id,
            status,
            Some(outcome.result.clone()),
            Some(outcome.model_output),
        );
        self.emit(AiEvent::ToolResult {
            call_id: call_id.to_owned(),
            status,
            result: outcome.result,
        });
    }

    fn update_call(
        &self,
        call_id: &str,
        new_status: ToolStatus,
        new_result: Option<ToolResult>,
        model_output: Option<String>,
    ) {
        let saved = self
            .inner
            .sessions
            .update(&self.request.session_id, |stored| {
                for part in stored
                    .session
                    .messages
                    .iter_mut()
                    .rev()
                    .flat_map(|message| &mut message.parts)
                {
                    if let AiPart::ToolCall {
                        call_id: id,
                        status,
                        result,
                        ..
                    } = part
                        && id == call_id
                    {
                        *status = new_status;
                        if new_result.is_some() {
                            *result = new_result;
                        }
                        break;
                    }
                }
                if let Some(output) = model_output {
                    stored.tool_outputs.insert(call_id.to_owned(), output);
                }
            });
        if let Err(error) = saved {
            log::error!("the conversation could not be saved: {}", error.message);
        }
    }

    /// Run one model round, streaming its events to the interface.
    async fn stream_round(
        &self,
        message_id: &str,
        endpoint: &Endpoint,
        request: &ModelRequest,
        round: &mut Round,
    ) -> Result<Completion, Failure> {
        let (sender, mut receiver) = mpsc::unbounded_channel();
        let stream = wire::stream(endpoint, &self.inner.http, request, &sender);
        tokio::pin!(stream);
        let mut pending = Pending::default();
        let mut tick = tokio::time::interval(COALESCE);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let result = loop {
            tokio::select! {
                biased;
                () = self.cancel.cancelled() => break Err(Failure::cancelled()),
                Some(event) = receiver.recv() => self.on_event(message_id, event, round, &mut pending),
                _ = tick.tick(), if !pending.is_empty() => self.flush(message_id, &mut pending),
                result = &mut stream => {
                    while let Ok(event) = receiver.try_recv() {
                        self.on_event(message_id, event, round, &mut pending);
                    }
                    break result;
                }
            }
        };
        self.flush(message_id, &mut pending);
        result
    }

    fn flush(&self, message_id: &str, pending: &mut Pending) {
        if !pending.reasoning.is_empty() {
            self.emit(AiEvent::ReasoningDelta {
                message_id: message_id.to_owned(),
                text: std::mem::take(&mut pending.reasoning),
            });
        }
        if !pending.text.is_empty() {
            self.emit(AiEvent::TextDelta {
                message_id: message_id.to_owned(),
                text: std::mem::take(&mut pending.text),
            });
        }
    }

    fn on_event(
        &self,
        message_id: &str,
        event: StreamEvent,
        round: &mut Round,
        pending: &mut Pending,
    ) {
        match event {
            StreamEvent::Text(text) => {
                // Keep the order in which thinking and answer alternate.
                if !pending.reasoning.is_empty() {
                    self.flush(message_id, pending);
                }
                round.text.push_str(&text);
                pending.text.push_str(&text);
            }
            StreamEvent::Reasoning(text) => {
                if !pending.text.is_empty() {
                    self.flush(message_id, pending);
                }
                round.reasoning.push_str(&text);
                pending.reasoning.push_str(&text);
            }
            StreamEvent::CallStarted { index, id, name } => {
                self.flush(message_id, pending);
                if round.calls.iter().any(|call| call.index == index) {
                    return;
                }
                // A call without an id yet is announced when it is whole.
                if !id.is_empty() {
                    self.emit(AiEvent::ToolCallStarted {
                        message_id: message_id.to_owned(),
                        call_id: id.clone(),
                        name: name.clone(),
                    });
                }
                round.calls.push(Call {
                    index,
                    call_id: id,
                    name,
                    args: None,
                });
            }
            StreamEvent::Call {
                index,
                id,
                name,
                arguments,
            } => {
                self.flush(message_id, pending);
                let at = match round.calls.iter().position(|call| call.index == index) {
                    Some(at) => at,
                    None => {
                        round.calls.push(Call {
                            index,
                            call_id: String::new(),
                            name: name.clone(),
                            args: None,
                        });
                        round.calls.len() - 1
                    }
                };
                let call = &mut round.calls[at];
                if call.call_id.is_empty() {
                    call.call_id = if id.is_empty() { new_id("call_") } else { id };
                }
                if !name.is_empty() {
                    call.name = name;
                }
                let arguments = if arguments.trim().is_empty() {
                    "{}".to_owned()
                } else {
                    arguments
                };
                call.args = Some(arguments.clone());
                self.emit(AiEvent::ToolCall {
                    message_id: message_id.to_owned(),
                    call_id: call.call_id.clone(),
                    name: call.name.clone(),
                    summary: tools::summarize(&call.name, &arguments, self.root().as_deref()),
                    args: arguments,
                    status: ToolStatus::Pending,
                });
            }
        }
    }

    /// Ask for consent where the policy wants it, run the tool and record
    /// the result.
    async fn execute(&self, context: &ToolContext, call_id: &str, name: &str, args: &str) {
        let session_id = &self.request.session_id;
        // Two tools are the turn's own business: one waits for the user,
        // the other changes how the conversation goes on.
        if name == ASK_TOOL {
            return self.ask(call_id, args).await;
        }
        if name == tools::GOAL_TOOL {
            return self.finish_goal(call_id, args);
        }
        if name == tools::SUBAGENT_TOOL {
            return self.delegate(context, call_id, args).await;
        }
        // The policy of the turn as it is now: the user may have changed it
        // since the message was sent.
        let policy = self
            .inner
            .active
            .lock()
            .get(session_id)
            .map_or(self.request.approval, |turn| turn.approval);
        let needs_consent = tools::class_of(name, &self.inner.mcp.snapshot())
            .is_some_and(|class| class.needs_approval(policy))
            && !self
                .inner
                .allowed
                .lock()
                .get(session_id)
                .is_some_and(|allowed| allowed.contains(name));
        if needs_consent {
            let (answer, decision) = oneshot::channel();
            if let Some(turn) = self.inner.active.lock().get_mut(session_id) {
                turn.pending.insert(
                    call_id.to_owned(),
                    Waiting::Consent(name.to_owned(), answer),
                );
            }
            self.set_status(call_id, ToolStatus::AwaitingApproval);
            let decision = tokio::select! {
                decision = decision => decision.ok(),
                () = self.cancel.cancelled() => None,
            };
            if let Some(turn) = self.inner.active.lock().get_mut(session_id) {
                turn.pending.remove(call_id);
            }
            match decision {
                Some(ToolDecision::AllowOnce | ToolDecision::AllowSession) => {}
                Some(ToolDecision::Deny) => {
                    self.finish_call(call_id, ToolStatus::Denied, ToolOutcome::failure(DECLINED));
                    return;
                }
                None => {
                    self.finish_call(call_id, ToolStatus::Failed, cancelled_outcome());
                    return;
                }
            }
        }
        if self.cancel.is_cancelled() {
            self.finish_call(call_id, ToolStatus::Failed, cancelled_outcome());
            return;
        }
        self.set_status(call_id, ToolStatus::Running);
        let run = tools::run(context, name, args);
        tokio::pin!(run);
        let outcome = tokio::select! {
            outcome = &mut run => outcome,
            // Tools that run processes stop them themselves when cancelled;
            // they get a moment to do it properly.
            () = self.cancel.cancelled() => match tokio::time::timeout(CANCEL_GRACE, &mut run).await {
                Ok(outcome) => outcome,
                Err(_) => cancelled_outcome(),
            },
        };
        let status = if outcome.result.ok {
            ToolStatus::Done
        } else {
            ToolStatus::Failed
        };
        self.finish_call(call_id, status, outcome);
    }

    /// Put the model's questions to the user and wait for the answers.
    async fn ask(&self, call_id: &str, args: &str) {
        let questions = match AiQuestion::parse_all(args) {
            Ok(questions) => questions,
            Err(problem) => {
                return self.finish_call(
                    call_id,
                    ToolStatus::Failed,
                    ToolOutcome::failure(problem),
                );
            }
        };
        let session_id = &self.request.session_id;
        let (answer, answered) = oneshot::channel();
        if let Some(turn) = self.inner.active.lock().get_mut(session_id) {
            turn.pending
                .insert(call_id.to_owned(), Waiting::Answers(answer));
        }
        self.set_status(call_id, ToolStatus::AwaitingAnswer);
        let answers = tokio::select! {
            answers = answered => answers.ok(),
            () = self.cancel.cancelled() => None,
        };
        if let Some(turn) = self.inner.active.lock().get_mut(session_id) {
            turn.pending.remove(call_id);
        }
        let Some(answers) = answers else {
            return self.finish_call(call_id, ToolStatus::Failed, cancelled_outcome());
        };
        let mut told = String::new();
        let mut passed_over = 0;
        for (index, question) in questions.iter().enumerate() {
            let answer = answers.get(index).cloned().unwrap_or_default();
            if answer.is_empty() {
                passed_over += 1;
            }
            told.push_str(&format!("{}\n→ {}\n\n", question.question, answer.line()));
        }
        if passed_over == questions.len() {
            told = "The user did not answer. Go by your own judgement where that is safe, and \
                    say what you assumed."
                .to_owned();
        }
        self.finish_call(
            call_id,
            ToolStatus::Done,
            ToolOutcome::done(true, told.trim_end(), None, Vec::new()),
        );
    }

    /// The model says the goal is met, or cannot be.
    fn finish_goal(&self, call_id: &str, args: &str) {
        let parsed = serde_json::from_str::<serde_json::Value>(args).unwrap_or_default();
        let Some(met) = parsed.get("met").and_then(serde_json::Value::as_bool) else {
            return self.finish_call(
                call_id,
                ToolStatus::Failed,
                ToolOutcome::failure(
                    "Say whether the goal is met: \"met\": true, or false when it cannot be.",
                ),
            );
        };
        let evidence = parsed
            .get("evidence")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("");
        match turns::conclude_goal(self.inner, &self.request.session_id, met, evidence) {
            Ok(told) => self.finish_call(
                call_id,
                ToolStatus::Done,
                ToolOutcome::done(true, &told, None, Vec::new()),
            ),
            Err(problem) => {
                self.finish_call(call_id, ToolStatus::Failed, ToolOutcome::failure(problem));
            }
        }
    }

    /// What the turn may do without asking, as it stands now: the user may
    /// have changed it since the message was sent.
    fn policy(&self) -> quark_protocol::ai::ApprovalPolicy {
        self.inner
            .active
            .lock()
            .get(&self.request.session_id)
            .map_or(self.request.approval, |turn| turn.approval)
    }

    /// Hand a task to a subagent and record its report as the call's result.
    async fn delegate(&self, context: &ToolContext, call_id: &str, args: &str) {
        let parsed = serde_json::from_str::<serde_json::Value>(args).unwrap_or_default();
        let task = parsed
            .get("prompt")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        if task.is_empty() {
            return self.finish_call(
                call_id,
                ToolStatus::Failed,
                ToolOutcome::failure(
                    "Give the subagent its task: \"prompt\" says what to do, with everything it \
                     needs to know.",
                ),
            );
        }
        self.set_status(call_id, ToolStatus::Running);
        let outcome = self.subagent(context, call_id, task).await;
        let status = if outcome.result.ok {
            ToolStatus::Done
        } else {
            ToolStatus::Failed
        };
        self.finish_call(call_id, status, outcome);
    }

    /// A subagent at work: a conversation of its own with the same model,
    /// begun with `task` and nothing else. It has the assistant's tools
    /// except those that are the assistant's own to use, and may do unasked
    /// what the assistant may; what would need the user's consent is
    /// refused, since a subagent has nobody to ask. Its steps are shown on
    /// the card of the call; its report is all that goes back to the model.
    async fn subagent(&self, context: &ToolContext, call_id: &str, task: &str) -> ToolOutcome {
        let model = self.provider.model(&self.request.model);
        let session_id = &self.request.session_id;
        let mut messages = vec![WireMessage::User {
            text: task.to_owned(),
        }];
        let mut steps: Vec<String> = Vec::new();
        let mut usage = TokenUsage::default();
        let mut omit: BTreeSet<OptionalField> = BTreeSet::new();
        let mut retries = 0;
        let shown = |steps: &[String]| {
            let skipped = steps.len().saturating_sub(SUB_STEPS_SHOWN);
            let mut list = String::new();
            if skipped > 0 {
                list.push_str(&format!("… {skipped} earlier steps\n"));
            }
            list.push_str(&steps[skipped..].join("\n"));
            list
        };
        let report = 'work: {
            for _ in 0..SUB_ROUNDS {
                if self.cancel.is_cancelled() {
                    return cancelled_outcome();
                }
                let root = self.root();
                let servers = self.inner.mcp.snapshot();
                let known_skills = skills::discover(root.as_deref(), &self.inner.skills);
                let project = root
                    .as_deref()
                    .map(|root| self.inner.project.of(root))
                    .unwrap_or_default();
                let system = prompt::system_prompt(&prompt::Situation {
                    root: root.as_deref(),
                    mode: AiMode::Agent,
                    can_act: true,
                    active_file: None,
                    user_instructions: &self.inner.instructions.lock().clone(),
                    co_author: None,
                    goal: None,
                    skills: &known_skills,
                    servers: &servers,
                    project: &project,
                    near: None,
                    subagent: true,
                });
                let specs = tools::subagent_specs(&servers, !known_skills.is_empty());
                let mut sent = messages.clone();
                if let Some(budget) = prompt::budget(&model, &system, &specs) {
                    sent = prompt::fit(sent, budget);
                }
                let request = ModelRequest {
                    model: model.clone(),
                    system,
                    messages: sent,
                    tools: specs,
                    effort: self.request.effort.clone(),
                    session_id: format!("{session_id}-{call_id}"),
                    omit: omit.clone(),
                };
                let endpoint = match self.inner.endpoint(self.provider, false).await {
                    Ok(endpoint) => endpoint,
                    Err(failure) => {
                        break 'work Err(failure.user_message(
                            &self.provider.name,
                            &net::host_of(&self.provider.base_url),
                            &model.id,
                        ));
                    }
                };
                let (sender, mut receiver) = mpsc::unbounded_channel();
                let asked = wire::stream(&endpoint, &self.inner.http, &request, &sender);
                let outcome = tokio::select! {
                    () = self.cancel.cancelled() => return cancelled_outcome(),
                    outcome = asked => outcome,
                };
                let completion = match outcome {
                    Ok(completion) => completion,
                    // Asked again in a form the server takes, or simply again.
                    Err(failure) => match &failure.kind {
                        FailureKind::UnsupportedField(field) if omit.insert(*field) => continue,
                        _ if failure.is_transient() && retries < MAX_RETRIES => {
                            retries += 1;
                            tokio::select! {
                                () = tokio::time::sleep(Duration::from_secs(1 << (retries - 1))) => continue,
                                () = self.cancel.cancelled() => return cancelled_outcome(),
                            }
                        }
                        _ => {
                            break 'work Err(failure.user_message(
                                &endpoint.provider_name,
                                &endpoint.host(),
                                &model.id,
                            ));
                        }
                    },
                };
                if let Some(used) = completion.usage {
                    usage.add(used);
                }
                let (mut text, mut reasoning) = (String::new(), String::new());
                let mut calls: Vec<WireCall> = Vec::new();
                while let Ok(event) = receiver.try_recv() {
                    match event {
                        StreamEvent::Text(piece) => text.push_str(&piece),
                        StreamEvent::Reasoning(piece) => reasoning.push_str(&piece),
                        StreamEvent::CallStarted { .. } => {}
                        StreamEvent::Call {
                            id,
                            name,
                            arguments,
                            ..
                        } => calls.push(WireCall {
                            id: if id.is_empty() { new_id("call_") } else { id },
                            name,
                            arguments: if arguments.trim().is_empty() {
                                "{}".to_owned()
                            } else {
                                arguments
                            },
                        }),
                    }
                }
                if calls.is_empty() {
                    break 'work Ok(text);
                }
                messages.push(WireMessage::Assistant {
                    text,
                    reasoning,
                    calls: calls.clone(),
                    replay: completion.replay.clone(),
                    current_turn: true,
                });
                for call in calls {
                    if self.cancel.is_cancelled() {
                        return cancelled_outcome();
                    }
                    steps.push(tools::summarize(
                        &call.name,
                        &call.arguments,
                        root.as_deref(),
                    ));
                    self.emit(AiEvent::ToolResult {
                        call_id: call_id.to_owned(),
                        status: ToolStatus::Running,
                        result: ToolResult {
                            ok: true,
                            output: shown(&steps),
                            diff: None,
                            paths: Vec::new(),
                        },
                    });
                    let needs_consent = tools::class_of(&call.name, &servers)
                        .is_some_and(|class| class.needs_approval(self.policy()))
                        && !self
                            .inner
                            .allowed
                            .lock()
                            .get(session_id)
                            .is_some_and(|allowed| allowed.contains(&call.name));
                    let output = if !tools::subagent_may(&call.name) {
                        format!("`{}` is not a subagent's to use.", call.name)
                    } else if needs_consent {
                        SUB_NEEDS_CONSENT.to_owned()
                    } else {
                        tools::run(context, &call.name, &call.arguments)
                            .await
                            .model_output
                    };
                    messages.push(WireMessage::Tool {
                        call_id: call.id,
                        name: call.name,
                        output,
                    });
                }
            }
            Err(format!(
                "The subagent did not finish within {SUB_ROUNDS} rounds of tool calls."
            ))
        };
        if usage != TokenUsage::default() {
            let saved = self
                .inner
                .sessions
                .update(session_id, |stored| stored.session.usage.add(usage));
            if let Err(error) = saved {
                log::warn!("the conversation could not be saved: {}", error.message);
            }
        }
        let mut outcome = match report {
            Ok(report) if report.trim().is_empty() => ToolOutcome::failure(
                "The subagent ended without a report. Do the task yourself, or hand it over \
                 again with clearer words.",
            ),
            Ok(report) => ToolOutcome::done(true, report.trim(), None, Vec::new()),
            Err(problem) => ToolOutcome::failure(format!("The subagent failed: {problem}")),
        };
        // The card shows what was done as well as what came of it: the
        // steps, an empty line, the report. The empty line is there also
        // when nothing was done, so that a report of several paragraphs is
        // not taken for steps.
        outcome.result.output = format!("{}\n\n{}", shown(&steps), outcome.result.output);
        outcome
    }

    /// Run the calls of a round: neighbouring read-only calls together,
    /// everything else one after another, in the model's order.
    async fn run_tools(&self, calls: &[(String, String, String)]) {
        let context = ToolContext {
            host: Arc::clone(&self.inner.host),
            http: self.inner.http.clone(),
            cancel: self.cancel.clone(),
            mcp: Arc::clone(&self.inner.mcp),
            skills: self.inner.skills.clone(),
            journal: Some(Journal {
                inner: Arc::clone(self.inner),
                session: self.request.session_id.clone(),
                turn: self.id.to_owned(),
            }),
            told: Arc::clone(&self.told),
        };
        let servers = self.inner.mcp.snapshot();
        // Looking can be done side by side. A question to the user and the
        // end of a goal are calls of their own: nothing else happens while
        // the user thinks, and nothing is called done alongside other work.
        let reads = |name: &str| {
            tools::class_of(name, &servers) == Some(Class::Read)
                && name != ASK_TOOL
                && name != tools::GOAL_TOOL
        };
        let mut next = 0;
        while next < calls.len() {
            let end = if reads(&calls[next].1) {
                next + calls[next..]
                    .iter()
                    .take_while(|(_, name, _)| reads(name))
                    .count()
            } else {
                next + 1
            };
            join_all(
                calls[next..end]
                    .iter()
                    .map(|(call_id, name, args)| self.execute(&context, call_id, name, args)),
            )
            .await;
            next = end;
        }
    }

    /// The whole turn. Returns why it ended.
    async fn run(&self) -> (StopReason, Option<String>) {
        let model = self.provider.model(&self.request.model);
        // Where failures are said to come from; the endpoint knows best.
        let mut name = self.provider.name.clone();
        let mut host = net::host_of(&self.provider.base_url);
        let mut omit: BTreeSet<OptionalField> = BTreeSet::new();
        let mut tools_off = false;
        let mut renew = false;
        let mut renewed = false;
        // The size the server showed the conversation has to stay under,
        // learnt from its refusing a longer one: the window of many a model
        // is not known, and what is known counts tokens only roughly.
        let mut squeeze: Option<usize> = None;
        let mut squeezes = 0;
        if self.request.mode == AiMode::Agent && model.tools {
            tokio::select! {
                () = self.inner.mcp.settle(MCP_WAIT) => {}
                () = self.cancel.cancelled() => return (StopReason::Cancelled, None),
            }
        }

        for _ in 0..MAX_ROUNDS {
            if self.cancel.is_cancelled() {
                return (StopReason::Cancelled, None);
            }
            let message_id = new_id("m");
            self.emit(AiEvent::MessageStarted {
                message_id: message_id.clone(),
                model: model.id.clone(),
            });
            let mut retries = 0;
            let mut round = Round::default();
            let completion = loop {
                round = Round {
                    shortened: round.shortened.take(),
                    ..Round::default()
                };
                let can_act = self.request.mode == AiMode::Agent && model.tools && !tools_off;
                // Both are looked at afresh in every round: a server the
                // model just connected, or a skill it just wrote, is there
                // for its next step.
                let servers = self.inner.mcp.snapshot();
                let known_skills = if can_act {
                    skills::discover(self.root().as_deref(), &self.inner.skills)
                } else {
                    Vec::new()
                };
                let co_author = self
                    .inner
                    .co_author
                    .lock()
                    .as_deref()
                    .map(|template| credit_line(template, model.display()));
                // The goal as it stands now: it may have been set, met or
                // dropped since the turn began.
                let goal = self
                    .inner
                    .sessions
                    .get(&self.request.session_id)
                    .ok()
                    .and_then(|stored| stored.session.goal)
                    .filter(|goal| goal.state == GoalState::Active)
                    .map(|goal| goal.text);
                // What the project tells its agents, read afresh: the model
                // may just have changed it.
                let root = self.root();
                let project = root
                    .as_deref()
                    .map(|root| self.inner.project.of(root))
                    .unwrap_or_default();
                let near = root
                    .as_deref()
                    .zip(self.request.active_file.as_deref())
                    .and_then(|(root, file)| {
                        instructions::nearest(root, std::path::Path::new(file))
                    });
                if let Some((dir, _)) = &near {
                    // Told here, it need not be told again by a tool.
                    self.told.lock().insert(dir.clone());
                }
                let system = prompt::system_prompt(&prompt::Situation {
                    root: root.as_deref(),
                    mode: self.request.mode,
                    can_act,
                    active_file: self.request.active_file.as_deref(),
                    user_instructions: &self.inner.instructions.lock().clone(),
                    co_author: co_author.as_deref(),
                    goal: goal.as_deref(),
                    skills: &known_skills,
                    servers: &servers,
                    project: &project,
                    near: near.as_ref(),
                    subagent: false,
                });
                let specs = if can_act {
                    tools::specs(&servers, !known_skills.is_empty(), goal.is_some())
                } else {
                    Vec::new()
                };
                let stored = match self.inner.sessions.get(&self.request.session_id) {
                    Ok(stored) => stored,
                    Err(error) => return (StopReason::Error, Some(error.message)),
                };
                let mut messages = prompt::history(&stored);
                let budget = match (prompt::budget(&model, &system, &specs), squeeze) {
                    (Some(known), Some(learnt)) => Some(known.min(learnt)),
                    (known, learnt) => known.or(learnt),
                };
                if let Some(budget) = budget
                    && prompt::size(&messages) > budget
                {
                    let whole = messages.clone();
                    messages = prompt::fit(messages, budget);
                    round.shortened = self.tell_shortened(
                        &message_id,
                        &stored,
                        round.shortened.take(),
                        prompt::left_out(&whole, &messages),
                    );
                }
                let sent = prompt::size(&messages);
                let request = ModelRequest {
                    model: model.clone(),
                    system,
                    messages,
                    tools: specs,
                    effort: self.request.effort.clone(),
                    session_id: self.request.session_id.clone(),
                    omit: omit.clone(),
                };
                let outcome = match self
                    .inner
                    .endpoint(self.provider, std::mem::take(&mut renew))
                    .await
                {
                    Ok(endpoint) => {
                        name.clone_from(&endpoint.provider_name);
                        host = endpoint.host();
                        self.stream_round(&message_id, &endpoint, &request, &mut round)
                            .await
                    }
                    Err(failure) => Err(failure),
                };
                let failure = match outcome {
                    Ok(completion) => break completion,
                    Err(failure) => failure,
                };
                if failure.kind == FailureKind::Cancelled {
                    self.persist(&message_id, &round, None, None);
                    self.emit(AiEvent::MessageFinished {
                        message_id,
                        usage: None,
                    });
                    return (StopReason::Cancelled, None);
                }
                // Nothing has reached the user yet: the request may be
                // repeated in a form the server accepts, or simply again.
                if !round.started() {
                    match &failure.kind {
                        FailureKind::UnsupportedField(field) if omit.insert(*field) => continue,
                        FailureKind::NoToolSupport if can_act => {
                            tools_off = true;
                            let notice = "_This model cannot use tools, so I can only answer from what is in \
                                          this conversation._\n\n";
                            self.emit(AiEvent::TextDelta {
                                message_id: message_id.clone(),
                                text: notice.to_owned(),
                            });
                            continue;
                        }
                        FailureKind::Auth
                            if self.provider.kind == ProviderKind::ChatGpt && !renewed =>
                        {
                            renewed = true;
                            renew = true;
                            continue;
                        }
                        // Too long for the model: old tool results and
                        // then old exchanges make way, and it is sent again.
                        FailureKind::ContextLength
                            if squeezes < MAX_SQUEEZES && sent > SQUEEZE_FLOOR =>
                        {
                            squeezes += 1;
                            squeeze = Some(sent * SQUEEZE_TO / 10);
                            continue;
                        }
                        _ if failure.is_transient() && retries < MAX_RETRIES => {
                            retries += 1;
                            let wait = failure
                                .retry_after
                                .unwrap_or(Duration::from_secs(1 << (retries - 1)))
                                .min(Duration::from_secs(30));
                            tokio::select! {
                                () = tokio::time::sleep(wait) => continue,
                                () = self.cancel.cancelled() => {
                                    self.persist(&message_id, &round, None, None);
                                    self.emit(AiEvent::MessageFinished { message_id, usage: None });
                                    return (StopReason::Cancelled, None);
                                }
                            }
                        }
                        _ => {}
                    }
                }
                let message = failure.user_message(&name, &host, &model.id);
                self.persist(&message_id, &round, None, Some(message.clone()));
                self.emit(AiEvent::MessageFinished {
                    message_id,
                    usage: None,
                });
                return (StopReason::Error, Some(message));
            };

            if tools_off && round.started() {
                // The notice is part of what the user was shown.
                round.text.insert_str(
                    0,
                    "_This model cannot use tools, so I can only answer from what is in this conversation._\n\n",
                );
            }
            self.persist(&message_id, &round, Some(&completion), None);
            self.emit(AiEvent::MessageFinished {
                message_id,
                usage: completion.usage,
            });
            let calls = round.complete_calls();
            if calls.is_empty() {
                let reason = match completion.finish {
                    Finish::Length => StopReason::Length,
                    _ => StopReason::Complete,
                };
                return (reason, None);
            }
            self.run_tools(&calls).await;
            if self.cancel.is_cancelled() {
                return (StopReason::Cancelled, None);
            }
        }
        (
            StopReason::Error,
            Some(format!(
                "The assistant stopped after {MAX_ROUNDS} rounds of tool calls without finishing. \
                 Send a message to let it continue."
            )),
        )
    }
}

/// Deltas waiting to be passed on together.
#[derive(Default)]
struct Pending {
    text: String,
    reasoning: String,
}

impl Pending {
    fn is_empty(&self) -> bool {
        self.text.is_empty() && self.reasoning.is_empty()
    }
}

fn cancelled_outcome() -> ToolOutcome {
    ToolOutcome::failure("The user cancelled before this finished.")
}

/// Run a turn to its end and say how it ended. With an agent that runs in
/// its own harness the turn is the agent's (`crate::acp`), begun as `begin`
/// says; a model is asked by the loop in this file, which always goes by
/// the conversation as it stands.
pub(crate) async fn run_turn(
    inner: Arc<Inner>,
    request: AiSendRequest,
    id: String,
    provider: StoredProvider,
    cancel: CancellationToken,
    first: bool,
    begin: Begin,
) {
    let mut agents_title = None;
    let (reason, error) = if provider.kind.is_agent() {
        let (reason, error, title) =
            acp::run(&inner, &request, &id, &provider, &cancel, begin).await;
        agents_title = title;
        (reason, error)
    } else {
        let turn = Turn {
            inner: &inner,
            request: &request,
            id: &id,
            provider: &provider,
            cancel: &cancel,
            told: tools::Told::default(),
        };
        turn.run().await
    };
    // The session is released, or handed straight to what follows: a
    // message that waited, or more work on the goal.
    let next = turns::finish(&inner, &request, reason);
    inner.emit_ai(
        &request.session_id,
        AiEvent::TurnFinished {
            reason,
            error,
            next: next.is_some(),
        },
    );
    if let Some(next) = next
        && let Err(error) = turns::launch(&inner, next).await
    {
        // The interface was told that more follows; it does not.
        inner.emit_ai(
            &request.session_id,
            AiEvent::TurnFinished {
                reason: StopReason::Error,
                error: Some(error.message),
                next: false,
            },
        );
    }
    if !first || reason != StopReason::Complete {
        return;
    }
    if provider.kind.is_agent() {
        // An agent names its sessions itself, when it does.
        if let Some(title) = agents_title {
            let title = shorten(title.trim(), 60);
            let saved = inner.sessions.update(&request.session_id, |stored| {
                stored.session.title = title.clone()
            });
            if saved.is_ok() {
                inner.emit_ai(&request.session_id, AiEvent::TitleChanged { title });
            }
        }
    } else if inner.generate_titles {
        name_session(&inner, &request, &provider).await;
    }
}

/// Ask the model for a short title of the conversation. Failing is fine:
/// the title from the first line stays.
async fn name_session(inner: &Arc<Inner>, request: &AiSendRequest, provider: &StoredProvider) {
    let opening: String = request.text.chars().take(2000).collect();
    if opening.trim().is_empty() {
        return;
    }
    let Ok(endpoint) = inner.endpoint(provider, false).await else {
        return;
    };
    let model_request = ModelRequest {
        model: provider.model(&request.model),
        system: "You name conversations. You answer with a title and nothing else.".into(),
        messages: vec![WireMessage::User {
            text: format!(
                "Write a title of three to six words for a conversation that begins with the \
                 message below. Answer with the title only: no quotes, no full stop.\n\n{opening}"
            ),
        }],
        tools: Vec::new(),
        effort: None,
        session_id: request.session_id.clone(),
        omit: BTreeSet::new(),
    };
    let (sender, mut receiver) = mpsc::unbounded_channel();
    let outcome = tokio::time::timeout(
        TITLE_TIMEOUT,
        wire::stream(&endpoint, &inner.http, &model_request, &sender),
    )
    .await;
    if !matches!(outcome, Ok(Ok(_))) {
        return;
    }
    let mut answer = String::new();
    while let Ok(event) = receiver.try_recv() {
        if let StreamEvent::Text(text) = event {
            answer.push_str(&text);
        }
    }
    let title = answer
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("")
        .trim_matches(|c: char| {
            c == '"' || c == '\'' || c == '`' || c == '*' || c == '#' || c.is_whitespace()
        })
        .trim_end_matches('.')
        .to_owned();
    if title.is_empty() || title.split_whitespace().count() > 12 {
        return;
    }
    let title = shorten(&title, 60);
    let usage: Option<TokenUsage> = outcome
        .ok()
        .and_then(Result::ok)
        .and_then(|completion| completion.usage);
    let saved = inner.sessions.update(&request.session_id, |stored| {
        stored.session.title = title.clone();
        if let Some(usage) = usage {
            stored.session.usage.add(usage);
        }
    });
    if saved.is_ok() {
        inner.emit_ai(&request.session_id, AiEvent::TitleChanged { title });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn titles_come_from_the_first_line() {
        assert_eq!(
            quick_title("  \n Fix the login bug \nmore"),
            Some("Fix the login bug".into())
        );
        assert_eq!(quick_title(" \n "), None);
        let long = "Please refactor the whole authentication module so that it uses the new session store everywhere";
        let title = quick_title(long).unwrap();
        assert!(
            title.chars().count() <= 61 && title.ends_with('…'),
            "{title}"
        );
        assert!(long.starts_with(title.trim_end_matches('…')));
    }
}
