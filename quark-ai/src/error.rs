// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! What can go wrong when talking to a model provider, classified once so that
//! the agent loop, the provider probe and the sign-in flow all explain
//! failures the same way.
//!
//! Every wire backend converts its library's error into a [`Failure`]. The
//! classification decides three things: whether a retry is worthwhile, whether
//! the request can be repeated in a reduced form (without tools, without an
//! optional field), and what to tell the user.

use std::{error::Error as StdError, fmt, time::Duration};

use quark_protocol::{Error, ErrorKind};
use serde_json::Value;

/// The cases the rest of the crate reacts to differently.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum FailureKind {
    /// Nothing is listening at the address.
    Refused,
    /// The host name does not resolve.
    Dns,
    /// The connection could not be established or broke off.
    Connection,
    /// No answer in time.
    Timeout,
    /// The TLS handshake or certificate verification failed.
    Tls,
    /// HTTP 401 or 403: the key or token is missing, wrong or not allowed.
    Auth,
    /// HTTP 404 that is not about the model: most likely a wrong base URL.
    NotFound,
    /// The server does not know the requested model.
    ModelNotFound,
    /// HTTP 429 for a rate limit that will pass.
    RateLimit,
    /// HTTP 429 (or 402) for an exhausted quota or missing credit.
    Quota,
    /// The prompt does not fit the model's context window.
    ContextLength,
    /// The model or server cannot call tools.
    NoToolSupport,
    /// The server rejected an optional request field; the payload names it.
    UnsupportedField(OptionalField),
    /// HTTP 5xx.
    Server,
    /// Any other HTTP 4xx.
    BadRequest,
    /// The response was not what the protocol promises.
    Protocol,
    /// The user cancelled.
    Cancelled,
    /// Anything else.
    Other,
}

/// Request fields that are useful but not universally understood. When a
/// server rejects one by name the request is repeated once without it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(crate) enum OptionalField {
    StreamOptions,
    ParallelToolCalls,
    ReasoningEffort,
    /// Ollama's `think`, and the Responses API's `reasoning` object.
    Thinking,
}

impl OptionalField {
    /// Every optional field with the spellings servers use when they reject it.
    const NAMES: [(OptionalField, &'static [&'static str]); 4] = [
        (
            OptionalField::StreamOptions,
            &["stream_options", "include_usage"],
        ),
        (OptionalField::ParallelToolCalls, &["parallel_tool_calls"]),
        (
            OptionalField::ReasoningEffort,
            &["reasoning_effort", "reasoning.effort"],
        ),
        (
            OptionalField::Thinking,
            &[
                "does not support thinking",
                "reasoning.summary",
                "reasoning.encrypted_content",
            ],
        ),
    ];
}

/// A classified provider failure.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Failure {
    pub kind: FailureKind,
    /// HTTP status, when there was a response.
    pub status: Option<u16>,
    /// How long the server asked us to wait.
    pub retry_after: Option<Duration>,
    /// What the server or the transport said, for the detail part of messages.
    pub detail: String,
}

impl Failure {
    pub(crate) fn new(kind: FailureKind, detail: impl Into<String>) -> Self {
        Self {
            kind,
            status: None,
            retry_after: None,
            detail: detail.into(),
        }
    }

    pub(crate) fn cancelled() -> Self {
        Self::new(FailureKind::Cancelled, "Cancelled")
    }

    pub(crate) fn protocol(detail: impl Into<String>) -> Self {
        Self::new(FailureKind::Protocol, detail)
    }

    /// Classify an HTTP error response.
    pub(crate) fn from_http(status: u16, retry_after: Option<Duration>, body: &str) -> Self {
        let (message, code) = error_message(body);
        let haystack = format!("{} {}", code.as_deref().unwrap_or(""), message).to_lowercase();
        let kind = classify_http(status, &haystack);
        Self {
            kind,
            status: Some(status),
            retry_after,
            detail: message,
        }
    }

