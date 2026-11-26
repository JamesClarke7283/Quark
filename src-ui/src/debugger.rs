// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! The debugger's interface: the Run and debug panel (call stack,
//! variables, watches, breakpoints), the Debug console and the commands
//! that drive a session.

use std::collections::{BTreeMap, HashMap, HashSet};

use leptos::prelude::*;
use quark_protocol::{
    Pos, Range,
    debug::{
        DebugEvent, DebugEventEnvelope, DebugSessionId, DebugThread, OutputCategory, Scope,
        SessionState, SourceBreakpoint, StackFrame, Variable,
    },
    events,
    settings::PanelId,
};
use quark_ui_kit::{
    ipc,
    prelude::*,
    ui::misc::Section,
    util::{file_name, relative_path, spawn},
};

/// Console lines kept; older ones scroll away.
const MAX_CONSOLE: usize = 4000;

/// One entry of the debug console.
#[derive(Clone, PartialEq)]
struct ConsoleLine {
    id: u64,
    /// `out`, `err`, `info`, `input`, `result` or `error`.
    kind: &'static str,
    text: String,
}

/// A watch expression and what it last evaluated to.
#[derive(Clone, PartialEq)]
struct Watch {
    expression: String,
    value: Option<Result<String, String>>,
}

/// What the debugger panels show, kept while they are hidden.
#[derive(Clone, Copy)]
pub struct Debugger {
    console: RwSignal<Vec<ConsoleLine>>,
    threads: RwSignal<Vec<DebugThread>>,
    frames: RwSignal<Vec<StackFrame>>,
    /// The frame whose variables are shown.
    frame: RwSignal<Option<i64>>,
    scopes: RwSignal<Vec<Scope>>,
    /// Children fetched so far, by `variables_ref`.
    children: RwSignal<HashMap<i64, Vec<Variable>>>,
    /// The `variables_ref`s that are expanded.
    expanded: RwSignal<HashSet<i64>>,
    watches: RwSignal<Vec<Watch>>,
    next_line: StoredValue<u64>,
    /// Incremented whenever the stopped state or chosen frame changes so
    /// answers to earlier requests are dropped.
    stop_gen: StoredValue<u64>,
    stack_open: RwSignal<bool>,
    variables_open: RwSignal<bool>,
    watch_open: RwSignal<bool>,
    breakpoints_open: RwSignal<bool>,
}

pub fn use_debugger() -> Debugger {
    expect_context::<Debugger>()
}

impl Debugger {
    /// Create the state, follow the debugger's events and register the
    /// debugging commands.
    pub fn provide(app: App) -> Debugger {
        let debugger = Debugger {
            console: RwSignal::new(Vec::new()),
            threads: RwSignal::new(Vec::new()),
            frames: RwSignal::new(Vec::new()),
            frame: RwSignal::new(None),
            scopes: RwSignal::new(Vec::new()),
            children: RwSignal::new(HashMap::new()),
            expanded: RwSignal::new(HashSet::new()),
            watches: RwSignal::new(Vec::new()),
            next_line: StoredValue::new(0),
            stop_gen: StoredValue::new(0),
            stack_open: RwSignal::new(true),
            variables_open: RwSignal::new(true),
            watch_open: RwSignal::new(true),
            breakpoints_open: RwSignal::new(true),
        };
        provide_context(debugger);
        ipc::on::<DebugEventEnvelope>(events::DEBUG_EVENT, move |envelope| {
            let session = envelope.session;
            match envelope.event {
                DebugEvent::Started { info } => {
                    debugger.console.set(Vec::new());
                    debugger.log(
                        "info",
                        format!("Debugging {} with {}.", info.name, info.adapter),
                    );
                }
                DebugEvent::Output { category, text } => {
                    let kind = match category {
                        OutputCategory::Stdout => "out",
                        OutputCategory::Stderr => "err",
                        OutputCategory::Console => "info",
                        OutputCategory::Important => "error",
                    };
                    debugger.log(kind, text);
                }
                DebugEvent::Exited { code } => {
                    debugger.log(
                        "info",
                        match code {
                            Some(code) => format!("The program exited with code {code}."),
                            None => "The program ended.".to_owned(),
                        },
                    );
                }
                DebugEvent::Error { message } => debugger.log("error", message),
                DebugEvent::Stopped { thread, .. } => debugger.refresh(app, session, thread),
                DebugEvent::Running { .. } | DebugEvent::Ended => debugger.clear_stop(),
                DebugEvent::Breakpoints { .. } => {}
            }
        });
        // Whatever changes the breakpoints — a click in the gutter, the
        // folder's last session coming back, lines moving under them — the
        // debugger hears about the files that differ from what it was last
        // told. Updates are serialised so rapid edits never land out of order.
        let told = StoredValue::new(BTreeMap::<String, Vec<SourceBreakpoint>>::new());
        let syncing = StoredValue::new(false);
        Effect::new(move |_| {
            app.breakpoints.track();
            if syncing.get_value() {
                return;
            }
            syncing.set_value(true);
            spawn(async move {
                loop {
                    let now = app.breakpoints.get_untracked();
                    let before = told.get_value();
                    let mut changed: Vec<(String, Vec<SourceBreakpoint>)> = now
                        .iter()
                        .filter(|(path, list)| before.get(*path) != Some(*list))
                        .map(|(path, list)| (path.clone(), list.clone()))
                        .collect();
                    changed.extend(
                        before
                            .keys()
                            .filter(|path| !now.contains_key(*path))
                            .map(|path| (path.clone(), Vec::new())),
                    );
                    if changed.is_empty() {
                        syncing.set_value(false);
                        return;
                    }
                    told.set_value(now);
                    for (path, list) in changed {
                        if let Err(error) = api::debug_set_breakpoints(&path, &list).await {
                            app.error("Could not set the breakpoints", &error);
                        }
                    }
                }
            });
        });
        app.register_all(commands(app, debugger));
        debugger
    }

