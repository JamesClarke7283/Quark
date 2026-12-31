// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! The assistant panel: the conversation and the composer.

use leptos::{html, prelude::*};
use quark_protocol::ai::{
    AGENT_PLAN_TOOL, AGENT_TOOL_PREFIX, ASK_TOOL, AiAnswer, AiAttachment, AiChoice, AiCompaction,
    AiMode, AiPart, AiQuestion, AiRole, AiSendRequest, ApprovalPolicy, CompactionState, GoalState,
    ToolDecision, ToolResult, ToolStatus,
};
use quark_ui_kit::{
    prelude::*,
    ui::{
        brand::{BrandMark, mark_of},
        field::TextArea,
        logo::Logo,
    },
    util::{file_name, format_ago, next_frame, plural, relative_path, spawn},
};

/// The tool with which the assistant keeps its list of subtasks.
const TASKS_TOOL: &str = "update_tasks";
/// The tool with which it hands work to a subagent.
const SUBAGENT_TOOL: &str = "subagent";

use super::{
    Assistant, Message,
    mention::{self, Item, Kind, MentionList, Trigger},
    use_assistant,
};

/// What the line about a compaction says.
fn compaction_label(state: CompactionState) -> &'static str {
    match state {
        CompactionState::Running => "Compacting the conversation…",
        CompactionState::Done => "Conversation compacted",
        CompactionState::Shortened => "Older messages left out",
        CompactionState::Failed => "The conversation could not be compacted",
        CompactionState::Cancelled => "Compacting was stopped",
    }
}

/// What it says when it is opened.
fn compaction_details(compaction: &AiCompaction) -> String {
    match compaction.state {
        CompactionState::Shortened => format!(
            "The conversation no longer fits this model's context window, so the model answers \
             without its oldest parts: {} at this point, more as it grows. You still see all of \
             it here. A new conversation starts with an empty window.",
            plural(
                compaction.left_out as usize,
                "message or tool result",
                "messages and tool results"
            )
        ),
        _ => compaction.text.trim().to_owned(),
    }
}

/// The line across the conversation where it was made shorter for the model.
#[component]
fn CompactionRow(
    /// The message and the place in it: what is open is remembered by that.
    key: (String, usize),
    compaction: AiCompaction,
) -> impl IntoView {
    let assistant = use_assistant();
    let id = key.0.clone();
    let stored = compaction.state;
    // One that was going on when Quark was closed goes on no more.
    let state = Memo::new(move |_| {
        let under_way = assistant.busy.get()
            && assistant
                .messages
                .with(|messages| messages.last().is_some_and(|last| last.id == id));
        match stored {
            CompactionState::Running if !under_way => CompactionState::Cancelled,
            stored => stored,
        }
    });
    let details = compaction_details(&compaction);
    // Why it failed is said at once, the rest when asked for.
    let failed = stored == CompactionState::Failed;
    let details_empty = details.is_empty();
    let toggle_key = key.clone();
    let open = Signal::derive(move || {
        failed && !details_empty || assistant.reasoning_open.with(|set| set.contains(&key))
    });
    let heading = move || {
        let icon = match state.get() {
            CompactionState::Running => view! { <Spinner class="text-primary" /> }.into_any(),
            CompactionState::Failed => {
                view! { <span class="icon text-[1rem] text-error" aria-hidden="true">"error"</span> }.into_any()
            }
            _ => view! { <span class="icon text-[1rem]" aria-hidden="true">"unfold_less"</span> }.into_any(),
        };
        view! {
            {icon}
            <span role="status">{compaction_label(state.get())}</span>
        }
    };
    let rule = || view! { <span class="h-px min-w-3 flex-1 bg-outline-variant" aria-hidden="true"></span> };
    view! {
        <div class="text-xs text-on-surface-variant" data-compaction="">
            <div class="flex items-center gap-2">
                {rule()}
                {if details_empty || failed {
                    view! { <span class="flex items-center gap-1.5 py-0.5">{heading}</span> }.into_any()
                } else {
                    view! {
                        <button
                            type="button"
                            class="state flex cursor-pointer items-center gap-1.5 rounded-full px-2 py-0.5"
                            aria-expanded=move || if open.get() { "true" } else { "false" }
                            on:click=move |_| {
                                let key = toggle_key.clone();
                                assistant.reasoning_open.update(|set| {
                                    if !set.remove(&key) {
                                        set.insert(key);
                                    }
                                });
                            }
                        >
                            {heading}
                            <span
                                class="icon text-[1rem] transition-transform"
                                style:transform=move || if open.get() { "rotate(90deg)" } else { "none" }
                                aria-hidden="true"
                            >
                                "chevron_right"
                            </span>
                        </button>
                    }
                        .into_any()
                }}
                {rule()}
            </div>
            <Show when=move || open.get()>
                <div class="selectable mt-1 rounded-lg bg-surface-container px-3 py-2 whitespace-pre-wrap">{details.clone()}</div>
            </Show>
        </div>
    }
}

/// The icon that stands for a tool.
fn tool_icon(name: &str) -> &'static str {
    match name {
        "read_file" => "description",
        "list_directory" => "folder_open",
        "find_files" | "search" => "search",
        "diagnostics" => "error",
        "write_file" | "edit_file" => "edit",
        "delete_file" => "delete",
        "move_file" => "drive_file_move",
        "run_command" => "terminal",
        "skill" => "menu_book",
        ASK_TOOL => "help",
        "finish_goal" => "rocket_launch",
        TASKS_TOOL | AGENT_PLAN_TOOL => "checklist",
        SUBAGENT_TOOL => "account_tree",
        // What an agent does in its own harness, by kind.
        "agent_start" => "play_circle",
        "agent_read" => "description",
        "agent_edit" => "edit",
        "agent_delete" => "delete",
        "agent_move" => "drive_file_move",
        "agent_search" => "search",
        "agent_execute" => "terminal",
        "agent_think" => "psychology",
        "agent_switch_mode" => "rule",
        name if name.starts_with(AGENT_TOOL_PREFIX) => "build",
        // The tools of MCP servers, and the ones that look after the servers.
        name if name.starts_with("mcp_") => "extension",
        _ => "language",
    }
}

fn open_providers(app: App) {
    app.overlay
        .set(Overlay::Settings(SettingsSection::Providers));
}

/// Send the draft as the next message of the conversation on show. While
/// the assistant works the message waits its turn: the backend keeps it
/// and says so (`AiEvent::Queue`).
fn send(app: App, assistant: Assistant) {
    let text = assistant.draft.get_untracked().trim().to_owned();
    if text.is_empty() {
        return;
    }
    let was_busy = assistant.busy.get_untracked();
    // What other parts of the interface handed over goes with this message.
    let handed_over = assistant.attached.get_untracked();
    let Some((provider, model)) = untrack(|| assistant.selection(app)) else {
        app.toast(
            Toast::info("Add a provider first.")
                .action("Open providers", move || open_providers(app)),
        );
        return;
    };
    // An agent chooses its model itself when none is named.
    let agent = provider.kind.is_agent();
    if model.id.is_empty() && !agent {
        app.toast(
            Toast::info(format!(
                "{} lists no models. Add one on the Providers page.",
                provider.name
            ))
            .action("Open providers", move || open_providers(app)),
        );
        return;
    }
    let (mode, approval, effort) = app.settings.with_untracked(|settings| {
        (
            settings.ai.mode,
            settings.ai.approval,
            settings.ai.effort.clone(),
        )
    });
    let active = app.hooks().active_document.run(());
    let mut attachments = handed_over.clone();
    if let Some(document) = &active {
        if let Some((range, selected)) = document
            .selection
            .clone()
            .filter(|(_, selected)| !selected.trim().is_empty())
        {
            attachments.push(AiAttachment::Selection {
                path: document.path.clone(),
                range,
                text: selected,
            });
        } else if assistant.with_file.get_untracked() {
            attachments.push(AiAttachment::File {
                path: document.path.clone(),
            });
        }
    }
    assistant.draft.set(String::new());
    assistant.attached.set(Vec::new());
    // Ending a goal is said and done: no turn comes of it. (An agent reads
    // what begins with a slash itself, and answers.)
    let ends_goal = !agent && {
        let mut words = text.split_whitespace();
        words.next() == Some("/goal")
            && matches!(
                words.next().map(str::to_ascii_lowercase).as_deref(),
                Some("clear" | "off" | "none" | "stop" | "cancel" | "reset")
            )
            && words.next().is_none()
    };
    if !ends_goal {
        assistant.busy.set(true);
    }
    spawn(async move {
        let session_id = match assistant.session_id.get_untracked() {
            Some(id) => id,
            None => match api::ai_create_session().await {
                Ok(session) => {
                    let id = session.id.clone();
                    assistant.show(Some(session));
                    assistant.busy.set(!ends_goal);
                    id
                }
                Err(error) => {
                    if !was_busy {
                        assistant.busy.set(false);
                    }
                    assistant.draft.set(text);
                    return app.error("Could not start a conversation", &error);
                }
            },
        };
        let request = AiSendRequest {
            session_id,
            text: text.clone(),
            attachments,
            provider_id: provider.id,
            model: model.id.clone(),
            mode,
            approval,
            effort: effort.filter(|effort| model.efforts.contains(effort)),
            active_file: active.map(|document| document.path),
        };
        if let Err(error) = api::ai_send(&request).await {
            // A turn that was under way before is still under way.
            if !was_busy {
                assistant.busy.set(false);
            }
            assistant.draft.set(text);
            assistant.attached.set(handed_over);
            app.error("Could not send the message", &error);
        }
    });
}

