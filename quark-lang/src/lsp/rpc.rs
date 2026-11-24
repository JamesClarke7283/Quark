// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! JSON-RPC 2.0 messages as the Language Server Protocol uses them.

use serde_json::{Map, Value, json};

use super::framing::frame;

/// The server does not implement the method.
pub(crate) const METHOD_NOT_FOUND: i64 = -32601;
/// The parameters of a request are not what the method expects.
#[cfg(test)]
pub(crate) const INVALID_PARAMS: i64 = -32602;
/// The server cancelled the request itself.
pub(crate) const SERVER_CANCELLED: i64 = lsp_types::error_codes::SERVER_CANCELLED;
/// The document changed while the request was being answered.
pub(crate) const CONTENT_MODIFIED: i64 = lsp_types::error_codes::CONTENT_MODIFIED;
/// The request was cancelled on the client's demand.
pub(crate) const REQUEST_CANCELLED: i64 = lsp_types::error_codes::REQUEST_CANCELLED;

/// The `error` member of a response.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct RpcError {
    pub(crate) code: i64,
    pub(crate) message: String,
}

impl RpcError {
    pub(crate) fn new(code: i64, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    /// The answer to a request for a method Quark does not implement.
    pub(crate) fn method_not_found(method: &str) -> Self {
        Self::new(
            METHOD_NOT_FOUND,
            format!("Quark does not implement `{method}`"),
        )
    }
}

/// A message received from a language server.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Message {
    /// The answer to a request Quark sent.
    Response {
        id: i64,
        result: Result<Value, RpcError>,
    },
    /// A request the server makes; it must be answered with the same `id`,
    /// which is a number or a string of the server's choosing.
    Request {
        id: Value,
        method: String,
        params: Value,
    },
    /// A notification: no answer expected.
    Notification { method: String, params: Value },
}

/// Classify a message body. Returns a description of what is wrong with it
/// when it is not a message Quark can act on.
pub(crate) fn parse(body: &[u8]) -> Result<Message, String> {
    let value: Value = serde_json::from_slice(body).map_err(|e| format!("invalid JSON: {e}"))?;
    let Value::Object(mut object) = value else {
        return Err("not a JSON object".into());
    };
    let id = object.remove("id").filter(|id| !id.is_null());
    if let Some(method) = object.remove("method") {
        let Value::String(method) = method else {
            return Err("`method` is not a string".into());
        };
        let params = object.remove("params").unwrap_or(Value::Null);
        return Ok(match id {
            Some(id) => Message::Request { id, method, params },
            None => Message::Notification { method, params },
        });
    }
    let Some(id) = id else {
        // A response without an id reports a message of ours the server
        // could not even parse.
        let detail = object
            .get("error")
            .and_then(|error| error.get("message"))
            .and_then(Value::as_str)
            .unwrap_or("no id and no method");
        return Err(format!("unroutable response: {detail}"));
    };
    let id = match &id {
        Value::Number(number) => number.as_i64(),
        Value::String(text) => text.parse().ok(),
        _ => None,
    }
    .ok_or_else(|| format!("response with an id Quark never used: {id}"))?;
    let result = match object.remove("error").filter(|error| !error.is_null()) {
        Some(error) => Err(RpcError {
            code: error.get("code").and_then(Value::as_i64).unwrap_or(0),
            message: error
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("the server reported an error without a message")
                .to_owned(),
        }),
        None => Ok(object.remove("result").unwrap_or(Value::Null)),
    };
    Ok(Message::Response { id, result })
}

fn envelope() -> Map<String, Value> {
    let mut object = Map::new();
    object.insert("jsonrpc".into(), Value::from("2.0"));
    object
}

fn encode(object: Map<String, Value>) -> Vec<u8> {
    // A map of JSON values always serialises.
    frame(&serde_json::to_vec(&Value::Object(object)).unwrap_or_default())
}

/// A framed request. `params` is left out when it is `null`, which is how
/// parameterless methods such as `shutdown` are meant to be called.
pub(crate) fn request(id: i64, method: &str, params: Value) -> Vec<u8> {
    let mut object = envelope();
    object.insert("id".into(), Value::from(id));
    object.insert("method".into(), Value::from(method));
    if !params.is_null() {
        object.insert("params".into(), params);
    }
    encode(object)
}

/// A framed notification.
pub(crate) fn notification(method: &str, params: Value) -> Vec<u8> {
    let mut object = envelope();
    object.insert("method".into(), Value::from(method));
    if !params.is_null() {
        object.insert("params".into(), params);
    }
    encode(object)
}

