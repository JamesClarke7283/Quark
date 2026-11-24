// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! What can go wrong with a request to a debugger, whichever protocol it is
//! sent over.

use std::time::Duration;

use quark_protocol::{Error, ErrorKind};
use serde_json::Value;

/// Why a request got no usable answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum RequestError {
    /// The debugger answered with a failure; this is its message.
    Failed(String),
    /// The debugger did not answer in time.
    TimedOut {
        /// The request that went unanswered.
        command: String,
        /// How long it was waited for.
        after: Duration,
    },
    /// The connection to the debugger is gone.
    Closed,
}

impl RequestError {
    /// True when the debugger itself turned the request down, which means
    /// it is still there and its state has not changed.
    pub(crate) fn is_refusal(&self) -> bool {
        matches!(self, RequestError::Failed(_))
    }
}

impl std::fmt::Display for RequestError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RequestError::Failed(message) => f.write_str(message),
            RequestError::TimedOut { command, after } => write!(
                f,
                "The debugger did not answer `{command}` within {}.",
                describe(*after)
            ),
            RequestError::Closed => f.write_str("The debug session has ended."),
        }
    }
}

impl From<RequestError> for Error {
    fn from(error: RequestError) -> Self {
        let kind = match error {
            RequestError::Closed => ErrorKind::Cancelled,
            RequestError::Failed(_) | RequestError::TimedOut { .. } => ErrorKind::Other,
        };
        Error::new(kind, error.to_string())
    }
}

/// The result of a request to a debugger.
pub(crate) type Response<T = Value> = std::result::Result<T, RequestError>;

/// A duration in words, for messages: `15 seconds`, `40 ms`.
pub(crate) fn describe(timeout: Duration) -> String {
    let seconds = timeout.as_secs_f64();
    if seconds >= 1.0 {
        let whole = seconds.round() as u64;
        format!("{whole} second{}", if whole == 1 { "" } else { "s" })
    } else {
        format!("{} ms", timeout.as_millis())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_errors_become_protocol_errors() {
        let refused = RequestError::Failed("No symbol 'x' in current context".into());
        assert!(refused.is_refusal());
        let error = Error::from(refused);
        assert_eq!(error.kind, ErrorKind::Other);
        assert_eq!(error.message, "No symbol 'x' in current context");

        let late = RequestError::TimedOut {
            command: "stackTrace".into(),
            after: Duration::from_secs(15),
        };
        assert!(!late.is_refusal());
        assert_eq!(
            Error::from(late).message,
            "The debugger did not answer `stackTrace` within 15 seconds."
        );

        let gone = RequestError::Closed;
        assert!(!gone.is_refusal());
        let error = Error::from(gone);
        assert_eq!(error.kind, ErrorKind::Cancelled);
        assert_eq!(error.message, "The debug session has ended.");
    }

    #[test]
    fn durations_are_described_in_words() {
        assert_eq!(describe(Duration::from_secs(10)), "10 seconds");
        assert_eq!(describe(Duration::from_secs(1)), "1 second");
        assert_eq!(describe(Duration::from_millis(1400)), "1 second");
        assert_eq!(describe(Duration::from_millis(40)), "40 ms");
    }
}