    /// Classify an error object that arrived inside an otherwise successful
    /// stream (`{"error": {...}}` chunks, `response.failed` events).
    pub(crate) fn from_stream_error(error: &Value) -> Self {
        let (message, code) = error_fields(error);
        let message = if message.is_empty() {
            error.to_string()
        } else {
            message
        };
        let haystack = format!("{} {}", code.as_deref().unwrap_or(""), message).to_lowercase();
        let status = error
            .get("code")
            .and_then(Value::as_u64)
            .or_else(|| error.get("status").and_then(Value::as_u64))
            .and_then(|code| u16::try_from(code).ok())
            .filter(|code| (400..600).contains(code));
        let kind = match status {
            Some(status) => classify_http(status, &haystack),
            None => classify_text(&haystack).unwrap_or(FailureKind::Other),
        };
        Self {
            kind,
            status,
            retry_after: None,
            detail: message,
        }
    }

    /// Classify a failure of which only the response body is known, because
    /// the client library did not keep the HTTP status.
    pub(crate) fn from_message(body: &str) -> Self {
        let (message, code) = error_message(body);
        let haystack = format!("{} {}", code.as_deref().unwrap_or(""), message).to_lowercase();
        let has = |needles: &[&str]| needles.iter().any(|needle| haystack.contains(needle));
        let kind = classify_text(&haystack).unwrap_or_else(|| {
            if has(&[
                "unauthorized",
                "unauthenticated",
                "forbidden",
                "invalid api key",
                "invalid token",
                "authentication",
            ]) {
                FailureKind::Auth
            } else if has(&["not found"]) {
                FailureKind::NotFound
            } else {
                FailureKind::BadRequest
            }
        });
        Self {
            kind,
            status: None,
            retry_after: None,
            detail: message,
        }
    }