/// Go on with a turn that ended in an error: the request that failed is
/// made again, with the model and the settings chosen now.
fn retry(app: App, assistant: Assistant) {
    if assistant.busy.get_untracked() {
        return;
    }
    let Some(session_id) = assistant.session_id.get_untracked() else {
        return;
    };
    let Some((provider, model)) = untrack(|| assistant.selection(app)) else {
        app.toast(
            Toast::info("Add a provider first.")
                .action("Open providers", move || open_providers(app)),
        );
        return;
    };
    let (mode, approval, effort) = app.settings.with_untracked(|settings| {
        (
            settings.ai.mode,
            settings.ai.approval,
            settings.ai.effort.clone(),
        )
    });
    // The errors on show are about the attempt that is being replaced.
    let errors: Vec<(RwSignal<Option<String>>, String)> =
        assistant.messages.with_untracked(|messages| {
            messages
                .iter()
                .filter_map(|message| Some((message.error, message.error.get_untracked()?)))
                .collect()
        });
    for (error, _) in &errors {
        error.set(None);
    }
    assistant.busy.set(true);
    spawn(async move {
        let request = AiSendRequest {
            session_id,
            text: String::new(),
            attachments: Vec::new(),
            provider_id: provider.id,
            model: model.id.clone(),
            mode,
            approval,
            effort: effort.filter(|effort| model.efforts.contains(effort)),
            active_file: app.active_path_untracked(),
        };
        if let Err(error) = api::ai_retry(&request).await {
            assistant.busy.set(false);
            for (signal, message) in errors {
                signal.set(Some(message));
            }
            app.error("Could not try again", &error);
        }
    });
}

/// A unified diff with its added and removed lines tinted.
fn diff_view(diff: &str) -> impl IntoView + use<> {
    let rows = diff
        .lines()
        // The file names are on the card already, and whether a file ends
        // with a line break is nothing to read a change by.
        .filter(|line| {
            !line.starts_with("--- ") && !line.starts_with("+++ ") && !line.starts_with("\\ ")
        })
        .map(|line| {
            let class = match line.chars().next() {
                Some('+') => "diff-add",
                Some('-') => "diff-del",
                Some('@') => "text-on-surface-variant",
                _ => "",
            };
            view! { <div class=format!("whitespace-pre px-2 {class}")>{line.to_owned()}</div> }
        })
        .collect_view();
    view! { <div class="max-h-72 overflow-auto rounded-md bg-surface-container-lowest py-1 font-mono text-xs">{rows}</div> }
}

/// What a tool call is about to do, shown in place of its raw arguments
/// while it waits to be allowed: the change as a diff, the command as a
/// command line. `None` for calls whose arguments say it best themselves.
fn preview(tool: &str, args: &serde_json::Value) -> Option<String> {
    let text = |key: &str| args.get(key).and_then(serde_json::Value::as_str);
    /// Lines shown of what a call writes.
    const SHOWN: usize = 60;
    let marked = |mark: char, body: &str, out: &mut String| {
        let total = body.lines().count();
        for line in body.lines().take(SHOWN) {
            out.push(mark);
            out.push_str(line);
            out.push('\n');
        }
        if total > SHOWN {
            out.push_str(&format!("@@ and {} more lines\n", total - SHOWN));
        }
    };
    match tool {
        "edit_file" => {
            let mut out = String::new();
            marked('-', text("old_string")?, &mut out);
            marked('+', text("new_string")?, &mut out);
            Some(out)
        }
        "write_file" => {
            let mut out = String::new();
            marked('+', text("content")?, &mut out);
            Some(out)
        }
        "run_command" => {
            let mut out = format!("$ {}", text("command")?);
            if let Some(cwd) = text("cwd").filter(|cwd| !cwd.is_empty()) {
                out.push_str(&format!("\n@@ in {cwd}"));
            }
            Some(out)
        }
        // An agent's command: a line, or the words of one.
        "agent_execute" => {
            let command = match args.get("command")? {
                serde_json::Value::String(line) => line.clone(),
                serde_json::Value::Array(words) => words
                    .iter()
                    .filter_map(serde_json::Value::as_str)
                    .collect::<Vec<_>>()
                    .join(" "),
                _ => return None,
            };
            (!command.trim().is_empty()).then(|| format!("$ {command}"))
        }
        _ => None,
    }
}

/// A list of steps with their marks (`[x]` done, `[~]` under way, `[ ]` to
/// do), as the assistant's subtasks and an agent's plan are kept.
fn checklist(list: &str) -> impl IntoView + use<> {
    let rows = list
        .lines()
        .filter_map(|line| {
            let (mark, text) = line.split_at_checked(3)?;
            let (icon, tone) = match mark {
                "[x]" => ("check_circle", "icon-fill text-success"),
                "[~]" => ("radio_button_checked", "text-primary"),
                "[ ]" => ("radio_button_unchecked", "text-on-surface-variant"),
                _ => return None,
            };
            let done = mark == "[x]";
            Some(view! {
                <li class="flex items-start gap-2" data-step=mark.to_owned()>
                    <span class=format!("icon mt-px flex-none text-[1.0625rem] {tone}") aria-hidden="true">{icon}</span>
                    <span
                        class="min-w-0 [overflow-wrap:anywhere]"
                        class:text-on-surface-variant=done
                        class=("font-[620]", mark == "[~]")
                    >
                        {text.trim().to_owned()}
                    </span>
                </li>
            })
        })
        .collect_view();
    view! { <ul class="selectable flex flex-col gap-1 px-3 pb-3 text-sm">{rows}</ul> }
}

/// What a subagent's card holds: the task it was given, the steps it took
/// and its report. The card's text is the steps, an empty line, and the
/// report; while the subagent works there are only steps. The task and the
/// report are prose, so they wrap between words, and the report is the
/// Markdown a model writes.
fn subagent_body(
    app: App,
    task: Option<String>,
    output: Option<String>,
    working: bool,
) -> impl IntoView {
    let output = output.unwrap_or_default();
    let (steps, report) = match output.split_once("\n\n") {
        Some((steps, report)) => (steps.to_owned(), report.to_owned()),
        None if working => (output, String::new()),
        None => (String::new(), output),
    };
    let steps: Vec<String> = steps
        .lines()
        .map(str::trim)
        .filter(|step| !step.is_empty())
        .map(str::to_owned)
        .collect();
    let report = report.trim().to_owned();
    let root = Signal::derive(move || {
        app.workspace.with(|workspace| {
            workspace
                .as_ref()
                .map(|w| w.root.clone())
                .unwrap_or_default()
        })
    });
    view! {
        {task
            .map(|task| {
                view! {
                    <p
                        class="selectable max-h-40 overflow-auto rounded-md bg-surface-container-lowest px-2.5 py-1.5 text-xs whitespace-pre-wrap text-on-surface-variant [overflow-wrap:anywhere]"
                        data-subagent-task=""
                    >
                        {task}
                    </p>
                }
            })}
        {(!steps.is_empty())
            .then(|| {
                view! {
                    <ul class="selectable flex flex-col gap-0.5 text-xs text-on-surface-variant" data-subagent-steps="">
                        {steps
                            .into_iter()
                            .map(|step| {
                                view! {
                                    <li class="flex items-start gap-1.5">
                                        <span class="icon mt-px flex-none text-[0.9375rem]" aria-hidden="true">"chevron_right"</span>
                                        <span class="min-w-0 font-mono [overflow-wrap:anywhere]">{step}</span>
                                    </li>
                                }
                            })
                            .collect_view()}
                    </ul>
                }
            })}
        {(!report.is_empty())
            .then(|| {
                let html = crate::markdown::render_chat(&report);
                view! {
                    <div
                        class="prose prose-compact selectable max-h-80 overflow-auto"
                        data-subagent-report=""
                        inner_html=html
                        on:click=move |event| crate::editor::preview::follow_link(app, &root.get_untracked(), &event)
                    ></div>
                }
            })}
    }
}

