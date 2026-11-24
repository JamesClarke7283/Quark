// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! A connection to a JavaScript runtime's inspector: JSON messages over a
//! WebSocket, requests numbered and matched to their responses.

use std::{
    collections::HashMap,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicI64, Ordering},
    },
    time::Duration,
};

use futures::{SinkExt, StreamExt};
use parking_lot::Mutex;
use quark_protocol::{Error, ErrorKind, Result};
use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot};
use tokio_tungstenite::tungstenite::{Message, protocol::WebSocketConfig};

use crate::rpc::{RequestError, Response};

/// The largest message accepted from a runtime. Listing the properties of a
/// big object can take tens of megabytes.
const MAX_MESSAGE: usize = 256 * 1024 * 1024;

/// Text messages to and from an inspector.
///
/// The transport is kept behind a pair of channels so that the protocol
/// logic can be exercised without a socket. Dropping `outgoing` closes the
/// connection; `incoming` ends when the other side goes away.
pub(crate) struct Wire {
    /// Messages to send.
    pub(crate) outgoing: mpsc::UnboundedSender<String>,
    /// Messages received.
    pub(crate) incoming: mpsc::UnboundedReceiver<String>,
}

/// Connect to the inspector listening at `url` (a `ws://` address on this
/// machine) within `timeout`.
pub(crate) async fn connect_websocket(url: &str, timeout: Duration) -> Result<Wire> {
    let config = WebSocketConfig::default()
        .max_message_size(Some(MAX_MESSAGE))
        .max_frame_size(Some(MAX_MESSAGE));
    let connecting = tokio_tungstenite::connect_async_with_config(url, Some(config), true);
    let (socket, _response) = match tokio::time::timeout(timeout, connecting).await {
        Ok(Ok(connected)) => connected,
        Ok(Err(error)) => {
            return Err(Error::new(
                ErrorKind::Io,
                format!("The debugger could not connect to the runtime at {url}: {error}"),
            ));
        }
        Err(_) => {
            return Err(Error::new(
                ErrorKind::Io,
                format!("The runtime at {url} did not accept the debugger's connection in time."),
            ));
        }
    };
    let (mut sink, mut stream) = socket.split();
    let (outgoing, mut to_send) = mpsc::unbounded_channel::<String>();
    let (received, incoming) = mpsc::unbounded_channel::<String>();
    tokio::spawn(async move {
        while let Some(text) = to_send.recv().await {
            if sink.send(Message::text(text)).await.is_err() {
                return;
            }
        }
        // The session is done with the runtime: say goodbye properly, which
        // is what lets Node exit once its program has finished.
        let _ = sink.close().await;
    });
    tokio::spawn(async move {
        while let Some(message) = stream.next().await {
            let text = match message {
                Ok(Message::Text(text)) => text.as_str().to_owned(),
                Ok(Message::Binary(bytes)) => String::from_utf8_lossy(&bytes).into_owned(),
                Ok(Message::Close(_)) | Err(_) => break,
                Ok(_) => continue,
            };
            if received.send(text).is_err() {
                break;
            }
        }
    });
    Ok(Wire { outgoing, incoming })
}

/// Something the runtime sent that is not a response.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Notification {
    /// An event.
    Event {
        /// Its name: `Debugger.paused` …
        method: String,
        /// Its parameters; `Null` when there are none.
        params: Value,
    },
    /// The connection is over. Always the last item.
    Closed,
}

type Reply = std::result::Result<Value, String>;

struct Inner {
    outgoing: Mutex<Option<mpsc::UnboundedSender<String>>>,
    next_id: AtomicI64,
    pending: Mutex<HashMap<i64, oneshot::Sender<Reply>>>,
    closed: AtomicBool,
}

/// The client side of an inspector connection.
#[derive(Clone)]
pub(crate) struct InspectorClient {
    inner: Arc<Inner>,
}

