// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! `POST /responses` with streaming, through `async-openai`.
//!
//! Used for OpenAI-compatible providers configured for the Responses API and
//! for "Sign in with ChatGPT", which accepts nothing else.
//!
//! Requests are stateless (`store: false`): the server keeps nothing between
//! rounds, so every request carries the whole conversation. For reasoning
//! models that includes the reasoning items of earlier rounds with their
//! encrypted content, which is why the output items of each round are captured
//! verbatim (see [`Replay`]) and sent back to the provider that produced them.
//!
//! The events are read as raw JSON through the library's "bring your own
//! types" interface: the event vocabulary grows with every API release, and an
//! unknown event must be skipped rather than end the stream.

use std::collections::BTreeMap;

use async_openai::{error::OpenAIError, traits::RequestOptionsBuilder};
use futures::StreamExt;
use quark_protocol::ai::{ProviderKind, TokenUsage};
use serde_json::{Value, json};

use super::{
    Completion, Endpoint, EventSender, Finish, ModelRequest, Replay, StreamEvent, WireMessage,
    number, string,
};
use crate::{
    error::{Failure, FailureKind, OptionalField},
    net::{HttpClients, failure_from_openai},
};

pub(crate) async fn stream(
    endpoint: &Endpoint,
    http: &HttpClients,
    request: &ModelRequest,
    events: &EventSender,
) -> Result<Completion, Failure> {
    let client = endpoint.openai_client(http, &session_headers(endpoint, request))?;
    let body = build_body(endpoint, request);
    let mut stream = client
        .responses()
        .header("accept", "text/event-stream")
        .map_err(failure_from_openai)?
        .create_stream_byot::<_, Value>(body)
        .await
        .map_err(failure_from_openai)?;

    let mut state = ResponseState::default();
    while let Some(event) = stream.next().await {
        match event {
            Ok(event) => {
                if let Some(completion) = state.apply(&event, endpoint, events)? {
                    return Ok(completion);
                }
            }
            // An event that is not JSON carries nothing we could use.
            Err(OpenAIError::JSONDeserialize(error, content)) => {
                log::debug!("Skipping a stream event that is not JSON ({error}): {content:.120}");
            }
            Err(error) => return Err(failure_from_openai(error)),
        }
    }
    state.ended_without_completion(endpoint)
}

/// The headers ChatGPT expects on model requests. They mirror the Codex
/// client: ChatGPT derives its prompt-cache affinity from `session-id`.
fn session_headers<'a>(
    endpoint: &Endpoint,
    request: &'a ModelRequest,
) -> Vec<(&'static str, &'a str)> {
    if endpoint.kind != ProviderKind::ChatGpt {
        return Vec::new();
    }
    let session = request.session_id.as_str();
    vec![
        ("session-id", session),
        ("thread-id", session),
        ("x-client-request-id", session),
    ]
}