#[component]
fn ToolCard(
    call_id: String,
    name: String,
    args: String,
    summary: String,
    status: ToolStatus,
    result: Option<ToolResult>,
) -> impl IntoView {
    let app = use_app();
    let assistant = use_assistant();
    // A call that waits for an answer opens by default; once the user toggles
    // a card, that preference survives streaming redraws.
    let default_open = matches!(status, ToolStatus::AwaitingApproval);
    let call = StoredValue::new(call_id);
    let open = move || {
        assistant
            .tool_open
            .with(|map| map.get(&call.get_value()).copied())
            .unwrap_or(default_open)
    };
    let toggle_open = move |_| {
        let next = !open();
        let id = call.get_value();
        assistant.tool_open.update(|map| {
            map.insert(id, next);
        });
    };
    let decide = move |decision: ToolDecision| {
        let Some(session) = assistant.session_id.get_untracked() else {
            return;
        };
        spawn(async move {
            if let Err(error) = api::ai_decide(&session, &call.get_value(), decision).await {
                app.error("Could not pass on your answer", &error);
            }
        });
    };
    let indicator = match status {
        ToolStatus::Pending | ToolStatus::Running => view! { <Spinner class="text-primary" /> }.into_any(),
        ToolStatus::AwaitingApproval | ToolStatus::AwaitingAnswer => {
            view! { <span class="icon icon-fill text-[1.0625rem] text-tertiary" aria-hidden="true">"help"</span> }.into_any()
        }
        ToolStatus::Done => view! { <span class="icon text-[1.0625rem] text-success" aria-hidden="true">"check"</span> }.into_any(),
        ToolStatus::Failed => view! { <span class="icon text-[1.0625rem] text-error" aria-hidden="true">"close"</span> }.into_any(),
        ToolStatus::Denied => {
            view! { <span class="icon text-[1.0625rem] text-on-surface-variant" aria-hidden="true">"block"</span> }.into_any()
        }
    };
    let parsed = serde_json::from_str::<serde_json::Value>(&args).ok();
    // What a call was given, where that says more than its summary: a
    // subagent's task in its own words, anything else as its arguments.
    let empty = parsed
        .as_ref()
        .and_then(serde_json::Value::as_object)
        .is_some_and(serde_json::Map::is_empty);
    let is_list = name == TASKS_TOOL || name == AGENT_PLAN_TOOL;
    let is_subagent = name == SUBAGENT_TOOL;
    let working = matches!(status, ToolStatus::Pending | ToolStatus::Running);
    let pretty_args = if is_subagent {
        parsed
            .as_ref()
            .and_then(|value| value.get("prompt")?.as_str().map(str::to_owned))
    } else if empty || is_list {
        None
    } else {
        Some(
            parsed
                .as_ref()
                .and_then(|value| serde_json::to_string_pretty(value).ok())
                .unwrap_or(args),
        )
    };
    // The change as it was made once the call has run; before that, what
    // it asks to do.
    let diff = result
        .as_ref()
        .and_then(|result| result.diff.clone())
        .or_else(|| preview(&name, parsed.as_ref()?));
    let output = result
        .as_ref()
        .map(|result| result.output.clone())
        .filter(|output| !output.trim().is_empty());
    let paths = result
        .as_ref()
        .map(|result| result.paths.clone())
        .unwrap_or_default();
    // In a conversation that closing Quark cut off, nothing is waiting any
    // more: the call is taken up, or not, with the rest of the work.
    let waiting = status == ToolStatus::AwaitingApproval && !assistant.interrupted.get_untracked();
    // An agent asks in its own words: its answers stand in for the usual three.
    let choose = move |choice: String| {
        let Some(session) = assistant.session_id.get_untracked() else {
            return;
        };
        spawn(async move {
            if let Err(error) = api::ai_choose(&session, &call.get_value(), &choice).await {
                app.error("Could not pass on your answer", &error);
            }
        });
    };
    let offered = move || {
        assistant
            .choices
            .with(|choices| choices.get(&call.get_value()).cloned())
            .filter(|choices| !choices.is_empty())
    };
    if is_list {
        // A list is for reading: it shows whole, and is not a card to open.
        let list = output.clone().unwrap_or_default();
        return view! {
            // A later list replaces this one, which then keeps its heading
            // only (see `[data-tool-list]` in the stylesheet).
            <div class="overflow-hidden rounded-lg bg-surface-container-high text-sm" data-tool=name.clone() data-tool-list="">
                <div class="flex items-center gap-2 px-3 py-2">
                    <span class="icon flex-none text-[1.125rem] text-on-surface-variant" aria-hidden="true">{tool_icon(&name)}</span>
                    <span class="min-w-0 flex-1 truncate font-[620]">{summary}</span>
                    {indicator}
                </div>
                {checklist(&list)}
            </div>
        }
        .into_any();
    }
    view! {
        <div class="overflow-hidden rounded-lg bg-surface-container-high text-sm" data-tool=name.clone()>
            <button type="button" class="state flex w-full items-center gap-2 px-3 py-2 text-left" on:click=toggle_open>
                <span class="icon flex-none text-[1.125rem] text-on-surface-variant" aria-hidden="true">{tool_icon(&name)}</span>
                <span class="min-w-0 flex-1 truncate">{summary}</span>
                {indicator}
            </button>
            <Show when=open>
                <div class="flex flex-col gap-2 px-3 pb-3 empty:hidden">
                    {is_subagent.then(|| subagent_body(app, pretty_args.clone(), output.clone(), working))}
                    {pretty_args
                        .clone()
                        .filter(|_| diff.is_none() && !is_subagent)
                        .map(|pretty| {
                            view! {
                                <pre class="selectable max-h-40 overflow-auto rounded-md bg-surface-container-lowest px-2 py-1 font-mono text-xs whitespace-pre-wrap break-all">
                                    {pretty}
                                </pre>
                            }
                        })}
                    {diff.as_deref().map(diff_view)}
                    {output
                        .clone()
                        .filter(|_| !is_subagent)
                        .map(|output| {
                            view! {
                                <pre class="selectable max-h-60 overflow-auto rounded-md bg-surface-container-lowest px-2 py-1 font-mono text-xs whitespace-pre-wrap break-all">
                                    {output}
                                </pre>
                            }
                        })}
                    {(!paths.is_empty())
                        .then(|| {
                            paths
                                .clone()
                                .into_iter()
                                .map(|path| {
                                    let label = file_name(&path).to_owned();
                                    view! {
                                        <button type="button" class="chip state w-fit" on:click=move |_| app.open_file(path.clone(), None)>
                                            <span class="icon text-[1rem]" aria-hidden="true">"open_in_new"</span>
                                            {label}
                                        </button>
                                    }
                                })
                                .collect_view()
                        })}
                </div>
            </Show>
            {waiting
                .then(|| {
                    view! {
                        <div class="flex flex-wrap items-center gap-1.5 px-3 pb-3" data-waiting="">
                            {move || match offered() {
                                Some(choices) => choice_buttons(choices, choose).into_any(),
                                None => view! {
                                    <Button label="Allow" kind=ButtonKind::Filled small=true icon="check" on_click=move |_| decide(ToolDecision::AllowOnce) />
                                    <Button
                                        label="Always allow in this chat"
                                        kind=ButtonKind::Tonal
                                        small=true
                                        on_click=move |_| decide(ToolDecision::AllowSession)
                                    />
                                    <Button label="Deny" kind=ButtonKind::Text small=true on_click=move |_| decide(ToolDecision::Deny) />
                                }
                                    .into_any(),
                            }}
                        </div>
                    }
                })}
        </div>
    }
    .into_any()
}

/// The answers an agent offers, as buttons: the first yes stands out, a no
/// stays quiet. The words are the agent's own.
fn choice_buttons(
    choices: Vec<AiChoice>,
    choose: impl Fn(String) + Copy + Send + Sync + 'static,
) -> impl IntoView {
    let first_yes = choices.iter().position(|choice| choice.kind.allows());
    choices
        .into_iter()
        .enumerate()
        .map(|(index, choice)| {
            let kind = if Some(index) == first_yes {
                ButtonKind::Filled
            } else if choice.kind.allows() {
                ButtonKind::Tonal
            } else {
                ButtonKind::Text
            };
            let id = choice.id.clone();
            view! {
                <Button
                    label=choice.label.clone()
                    kind=kind
                    small=true
                    icon=if Some(index) == first_yes { "check" } else { "" }
                    on_click=move |_| choose(id.clone())
                />
            }
        })
        .collect_view()
}

