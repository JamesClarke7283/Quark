// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! Ollama's native `POST /api/chat`, through `ollama-rs`.
//!
//! The native API is preferred over Ollama's OpenAI-compatible endpoint
//! because it reports what a model can do (tools, vision, thinking) and
//! streams thinking in a field of its own.
//!
//! Limits of the library that shape this module:
//!
//! * a failed request is reported as the response body only, without the HTTP
//!   status, so failures are classified from the server's words;
//! * tool calls carry no id (Ollama has none), so ids are made up here;
//! * a tool result cannot name the tool it answers, only follow it in order.

use futures::StreamExt;
use ollama_rs::{
    error::OllamaError,
    generation::{
        chat::{ChatMessage, MessageRole, request::ChatMessageRequest},
        parameters::ThinkType,
        tools::{ToolCall, ToolCallFunction, ToolInfo},
    },
};
use quark_protocol::ai::TokenUsage;
use serde_json::{Value, json};

use super::{
    Completion, Endpoint, EventSender, Finish, ModelRequest, StreamEvent, ThinkSplitter,
    WireMessage,
};
use crate::{
    error::{Failure, FailureKind, OptionalField},
    net::{HttpClients, failure_from_reqwest012},
};

pub(crate) async fn stream(
    endpoint: &Endpoint,
    http: &HttpClients,
    request: &ModelRequest,
    events: &EventSender,
) -> Result<Completion, Failure> {
    let client = endpoint.ollama_client(http)?;
    let chat_request = build_request(request)?;
    let mut chunks = client
        .send_chat_messages_stream(chat_request)
        .await
        .map_err(failure_from_ollama)?;

    let mut think = ThinkSplitter::default();
    let mut calls = 0usize;
    let mut produced = false;
    let mut usage = None;
    let mut done = false;
    while let Some(chunk) = chunks.next().await {
        // The library reports a broken connection as a unit error.
        let chunk = chunk.map_err(|()| {
            Failure::new(
                FailureKind::Connection,
                "The connection to the Ollama server was interrupted.",
            )
        })?;
        if let Some(thinking) = chunk.message.thinking.as_deref().filter(|t| !t.is_empty()) {
            produced = true;
            let _ = events.send(StreamEvent::Reasoning(thinking.to_owned()));
        }
        if !chunk.message.content.is_empty() {
            produced = true;
            for event in think.push(&chunk.message.content) {
                let _ = events.send(event);
            }
        }
        // Ollama sends each tool call whole.
        for call in &chunk.message.tool_calls {
            produced = true;
            let index = calls;
            calls += 1;
            let name = call.function.name.clone();
            let arguments = match &call.function.arguments {
                Value::Null => "{}".to_owned(),
                // Some models produce the arguments as a JSON string.
                Value::String(text) if text.trim_start().starts_with('{') => text.clone(),
                other => other.to_string(),
            };
            let _ = events.send(StreamEvent::CallStarted {
                index,
                id: String::new(),
                name: name.clone(),
            });
            let _ = events.send(StreamEvent::Call {
                index,
                id: String::new(),
                name,
                arguments,
            });
        }
        if chunk.done {
            done = true;
            usage = chunk.final_data.as_ref().map(|data| TokenUsage {
                input: data.prompt_eval_count,
                output: data.eval_count,
                cached: 0,
                reasoning: 0,
            });
            break;
        }
    }
    if let Some(event) = think.finish() {
        let _ = events.send(event);
    }
    if !done {
        // A stream that ends early is an error the server reported in a line
        // the library could not parse, or a dropped connection.
        return Err(if produced {
            Failure::new(
                FailureKind::Connection,
                "The Ollama server stopped answering before the response was complete.",
            )
        } else {
            Failure::protocol("The Ollama server closed the stream without sending a response.")
        });
    }
    Ok(Completion {
        finish: if calls > 0 {
            Finish::ToolCalls
        } else {
            Finish::Stop
        },
        usage,
        replay: None,
    })
}