    fn log(self, kind: &'static str, text: impl Into<String>) {
        let text = text.into();
        if text.is_empty() {
            return;
        }
        let id = self.next_line.get_value();
        self.next_line.set_value(id + 1);
        self.console.update(|lines| {
            // Output arrives in pieces; keep pieces of one stream together.
            match lines.last_mut() {
                Some(last)
                    if last.kind == kind
                        && matches!(kind, "out" | "err")
                        && !last.text.ends_with('\n') =>
                {
                    last.text.push_str(&text);
                }
                _ => lines.push(ConsoleLine { id, kind, text }),
            }
            if lines.len() > MAX_CONSOLE {
                let excess = lines.len() - MAX_CONSOLE;
                lines.drain(..excess);
            }
        });
    }

    fn bump_stop(self) -> u64 {
        let next = self.stop_gen.get_value().wrapping_add(1);
        self.stop_gen.set_value(next);
        next
    }

    fn clear_stop(self) {
        self.bump_stop();
        self.frames.set(Vec::new());
        self.threads.set(Vec::new());
        self.scopes.set(Vec::new());
        self.children.set(HashMap::new());
        self.frame.set(None);
    }

    /// The program stopped: read where, and what is in scope there.
    fn refresh(self, app: App, session: DebugSessionId, thread: Option<i64>) {
        let stop = self.bump_stop();
        spawn(async move {
            let threads = api::debug_threads(session).await.unwrap_or_default();
            if self.stop_gen.get_value() != stop {
                return;
            }
            let thread = thread
                .or_else(|| threads.first().map(|thread| thread.id))
                .unwrap_or(1);
            self.threads.set(threads);
            let frames = api::debug_stack(session, thread).await.unwrap_or_default();
            if self.stop_gen.get_value() != stop {
                return;
            }
            // Show the newest frame that has source, as the editor does.
            let top = frames
                .iter()
                .find(|frame| frame.path.is_some())
                .or(frames.first())
                .map(|frame| frame.id);
            self.frames.set(frames);
            // References are only good until the program runs again.
            self.children.set(HashMap::new());
            self.expanded.set(HashSet::new());
            self.select_frame(app, session, top);
        });
    }

    fn select_frame(self, app: App, session: DebugSessionId, frame: Option<i64>) {
        let stop = self.bump_stop();
        self.frame.set(frame);
        let Some(frame) = frame else {
            self.scopes.set(Vec::new());
            return;
        };
        spawn(async move {
            let scopes = api::debug_scopes(session, frame).await.unwrap_or_default();
            if self.stop_gen.get_value() != stop {
                return;
            }
            // The first scope (locals) is open from the start.
            if let Some(first) = scopes.first().filter(|scope| !scope.expensive) {
                self.expanded.update(|expanded| {
                    expanded.insert(first.variables_ref);
                });
            }
            let open: Vec<i64> = self.expanded.with_untracked(|expanded| {
                scopes
                    .iter()
                    .map(|scope| scope.variables_ref)
                    .filter(|reference| expanded.contains(reference))
                    .collect()
            });
            self.scopes.set(scopes);
            for reference in open {
                self.load(session, reference);
            }
            self.evaluate_watches(app, session);
        });
    }

