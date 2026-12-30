// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! The three wire protocols behind one interface.
//!
//! The agent loop describes a request in neutral terms ([`ModelRequest`]) and
//! receives neutral events ([`StreamEvent`]) plus a [`Completion`]. Which
//! protocol carries them is decided by the provider:
//!
//! | Provider                         | Protocol                 | Library        |
//! | -------------------------------- | ------------------------ | -------------- |
//! | OpenAI-compatible (default)      | `POST /chat/completions` | `async-openai` |
//! | OpenAI-compatible, Responses API | `POST /responses`        | `async-openai` |
//! | ChatGPT sign-in                  | `POST /responses`        | `async-openai` |
//! | Ollama                           | `POST /api/chat`         | types only     |

pub(crate) mod chat;
pub(crate) mod ollama;
pub(crate) mod responses;

use std::collections::{BTreeMap, BTreeSet};

use async_openai::config::Config;
use quark_protocol::ai::{ModelInfo, ProviderKind, TokenUsage, WireApi};
use reqwest::header::{AUTHORIZATION, HeaderMap, HeaderValue};
use secrecy::SecretString;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::mpsc::UnboundedSender;

use crate::{
    error::{Failure, FailureKind, OptionalField},
    net::{self, HttpClients, Transport},
};

/// Everything needed to talk to one provider right now: where it is, how it
/// is spoken to and the credential to present.
#[derive(Clone)]
pub(crate) struct Endpoint {
    pub provider_id: String,
    pub provider_name: String,
    pub kind: ProviderKind,
    pub wire_api: WireApi,
    pub base_url: String,
    /// An API key or an OAuth access token, sent as a bearer token.
    pub bearer: Option<String>,
    /// The provider's extra headers.
    pub headers: BTreeMap<String, String>,
}

impl Endpoint {
    /// `host[:port]` of the server, for messages.
    pub(crate) fn host(&self) -> String {
        net::host_of(&self.base_url)
    }

    /// The headers of every request to this provider.
    pub(crate) fn header_map(&self, extra: &[(&str, &str)]) -> Result<HeaderMap, Failure> {
        let invalid = |what: &str| {
            Failure::new(
                FailureKind::Other,
                format!("{what} contains characters that cannot be sent in an HTTP header."),
            )
        };
        let mut headers = net::header_map(&self.headers, "provider headers")
            .map_err(|error| Failure::new(FailureKind::Other, error.message))?;
        for (name, value) in extra {
            let value = HeaderValue::from_str(value).map_err(|_| invalid(name))?;
            let name = reqwest::header::HeaderName::from_bytes(name.as_bytes())
                .map_err(|_| invalid(name))?;
            headers.insert(name, value);
        }
        if let Some(bearer) = self
            .bearer
            .as_deref()
            .map(str::trim)
            .filter(|b| !b.is_empty())
        {
            let mut value = HeaderValue::from_str(&format!("Bearer {bearer}"))
                .map_err(|_| invalid("The API key"))?;
            value.set_sensitive(true);
            headers.insert(AUTHORIZATION, value);
        }
        Ok(headers)
    }

    /// An `async-openai` client for this provider. `extra` headers are added
    /// to every request made with it.
    pub(crate) fn openai_client(
        &self,
        http: &HttpClients,
        extra: &[(&str, &str)],
    ) -> Result<async_openai::Client<ApiConfig>, Failure> {
        let config = ApiConfig {
            base: self.base_url.trim_end_matches('/').to_owned(),
            headers: self.header_map(extra)?,
            key: SecretString::from(self.bearer.clone().unwrap_or_default()),
        };
        let client = http.for_url(&self.base_url).clone();
        Ok(async_openai::Client::build(client.clone(), config)
            .with_http_service(Transport::new(client)))
    }

