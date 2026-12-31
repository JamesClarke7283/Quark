// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! The harness end to end: providers, turns, approvals and sign-in against
//! mock servers.

use std::{path::Path, sync::Arc, time::Duration};

use quark_protocol::{
    ErrorKind,
    ai::{
        AiAttachment, AiCheckpoint, AiEvent, AiMode, AiPart, AiSendRequest, ApprovalPolicy,
        AuthState, CompactionState, McpScope, McpServerInput, McpState, ProviderInput,
        ProviderKind, SkillScope, StopReason, ToolDecision, ToolStatus,
    },
    events,
};
use serde_json::{Value, json};

use crate::{
    AiOptions, AiPaths, AiService,
    oauth::tests::{IssuerKey, claims, query_of, visit},
    providers::EnvLookup,
    testing::{Events, FakeHost, MockServer, Reply, closed_port_url, play_mcp, runtime, sse},
};

struct Bench {
    service: Arc<AiService>,
    events: Arc<Events>,
    host: Arc<FakeHost>,
    server: MockServer,
    workspace: tempfile::TempDir,
    state: tempfile::TempDir,
    provider: String,
}

fn no_env() -> EnvLookup {
    Arc::new(|_| None)
}

impl Bench {
    async fn new() -> Bench {
        let server = MockServer::start().await;
        let workspace = tempfile::tempdir().unwrap();
        let state = tempfile::tempdir().unwrap();
        let events = Arc::new(Events::default());
        let host = FakeHost::with_root(workspace.path());
        let service = Bench::service(&state, &events, &host, &server, false);
        let provider = service
            .save_provider(ProviderInput {
                name: "Mock".into(),
                kind: ProviderKind::OpenAiCompatible,
                base_url: server.url("/v1"),
                api_key: Some("sk-test".into()),
                enabled: true,
                ..ProviderInput::default()
            })
            .await
            .unwrap()
            .id;
        Bench {
            service,
            events,
            host,
            server,
            workspace,
            state,
            provider,
        }
    }

    fn service(
        state: &tempfile::TempDir,
        events: &Arc<Events>,
        host: &Arc<FakeHost>,
        server: &MockServer,
        generate_titles: bool,
    ) -> Arc<AiService> {
        AiService::build(
            AiPaths {
                config_dir: state.path().join("config"),
                data_dir: state.path().join("data"),
                user_dir: state.path().join("user"),
                home_dir: None,
            },
            events.clone(),
            host.clone(),
            runtime(),
            AiOptions {
                chatgpt_issuer: server.url(""),
                chatgpt_api_base: server.url("/v1"),
                generate_titles,
                ..AiOptions::default()
            },
            no_env(),
        )
    }

    fn request(&self, session: &str, text: &str, approval: ApprovalPolicy) -> AiSendRequest {
        AiSendRequest {
            session_id: session.into(),
            text: text.into(),
            attachments: Vec::new(),
            provider_id: self.provider.clone(),
            model: "test-model".into(),
            mode: AiMode::Agent,
            approval,
            effort: None,
            active_file: None,
        }
    }

    fn enqueue(&self, chunks: &[Value]) {
        self.server
            .enqueue("/v1/chat/completions", Reply::sse(&sse(chunks)));
    }

    /// Start a turn in a new session and wait for it to end.
    async fn turn(&self, text: &str, approval: ApprovalPolicy) -> (String, Vec<AiEvent>) {
        let session = self.service.create_session(None).unwrap().id;
        self.service
            .send(self.request(&session, text, approval))
            .await
            .unwrap();
        let events = self.events.turn(&session).await;
        (session, events)
    }
}

fn delta(delta: Value) -> Value {
    json!({ "id": "c1", "object": "chat.completion.chunk", "choices": [{ "index": 0, "delta": delta }] })
}

fn finish(reason: &str) -> Value {
    json!({ "choices": [{ "index": 0, "delta": {}, "finish_reason": reason }] })
}

fn usage(input: u64, output: u64) -> Value {
    json!({ "choices": [], "usage": { "prompt_tokens": input, "completion_tokens": output, "total_tokens": input + output } })
}

fn call(id: &str, name: &str, args: Value) -> Value {
    delta(
        json!({ "tool_calls": [{ "index": 0, "id": id, "type": "function", "function": { "name": name, "arguments": args.to_string() } }] }),
    )
}

/// The names of the events, with deltas of one kind in a row counted once.
fn shape(events: &[AiEvent]) -> Vec<&'static str> {
    let mut names: Vec<&'static str> = Vec::new();
    for event in events {
        let name = match event {
            AiEvent::UserMessage { .. } => "user",
            AiEvent::MessageStarted { .. } => "started",
            AiEvent::TextDelta { .. } => "text",
            AiEvent::ReasoningDelta { .. } => "reasoning",
            AiEvent::ToolCallStarted { .. } => "call-started",
            AiEvent::ToolCall { .. } => "call",
            AiEvent::ToolStatus { .. } => "status",
            AiEvent::ToolResult { .. } => "result",
            AiEvent::Compaction { .. } => "compaction",
            AiEvent::MessageFinished { .. } => "finished",
            AiEvent::TitleChanged { .. } => "title",
            AiEvent::MessagesRemoved { .. } => "removed",
            AiEvent::Checkpoints { .. } => "checkpoints",
            AiEvent::Goal { .. } => "goal",
            AiEvent::Queue { .. } => "queue",
            AiEvent::Choices { .. } => "choices",
            AiEvent::TurnFinished { .. } => "turn-finished",
        };
        if matches!(name, "text" | "reasoning") && names.last() == Some(&name) {
            continue;
        }
        names.push(name);
    }
    names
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

fn last(events: &[AiEvent]) -> (StopReason, Option<String>) {
    match events.last() {
        Some(AiEvent::TurnFinished { reason, error, .. }) => (*reason, error.clone()),
        other => panic!("the turn did not finish: {other:?}"),
    }
}

#[tokio::test]
async fn a_turn_reads_a_file_and_answers() {
    let mut bench = Bench::new().await;
    // This one names its conversations, as the application does.
    bench.service = Bench::service(
        &bench.state,
        &bench.events,
        &bench.host,
        &bench.server,
        true,
    );
    std::fs::write(
        bench.workspace.path().join("notes.txt"),
        "The password is swordfish.\n",
    )
    .unwrap();
    bench.enqueue(&[
        delta(json!({ "role": "assistant", "reasoning_content": "I should look." })),
        delta(json!({ "content": "Let me check." })),
        call("call_1", "read_file", json!({ "path": "notes.txt" })),
        finish("tool_calls"),
        usage(100, 20),
    ]);
    bench.enqueue(&[
        delta(json!({ "content": "It is " })),
        delta(json!({ "content": "swordfish." })),
        finish("stop"),
        usage(150, 5),
    ]);
    bench.enqueue(&[
        delta(json!({ "content": "\"Finding the password.\"" })),
        finish("stop"),
    ]);

    let (session, events) = bench
        .turn(
            "What is the password?\nLook in notes.txt.",
            ApprovalPolicy::Ask,
        )
        .await;
    assert_eq!(
        shape(&events),
        [
            "user",
            "title",
            "started",
            "reasoning",
            "text",
            "call-started",
            "call",
            "finished",
            "status",
            "result",
            "started",
            "text",
            "finished",
            "turn-finished"
        ]
    );
    assert_eq!(last(&events), (StopReason::Complete, None));
    assert_eq!(text_of(&events), "Let me check.It is swordfish.");
    let AiEvent::ToolCall {
        call_id,
        name,
        summary,
        status,
        ..
    } = &events[6]
    else {
        panic!("{:?}", events[6]);
    };
    assert_eq!(
        (call_id.as_str(), name.as_str(), summary.as_str()),
        ("call_1", "read_file", "Read notes.txt")
    );
    assert_eq!(*status, ToolStatus::Pending);
    // Reading needs nobody's consent, even when everything else asks.
    assert!(matches!(
        &events[8],
        AiEvent::ToolStatus {
            status: ToolStatus::Running,
            ..
        }
    ));
    let AiEvent::ToolResult { status, result, .. } = &events[9] else {
        panic!("{:?}", events[9]);
    };
    assert_eq!(*status, ToolStatus::Done);
    assert!(result.ok && result.output.contains("swordfish"));

    // The second request carries the call and its result back.
    let requests = bench
        .server
        .wait_for_requests("/v1/chat/completions", 2)
        .await;
    assert_eq!(requests[0].header("authorization"), Some("Bearer sk-test"));
    assert!(requests[0].query_pairs().is_empty());
    assert!(requests[0].text().contains("\"test-model\""));
    let first = requests[0].json();
    assert_eq!(first["model"], "test-model");
    assert_eq!(first["stream"], true);
    assert!(
        first["tools"]
            .as_array()
            .unwrap()
            .iter()
            .any(|tool| tool["function"]["name"] == "edit_file")
    );
    assert!(
        first["messages"][0]["content"]
            .as_str()
            .unwrap()
            .contains("Quark's built-in coding assistant")
    );
    assert_eq!(
        first["messages"][1]["content"],
        "What is the password?\nLook in notes.txt."
    );
    let second = requests[1].json();
    let messages = second["messages"].as_array().unwrap();
    assert_eq!(messages[2]["role"], "assistant");
    assert_eq!(messages[2]["tool_calls"][0]["id"], "call_1");
    assert_eq!(messages[3]["role"], "tool");
    assert_eq!(messages[3]["tool_call_id"], "call_1");
    assert!(
        messages[3]["content"]
            .as_str()
            .unwrap()
            .contains("     1\tThe password is swordfish.")
    );

    // The model's title replaces the first line once the turn is over.
    bench
        .events
        .wait_for_ai(&session, "the model's title", |events| {
            events
                .iter()
                .filter(|event| matches!(event, AiEvent::TitleChanged { .. }))
                .count()
                == 2
        })
        .await;
    let stored = bench.service.session(&session).unwrap();
    assert_eq!(stored.title, "Finding the password");
    assert_eq!(stored.messages.len(), 3);
    assert_eq!(stored.usage.input, 250);
    assert_eq!(stored.usage.output, 25);
    assert!(
        matches!(&stored.messages[1].parts[0], AiPart::Reasoning { text } if text == "I should look.")
    );
    assert!(matches!(
        &stored.messages[1].parts[2],
        AiPart::ToolCall { status: ToolStatus::Done, result: Some(result), .. } if result.ok
    ));
    assert!(!bench.service.is_busy(&session));

    // Conversations survive a restart and are listed newest first.
    let other = bench
        .service
        .create_session(Some("/somewhere/else".into()))
        .unwrap();
    let reopened = Bench::service(
        &bench.state,
        &bench.events,
        &bench.host,
        &bench.server,
        false,
    );
    assert_eq!(reopened.session(&session).unwrap(), stored);
    let listed = reopened.sessions(None);
    assert_eq!(listed.len(), 2);
    assert_eq!(
        listed
            .iter()
            .find(|summary| summary.id == session)
            .unwrap()
            .message_count,
        3
    );
    assert_eq!(reopened.sessions(Some("/somewhere/else"))[0].id, other.id);
    reopened.rename_session(&other.id, "  Renamed  ").unwrap();
    assert_eq!(reopened.session(&other.id).unwrap().title, "Renamed");
    assert!(reopened.rename_session(&other.id, " ").is_err());
    reopened.delete_session(&other.id).unwrap();
    assert!(reopened.session(&other.id).is_err());
    assert!(reopened.session("../../etc/passwd").is_err());
    assert_eq!(
        reopened.providers()[0].auth,
        AuthState::ApiKey {
            source: "stored".into()
        }
    );
}

