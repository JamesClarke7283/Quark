// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! Conversations with an agent, end to end: the service on one side, and on
//! the other an agent written with the same SDK that runs in this process
//! and does what the message tells it to.

use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use agent_client_protocol::{
    Agent, ByteStreams, Client,
    v1::{
        ConnectionTo, Responder,
        schema::{
            CancelNotification, CloseSessionRequest, CloseSessionResponse, ContentBlock,
            InitializeRequest, InitializeResponse, NewSessionRequest, NewSessionResponse,
            PromptRequest, PromptResponse, ReadTextFileRequest, RequestPermissionOutcome,
            RequestPermissionRequest, ResumeSessionRequest, ResumeSessionResponse, SessionId,
            SessionNotification, SetSessionConfigOptionRequest, SetSessionConfigOptionResponse,
            SetSessionModeRequest, SetSessionModeResponse, StopReason as AgentStop,
            WriteTextFileRequest,
        },
    },
};
use parking_lot::Mutex;
use quark_protocol::{
    ai::{
        AGENT_CLAUDE, AGENT_CODEX, AGENT_PI, AiCommitRequest, AiEvent, AiMode, AiPart,
        AiSendRequest, ApprovalPolicy, ChoiceKind, CompactionState, ProviderInput, ProviderKind,
        StopReason, ToolDecision, ToolStatus,
    },
    git::PendingChanges,
};
use serde_json::{Value, json};
use tokio::sync::Notify;
use tokio_util::compat::{TokioAsyncReadCompatExt, TokioAsyncWriteCompatExt};

use super::{Agents, connection::Wire, launch::Finder};
use crate::{
    AiOptions, AiPaths, AiService,
    testing::{Events, FakeHost, runtime},
};

/// What the tests' agent was told, and how it is to behave.
#[derive(Default)]
struct Script {
    /// The command lines the agent was started with.
    launches: Vec<String>,
    /// How sessions were opened: `new:<id>` and `resume:<id>`.
    sessions: Vec<String>,
    /// The text of each prompt, its blocks joined by `\n--\n`.
    prompts: Vec<String>,
    modes: Vec<String>,
    options: Vec<(String, String)>,
    closed: Vec<String>,
    cancelled: usize,
    /// Opening a session fails: the user has to sign in first.
    signed_out: bool,
    /// The agent has forgotten its sessions: none can be taken up again.
    forgetful: bool,
    cwd: PathBuf,
    model: String,
    effort: String,
    /// The levels it can think at, where they are not the usual ones.
    levels: Option<Value>,
    /// What each session was told on top of the agent's own instructions,
    /// when it was opened.
    told: Vec<Option<String>>,
    /// The client said it can show that a conversation is summed up.
    shows_compaction: bool,
}

/// The text a client adds to the agent's instructions.
fn added(prompt: Option<&agent_client_protocol::v1::schema::SystemPrompt>) -> Option<String> {
    let blocks = &prompt?.content;
    Some(
        blocks
            .iter()
            .map(|block| match block {
                ContentBlock::Text(text) => text.text.as_str(),
                _ => "",
            })
            .collect(),
    )
}

type Shared = Arc<Mutex<Script>>;

fn settings(script: &Script) -> Value {
    let (model, effort) = (&script.model, &script.effort);
    let levels = script.levels.clone().unwrap_or_else(|| {
        json!([
            { "value": "default", "name": "Default" },
            { "value": "low", "name": "Low" }, { "value": "high", "name": "High" } ])
    });
    json!([
        { "id": "model", "name": "Model", "category": "model", "type": "select",
          "currentValue": model, "options": [
            { "value": "default", "name": "Default (recommended)", "description": "Big" },
            { "value": "small", "name": "Small" } ] },
        { "id": "effort", "name": "Effort", "category": "thought_level", "type": "select",
          "currentValue": effort, "options": levels }
    ])
}

fn modes() -> Value {
    json!({ "currentModeId": "auto", "availableModes": [
        { "id": "default", "name": "Manual" },
        { "id": "acceptEdits", "name": "Accept edits" },
        { "id": "plan", "name": "Plan" },
        { "id": "auto", "name": "Auto" },
        { "id": "bypassPermissions", "name": "Bypass permissions" } ] })
}

fn tell(cx: &ConnectionTo<Client>, session: &SessionId, update: Value) {
    let notification: SessionNotification =
        serde_json::from_value(json!({ "sessionId": session, "update": update })).unwrap();
    cx.send_notification(notification).unwrap();
}

fn say(cx: &ConnectionTo<Client>, session: &SessionId, text: &str) {
    tell(
        cx,
        session,
        json!({ "sessionUpdate": "agent_message_chunk", "content": { "type": "text", "text": text } }),
    );
}

/// Ask the client before acting; the id of the answer it picked, `None`
/// when it gave none.
async fn ask(
    cx: &ConnectionTo<Client>,
    session: &SessionId,
    call: Value,
    options: Value,
) -> Option<String> {
    let request: RequestPermissionRequest = serde_json::from_value(
        json!({ "sessionId": session, "toolCall": call, "options": options }),
    )
    .unwrap();
    match cx.send_request(request).block_task().await.unwrap().outcome {
        RequestPermissionOutcome::Selected(selected) => Some(selected.option_id.0.to_string()),
        _ => None,
    }
}

fn yes_no() -> Value {
    json!([
        { "optionId": "yes", "name": "Yes", "kind": "allow_once" },
        { "optionId": "always", "name": "Yes, and don't ask again", "kind": "allow_always" },
        { "optionId": "no", "name": "No, keep it", "kind": "reject_once" }
    ])
}

