// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! What goes on between turns: how one begins, and what follows when one
//! ends.
//!
//! * A message sent while the assistant works **waits its turn**
//!   ([`enqueue`]) and is sent when the turn in progress has ended well.
//!   The user can instead **steer** with it: the turn is stopped at once
//!   and the message follows, told to the model as an interruption.
//! * A conversation can have a **goal**, set with `/goal`. As long as the
//!   model has not said the goal is met (or cannot be) with its
//!   `finish_goal` tool, the end of a turn sends it back to work, with a
//!   message Quark writes in the user's place.
//! * A stored session knows whether a turn was **under way** when it was
//!   last written, so that work cut off by closing Quark can be taken up
//!   again ([`unfinished_calls`] puts its loose ends in order first).
//!
//! The end of a turn and the start of the next are decided in one piece
//! ([`finish`]), under the lock that says which sessions are busy: a
//! message cannot slip in between and be lost, or start a second turn.

use std::{collections::HashMap, future::Future, pin::Pin, sync::Arc};

use quark_protocol::{
    Error, Result,
    ai::{
        AiEvent, AiGoal, AiMessage, AiMode, AiPart, AiQueued, AiRole, AiSendRequest, GoalState,
        StopReason, ToolResult, ToolStatus,
    },
};
use tokio_util::sync::CancellationToken;

use crate::{
    acp::Begin,
    agent, checkpoints, mentions, prompt,
    providers::StoredProvider,
    service::{ActiveTurn, Inner},
    skills,
    store::{new_id, now_ms},
};

/// How often the assistant is sent back to a goal before the work pauses.
pub(crate) const GOAL_ROUNDS: u32 = 30;

/// What the model is told with a message that interrupted it.
const STEER_NOTE: &str = "[Note from the IDE: the user interrupted what you were doing to say \
                          this. Take it into account and carry on with the task, unless the \
                          message asks for something else.]";

/// What a tool call is said to have come to when Quark was closed under it.
const CUT_OFF: &str = "Quark was closed before this finished. Nothing is known about \
                                  what it did; check before relying on it, and run it again if \
                                  needed.";

/// The same for a call that was still waiting for the user's consent: that
/// one is known not to have run.
const NEVER_RAN: &str = "Quark was closed while this waited for the user's consent: \
                                    it did not run. Call it again if it is still needed.";

/// And for questions the user had not answered yet.
const NEVER_ANSWERED: &str = "Quark was closed before the user answered. Ask again if \
                                         the answer is still needed.";

/// A message that waits for the turn in progress to end.
pub(crate) struct Queued {
    pub id: String,
    pub request: AiSendRequest,
}

impl Queued {
    fn shown(&self) -> AiQueued {
        AiQueued {
            id: self.id.clone(),
            text: self.request.text.clone(),
            attachments: u32::try_from(self.request.attachments.len()).unwrap_or(u32::MAX),
        }
    }
}

/// Who a turn's first message is from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Origin {
    /// The user sent it.
    User,
    /// The user interrupted the assistant with it.
    Steer,
    /// Quark wrote it: the goal is not met yet.
    Goal,
}

/// A turn that has claimed its session and is about to begin.
pub(crate) struct Planned {
    request: AiSendRequest,
    origin: Origin,
    provider: StoredProvider,
    cancel: CancellationToken,
}

/// What `/goal` at the start of a message asks for.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum GoalCommand<'a> {
    /// Work until this is true.
    Set(&'a str),
    /// Stop working towards the goal.
    Clear,
    /// Nothing was said after `/goal`.
    Missing,
}

/// The `/goal` command a message consists of, if it is one.
pub(crate) fn goal_command(text: &str) -> Option<GoalCommand<'_>> {
    let rest = text.trim_start().strip_prefix("/goal")?;
    // "/goals" and "/goalpost" are something else.
    if !rest.is_empty() && !rest.starts_with(char::is_whitespace) {
        return None;
    }
    let rest = rest.trim();
    Some(match rest.to_ascii_lowercase().as_str() {
        "" => GoalCommand::Missing,
        "clear" | "off" | "none" | "stop" | "cancel" | "reset" => GoalCommand::Clear,
        _ => GoalCommand::Set(rest),
    })
}

