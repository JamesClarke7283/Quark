// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! One connection to an MCP server, made with the protocol's official Rust
//! SDK (`rmcp`): starting the program or reaching the address, the opening
//! handshake, and what a tool call's result looks like to a model.

use std::{
    collections::{HashMap, VecDeque},
    process::Stdio,
    sync::Arc,
    time::Duration,
};

use parking_lot::Mutex;
use reqwest::header::{HeaderName, HeaderValue};
use rmcp::{
    ClientHandler, ClientLifecycleMode, ClientServiceExt, RoleClient, ServiceError,
    model::{
        CallToolRequestParams, CallToolResult, ClientCapabilities, ClientConfig, ContentBlock,
        Implementation, ProtocolVersion, ResourceContents, Tool,
    },
    service::{ClientInitializeError, NotificationContext, RunningService},
    transport::{
        StreamableHttpClientTransport, TokioChildProcess,
        streamable_http_client::StreamableHttpClientTransportConfig,
    },
};
use tokio::io::{AsyncBufReadExt, AsyncRead, BufReader};

use super::config::{Launch, WORKSPACE_VAR};
use crate::{error::clip, net::HttpClients, tools::output::strip_terminal_codes};

/// Lines of a server's standard error that are kept.
const LOG_LINES: usize = 60;
/// The most of one such line that is kept.
const LOG_LINE_CHARS: usize = 600;
/// Headers the protocol sets itself; a definition cannot give them.
const RESERVED_HEADERS: [&str; 4] = ["accept", "mcp-session-id", "last-event-id", "content-type"];

/// A connection that is up.
pub(crate) type Service = RunningService<RoleClient, Handler>;

/// The last lines a server wrote to its standard error: where it says why it
/// would not start.
#[derive(Debug, Clone, Default)]
pub(crate) struct Log(Arc<Mutex<VecDeque<String>>>);

impl Log {
    pub(crate) fn push(&self, line: &str) {
        let line = strip_terminal_codes(line);
        let line = line.trim_end();
        if line.is_empty() {
            return;
        }
        let mut lines = self.0.lock();
        if lines.len() == LOG_LINES {
            lines.pop_front();
        }
        lines.push_back(clip(line, LOG_LINE_CHARS));
    }

    pub(crate) fn text(&self) -> String {
        self.0.lock().iter().cloned().collect::<Vec<_>>().join("\n")
    }

    /// Keep what `stream` produces until it ends.
    async fn follow(self, stream: impl AsyncRead + Unpin) {
        let mut lines = BufReader::new(stream).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            self.push(&line);
        }
    }
}

/// Quark's side of a connection.
#[derive(Clone)]
pub(crate) struct Handler {
    /// Called when the server says its tools changed.
    pub tools_changed: Arc<dyn Fn() + Send + Sync>,
}

impl ClientHandler for Handler {
    fn get_info(&self) -> ClientConfig {
        // The version named here opens the older handshake; the newer one
        // names its versions when it is asked for (see `connect`).
        ClientConfig::new(
            ClientCapabilities::default(),
            Implementation::new("quark", env!("CARGO_PKG_VERSION")).with_title("Quark"),
        )
        .with_protocol_version(ProtocolVersion::LATEST_WITH_INITIALIZE)
    }

    fn on_tool_list_changed(
        &self,
        _context: NotificationContext<RoleClient>,
    ) -> impl Future<Output = ()> + Send + '_ {
        (self.tools_changed)();
        std::future::ready(())
    }
}

/// Why a connection could not be made.
enum Failure {
    /// The program could not be started or the address is unusable: trying
    /// again changes nothing.
    Setup(String),
    /// The server was reached and the handshake failed.
    Handshake(Box<ClientInitializeError>),
}

