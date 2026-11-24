// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! What every debug session has in common, whichever back end runs it: its
//! identity and state, the order of the events it emits, the reason it ends,
//! and the breakpoints the user has set.

use std::{collections::BTreeMap, path::Path, sync::Arc};

use parking_lot::Mutex;
use quark_protocol::{
    debug::{
        BreakpointStatus, DebugEvent, DebugEventEnvelope, DebugSessionId, DebugSessionInfo,
        OutputCategory, SessionState, SourceBreakpoint, StackFrame,
    },
    events::{self, EventSink},
};
use tokio::sync::watch;

use crate::util::PathMapper;

/// The text that, sent as input, means "end of input": the character a
/// terminal sends for Ctrl-D.
pub(crate) const END_OF_INPUT: &str = "\u{4}";

/// Why a session is coming to an end. The first reason raised wins.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum EndReason {
    /// The debuggee finished on its own.
    Finished,
    /// The user stopped the session.
    Stopped,
    /// The debugger went away without saying goodbye.
    Disconnected,
    /// Something went wrong; the message is shown to the user.
    Failed(String),
}

/// The identity, state and event stream of one debug session.
///
/// Every event of a session goes through here, under one lock, which is what
/// guarantees their order: `Started` first, `Running` before each `Stopped`,
/// `Exited` at most once, and `Ended` exactly once and last — nothing is
/// emitted after it, whatever a late task still tries to report.
pub(crate) struct SessionCore {
    id: DebugSessionId,
    sink: Arc<dyn EventSink>,
    state: Mutex<CoreState>,
    end: watch::Sender<Option<EndReason>>,
    finished: watch::Sender<bool>,
    /// Translation between the editor's and the debugger's path spelling.
    pub(crate) paths: PathMapper,
}

struct CoreState {
    info: DebugSessionInfo,
    /// `Exited` has been emitted.
    exited: bool,
}

impl SessionCore {
    /// A new session in the `Starting` state. Nothing is emitted yet.
    pub(crate) fn new(
        id: DebugSessionId,
        name: &str,
        adapter: &str,
        sink: Arc<dyn EventSink>,
        workspace_root: Option<&Path>,
    ) -> Arc<Self> {
        Arc::new(Self {
            id,
            sink,
            state: Mutex::new(CoreState {
                info: DebugSessionInfo {
                    id,
                    name: name.to_owned(),
                    adapter: adapter.to_owned(),
                    state: SessionState::Starting,
                },
                exited: false,
            }),
            end: watch::channel(None).0,
            finished: watch::channel(false).0,
            paths: PathMapper::new(workspace_root),
        })
    }

    /// The session's id.
    pub(crate) fn id(&self) -> DebugSessionId {
        self.id
    }

    /// The session as the UI sees it right now.
    pub(crate) fn info(&self) -> DebugSessionInfo {
        self.state.lock().info.clone()
    }

    /// The session's current state.
    pub(crate) fn state(&self) -> SessionState {
        self.state.lock().info.state
    }

    fn send(&self, state: &CoreState, event: DebugEvent) {
        if state.info.state == SessionState::Ended && !matches!(event, DebugEvent::Ended) {
            return;
        }
        log::trace!("debug session {}: {event:?}", self.id);
        events::emit(
            self.sink.as_ref(),
            events::DEBUG_EVENT,
            &DebugEventEnvelope {
                session: self.id,
                event,
            },
        );
    }

    /// Announce the session. Called once, right after it is registered.
    pub(crate) fn started(&self) {
        let state = self.state.lock();
        let info = state.info.clone();
        self.send(&state, DebugEvent::Started { info });
    }

    /// Forward text to the debug console. Empty text is dropped.
    pub(crate) fn output(&self, category: OutputCategory, text: impl Into<String>) {
        let text = text.into();
        if text.is_empty() {
            return;
        }
        let state = self.state.lock();
        self.send(&state, DebugEvent::Output { category, text });
    }