/// How to use `/goal`, for when it is used wrongly.
pub(crate) const GOAL_USAGE: &str = "Say what has to be true for the work to be done, for \
                                     example: /goal the tests pass. /goal clear ends a goal.";

/// What sends the model back to work on a goal.
fn goal_reminder(goal: &AiGoal) -> String {
    format!(
        "The goal is not met yet: {}\n\nKeep working on it. When it is met and you have checked \
         that it is, call finish_goal with what shows it.",
        goal.text
    )
}

/// The messages waiting in `session`, as the interface shows them.
pub(crate) fn queued(inner: &Inner, session: &str) -> Vec<AiQueued> {
    inner
        .queue
        .lock()
        .get(session)
        .map(|list| list.iter().map(Queued::shown).collect())
        .unwrap_or_default()
}

fn announce_queue(inner: &Inner, session: &str) {
    inner.emit_ai(
        session,
        AiEvent::Queue {
            queued: queued(inner, session),
        },
    );
}

/// Whether `request` goes to an agent that runs in its own harness. Such an
/// agent reads what begins with a slash itself, and works towards a goal by
/// its own means: Quark's `/goal` is for the models it asks itself.
pub(crate) fn is_agent(inner: &Inner, request: &AiSendRequest) -> bool {
    inner
        .registry
        .get(&request.provider_id)
        .is_ok_and(|provider| provider.kind.is_agent())
}

/// Check that `request` names a provider and a model that can be used.
fn usable(inner: &Inner, request: &AiSendRequest) -> Result<StoredProvider> {
    let provider = inner.registry.get(&request.provider_id).map_err(|_| {
        Error::invalid("Choose a provider first: open Settings, then Providers, and add one.")
    })?;
    if !provider.enabled {
        return Err(Error::invalid(format!(
            "{} is switched off. Switch it on in Settings, under Providers.",
            provider.name
        )));
    }
    // An agent has a model of its own choosing when none is named.
    if request.model.trim().is_empty() && !provider.kind.is_agent() {
        return Err(Error::invalid("Choose a model first."));
    }
    Ok(provider)
}

fn claimed(request: &AiSendRequest, cancel: &CancellationToken) -> ActiveTurn {
    ActiveTurn {
        cancel: cancel.clone(),
        pending: HashMap::new(),
        approval: request.approval,
        steered: false,
    }
}

/// Check that `request` can be answered and claim its session for a turn:
/// until the turn ends, no other can start in it. Nothing is awaited
/// between the check and the claim.
pub(crate) fn claim(
    inner: &Inner,
    request: &AiSendRequest,
) -> Result<(StoredProvider, CancellationToken)> {
    let provider = usable(inner, request)?;
    let cancel = CancellationToken::new();
    let mut active = inner.active.lock();
    if active.contains_key(&request.session_id) {
        return Err(Error::invalid(
            "The assistant is still working on the previous message. Wait for it or stop it.",
        ));
    }
    active.insert(request.session_id.clone(), claimed(request, &cancel));
    Ok((provider, cancel))
}

/// Take in a message from the user: answer it now when the session is idle,
/// let it wait its turn when the assistant is working.
pub(crate) async fn submit(inner: &Arc<Inner>, request: AiSendRequest) -> Result<()> {
    // A message that cannot be answered should say so now, not when its
    // turn comes.
    let provider = usable(inner, &request)?;
    inner.sessions.get(&request.session_id)?;
    let cancel = CancellationToken::new();
    let waits = {
        let mut active = inner.active.lock();
        if active.contains_key(&request.session_id) {
            inner
                .queue
                .lock()
                .entry(request.session_id.clone())
                .or_default()
                .push_back(Queued {
                    id: new_id("q"),
                    request: request.clone(),
                });
            true
        } else {
            active.insert(request.session_id.clone(), claimed(&request, &cancel));
            false
        }
    };
    if waits {
        announce_queue(inner, &request.session_id);
        return Ok(());
    }
    launch(
        inner,
        Planned {
            request,
            origin: Origin::User,
            provider,
            cancel,
        },
    )
    .await
}

/// Take a waiting message out of the queue.
pub(crate) fn unqueue(inner: &Inner, session: &str, id: &str) -> Result<()> {
    let removed = {
        let mut queue = inner.queue.lock();
        let Some(list) = queue.get_mut(session) else {
            return Err(no_longer_waiting());
        };
        let before = list.len();
        list.retain(|queued| queued.id != id);
        list.len() != before
    };
    if !removed {
        return Err(no_longer_waiting());
    }
    announce_queue(inner, session);
    Ok(())
}