/// The library's request for a neutral one.
pub(crate) fn build_request(request: &ModelRequest) -> Result<ChatMessageRequest, Failure> {
    let mut messages = vec![ChatMessage::system(request.system.clone())];
    for message in &request.messages {
        match message {
            WireMessage::User { text } => messages.push(ChatMessage::user(text.clone())),
            WireMessage::Assistant { text, calls, .. } => {
                let mut assistant = ChatMessage::new(MessageRole::Assistant, text.clone());
                assistant.tool_calls = calls
                    .iter()
                    .map(|call| ToolCall {
                        function: ToolCallFunction {
                            name: call.name.clone(),
                            // Ollama wants the arguments as an object.
                            arguments: serde_json::from_str::<Value>(&call.arguments)
                                .ok()
                                .filter(Value::is_object)
                                .unwrap_or_else(|| json!({})),
                        },
                    })
                    .collect();
                messages.push(assistant);
            }
            WireMessage::Tool { output, .. } => messages.push(ChatMessage::tool(output.clone())),
        }
    }

    let tools = request
        .tools
        .iter()
        .map(|tool| {
            serde_json::from_value::<ToolInfo>(json!({
                "type": "function",
                "function": {
                    "name": tool.name,
                    "description": tool.description,
                    "parameters": tool.parameters,
                }
            }))
            .map_err(|error| {
                Failure::new(
                    FailureKind::Other,
                    format!("The schema of the tool {} is not valid: {error}", tool.name),
                )
            })
        })
        .collect::<Result<Vec<_>, _>>()?;

    let mut chat = ChatMessageRequest::new(request.model.id.clone(), messages).tools(tools);
    if request.model.reasoning && !request.omit.contains(&OptionalField::Thinking) {
        chat = chat.think(match request.effective_effort() {
            Some("low") => ThinkType::Low,
            Some("medium") => ThinkType::Medium,
            Some("high") => ThinkType::High,
            _ => ThinkType::True,
        });
    }
    Ok(chat)
}