    /// An `ollama-rs` client for this provider.
    pub(crate) fn ollama_client(&self, http: &HttpClients) -> Result<ollama_rs::Ollama, Failure> {
        // The library appends `api/chat` to the URL's text, so the URL must
        // end in a slash for servers mounted below a path.
        let url = url::Url::parse(&format!("{}/", self.base_url.trim_end_matches('/'))).map_err(
            |_| {
                Failure::new(
                    FailureKind::Other,
                    format!("\"{}\" is not a valid URL.", self.base_url),
                )
            },
        )?;
        Ok(ollama_rs::Ollama::builder()
            .url(url)
            .reqwest_client(http.ollama_for_url(&self.base_url).clone())
            .request_headers(self.header_map(&[])?)
            .build())
    }
}

/// How `async-openai` learns where to send requests and what to put in their
/// headers. Unlike the library's own configuration it sends no `Authorization`
/// header to servers that need no key, and never panics on a malformed one.
#[derive(Clone)]
pub(crate) struct ApiConfig {
    base: String,
    headers: HeaderMap,
    key: SecretString,
}

impl Config for ApiConfig {
    fn headers(&self) -> HeaderMap {
        self.headers.clone()
    }

    fn url(&self, path: &str) -> String {
        format!("{}{path}", self.base)
    }

    fn query(&self) -> Vec<(&str, &str)> {
        Vec::new()
    }

    fn api_base(&self) -> &str {
        &self.base
    }

    fn api_key(&self) -> &SecretString {
        &self.key
    }
}

/// A tool as the model is told about it.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ToolSpec {
    pub name: String,
    pub description: String,
    /// A JSON Schema object.
    pub parameters: Value,
}

/// A tool call as it travels in a conversation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct WireCall {
    pub id: String,
    pub name: String,
    /// The raw JSON arguments, exactly as the model produced them.
    pub arguments: String,
}

/// One entry of the conversation sent to the model.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum WireMessage {
    User {
        text: String,
    },
    Assistant {
        text: String,
        reasoning: String,
        calls: Vec<WireCall>,
        /// What the producing provider needs to see again, if anything.
        replay: Option<Replay>,
        /// True for messages of the turn in progress (after the last user
        /// message); some providers want reasoning echoed only there.
        current_turn: bool,
    },
    Tool {
        call_id: String,
        name: String,
        output: String,
    },
}

/// Provider-specific material captured with an assistant message. It only
/// means something to the provider that produced it and is replayed to that
/// provider alone.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub(crate) struct Replay {
    pub provider_id: String,
    /// Chat completions: the non-standard delta field the reasoning arrived
    /// in (`reasoning_content` or `reasoning`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_field: Option<String>,
    /// Responses API: the output items of the round. With `store: false` the
    /// server keeps nothing, so reasoning items (with their encrypted
    /// content) have to be sent back for the model to continue its thought.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub items: Vec<Value>,
}

/// A request to a model, independent of the wire protocol.
#[derive(Debug, Clone)]
pub(crate) struct ModelRequest {
    pub model: ModelInfo,
    pub system: String,
    pub messages: Vec<WireMessage>,
    /// Empty when the model may not (or cannot) call tools.
    pub tools: Vec<ToolSpec>,
    /// The reasoning effort the user chose.
    pub effort: Option<String>,
    /// The session the request belongs to (ChatGPT derives its prompt-cache
    /// affinity from it).
    pub session_id: String,
    /// Optional fields a server has already rejected.
    pub omit: BTreeSet<OptionalField>,
}

impl ModelRequest {
    /// The effort to put in the request: the chosen one, if the model lists
    /// it and the server has not rejected the field.
    pub(crate) fn effective_effort(&self) -> Option<&str> {
        if self.omit.contains(&OptionalField::ReasoningEffort) {
            return None;
        }
        self.effort
            .as_deref()
            .map(str::trim)
            .filter(|effort| self.model.efforts.iter().any(|listed| listed == effort))
    }

    /// [`ModelRequest::effective_effort`] for OpenAI's endpoints. Thinking
    /// that is only on or off (a model of an Ollama server) has no word for
    /// "on" there; any level but `none` switches it on.
    pub(crate) fn openai_effort(&self) -> Option<&str> {
        match self.effective_effort() {
            Some(ollama::THINKING_ON) => Some("high"),
            other => other,
        }
    }
}