fn no_longer_waiting() -> Error {
    Error::not_found("This message is no longer waiting: it has been sent or removed.")
}

/// Send a waiting message now. While the assistant works, that interrupts
/// it: the turn is stopped and the message follows at once. In an idle
/// session the message is simply sent.
pub(crate) async fn steer(inner: &Arc<Inner>, session: &str, id: &str) -> Result<()> {
    let idle = {
        let mut active = inner.active.lock();
        let mut queue = inner.queue.lock();
        let list = queue.get_mut(session).ok_or_else(no_longer_waiting)?;
        let at = list
            .iter()
            .position(|queued| queued.id == id)
            .ok_or_else(no_longer_waiting)?;
        // Checked just above: the message is there.
        let Some(message) = list.remove(at) else {
            return Err(no_longer_waiting());
        };
        match active.get_mut(session) {
            Some(turn) => {
                // First in line, and the turn in its way is told to end:
                // `finish` sends it on.
                list.push_front(message);
                turn.steered = true;
                turn.cancel.cancel();
                None
            }
            None => Some(message),
        }
    };
    announce_queue(inner, session);
    let Some(message) = idle else {
        return Ok(());
    };
    let back = Queued {
        id: message.id.clone(),
        request: message.request.clone(),
    };
    let sent = match claim(inner, &message.request) {
        Ok((provider, cancel)) => {
            launch(
                inner,
                Planned {
                    request: message.request,
                    origin: Origin::User,
                    provider,
                    cancel,
                },
            )
            .await
        }
        Err(error) => Err(error),
    };
    if sent.is_err() {
        // Not sent after all: it waits on, where it was.
        inner
            .queue
            .lock()
            .entry(session.to_owned())
            .or_default()
            .push_front(back);
        announce_queue(inner, session);
    }
    sent
}

/// Forget what waits in a session that is going away.
pub(crate) fn forget(inner: &Inner, session: &str) {
    inner.queue.lock().remove(session);
}

/// Drop the goal of a conversation.
pub(crate) fn clear_goal(inner: &Inner, session: &str) -> Result<()> {
    let had = inner
        .sessions
        .update(session, |stored| stored.session.goal.take().is_some())?;
    if had {
        inner.emit_ai(session, AiEvent::Goal { goal: None });
    }
    Ok(())
}

/// The model says the goal is met (`met`), or that it cannot be. Returns
/// what the model is told.
pub(crate) fn conclude_goal(
    inner: &Inner,
    session: &str,
    met: bool,
    evidence: &str,
) -> std::result::Result<String, String> {
    let goal = inner
        .sessions
        .update(session, |stored| {
            let goal = stored
                .session
                .goal
                .as_mut()
                .filter(|goal| matches!(goal.state, GoalState::Active | GoalState::Paused))?;
            goal.state = if met {
                GoalState::Met
            } else {
                GoalState::Blocked
            };
            goal.note = evidence.trim().to_owned();
            Some(goal.clone())
        })
        .map_err(|error| error.message)?;
    let Some(goal) = goal else {
        return Err("There is no goal to finish in this conversation.".into());
    };
    inner.emit_ai(session, AiEvent::Goal { goal: Some(goal) });
    Ok(if met {
        "Recorded: the goal is met. Close with a short account of what was done.".into()
    } else {
        "Recorded: the goal is given up. Tell the user what stands in the way and what they \
         could do about it."
            .into()
    })
}