    /// Classify a transport-level failure from its error chain.
    pub(crate) fn from_transport(
        error: &(dyn StdError + 'static),
        is_timeout: bool,
        is_connect: bool,
    ) -> Self {
        let chain = error_chain(error);
        let lower = chain.to_lowercase();
        let kind = if is_timeout || lower.contains("timed out") || lower.contains("deadline") {
            FailureKind::Timeout
        } else if lower.contains("certificate")
            || lower.contains("tls")
            || lower.contains("handshake")
            || lower.contains("invalid peer")
        {
            FailureKind::Tls
        } else if lower.contains("connection refused") || lower.contains("actively refused") {
            FailureKind::Refused
        } else if lower.contains("dns error")
            || lower.contains("failed to lookup address")
            || lower.contains("name or service not known")
            || lower.contains("no such host")
            || lower.contains("nodename nor servname")
        {
            FailureKind::Dns
        } else if is_connect
            || lower.contains("connection reset")
            || lower.contains("connection closed")
            || lower.contains("broken pipe")
            || lower.contains("unexpected eof")
            || lower.contains("incomplete message")
            || lower.contains("connection aborted")
            || lower.contains("error sending request")
            || lower.contains("error reading a body")
            || lower.contains("error decoding response body")
        {
            FailureKind::Connection
        } else {
            FailureKind::Other
        };
        Self::new(kind, chain)
    }

    /// True when repeating the identical request may succeed.
    pub(crate) fn is_transient(&self) -> bool {
        matches!(
            self.kind,
            FailureKind::Connection
                | FailureKind::Timeout
                | FailureKind::Dns
                | FailureKind::RateLimit
                | FailureKind::Server
        )
    }

    /// The sentence shown to the user. `provider` is the provider's display
    /// name, `host` the host part of its base URL and `model` the model the
    /// request was for (empty when the request was not about a model).
    pub(crate) fn user_message(&self, provider: &str, host: &str, model: &str) -> String {
        let detail = self.detail_suffix();
        match &self.kind {
            FailureKind::Refused => format!(
                "Could not connect to {host}: nothing is listening there. Is the server running?"
            ),
            FailureKind::Dns => format!(
                "Could not find the server {host}. Check the base URL and your network connection."
            ),
            FailureKind::Connection => {
                format!("The connection to {host} failed or was interrupted.{detail}")
            }
            FailureKind::Timeout => format!(
                "{host} did not answer in time. Check that the server is reachable and not overloaded."
            ),
            FailureKind::Tls => format!(
                "Could not establish a secure connection to {host}. If the server uses a private \
                 certificate authority, add it to the system trust store.{detail}"
            ),
            FailureKind::Auth => {
                let status = self.status.unwrap_or(401);
                format!(
                    "{provider} rejected the credentials (HTTP {status}). Check the API key in the \
                     provider's settings, or sign in again.{detail}"
                )
            }
            FailureKind::NotFound => format!(
                "{provider} answered \"not found\" (HTTP 404). Check the base URL: for \
                 OpenAI-compatible servers it usually ends in /v1.{detail}"
            ),
            FailureKind::ModelNotFound if model.is_empty() => {
                format!("{provider} does not know the requested model.{detail}")
            }
            FailureKind::ModelNotFound => format!(
                "{provider} does not know the model \"{model}\". Pick another model, or refresh the \
                 model list.{detail}"
            ),
            FailureKind::RateLimit => match self.retry_after {
                Some(wait) => format!(
                    "{provider} is rate limiting requests. Try again in {}.",
                    human_duration(wait)
                ),
                None => {
                    format!(
                        "{provider} is rate limiting requests. Wait a moment and try again.{detail}"
                    )
                }
            },
            FailureKind::Quota => format!(
                "{provider} refused the request because the account's quota or credit is used up.{detail}"
            ),
            FailureKind::ContextLength => format!(
                "The conversation is too long for this model's context window, even with its \
                 older parts left out. Start a new conversation or pick a model with a larger \
                 context.{detail}"
            ),
            FailureKind::NoToolSupport => {
                format!(
                    "This model cannot call tools, so the assistant can answer but not act.{detail}"
                )
            }
            FailureKind::UnsupportedField(_) | FailureKind::BadRequest => {
                let status = self
                    .status
                    .map(|s| format!(" (HTTP {s})"))
                    .unwrap_or_default();
                format!("{provider} rejected the request{status}.{detail}")
            }
            FailureKind::Server => {
                let status = self
                    .status
                    .map(|s| format!(" (HTTP {s})"))
                    .unwrap_or_default();
                format!("{provider} had an internal error{status}. Try again in a moment.{detail}")
            }
            FailureKind::Protocol => {
                format!("{provider} sent a response Quark could not understand.{detail}")
            }
            FailureKind::Cancelled => "Cancelled".to_owned(),
            FailureKind::Other => {
                if self.detail.trim().is_empty() {
                    format!("The request to {provider} failed.")
                } else {
                    format!(
                        "The request to {provider} failed: {}",
                        clip(self.detail.trim(), 400)
                    )
                }
            }
        }
    }

    /// The same failure as the error type of the public API.
    pub(crate) fn into_error(self, provider: &str, host: &str, model: &str) -> Error {
        let kind = match self.kind {
            FailureKind::Cancelled => ErrorKind::Cancelled,
            FailureKind::ModelNotFound => ErrorKind::NotFound,
            _ => ErrorKind::Remote,
        };
        Error::new(kind, self.user_message(provider, host, model))
    }

    fn detail_suffix(&self) -> String {
        let detail = self.detail.trim();
        if detail.is_empty() {
            String::new()
        } else {
            format!(" The server said: {}", clip(detail, 400))
        }
    }
}

impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.status {
            Some(status) => write!(f, "{:?} (HTTP {status}): {}", self.kind, self.detail),
            None => write!(f, "{:?}: {}", self.kind, self.detail),
        }
    }
}

impl StdError for Failure {}

/// An HTTP response that was not a success, captured by the transport before
/// the client library could discard its status, headers and body.
#[derive(Debug, Clone)]
pub(crate) struct HttpFailure {
    pub status: u16,
    pub retry_after: Option<Duration>,
    pub body: String,
}

impl fmt::Display for HttpFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "HTTP {}: {}", self.status, clip(&self.body, 200))
    }
}

impl StdError for HttpFailure {}

