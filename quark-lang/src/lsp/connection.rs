// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! One JSON-RPC connection to a language server.
//!
//! Two tasks do the work: a writer that drains a queue of framed messages
//! into the server's standard input, and a reader that routes responses to
//! whoever is waiting for them and hands everything else (the server's own
//! requests and notifications) to the connection's owner, in order.
//!
//! Sending never waits. That lets the caller queue a message while holding
//! the lock that guards its document state, which is what keeps requests in
//! step with the `didChange` notifications around them.

use std::{
    collections::HashMap,
    sync::{
        Arc,
        atomic::{AtomicI64, AtomicUsize, Ordering},
    },
    time::Duration,
};

use parking_lot::Mutex;
use serde_json::{Value, json};
use tokio::{
    io::{AsyncRead, AsyncWrite, AsyncWriteExt},
    runtime::Handle,
    sync::{mpsc, oneshot},
};

use super::{
    framing::FrameReader,
    rpc::{self, Message, RpcError},
};

/// Bytes that may wait to be written before the server is considered hung.
const MAX_QUEUED: usize = 256 * 1024 * 1024;

/// What the server sends on its own initiative.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Inbound {
    /// A request; answer it with [`Connection::respond`].
    Request {
        id: Value,
        method: String,
        params: Value,
    },
    Notification {
        method: String,
        params: Value,
    },
    /// The connection is over, for the reason given. May arrive more than
    /// once; nothing else arrives after the first.
    Closed(String),
}

/// Why a request produced no result.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum RequestError {
    /// No answer arrived in time. The request has been cancelled.
    Timeout,
    /// The connection closed before the answer arrived.
    Closed,
    /// The server answered with an error.
    Rpc(RpcError),
}

type Waiter = oneshot::Sender<Result<Value, RpcError>>;

/// The client end of a connection. Cheap to share; all methods are
/// synchronous and safe to call from any thread.
pub(crate) struct Connection {
    /// The writer's queue; `None` once the connection is closed.
    outgoing: Mutex<Option<mpsc::UnboundedSender<Vec<u8>>>>,
    /// Bytes queued but not yet written.
    queued: Arc<AtomicUsize>,
    inbound: mpsc::UnboundedSender<Inbound>,
    /// Requests awaiting their response; `None` once closed.
    waiting: Mutex<Option<HashMap<i64, Waiter>>>,
    next_id: AtomicI64,
}

impl Connection {
    /// Start talking over `reader` and `writer`. The returned receiver
    /// yields what the server sends, ending with [`Inbound::Closed`].
    pub(crate) fn open<R, W>(
        runtime: &Handle,
        reader: R,
        writer: W,
    ) -> (Arc<Connection>, mpsc::UnboundedReceiver<Inbound>)
    where
        R: AsyncRead + Send + Unpin + 'static,
        W: AsyncWrite + Send + Unpin + 'static,
    {
        let (outgoing, queue) = mpsc::unbounded_channel();
        let (inbound, inbound_rx) = mpsc::unbounded_channel();
        let connection = Arc::new(Connection {
            outgoing: Mutex::new(Some(outgoing)),
            queued: Arc::new(AtomicUsize::new(0)),
            inbound,
            waiting: Mutex::new(Some(HashMap::new())),
            next_id: AtomicI64::new(1),
        });
        runtime.spawn(write_loop(queue, writer, connection.queued.clone()));
        runtime.spawn(read_loop(connection.clone(), reader));
        (connection, inbound_rx)
    }

    /// Queue a framed message for the writer.
    fn send(&self, frame: Vec<u8>) {
        let size = frame.len();
        let queued = {
            let outgoing = self.outgoing.lock();
            let Some(queue) = outgoing.as_ref() else {
                return;
            };
            let queued = self.queued.fetch_add(size, Ordering::Relaxed) + size;
            if queue.send(frame).is_err() {
                // The writer is gone; the reader will report the closure.
                self.queued.fetch_sub(size, Ordering::Relaxed);
            }
            queued
        };
        if queued > MAX_QUEUED {
            self.fail("it stopped reading its input");
        }
    }