/// Classify an `ollama-rs` error.
pub(crate) fn failure_from_ollama(error: OllamaError) -> Failure {
    match error {
        OllamaError::ReqwestError(error) => failure_from_reqwest012(&error),
        // The body of a non-success response; the status is not available.
        OllamaError::Other(body) => Failure::from_message(&body),
        OllamaError::InternalError(internal) => Failure::from_message(&internal.message),
        OllamaError::JsonError(error) => Failure::protocol(format!(
            "The Ollama server sent a response that is not valid: {error}"
        )),
        OllamaError::ToolCallError(error) => Failure::new(FailureKind::Other, error.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use quark_protocol::ai::{ModelInfo, ProviderKind, WireApi};
    use tokio::sync::mpsc;

    use super::*;
    use crate::{
        testing::{MockServer, Reply, closed_port_url},
        wire::{ToolSpec, WireCall},
    };

    fn endpoint(base_url: &str) -> Endpoint {
        Endpoint {
            provider_id: "ollama".into(),
            provider_name: "Ollama".into(),
            kind: ProviderKind::Ollama,
            wire_api: WireApi::ChatCompletions,
            base_url: base_url.into(),
            bearer: None,
            headers: Default::default(),
        }
    }

    fn request() -> ModelRequest {
        ModelRequest {
            model: ModelInfo {
                id: "qwen3:8b".into(),
                tools: true,
                reasoning: true,
                ..ModelInfo::default()
            },
            system: "Be brief.".into(),
            messages: vec![WireMessage::User {
                text: "List the files".into(),
            }],
            tools: vec![ToolSpec {
                name: "list_directory".into(),
                description: "List a directory".into(),
                parameters: json!({ "type": "object", "properties": { "path": { "type": "string" } }, "required": [], "additionalProperties": false }),
            }],
            effort: None,
            session_id: "s".into(),
            omit: BTreeSet::new(),
        }
    }

    fn line(message: Value, done: bool) -> Value {
        let mut line = json!({ "model": "qwen3:8b", "created_at": "2026-11-24T10:00:00Z", "message": message, "done": done });
        if done {
            line["done_reason"] = json!("stop");
            line["total_duration"] = json!(5_000_000);
            line["load_duration"] = json!(1_000_000);
            line["prompt_eval_count"] = json!(42);
            line["prompt_eval_duration"] = json!(1_000_000);
            line["eval_count"] = json!(17);
            line["eval_duration"] = json!(3_000_000);
        }
        line
    }

    async fn run(
        server: &MockServer,
        endpoint: &Endpoint,
        request: &ModelRequest,
    ) -> (Result<Completion, Failure>, Vec<StreamEvent>) {
        let _ = server;
        let (tx, mut rx) = mpsc::unbounded_channel();
        let http = HttpClients::new(&Default::default());
        let result = stream(endpoint, &http, request, &tx).await;
        drop(tx);
        let mut events = Vec::new();
        while let Some(event) = rx.recv().await {
            events.push(event);
        }
        (result, events)
    }

    #[tokio::test]
    async fn thinking_text_tool_calls_and_usage_are_streamed() {
        let server = MockServer::start().await;
        server.enqueue(
            "/api/chat",
            Reply::ndjson(&[
                line(json!({ "role": "assistant", "content": "", "thinking": "The user wants " }), false),
                line(json!({ "role": "assistant", "content": "", "thinking": "a listing." }), false),
                line(json!({ "role": "assistant", "content": "Let me look." }), false),
                line(json!({ "role": "assistant", "content": "", "tool_calls": [
                    { "function": { "name": "list_directory", "arguments": { "path": "src" } } },
                    { "function": { "name": "list_directory", "arguments": { "path": "tests" } } }
                ]}), false),
                line(json!({ "role": "assistant", "content": "" }), true),
            ]),
        );
        let (result, events) = run(&server, &endpoint(&server.url("")), &request()).await;
        let completion = result.unwrap();
        assert_eq!(completion.finish, Finish::ToolCalls);
        assert_eq!(
            completion.usage,
            Some(TokenUsage {
                input: 42,
                output: 17,
                cached: 0,
                reasoning: 0
            })
        );
        assert_eq!(
            events,
            [
                StreamEvent::Reasoning("The user wants ".into()),
                StreamEvent::Reasoning("a listing.".into()),
                StreamEvent::Text("Let me look.".into()),
                StreamEvent::CallStarted {
                    index: 0,
                    id: String::new(),
                    name: "list_directory".into()
                },
                StreamEvent::Call {
                    index: 0,
                    id: String::new(),
                    name: "list_directory".into(),
                    arguments: r#"{"path":"src"}"#.into()
                },
                StreamEvent::CallStarted {
                    index: 1,
                    id: String::new(),
                    name: "list_directory".into()
                },
                StreamEvent::Call {
                    index: 1,
                    id: String::new(),
                    name: "list_directory".into(),
                    arguments: r#"{"path":"tests"}"#.into()
                },
            ]
        );

        let sent = &server.requests()[0];
        assert_eq!(
            (sent.method.as_str(), sent.path.as_str()),
            ("POST", "/api/chat")
        );
        assert_eq!(sent.header("authorization"), None);
        let body = sent.json();
        assert_eq!(body["model"], "qwen3:8b");
        assert_eq!(body["stream"], true);
        assert_eq!(body["think"], true);
        assert_eq!(body["messages"][0]["role"], "system");
        assert_eq!(
            body["messages"][1],
            json!({ "role": "user", "content": "List the files", "tool_calls": [], "thinking": null })
        );
        assert_eq!(body["tools"][0]["type"], "function");
        assert_eq!(body["tools"][0]["function"]["name"], "list_directory");
        assert_eq!(body["tools"][0]["function"]["parameters"]["type"], "object");
    }

    #[tokio::test]
    async fn an_api_key_and_a_path_prefix_are_honoured() {
        let server = MockServer::start().await;
        server.enqueue(
            "/proxy/api/chat",
            Reply::ndjson(&[line(json!({ "role": "assistant", "content": "Hi" }), true)]),
        );
        let mut endpoint = endpoint(&server.url("/proxy"));
        endpoint.bearer = Some("ollama-key".into());
        endpoint.headers.insert("X-Team".into(), "quark".into());
        let (result, events) = run(&server, &endpoint, &request()).await;
        assert_eq!(result.unwrap().finish, Finish::Stop);
        assert_eq!(events, [StreamEvent::Text("Hi".into())]);
        let sent = &server.requests()[0];
        assert_eq!(sent.header("authorization"), Some("Bearer ollama-key"));
        assert_eq!(sent.header("x-team"), Some("quark"));
    }

    #[test]
    fn the_conversation_and_options_are_converted() {
        let mut request = request();
        request.messages = vec![
            WireMessage::User {
                text: "List".into(),
            },
            WireMessage::Assistant {
                text: "Looking.".into(),
                reasoning: "hidden".into(),
                calls: vec![
                    WireCall {
                        id: "c1".into(),
                        name: "list_directory".into(),
                        arguments: r#"{"path":"src"}"#.into(),
                    },
                    WireCall {
                        id: "c2".into(),
                        name: "list_directory".into(),
                        arguments: "not json".into(),
                    },
                ],
                replay: None,
                current_turn: true,
            },
            WireMessage::Tool {
                call_id: "c1".into(),
                name: "list_directory".into(),
                output: "main.rs".into(),
            },
            WireMessage::Tool {
                call_id: "c2".into(),
                name: "list_directory".into(),
                output: "error".into(),
            },
        ];
        request.model.efforts = vec!["low".into(), "medium".into(), "high".into()];
        request.effort = Some("high".into());
        let body = serde_json::to_value(build_request(&request).unwrap()).unwrap();
        assert_eq!(body["think"], "high");
        let messages = body["messages"].as_array().unwrap();
        assert_eq!(messages.len(), 5);
        assert_eq!(messages[2]["role"], "assistant");
        assert_eq!(messages[2]["content"], "Looking.");
        assert_eq!(
            messages[2]["thinking"],
            Value::Null,
            "reasoning is not sent back"
        );
        assert_eq!(
            messages[2]["tool_calls"][0]["function"],
            json!({ "name": "list_directory", "arguments": { "path": "src" } })
        );
        assert_eq!(
            messages[2]["tool_calls"][1]["function"]["arguments"],
            json!({})
        );
        assert_eq!(
            messages[3],
            json!({ "role": "tool", "content": "main.rs", "tool_calls": [], "thinking": null })
        );

        request.omit.insert(OptionalField::Thinking);
        let body = serde_json::to_value(build_request(&request).unwrap()).unwrap();
        assert!(body.get("think").is_none());
        request.omit.clear();
        request.model.reasoning = false;
        request.tools.clear();
        let body = serde_json::to_value(build_request(&request).unwrap()).unwrap();
        assert!(body.get("think").is_none() && body.get("tools").is_none());
    }

    #[tokio::test]
    async fn server_errors_are_classified_from_their_text() {
        let server = MockServer::start().await;
        let endpoint = endpoint(&server.url(""));
        server.enqueue(
            "/api/chat",
            Reply::json(
                404,
                json!({ "error": "model \"nope\" not found, try pulling it first" }),
            ),
        );
        let (result, _) = run(&server, &endpoint, &request()).await;
        assert_eq!(result.unwrap_err().kind, FailureKind::ModelNotFound);

        server.enqueue(
            "/api/chat",
            Reply::json(
                400,
                json!({ "error": "registry.ollama.ai/library/gemma3:4b does not support tools" }),
            ),
        );
        let (result, _) = run(&server, &endpoint, &request()).await;
        assert_eq!(result.unwrap_err().kind, FailureKind::NoToolSupport);

        server.enqueue(
            "/api/chat",
            Reply::json(
                400,
                json!({ "error": "\"llama3\" does not support thinking" }),
            ),
        );
        let (result, _) = run(&server, &endpoint, &request()).await;
        assert_eq!(
            result.unwrap_err().kind,
            FailureKind::UnsupportedField(OptionalField::Thinking)
        );

        server.enqueue(
            "/api/chat",
            Reply::json(401, json!({ "error": "unauthorized" })),
        );
        let (result, _) = run(&server, &endpoint, &request()).await;
        assert_eq!(result.unwrap_err().kind, FailureKind::Auth);
    }

    #[tokio::test]
    async fn a_server_that_is_not_running_is_reported_as_refused() {
        let server = MockServer::start().await;
        let (result, events) = run(&server, &endpoint(&closed_port_url().await), &request()).await;
        assert_eq!(result.unwrap_err().kind, FailureKind::Refused);
        assert!(events.is_empty());
    }

    #[tokio::test]
    async fn a_stream_that_ends_early_is_an_error() {
        let server = MockServer::start().await;
        let endpoint = endpoint(&server.url(""));
        server.enqueue(
            "/api/chat",
            Reply::ndjson(&[line(
                json!({ "role": "assistant", "content": "Half" }),
                false,
            )]),
        );
        let (result, events) = run(&server, &endpoint, &request()).await;
        assert_eq!(result.unwrap_err().kind, FailureKind::Connection);
        assert_eq!(events, [StreamEvent::Text("Half".into())]);

        server.enqueue("/api/chat", Reply::ndjson(&[]));
        let (result, _) = run(&server, &endpoint, &request()).await;
        assert_eq!(result.unwrap_err().kind, FailureKind::Protocol);
    }

    #[tokio::test]
    async fn inline_think_tags_are_split_from_the_answer() {
        let server = MockServer::start().await;
        server.enqueue(
            "/api/chat",
            Reply::ndjson(&[
                line(
                    json!({ "role": "assistant", "content": "<think>hm" }),
                    false,
                ),
                line(
                    json!({ "role": "assistant", "content": "m</think>Yes." }),
                    true,
                ),
            ]),
        );
        let (result, events) = run(&server, &endpoint(&server.url("")), &request()).await;
        result.unwrap();
        assert_eq!(
            events,
            [
                StreamEvent::Reasoning("hm".into()),
                StreamEvent::Reasoning("m".into()),
                StreamEvent::Text("Yes.".into())
            ]
        );
    }
}