/// The JSON body of the request.
pub(crate) fn build_body(endpoint: &Endpoint, request: &ModelRequest) -> Value {
    let mut input: Vec<Value> = Vec::new();
    for message in &request.messages {
        match message {
            WireMessage::User { text } => input.push(json!({ "role": "user", "content": text })),
            WireMessage::Assistant {
                text,
                calls,
                replay,
                ..
            } => {
                let replayed = replay
                    .as_ref()
                    .filter(|replay| replay.provider_id == endpoint.provider_id)
                    .map(|replay| replay.items.as_slice())
                    .unwrap_or_default();
                let mut pending: Vec<&super::WireCall> = calls.iter().collect();
                let mut said = false;
                for item in replayed {
                    match string(item, "type") {
                        // The model's own reasoning: only usable when the
                        // server gave us its encrypted form, since nothing is
                        // stored on its side.
                        Some("reasoning") if string(item, "encrypted_content").is_some() => {
                            let mut reasoning = json!({
                                "type": "reasoning",
                                "summary": item.get("summary").cloned().unwrap_or_else(|| json!([])),
                                "encrypted_content": item["encrypted_content"],
                            });
                            if let Some(id) = string(item, "id") {
                                reasoning["id"] = json!(id);
                            }
                            input.push(reasoning);
                        }
                        Some("message") => {
                            let said_here = output_text(item);
                            if !said_here.is_empty() {
                                said = true;
                                input.push(json!({ "role": "assistant", "content": said_here }));
                            }
                        }
                        // Only calls that were carried out have an output to
                        // pair with; an unanswered call would be rejected.
                        Some("function_call") => {
                            let id = string(item, "call_id").unwrap_or_default();
                            if let Some(position) = pending.iter().position(|call| call.id == id) {
                                input.push(function_call(pending.remove(position)));
                            }
                        }
                        _ => {}
                    }
                }
                if !said && !text.is_empty() {
                    input.push(json!({ "role": "assistant", "content": text }));
                }
                for call in pending {
                    input.push(function_call(call));
                }
            }
            WireMessage::Tool {
                call_id, output, ..
            } => input.push(json!({
                "type": "function_call_output",
                "call_id": call_id,
                "output": output,
            })),
        }
    }

    let mut body = json!({
        "model": request.model.id,
        "instructions": request.system,
        "input": input,
        "store": false,
        "stream": true,
    });
    if !request.tools.is_empty() {
        body["tools"] = request
            .tools
            .iter()
            .map(|tool| {
                json!({
                    "type": "function",
                    "name": tool.name,
                    "description": tool.description,
                    "parameters": tool.parameters,
                    "strict": false,
                })
            })
            .collect();
        if !request.omit.contains(&OptionalField::ParallelToolCalls) {
            body["parallel_tool_calls"] = json!(true);
        }
    }
    if request.model.reasoning {
        let mut reasoning = serde_json::Map::new();
        if let Some(effort) = request.effective_effort() {
            reasoning.insert("effort".into(), json!(effort));
        }
        if !request.omit.contains(&OptionalField::Thinking) {
            reasoning.insert("summary".into(), json!("auto"));
            body["include"] = json!(["reasoning.encrypted_content"]);
        }
        if !reasoning.is_empty() {
            body["reasoning"] = Value::Object(reasoning);
        }
    }
    body
}

fn function_call(call: &super::WireCall) -> Value {
    json!({
        "type": "function_call",
        "call_id": call.id,
        "name": call.name,
        "arguments": call.arguments,
    })
}

/// The text of a `message` output item.
fn output_text(item: &Value) -> String {
    item.get("content")
        .and_then(Value::as_array)
        .map(|parts| {
            parts
                .iter()
                .filter_map(|part| string(part, "text").or_else(|| string(part, "refusal")))
                .collect::<Vec<_>>()
                .join("")
        })
        .unwrap_or_default()
}

