// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! A Debug Adapter Protocol connection: numbering requests, matching
//! responses to them, and handing events and reverse requests to the session.

use std::{
    collections::HashMap,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicI64, Ordering},
    },
    time::Duration,
};

use parking_lot::Mutex;
use serde_json::{Value, json};
use tokio::{
    io::{AsyncRead, AsyncWrite, AsyncWriteExt, BufReader},
    sync::{mpsc, oneshot},
};

use super::codec;
use crate::rpc::{RequestError, Response};

/// Something the adapter sent that is not a response.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Incoming {
    /// An event.
    Event {
        /// The event's name: `stopped`, `output` …
        event: String,
        /// Its body; `Null` when the adapter sent none.
        body: Value,
    },
    /// A request from the adapter to the client ("reverse request").
    Request {
        /// The sequence number to answer with.
        seq: i64,
        /// What is asked: `runInTerminal`, `startDebugging` …
        command: String,
        /// Its arguments; `Null` when there are none.
        arguments: Value,
    },
    /// The connection is over: the adapter exited, closed its output, or
    /// sent something that is not the protocol. Always the last item.
    Closed {
        /// What went wrong, when it was not a clean end of stream.
        error: Option<String>,
    },
}

type Reply = std::result::Result<Value, String>;
type Writer = Box<dyn AsyncWrite + Send + Unpin>;

struct Inner {
    writer: tokio::sync::Mutex<Option<Writer>>,
    next_seq: AtomicI64,
    pending: Mutex<HashMap<i64, oneshot::Sender<Reply>>>,
    closed: AtomicBool,
}

/// The client side of a connection to a debug adapter.
#[derive(Clone)]
pub(crate) struct DapClient {
    inner: Arc<Inner>,
}

/// A request that has been sent and not yet answered.
pub(crate) struct PendingResponse {
    seq: i64,
    command: String,
    reply: oneshot::Receiver<Reply>,
    client: DapClient,
}

impl DapClient {
    /// Start talking to an adapter over `reader` and `writer`.
    ///
    /// Spawns the task that reads the adapter's messages; events and reverse
    /// requests arrive on the returned channel in the order they were sent,
    /// followed by exactly one [`Incoming::Closed`].
    pub(crate) fn connect<R, W>(
        reader: R,
        writer: W,
    ) -> (DapClient, mpsc::UnboundedReceiver<Incoming>)
    where
        R: AsyncRead + Send + Unpin + 'static,
        W: AsyncWrite + Send + Unpin + 'static,
    {
        let inner = Arc::new(Inner {
            writer: tokio::sync::Mutex::new(Some(Box::new(writer))),
            next_seq: AtomicI64::new(1),
            pending: Mutex::new(HashMap::new()),
            closed: AtomicBool::new(false),
        });
        let (tx, rx) = mpsc::unbounded_channel();
        let reader_inner = inner.clone();
        tokio::spawn(async move {
            let mut reader = BufReader::new(reader);
            let error = loop {
                match codec::read_message(&mut reader).await {
                    Ok(Some(message)) => {
                        log::trace!("dap <- {message}");
                        reader_inner.dispatch(message, &tx);
                    }
                    Ok(None) => break None,
                    Err(error) => break Some(error.to_string()),
                }
            };
            reader_inner.fail_all();
            let _ = tx.send(Incoming::Closed { error });
        });
        (DapClient { inner }, rx)
    }

    /// Send a request without waiting for its response.
    ///
    /// Needed for `launch`, whose response most adapters hold back until the
    /// configuration phase is over.
    pub(crate) async fn begin(
        &self,
        command: &str,
        arguments: Option<Value>,
    ) -> Response<PendingResponse> {
        let seq = self.inner.next_seq.fetch_add(1, Ordering::Relaxed);
        let mut message = json!({"seq": seq, "type": "request", "command": command});
        if let Some(arguments) = arguments {
            message["arguments"] = arguments;
        }
        let (tx, rx) = oneshot::channel();
        // Registered before the request is written, so that a response can
        // never arrive unannounced.
        self.inner.pending.lock().insert(seq, tx);
        if let Err(error) = self.write(&message).await {
            self.inner.pending.lock().remove(&seq);
            return Err(error);
        }
        Ok(PendingResponse {
            seq,
            command: command.to_owned(),
            reply: rx,
            client: self.clone(),
        })
    }

