// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! HTTP plumbing: one TLS configuration, the HTTP clients built on it, and the
//! transport that `async-openai` sends its requests through.
//!
//! # TLS
//!
//! Every connection uses rustls with the `ring` crypto provider. Certificates
//! are checked against the operating system's trust store where a library can
//! reach it without help (so that corporate and self-signed authorities work),
//! and against the bundled web-PKI roots on Android and wherever the system
//! store is unavailable. No other TLS stack is linked.
//!
//! # Two reqwest versions
//!
//! `async-openai` builds on reqwest 0.13 and `ollama-rs` on reqwest 0.12. Both
//! clients are constructed here from the same rustls configuration, with the
//! same timeouts and the same process-wide headers.

use std::{
    collections::BTreeMap,
    future::Future,
    pin::Pin,
    sync::{Arc, OnceLock},
    task::{Context, Poll},
    time::Duration,
};

use async_openai::{error::OpenAIError, middleware::HttpRequestFactory};
use quark_protocol::{Error, Result};
use reqwest::header::{HeaderMap, HeaderName, HeaderValue, RETRY_AFTER};

use crate::error::{Failure, FailureKind, HttpFailure, parse_retry_after};

/// How long establishing a connection may take.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(20);
/// How long a response may stay silent before it counts as stalled. Reasoning
/// models and cold local models can take minutes before the first token.
const READ_TIMEOUT: Duration = Duration::from_secs(600);
/// How much of an error response body is kept.
const MAX_ERROR_BODY: usize = 64 * 1024;

/// The rustls client configuration shared by every HTTP client of the crate.
pub(crate) fn tls_config() -> rustls::ClientConfig {
    static CONFIG: OnceLock<rustls::ClientConfig> = OnceLock::new();
    CONFIG.get_or_init(build_tls_config).clone()
}

fn build_tls_config() -> rustls::ClientConfig {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut config = platform_tls_config(provider.clone()).unwrap_or_else(|| {
        let roots = rustls::RootCertStore {
            roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
        };
        builder(provider)
            .with_root_certificates(roots)
            .with_no_client_auth()
    });
    // Both reqwest versions are built without HTTP/2.
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    config
}

fn builder(
    provider: Arc<rustls::crypto::CryptoProvider>,
) -> rustls::ConfigBuilder<rustls::ClientConfig, rustls::WantsVerifier> {
    rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        // The ring provider supports the default protocol versions; this
        // cannot fail for a provider that is compiled in.
        .expect("the ring provider supports TLS 1.2 and 1.3")
}

/// A configuration that verifies against the operating system's trust store,
/// or `None` when that store cannot be used.
#[cfg(not(target_os = "android"))]
fn platform_tls_config(
    provider: Arc<rustls::crypto::CryptoProvider>,
) -> Option<rustls::ClientConfig> {
    use rustls_platform_verifier::BuilderVerifierExt;
    match builder(provider).with_platform_verifier() {
        Ok(builder) => Some(builder.with_no_client_auth()),
        Err(error) => {
            log::warn!(
                "The system certificate store is unavailable ({error}); using the bundled roots"
            );
            None
        }
    }
}

/// On Android the platform verifier needs the application's JNI context,
/// which only the application can provide; the bundled roots need nothing.
#[cfg(target_os = "android")]
fn platform_tls_config(
    _provider: Arc<rustls::crypto::CryptoProvider>,
) -> Option<rustls::ClientConfig> {
    None
}

/// Turn a name/value map into HTTP headers, rejecting anything that cannot be
/// sent. `what` names the map in the error message.
pub(crate) fn header_map(headers: &BTreeMap<String, String>, what: &str) -> Result<HeaderMap> {
    let mut map = HeaderMap::with_capacity(headers.len());
    for (name, value) in headers {
        let header_name = HeaderName::from_bytes(name.trim().as_bytes()).map_err(|_| {
            Error::invalid(format!(
                "\"{name}\" is not a valid HTTP header name ({what})."
            ))
        })?;
        let header_value = HeaderValue::from_str(value.trim()).map_err(|_| {
            Error::invalid(format!(
                "The value of the header \"{name}\" contains characters that cannot be sent ({what})."
            ))
        })?;
        map.insert(header_name, header_value);
    }
    Ok(map)
}