/// The assistant's questions (its `ask_user` tool), with what each one
/// offers and — always — a field for an answer of the user's own. Once
/// answered, the card shows what was said.
#[component]
fn QuestionCard(
    call_id: String,
    questions: Vec<AiQuestion>,
    status: ToolStatus,
    result: Option<ToolResult>,
) -> impl IntoView {
    let app = use_app();
    let assistant = use_assistant();
    let call = StoredValue::new(call_id);
    let count = questions.len();
    let asked = StoredValue::new(questions);
    // What has been chosen and written so far lives with the conversation,
    // so that it outlives a redraw.
    let draft = move |index: usize| {
        assistant.answers.with(|drafts| {
            drafts
                .get(&call.get_value())
                .and_then(|answers| answers.get(index).cloned())
                .unwrap_or_default()
        })
    };
    let change = move |index: usize, change: &dyn Fn(&mut AiAnswer)| {
        assistant.answers.update(|drafts| {
            let answers = drafts.entry(call.get_value()).or_default();
            answers.resize(count.max(answers.len()), AiAnswer::default());
            change(&mut answers[index]);
        });
    };
    let complete = move || (0..count).all(|index| !draft(index).is_empty());
    let submit = move |answers: Vec<AiAnswer>| {
        let Some(session) = assistant.session_id.get_untracked() else {
            return;
        };
        spawn(async move {
            if let Err(error) = api::ai_answer(&session, &call.get_value(), &answers).await {
                app.error("Could not pass on your answer", &error);
            }
        });
    };
    let send = move || {
        let answers: Vec<AiAnswer> = (0..count)
            .map(|index| {
                let mut answer = untrack(|| draft(index));
                answer.other = answer.other.trim().to_owned();
                answer
            })
            .collect();
        submit(answers);
    };

    // In a conversation that closing Quark cut off, nobody waits for the
    // answer any more.
    let cut_off = assistant.interrupted.get_untracked();
    if status != ToolStatus::AwaitingAnswer || cut_off {
        // Answered (or not): each question with what was said to it. The
        // result holds them as "question", "→ answer" pairs.
        let said = result
            .as_ref()
            .map(|result| result.output.clone())
            .unwrap_or_default();
        let answered = result.as_ref().is_some_and(|result| result.ok);
        let pairs: Vec<(String, String)> = said
            .split("\n\n")
            .filter_map(|pair| {
                let (question, answer) = pair.split_once("\n\u{2192} ")?;
                Some((question.trim().to_owned(), answer.trim().to_owned()))
            })
            .collect();
        let waiting = !status.is_final() && !cut_off;
        return view! {
            <div class="flex flex-col gap-2 rounded-xl bg-surface-container-high px-3 py-2.5 text-sm" data-questions="answered">
                {if pairs.is_empty() {
                    let first = asked.with_value(|asked| asked.first().map(|question| question.question.clone())).unwrap_or_default();
                    view! {
                        <div class="flex items-start gap-2">
                            <span class="icon mt-0.5 flex-none text-[1.125rem] text-on-surface-variant" aria-hidden="true">"help"</span>
                            <div class="min-w-0 flex-1">
                                <p class="[overflow-wrap:anywhere]">{first}</p>
                                <p class="mt-0.5 text-xs text-on-surface-variant">
                                    {if waiting { "Being asked\u{2026}" } else if answered { "No answer was given." } else { "Not answered." }}
                                </p>
                            </div>
                        </div>
                    }
                        .into_any()
                } else {
                    pairs
                        .into_iter()
                        .map(|(question, answer)| {
                            view! {
                                <div class="flex items-start gap-2">
                                    <span class="icon mt-0.5 flex-none text-[1.125rem] text-success" aria-hidden="true">"check"</span>
                                    <div class="min-w-0 flex-1">
                                        <p class="text-xs text-on-surface-variant [overflow-wrap:anywhere]">{question}</p>
                                        <p class="selectable font-[620] [overflow-wrap:anywhere]">{answer}</p>
                                    </div>
                                </div>
                            }
                        })
                        .collect_view()
                        .into_any()
                }}
            </div>
        }
        .into_any();
    }

    let questions = asked.get_value();
    view! {
        <div class="flex flex-col gap-3 rounded-xl bg-surface-container-high p-3 text-sm ring-1 ring-tertiary/40" data-questions="open">
            <div class="flex items-center gap-2 text-xs font-[640] text-tertiary">
                <span class="icon icon-fill text-[1.0625rem]" aria-hidden="true">"help"</span>
                {if count == 1 { "The assistant has a question" } else { "The assistant has questions" }}
            </div>
            {questions
                .into_iter()
                .enumerate()
                .map(|(index, question)| {
                    let many = question.multi_select;
                    let options = question
                        .options
                        .into_iter()
                        .map(|option| {
                            let label = StoredValue::new(option.label.clone());
                            let chosen = move || draft(index).chosen.iter().any(|chosen| label.with_value(|label| chosen == label));
                            view! {
                                <button
                                    type="button"
                                    class="state flex w-full items-start gap-2 rounded-lg px-2 py-1.5 text-left aria-pressed:bg-secondary-container aria-pressed:text-on-secondary-container"
                                    aria-pressed=move || if chosen() { "true" } else { "false" }
                                    on:click=move |_| {
                                        let label = label.get_value();
                                        change(index, &|answer| {
                                            if many {
                                                if answer.chosen.contains(&label) {
                                                    answer.chosen.retain(|chosen| *chosen != label);
                                                } else {
                                                    answer.chosen.push(label.clone());
                                                }
                                            } else {
                                                // One answer: this one, in place of whatever was said before.
                                                answer.chosen = vec![label.clone()];
                                                answer.other.clear();
                                            }
                                        });
                                    }
                                >
                                    <span class="icon mt-px flex-none text-[1.125rem]" class:icon-fill=chosen aria-hidden="true">
                                        {move || match (many, chosen()) {
                                            (true, true) => "check_box",
                                            (true, false) => "check_box_outline_blank",
                                            (false, true) => "radio_button_checked",
                                            (false, false) => "radio_button_unchecked",
                                        }}
                                    </span>
                                    <span class="min-w-0 flex-1">
                                        <span class="block font-[620] [overflow-wrap:anywhere]">{option.label}</span>
                                        {(!option.description.is_empty())
                                            .then(|| view! { <span class="block text-xs opacity-80 [overflow-wrap:anywhere]">{option.description}</span> })}
                                    </span>
                                </button>
                            }
                        })
                        .collect_view();
                    view! {
                        <div class="flex flex-col gap-1" data-question=index>
                            <div class="flex flex-wrap items-baseline gap-x-2 gap-y-0.5 px-1">
                                {(!question.header.is_empty())
                                    .then(|| view! { <span class="chip h-5 flex-none px-2 text-[0.6875rem]">{question.header}</span> })}
                                <span class="min-w-0 font-[620] [overflow-wrap:anywhere]">{question.question}</span>
                                {many.then(|| view! { <span class="text-xs text-on-surface-variant">"Choose any"</span> })}
                            </div>
                            {options}
                            // Whatever is offered, the user can say something else.
                            <span class="field mt-0.5">
                                <span class="icon text-[1.0625rem] text-on-surface-variant" aria-hidden="true">"edit"</span>
                                <input
                                    type="text"
                                    spellcheck="false"
                                    autocomplete="off"
                                    aria-label="Other: your own answer"
                                    placeholder=if many { "Other: add your own" } else { "Other: write your own answer" }
                                    prop:value=move || draft(index).other
                                    on:input=move |event| {
                                        let typed = event_target_value(&event);
                                        change(index, &|answer| {
                                            // One answer: what is written, in place of what was chosen.
                                            if !many && !typed.trim().is_empty() {
                                                answer.chosen.clear();
                                            }
                                            answer.other.clone_from(&typed);
                                        });
                                    }
                                    on:keydown=move |event| {
                                        if event.key() == "Enter" && !event.is_composing() && complete() {
                                            event.prevent_default();
                                            send();
                                        }
                                    }
                                />
                            </span>
                        </div>
                    }
                })
                .collect_view()}
            <div class="flex items-center justify-end gap-1.5">
                <Button
                    label="Skip"
                    kind=ButtonKind::Text
                    small=true
                    tip="Leave the questions unanswered: the assistant goes by its own judgement."
                    on_click=move |_| submit(vec![AiAnswer::default(); count])
                />
                <Button
                    label=if count == 1 { "Send answer" } else { "Send answers" }
                    kind=ButtonKind::Filled
                    small=true
                    icon="arrow_upward"
                    disabled=Signal::derive(move || !complete())
                    on_click=move |_| send()
                />
            </div>
        </div>
    }
    .into_any()
}

#[component]
fn MessageView(message: Message) -> impl IntoView {
    let app = use_app();
    let root = Signal::derive(move || {
        app.workspace.with(|workspace| {
            workspace
                .as_ref()
                .map(|w| w.root.clone())
                .unwrap_or_default()
        })
    });
    let parts = message.parts;
    let error = message.error;
    let assistant = use_assistant();
    let id = StoredValue::new(message.id.clone());
    if message.role == AiRole::User && message.automatic {
        // What Quark wrote in the user's place: a mark between the rounds
        // of work on a goal, not a bubble.
        return view! {
            <div class="flex items-center gap-2 text-xs text-on-surface-variant" data-automatic="">
                <span class="h-px flex-1 bg-outline-variant"></span>
                <span class="icon text-[0.9375rem]" aria-hidden="true">"rocket_launch"</span>
                "Not there yet: back to the goal"
                <span class="h-px flex-1 bg-outline-variant"></span>
            </div>
        }
        .into_any();
    }
    if message.role == AiRole::User {
        return view! {
            <div class="flex flex-col items-end gap-1 pl-8">
                {move || {
                    let parts = parts.get();
                    let texts = parts
                        .iter()
                        .filter_map(|part| match part {
                            AiPart::Text { text } => Some(view! {
                                <div class="selectable max-w-full rounded-2xl rounded-br-md bg-primary-container px-3.5 py-2 text-sm whitespace-pre-wrap text-on-primary-container [overflow-wrap:anywhere]">
                                    {text.clone()}
                                </div>
                            }),
                            _ => None,
                        })
                        .collect_view();
                    // What the message brought along, side by side: what was
                    // attached and what it named with `@` and `$`.
                    let chips: Vec<_> = parts
                        .iter()
                        .filter_map(|part| match part {
                            AiPart::Attachment { attachment } => Some(attachment),
                            _ => None,
                        })
                        .map(|attachment| {
                            let (icon, label) = match attachment {
                                AiAttachment::File { path } => ("description", file_name(path).to_owned()),
                                AiAttachment::Selection { path, range, .. } => (
                                    "text_select_start",
                                    format!("{} lines {}\u{2013}{}", file_name(path), range.start.line + 1, range.end.line + 1),
                                ),
                                AiAttachment::Diagnostics { path, .. } => ("error", format!("Problems in {}", file_name(path))),
                                AiAttachment::Text { label, .. } => ("notes", label.clone()),
                                AiAttachment::Folder { path } => ("folder", file_name(path).to_owned()),
                                AiAttachment::Skill { name } => ("menu_book", name.clone()),
                            };
                            view! {
                                <span class="chip min-w-0">
                                    <span class="icon text-[1rem]" aria-hidden="true">{icon}</span>
                                    <span class="truncate">{label}</span>
                                </span>
                            }
                        })
                        .collect();
                    view! {
                        {texts}
                        {(!chips.is_empty())
                            .then(|| view! { <div class="flex max-w-full flex-wrap justify-end gap-1">{chips}</div> })}
                    }
                }}
            </div>
        }
        .into_any();
    }
    let message_id = StoredValue::new(message.id);
    view! {
        <div class="chat-message flex flex-col gap-2">
            {move || {
                parts
                    .get()
                    .into_iter()
                    .enumerate()
                    .map(|(index, part)| match part {
                        AiPart::Text { text } => {
                            let html = crate::markdown::render_chat(&text);
                            view! {
                                <div
                                    class="prose prose-compact selectable"
                                    inner_html=html
                                    on:click=move |event| crate::editor::preview::follow_link(app, &root.get_untracked(), &event)
                                ></div>
                            }
                                .into_any()
                        }
                        AiPart::Reasoning { text } => {
                            let key = (message_id.get_value(), index);
                            let toggle_key = key.clone();
                            let open = Signal::derive(move || {
                                assistant.reasoning_open.with(|set| set.contains(&key))
                            });
                            view! {
                                <div class="rounded-lg text-xs text-on-surface-variant">
                                    <button
                                        type="button"
                                        class="state flex w-fit cursor-pointer items-center gap-1 rounded-full py-0.5 pr-2.5 pl-1.5"
                                        aria-expanded=move || if open.get() { "true" } else { "false" }
                                        on:click=move |_| {
                                            let key = toggle_key.clone();
                                            assistant.reasoning_open.update(|set| {
                                                if !set.remove(&key) {
                                                    set.insert(key);
                                                }
                                            });
                                        }
                                    >
                                        <span
                                            class="icon text-[1rem] transition-transform"
                                            style:transform=move || if open.get() { "rotate(90deg)" } else { "none" }
                                            aria-hidden="true"
                                        >
                                            "chevron_right"
                                        </span>
                                        "Thinking"
                                    </button>
                                    <Show when=move || open.get()>
                                        <div class="selectable mt-1 border-l-2 border-outline-variant pl-3 whitespace-pre-wrap italic">{text.clone()}</div>
                                    </Show>
                                </div>
                            }
                                .into_any()
                        }
                        AiPart::ToolCall { call_id, name, args, summary, status, result } => {
                            // A question is not a card of arguments: it is
                            // asked, and answered where it stands.
                            match (name == ASK_TOOL).then(|| AiQuestion::parse_all(&args).ok()).flatten() {
                                Some(questions) if status != ToolStatus::Pending => {
                                    view! { <QuestionCard call_id=call_id questions=questions status=status result=result /> }.into_any()
                                }
                                _ => view! { <ToolCard call_id=call_id name=name args=args summary=summary status=status result=result /> }.into_any(),
                            }
                        }
                        AiPart::Compaction { compaction } => {
                            let key = (message_id.get_value(), index);
                            view! { <CompactionRow key=key compaction=compaction /> }.into_any()
                        }
                        AiPart::Attachment { .. } => ().into_any(),
                    })
                    .collect_view()
            }}
            {move || {
                error
                    .get()
                    .map(|message| {
                        // The turn can be taken up again where it stopped,
                        // as long as nothing has been said since.
                        let is_last = move || {
                            assistant
                                .messages
                                .with(|messages| {
                                    messages
                                        .last()
                                        .is_some_and(|last| id.with_value(|id| last.id == *id))
                                })
                        };
                        view! {
                            <div class="flex flex-col items-start gap-1.5">
                                <div class="selectable flex items-start gap-2 self-stretch rounded-lg bg-error-container px-3 py-2 text-sm text-on-error-container">
                                    <span class="icon icon-fill mt-0.5 flex-none text-[1.125rem]" aria-hidden="true">"error"</span>
                                    <span class="min-w-0 [overflow-wrap:anywhere]">{message}</span>
                                </div>
                                <Show when=move || is_last() && !assistant.busy.get()>
                                    <Button
                                        label="Try again"
                                        kind=ButtonKind::Tonal
                                        icon="replay"
                                        small=true
                                        tip="Make the request that failed again. What the assistant had done before it stays."
                                        on_click=move |_| retry(app, assistant)
                                    />
                                </Show>
                            </div>
                        }
                    })
            }}
        </div>
    }
    .into_any()
}

