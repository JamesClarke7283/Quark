// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! The agent loop: ask the model, run the tools it calls, feed the results
//! back, until it answers without calling any.

use std::{collections::BTreeSet, sync::Arc, time::Duration};

use futures::future::join_all;
use quark_protocol::ai::{
    AiEvent, AiMessage, AiMode, AiPart, AiRole, AiSendRequest, ProviderKind, StopReason,
    TokenUsage, ToolDecision, ToolResult, ToolStatus,
};
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;

use crate::{
    error::{Failure, FailureKind, OptionalField},
    net,
    prompt::{self, DECLINED},
    providers::StoredProvider,
    service::Inner,
    skills,
    store::{new_id, now_ms},
    tools::{self, Class, ToolContext, ToolOutcome},
    wire::{self, Completion, Endpoint, Finish, ModelRequest, StreamEvent, WireMessage},
};

/// Model rounds per turn before the loop is taken to be running away.
const MAX_ROUNDS: usize = 50;
/// Repeats of a request that failed before any output arrived.
const MAX_RETRIES: u32 = 3;
/// Deltas are gathered for this long before they are passed on.
const COALESCE: Duration = Duration::from_millis(30);
/// How long a tool gets to wind down after the user cancelled.
const CANCEL_GRACE: Duration = Duration::from_secs(3);
const TITLE_TIMEOUT: Duration = Duration::from_secs(30);
/// How long a turn waits for MCP servers that are still starting before it
/// goes ahead without their tools; they join in a later round.
const MCP_WAIT: Duration = Duration::from_secs(8);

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
    provider: &'a StoredProvider,
    cancel: &'a CancellationToken,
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
                turn.pending
                    .insert(call_id.to_owned(), (name.to_owned(), answer));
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

    /// Run the calls of a round: neighbouring read-only calls together,
    /// everything else one after another, in the model's order.
    async fn run_tools(&self, calls: &[(String, String, String)]) {
        let context = ToolContext {
            host: Arc::clone(&self.inner.host),
            http: self.inner.http.clone(),
            cancel: self.cancel.clone(),
            mcp: Arc::clone(&self.inner.mcp),
            skills: self.inner.skills.clone(),
        };
        let servers = self.inner.mcp.snapshot();
        let reads = |name: &str| tools::class_of(name, &servers) == Some(Class::Read);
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
            let mut round;
            let completion = loop {
                round = Round::default();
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
                let system = prompt::system_prompt(&prompt::Situation {
                    root: self.root().as_deref(),
                    mode: self.request.mode,
                    can_act,
                    active_file: self.request.active_file.as_deref(),
                    user_instructions: &self.inner.instructions.lock().clone(),
                    skills: &known_skills,
                    servers: &servers,
                });
                let specs = if can_act {
                    tools::specs(&servers, !known_skills.is_empty())
                } else {
                    Vec::new()
                };
                let stored = match self.inner.sessions.get(&self.request.session_id) {
                    Ok(stored) => stored,
                    Err(error) => return (StopReason::Error, Some(error.message)),
                };
                let mut messages = prompt::history(&stored);
                if let Some(budget) = prompt::budget(&model, &system, &specs) {
                    messages = prompt::fit(messages, budget);
                }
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
                        _ if failure.is_transient() && retries < MAX_RETRIES => {
                            retries += 1;
                            let wait = failure
                                .retry_after
                                .unwrap_or(Duration::from_secs(1 << (retries - 1)))
                                .min(Duration::from_secs(30));
                            tokio::select! {
                                () = tokio::time::sleep(wait) => continue,
                                () = self.cancel.cancelled() => {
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

/// Run a turn to its end and say how it ended.
pub(crate) async fn run_turn(
    inner: Arc<Inner>,
    request: AiSendRequest,
    provider: StoredProvider,
    cancel: CancellationToken,
    first: bool,
) {
    let turn = Turn {
        inner: &inner,
        request: &request,
        provider: &provider,
        cancel: &cancel,
    };
    let (reason, error) = turn.run().await;
    inner.active.lock().remove(&request.session_id);
    inner.emit_ai(&request.session_id, AiEvent::TurnFinished { reason, error });
    if first && reason == StopReason::Complete && inner.generate_titles {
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