/// The HTTP clients of the crate.
///
/// Requests to this machine bypass any configured proxy: a proxy cannot reach
/// `localhost`, and a local model server is the most common provider of all.
#[derive(Clone)]
pub(crate) struct HttpClients {
    remote: reqwest::Client,
    local: reqwest::Client,
    ollama_remote: reqwest012::Client,
    ollama_local: reqwest012::Client,
    mcp_remote: reqwest::Client,
    mcp_local: reqwest::Client,
}

/// Redirects an MCP server may send its client along: at most this many.
const MAX_MCP_REDIRECTS: usize = 10;

/// The redirects followed when talking to an MCP server: only 307 and 308
/// (which keep the method and the body, so the message arrives whole) and
/// only to the same origin (anything else would hand the session and the
/// user's headers, which may hold a token, to another host).
fn mcp_redirects() -> reqwest::redirect::Policy {
    reqwest::redirect::Policy::custom(|attempt| {
        let keeps_body = matches!(
            attempt.status(),
            reqwest::StatusCode::TEMPORARY_REDIRECT | reqwest::StatusCode::PERMANENT_REDIRECT
        );
        let same_origin = attempt
            .previous()
            .first()
            .is_some_and(|original| original.origin() == attempt.url().origin());
        if !keeps_body || !same_origin {
            attempt.stop()
        } else if attempt.previous().len() > MAX_MCP_REDIRECTS {
            attempt.error("the server redirected too many times")
        } else {
            attempt.follow()
        }
    })
}

impl HttpClients {
    /// Build the clients. `default_headers` are sent with every request; they
    /// come from [`crate::AiOptions::default_headers`] and were validated there.
    pub(crate) fn new(default_headers: &HeaderMap) -> Self {
        let build = |local: bool| {
            let mut builder = reqwest::Client::builder()
                .tls_backend_preconfigured(tls_config())
                .default_headers(default_headers.clone())
                .connect_timeout(CONNECT_TIMEOUT)
                .read_timeout(READ_TIMEOUT);
            if local {
                builder = builder.no_proxy();
            }
            // Building fails only for an unusable TLS backend, and the one
            // passed in is a `rustls::ClientConfig` of reqwest's own version.
            builder
                .build()
                .expect("the HTTP client configuration is valid")
        };
        let build_ollama = |local: bool| {
            // Header types of reqwest 0.12 and 0.13 are the same `http` types.
            let mut builder = reqwest012::Client::builder()
                .use_preconfigured_tls(tls_config())
                .default_headers(default_headers.clone())
                .connect_timeout(CONNECT_TIMEOUT)
                .read_timeout(READ_TIMEOUT);
            if local {
                builder = builder.no_proxy();
            }
            builder
                .build()
                .expect("the HTTP client configuration is valid")
        };
        let build_mcp = |local: bool| {
            // No read timeout: a server may keep an event stream open for as
            // long as it has nothing to say. Idle connections are not kept,
            // as the SDK's own client has it: reusing one whose last response
            // was not read to its end stalls the next request.
            let mut builder = reqwest::Client::builder()
                .tls_backend_preconfigured(tls_config())
                .default_headers(default_headers.clone())
                .connect_timeout(CONNECT_TIMEOUT)
                .pool_max_idle_per_host(0)
                .redirect(mcp_redirects());
            if local {
                builder = builder.no_proxy();
            }
            builder
                .build()
                .expect("the HTTP client configuration is valid")
        };
        Self {
            remote: build(false),
            local: build(true),
            ollama_remote: build_ollama(false),
            ollama_local: build_ollama(true),
            mcp_remote: build_mcp(false),
            mcp_local: build_mcp(true),
        }
    }

