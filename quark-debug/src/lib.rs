// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! Debugging for Quark: a Debug Adapter Protocol client and a native
//! inspector bridge for Node and Bun.
//!
//! [`DebugService`] is the whole public surface. It starts debug sessions,
//! keeps the user's breakpoints across them, and answers the requests of a
//! debugger UI — continue, pause, step, call stack, scopes, variables,
//! evaluation, program input — in the types of [`quark_protocol::debug`].
//! Everything that happens on its own (output, stops, the end of a session)
//! is emitted as [`quark_protocol::events::DEBUG_EVENT`].
//!
//! # Two mechanisms, one service
//!
//! * **Debug adapters.** Native programs, Python and Go are debugged by
//!   existing debuggers that speak the Debug Adapter Protocol: GDB (`gdb
//!   --interpreter=dap`, through `rust-gdb` for Rust programs so that the
//!   standard library's pretty-printers load), `lldb-dap`, CodeLLDB,
//!   debugpy and Delve (`dlv dap`, which builds the Go package it is given
//!   and connects to a socket of Quark's). The client for that protocol
//!   lives in this crate.
//! * **The inspector bridge.** JavaScript and TypeScript need no adapter:
//!   Node (and Bun) are started with `--inspect-brk`, and this crate speaks
//!   their inspector protocol over a WebSocket directly.
//!
//! None of these tools is needed to build Quark. They are looked up when a
//! session starts, and a missing one ends the session with an `Error` event
//! that says what to install. [`DebugService::adapters`] lists them for a
//! settings page.
//!
//! # The life of a session
//!
//! `Started` → `Output` (the pre-launch build, the debugger's own remarks,
//! the program's standard streams) → `Running` → `Stopped` → `Running` → …
//! → `Exited` → `Ended`. `Ended` is always the last event of a session and
//! is emitted exactly once, whatever happened — the debugger crashing
//! included — and by then every process the session started is gone.
//!
//! A few points that hold for every debugger:
//!
//! * Lines and columns are zero-based.
//! * The `frame` of a `Stopped` event is the newest frame whose source file
//!   exists on disk; when the stop is an exception, a frame in the workspace
//!   is preferred over one inside a library.
//! * Frame ids and `variables_ref` handles are valid until the program runs
//!   again.
//! * The program's output never arrives before the `Running` that precedes
//!   it, and all of it arrives before `Exited`.
//! * Paths are reported the way the workspace was opened, even when
//!   compilers and runtimes resolve a symbolic link above it.
//!
//! # The program's standard streams
//!
//! A debugger that cannot give the program an input is of little use for
//! anything interactive, so each mechanism is set up to keep the program's
//! streams in Quark's hands:
//!
//! * for native programs on Unix, Quark creates a pseudo-terminal and has
//!   the debugger run the program on it (standard output and standard error
//!   arrive as one stream, as on any terminal; `TERM` is set to `dumb`
//!   because the debug console is plain text);
//! * debugpy is asked to launch through its "terminal" mode, in which the
//!   client runs the launcher: Quark runs it with pipes;
//! * Delve sends what a Go program prints as events and hands its own
//!   standard input, a pipe of Quark's, on to the program;
//! * Node and Bun are Quark's own child processes.
//!
//! On Windows, GDB and the LLDB adapters capture the program's output
//! themselves and the program has no input.
//!
//! # The debug console
//!
//! [`DebugService::evaluate`] with the `repl` context evaluates an
//! expression of the program's language everywhere. Native debuggers
//! understand their own commands there as well; to keep `n` from stepping
//! the program when a variable called `n` was meant, Quark requires a
//! backtick in front of a debugger command: `` `info registers ``.

mod adapters;
mod cargo;
mod dap;
mod inspector;
mod launch;
mod prelaunch;
mod process;
#[cfg(unix)]
mod pty;
#[cfg(not(unix))]
mod pty {
    //! Pseudo-terminals are a Unix facility; elsewhere the type exists so
    //! that the sessions need no conditional code, but has no values.

    use std::{io, sync::Arc};

    use tokio::task::JoinHandle;

    use crate::session::SessionCore;

    /// Never constructed on this platform.
    pub(crate) enum Pty {}

    impl Pty {
        pub(crate) fn open() -> io::Result<Pty> {
            Err(io::ErrorKind::Unsupported.into())
        }

        pub(crate) fn slave_name(&self) -> &str {
            match *self {}
        }

        pub(crate) fn spawn_reader(&self, _core: Arc<SessionCore>) -> JoinHandle<()> {
            match *self {}
        }

        pub(crate) fn settle(&self) {
            match *self {}
        }

        pub(crate) async fn write_all(&self, _bytes: &[u8]) -> io::Result<()> {
            match *self {}
        }
    }
}
mod rpc;
mod service;
mod session;
mod util;

pub use service::DebugService;