    /// Send a request and wait up to `timeout` for the body of its response.
    ///
    /// A failure reported by the adapter becomes an error carrying the
    /// adapter's message.
    pub(crate) async fn request(
        &self,
        command: &str,
        arguments: Option<Value>,
        timeout: Duration,
    ) -> Response {
        self.begin(command, arguments).await?.wait(timeout).await
    }

    /// Answer a reverse request: `Ok` with a body, or `Err` with a message.
    pub(crate) async fn respond(
        &self,
        request_seq: i64,
        command: &str,
        outcome: std::result::Result<Value, String>,
    ) -> Response<()> {
        let seq = self.inner.next_seq.fetch_add(1, Ordering::Relaxed);
        let mut message = json!({
            "seq": seq,
            "type": "response",
            "request_seq": request_seq,
            "command": command,
            "success": outcome.is_ok(),
        });
        match outcome {
            Ok(body) => {
                if !body.is_null() {
                    message["body"] = body;
                }
            }
            Err(text) => {
                message["message"] = json!(text);
                message["body"] = json!({"error": {"id": 1, "format": text}});
            }
        }
        self.write(&message).await
    }

    /// Close the sending side. Adapters take the end of their input as the
    /// order to exit.
    pub(crate) async fn close(&self) {
        if let Some(mut writer) = self.inner.writer.lock().await.take() {
            let _ = writer.shutdown().await;
        }
    }

    /// Whether the adapter's side of the connection has ended.
    pub(crate) fn is_closed(&self) -> bool {
        self.inner.closed.load(Ordering::Acquire)
    }

    async fn write(&self, message: &Value) -> Response<()> {
        if self.is_closed() {
            return Err(RequestError::Closed);
        }
        log::trace!("dap -> {message}");
        let frame = codec::encode(message);
        let mut writer = self.inner.writer.lock().await;
        let Some(stream) = writer.as_mut() else {
            return Err(RequestError::Closed);
        };
        let written = async {
            stream.write_all(&frame).await?;
            stream.flush().await
        }
        .await;
        if written.is_err() {
            // The adapter is gone; nothing more can be sent.
            *writer = None;
            return Err(RequestError::Closed);
        }
        Ok(())
    }
}

impl PendingResponse {
    /// Wait up to `timeout` for the response.
    pub(crate) async fn wait(mut self, timeout: Duration) -> Response {
        match tokio::time::timeout(timeout, self.ready()).await {
            Ok(response) => response,
            Err(_) => {
                self.client.inner.pending.lock().remove(&self.seq);
                Err(RequestError::TimedOut {
                    command: self.command.clone(),
                    after: timeout,
                })
            }
        }
    }

    /// Wait for the response for as long as it takes. May be dropped and
    /// called again (for use in `select!`), but not after it has returned.
    pub(crate) async fn ready(&mut self) -> Response {
        match (&mut self.reply).await {
            Ok(Ok(body)) => Ok(body),
            Ok(Err(message)) => Err(RequestError::Failed(message)),
            Err(_) => Err(RequestError::Closed),
        }
    }
}