    /// Report a failure the user has to see.
    pub(crate) fn error(&self, message: impl Into<String>) {
        let state = self.state.lock();
        self.send(
            &state,
            DebugEvent::Error {
                message: message.into(),
            },
        );
    }

    /// Report new breakpoint statuses for a file.
    pub(crate) fn breakpoints(&self, path: &str, breakpoints: Vec<BreakpointStatus>) {
        let state = self.state.lock();
        self.send(
            &state,
            DebugEvent::Breakpoints {
                path: path.to_owned(),
                breakpoints,
            },
        );
    }

    /// The debuggee runs. Emits `Running` unless it was known to be running
    /// already; returns whether the state changed.
    pub(crate) fn set_running(&self, thread: Option<i64>) -> bool {
        let mut state = self.state.lock();
        match state.info.state {
            SessionState::Running | SessionState::Ended => false,
            SessionState::Starting | SessionState::Stopped => {
                state.info.state = SessionState::Running;
                self.send(&state, DebugEvent::Running { thread });
                true
            }
        }
    }

    /// The debuggee stopped. A stop reported before the launch was confirmed
    /// is preceded by the `Running` the UI was promised.
    pub(crate) fn set_stopped(
        &self,
        reason: &str,
        description: Option<String>,
        thread: Option<i64>,
        frame: Option<StackFrame>,
    ) {
        let mut state = self.state.lock();
        match state.info.state {
            SessionState::Ended => return,
            SessionState::Starting => {
                state.info.state = SessionState::Running;
                self.send(&state, DebugEvent::Running { thread: None });
            }
            SessionState::Running | SessionState::Stopped => {}
        }
        state.info.state = SessionState::Stopped;
        self.send(
            &state,
            DebugEvent::Stopped {
                reason: reason.to_owned(),
                description,
                thread,
                frame,
            },
        );
    }

    /// The debuggee is gone. Emits `Exited` the first time only.
    pub(crate) fn exited(&self, code: Option<i32>) {
        let mut state = self.state.lock();
        if state.exited || state.info.state == SessionState::Ended {
            return;
        }
        state.exited = true;
        self.send(&state, DebugEvent::Exited { code });
    }

    /// Whether `Exited` has been emitted.
    #[cfg(test)]
    pub(crate) fn has_exited(&self) -> bool {
        self.state.lock().exited
    }

    /// The session is over. Emits `Ended` the first time only and wakes
    /// everyone waiting for the end.
    pub(crate) fn finish(&self) {
        {
            let mut state = self.state.lock();
            if state.info.state == SessionState::Ended {
                return;
            }
            state.info.state = SessionState::Ended;
            self.send(&state, DebugEvent::Ended);
        }
        self.end.send_if_modified(|reason| {
            if reason.is_none() {
                *reason = Some(EndReason::Finished);
                true
            } else {
                false
            }
        });
        self.finished.send_replace(true);
    }

    /// Whether `Ended` has been emitted.
    #[cfg(test)]
    pub(crate) fn is_finished(&self) -> bool {
        *self.finished.borrow()
    }

    /// Ask the session to wind down. Returns false when it was already
    /// ending for another reason, which is kept.
    pub(crate) fn request_end(&self, reason: EndReason) -> bool {
        self.end.send_if_modified(|current| {
            if current.is_none() {
                *current = Some(reason);
                true
            } else {
                false
            }
        })
    }

    /// Why the session is ending, if it is.
    pub(crate) fn end_reason(&self) -> Option<EndReason> {
        self.end.borrow().clone()
    }

    /// Wait until the session has been asked to end.
    pub(crate) async fn wait_end(&self) -> EndReason {
        let mut rx = self.end.subscribe();
        loop {
            if let Some(reason) = rx.borrow_and_update().clone() {
                return reason;
            }
            if rx.changed().await.is_err() {
                return EndReason::Disconnected;
            }
        }
    }

