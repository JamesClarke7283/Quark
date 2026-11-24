// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! `POST /chat/completions` with streaming, through `async-openai`.
//!
//! The request is built from the library's own types. The response is read
//! with the library's "bring your own types" interface as raw JSON, because
//! compatible servers deviate from OpenAI's schema in ways a strict type
//! would reject:
//!
//! * reasoning arrives in `reasoning_content` (DeepSeek, Moonshot/Kimi and
//!   many others) or `reasoning` (OpenRouter, Ollama's OpenAI endpoint), or
//!   inline as a `<think>` block;
//! * tool calls arrive fragmented by index, whole, without ids, with
//!   `arguments: null`, or with arguments as an object instead of a string;
//! * usage may be repeated on every chunk, and errors may be reported as an
//!   `error` object inside an otherwise successful stream.

use async_openai::{
    error::OpenAIError,
    types::chat::{
        ChatCompletionMessageToolCall, ChatCompletionMessageToolCalls,
        ChatCompletionRequestAssistantMessage, ChatCompletionRequestAssistantMessageContent,
        ChatCompletionRequestMessage, ChatCompletionRequestSystemMessage,
        ChatCompletionRequestSystemMessageContent, ChatCompletionRequestToolMessage,
        ChatCompletionRequestToolMessageContent, ChatCompletionRequestUserMessage,
        ChatCompletionRequestUserMessageContent, ChatCompletionStreamOptions, ChatCompletionTool,
        ChatCompletionTools, CreateChatCompletionRequest, FunctionCall, FunctionObject,
    },
};
use futures::StreamExt;
use quark_protocol::ai::TokenUsage;
use serde_json::Value;

use super::{
    Completion, Endpoint, EventSender, Finish, ModelRequest, Replay, StreamEvent, ThinkSplitter,
    WireMessage, number, string,
};
use crate::{
    error::{Failure, FailureKind, OptionalField},
    net::{HttpClients, failure_from_openai},
};

/// The delta fields compatible servers put reasoning text in, most common
/// first.
const REASONING_FIELDS: [&str; 2] = ["reasoning_content", "reasoning"];
/// A stream may contain the odd chunk that is not JSON; more than this many
/// means the server is not speaking the protocol at all.
const MAX_BAD_CHUNKS: usize = 20;

pub(crate) async fn stream(
    endpoint: &Endpoint,
    http: &HttpClients,
    request: &ModelRequest,
    events: &EventSender,
) -> Result<Completion, Failure> {
    let client = endpoint.openai_client(http, &[])?;
    let body = build_body(endpoint, request)?;
    let mut chunks = client
        .chat()
        .create_stream_byot::<_, Value>(body)
        .await
        .map_err(failure_from_openai)?;

    let mut state = ChatState::default();
    let mut bad_chunks = 0;
    while let Some(chunk) = chunks.next().await {
        match chunk {
            Ok(chunk) => state.apply(&chunk, events)?,
            Err(OpenAIError::JSONDeserialize(error, content)) => {
                bad_chunks += 1;
                log::debug!("Skipping a stream chunk that is not JSON ({error}): {content:.120}");
                if bad_chunks > MAX_BAD_CHUNKS {
                    return Err(Failure::protocol(format!(
                        "The stream is not a chat-completions stream: {error}"
                    )));
                }
            }
            Err(error) => return Err(failure_from_openai(error)),
        }
    }
    state.finish(endpoint, events)
}