impl Inner {
    fn dispatch(&self, message: Value, tx: &mpsc::UnboundedSender<Incoming>) {
        match message.get("type").and_then(Value::as_str) {
            Some("response") => {
                let Some(seq) = message.get("request_seq").and_then(Value::as_i64) else {
                    return;
                };
                let Some(waiter) = self.pending.lock().remove(&seq) else {
                    // Late (after a timeout) or unsolicited: nobody waits.
                    return;
                };
                let success = message
                    .get("success")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let reply = if success {
                    Ok(message.get("body").cloned().unwrap_or(Value::Null))
                } else {
                    Err(failure_message(&message))
                };
                let _ = waiter.send(reply);
            }
            Some("event") => {
                let Some(event) = message.get("event").and_then(Value::as_str) else {
                    return;
                };
                let _ = tx.send(Incoming::Event {
                    event: event.to_owned(),
                    body: message.get("body").cloned().unwrap_or(Value::Null),
                });
            }
            Some("request") => {
                let (Some(seq), Some(command)) = (
                    message.get("seq").and_then(Value::as_i64),
                    message.get("command").and_then(Value::as_str),
                ) else {
                    return;
                };
                let _ = tx.send(Incoming::Request {
                    seq,
                    command: command.to_owned(),
                    arguments: message.get("arguments").cloned().unwrap_or(Value::Null),
                });
            }
            _ => {}
        }
    }

    /// The connection is over: nobody will get an answer any more.
    fn fail_all(&self) {
        self.closed.store(true, Ordering::Release);
        // Dropping the senders wakes every waiter with "ended".
        self.pending.lock().clear();
    }
}

/// The text of a failed response.
///
/// The protocol has two places for it: a short `message` and a structured
/// `body.error` whose `format` may contain `{placeholders}` filled from
/// `variables`. The detailed one is preferred when present.
fn failure_message(response: &Value) -> String {
    let detailed = response
        .get("body")
        .and_then(|body| body.get("error"))
        .and_then(|error| {
            let format = error.get("format")?.as_str()?;
            let mut text = format.to_owned();
            if let Some(variables) = error.get("variables").and_then(Value::as_object) {
                for (name, value) in variables {
                    let value = match value {
                        Value::String(text) => text.clone(),
                        other => other.to_string(),
                    };
                    text = text.replace(&format!("{{{name}}}"), &value);
                }
            }
            Some(text)
        })
        .filter(|text| !text.trim().is_empty());
    let short = response
        .get("message")
        .and_then(Value::as_str)
        .filter(|text| !text.trim().is_empty())
        .map(str::to_owned);
    detailed.or(short).unwrap_or_else(|| {
        format!(
            "The debugger could not carry out `{}`.",
            response
                .get("command")
                .and_then(Value::as_str)
                .unwrap_or("the request")
        )
    })
}

#[cfg(test)]
pub(crate) mod testing {
    //! The adapter's end of an in-memory connection, for tests.

    use serde_json::{Value, json};
    use tokio::io::{AsyncWriteExt, BufReader, DuplexStream, ReadHalf, WriteHalf};

    use super::super::codec;

    /// A hand-driven debug adapter.
    pub(crate) struct FakeAdapter {
        reader: BufReader<ReadHalf<DuplexStream>>,
        writer: WriteHalf<DuplexStream>,
        seq: i64,
    }

    /// Create a connected pair: what the client reads and writes, and the
    /// adapter at the other end.
    pub(crate) fn pipe() -> (
        (ReadHalf<DuplexStream>, WriteHalf<DuplexStream>),
        FakeAdapter,
    ) {
        let (client_side, adapter_side) = tokio::io::duplex(1 << 16);
        let (adapter_read, adapter_write) = tokio::io::split(adapter_side);
        (
            tokio::io::split(client_side),
            FakeAdapter {
                reader: BufReader::new(adapter_read),
                writer: adapter_write,
                seq: 1000,
            },
        )
    }

    impl FakeAdapter {
        /// The next message from the client; `None` when it hung up.
        pub(crate) async fn receive(&mut self) -> Option<Value> {
            codec::read_message(&mut self.reader).await.ok().flatten()
        }

        /// The next request from the client, which must be `command`.
        pub(crate) async fn expect(&mut self, command: &str) -> Value {
            let message = tokio::time::timeout(std::time::Duration::from_secs(10), self.receive())
                .await
                .unwrap_or_else(|_| panic!("timed out waiting for `{command}`"))
                .unwrap_or_else(|| panic!("the client hung up before `{command}`"));
            assert_eq!(message["type"], "request", "{message}");
            assert_eq!(message["command"], command, "{message}");
            message
        }