/// The summary (or, for open models, the plain text) of a `reasoning` item.
fn reasoning_text(item: &Value) -> String {
    let texts = |key: &str| {
        item.get(key)
            .and_then(Value::as_array)
            .map(|parts| {
                parts
                    .iter()
                    .filter_map(|part| string(part, "text"))
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default()
    };
    let summary = texts("summary");
    if summary.is_empty() {
        texts("content").join("\n\n")
    } else {
        summary.join("\n\n")
    }
}

fn parse_usage(usage: &Value) -> TokenUsage {
    let details = |key: &str, field: &str| usage.get(key).and_then(|d| number(d, field));
    TokenUsage {
        input: number(usage, "input_tokens").unwrap_or(0),
        output: number(usage, "output_tokens").unwrap_or(0),
        cached: details("input_tokens_details", "cached_tokens").unwrap_or(0),
        reasoning: details("output_tokens_details", "reasoning_tokens").unwrap_or(0),
    }
}

/// A function call being streamed.
#[derive(Debug, Default)]
struct CallSlot {
    /// Position among the calls of this response, used as the event index.
    ordinal: usize,
    id: String,
    name: String,
    arguments: String,
    started: bool,
    done: bool,
}

#[derive(Debug, Default)]
struct ResponseState {
    /// Function calls by `output_index`.
    calls: BTreeMap<u64, CallSlot>,
    /// Output items in the order they completed.
    items: Vec<Value>,
    /// Output indices whose text or reasoning arrived as deltas.
    streamed_text: Vec<u64>,
    streamed_reasoning: Vec<u64>,
    /// Whether anything of an answer has been seen.
    produced: bool,
}

impl ResponseState {
    /// Handle one event. Returns the completion when the response is over.
    fn apply(
        &mut self,
        event: &Value,
        endpoint: &Endpoint,
        events: &EventSender,
    ) -> Result<Option<Completion>, Failure> {
        let output_index = number(event, "output_index").unwrap_or(0);
        match string(event, "type").unwrap_or_default() {
            "response.output_text.delta" | "response.refusal.delta" => {
                if let Some(delta) = string(event, "delta") {
                    self.produced = true;
                    remember(&mut self.streamed_text, output_index);
                    let _ = events.send(StreamEvent::Text(delta.to_owned()));
                }
            }
            "response.reasoning_summary_text.delta" | "response.reasoning_text.delta" => {
                if let Some(delta) = string(event, "delta") {
                    self.produced = true;
                    remember(&mut self.streamed_reasoning, output_index);
                    let _ = events.send(StreamEvent::Reasoning(delta.to_owned()));
                }
            }
            // A summary has several parts; they read as paragraphs.
            "response.reasoning_summary_part.added" => {
                if number(event, "summary_index").unwrap_or(0) > 0 {
                    let _ = events.send(StreamEvent::Reasoning("\n\n".to_owned()));
                }
            }
            "response.output_item.added" => {
                if let Some(item) = event.get("item").filter(|item| is_function_call(item)) {
                    self.produced = true;
                    self.start_call(output_index, item, events);
                }
            }
            "response.function_call_arguments.delta" => {
                if let (Some(slot), Some(delta)) =
                    (self.calls.get_mut(&output_index), string(event, "delta"))
                {
                    slot.arguments.push_str(delta);
                }
            }
            "response.function_call_arguments.done" => {
                if let (Some(slot), Some(arguments)) = (
                    self.calls.get_mut(&output_index),
                    string(event, "arguments"),
                ) {
                    slot.arguments = arguments.to_owned();
                }
            }
            "response.output_item.done" => {
                if let Some(item) = event.get("item") {
                    self.produced = true;
                    self.finish_item(output_index, item, events);
                }
            }
            "response.completed" | "response.incomplete" => {
                let response = event.get("response").unwrap_or(&Value::Null);
                // Servers that do not send item events still list the output.
                if self.items.is_empty()
                    && let Some(output) = response.get("output").and_then(Value::as_array)
                {
                    for (index, item) in output.iter().enumerate() {
                        self.finish_item(index as u64, item, events);
                    }
                }
                self.finish_calls(events);
                let reason = response
                    .get("incomplete_details")
                    .and_then(|details| string(details, "reason"))
                    .unwrap_or_default();
                let finish = if self.calls.values().any(|call| call.done) {
                    Finish::ToolCalls
                } else if reason == "max_output_tokens" || reason == "max_tokens" {
                    Finish::Length
                } else if reason == "content_filter" {
                    Finish::Filtered
                } else {
                    Finish::Stop
                };
                return Ok(Some(Completion {
                    finish,
                    usage: response
                        .get("usage")
                        .filter(|usage| usage.is_object())
                        .map(parse_usage),
                    replay: self.replay(endpoint),
                }));
            }
            "response.failed" => {
                let error = event
                    .get("response")
                    .and_then(|response| response.get("error"))
                    .filter(|error| !error.is_null());
                return Err(match error {
                    Some(error) => Failure::from_stream_error(error),
                    None => Failure::new(
                        FailureKind::Server,
                        "The model failed to produce a response.",
                    ),
                });
            }
            "error" => {
                let error = event
                    .get("error")
                    .filter(|error| !error.is_null())
                    .unwrap_or(event);
                return Err(Failure::from_stream_error(error));
            }
            _ => {}
        }
        Ok(None)
    }

    fn start_call(&mut self, output_index: u64, item: &Value, events: &EventSender) {
        let ordinal = self.calls.len();
        let slot = self.calls.entry(output_index).or_insert_with(|| CallSlot {
            ordinal,
            ..CallSlot::default()
        });
        if slot.id.is_empty() {
            slot.id = string(item, "call_id")
                .or_else(|| string(item, "id"))
                .unwrap_or_default()
                .to_owned();
        }
        if slot.name.is_empty() {
            slot.name = string(item, "name").unwrap_or_default().to_owned();
        }
        if let Some(arguments) = string(item, "arguments") {
            slot.arguments = arguments.to_owned();
        }
        if !slot.started && !slot.name.is_empty() {
            slot.started = true;
            let _ = events.send(StreamEvent::CallStarted {
                index: slot.ordinal,
                id: slot.id.clone(),
                name: slot.name.clone(),
            });
        }
    }

    /// An output item is complete: keep it for replay and emit what has not
    /// been streamed.
    fn finish_item(&mut self, output_index: u64, item: &Value, events: &EventSender) {
        match string(item, "type").unwrap_or_default() {
            "function_call" => {
                self.start_call(output_index, item, events);
                self.finish_call(output_index, events);
            }
            "message" => {
                if !self.streamed_text.contains(&output_index) {
                    let text = output_text(item);
                    if !text.is_empty() {
                        let _ = events.send(StreamEvent::Text(text));
                    }
                }
            }
            "reasoning" if !self.streamed_reasoning.contains(&output_index) => {
                let text = reasoning_text(item);
                if !text.is_empty() {
                    let _ = events.send(StreamEvent::Reasoning(text));
                }
            }
            _ => {}
        }
        self.items.push(item.clone());
    }

    fn finish_call(&mut self, output_index: u64, events: &EventSender) {
        let Some(slot) = self.calls.get_mut(&output_index) else {
            return;
        };
        if slot.done || slot.name.is_empty() {
            return;
        }
        slot.done = true;
        let arguments = match slot.arguments.trim() {
            "" => "{}".to_owned(),
            arguments => arguments.to_owned(),
        };
        let _ = events.send(StreamEvent::Call {
            index: slot.ordinal,
            id: slot.id.clone(),
            name: slot.name.clone(),
            arguments,
        });
    }

    fn finish_calls(&mut self, events: &EventSender) {
        let indices: Vec<u64> = self.calls.keys().copied().collect();
        for index in indices {
            self.finish_call(index, events);
        }
    }

    fn replay(&self, endpoint: &Endpoint) -> Option<Replay> {
        (!self.items.is_empty()).then(|| Replay {
            provider_id: endpoint.provider_id.clone(),
            reasoning_field: None,
            items: self.items.clone(),
        })
    }

    /// The connection closed without a terminal event.
    fn ended_without_completion(mut self, endpoint: &Endpoint) -> Result<Completion, Failure> {
        if self.items.is_empty() {
            return Err(if self.produced {
                Failure::new(
                    FailureKind::Connection,
                    "The connection closed before the response was complete.",
                )
            } else {
                Failure::protocol("The server closed the stream without sending a response.")
            });
        }
        // Some servers end the stream after the last item instead of sending
        // `response.completed`. Whatever completed is a usable answer.
        for slot in self.calls.values_mut() {
            slot.done |= slot.started && !slot.arguments.is_empty();
        }
        let finish = if self.calls.values().any(|call| call.done) {
            Finish::ToolCalls
        } else {
            Finish::Stop
        };
        Ok(Completion {
            finish,
            usage: None,
            replay: self.replay(endpoint),
        })
    }
}

fn is_function_call(item: &Value) -> bool {
    string(item, "type") == Some("function_call")
}

fn remember(seen: &mut Vec<u64>, index: u64) {
    if !seen.contains(&index) {
        seen.push(index);
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use quark_protocol::ai::{ModelInfo, WireApi};
    use tokio::sync::mpsc;

    use super::*;
    use crate::{
        testing::{MockServer, Reply, typed_sse},
        wire::{ToolSpec, WireCall},
    };

    fn endpoint(base_url: &str, kind: ProviderKind) -> Endpoint {
        Endpoint {
            provider_id: "openai".into(),
            provider_name: "OpenAI".into(),
            kind,
            wire_api: WireApi::Responses,
            base_url: base_url.into(),
            bearer: Some("token".into()),
            headers: Default::default(),
        }
    }

    fn request() -> ModelRequest {
        ModelRequest {
            model: ModelInfo {
                id: "gpt-test".into(),
                tools: true,
                reasoning: true,
                efforts: vec!["low".into(), "medium".into(), "high".into()],
                ..ModelInfo::default()
            },
            system: "Be brief.".into(),
            messages: vec![WireMessage::User {
                text: "Read a.rs".into(),
            }],
            tools: vec![ToolSpec {
                name: "read_file".into(),
                description: "Read a file".into(),
                parameters: json!({ "type": "object", "properties": { "path": { "type": "string" } }, "required": ["path"], "additionalProperties": false }),
            }],
            effort: Some("medium".into()),
            session_id: "sess-1".into(),
            omit: BTreeSet::new(),
        }
    }

    async fn run(
        kind: ProviderKind,
        request: &ModelRequest,
        body: &str,
    ) -> (Result<Completion, Failure>, Vec<StreamEvent>, MockServer) {
        let server = MockServer::start().await;
        server.enqueue("/v1/responses", Reply::sse(body));
        let (tx, mut rx) = mpsc::unbounded_channel();
        let http = HttpClients::new(&Default::default());
        let result = stream(&endpoint(&server.url("/v1"), kind), &http, request, &tx).await;
        drop(tx);
        let mut events = Vec::new();
        while let Some(event) = rx.recv().await {
            events.push(event);
        }
        (result, events, server)
    }

    fn reasoning_item() -> Value {
        json!({ "type": "reasoning", "id": "rs_1", "summary": [{ "type": "summary_text", "text": "Need the file." }], "encrypted_content": "ENCRYPTED" })
    }

    fn call_item() -> Value {
        json!({ "type": "function_call", "id": "fc_1", "call_id": "call_1", "name": "read_file", "arguments": "{\"path\":\"a.rs\"}", "status": "completed" })
    }

    fn function_call_stream() -> String {
        typed_sse(&[
            json!({ "type": "response.created", "response": { "id": "resp_1", "status": "in_progress" } }),
            json!({ "type": "response.output_item.added", "output_index": 0, "item": { "type": "reasoning", "id": "rs_1", "summary": [] } }),
            json!({ "type": "response.reasoning_summary_part.added", "output_index": 0, "summary_index": 0 }),
            json!({ "type": "response.reasoning_summary_text.delta", "output_index": 0, "summary_index": 0, "delta": "Need " }),
            json!({ "type": "response.reasoning_summary_text.delta", "output_index": 0, "summary_index": 0, "delta": "the file." }),
            json!({ "type": "response.output_item.done", "output_index": 0, "item": reasoning_item() }),
            json!({ "type": "response.output_item.added", "output_index": 1, "item": { "type": "function_call", "id": "fc_1", "call_id": "call_1", "name": "read_file", "arguments": "" } }),
            json!({ "type": "response.function_call_arguments.delta", "output_index": 1, "item_id": "fc_1", "delta": "{\"path\":" }),
            json!({ "type": "response.function_call_arguments.delta", "output_index": 1, "item_id": "fc_1", "delta": "\"a.rs\"}" }),
            json!({ "type": "response.function_call_arguments.done", "output_index": 1, "item_id": "fc_1", "arguments": "{\"path\":\"a.rs\"}" }),
            json!({ "type": "response.output_item.done", "output_index": 1, "item": call_item() }),
            json!({ "type": "response.some_future_event", "anything": [1, 2, 3] }),
            json!({ "type": "response.completed", "response": { "id": "resp_1", "status": "completed", "usage": {
                "input_tokens": 100, "output_tokens": 20, "total_tokens": 120,
                "input_tokens_details": { "cached_tokens": 64 },
                "output_tokens_details": { "reasoning_tokens": 12 }
            }}}),
        ])
    }

    #[tokio::test]
    async fn function_calls_reasoning_and_usage_are_streamed() {
        let (result, events, server) = run(
            ProviderKind::OpenAiCompatible,
            &request(),
            &function_call_stream(),
        )
        .await;
        let completion = result.unwrap();
        assert_eq!(completion.finish, Finish::ToolCalls);
        assert_eq!(
            completion.usage,
            Some(TokenUsage {
                input: 100,
                output: 20,
                cached: 64,
                reasoning: 12
            })
        );
        assert_eq!(
            events,
            [
                StreamEvent::Reasoning("Need ".into()),
                StreamEvent::Reasoning("the file.".into()),
                StreamEvent::CallStarted {
                    index: 0,
                    id: "call_1".into(),
                    name: "read_file".into()
                },
                StreamEvent::Call {
                    index: 0,
                    id: "call_1".into(),
                    name: "read_file".into(),
                    arguments: r#"{"path":"a.rs"}"#.into()
                },
            ]
        );
        let replay = completion.replay.unwrap();
        assert_eq!(replay.provider_id, "openai");
        assert_eq!(replay.items, [reasoning_item(), call_item()]);

        let sent = &server.requests()[0];
        assert_eq!(sent.path, "/v1/responses");
        assert_eq!(sent.header("authorization"), Some("Bearer token"));
        assert_eq!(
            sent.header("session-id"),
            None,
            "session headers are for ChatGPT only"
        );
        let body = sent.json();
        assert_eq!(body["model"], "gpt-test");
        assert_eq!(body["instructions"], "Be brief.");
        assert_eq!(body["store"], false);
        assert_eq!(body["stream"], true);
        assert_eq!(
            body["input"],
            json!([{ "role": "user", "content": "Read a.rs" }])
        );
        assert_eq!(
            body["reasoning"],
            json!({ "effort": "medium", "summary": "auto" })
        );
        assert_eq!(body["include"], json!(["reasoning.encrypted_content"]));
        assert_eq!(body["parallel_tool_calls"], true);
        assert_eq!(
            body["tools"][0],
            json!({ "type": "function", "name": "read_file", "description": "Read a file", "strict": false,
                    "parameters": { "type": "object", "properties": { "path": { "type": "string" } }, "required": ["path"], "additionalProperties": false } })
        );
    }

    #[tokio::test]
    async fn chatgpt_requests_carry_the_session_headers() {
        let body = typed_sse(&[
            json!({ "type": "response.output_text.delta", "output_index": 0, "delta": "Hi" }),
            json!({ "type": "response.completed", "response": { "status": "completed" } }),
        ]);
        let (result, events, server) = run(ProviderKind::ChatGpt, &request(), &body).await;
        assert_eq!(result.unwrap().finish, Finish::Stop);
        assert_eq!(events, [StreamEvent::Text("Hi".into())]);
        let sent = &server.requests()[0];
        assert_eq!(sent.header("session-id"), Some("sess-1"));
        assert_eq!(sent.header("thread-id"), Some("sess-1"));
        assert_eq!(sent.header("x-client-request-id"), Some("sess-1"));
    }

    #[test]
    fn earlier_rounds_are_replayed_statelessly() {
        let endpoint = endpoint("http://localhost/v1", ProviderKind::OpenAiCompatible);
        let mut request = request();
        let call = WireCall {
            id: "call_1".into(),
            name: "read_file".into(),
            arguments: r#"{"path":"a.rs"}"#.into(),
        };
        let message_item = json!({ "type": "message", "id": "msg_1", "role": "assistant", "status": "completed",
            "content": [{ "type": "output_text", "text": "Reading.", "annotations": [] }] });
        request.messages = vec![
            WireMessage::User {
                text: "Read a.rs".into(),
            },
            WireMessage::Assistant {
                text: "Reading.".into(),
                reasoning: "Need the file.".into(),
                calls: vec![call.clone()],
                replay: Some(Replay {
                    provider_id: "openai".into(),
                    reasoning_field: None,
                    items: vec![reasoning_item(), message_item, call_item()],
                }),
                current_turn: true,
            },
            WireMessage::Tool {
                call_id: "call_1".into(),
                name: "read_file".into(),
                output: "fn main() {}".into(),
            },
        ];
        let body = build_body(&endpoint, &request);
        assert_eq!(
            body["input"],
            json!([
                { "role": "user", "content": "Read a.rs" },
                { "type": "reasoning", "id": "rs_1", "summary": [{ "type": "summary_text", "text": "Need the file." }], "encrypted_content": "ENCRYPTED" },
                { "role": "assistant", "content": "Reading." },
                { "type": "function_call", "call_id": "call_1", "name": "read_file", "arguments": "{\"path\":\"a.rs\"}" },
                { "type": "function_call_output", "call_id": "call_1", "output": "fn main() {}" },
            ])
        );

        // Items of another provider are not replayed; the neutral form is used.
        if let WireMessage::Assistant { replay, .. } = &mut request.messages[1] {
            replay.as_mut().unwrap().provider_id = "someone-else".into();
        }
        let body = build_body(&endpoint, &request);
        assert_eq!(
            body["input"],
            json!([
                { "role": "user", "content": "Read a.rs" },
                { "role": "assistant", "content": "Reading." },
                { "type": "function_call", "call_id": "call_1", "name": "read_file", "arguments": "{\"path\":\"a.rs\"}" },
                { "type": "function_call_output", "call_id": "call_1", "output": "fn main() {}" },
            ])
        );
    }

    #[test]
    fn replay_drops_what_the_server_could_not_accept() {
        let endpoint = endpoint("http://localhost/v1", ProviderKind::OpenAiCompatible);
        let mut request = request();
        // A reasoning item without encrypted content, and a call that was
        // never carried out (the turn was cancelled).
        request.messages = vec![
            WireMessage::User { text: "Go".into() },
            WireMessage::Assistant {
                text: String::new(),
                reasoning: String::new(),
                calls: vec![],
                replay: Some(Replay {
                    provider_id: "openai".into(),
                    reasoning_field: None,
                    items: vec![
                        json!({ "type": "reasoning", "id": "rs_9", "summary": [] }),
                        call_item(),
                    ],
                }),
                current_turn: false,
            },
        ];
        let body = build_body(&endpoint, &request);
        assert_eq!(body["input"], json!([{ "role": "user", "content": "Go" }]));
    }

    #[test]
    fn reasoning_options_follow_the_model_and_the_omissions() {
        let endpoint = endpoint("http://localhost/v1", ProviderKind::OpenAiCompatible);
        let mut request = request();
        request.omit.insert(OptionalField::Thinking);
        request.omit.insert(OptionalField::ParallelToolCalls);
        let body = build_body(&endpoint, &request);
        assert_eq!(body["reasoning"], json!({ "effort": "medium" }));
        assert!(body.get("include").is_none());
        assert!(body.get("parallel_tool_calls").is_none());

        request.omit.insert(OptionalField::ReasoningEffort);
        assert!(build_body(&endpoint, &request).get("reasoning").is_none());

        let mut plain = self::request();
        plain.model.reasoning = false;
        plain.tools.clear();
        let body = build_body(&endpoint, &plain);
        assert!(body.get("reasoning").is_none() && body.get("include").is_none());
        assert!(body.get("tools").is_none() && body.get("parallel_tool_calls").is_none());
    }

    #[tokio::test]
    async fn output_listed_only_at_completion_is_still_delivered() {
        let body = typed_sse(&[json!({ "type": "response.completed", "response": {
            "status": "completed",
            "output": [
                { "type": "reasoning", "summary": [{ "type": "summary_text", "text": "Thinking." }] },
                { "type": "message", "role": "assistant", "content": [{ "type": "output_text", "text": "Done." }] },
                { "type": "function_call", "call_id": "c9", "name": "read_file", "arguments": "{}" }
            ],
            "usage": { "input_tokens": 1, "output_tokens": 2 }
        }})]);
        let (result, events, _server) =
            run(ProviderKind::OpenAiCompatible, &request(), &body).await;
        let completion = result.unwrap();
        assert_eq!(completion.finish, Finish::ToolCalls);
        assert_eq!(
            events,
            [
                StreamEvent::Reasoning("Thinking.".into()),
                StreamEvent::Text("Done.".into()),
                StreamEvent::CallStarted {
                    index: 0,
                    id: "c9".into(),
                    name: "read_file".into()
                },
                StreamEvent::Call {
                    index: 0,
                    id: "c9".into(),
                    name: "read_file".into(),
                    arguments: "{}".into()
                },
            ]
        );
        assert_eq!(completion.replay.unwrap().items.len(), 3);
    }

    #[tokio::test]
    async fn incomplete_failed_and_error_events_are_mapped() {
        let incomplete = typed_sse(&[
            json!({ "type": "response.output_text.delta", "output_index": 0, "delta": "Once" }),
            json!({ "type": "response.incomplete", "response": { "status": "incomplete", "incomplete_details": { "reason": "max_output_tokens" } } }),
        ]);
        let (result, _, _server) =
            run(ProviderKind::OpenAiCompatible, &request(), &incomplete).await;
        assert_eq!(result.unwrap().finish, Finish::Length);

        let failed = typed_sse(&[
            json!({ "type": "response.failed", "response": { "status": "failed",
            "error": { "code": "context_length_exceeded", "message": "Your input exceeds the context window of this model." } } }),
        ]);
        let (result, _, _server) = run(ProviderKind::OpenAiCompatible, &request(), &failed).await;
        assert_eq!(result.unwrap_err().kind, FailureKind::ContextLength);

        let error = typed_sse(&[
            json!({ "type": "error", "code": "rate_limit_exceeded", "message": "Rate limit reached", "param": null }),
        ]);
        let (result, _, _server) = run(ProviderKind::OpenAiCompatible, &request(), &error).await;
        assert_eq!(result.unwrap_err().kind, FailureKind::RateLimit);
    }

    #[tokio::test]
    async fn a_stream_without_a_terminal_event_is_judged_by_what_arrived() {
        let (result, _, _server) = run(ProviderKind::OpenAiCompatible, &request(), "").await;
        assert_eq!(result.unwrap_err().kind, FailureKind::Protocol);

        let partial = typed_sse(&[
            json!({ "type": "response.output_text.delta", "output_index": 0, "delta": "Half an ans" }),
        ]);
        let (result, events, _server) =
            run(ProviderKind::OpenAiCompatible, &request(), &partial).await;
        assert_eq!(result.unwrap_err().kind, FailureKind::Connection);
        assert_eq!(events, [StreamEvent::Text("Half an ans".into())]);

        let finished_item = typed_sse(&[
            json!({ "type": "response.output_text.delta", "output_index": 0, "delta": "Whole." }),
            json!({ "type": "response.output_item.done", "output_index": 0, "item": { "type": "message", "role": "assistant", "content": [{ "type": "output_text", "text": "Whole." }] } }),
        ]);
        let (result, events, _server) =
            run(ProviderKind::OpenAiCompatible, &request(), &finished_item).await;
        assert_eq!(result.unwrap().finish, Finish::Stop);
        assert_eq!(events, [StreamEvent::Text("Whole.".into())]);
    }

    #[tokio::test]
    async fn http_errors_are_classified() {
        let server = MockServer::start().await;
        server.enqueue(
            "/v1/responses",
            Reply::json(
                401,
                json!({ "error": { "message": "Token expired", "code": "token_expired" } }),
            ),
        );
        let (tx, _rx) = mpsc::unbounded_channel();
        let http = HttpClients::new(&Default::default());
        let failure = stream(
            &endpoint(&server.url("/v1"), ProviderKind::ChatGpt),
            &http,
            &request(),
            &tx,
        )
        .await
        .unwrap_err();
        assert_eq!(
            (failure.kind, failure.status),
            (FailureKind::Auth, Some(401))
        );
    }
}