    /// Wait until `Ended` has been emitted.
    pub(crate) async fn wait_finished(&self) {
        let mut rx = self.finished.subscribe();
        while !*rx.borrow_and_update() {
            if rx.changed().await.is_err() {
                return;
            }
        }
    }
}

/// The breakpoints the user has set, by source file. They outlive debug
/// sessions: every new session starts with all of them.
#[derive(Default)]
pub(crate) struct BreakpointStore {
    files: Mutex<BTreeMap<String, Vec<SourceBreakpoint>>>,
}

impl BreakpointStore {
    /// Replace the breakpoints of `path`; an empty list forgets the file.
    pub(crate) fn set(&self, path: &str, breakpoints: Vec<SourceBreakpoint>) {
        let mut files = self.files.lock();
        if breakpoints.is_empty() {
            files.remove(path);
        } else {
            files.insert(path.to_owned(), breakpoints);
        }
    }

    /// The breakpoints of `path`.
    pub(crate) fn get(&self, path: &str) -> Vec<SourceBreakpoint> {
        self.files.lock().get(path).cloned().unwrap_or_default()
    }

    /// Every file with its breakpoints.
    pub(crate) fn snapshot(&self) -> BTreeMap<String, Vec<SourceBreakpoint>> {
        self.files.lock().clone()
    }
}

/// The status of a breakpoint no debugger has looked at (or will look at).
pub(crate) fn unverified(breakpoint: &SourceBreakpoint, message: Option<&str>) -> BreakpointStatus {
    BreakpointStatus {
        requested_line: breakpoint.line,
        line: breakpoint.line,
        verified: false,
        message: message.map(str::to_owned),
    }
}

/// The frame the editor should jump to when the program stops: the newest
/// one with a source file on disk — or, for an exception, the newest one in
/// the workspace, which is where the user's own code called into the
/// dependency that threw.
pub(crate) fn frame_to_show(
    frames: &[StackFrame],
    workspace_root: Option<&Path>,
    prefer_workspace: bool,
) -> Option<StackFrame> {
    let with_source = || frames.iter().filter(|frame| frame.path.is_some());
    if prefer_workspace && let Some(root) = workspace_root {
        let in_workspace = with_source().find(|frame| {
            frame.path.as_deref().is_some_and(|path| {
                let path = Path::new(path);
                path.starts_with(root)
                    && !path
                        .components()
                        .any(|part| part.as_os_str() == "node_modules")
            })
        });
        if let Some(frame) = in_workspace {
            return Some(frame.clone());
        }
    }
    with_source().next().cloned()
}

/// Containers with more children than this are shown as ranges rather than
/// in one piece: a million-element array would otherwise freeze the session
/// and the UI alike.
pub(crate) const FLAT_CHILD_LIMIT: u64 = 200;

/// How many children, or sub-ranges, one range holds at most.
const RANGE_FANOUT: u64 = 100;

/// Split the children `start..end` of a large container into ranges.
///
/// `None` when the span is small enough to show directly. Otherwise each
/// returned `(start, end)` (end exclusive) covers a power of one hundred
/// items, so that at most a hundred ranges are returned and each of them can
/// be split the same way again.
pub(crate) fn child_ranges(start: u64, end: u64) -> Option<Vec<(u64, u64)>> {
    let count = end.saturating_sub(start);
    if count <= FLAT_CHILD_LIMIT {
        return None;
    }
    let mut size = RANGE_FANOUT;
    while count.div_ceil(size) > RANGE_FANOUT {
        size = size.saturating_mul(RANGE_FANOUT);
    }
    let mut ranges = Vec::new();
    let mut from = start;
    while from < end {
        let to = from.saturating_add(size).min(end);
        ranges.push((from, to));
        from = to;
    }
    Some(ranges)
}

/// The label of a range of children: `[100 … 199]`.
pub(crate) fn range_label(start: u64, end: u64) -> String {
    format!("[{start} … {}]", end.saturating_sub(1))
}

#[cfg(test)]
pub(crate) mod testing {
    //! An event sink that records what a session emits, for tests.