/// The JSON body of the request.
pub(crate) fn build_body(endpoint: &Endpoint, request: &ModelRequest) -> Result<Value, Failure> {
    let mut messages = vec![ChatCompletionRequestMessage::System(
        ChatCompletionRequestSystemMessage {
            content: ChatCompletionRequestSystemMessageContent::Text(request.system.clone()),
            name: None,
        },
    )];
    // Reasoning to echo, by message position: (index, field, text).
    let mut echoes: Vec<(usize, String, String)> = Vec::new();
    for message in &request.messages {
        match message {
            WireMessage::User { text } => {
                messages.push(ChatCompletionRequestMessage::User(
                    ChatCompletionRequestUserMessage {
                        content: ChatCompletionRequestUserMessageContent::Text(text.clone()),
                        name: None,
                    },
                ));
            }
            WireMessage::Assistant {
                text,
                reasoning,
                calls,
                replay,
                current_turn,
            } => {
                // Providers that think before calling tools (DeepSeek, Kimi)
                // require their reasoning back while the tool loop of a turn
                // is running, in the field it came in. Reasoning of earlier
                // turns is never sent.
                let echo_field = replay
                    .as_ref()
                    .filter(|replay| replay.provider_id == endpoint.provider_id)
                    .and_then(|replay| replay.reasoning_field.as_deref())
                    .filter(|field| *field == "reasoning_content");
                if let Some(field) = echo_field
                    && *current_turn
                    && !calls.is_empty()
                    && !reasoning.is_empty()
                {
                    echoes.push((messages.len(), field.to_owned(), reasoning.clone()));
                }
                let tool_calls: Vec<ChatCompletionMessageToolCalls> = calls
                    .iter()
                    .map(|call| {
                        ChatCompletionMessageToolCalls::Function(ChatCompletionMessageToolCall {
                            id: call.id.clone(),
                            function: FunctionCall {
                                name: call.name.clone(),
                                arguments: call.arguments.clone(),
                            },
                        })
                    })
                    .collect();
                messages.push(ChatCompletionRequestMessage::Assistant(
                    ChatCompletionRequestAssistantMessage {
                        // The specification allows the content to be absent
                        // when there are tool calls; an empty string is
                        // rejected by some servers.
                        content: (!text.is_empty() || tool_calls.is_empty()).then(|| {
                            ChatCompletionRequestAssistantMessageContent::Text(text.clone())
                        }),
                        tool_calls: (!tool_calls.is_empty()).then_some(tool_calls),
                        ..Default::default()
                    },
                ));
            }
            WireMessage::Tool {
                call_id, output, ..
            } => {
                messages.push(ChatCompletionRequestMessage::Tool(
                    ChatCompletionRequestToolMessage {
                        content: ChatCompletionRequestToolMessageContent::Text(output.clone()),
                        tool_call_id: call_id.clone(),
                    },
                ));
            }
        }
    }

    let tools: Vec<ChatCompletionTools> = request
        .tools
        .iter()
        .map(|tool| {
            ChatCompletionTools::Function(ChatCompletionTool {
                function: FunctionObject {
                    name: tool.name.clone(),
                    description: Some(tool.description.clone()),
                    parameters: Some(tool.parameters.clone()),
                    strict: None,
                },
            })
        })
        .collect();
    let has_tools = !tools.is_empty();
    let typed = CreateChatCompletionRequest {
        model: request.model.id.clone(),
        messages,
        stream: Some(true),
        stream_options: (!request.omit.contains(&OptionalField::StreamOptions)).then_some(
            ChatCompletionStreamOptions {
                include_usage: Some(true),
                include_obfuscation: None,
            },
        ),
        tools: has_tools.then_some(tools),
        parallel_tool_calls: (has_tools
            && !request.omit.contains(&OptionalField::ParallelToolCalls))
        .then_some(true),
        ..Default::default()
    };
    let mut body = serde_json::to_value(&typed).map_err(|error| {
        Failure::new(
            FailureKind::Other,
            format!("Could not build the request: {error}"),
        )
    })?;

    // Fields outside OpenAI's schema are added to the serialised request.
    if let Some(effort) = request.effective_effort() {
        body["reasoning_effort"] = Value::String(effort.to_owned());
    }
    for (index, field, text) in echoes {
        if let Some(message) = body.get_mut("messages").and_then(|m| m.get_mut(index)) {
            message[field] = Value::String(text);
        }
    }
    Ok(body)
}

/// Token counts from a `usage` object, in any of the spellings in use.
fn parse_usage(usage: &Value) -> TokenUsage {
    let details = |key: &str, field: &str| usage.get(key).and_then(|d| number(d, field));
    TokenUsage {
        input: number(usage, "prompt_tokens")
            .or_else(|| number(usage, "input_tokens"))
            .unwrap_or(0),
        output: number(usage, "completion_tokens")
            .or_else(|| number(usage, "output_tokens"))
            .unwrap_or(0),
        cached: details("prompt_tokens_details", "cached_tokens")
            .or_else(|| number(usage, "prompt_cache_hit_tokens"))
            .or_else(|| number(usage, "cached_tokens"))
            .unwrap_or(0),
        reasoning: details("completion_tokens_details", "reasoning_tokens")
            .or_else(|| number(usage, "reasoning_tokens"))
            .unwrap_or(0),
    }
}

/// A tool call being assembled from fragments.
#[derive(Debug, Default)]
struct PartialCall {
    id: String,
    name: String,
    arguments: String,
    started: bool,
    done: bool,
}