/// After a turn that ended with `reason`: whether the assistant goes back to
/// work on the conversation's goal, and with which message.
fn goal_next(inner: &Inner, request: &AiSendRequest, reason: StopReason) -> Option<AiSendRequest> {
    let session = &request.session_id;
    let changed = inner
        .sessions
        .update(session, |stored| {
            let goal = stored
                .session
                .goal
                .as_mut()
                .filter(|goal| goal.state == GoalState::Active)?;
            let pause = |goal: &mut AiGoal, why: &str| {
                goal.state = GoalState::Paused;
                goal.note = why.to_owned();
            };
            let again = match reason {
                StopReason::Complete if goal.rounds >= GOAL_ROUNDS => {
                    pause(
                        goal,
                        &format!(
                            "Paused after {GOAL_ROUNDS} rounds. Send a message to let the work go on."
                        ),
                    );
                    false
                }
                StopReason::Complete => {
                    goal.rounds += 1;
                    goal.note.clear();
                    true
                }
                StopReason::Cancelled => {
                    pause(goal, "Paused: you stopped the assistant. A message takes it up again.");
                    false
                }
                StopReason::Length => {
                    pause(
                        goal,
                        "Paused: the answer hit the model's length limit. A message takes it up again.",
                    );
                    false
                }
                StopReason::Error => {
                    pause(goal, "Paused: a request failed. Try again, or send a message.");
                    false
                }
            };
            Some((goal.clone(), again))
        })
        .ok()
        .flatten();
    let (goal, again) = changed?;
    let reminder = goal_reminder(&goal);
    inner.emit_ai(session, AiEvent::Goal { goal: Some(goal) });
    again.then(|| AiSendRequest {
        text: reminder,
        attachments: Vec::new(),
        ..request.clone()
    })
}

/// A turn has ended with `reason`. Release its session, or hand it straight
/// to the turn that follows: a message that waited, or more work on the
/// goal. Returns that turn, with its session already claimed.
pub(crate) fn finish(
    inner: &Inner,
    request: &AiSendRequest,
    reason: StopReason,
) -> Option<Planned> {
    let session = &request.session_id;
    let mut took_message = false;
    let planned = {
        let mut active = inner.active.lock();
        let steered = active.remove(session).is_some_and(|turn| turn.steered);
        // Messages wait for a turn that ended well; one that failed or was
        // stopped leaves them waiting, for the user to decide.
        let carry_on = steered || matches!(reason, StopReason::Complete | StopReason::Length);
        // The first in line goes next — when it can be sent. With its
        // provider gone or switched off it stays where it is, for the
        // user to see and deal with.
        let waiting = carry_on
            .then(|| {
                let mut queue = inner.queue.lock();
                let list = queue.get_mut(session)?;
                let provider = usable(inner, &list.front()?.request);
                match provider {
                    Ok(provider) => list.pop_front().map(|message| (message, provider)),
                    Err(error) => {
                        log::warn!("a waiting message cannot be sent: {}", error.message);
                        None
                    }
                }
            })
            .flatten();
        let candidate = match waiting {
            Some((message, provider)) => {
                took_message = true;
                // A goal that the stopped turn was working on goes on with
                // the message that interrupted it.
                let origin = if steered { Origin::Steer } else { Origin::User };
                Some((message.request, origin, provider))
            }
            // A goal is Quark's own to follow: with an agent at work it rests.
            None if is_agent(inner, request) => None,
            None => goal_next(inner, request, reason).and_then(|request| {
                match usable(inner, &request) {
                    Ok(provider) => Some((request, Origin::Goal, provider)),
                    Err(error) => {
                        log::warn!("the work on the goal cannot go on: {}", error.message);
                        None
                    }
                }
            }),
        };
        candidate.map(|(request, origin, provider)| {
            let cancel = CancellationToken::new();
            active.insert(session.clone(), claimed(&request, &cancel));
            Planned {
                request,
                origin,
                provider,
                cancel,
            }
        })
    };
    if took_message {
        announce_queue(inner, session);
    }
    if planned.is_none() {
        // The work is at rest: nothing to take up after a restart.
        let cleared = inner
            .sessions
            .update(session, |stored| stored.running = false);
        if let Err(error) = cleared {
            log::warn!("the conversation could not be saved: {}", error.message);
        }
    }
    planned
}

/// Record the first message of a planned turn and set the turn going. When
/// that fails the session is released again.
///
/// The future is boxed and its type spelt out: the end of a turn launches
/// the next one, and a future can neither hold itself nor be asked whether
/// it may cross threads while that question is still being answered.
pub(crate) fn launch(
    inner: &Arc<Inner>,
    planned: Planned,
) -> Pin<Box<dyn Future<Output = Result<()>> + Send + '_>> {
    Box::pin(async move {
        let Planned {
            request,
            origin,
            provider,
            cancel,
        } = planned;
        match record(inner, &request, origin).await {
            Ok((turn, first)) => {
                let turn: Pin<Box<dyn Future<Output = ()> + Send>> = Box::pin(agent::run_turn(
                    Arc::clone(inner),
                    request,
                    turn,
                    provider,
                    cancel,
                    first,
                    Begin::Message,
                ));
                inner.runtime.spawn(turn);
                Ok(())
            }
            Err(error) => {
                inner.active.lock().remove(&request.session_id);
                Err(error)
            }
        }
    })
}