    /// The client for talking to the MCP server at `url`.
    pub(crate) fn mcp_for_url(&self, url: &str) -> reqwest::Client {
        if is_loopback(url) {
            self.mcp_local.clone()
        } else {
            self.mcp_remote.clone()
        }
    }

    /// The client for requests to `url`.
    pub(crate) fn for_url(&self, url: &str) -> &reqwest::Client {
        if is_loopback(url) {
            &self.local
        } else {
            &self.remote
        }
    }

    /// The reqwest 0.12 client that `ollama-rs` uses for `url`.
    pub(crate) fn ollama_for_url(&self, url: &str) -> &reqwest012::Client {
        if is_loopback(url) {
            &self.ollama_local
        } else {
            &self.ollama_remote
        }
    }
}

/// True when `url` points at this machine.
pub(crate) fn is_loopback(url: &str) -> bool {
    let Ok(url) = url::Url::parse(url) else {
        return false;
    };
    match url.host() {
        Some(url::Host::Domain(domain)) => {
            let domain = domain.trim_end_matches('.').to_ascii_lowercase();
            domain == "localhost" || domain.ends_with(".localhost")
        }
        Some(url::Host::Ipv4(address)) => address.is_loopback() || address.is_unspecified(),
        Some(url::Host::Ipv6(address)) => address.is_loopback() || address.is_unspecified(),
        None => false,
    }
}

/// `host[:port]` of a URL for messages; the input itself when it is not a URL.
pub(crate) fn host_of(url: &str) -> String {
    match url::Url::parse(url) {
        Ok(parsed) => match (parsed.host_str(), parsed.port()) {
            (Some(host), Some(port)) => format!("{host}:{port}"),
            (Some(host), None) => host.to_owned(),
            _ => url.to_owned(),
        },
        Err(_) => url.to_owned(),
    }
}

/// The tower service `async-openai` executes requests with.
///
/// The library's own executor retries on its own schedule and, for responses
/// it cannot parse as an OpenAI error object, forgets the HTTP status and the
/// headers. This one sends each request exactly once and turns every
/// non-success response into an [`HttpFailure`] that keeps status,
/// `Retry-After` and body, so that retrying and explaining stay in one place
/// (the agent loop) and work for servers that are only roughly compatible.
#[derive(Clone)]
pub(crate) struct Transport {
    client: reqwest::Client,
}

impl Transport {
    pub(crate) fn new(client: reqwest::Client) -> Self {
        Self { client }
    }
}

impl tower::Service<HttpRequestFactory> for Transport {
    type Response = reqwest::Response;
    type Error = OpenAIError;
    type Future = Pin<Box<dyn Future<Output = Result<reqwest::Response, OpenAIError>> + Send>>;

    fn poll_ready(&mut self, _cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, factory: HttpRequestFactory) -> Self::Future {
        let client = self.client.clone();
        Box::pin(async move {
            let request = factory.build().await?;
            let response = client
                .execute(request)
                .await
                .map_err(OpenAIError::Reqwest)?;
            if response.status().is_success() {
                return Ok(response);
            }
            Err(OpenAIError::Boxed(Box::new(read_failure(response).await)))
        })
    }
}

/// Capture what matters of an error response.
pub(crate) async fn read_failure(mut response: reqwest::Response) -> HttpFailure {
    let status = response.status().as_u16();
    let retry_after = retry_after(response.headers());
    let mut body: Vec<u8> = Vec::new();
    while body.len() < MAX_ERROR_BODY {
        match response.chunk().await {
            Ok(Some(chunk)) => body.extend_from_slice(&chunk),
            Ok(None) | Err(_) => break,
        }
    }
    body.truncate(MAX_ERROR_BODY);
    HttpFailure {
        status,
        retry_after,
        body: String::from_utf8_lossy(&body).into_owned(),
    }
}