/// Codes with which ChatGPT token sharing refuses a request for good; opencode
/// never retries them either.
const PERMANENT_SHARING_CODES: [&str; 8] = [
    "subscription_sharing_usage_limit_exceeded",
    "subscription_sharing_workplace_individual_usage_limit_exceeded",
    "subscription_sharing_user_not_eligible",
    "subscription_sharing_unsupported_capability",
    "subscription_sharing_route_not_supported",
    "subscription_sharing_invalid_user",
    "chatpass_v2_scope_not_authorized",
    "chatpass_v2_invalid_authorization_context",
];

fn classify_http(status: u16, haystack: &str) -> FailureKind {
    if PERMANENT_SHARING_CODES
        .iter()
        .any(|code| haystack.contains(code))
    {
        return if haystack.contains("usage_limit") {
            FailureKind::Quota
        } else {
            FailureKind::BadRequest
        };
    }
    // What the body says is more specific than the status: servers disagree
    // about which status goes with which problem.
    if status != 401
        && status != 403
        && let Some(kind) = classify_text(haystack)
    {
        return kind;
    }
    match status {
        401 | 403 => FailureKind::Auth,
        402 => FailureKind::Quota,
        404 => FailureKind::NotFound,
        408 => FailureKind::Timeout,
        413 => FailureKind::ContextLength,
        429 => FailureKind::RateLimit,
        500..=599 => FailureKind::Server,
        _ => FailureKind::BadRequest,
    }
}

/// Recognise a problem from the server's own words. `haystack` is lower case.
fn classify_text(haystack: &str) -> Option<FailureKind> {
    let has = |needles: &[&str]| needles.iter().any(|needle| haystack.contains(needle));
    if has(&[
        "context_length_exceeded",
        "context length",
        "context window",
        "maximum context",
        "too many tokens",
        "prompt is too long",
        "input is too long",
        "exceeds the maximum",
        "exceed the maximum",
        "reduce the length",
        "request too large",
        "string too long",
    ]) {
        return Some(FailureKind::ContextLength);
    }
    if has(&[
        "insufficient_quota",
        "insufficient quota",
        "exceeded your current quota",
        "insufficient balance",
        "insufficient credit",
        "insufficient funds",
        "billing",
        "payment required",
        "out of credit",
        "credit balance",
    ]) {
        return Some(FailureKind::Quota);
    }
    if has(&[
        "does not support tools",
        "does not support tool",
        "doesn't support tools",
        "doesn't support tool",
        "not support function calling",
        "not support function call",
        "tool calling is not supported",
        "tool use is not supported",
        "tools is not supported",
        "tools are not supported",
        "`tools` is not supported",
        "no endpoints found that support tool",
        "support tool use",
        "function calling is not supported",
        "tool_choice is not supported",
        "unsupported parameter: 'tools'",
        "unsupported parameter: tools",
        "unknown parameter: 'tools'",
        "extra inputs are not permitted: tools",
    ]) {
        return Some(FailureKind::NoToolSupport);
    }
    for (field, names) in OptionalField::NAMES {
        if has(names) {
            return Some(FailureKind::UnsupportedField(field));
        }
    }
    if has(&[
        "model_not_found",
        "model not found",
        "no such model",
        "unknown model",
    ]) || (haystack.contains("model")
        && has(&[
            "does not exist",
            "not found",
            "is not available",
            "not a valid model",
            "invalid model",
            "try pulling it first",
        ]))
    {
        return Some(FailureKind::ModelNotFound);
    }
    if has(&[
        "rate limit",
        "rate_limit",
        "too many requests",
        "overloaded",
    ]) {
        return Some(if haystack.contains("overloaded") {
            FailureKind::Server
        } else {
            FailureKind::RateLimit
        });
    }
    None
}

/// The human message and the machine code of an error response body.
///
/// Servers use several shapes: OpenAI's `{"error": {"message", "code"}}`,
/// Ollama's `{"error": "text"}`, FastAPI's `{"detail": ...}`, a bare
/// `{"message": ...}`, or no JSON at all.
fn error_message(body: &str) -> (String, Option<String>) {
    let trimmed = body.trim();
    match serde_json::from_str::<Value>(trimmed) {
        Ok(value) => {
            let source = match value.get("error") {
                Some(error) => error,
                None => &value,
            };
            let (message, code) = error_fields(source);
            if message.is_empty() {
                (plain_text(trimmed), code)
            } else {
                (message, code)
            }
        }
        Err(_) => (plain_text(trimmed), None),
    }
}

