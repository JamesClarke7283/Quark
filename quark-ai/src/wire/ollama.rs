// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! Ollama's native `POST /api/chat`, with the types of `ollama-rs`.
//!
//! The native API is preferred over Ollama's OpenAI-compatible endpoint
//! because it reports what a model can do (tools, vision, thinking) and
//! streams thinking in a field of its own.
//!
//! The request is sent from here and not by the library, whose `think` knows
//! three levels and no others: what a model's thinking can be set to is the
//! model's own to define (see [`efforts_of`]). It also keeps the HTTP status
//! of a failure and what the server says when it gives up half way.
//!
//! What the API itself leaves out: tool calls carry no id, so ids are made
//! up here, and a tool result can only follow the call it answers in order.

use futures::StreamExt;
use ollama_rs::{
    error::OllamaError,
    generation::{
        chat::{ChatMessage, ChatMessageResponse, MessageRole, request::ChatMessageRequest},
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
    net::{self, HttpClients, failure_from_reqwest012},
};

/// The level that switches thinking off, by the name OpenAI-compatible
/// servers (Ollama's own among them) use for it.
pub(crate) const THINKING_OFF: &str = "none";
/// The level that switches thinking on, for a model that knows no more than
/// on and off.
pub(crate) const THINKING_ON: &str = "on";

/// The levels in what `/api/show` says of a model's thinking
/// (`{"values": [false, "low", "high"], "default": "high"}`), weakest first.
/// `None` when it says nothing; no levels when the model does not think.
///
/// The values are the model's own: `false` and `true` switch thinking off
/// and on, a string is a level by name. `true` beside named levels is one
/// of them, whichever the model takes for its usual one, so it is not a
/// level to offer.
pub(crate) fn efforts_of(thinking: &Value) -> Option<Vec<String>> {
    let values = thinking.get("values")?.as_array()?;
    let mut levels: Vec<String> = Vec::new();
    for name in values.iter().filter_map(Value::as_str).map(str::trim) {
        if !name.is_empty() && !levels.iter().any(|known| known == name) {
            levels.push(name.to_owned());
        }
    }
    if levels.is_empty() && values.contains(&Value::Bool(true)) {
        levels.push(THINKING_ON.to_owned());
    }
    // Off is a level only where there is something to switch off.
    if values.contains(&Value::Bool(false))
        && !levels.is_empty()
        && !levels.iter().any(|name| name == THINKING_OFF)
    {
        levels.insert(0, THINKING_OFF.to_owned());
    }
    Some(levels)
}

/// Whether what `/api/show` says of a model's thinking is that it has none.
pub(crate) fn never_thinks(thinking: &Value) -> bool {
    thinking
        .get("values")
        .and_then(Value::as_array)
        .is_some_and(|values| {
            !values.is_empty() && values.iter().all(|value| value == &Value::Bool(false))
        })
}

/// The address of `path` in Ollama's native API, for a server whose address
/// was given with or without the `/v1` of its OpenAI-compatible one.
pub(crate) fn native_url(base_url: &str, path: &str) -> String {
    let base = base_url.trim_end_matches('/');
    let base = base.strip_suffix("/v1").unwrap_or(base);
    format!("{}{path}", base.trim_end_matches('/'))
}

/// Takes a stream of bytes apart into its lines. A character may be cut in
/// two by the pieces the bytes arrive in; a line never is.
#[derive(Default)]
struct Lines {
    kept: Vec<u8>,
}

impl Lines {
    /// The lines that `bytes` completes.
    fn push(&mut self, bytes: &[u8]) -> Vec<String> {
        self.kept.extend_from_slice(bytes);
        let Some(end) = self.kept.iter().rposition(|byte| *byte == b'\n') else {
            return Vec::new();
        };
        let rest = self.kept.split_off(end + 1);
        let whole = std::mem::replace(&mut self.kept, rest);
        lines_in(&whole)
    }

    /// The last line, when the stream ended without a line break.
    fn finish(self) -> Vec<String> {
        lines_in(&self.kept)
    }
}

fn lines_in(bytes: &[u8]) -> Vec<String> {
    String::from_utf8_lossy(bytes)
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_owned)
        .collect()
}

/// What has been read of an answer.
struct Answer<'a> {
    events: &'a EventSender,
    think: ThinkSplitter,
    calls: usize,
    produced: bool,
    usage: Option<TokenUsage>,
    done: bool,
}

