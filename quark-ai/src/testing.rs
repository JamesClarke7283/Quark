// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! Test support: a scriptable HTTP server, an event collector and a fake IDE.
//!
//! Nothing in the test suite touches the network. Every provider, the OAuth
//! issuer and every fetched page is played by [`MockServer`], a small HTTP/1.1
//! server on a loopback port whose replies are scripted per path. Unlike an
//! off-the-shelf mock it can send a response in pieces, pause between them and
//! leave a stream hanging, which the streaming and cancellation tests need.

use std::{
    collections::{BTreeMap, HashMap, VecDeque},
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use parking_lot::Mutex;
use quark_protocol::{
    Result,
    ai::{AiEvent, AiEventEnvelope},
    events::{AI_EVENT, EventSink},
};
use serde_json::Value;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::Notify,
    task::JoinHandle,
};

use crate::{BrowserAction, ToolHost};

/// One piece of a scripted response body.
#[derive(Debug, Clone)]
enum Part {
    Bytes(Vec<u8>),
    Pause(Duration),
    /// Keep the connection open and send nothing more.
    Hang,
}

/// A scripted HTTP response.
#[derive(Debug, Clone)]
pub(crate) struct Reply {
    status: u16,
    headers: Vec<(String, String)>,
    parts: Vec<Part>,
}

impl Reply {
    fn new(status: u16, content_type: &str, body: &[u8]) -> Self {
        Self {
            status,
            headers: vec![("content-type".into(), content_type.into())],
            parts: vec![Part::Bytes(body.to_vec())],
        }
    }

    /// A JSON response.
    pub(crate) fn json(status: u16, body: Value) -> Self {
        Self::new(status, "application/json", body.to_string().as_bytes())
    }

    /// A plain-text response.
    pub(crate) fn text(status: u16, body: &str) -> Self {
        Self::new(status, "text/plain; charset=utf-8", body.as_bytes())
    }

    /// An HTML response.
    pub(crate) fn html(status: u16, body: &str) -> Self {
        Self::new(status, "text/html; charset=utf-8", body.as_bytes())
    }

    /// A response with an arbitrary content type.
    pub(crate) fn bytes(status: u16, content_type: &str, body: &[u8]) -> Self {
        Self::new(status, content_type, body)
    }

    /// A server-sent-events stream delivered in one piece.
    pub(crate) fn sse(body: &str) -> Self {
        Self::new(200, "text/event-stream", body.as_bytes())
    }

    /// A newline-delimited JSON stream delivered in one piece.
    pub(crate) fn ndjson(lines: &[Value]) -> Self {
        let body: String = lines.iter().map(|line| format!("{line}\n")).collect();
        Self::new(200, "application/x-ndjson", body.as_bytes())
    }

    /// An empty stream of the given content type, to be filled with
    /// [`Reply::then`], [`Reply::pause`] and [`Reply::hang`].
    pub(crate) fn stream(content_type: &str) -> Self {
        Self {
            status: 200,
            headers: vec![("content-type".into(), content_type.into())],
            parts: Vec::new(),
        }
    }

    /// Add a header.
    pub(crate) fn header(mut self, name: &str, value: &str) -> Self {
        self.headers
            .push((name.to_ascii_lowercase(), value.to_owned()));
        self
    }

    /// Send `text` as the next piece of the body.
    pub(crate) fn then(mut self, text: &str) -> Self {
        self.parts.push(Part::Bytes(text.as_bytes().to_vec()));
        self
    }

    /// Wait before sending the next piece.
    pub(crate) fn pause(mut self, duration: Duration) -> Self {
        self.parts.push(Part::Pause(duration));
        self
    }

    /// Never finish the response.
    pub(crate) fn hang(mut self) -> Self {
        self.parts.push(Part::Hang);
        self
    }

    fn is_streamed(&self) -> bool {
        self.parts.len() != 1 || !matches!(self.parts[0], Part::Bytes(_))
    }
}

/// Server-sent events for `chunks`, terminated the way OpenAI terminates a
/// chat-completions stream.
pub(crate) fn sse(chunks: &[Value]) -> String {
    let mut body: String = chunks
        .iter()
        .map(|chunk| format!("data: {chunk}\n\n"))
        .collect();
    body.push_str("data: [DONE]\n\n");
    body
}

/// Server-sent events with an `event:` line each, as the Responses API sends
/// them. The event name is the object's `type`.
pub(crate) fn typed_sse(events: &[Value]) -> String {
    events
        .iter()
        .map(|event| {
            let name = event
                .get("type")
                .and_then(Value::as_str)
                .unwrap_or("message");
            format!("event: {name}\ndata: {event}\n\n")
        })
        .collect()
}