/// How long the server asks us to wait: `Retry-After`, or the reset time of
/// OpenAI-style rate-limit headers.
fn retry_after(headers: &HeaderMap) -> Option<Duration> {
    let text = |name: &str| headers.get(name).and_then(|value| value.to_str().ok());
    headers
        .get(RETRY_AFTER)
        .and_then(|value| value.to_str().ok())
        .and_then(parse_retry_after)
        .or_else(|| {
            text("retry-after-ms")
                .and_then(|value| value.trim().parse::<u64>().ok())
                .map(Duration::from_millis)
        })
        .or_else(|| text("x-ratelimit-reset-requests").and_then(parse_reset))
        .or_else(|| text("x-ratelimit-reset-tokens").and_then(parse_reset))
}

/// Parse durations such as `1s`, `6m0s`, `250ms` or `1h2m3.5s`.
fn parse_reset(value: &str) -> Option<Duration> {
    let value = value.trim();
    if value.is_empty() {
        return None;
    }
    let mut total = 0.0_f64;
    let mut number = String::new();
    let mut chars = value.chars().peekable();
    while let Some(c) = chars.next() {
        if c.is_ascii_digit() || c == '.' {
            number.push(c);
            continue;
        }
        let amount: f64 = number.parse().ok()?;
        number.clear();
        let factor = match c {
            'h' => 3600.0,
            'm' if chars.peek() == Some(&'s') => {
                chars.next();
                0.001
            }
            'm' => 60.0,
            's' => 1.0,
            _ => return None,
        };
        total += amount * factor;
    }
    if !number.is_empty() {
        // A bare number is seconds.
        total += number.parse::<f64>().ok()?;
    }
    (total.is_finite() && total >= 0.0).then(|| Duration::from_millis((total * 1000.0) as u64))
}

/// Convert an `async-openai` error into a classified [`Failure`].
pub(crate) fn failure_from_openai(error: OpenAIError) -> Failure {
    match error {
        OpenAIError::Boxed(inner) => match inner.downcast::<HttpFailure>() {
            Ok(http) => Failure::from_http(http.status, http.retry_after, &http.body),
            Err(other) => match other.downcast::<Failure>() {
                Ok(failure) => *failure,
                Err(other) => Failure::new(FailureKind::Other, other.to_string()),
            },
        },
        OpenAIError::Reqwest(error) => failure_from_reqwest(&error),
        OpenAIError::ApiError(response) => Failure::from_http(
            response.status_code.as_u16(),
            None,
            &serde_json::json!({ "error": response.api_error }).to_string(),
        ),
        OpenAIError::JSONDeserialize(error, content) => Failure::protocol(format!(
            "{error} in {}",
            crate::error::clip(content.trim(), 200)
        )),
        OpenAIError::StreamError(error) => {
            let text = error.to_string();
            // The event-stream parser wraps transport errors in its own type
            // and keeps only their text.
            Failure::from_transport(&std::io::Error::other(text), false, false)
        }
        OpenAIError::InvalidArgument(message) => Failure::new(FailureKind::Other, message),
        other => Failure::new(FailureKind::Other, other.to_string()),
    }
}

/// Classify a reqwest 0.13 error.
pub(crate) fn failure_from_reqwest(error: &reqwest::Error) -> Failure {
    Failure::from_transport(error, error.is_timeout(), error.is_connect())
}

