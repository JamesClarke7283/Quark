// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! The MCP servers page of the settings: the Model Context Protocol servers
//! that lend the assistant tools. They are configured in `mcp.json`, in the
//! shape Claude uses; this page shows how each one is doing and edits those
//! files.

use leptos::prelude::*;
use quark_protocol::ai::{McpScope, McpServer, McpServerInput, McpState, McpTransport};
use quark_ui_kit::{
    prelude::*,
    ui::{dialog::confirm, field::TextArea},
    util::{display_path, is_within, plural, relative_path, spawn},
};
use serde_json::Value;

use super::use_assistant;

/// What a new program entry starts from.
const PROGRAM: &str =
    "{\n  \"command\": \"npx\",\n  \"args\": [\"-y\", \"package-name\"],\n  \"env\": {}\n}";
/// What a new remote entry starts from.
const REMOTE: &str = "{\n  \"type\": \"http\",\n  \"url\": \"https://example.com/mcp\",\n  \"headers\": {\n    \"Authorization\": \"Bearer ${TOKEN}\"\n  }\n}";

/// The server being added or changed.
#[derive(Clone, Copy)]
struct Draft {
    /// The server that is being changed; `None` adds one.
    editing: StoredValue<Option<String>>,
    name: RwSignal<String>,
    scope: RwSignal<McpScope>,
    json: RwSignal<String>,
    /// What is wrong with the text, said under the field.
    problem: RwSignal<Option<String>>,
    saving: RwSignal<bool>,
}

impl Draft {
    /// Its signals belong to the application: the button that asked for the
    /// form is gone once the form shows.
    fn new(app: App, scope: McpScope) -> Draft {
        app.lasting(|| Draft {
            editing: StoredValue::new(None),
            name: RwSignal::new(String::new()),
            scope: RwSignal::new(scope),
            json: RwSignal::new(PROGRAM.to_owned()),
            problem: RwSignal::new(None),
            saving: RwSignal::new(false),
        })
    }

    fn of(app: App, server: &McpServer) -> Draft {
        let draft = Draft::new(app, server.scope);
        draft.editing.set_value(Some(server.name.clone()));
        draft.name.set(server.name.clone());
        draft
            .json
            .set(serde_json::to_string_pretty(&server.config).unwrap_or_default());
        draft
    }
}

#[derive(Clone, Copy)]
enum Mode {
    List,
    Editing(Draft),
}

/// The servers a draft describes. The text is one server's entry, or a whole
/// `mcpServers` block as documentation prints it, which names its servers
/// itself.
fn parse(name: &str, text: &str) -> Result<Vec<(String, Value)>, String> {
    let value: Value = serde_json::from_str(text.trim()).map_err(|error| {
        format!(
            "This is not valid JSON (line {}, column {}).",
            error.line(),
            error.column()
        )
    })?;
    let Value::Object(map) = &value else {
        return Err("A server is described by an object: { \u{2026} }.".to_owned());
    };
    if let Some(Value::Object(block)) = map.get("mcpServers") {
        if block.is_empty() {
            return Err("The \"mcpServers\" block is empty.".to_owned());
        }
        return Ok(block
            .iter()
            .map(|(name, entry)| (name.clone(), entry.clone()))
            .collect());
    }
    let name = name.trim();
    if name.is_empty() {
        return Err("Give the server a name.".to_owned());
    }
    Ok(vec![(name.to_owned(), value)])
}