/// A request the server received.
#[derive(Debug, Clone)]
pub(crate) struct Recorded {
    pub method: String,
    pub path: String,
    pub query: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Recorded {
    /// The value of a header (case-insensitive name).
    pub(crate) fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(header, _)| header.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }

    /// The body as JSON; `null` when it is not JSON.
    pub(crate) fn json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap_or(Value::Null)
    }

    /// The body as text.
    pub(crate) fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }

    /// The body decoded as an HTML form.
    pub(crate) fn form(&self) -> BTreeMap<String, String> {
        url::form_urlencoded::parse(&self.body)
            .into_owned()
            .collect()
    }

    /// The query string decoded into pairs.
    pub(crate) fn query_pairs(&self) -> BTreeMap<String, String> {
        url::form_urlencoded::parse(self.query.as_bytes())
            .into_owned()
            .collect()
    }
}

/// Works out the reply to a request from the request itself.
type Responder = Arc<dyn Fn(&Recorded) -> Reply + Send + Sync>;

#[derive(Default)]
struct ServerState {
    queued: HashMap<String, VecDeque<Reply>>,
    responders: HashMap<String, Responder>,
    fallback: HashMap<String, Reply>,
    requests: Vec<Recorded>,
}

/// A scriptable HTTP server on a loopback port.
pub(crate) struct MockServer {
    address: SocketAddr,
    state: Arc<Mutex<ServerState>>,
    arrived: Arc<Notify>,
    task: JoinHandle<()>,
}

impl MockServer {
    pub(crate) async fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind a loopback port");
        let address = listener.local_addr().expect("local address");
        let state = Arc::new(Mutex::new(ServerState::default()));
        let arrived = Arc::new(Notify::new());
        let task = tokio::spawn({
            let state = state.clone();
            let arrived = arrived.clone();
            async move {
                while let Ok((socket, _)) = listener.accept().await {
                    tokio::spawn(serve(socket, state.clone(), arrived.clone()));
                }
            }
        });
        Self {
            address,
            state,
            arrived,
            task,
        }
    }

    /// `http://127.0.0.1:<port><path>`.
    pub(crate) fn url(&self, path: &str) -> String {
        format!("http://{}{path}", self.address)
    }

    /// Answer the next request to `path` with `reply`. Replies queue up.
    pub(crate) fn enqueue(&self, path: &str, reply: Reply) {
        self.state
            .lock()
            .queued
            .entry(path.to_owned())
            .or_default()
            .push_back(reply);
    }

    /// Answer every request to `path` that has no queued reply with `reply`.
    pub(crate) fn always(&self, path: &str, reply: Reply) {
        self.state.lock().fallback.insert(path.to_owned(), reply);
    }

    /// Let `responder` work out the reply to every request to `path` that
    /// has no queued reply: for protocols whose answers depend on what was
    /// asked.
    pub(crate) fn respond(
        &self,
        path: &str,
        responder: impl Fn(&Recorded) -> Reply + Send + Sync + 'static,
    ) {
        self.state
            .lock()
            .responders
            .insert(path.to_owned(), Arc::new(responder));
    }

    /// Every request received so far, in order.
    pub(crate) fn requests(&self) -> Vec<Recorded> {
        self.state.lock().requests.clone()
    }

    /// The requests received for `path`.
    pub(crate) fn requests_to(&self, path: &str) -> Vec<Recorded> {
        self.requests()
            .into_iter()
            .filter(|request| request.path == path)
            .collect()
    }

    /// Wait until `count` requests have arrived for `path`.
    pub(crate) async fn wait_for_requests(&self, path: &str, count: usize) -> Vec<Recorded> {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
        loop {
            let notified = self.arrived.notified();
            let requests = self.requests_to(path);
            if requests.len() >= count {
                return requests;
            }
            if tokio::time::timeout_at(deadline, notified).await.is_err() {
                panic!(
                    "only {} of {count} requests arrived for {path}",
                    requests.len()
                );
            }
        }
    }
}