        async fn send(&mut self, mut message: Value) {
            self.seq += 1;
            message["seq"] = json!(self.seq);
            self.writer
                .write_all(&codec::encode(&message))
                .await
                .unwrap();
            self.writer.flush().await.unwrap();
        }

        /// Answer `request` successfully.
        pub(crate) async fn reply(&mut self, request: &Value, body: Value) {
            let mut message = json!({
                "type": "response",
                "request_seq": request["seq"],
                "command": request["command"],
                "success": true,
            });
            if !body.is_null() {
                message["body"] = body;
            }
            self.send(message).await;
        }

        /// Answer `request` with a failure.
        pub(crate) async fn fail(&mut self, request: &Value, message: &str) {
            self.send(json!({
                "type": "response",
                "request_seq": request["seq"],
                "command": request["command"],
                "success": false,
                "message": message,
            }))
            .await;
        }

        /// Emit an event.
        pub(crate) async fn event(&mut self, event: &str, body: Value) {
            let mut message = json!({"type": "event", "event": event});
            if !body.is_null() {
                message["body"] = body;
            }
            self.send(message).await;
        }

        /// Send a reverse request; returns its sequence number.
        pub(crate) async fn request(&mut self, command: &str, arguments: Value) -> i64 {
            self.send(json!({"type": "request", "command": command, "arguments": arguments}))
                .await;
            self.seq
        }

