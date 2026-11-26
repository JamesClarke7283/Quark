// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! The test explorer: the tests of the workspace as a tree, running them
//! and seeing which pass.

use std::collections::{HashMap, HashSet};

use leptos::prelude::*;
use quark_protocol::{
    events,
    testing::{TestEvent, TestNode, TestNodeKind, TestOutput, TestRunSummary, TestState},
};
use quark_ui_kit::{
    ipc,
    prelude::*,
    ui::misc::Section,
    util::{format_duration, plural, spawn},
};

/// What is known about one test from the latest run.
#[derive(Clone, PartialEq)]
struct Outcome {
    state: TestState,
    duration_ms: Option<u64>,
    message: Option<String>,
}

/// Something the runner reported.
enum Report {
    Event(TestEvent),
    Output(TestOutput),
    Finished(TestRunSummary),
}

impl Report {
    fn run_id(&self) -> u32 {
        match self {
            Report::Event(event) => event.run_id,
            Report::Output(output) => output.run_id,
            Report::Finished(summary) => summary.run_id,
        }
    }
}

/// The test explorer's state, kept while the panel is hidden.
#[derive(Clone, Copy)]
pub struct Tests {
    tree: RwSignal<Vec<TestNode>>,
    outcomes: RwSignal<HashMap<String, Outcome>>,
    /// The run in progress.
    run: RwSignal<Option<u32>>,
    /// A run has been asked for and its id is not known yet. A quick run
    /// reports — and can even finish — before the request that started it
    /// returns, so what arrives meanwhile is kept in `early`.
    starting: StoredValue<bool>,
    early: StoredValue<Vec<Report>>,
    summary: RwSignal<Option<TestRunSummary>>,
    output: RwSignal<String>,
    loading: RwSignal<bool>,
    /// True once the tests have been looked for.
    discovered: RwSignal<bool>,
    collapsed: RwSignal<HashSet<String>>,
    filter: RwSignal<String>,
    output_open: RwSignal<bool>,
}

impl Tests {
    /// Create the state and follow the test runner's events.
    pub fn provide(app: App) -> Tests {
        let tests = Tests {
            tree: RwSignal::new(Vec::new()),
            outcomes: RwSignal::new(HashMap::new()),
            run: RwSignal::new(None),
            starting: StoredValue::new(false),
            early: StoredValue::new(Vec::new()),
            summary: RwSignal::new(None),
            output: RwSignal::new(String::new()),
            loading: RwSignal::new(false),
            discovered: RwSignal::new(false),
            collapsed: RwSignal::new(HashSet::new()),
            filter: RwSignal::new(String::new()),
            output_open: RwSignal::new(false),
        };
        provide_context(tests);
        ipc::on::<TestEvent>(events::TEST_EVENT, move |event| {
            tests.receive(app, Report::Event(event))
        });
        ipc::on::<TestOutput>(events::TEST_OUTPUT, move |output| {
            tests.receive(app, Report::Output(output))
        });
        ipc::on::<TestRunSummary>(events::TEST_RUN_FINISHED, move |summary| {
            tests.receive(app, Report::Finished(summary))
        });
        // A different folder has different tests.
        Effect::new(move |_| {
            app.workspace.track();
            tests.tree.set(Vec::new());
            tests.outcomes.set(HashMap::new());
            tests.summary.set(None);
            tests.output.set(String::new());
            tests.run.set(None);
            tests.starting.set_value(false);
            tests.early.set_value(Vec::new());
            tests.discovered.set(false);
        });
        tests
    }

    /// Take a report from the runner: apply it when it belongs to the run
    /// being shown, keep it while that run's id is still on its way.
    fn receive(self, app: App, report: Report) {
        if self.run.get_untracked() == Some(report.run_id()) {
            self.apply(app, report);
        } else if self.starting.get_value() {
            self.early.update_value(|early| early.push(report));
        }
    }

    fn apply(self, app: App, report: Report) {
        match report {
            Report::Event(event) => self.outcomes.update(|outcomes| {
                outcomes.insert(
                    event.test_id,
                    Outcome {
                        state: event.state,
                        duration_ms: event.duration_ms,
                        message: event.message,
                    },
                );
            }),
            Report::Output(output) => self.output.update(|text| {
                text.push_str(&output.text);
                // Keep the tail: that is where the failures are.
                if text.len() > 400_000 {
                    let cut = text.len() - 300_000;
                    let cut = (cut..text.len())
                        .find(|at| text.is_char_boundary(*at))
                        .unwrap_or(0);
                    text.drain(..cut);
                }
            }),
            Report::Finished(summary) => {
                self.run.set(None);
                // Whatever never reported did not run.
                self.outcomes.update(|outcomes| {
                    outcomes.retain(|_, outcome| {
                        !matches!(outcome.state, TestState::Queued | TestState::Running)
                    });
                });
                if summary.failed + summary.errored > 0 {
                    self.output_open.set(true);
                    app.reveal_panel(protocol::settings::PanelId::Testing);
                }
                self.summary.set(Some(summary));
            }
        }
    }