/// What to tell the user when a program cannot be found.
fn missing_program(command: &str) -> String {
    let name = std::path::Path::new(command)
        .file_stem()
        .map(|stem| stem.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    let hint = match name.as_str() {
        "npx" | "npm" | "node" => "It comes with Node.js: install that from https://nodejs.org.",
        "bunx" | "bun" => "It comes with Bun: install that from https://bun.sh.",
        "uvx" | "uv" => "It comes with uv: install that from https://docs.astral.sh/uv.",
        "python" | "python3" | "pipx" => "Install Python from https://www.python.org.",
        "docker" => "Install Docker and make sure it is running.",
        "deno" => "Install Deno from https://deno.com.",
        _ => "Install it, or give the full path of the program as \"command\".",
    };
    format!("The program `{command}` was not found. {hint}")
}

fn spawn(launch: &Launch, log: &Log) -> Result<TokioChildProcess, String> {
    let Launch::Stdio {
        command,
        args,
        env,
        cwd,
    } = launch
    else {
        return Err("This server is not a program.".to_owned());
    };
    let mut process = quark_proc::tokio_command(command);
    process.args(args).envs(env);
    if let Some(cwd) = cwd {
        if !cwd.is_dir() {
            return Err(format!(
                "The folder to start it in, {}, does not exist.",
                cwd.display()
            ));
        }
        process.current_dir(cwd);
        if !env.contains_key(WORKSPACE_VAR) {
            process.env(WORKSPACE_VAR, cwd);
        }
    }
    // Its own process group, so that stopping the server also stops what it
    // started: `npx` is a shell script that runs `node`.
    #[cfg(unix)]
    let process = {
        let mut wrapped = process_wrap::tokio::CommandWrap::from(process);
        wrapped.wrap(process_wrap::tokio::ProcessGroup::leader());
        wrapped
    };
    let (transport, stderr) = TokioChildProcess::builder(process)
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| match error.kind() {
            std::io::ErrorKind::NotFound => missing_program(command),
            std::io::ErrorKind::PermissionDenied => {
                format!("Quark is not allowed to run `{command}`: {error}.")
            }
            _ => format!("The program `{command}` could not be started: {error}."),
        })?;
    if let Some(stderr) = stderr {
        tokio::spawn(log.clone().follow(stderr));
    }
    Ok(transport)
}

fn http_transport(
    http: &HttpClients,
    launch: &Launch,
) -> Result<StreamableHttpClientTransport<reqwest::Client>, String> {
    let Launch::Http { url, headers } = launch else {
        return Err("This server is not reached over the network.".to_owned());
    };
    let mut custom = HashMap::with_capacity(headers.len());
    for (name, value) in headers {
        if RESERVED_HEADERS
            .iter()
            .any(|reserved| name.trim().eq_ignore_ascii_case(reserved))
        {
            return Err(format!(
                "The header \"{name}\" is set by the protocol itself and cannot be given in \
                 \"headers\"."
            ));
        }
        let header = HeaderName::from_bytes(name.trim().as_bytes())
            .map_err(|_| format!("\"{name}\" is not a valid HTTP header name."))?;
        let value = HeaderValue::from_str(value.trim()).map_err(|_| {
            format!("The value of the header \"{name}\" contains characters that cannot be sent.")
        })?;
        custom.insert(header, value);
    }
    let config = StreamableHttpClientTransportConfig::with_uri(url.as_str()).custom_headers(custom);
    Ok(StreamableHttpClientTransport::with_client(
        http.mcp_for_url(url),
        config,
    ))
}

async fn attempt(
    http: &HttpClients,
    launch: &Launch,
    handler: Handler,
    log: &Log,
    lifecycle: ClientLifecycleMode,
) -> Result<Service, Failure> {
    match launch {
        Launch::Stdio { .. } => {
            let transport = spawn(launch, log).map_err(Failure::Setup)?;
            handler
                .serve_with_lifecycle(transport, lifecycle)
                .await
                .map_err(|error| Failure::Handshake(Box::new(error)))
        }
        Launch::Http { .. } => {
            let transport = http_transport(http, launch).map_err(Failure::Setup)?;
            handler
                .serve_with_lifecycle(transport, lifecycle)
                .await
                .map_err(|error| Failure::Handshake(Box::new(error)))
        }
    }
}