    /// Send a notification.
    pub(crate) fn notify(&self, method: &str, params: Value) {
        self.send(rpc::notification(method, params));
    }

    /// Send a request. The answer is awaited through the returned handle;
    /// dropping the handle before the answer arrives cancels the request
    /// on the server (`$/cancelRequest`).
    pub(crate) fn request(self: &Arc<Self>, method: &str, params: Value) -> PendingRequest {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (waiter, answer) = oneshot::channel();
        if let Some(waiting) = self.waiting.lock().as_mut() {
            waiting.insert(id, waiter);
            // Otherwise the waiter is dropped here and the request reports
            // `Closed` as soon as it is awaited.
        }
        self.send(rpc::request(id, method, params));
        PendingRequest {
            connection: self.clone(),
            id,
            answer,
        }
    }

    /// Answer the server's request `id`.
    pub(crate) fn respond(&self, id: Value, result: Result<Value, RpcError>) {
        self.send(rpc::response(id, result));
    }

    /// Stop the connection: requests still waiting fail with
    /// [`RequestError::Closed`]; what is already queued is still written,
    /// then the server's input is closed.
    pub(crate) fn close(&self) {
        self.outgoing.lock().take();
        // Dropping the waiters wakes their requests.
        self.waiting.lock().take();
    }

    /// Close the connection and tell its owner why.
    fn fail(&self, reason: &str) {
        self.close();
        let _ = self.inbound.send(Inbound::Closed(reason.to_owned()));
    }

    fn complete(&self, id: i64, result: Result<Value, RpcError>) {
        let waiter = self
            .waiting
            .lock()
            .as_mut()
            .and_then(|waiting| waiting.remove(&id));
        match waiter {
            // The requester may have stopped waiting in this very moment.
            Some(waiter) => drop(waiter.send(result)),
            None => log::trace!("response to request {id}, which nobody waits for any more"),
        }
    }

    /// Forget request `id`; true when it was still unanswered.
    fn abandon(&self, id: i64) -> bool {
        self.waiting
            .lock()
            .as_mut()
            .and_then(|waiting| waiting.remove(&id))
            .is_some()
    }
}

/// A request that has been sent and not yet answered.
pub(crate) struct PendingRequest {
    connection: Arc<Connection>,
    id: i64,
    answer: oneshot::Receiver<Result<Value, RpcError>>,
}

impl PendingRequest {
    /// Wait for the answer, at most `timeout`.
    pub(crate) async fn wait(mut self, timeout: Duration) -> Result<Value, RequestError> {
        match tokio::time::timeout(timeout, &mut self.answer).await {
            Ok(Ok(Ok(value))) => Ok(value),
            Ok(Ok(Err(error))) => Err(RequestError::Rpc(error)),
            Ok(Err(_)) => Err(RequestError::Closed),
            Err(_) => Err(RequestError::Timeout),
        }
        // `self` is dropped here: an unanswered request gets cancelled.
    }
}

impl Drop for PendingRequest {
    fn drop(&mut self) {
        if self.connection.abandon(self.id) {
            self.connection
                .notify("$/cancelRequest", json!({ "id": self.id }));
        }
    }
}

async fn write_loop<W>(
    mut queue: mpsc::UnboundedReceiver<Vec<u8>>,
    mut writer: W,
    queued: Arc<AtomicUsize>,
) where
    W: AsyncWrite + Unpin,
{
    while let Some(frame) = queue.recv().await {
        let written = async {
            writer.write_all(&frame).await?;
            writer.flush().await
        }
        .await;
        queued.fetch_sub(frame.len(), Ordering::Relaxed);
        if let Err(error) = written {
            // The reader notices the dead server; nothing to report here.
            log::debug!("writing to a language server failed: {error}");
            break;
        }
    }
    let _ = writer.shutdown().await;
}

