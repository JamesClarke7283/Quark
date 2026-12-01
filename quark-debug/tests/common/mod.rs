// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! Shared helpers for the end-to-end tests: an event recorder, conveniences
//! for driving a session, and process inspection.

#![allow(dead_code)]

use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};

use parking_lot::Mutex;
use quark_debug::DebugService;
use quark_protocol::{
    debug::{
        BreakpointStatus, DebugEvent, DebugEventEnvelope, DebugSessionId, OutputCategory,
        SourceBreakpoint, StackFrame, Variable,
    },
    events::{self, EventSink},
};

/// How long any single thing in a test may take before it is a failure.
pub const PATIENCE: Duration = Duration::from_secs(60);

/// Collects every debug event in the order it was emitted.
#[derive(Default)]
pub struct Recorder {
    events: Mutex<Vec<DebugEventEnvelope>>,
}

impl EventSink for Recorder {
    fn emit(&self, event: &str, payload: serde_json::Value) {
        assert_eq!(event, events::DEBUG_EVENT);
        let envelope: DebugEventEnvelope =
            serde_json::from_value(payload).expect("a debug event envelope");
        self.events.lock().push(envelope);
    }
}

impl Recorder {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// The events of `session` so far.
    pub fn events(&self, session: DebugSessionId) -> Vec<DebugEvent> {
        self.events
            .lock()
            .iter()
            .filter(|envelope| envelope.session == session)
            .map(|envelope| envelope.event.clone())
            .collect()
    }