/// The provider and model picker.
fn model_menu(app: App, assistant: Assistant, event: &web_sys::MouseEvent) {
    let chosen =
        untrack(|| assistant.selection(app)).map(|(provider, model)| (provider.id, model.id));
    let mut items = Vec::new();
    for provider in assistant
        .providers
        .get_untracked()
        .into_iter()
        .filter(|provider| provider.enabled)
    {
        items.push(match mark_of(&provider) {
            Some(agent) => MenuItem::marked(provider.name.clone(), agent),
            None => MenuItem::label(provider.name.clone()),
        });
        if provider.models.is_empty() {
            let id = provider.id.clone();
            items.push(
                MenuItem::action("Look for models", move || {
                    let id = id.clone();
                    spawn(async move {
                        match api::ai_models(&id, true).await {
                            Ok(models) if models.is_empty() => app.info("The server lists no models. Add their names on the Providers page."),
                            Ok(_) => assistant.load_providers(),
                            Err(error) => app.error("Could not list the models", &error),
                        }
                    });
                })
                .icon("refresh"),
            );
        }
        for model in &provider.models {
            let (provider_id, model_id) = (provider.id.clone(), model.id.clone());
            let checked = chosen
                .as_ref()
                .is_some_and(|(p, m)| *p == provider_id && *m == model_id);
            items.push(
                MenuItem::action(model.display().to_owned(), move || {
                    let (provider_id, model_id) = (provider_id.clone(), model_id.clone());
                    app.update_settings(|settings| {
                        settings.ai.provider_id = Some(provider_id);
                        settings.ai.model = Some(model_id);
                    });
                })
                .checked(checked)
                .terms(model.id.clone()),
            );
        }
    }
    open_list_for(
        app,
        event,
        items,
        MenuSearch {
            placeholder: "Search models".to_owned(),
            pinned: MenuItem::action("Manage providers\u{2026}", move || open_providers(app))
                .icon("hub"),
        },
    );
}