    use std::{
        sync::Arc,
        time::{Duration, Instant},
    };

    use parking_lot::Mutex;
    use quark_protocol::{
        debug::{DebugEvent, DebugEventEnvelope, DebugSessionId},
        events::{self, EventSink},
    };

    /// Collects every debug event in the order it was emitted.
    #[derive(Default)]
    pub(crate) struct Recorder {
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
        /// A new, empty recorder.
        pub(crate) fn new() -> Arc<Self> {
            Arc::new(Self::default())
        }

        /// The events of `session` so far.
        pub(crate) fn events(&self, session: DebugSessionId) -> Vec<DebugEvent> {
            self.events
                .lock()
                .iter()
                .filter(|envelope| envelope.session == session)
                .map(|envelope| envelope.event.clone())
                .collect()
        }

        /// Wait until an event of `session` at or after index `from`
        /// satisfies `matches`; returns the index after it, and the event.
        pub(crate) async fn wait_for(
            &self,
            session: DebugSessionId,
            from: usize,
            what: &str,
            matches: impl Fn(&DebugEvent) -> bool,
        ) -> (usize, DebugEvent) {
            let deadline = Instant::now() + Duration::from_secs(20);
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
                assert!(
                    Instant::now() < deadline,
                    "timed out waiting for {what}; events so far: {events:#?}"
                );
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        }