impl InspectorClient {
    /// Start talking over `wire`. Events arrive on the returned channel in
    /// order, followed by exactly one [`Notification::Closed`].
    pub(crate) fn connect(wire: Wire) -> (InspectorClient, mpsc::UnboundedReceiver<Notification>) {
        let Wire {
            outgoing,
            mut incoming,
        } = wire;
        let inner = Arc::new(Inner {
            outgoing: Mutex::new(Some(outgoing)),
            next_id: AtomicI64::new(1),
            pending: Mutex::new(HashMap::new()),
            closed: AtomicBool::new(false),
        });
        let (tx, rx) = mpsc::unbounded_channel();
        let reader = inner.clone();
        tokio::spawn(async move {
            while let Some(text) = incoming.recv().await {
                log::trace!("inspector <- {text}");
                let Ok(message) = serde_json::from_str::<Value>(&text) else {
                    continue;
                };
                reader.dispatch(message, &tx);
            }
            reader.closed.store(true, Ordering::Release);
            reader.outgoing.lock().take();
            // Dropping the senders wakes every waiter with "closed".
            reader.pending.lock().clear();
            let _ = tx.send(Notification::Closed);
        });
        (InspectorClient { inner }, rx)
    }

    /// Call `method` and wait up to `timeout` for its result.
    pub(crate) async fn call(&self, method: &str, params: Value, timeout: Duration) -> Response {
        if self.is_closed() {
            return Err(RequestError::Closed);
        }
        let id = self.inner.next_id.fetch_add(1, Ordering::Relaxed);
        let message = json!({"id": id, "method": method, "params": params}).to_string();
        log::trace!("inspector -> {message}");
        let (tx, rx) = oneshot::channel();
        self.inner.pending.lock().insert(id, tx);
        let sent = match self.inner.outgoing.lock().as_ref() {
            Some(outgoing) => outgoing.send(message).is_ok(),
            None => false,
        };
        if !sent {
            self.inner.pending.lock().remove(&id);
            return Err(RequestError::Closed);
        }
        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(Ok(result))) => Ok(result),
            Ok(Ok(Err(message))) => Err(RequestError::Failed(message)),
            Ok(Err(_)) => Err(RequestError::Closed),
            Err(_) => {
                self.inner.pending.lock().remove(&id);
                Err(RequestError::TimedOut {
                    command: method.to_owned(),
                    after: timeout,
                })
            }
        }
    }

    /// Hang up. The runtime takes this as the debugger detaching.
    pub(crate) fn close(&self) {
        self.inner.outgoing.lock().take();
    }

    /// Whether the connection has ended, from either side.
    pub(crate) fn is_closed(&self) -> bool {
        self.inner.closed.load(Ordering::Acquire) || self.inner.outgoing.lock().is_none()
    }
}

impl Inner {
    fn dispatch(&self, message: Value, tx: &mpsc::UnboundedSender<Notification>) {
        if let Some(id) = message.get("id").and_then(Value::as_i64) {
            let Some(waiter) = self.pending.lock().remove(&id) else {
                return;
            };
            let reply = match message.get("error") {
                Some(error) => Err(error
                    .get("message")
                    .and_then(Value::as_str)
                    .filter(|text| !text.is_empty())
                    .map(str::to_owned)
                    .unwrap_or_else(|| "The runtime refused the request.".to_owned())),
                None => Ok(message.get("result").cloned().unwrap_or(Value::Null)),
            };
            let _ = waiter.send(reply);
        } else if let Some(method) = message.get("method").and_then(Value::as_str) {
            let _ = tx.send(Notification::Event {
                method: method.to_owned(),
                params: message.get("params").cloned().unwrap_or(Value::Null),
            });
        }
    }
}

#[cfg(test)]
pub(crate) mod testing {
    //! The runtime's end of an in-memory inspector connection, for tests.

    use std::time::Duration;

    use serde_json::{Value, json};
    use tokio::sync::mpsc;

    use super::Wire;

    /// A hand-driven inspector.
    pub(crate) struct FakeInspector {
        /// What the client sent.
        requests: mpsc::UnboundedReceiver<String>,
        /// Where to answer; dropped to hang up.
        replies: Option<mpsc::UnboundedSender<String>>,
    }

    /// A connected pair: the client's wire and the inspector behind it.
    pub(crate) fn pair() -> (Wire, FakeInspector) {
        let (outgoing, requests) = mpsc::unbounded_channel();
        let (replies, incoming) = mpsc::unbounded_channel();
        (
            Wire { outgoing, incoming },
            FakeInspector {
                requests,
                replies: Some(replies),
            },
        )
    }

    impl FakeInspector {
        /// The next request from the client; `None` when it hung up.
        pub(crate) async fn receive(&mut self) -> Option<Value> {
            let text = tokio::time::timeout(Duration::from_secs(10), self.requests.recv())
                .await
                .expect("timed out waiting for a request")?;
            Some(serde_json::from_str(&text).expect("the client sends JSON"))
        }