impl Drop for MockServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn serve(mut socket: TcpStream, state: Arc<Mutex<ServerState>>, arrived: Arc<Notify>) {
    let Some(request) = read_request(&mut socket).await else {
        return;
    };
    let reply = {
        let mut state = state.lock();
        let responder = state.responders.get(&request.path).cloned();
        let reply = state
            .queued
            .get_mut(&request.path)
            .and_then(VecDeque::pop_front)
            .or_else(|| responder.map(|responder| responder(&request)))
            .or_else(|| state.fallback.get(&request.path).cloned())
            .unwrap_or_else(|| {
                Reply::json(
                    404,
                    serde_json::json!({ "error": { "message": format!("no reply scripted for {}", request.path) } }),
                )
            });
        state.requests.push(request);
        reply
    };
    arrived.notify_waiters();
    let _ = write_reply(&mut socket, reply).await;
}

async fn read_request(socket: &mut TcpStream) -> Option<Recorded> {
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 8192];
    let head_end = loop {
        if let Some(position) = buffer.windows(4).position(|window| window == b"\r\n\r\n") {
            break position + 4;
        }
        let read = socket.read(&mut chunk).await.ok()?;
        if read == 0 {
            return None;
        }
        buffer.extend_from_slice(&chunk[..read]);
    };
    let head = String::from_utf8_lossy(&buffer[..head_end]).into_owned();
    let mut lines = head.split("\r\n");
    let mut request_line = lines.next()?.split(' ');
    let method = request_line.next()?.to_owned();
    let target = request_line.next()?.to_owned();
    let headers: Vec<(String, String)> = lines
        .filter_map(|line| line.split_once(':'))
        .map(|(name, value)| (name.trim().to_ascii_lowercase(), value.trim().to_owned()))
        .collect();
    let length: usize = headers
        .iter()
        .find(|(name, _)| name == "content-length")
        .and_then(|(_, value)| value.parse().ok())
        .unwrap_or(0);
    let mut body = buffer[head_end..].to_vec();
    while body.len() < length {
        let read = socket.read(&mut chunk).await.ok()?;
        if read == 0 {
            break;
        }
        body.extend_from_slice(&chunk[..read]);
    }
    let (path, query) = match target.split_once('?') {
        Some((path, query)) => (path.to_owned(), query.to_owned()),
        None => (target, String::new()),
    };
    Some(Recorded {
        method,
        path,
        query,
        headers,
        body,
    })
}