/// Classify a reqwest 0.12 error (from `ollama-rs`).
pub(crate) fn failure_from_reqwest012(error: &reqwest012::Error) -> Failure {
    Failure::from_transport(error, error.is_timeout(), error.is_connect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loopback_addresses_are_recognised() {
        for url in [
            "http://localhost:11434",
            "http://LOCALHOST/v1",
            "http://127.0.0.1:1234/v1",
            "http://127.8.9.1/",
            "http://[::1]:8080/v1",
            "http://0.0.0.0:8000",
            "http://app.localhost:3000",
        ] {
            assert!(is_loopback(url), "{url}");
        }
        for url in [
            "https://api.openai.com/v1",
            "http://192.168.1.10:11434",
            "not a url",
            "http://localhost.example.com",
        ] {
            assert!(!is_loopback(url), "{url}");
        }
    }

    #[test]
    fn hosts_are_extracted_for_messages() {
        assert_eq!(host_of("https://api.moonshot.ai/v1"), "api.moonshot.ai");
        assert_eq!(host_of("http://localhost:11434"), "localhost:11434");
        assert_eq!(host_of("nonsense"), "nonsense");
    }

    #[test]
    fn header_maps_are_validated() {
        let mut headers = BTreeMap::new();
        headers.insert("X-Title".to_owned(), " Quark ".to_owned());
        let map = header_map(&headers, "provider headers").unwrap();
        assert_eq!(map.get("x-title").unwrap(), "Quark");

        headers.insert("Bad Name".to_owned(), "x".to_owned());
        let error = header_map(&headers, "provider headers").unwrap_err();
        assert!(error.message.contains("Bad Name"), "{}", error.message);

        let mut headers = BTreeMap::new();
        headers.insert("X-Key".to_owned(), "line\nbreak".to_owned());
        assert!(header_map(&headers, "provider headers").is_err());
    }

    #[test]
    fn rate_limit_reset_durations_are_parsed() {
        assert_eq!(parse_reset("1s"), Some(Duration::from_secs(1)));
        assert_eq!(parse_reset("6m0s"), Some(Duration::from_secs(360)));
        assert_eq!(parse_reset("250ms"), Some(Duration::from_millis(250)));
        assert_eq!(
            parse_reset("1h2m3.5s"),
            Some(Duration::from_millis(3_723_500))
        );
        assert_eq!(parse_reset("12"), Some(Duration::from_secs(12)));
        assert_eq!(parse_reset("soon"), None);
        assert_eq!(parse_reset(""), None);
    }

    #[test]
    fn retry_after_prefers_the_standard_header() {
        let mut headers = HeaderMap::new();
        headers.insert("x-ratelimit-reset-requests", "2m".parse().unwrap());
        assert_eq!(retry_after(&headers), Some(Duration::from_secs(120)));
        headers.insert("retry-after-ms", "1500".parse().unwrap());
        assert_eq!(retry_after(&headers), Some(Duration::from_millis(1500)));
        headers.insert(RETRY_AFTER, "3".parse().unwrap());
        assert_eq!(retry_after(&headers), Some(Duration::from_secs(3)));
    }

    #[test]
    fn the_tls_configuration_uses_ring_and_http_1() {
        let config = tls_config();
        assert_eq!(config.alpn_protocols, vec![b"http/1.1".to_vec()]);
        assert!(config.crypto_provider().cipher_suites.len() >= 3);
    }

    #[test]
    fn clients_are_built_for_both_reqwest_versions() {
        let clients = HttpClients::new(&HeaderMap::new());
        // Selecting by URL must not panic for anything a user can type.
        let _ = clients.for_url("http://localhost:1234/v1");
        let _ = clients.for_url("https://api.openai.com/v1");
        let _ = clients.ollama_for_url("not a url");
    }

    #[test]
    fn library_errors_keep_their_http_status() {
        let boxed = OpenAIError::Boxed(Box::new(HttpFailure {
            status: 429,
            retry_after: Some(Duration::from_secs(2)),
            body: r#"{"detail":"Too many requests"}"#.into(),
        }));
        let failure = failure_from_openai(boxed);
        assert_eq!(failure.kind, FailureKind::RateLimit);
        assert_eq!(failure.status, Some(429));
        assert_eq!(failure.retry_after, Some(Duration::from_secs(2)));
        assert_eq!(failure.detail, "Too many requests");
    }
}