/// Write the message a turn begins with into the conversation and tell the
/// interface. Returns the message's id, which names the turn, and whether
/// it is the conversation's first.
async fn record(
    inner: &Arc<Inner>,
    request: &AiSendRequest,
    origin: Origin,
) -> Result<(String, bool)> {
    let stored = inner.sessions.get(&request.session_id)?;
    let automatic = origin == Origin::Goal;
    let mut new_goal = None;
    // What begins with a slash is an agent's own to read.
    if !automatic && !is_agent(inner, request) {
        match goal_command(&request.text) {
            Some(GoalCommand::Set(_)) if request.mode != AiMode::Agent => {
                return Err(Error::invalid(
                    "A goal needs the assistant to act: switch it to Agent mode first.",
                ));
            }
            Some(GoalCommand::Set(text)) => {
                new_goal = Some(AiGoal {
                    text: text.to_owned(),
                    state: GoalState::Active,
                    rounds: 0,
                    note: String::new(),
                });
            }
            Some(GoalCommand::Missing) => return Err(Error::invalid(GOAL_USAGE)),
            // Dealt with before a message gets this far.
            Some(GoalCommand::Clear) | None => {}
        }
    }
    let mut attachments = Vec::new();
    let mut context = String::new();
    if !automatic {
        // What the message points at with `@` and `$` comes along with what
        // was attached to it.
        let root = inner.host.workspace_root();
        let known_skills = skills::discover(root.as_deref(), &inner.skills);
        attachments = request.attachments.clone();
        attachments.extend(mentions::resolve(
            &request.text,
            root.as_deref(),
            &known_skills,
            &attachments,
        ));
        context =
            prompt::expand_attachments(inner.host.as_ref(), &attachments, &known_skills).await;
        let mut note = |note: &str| {
            if !context.is_empty() {
                context.push_str("\n\n");
            }
            context.push_str(note);
        };
        // Changes the user undid since the last message: the model works
        // from what it did, so it has to be told.
        if let Some(undone) = checkpoints::settle(inner, &request.session_id) {
            note(&undone);
        }
        if origin == Origin::Steer {
            note(STEER_NOTE);
        }
    }
    let mut parts = Vec::with_capacity(1 + attachments.len());
    if !request.text.is_empty() {
        parts.push(AiPart::Text {
            text: request.text.clone(),
        });
    }
    parts.extend(
        attachments
            .into_iter()
            .map(|attachment| AiPart::Attachment { attachment }),
    );
    let message = AiMessage {
        id: new_id("m"),
        role: AiRole::User,
        parts,
        created_ms: now_ms(),
        model: None,
        usage: None,
        error: None,
        automatic,
    };
    let first = stored.session.messages.is_empty();
    let title = first.then(|| agent::quick_title(&request.text)).flatten();
    let goal = inner.sessions.update(&request.session_id, |stored| {
        stored.session.messages.push(message.clone());
        stored.session.provider_id = Some(request.provider_id.clone());
        stored.session.model = Some(request.model.clone());
        stored.session.mode = request.mode;
        stored.running = true;
        if !context.is_empty() {
            stored.context.insert(message.id.clone(), context);
        }
        if let Some(title) = &title {
            stored.session.title = title.clone();
        }
        // A new goal replaces the old; a message from the user takes up a
        // goal whose work had paused.
        match (new_goal, stored.session.goal.as_mut()) {
            (Some(goal), _) => {
                stored.session.goal = Some(goal.clone());
                Some(goal)
            }
            (None, Some(goal)) if !automatic && goal.state == GoalState::Paused => {
                goal.state = GoalState::Active;
                goal.note.clear();
                Some(goal.clone())
            }
            _ => None,
        }
    })?;
    let turn = message.id.clone();
    inner.emit_ai(&request.session_id, AiEvent::UserMessage { message });
    if let Some(title) = title {
        inner.emit_ai(&request.session_id, AiEvent::TitleChanged { title });
    }
    if let Some(goal) = goal {
        inner.emit_ai(&request.session_id, AiEvent::Goal { goal: Some(goal) });
    }
    Ok((turn, first))
}

