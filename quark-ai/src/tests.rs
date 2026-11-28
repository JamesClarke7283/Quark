// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! The harness end to end: providers, turns, approvals and sign-in against
//! mock servers.

use std::{sync::Arc, time::Duration};

use quark_protocol::{
    ai::{
        AiAttachment, AiEvent, AiMode, AiPart, AiSendRequest, ApprovalPolicy, AuthState, McpScope,
        McpServerInput, McpState, ProviderInput, ProviderKind, SkillScope, StopReason,
        ToolDecision, ToolStatus,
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
            AiEvent::MessageFinished { .. } => "finished",
            AiEvent::TitleChanged { .. } => "title",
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
        Some(AiEvent::TurnFinished { reason, error }) => (*reason, error.clone()),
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
    let at = |name: &str| root.join(name).to_string_lossy().into_owned();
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
    assert!(
        bench
            .service
            .send(bench.request(&session, "Again", ApprovalPolicy::Ask))
            .await
            .is_err()
    );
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