        /// The next request, which must call `method`.
        pub(crate) async fn expect(&mut self, method: &str) -> Value {
            let request = self
                .receive()
                .await
                .unwrap_or_else(|| panic!("the client hung up before `{method}`"));
            assert_eq!(request["method"], method, "{request}");
            request
        }

        /// Whether the client has hung up (waits briefly for it to).
        pub(crate) async fn hung_up(&mut self) -> bool {
            matches!(
                tokio::time::timeout(Duration::from_secs(10), self.requests.recv()).await,
                Ok(None)
            )
        }

        fn send(&self, message: Value) {
            if let Some(replies) = &self.replies {
                let _ = replies.send(message.to_string());
            }
        }

        /// Answer `request` with `result`.
        pub(crate) fn reply(&self, request: &Value, result: Value) {
            self.send(json!({"id": request["id"], "result": result}));
        }

        /// Answer `request` with an error.
        pub(crate) fn fail(&self, request: &Value, message: &str) {
            self.send(json!({"id": request["id"], "error": {"code": -32000, "message": message}}));
        }

        /// Emit an event.
        pub(crate) fn event(&self, method: &str, params: Value) {
            self.send(json!({"method": method, "params": params}));
        }

        /// Send something that is not a protocol message.
        pub(crate) fn raw(&self, text: &str) {
            if let Some(replies) = &self.replies {
                let _ = replies.send(text.to_owned());
            }
        }