/// Do what the prompt says, and answer it.
async fn play(
    script: Shared,
    stop: Arc<Notify>,
    cx: ConnectionTo<Client>,
    request: PromptRequest,
    responder: Responder<PromptResponse>,
) -> agent_client_protocol::Result<()> {
    let session = request.session_id.clone();
    let text = request
        .prompt
        .iter()
        .map(|block| match block {
            ContentBlock::Text(text) => text.text.clone(),
            _ => "(not text)".to_owned(),
        })
        .collect::<Vec<_>>()
        .join("\n--\n");
    let cwd = {
        let mut script = script.lock();
        script.prompts.push(text.clone());
        script.cwd.clone()
    };
    let notes = cwd.join("notes.txt");
    let mut ending = AgentStop::EndTurn;
    if text.contains("edit the notes") {
        let call = json!({ "toolCallId": "t1" });
        tell(
            &cx,
            &session,
            json!({
                "sessionUpdate": "tool_call", "toolCallId": "t1", "title": "Edit notes.txt",
                "kind": "edit", "status": "pending",
                "rawInput": { "file_path": notes, "old_string": "old", "new_string": "new" },
                "content": [{ "type": "diff", "path": notes, "oldText": "old\n", "newText": "new\n" }],
                "locations": [{ "path": notes }]
            }),
        );
        match ask(&cx, &session, call, yes_no()).await {
            Some(choice) if choice != "no" => {
                std::fs::write(&notes, "new\n").unwrap();
                tell(
                    &cx,
                    &session,
                    json!({
                        "sessionUpdate": "tool_call_update", "toolCallId": "t1", "status": "completed"
                    }),
                );
                say(&cx, &session, &format!("Changed, answered with {choice}."));
            }
            Some(_) => {
                tell(
                    &cx,
                    &session,
                    json!({
                        "sessionUpdate": "tool_call_update", "toolCallId": "t1", "status": "failed"
                    }),
                );
                say(&cx, &session, "Left alone.");
            }
            None => ending = AgentStop::Cancelled,
        }
    } else if text.contains("run the tests") {
        tell(
            &cx,
            &session,
            json!({
                "sessionUpdate": "tool_call", "toolCallId": "t2", "title": "cargo test",
                "kind": "execute", "status": "pending", "rawInput": { "command": "cargo test" }
            }),
        );
        match ask(&cx, &session, json!({ "toolCallId": "t2" }), yes_no()).await {
            Some(choice) if choice != "no" => {
                tell(
                    &cx,
                    &session,
                    json!({
                        "sessionUpdate": "tool_call_update", "toolCallId": "t2", "status": "completed",
                        "content": [{ "type": "content", "content": { "type": "text", "text": "ok. 3 passed" } }]
                    }),
                );
                say(&cx, &session, "The tests pass.");
            }
            _ => say(&cx, &session, "Not run."),
        }
    } else if text.contains("make a plan") {
        tell(
            &cx,
            &session,
            json!({ "sessionUpdate": "plan", "entries": [
            { "content": "Read", "priority": "high", "status": "in_progress" },
            { "content": "Write", "priority": "medium", "status": "pending" } ] }),
        );
        tell(
            &cx,
            &session,
            json!({ "sessionUpdate": "plan", "entries": [
            { "content": "Read", "priority": "high", "status": "completed" },
            { "content": "Write", "priority": "medium", "status": "completed" } ] }),
        );
        say(&cx, &session, "Planned.");
    } else if text.contains("take your time") {
        say(&cx, &session, "Working");
        stop.notified().await;
        ending = AgentStop::Cancelled;
    } else if text.contains("write through the editor") {
        let out = cwd.join("out.txt");
        let write: WriteTextFileRequest = serde_json::from_value(
            json!({ "sessionId": session, "path": out, "content": "written by the agent\n" }),
        )
        .unwrap();
        cx.send_request(write).block_task().await?;
        let read: ReadTextFileRequest = serde_json::from_value(
            json!({ "sessionId": session, "path": notes, "line": 2, "limit": 1 }),
        )
        .unwrap();
        let read = cx.send_request(read).block_task().await?;
        say(&cx, &session, &format!("Read: {}", read.content.trim_end()));
    } else if text.contains("think first") {
        tell(
            &cx,
            &session,
            json!({
                "sessionUpdate": "agent_thought_chunk", "content": { "type": "text", "text": "Hm." }
            }),
        );
        tell(
            &cx,
            &session,
            json!({ "sessionUpdate": "session_info_update", "title": "Named by the agent" }),
        );
        tell(
            &cx,
            &session,
            json!({ "sessionUpdate": "available_commands_update", "availableCommands": [
            { "name": "review", "description": "Review the changes" },
            { "name": "goal", "description": "Work until done", "input": { "hint": "what must be true" } } ] }),
        );
        say(&cx, &session, "Thought about it.");
    } else if text.contains("sum it up") {
        for update in [
            json!({ "sessionUpdate": "compaction_update", "compactionId": "k1", "status": "in_progress" }),
            json!({ "sessionUpdate": "compaction_summary_chunk", "compactionId": "k1",
                    "content": { "type": "text", "text": "We read " } }),
            json!({ "sessionUpdate": "compaction_summary_chunk", "compactionId": "k1",
                    "content": { "type": "text", "text": "the notes." } }),
            json!({ "sessionUpdate": "compaction_update", "compactionId": "k1", "status": "completed" }),
            // How full the window is follows; it is not a second one.
            json!({ "sessionUpdate": "usage_update", "used": 180_000, "size": 200_000 }),
            json!({ "sessionUpdate": "usage_update", "used": 20_000, "size": 200_000 }),
            json!({ "sessionUpdate": "compaction_update", "compactionId": "k2", "status": "in_progress" }),
            json!({ "sessionUpdate": "compaction_update", "compactionId": "k2", "status": "failed",
                    "error": "Not enough to sum up." }),
            json!({ "sessionUpdate": "compaction_update", "compactionId": "k3", "status": "in_progress" }),
        ] {
            tell(&cx, &session, update);
        }
        say(&cx, &session, "Going on.");
    } else if let Some((_, used)) = text.split_once("fill the window: ") {
        let used: u64 = used.trim().parse().unwrap();
        tell(
            &cx,
            &session,
            json!({ "sessionUpdate": "usage_update", "used": used, "size": 200_000 }),
        );
        say(&cx, &session, "Noted.");
    } else if text.contains("commit message") {
        say(&cx, &session, "```\nAdd the notes\n```");
    } else {
        say(&cx, &session, "You said: ");
        say(&cx, &session, text.lines().last().unwrap_or(""));
    }
    responder.respond(PromptResponse::new(ending))
}