impl Answer<'_> {
    /// Take in one line of the stream.
    fn line(&mut self, line: &str) -> Result<(), Failure> {
        let chunk = match serde_json::from_str::<ChatMessageResponse>(line) {
            Ok(chunk) => chunk,
            Err(error) => {
                // The server gave up after it had begun to answer.
                let gave_up = serde_json::from_str::<Value>(line)
                    .is_ok_and(|value| value.get("error").is_some());
                if gave_up {
                    return Err(Failure::from_message(line));
                }
                log::debug!("a line of an Ollama server could not be read: {error}");
                return Ok(());
            }
        };
        if let Some(thinking) = chunk.message.thinking.as_deref().filter(|t| !t.is_empty()) {
            self.produced = true;
            let _ = self
                .events
                .send(StreamEvent::Reasoning(thinking.to_owned()));
        }
        if !chunk.message.content.is_empty() {
            self.produced = true;
            for event in self.think.push(&chunk.message.content) {
                let _ = self.events.send(event);
            }
        }
        // Ollama sends each tool call whole.
        for call in &chunk.message.tool_calls {
            self.produced = true;
            let index = self.calls;
            self.calls += 1;
            let name = call.function.name.clone();
            let arguments = match &call.function.arguments {
                Value::Null => "{}".to_owned(),
                // Some models produce the arguments as a JSON string.
                Value::String(text) if text.trim_start().starts_with('{') => text.clone(),
                other => other.to_string(),
            };
            let _ = self.events.send(StreamEvent::CallStarted {
                index,
                id: String::new(),
                name: name.clone(),
            });
            let _ = self.events.send(StreamEvent::Call {
                index,
                id: String::new(),
                name,
                arguments,
            });
        }
        if chunk.done {
            self.done = true;
            self.usage = chunk.final_data.as_ref().map(|data| TokenUsage {
                input: data.prompt_eval_count,
                output: data.eval_count,
                cached: 0,
                reasoning: 0,
            });
        }
        Ok(())
    }
}

pub(crate) async fn stream(
    endpoint: &Endpoint,
    http: &HttpClients,
    request: &ModelRequest,
    events: &EventSender,
) -> Result<Completion, Failure> {
    let url = native_url(&endpoint.base_url, "/api/chat");
    let response = http
        .for_url(&url)
        .post(&url)
        .headers(endpoint.header_map(&[])?)
        .json(&build_request(request)?)
        .send()
        .await
        .map_err(|error| net::failure_from_reqwest(&error))?;
    if !response.status().is_success() {
        let failure = net::read_failure(response).await;
        return Err(Failure::from_http(
            failure.status,
            failure.retry_after,
            &failure.body,
        ));
    }

    let mut answer = Answer {
        events,
        think: ThinkSplitter::default(),
        calls: 0,
        produced: false,
        usage: None,
        done: false,
    };
    let mut lines = Lines::default();
    let mut body = response.bytes_stream();
    let mut outcome = Ok(());
    'reading: while let Some(piece) = body.next().await {
        let piece = match piece {
            Ok(piece) => piece,
            Err(error) => {
                log::debug!("the answer of an Ollama server broke off: {error}");
                outcome = Err(Failure::new(
                    FailureKind::Connection,
                    "The connection to the Ollama server was interrupted.",
                ));
                break;
            }
        };
        for line in lines.push(&piece) {
            outcome = answer.line(&line);
            if outcome.is_err() || answer.done {
                break 'reading;
            }
        }
    }
    if outcome.is_ok() && !answer.done {
        for line in lines.finish() {
            outcome = outcome.and_then(|()| answer.line(&line));
        }
    }
    if let Some(event) = answer.think.finish() {
        let _ = events.send(event);
    }
    outcome?;
    if !answer.done {
        return Err(if answer.produced {
            Failure::new(
                FailureKind::Connection,
                "The Ollama server stopped answering before the response was complete.",
            )
        } else {
            Failure::protocol("The Ollama server closed the stream without sending a response.")
        });
    }
    Ok(Completion {
        finish: if answer.calls > 0 {
            Finish::ToolCalls
        } else {
            Finish::Stop
        },
        usage: answer.usage,
        replay: None,
    })
}

/// How the request sets the model's thinking. `None` when the user has not
/// chosen a level: then nothing is said, and the model does as it does by
/// default.
fn think(request: &ModelRequest) -> Option<Value> {
    if !request.model.reasoning || request.omit.contains(&OptionalField::Thinking) {
        return None;
    }
    request.effective_effort().map(|level| match level {
        THINKING_OFF => json!(false),
        THINKING_ON => json!(true),
        level => json!(level),
    })
}

