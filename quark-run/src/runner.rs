// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! Running tasks in pseudo-terminals.

use std::{
    collections::HashSet,
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicU32, Ordering},
    },
    time::Instant,
};

use parking_lot::Mutex;
use quark_protocol::{
    Error, Result,
    events::{self, EventSink},
    task::{TaskFinished, TaskRun, TaskSpec},
    term::TermOptions,
};
use quark_term::Terminals;

use crate::{
    tools::{self, Tools},
    util,
};

#[derive(Default)]
struct Shared {
    running: Vec<TaskRun>,
    /// Runs the user stopped, so their end is reported as cancelled.
    cancelled: HashSet<u32>,
    /// Runs that ended before they were recorded as running.
    finished: HashSet<u32>,
}

/// Runs build, run and test tasks. Each task gets a pseudo-terminal: its
/// output arrives as terminal data for [`TaskRun::term_id`], so colours and
/// progress bars work as they do in a terminal.
pub struct Tasks {
    terminals: Terminals,
    events: Arc<dyn EventSink>,
    shared: Arc<Mutex<Shared>>,
    next_id: AtomicU32,
}

impl Tasks {
    pub fn new(terminals: Terminals, events: Arc<dyn EventSink>) -> Tasks {
        Tasks {
            terminals,
            events,
            shared: Arc::default(),
            next_id: AtomicU32::new(1),
        }
    }

    /// Start `task` in a pseudo-terminal of the given size.
    ///
    /// Emits [`events::TASK_STARTED`] now and [`events::TASK_FINISHED`] when
    /// it ends. A program that is not installed is an
    /// [`ErrorKind::MissingTool`](quark_protocol::ErrorKind::MissingTool)
    /// error that says how to get it.
    pub fn run(
        &self,
        task: TaskSpec,
        cols: u16,
        rows: u16,
        default_cwd: Option<&Path>,
    ) -> Result<TaskRun> {
        if task.program.trim().is_empty() {
            return Err(Error::invalid(format!(
                "The task “{}” has no command.",
                task.label
            )));
        }
        let program = Path::new(&task.program);
        let is_path = program.components().count() > 1;
        if !is_path && Tools::system().find(&task.program).is_none() {
            return Err(tools::missing_tool(&task.program));
        }
        let run_id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let started = Instant::now();
        let options = TermOptions {
            cwd: task.cwd.clone(),
            program: Some(task.program.clone()),
            args: task.args.clone(),
            env: task.env.clone(),
            cols,
            rows,
            title: Some(task.label.clone()),
        };
        let (events, shared) = (Arc::clone(&self.events), Arc::clone(&self.shared));
        let on_exit = Box::new(move |term_id, exit_code: Option<i32>| {
            let cancelled = {
                let mut shared = shared.lock();
                shared.running.retain(|run| run.run_id != run_id);
                shared.finished.insert(run_id);
                shared.cancelled.remove(&run_id)
            };
            events::emit(
                events.as_ref(),
                events::TASK_FINISHED,
                &TaskFinished {
                    run_id,
                    term_id,
                    exit_code,
                    duration_ms: started.elapsed().as_millis() as u64,
                    cancelled,
                },
            );
        });
        let info = self
            .terminals
            .spawn_with(options, default_cwd, Some(on_exit))?;
        let run = TaskRun {
            run_id,
            term_id: info.id,
            task,
            started_ms: util::now_ms(),
        };
        // Announce the start before anything else can be said about the run.
        events::emit(self.events.as_ref(), events::TASK_STARTED, &run);
        let mut shared = self.shared.lock();
        if !shared.finished.remove(&run_id) {
            shared.running.push(run.clone());
        }
        Ok(run)
    }

    /// Stop a running task: its whole process tree is killed, and its
    /// [`events::TASK_FINISHED`] says `cancelled`.
    pub fn stop(&self, run_id: u32) -> Result<()> {
        let term_id = {
            let mut shared = self.shared.lock();
            let Some(run) = shared.running.iter().find(|run| run.run_id == run_id) else {
                return Ok(());
            };
            let term_id = run.term_id;
            shared.cancelled.insert(run_id);
            term_id
        };
        self.terminals.kill(term_id)
    }

    /// The tasks that are running now.
    pub fn running(&self) -> Vec<TaskRun> {
        self.shared.lock().running.clone()
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::{sync::mpsc, time::Duration};

    use quark_protocol::task::TaskKind;

    use super::*;

    struct Channel(Mutex<mpsc::Sender<(String, serde_json::Value)>>);
    impl EventSink for Channel {
        fn emit(&self, event: &str, payload: serde_json::Value) {
            let _ = self.0.lock().send((event.to_owned(), payload));
        }
    }

    fn task(program: &str, args: &[&str]) -> TaskSpec {
        TaskSpec {
            id: "t".into(),
            label: "Test task".into(),
            kind: TaskKind::Run,
            program: program.into(),
            args: args.iter().map(|arg| (*arg).to_owned()).collect(),
            ..TaskSpec::default()
        }
    }

    fn wait_for(
        rx: &mpsc::Receiver<(String, serde_json::Value)>,
        event: &str,
    ) -> serde_json::Value {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let (name, payload) = rx
                .recv_timeout(left)
                .unwrap_or_else(|_| panic!("no `{event}` event"));
            if name == event {
                return payload;
            }
        }
    }

    #[test]
    fn a_task_starts_prints_and_finishes_with_its_exit_code() {
        let (tx, rx) = mpsc::channel();
        let events: Arc<dyn EventSink> = Arc::new(Channel(Mutex::new(tx)));
        let tasks = Tasks::new(Terminals::new(Arc::clone(&events)), events);
        let run = tasks
            .run(
                task("sh", &["-c", "echo quark-output; exit 3"]),
                80,
                24,
                None,
            )
            .unwrap();

        let started = wait_for(&rx, events::TASK_STARTED);
        assert_eq!(started["run_id"], run.run_id);
        let finished = wait_for(&rx, events::TASK_FINISHED);
        assert_eq!(finished["exit_code"], 3);
        assert_eq!(finished["cancelled"], false);
        assert!(tasks.running().is_empty());
    }

    #[test]
    fn stopping_a_task_reports_it_as_cancelled() {
        let (tx, rx) = mpsc::channel();
        let events: Arc<dyn EventSink> = Arc::new(Channel(Mutex::new(tx)));
        let tasks = Tasks::new(Terminals::new(Arc::clone(&events)), events);
        let run = tasks.run(task("sleep", &["30"]), 80, 24, None).unwrap();
        wait_for(&rx, events::TASK_STARTED);
        assert_eq!(tasks.running().len(), 1);
        tasks.stop(run.run_id).unwrap();
        let finished = wait_for(&rx, events::TASK_FINISHED);
        assert_eq!(finished["cancelled"], true);
    }

    #[test]
    fn a_missing_program_says_how_to_get_it() {
        let events: Arc<dyn EventSink> = Arc::new(events::NullSink);
        let tasks = Tasks::new(Terminals::new(Arc::clone(&events)), events);
        let error = tasks
            .run(task("definitely-not-installed-quark", &[]), 80, 24, None)
            .unwrap_err();
        assert_eq!(error.kind, quark_protocol::ErrorKind::MissingTool);
        let error = tasks.run(task("", &[]), 80, 24, None).unwrap_err();
        assert_eq!(error.kind, quark_protocol::ErrorKind::InvalidInput);
    }
}