/// A framed response to the server's request `id`.
pub(crate) fn response(id: Value, result: Result<Value, RpcError>) -> Vec<u8> {
    let mut object = envelope();
    object.insert("id".into(), id);
    match result {
        Ok(result) => {
            object.insert("result".into(), result);
        }
        Err(error) => {
            object.insert(
                "error".into(),
                json!({ "code": error.code, "message": error.message }),
            );
        }
    }
    encode(object)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn body(framed: &[u8]) -> Value {
        let at = framed.windows(4).position(|w| w == b"\r\n\r\n").unwrap() + 4;
        let header = std::str::from_utf8(&framed[..at]).unwrap();
        assert_eq!(
            header,
            format!("Content-Length: {}\r\n\r\n", framed.len() - at)
        );
        serde_json::from_slice(&framed[at..]).unwrap()
    }

    #[test]
    fn outgoing_messages_have_the_right_shape() {
        assert_eq!(
            body(&request(7, "textDocument/hover", json!({"a": 1}))),
            json!({"jsonrpc": "2.0", "id": 7, "method": "textDocument/hover", "params": {"a": 1}})
        );
        assert_eq!(
            body(&request(8, "shutdown", Value::Null)),
            json!({"jsonrpc": "2.0", "id": 8, "method": "shutdown"})
        );
        assert_eq!(
            body(&notification("exit", Value::Null)),
            json!({"jsonrpc": "2.0", "method": "exit"})
        );
        assert_eq!(
            body(&notification("initialized", json!({}))),
            json!({"jsonrpc": "2.0", "method": "initialized", "params": {}})
        );
        assert_eq!(
            body(&response(json!("req-1"), Ok(Value::Null))),
            json!({"jsonrpc": "2.0", "id": "req-1", "result": null})
        );
        assert_eq!(
            body(&response(json!(3), Err(RpcError::method_not_found("x/y")))),
            json!({"jsonrpc": "2.0", "id": 3, "error": {
                "code": -32601, "message": "Quark does not implement `x/y`"
            }})
        );
    }

    #[test]
    fn incoming_messages_are_classified() {
        assert_eq!(
            parse(br#"{"jsonrpc":"2.0","id":1,"result":{"ok":true}}"#),
            Ok(Message::Response {
                id: 1,
                result: Ok(json!({"ok": true}))
            })
        );
        // A `null` result and a missing one are the same thing.
        for body in [
            &br#"{"jsonrpc":"2.0","id":2,"result":null}"#[..],
            br#"{"jsonrpc":"2.0","id":2}"#,
            br#"{"jsonrpc":"2.0","id":"2","result":null,"error":null}"#,
        ] {
            assert_eq!(
                parse(body),
                Ok(Message::Response {
                    id: 2,
                    result: Ok(Value::Null)
                })
            );
        }
        assert_eq!(
            parse(
                br#"{"jsonrpc":"2.0","id":3,"error":{"code":-32801,"message":"content modified"}}"#
            ),
            Ok(Message::Response {
                id: 3,
                result: Err(RpcError::new(CONTENT_MODIFIED, "content modified"))
            })
        );
        assert_eq!(
            parse(br#"{"jsonrpc":"2.0","id":"abc","method":"workspace/configuration","params":{"items":[]}}"#),
            Ok(Message::Request {
                id: json!("abc"),
                method: "workspace/configuration".into(),
                params: json!({"items": []})
            })
        );
        assert_eq!(
            parse(br#"{"jsonrpc":"2.0","method":"$/progress","params":[1]}"#),
            Ok(Message::Notification {
                method: "$/progress".into(),
                params: json!([1])
            })
        );
        assert_eq!(
            parse(br#"{"jsonrpc":"2.0","method":"exit"}"#),
            Ok(Message::Notification {
                method: "exit".into(),
                params: Value::Null
            })
        );
    }

    #[test]
    fn malformed_messages_are_described_not_fatal() {
        assert!(parse(b"{").unwrap_err().contains("invalid JSON"));
        assert!(parse(b"[1,2]").unwrap_err().contains("not a JSON object"));
        assert!(
            parse(br#"{"method":5}"#)
                .unwrap_err()
                .contains("not a string")
        );
        assert!(
            parse(br#"{"id":null,"error":{"code":-32700,"message":"Parse error"}}"#)
                .unwrap_err()
                .contains("Parse error")
        );
        assert!(
            parse(br#"{"id":"x","result":1}"#)
                .unwrap_err()
                .contains("never used")
        );
        assert!(
            parse(br#"{"id":1.5,"result":1}"#)
                .unwrap_err()
                .contains("never used")
        );
    }
}