    /// Wait until an event of `session` at or after index `from` satisfies
    /// `matches`; returns the index after it, and the event.
    pub async fn wait_for(
        &self,
        session: DebugSessionId,
        from: usize,
        what: &str,
        matches: impl Fn(&DebugEvent) -> bool,
    ) -> (usize, DebugEvent) {
        let deadline = Instant::now() + PATIENCE;
        loop {
            let events = self.events(session);
            if let Some((index, event)) = events
                .iter()
                .enumerate()
                .skip(from)
                .find(|(_, event)| matches(event))
            {
                return (index + 1, event.clone());
            }
            // A session that ended will not produce what is waited for.
            let ended = events
                .iter()
                .any(|event| matches!(event, DebugEvent::Ended));
            assert!(
                !ended && Instant::now() < deadline,
                "{} while waiting for {what}; events so far: {events:#?}",
                if ended {
                    "the session ended"
                } else {
                    "timed out"
                }
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    /// Wait for the next `Stopped` at or after `from`.
    pub async fn wait_stopped(&self, session: DebugSessionId, from: usize) -> (usize, Stop) {
        let (next, event) = self
            .wait_for(session, from, "the program to stop", |event| {
                matches!(event, DebugEvent::Stopped { .. })
            })
            .await;
        match event {
            DebugEvent::Stopped {
                reason,
                description,
                thread,
                frame,
            } => (
                next,
                Stop {
                    reason,
                    description,
                    thread,
                    frame,
                },
            ),
            other => unreachable!("{other:?}"),
        }
    }

    /// Wait for `Ended`. Unlike [`Recorder::wait_for`] this does not mind
    /// that the session ends.
    pub async fn wait_ended(&self, session: DebugSessionId) -> Vec<DebugEvent> {
        let deadline = Instant::now() + PATIENCE;
        loop {
            let events = self.events(session);
            if events
                .iter()
                .any(|event| matches!(event, DebugEvent::Ended))
            {
                return events;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for the session to end; events so far: {events:#?}"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    /// All console text of `session` in `category` so far.
    pub fn output(&self, session: DebugSessionId, category: OutputCategory) -> String {
        self.events(session)
            .into_iter()
            .filter_map(|event| match event {
                DebugEvent::Output { category: c, text } if c == category => Some(text),
                _ => None,
            })
            .collect()
    }

    /// Wait until the console text of `category` contains `needle`.
    pub async fn wait_output(
        &self,
        session: DebugSessionId,
        category: OutputCategory,
        needle: &str,
    ) {
        let deadline = Instant::now() + PATIENCE;
        while !self.output(session, category).contains(needle) {
            assert!(
                Instant::now() < deadline,
                "timed out waiting for {needle:?} in {category:?}; events: {:#?}",
                self.events(session)
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    /// The error messages of `session` so far.
    pub fn errors(&self, session: DebugSessionId) -> Vec<String> {
        self.events(session)
            .into_iter()
            .filter_map(|event| match event {
                DebugEvent::Error { message } => Some(message),
                _ => None,
            })
            .collect()
    }

    /// The latest breakpoint statuses reported for `path`.
    pub fn breakpoints(
        &self,
        session: DebugSessionId,
        path: &str,
    ) -> Option<Vec<BreakpointStatus>> {
        self.events(session)
            .into_iter()
            .rev()
            .find_map(|event| match event {
                DebugEvent::Breakpoints {
                    path: p,
                    breakpoints,
                } if p == path => Some(breakpoints),
                _ => None,
            })
    }
}

/// The contents of a `Stopped` event.
#[derive(Debug, Clone)]
pub struct Stop {
    pub reason: String,
    pub description: Option<String>,
    pub thread: Option<i64>,
    pub frame: Option<StackFrame>,
}

impl Stop {
    /// The zero-based line the program stopped on, which must be in `path`.
    pub fn line_in(&self, path: &Path) -> u32 {
        let frame = self
            .frame
            .as_ref()
            .unwrap_or_else(|| panic!("the stop has no frame: {self:?}"));
        assert_eq!(
            frame.path.as_deref().map(Path::new),
            Some(path),
            "stopped somewhere else: {self:?}"
        );
        frame.line
    }
}

/// Assert the life cycle every session must follow: `Started` first,
/// `Ended` exactly once and last, at most one `Exited` and only before
/// `Ended`, and never two `Running` or two `Stopped`… without the other in
/// between is allowed for `Stopped` (several threads), but `Running` must
/// alternate.
pub fn assert_well_formed(events: &[DebugEvent]) {
    assert!(
        matches!(events.first(), Some(DebugEvent::Started { .. })),
        "the first event must be Started: {events:#?}"
    );
    assert!(
        matches!(events.last(), Some(DebugEvent::Ended)),
        "the last event must be Ended: {events:#?}"
    );
    let count = |matches: fn(&DebugEvent) -> bool| events.iter().filter(|e| matches(e)).count();
    assert_eq!(
        count(|e| matches!(e, DebugEvent::Started { .. })),
        1,
        "{events:#?}"
    );
    assert_eq!(count(|e| matches!(e, DebugEvent::Ended)), 1, "{events:#?}");
    assert!(
        count(|e| matches!(e, DebugEvent::Exited { .. })) <= 1,
        "{events:#?}"
    );
    let mut running = false;
    for event in events {
        match event {
            DebugEvent::Running { .. } => {
                assert!(!running, "Running twice in a row: {events:#?}");
                running = true;
            }
            DebugEvent::Stopped { .. } => {
                running = false;
            }
            _ => {}
        }
    }
}

/// A plain breakpoint on a zero-based line.
pub fn breakpoint(line: u32) -> SourceBreakpoint {
    SourceBreakpoint {
        line,
        condition: None,
        hit_condition: None,
        log_message: None,
        enabled: true,
    }
}

/// The zero-based line of `source` that contains `marker`.
pub fn line_of(source: &str, marker: &str) -> u32 {
    let line = source
        .lines()
        .position(|line| line.contains(marker))
        .unwrap_or_else(|| panic!("the fixture has no line containing {marker:?}"));
    u32::try_from(line).unwrap()
}

/// The variable called `name`, which must be in `variables`.
pub fn variable<'a>(variables: &'a [Variable], name: &str) -> &'a Variable {
    variables
        .iter()
        .find(|variable| variable.name == name)
        .unwrap_or_else(|| panic!("no variable {name:?} among {variables:#?}"))
}

/// Every variable of every scope of `frame` that is cheap to list.
pub async fn locals(service: &DebugService, session: DebugSessionId, frame: i64) -> Vec<Variable> {
    let mut all = Vec::new();
    for scope in service.scopes(session, frame).await.expect("scopes") {
        if scope.expensive || scope.name == "Globals" || scope.name == "Global" {
            continue;
        }
        all.extend(
            service
                .variables(session, scope.variables_ref)
                .await
                .unwrap_or_else(|error| panic!("variables of {scope:?}: {error}")),
        );
    }
    all
}

/// Whether a process with this id exists (zombies count: they are exactly
/// what must not be left behind).
#[cfg(target_os = "linux")]
pub fn process_exists(pid: u32) -> bool {
    Path::new(&format!("/proc/{pid}")).exists()
}

/// The ids of the processes whose command line contains every one of
/// `needles`.
#[cfg(target_os = "linux")]
pub fn processes_with(needles: &[&str]) -> Vec<u32> {
    let mut found = Vec::new();
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return found;
    };
    for entry in entries.flatten() {
        let Ok(pid) = entry.file_name().to_string_lossy().parse::<u32>() else {
            continue;
        };
        if pid == std::process::id() {
            continue;
        }
        let Ok(raw) = std::fs::read(entry.path().join("cmdline")) else {
            continue;
        };
        let command_line = String::from_utf8_lossy(&raw).replace('\0', " ");
        if needles.iter().all(|needle| command_line.contains(needle)) {
            found.push(pid);
        }
    }
    found
}

/// Wait until none of `pids` exists any more.
#[cfg(target_os = "linux")]
pub async fn assert_gone(pids: &[u32], what: &str) {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let left: Vec<u32> = pids
            .iter()
            .copied()
            .filter(|pid| process_exists(*pid))
            .collect();
        if left.is_empty() {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "{what}: processes {left:?} are still there (of {pids:?})"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// A unique word to put on a debuggee's command line so that its process
/// can be found.
pub fn unique_token(test: &str) -> String {
    use std::sync::atomic::{AtomicU32, Ordering};
    static NEXT: AtomicU32 = AtomicU32::new(0);
    format!(
        "quark-test-{test}-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    )
}

/// The canonical form of a path, as debuggers report it: links resolved,
/// and on Windows without the `\\?\` prefix `std::fs::canonicalize` puts in
/// front, which no debugger or runtime understands (Node fails to start a
/// script named that way).
pub fn real(path: &Path) -> PathBuf {
    dunce::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

/// Wait, without an async runtime, until none of `pids` exists any more.
#[cfg(target_os = "linux")]
pub fn assert_gone_blocking(pids: &[u32], what: &str) {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let left: Vec<u32> = pids
            .iter()
            .copied()
            .filter(|pid| process_exists(*pid))
            .collect();
        if left.is_empty() {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "{what}: processes {left:?} are still there (of {pids:?})"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// A runtime of the test's own, for tests about what happens when it goes
/// away.
pub fn own_runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("a Tokio runtime")
}