/// Assembles tool calls from the fragments of a stream.
#[derive(Debug, Default)]
pub(crate) struct CallAssembler {
    calls: Vec<PartialCall>,
    /// Which call a server-side `index` currently refers to.
    by_index: Vec<(u64, usize)>,
}

impl CallAssembler {
    /// True once any call has been seen.
    pub(crate) fn any(&self) -> bool {
        self.calls.iter().any(|call| !call.name.is_empty())
    }

    /// Merge one element of a delta's `tool_calls` array.
    pub(crate) fn apply(&mut self, fragment: &Value, events: &EventSender) {
        let index = number(fragment, "index");
        let id = string(fragment, "id");
        let function = fragment.get("function").unwrap_or(fragment);
        let name = string(function, "name");
        let arguments = function.get("arguments");

        let known = match index {
            Some(index) => self
                .by_index
                .iter()
                .find(|(i, _)| *i == index)
                .map(|(_, slot)| *slot),
            None => self.calls.len().checked_sub(1),
        };
        let slot = match known {
            // Some servers number every call 0 (or not at all) and tell them
            // apart by id only; a new id or a repeated name on a call that
            // already has arguments starts a new call.
            Some(slot)
                if id.is_some_and(|id| {
                    !self.calls[slot].id.is_empty() && self.calls[slot].id != id
                }) || (index.is_none()
                    && id.is_none()
                    && name.is_some()
                    && !self.calls[slot].name.is_empty()
                    && !self.calls[slot].arguments.is_empty()) =>
            {
                self.new_slot(index)
            }
            Some(slot) => slot,
            None => self.new_slot(index),
        };
        let call = &mut self.calls[slot];
        if call.done {
            return;
        }
        if let Some(id) = id
            && call.id.is_empty()
        {
            call.id = id.to_owned();
        }
        if let Some(name) = name {
            // Names arrive whole; servers that repeat them on every fragment
            // must not have them concatenated.
            if call.name.is_empty() {
                call.name = name.to_owned();
            }
        }
        match arguments {
            Some(Value::String(text)) => call.arguments.push_str(text),
            Some(Value::Null) | None => {}
            // Arguments as a JSON value instead of a JSON string.
            Some(other) => call.arguments = other.to_string(),
        }
        if !call.started && !call.name.is_empty() {
            call.started = true;
            let _ = events.send(StreamEvent::CallStarted {
                index: slot,
                id: call.id.clone(),
                name: call.name.clone(),
            });
        }
    }

    fn new_slot(&mut self, index: Option<u64>) -> usize {
        self.calls.push(PartialCall::default());
        let slot = self.calls.len() - 1;
        if let Some(index) = index {
            self.by_index.retain(|(i, _)| *i != index);
            self.by_index.push((index, slot));
        }
        slot
    }

    /// The fragments are complete: emit every call that has not been emitted.
    pub(crate) fn flush(&mut self, events: &EventSender) {
        for (slot, call) in self.calls.iter_mut().enumerate() {
            if call.done || call.name.is_empty() {
                continue;
            }
            call.done = true;
            let arguments = match call.arguments.trim() {
                "" => "{}".to_owned(),
                arguments => arguments.to_owned(),
            };
            let _ = events.send(StreamEvent::Call {
                index: slot,
                id: call.id.clone(),
                name: call.name.clone(),
                arguments,
            });
        }
    }
}

#[derive(Debug, Default)]
struct ChatState {
    calls: CallAssembler,
    think: ThinkSplitter,
    usage: Option<TokenUsage>,
    finish_reason: Option<String>,
    reasoning_field: Option<String>,
    /// Whether the server sent anything that belongs to an answer.
    produced: bool,
}

impl ChatState {
    fn apply(&mut self, chunk: &Value, events: &EventSender) -> Result<(), Failure> {
        if let Some(error) = chunk.get("error").filter(|error| !error.is_null()) {
            return Err(Failure::from_stream_error(error));
        }
        if let Some(usage) = chunk.get("usage").filter(|usage| usage.is_object()) {
            self.usage = Some(parse_usage(usage));
        }
        let Some(choices) = chunk.get("choices").and_then(Value::as_array) else {
            return Ok(());
        };
        // Only one completion is ever requested.
        for choice in choices
            .iter()
            .filter(|c| number(c, "index").unwrap_or(0) == 0)
        {
            if let Some(delta) = choice.get("delta").or_else(|| choice.get("message")) {
                self.apply_delta(delta, events);
            }
            if let Some(reason) = string(choice, "finish_reason") {
                self.finish_reason = Some(reason.to_owned());
                self.produced = true;
                self.calls.flush(events);
            }
        }
        Ok(())
    }