/// What a model stream produces while it runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum StreamEvent {
    Text(String),
    Reasoning(String),
    /// A tool call began: its name is known, its arguments follow. `index`
    /// identifies the call within the message; `id` is the provider's id and
    /// may be empty.
    CallStarted {
        index: usize,
        id: String,
        name: String,
    },
    /// The complete call.
    Call {
        index: usize,
        id: String,
        name: String,
        arguments: String,
    },
}

/// Where stream events go.
pub(crate) type EventSender = UnboundedSender<StreamEvent>;

/// Why the model stopped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Finish {
    Stop,
    /// The output limit was reached.
    Length,
    ToolCalls,
    /// The provider's content filter cut the answer short.
    Filtered,
}

/// The outcome of a finished stream.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Completion {
    pub finish: Finish,
    pub usage: Option<TokenUsage>,
    pub replay: Option<Replay>,
}

/// Send `request` to the provider behind `endpoint` and stream the answer
/// into `events`. Dropping the returned future aborts the HTTP request.
pub(crate) async fn stream(
    endpoint: &Endpoint,
    http: &HttpClients,
    request: &ModelRequest,
    events: &EventSender,
) -> Result<Completion, Failure> {
    match (endpoint.kind, endpoint.wire_api) {
        (ProviderKind::Ollama, _) => ollama::stream(endpoint, http, request, events).await,
        (ProviderKind::ChatGpt, _) | (_, WireApi::Responses) => {
            responses::stream(endpoint, http, request, events).await
        }
        (ProviderKind::OpenAiCompatible, WireApi::ChatCompletions) => {
            chat::stream(endpoint, http, request, events).await
        }
        // An agent is handed messages, not asked for completions
        // (`crate::acp`); nothing leads here with one.
        (ProviderKind::Agent, _) => Err(Failure::protocol(
            "An agent runs in its own harness and cannot be asked for a completion.",
        )),
    }
}

/// A non-negative integer field of a JSON object, tolerant of numbers that
/// arrive as floats or strings.
pub(crate) fn number(value: &Value, key: &str) -> Option<u64> {
    match value.get(key)? {
        Value::Number(number) => number.as_u64().or_else(|| {
            number
                .as_f64()
                .filter(|n| n.is_finite() && *n >= 0.0)
                .map(|n| n as u64)
        }),
        Value::String(text) => text.trim().parse().ok(),
        _ => None,
    }
}

/// A non-empty string field of a JSON object.
pub(crate) fn string<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value
        .get(key)
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
}

/// Separates `<think>…</think>` at the start of a message from the answer.
///
/// Servers that do not know a model's reasoning format pass its thinking
/// through as ordinary content inside these tags. Only a block that opens the
/// message is treated as reasoning; the tags may be split across deltas.
#[derive(Debug, Default)]
pub(crate) struct ThinkSplitter {
    state: ThinkState,
    /// Text held back because it may be the beginning of a tag.
    pending: String,
    /// The block just closed: white space before the answer is dropped.
    trim_answer: bool,
}

#[derive(Debug, Default, PartialEq, Eq)]
enum ThinkState {
    /// Nothing but white space seen so far.
    #[default]
    Start,
    Thinking,
    Answer,
}

const THINK_OPEN: &str = "<think>";
const THINK_CLOSE: &str = "</think>";