    fn load(self, session: DebugSessionId, reference: i64) {
        let stop = self.stop_gen.get_value();
        spawn(async move {
            let variables = api::debug_variables(session, reference)
                .await
                .unwrap_or_default();
            if self.stop_gen.get_value() != stop {
                return;
            }
            self.children.update(|children| {
                children.insert(reference, variables);
            });
        });
    }

    fn toggle(self, session: DebugSessionId, reference: i64) {
        let opened = self.expanded.try_update(|expanded| {
            if expanded.remove(&reference) {
                false
            } else {
                expanded.insert(reference);
                true
            }
        });
        if opened == Some(true)
            && !self
                .children
                .with_untracked(|children| children.contains_key(&reference))
        {
            self.load(session, reference);
        }
    }

    fn evaluate_watches(self, _app: App, session: DebugSessionId) {
        let stop = self.stop_gen.get_value();
        let frame = self.frame.get_untracked();
        let expressions: Vec<String> = self.watches.with_untracked(|watches| {
            watches
                .iter()
                .map(|watch| watch.expression.clone())
                .collect()
        });
        for expression in expressions {
            spawn(async move {
                let value = api::debug_evaluate(session, frame, &expression, "watch")
                    .await
                    .map(|result| result.result)
                    .map_err(|error| error.message);
                if self.stop_gen.get_value() != stop {
                    return;
                }
                self.watches.update(|watches| {
                    if let Some(watch) = watches
                        .iter_mut()
                        .find(|watch| watch.expression == expression)
                    {
                        watch.value = Some(value);
                    }
                });
            });
        }
    }

    /// Evaluate what was typed into the console, or send it to the
    /// program's input when the program is running.
    fn submit(self, app: App, text: String) {
        let text = text.trim_end().to_owned();
        if text.is_empty() {
            return;
        }
        let Some((session, stopped)) = app.debug.with_untracked(|debug| {
            debug
                .active_session()
                .map(|session| (session.id, debug.is_stopped()))
        }) else {
            self.log("error", "Nothing is being debugged.");
            return;
        };
        self.log("input", text.clone());
        let frame = self.frame.get_untracked();
        spawn(async move {
            if stopped {
                match api::debug_evaluate(session, frame, &text, "repl").await {
                    Ok(result) => self.log("result", result.result),
                    Err(error) => self.log("error", error.message),
                }
            } else if let Err(error) = api::debug_send_input(session, &format!("{text}\n")).await {
                self.log("error", error.message);
            }
        });
    }
}

/// The active session and the thread to act on.
fn target(app: App) -> Option<(DebugSessionId, i64)> {
    app.debug.with_untracked(|debug| {
        let session = debug.active_session()?.id;
        let thread = debug
            .stopped
            .as_ref()
            .and_then(|stopped| stopped.thread)
            .unwrap_or(1);
        Some((session, thread))
    })
}

fn start(app: App) {
    let Some(spec) = untrack(|| app.current_run_target()).and_then(|task| task.debug) else {
        app.info("There is nothing to debug here yet. Open a Rust, Python, JavaScript or TypeScript program.");
        return;
    };
    spawn(async move {
        // The debugger works from what is on disk.
        if !app.save_all().await {
            return;
        }
        if let Err(error) = api::debug_start(&spec).await {
            app.error("Could not start debugging", &error);
        }
    });
}