async fn write_reply(socket: &mut TcpStream, reply: Reply) -> std::io::Result<()> {
    let reason = match reply.status {
        200 => "OK",
        302 => "Found",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        429 => "Too Many Requests",
        500 => "Internal Server Error",
        503 => "Service Unavailable",
        _ => "Status",
    };
    let mut head = format!(
        "HTTP/1.1 {} {reason}\r\nconnection: close\r\n",
        reply.status
    );
    for (name, value) in &reply.headers {
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    let streamed = reply.is_streamed();
    if !streamed && let Some(Part::Bytes(body)) = reply.parts.first() {
        head.push_str(&format!("content-length: {}\r\n", body.len()));
    }
    head.push_str("\r\n");
    socket.write_all(head.as_bytes()).await?;
    socket.flush().await?;
    // A streamed body has no length: it ends when the connection closes.
    for part in reply.parts {
        match part {
            Part::Bytes(bytes) => {
                socket.write_all(&bytes).await?;
                socket.flush().await?;
            }
            Part::Pause(duration) => tokio::time::sleep(duration).await,
            Part::Hang => {
                // Hold the connection until the client goes away.
                let mut sink = [0u8; 64];
                loop {
                    match socket.read(&mut sink).await {
                        Ok(0) | Err(_) => return Ok(()),
                        Ok(_) => {}
                    }
                }
            }
        }
    }
    socket.shutdown().await
}

/// Play an MCP server at `path` of `server`, speaking Streamable HTTP in its
/// plainest form: every message is answered with one JSON body. With
/// `current` it is a server of the 2026-07-28 protocol, which is asked what
/// it can do (`server/discover`) and needs no handshake; otherwise it is an
/// older one that knows only `initialize`. It offers three tools: `echo`,
/// `lookup` (which says it only reads) and `fail`. Returns the `tools/call`
/// requests it has received.
pub(crate) fn play_mcp(server: &MockServer, path: &str, current: bool) -> Arc<Mutex<Vec<Value>>> {
    use serde_json::json;
    let calls = Arc::new(Mutex::new(Vec::new()));
    let seen = calls.clone();
    server.respond(path, move |request| {
        // No event stream to listen on and no session to delete.
        if request.method != "POST" {
            return Reply::text(405, "");
        }
        let message = request.json();
        let id = message["id"].clone();
        let result = |result: Value| {
            Reply::json(200, json!({ "jsonrpc": "2.0", "id": id, "result": result }))
        };
        let unknown = || {
            Reply::json(
                200,
                json!({ "jsonrpc": "2.0", "id": id, "error": { "code": -32601, "message": "Method not found" } }),
            )
        };
        match message["method"].as_str().unwrap_or_default() {
            "server/discover" if current => {
                let capabilities = serde_json::from_value(json!({ "tools": {} }))
                    .expect("server capabilities");
                let mut discovered = rmcp::model::DiscoverResult::new(
                    vec![rmcp::model::ProtocolVersion::V_2026_07_28],
                    capabilities,
                );
                discovered.instructions = Some("Ask the fake nicely.".to_owned());
                result(serde_json::to_value(discovered).expect("a discover result"))
            }
            "initialize" if !current => result(json!({
                "protocolVersion": "2025-11-25",
                "capabilities": { "tools": {} },
                "serverInfo": { "name": "fake", "version": "1.2.3" },
                "instructions": "Ask the fake nicely.",
            }))
            .header("mcp-session-id", "session-1"),
            method if method.starts_with("notifications/") => Reply::text(202, ""),
            "tools/list" => result(json!({ "tools": [
                {
                    "name": "echo",
                    "description": "Say it back.",
                    "inputSchema": {
                        "$schema": "https://json-schema.org/draft/2020-12/schema",
                        "type": "object",
                        "properties": { "text": { "type": "string" } },
                        "required": ["text"],
                    },
                },
                {
                    "name": "lookup",
                    "title": "Look something up",
                    "inputSchema": { "type": "object" },
                    "annotations": { "readOnlyHint": true },
                },
                { "name": "fail", "description": "Always fails.", "inputSchema": { "type": "object" } },
            ] })),
            "tools/call" => {
                seen.lock().push(message["params"].clone());
                match message["params"]["name"].as_str().unwrap_or_default() {
                    "echo" => result(json!({ "content": [{
                        "type": "text",
                        "text": format!("echo: {}", message["params"]["arguments"]["text"].as_str().unwrap_or("")),
                    }] })),
                    "lookup" => result(json!({ "content": [], "structuredContent": { "found": 3 } })),
                    _ => result(json!({
                        "content": [{ "type": "text", "text": "It broke." }],
                        "isError": true,
                    })),
                }
            }
            _ => unknown(),
        }
    });
    calls
}

/// A loopback address nothing listens on.
pub(crate) async fn closed_port_url() -> String {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind a loopback port");
    let address = listener.local_addr().expect("local address");
    drop(listener);
    format!("http://{address}")
}

/// Collects the events a service emits.
#[derive(Default)]
pub(crate) struct Events {
    list: Mutex<Vec<(String, Value)>>,
    changed: Notify,
}

impl EventSink for Events {
    fn emit(&self, event: &str, payload: Value) {
        self.list.lock().push((event.to_owned(), payload));
        self.changed.notify_waiters();
    }
}

impl Events {
    /// Every event so far as `(name, payload)`.
    pub(crate) fn all(&self) -> Vec<(String, Value)> {
        self.list.lock().clone()
    }

    /// The payloads of the events called `name`.
    pub(crate) fn named(&self, name: &str) -> Vec<Value> {
        self.all()
            .into_iter()
            .filter(|(event, _)| event == name)
            .map(|(_, payload)| payload)
            .collect()
    }

    /// The assistant events of one session, in order.
    pub(crate) fn ai(&self, session_id: &str) -> Vec<AiEvent> {
        self.named(AI_EVENT)
            .into_iter()
            .filter_map(|payload| serde_json::from_value::<AiEventEnvelope>(payload).ok())
            .filter(|envelope| envelope.session_id == session_id)
            .map(|envelope| envelope.event)
            .collect()
    }

    /// Forget everything collected so far.
    pub(crate) fn clear(&self) {
        self.list.lock().clear();
    }

    /// Wait until `ready` holds for the collected events.
    pub(crate) async fn wait_until(&self, what: &str, ready: impl Fn(&[(String, Value)]) -> bool) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
        loop {
            let notified = self.changed.notified();
            if ready(&self.list.lock()) {
                return;
            }
            if tokio::time::timeout_at(deadline, notified).await.is_err() {
                panic!(
                    "timed out waiting for {what}; events so far: {:#?}",
                    self.all()
                );
            }
        }
    }

    /// Wait until the session's turn has finished and return its events.
    pub(crate) async fn turn(&self, session_id: &str) -> Vec<AiEvent> {
        self.wait_for_ai(session_id, "the turn to finish", |events| {
            events
                .iter()
                .any(|event| matches!(event, AiEvent::TurnFinished { .. }))
        })
        .await
    }

    /// Wait until the session is at rest: a turn has finished and none
    /// follows it. Returns the events up to there.
    pub(crate) async fn rest(&self, session_id: &str) -> Vec<AiEvent> {
        self.wait_for_ai(session_id, "the session to come to rest", |events| {
            events
                .iter()
                .any(|event| matches!(event, AiEvent::TurnFinished { next: false, .. }))
        })
        .await
    }

    /// Wait until `ready` holds for the session's assistant events.
    pub(crate) async fn wait_for_ai(
        &self,
        session_id: &str,
        what: &str,
        ready: impl Fn(&[AiEvent]) -> bool,
    ) -> Vec<AiEvent> {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
        loop {
            let notified = self.changed.notified();
            let events = self.ai(session_id);
            if ready(&events) {
                return events;
            }
            if tokio::time::timeout_at(deadline, notified).await.is_err() {
                panic!("timed out waiting for {what}; events so far: {events:#?}");
            }
        }
    }
}