fn error_fields(error: &Value) -> (String, Option<String>) {
    let as_text = |value: &Value| match value {
        Value::String(text) => Some(text.trim().to_owned()),
        Value::Number(number) => Some(number.to_string()),
        _ => None,
    };
    if let Value::String(text) = error {
        return (text.trim().to_owned(), None);
    }
    let message = ["message", "detail", "error_description", "msg", "error"]
        .iter()
        .filter_map(|key| error.get(*key))
        .find_map(|value| match value {
            Value::String(text) if !text.trim().is_empty() => Some(text.trim().to_owned()),
            // FastAPI validation errors: a list of {loc, msg} objects.
            Value::Array(items) if !items.is_empty() => Some(
                items
                    .iter()
                    .map(|item| match (item.get("loc"), item.get("msg")) {
                        (Some(Value::Array(loc)), Some(Value::String(msg))) => {
                            let path: Vec<String> = loc
                                .iter()
                                .filter_map(&as_text)
                                .filter(|part| part != "body")
                                .collect();
                            format!("{msg}: {}", path.join("."))
                        }
                        _ => item.to_string(),
                    })
                    .collect::<Vec<_>>()
                    .join("; "),
            ),
            Value::Object(_) => {
                let (inner, _) = error_fields(value);
                (!inner.is_empty()).then_some(inner)
            }
            _ => None,
        })
        .unwrap_or_default();
    let code = ["code", "type", "status"]
        .iter()
        .filter_map(|key| error.get(*key))
        .find_map(as_text)
        .filter(|code| !code.is_empty());
    (message, code)
}

/// A response body that is not JSON, reduced to something presentable: HTML
/// error pages lose their markup, anything long is clipped.
fn plain_text(body: &str) -> String {
    let text = if body.contains('<') && body.contains('>') {
        crate::tools::fetch::html_to_text(body)
    } else {
        body.to_owned()
    };
    clip(
        text.split_whitespace().collect::<Vec<_>>().join(" ").trim(),
        400,
    )
}