        /// Close the connection from the runtime's side.
        pub(crate) fn hang_up(&mut self) {
            self.replies.take();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{testing::pair, *};

    const SOON: Duration = Duration::from_secs(10);

    #[tokio::test]
    async fn results_are_matched_to_their_calls() {
        let (wire, mut inspector) = pair();
        let (client, _events) = InspectorClient::connect(wire);
        let runtime = tokio::spawn(async move {
            let first = inspector.expect("Runtime.enable").await;
            let second = inspector.expect("Debugger.enable").await;
            assert_eq!(first["id"], 1);
            assert_eq!(second["id"], 2);
            assert_eq!(second["params"], json!({"maxScriptsCacheSize": 1}));
            // Answered out of order.
            inspector.reply(&second, json!({"debuggerId": "d"}));
            inspector.reply(&first, json!({}));
            inspector
        });
        let (first, second) = tokio::join!(
            client.call("Runtime.enable", json!({}), SOON),
            client.call("Debugger.enable", json!({"maxScriptsCacheSize": 1}), SOON),
        );
        assert_eq!(first.unwrap(), json!({}));
        assert_eq!(second.unwrap(), json!({"debuggerId": "d"}));
        drop(runtime.await.unwrap());
    }

    #[tokio::test]
    async fn errors_carry_the_runtimes_message() {
        let (wire, mut inspector) = pair();
        let (client, _events) = InspectorClient::connect(wire);
        let runtime = tokio::spawn(async move {
            let request = inspector.expect("Debugger.stepOver").await;
            inspector.fail(&request, "Can only perform operation while paused.");
            let request = inspector.expect("Debugger.resume").await;
            inspector.raw(&json!({"id": request["id"], "error": {}}).to_string());
            inspector
        });
        assert_eq!(
            client.call("Debugger.stepOver", json!({}), SOON).await,
            Err(RequestError::Failed(
                "Can only perform operation while paused.".into()
            ))
        );
        assert_eq!(
            client.call("Debugger.resume", json!({}), SOON).await,
            Err(RequestError::Failed(
                "The runtime refused the request.".into()
            ))
        );
        drop(runtime.await.unwrap());
    }

    #[tokio::test]
    async fn events_arrive_in_order_and_junk_is_skipped() {
        let (wire, mut inspector) = pair();
        let (client, mut events) = InspectorClient::connect(wire);
        inspector.event(
            "Debugger.scriptParsed",
            json!({"scriptId": "1", "url": "file:///a.js"}),
        );
        inspector.raw("not json");
        inspector.raw("{\"neither\": \"response nor event\"}");
        inspector.raw("{\"id\": 999, \"result\": {}}");
        inspector.event("Debugger.resumed", Value::Null);
        assert_eq!(
            events.recv().await.unwrap(),
            Notification::Event {
                method: "Debugger.scriptParsed".into(),
                params: json!({"scriptId": "1", "url": "file:///a.js"})
            }
        );
        assert_eq!(
            events.recv().await.unwrap(),
            Notification::Event {
                method: "Debugger.resumed".into(),
                params: Value::Null
            }
        );
        inspector.hang_up();
        assert_eq!(events.recv().await.unwrap(), Notification::Closed);
        assert!(events.recv().await.is_none());
        assert!(client.is_closed());
    }

    #[tokio::test]
    async fn a_call_that_is_never_answered_times_out() {
        let (wire, mut inspector) = pair();
        let (client, _events) = InspectorClient::connect(wire);
        assert_eq!(
            client
                .call(
                    "Runtime.evaluate",
                    json!({"expression": "while(true){}"}),
                    Duration::from_millis(30)
                )
                .await,
            Err(RequestError::TimedOut {
                command: "Runtime.evaluate".into(),
                after: Duration::from_millis(30)
            })
        );
        // The late answer is ignored and the connection still works.
        let stale = inspector.expect("Runtime.evaluate").await;
        inspector.reply(&stale, json!({}));
        let runtime = tokio::spawn(async move {
            let request = inspector.expect("Debugger.pause").await;
            inspector.reply(&request, json!({}));
            inspector
        });
        assert!(client.call("Debugger.pause", json!({}), SOON).await.is_ok());
        drop(runtime.await.unwrap());
    }

    #[tokio::test]
    async fn waiters_are_released_when_the_runtime_goes_away() {
        let (wire, mut inspector) = pair();
        let (client, mut events) = InspectorClient::connect(wire);
        let waiting = {
            let client = client.clone();
            tokio::spawn(async move { client.call("Debugger.resume", json!({}), SOON).await })
        };
        inspector.expect("Debugger.resume").await;
        inspector.hang_up();
        assert_eq!(waiting.await.unwrap(), Err(RequestError::Closed));
        assert_eq!(events.recv().await.unwrap(), Notification::Closed);
        assert_eq!(
            client.call("Debugger.pause", json!({}), SOON).await,
            Err(RequestError::Closed)
        );
    }

    #[tokio::test]
    async fn closing_the_client_hangs_up_on_the_runtime() {
        let (wire, mut inspector) = pair();
        let (client, _events) = InspectorClient::connect(wire);
        assert!(!client.is_closed());
        client.close();
        assert!(client.is_closed());
        assert!(inspector.hung_up().await);
        assert_eq!(
            client.call("Debugger.pause", json!({}), SOON).await,
            Err(RequestError::Closed)
        );
        client.close();
    }

    #[tokio::test]
    async fn a_real_websocket_carries_text_both_ways() {
        // A minimal echo server on a loopback port stands in for a runtime.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();
            let mut seen = Vec::new();
            while let Some(Ok(message)) = socket.next().await {
                match message {
                    Message::Text(text) => {
                        seen.push(text.as_str().to_owned());
                        let request: Value = serde_json::from_str(text.as_str()).unwrap();
                        let reply =
                            json!({"id": request["id"], "result": {"echo": request["method"]}});
                        socket.send(Message::text(reply.to_string())).await.unwrap();
                    }
                    Message::Close(_) => break,
                    _ => {}
                }
            }
            seen
        });
        let wire = connect_websocket(&format!("ws://{address}/session"), SOON)
            .await
            .unwrap();
        let (client, mut events) = InspectorClient::connect(wire);
        assert_eq!(
            client
                .call("Runtime.enable", json!({}), SOON)
                .await
                .unwrap(),
            json!({"echo": "Runtime.enable"})
        );
        client.close();
        // The server sees the close handshake and stops; our side ends too.
        let seen = tokio::time::timeout(SOON, server).await.unwrap().unwrap();
        assert_eq!(seen.len(), 1);
        assert_eq!(
            tokio::time::timeout(SOON, events.recv()).await.unwrap(),
            Some(Notification::Closed)
        );
    }

    #[tokio::test]
    async fn connecting_to_nothing_fails_with_an_explanation() {
        // Bind and drop to get a port nobody listens on.
        let port = {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            listener.local_addr().unwrap().port()
        };
        let error = connect_websocket(&format!("ws://127.0.0.1:{port}/x"), SOON)
            .await
            .err()
            .expect("nothing listens there");
        assert_eq!(error.kind, ErrorKind::Io);
        assert!(error.message.contains("could not connect"), "{error}");
    }
}