    /// Look for the workspace's tests.
    pub fn discover(self, app: App) {
        if self.loading.get_untracked() || app.workspace.with_untracked(Option::is_none) {
            return;
        }
        self.loading.set(true);
        spawn(async move {
            match api::tests_discover().await {
                Ok(tree) => self.tree.set(tree),
                Err(error) => app.error("Could not look for tests", &error),
            }
            self.discovered.set(true);
            self.loading.set(false);
        });
    }

    /// Run the tests with the given ids; all of them when empty.
    pub fn run(self, app: App, ids: Vec<String>) {
        if self.run.get_untracked().is_some() || self.starting.get_value() {
            app.toast(Toast::info("Tests are already running."));
            return;
        }
        self.starting.set_value(true);
        self.early.set_value(Vec::new());
        spawn(async move {
            // The test runner reads files from disk.
            if !app.save_all().await {
                self.starting.set_value(false);
                self.early.set_value(Vec::new());
                return;
            }
            // Mark what is about to run before the first event arrives.
            let mut queued = Vec::new();
            self.tree.with_untracked(|tree| {
                for node in tree {
                    collect(node, &ids, ids.is_empty(), &mut queued);
                }
            });
            self.outcomes.update(|outcomes| {
                for id in queued {
                    outcomes.insert(
                        id,
                        Outcome {
                            state: TestState::Queued,
                            duration_ms: None,
                            message: None,
                        },
                    );
                }
            });
            self.output.set(String::new());
            self.summary.set(None);
            let started = api::tests_run(&ids).await;
            self.starting.set_value(false);
            let early = self
                .early
                .try_update_value(std::mem::take)
                .unwrap_or_default();
            match started {
                Ok(run_id) => {
                    self.run.set(Some(run_id));
                    // What the run said before its id was known.
                    for report in early {
                        if report.run_id() == run_id {
                            self.apply(app, report);
                        }
                    }
                }
                Err(error) => {
                    self.outcomes.update(|outcomes| {
                        outcomes.retain(|_, outcome| outcome.state != TestState::Queued)
                    });
                    app.error("Could not run the tests", &error);
                }
            }
        });
    }

    pub fn stop(self, app: App) {
        if let Some(run_id) = self.run.get_untracked() {
            spawn(async move {
                if let Err(error) = api::tests_cancel(run_id).await {
                    app.error("Could not stop the tests", &error);
                }
            });
        }
    }
}

pub fn use_tests() -> Tests {
    expect_context::<Tests>()
}

/// The ids of the tests below `node` that a run of `ids` includes.
fn collect(node: &TestNode, ids: &[String], included: bool, out: &mut Vec<String>) {
    let included = included || ids.contains(&node.id);
    if node.kind == TestNodeKind::Test && included {
        out.push(node.id.clone());
    }
    for child in &node.children {
        collect(child, ids, included, out);
    }
}

/// The state of a node: its own for a test, the sum of its tests otherwise.
fn state_of(node: &TestNode, outcomes: &HashMap<String, Outcome>) -> Option<TestState> {
    if node.kind == TestNodeKind::Test || outcomes.contains_key(&node.id) {
        if let Some(outcome) = outcomes.get(&node.id) {
            return Some(outcome.state);
        }
        if node.children.is_empty() {
            return None;
        }
    }
    let mut seen = None;
    for state in node
        .children
        .iter()
        .filter_map(|child| state_of(child, outcomes))
    {
        let rank = |state: TestState| match state {
            TestState::Running => 5,
            TestState::Failed | TestState::Errored => 4,
            TestState::Queued => 3,
            TestState::Passed => 2,
            TestState::Skipped => 1,
        };
        if seen.is_none_or(|current| rank(state) > rank(current)) {
            seen = Some(state);
        }
    }
    seen
}

fn matches_filter(node: &TestNode, needle: &str) -> bool {
    needle.is_empty()
        || node.label.to_lowercase().contains(needle)
        || node
            .children
            .iter()
            .any(|child| matches_filter(child, needle))
}