/// Every message of an error chain, outermost first, without repetitions.
pub(crate) fn error_chain(error: &(dyn StdError + 'static)) -> String {
    let mut parts: Vec<String> = Vec::new();
    let mut current: Option<&(dyn StdError + 'static)> = Some(error);
    while let Some(error) = current {
        let text = error.to_string();
        if !text.is_empty() && !parts.iter().any(|part| part.contains(&text)) {
            parts.push(text);
        }
        current = error.source();
    }
    parts.join(": ")
}

/// `text` shortened to at most `max` characters, with an ellipsis.
pub(crate) fn clip(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_owned();
    }
    let mut clipped: String = text.chars().take(max.saturating_sub(1)).collect();
    clipped.push('…');
    clipped
}

/// "45 seconds", "2 minutes", "1 hour".
pub(crate) fn human_duration(duration: Duration) -> String {
    let seconds = duration.as_secs().max(1);
    let (amount, unit) = if seconds < 90 {
        (seconds, "second")
    } else if seconds < 90 * 60 {
        (seconds.div_ceil(60), "minute")
    } else {
        (seconds.div_ceil(3600), "hour")
    };
    if amount == 1 {
        format!("1 {unit}")
    } else {
        format!("{amount} {unit}s")
    }
}

/// Parse a `Retry-After` header value given in seconds. HTTP dates are not
/// used by any model provider and are ignored.
pub(crate) fn parse_retry_after(value: &str) -> Option<Duration> {
    let seconds: f64 = value.trim().parse().ok()?;
    (seconds.is_finite() && seconds >= 0.0)
        .then(|| Duration::from_millis((seconds * 1000.0).min(86_400_000.0) as u64))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn http(status: u16, body: &str) -> Failure {
        Failure::from_http(status, None, body)
    }

    #[test]
    fn openai_style_errors_are_classified_by_status_and_code() {
        let unauthorized = http(
            401,
            r#"{"error":{"message":"Incorrect API key provided.","type":"invalid_request_error","code":"invalid_api_key"}}"#,
        );
        assert_eq!(unauthorized.kind, FailureKind::Auth);
        assert_eq!(unauthorized.detail, "Incorrect API key provided.");
        assert!(!unauthorized.is_transient());

        let context = http(
            400,
            r#"{"error":{"message":"This model's maximum context length is 8192 tokens.","code":"context_length_exceeded"}}"#,
        );
        assert_eq!(context.kind, FailureKind::ContextLength);

        let model = http(
            404,
            r#"{"error":{"message":"The model `gpt-9` does not exist","code":"model_not_found"}}"#,
        );
        assert_eq!(model.kind, FailureKind::ModelNotFound);

        let quota = http(
            429,
            r#"{"error":{"message":"You exceeded your current quota","code":"insufficient_quota"}}"#,
        );
        assert_eq!(quota.kind, FailureKind::Quota);
        assert!(!quota.is_transient());

        let rate = Failure::from_http(
            429,
            Some(Duration::from_secs(7)),
            r#"{"error":{"message":"Rate limit reached"}}"#,
        );
        assert_eq!(rate.kind, FailureKind::RateLimit);
        assert!(rate.is_transient());
        assert!(
            rate.user_message("Kimi", "api.moonshot.ai", "k2")
                .contains("in 7 seconds")
        );

        assert_eq!(
            http(503, "upstream connect error").kind,
            FailureKind::Server
        );
        assert!(http(503, "").is_transient());
        assert_eq!(
            http(404, "<html><body>404 page not found</body></html>").kind,
            FailureKind::NotFound
        );
        assert_eq!(http(418, "{}").kind, FailureKind::BadRequest);
    }

    #[test]
    fn other_error_shapes_are_understood() {
        let ollama = http(
            404,
            r#"{"error":"model \"llama9\" not found, try pulling it first"}"#,
        );
        assert_eq!(ollama.kind, FailureKind::ModelNotFound);
        assert_eq!(
            ollama.detail,
            "model \"llama9\" not found, try pulling it first"
        );

        let tools = http(
            400,
            r#"{"error":"registry.ollama.ai/library/gemma3:latest does not support tools"}"#,
        );
        assert_eq!(tools.kind, FailureKind::NoToolSupport);

        let openrouter = http(
            404,
            r#"{"error":{"message":"No endpoints found that support tool use.","code":404}}"#,
        );
        assert_eq!(openrouter.kind, FailureKind::NoToolSupport);

        let fastapi = http(
            422,
            r#"{"detail":[{"type":"extra_forbidden","loc":["body","stream_options"],"msg":"Extra inputs are not permitted"}]}"#,
        );
        assert_eq!(
            fastapi.kind,
            FailureKind::UnsupportedField(OptionalField::StreamOptions)
        );
        assert_eq!(
            fastapi.detail,
            "Extra inputs are not permitted: stream_options"
        );

        let field = http(
            400,
            r#"{"error":{"message":"Unrecognized request argument supplied: parallel_tool_calls"}}"#,
        );
        assert_eq!(
            field.kind,
            FailureKind::UnsupportedField(OptionalField::ParallelToolCalls)
        );

        let bare = http(400, r#"{"message":"bad things"}"#);
        assert_eq!(
            (bare.kind, bare.detail.as_str()),
            (FailureKind::BadRequest, "bad things")
        );

        let html = http(
            502,
            "<html><head><title>Bad gateway</title></head><body><h1>502</h1></body></html>",
        );
        assert_eq!(html.kind, FailureKind::Server);
        assert!(!html.detail.contains('<'), "{}", html.detail);
    }

    #[test]
    fn token_sharing_refusals_are_permanent() {
        let limit = http(
            429,
            r#"{"error":{"code":"subscription_sharing_usage_limit_exceeded","message":"Usage limit reached"}}"#,
        );
        assert_eq!(limit.kind, FailureKind::Quota);
        assert!(!limit.is_transient());
        let scope = http(
            403,
            r#"{"error":{"code":"chatpass_v2_scope_not_authorized","message":"Not authorized"}}"#,
        );
        assert!(!scope.is_transient());
    }

    #[test]
    fn errors_inside_a_stream_are_classified() {
        let failure = Failure::from_stream_error(&serde_json::json!({
            "message": "Rate limit exceeded", "code": 429
        }));
        assert_eq!(
            (failure.kind, failure.status),
            (FailureKind::RateLimit, Some(429))
        );
        let failure = Failure::from_stream_error(&serde_json::json!({
            "code": "context_length_exceeded", "message": "Your input exceeds the context window"
        }));
        assert_eq!(failure.kind, FailureKind::ContextLength);
        let failure = Failure::from_stream_error(&serde_json::json!("boom"));
        assert_eq!(
            (failure.kind, failure.detail.as_str()),
            (FailureKind::Other, "boom")
        );
    }

    #[test]
    fn transport_failures_are_classified_from_the_error_chain() {
        let refused = std::io::Error::new(
            std::io::ErrorKind::ConnectionRefused,
            "Connection refused (os error 111)",
        );
        let failure = Failure::from_transport(&refused, false, true);
        assert_eq!(failure.kind, FailureKind::Refused);
        assert!(!failure.is_transient());
        assert!(
            failure
                .user_message("Ollama", "localhost:11434", "")
                .contains("Is the server running?")
        );

        let reset = std::io::Error::new(
            std::io::ErrorKind::ConnectionReset,
            "connection reset by peer",
        );
        assert!(Failure::from_transport(&reset, false, false).is_transient());

        let timeout = std::io::Error::other("operation timed out");
        assert_eq!(
            Failure::from_transport(&timeout, true, false).kind,
            FailureKind::Timeout
        );

        let tls = std::io::Error::other("invalid peer certificate: UnknownIssuer");
        assert_eq!(
            Failure::from_transport(&tls, false, true).kind,
            FailureKind::Tls
        );

        let dns = std::io::Error::other("dns error: failed to lookup address information");
        assert_eq!(
            Failure::from_transport(&dns, false, true).kind,
            FailureKind::Dns
        );
    }

    #[test]
    fn messages_name_the_provider_and_what_to_do() {
        let auth = http(401, r#"{"error":{"message":"Invalid token"}}"#);
        let text = auth.user_message("OpenRouter", "openrouter.ai", "x");
        assert!(
            text.contains("OpenRouter")
                && text.contains("API key")
                && text.contains("Invalid token"),
            "{text}"
        );
        let not_found = http(404, "Not Found");
        assert!(
            not_found
                .user_message("LM Studio", "localhost:1234", "")
                .contains("/v1")
        );
        let model = http(404, r#"{"error":{"message":"model not found"}}"#);
        assert!(
            model
                .user_message("Groq", "api.groq.com", "llama-x")
                .contains("\"llama-x\"")
        );
    }

    #[test]
    fn durations_and_retry_headers_read_naturally() {
        assert_eq!(human_duration(Duration::from_secs(1)), "1 second");
        assert_eq!(human_duration(Duration::from_secs(45)), "45 seconds");
        assert_eq!(human_duration(Duration::from_secs(120)), "2 minutes");
        assert_eq!(human_duration(Duration::from_secs(3 * 3600)), "3 hours");
        assert_eq!(parse_retry_after(" 12 "), Some(Duration::from_secs(12)));
        assert_eq!(parse_retry_after("1.5"), Some(Duration::from_millis(1500)));
        assert_eq!(parse_retry_after("Wed, 21 Oct 2026 07:28:00 GMT"), None);
        assert_eq!(parse_retry_after("-3"), None);
    }

    #[test]
    fn clipping_counts_characters_not_bytes() {
        assert_eq!(clip("héllo", 10), "héllo");
        assert_eq!(clip("héllo wörld", 6), "héllo…");
    }
}