impl ThinkSplitter {
    /// Feed a content delta; returns the events it yields.
    pub(crate) fn push(&mut self, delta: &str) -> Vec<StreamEvent> {
        let mut out = Vec::new();
        if delta.is_empty() {
            return out;
        }
        if self.state == ThinkState::Answer {
            let text = if self.trim_answer {
                delta.trim_start()
            } else {
                delta
            };
            if !text.is_empty() {
                self.trim_answer = false;
                out.push(StreamEvent::Text(text.to_owned()));
            }
            return out;
        }
        self.pending.push_str(delta);
        loop {
            match self.state {
                ThinkState::Start => {
                    let trimmed = self.pending.trim_start();
                    if trimmed.is_empty()
                        || (THINK_OPEN.starts_with(trimmed) && trimmed != THINK_OPEN)
                    {
                        // Still white space or an incomplete opening tag.
                        return out;
                    }
                    if let Some(rest) = trimmed.strip_prefix(THINK_OPEN) {
                        self.pending = rest.to_owned();
                        self.state = ThinkState::Thinking;
                    } else {
                        self.state = ThinkState::Answer;
                        out.push(StreamEvent::Text(std::mem::take(&mut self.pending)));
                        return out;
                    }
                }
                ThinkState::Thinking => {
                    if let Some(end) = self.pending.find(THINK_CLOSE) {
                        let thought = self.pending[..end].to_owned();
                        let rest = self.pending[end + THINK_CLOSE.len()..]
                            .trim_start()
                            .to_owned();
                        if !thought.is_empty() {
                            out.push(StreamEvent::Reasoning(thought));
                        }
                        self.pending.clear();
                        self.state = ThinkState::Answer;
                        self.trim_answer = rest.is_empty();
                        if !rest.is_empty() {
                            out.push(StreamEvent::Text(rest));
                        }
                        return out;
                    }
                    // Emit everything that cannot be part of a closing tag.
                    let keep = (1..THINK_CLOSE.len())
                        .rev()
                        .find(|len| {
                            self.pending.len() >= *len
                                && self.pending.is_char_boundary(self.pending.len() - len)
                                && THINK_CLOSE
                                    .starts_with(&self.pending[self.pending.len() - len..])
                        })
                        .unwrap_or(0);
                    let emit = self.pending.len() - keep;
                    if emit > 0 {
                        let thought: String = self.pending.drain(..emit).collect();
                        out.push(StreamEvent::Reasoning(thought));
                    }
                    return out;
                }
                ThinkState::Answer => return out,
            }
        }
    }