fn count_tests(nodes: &[TestNode]) -> usize {
    nodes
        .iter()
        .map(|node| usize::from(node.kind == TestNodeKind::Test) + count_tests(&node.children))
        .sum()
}

#[component]
fn StateIcon(state: Option<TestState>) -> impl IntoView {
    let (icon, tone) = match state {
        Some(TestState::Running) => return view! { <Spinner class="text-primary" /> }.into_any(),
        Some(TestState::Passed) => ("check_circle", "text-success"),
        Some(TestState::Failed) => ("cancel", "text-error"),
        Some(TestState::Errored) => ("error", "text-error"),
        Some(TestState::Skipped) => ("do_not_disturb_on", "text-on-surface-variant"),
        Some(TestState::Queued) => ("schedule", "text-on-surface-variant"),
        None => ("radio_button_unchecked", "text-outline"),
    };
    view! { <span class=format!("icon icon-fill flex-none text-[1.0625rem] {tone}") aria-hidden="true">{icon}</span> }.into_any()
}

/// One row of the tree and, below it, its children.
fn node_view(app: App, tests: Tests, node: TestNode, depth: usize) -> AnyView {
    let needle = tests.filter.get().trim().to_lowercase();
    if !matches_filter(&node, &needle) {
        return ().into_any();
    }
    let id = StoredValue::new(node.id.clone());
    let has_children = !node.children.is_empty();
    let collapsed = tests
        .collapsed
        .with(|collapsed| collapsed.contains(&node.id))
        && needle.is_empty();
    let (state, outcome) = tests
        .outcomes
        .with(|outcomes| (state_of(&node, outcomes), outcomes.get(&node.id).cloned()));
    let location = node.path.clone().map(|path| (path, node.range));
    let duration = outcome
        .as_ref()
        .and_then(|outcome| outcome.duration_ms)
        .map(format_duration);
    let message = outcome
        .and_then(|outcome| outcome.message)
        .filter(|message| {
            !message.trim().is_empty()
                && matches!(state, Some(TestState::Failed | TestState::Errored))
        });
    let icon = match node.kind {
        TestNodeKind::Project => Some("deployed_code"),
        TestNodeKind::File => None,
        TestNodeKind::Suite => Some("folder_open"),
        TestNodeKind::Test => None,
    };
    let is_file = node.kind == TestNodeKind::File;
    let file_path = node.path.clone().unwrap_or_default();
    let open = {
        let location = location.clone();
        move || {
            if let Some((path, range)) = location.clone() {
                app.open_file(path, range);
            }
        }
    };
    let activate = {
        let open = open.clone();
        move |_| {
            if has_children {
                tests.collapsed.update(|collapsed| {
                    let id = id.get_value();
                    if !collapsed.remove(&id) {
                        collapsed.insert(id);
                    }
                });
            } else {
                open();
            }
        }
    };
    let children = (!collapsed).then(|| {
        node.children
            .clone()
            .into_iter()
            .map(|child| node_view(app, tests, child, depth + 1))
            .collect_view()
    });
    view! {
        <div
            class="group row state cursor-pointer pr-1"
            style=format!("padding-left:{}rem", 0.375 + depth as f64 * 0.875)
            on:click=activate
        >
            <span
                class="icon flex-none text-[1.125rem] text-on-surface-variant transition-transform duration-200"
                style:transform=if collapsed { "none" } else { "rotate(90deg)" }
                style:visibility=if has_children { "visible" } else { "hidden" }
                aria-hidden="true"
            >
                "chevron_right"
            </span>
            <StateIcon state=state />
            {icon.map(|icon| view! { <span class="icon flex-none text-[1.0625rem] text-on-surface-variant" aria-hidden="true">{icon}</span> })}
            {is_file.then(|| view! { <FileBadge path=file_path.clone() /> })}
            <span class="min-w-0 flex-1 truncate">{node.label.clone()}</span>
            {duration.map(|duration| view! { <span class="flex-none text-xs text-on-surface-variant tabular-nums group-hover:hidden">{duration}</span> })}
            <span class="hidden flex-none items-center group-hover:flex group-focus-within:flex">
                {location
                    .is_some()
                    .then(|| {
                        let open = open.clone();
                        view! {
                            <IconButton
                                icon="open_in_new"
                                label="Go to the test"
                                small=true
                                on_click=move |event: web_sys::MouseEvent| {
                                    event.stop_propagation();
                                    open();
                                }
                            />
                        }
                    })}
                <IconButton
                    icon="play_arrow"
                    label="Run"
                    small=true
                    on_click=move |event: web_sys::MouseEvent| {
                        event.stop_propagation();
                        tests.run(app, vec![id.get_value()]);
                    }
                />
            </span>
        </div>
        {message
            .map(|message| {
                view! {
                    <pre
                        class="selectable mx-2 mb-1 overflow-x-auto rounded-md bg-error-container px-3 py-2 font-mono text-xs whitespace-pre-wrap text-on-error-container"
                        style=format!("margin-left:{}rem", 1.75 + depth as f64 * 0.875)
                    >
                        {message}
                    </pre>
                }
            })}
        {children}
    }
    .into_any()
}

