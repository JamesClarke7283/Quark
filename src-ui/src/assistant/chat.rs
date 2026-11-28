// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! The assistant panel: the conversation and the composer.

use leptos::{html, prelude::*};
use quark_protocol::ai::{
    AiAttachment, AiMode, AiPart, AiRole, AiSendRequest, ApprovalPolicy, ToolDecision, ToolResult,
    ToolStatus,
};
use quark_ui_kit::{
    prelude::*,
    ui::{field::TextArea, logo::Logo},
    util::{file_name, format_ago, next_frame, spawn},
};

use super::{
    Assistant, Message,
    mention::{self, Item, Kind, MentionList, Trigger},
    use_assistant,
};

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
        // The tools of MCP servers, and the ones that look after the servers.
        name if name.starts_with("mcp_") => "extension",
        _ => "language",
    }
}

fn open_providers(app: App) {
    app.overlay
        .set(Overlay::Settings(SettingsSection::Providers));
}

/// Send the draft as the next message of the conversation on show.
fn send(app: App, assistant: Assistant) {
    let text = assistant.draft.get_untracked().trim().to_owned();
    if text.is_empty() || assistant.busy.get_untracked() {
        return;
    }
    let Some((provider, model)) = untrack(|| assistant.selection(app)) else {
        app.toast(
            Toast::info("Add a provider first.")
                .action("Open providers", move || open_providers(app)),
        );
        return;
    };
    if model.id.is_empty() {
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
    let mut attachments = Vec::new();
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
    assistant.busy.set(true);
    spawn(async move {
        let session_id = match assistant.session_id.get_untracked() {
            Some(id) => id,
            None => match api::ai_create_session().await {
                Ok(session) => {
                    let id = session.id.clone();
                    assistant.show(Some(session));
                    assistant.busy.set(true);
                    id
                }
                Err(error) => {
                    assistant.busy.set(false);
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
            assistant.busy.set(false);
            assistant.draft.set(text);
            app.error("Could not send the message", &error);
        }
    });
}

/// A unified diff with its added and removed lines tinted.
fn diff_view(diff: &str) -> impl IntoView + use<> {
    let rows = diff
        .lines()
        .filter(|line| !line.starts_with("--- ") && !line.starts_with("+++ "))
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
        _ => None,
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
        ToolStatus::AwaitingApproval => {
            view! { <span class="icon icon-fill text-[1.0625rem] text-tertiary" aria-hidden="true">"help"</span> }.into_any()
        }
        ToolStatus::Done => view! { <span class="icon text-[1.0625rem] text-success" aria-hidden="true">"check"</span> }.into_any(),
        ToolStatus::Failed => view! { <span class="icon text-[1.0625rem] text-error" aria-hidden="true">"close"</span> }.into_any(),
        ToolStatus::Denied => {
            view! { <span class="icon text-[1.0625rem] text-on-surface-variant" aria-hidden="true">"block"</span> }.into_any()
        }
    };
    let parsed = serde_json::from_str::<serde_json::Value>(&args).ok();
    let pretty_args = parsed
        .as_ref()
        .and_then(|value| serde_json::to_string_pretty(value).ok())
        .unwrap_or(args);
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
    let waiting = status == ToolStatus::AwaitingApproval;
    view! {
        <div class="overflow-hidden rounded-lg bg-surface-container-high text-sm">
            <button type="button" class="state flex w-full items-center gap-2 px-3 py-2 text-left" on:click=toggle_open>
                <span class="icon flex-none text-[1.125rem] text-on-surface-variant" aria-hidden="true">{tool_icon(&name)}</span>
                <span class="min-w-0 flex-1 truncate">{summary}</span>
                {indicator}
            </button>
            <Show when=open>
                <div class="flex flex-col gap-2 px-3 pb-3">
                    {diff
                        .is_none()
                        .then(|| {
                            view! {
                                <pre class="selectable max-h-40 overflow-auto rounded-md bg-surface-container-lowest px-2 py-1 font-mono text-xs whitespace-pre-wrap break-all">
                                    {pretty_args.clone()}
                                </pre>
                            }
                        })}
                    {diff.as_deref().map(diff_view)}
                    {output
                        .clone()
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
                        <div class="flex flex-wrap items-center gap-1.5 px-3 pb-3">
                            <Button label="Allow" kind=ButtonKind::Filled small=true icon="check" on_click=move |_| decide(ToolDecision::AllowOnce) />
                            <Button
                                label="Always allow in this chat"
                                kind=ButtonKind::Tonal
                                small=true
                                on_click=move |_| decide(ToolDecision::AllowSession)
                            />
                            <Button label="Deny" kind=ButtonKind::Text small=true on_click=move |_| decide(ToolDecision::Deny) />
                        </div>
                    }
                })}
        </div>
    }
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
    let assistant = use_assistant();
    let message_id = StoredValue::new(message.id);
    view! {
        <div class="flex flex-col gap-2">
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
                            view! { <ToolCard call_id=call_id name=name args=args summary=summary status=status result=result /> }.into_any()
                        }
                        AiPart::Attachment { .. } => ().into_any(),
                    })
                    .collect_view()
            }}
            {move || {
                error
                    .get()
                    .map(|message| {
                        view! {
                            <div class="selectable flex items-start gap-2 rounded-lg bg-error-container px-3 py-2 text-sm text-on-error-container">
                                <span class="icon icon-fill mt-0.5 flex-none text-[1.125rem]" aria-hidden="true">"error"</span>
                                <span class="min-w-0 [overflow-wrap:anywhere]">{message}</span>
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
        items.push(MenuItem::label(provider.name.clone()));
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
        for model in provider.models.iter().take(40) {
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
                .checked(checked),
            );
        }
    }
    items.push(
        MenuItem::action("Manage providers\u{2026}", move || open_providers(app)).icon("hub"),
    );
    open_menu_for(app, event, items);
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
    let effort_menu = move |event: web_sys::MouseEvent| {
        let current = app
            .settings
            .with_untracked(|settings| settings.ai.effort.clone());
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
            <TextArea
                value=assistant.draft
                placeholder="Ask about your code. @ adds a file, $ a skill"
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
                    <span class="icon text-[1rem]" aria-hidden="true">"hub"</span>
                    <span class="truncate">
                        {move || {
                            selection
                                .with(|chosen| match chosen {
                                    Some((_, model)) if !model.id.is_empty() => model.display().to_owned(),
                                    Some((provider, _)) => provider.clone(),
                                    None => "Add a provider".to_owned(),
                                })
                        }}
                    </span>
                </button>
                <button
                    type="button"
                    class="chip state"
                    data-tip=move || if mode.get() == AiMode::Agent { "Agent: can read, edit and run things. Click to only ask." } else { "Ask: answers only. Click to let it act." }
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
                <Show when=move || !efforts.with(Vec::is_empty)>
                    <IconButton icon="psychology" label="Reasoning effort" small=true on_click=effort_menu />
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
                <Show
                    when=move || assistant.busy.get()
                    fallback=move || {
                        view! {
                            <IconButton
                                icon="arrow_upward"
                                label="Send"
                                keys=Signal::stored(Some("Enter".to_owned()))
                                container="filled"
                                disabled=Signal::derive(move || assistant.draft.with(|draft| draft.trim().is_empty()))
                                on_click=move |_| send(app, assistant)
                            />
                        }
                    }
                >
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
            </div>
        </div>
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
        let mut items =
            vec![MenuItem::action("New chat", move || assistant.new_chat()).icon("add")];
        let sessions = assistant.sessions.get_untracked();
        if !sessions.is_empty() {
            items.push(MenuItem::label("Recent"));
        }
        for session in sessions.into_iter().take(15) {
            let id = session.id.clone();
            items.push(
                MenuItem::action(session.title.clone(), move || {
                    assistant.open(app, id.clone())
                })
                .checked(current.as_deref() == Some(session.id.as_str()))
                .titled(format_ago(session.updated_ms as i64)),
            );
        }
        if let Some(current) = current {
            let renamed = current.clone();
            items.push(MenuItem::Separator);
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
        open_menu_for(app, &event, items);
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
                </div>
            </Show>
        </div>
        <Composer />
    }
}