    fn apply_delta(&mut self, delta: &Value, events: &EventSender) {
        // A server may fill both reasoning fields with the same text.
        if let Some((field, text)) = REASONING_FIELDS
            .iter()
            .find_map(|field| string(delta, field).map(|text| (*field, text)))
        {
            self.produced = true;
            self.reasoning_field.get_or_insert_with(|| field.to_owned());
            let _ = events.send(StreamEvent::Reasoning(text.to_owned()));
        }
        match delta.get("content") {
            Some(Value::String(text)) if !text.is_empty() => self.push_content(text, events),
            // Content as a list of typed parts.
            Some(Value::Array(parts)) => {
                for part in parts {
                    if let Some(text) = string(part, "text") {
                        self.push_content(text, events);
                    }
                }
            }
            _ => {}
        }
        if let Some(refusal) = string(delta, "refusal") {
            self.push_content(refusal, events);
        }
        if let Some(fragments) = delta.get("tool_calls").and_then(Value::as_array) {
            self.produced |= !fragments.is_empty();
            for fragment in fragments {
                self.calls.apply(fragment, events);
            }
        }
        // The pre-tools spelling, still emitted by a few servers.
        if let Some(call) = delta.get("function_call").filter(|call| call.is_object()) {
            self.produced = true;
            self.calls
                .apply(&serde_json::json!({ "index": 0, "function": call }), events);
        }
    }

    fn push_content(&mut self, text: &str, events: &EventSender) {
        self.produced = true;
        for event in self.think.push(text) {
            let _ = events.send(event);
        }
    }