/// The body of the request for a neutral one.
pub(crate) fn build_request(request: &ModelRequest) -> Result<Value, Failure> {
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

    let chat = ChatMessageRequest::new(request.model.id.clone(), messages).tools(tools);
    let mut body = serde_json::to_value(&chat).map_err(|error| {
        Failure::new(
            FailureKind::Other,
            format!("Could not build the request: {error}"),
        )
    })?;
    body["stream"] = json!(true);
    if let Some(think) = think(request) {
        body["think"] = think;
    }
    Ok(body)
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
        assert!(body.get("think").is_none(), "no level was chosen");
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
        let body = build_request(&request).unwrap();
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
        let body = build_request(&request).unwrap();
        assert!(body.get("think").is_none());
        request.omit.clear();
        request.model.reasoning = false;
        request.tools.clear();
        let body = build_request(&request).unwrap();
        assert!(body.get("think").is_none() && body.get("tools").is_none());
    }

    #[test]
    fn the_levels_are_the_models_own() {
        let levels = |values: Value| efforts_of(&json!({ "values": values, "default": null }));
        let named = |list: &[&str]| Some(list.iter().map(|name| (*name).to_owned()).collect());
        assert_eq!(
            levels(json!(["low", "medium", "high"])),
            named(&["low", "medium", "high"])
        );
        assert_eq!(
            levels(json!([false, "low", "high", "max"])),
            named(&["none", "low", "high", "max"])
        );
        // Off and on, and nothing in between.
        assert_eq!(levels(json!([false, true])), named(&["none", "on"]));
        // On, beside named levels, is one of them.
        assert_eq!(
            levels(json!([false, true, "low", "max"])),
            named(&["none", "low", "max"])
        );
        assert_eq!(
            levels(json!([true, false, "medium"])),
            named(&["none", "medium"])
        );
        // A single level is shown as well: it says how the model thinks.
        assert_eq!(levels(json!([true])), named(&["on"]));
        assert_eq!(levels(json!(["max", "max", " ", 3])), named(&["max"]));
        // Nothing to set: the model does not think.
        assert_eq!(levels(json!([false])), named(&[]));
        assert_eq!(levels(json!([])), named(&[]));
        // Nothing said.
        assert_eq!(efforts_of(&Value::Null), None);
        assert_eq!(efforts_of(&json!({ "default": true })), None);

        assert!(never_thinks(&json!({ "values": [false] })));
        assert!(!never_thinks(&json!({ "values": [false, true] })));
        assert!(!never_thinks(&json!({ "values": [] })) && !never_thinks(&Value::Null));
    }

    #[test]
    fn a_level_is_sent_the_way_the_model_names_it() {
        let mut request = request();
        let sent = |request: &ModelRequest| build_request(request).unwrap().get("think").cloned();
        // No level was chosen: nothing is said, whether levels are known…
        assert_eq!(sent(&request), None);
        request.model.efforts = ["none", "low", "max"].map(str::to_owned).to_vec();
        // …or not, and the model does as it does by default.
        assert_eq!(sent(&request), None);
        for (effort, think) in [
            ("max", json!("max")),
            ("low", json!("low")),
            ("none", json!(false)),
        ] {
            request.effort = Some(effort.into());
            assert_eq!(sent(&request), Some(think), "{effort}");
        }
        // A level of some other model is not sent.
        request.effort = Some("medium".into());
        assert_eq!(sent(&request), None);
        request.model.efforts = ["none", "on"].map(str::to_owned).to_vec();
        request.effort = Some("on".into());
        assert_eq!(sent(&request), Some(json!(true)));
        // Nor one the server has refused.
        request.omit.insert(OptionalField::ReasoningEffort);
        assert_eq!(sent(&request), None);
    }

    #[test]
    fn lines_are_put_together_from_pieces() {
        let mut lines = Lines::default();
        let text = "{\"a\":\"é\"}\n\n{\"b\":1}".as_bytes();
        // Cut in the middle of the two bytes of the accented letter.
        assert!(lines.push(&text[..7]).is_empty());
        assert_eq!(lines.push(&text[7..]), ["{\"a\":\"é\"}"]);
        assert_eq!(lines.finish(), ["{\"b\":1}"]);
    }

    #[test]
    fn the_native_api_is_found_from_either_address() {
        for base in [
            "http://localhost:11434",
            "http://localhost:11434/",
            "http://localhost:11434/v1",
            "http://localhost:11434/v1/",
        ] {
            assert_eq!(
                native_url(base, "/api/show"),
                "http://localhost:11434/api/show"
            );
        }
        assert_eq!(
            native_url("https://proxy.example.com/ollama", "/api/chat"),
            "https://proxy.example.com/ollama/api/chat"
        );
    }

    #[tokio::test]
    async fn a_server_that_gives_up_half_way_is_quoted() {
        let server = MockServer::start().await;
        server.enqueue(
            "/api/chat",
            Reply::ndjson(&[
                line(json!({ "role": "assistant", "content": "Half" }), false),
                json!({ "error": "an error was encountered while running the model" }),
            ]),
        );
        let (result, events) = run(&server, &endpoint(&server.url("")), &request()).await;
        let failure = result.unwrap_err();
        assert!(
            failure.detail.contains("while running the model"),
            "{failure:?}"
        );
        assert_eq!(events, [StreamEvent::Text("Half".into())]);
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