/// The tests' agent, at the other end of the two streams.
async fn agent(script: Shared, reader: tokio::io::DuplexStream, writer: tokio::io::DuplexStream) {
    let stop = Arc::new(Notify::new());
    let served = Agent
        .v1()
        .name("fake-agent")
        .on_receive_request(
            {
                let script = Arc::clone(&script);
                async move |request: InitializeRequest, responder, _cx| {
                let asked = serde_json::to_value(&request).unwrap();
                script.lock().shows_compaction =
                    asked["clientCapabilities"]["session"]["compaction"].is_object();
                let response: InitializeResponse = serde_json::from_value(json!({
                    "protocolVersion": 1,
                    "agentCapabilities": { "sessionCapabilities": {
                        "resume": {}, "close": {}, "systemPrompt": {} } },
                    "agentInfo": { "name": "fake-agent", "title": "Fake Agent", "version": "1.2.3" },
                    "authMethods": []
                }))
                .unwrap();
                responder.respond(response)
            }},
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let script = Arc::clone(&script);
                async move |request: NewSessionRequest, responder, _cx| {
                    let mut script = script.lock();
                    if script.signed_out {
                        return responder
                            .respond_with_error(agent_client_protocol::Error::auth_required());
                    }
                    let id = format!("s{}", script.sessions.len() + 1);
                    script.sessions.push(format!("new:{id}"));
                    script.told.push(added(request.system_prompt.as_ref()));
                    script.cwd = request.cwd;
                    let response: NewSessionResponse = serde_json::from_value(json!({
                        "sessionId": id, "modes": modes(),
                        "configOptions": settings(&script)
                    }))
                    .unwrap();
                    responder.respond(response)
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let script = Arc::clone(&script);
                async move |request: ResumeSessionRequest, responder, _cx| {
                    let mut script = script.lock();
                    if script.forgetful {
                        return responder.respond_with_error(
                            agent_client_protocol::Error::invalid_params(),
                        );
                    }
                    script
                        .sessions
                        .push(format!("resume:{}", request.session_id.0));
                    script.told.push(added(request.system_prompt.as_ref()));
                    script.cwd = request.cwd;
                    let response: ResumeSessionResponse = serde_json::from_value(json!({
                        "modes": modes(), "configOptions": settings(&script)
                    }))
                    .unwrap();
                    responder.respond(response)
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let script = Arc::clone(&script);
                async move |request: SetSessionModeRequest, responder, _cx| {
                    script.lock().modes.push(request.mode_id.0.to_string());
                    responder.respond(SetSessionModeResponse::new())
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let script = Arc::clone(&script);
                async move |request: SetSessionConfigOptionRequest, responder, _cx| {
                    let asked = serde_json::to_value(&request).unwrap();
                    let (id, value) = (
                        asked["configId"].as_str().unwrap().to_owned(),
                        asked["value"].as_str().unwrap().to_owned(),
                    );
                    let mut script = script.lock();
                    match id.as_str() {
                        "model" => script.model.clone_from(&value),
                        _ => script.effort.clone_from(&value),
                    }
                    script.options.push((id, value));
                    let response: SetSessionConfigOptionResponse = serde_json::from_value(
                        json!({ "configOptions": settings(&script) }),
                    )
                    .unwrap();
                    responder.respond(response)
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let script = Arc::clone(&script);
                async move |request: CloseSessionRequest, responder, _cx| {
                    script.lock().closed.push(request.session_id.0.to_string());
                    responder.respond(CloseSessionResponse::new())
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let (script, stop) = (Arc::clone(&script), Arc::clone(&stop));
                async move |request: PromptRequest, responder, cx: ConnectionTo<Client>| {
                    let work = play(
                        Arc::clone(&script),
                        Arc::clone(&stop),
                        cx.clone(),
                        request,
                        responder,
                    );
                    cx.spawn(work)
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_notification(
            {
                let (script, stop) = (Arc::clone(&script), Arc::clone(&stop));
                async move |_: CancelNotification, _cx| {
                    script.lock().cancelled += 1;
                    stop.notify_one();
                    Ok(())
                }
            },
            agent_client_protocol::on_receive_notification!(),
        )
        .connect_to(ByteStreams::new(writer.compat_write(), reader.compat()))
        .await;
    drop(served);
}

fn finder(installed: &'static [&'static str]) -> Finder {
    Arc::new(move |program: &str| {
        installed
            .contains(&program)
            .then(|| PathBuf::from(format!("/usr/bin/{program}")))
    })
}

struct Bench {
    service: Arc<AiService>,
    events: Arc<Events>,
    host: Arc<FakeHost>,
    script: Shared,
    workspace: tempfile::TempDir,
    state: tempfile::TempDir,
    provider: String,
}

impl Bench {
    fn service(
        state: &tempfile::TempDir,
        events: &Arc<Events>,
        host: &Arc<FakeHost>,
        script: &Shared,
        installed: &'static [&'static str],
    ) -> Arc<AiService> {
        let dial = {
            let script = Arc::clone(script);
            Arc::new(move |launch: &super::launch::Launch, _cwd: &Path| {
                script.lock().launches.push(launch.shown());
                let (ours_out, theirs_in) = tokio::io::duplex(1 << 16);
                let (theirs_out, ours_in) = tokio::io::duplex(1 << 16);
                tokio::spawn(agent(Arc::clone(&script), theirs_in, theirs_out));
                Ok(Wire::over(ours_out.compat_write(), ours_in.compat()))
            })
        };
        AiService::build_with(
            AiPaths {
                config_dir: state.path().join("config"),
                data_dir: state.path().join("data"),
                user_dir: state.path().join("user"),
                home_dir: None,
            },
            events.clone(),
            host.clone(),
            runtime(),
            AiOptions::default(),
            Arc::new(|_| None),
            Agents::new(finder(installed), dial),
        )
    }

    /// A service that has found Claude Code on the machine and added it.
    async fn new() -> Bench {
        let workspace = tempfile::tempdir().unwrap();
        std::fs::write(workspace.path().join("notes.txt"), "old\nsecond line\n").unwrap();
        let state = tempfile::tempdir().unwrap();
        let events = Arc::new(Events::default());
        let host = FakeHost::with_root(workspace.path());
        let script: Shared = Arc::new(Mutex::new(Script {
            model: "default".into(),
            effort: "default".into(),
            ..Script::default()
        }));
        let service = Bench::service(&state, &events, &host, &script, &["claude", "npx"]);
        service.detect_agents().await;
        let provider = service
            .providers()
            .into_iter()
            .find(|provider| provider.kind == ProviderKind::Agent)
            .expect("the agent that was found is a provider")
            .id;
        Bench {
            service,
            events,
            host,
            script,
            workspace,
            state,
            provider,
        }
    }

    fn request(&self, session: &str, text: &str, approval: ApprovalPolicy) -> AiSendRequest {
        AiSendRequest {
            session_id: session.into(),
            text: text.into(),
            attachments: Vec::new(),
            provider_id: self.provider.clone(),
            model: "default".into(),
            mode: AiMode::Agent,
            approval,
            effort: None,
            active_file: None,
        }
    }

    async fn turn(&self, text: &str, approval: ApprovalPolicy) -> (String, Vec<AiEvent>) {
        let session = self.service.create_session(None).unwrap().id;
        self.service
            .send(self.request(&session, text, approval))
            .await
            .unwrap();
        (session.clone(), self.events.rest(&session).await)
    }

    fn notes(&self) -> String {
        std::fs::read_to_string(self.workspace.path().join("notes.txt")).unwrap()
    }
}

/// Wait until the agent has been told what `seen` looks for: what nothing
/// depends on is sent without waiting for the answer.
async fn told(script: &Shared, what: &str, seen: impl Fn(&Script) -> bool) {
    for _ in 0..400 {
        if seen(&script.lock()) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    panic!("the agent was never told {what}");
}

fn text_of(events: &[AiEvent]) -> String {
    events
        .iter()
        .filter_map(|event| match event {
            AiEvent::TextDelta { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect()
}

fn ending(events: &[AiEvent]) -> (StopReason, Option<String>) {
    match events.last() {
        Some(AiEvent::TurnFinished { reason, error, .. }) => (*reason, error.clone()),
        other => panic!("the turn did not finish: {other:?}"),
    }
}

/// The last word on a call: its status and what it produced.
fn outcome(events: &[AiEvent], call: &str) -> (ToolStatus, String, Option<String>) {
    events
        .iter()
        .rev()
        .find_map(|event| match event {
            AiEvent::ToolResult {
                call_id,
                status,
                result,
            } if call_id == call => Some((*status, result.output.clone(), result.diff.clone())),
            _ => None,
        })
        .unwrap_or_else(|| panic!("no result for {call}: {events:#?}"))
}

#[tokio::test]
async fn agents_found_on_the_machine_are_added_and_one_removed_stays_removed() {
    let bench = Bench::new().await;
    let agents = bench.service.agents();
    assert_eq!(agents.len(), 5);
    let claude = &agents[0];
    assert_eq!(
        (claude.id.as_str(), claude.name.as_str()),
        (AGENT_CLAUDE, "Claude Code")
    );
    assert_eq!(claude.program.as_deref(), Some("/usr/bin/claude"));
    assert_eq!(
        claude.launch.as_deref(),
        Some("npx -y @agentclientprotocol/claude-agent-acp")
    );
    assert_eq!(claude.provider_id.as_deref(), Some(bench.provider.as_str()));
    // The others are not on this machine: they are known, and not added.
    let codex = &agents[1];
    assert_eq!(codex.id, AGENT_CODEX);
    assert!(
        agents[1..]
            .iter()
            .all(|agent| agent.program.is_none() && agent.provider_id.is_none())
    );
    let providers = bench.service.providers();
    assert_eq!(providers.len(), 1);
    assert_eq!(providers[0].name, "Claude Code");
    assert_eq!(providers[0].preset_id.as_deref(), Some(AGENT_CLAUDE));
    assert!(providers[0].enabled && providers[0].command.is_empty());
    // Before it has been asked, an agent has the one model it chooses itself.
    assert_eq!(providers[0].models.len(), 1);
    assert_eq!(providers[0].models[0].id, "default");

    // Looking again adds nothing twice…
    bench.service.detect_agents().await;
    assert_eq!(bench.service.providers().len(), 1);
    // …and what the user removed is not brought back.
    bench
        .service
        .delete_provider(&bench.provider)
        .await
        .unwrap();
    let after = bench.service.detect_agents().await;
    assert!(bench.service.providers().is_empty());
    assert!(after[0].program.is_some() && after[0].provider_id.is_none());
    // Added by hand, it is wanted again: also after the next look.
    bench
        .service
        .save_provider(ProviderInput {
            name: String::new(),
            kind: ProviderKind::Agent,
            preset_id: Some(AGENT_CLAUDE.into()),
            enabled: true,
            ..ProviderInput::default()
        })
        .await
        .unwrap();
    bench.service.detect_agents().await;
    let providers = bench.service.providers();
    assert_eq!(providers.len(), 1);
    assert_eq!(providers[0].name, "Claude Code");
}

#[tokio::test]
async fn an_agent_answers_in_its_own_harness() {
    let bench = Bench::new().await;
    let (session, events) = bench.turn("hello there", ApprovalPolicy::Ask).await;
    assert_eq!(ending(&events), (StopReason::Complete, None));
    assert_eq!(text_of(&events), "You said: hello there");
    // The agent was started once, the way its preset says…
    {
        let script = bench.script.lock();
        assert_eq!(
            script.launches,
            ["npx -y @agentclientprotocol/claude-agent-acp"]
        );
        assert_eq!(script.sessions, ["new:s1"]);
        assert_eq!(script.cwd, bench.workspace.path());
        assert_eq!(script.prompts, ["hello there"]);
        // …and put in the mode that asks before every change.
        assert_eq!(script.modes, ["default"]);
        assert!(script.options.is_empty(), "the model is the one it has");
    }
    // The user is told that it was started, and what it is.
    let (status, started, _) = outcome(&events, &format!("start-{}", message_of(&events)));
    assert_eq!(status, ToolStatus::Done);
    assert!(
        started.starts_with("Fake Agent 1.2.3, started with `npx"),
        "{started}"
    );
    // What it offers is now what the model picker offers.
    let provider = &bench.service.providers()[0];
    let models: Vec<&str> = provider
        .models
        .iter()
        .map(|model| model.id.as_str())
        .collect();
    assert_eq!(models, ["default", "small"]);
    assert_eq!(provider.models[1].efforts, ["low", "high"]);
    // The conversation is stored as any other.
    let stored = bench.service.session(&session).unwrap();
    assert_eq!(stored.messages.len(), 2);
    assert!(
        stored.messages[1]
            .parts
            .iter()
            .any(|part| matches!(part, AiPart::Text { text } if text == "You said: hello there"))
    );

    // The next message goes to the same session of the same process, with
    // the model and the level the user chose since.
    bench.events.clear();
    let mut next = bench.request(&session, "and again", ApprovalPolicy::Auto);
    next.model = "small".into();
    next.effort = Some("high".into());
    bench.service.send(next).await.unwrap();
    let events = bench.events.rest(&session).await;
    assert_eq!(text_of(&events), "You said: and again");
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, AiEvent::ToolCall { name, .. } if name == "agent_start")),
        "it runs already"
    );
    let script = bench.script.lock();
    assert_eq!(script.launches.len(), 1);
    assert_eq!(script.sessions, ["new:s1"]);
    assert_eq!(script.modes, ["default", "bypassPermissions"]);
    assert_eq!(
        script.options,
        [
            ("model".to_owned(), "small".to_owned()),
            ("effort".to_owned(), "high".to_owned())
        ]
    );
}

fn message_of(events: &[AiEvent]) -> String {
    events
        .iter()
        .find_map(|event| match event {
            AiEvent::MessageStarted { message_id, .. } => Some(message_id.clone()),
            _ => None,
        })
        .expect("a message was started")
}

#[tokio::test]
async fn what_an_agent_asks_is_put_to_the_user_with_its_own_answers() {
    let bench = Bench::new().await;
    let session = bench.service.create_session(None).unwrap().id;
    bench
        .service
        .send(bench.request(&session, "edit the notes", ApprovalPolicy::Ask))
        .await
        .unwrap();
    let events = bench
        .events
        .wait_for_ai(&session, "the agent to ask", |events| {
            events
                .iter()
                .any(|event| matches!(event, AiEvent::Choices { .. }))
        })
        .await;
    let choices = events
        .iter()
        .find_map(|event| match event {
            AiEvent::Choices { call_id, choices } if call_id == "t1" => Some(choices.clone()),
            _ => None,
        })
        .unwrap();
    let labels: Vec<&str> = choices.iter().map(|choice| choice.label.as_str()).collect();
    assert_eq!(labels, ["Yes", "Yes, and don't ask again", "No, keep it"]);
    assert_eq!(choices[1].kind, ChoiceKind::AllowAlways);
    // The card says what is about to change, and waits.
    let (status, _, diff) = outcome(&events, "t1");
    assert_eq!(status, ToolStatus::AwaitingApproval);
    let diff = diff.expect("the change is shown before it is made");
    assert!(diff.contains("--- a/notes.txt") && diff.contains("-old") && diff.contains("+new"));
    let card = events
        .iter()
        .find_map(|event| match event {
            AiEvent::ToolCall {
                call_id,
                name,
                summary,
                ..
            } if call_id == "t1" => Some((name.clone(), summary.clone())),
            _ => None,
        })
        .unwrap();
    assert_eq!(card, ("agent_edit".to_owned(), "Edit notes.txt".to_owned()));
    assert_eq!(
        bench.notes(),
        "old\nsecond line\n",
        "nothing has happened yet"
    );
    // An answer the agent does not offer is none.
    assert!(bench.service.choose(&session, "t1", "maybe").is_err());
    bench.service.choose(&session, "t1", "always").unwrap();
    let events = bench.events.rest(&session).await;
    assert_eq!(ending(&events), (StopReason::Complete, None));
    assert_eq!(text_of(&events), "Changed, answered with always.");
    assert_eq!(outcome(&events, "t1").0, ToolStatus::Done);
    assert_eq!(bench.notes(), "new\n");
    // Editors that show the file load it again.
    assert_eq!(
        bench.host.changed.lock().as_slice(),
        [bench.workspace.path().join("notes.txt")]
    );
    assert!(
        bench.service.choose(&session, "t1", "yes").is_err(),
        "nothing waits any more"
    );
}

#[tokio::test]
async fn the_three_usual_answers_find_the_agents_own() {
    let bench = Bench::new().await;
    let session = bench.service.create_session(None).unwrap().id;
    let asked = |events: &[AiEvent]| {
        events
            .iter()
            .any(|event| matches!(event, AiEvent::Choices { .. }))
    };
    // "Deny" is the agent's "no".
    bench
        .service
        .send(bench.request(&session, "edit the notes", ApprovalPolicy::Ask))
        .await
        .unwrap();
    bench
        .events
        .wait_for_ai(&session, "the agent to ask", asked)
        .await;
    bench
        .service
        .decide(&session, "t1", ToolDecision::Deny)
        .unwrap();
    let events = bench.events.rest(&session).await;
    assert_eq!(text_of(&events), "Left alone.");
    assert_eq!(outcome(&events, "t1").0, ToolStatus::Denied);
    assert_eq!(bench.notes(), "old\nsecond line\n");
    // "Allow" is its narrowest yes.
    bench.events.clear();
    bench
        .service
        .send(bench.request(&session, "edit the notes", ApprovalPolicy::Ask))
        .await
        .unwrap();
    bench
        .events
        .wait_for_ai(&session, "the agent to ask", asked)
        .await;
    bench
        .service
        .decide(&session, "t1", ToolDecision::AllowOnce)
        .unwrap();
    let events = bench.events.rest(&session).await;
    assert_eq!(text_of(&events), "Changed, answered with yes.");
}

#[tokio::test]
async fn the_policy_answers_where_it_says_yes() {
    let bench = Bench::new().await;
    let asks = |events: &[AiEvent]| {
        events
            .iter()
            .any(|event| matches!(event, AiEvent::Choices { .. }))
    };
    // Edits freely: a change goes ahead unasked…
    let (session, events) = bench.turn("edit the notes", ApprovalPolicy::AutoEdit).await;
    assert!(!asks(&events), "{events:#?}");
    assert_eq!(text_of(&events), "Changed, answered with yes.");
    assert_eq!(bench.script.lock().modes, ["acceptEdits"]);
    // …a command does not: switching to "never ask" while it waits lets it go.
    bench.events.clear();
    bench
        .service
        .send(bench.request(&session, "run the tests", ApprovalPolicy::AutoEdit))
        .await
        .unwrap();
    bench
        .events
        .wait_for_ai(&session, "the agent to ask", asks)
        .await;
    bench.service.set_approval(&session, ApprovalPolicy::Auto);
    let events = bench.events.rest(&session).await;
    assert_eq!(text_of(&events), "The tests pass.");
    let (status, output, _) = outcome(&events, "t2");
    assert_eq!(
        (status, output.as_str()),
        (ToolStatus::Done, "ok. 3 passed")
    );
    // Never ask: nothing asks.
    bench.events.clear();
    bench
        .service
        .send(bench.request(&session, "run the tests", ApprovalPolicy::Auto))
        .await
        .unwrap();
    let events = bench.events.rest(&session).await;
    assert!(!asks(&events));
    assert_eq!(text_of(&events), "The tests pass.");
    // "Answers only" puts the agent in its planning mode, and what it
    // still asks reaches the user whatever the policy.
    bench.events.clear();
    let mut request = bench.request(&session, "edit the notes", ApprovalPolicy::Auto);
    request.mode = AiMode::Ask;
    bench.service.send(request).await.unwrap();
    bench
        .events
        .wait_for_ai(&session, "the agent to ask", asks)
        .await;
    assert_eq!(
        bench.script.lock().modes.last().map(String::as_str),
        Some("plan")
    );
    bench.service.cancel(&session);
    assert_eq!(
        ending(&bench.events.rest(&session).await).0,
        StopReason::Cancelled
    );
}

#[tokio::test]
async fn stopping_tells_the_agent_and_the_session_lives_on() {
    let bench = Bench::new().await;
    let session = bench.service.create_session(None).unwrap().id;
    bench
        .service
        .send(bench.request(&session, "take your time", ApprovalPolicy::Ask))
        .await
        .unwrap();
    bench
        .events
        .wait_for_ai(&session, "the agent to begin", |events| {
            text_of(events) == "Working"
        })
        .await;
    bench.service.cancel(&session);
    let events = bench.events.rest(&session).await;
    assert_eq!(ending(&events), (StopReason::Cancelled, None));
    assert_eq!(bench.script.lock().cancelled, 1);
    assert!(!bench.service.is_busy(&session));
    // What follows goes to the session that was stopped, not to a new one.
    bench.events.clear();
    bench
        .service
        .send(bench.request(&session, "still there?", ApprovalPolicy::Ask))
        .await
        .unwrap();
    let events = bench.events.rest(&session).await;
    assert_eq!(text_of(&events), "You said: still there?");
    assert_eq!(bench.script.lock().sessions, ["new:s1"]);
}

#[tokio::test]
async fn a_conversation_is_taken_up_in_the_agents_own_session() {
    let mut bench = Bench::new().await;
    let (session, _) = bench
        .turn("remember the number seven", ApprovalPolicy::Ask)
        .await;
    // Quark is closed and opened again: another process of the agent.
    bench.service.shutdown().await;
    bench.service = Bench::service(
        &bench.state,
        &bench.events,
        &bench.host,
        &bench.script,
        &["claude", "npx"],
    );
    bench.events.clear();
    bench
        .service
        .send(bench.request(&session, "which number?", ApprovalPolicy::Ask))
        .await
        .unwrap();
    let events = bench.events.rest(&session).await;
    assert_eq!(text_of(&events), "You said: which number?");
    {
        let script = bench.script.lock();
        assert_eq!(script.launches.len(), 2);
        assert_eq!(script.sessions, ["new:s1", "resume:s1"]);
        // The agent knows the conversation: it is told the message alone.
        assert_eq!(script.prompts[1], "which number?");
    }

    // An agent that has lost the session starts a new one, and is told
    // what was said so far.
    bench.service.shutdown().await;
    bench.script.lock().forgetful = true;
    bench.service = Bench::service(
        &bench.state,
        &bench.events,
        &bench.host,
        &bench.script,
        &["claude", "npx"],
    );
    bench.events.clear();
    bench
        .service
        .send(bench.request(&session, "and now?", ApprovalPolicy::Ask))
        .await
        .unwrap();
    bench.events.rest(&session).await;
    let script = bench.script.lock();
    assert_eq!(script.sessions, ["new:s1", "resume:s1", "new:s3"]);
    let told = &script.prompts[2];
    assert!(
        told.starts_with("[Note from the IDE: this conversation began before"),
        "{told}"
    );
    assert!(told.contains("User: remember the number seven"), "{told}");
    assert!(
        told.contains("Assistant: You said: which number?"),
        "{told}"
    );
    assert!(told.ends_with("\n--\nand now?"), "{told}");
}

#[tokio::test]
async fn what_begins_with_a_slash_is_the_agents_to_read() {
    let bench = Bench::new().await;
    let (session, events) = bench
        .turn("/goal the tests pass", ApprovalPolicy::Ask)
        .await;
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, AiEvent::Goal { .. })),
        "the goal is the harness's own business"
    );
    assert_eq!(bench.script.lock().prompts, ["/goal the tests pass"]);
    assert!(bench.service.session(&session).unwrap().goal.is_none());
    // Nor is "/goal clear" taken away from it.
    bench.events.clear();
    bench
        .service
        .send(bench.request(&session, "/goal clear", ApprovalPolicy::Ask))
        .await
        .unwrap();
    bench.events.rest(&session).await;
    assert_eq!(bench.script.lock().prompts[1], "/goal clear");
}

#[tokio::test]
async fn thoughts_plans_titles_and_commands_are_passed_on() {
    let bench = Bench::new().await;
    let (session, events) = bench.turn("think first", ApprovalPolicy::Ask).await;
    assert!(
        events
            .iter()
            .any(|event| matches!(event, AiEvent::ReasoningDelta { text, .. } if text == "Hm."))
    );
    // The agent's name for the conversation is taken for its first turn.
    assert!(events.iter().any(
        |event| matches!(event, AiEvent::TitleChanged { title } if title == "Named by the agent")
    ));
    assert_eq!(
        bench.service.session(&session).unwrap().title,
        "Named by the agent"
    );
    let commands = bench.service.agent_commands(&bench.provider);
    assert_eq!(commands.len(), 2);
    assert_eq!(
        (commands[0].name.as_str(), commands[0].hint.as_deref()),
        ("review", None)
    );
    assert_eq!(commands[1].hint.as_deref(), Some("what must be true"));

    bench.events.clear();
    bench
        .service
        .send(bench.request(&session, "make a plan", ApprovalPolicy::Ask))
        .await
        .unwrap();
    let events = bench.events.rest(&session).await;
    let plan = format!("plan-{}", message_of(&events));
    let (status, list, _) = outcome(&events, &plan);
    assert_eq!(status, ToolStatus::Done);
    assert_eq!(list, "[x] Read\n[x] Write");
    let summaries: Vec<&str> = events
        .iter()
        .filter_map(|event| match event {
            AiEvent::ToolCall {
                call_id, summary, ..
            } if *call_id == plan => Some(summary.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(summaries, ["Plan: 0 of 2 done", "Plan: 2 of 2 done"]);
}

#[tokio::test]
async fn files_go_through_the_editor_when_the_agent_asks_quark_for_them() {
    let bench = Bench::new().await;
    let notes = bench.workspace.path().join("notes.txt");
    // What is open in an editor wins over what is on disk.
    bench
        .host
        .documents
        .lock()
        .insert(notes, "first\nunsaved second line\nthird\n".into());
    let (session, events) = bench
        .turn("write through the editor", ApprovalPolicy::Ask)
        .await;
    assert_eq!(ending(&events), (StopReason::Complete, None));
    assert_eq!(text_of(&events), "Read: unsaved second line");
    let out = bench.workspace.path().join("out.txt");
    assert_eq!(
        std::fs::read_to_string(&out).unwrap(),
        "written by the agent\n"
    );
    assert_eq!(
        bench.host.changed.lock().as_slice(),
        std::slice::from_ref(&out)
    );
    // What it wrote through Quark can be undone like the assistant's own.
    let stored = bench.service.session(&session).unwrap();
    assert_eq!(stored.checkpoints.len(), 1);
    assert_eq!(
        stored.checkpoints[0].files,
        [out.to_string_lossy().into_owned()]
    );
    bench.service.undo_changes(&session).await.unwrap();
    assert!(!out.exists());
}

#[tokio::test]
async fn an_agent_that_is_not_signed_in_says_how_to() {
    let bench = Bench::new().await;
    bench.script.lock().signed_out = true;
    let (_, events) = bench.turn("hello", ApprovalPolicy::Ask).await;
    let (reason, error) = ending(&events);
    assert_eq!(reason, StopReason::Error);
    let error = error.unwrap();
    assert!(
        error.starts_with("Claude Code is not signed in."),
        "{error}"
    );
    assert!(error.contains("Run `claude` in a terminal"), "{error}");
    // The test of the Providers page says the same.
    let probe = bench.service.probe_provider(&bench.provider).await.unwrap();
    assert!(!probe.ok);
    assert!(
        probe.message.contains("is not signed in"),
        "{}",
        probe.message
    );
    bench.script.lock().signed_out = false;
    let probe = bench.service.probe_provider(&bench.provider).await.unwrap();
    assert!(probe.ok, "{}", probe.message);
    assert_eq!(
        probe.message,
        "Started Fake Agent 1.2.3. 2 models are available."
    );
    assert_eq!(probe.models.len(), 2);
    // The session it was asked in is closed again.
    told(&bench.script, "to close the session", |script| {
        script.closed.len() == 1
    })
    .await;
}

#[tokio::test]
async fn an_agent_needs_a_folder_and_a_way_to_start() {
    let bench = Bench::new().await;
    *bench.host.root.lock() = None;
    let (_, events) = bench.turn("hello", ApprovalPolicy::Ask).await;
    let (reason, error) = ending(&events);
    assert_eq!(reason, StopReason::Error);
    assert_eq!(
        error.as_deref(),
        Some("Open a folder first: Claude Code works on the files of a project.")
    );
    assert!(bench.script.lock().launches.is_empty());

    // Found, but with nothing to start it: the message says what to install.
    let state = tempfile::tempdir().unwrap();
    let service = Bench::service(
        &state,
        &bench.events,
        &bench.host,
        &bench.script,
        &["codex"],
    );
    *bench.host.root.lock() = Some(bench.workspace.path().to_owned());
    let found = service.detect_agents().await;
    assert!(found[1].program.is_some() && found[1].launch.is_none());
    let provider = service.providers()[0].id.clone();
    let session = service.create_session(None).unwrap().id;
    bench.events.clear();
    service
        .send(AiSendRequest {
            provider_id: provider,
            ..bench.request(&session, "hello", ApprovalPolicy::Ask)
        })
        .await
        .unwrap();
    let (reason, error) = ending(&bench.events.rest(&session).await);
    assert_eq!(reason, StopReason::Error);
    let error = error.unwrap();
    assert!(
        error.contains("npm install -g @agentclientprotocol/codex-acp"),
        "{error}"
    );
}

#[tokio::test]
async fn without_a_level_chosen_an_agent_goes_back_to_its_own() {
    let bench = Bench::new().await;
    let session = bench.service.create_session(None).unwrap().id;
    for effort in [Some("high"), None] {
        let mut request = bench.request(&session, "hello", ApprovalPolicy::Ask);
        request.effort = effort.map(str::to_owned);
        bench.events.clear();
        bench.service.send(request).await.unwrap();
        bench.events.rest(&session).await;
    }
    let level = |value: &str| ("effort".to_owned(), value.to_owned());
    assert_eq!(
        bench.script.lock().options,
        [level("high"), level("default")]
    );

    // One without a word for its own choice gets the level it began with.
    let bench = Bench::new().await;
    {
        let mut script = bench.script.lock();
        script.levels = Some(json!([
            { "value": "off", "name": "Off" },
            { "value": "low", "name": "Low" }, { "value": "high", "name": "High" } ]));
        script.effort = "low".into();
    }
    let session = bench.service.create_session(None).unwrap().id;
    for effort in [None, Some("high"), None] {
        let mut request = bench.request(&session, "hello", ApprovalPolicy::Ask);
        request.effort = effort.map(str::to_owned);
        bench.events.clear();
        bench.service.send(request).await.unwrap();
        bench.events.rest(&session).await;
    }
    assert_eq!(bench.script.lock().options, [level("high"), level("low")]);
}

#[tokio::test]
async fn an_agent_that_never_asks_works_only_where_nothing_is_to_be_asked() {
    let bench = Bench::new().await;
    let state = tempfile::tempdir().unwrap();
    let service = Bench::service(
        &state,
        &bench.events,
        &bench.host,
        &bench.script,
        &["pi", "npx"],
    );
    let pi = service
        .save_provider(ProviderInput {
            kind: ProviderKind::Agent,
            preset_id: Some(AGENT_PI.into()),
            enabled: true,
            ..ProviderInput::default()
        })
        .await
        .unwrap();
    assert_eq!(pi.name, "Pi");
    let session = service.create_session(None).unwrap().id;
    for (mode, approval) in [
        (AiMode::Ask, ApprovalPolicy::Auto),
        (AiMode::Agent, ApprovalPolicy::Ask),
        (AiMode::Agent, ApprovalPolicy::AutoEdit),
    ] {
        bench.events.clear();
        service
            .send(AiSendRequest {
                provider_id: pi.id.clone(),
                mode,
                ..bench.request(&session, "hello", approval)
            })
            .await
            .unwrap();
        let (reason, error) = ending(&bench.events.rest(&session).await);
        assert_eq!(reason, StopReason::Error);
        assert!(error.unwrap().contains("Never ask"));
    }
    // Nor does it write a commit message: nothing would hold it back.
    *bench.host.pending.lock() = Some(PendingChanges {
        files: vec!["notes.txt".into()],
        diff: "+++ b/notes.txt\n+new\n".into(),
        ..PendingChanges::default()
    });
    let refused = service
        .commit_message(AiCommitRequest {
            provider_id: pi.id.clone(),
            model: "default".into(),
        })
        .await
        .unwrap_err();
    assert!(refused.message.contains("without asking"), "{refused:?}");
    assert!(bench.script.lock().launches.is_empty(), "never started");

    // Where nothing is to be asked, it works like any other…
    bench.events.clear();
    service
        .send(AiSendRequest {
            provider_id: pi.id.clone(),
            ..bench.request(&session, "take your time", ApprovalPolicy::Auto)
        })
        .await
        .unwrap();
    told(&bench.script, "to begin", |script| {
        !script.prompts.is_empty()
    })
    .await;
    assert_eq!(bench.script.lock().launches, ["npx -y pi-acp"]);
    // …until the user wants to be asked again: then it is stopped.
    service.set_approval(&session, ApprovalPolicy::Ask);
    let (reason, error) = ending(&bench.events.rest(&session).await);
    assert_eq!(reason, StopReason::Error);
    assert!(error.unwrap().contains("Never ask"));
    assert_eq!(bench.script.lock().cancelled, 1);
}

#[tokio::test]
async fn an_agent_writes_the_commit_message_without_acting() {
    let bench = Bench::new().await;
    *bench.host.pending.lock() = Some(PendingChanges {
        files: vec!["notes.txt".into()],
        diff: "+++ b/notes.txt\n+new\n".into(),
        ..PendingChanges::default()
    });
    bench
        .service
        .set_co_author(Some("Co-Authored-By: {model}".into()));
    let message = bench
        .service
        .commit_message(AiCommitRequest {
            provider_id: bench.provider.clone(),
            model: "default".into(),
        })
        .await
        .unwrap();
    // The fence it answered in is gone, and it is credited by its name.
    assert_eq!(message, "Add the notes\n\nCo-Authored-By: Claude Code");
    {
        let script = bench.script.lock();
        assert!(script.prompts[0].contains("commit message") && script.prompts[0].contains("+new"));
        // Asked in the mode in which it changes nothing, in a session of
        // the errand's own, which is closed after it.
        assert_eq!(script.modes, ["plan"]);
    }
    told(&bench.script, "to close the session", |script| {
        script.closed.len() == 1
    })
    .await;
    // No conversation came of it.
    assert!(bench.service.sessions(None).is_empty());
}

/// A conversation with a real agent, for trying one out by hand:
///
/// ```sh
/// QUARK_ACP_AGENT="npx -y @agentclientprotocol/claude-agent-acp" \
///     QUARK_ACP_FOLDER=/some/project QUARK_ACP_SAY="What is in this folder?" \
///     cargo test -p quark-ai real_agent -- --ignored --nocapture
/// ```
///
/// It uses the sign-in the agent has on this machine, so it is never run
/// with the other tests.
#[tokio::test]
#[ignore = "talks to a real agent, with the user's account"]
async fn real_agent() {
    let Ok(command) = std::env::var("QUARK_ACP_AGENT") else {
        eprintln!("QUARK_ACP_AGENT is not set: nothing to try.");
        return;
    };
    let folder = std::env::var("QUARK_ACP_FOLDER").expect("QUARK_ACP_FOLDER names a folder");
    let said = std::env::var("QUARK_ACP_SAY").unwrap_or_else(|_| "Say hello.".into());
    let state = tempfile::tempdir().unwrap();
    let events = Arc::new(Events::default());
    let host = FakeHost::with_root(Path::new(&folder));
    let service = AiService::build(
        AiPaths {
            config_dir: state.path().join("config"),
            data_dir: state.path().join("data"),
            user_dir: state.path().join("user"),
            home_dir: None,
        },
        events.clone(),
        host,
        runtime(),
        AiOptions::default(),
        Arc::new(|_| None),
    );
    let provider = service
        .save_provider(ProviderInput {
            name: "Real agent".into(),
            kind: ProviderKind::Agent,
            command,
            enabled: true,
            ..ProviderInput::default()
        })
        .await
        .unwrap();
    let session = service.create_session(None).unwrap().id;
    let mode = match std::env::var("QUARK_ACP_MODE").as_deref() {
        Ok("agent") => AiMode::Agent,
        _ => AiMode::Ask,
    };
    service
        .send(AiSendRequest {
            session_id: session.clone(),
            text: said,
            attachments: Vec::new(),
            provider_id: provider.id.clone(),
            model: std::env::var("QUARK_ACP_MODEL").unwrap_or_else(|_| "default".into()),
            mode,
            approval: ApprovalPolicy::Auto,
            effort: None,
            active_file: None,
        })
        .await
        .unwrap();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(300);
    let finished = loop {
        let events = events.ai(&session);
        if events
            .iter()
            .any(|event| matches!(event, AiEvent::TurnFinished { .. }))
        {
            break events;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the agent took too long"
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    };
    for event in &finished {
        match event {
            AiEvent::TextDelta { .. } | AiEvent::ReasoningDelta { .. } => {}
            other => eprintln!("{other:?}"),
        }
    }
    eprintln!("--- said:\n{}", text_of(&finished));
    let provider = service
        .providers()
        .into_iter()
        .find(|known| known.id == provider.id)
        .unwrap();
    let models: Vec<&str> = provider
        .models
        .iter()
        .map(|model| model.id.as_str())
        .collect();
    eprintln!("--- models: {models:?}");
    eprintln!(
        "--- commands: {:?}",
        service
            .agent_commands(&provider.id)
            .iter()
            .map(|command| command.name.as_str())
            .collect::<Vec<_>>()
    );
    service.shutdown().await;
}

#[tokio::test]
async fn an_agent_that_does_not_read_agents_md_is_handed_it() {
    let bench = Bench::new().await;
    let root = bench.workspace.path();
    // Nothing to hand over, nothing is said.
    bench.turn("hello", ApprovalPolicy::Ask).await;
    assert_eq!(bench.script.lock().told, [None]);

    std::fs::write(
        root.join("AGENTS.md"),
        "Run `cargo fmt` before you finish.\n",
    )
    .unwrap();
    std::fs::create_dir_all(root.join("web")).unwrap();
    std::fs::write(root.join("web/AGENTS.md"), "Tabs, not spaces.\n").unwrap();
    bench
        .service
        .files_changed(&[root.join("web/AGENTS.md").to_string_lossy().into_owned()]);
    bench.turn("hello again", ApprovalPolicy::Ask).await;
    let told = bench.script.lock().told[1]
        .clone()
        .expect("Claude Code is handed the file");
    assert!(
        told.contains("# Project instructions (AGENTS.md)\n\nRun `cargo fmt` before you finish."),
        "{told}"
    );
    assert!(told.contains("- web/AGENTS.md\n"), "{told}");
    assert!(told.contains("the closest AGENTS.md above it counts"));
    // A session that is taken up again is told as well: a new process of
    // the agent knows nothing of what the old one was told.
    bench.service.shutdown().await;
    let session = bench.service.sessions(None)[0].id.clone();
    let service = Bench::service(
        &bench.state,
        &bench.events,
        &bench.host,
        &bench.script,
        &["claude", "npx"],
    );
    bench.events.clear();
    service
        .send(bench.request(&session, "and once more", ApprovalPolicy::Ask))
        .await
        .unwrap();
    bench.events.rest(&session).await;
    {
        let script = bench.script.lock();
        assert!(script.sessions.last().unwrap().starts_with("resume:"));
        assert!(
            script
                .told
                .last()
                .unwrap()
                .as_deref()
                .is_some_and(|told| told.contains("cargo fmt"))
        );
    }

    // A CLAUDE.md that names the file brings it along: Claude Code reads
    // that one itself, and nothing is said twice.
    std::fs::write(root.join("CLAUDE.md"), "@AGENTS.md\n").unwrap();
    let (_, events) = {
        let session = service.create_session(None).unwrap().id;
        service
            .send(bench.request(&session, "hello", ApprovalPolicy::Ask))
            .await
            .unwrap();
        (session.clone(), bench.events.rest(&session).await)
    };
    assert_eq!(ending(&events).0, StopReason::Complete);
    assert_eq!(bench.script.lock().told.last().unwrap(), &None);
}

#[tokio::test]
async fn an_agent_that_reads_agents_md_itself_is_left_to_it() {
    let workspace = tempfile::tempdir().unwrap();
    std::fs::write(workspace.path().join("AGENTS.md"), "Be brief.\n").unwrap();
    let state = tempfile::tempdir().unwrap();
    let events = Arc::new(Events::default());
    let host = FakeHost::with_root(workspace.path());
    let script: Shared = Arc::new(Mutex::new(Script {
        model: "default".into(),
        effort: "default".into(),
        ..Script::default()
    }));
    let service = Bench::service(&state, &events, &host, &script, &["codex", "codex-acp"]);
    let found = service.detect_agents().await;
    assert_eq!(found[1].launch.as_deref(), Some("codex-acp"));
    let codex = service.providers()[0].clone();
    assert_eq!(
        (codex.name.as_str(), codex.preset_id.as_deref()),
        ("Codex", Some(AGENT_CODEX))
    );
    let session = service.create_session(None).unwrap().id;
    let send = |provider: &str, text: &str| AiSendRequest {
        session_id: session.clone(),
        text: text.into(),
        attachments: Vec::new(),
        provider_id: provider.into(),
        model: String::new(),
        mode: AiMode::Agent,
        approval: ApprovalPolicy::Ask,
        effort: None,
        active_file: None,
    };
    service.send(send(&codex.id, "hello")).await.unwrap();
    events.rest(&session).await;
    assert_eq!(script.lock().told, [None], "Codex reads the file by itself");
    assert_eq!(script.lock().launches, ["codex-acp"]);

    // An agent Quark does not know by name is handed the file: said twice
    // does no harm, not said at all would.
    let other = service
        .save_provider(ProviderInput {
            name: "Other agent".into(),
            kind: ProviderKind::Agent,
            command: "other-agent --acp".into(),
            enabled: true,
            ..ProviderInput::default()
        })
        .await
        .unwrap();
    events.clear();
    service.send(send(&other.id, "hello")).await.unwrap();
    events.rest(&session).await;
    let script = script.lock();
    assert_eq!(script.launches[1], "other-agent --acp");
    assert!(
        script.told[1]
            .as_deref()
            .is_some_and(|told| told.contains("Be brief."))
    );
    // Another agent is another session: the conversation's earlier one is
    // not this agent's to take up, and it is told what was said.
    assert_eq!(script.sessions.len(), 2);
    assert!(
        script.prompts[1].contains("User: hello"),
        "{}",
        script.prompts[1]
    );
}

/// What was told about making the conversation shorter, in order.
fn compactions(events: &[AiEvent]) -> Vec<(CompactionState, String)> {
    events
        .iter()
        .filter_map(|event| match event {
            AiEvent::Compaction { compaction, .. } => {
                Some((compaction.state, compaction.text.clone()))
            }
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn an_agent_that_sums_the_conversation_up_is_seen_doing_it() {
    let bench = Bench::new().await;
    let (session, events) = bench.turn("sum it up", ApprovalPolicy::Ask).await;
    assert!(
        bench.script.lock().shows_compaction,
        "an agent tells only a client that asks for it"
    );
    use CompactionState::{Done, Failed, Running};
    assert_eq!(
        compactions(&events),
        [
            (Running, String::new()),
            (Done, "We read the notes.".to_owned()),
            (Running, String::new()),
            (Failed, "Not enough to sum up.".to_owned()),
            (Running, String::new()),
            // The agent finished its turn without a word about this one.
            (Done, String::new()),
        ]
    );
    let stored = bench.service.session(&session).unwrap();
    let shown: Vec<&str> = stored.messages[1]
        .parts
        .iter()
        .map(|part| match part {
            AiPart::Compaction { compaction } => compaction.id.as_str(),
            AiPart::Text { text } => text.as_str(),
            _ => "",
        })
        .filter(|shown| !shown.is_empty())
        .collect();
    assert_eq!(shown, ["k1", "k2", "k3", "Going on."]);
}

#[tokio::test]
async fn an_agent_that_does_not_say_so_is_known_by_its_window() {
    let bench = Bench::new().await;
    let (session, events) = bench
        .turn("fill the window: 170000", ApprovalPolicy::Ask)
        .await;
    assert_eq!(compactions(&events), []);
    // The session lives on between turns, and so does what it took.
    for (used, seen) in [(176_000, 0), (30_000, 1), (45_000, 0), (12_000, 0)] {
        bench.events.clear();
        let text = format!("fill the window: {used}");
        bench
            .service
            .send(bench.request(&session, &text, ApprovalPolicy::Ask))
            .await
            .unwrap();
        let events = bench.events.rest(&session).await;
        assert_eq!(compactions(&events).len(), seen, "at {used}");
    }
}