        /// Send raw bytes, protocol or not.
        pub(crate) async fn raw(&mut self, bytes: &[u8]) {
            self.writer.write_all(bytes).await.unwrap();
            self.writer.flush().await.unwrap();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{testing::pipe, *};
    use crate::rpc::describe;
    use quark_protocol::{Error, ErrorKind};

    const SOON: Duration = Duration::from_secs(10);

    #[tokio::test]
    async fn responses_are_matched_to_their_requests() {
        let ((reader, writer), mut adapter) = pipe();
        let (client, _incoming) = DapClient::connect(reader, writer);

        let adapter_task = tokio::spawn(async move {
            // Two requests arrive; they are answered in reverse order.
            let first = adapter.expect("threads").await;
            let second = adapter.expect("evaluate").await;
            assert_eq!(first["seq"], 1);
            assert_eq!(second["seq"], 2);
            assert!(first.get("arguments").is_none());
            assert_eq!(second["arguments"]["expression"], "1 + 1");
            adapter.reply(&second, json!({"result": "2"})).await;
            adapter.reply(&first, json!({"threads": []})).await;
            adapter
        });

        let threads = client.request("threads", None, SOON);
        let evaluate = client.request("evaluate", Some(json!({"expression": "1 + 1"})), SOON);
        let (threads, evaluate) = tokio::join!(threads, evaluate);
        assert_eq!(threads.unwrap(), json!({"threads": []}));
        assert_eq!(evaluate.unwrap(), json!({"result": "2"}));
        drop(adapter_task.await.unwrap());
    }

    #[tokio::test]
    async fn a_response_without_a_body_is_null() {
        let ((reader, writer), mut adapter) = pipe();
        let (client, _incoming) = DapClient::connect(reader, writer);
        let adapter_task = tokio::spawn(async move {
            let request = adapter.expect("configurationDone").await;
            adapter.reply(&request, Value::Null).await;
            adapter
        });
        assert_eq!(
            client
                .request("configurationDone", None, SOON)
                .await
                .unwrap(),
            Value::Null
        );
        drop(adapter_task.await.unwrap());
    }

    #[tokio::test]
    async fn failures_carry_the_adapters_message() {
        let ((reader, writer), mut adapter) = pipe();
        let (client, _incoming) = DapClient::connect(reader, writer);
        let adapter_task = tokio::spawn(async move {
            let request = adapter.expect("evaluate").await;
            adapter
                .fail(&request, "No symbol 'nope' in current context")
                .await;
            let request = adapter.expect("launch").await;
            adapter
                .raw(&codec::encode(&json!({
                    "seq": 5, "type": "response", "request_seq": request["seq"],
                    "command": "launch", "success": false, "message": "failed",
                    "body": {"error": {"id": 3000, "format": "'{program}' is not an executable ({why}).",
                        "variables": {"program": "/tmp/x", "why": 8}, "showUser": true}}
                })))
                .await;
            let request = adapter.expect("pause").await;
            adapter
                .raw(&codec::encode(&json!({
                    "seq": 6, "type": "response", "request_seq": request["seq"],
                    "command": "pause", "success": false
                })))
                .await;
            adapter
        });
        let error = client
            .request("evaluate", Some(json!({})), SOON)
            .await
            .unwrap_err();
        assert!(error.is_refusal());
        let error = Error::from(error);
        assert_eq!(error.kind, ErrorKind::Other);
        assert_eq!(error.message, "No symbol 'nope' in current context");
        let error = client
            .request("launch", Some(json!({})), SOON)
            .await
            .unwrap_err();
        assert_eq!(error.to_string(), "'/tmp/x' is not an executable (8).");
        let error = client.request("pause", None, SOON).await.unwrap_err();
        assert_eq!(
            error.to_string(),
            "The debugger could not carry out `pause`."
        );
        drop(adapter_task.await.unwrap());
    }

    #[tokio::test]
    async fn events_and_reverse_requests_arrive_in_order() {
        let ((reader, writer), mut adapter) = pipe();
        let (client, mut incoming) = DapClient::connect(reader, writer);
        adapter.event("initialized", Value::Null).await;
        let seq = adapter
            .request("runInTerminal", json!({"args": ["python", "x.py"]}))
            .await;
        adapter
            .event("output", json!({"category": "stdout", "output": "hi\n"}))
            .await;
        // Messages that are not the protocol's are ignored.
        adapter
            .raw(&codec::encode(&json!({"type": "mystery"})))
            .await;
        adapter.raw(&codec::encode(&json!({"type": "event"}))).await;
        adapter.raw(&codec::encode(&json!([1, 2, 3]))).await;

        assert_eq!(
            incoming.recv().await.unwrap(),
            Incoming::Event {
                event: "initialized".into(),
                body: Value::Null
            }
        );
        assert_eq!(
            incoming.recv().await.unwrap(),
            Incoming::Request {
                seq,
                command: "runInTerminal".into(),
                arguments: json!({"args": ["python", "x.py"]})
            }
        );
        assert_eq!(
            incoming.recv().await.unwrap(),
            Incoming::Event {
                event: "output".into(),
                body: json!({"category": "stdout", "output": "hi\n"})
            }
        );

        // Reverse requests are answered with their own sequence number.
        client
            .respond(seq, "runInTerminal", Ok(json!({"processId": 42})))
            .await
            .unwrap();
        let response = adapter.receive().await.unwrap();
        assert_eq!(response["type"], "response");
        assert_eq!(response["request_seq"], seq);
        assert_eq!(response["command"], "runInTerminal");
        assert_eq!(response["success"], true);
        assert_eq!(response["body"]["processId"], 42);

        client
            .respond(seq, "startDebugging", Err("Not supported.".into()))
            .await
            .unwrap();
        let response = adapter.receive().await.unwrap();
        assert_eq!(response["success"], false);
        assert_eq!(response["message"], "Not supported.");
        assert_eq!(response["body"]["error"]["format"], "Not supported.");

        drop(adapter);
        assert_eq!(
            incoming.recv().await.unwrap(),
            Incoming::Closed { error: None }
        );
        assert!(incoming.recv().await.is_none());
        assert!(client.is_closed());
    }

    #[tokio::test]
    async fn a_request_that_is_never_answered_times_out() {
        let ((reader, writer), mut adapter) = pipe();
        let (client, _incoming) = DapClient::connect(reader, writer);
        let error = client
            .request(
                "stackTrace",
                Some(json!({"threadId": 1})),
                Duration::from_millis(40),
            )
            .await
            .unwrap_err();
        assert!(!error.is_refusal());
        assert_eq!(
            Error::from(error).message,
            "The debugger did not answer `stackTrace` within 40 ms."
        );
        // The late answer is dropped, and the connection keeps working.
        let stale = adapter.expect("stackTrace").await;
        adapter.reply(&stale, json!({"stackFrames": []})).await;
        let adapter_task = tokio::spawn(async move {
            let request = adapter.expect("threads").await;
            adapter.reply(&request, json!({"threads": []})).await;
            adapter
        });
        assert!(client.request("threads", None, SOON).await.is_ok());
        assert_eq!(describe(Duration::from_secs(10)), "10 seconds");
        assert_eq!(describe(Duration::from_secs(1)), "1 second");
        drop(adapter_task.await.unwrap());
    }

    #[tokio::test]
    async fn waiters_are_released_when_the_adapter_goes_away() {
        let ((reader, writer), mut adapter) = pipe();
        let (client, mut incoming) = DapClient::connect(reader, writer);
        let waiting = {
            let client = client.clone();
            tokio::spawn(async move {
                client
                    .request("continue", Some(json!({"threadId": 1})), SOON)
                    .await
            })
        };
        adapter.expect("continue").await;
        drop(adapter);
        let error = waiting.await.unwrap().unwrap_err();
        assert_eq!(error, RequestError::Closed);
        assert_eq!(Error::from(error).kind, ErrorKind::Cancelled);
        assert_eq!(
            incoming.recv().await.unwrap(),
            Incoming::Closed { error: None }
        );
        // Nothing can be sent afterwards.
        let error = client.request("threads", None, SOON).await.unwrap_err();
        assert_eq!(error, RequestError::Closed);
        assert!(client.respond(1, "x", Ok(Value::Null)).await.is_err());
    }

    #[tokio::test]
    async fn garbage_from_the_adapter_closes_the_connection_with_an_error() {
        let ((reader, writer), mut adapter) = pipe();
        let (client, mut incoming) = DapClient::connect(reader, writer);
        adapter.raw(b"Content-Length: 9\r\n\r\nnot json!").await;
        match incoming.recv().await.unwrap() {
            Incoming::Closed { error: Some(error) } => assert!(!error.is_empty()),
            other => panic!("unexpected {other:?}"),
        }
        assert!(client.is_closed());
    }

    #[tokio::test]
    async fn a_pending_response_can_be_polled_and_awaited_later() {
        let ((reader, writer), mut adapter) = pipe();
        let (client, _incoming) = DapClient::connect(reader, writer);
        let mut launch = client
            .begin("launch", Some(json!({"program": "x"})))
            .await
            .unwrap();
        // Not answered yet: polling it must not lose it.
        assert!(
            tokio::time::timeout(Duration::from_millis(20), launch.ready())
                .await
                .is_err()
        );
        let request = adapter.expect("launch").await;
        // Other traffic goes on while the launch is pending.
        let adapter_task = tokio::spawn(async move {
            let done = adapter.expect("configurationDone").await;
            adapter.reply(&done, Value::Null).await;
            adapter.reply(&request, Value::Null).await;
            adapter
        });
        client
            .request("configurationDone", None, SOON)
            .await
            .unwrap();
        assert_eq!(launch.wait(SOON).await.unwrap(), Value::Null);
        drop(adapter_task.await.unwrap());
    }

    #[tokio::test]
    async fn closing_the_client_ends_the_adapters_input() {
        let ((reader, writer), mut adapter) = pipe();
        let (client, _incoming) = DapClient::connect(reader, writer);
        client.close().await;
        assert!(adapter.receive().await.is_none());
        let error = client.request("threads", None, SOON).await.unwrap_err();
        assert_eq!(error, RequestError::Closed);
        // Closing twice is harmless.
        client.close().await;
    }
}