    /// The stream ended: release whatever was held back.
    pub(crate) fn finish(&mut self) -> Option<StreamEvent> {
        let pending = std::mem::take(&mut self.pending);
        if pending.is_empty() {
            return None;
        }
        Some(match self.state {
            ThinkState::Thinking => StreamEvent::Reasoning(pending),
            _ => StreamEvent::Text(pending),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn collect(deltas: &[&str]) -> (String, String) {
        let mut splitter = ThinkSplitter::default();
        let mut events: Vec<StreamEvent> = deltas.iter().flat_map(|d| splitter.push(d)).collect();
        events.extend(splitter.finish());
        let mut text = String::new();
        let mut reasoning = String::new();
        for event in events {
            match event {
                StreamEvent::Text(t) => text.push_str(&t),
                StreamEvent::Reasoning(r) => reasoning.push_str(&r),
                other => panic!("unexpected {other:?}"),
            }
        }
        (text, reasoning)
    }

    #[test]
    fn plain_content_passes_through() {
        assert_eq!(
            collect(&["Hello", ", ", "world"]),
            ("Hello, world".into(), String::new())
        );
        assert_eq!(collect(&["  \n", "Hi"]), ("  \nHi".into(), String::new()));
        assert_eq!(
            collect(&["<", "b>bold</b>"]),
            ("<b>bold</b>".into(), String::new())
        );
        assert_eq!(collect(&["<thin", "g>"]), ("<thing>".into(), String::new()));
        assert_eq!(collect(&[]), (String::new(), String::new()));
    }

    #[test]
    fn a_leading_think_block_becomes_reasoning() {
        assert_eq!(
            collect(&["<think>Let me see.</think>\n\nThe answer is 4."]),
            ("The answer is 4.".into(), "Let me see.".into())
        );
        assert_eq!(
            collect(&["<think>Hm.</think>", "\n", "\n  ", "Four. ", " Really."]),
            ("Four.  Really.".into(), "Hm.".into())
        );
        // Tags split across deltas, one character at a time.
        let whole = "\n<think>step 1\nstep 2</think>Done <think>not reasoning</think>";
        let pieces: Vec<String> = whole.chars().map(String::from).collect();
        let pieces: Vec<&str> = pieces.iter().map(String::as_str).collect();
        assert_eq!(
            collect(&pieces),
            (
                "Done <think>not reasoning</think>".into(),
                "step 1\nstep 2".into()
            )
        );
    }

    #[test]
    fn an_unfinished_block_is_still_reasoning() {
        assert_eq!(
            collect(&["<think>thinking fore", "ver </thi"]),
            (String::new(), "thinking forever </thi".into())
        );
        assert_eq!(collect(&["<thi"]), ("<thi".into(), String::new()));
    }

    #[test]
    fn multibyte_text_is_never_split_inside_a_character() {
        assert_eq!(
            collect(&["<think>héllo wörld ✓", " … </think>ünïcode ✓"]),
            ("ünïcode ✓".into(), "héllo wörld ✓ … ".into())
        );
    }

    #[test]
    fn numbers_and_strings_are_read_leniently() {
        let value = serde_json::json!({ "a": 3, "b": 4.0, "c": "5", "d": -1, "e": null, "s": "", "t": "x" });
        assert_eq!(number(&value, "a"), Some(3));
        assert_eq!(number(&value, "b"), Some(4));
        assert_eq!(number(&value, "c"), Some(5));
        assert_eq!(number(&value, "d"), None);
        assert_eq!(number(&value, "e"), None);
        assert_eq!(number(&value, "missing"), None);
        assert_eq!(string(&value, "s"), None);
        assert_eq!(string(&value, "t"), Some("x"));
    }

    #[test]
    fn effort_is_sent_only_when_the_model_lists_it() {
        let mut request = ModelRequest {
            model: ModelInfo {
                id: "m".into(),
                efforts: vec!["low".into(), "high".into()],
                ..ModelInfo::default()
            },
            system: String::new(),
            messages: Vec::new(),
            tools: Vec::new(),
            effort: Some("high".into()),
            session_id: "s".into(),
            omit: BTreeSet::new(),
        };
        assert_eq!(request.effective_effort(), Some("high"));
        request.effort = Some("ultra".into());
        assert_eq!(request.effective_effort(), None);
        request.effort = Some("low".into());
        request.omit.insert(OptionalField::ReasoningEffort);
        assert_eq!(request.effective_effort(), None);
        request.omit.clear();
        assert_eq!(request.openai_effort(), Some("low"));
        request.model.efforts = vec!["none".into(), "on".into()];
        for (chosen, sent) in [("none", "none"), ("on", "high")] {
            request.effort = Some(chosen.into());
            assert_eq!(request.openai_effort(), Some(sent));
        }
        request.model.efforts.clear();
        assert_eq!(request.effective_effort(), None);
    }

    #[test]
    fn endpoints_only_authenticate_when_there_is_a_credential() {
        let mut endpoint = Endpoint {
            provider_id: "p".into(),
            provider_name: "P".into(),
            kind: ProviderKind::OpenAiCompatible,
            wire_api: WireApi::ChatCompletions,
            base_url: "http://localhost:1234/v1".into(),
            bearer: None,
            headers: BTreeMap::from([("X-Title".to_owned(), "Quark".to_owned())]),
        };
        let headers = endpoint.header_map(&[("session-id", "abc")]).unwrap();
        assert!(headers.get(AUTHORIZATION).is_none());
        assert_eq!(headers.get("x-title").unwrap(), "Quark");
        assert_eq!(headers.get("session-id").unwrap(), "abc");

        endpoint.bearer = Some(" sk-test ".into());
        let headers = endpoint.header_map(&[]).unwrap();
        assert_eq!(headers.get(AUTHORIZATION).unwrap(), "Bearer sk-test");
        assert!(headers.get(AUTHORIZATION).unwrap().is_sensitive());

        endpoint.bearer = Some("bad\nkey".into());
        assert!(endpoint.header_map(&[]).is_err());
        assert_eq!(endpoint.host(), "localhost:1234");
    }
}