#[component]
fn ServerCard(server: McpServer, mode: RwSignal<Mode>) -> impl IntoView {
    let app = use_app();
    let assistant = use_assistant();
    let this = StoredValue::new(server.clone());
    let name = StoredValue::new(server.name.clone());
    let scope = server.scope;
    let showing_tools = RwSignal::new(false);
    // What a change leads to arrives as an event; only a failure is said.
    let toggle = Callback::new(move |enabled: bool| {
        let name = name.get_value();
        spawn(async move {
            if let Err(error) = api::ai_mcp_set_enabled(&name, scope, enabled).await {
                app.error("Could not change the server", &error);
            }
            assistant.load_mcp();
        });
    });
    let restart = move |_| {
        let name = name.get_value();
        spawn(async move {
            if let Err(error) = api::ai_mcp_restart(&name).await {
                app.error("Could not restart the server", &error);
            }
            assistant.load_mcp();
        });
    };
    let allow = move |_| {
        let name = name.get_value();
        spawn(async move {
            if let Err(error) = api::ai_mcp_trust(&name).await {
                app.error("Could not allow the server", &error);
            }
            assistant.load_mcp();
        });
    };
    let remove = move |_| {
        let label = name.get_value();
        confirm(
            app,
            format!("Remove {label}?"),
            format!(
                "Its entry is taken out of {}. The assistant loses its tools.",
                display_path(
                    &this.with_value(|server| server.file.clone()),
                    home(app).as_deref()
                )
            ),
            "Remove",
            true,
            move || {
                let name = name.get_value();
                spawn(async move {
                    if let Err(error) = api::ai_mcp_remove(&name, scope).await {
                        app.error("Could not remove the server", &error);
                    }
                    assistant.load_mcp();
                });
            },
        );
    };
    let (state_icon, state_text, state_class) = match server.state {
        _ if server.shadowed => (
            "block",
            "Not used: defined again nearer the project".to_owned(),
            "",
        ),
        McpState::Disabled => ("pause_circle", "Off".to_owned(), ""),
        McpState::NeedsApproval => (
            "shield_question",
            "Waiting for you".to_owned(),
            "bg-tertiary-container text-on-tertiary-container shadow-none",
        ),
        McpState::Starting => ("", "Starting".to_owned(), ""),
        McpState::Ready => ("check_circle", "Connected".to_owned(), ""),
        McpState::Failed => (
            "error",
            "Failed".to_owned(),
            "bg-error-container text-on-error-container shadow-none",
        ),
    };
    let ready = server.state == McpState::Ready;
    let running = matches!(
        server.state,
        McpState::Ready | McpState::Starting | McpState::Failed
    );
    let tools = server.tools.clone();
    let tool_count = tools.len();
    view! {
        <article class="flex flex-col gap-3 rounded-xl bg-surface-container p-4" class:opacity-70=server.shadowed>
            <header class="flex items-start gap-3">
                <span class="icon grid size-10 flex-none place-items-center rounded-full bg-secondary-container text-[1.375rem] text-on-secondary-container" aria-hidden="true">
                    {match server.transport {
                        McpTransport::Stdio => "terminal",
                        McpTransport::Http | McpTransport::Sse => "cloud",
                    }}
                </span>
                <div class="min-w-0 flex-1">
                    <h3 class="truncate font-mono text-[0.9375rem] font-[640]">{server.name.clone()}</h3>
                    <p class="selectable truncate font-mono text-xs text-on-surface-variant">{server.summary.clone()}</p>
                </div>
                {(!server.shadowed)
                    .then(|| {
                        view! { <Switch checked=Signal::stored(server.enabled) on_change=toggle label=format!("Use {}", server.name) /> }
                    })}
            </header>
            <div class="flex flex-wrap items-center gap-1.5">
                <span class=format!("chip {state_class}")>
                    {if server.state == McpState::Starting && !server.shadowed {
                        view! { <Spinner /> }.into_any()
                    } else {
                        view! {
                            <span class="icon icon-fill text-[1rem]" class:text-success=ready aria-hidden="true">
                                {state_icon}
                            </span>
                        }
                            .into_any()
                    }}
                    {state_text}
                </span>
                <span class="chip">{server.scope.label()}</span>
                {server.implementation.clone().map(|implementation| view! { <span class="chip">{implementation}</span> })}
                {ready
                    .then(|| {
                        view! {
                            <button
                                type="button"
                                class="chip state"
                                aria-expanded=move || if showing_tools.get() { "true" } else { "false" }
                                disabled=tool_count == 0
                                on:click=move |_| showing_tools.update(|open| *open = !*open)
                            >
                                {if tool_count == 0 { "No tools".to_owned() } else { plural(tool_count, "tool", "tools") }}
                                {(tool_count > 0)
                                    .then(|| {
                                        view! {
                                            <span
                                                class="icon text-[1rem] transition-transform"
                                                style:transform=move || if showing_tools.get() { "rotate(180deg)" } else { "none" }
                                                aria-hidden="true"
                                            >
                                                "expand_more"
                                            </span>
                                        }
                                    })}
                            </button>
                        }
                    })}
            </div>
            {(server.state == McpState::NeedsApproval && !server.shadowed)
                .then(|| {
                    view! {
                        <div class="flex flex-wrap items-center gap-3 rounded-lg bg-tertiary-container px-3 py-2.5 text-on-tertiary-container">
                            <p class="min-w-0 flex-1 text-sm text-pretty">
                                {match server.transport {
                                    McpTransport::Stdio => "This folder asks Quark to run the program above. Allow it only if you trust the folder.",
                                    _ => "This folder asks Quark to connect to the address above. Allow it only if you trust the folder.",
                                }}
                            </p>
                            <Button label="Allow" kind=ButtonKind::Surface small=true icon="check" on_click=allow />
                        </div>
                    }
                })}
            {server
                .message
                .clone()
                .filter(|_| !server.shadowed)
                .map(|message| {
                    let log = server.log.clone();
                    view! {
                        <div class="flex flex-col gap-2 rounded-lg bg-error-container px-3 py-2.5 text-sm text-on-error-container">
                            <p class="selectable flex items-start gap-2">
                                <span class="icon icon-fill mt-0.5 flex-none text-[1.125rem]" aria-hidden="true">"error"</span>
                                <span class="min-w-0 [overflow-wrap:anywhere]">{message}</span>
                            </p>
                            {(!log.trim().is_empty())
                                .then(|| {
                                    view! {
                                        <pre class="selectable max-h-40 overflow-auto rounded-md bg-surface-container-lowest px-2.5 py-2 font-mono text-xs whitespace-pre-wrap text-on-surface [overflow-wrap:anywhere]">
                                            {log}
                                        </pre>
                                    }
                                })}
                        </div>
                    }
                })}
            <Show when=move || showing_tools.get()>
                <ul class="flex flex-col divide-y divide-hairline rounded-lg bg-surface-container-high px-3">
                    {tools
                        .iter()
                        .map(|tool| {
                            view! {
                                <li class="flex flex-col gap-0.5 py-2">
                                    <span class="selectable flex items-center gap-2 font-mono text-xs font-[620]">
                                        {tool.name.clone()}
                                        {tool.read_only.then(|| view! { <span class="badge bg-secondary-container text-on-secondary-container">"Only reads"</span> })}
                                    </span>
                                    <span class="line-clamp-2 text-xs text-on-surface-variant">{tool.description.clone()}</span>
                                </li>
                            }
                        })
                        .collect_view()}
                </ul>
            </Show>
            <footer class="flex flex-wrap items-center gap-1.5">
                {(running && !server.shadowed)
                    .then(|| view! { <Button label="Restart" kind=ButtonKind::Tonal small=true icon="restart_alt" on_click=restart /> })}
                <Button
                    label="Edit"
                    kind=ButtonKind::Text
                    small=true
                    icon="edit"
                    on_click=move |_| mode.set(Mode::Editing(Draft::of(app, &this.get_value())))
                />
                <span class="flex-1"></span>
                <IconButton icon="delete" label="Remove this server" small=true on_click=remove />
            </footer>
        </article>
    }
}