async fn read_loop<R>(connection: Arc<Connection>, reader: R)
where
    R: AsyncRead + Unpin,
{
    let mut frames = FrameReader::new(reader);
    let reason = loop {
        let body = match frames.read().await {
            Ok(Some(body)) => body,
            Ok(None) => break "it closed its output".to_owned(),
            Err(error) => break format!("its output could not be read: {error}"),
        };
        let inbound = match rpc::parse(&body) {
            Ok(Message::Response { id, result }) => {
                connection.complete(id, result);
                continue;
            }
            Ok(Message::Request { id, method, params }) => Inbound::Request { id, method, params },
            Ok(Message::Notification { method, params }) => {
                Inbound::Notification { method, params }
            }
            Err(problem) => {
                log::warn!("ignoring a malformed message from a language server: {problem}");
                continue;
            }
        };
        if connection.inbound.send(inbound).is_err() {
            break "nobody is listening to it any more".to_owned();
        }
    };
    connection.fail(&reason);
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncWriteExt, DuplexStream};

    /// The server's side of a connection under test.
    struct Peer {
        frames: FrameReader<DuplexStream>,
        writer: DuplexStream,
    }

    impl Peer {
        async fn receive(&mut self) -> Value {
            let body = self.frames.read().await.unwrap().expect("a message");
            serde_json::from_slice(&body).unwrap()
        }

        async fn send(&mut self, message: Value) {
            let frame = super::super::framing::frame(&serde_json::to_vec(&message).unwrap());
            self.writer.write_all(&frame).await.unwrap();
        }
    }

    fn connect() -> (Arc<Connection>, mpsc::UnboundedReceiver<Inbound>, Peer) {
        let (client_writer, server_reader) = tokio::io::duplex(1 << 16);
        let (server_writer, client_reader) = tokio::io::duplex(1 << 16);
        let (connection, inbound) =
            Connection::open(&Handle::current(), client_reader, client_writer);
        let peer = Peer {
            frames: FrameReader::new(server_reader),
            writer: server_writer,
        };
        (connection, inbound, peer)
    }

    const LONG: Duration = Duration::from_secs(10);

    #[tokio::test]
    async fn responses_reach_their_requests_in_any_order() {
        let (connection, _inbound, mut peer) = connect();
        let first = connection.request("first", json!({"n": 1}));
        let second = connection.request("second", Value::Null);
        let a = peer.receive().await;
        let b = peer.receive().await;
        assert_eq!(a["method"], "first");
        assert_eq!(a["params"], json!({"n": 1}));
        assert_eq!(b["method"], "second");
        assert!(b.get("params").is_none());
        assert_ne!(a["id"], b["id"]);
        // Answer the second one first.
        peer.send(json!({"jsonrpc": "2.0", "id": b["id"], "result": "two"}))
            .await;
        peer.send(json!({"jsonrpc": "2.0", "id": a["id"], "result": "one"}))
            .await;
        assert_eq!(second.wait(LONG).await, Ok(json!("two")));
        assert_eq!(first.wait(LONG).await, Ok(json!("one")));
    }

    #[tokio::test]
    async fn server_errors_are_reported_to_the_requester() {
        let (connection, _inbound, mut peer) = connect();
        let request = connection.request("textDocument/rename", json!({}));
        let sent = peer.receive().await;
        peer.send(json!({"jsonrpc": "2.0", "id": sent["id"], "error": {
            "code": -32602, "message": "Invalid name"
        }}))
        .await;
        assert_eq!(
            request.wait(LONG).await,
            Err(RequestError::Rpc(RpcError::new(
                rpc::INVALID_PARAMS,
                "Invalid name"
            )))
        );
    }

    #[tokio::test(start_paused = true)]
    async fn an_unanswered_request_times_out_and_is_cancelled() {
        let (connection, _inbound, mut peer) = connect();
        let request = connection.request("slow", Value::Null);
        let sent = peer.receive().await;
        assert_eq!(
            request.wait(Duration::from_secs(10)).await,
            Err(RequestError::Timeout)
        );
        let cancel = peer.receive().await;
        assert_eq!(cancel["method"], "$/cancelRequest");
        assert_eq!(cancel["params"]["id"], sent["id"]);
        // A late answer is dropped quietly and the connection keeps working.
        peer.send(json!({"jsonrpc": "2.0", "id": sent["id"], "result": 1}))
            .await;
        let next = connection.request("next", Value::Null);
        let sent = peer.receive().await;
        peer.send(json!({"jsonrpc": "2.0", "id": sent["id"], "result": 2}))
            .await;
        assert_eq!(next.wait(LONG).await, Ok(json!(2)));
    }

    #[tokio::test]
    async fn dropping_a_request_cancels_it_but_an_answered_one_does_not() {
        let (connection, _inbound, mut peer) = connect();
        let abandoned = connection.request("abandoned", Value::Null);
        let sent = peer.receive().await;
        drop(abandoned);
        let cancel = peer.receive().await;
        assert_eq!(cancel["method"], "$/cancelRequest");
        assert_eq!(cancel["params"]["id"], sent["id"]);

        let answered = connection.request("answered", Value::Null);
        let sent = peer.receive().await;
        peer.send(json!({"jsonrpc": "2.0", "id": sent["id"], "result": true}))
            .await;
        assert_eq!(answered.wait(LONG).await, Ok(json!(true)));
        connection.notify("marker", Value::Null);
        // No cancellation was sent in between.
        assert_eq!(peer.receive().await["method"], "marker");
    }

    #[tokio::test]
    async fn server_messages_arrive_in_order_and_can_be_answered() {
        let (connection, mut inbound, mut peer) = connect();
        peer.send(json!({"jsonrpc": "2.0", "method": "window/logMessage", "params": {"type": 3, "message": "hi"}}))
            .await;
        peer.send(json!({"jsonrpc": "2.0", "id": "cfg-1", "method": "workspace/configuration", "params": {"items": []}}))
            .await;
        peer.send(json!("this is not a message")).await;
        peer.send(json!({"jsonrpc": "2.0", "method": "last"})).await;
        assert_eq!(
            inbound.recv().await,
            Some(Inbound::Notification {
                method: "window/logMessage".into(),
                params: json!({"type": 3, "message": "hi"})
            })
        );
        let Some(Inbound::Request { id, method, .. }) = inbound.recv().await else {
            panic!("expected the configuration request");
        };
        assert_eq!(method, "workspace/configuration");
        connection.respond(id, Ok(json!([])));
        assert_eq!(
            peer.receive().await,
            json!({"jsonrpc": "2.0", "id": "cfg-1", "result": []})
        );
        // The malformed message was skipped.
        assert_eq!(
            inbound.recv().await,
            Some(Inbound::Notification {
                method: "last".into(),
                params: Value::Null
            })
        );
    }

    #[tokio::test]
    async fn a_dead_server_fails_waiting_and_later_requests() {
        let (connection, mut inbound, mut peer) = connect();
        let waiting = connection.request("never answered", Value::Null);
        peer.receive().await;
        drop(peer);
        assert_eq!(waiting.wait(LONG).await, Err(RequestError::Closed));
        assert!(matches!(inbound.recv().await, Some(Inbound::Closed(_))));
        let late = connection.request("too late", Value::Null);
        assert_eq!(late.wait(LONG).await, Err(RequestError::Closed));
        // Notifications to a closed connection are dropped without fuss.
        connection.notify("exit", Value::Null);
    }

    #[tokio::test]
    async fn closing_still_delivers_what_was_queued() {
        let (connection, _inbound, mut peer) = connect();
        connection.notify("exit", Value::Null);
        connection.close();
        assert_eq!(peer.receive().await["method"], "exit");
        // After that the server sees the end of its input.
        assert!(peer.frames.read().await.unwrap().is_none());
    }
}