fn commands(app: App, debugger: Debugger) -> Vec<Command> {
    fn step<F, Fut>(app: App, what: &'static str, call: F)
    where
        F: FnOnce(DebugSessionId, i64) -> Fut + 'static,
        Fut: std::future::Future<Output = quark_protocol::Result<()>> + 'static,
    {
        let Some((session, thread)) = target(app) else {
            return;
        };
        spawn(async move {
            if let Err(error) = call(session, thread).await {
                app.error(what, &error);
            }
        });
    }
    vec![
        Command::new("debug.start", "Debug", "Start debugging", move || {
            start(app)
        })
        .icon("bug_report")
        .keys("F5"),
        Command::new("debug.continue", "Debug", "Continue", move || {
            step(app, "Could not continue", |session, thread| async move {
                api::debug_resume(session, Some(thread)).await
            });
        })
        .icon("resume")
        .keys("F5")
        .when(When::Debugging),
        Command::new("debug.pause", "Debug", "Pause", move || {
            step(app, "Could not pause", |session, thread| async move {
                api::debug_pause(session, Some(thread)).await
            });
        })
        .icon("pause")
        .keys("F6")
        .when(When::Debugging),
        Command::new("debug.stepOver", "Debug", "Step over", move || {
            step(app, "Could not step", |session, thread| async move {
                api::debug_step_over(session, thread).await
            });
        })
        .icon("step_over")
        .keys("F10")
        .when(When::Debugging),
        Command::new("debug.stepInto", "Debug", "Step into", move || {
            step(app, "Could not step", |session, thread| async move {
                api::debug_step_into(session, thread).await
            });
        })
        .icon("step_into")
        .keys("F11")
        .when(When::Debugging),
        Command::new("debug.stepOut", "Debug", "Step out", move || {
            step(app, "Could not step", |session, thread| async move {
                api::debug_step_out(session, thread).await
            });
        })
        .icon("step_out")
        .keys("Shift+F11")
        .when(When::Debugging),
        Command::new("debug.restart", "Debug", "Restart debugging", move || {
            let Some((session, _)) = target(app) else {
                return;
            };
            spawn(async move {
                if let Err(error) = api::debug_restart(session).await {
                    app.error("Could not restart", &error);
                }
            });
        })
        .icon("restart_alt")
        .keys("Mod+Shift+F5")
        .when(When::Debugging),
        Command::new("debug.stop", "Debug", "Stop debugging", move || {
            let Some((session, _)) = target(app) else {
                return;
            };
            spawn(async move {
                if let Err(error) = api::debug_stop(session).await {
                    app.error("Could not stop debugging", &error);
                }
            });
        })
        .icon("stop")
        .keys("Shift+F5")
        .when(When::Debugging),
        Command::new(
            "debug.addWatch",
            "Debug",
            "Add a watch expression",
            move || {
                quark_ui_kit::ui::dialog::prompt(
                    app,
                    "Watch an expression",
                    "Expression",
                    "",
                    "Watch",
                    None,
                    move |expression| {
                        let expression = expression.trim().to_owned();
                        if expression.is_empty() {
                            return;
                        }
                        debugger.watches.update(|watches| {
                            if !watches.iter().any(|watch| watch.expression == expression) {
                                watches.push(Watch {
                                    expression,
                                    value: None,
                                });
                            }
                        });
                        if let Some((session, _)) = target(app)
                            .filter(|_| app.debug.with_untracked(|debug| debug.is_stopped()))
                        {
                            debugger.evaluate_watches(app, session);
                        }
                        app.reveal_panel(PanelId::Debug);
                    },
                );
            },
        )
        .icon("visibility"),
        Command::new(
            "debug.removeAllBreakpoints",
            "Debug",
            "Remove all breakpoints",
            move || app.breakpoints.set(Default::default()),
        )
        .icon("delete_sweep"),
    ]
}

/// The row of buttons that drives a session.
#[component]
fn Toolbar() -> impl IntoView {
    let app = use_app();
    let stopped = Signal::derive(move || app.debug.with(|debug| debug.is_stopped()));
    let running = Signal::derive(move || !stopped.get());
    let button = move |icon: &'static str,
                       label: &'static str,
                       command: &'static str,
                       disabled: Signal<bool>| {
        view! {
            <IconButton
                icon=icon
                label=label
                keys=Signal::derive(move || app.key_label(command))
                disabled=disabled
                tip_side="bottom"
                on_click=move |_| { app.exec(command); }
            />
        }
    };
    view! {
        <div class="mx-2 mb-2 flex flex-none items-center justify-between rounded-full bg-surface-container-high px-1.5 py-1">
            <Show
                when=move || stopped.get()
                fallback=move || button("pause", "Pause", "debug.pause", Signal::stored(false))
            >
                {button("resume", "Continue", "debug.continue", Signal::stored(false))}
            </Show>
            {button("step_over", "Step over", "debug.stepOver", running)}
            {button("step_into", "Step into", "debug.stepInto", running)}
            {button("step_out", "Step out", "debug.stepOut", running)}
            {button("restart_alt", "Restart", "debug.restart", Signal::stored(false))}
            {button("stop", "Stop", "debug.stop", Signal::stored(false))}
        </div>
    }
}

/// One variable and, when it is expanded, its children.
fn variable_view(
    debugger: Debugger,
    session: DebugSessionId,
    variable: Variable,
    depth: usize,
) -> AnyView {
    let reference = variable.variables_ref;
    let expandable = reference != 0;
    let open = expandable
        && debugger
            .expanded
            .with(|expanded| expanded.contains(&reference));
    let children = open.then(|| {
        match debugger.children.with(|children| children.get(&reference).cloned()) {
            Some(variables) => variables.into_iter().map(|child| variable_view(debugger, session, child, depth + 1)).collect_view().into_any(),
            None => view! { <div class="py-1" style=format!("padding-left:{}rem", 2.0 + depth as f64 * 0.875)><Spinner /></div> }.into_any(),
        }
    });
    let tip = match &variable.type_name {
        Some(kind) if !kind.is_empty() => format!("{}: {kind}", variable.name),
        _ => variable.name.clone(),
    };
    view! {
        <div
            class="row state h-auto min-h-6 items-start gap-1 py-0.5 font-mono text-xs"
            class:cursor-pointer=expandable
            style=format!("padding-left:{}rem", 0.375 + depth as f64 * 0.875)
            data-tip=tip
            on:click=move |_| {
                if expandable {
                    debugger.toggle(session, reference);
                }
            }
        >
            <span
                class="icon flex-none text-[1rem] text-on-surface-variant transition-transform duration-200"
                style:transform=if open { "rotate(90deg)" } else { "none" }
                style:visibility=if expandable { "visible" } else { "hidden" }
                aria-hidden="true"
            >
                "chevron_right"
            </span>
            <span class="flex-none" style="color:var(--color-tok-property)">{variable.name.clone()}</span>
            <span class="flex-none text-on-surface-variant">"="</span>
            <span class="selectable min-w-0 flex-1 break-all whitespace-pre-wrap">{variable.value.clone()}</span>
        </div>
        {children}
    }
    .into_any()
}

#[component]
pub fn DebugPanel() -> impl IntoView {
    let app = use_app();
    let debugger = use_debugger();
    let active = Memo::new(move |_| app.debug.with(|debug| debug.active_session().cloned()));
    let session =
        Signal::derive(move || active.with(|active| active.as_ref().map(|session| session.id)));
    let root = Signal::derive(move || {
        app.workspace.with(|workspace| {
            workspace
                .as_ref()
                .map(|w| w.root.clone())
                .unwrap_or_default()
        })
    });
    let detail = Signal::derive(move || {
        active.with(|active| match active {
            Some(session) => match session.state {
                SessionState::Starting => format!("{} \u{2013} starting", session.name),
                SessionState::Running => format!("{} \u{2013} running", session.name),
                SessionState::Stopped => format!("{} \u{2013} paused", session.name),
                SessionState::Ended => String::new(),
            },
            None => String::new(),
        })
    });
    let can_debug = Memo::new(move |_| {
        app.current_run_target()
            .is_some_and(|task| task.debug.is_some())
    });
    let breakpoint_count = Signal::derive(move || {
        Some(
            app.breakpoints
                .with(|all| all.values().map(Vec::len).sum::<usize>()),
        )
    });

    view! {
        <PanelHeader title="Run and debug" detail=detail />
        <Show
            when=move || active.with(Option::is_some)
            fallback=move || {
                view! {
                    <div class="flex flex-none flex-col gap-2 px-3 pb-3">
                        <Button
                            label="Start debugging"
                            kind=ButtonKind::Filled
                            icon="bug_report"
                            disabled=Signal::derive(move || !can_debug.get())
                            tip="Start debugging (F5)"
                            on_click=move |_| { app.exec("debug.start"); }
                        />
                        <p class="text-xs text-on-surface-variant">
                            {move || {
                                if can_debug.get() {
                                    "Set breakpoints by clicking next to a line number, then start. Quark builds the program first."
                                } else {
                                    "Open a Rust, Python, JavaScript or TypeScript program to debug it. Debug targets can also be described in .quark/tasks.toml."
                                }
                            }}
                        </p>
                    </div>
                }
            }
        >
            <Toolbar />
        </Show>
        {move || {
            app.debug
                .with(|debug| debug.stopped.clone())
                .map(|stopped| {
                    let what = stopped.description.clone().filter(|text| !text.is_empty()).unwrap_or_else(|| match stopped.reason.as_str() {
                        "breakpoint" => "Paused on a breakpoint".to_owned(),
                        "step" => "Paused after a step".to_owned(),
                        "exception" => "Paused on an exception".to_owned(),
                        "pause" => "Paused".to_owned(),
                        "entry" => "Paused at the start of the program".to_owned(),
                        other => format!("Paused ({other})"),
                    });
                    let alarming = stopped.reason == "exception";
                    view! {
                        <p
                            class="mx-2 mb-2 flex-none rounded-md px-3 py-2 text-xs"
                            class=(["bg-error-container", "text-on-error-container"], alarming)
                            class=(["bg-tertiary-container", "text-on-tertiary-container"], !alarming)
                        >
                            {what}
                        </p>
                    }
                })
        }}
        <div class="min-h-0 flex-1 overflow-y-auto px-1.5 pb-2">
            <Show when=move || session.get().is_some()>
                <Section title="Variables" open=debugger.variables_open>
                    {move || {
                        let Some(session) = session.get() else { return ().into_any() };
                        let scopes = debugger.scopes.get();
                        if scopes.is_empty() {
                            return view! { <p class="px-3 py-1.5 text-xs text-on-surface-variant">"Variables are shown while the program is paused."</p> }
                                .into_any();
                        }
                        scopes
                            .into_iter()
                            .map(|scope| {
                                let as_variable = Variable {
                                    name: scope.name.clone(),
                                    value: String::new(),
                                    type_name: None,
                                    variables_ref: scope.variables_ref,
                                    evaluate_name: None,
                                };
                                let reference = scope.variables_ref;
                                let open = debugger.expanded.with(|expanded| expanded.contains(&reference));
                                let children = open.then(|| {
                                    match debugger.children.with(|children| children.get(&reference).cloned()) {
                                        Some(variables) if variables.is_empty() => {
                                            view! { <p class="py-1 pl-8 text-xs text-on-surface-variant">"Nothing here."</p> }.into_any()
                                        }
                                        Some(variables) => variables.into_iter().map(|child| variable_view(debugger, session, child, 1)).collect_view().into_any(),
                                        None => view! { <div class="py-1 pl-8"><Spinner /></div> }.into_any(),
                                    }
                                });
                                view! {
                                    <button
                                        type="button"
                                        class="row state w-full text-left text-xs font-[620]"
                                        on:click=move |_| debugger.toggle(session, reference)
                                    >
                                        <span
                                            class="icon flex-none text-[1rem] text-on-surface-variant transition-transform duration-200"
                                            style:transform=if open { "rotate(90deg)" } else { "none" }
                                            aria-hidden="true"
                                        >
                                            "chevron_right"
                                        </span>
                                        {as_variable.name}
                                    </button>
                                    {children}
                                }
                            })
                            .collect_view()
                            .into_any()
                    }}
                </Section>
                <Section
                    title="Watch"
                    open=debugger.watch_open
                    actions=std::sync::Arc::new(move || {
                        view! { <IconButton icon="add" label="Watch an expression" small=true on_click=move |_| { app.exec("debug.addWatch"); } /> }.into_any()
                    })
                >
                    <Show
                        when=move || !debugger.watches.with(Vec::is_empty)
                        fallback=|| view! { <p class="px-3 py-1.5 text-xs text-on-surface-variant">"Expressions you add here are evaluated every time the program pauses."</p> }
                    >
                        <For each=move || debugger.watches.get() key=|watch| (watch.expression.clone(), watch.value.clone()) let:watch>
                            {
                                let expression = watch.expression.clone();
                                let (value, failed) = match &watch.value {
                                    Some(Ok(value)) => (value.clone(), false),
                                    Some(Err(message)) => (message.clone(), true),
                                    None => ("not available".to_owned(), true),
                                };
                                view! {
                                    <div class="group row state h-auto min-h-6 items-start gap-1 py-0.5 pl-3 font-mono text-xs">
                                        <span class="flex-none" style="color:var(--color-tok-property)">{watch.expression.clone()}</span>
                                        <span class="flex-none text-on-surface-variant">"="</span>
                                        <span class="selectable min-w-0 flex-1 break-all whitespace-pre-wrap" class:text-on-surface-variant=failed>{value}</span>
                                        <span class="hidden flex-none group-hover:block">
                                            <IconButton
                                                icon="close"
                                                label="Stop watching"
                                                small=true
                                                on_click=move |_| {
                                                    let expression = expression.clone();
                                                    debugger.watches.update(|watches| watches.retain(|watch| watch.expression != expression));
                                                }
                                            />
                                        </span>
                                    </div>
                                }
                            }
                        </For>
                    </Show>
                </Section>
                <Section title="Call stack" open=debugger.stack_open>
                    {move || {
                        let Some(session) = session.get() else { return ().into_any() };
                        let frames = debugger.frames.get();
                        if frames.is_empty() {
                            return view! { <p class="px-3 py-1.5 text-xs text-on-surface-variant">"The call stack is shown while the program is paused."</p> }
                                .into_any();
                        }
                        let selected = debugger.frame.get();
                        frames
                            .into_iter()
                            .map(|frame| {
                                let is_selected = selected == Some(frame.id);
                                let place = frame.path.as_deref().map(|path| format!("{}:{}", file_name(path), frame.line + 1)).unwrap_or_default();
                                let location = frame.path.clone().map(|path| (path, Range::point(Pos::new(frame.line, frame.col))));
                                let id = frame.id;
                                let chosen = frame.clone();
                                view! {
                                    <button
                                        type="button"
                                        class="row state w-full text-left text-xs"
                                        class=(["bg-secondary-container", "text-on-secondary-container"], is_selected)
                                        class:opacity-60=frame.subtle
                                        on:click=move |_| {
                                            app.debug.update(|debug| {
                                                if let Some(stopped) = debug.stopped.as_mut() {
                                                    stopped.frame = Some(chosen.clone());
                                                }
                                            });
                                            if let Some((path, range)) = location.clone() {
                                                app.open_file(path, Some(range));
                                            }
                                            debugger.select_frame(app, session, Some(id));
                                        }
                                    >
                                        <span class="min-w-0 flex-1 truncate font-mono">{frame.name.clone()}</span>
                                        <span class="flex-none text-on-surface-variant">{place}</span>
                                    </button>
                                }
                            })
                            .collect_view()
                            .into_any()
                    }}
                </Section>
            </Show>
            <Section
                title="Breakpoints"
                count=breakpoint_count
                open=debugger.breakpoints_open
                actions=std::sync::Arc::new(move || {
                    view! {
                        <IconButton icon="delete_sweep" label="Remove all breakpoints" small=true on_click=move |_| { app.exec("debug.removeAllBreakpoints"); } />
                    }
                        .into_any()
                })
            >
                {move || {
                    let all = app.breakpoints.get();
                    let root = root.get();
                    if all.values().all(Vec::is_empty) {
                        return view! { <p class="px-3 py-1.5 text-xs text-on-surface-variant">"Click next to a line number, or press F9, to pause the program there."</p> }
                            .into_any();
                    }
                    let (debugging, statuses) = app.debug.with(|debug| {
                        (debug.is_active(), debug.breakpoints.clone())
                    });
                    all.into_iter()
                        .flat_map(|(path, points)| points.into_iter().map(move |point| (path.clone(), point)))
                        .map(|(path, point)| {
                            let shown = relative_path(&root, &path).to_owned();
                            let open_path = path.clone();
                            let line = point.line;
                            let status = debugging
                                .then(|| {
                                    statuses.get(&path).and_then(|list| {
                                        list.iter().find(|s| s.requested_line == line || s.line == line)
                                    })
                                })
                                .flatten();
                            let unverified = point.enabled && status.is_some_and(|s| !s.verified);
                            let reason = status.and_then(|s| s.message.clone()).filter(|m| !m.is_empty());
                            let note = if unverified {
                                reason.clone().unwrap_or_else(|| "Unverified".to_owned())
                            } else {
                                point
                                    .condition
                                    .clone()
                                    .map(|condition| format!("when {condition}"))
                                    .or_else(|| point.log_message.clone().map(|message| format!("logs {message}")))
                                    .unwrap_or_default()
                            };
                            let dot_class = if unverified {
                                "ml-1 size-2.5 flex-none rounded-full bg-transparent ring-2 ring-inset ring-error"
                            } else {
                                "ml-1 size-2.5 flex-none rounded-full bg-error"
                            };
                            view! {
                                <div
                                    class="group row state cursor-pointer text-xs"
                                    data-tip=reason
                                    on:click=move |_| app.open_file(open_path.clone(), Some(Range::point(Pos::new(line, 0))))
                                >
                                    <span class=dot_class class:opacity-40=!point.enabled></span>
                                    <span class="min-w-0 truncate">{format!("{shown}:{}", line + 1)}</span>
                                    <span class="min-w-0 flex-1 truncate text-on-surface-variant">{note}</span>
                                    <span class="hidden flex-none group-hover:block">
                                        <IconButton
                                            icon="close"
                                            label="Remove breakpoint"
                                            small=true
                                            on_click=move |event: web_sys::MouseEvent| {
                                                event.stop_propagation();
                                                crate::editor::view::toggle_breakpoint(app, &path, line);
                                            }
                                        />
                                    </span>
                                </div>
                            }
                        })
                        .collect_view()
                        .into_any()
                }}
            </Section>
        </div>
    }
}

#[component]
pub fn DebugConsolePanel() -> impl IntoView {
    let app = use_app();
    let debugger = use_debugger();
    let input = RwSignal::new(String::new());
    let history = RwSignal::new(Vec::<String>::new());
    let history_at = RwSignal::new(None::<usize>);
    let draft = RwSignal::new(String::new());
    let log = NodeRef::<leptos::html::Div>::new();
    // Keep the newest line in view.
    Effect::new(move |_| {
        debugger.console.track();
        if let Some(log) = log.get() {
            let element: web_sys::Element = log.into();
            _ = request_animation_frame(move || element.set_scroll_top(element.scroll_height()));
        }
    });
    let stopped = Signal::derive(move || app.debug.with(|debug| debug.is_stopped()));
    let active = Signal::derive(move || app.debug.with(|debug| debug.is_active()));
    let placeholder = Signal::derive(move || {
        if stopped.get() {
            "Evaluate an expression".to_owned()
        } else if active.get() {
            "Type input for the program".to_owned()
        } else {
            "Start debugging to use the console".to_owned()
        }
    });
    let on_keydown =
        Callback::new(
            move |event: web_sys::KeyboardEvent| match event.key().as_str() {
                "ArrowUp" => {
                    let len = history.with_untracked(Vec::len);
                    if len == 0 {
                        return;
                    }
                    event.prevent_default();
                    let next = match history_at.get_untracked() {
                        None => {
                            draft.set(input.get_untracked());
                            len - 1
                        }
                        Some(index) => index.saturating_sub(1),
                    };
                    history_at.set(Some(next));
                    if let Some(entry) =
                        history.with_untracked(|entries| entries.get(next).cloned())
                    {
                        input.set(entry);
                    }
                }
                "ArrowDown" => {
                    let Some(index) = history_at.get_untracked() else {
                        return;
                    };
                    event.prevent_default();
                    let len = history.with_untracked(Vec::len);
                    if index + 1 < len {
                        let next = index + 1;
                        history_at.set(Some(next));
                        if let Some(entry) =
                            history.with_untracked(|entries| entries.get(next).cloned())
                        {
                            input.set(entry);
                        }
                    } else {
                        history_at.set(None);
                        input.set(draft.get_untracked());
                    }
                }
                _ => {}
            },
        );
    view! {
        <div class="flex min-h-0 flex-1 flex-col">
            <div node_ref=log class="selectable min-h-0 flex-1 overflow-y-auto px-3 py-1 font-mono text-xs leading-relaxed">
                <Show
                    when=move || !debugger.console.with(Vec::is_empty)
                    fallback=|| {
                        view! {
                            <EmptyState
                                icon="terminal"
                                title="Debug console"
                                hint="The output of the program you debug appears here. While it is paused, type an expression to evaluate it; with gdb or lldb, a line that starts with a backtick is a debugger command."
                            />
                        }
                    }
                >
                    <For each=move || debugger.console.get() key=|line| (line.id, line.text.len()) let:line>
                        {
                            let (tone, prefix) = match line.kind {
                                "err" => ("text-error", ""),
                                "error" => ("text-error", "\u{2717} "),
                                "info" => ("text-on-surface-variant", ""),
                                "input" => ("text-primary", "\u{276f} "),
                                "result" => ("text-on-surface", "\u{2190} "),
                                _ => ("text-on-surface", ""),
                            };
                            view! { <div class=format!("whitespace-pre-wrap break-all {tone}")>{format!("{prefix}{}", line.text.trim_end_matches('\n'))}</div> }
                        }
                    </For>
                </Show>
            </div>
            <div class="flex flex-none items-center gap-2 px-2 pb-2">
                <div class="min-w-0 flex-1">
                    <TextField
                        value=input
                        placeholder=move || placeholder.get()
                        icon="chevron_right"
                        label="Debug console input"
                        mono=true
                        disabled=Signal::derive(move || !active.get())
                        on_keydown=on_keydown
                        on_enter=Callback::new(move |text: String| {
                            let trimmed = text.trim_end().to_owned();
                            if !trimmed.is_empty() {
                                history.update(|entries| {
                                    if entries.last().map(String::as_str) != Some(trimmed.as_str()) {
                                        entries.push(trimmed.clone());
                                        if entries.len() > 200 {
                                            entries.remove(0);
                                        }
                                    }
                                });
                            }
                            history_at.set(None);
                            draft.set(String::new());
                            debugger.submit(app, text);
                            input.set(String::new());
                        })
                    />
                </div>
                <IconButton icon="delete_sweep" label="Clear the console" small=true on_click=move |_| debugger.console.set(Vec::new()) />
            </div>
        </div>
    }
}