fn home(app: App) -> Option<String> {
    Some(app.info.with_untracked(|info| info.home_dir.clone())).filter(|home| !home.is_empty())
}

#[component]
fn Editor(draft: Draft, mode: RwSignal<Mode>) -> impl IntoView {
    let app = use_app();
    let assistant = use_assistant();
    let editing = draft.editing.with_value(Option::is_some);
    let folder_open = app.workspace.with_untracked(Option::is_some);
    let save = move |_| {
        let servers = match parse(&draft.name.get_untracked(), &draft.json.get_untracked()) {
            Ok(servers) => servers,
            Err(problem) => return draft.problem.set(Some(problem)),
        };
        draft.problem.set(None);
        draft.saving.set(true);
        let scope = draft.scope.get_untracked();
        spawn(async move {
            for (name, config) in servers {
                let input = McpServerInput {
                    name,
                    scope,
                    config,
                };
                if let Err(error) = api::ai_mcp_save(&input).await {
                    draft.saving.set(false);
                    // What the backend finds wrong with a definition belongs
                    // beside the definition.
                    draft.problem.set(Some(error.message));
                    return assistant.load_mcp();
                }
            }
            mode.set(Mode::List);
            assistant.load_mcp();
        });
    };
    let template = move |label: &'static str, icon: &'static str, text: &'static str| {
        view! {
            <button
                type="button"
                class="chip state"
                on:click=move |_| {
                    draft.json.set(text.to_owned());
                    draft.problem.set(None);
                }
            >
                <span class="icon text-[1rem]" aria-hidden="true">{icon}</span>
                {label}
            </button>
        }
    };
    view! {
        <section class="flex flex-col gap-4 rounded-xl bg-surface-container p-4">
            <header class="flex items-center gap-2">
                <h3 class="flex-1 text-base font-[640]">
                    {if editing { format!("Edit {}", draft.name.get_untracked()) } else { "Add a server".to_owned() }}
                </h3>
                <IconButton icon="close" label="Cancel" small=true on_click=move |_| mode.set(Mode::List) />
            </header>
            {(!editing)
                .then(|| {
                    view! {
                        <div class="grid gap-4 sm:grid-cols-2">
                            <label class="flex flex-col gap-1">
                                <span class="text-sm font-[620]">"Name"</span>
                                <TextField value=draft.name placeholder="my-server" label="Name" mono=true />
                                <span class="text-xs text-on-surface-variant">"Letters, digits, hyphens and underscores. Its tools are called mcp__name__tool."</span>
                            </label>
                            <div class="flex flex-col gap-1">
                                <span class="text-sm font-[620]">"Available in"</span>
                                <Segmented
                                    value=Signal::derive(move || draft.scope.get())
                                    options=vec![(McpScope::User, "All folders", ""), (McpScope::Workspace, "This folder", "")]
                                    on_change=move |scope| {
                                        if scope == McpScope::Workspace && !folder_open {
                                            return app.info("Open a folder first: its servers are kept in the folder.");
                                        }
                                        draft.scope.set(scope);
                                    }
                                />
                                <span class="text-xs text-on-surface-variant">
                                    {move || match draft.scope.get() {
                                        McpScope::User => "Kept in your own configuration, in a file only you can read.",
                                        _ => "Written to .quark/mcp.json in this folder, to be shared with it. Keep secrets out of it.",
                                    }}
                                </span>
                            </div>
                        </div>
                    }
                })}
            <div class="flex flex-col gap-1.5">
                <div class="flex flex-wrap items-center gap-1.5">
                    <span class="flex-1 text-sm font-[620]">"Definition"</span>
                    {(!editing)
                        .then(|| {
                            view! {
                                {template("A program", "terminal", PROGRAM)}
                                {template("A remote server", "cloud", REMOTE)}
                            }
                        })}
                </div>
                <TextArea value=draft.json label="Definition" min_rows=7 max_rows=18 mono=true />
                {move || {
                    draft
                        .problem
                        .get()
                        .map(|problem| {
                            view! {
                                <p class="selectable flex items-start gap-2 rounded-md bg-error-container px-3 py-2 text-sm text-on-error-container">
                                    <span class="icon icon-fill mt-0.5 flex-none text-[1.125rem]" aria-hidden="true">"error"</span>
                                    <span class="min-w-0 [overflow-wrap:anywhere]">{problem}</span>
                                </p>
                            }
                        })
                }}
                <p class="text-xs text-on-surface-variant text-pretty">
                    "The server's entry as Claude writes it. A whole "
                    <code class="font-mono">"mcpServers"</code>
                    " block from a server's documentation can be pasted as it is. "
                    <code class="font-mono">"${NAME}"</code>
                    " stands for an environment variable, "
                    <code class="font-mono">"${QUARK_WORKSPACE}"</code>
                    " for the open folder."
                </p>
            </div>
            <footer class="flex items-center justify-end gap-2">
                <Button label="Cancel" kind=ButtonKind::Text on_click=move |_| mode.set(Mode::List) />
                <Button
                    label=Signal::derive(move || if draft.saving.get() { "Saving\u{2026}".to_owned() } else { "Save and start".to_owned() })
                    kind=ButtonKind::Filled
                    icon="check"
                    disabled=Signal::derive(move || draft.saving.get())
                    on_click=save
                />
            </footer>
        </section>
    }
}

