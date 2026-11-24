// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! A mock backend for developing and reviewing the interface in a browser
//! (`trunk serve --features demo`). It answers the same commands as the
//! Tauri shell from canned data and emits a few scripted events, so every
//! panel has something realistic to show. Nothing here ships in the
//! application.

use std::{cell::RefCell, collections::HashMap, rc::Rc};

use quark_protocol::{Error, Result};
use serde_json::Value;

mod backend;
mod data;
mod extra;

pub use data::ROOT;

type Handler = Rc<dyn Fn(&Value)>;

thread_local! {
    static HANDLERS: RefCell<HashMap<&'static str, Vec<Handler>>> = RefCell::new(HashMap::new());
}

/// Register a listener for a backend event.
pub fn subscribe(event: &'static str, handler: Box<dyn Fn(&Value)>) {
    HANDLERS.with(|handlers| {
        handlers
            .borrow_mut()
            .entry(event)
            .or_default()
            .push(Rc::from(handler))
    });
}

/// Deliver an event to the interface, as the backend would.
pub fn emit<T: serde::Serialize>(event: &str, payload: &T) {
    let Ok(value) = serde_json::to_value(payload) else {
        return;
    };
    let listeners: Vec<Handler> =
        HANDLERS.with(|handlers| handlers.borrow().get(event).cloned().unwrap_or_default());
    for listener in listeners {
        listener(&value);
    }
}

/// Answer a command.
pub async fn invoke(command: &str, args: Value) -> Result<Value> {
    // A little latency keeps loading states honest.
    crate::util::sleep(12).await;
    extra::handle(command, &args)
        .or_else(|| backend::handle(command, &args))
        .unwrap_or_else(|| {
            Err(Error::unsupported(format!(
                "`{command}` is not part of the demo"
            )))
        })
}
