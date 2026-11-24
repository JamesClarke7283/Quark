// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! The bridge to the backend.
//!
//! This is the only module that touches `window.__TAURI__`, the IPC object
//! the Tauri runtime injects into the webview. It is bound with plain
//! `#[wasm_bindgen] extern` declarations — no JavaScript is written or
//! bundled (see AGENTS.md).
//!
//! With the `demo` feature the bridge is replaced by an in-process mock
//! backend, so the interface can run in an ordinary browser.

use quark_protocol::{Error, Result};
use serde::{Serialize, de::DeserializeOwned};

#[cfg(not(feature = "demo"))]
mod tauri {
    use wasm_bindgen::prelude::*;

    #[wasm_bindgen]
    extern "C" {
        #[wasm_bindgen(js_namespace = ["window", "__TAURI__", "core"], js_name = invoke, catch)]
        pub async fn invoke(command: &str, args: JsValue) -> Result<JsValue, JsValue>;

        #[wasm_bindgen(js_namespace = ["window", "__TAURI__", "event"], js_name = listen, catch)]
        pub async fn listen(
            event: &str,
            handler: &Closure<dyn FnMut(JsValue)>,
        ) -> Result<JsValue, JsValue>;
    }
}

/// Call a backend command. `args` is an object whose fields are the
/// command's parameters (snake_case, as declared in `src-tauri`).
#[cfg(not(feature = "demo"))]
pub async fn invoke<A, R>(command: &str, args: &A) -> Result<R>
where
    A: Serialize + ?Sized,
    R: DeserializeOwned,
{
    let serializer = serde_wasm_bindgen::Serializer::json_compatible();
    let args = args.serialize(&serializer).map_err(|error| {
        Error::invalid(format!(
            "Could not encode the arguments of {command}: {error}"
        ))
    })?;
    match tauri::invoke(command, args).await {
        Ok(value) => serde_wasm_bindgen::from_value(value)
            .map_err(|error| Error::other(format!("Unexpected answer from {command}: {error}"))),
        Err(error) => Err(decode_error(command, error)),
    }
}

#[cfg(not(feature = "demo"))]
fn decode_error(command: &str, error: wasm_bindgen::JsValue) -> Error {
    if let Ok(error) = serde_wasm_bindgen::from_value::<Error>(error.clone()) {
        return error;
    }
    match error.as_string() {
        Some(message) => Error::other(message),
        None => Error::other(format!("{command} failed")),
    }
}

/// Subscribe to a backend event for the lifetime of the application.
#[cfg(not(feature = "demo"))]
pub fn on<T>(event: &'static str, handler: impl Fn(T) + 'static)
where
    T: DeserializeOwned + 'static,
{
    use wasm_bindgen::prelude::*;

    let closure = Closure::<dyn FnMut(JsValue)>::new(move |message: JsValue| {
        let payload =
            js_sys::Reflect::get(&message, &JsValue::from_str("payload")).unwrap_or(JsValue::NULL);
        match serde_wasm_bindgen::from_value::<T>(payload) {
            Ok(payload) => handler(payload),
            Err(error) => log::warn!("Ignoring a malformed `{event}` event: {error}"),
        }
    });
    wasm_bindgen_futures::spawn_local(async move {
        if tauri::listen(event, &closure).await.is_err() {
            log::error!("Could not subscribe to `{event}` events");
        }
        // The subscription lives as long as the window does.
        closure.forget();
    });
}

#[cfg(feature = "demo")]
pub async fn invoke<A, R>(command: &str, args: &A) -> Result<R>
where
    A: Serialize + ?Sized,
    R: DeserializeOwned,
{
    let args = serde_json::to_value(args).map_err(|error| {
        Error::invalid(format!(
            "Could not encode the arguments of {command}: {error}"
        ))
    })?;
    let value = crate::demo::invoke(command, args).await?;
    serde_json::from_value(value)
        .map_err(|error| Error::other(format!("Unexpected answer from {command}: {error}")))
}

#[cfg(feature = "demo")]
pub fn on<T>(event: &'static str, handler: impl Fn(T) + 'static)
where
    T: DeserializeOwned + 'static,
{
    crate::demo::subscribe(
        event,
        Box::new(
            move |payload| match serde_json::from_value::<T>(payload.clone()) {
                Ok(payload) => handler(payload),
                Err(error) => log::warn!("Ignoring a malformed `{event}` event: {error}"),
            },
        ),
    );
}

/// A command that takes no arguments.
pub async fn call<R: DeserializeOwned>(command: &str) -> Result<R> {
    invoke(command, &serde_json::Value::Object(serde_json::Map::new())).await
}