/// The tool calls of a conversation that were never finished (Quark was
/// closed under them), now said to have been cut off. Returns them, for
/// telling the interface.
pub(crate) fn unfinished_calls(
    messages: &mut [AiMessage],
    outputs: &mut HashMap<String, String>,
) -> Vec<(String, ToolResult)> {
    let mut closed = Vec::new();
    for message in messages.iter_mut() {
        for part in &mut message.parts {
            let AiPart::ToolCall {
                call_id,
                status,
                result,
                ..
            } = part
            else {
                continue;
            };
            if status.is_final() {
                continue;
            }
            // What had not begun is known not to have happened; of the rest
            // nothing is known.
            let told = match status {
                ToolStatus::AwaitingApproval => NEVER_RAN,
                ToolStatus::AwaitingAnswer => NEVER_ANSWERED,
                _ => CUT_OFF,
            };
            let cut_off = ToolResult {
                ok: false,
                output: told.to_owned(),
                diff: None,
                paths: Vec::new(),
            };
            *status = ToolStatus::Failed;
            *result = Some(cut_off.clone());
            outputs.insert(call_id.clone(), told.to_owned());
            closed.push((call_id.clone(), cut_off));
        }
    }
    closed
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_goal_is_set_and_cleared_with_a_command() {
        assert_eq!(
            goal_command("/goal the tests pass"),
            Some(GoalCommand::Set("the tests pass"))
        );
        assert_eq!(
            goal_command("  /goal   make `cargo clippy` clean\nand the docs too "),
            Some(GoalCommand::Set(
                "make `cargo clippy` clean\nand the docs too"
            ))
        );
        for clear in ["/goal clear", "/goal OFF", "/goal  none ", "/goal stop"] {
            assert_eq!(goal_command(clear), Some(GoalCommand::Clear), "{clear}");
        }
        assert_eq!(goal_command("/goal"), Some(GoalCommand::Missing));
        assert_eq!(goal_command("/goal   "), Some(GoalCommand::Missing));
        // Only the command itself, at the start of the message.
        assert_eq!(goal_command("/goals are good"), None);
        assert_eq!(goal_command("the /goal is far"), None);
        assert_eq!(goal_command("goal: ship it"), None);
        // "clear the cache" is a goal, not the word that ends one.
        assert_eq!(
            goal_command("/goal clear the cache on start"),
            Some(GoalCommand::Set("clear the cache on start"))
        );
    }

    #[test]
    fn calls_cut_off_by_closing_are_put_in_order() {
        let call = |id: &str, status: ToolStatus| AiPart::ToolCall {
            call_id: id.into(),
            name: "run_command".into(),
            args: "{}".into(),
            summary: String::new(),
            status,
            result: None,
        };
        let mut messages = vec![AiMessage {
            id: "m1".into(),
            role: AiRole::Assistant,
            parts: vec![
                call("done", ToolStatus::Done),
                call("running", ToolStatus::Running),
                call("asking", ToolStatus::AwaitingApproval),
                call("question", ToolStatus::AwaitingAnswer),
            ],
            created_ms: 0,
            model: None,
            usage: None,
            error: None,
            automatic: false,
        }];
        let mut outputs = HashMap::new();
        let closed = unfinished_calls(&mut messages, &mut outputs);
        let ids: Vec<&str> = closed.iter().map(|(id, _)| id.as_str()).collect();
        assert_eq!(ids, ["running", "asking", "question"]);
        assert_eq!(outputs.len(), 3);
        assert!(outputs["running"].contains("closed before this finished"));
        // What only waited for the user is known not to have happened.
        assert!(outputs["asking"].contains("it did not run"));
        assert!(outputs["question"].contains("before the user answered"));
        assert_eq!(
            closed[1].1.output, outputs["asking"],
            "the interface and the model are told the same"
        );
        assert!(messages[0].parts.iter().all(|part| matches!(
            part,
            AiPart::ToolCall { status, .. } if status.is_final()
        )));
        // Nothing is left to do a second time.
        assert!(unfinished_calls(&mut messages, &mut outputs).is_empty());
    }
}