#[tokio::test]
async fn a_turn_brings_what_the_user_pointed_at_and_uses_an_mcp_server() {
    let bench = Bench::new().await;
    let root = bench.workspace.path();
    std::fs::create_dir_all(root.join("src/tools")).unwrap();
    std::fs::write(root.join("src/lib.rs"), "pub fn answer() -> u32 { 42 }\n").unwrap();
    std::fs::write(root.join("src/tools/mod.rs"), "").unwrap();
    crate::skills::tests::write_skill(
        &root.join(".quark/skills"),
        "release-notes",
        "---\nname: release-notes\ndescription: Write release notes from the Git log.\n---\n\nList the changes, newest first.\n",
    );
    let skills = bench.service.skills();
    assert_eq!(skills.len(), 1);
    assert_eq!(skills[0].name, "release-notes");
    assert_eq!(skills[0].scope, SkillScope::Workspace);

    // An MCP server the user connected.
    let calls = play_mcp(&bench.server, "/mcp", false);
    bench
        .service
        .mcp_save(McpServerInput {
            name: "fake".into(),
            scope: McpScope::User,
            config: json!({ "type": "http", "url": bench.server.url("/mcp") }),
        })
        .unwrap();
    assert_eq!(bench.service.mcp_overview().servers.len(), 1);

    bench.enqueue(&[
        call("c1", "mcp__fake__echo", json!({ "text": "hello" })),
        finish("tool_calls"),
    ]);
    bench.enqueue(&[delta(json!({ "content": "Done." })), finish("stop")]);
    let session = bench.service.create_session(None).unwrap().id;
    bench
        .service
        .send(bench.request(
            &session,
            "Use $release-notes on @src/lib.rs, and look at @src/ too.",
            ApprovalPolicy::Ask,
        ))
        .await
        .unwrap();
    // A server's tool acts, whatever it does: the user is asked first.
    bench
        .events
        .wait_for_ai(&session, "the MCP call to wait for approval", |events| {
            events.iter().any(|event| {
                matches!(event, AiEvent::ToolStatus { call_id, status: ToolStatus::AwaitingApproval } if call_id == "c1")
            })
        })
        .await;
    assert!(calls.lock().is_empty());
    bench
        .service
        .decide(&session, "c1", ToolDecision::AllowOnce)
        .unwrap();
    let events = bench.events.turn(&session).await;
    assert_eq!(last(&events), (StopReason::Complete, None));
    assert_eq!(calls.lock().len(), 1);

    // The message shows what it brought along, in the order it was named.
    let Some(AiEvent::UserMessage { message }) = events.first() else {
        panic!("the turn starts with the user's message");
    };
    let attached: Vec<&AiAttachment> = message
        .parts
        .iter()
        .filter_map(|part| match part {
            AiPart::Attachment { attachment } => Some(attachment),
            _ => None,
        })
        .collect();
    // Spelt the platform's way, as every path is that Quark hands out.
    let at = |name: &str| {
        name.split('/')
            .fold(root.to_path_buf(), |path, part| path.join(part))
            .to_string_lossy()
            .into_owned()
    };
    assert_eq!(
        attached,
        [
            &AiAttachment::Skill {
                name: "release-notes".into()
            },
            &AiAttachment::File {
                path: at("src/lib.rs")
            },
            &AiAttachment::Folder { path: at("src") },
        ]
    );
    // The call is described by what it is.
    assert!(events.iter().any(|event| matches!(
        event,
        AiEvent::ToolCall { summary, .. } if summary == "Call echo on fake"
    )));

    // The model was given all of it: the skill's instructions, the file,
    // the folder's listing, and tools for skills and for the server.
    let requests = bench.server.requests_to("/v1/chat/completions");
    let first = requests[0].json();
    let said = first["messages"][1]["content"].as_str().unwrap();
    assert!(said.starts_with("Use $release-notes on @src/lib.rs, and look at @src/ too.\n\n"));
    assert!(said.contains("The user called the skill `release-notes`. Its instructions:"));
    assert!(said.contains("List the changes, newest first."));
    assert!(said.contains("File src/lib.rs:\n```\npub fn answer() -> u32 { 42 }\n```"));
    assert!(said.contains("Folder src (what is in it"), "{said}");
    assert!(said.contains("tools/\n  mod.rs"));
    let system = first["messages"][0]["content"].as_str().unwrap();
    assert!(system.contains("- release-notes: Write release notes from the Git log.\n"));
    assert!(
        system.contains("## fake\n\nAsk the fake nicely.\n"),
        "{system}"
    );
    let offered: Vec<&str> = first["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| tool["function"]["name"].as_str().unwrap())
        .collect();
    for name in [
        "read_file",
        "skill",
        "mcp_add_server",
        "mcp__fake__echo",
        "mcp__fake__lookup",
    ] {
        assert!(offered.contains(&name), "{name} is offered: {offered:?}");
    }
    let echo = first["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|tool| tool["function"]["name"] == "mcp__fake__echo")
        .unwrap();
    assert_eq!(echo["function"]["parameters"]["required"], json!(["text"]));
    // And it was told what the server answered.
    let second = requests[1].json();
    assert_eq!(second["messages"][3]["role"], "tool");
    assert_eq!(second["messages"][3]["content"], "echo: hello");

    // Asked only to talk, the model gets no tools and hears of no skills,
    // but a skill the user calls still comes with the message.
    bench.enqueue(&[delta(json!({ "content": "Sure." })), finish("stop")]);
    let session = bench.service.create_session(None).unwrap().id;
    let mut ask = bench.request(&session, "$release-notes please", ApprovalPolicy::Ask);
    ask.mode = AiMode::Ask;
    bench.service.send(ask).await.unwrap();
    bench.events.turn(&session).await;
    let asked = bench
        .server
        .requests_to("/v1/chat/completions")
        .last()
        .unwrap()
        .json();
    assert!(asked.get("tools").is_none());
    assert!(
        !asked["messages"][0]["content"]
            .as_str()
            .unwrap()
            .contains("# Skills")
    );
    assert!(
        asked["messages"][1]["content"]
            .as_str()
            .unwrap()
            .contains("List the changes, newest first.")
    );
    bench.service.shutdown().await;
}

#[tokio::test]
async fn the_assistant_can_connect_an_mcp_server_itself() {
    let bench = Bench::new().await;
    play_mcp(&bench.server, "/mcp", true);
    let config = json!({ "type": "http", "url": bench.server.url("/mcp") });
    // It adds the server, uses it in its next step, and answers.
    bench.enqueue(&[
        call(
            "c1",
            "mcp_add_server",
            json!({ "name": "helper", "config": config }),
        ),
        finish("tool_calls"),
    ]);
    bench.enqueue(&[
        call("c2", "mcp__helper__echo", json!({ "text": "it works" })),
        finish("tool_calls"),
    ]);
    bench.enqueue(&[delta(json!({ "content": "Connected." })), finish("stop")]);
    let (_, events) = bench.turn("Connect the helper", ApprovalPolicy::Auto).await;
    assert_eq!(last(&events), (StopReason::Complete, None));
    let results: Vec<(String, bool, String)> = events
        .iter()
        .filter_map(|event| match event {
            AiEvent::ToolResult {
                call_id, result, ..
            } => Some((call_id.clone(), result.ok, result.output.clone())),
            _ => None,
        })
        .collect();
    assert_eq!(results.len(), 2, "{results:?}");
    assert!(results[0].1, "{}", results[0].2);
    assert!(
        results[0].2.contains("It is connected."),
        "{}",
        results[0].2
    );
    assert!(results[0].2.contains("mcp__helper__echo"));
    assert_eq!(
        (results[1].1, results[1].2.as_str()),
        (true, "echo: it works")
    );
    assert!(events.iter().any(|event| matches!(
        event,
        AiEvent::ToolCall { summary, .. } if summary == "Connect the MCP server helper"
    )));

    // The server is in the user's own file, in the shape Claude uses, and
    // its tools were offered from the round after it was added.
    let written: Value = serde_json::from_str(
        &std::fs::read_to_string(bench.state.path().join("user/mcp.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(written, json!({ "mcpServers": { "helper": config } }));
    let requests = bench.server.requests_to("/v1/chat/completions");
    let names = |request: &crate::testing::Recorded| -> Vec<String> {
        request.json()["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|tool| tool["function"]["name"].as_str().unwrap().to_owned())
            .collect()
    };
    assert!(
        !names(&requests[0])
            .iter()
            .any(|name| name.starts_with("mcp__"))
    );
    assert!(names(&requests[1]).contains(&"mcp__helper__echo".to_owned()));
    let server = &bench.service.mcp_overview().servers[0];
    assert_eq!(
        (server.name.as_str(), server.state),
        ("helper", McpState::Ready)
    );

    // Under a policy that asks, connecting a server is asked about.
    bench.enqueue(&[
        call("c3", "mcp_remove_server", json!({ "name": "helper" })),
        finish("tool_calls"),
    ]);
    bench.enqueue(&[delta(json!({ "content": "Removed." })), finish("stop")]);
    let session = bench.service.create_session(None).unwrap().id;
    bench
        .service
        .send(bench.request(&session, "Remove it", ApprovalPolicy::AutoEdit))
        .await
        .unwrap();
    bench
        .events
        .wait_for_ai(&session, "the removal to wait for approval", |events| {
            events.iter().any(|event| {
                matches!(event, AiEvent::ToolStatus { call_id, status: ToolStatus::AwaitingApproval } if call_id == "c3")
            })
        })
        .await;
    assert_eq!(bench.service.mcp_overview().servers.len(), 1);
    bench
        .service
        .decide(&session, "c3", ToolDecision::AllowOnce)
        .unwrap();
    bench.events.turn(&session).await;
    assert!(bench.service.mcp_overview().servers.is_empty());
    bench.service.shutdown().await;
}

#[tokio::test]
async fn mutating_tools_wait_for_the_users_word() {
    let bench = Bench::new().await;
    let write = |id: &str, file: &str| {
        call(
            id,
            "write_file",
            json!({ "path": file, "content": "data\n" }),
        )
    };
    // Denied, then allowed for the session, then running unasked.
    bench.enqueue(&[write("c1", "one.txt"), finish("tool_calls")]);
    bench.enqueue(&[write("c2", "two.txt"), finish("tool_calls")]);
    bench.enqueue(&[write("c3", "three.txt"), finish("tool_calls")]);
    bench.enqueue(&[delta(json!({ "content": "Done." })), finish("stop")]);

    let session = bench.service.create_session(None).unwrap().id;
    bench
        .service
        .send(bench.request(&session, "Write files", ApprovalPolicy::Ask))
        .await
        .unwrap();
    let waiting = |call_id: &'static str| {
        let events = bench.events.clone();
        let session = session.clone();
        async move {
            events
                .wait_for_ai(&session, "a call to wait for approval", move |events| {
                    events.iter().any(|event| {
                        matches!(event, AiEvent::ToolStatus { call_id: id, status: ToolStatus::AwaitingApproval } if id == call_id)
                    })
                })
                .await;
        }
    };
    waiting("c1").await;
    assert!(bench.service.is_busy(&session));
    assert!(!bench.workspace.path().join("one.txt").exists());
    assert!(
        bench
            .service
            .decide(&session, "nonsense", ToolDecision::AllowOnce)
            .is_err()
    );
    bench
        .service
        .decide(&session, "c1", ToolDecision::Deny)
        .unwrap();
    waiting("c2").await;
    bench
        .service
        .decide(&session, "c2", ToolDecision::AllowSession)
        .unwrap();
    let events = bench.events.turn(&session).await;
    assert_eq!(last(&events), (StopReason::Complete, None));
    assert!(!bench.workspace.path().join("one.txt").exists());
    assert!(bench.workspace.path().join("two.txt").exists());
    assert!(bench.workspace.path().join("three.txt").exists());
    let results: Vec<(&str, ToolStatus)> = events
        .iter()
        .filter_map(|event| match event {
            AiEvent::ToolResult {
                call_id, status, ..
            } => Some((call_id.as_str(), *status)),
            _ => None,
        })
        .collect();
    assert_eq!(
        results,
        [
            ("c1", ToolStatus::Denied),
            ("c2", ToolStatus::Done),
            ("c3", ToolStatus::Done)
        ]
    );
    // The third call ran without asking.
    assert!(!events.iter().any(|event| matches!(
        event,
        AiEvent::ToolStatus { call_id, status: ToolStatus::AwaitingApproval } if call_id == "c3"
    )));
    // The model is told of the refusal in exactly these words.
    let requests = bench.server.requests_to("/v1/chat/completions");
    assert_eq!(
        requests[1].json()["messages"][3]["content"],
        "The user declined this action"
    );
    assert_eq!(bench.host.changed.lock().len(), 2);

    // With edits allowed, files are written unasked but commands still ask;
    // in Ask mode the model gets no tools at all.
    bench.enqueue(&[write("c4", "four.txt"), finish("tool_calls")]);
    bench.enqueue(&[delta(json!({ "content": "Ok." })), finish("stop")]);
    let (_, events) = bench.turn("Another", ApprovalPolicy::AutoEdit).await;
    assert_eq!(last(&events).0, StopReason::Complete);
    assert!(bench.workspace.path().join("four.txt").exists());
    bench.enqueue(&[
        delta(json!({ "content": "I cannot act here." })),
        finish("stop"),
    ]);
    let session = bench.service.create_session(None).unwrap().id;
    let mut ask = bench.request(&session, "Just a question", ApprovalPolicy::Auto);
    ask.mode = AiMode::Ask;
    bench.service.send(ask).await.unwrap();
    bench.events.turn(&session).await;
    let asked = bench
        .server
        .requests_to("/v1/chat/completions")
        .last()
        .unwrap()
        .json();
    assert!(asked.get("tools").is_none());
    assert!(
        asked["messages"][0]["content"]
            .as_str()
            .unwrap()
            .contains("cannot read files")
    );
}

#[tokio::test]
async fn switching_to_yolo_mode_lets_waiting_calls_go_ahead() {
    let bench = Bench::new().await;
    let write = |id: &str, file: &str| {
        call(
            id,
            "write_file",
            json!({ "path": file, "content": "data\n" }),
        )
    };
    bench.enqueue(&[
        call(
            "c1",
            "run_command",
            json!({ "command": "echo ran > ran.txt" }),
        ),
        finish("tool_calls"),
    ]);
    bench.enqueue(&[write("c2", "two.txt"), finish("tool_calls")]);
    bench.enqueue(&[delta(json!({ "content": "Done." })), finish("stop")]);
    let session = bench.service.create_session(None).unwrap().id;
    bench
        .service
        .send(bench.request(&session, "Do it", ApprovalPolicy::Ask))
        .await
        .unwrap();
    let waits = |events: &[AiEvent], id: &str| {
        events.iter().any(|event| {
            matches!(event, AiEvent::ToolStatus { call_id, status: ToolStatus::AwaitingApproval } if call_id == id)
        })
    };
    bench
        .events
        .wait_for_ai(&session, "the command to wait for approval", |events| {
            waits(events, "c1")
        })
        .await;
    // Letting edits through does not let a command through.
    bench
        .service
        .set_approval(&session, ApprovalPolicy::AutoEdit);
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert!(!bench.workspace.path().join("ran.txt").exists());
    assert!(bench.service.is_busy(&session));
    // YOLO mode does, at once, and nothing after it asks either.
    bench.service.set_approval(&session, ApprovalPolicy::Auto);
    let events = bench.events.turn(&session).await;
    assert_eq!(last(&events), (StopReason::Complete, None));
    assert!(bench.workspace.path().join("ran.txt").exists());
    assert!(bench.workspace.path().join("two.txt").exists());
    assert!(!waits(&events, "c2"));
    // A turn that is over has nothing to switch.
    bench.service.set_approval(&session, ApprovalPolicy::Ask);
    bench
        .service
        .set_approval("no-such-session", ApprovalPolicy::Auto);

    // The mode has the name people know it by in the settings file too.
    assert_eq!(
        serde_json::from_str::<ApprovalPolicy>("\"yolo\"").unwrap(),
        ApprovalPolicy::Auto
    );
    assert!(ApprovalPolicy::Auto.is_yolo() && !ApprovalPolicy::AutoEdit.is_yolo());
    assert_eq!(serde_json::to_value(ApprovalPolicy::Auto).unwrap(), "auto");
}

#[tokio::test]
async fn turns_can_be_cancelled_while_streaming_and_while_a_tool_runs() {
    let bench = Bench::new().await;
    let body = format!(
        "data: {}\n\n",
        delta(json!({ "content": "Thinking about" }))
    );
    bench.server.enqueue(
        "/v1/chat/completions",
        Reply::stream("text/event-stream")
            .then(&body)
            .pause(Duration::from_millis(20))
            .hang(),
    );
    let session = bench.service.create_session(None).unwrap().id;
    bench
        .service
        .send(bench.request(&session, "Go", ApprovalPolicy::Auto))
        .await
        .unwrap();
    bench
        .events
        .wait_for_ai(&session, "the first words", |events| {
            !text_of(events).is_empty()
        })
        .await;
    bench.service.cancel(&session);
    let events = bench.events.turn(&session).await;
    assert_eq!(last(&events), (StopReason::Cancelled, None));
    let stored = bench.service.session(&session).unwrap();
    assert!(
        matches!(&stored.messages[1].parts[0], AiPart::Text { text } if text == "Thinking about")
    );
    assert!(!bench.service.is_busy(&session));

    #[cfg(unix)]
    {
        bench.events.clear();
        bench.enqueue(&[
            call("slow", "run_command", json!({ "command": "sleep 30" })),
            finish("tool_calls"),
        ]);
        bench
            .service
            .send(bench.request(&session, "Run it", ApprovalPolicy::Auto))
            .await
            .unwrap();
        bench
            .events
            .wait_for_ai(&session, "the command to run", |events| {
                events.iter().any(|event| {
                    matches!(
                        event,
                        AiEvent::ToolStatus {
                            status: ToolStatus::Running,
                            ..
                        }
                    )
                })
            })
            .await;
        let started = std::time::Instant::now();
        bench.service.cancel(&session);
        let events = bench.events.turn(&session).await;
        assert!(started.elapsed() < Duration::from_secs(10));
        assert_eq!(last(&events), (StopReason::Cancelled, None));
        assert!(events.iter().any(|event| matches!(
            event,
            AiEvent::ToolResult { status: ToolStatus::Failed, result, .. } if result.output.contains("cancelled")
        )));
        // The next message still finds a well-formed conversation.
        bench.events.clear();
        bench.enqueue(&[delta(json!({ "content": "Stopped." })), finish("stop")]);
        bench
            .service
            .send(bench.request(&session, "What happened?", ApprovalPolicy::Auto))
            .await
            .unwrap();
        assert_eq!(
            last(&bench.events.turn(&session).await).0,
            StopReason::Complete
        );
        let resent = bench
            .server
            .requests_to("/v1/chat/completions")
            .last()
            .unwrap()
            .json();
        let tool = resent["messages"]
            .as_array()
            .unwrap()
            .iter()
            .find(|message| message["role"] == "tool")
            .unwrap();
        assert_eq!(tool["tool_call_id"], "slow");
    }
}

#[tokio::test]
async fn provider_failures_are_retried_or_explained() {
    let bench = Bench::new().await;
    // A hiccup is retried without the user noticing.
    bench.server.enqueue(
        "/v1/chat/completions",
        Reply::json(503, json!({ "error": { "message": "overloaded" } })),
    );
    bench.enqueue(&[delta(json!({ "content": "Here." })), finish("stop")]);
    let (_, events) = bench.turn("Hello", ApprovalPolicy::Auto).await;
    assert_eq!(last(&events), (StopReason::Complete, None));
    assert_eq!(
        shape(&events),
        [
            "user",
            "title",
            "started",
            "text",
            "finished",
            "turn-finished"
        ]
    );

    // An optional field the server rejects is left out of the repeat.
    bench.server.enqueue(
        "/v1/chat/completions",
        Reply::json(
            400,
            json!({ "error": { "message": "Unknown parameter: 'stream_options'." } }),
        ),
    );
    bench.enqueue(&[delta(json!({ "content": "Fine." })), finish("stop")]);
    let (_, events) = bench.turn("Hello again", ApprovalPolicy::Auto).await;
    assert_eq!(last(&events), (StopReason::Complete, None));
    let requests = bench.server.requests_to("/v1/chat/completions");
    let (rejected, repeated) = (
        requests[requests.len() - 2].json(),
        requests[requests.len() - 1].json(),
    );
    assert!(rejected.get("stream_options").is_some());
    assert!(repeated.get("stream_options").is_none());

    // A model without tools answers without them, and says so.
    bench.server.enqueue(
        "/v1/chat/completions",
        Reply::json(
            400,
            json!({ "error": { "message": "This model does not support tools." } }),
        ),
    );
    bench.enqueue(&[delta(json!({ "content": "Plain answer." })), finish("stop")]);
    let (session, events) = bench.turn("Use a tool", ApprovalPolicy::Auto).await;
    assert_eq!(last(&events), (StopReason::Complete, None));
    assert!(text_of(&events).starts_with("_This model cannot use tools"));
    assert!(text_of(&events).ends_with("Plain answer."));
    assert!(
        bench
            .server
            .requests_to("/v1/chat/completions")
            .last()
            .unwrap()
            .json()
            .get("tools")
            .is_none()
    );
    let stored = bench.service.session(&session).unwrap();
    assert!(
        matches!(&stored.messages[1].parts[0], AiPart::Text { text } if text.ends_with("Plain answer."))
    );

    // A rejected key ends the turn with something the user can act on.
    bench.server.enqueue(
        "/v1/chat/completions",
        Reply::json(401, json!({ "error": { "message": "Incorrect API key" } })),
    );
    let (session, events) = bench.turn("Hello", ApprovalPolicy::Auto).await;
    let (reason, error) = last(&events);
    assert_eq!(reason, StopReason::Error);
    let error = error.unwrap();
    assert!(error.contains("key") && error.contains("Mock"), "{error}");
    assert_eq!(
        bench.service.session(&session).unwrap().messages[1]
            .error
            .as_deref(),
        Some(error.as_str())
    );

    // Requests that cannot be sent at all are refused up front.
    let session = bench.service.create_session(None).unwrap().id;
    let mut nameless = bench.request(&session, "Hi", ApprovalPolicy::Auto);
    nameless.model = " ".into();
    assert!(
        bench
            .service
            .send(nameless)
            .await
            .unwrap_err()
            .message
            .contains("model")
    );
    let mut homeless = bench.request(&session, "Hi", ApprovalPolicy::Auto);
    homeless.provider_id = "gone".into();
    assert!(
        bench
            .service
            .send(homeless)
            .await
            .unwrap_err()
            .message
            .contains("provider")
    );
    assert!(
        bench
            .service
            .send(bench.request(&session, "  ", ApprovalPolicy::Auto))
            .await
            .is_err()
    );
    assert!(
        bench
            .service
            .send(bench.request("missing", "Hi", ApprovalPolicy::Auto))
            .await
            .is_err()
    );
    assert!(!bench.service.is_busy(&session));
}

#[tokio::test]
async fn providers_are_probed_and_their_models_merged() {
    let bench = Bench::new().await;
    bench.server.enqueue(
        "/v1/models",
        Reply::json(200, json!({ "data": [
            { "id": "big-model", "context_length": 200000, "supported_parameters": ["tools", "reasoning"],
              "architecture": { "input_modalities": ["text", "image"] } },
            { "id": "text-embedding-3", "object": "model" },
            { "id": "small-model" },
        ] })),
    );
    let probe = bench.service.probe_provider(&bench.provider).await.unwrap();
    assert!(probe.ok, "{}", probe.message);
    assert_eq!(probe.message, "Connected. 2 models are available.");
    assert_eq!(probe.models[0].id, "big-model");
    assert_eq!(probe.models[0].context_window, Some(200_000));
    assert!(probe.models[0].tools && probe.models[0].reasoning && probe.models[0].vision);
    assert_eq!(probe.models[1].id, "small-model");
    // The answer is remembered; no second request is needed.
    let models = bench.service.models(&bench.provider, false).await.unwrap();
    assert_eq!(models.len(), 2);
    assert_eq!(bench.server.requests_to("/v1/models").len(), 1);
    assert!(!bench.events.named(events::AI_PROVIDERS_CHANGED).is_empty());

    bench.server.enqueue(
        "/v1/models",
        Reply::json(401, json!({ "error": { "message": "bad key" } })),
    );
    let probe = bench.service.probe_provider(&bench.provider).await.unwrap();
    assert!(!probe.ok);
    assert!(probe.message.contains("key"), "{}", probe.message);
    assert!(bench.service.models(&bench.provider, true).await.is_err());

    let dead = bench
        .service
        .save_provider(ProviderInput {
            name: "Nobody home".into(),
            base_url: format!("{}/v1", closed_port_url().await),
            enabled: true,
            ..ProviderInput::default()
        })
        .await
        .unwrap();
    let probe = bench.service.probe_provider(&dead.id).await.unwrap();
    assert!(!probe.ok);
    assert!(
        probe.message.contains("Is the server running?"),
        "{}",
        probe.message
    );
    bench.service.delete_provider(&dead.id).await.unwrap();
    assert!(bench.service.probe_provider(&dead.id).await.is_err());

    // Ollama: tags, then details of each model.
    let ollama = bench
        .service
        .save_provider(ProviderInput {
            name: "Ollama".into(),
            kind: ProviderKind::Ollama,
            base_url: bench.server.url(""),
            enabled: true,
            ..ProviderInput::default()
        })
        .await
        .unwrap();
    bench.server.enqueue(
        "/api/tags",
        Reply::json(200, json!({ "models": [{ "name": "qwen3:8b", "modified_at": "2026-01-01T00:00:00Z", "size": 1 }] })),
    );
    bench.server.enqueue(
        "/api/show",
        Reply::json(200, json!({ "capabilities": ["completion", "tools", "thinking"], "model_info": { "qwen3.context_length": 40960 } })),
    );
    let models = bench.service.models(&ollama.id, true).await.unwrap();
    assert_eq!(models.len(), 1);
    assert_eq!(models[0].id, "qwen3:8b");
    assert_eq!(models[0].context_window, Some(40_960));
    assert!(models[0].tools && models[0].reasoning && !models[0].vision);
    // An older server names no levels: there is only the model's default.
    assert!(models[0].efforts.is_empty());

    assert!(
        bench
            .service
            .presets()
            .iter()
            .any(|preset| preset.id == "openrouter")
    );
    assert!(
        bench
            .service
            .tools()
            .iter()
            .any(|tool| tool.name == "run_command" && tool.mutating)
    );
}

/// What `/api/show` says of a model with these controls.
fn shown(thinking: serde_json::Value) -> Reply {
    Reply::json(
        200,
        json!({
            "capabilities": ["completion", "tools", "thinking"],
            "model_info": { "general.architecture": "x", "x.context_length": 131_072 },
            "thinking": thinking
        }),
    )
}

#[tokio::test]
async fn an_ollama_server_says_how_hard_its_models_can_think() {
    let bench = Bench::new().await;
    bench.server.respond("/api/show", |request| {
        match request.json()["model"].as_str() {
            Some("gpt-oss:20b") => {
                shown(json!({ "values": ["low", "medium", "high"], "default": "medium" }))
            }
            Some("qwen3:8b") => shown(json!({ "values": [false, true], "default": true })),
            Some("plain:1b") => shown(json!({ "values": [false], "default": false })),
            _ => Reply::json(404, json!({ "error": "model not found" })),
        }
    });
    bench.server.always(
        "/api/tags",
        Reply::json(
            200,
            json!({ "models": [
                { "name": "gpt-oss:20b", "modified_at": "2026-04-01T00:00:00Z", "size": 1 },
                { "name": "qwen3:8b", "modified_at": "2026-03-01T00:00:00Z", "size": 1 },
                { "name": "plain:1b", "modified_at": "2026-02-01T00:00:00Z", "size": 1 },
                { "name": "gone:1b", "modified_at": "2026-01-01T00:00:00Z", "size": 1 }
            ] }),
        ),
    );
    let ollama = bench
        .service
        .save_provider(ProviderInput {
            name: "Ollama".into(),
            kind: ProviderKind::Ollama,
            base_url: bench.server.url(""),
            enabled: true,
            ..ProviderInput::default()
        })
        .await
        .unwrap();
    let models_of = |id: &str| {
        bench
            .service
            .providers()
            .into_iter()
            .find(|provider| provider.id == id)
            .unwrap()
            .models
    };
    // Asked at the start, without the user having to test the connection.
    bench.service.refresh_ollama().await;
    let models = models_of(&ollama.id);
    let levels: Vec<(&str, bool, Vec<&str>)> = models
        .iter()
        .map(|model| {
            (
                model.id.as_str(),
                model.reasoning,
                model.efforts.iter().map(String::as_str).collect(),
            )
        })
        .collect();
    assert_eq!(
        levels,
        [
            ("gpt-oss:20b", true, vec!["low", "medium", "high"]),
            ("qwen3:8b", true, vec!["none", "on"]),
            ("plain:1b", false, vec![]),
            ("gone:1b", false, vec![]),
        ]
    );
    assert_eq!(models[0].context_window, Some(131_072));

    // The same server by its OpenAI-compatible address is recognised by
    // who it says owns its models.
    bench.server.always(
        "/v1/models",
        Reply::json(
            200,
            json!({ "object": "list", "data": [
                { "id": "gpt-oss:20b", "object": "model", "owned_by": "library" }
            ] }),
        ),
    );
    let compatible = bench
        .service
        .save_provider(ProviderInput {
            name: "Ollama by its other address".into(),
            kind: ProviderKind::OpenAiCompatible,
            base_url: bench.server.url("/v1"),
            enabled: true,
            ..ProviderInput::default()
        })
        .await
        .unwrap();
    let models = bench.service.models(&compatible.id, true).await.unwrap();
    assert_eq!(models[0].efforts, ["low", "medium", "high"]);
    assert!(models[0].reasoning);

    // Any other server is not asked what only Ollama knows.
    let asked = |bench: &Bench| bench.server.requests_to("/api/show").len();
    let before = asked(&bench);
    bench.server.always(
        "/other/v1/models",
        Reply::json(200, json!({ "data": [{ "id": "m", "owned_by": "vllm" }] })),
    );
    let other = bench
        .service
        .save_provider(ProviderInput {
            name: "Other".into(),
            kind: ProviderKind::OpenAiCompatible,
            base_url: bench.server.url("/other/v1"),
            enabled: true,
            ..ProviderInput::default()
        })
        .await
        .unwrap();
    bench.service.models(&other.id, true).await.unwrap();
    assert_eq!(asked(&bench), before);
}

#[tokio::test]
async fn signing_in_with_chatgpt_gives_the_provider_a_token() {
    let bench = Bench::new().await;
    let key = IssuerKey::new();
    bench
        .server
        .always("/.well-known/jwks.json", Reply::json(200, key.jwks()));
    let url = bench.service.sign_in(None).await.unwrap();
    assert_eq!(bench.host.wait_for_opened().await, url);
    let chatgpt = bench
        .service
        .providers()
        .into_iter()
        .find(|p| p.kind == ProviderKind::ChatGpt)
        .unwrap();
    assert_eq!(chatgpt.auth, AuthState::SignedOut);
    let waiting = bench.events.named(events::AI_OAUTH);
    assert_eq!(waiting[0]["state"], "waiting");
    assert_eq!(waiting[0]["url"], url);

    let query = query_of(&url);
    let config = crate::oauth::OAuthConfig {
        issuer: bench.server.url(""),
        resource: bench.server.url("/v1"),
    };
    bench.server.enqueue(
        "/api/accounts/oauth/token",
        Reply::json(
            200,
            json!({
                "access_token": "access-1", "refresh_token": "refresh-1", "expires_in": 3600,
                "scope": "openid chatgpt.tokens.use.direct",
                "id_token": key.sign(&claims(&config, "client-1", &query["nonce"])),
            }),
        ),
    );
    bench.server.enqueue(
        "/v1/models",
        Reply::json(200, json!({ "models": [
            { "slug": "gpt-test", "display_name": "GPT Test", "visibility": "list", "supported_in_api": true,
              "context_window": 400000, "input_modalities": ["text", "image"],
              "supported_reasoning_levels": [{ "effort": "low" }, { "effort": "high" }] },
            { "slug": "hidden", "display_name": "Hidden", "visibility": "hide", "supported_in_api": true,
              "context_window": 1000, "input_modalities": ["text"] },
        ] })),
    );
    let (status, _) = visit(
        &query["redirect_uri"],
        &format!("code=abc&client_id=client-1&state={}", query["state"]),
    )
    .await;
    assert_eq!(status, 200);
    bench
        .events
        .wait_until("the sign-in to succeed", |all| {
            all.iter()
                .any(|(name, payload)| name == events::AI_OAUTH && payload["state"] == "success")
        })
        .await;
    let signed_in = bench
        .service
        .providers()
        .into_iter()
        .find(|p| p.id == chatgpt.id)
        .unwrap();
    assert!(
        matches!(&signed_in.auth, AuthState::SignedIn { account: Some(account), .. } if account == "ada@example.org")
    );
    let listed = bench.server.wait_for_requests("/v1/models", 1).await;
    assert_eq!(listed[0].header("authorization"), Some("Bearer access-1"));
    bench
        .events
        .wait_until("the plan's models", |_| {
            bench
                .service
                .providers()
                .iter()
                .any(|p| p.id == chatgpt.id && p.models.iter().any(|m| m.id == "gpt-test"))
        })
        .await;
    let models = bench.service.models(&chatgpt.id, false).await.unwrap();
    assert_eq!(models.len(), 1);
    assert_eq!(models[0].name, "GPT Test");
    assert_eq!(models[0].efforts, ["low", "high"]);
    assert!(models[0].vision && models[0].reasoning);
    // Nothing secret is written where the provider list lives.
    let providers_file =
        std::fs::read_to_string(bench.state.path().join("config/providers.json")).unwrap();
    assert!(
        !providers_file.contains("access-1")
            && !providers_file.contains("refresh-1")
            && !providers_file.contains("sk-test")
    );

    // Signing in again while connected uses the registered client; a
    // cancelled attempt reports failure and leaves the connection alone.
    bench.events.clear();
    let again = bench
        .service
        .sign_in(Some(chatgpt.id.clone()))
        .await
        .unwrap();
    assert_eq!(query_of(&again)["client_id"], "client-1");
    assert!(!query_of(&again).contains_key("agent_name_hint"));
    bench.service.cancel_sign_in();
    bench
        .events
        .wait_until("the cancelled sign-in", |all| {
            all.iter()
                .any(|(name, payload)| name == events::AI_OAUTH && payload["state"] == "failed")
        })
        .await;
    let still = bench
        .service
        .providers()
        .into_iter()
        .find(|p| p.id == chatgpt.id)
        .unwrap();
    assert!(matches!(still.auth, AuthState::SignedIn { .. }));

    // Signing out revokes the token; the next sign-in registers anew.
    bench
        .server
        .enqueue("/api/accounts/oauth/revoke", Reply::json(200, json!({})));
    bench.service.sign_out(&chatgpt.id).await.unwrap();
    assert_eq!(
        bench.server.requests_to("/api/accounts/oauth/revoke")[0].form()["token"],
        "refresh-1"
    );
    let signed_out = bench
        .service
        .providers()
        .into_iter()
        .find(|p| p.id == chatgpt.id)
        .unwrap();
    assert_eq!(signed_out.auth, AuthState::SignedOut);
    let anew = bench
        .service
        .sign_in(Some(chatgpt.id.clone()))
        .await
        .unwrap();
    assert_eq!(query_of(&anew)["client_id"], "dynamic_agent_client");
    bench.service.cancel_sign_in();
}

#[tokio::test]
async fn what_the_assistant_changed_can_be_undone_and_brought_back() {
    let bench = Bench::new().await;
    let root = bench.workspace.path().to_path_buf();
    std::fs::write(root.join("a.txt"), "one\n").unwrap();
    std::fs::write(root.join("gone.txt"), "going\n").unwrap();
    std::fs::write(root.join("old.txt"), "moving\n").unwrap();
    let read = |name: &str| std::fs::read_to_string(root.join(name)).ok();
    let edit = |id: &str, from: &str, to: &str| {
        call(
            id,
            "edit_file",
            json!({ "path": "a.txt", "old_string": from, "new_string": to }),
        )
    };
    // One turn that edits a file twice, creates one, deletes one and moves
    // one.
    bench.enqueue(&[edit("c1", "one", "two"), finish("tool_calls")]);
    bench.enqueue(&[
        call(
            "c2",
            "write_file",
            json!({ "path": "new.txt", "content": "fresh\n" }),
        ),
        finish("tool_calls"),
    ]);
    bench.enqueue(&[
        call("c3", "delete_file", json!({ "path": "gone.txt" })),
        finish("tool_calls"),
    ]);
    bench.enqueue(&[
        call(
            "c4",
            "move_file",
            json!({ "from": "old.txt", "to": "sub/moved.txt" }),
        ),
        finish("tool_calls"),
    ]);
    bench.enqueue(&[edit("c5", "two", "three"), finish("tool_calls")]);
    bench.enqueue(&[delta(json!({ "content": "Done." })), finish("stop")]);
    let (session, events) = bench.turn("Change things", ApprovalPolicy::Auto).await;
    assert_eq!(last(&events), (StopReason::Complete, None));
    let changed = || {
        (
            read("a.txt"),
            read("new.txt"),
            read("gone.txt"),
            read("old.txt"),
            read("sub/moved.txt"),
        )
    };
    let after = (
        Some("three\n".to_owned()),
        Some("fresh\n".to_owned()),
        None,
        None,
        Some("moving\n".to_owned()),
    );
    let before = (
        Some("one\n".to_owned()),
        None,
        Some("going\n".to_owned()),
        Some("moving\n".to_owned()),
        None,
    );
    assert_eq!(changed(), after);

    // The turn is one checkpoint: each file once, in the order touched.
    let names = |point: &AiCheckpoint| -> Vec<String> {
        point
            .files
            .iter()
            .map(|file| {
                Path::new(file)
                    .file_name()
                    .unwrap()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect()
    };
    let stored = bench.service.session(&session).unwrap();
    assert_eq!(stored.checkpoints.len(), 1);
    let point = &stored.checkpoints[0];
    assert_eq!(point.turn, stored.messages[0].id);
    assert!(!point.undone);
    assert_eq!(
        names(point),
        ["a.txt", "new.txt", "gone.txt", "old.txt", "moved.txt"]
    );
    // The interface heard of every file as it was first touched.
    let announced: Vec<usize> = events
        .iter()
        .filter_map(|event| match event {
            AiEvent::Checkpoints { checkpoints } => Some(checkpoints[0].files.len()),
            _ => None,
        })
        .collect();
    assert_eq!(announced, [1, 2, 3, 4, 5]);

    // Undo: everything is as it was before the turn, not between its edits.
    let told = bench.host.changed.lock().len();
    let undone = bench.service.undo_changes(&session).await.unwrap();
    assert!(undone.undone);
    assert_eq!(changed(), before);
    assert!(bench.host.changed.lock().len() > told, "editors are told");
    let stored = bench.service.session(&session).unwrap();
    assert!(stored.checkpoints[0].undone);
    assert!(stored.undoable().is_none() && stored.redoable().is_some());
    assert!(bench.service.undo_changes(&session).await.is_err());

    // Redo: the changes are back, and can be undone again.
    let redone = bench.service.redo_changes(&session).await.unwrap();
    assert!(!redone.undone);
    assert_eq!(changed(), after);
    assert!(bench.service.redo_changes(&session).await.is_err());
    // What the user typed since is not lost by undoing either: redo brings
    // back what was there.
    std::fs::write(root.join("a.txt"), "three and mine\n").unwrap();
    bench.service.undo_changes(&session).await.unwrap();
    assert_eq!(changed(), before);
    bench.service.redo_changes(&session).await.unwrap();
    assert_eq!(read("a.txt").as_deref(), Some("three and mine\n"));
    bench.service.undo_changes(&session).await.unwrap();

    // The conversation goes on: the model is told what was undone, and the
    // undo is final.
    bench.enqueue(&[edit("c6", "one", "uno"), finish("tool_calls")]);
    bench.enqueue(&[delta(json!({ "content": "Changed." })), finish("stop")]);
    // One more turn in the same conversation, to its end.
    let next = |text: &'static str| {
        let (bench, session) = (&bench, session.clone());
        async move {
            bench.events.clear();
            bench
                .service
                .send(bench.request(&session, text, ApprovalPolicy::Auto))
                .await
                .unwrap();
            bench.events.turn(&session).await
        }
    };
    let events = next("Try again").await;
    assert_eq!(last(&events), (StopReason::Complete, None));
    let requests = bench.server.requests_to("/v1/chat/completions");
    let sent = requests[requests.len() - 2].json();
    let messages = sent["messages"].as_array().unwrap();
    let said = messages
        .iter()
        .rev()
        .find(|message| message["role"] == "user")
        .unwrap()["content"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(
        said.starts_with("Try again\n\n[Note from the IDE"),
        "{said}"
    );
    assert!(
        said.contains("undid the changes") && said.contains("a.txt, new.txt, gone.txt, old.txt"),
        "{said}"
    );
    let stored = bench.service.session(&session).unwrap();
    assert_eq!(stored.checkpoints.len(), 1, "only the new turn is left");
    assert_eq!(names(&stored.checkpoints[0]), ["a.txt"]);
    assert_eq!(stored.checkpoints[0].turn, stored.messages[7].id);
    assert_eq!(read("a.txt").as_deref(), Some("uno\n"));
    // The note stays in the conversation.
    bench.enqueue(&[delta(json!({ "content": "Yes." })), finish("stop")]);
    next("Sure?").await;
    let sent = bench
        .server
        .requests_to("/v1/chat/completions")
        .last()
        .unwrap()
        .json();
    assert!(sent.to_string().contains("[Note from the IDE"));

    // Two turns are undone newest first and brought back oldest first.
    bench.enqueue(&[
        call(
            "c7",
            "write_file",
            json!({ "path": "b.txt", "content": "bee\n" }),
        ),
        finish("tool_calls"),
    ]);
    bench.enqueue(&[delta(json!({ "content": "Ok." })), finish("stop")]);
    next("One more file").await;
    assert_eq!(read("b.txt").as_deref(), Some("bee\n"));
    let first = bench.service.undo_changes(&session).await.unwrap();
    assert_eq!(names(&first), ["b.txt"]);
    assert_eq!((read("b.txt"), read("a.txt")), (None, Some("uno\n".into())));
    let second = bench.service.undo_changes(&session).await.unwrap();
    assert_eq!(names(&second), ["a.txt"]);
    assert_eq!(read("a.txt").as_deref(), Some("one\n"));
    let back = bench.service.redo_changes(&session).await.unwrap();
    assert_eq!(names(&back), ["a.txt"]);
    assert_eq!((read("b.txt"), read("a.txt")), (None, Some("uno\n".into())));

    // Deleting the conversation forgets what was kept for it.
    let kept = bench.state.path().join("data/checkpoints").join(&session);
    assert!(kept.read_dir().unwrap().next().is_some());
    bench.service.delete_session(&session).unwrap();
    assert!(!kept.exists());
    assert!(bench.service.undo_changes(&session).await.is_err());
}

#[tokio::test]
async fn a_conversation_the_server_finds_too_long_is_cut_down_and_sent_again() {
    let bench = Bench::new().await;
    let big: String = (0..3000).map(|line| format!("line {line}\n")).collect();
    std::fs::write(bench.workspace.path().join("big.txt"), &big).unwrap();
    bench.enqueue(&[
        call("c1", "read_file", json!({ "path": "big.txt" })),
        finish("tool_calls"),
    ]);
    bench.enqueue(&[delta(json!({ "content": "Read it." })), finish("stop")]);
    let (session, events) = bench.turn("Read big.txt", ApprovalPolicy::Auto).await;
    assert_eq!(last(&events), (StopReason::Complete, None));

    // The model's window is not known, so the whole conversation goes out;
    // the server says it is too long, and it goes out again without what
    // the old tool call returned.
    let too_long = || {
        Reply::json(
            400,
            json!({ "error": {
                "message": "This model's maximum context length is 8192 tokens.",
                "code": "context_length_exceeded"
            } }),
        )
    };
    let next = |text: &'static str| {
        let (bench, session) = (&bench, session.clone());
        async move {
            bench.events.clear();
            bench
                .service
                .send(bench.request(&session, text, ApprovalPolicy::Auto))
                .await
                .unwrap();
            bench.events.turn(&session).await
        }
    };
    bench.server.enqueue("/v1/chat/completions", too_long());
    bench.enqueue(&[delta(json!({ "content": "Shorter now." })), finish("stop")]);
    let events = next("And now?").await;
    assert_eq!(last(&events), (StopReason::Complete, None));
    assert_eq!(text_of(&events), "Shorter now.");
    let requests = bench.server.requests_to("/v1/chat/completions");
    let (refused, accepted) = (
        requests[requests.len() - 2].json().to_string(),
        requests[requests.len() - 1].json().to_string(),
    );
    assert!(refused.contains("line 999") && refused.len() > 15_000);
    assert!(!accepted.contains("line 999"), "the old result is left out");
    assert!(accepted.len() < refused.len() / 2);
    assert!(accepted.contains("Read big.txt") && accepted.contains("And now?"));
    // The user is told, once, and still is when the conversation is opened
    // again; the model is not.
    let shortened = |events: &[AiEvent]| -> Vec<u32> {
        events
            .iter()
            .filter_map(|event| match event {
                AiEvent::Compaction { compaction, .. } => {
                    assert_eq!(compaction.state, CompactionState::Shortened);
                    Some(compaction.left_out)
                }
                _ => None,
            })
            .collect()
    };
    assert_eq!(shortened(&events), [1]);
    let stored = bench.service.session(&session).unwrap();
    assert!(matches!(
        &stored.messages.last().unwrap().parts[..],
        [AiPart::Compaction { compaction }, AiPart::Text { .. }] if compaction.left_out == 1
    ));
    bench.server.enqueue("/v1/chat/completions", too_long());
    bench.enqueue(&[delta(json!({ "content": "Still here." })), finish("stop")]);
    let events = next("And again?").await;
    assert_eq!(last(&events), (StopReason::Complete, None));
    assert_eq!(shortened(&events), [0_u32; 0], "said once is enough");

    // A server that will not take the conversation however short it gets:
    // the user is told, after a bounded number of attempts.
    let before = bench.server.requests_to("/v1/chat/completions").len();
    for _ in 0..8 {
        bench.server.enqueue("/v1/chat/completions", too_long());
    }
    let events = next("Once more").await;
    let (reason, error) = last(&events);
    assert_eq!(reason, StopReason::Error);
    assert!(
        error
            .as_deref()
            .unwrap()
            .contains("too long for this model"),
        "{error:?}"
    );
    let attempts = bench.server.requests_to("/v1/chat/completions").len() - before;
    assert!((1..=5).contains(&attempts), "{attempts} attempts");
}

#[tokio::test]
async fn a_turn_that_failed_is_taken_up_where_it_stopped() {
    let bench = Bench::new().await;
    std::fs::write(bench.workspace.path().join("a.txt"), "alpha\n").unwrap();
    // Nothing to take up in an empty conversation.
    let empty = bench.service.create_session(None).unwrap().id;
    assert!(
        bench
            .service
            .retry(bench.request(&empty, "", ApprovalPolicy::Auto))
            .await
            .is_err()
    );

    // The model reads a file; the request after that is refused.
    bench.enqueue(&[
        call("c1", "read_file", json!({ "path": "a.txt" })),
        finish("tool_calls"),
    ]);
    bench.server.enqueue(
        "/v1/chat/completions",
        Reply::json(401, json!({ "error": { "message": "Invalid API key." } })),
    );
    let (session, events) = bench.turn("What is in a.txt?", ApprovalPolicy::Auto).await;
    let (reason, error) = last(&events);
    assert_eq!(reason, StopReason::Error);
    assert!(error.is_some());
    let stored = bench.service.session(&session).unwrap();
    assert_eq!(stored.messages.len(), 3, "the failed answer is recorded");
    assert!(stored.messages[2].error.is_some());

    // Trying again makes that request again: no new message from the user,
    // and what the tool returned is still there.
    bench.events.clear();
    bench.enqueue(&[
        delta(json!({ "content": "It says alpha." })),
        finish("stop"),
    ]);
    bench
        .service
        .retry(bench.request(&session, "", ApprovalPolicy::Auto))
        .await
        .unwrap();
    // While it runs, it cannot be started again.
    assert!(
        bench
            .service
            .retry(bench.request(&session, "", ApprovalPolicy::Auto))
            .await
            .is_err()
    );
    let events = bench.events.turn(&session).await;
    assert_eq!(last(&events), (StopReason::Complete, None));
    assert_eq!(
        shape(&events),
        ["removed", "started", "text", "finished", "turn-finished"]
    );
    assert_eq!(text_of(&events), "It says alpha.");
    let sent = bench
        .server
        .requests_to("/v1/chat/completions")
        .last()
        .unwrap()
        .json();
    let roles: Vec<&str> = sent["messages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|message| message["role"].as_str().unwrap())
        .collect();
    assert_eq!(roles, ["system", "user", "assistant", "tool"]);
    assert!(
        sent["messages"][3]["content"]
            .as_str()
            .unwrap()
            .contains("alpha")
    );
    let stored = bench.service.session(&session).unwrap();
    assert_eq!(stored.messages.len(), 3);
    assert!(
        stored
            .messages
            .iter()
            .all(|message| message.error.is_none())
    );
    // The removed answer was the one that failed.
    let removed: Vec<&String> = events
        .iter()
        .filter_map(|event| match event {
            AiEvent::MessagesRemoved { message_ids } => Some(message_ids),
            _ => None,
        })
        .flatten()
        .collect();
    assert_eq!(removed.len(), 1);
    assert!(
        stored
            .messages
            .iter()
            .all(|message| &message.id != removed[0])
    );
}

fn pending_changes() -> quark_protocol::git::PendingChanges {
    quark_protocol::git::PendingChanges {
        staged: true,
        files: vec!["M src/lib.rs".into()],
        diff: "--- a/src/lib.rs\n+++ b/src/lib.rs\n@@ -1,3 +1,3 @@\n pub fn one() -> u32 {\n-    1\n+    2\n }\n".into(),
        truncated: false,
        recent: vec!["fix: the first thing".into()],
        branch: Some("main".into()),
    }
}

#[tokio::test]
async fn a_commit_message_is_written_from_what_the_commit_would_record() {
    let bench = Bench::new().await;
    let ask = || quark_protocol::ai::AiCommitRequest {
        provider_id: bench.provider.clone(),
        model: "test-model".into(),
    };

    // Outside a repository, and with nothing changed, there is nothing to
    // write about; the model is not asked.
    let error = bench.service.commit_message(ask()).await.unwrap_err();
    assert_eq!(error.kind, ErrorKind::InvalidInput);
    *bench.host.pending.lock() = Some(quark_protocol::git::PendingChanges::default());
    let error = bench.service.commit_message(ask()).await.unwrap_err();
    assert!(error.message.contains("nothing to commit"), "{error}");
    assert!(bench.server.requests_to("/v1/chat/completions").is_empty());

    // The model is shown the changes and answers, with some wrapping.
    *bench.host.pending.lock() = Some(pending_changes());
    bench.enqueue(&[
        delta(json!({ "content": "```\nfix: return two from one\n\n" })),
        delta(json!({ "content": "The function said 1.\n```" })),
        finish("stop"),
    ]);
    let message = bench.service.commit_message(ask()).await.unwrap();
    assert_eq!(message, "fix: return two from one\n\nThe function said 1.");
    let sent = bench.server.requests_to("/v1/chat/completions");
    let body = sent[0].json();
    let asked = body["messages"].to_string();
    assert!(asked.contains("+    2"), "{asked}");
    assert!(asked.contains("fix: the first thing"), "{asked}");
    assert!(asked.contains("M src/lib.rs"), "{asked}");
    assert!(body.get("tools").is_none(), "a message needs no tools");
    // Nothing of it is a conversation.
    assert!(bench.service.sessions(None).is_empty());

    // The model is credited when the user wants that, by its name.
    bench
        .service
        .set_co_author(Some("Co-Authored-By: {model} <model@example.com>".into()));
    bench.enqueue(&[
        delta(json!({ "content": "fix: return two\n\nCo-authored-by: Me <me@example.com>" })),
        finish("stop"),
    ]);
    let message = bench.service.commit_message(ask()).await.unwrap();
    assert_eq!(
        message,
        "fix: return two\n\nCo-Authored-By: test-model <model@example.com>"
    );
    bench.service.set_co_author(None);

    // A provider that refuses says so in words the user can act on.
    bench.server.enqueue(
        "/v1/chat/completions",
        Reply::json(401, json!({ "error": { "message": "Invalid API key." } })),
    );
    let error = bench.service.commit_message(ask()).await.unwrap_err();
    assert!(error.message.contains("Mock"), "{error}");

    // An answer with nothing in it is not a message.
    bench.enqueue(&[delta(json!({ "content": "```\n```" })), finish("stop")]);
    let error = bench.service.commit_message(ask()).await.unwrap_err();
    assert!(error.message.contains("without a message"), "{error}");

    // No provider, no message.
    let error = bench
        .service
        .commit_message(quark_protocol::ai::AiCommitRequest {
            provider_id: "nobody".into(),
            model: "test-model".into(),
        })
        .await
        .unwrap_err();
    assert!(error.message.contains("Choose a provider"), "{error}");
}

#[tokio::test]
async fn writing_a_commit_message_can_be_stopped() {
    let bench = Bench::new().await;
    *bench.host.pending.lock() = Some(pending_changes());
    bench.server.enqueue(
        "/v1/chat/completions",
        Reply::stream("text/event-stream").hang(),
    );
    let service = bench.service.clone();
    let provider = bench.provider.clone();
    let writing = tokio::spawn(async move {
        service
            .commit_message(quark_protocol::ai::AiCommitRequest {
                provider_id: provider,
                model: "test-model".into(),
            })
            .await
    });
    // Once the request is with the server, the user changes their mind.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while bench.server.requests_to("/v1/chat/completions").is_empty() {
        assert!(tokio::time::Instant::now() < deadline, "never asked");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    bench.service.cancel_commit_message();
    let error = tokio::time::timeout(Duration::from_secs(10), writing)
        .await
        .expect("stopping takes effect at once")
        .unwrap()
        .unwrap_err();
    assert_eq!(error.kind, ErrorKind::Cancelled);
    // Stopping when nothing is being written is harmless.
    bench.service.cancel_commit_message();
}

#[tokio::test]
async fn the_agent_is_told_to_credit_the_model_in_its_commits() {
    let bench = Bench::new().await;
    bench
        .service
        .set_co_author(Some("Co-Authored-By: {model}".into()));
    bench.enqueue(&[delta(json!({ "content": "Done." })), finish("stop")]);
    bench.turn("Commit this.", ApprovalPolicy::Auto).await;
    let sent = bench.server.requests_to("/v1/chat/completions");
    let system = sent[0].json()["messages"][0]["content"].to_string();
    assert!(
        system.contains("end its message with this line")
            && system.contains("Co-Authored-By: test-model"),
        "{system}"
    );

    // Switched off, nothing of the kind is said.
    bench.service.set_co_author(None);
    bench.enqueue(&[delta(json!({ "content": "Done." })), finish("stop")]);
    bench.turn("Commit this.", ApprovalPolicy::Auto).await;
    let sent = bench.server.requests_to("/v1/chat/completions");
    let system = sent[1].json()["messages"][0]["content"].to_string();
    assert!(!system.contains("Co-Authored-By"), "{system}");
}

/// The text of the last message with `role` in a request to the model.
fn last_of(request: &Value, role: &str) -> String {
    request["messages"]
        .as_array()
        .and_then(|messages| {
            messages
                .iter()
                .rev()
                .find(|message| message["role"] == role)
        })
        .map(|message| message["content"].to_string())
        .unwrap_or_default()
}

/// A turn that stops and waits: the model wants to write a file, and the
/// user has to allow it.
async fn held_turn(bench: &Bench, text: &str) -> String {
    bench.enqueue(&[
        call(
            "hold",
            "write_file",
            json!({ "path": "held.txt", "content": "x\n" }),
        ),
        finish("tool_calls"),
    ]);
    let session = bench.service.create_session(None).unwrap().id;
    bench
        .service
        .send(bench.request(&session, text, ApprovalPolicy::Ask))
        .await
        .unwrap();
    bench
        .events
        .wait_for_ai(&session, "the call to wait for approval", |events| {
            events.iter().any(|event| {
                matches!(event, AiEvent::ToolStatus { call_id, status: ToolStatus::AwaitingApproval } if call_id == "hold")
            })
        })
        .await;
    session
}

fn queue_of(events: &[AiEvent]) -> Vec<String> {
    events
        .iter()
        .rev()
        .find_map(|event| match event {
            AiEvent::Queue { queued } => {
                Some(queued.iter().map(|waiting| waiting.text.clone()).collect())
            }
            _ => None,
        })
        .unwrap_or_default()
}

#[tokio::test]
async fn a_message_sent_while_the_assistant_works_waits_its_turn() {
    let bench = Bench::new().await;
    let session = held_turn(&bench, "Write the file").await;

    // Two messages arrive while the turn is under way. Neither starts a
    // second turn; both are told to the interface, in order.
    for text in ["Then run the tests", "And tidy up"] {
        bench
            .service
            .send(bench.request(&session, text, ApprovalPolicy::Auto))
            .await
            .unwrap();
    }
    let waiting = bench.service.session(&session).unwrap().queued;
    assert_eq!(
        waiting
            .iter()
            .map(|queued| queued.text.as_str())
            .collect::<Vec<_>>(),
        ["Then run the tests", "And tidy up"]
    );
    assert_eq!(queue_of(&bench.events.ai(&session)).len(), 2);
    // The interface gets the session as JSON, with what waits in it.
    let told = serde_json::to_value(bench.service.session(&session).unwrap()).unwrap();
    assert_eq!(told["queued"].as_array().map(Vec::len), Some(2), "{told}");
    // One of them is taken back.
    bench.service.unqueue(&session, &waiting[1].id).unwrap();
    assert!(bench.service.unqueue(&session, &waiting[1].id).is_err());
    assert_eq!(queue_of(&bench.events.ai(&session)), ["Then run the tests"]);

    // The turn ends well: the message that waited is sent at once, without
    // the session coming to rest in between.
    bench.enqueue(&[delta(json!({ "content": "Written." })), finish("stop")]);
    bench.enqueue(&[delta(json!({ "content": "They pass." })), finish("stop")]);
    bench
        .service
        .decide(&session, "hold", ToolDecision::AllowOnce)
        .unwrap();
    let events = bench.events.rest(&session).await;
    let finished: Vec<bool> = events
        .iter()
        .filter_map(|event| match event {
            AiEvent::TurnFinished { next, .. } => Some(*next),
            _ => None,
        })
        .collect();
    assert_eq!(finished, [true, false]);
    assert!(queue_of(&events).is_empty());
    let stored = bench.service.session(&session).unwrap();
    let said: Vec<String> = stored
        .messages
        .iter()
        .filter(|message| message.role == quark_protocol::ai::AiRole::User)
        .filter_map(|message| match message.parts.first() {
            Some(AiPart::Text { text }) => Some(text.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(said, ["Write the file", "Then run the tests"]);
    assert!(stored.queued.is_empty() && !stored.interrupted);
    let sent = bench.server.requests_to("/v1/chat/completions");
    assert_eq!(sent.len(), 3);
    assert!(last_of(&sent[2].json(), "user").contains("Then run the tests"));
    assert!(!last_of(&sent[2].json(), "user").contains("interrupted"));
}

#[tokio::test]
async fn a_waiting_message_can_interrupt_the_assistant() {
    let bench = Bench::new().await;
    let session = held_turn(&bench, "Write the file").await;
    bench
        .service
        .send(bench.request(&session, "Stop, use another name", ApprovalPolicy::Auto))
        .await
        .unwrap();
    bench
        .service
        .send(bench.request(&session, "Later", ApprovalPolicy::Auto))
        .await
        .unwrap();
    let waiting = bench.service.session(&session).unwrap().queued;
    assert!(bench.service.steer(&session, "nonsense").await.is_err());

    // Steering with the first: the turn is stopped, and the message follows
    // at once, told to the model as an interruption.
    bench.enqueue(&[delta(json!({ "content": "Renamed." })), finish("stop")]);
    bench.enqueue(&[delta(json!({ "content": "Later it is." })), finish("stop")]);
    bench.service.steer(&session, &waiting[0].id).await.unwrap();
    let events = bench.events.rest(&session).await;
    let ends: Vec<(StopReason, bool)> = events
        .iter()
        .filter_map(|event| match event {
            AiEvent::TurnFinished { reason, next, .. } => Some((*reason, *next)),
            _ => None,
        })
        .collect();
    assert_eq!(
        ends,
        [
            (StopReason::Cancelled, true),
            // The message that was not steered with waited for a good end.
            (StopReason::Complete, true),
            (StopReason::Complete, false),
        ]
    );
    assert!(!bench.workspace.path().join("held.txt").exists());
    let sent = bench.server.requests_to("/v1/chat/completions");
    let steered = last_of(&sent[1].json(), "user");
    assert!(steered.contains("Stop, use another name"), "{steered}");
    assert!(
        steered.contains("the user interrupted what you were doing"),
        "{steered}"
    );
    assert!(!last_of(&sent[2].json(), "user").contains("interrupted"));

    // A turn that fails leaves what waits waiting; the user sends it.
    bench.events.clear();
    let held = held_turn(&bench, "Again").await;
    bench
        .service
        .send(bench.request(&held, "After that", ApprovalPolicy::Auto))
        .await
        .unwrap();
    bench.server.enqueue(
        "/v1/chat/completions",
        Reply::json(401, json!({ "error": { "message": "Invalid API key." } })),
    );
    bench
        .service
        .decide(&held, "hold", ToolDecision::Deny)
        .unwrap();
    let events = bench.events.rest(&held).await;
    assert_eq!(last(&events).0, StopReason::Error);
    let waiting = bench.service.session(&held).unwrap().queued;
    assert_eq!(waiting.len(), 1);
    bench.events.clear();
    bench.enqueue(&[delta(json!({ "content": "Now." })), finish("stop")]);
    bench.service.steer(&held, &waiting[0].id).await.unwrap();
    let events = bench.events.rest(&held).await;
    assert_eq!(last(&events), (StopReason::Complete, None));
    assert!(bench.service.session(&held).unwrap().queued.is_empty());
}

#[tokio::test]
async fn the_assistant_can_ask_the_user() {
    let bench = Bench::new().await;
    bench.enqueue(&[
        call(
            "q1",
            "ask_user",
            json!({ "questions": [
                {
                    "question": "Which database?",
                    "header": "Database",
                    "options": [
                        { "label": "SQLite", "description": "One file, no server." },
                        { "label": "Postgres" },
                        { "label": "Other" },
                    ],
                },
                {
                    "question": "Which features?",
                    "options": [{ "label": "Search" }, { "label": "Tags" }],
                    "multi_select": true,
                },
            ] }),
        ),
        finish("tool_calls"),
    ]);
    bench.enqueue(&[delta(json!({ "content": "SQLite it is." })), finish("stop")]);
    let session = bench.service.create_session(None).unwrap().id;
    // Even where nothing needs approval, a question waits for its answer.
    bench
        .service
        .send(bench.request(&session, "Set up storage", ApprovalPolicy::Auto))
        .await
        .unwrap();
    bench
        .events
        .wait_for_ai(&session, "the question to wait for an answer", |events| {
            events.iter().any(|event| {
                matches!(event, AiEvent::ToolStatus { call_id, status: ToolStatus::AwaitingAnswer } if call_id == "q1")
            })
        })
        .await;
    // What is shown is what was asked, without an option for "other": the
    // user can always write.
    let stored = bench.service.session(&session).unwrap();
    let asked = stored
        .messages
        .iter()
        .flat_map(|message| &message.parts)
        .find_map(|part| match part {
            AiPart::ToolCall {
                name,
                args,
                summary,
                ..
            } if name == "ask_user" => Some((args.clone(), summary.clone())),
            _ => None,
        })
        .unwrap();
    let questions = quark_protocol::ai::AiQuestion::parse_all(&asked.0).unwrap();
    assert_eq!(questions.len(), 2);
    let labels: Vec<&str> = questions[0]
        .options
        .iter()
        .map(|option| option.label.as_str())
        .collect();
    assert_eq!(labels, ["SQLite", "Postgres"]);
    assert_eq!(asked.1, "Ask 2 questions");
    // It is not a call to allow, and no policy answers it.
    assert!(
        bench
            .service
            .decide(&session, "q1", ToolDecision::AllowOnce)
            .is_err()
    );
    bench.service.set_approval(&session, ApprovalPolicy::Auto);
    assert!(bench.service.is_busy(&session));
    assert!(
        bench
            .service
            .answer(&session, "nonsense", Vec::new())
            .is_err()
    );

    use quark_protocol::ai::AiAnswer;
    bench
        .service
        .answer(
            &session,
            "q1",
            vec![
                AiAnswer {
                    chosen: vec!["SQLite".into()],
                    other: String::new(),
                },
                AiAnswer {
                    chosen: vec!["Search".into()],
                    other: "and an export".into(),
                },
            ],
        )
        .unwrap();
    let events = bench.events.rest(&session).await;
    assert_eq!(last(&events), (StopReason::Complete, None));
    let sent = bench.server.requests_to("/v1/chat/completions");
    let told = last_of(&sent[1].json(), "tool");
    assert!(
        told.contains("Which database?") && told.contains("→ SQLite"),
        "{told}"
    );
    assert!(told.contains("→ Search; and an export"), "{told}");

    // Questions that are passed over say so; stopping ends the wait.
    bench.events.clear();
    bench.enqueue(&[
        call("q2", "ask_user", json!({ "questions": [{ "question": "Sure?", "options": [{ "label": "Yes" }, { "label": "No" }] }] })),
        finish("tool_calls"),
    ]);
    bench.enqueue(&[delta(json!({ "content": "Assuming yes." })), finish("stop")]);
    bench
        .service
        .send(bench.request(&session, "Go on", ApprovalPolicy::Auto))
        .await
        .unwrap();
    bench
        .events
        .wait_for_ai(&session, "the second question", |events| {
            events.iter().any(|event| {
                matches!(
                    event,
                    AiEvent::ToolStatus {
                        status: ToolStatus::AwaitingAnswer,
                        ..
                    }
                )
            })
        })
        .await;
    bench
        .service
        .answer(&session, "q2", vec![AiAnswer::default()])
        .unwrap();
    bench.events.rest(&session).await;
    let sent = bench.server.requests_to("/v1/chat/completions");
    assert!(last_of(&sent[3].json(), "tool").contains("did not answer"));
}

fn goal_of(events: &[AiEvent]) -> Vec<(quark_protocol::ai::GoalState, u32)> {
    events
        .iter()
        .filter_map(|event| match event {
            AiEvent::Goal { goal: Some(goal) } => Some((goal.state, goal.rounds)),
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn a_goal_keeps_the_assistant_at_work_until_it_says_it_is_met() {
    use quark_protocol::ai::GoalState;
    let bench = Bench::new().await;
    let session = bench.service.create_session(None).unwrap().id;
    // A goal has to say what, and needs an assistant that can act.
    let error = bench
        .service
        .send(bench.request(&session, "/goal", ApprovalPolicy::Auto))
        .await
        .unwrap_err();
    assert!(error.message.contains("/goal clear"), "{error}");
    let mut asking = bench.request(&session, "/goal the tests pass", ApprovalPolicy::Auto);
    asking.mode = AiMode::Ask;
    assert!(bench.service.send(asking).await.is_err());
    assert!(bench.service.session(&session).unwrap().goal.is_none());

    // First the model stops short; it is sent back. Then it says the goal
    // is met, and closes.
    bench.enqueue(&[
        delta(json!({ "content": "I looked around." })),
        finish("stop"),
    ]);
    bench.enqueue(&[
        call(
            "g1",
            "finish_goal",
            json!({ "met": true, "evidence": "cargo test: 12 passed" }),
        ),
        finish("tool_calls"),
    ]);
    bench.enqueue(&[delta(json!({ "content": "All green." })), finish("stop")]);
    bench
        .service
        .send(bench.request(&session, "/goal the tests pass", ApprovalPolicy::Auto))
        .await
        .unwrap();
    let events = bench.events.rest(&session).await;
    assert_eq!(
        goal_of(&events),
        [
            (GoalState::Active, 0),
            (GoalState::Active, 1),
            (GoalState::Met, 1),
        ]
    );
    let ends: Vec<bool> = events
        .iter()
        .filter_map(|event| match event {
            AiEvent::TurnFinished { next, .. } => Some(*next),
            _ => None,
        })
        .collect();
    assert_eq!(ends, [true, false]);
    let stored = bench.service.session(&session).unwrap();
    let goal = stored.goal.clone().unwrap();
    assert_eq!(
        (goal.state, goal.note.as_str()),
        (GoalState::Met, "cargo test: 12 passed")
    );
    // What sent it back is in the conversation, marked as Quark's own.
    let automatic: Vec<&quark_protocol::ai::AiMessage> = stored
        .messages
        .iter()
        .filter(|message| message.automatic)
        .collect();
    assert_eq!(automatic.len(), 1);
    assert!(
        matches!(&automatic[0].parts[0], AiPart::Text { text } if text.contains("The goal is not met yet: the tests pass"))
    );
    let sent = bench.server.requests_to("/v1/chat/completions");
    assert_eq!(sent.len(), 3);
    let first = sent[0].json();
    assert!(
        first["messages"][0]["content"]
            .to_string()
            .contains("# Goal"),
        "{first}"
    );
    assert!(first["tools"].to_string().contains("finish_goal"));
    assert!(last_of(&sent[1].json(), "user").contains("The goal is not met yet"));
    // Met: the next message is an ordinary one, without the goal's tool.
    bench.enqueue(&[delta(json!({ "content": "Hello." })), finish("stop")]);
    bench.events.clear();
    bench
        .service
        .send(bench.request(&session, "Thanks", ApprovalPolicy::Auto))
        .await
        .unwrap();
    let events = bench.events.rest(&session).await;
    assert!(goal_of(&events).is_empty());
    let sent = bench.server.requests_to("/v1/chat/completions");
    assert!(!sent[3].json()["tools"].to_string().contains("finish_goal"));
    assert!(
        !sent[3].json()["messages"][0]["content"]
            .to_string()
            .contains("# Goal")
    );
}

#[tokio::test]
async fn a_goal_pauses_when_the_work_stops_and_ends_when_it_is_dropped() {
    use quark_protocol::ai::GoalState;
    let bench = Bench::new().await;
    // The model is at work on the goal when the user stops it.
    bench.enqueue(&[
        call(
            "hold",
            "write_file",
            json!({ "path": "a.txt", "content": "x\n" }),
        ),
        finish("tool_calls"),
    ]);
    let session = bench.service.create_session(None).unwrap().id;
    bench
        .service
        .send(bench.request(&session, "/goal a.txt exists", ApprovalPolicy::Ask))
        .await
        .unwrap();
    bench
        .events
        .wait_for_ai(&session, "the call to wait", |events| {
            events.iter().any(|event| {
                matches!(
                    event,
                    AiEvent::ToolStatus {
                        status: ToolStatus::AwaitingApproval,
                        ..
                    }
                )
            })
        })
        .await;
    bench.service.cancel(&session);
    let events = bench.events.rest(&session).await;
    assert_eq!(last(&events).0, StopReason::Cancelled);
    let goal = bench.service.session(&session).unwrap().goal.unwrap();
    assert_eq!(goal.state, GoalState::Paused);
    assert!(goal.note.contains("you stopped"), "{}", goal.note);

    // A message takes the goal up again; the model gives up on it, which
    // also ends the work.
    bench.events.clear();
    bench.enqueue(&[
        call(
            "g1",
            "finish_goal",
            json!({ "met": false, "evidence": "The folder is read-only." }),
        ),
        finish("tool_calls"),
    ]);
    bench.enqueue(&[
        delta(json!({ "content": "I cannot write here." })),
        finish("stop"),
    ]);
    bench
        .service
        .send(bench.request(&session, "Try once more", ApprovalPolicy::Auto))
        .await
        .unwrap();
    let events = bench.events.rest(&session).await;
    assert_eq!(
        goal_of(&events),
        [(GoalState::Active, 0), (GoalState::Blocked, 0)]
    );
    assert_eq!(bench.server.requests_to("/v1/chat/completions").len(), 3);

    // Dropping a goal is said and done, also while the assistant works,
    // and what it works on then ends where it ends.
    bench.events.clear();
    let other = held_turn(&bench, "/goal held.txt exists").await;
    bench
        .service
        .send(bench.request(&other, "/goal clear", ApprovalPolicy::Auto))
        .await
        .unwrap();
    assert!(bench.service.session(&other).unwrap().goal.is_none());
    assert!(bench.service.session(&other).unwrap().queued.is_empty());
    bench.enqueue(&[delta(json!({ "content": "Left it." })), finish("stop")]);
    bench
        .service
        .decide(&other, "hold", ToolDecision::Deny)
        .unwrap();
    let events = bench.events.rest(&other).await;
    assert_eq!(last(&events), (StopReason::Complete, None));
    assert!(
        events
            .iter()
            .any(|event| matches!(event, AiEvent::Goal { goal: None }))
    );
}

#[tokio::test]
async fn work_cut_off_by_closing_is_taken_up_again() {
    let bench = Bench::new().await;
    let session = held_turn(&bench, "Write the file").await;
    assert!(
        !bench.service.session(&session).unwrap().interrupted,
        "a turn that runs is not one that was cut off"
    );

    // Quark is closed with the turn under way, and started again.
    let events = Arc::new(Events::default());
    let reopened = Bench::service(&bench.state, &events, &bench.host, &bench.server, false);
    let found = reopened.session(&session).unwrap();
    assert!(found.interrupted);
    // It is told to the interface too, which gets the session as JSON.
    assert_eq!(serde_json::to_value(&found).unwrap()["interrupted"], true);
    assert!(matches!(
        found
            .messages
            .last()
            .and_then(|message| message.parts.last()),
        Some(AiPart::ToolCall {
            status: ToolStatus::AwaitingApproval,
            ..
        })
    ));

    // Taking it up: the call that never finished is said to have been cut
    // off — it only waited for consent, so it is known not to have run —
    // and the model goes on from there.
    bench.enqueue(&[delta(json!({ "content": "Picking up." })), finish("stop")]);
    reopened
        .resume(bench.request(&session, "", ApprovalPolicy::Auto))
        .await
        .unwrap();
    let after = events.rest(&session).await;
    assert_eq!(last(&after), (StopReason::Complete, None));
    assert!(after.iter().any(|event| matches!(
        event,
        AiEvent::ToolResult { call_id, status: ToolStatus::Failed, result }
            if call_id == "hold" && result.output.contains("it did not run")
    )));
    let sent = bench.server.requests_to("/v1/chat/completions");
    assert!(last_of(&sent[1].json(), "tool").contains("Quark was closed while this waited"));
    let stored = reopened.session(&session).unwrap();
    assert!(!stored.interrupted);
    assert_eq!(
        stored.messages.len(),
        3,
        "no message was added in the user's name"
    );
    // With nothing cut off there is nothing to take up.
    assert!(
        reopened
            .resume(bench.request(&session, "", ApprovalPolicy::Auto))
            .await
            .is_err()
    );
}

#[tokio::test]
async fn a_waiting_message_that_cannot_be_sent_stays_waiting() {
    let bench = Bench::new().await;
    let session = held_turn(&bench, "Write the file").await;
    bench
        .service
        .send(bench.request(&session, "Then this", ApprovalPolicy::Auto))
        .await
        .unwrap();
    // The provider goes while the message waits. The turn under way has
    // what it needs and ends well; the message is not sent into nothing,
    // and it is not lost either.
    bench
        .service
        .delete_provider(&bench.provider)
        .await
        .unwrap();
    bench.enqueue(&[delta(json!({ "content": "Written." })), finish("stop")]);
    bench
        .service
        .decide(&session, "hold", ToolDecision::AllowOnce)
        .unwrap();
    let events = bench.events.rest(&session).await;
    assert_eq!(last(&events), (StopReason::Complete, None));
    assert!(!bench.service.is_busy(&session));
    let waiting = bench.service.session(&session).unwrap().queued;
    assert_eq!(waiting.len(), 1);
    assert_eq!(waiting[0].text, "Then this");
    // Sending it by hand says what is wrong, and leaves it where it is.
    let error = bench
        .service
        .steer(&session, &waiting[0].id)
        .await
        .unwrap_err();
    assert!(error.message.contains("Choose a provider"), "{error}");
    assert_eq!(bench.service.session(&session).unwrap().queued.len(), 1);
}

/// The tools a request offered the model, by name.
fn tools_of(request: &Value) -> Vec<String> {
    request["tools"]
        .as_array()
        .map(|tools| {
            tools
                .iter()
                .filter_map(|tool| tool["function"]["name"].as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

#[tokio::test]
async fn a_subagent_does_its_task_and_only_its_report_comes_back() {
    let bench = Bench::new().await;
    std::fs::write(
        bench.workspace.path().join("notes.txt"),
        "The answer is 42.\n",
    )
    .unwrap();
    // The assistant hands the question over…
    bench.enqueue(&[
        call(
            "call_sub",
            "subagent",
            json!({ "description": "Find the answer", "prompt": "Read notes.txt and report the answer it gives." }),
        ),
        finish("tool_calls"),
        usage(100, 10),
    ]);
    // …the subagent reads, tries to write, and reports…
    bench.enqueue(&[
        call("sub_1", "read_file", json!({ "path": "notes.txt" })),
        finish("tool_calls"),
        usage(30, 5),
    ]);
    bench.enqueue(&[
        call(
            "sub_2",
            "write_file",
            json!({ "path": "copy.txt", "content": "42" }),
        ),
        finish("tool_calls"),
    ]);
    bench.enqueue(&[
        delta(json!({ "content": "notes.txt says the answer is 42." })),
        finish("stop"),
        usage(40, 8),
    ]);
    // …and the assistant answers from the report.
    bench.enqueue(&[delta(json!({ "content": "It is 42." })), finish("stop")]);
    let (session, events) = bench.turn("What is the answer?", ApprovalPolicy::Ask).await;
    assert_eq!(last(&events), (StopReason::Complete, None));
    assert_eq!(text_of(&events), "It is 42.");

    let requests = bench
        .server
        .wait_for_requests("/v1/chat/completions", 5)
        .await;
    // The assistant is offered the tool; the subagent is offered neither
    // that one nor the others that are the assistant's own.
    let offered = tools_of(&requests[0].json());
    assert!(
        offered.contains(&"subagent".to_owned()) && offered.contains(&"update_tasks".to_owned())
    );
    let sub = requests[1].json();
    let sub_tools = tools_of(&sub);
    for own in ["subagent", "ask_user", "update_tasks", "finish_goal"] {
        assert!(
            !sub_tools.contains(&own.to_owned()),
            "{own} is not a subagent's"
        );
    }
    assert!(
        sub_tools.contains(&"read_file".to_owned()) && sub_tools.contains(&"write_file".to_owned())
    );
    // It starts from its task alone, told what it is.
    let messages = sub["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 2);
    assert!(
        messages[0]["content"]
            .as_str()
            .unwrap()
            .starts_with("You are a subagent")
    );
    assert_eq!(
        messages[1]["content"],
        "Read notes.txt and report the answer it gives."
    );
    // What it read stays with it; a change it may not make unasked is refused.
    assert!(last_of(&requests[2].json(), "tool").contains("The answer is 42."));
    assert!(last_of(&requests[3].json(), "tool").contains("needs the user's consent"));
    assert!(!bench.workspace.path().join("copy.txt").exists());
    // Only the report goes back into the conversation.
    let back = requests[4].json();
    assert_eq!(
        last_of(&back, "tool"),
        "\"notes.txt says the answer is 42.\""
    );
    assert!(
        !back.to_string().contains("The answer is 42.\\n"),
        "what it read is not the assistant's"
    );

    // The card follows the subagent at work and ends with what it did and found.
    let card: Vec<(ToolStatus, String)> = events
        .iter()
        .filter_map(|event| match event {
            AiEvent::ToolResult {
                call_id,
                status,
                result,
            } if call_id == "call_sub" => Some((*status, result.output.clone())),
            _ => None,
        })
        .collect();
    assert_eq!(card[0], (ToolStatus::Running, "Read notes.txt".to_owned()));
    assert_eq!(
        card[1],
        (
            ToolStatus::Running,
            "Read notes.txt\nWrite copy.txt".to_owned()
        )
    );
    assert_eq!(
        card.last().unwrap(),
        &(
            ToolStatus::Done,
            "Read notes.txt\nWrite copy.txt\n\nnotes.txt says the answer is 42.".to_owned()
        )
    );
    let summary = events.iter().find_map(|event| match event {
        AiEvent::ToolCall {
            call_id, summary, ..
        } if call_id == "call_sub" => Some(summary.clone()),
        _ => None,
    });
    assert_eq!(summary.as_deref(), Some("Subagent: Find the answer"));
    // What the subagent used counts towards the conversation.
    let stored = bench.service.session(&session).unwrap();
    assert_eq!(stored.usage.input, 100 + 30 + 40);
}

#[tokio::test]
async fn a_subagent_may_do_unasked_what_the_assistant_may() {
    let bench = Bench::new().await;
    bench.enqueue(&[
        call(
            "call_sub",
            "subagent",
            json!({ "description": "Write it", "prompt": "Write hello into hello.txt." }),
        ),
        finish("tool_calls"),
    ]);
    bench.enqueue(&[
        call(
            "sub_1",
            "write_file",
            json!({ "path": "hello.txt", "content": "hello\n" }),
        ),
        finish("tool_calls"),
    ]);
    bench.enqueue(&[delta(json!({ "content": "Written." })), finish("stop")]);
    bench.enqueue(&[delta(json!({ "content": "Done." })), finish("stop")]);
    let (session, events) = bench.turn("Have it written.", ApprovalPolicy::Auto).await;
    assert_eq!(last(&events), (StopReason::Complete, None));
    assert_eq!(
        std::fs::read_to_string(bench.workspace.path().join("hello.txt")).unwrap(),
        "hello\n"
    );
    // What it changed can be undone like anything else of the turn.
    let stored = bench.service.session(&session).unwrap();
    assert_eq!(stored.checkpoints.len(), 1);
    bench.service.undo_changes(&session).await.unwrap();
    assert!(!bench.workspace.path().join("hello.txt").exists());

    // A subagent without a task is none, and one that says nothing has failed.
    bench.events.clear();
    bench.enqueue(&[
        call(
            "call_empty",
            "subagent",
            json!({ "description": "Nothing" }),
        ),
        finish("tool_calls"),
    ]);
    bench.enqueue(&[delta(json!({ "content": "Could not." })), finish("stop")]);
    bench
        .service
        .send(bench.request(&session, "Again.", ApprovalPolicy::Auto))
        .await
        .unwrap();
    let events = bench.events.rest(&session).await;
    let failed = events.iter().find_map(|event| match event {
        AiEvent::ToolResult {
            call_id,
            status,
            result,
        } if call_id == "call_empty" => Some((*status, result.output.clone())),
        _ => None,
    });
    let (status, said) = failed.unwrap();
    assert_eq!(status, ToolStatus::Failed);
    assert!(said.starts_with("Give the subagent its task"), "{said}");
}

#[tokio::test]
async fn subtasks_are_kept_as_a_checklist() {
    let bench = Bench::new().await;
    bench.enqueue(&[
        call(
            "call_tasks",
            "update_tasks",
            json!({ "tasks": [
                { "title": "Read the parser", "status": "done" },
                { "title": "Fix the token", "status": "in_progress" },
                { "title": "Run the tests", "status": "pending" }
            ] }),
        ),
        finish("tool_calls"),
    ]);
    bench.enqueue(&[delta(json!({ "content": "On it." })), finish("stop")]);
    let (_, events) = bench.turn("Fix the parser.", ApprovalPolicy::Ask).await;
    let (summary, status) = events
        .iter()
        .find_map(|event| match event {
            AiEvent::ToolCall {
                call_id,
                summary,
                status,
                ..
            } if call_id == "call_tasks" => Some((summary.clone(), *status)),
            _ => None,
        })
        .unwrap();
    assert_eq!(summary, "Tasks: 1 of 3 done");
    assert_eq!(status, ToolStatus::Pending);
    // Keeping a list needs nobody's consent, whatever the policy.
    assert!(!events.iter().any(|event| matches!(
        event,
        AiEvent::ToolStatus {
            status: ToolStatus::AwaitingApproval,
            ..
        }
    )));
    let list = events
        .iter()
        .find_map(|event| match event {
            AiEvent::ToolResult {
                call_id, result, ..
            } if call_id == "call_tasks" => Some(result.output.clone()),
            _ => None,
        })
        .unwrap();
    assert_eq!(
        list,
        "[x] Read the parser\n[~] Fix the token\n[ ] Run the tests"
    );
    let requests = bench
        .server
        .wait_for_requests("/v1/chat/completions", 2)
        .await;
    assert_eq!(
        last_of(&requests[1].json(), "tool"),
        "\"Recorded: 1 of 3 done.\""
    );
}

#[tokio::test]
async fn the_instructions_closest_to_a_file_are_handed_over_with_it() {
    let bench = Bench::new().await;
    let root = bench.workspace.path();
    std::fs::write(root.join("AGENTS.md"), "Write British English.\n").unwrap();
    std::fs::create_dir_all(root.join("web/src")).unwrap();
    std::fs::write(root.join("web/AGENTS.md"), "Indent with tabs.\n").unwrap();
    std::fs::write(root.join("web/src/app.ts"), "export {};\n").unwrap();
    std::fs::write(root.join("notes.txt"), "notes\n").unwrap();
    bench.enqueue(&[
        call("call_1", "read_file", json!({ "path": "web/src/app.ts" })),
        finish("tool_calls"),
    ]);
    bench.enqueue(&[
        call("call_2", "read_file", json!({ "path": "web/src/app.ts" })),
        finish("tool_calls"),
    ]);
    bench.enqueue(&[delta(json!({ "content": "Read." })), finish("stop")]);
    let (session, events) = bench.turn("Look at the app.", ApprovalPolicy::Ask).await;
    assert_eq!(last(&events), (StopReason::Complete, None));
    let requests = bench
        .server
        .wait_for_requests("/v1/chat/completions", 3)
        .await;
    // The root's file is part of every request, and the others are named.
    let system = requests[0].json()["messages"][0]["content"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(
        system.contains("# Project instructions (AGENTS.md)\n\nWrite British English."),
        "{system}"
    );
    assert!(system.contains("- web/AGENTS.md\n"), "{system}");
    assert!(
        !system.contains("Indent with tabs."),
        "not before it goes there"
    );
    // Going below `web/` brings that directory's own instructions, once.
    let first = last_of(&requests[1].json(), "tool");
    assert!(first.contains("export {};"), "{first}");
    assert!(
        first.contains("files under `web/` have instructions of their own"),
        "{first}"
    );
    assert!(first.ends_with("Indent with tabs.\""), "{first}");
    let second = last_of(&requests[2].json(), "tool");
    assert!(!second.contains("Indent with tabs."), "{second}");
    // The user sees what was read, not the note.
    let shown = events
        .iter()
        .find_map(|event| match event {
            AiEvent::ToolResult {
                call_id, result, ..
            } if call_id == "call_1" => Some(result.output.clone()),
            _ => None,
        })
        .unwrap();
    assert!(!shown.contains("Indent with tabs."));

    // With the user's own file below `web/`, its instructions are told up front.
    bench.enqueue(&[delta(json!({ "content": "Yes." })), finish("stop")]);
    bench.events.clear();
    let mut request = bench.request(&session, "And now?", ApprovalPolicy::Ask);
    request.active_file = Some(root.join("web/src/app.ts").to_string_lossy().into_owned());
    bench.service.send(request).await.unwrap();
    bench.events.rest(&session).await;
    let requests = bench
        .server
        .wait_for_requests("/v1/chat/completions", 4)
        .await;
    let system = requests[3].json()["messages"][0]["content"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(system.contains("## Instructions for `web/`"), "{system}");
    assert!(system.contains("Indent with tabs."), "{system}");
}