#[component]
fn Composer() -> impl IntoView {
    let app = use_app();
    let assistant = use_assistant();
    let selection = Memo::new(move |_| {
        assistant
            .selection(app)
            .map(|(provider, model)| (provider.name, model))
    });
    // The agent in use, when the provider is one: its id, the preset whose
    // mark stands for it, and its name.
    let agent = Memo::new(move |_| {
        assistant.selection(app).and_then(|(provider, _)| {
            provider.kind.is_agent().then(|| {
                (
                    provider.id.clone(),
                    mark_of(&provider),
                    provider.name.clone(),
                )
            })
        })
    });
    // What its harness understands after a slash is known once a
    // conversation with it has begun, and may change with every turn.
    Effect::new(move |_| {
        let busy = assistant.busy.get();
        match agent.get() {
            Some((id, _, _)) if !busy => assistant.load_commands(id),
            Some(_) => {}
            None => assistant.commands.set(Vec::new()),
        }
    });
    let mode = Signal::derive(move || app.settings.with(|settings| settings.ai.mode));
    let approval = Signal::derive(move || app.settings.with(|settings| settings.ai.approval));
    let efforts = Memo::new(move |_| {
        selection.with(|chosen| {
            chosen
                .as_ref()
                .map(|(_, model)| model.efforts.clone())
                .unwrap_or_default()
        })
    });
    // What a mention being typed could name. The list is a convenience: the
    // backend finds mentions in the text that is sent, picked or typed.
    let area = NodeRef::<html::Textarea>::new();
    let trigger = RwSignal::new(None::<Trigger>);
    let items = RwSignal::new(Vec::<Item>::new());
    let selected = RwSignal::new(0usize);
    // Replies can arrive out of order; only the latest question counts.
    let asked = StoredValue::new(0u64);
    // The mention the list was closed for with Escape, by where it starts.
    let dismissed = StoredValue::new(None::<usize>);
    let close = move || {
        asked.update_value(|serial| *serial += 1);
        trigger.set(None);
        items.set(Vec::new());
    };
    let refresh = move || {
        let Some(area) = area.get_untracked() else {
            return;
        };
        let text = area.value();
        let caret = |position: Result<Option<u32>, _>| position.ok().flatten();
        let (start, end) = (caret(area.selection_start()), caret(area.selection_end()));
        let found = match (start, end) {
            // A selection is not a caret.
            (Some(start), Some(end)) if start == end => {
                mention::trigger(&text, mention::byte_index(&text, start as usize))
            }
            _ => None,
        };
        let Some(found) = found else {
            dismissed.set_value(None);
            return close();
        };
        if dismissed.get_value() == Some(found.start) {
            return;
        }
        dismissed.set_value(None);
        // Moving through the list with the arrow keys asks nothing new.
        if trigger.with_untracked(|open| open.as_ref() == Some(&found)) {
            return;
        }
        let ticket = asked.get_value() + 1;
        asked.set_value(ticket);
        spawn(async move {
            // As many as fit above the composer without scrolling.
            const SHOWN: usize = 8;
            let found_items = match found.kind {
                Kind::Path => api::find_paths(&found.query, SHOWN)
                    .await
                    .map(|paths| paths.into_iter().map(Item::Path).collect()),
                Kind::Skill => api::ai_skills()
                    .await
                    .map(|skills| mention::matching_skills(skills, &found.query, SHOWN)),
            };
            if asked.get_value() != ticket {
                return;
            }
            match found_items {
                Ok(list) if !list.is_empty() => {
                    selected.set(0);
                    items.set(list);
                    trigger.set(Some(found));
                }
                _ => close(),
            }
        });
    };
    let pick = Callback::new(move |index: usize| {
        let (Some(open), Some(item), Some(area)) = (
            trigger.get_untracked(),
            items.with_untracked(|items| items.get(index).cloned()),
            area.get_untracked(),
        ) else {
            return;
        };
        // More may have been typed since the list was asked for: what is
        // replaced is the mention as it stands now.
        let written = area.value();
        let now = area
            .selection_start()
            .ok()
            .flatten()
            .and_then(|caret| {
                mention::trigger(&written, mention::byte_index(&written, caret as usize))
            })
            .filter(|now| now.start == open.start && now.kind == open.kind)
            .unwrap_or(open);
        let (text, caret) = mention::complete(&written, &now, &item);
        let at = mention::utf16_index(&text, caret) as u32;
        area.set_value(&text);
        _ = area.set_selection_range(at, at);
        assistant.draft.set(text);
        _ = area.focus();
        // The field is written again from the draft; the caret stays put.
        let field = area.clone();
        next_frame(move || {
            _ = field.set_selection_range(at, at);
        });
        // A folder shows what is in it next; anything else is done.
        refresh();
    });
    // The list is built once per mention, not once per letter.
    let open_kind = Memo::new(move |_| trigger.with(|open| open.as_ref().map(|open| open.kind)));
    let keys = Callback::new(move |event: web_sys::KeyboardEvent| {
        if trigger.with_untracked(Option::is_some) && !event.is_composing() {
            let count = items.with_untracked(Vec::len).max(1);
            match event.key().as_str() {
                "ArrowDown" => {
                    event.prevent_default();
                    return selected.update(|index| *index = (*index + 1) % count);
                }
                "ArrowUp" => {
                    event.prevent_default();
                    return selected.update(|index| *index = (*index + count - 1) % count);
                }
                "Enter" | "Tab" => {
                    event.prevent_default();
                    return pick.run(selected.get_untracked());
                }
                "Escape" => {
                    event.prevent_default();
                    event.stop_propagation();
                    dismissed.set_value(
                        trigger.with_untracked(|open| open.as_ref().map(|open| open.start)),
                    );
                    return close();
                }
                _ => {}
            }
        }
        if event.key() == "Enter" && !event.shift_key() && !event.is_composing() {
            event.prevent_default();
            close();
            send(app, assistant);
        }
    });
    let active_file = Memo::new(move |_| app.active_path().map(|path| file_name(&path).to_owned()));
    let approval_menu = move |event: web_sys::MouseEvent| {
        let item = |label: &str, policy: ApprovalPolicy| {
            MenuItem::action(label, move || {
                app.update_settings(|settings| settings.ai.approval = policy)
            })
            .checked(approval.get_untracked() == policy)
        };
        open_menu_for(
            app,
            &event,
            vec![
                MenuItem::label("Before the agent acts"),
                item("Ask every time", ApprovalPolicy::Ask),
                item(
                    "Edit files freely, ask for commands",
                    ApprovalPolicy::AutoEdit,
                ),
                item("Never ask (YOLO mode)", ApprovalPolicy::Auto),
            ],
        );
    };
    let yolo = Signal::derive(move || approval.get().is_yolo());
    // The level the next message asks for: the chosen one where the model
    // has it, else none, which leaves it to the model.
    let effort = Memo::new(move |_| {
        app.settings
            .with(|settings| settings.ai.effort.clone())
            .filter(|chosen| efforts.with(|levels| levels.contains(chosen)))
    });
    let effort_menu = move |event: web_sys::MouseEvent| {
        let current = effort.get_untracked();
        let mut items = vec![MenuItem::label("Reasoning effort")];
        items.push(
            MenuItem::action("Model default", move || {
                app.update_settings(|settings| settings.ai.effort = None)
            })
            .checked(current.is_none()),
        );
        for effort in efforts.get_untracked() {
            let chosen = effort.clone();
            items.push(
                MenuItem::action(effort.clone(), move || {
                    let chosen = chosen.clone();
                    app.update_settings(|settings| settings.ai.effort = Some(chosen));
                })
                .checked(current.as_deref() == Some(effort.as_str())),
            );
        }
        open_menu_for(app, &event, items);
    };
    view! {
        <div
            class="relative m-2 flex flex-none flex-col gap-1 rounded-2xl bg-surface-container-high p-2 ring-primary transition-shadow focus-within:ring-2"
            // The caret moves by typing, by the arrow keys and by the pointer.
            on:input=move |_| refresh()
            on:keyup=move |event| {
                if !matches!(event.key().as_str(), "ArrowDown" | "ArrowUp" | "Enter" | "Tab" | "Escape") {
                    refresh();
                }
            }
            on:click=move |_| refresh()
            on:focusout=move |_| close()
        >
            {move || {
                open_kind
                    .get()
                    .map(|kind| view! { <MentionList items=items selected=selected kind=kind on_pick=pick /> })
            }}
            // What waits to go with the message.
            <Show when=move || !assistant.attached.with(Vec::is_empty)>
                <div class="flex flex-wrap gap-1 px-0.5 pt-0.5" data-attached="">
                    {move || {
                        assistant
                            .attached
                            .get()
                            .into_iter()
                            .enumerate()
                            .map(|(index, attachment)| {
                            let (icon, label) = match &attachment {
                                AiAttachment::File { path } | AiAttachment::Folder { path } => ("description", file_name(path).to_owned()),
                                AiAttachment::Selection { path, .. } => ("text_select_start", file_name(path).to_owned()),
                                AiAttachment::Diagnostics { path, .. } => ("error", format!("Problems in {}", file_name(path))),
                                AiAttachment::Text { label, .. } => ("notes", label.clone()),
                                AiAttachment::Skill { name } => ("menu_book", name.clone()),
                            };
                            view! {
                                <span class="chip min-w-0 pr-0.5">
                                    <span class="icon text-[1rem]" aria-hidden="true">{icon}</span>
                                    <span class="truncate">{label}</span>
                                    <button
                                        type="button"
                                        class="icon-btn icon-btn-sm size-5 flex-none"
                                        aria-label="Do not send this along"
                                        data-tip="Do not send this along"
                                        on:click=move |_| {
                                            assistant
                                                .attached
                                                .update(|attached| {
                                                    if index < attached.len() {
                                                        attached.remove(index);
                                                    }
                                                });
                                        }
                                    >
                                        <span class="icon text-[0.875rem]" aria-hidden="true">"close"</span>
                                    </button>
                                </span>
                            }
                            })
                            .collect_view()
                    }}
                </div>
            </Show>
            <TextArea
                value=assistant.draft
                placeholder="Ask about your code. @ adds a file, $ a skill, /goal sets a goal"
                label="Message"
                min_rows=2
                max_rows=12
                class="field-bare"
                on_keydown=keys
                node_ref=area
            />
            <div class="flex items-center gap-1">
                <button
                    type="button"
                    class="chip state min-w-0"
                    data-tip="Choose the provider and model"
                    on:click=move |event| model_menu(app, assistant, &event)
                >
                    {move || match agent.get() {
                        Some((_, Some(mark), _)) => view! { <BrandMark agent=mark size=1.0 /> }.into_any(),
                        Some(_) => view! { <span class="icon text-[1rem]" aria-hidden="true">"smart_toy"</span> }.into_any(),
                        None => view! { <span class="icon text-[1rem]" aria-hidden="true">"hub"</span> }.into_any(),
                    }}
                    <span class="truncate">
                        {move || {
                            let agent = agent.get().map(|(_, _, name)| name);
                            selection
                                .with(|chosen| match (chosen, agent) {
                                    // An agent left to choose its model is named itself.
                                    (Some((_, model)), Some(agent)) if model.id.is_empty() || model.id == "default" => agent,
                                    (Some((_, model)), Some(agent)) => format!("{agent} \u{00b7} {}", model.display()),
                                    (Some((_, model)), None) if !model.id.is_empty() => model.display().to_owned(),
                                    (Some((provider, _)), None) => provider.clone(),
                                    (None, _) => "Add a provider".to_owned(),
                                })
                        }}
                    </span>
                </button>
                <button
                    type="button"
                    class="chip state"
                    data-tip=move || match (mode.get() == AiMode::Agent, agent.with(Option::is_some)) {
                        (true, false) => "Agent: can read, edit and run things. Click to only ask.",
                        (false, false) => "Ask: answers only. Click to let it act.",
                        (true, true) => "Agent: works in the mode of its own that matches what you allow. Click to have it plan and answer only.",
                        (false, true) => "Ask: the agent is put in its planning or read-only mode. Click to let it act.",
                    }
                    on:click=move |_| {
                        let next = if mode.get_untracked() == AiMode::Agent { AiMode::Ask } else { AiMode::Agent };
                        app.update_settings(|settings| settings.ai.mode = next);
                    }
                >
                    <span class="icon text-[1rem]" aria-hidden="true">{move || if mode.get() == AiMode::Agent { "smart_toy" } else { "chat" }}</span>
                    {move || if mode.get() == AiMode::Agent { "Agent" } else { "Ask" }}
                </button>
                <Show when=move || mode.get() == AiMode::Agent>
                    // Acting unasked is a state worth seeing: it gets a
                    // label where the other policies get an icon.
                    <Show
                        when=move || yolo.get()
                        fallback=move || {
                            view! { <IconButton icon="shield" label="What the agent may do without asking" small=true on_click=approval_menu /> }
                        }
                    >
                        <button
                            type="button"
                            class="chip state bg-tertiary-container text-on-tertiary-container shadow-none"
                            data-tip="YOLO mode: the agent acts without asking. Click to change."
                            on:click=approval_menu
                        >
                            <span class="icon icon-fill text-[1rem]" aria-hidden="true">"bolt"</span>
                            "YOLO"
                        </button>
                    </Show>
                </Show>
                <Show when=move || selection.with(Option::is_some)>
                    <IconButton
                        icon="psychology"
                        label=Signal::derive(move || match effort.get() {
                            Some(level) => format!("Reasoning effort: {level}"),
                            None => "Reasoning effort: model default".to_owned(),
                        })
                        small=true
                        on_click=effort_menu
                    />
                </Show>
                {move || {
                    active_file
                        .get()
                        .map(|name| {
                            view! {
                                <IconButton
                                    icon="attach_file"
                                    label=Signal::derive(move || {
                                        if assistant.with_file.get() { format!("{name} is attached. Click to detach.") } else { format!("Attach {name}") }
                                    })
                                    small=true
                                    pressed=Signal::derive(move || assistant.with_file.get())
                                    on_click=move |_| assistant.with_file.update(|on| *on = !*on)
                                />
                            }
                        })
                }}
                <span class="flex-1"></span>
                <Show when=move || assistant.busy.get()>
                    <IconButton
                        icon="stop"
                        label="Stop"
                        container="tonal"
                        on_click=move |_| {
                            if let Some(session) = assistant.session_id.get_untracked() {
                                spawn(async move {
                                    _ = api::ai_cancel(&session).await;
                                });
                            }
                        }
                    />
                </Show>
                // While the assistant works, what is sent waits its turn.
                <Show when=move || !assistant.busy.get() || !assistant.draft.with(|draft| draft.trim().is_empty())>
                    <IconButton
                        icon="arrow_upward"
                        label=Signal::derive(move || {
                            if assistant.busy.get() {
                                "Send when the assistant is done".to_owned()
                            } else {
                                "Send".to_owned()
                            }
                        })
                        keys=Signal::stored(Some("Enter".to_owned()))
                        container="filled"
                        disabled=Signal::derive(move || assistant.draft.with(|draft| draft.trim().is_empty()))
                        on_click=move |_| send(app, assistant)
                    />
                </Show>
            </div>
            // What a line that begins with a slash can be: Quark's own
            // `/goal`, or with an agent the commands of its harness.
            <Show when=move || assistant.draft.with(|draft| draft.trim_start().starts_with('/'))>
                {move || match agent.get() {
                    None => view! {
                        <p class="px-1.5 pb-0.5 text-xs text-on-surface-variant" data-slash-hint="">
                            <span class="font-mono text-on-surface">"/goal "</span>
                            "and what has to be true: the assistant is sent back to work until it is, by subtasks it keeps a list of. "
                            <span class="font-mono text-on-surface">"/goal clear"</span>
                            " ends it."
                        </p>
                    }
                        .into_any(),
                    Some((_, _, name)) => {
                        // Those that match what is typed, the first few of them.
                        let typed = assistant
                            .draft
                            .with(|draft| draft.trim_start().trim_start_matches('/').split_whitespace().next().unwrap_or("").to_lowercase());
                        let known = assistant.commands.with(|commands| {
                            commands
                                .iter()
                                .filter(|command| command.name.to_lowercase().starts_with(&typed))
                                .take(6)
                                .cloned()
                                .collect::<Vec<_>>()
                        });
                        if known.is_empty() {
                            return view! {
                                <p class="px-1.5 pb-0.5 text-xs text-on-surface-variant" data-slash-hint="">
                                    {format!("What begins with a slash is a command of {name}'s own, which reads it itself.")}
                                </p>
                            }
                                .into_any();
                        }
                        view! {
                            <ul class="flex flex-col gap-0.5 px-1.5 pb-0.5 text-xs text-on-surface-variant" data-slash-hint="">
                                {known
                                    .into_iter()
                                    .map(|command| {
                                        let usage = match &command.hint {
                                            Some(hint) => format!("/{} {hint}", command.name),
                                            None => format!("/{}", command.name),
                                        };
                                        view! {
                                            <li class="flex min-w-0 gap-2">
                                                <span class="flex-none font-mono text-on-surface">{usage}</span>
                                                <span class="min-w-0 truncate">{command.description}</span>
                                            </li>
                                        }
                                    })
                                    .collect_view()}
                            </ul>
                        }
                            .into_any()
                    }
                }}
            </Show>
        </div>
    }
}