/// Every message of an error and of what caused it.
fn chain(error: &(dyn std::error::Error + 'static)) -> String {
    let mut text = error.to_string();
    let mut source = error.source();
    while let Some(cause) = source {
        let cause_text = cause.to_string();
        if !text.contains(&cause_text) {
            text.push_str(": ");
            text.push_str(&cause_text);
        }
        source = cause.source();
    }
    text
}

/// A failed handshake in words the user can act on.
fn describe(error: &ClientInitializeError, launch: &Launch) -> String {
    let program = matches!(launch, Launch::Stdio { .. });
    if error.is_authorization_required() {
        return "The server wants you to sign in, which Quark cannot do for MCP servers yet. If \
                the service gives out access tokens, put one in \"headers\", for example \
                {\"Authorization\": \"Bearer ${TOKEN}\"}."
            .to_owned();
    }
    match error {
        ClientInitializeError::ConnectionClosed(_) if program => {
            "The program stopped before it had introduced itself as an MCP server.".to_owned()
        }
        ClientInitializeError::ConnectionClosed(_) => {
            "The server closed the connection before it had introduced itself.".to_owned()
        }
        ClientInitializeError::JsonRpcError(data) => {
            format!("The server refused the connection: {}", data.message)
        }
        ClientInitializeError::NoCompatibleProtocolVersion {
            server_supported, ..
        } => format!(
            "The server speaks versions of the protocol that Quark does not ({}).",
            server_supported
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(", ")
        ),
        ClientInitializeError::LegacyFallbackFailed { fallback, .. } => describe(fallback, launch),
        ClientInitializeError::TransportError { error, .. } if program => format!(
            "The program did not answer as an MCP server: {}.",
            chain(error.error.as_ref())
        ),
        ClientInitializeError::TransportError { error, .. } => format!(
            "The server could not be reached: {}.",
            chain(error.error.as_ref())
        ),
        other => format!("The connection could not be set up: {other}."),
    }
}

/// Start the program or reach the address, and shake hands.
///
/// The handshake of the current protocol (`server/discover`) is tried first.
/// A server from before it existed normally answers that with an error and
/// the SDK then falls back by itself, on the same connection, to the older
/// handshake (`initialize`). Some older servers stop instead; they get the
/// handshake they know on a fresh connection.
pub(crate) async fn connect(
    http: &HttpClients,
    launch: &Launch,
    handler: Handler,
    log: &Log,
) -> Result<Service, String> {
    let current = ClientLifecycleMode::Auto {
        preferred_versions: vec![ProtocolVersion::V_2026_07_28],
        legacy_version: Some(ProtocolVersion::LATEST_WITH_INITIALIZE),
    };
    let first = match attempt(http, launch, handler.clone(), log, current).await {
        Ok(service) => return Ok(service),
        Err(Failure::Setup(problem)) => return Err(problem),
        Err(Failure::Handshake(error)) if error.is_authorization_required() => {
            return Err(describe(&error, launch));
        }
        Err(Failure::Handshake(error)) => error,
    };
    log::debug!("an MCP handshake failed, trying the older one: {first}");
    match attempt(http, launch, handler, log, ClientLifecycleMode::Initialize).await {
        Ok(service) => Ok(service),
        Err(Failure::Setup(problem)) => Err(problem),
        Err(Failure::Handshake(error)) => Err(describe(&error, launch)),
    }
}

/// The tools the server offers.
pub(crate) async fn tools(service: &Service) -> Result<Vec<Tool>, String> {
    service
        .list_all_tools()
        .await
        .map_err(|error| format!("The server could not list its tools: {}", failure(&error)))
}

/// Call a tool and wait for what it returns.
pub(crate) async fn call(
    service: &Service,
    tool: &str,
    arguments: serde_json::Map<String, serde_json::Value>,
    limit: Duration,
) -> Result<CallToolResult, String> {
    let params = CallToolRequestParams::new(tool.to_owned()).with_arguments(arguments);
    match tokio::time::timeout(limit, service.call_tool(params)).await {
        Ok(Ok(result)) => Ok(result),
        Ok(Err(error)) => Err(failure(&error)),
        Err(_) => Err(format!(
            "The tool did not answer within {} seconds.",
            limit.as_secs()
        )),
    }
}

/// A failed request in words.
pub(crate) fn failure(error: &ServiceError) -> String {
    match error {
        ServiceError::McpError(data) => format!("{} (error {})", data.message, data.code.0),
        ServiceError::TransportClosed => "the connection to the server is gone.".to_owned(),
        ServiceError::TransportSend(error) => {
            format!(
                "the request could not be sent: {}.",
                chain(error.error.as_ref())
            )
        }
        ServiceError::UnexpectedResponse | ServiceError::InputRequiredRoundsExceeded { .. } => {
            "the server answered with something Quark cannot handle: a question for the user \
             or a task that runs in the background."
                .to_owned()
        }
        other => format!("{other}."),
    }
}

/// What a tool returned, as text for the model, and whether the tool said it
/// failed. Pictures and sound cannot be passed on and are only mentioned.
pub(crate) fn render(result: &CallToolResult) -> (String, bool) {
    let mut pieces: Vec<String> = Vec::new();
    for block in &result.content {
        pieces.push(match block {
            ContentBlock::Text(text) => text.text.clone(),
            ContentBlock::Image(image) => {
                format!(
                    "(An image, {}, which cannot be shown here.)",
                    image.mime_type
                )
            }
            ContentBlock::Audio(audio) => {
                format!(
                    "(A sound, {}, which cannot be played here.)",
                    audio.mime_type
                )
            }
            ContentBlock::Resource(embedded) => match &embedded.resource {
                ResourceContents::TextResourceContents { uri, text, .. } => {
                    format!("Resource {uri}:\n{text}")
                }
                ResourceContents::BlobResourceContents { uri, mime_type, .. } => format!(
                    "(A binary resource, {uri}{}.)",
                    mime_type
                        .as_deref()
                        .map(|mime| format!(", {mime}"))
                        .unwrap_or_default()
                ),
                // The SDK may learn kinds of content that Quark does not
                // know yet.
                _ => "(A resource of a kind Quark does not know.)".to_owned(),
            },
            ContentBlock::ResourceLink(link) => format!("Resource: {} ({})", link.uri, link.name),
            _ => "(Content of a kind Quark does not know.)".to_owned(),
        });
    }
    pieces.retain(|piece| !piece.trim().is_empty());
    // Structured results come with their text form; when a server leaves
    // that out, the structure itself is the answer.
    if pieces.is_empty()
        && let Some(structured) = &result.structured_content
    {
        pieces.push(serde_json::to_string_pretty(structured).unwrap_or_default());
    }
    let failed = result.is_error.unwrap_or(false);
    if pieces.is_empty() {
        pieces.push(if failed {
            "The tool failed without saying why.".to_owned()
        } else {
            "The tool finished and returned nothing.".to_owned()
        });
    }
    (pieces.join("\n\n"), failed)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn result(value: serde_json::Value) -> CallToolResult {
        serde_json::from_value(value).unwrap()
    }

    #[test]
    fn results_are_rendered_as_text() {
        let (text, failed) = render(&result(json!({
            "content": [
                { "type": "text", "text": "First." },
                { "type": "image", "data": "aGk=", "mimeType": "image/png" },
                { "type": "resource", "resource": { "uri": "file:///a.txt", "text": "inside" } },
                { "type": "resource_link", "uri": "file:///b.txt", "name": "b.txt" },
            ],
        })));
        assert!(!failed);
        assert_eq!(
            text,
            "First.\n\n(An image, image/png, which cannot be shown here.)\n\nResource \
             file:///a.txt:\ninside\n\nResource: file:///b.txt (b.txt)"
        );
        // A failure the tool reports is a failed call with its message.
        let (text, failed) = render(&result(json!({
            "content": [{ "type": "text", "text": "No such issue." }],
            "isError": true,
        })));
        assert!(failed);
        assert_eq!(text, "No such issue.");
        // Structure without text is shown as it is; nothing at all is said so.
        let (text, _) = render(&result(
            json!({ "content": [], "structuredContent": { "n": 3 } }),
        ));
        assert_eq!(text, "{\n  \"n\": 3\n}");
        assert_eq!(
            render(&result(json!({ "content": [] }))).0,
            "The tool finished and returned nothing."
        );
        assert_eq!(
            render(&result(json!({ "content": [], "isError": true }))),
            ("The tool failed without saying why.".to_owned(), true)
        );
    }

    #[test]
    fn the_log_keeps_the_last_lines() {
        let log = Log::default();
        log.push("");
        log.push("\u{1b}[31merror:\u{1b}[0m no API key  ");
        for index in 0..LOG_LINES + 5 {
            log.push(&format!("line {index}"));
        }
        let text = log.text();
        assert_eq!(text.lines().count(), LOG_LINES);
        assert!(text.starts_with("line 5\n") && text.ends_with(&format!("line {}", LOG_LINES + 4)));
        let fresh = Log::default();
        fresh.push("\u{1b}[31merror:\u{1b}[0m no API key  ");
        assert_eq!(fresh.text(), "error: no API key");
    }

    #[test]
    fn missing_programs_say_where_to_get_them() {
        assert!(missing_program("npx").contains("Node.js"));
        assert!(missing_program("/usr/local/bin/uvx").contains("uv"));
        assert!(missing_program("my-server").contains("full path"));
    }
}