#[component]
pub fn TestingPanel() -> impl IntoView {
    let app = use_app();
    let tests = use_tests();
    // Look for tests the first time the panel is shown for a workspace.
    Effect::new(move |_| {
        if !tests.discovered.get() && app.workspace.with(Option::is_some) {
            tests.discover(app);
        }
    });
    let running = Signal::derive(move || tests.run.get().is_some());
    let empty = Signal::derive(move || tests.tree.with(Vec::is_empty));
    let detail = Signal::derive(move || {
        let count = tests.tree.with(|tree| count_tests(tree));
        if count == 0 {
            String::new()
        } else {
            plural(count, "test", "tests")
        }
    });
    view! {
        <PanelHeader title="Testing" detail=detail>
            <Show
                when=move || running.get()
                fallback=move || {
                    view! {
                        <IconButton icon="play_arrow" label="Run all tests" small=true disabled=empty on_click=move |_| tests.run(app, Vec::new()) />
                    }
                }
            >
                <IconButton icon="stop" label="Stop the run" small=true on_click=move |_| tests.stop(app) />
            </Show>
            <IconButton icon="refresh" label="Look for tests again" small=true disabled=running on_click=move |_| tests.discover(app) />
        </PanelHeader>
        <Show when=move || running.get()>
            <div class="progress-linear mx-3 mb-2 flex-none" data-indeterminate role="progressbar" aria-label="Running tests"></div>
        </Show>
        {move || {
            tests
                .summary
                .get()
                .map(|summary| {
                    let failed = summary.failed + summary.errored;
                    view! {
                        <div class="mx-2 mb-2 flex flex-none flex-wrap items-center gap-x-3 gap-y-1 rounded-md bg-surface-container-high px-3 py-2 text-xs">
                            <span class="flex items-center gap-1 text-success">
                                <span class="icon icon-fill text-[1rem]" aria-hidden="true">"check_circle"</span>
                                {format!("{} passed", summary.passed)}
                            </span>
                            {(failed > 0)
                                .then(|| {
                                    view! {
                                        <span class="flex items-center gap-1 text-error">
                                            <span class="icon icon-fill text-[1rem]" aria-hidden="true">"cancel"</span>
                                            {format!("{failed} failed")}
                                        </span>
                                    }
                                })}
                            {(summary.skipped > 0).then(|| view! { <span class="text-on-surface-variant">{format!("{} skipped", summary.skipped)}</span> })}
                            <span class="flex-1"></span>
                            <span class="text-on-surface-variant tabular-nums">
                                {if summary.cancelled { "Stopped".to_owned() } else { format_duration(summary.duration_ms) }}
                            </span>
                        </div>
                    }
                })
        }}
        <Show when=move || !empty.get()>
            <div class="flex-none px-2 pb-2">
                <TextField value=tests.filter placeholder="Filter tests" icon="filter_list" label="Filter tests" />
            </div>
        </Show>
        <div class="min-h-0 flex-1 overflow-y-auto px-1.5 pb-2">
            {move || {
                if tests.loading.get() && empty.get() {
                    return view! { <div class="grid h-32 place-items-center"><Quarks /></div> }.into_any();
                }
                if empty.get() {
                    return view! {
                        <EmptyState
                            icon="science"
                            title="No tests found"
                            hint="Quark looks for Rust tests (cargo test), Python tests (pytest and unittest) and JavaScript or TypeScript tests (bun test, node --test, vitest, jest)."
                        />
                    }
                        .into_any();
                }
                tests.tree.get().into_iter().map(|node| node_view(app, tests, node, 0)).collect_view().into_any()
            }}
            <Show when=move || !tests.output.with(String::is_empty)>
                <Section title="Output" open=tests.output_open>
                    <pre class="selectable mx-1.5 max-h-80 overflow-auto rounded-md bg-surface-container-highest px-3 py-2 font-mono text-xs whitespace-pre-wrap">
                        {move || tests.output.get()}
                    </pre>
                </Section>
            </Show>
        </div>
    }
}