    fn finish(mut self, endpoint: &Endpoint, events: &EventSender) -> Result<Completion, Failure> {
        if let Some(event) = self.think.finish() {
            let _ = events.send(event);
        }
        self.calls.flush(events);
        if !self.produced {
            return Err(Failure::protocol(
                "The server closed the stream without sending an answer.",
            ));
        }
        let finish = if self.calls.any() {
            Finish::ToolCalls
        } else {
            match self.finish_reason.as_deref() {
                Some("length") => Finish::Length,
                Some("content_filter") => Finish::Filtered,
                _ => Finish::Stop,
            }
        };
        Ok(Completion {
            finish,
            usage: self.usage,
            replay: self.reasoning_field.map(|field| Replay {
                provider_id: endpoint.provider_id.clone(),
                reasoning_field: Some(field),
                items: Vec::new(),
            }),
        })
    }
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, BTreeSet};

    use quark_protocol::ai::{ModelInfo, ProviderKind, WireApi};
    use serde_json::json;
    use tokio::sync::mpsc;

    use super::*;
    use crate::{
        testing::{MockServer, Reply, sse},
        wire::{ToolSpec, WireCall},
    };

    fn endpoint(base_url: &str) -> Endpoint {
        Endpoint {
            provider_id: "test".into(),
            provider_name: "Test".into(),
            kind: ProviderKind::OpenAiCompatible,
            wire_api: WireApi::ChatCompletions,
            base_url: base_url.into(),
            bearer: Some("sk-test".into()),
            headers: BTreeMap::new(),
        }
    }

    fn request() -> ModelRequest {
        ModelRequest {
            model: ModelInfo {
                id: "test-model".into(),
                tools: true,
                ..ModelInfo::default()
            },
            system: "You are a test.".into(),
            messages: vec![WireMessage::User {
                text: "Hello".into(),
            }],
            tools: Vec::new(),
            effort: None,
            session_id: "session".into(),
            omit: BTreeSet::new(),
        }
    }

    fn read_tool() -> ToolSpec {
        ToolSpec {
            name: "read_file".into(),
            description: "Read a file".into(),
            parameters: json!({
                "type": "object",
                "properties": { "path": { "type": "string" } },
                "required": ["path"],
                "additionalProperties": false
            }),
        }
    }

    /// Run a stream against a server that answers with `chunks`.
    async fn run(chunks: &[Value]) -> (Result<Completion, Failure>, Vec<StreamEvent>) {
        let server = MockServer::start().await;
        server.enqueue("/v1/chat/completions", Reply::sse(&sse(chunks)));
        run_against(&server, &request()).await
    }

    async fn run_against(
        server: &MockServer,
        request: &ModelRequest,
    ) -> (Result<Completion, Failure>, Vec<StreamEvent>) {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let http = HttpClients::new(&Default::default());
        let result = stream(&endpoint(&server.url("/v1")), &http, request, &tx).await;
        drop(tx);
        let mut events = Vec::new();
        while let Some(event) = rx.recv().await {
            events.push(event);
        }
        (result, events)
    }

    fn delta(delta: Value) -> Value {
        json!({ "id": "c1", "object": "chat.completion.chunk", "choices": [{ "index": 0, "delta": delta }] })
    }

    fn finish(reason: &str) -> Value {
        json!({ "choices": [{ "index": 0, "delta": {}, "finish_reason": reason }] })
    }

    fn text_of(events: &[StreamEvent]) -> String {
        events
            .iter()
            .filter_map(|event| match event {
                StreamEvent::Text(text) => Some(text.as_str()),
                _ => None,
            })
            .collect()
    }

    fn reasoning_of(events: &[StreamEvent]) -> String {
        events
            .iter()
            .filter_map(|event| match event {
                StreamEvent::Reasoning(text) => Some(text.as_str()),
                _ => None,
            })
            .collect()
    }

    #[tokio::test]
    async fn text_is_streamed_with_usage() {
        let (result, events) = run(&[
            delta(json!({ "role": "assistant", "content": "" })),
            delta(json!({ "content": "Hello" })),
            delta(json!({ "content": ", world" })),
            finish("stop"),
            json!({ "choices": [], "usage": {
                "prompt_tokens": 12, "completion_tokens": 3, "total_tokens": 15,
                "prompt_tokens_details": { "cached_tokens": 8 },
                "completion_tokens_details": { "reasoning_tokens": 1 }
            }}),
        ])
        .await;
        let completion = result.unwrap();
        assert_eq!(completion.finish, Finish::Stop);
        assert_eq!(
            completion.usage,
            Some(TokenUsage {
                input: 12,
                output: 3,
                cached: 8,
                reasoning: 1
            })
        );
        assert_eq!(completion.replay, None);
        assert_eq!(
            events,
            [
                StreamEvent::Text("Hello".into()),
                StreamEvent::Text(", world".into())
            ]
        );
    }

    #[tokio::test]
    async fn the_request_asks_for_a_stream_with_usage() {
        let server = MockServer::start().await;
        server.enqueue(
            "/v1/chat/completions",
            Reply::sse(&sse(&[delta(json!({ "content": "ok" })), finish("stop")])),
        );
        let mut request = request();
        request.tools = vec![read_tool()];
        request.model.efforts = vec!["low".into(), "high".into()];
        request.effort = Some("high".into());
        let (result, _) = run_against(&server, &request).await;
        result.unwrap();

        let sent = &server.requests()[0];
        assert_eq!(sent.method, "POST");
        assert_eq!(sent.path, "/v1/chat/completions");
        assert_eq!(sent.header("authorization"), Some("Bearer sk-test"));
        assert_eq!(sent.header("content-type"), Some("application/json"));
        let body = sent.json();
        assert_eq!(body["model"], "test-model");
        assert_eq!(body["stream"], true);
        assert_eq!(body["stream_options"], json!({ "include_usage": true }));
        assert_eq!(body["parallel_tool_calls"], true);
        assert_eq!(body["reasoning_effort"], "high");
        assert_eq!(
            body["messages"][0],
            json!({ "role": "system", "content": "You are a test." })
        );
        assert_eq!(
            body["messages"][1],
            json!({ "role": "user", "content": "Hello" })
        );
        assert_eq!(body["tools"][0]["type"], "function");
        assert_eq!(body["tools"][0]["function"]["name"], "read_file");
        assert_eq!(
            body["tools"][0]["function"]["parameters"]["additionalProperties"],
            false
        );
        assert!(body.get("max_tokens").is_none() && body.get("max_completion_tokens").is_none());
    }

    #[test]
    fn optional_fields_are_left_out_when_not_applicable() {
        let endpoint = endpoint("http://localhost/v1");
        let mut request = request();
        // No tools: no parallel_tool_calls. An effort the model does not list is not sent.
        request.effort = Some("high".into());
        let body = build_body(&endpoint, &request).unwrap();
        assert!(body.get("tools").is_none());
        assert!(body.get("parallel_tool_calls").is_none());
        assert!(body.get("reasoning_effort").is_none());

        request.tools = vec![read_tool()];
        request.omit.insert(OptionalField::StreamOptions);
        request.omit.insert(OptionalField::ParallelToolCalls);
        let body = build_body(&endpoint, &request).unwrap();
        assert!(body.get("stream_options").is_none());
        assert!(body.get("parallel_tool_calls").is_none());
        assert!(body.get("tools").is_some());
    }

    #[test]
    fn the_conversation_is_converted_with_calls_and_results_intact() {
        let endpoint = endpoint("http://localhost/v1");
        let mut request = request();
        let call = WireCall {
            id: "call_1".into(),
            name: "read_file".into(),
            arguments: r#"{"path":"a.rs"}"#.into(),
        };
        request.messages = vec![
            WireMessage::User {
                text: "Read a.rs".into(),
            },
            WireMessage::Assistant {
                text: String::new(),
                reasoning: "I should read it.".into(),
                calls: vec![call.clone()],
                replay: Some(Replay {
                    provider_id: "test".into(),
                    reasoning_field: Some("reasoning_content".into()),
                    items: vec![],
                }),
                current_turn: true,
            },
            WireMessage::Tool {
                call_id: "call_1".into(),
                name: "read_file".into(),
                output: "fn main() {}".into(),
            },
            WireMessage::Assistant {
                text: "It is empty.".into(),
                reasoning: "Done.".into(),
                calls: vec![],
                replay: None,
                current_turn: true,
            },
        ];
        let body = build_body(&endpoint, &request).unwrap();
        let messages = body["messages"].as_array().unwrap();
        assert_eq!(messages.len(), 5);
        assert_eq!(
            messages[2],
            json!({
                "role": "assistant",
                "tool_calls": [{ "id": "call_1", "type": "function", "function": { "name": "read_file", "arguments": "{\"path\":\"a.rs\"}" } }],
                "reasoning_content": "I should read it."
            })
        );
        assert_eq!(
            messages[3],
            json!({ "role": "tool", "tool_call_id": "call_1", "content": "fn main() {}" })
        );
        assert_eq!(
            messages[4],
            json!({ "role": "assistant", "content": "It is empty." })
        );

        // Reasoning is not echoed for earlier turns, other providers, or
        // servers that used the plain `reasoning` field.
        for (provider, field, current) in [
            ("test", "reasoning_content", false),
            ("other", "reasoning_content", true),
            ("test", "reasoning", true),
        ] {
            request.messages[1] = WireMessage::Assistant {
                text: String::new(),
                reasoning: "I should read it.".into(),
                calls: vec![call.clone()],
                replay: Some(Replay {
                    provider_id: provider.into(),
                    reasoning_field: Some(field.into()),
                    items: vec![],
                }),
                current_turn: current,
            };
            let body = build_body(&endpoint, &request).unwrap();
            assert!(
                body["messages"][2].get("reasoning_content").is_none(),
                "{provider} {field} {current}"
            );
            assert!(body["messages"][2].get("reasoning").is_none());
        }
    }

    #[tokio::test]
    async fn reasoning_is_read_from_both_field_spellings() {
        let (result, events) = run(&[
            delta(json!({ "reasoning_content": "Let me " })),
            delta(json!({ "reasoning_content": "think.", "content": null })),
            delta(json!({ "content": "42" })),
            finish("stop"),
        ])
        .await;
        let completion = result.unwrap();
        assert_eq!(reasoning_of(&events), "Let me think.");
        assert_eq!(text_of(&events), "42");
        assert_eq!(
            completion.replay.unwrap().reasoning_field.as_deref(),
            Some("reasoning_content")
        );

        let (result, events) = run(&[
            delta(json!({ "reasoning": "Hmm. " })),
            // Both fields with the same text count once.
            delta(json!({ "reasoning": "Yes.", "reasoning_content": "Yes." })),
            delta(json!({ "content": "Fine" })),
            finish("stop"),
        ])
        .await;
        let completion = result.unwrap();
        assert_eq!(reasoning_of(&events), "Hmm. Yes.");
        assert_eq!(text_of(&events), "Fine");
        assert_eq!(
            completion.replay.unwrap().reasoning_field.as_deref(),
            Some("reasoning")
        );
    }

    #[tokio::test]
    async fn inline_think_blocks_become_reasoning() {
        let (result, events) = run(&[
            delta(json!({ "content": "<thi" })),
            delta(json!({ "content": "nk>Counting" })),
            delta(json!({ "content": "…</think>\n\nThree." })),
            finish("stop"),
        ])
        .await;
        result.unwrap();
        assert_eq!(reasoning_of(&events), "Counting…");
        assert_eq!(text_of(&events), "Three.");
    }

    #[tokio::test]
    async fn fragmented_tool_calls_are_assembled() {
        let (result, events) = run(&[
            delta(json!({ "role": "assistant", "content": null, "tool_calls": [
                { "index": 0, "id": "call_abc", "type": "function", "function": { "name": "read_file", "arguments": "" } }
            ]})),
            delta(json!({ "tool_calls": [{ "index": 0, "function": { "arguments": "{\"pa" } }] })),
            delta(json!({ "tool_calls": [{ "index": 0, "function": { "arguments": "th\":\"src/" } }] })),
            delta(json!({ "tool_calls": [{ "index": 0, "function": { "arguments": "main.rs\"}" } }] })),
            finish("tool_calls"),
        ])
        .await;
        assert_eq!(result.unwrap().finish, Finish::ToolCalls);
        assert_eq!(
            events,
            [
                StreamEvent::CallStarted {
                    index: 0,
                    id: "call_abc".into(),
                    name: "read_file".into()
                },
                StreamEvent::Call {
                    index: 0,
                    id: "call_abc".into(),
                    name: "read_file".into(),
                    arguments: r#"{"path":"src/main.rs"}"#.into()
                },
            ]
        );
    }

    #[tokio::test]
    async fn whole_and_parallel_tool_calls_are_kept_apart() {
        let (result, events) = run(&[
            delta(json!({ "content": "Looking." })),
            // Two calls interleaved by index.
            delta(json!({ "tool_calls": [
                { "index": 0, "id": "call_a", "function": { "name": "read_file", "arguments": "{\"path\":" } },
                { "index": 1, "id": "call_b", "function": { "name": "list_directory", "arguments": "{}" } }
            ]})),
            delta(json!({ "tool_calls": [{ "index": 0, "function": { "arguments": "\"a.rs\"}" } }] })),
            finish("tool_calls"),
        ])
        .await;
        assert_eq!(result.unwrap().finish, Finish::ToolCalls);
        assert_eq!(
            events,
            [
                StreamEvent::Text("Looking.".into()),
                StreamEvent::CallStarted {
                    index: 0,
                    id: "call_a".into(),
                    name: "read_file".into()
                },
                StreamEvent::CallStarted {
                    index: 1,
                    id: "call_b".into(),
                    name: "list_directory".into()
                },
                StreamEvent::Call {
                    index: 0,
                    id: "call_a".into(),
                    name: "read_file".into(),
                    arguments: r#"{"path":"a.rs"}"#.into()
                },
                StreamEvent::Call {
                    index: 1,
                    id: "call_b".into(),
                    name: "list_directory".into(),
                    arguments: "{}".into()
                },
            ]
        );
    }

    #[tokio::test]
    async fn sloppy_tool_calls_are_tolerated() {
        // Whole calls that all claim index 0 and are told apart by id; null
        // arguments; arguments as an object; a call without id or index; a
        // server that says "stop" although it called tools.
        let (result, events) = run(&[
            delta(json!({ "tool_calls": [{ "index": 0, "id": "one", "function": { "name": "list_directory", "arguments": null } }] })),
            delta(json!({ "tool_calls": [{ "index": 0, "id": "two", "function": { "name": "read_file", "arguments": { "path": "x" } } }] })),
            delta(json!({ "tool_calls": [{ "function": { "name": "diagnostics", "arguments": "{}" } }] })),
            finish("stop"),
        ])
        .await;
        assert_eq!(result.unwrap().finish, Finish::ToolCalls);
        let calls: Vec<(usize, &str, &str, &str)> = events
            .iter()
            .filter_map(|event| match event {
                StreamEvent::Call {
                    index,
                    id,
                    name,
                    arguments,
                } => Some((*index, id.as_str(), name.as_str(), arguments.as_str())),
                _ => None,
            })
            .collect();
        assert_eq!(
            calls,
            [
                (0, "one", "list_directory", "{}"),
                (1, "two", "read_file", r#"{"path":"x"}"#),
                (2, "", "diagnostics", "{}"),
            ]
        );
    }

    #[test]
    fn repeated_names_and_late_ids_do_not_corrupt_a_call() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut calls = CallAssembler::default();
        calls.apply(
            &json!({ "index": 0, "function": { "name": "search", "arguments": "{\"pat" } }),
            &tx,
        );
        calls.apply(&json!({ "index": 0, "id": "late", "function": { "name": "search", "arguments": "tern\":\"x\"}" } }), &tx);
        calls.flush(&tx);
        calls.flush(&tx);
        drop(tx);
        let mut events = Vec::new();
        while let Ok(event) = rx.try_recv() {
            events.push(event);
        }
        assert_eq!(
            events,
            [
                StreamEvent::CallStarted {
                    index: 0,
                    id: String::new(),
                    name: "search".into()
                },
                StreamEvent::Call {
                    index: 0,
                    id: "late".into(),
                    name: "search".into(),
                    arguments: r#"{"pattern":"x"}"#.into()
                },
            ]
        );
    }

    #[tokio::test]
    async fn length_and_filter_finishes_are_reported() {
        let (result, _) = run(&[delta(json!({ "content": "Once upon" })), finish("length")]).await;
        assert_eq!(result.unwrap().finish, Finish::Length);
        let (result, _) = run(&[
            delta(json!({ "content": "I can" })),
            finish("content_filter"),
        ])
        .await;
        assert_eq!(result.unwrap().finish, Finish::Filtered);
        // A stream that simply ends after some text is a normal stop.
        let (result, events) = run(&[delta(json!({ "content": "Bye" }))]).await;
        assert_eq!(result.unwrap().finish, Finish::Stop);
        assert_eq!(text_of(&events), "Bye");
    }

    #[tokio::test]
    async fn an_empty_stream_is_a_protocol_error() {
        let (result, events) = run(&[]).await;
        assert_eq!(result.unwrap_err().kind, FailureKind::Protocol);
        assert!(events.is_empty());
    }

    #[tokio::test]
    async fn errors_inside_the_stream_end_it() {
        let (result, events) = run(&[
            delta(json!({ "content": "Part" })),
            json!({ "error": { "message": "Rate limit exceeded", "code": 429 } }),
        ])
        .await;
        let failure = result.unwrap_err();
        assert_eq!(failure.kind, FailureKind::RateLimit);
        assert_eq!(text_of(&events), "Part");
    }

    #[tokio::test]
    async fn http_errors_keep_status_and_retry_after() {
        let server = MockServer::start().await;
        server.enqueue(
            "/v1/chat/completions",
            Reply::json(
                429,
                json!({ "error": { "message": "Slow down", "type": "rate_limit_error" } }),
            )
            .header("retry-after", "7"),
        );
        let (result, events) = run_against(&server, &request()).await;
        let failure = result.unwrap_err();
        assert_eq!(failure.kind, FailureKind::RateLimit);
        assert_eq!(failure.status, Some(429));
        assert_eq!(failure.retry_after, Some(std::time::Duration::from_secs(7)));
        assert_eq!(failure.detail, "Slow down");
        assert!(events.is_empty());

        // A body that is not an OpenAI error object keeps its status too.
        server.enqueue(
            "/v1/chat/completions",
            Reply::text(404, "404 page not found"),
        );
        let (result, _) = run_against(&server, &request()).await;
        let failure = result.unwrap_err();
        assert_eq!(
            (failure.kind, failure.status),
            (FailureKind::NotFound, Some(404))
        );
    }

    #[tokio::test]
    async fn chunks_that_are_not_json_are_skipped() {
        let server = MockServer::start().await;
        let body = format!(
            ": keep-alive\n\ndata: not json\n\n{}",
            sse(&[delta(json!({ "content": "ok" })), finish("stop")])
        );
        server.enqueue("/v1/chat/completions", Reply::sse(&body));
        let (result, events) = run_against(&server, &request()).await;
        assert_eq!(result.unwrap().finish, Finish::Stop);
        assert_eq!(text_of(&events), "ok");
    }

    #[test]
    fn usage_is_read_in_every_spelling() {
        assert_eq!(
            parse_usage(
                &json!({ "prompt_tokens": 10, "completion_tokens": 5, "prompt_cache_hit_tokens": 4 })
            ),
            TokenUsage {
                input: 10,
                output: 5,
                cached: 4,
                reasoning: 0
            }
        );
        assert_eq!(
            parse_usage(&json!({ "input_tokens": 7, "output_tokens": 2, "reasoning_tokens": 1 })),
            TokenUsage {
                input: 7,
                output: 2,
                cached: 0,
                reasoning: 1
            }
        );
        assert_eq!(parse_usage(&json!({})), TokenUsage::default());
    }
}