/// What the conversation works towards (`/goal`), and how that stands: a
/// slim bar above the message box, with the way to end it.
#[component]
fn GoalBar() -> impl IntoView {
    let app = use_app();
    let assistant = use_assistant();
    let clear = move || {
        let Some(session) = assistant.session_id.get_untracked() else {
            return;
        };
        spawn(async move {
            if let Err(error) = api::ai_clear_goal(&session).await {
                app.error("Could not end the goal", &error);
            }
        });
    };
    view! {
        {move || {
            assistant
                .goal
                .get()
                .map(|goal| {
                    let (icon, tone, label) = match goal.state {
                        GoalState::Active => ("rocket_launch", "text-primary", "Goal".to_owned()),
                        GoalState::Met => ("check_circle", "text-success", "Goal met".to_owned()),
                        GoalState::Blocked => ("block", "text-error", "Goal given up".to_owned()),
                        GoalState::Paused => ("pause_circle", "text-tertiary", "Goal paused".to_owned()),
                    };
                    let detail = match goal.state {
                        GoalState::Active if goal.rounds > 0 => format!("Round {}", goal.rounds + 1),
                        _ => String::new(),
                    };
                    let tip = if goal.note.is_empty() {
                        goal.text.clone()
                    } else {
                        format!("{}\n\n{}", goal.text, goal.note)
                    };
                    let done = matches!(goal.state, GoalState::Met | GoalState::Blocked);
                    let note = goal.note.clone();
                    view! {
                        <div
                            class="mx-2 mb-1.5 flex min-h-9 flex-none items-start gap-2 rounded-xl bg-surface-container-high py-1.5 pl-2.5 pr-1 text-xs"
                            data-goal=format!("{:?}", goal.state).to_lowercase()
                        >
                            <span class=format!("icon icon-fill mt-0.5 flex-none text-[1.0625rem] {tone}") aria-hidden="true">{icon}</span>
                            <div class="min-w-0 flex-1 py-0.5" data-tip=tip>
                                <p class="flex items-baseline gap-1.5">
                                    <span class=format!("flex-none font-[680] {tone}")>{label}</span>
                                    <span class="min-w-0 truncate text-on-surface">{goal.text.clone()}</span>
                                    {(!detail.is_empty())
                                        .then(|| view! { <span class="flex-none text-on-surface-variant">{detail}</span> })}
                                </p>
                                {(!note.is_empty())
                                    .then(|| view! { <p class="mt-0.5 line-clamp-2 text-on-surface-variant [overflow-wrap:anywhere]">{note}</p> })}
                            </div>
                            <Button
                                label=if done { "Dismiss" } else { "End goal" }
                                kind=ButtonKind::Text
                                small=true
                                tip=if done {
                                    "Take the goal off the conversation"
                                } else {
                                    "Stop sending the assistant back to work. What it is doing now, it finishes."
                                }
                                on_click=move |_| clear()
                            />
                        </div>
                    }
                })
        }}
    }
}

/// The messages that wait for the assistant to finish. Each can be sent at
/// once instead ("Steer": the assistant is interrupted and reads it now),
/// taken back into the message box, or dropped.
#[component]
fn QueueList() -> impl IntoView {
    let app = use_app();
    let assistant = use_assistant();
    let act = move |id: String, steer: bool| {
        let Some(session) = assistant.session_id.get_untracked() else {
            return;
        };
        spawn(async move {
            let done = if steer {
                api::ai_steer(&session, &id).await
            } else {
                api::ai_unqueue(&session, &id).await
            };
            if let Err(error) = done {
                app.error(
                    if steer {
                        "Could not send the message"
                    } else {
                        "Could not remove the message"
                    },
                    &error,
                );
            }
        });
    };
    view! {
        <Show when=move || !assistant.queued.with(Vec::is_empty)>
            <div class="mx-2 mb-1.5 flex flex-none flex-col gap-1" data-queue="">
                <For each=move || assistant.queued.get() key=|queued| queued.id.clone() let:queued>
                    {
                        let id = StoredValue::new(queued.id.clone());
                        let text = StoredValue::new(queued.text.clone());
                        view! {
                            <div class="flex items-start gap-2 rounded-xl bg-surface-container-high py-1.5 pl-2.5 pr-1 text-sm" data-queued=queued.id.clone()>
                                <span
                                    class="icon mt-1 flex-none text-[1.0625rem] text-on-surface-variant"
                                    aria-hidden="true"
                                    data-tip=move || {
                                        if assistant.busy.get() {
                                            "Waits for the assistant to finish"
                                        } else {
                                            "Was waiting when the assistant stopped"
                                        }
                                    }
                                >
                                    "schedule"
                                </span>
                                <p class="selectable min-w-0 flex-1 py-1 line-clamp-2 whitespace-pre-wrap [overflow-wrap:anywhere]">
                                    {queued.text.clone()}
                                    {(queued.attachments > 0)
                                        .then(|| {
                                            view! {
                                                <span class="ml-1.5 text-xs text-on-surface-variant">
                                                    {format!("+ {}", plural(queued.attachments as usize, "attachment", "attachments"))}
                                                </span>
                                            }
                                        })}
                                </p>
                                <div class="flex flex-none items-center">
                                    <Button
                                        label=Signal::derive(move || {
                                            if assistant.busy.get() { "Steer".to_owned() } else { "Send".to_owned() }
                                        })
                                        kind=ButtonKind::Tonal
                                        small=true
                                        icon="alt_route"
                                        tip="Send this now. While the assistant works, that interrupts it: it stops what it is doing and reads this."
                                        on_click=move |_| act(id.get_value(), true)
                                    />
                                    <IconButton
                                        icon="edit"
                                        label="Take it back into the message box"
                                        small=true
                                        on_click=move |_| {
                                            let text = text.get_value();
                                            assistant.draft.update(|draft| {
                                                *draft = if draft.trim().is_empty() {
                                                    text
                                                } else {
                                                    format!("{text}\n{draft}")
                                                };
                                            });
                                            act(id.get_value(), false);
                                            quark_ui_kit::util::focus_later("[aria-label='Message']");
                                        }
                                    />
                                    <IconButton icon="close" label="Do not send it" small=true on_click=move |_| act(id.get_value(), false) />
                                </div>
                            </div>
                        }
                    }
                </For>
            </div>
        </Show>
    }
}