#[component]
pub fn McpPage() -> impl IntoView {
    let app = use_app();
    let assistant = use_assistant();
    let mode = RwSignal::new(Mode::List);
    assistant.load_mcp();
    let add = move |_| {
        let scope = McpScope::User;
        mode.set(Mode::Editing(Draft::new(app, scope)));
    };
    // A file is offered for opening once there is something in it. It is
    // named as the user knows it: from the home directory, or from the
    // folder that is open.
    let open_file = move |path: String| {
        let root = app
            .workspace
            .with_untracked(|workspace| workspace.as_ref().map(|workspace| workspace.root.clone()));
        let shown = match root.filter(|root| is_within(root, &path)) {
            Some(root) => relative_path(&root, &path).to_owned(),
            None => display_path(&path, home(app).as_deref()),
        };
        let exists = Signal::derive({
            let path = path.clone();
            move || {
                assistant
                    .mcp
                    .with(|overview| overview.servers.iter().any(|server| server.file == path))
            }
        });
        view! {
            <button
                type="button"
                class="chip state max-w-full"
                disabled=move || !exists.get()
                data-tip=move || if exists.get() { "Open this file in the editor" } else { "Created when the first server is saved here" }
                on:click=move |_| {
                    app.overlay.set(Overlay::None);
                    app.open_file(path.clone(), None);
                }
            >
                <span class="icon text-[1rem]" aria-hidden="true">"description"</span>
                <span class="truncate font-mono">{shown}</span>
            </button>
        }
    };
    view! {
        <div class="flex flex-col gap-4">
            <header class="flex items-start gap-4">
                <div class="min-w-0 flex-1">
                    <h2 class="text-2xl font-[680]">"MCP servers"</h2>
                    <p class="mt-1 text-sm text-on-surface-variant text-pretty">
                        "Model Context Protocol servers lend the assistant tools: an issue tracker, a database, a documentation search. In Agent mode it can also connect one itself when a task needs it."
                    </p>
                </div>
                <Show when=move || matches!(mode.get(), Mode::List)>
                    <Button label="Add server" kind=ButtonKind::Filled icon="add" on_click=add />
                </Show>
            </header>
            {move || {
                assistant
                    .mcp
                    .with(|overview| overview.problems.clone())
                    .into_iter()
                    .map(|problem| {
                        view! {
                            <p class="selectable flex items-start gap-2 rounded-xl bg-error-container px-4 py-3 text-sm text-on-error-container">
                                <span class="icon icon-fill mt-0.5 flex-none text-[1.125rem]" aria-hidden="true">"error"</span>
                                <span class="min-w-0 [overflow-wrap:anywhere]">{problem}</span>
                            </p>
                        }
                    })
                    .collect_view()
            }}
            {move || match mode.get() {
                Mode::List => ().into_any(),
                Mode::Editing(draft) => view! { <Editor draft=draft mode=mode /> }.into_any(),
            }}
            <Show
                when=move || !assistant.mcp.with(|overview| overview.servers.is_empty())
                fallback=move || {
                    view! {
                        <Show when=move || matches!(mode.get(), Mode::List)>
                            <EmptyState
                                icon="extension"
                                title="No MCP servers yet"
                                hint="Add one here, or ask the assistant to connect what a task needs."
                            />
                        </Show>
                    }
                }
            >
                <div class="flex flex-col gap-3">
                    <For
                        each=move || assistant.mcp.with(|overview| overview.servers.clone())
                        key=|server| serde_json::to_string(server).unwrap_or_default()
                        let:server
                    >
                        <ServerCard server=server mode=mode />
                    </For>
                </div>
            </Show>
            <footer class="flex flex-col gap-2 rounded-xl bg-surface-container px-4 py-3">
                <p class="text-xs text-on-surface-variant text-pretty">
                    "Servers are kept in these files, in the format Claude uses for "
                    <code class="font-mono">"mcpServers"</code>
                    ". A "
                    <code class="font-mono">".mcp.json"</code>
                    " in the folder is read as well."
                </p>
                <div class="flex min-w-0 flex-wrap items-center gap-1.5">
                    {move || {
                        let (user, workspace) = assistant
                            .mcp
                            .with(|overview| (overview.user_file.clone(), overview.workspace_file.clone()));
                        view! {
                            {(!user.is_empty()).then(|| open_file(user))}
                            {workspace.map(open_file)}
                        }
                    }}
                </div>
            </footer>
        </div>
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn a_definition_is_one_entry_or_a_whole_block() {
        assert_eq!(
            parse(" files ", "{ \"command\": \"npx\" }").unwrap(),
            [("files".to_owned(), json!({ "command": "npx" }))]
        );
        // A block names its servers itself; the name field is not needed.
        let block =
            r#"{ "mcpServers": { "a": { "command": "x" }, "b": { "url": "https://y/mcp" } } }"#;
        assert_eq!(
            parse("", block).unwrap(),
            [
                ("a".to_owned(), json!({ "command": "x" })),
                ("b".to_owned(), json!({ "url": "https://y/mcp" })),
            ]
        );
        assert!(
            parse("", "{ \"command\": \"npx\" }")
                .unwrap_err()
                .contains("name")
        );
        assert!(
            parse("x", "{ \"command\": ")
                .unwrap_err()
                .contains("not valid JSON (line 1")
        );
        assert!(parse("x", "[]").unwrap_err().contains("object"));
        assert!(
            parse("x", r#"{ "mcpServers": {} }"#)
                .unwrap_err()
                .contains("empty")
        );
        // The templates are themselves valid entries.
        for template in [PROGRAM, REMOTE] {
            assert_eq!(parse("t", template).unwrap().len(), 1);
        }
    }
}