/// The IDE as the tools see it, with everything observable.
#[derive(Default)]
pub(crate) struct FakeHost {
    pub root: Mutex<Option<PathBuf>>,
    /// Documents open in an editor, possibly with unsaved text.
    pub documents: Mutex<HashMap<PathBuf, String>>,
    /// Browser actions received, in order.
    pub browser: Mutex<Vec<BrowserAction>>,
    /// What the browser answers; an error when `None`.
    pub browser_reply: Mutex<Option<String>>,
    /// Paths reported through `files_changed`.
    pub changed: Mutex<Vec<PathBuf>>,
    /// URLs opened in the user's browser.
    pub opened: Mutex<Vec<String>>,
    pub opened_notify: Notify,
    /// Path filters `diagnostics` was asked for.
    pub diagnostics: Mutex<Vec<Option<PathBuf>>>,
    /// What a commit would record; an error when `None`.
    pub pending: Mutex<Option<quark_protocol::git::PendingChanges>>,
}

impl FakeHost {
    pub(crate) fn with_root(root: &Path) -> Arc<Self> {
        let host = Self::default();
        *host.root.lock() = Some(root.to_path_buf());
        *host.browser_reply.lock() = Some("ok".into());
        Arc::new(host)
    }

    pub(crate) fn without_root() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// Wait until a URL has been opened and return it.
    pub(crate) async fn wait_for_opened(&self) -> String {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
        loop {
            let notified = self.opened_notify.notified();
            if let Some(url) = self.opened.lock().last().cloned() {
                return url;
            }
            if tokio::time::timeout_at(deadline, notified).await.is_err() {
                panic!("no URL was opened");
            }
        }
    }
}

#[async_trait::async_trait]
impl ToolHost for FakeHost {
    fn workspace_root(&self) -> Option<PathBuf> {
        self.root.lock().clone()
    }

    async fn open_document_text(&self, path: &Path) -> Option<String> {
        self.documents.lock().get(path).cloned()
    }

    async fn diagnostics(&self, path: Option<&Path>) -> Result<String> {
        self.diagnostics.lock().push(path.map(Path::to_path_buf));
        Ok(match path {
            Some(path) => format!("{}:1:1: warning: unused variable", path.display()),
            None => "No problems.".to_owned(),
        })
    }

    async fn browser(&self, action: BrowserAction) -> Result<String> {
        self.browser.lock().push(action.clone());
        if let BrowserAction::Wait { ms } = action {
            tokio::time::sleep(Duration::from_millis(ms)).await;
        }
        self.browser_reply
            .lock()
            .clone()
            .ok_or_else(|| quark_protocol::Error::unsupported("The browser pane is not open."))
    }

    async fn files_changed(&self, paths: &[PathBuf]) {
        self.changed.lock().extend(paths.iter().cloned());
    }

    async fn open_external(&self, url: &str) -> Result<()> {
        self.opened.lock().push(url.to_owned());
        self.opened_notify.notify_waiters();
        Ok(())
    }

    async fn pending_changes(&self, _limit: usize) -> Result<quark_protocol::git::PendingChanges> {
        self.pending
            .lock()
            .clone()
            .ok_or_else(|| quark_protocol::Error::invalid("This folder is not a Git repository."))
    }
}

/// A multi-threaded runtime handle is what the service is given in the
/// application; tests pass the handle of the test's own runtime.
pub(crate) fn runtime() -> tokio::runtime::Handle {
    tokio::runtime::Handle::current()
}