/// What the assistant changed and can be asked to take back: a slim bar
/// above the message box. The turns form a stack, so the bar is about the
/// latest turn that changed files, or about the turn that was undone last.
#[component]
fn ChangesBar() -> impl IntoView {
    let app = use_app();
    let assistant = use_assistant();
    let undoable = Memo::new(move |_| {
        assistant
            .checkpoints
            .with(|points| points.iter().rev().find(|point| !point.undone).cloned())
    });
    let redoable = Memo::new(move |_| {
        assistant
            .checkpoints
            .with(|points| points.iter().find(|point| point.undone).cloned())
    });
    // The turn the bar speaks of: what was undone last, else what can be.
    let shown = Memo::new(move |_| redoable.get().or_else(|| undoable.get()));
    let travel = move |undo: bool| {
        let Some(session) = assistant.session_id.get_untracked() else {
            return;
        };
        spawn(async move {
            let done = if undo {
                api::ai_undo_changes(&session).await
            } else {
                api::ai_redo_changes(&session).await
            };
            match done {
                Ok(point) => {
                    let files = plural(point.files.len(), "file is", "files are");
                    app.info(if undo {
                        format!("{files} as before the assistant's turn.")
                    } else {
                        format!("{files} as the assistant left them.")
                    });
                    app.refresh_git();
                }
                Err(error) => app.error(
                    if undo {
                        "Could not undo the changes"
                    } else {
                        "Could not bring the changes back"
                    },
                    &error,
                ),
            }
        });
    };
    let files_menu = move |event: web_sys::MouseEvent| {
        let Some(point) = shown.get_untracked() else {
            return;
        };
        let root = app
            .workspace
            .with_untracked(|workspace| workspace.as_ref().map(|w| w.root.clone()));
        let mut items = vec![MenuItem::label(if point.undone {
            "Back as they were"
        } else {
            "Changed by the assistant"
        })];
        for file in point.files {
            let name = match &root {
                Some(root) => relative_path(root, &file).to_owned(),
                None => file.clone(),
            };
            items.push(
                MenuItem::action(name, move || app.open_file(file.clone(), None)).icon("draft"),
            );
        }
        open_menu_for(app, &event, items);
    };
    view! {
        <Show when=move || shown.get().is_some()>
            <div
                class="mx-2 mb-1.5 flex min-h-9 flex-none items-center gap-1 rounded-xl bg-surface-container-high pl-1 pr-1 text-xs text-on-surface-variant"
                data-changes
            >
                <button
                    type="button"
                    class="state flex h-7 min-w-0 flex-1 items-center gap-1.5 rounded-lg px-1.5 text-left"
                    data-tip="Show the files"
                    on:click=files_menu
                >
                    <span class="icon text-[1.0625rem]" aria-hidden="true">
                        {move || if redoable.get().is_some() { "undo" } else { "difference" }}
                    </span>
                    <span class="min-w-0 truncate">
                        {move || {
                            shown
                                .get()
                                .map(|point| {
                                    let files = plural(point.files.len(), "file", "files");
                                    if point.undone {
                                        format!("Changes to {files} undone")
                                    } else {
                                        format!("{files} changed by the assistant")
                                    }
                                })
                        }}
                    </span>
                </button>
                <Show when=move || redoable.get().is_some()>
                    <Button
                        label="Redo"
                        kind=ButtonKind::Text
                        icon="redo"
                        small=true
                        disabled=Signal::derive(move || assistant.busy.get())
                        tip="Bring the changes back"
                        on_click=move |_| travel(false)
                    />
                </Show>
                <Show when=move || undoable.get().is_some()>
                    <Button
                        label=Signal::derive(move || {
                            if redoable.get().is_some() { "Undo more".to_owned() } else { "Undo".to_owned() }
                        })
                        kind=ButtonKind::Text
                        icon="undo"
                        small=true
                        disabled=Signal::derive(move || assistant.busy.get())
                        tip="Put the files back as they were before the assistant's turn. What commands it ran changed is not put back."
                        on_click=move |_| travel(true)
                    />
                </Show>
            </div>
        </Show>
    }
}

#[component]
pub fn AssistantPanel() -> impl IntoView {
    let app = use_app();
    let assistant = use_assistant();
    let scroller = NodeRef::<leptos::html::Div>::new();
    let stick = StoredValue::new(true);
    // Follow the answer as it grows, unless the user scrolled away.
    Effect::new(move |_| {
        assistant.messages.with(|messages| {
            if let Some(last) = messages.last() {
                last.parts.track();
                last.error.track();
            }
        });
        if stick.get_value()
            && let Some(scroller) = scroller.get()
        {
            let element: web_sys::Element = scroller.into();
            _ = request_animation_frame(move || element.set_scroll_top(element.scroll_height()));
        }
    });
    let history = move |event: web_sys::MouseEvent| {
        let current = assistant.session_id.get_untracked();
        let mut items = Vec::new();
        if let Some(current) = current.clone() {
            let renamed = current.clone();
            items.push(
                MenuItem::action("Rename this conversation\u{2026}", move || {
                    let id = renamed.clone();
                    quark_ui_kit::ui::dialog::prompt(
                        app,
                        "Rename conversation",
                        "Title",
                        assistant.title.get_untracked(),
                        "Rename",
                        None,
                        move |title| assistant.rename(app, id.clone(), title),
                    );
                })
                .icon("edit"),
            );
            items.push(
                MenuItem::action("Delete this conversation", move || {
                    let id = current.clone();
                    quark_ui_kit::ui::dialog::confirm(
                        app,
                        "Delete this conversation?",
                        "It is removed from this computer. This cannot be undone.",
                        "Delete",
                        true,
                        move || assistant.delete(app, id.clone()),
                    );
                })
                .icon("delete")
                .danger(),
            );
        }
        let sessions = assistant.sessions.get_untracked();
        if !sessions.is_empty() {
            items.push(MenuItem::label("Recent"));
        }
        for session in sessions {
            let id = session.id.clone();
            items.push(
                MenuItem::action(session.title, move || assistant.open(app, id.clone()))
                    .checked(current.as_deref() == Some(session.id.as_str()))
                    .keys(Some(format_ago(session.updated_ms as i64))),
            );
        }
        let search = MenuSearch {
            placeholder: "Search conversations".to_owned(),
            pinned: MenuItem::action("New chat", move || assistant.new_chat()).icon("add"),
        };
        open_list_for(app, &event, items, search);
    };
    let title = Signal::derive(move || {
        let title = assistant.title.get();
        if title.is_empty() {
            "Assistant".to_owned()
        } else {
            title
        }
    });
    let detail = Signal::derive(move || {
        let total = assistant.usage.with(|usage| usage.total());
        match total {
            0 => String::new(),
            1..=999 => format!("{total} tokens"),
            _ => format!("{:.1}k tokens", total as f64 / 1000.0),
        }
    });
    let no_provider = Signal::derive(move || {
        assistant
            .providers
            .with(|providers| !providers.iter().any(|provider| provider.enabled))
    });
    let suggest = move |text: &'static str| {
        view! {
            <button
                type="button"
                class="chip state h-auto justify-start py-1.5 text-left whitespace-normal"
                on:click=move |_| {
                    assistant.draft.set(text.to_owned());
                    quark_ui_kit::util::focus_later("[aria-label='Message']");
                }
            >
                {text}
            </button>
        }
    };
    view! {
        <PanelHeader title=title detail=detail>
            <IconButton icon="history" label="Conversations" small=true on_click=history />
            <IconButton
                icon="edit_square"
                label="New chat"
                small=true
                disabled=Signal::derive(move || assistant.busy.get())
                on_click=move |_| assistant.new_chat()
            />
        </PanelHeader>
        <div
            node_ref=scroller
            class="min-h-0 flex-1 overflow-y-auto px-3 pb-2"
            on:scroll=move |event| {
                if let Some(element) = quark_ui_kit::util::event_element(&event) {
                    let from_bottom = element.scroll_height() - element.scroll_top() - element.client_height();
                    stick.set_value(from_bottom < 80);
                }
            }
        >
            <Show
                when=move || !assistant.messages.with(Vec::is_empty)
                fallback=move || {
                    view! {
                        <div class="flex min-h-full flex-col items-center justify-center gap-4 px-2 py-8 text-center">
                            <Logo size=3.0 />
                            <div>
                                <p class="text-lg font-[640]">"What are we building?"</p>
                                <p class="mt-1 text-sm text-on-surface-variant">
                                    {move || {
                                        if no_provider.get() {
                                            "Connect a model first: OpenAI-compatible servers, Ollama or your ChatGPT plan."
                                        } else {
                                            "Ask about your code, or let the agent read, edit, run and test it."
                                        }
                                    }}
                                </p>
                            </div>
                            <Show
                                when=move || no_provider.get()
                                fallback=move || {
                                    view! {
                                        <div class="flex flex-col items-stretch gap-1.5">
                                            {suggest("Explain what this project does and how it is organised.")}
                                            {suggest("Find and fix the problems in the file I have open.")}
                                            {suggest("Write tests for the code I selected.")}
                                        </div>
                                    }
                                }
                            >
                                <Button label="Add a provider" kind=ButtonKind::Filled icon="add" on_click=move |_| open_providers(app) />
                            </Show>
                        </div>
                    }
                }
            >
                <div class="flex flex-col gap-4 pt-1 pb-3">
                    <For each=move || assistant.messages.get() key=|message| message.id.clone() let:message>
                        <MessageView message=message />
                    </For>
                    <Show when=move || assistant.busy.get()>
                        <Quarks class="ml-1" />
                    </Show>
                    // Work that closing Quark cut off, and was not taken up
                    // by itself: said, with the way to go on.
                    <Show when=move || assistant.interrupted.get() && !assistant.busy.get()>
                        <div class="flex items-center gap-2 rounded-xl bg-tertiary-container px-3 py-2 text-sm text-on-tertiary-container" data-interrupted="">
                            <span class="icon icon-fill flex-none text-[1.125rem]" aria-hidden="true">"pause_circle"</span>
                            <span class="min-w-0 flex-1">"Quark was closed while the assistant was working here."</span>
                            <Button
                                label="Continue"
                                kind=ButtonKind::Filled
                                small=true
                                icon="play_arrow"
                                tip="Take the work up where it was cut off"
                                on_click=move |_| assistant.resume(app)
                            />
                        </div>
                    </Show>
                </div>
            </Show>
        </div>
        <GoalBar />
        <ChangesBar />
        <QueueList />
        <Composer />
    }
}