        /// All console text of `session` in `category` so far.
        pub(crate) fn output(
            &self,
            session: DebugSessionId,
            category: quark_protocol::debug::OutputCategory,
        ) -> String {
            self.events(session)
                .into_iter()
                .filter_map(|event| match event {
                    DebugEvent::Output { category: c, text } if c == category => Some(text),
                    _ => None,
                })
                .collect()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{testing::Recorder, *};

    fn core(recorder: &Arc<Recorder>) -> Arc<SessionCore> {
        SessionCore::new(7, "Demo", "gdb", recorder.clone(), None)
    }

    #[test]
    fn events_follow_the_documented_order() {
        let recorder = Recorder::new();
        let core = core(&recorder);
        assert_eq!(core.state(), SessionState::Starting);
        core.started();
        core.output(OutputCategory::Console, "building\n");
        core.output(OutputCategory::Console, "");
        assert!(core.set_running(None));
        assert!(!core.set_running(Some(1)), "already running");
        core.set_stopped("breakpoint", None, Some(1), None);
        assert_eq!(core.state(), SessionState::Stopped);
        assert!(core.set_running(Some(1)));
        core.exited(Some(0));
        core.exited(Some(3));
        assert!(core.has_exited());
        core.finish();
        core.finish();
        // Nothing gets through once the session is over.
        core.output(OutputCategory::Stdout, "late");
        core.error("late");
        core.set_stopped("pause", None, None, None);
        assert!(!core.set_running(None));
        core.exited(None);
        core.breakpoints("/a", Vec::new());

        assert_eq!(
            recorder.events(7),
            vec![
                DebugEvent::Started {
                    info: DebugSessionInfo {
                        id: 7,
                        name: "Demo".into(),
                        adapter: "gdb".into(),
                        state: SessionState::Starting,
                    }
                },
                DebugEvent::Output {
                    category: OutputCategory::Console,
                    text: "building\n".into()
                },
                DebugEvent::Running { thread: None },
                DebugEvent::Stopped {
                    reason: "breakpoint".into(),
                    description: None,
                    thread: Some(1),
                    frame: None
                },
                DebugEvent::Running { thread: Some(1) },
                DebugEvent::Exited { code: Some(0) },
                DebugEvent::Ended,
            ]
        );
        assert_eq!(core.state(), SessionState::Ended);
        assert_eq!(core.info().state, SessionState::Ended);
        assert!(core.is_finished());
    }

    #[test]
    fn a_stop_before_the_launch_is_confirmed_is_preceded_by_running() {
        let recorder = Recorder::new();
        let core = core(&recorder);
        core.set_stopped("entry", Some("at the start".into()), Some(1), None);
        // The launch confirmation that arrives afterwards changes nothing.
        assert!(!matches!(core.state(), SessionState::Running));
        let events = recorder.events(7);
        assert_eq!(events.len(), 2);
        assert_eq!(events[0], DebugEvent::Running { thread: None });
        assert!(matches!(&events[1], DebugEvent::Stopped { reason, .. } if reason == "entry"));
    }

    #[tokio::test]
    async fn the_first_reason_to_end_wins() {
        let recorder = Recorder::new();
        let core = core(&recorder);
        assert_eq!(core.end_reason(), None);
        let waiter = {
            let core = core.clone();
            tokio::spawn(async move { core.wait_end().await })
        };
        assert!(core.request_end(EndReason::Stopped));
        assert!(!core.request_end(EndReason::Failed("too late".into())));
        assert_eq!(waiter.await.unwrap(), EndReason::Stopped);
        assert_eq!(core.end_reason(), Some(EndReason::Stopped));

        let finished = {
            let core = core.clone();
            tokio::spawn(async move { core.wait_finished().await })
        };
        core.finish();
        finished.await.unwrap();
        // Waiting after the fact returns at once.
        core.wait_finished().await;
        assert_eq!(core.wait_end().await, EndReason::Stopped);
    }

    #[tokio::test]
    async fn finishing_without_a_reason_counts_as_finished() {
        let recorder = Recorder::new();
        let core = core(&recorder);
        core.finish();
        assert_eq!(core.wait_end().await, EndReason::Finished);
    }

    #[test]
    fn the_store_keeps_breakpoints_per_file() {
        let store = BreakpointStore::default();
        let at = |line| SourceBreakpoint {
            line,
            enabled: true,
            ..Default::default()
        };
        store.set("/w/a.rs", vec![at(3), at(9)]);
        store.set("/w/b.rs", vec![at(1)]);
        assert_eq!(store.get("/w/a.rs"), vec![at(3), at(9)]);
        assert_eq!(store.get("/w/none.rs"), Vec::new());
        assert_eq!(store.snapshot().len(), 2);
        store.set("/w/a.rs", Vec::new());
        assert_eq!(store.snapshot().keys().collect::<Vec<_>>(), ["/w/b.rs"]);
        assert_eq!(
            unverified(&at(4), Some("why")),
            BreakpointStatus {
                requested_line: 4,
                line: 4,
                verified: false,
                message: Some("why".into())
            }
        );
    }

    #[test]
    fn large_containers_are_split_into_ranges_of_a_hundred() {
        assert_eq!(child_ranges(0, 0), None);
        assert_eq!(child_ranges(0, 200), None);
        assert_eq!(
            child_ranges(0, 250),
            Some(vec![(0, 100), (100, 200), (200, 250)])
        );
        // Ten thousand items: a hundred ranges of a hundred.
        let ranges = child_ranges(0, 10_000).unwrap();
        assert_eq!(ranges.len(), 100);
        assert_eq!(ranges[0], (0, 100));
        assert_eq!(ranges[99], (9_900, 10_000));
        // One more and the ranges grow to ten thousand each.
        let ranges = child_ranges(0, 10_001).unwrap();
        assert_eq!(ranges, vec![(0, 10_000), (10_000, 10_001)]);
        // A range is split again relative to its own start.
        let inner = child_ranges(20_000, 30_000).unwrap();
        assert_eq!(inner.len(), 100);
        assert_eq!(inner[0], (20_000, 20_100));
        assert_eq!(child_ranges(20_000, 20_100), None);
        // Absurd sizes neither overflow nor loop forever.
        let huge = child_ranges(0, u64::MAX).unwrap();
        assert!(huge.len() <= 100);
        assert_eq!(huge.last().unwrap().1, u64::MAX);
        assert_eq!(child_ranges(10, 5), None);
        assert_eq!(range_label(100, 200), "[100 … 199]");
    }
}
