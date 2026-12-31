// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! The Providers page of the settings: the servers and accounts the
//! assistant can talk to, and the agents that run in a harness of their own.

use std::collections::HashMap;

use leptos::prelude::*;
use quark_protocol::ai::{
    AgentStatus, AuthState, ModelInfo, OAuthProgress, ProviderConfig, ProviderInput, ProviderKind,
    ProviderPreset, ProviderProbe, WireApi,
};
use quark_ui_kit::{
    prelude::*,
    ui::{brand::BrandMark, dialog::confirm, field::TextArea},
    util::{plural, spawn},
};

use super::{Assistant, use_assistant};

/// The fields of the provider being added or changed.
#[derive(Clone, Copy)]
struct Draft {
    id: StoredValue<Option<String>>,
    preset: StoredValue<Option<String>>,
    kind: StoredValue<ProviderKind>,
    /// Environment variables that usually hold this provider's key.
    env_names: StoredValue<Vec<String>>,
    has_key: StoredValue<bool>,
    name: RwSignal<String>,
    base_url: RwSignal<String>,
    api_key: RwSignal<String>,
    api_key_env: RwSignal<String>,
    wire_api: RwSignal<WireApi>,
    models: RwSignal<String>,
    default_model: RwSignal<String>,
    /// For an agent: the command line that starts it, when the usual way
    /// is not wanted.
    command: RwSignal<String>,
    saving: RwSignal<bool>,
}

impl Draft {
    /// A blank draft. Its signals belong to the application, not to the
    /// button that asked for it: that button is gone once the form shows.
    fn new(app: App, kind: ProviderKind) -> Draft {
        app.lasting(|| Draft {
            id: StoredValue::new(None),
            preset: StoredValue::new(None),
            kind: StoredValue::new(kind),
            env_names: StoredValue::new(Vec::new()),
            has_key: StoredValue::new(false),
            name: RwSignal::new(String::new()),
            base_url: RwSignal::new(String::new()),
            api_key: RwSignal::new(String::new()),
            api_key_env: RwSignal::new(String::new()),
            wire_api: RwSignal::new(WireApi::ChatCompletions),
            models: RwSignal::new(String::new()),
            default_model: RwSignal::new(String::new()),
            command: RwSignal::new(String::new()),
            saving: RwSignal::new(false),
        })
    }

    fn from_preset(app: App, preset: &ProviderPreset) -> Draft {
        let draft = Draft::new(app, preset.kind);
        draft.preset.set_value(Some(preset.id.clone()));
        draft.env_names.set_value(preset.env.clone());
        draft.name.set(preset.name.clone());
        draft.base_url.set(preset.base_url.clone());
        draft.wire_api.set(preset.wire_api);
        draft
    }

    fn from_config(app: App, provider: &ProviderConfig) -> Draft {
        let draft = Draft::new(app, provider.kind);
        draft.id.set_value(Some(provider.id.clone()));
        draft.preset.set_value(provider.preset_id.clone());
        draft.has_key.set_value(
            matches!(&provider.auth, AuthState::ApiKey { source } if source == "stored"),
        );
        draft.name.set(provider.name.clone());
        draft.base_url.set(provider.base_url.clone());
        draft
            .api_key_env
            .set(provider.api_key_env.clone().unwrap_or_default());
        draft.wire_api.set(provider.wire_api);
        draft
            .default_model
            .set(provider.default_model.clone().unwrap_or_default());
        draft.command.set(provider.command.clone());
        draft
    }

    fn input(self) -> ProviderInput {
        let key = self.api_key.get_untracked().trim().to_owned();
        let env = self.api_key_env.get_untracked().trim().to_owned();
        let default_model = self.default_model.get_untracked().trim().to_owned();
        ProviderInput {
            id: self.id.get_value(),
            name: self.name.get_untracked().trim().to_owned(),
            kind: self.kind.get_value(),
            base_url: self.base_url.get_untracked().trim().to_owned(),
            wire_api: self.wire_api.get_untracked(),
            // Empty means "leave the stored key as it is".
            api_key: (!key.is_empty()).then_some(key),
            api_key_env: (!env.is_empty()).then_some(env),
            headers: Default::default(),
            preset_id: self.preset.get_value(),
            enabled: true,
            models: self
                .models
                .get_untracked()
                .split(['\n', ','])
                .map(str::trim)
                .filter(|id| !id.is_empty())
                .map(|id| ModelInfo {
                    id: id.to_owned(),
                    name: id.to_owned(),
                    tools: true,
                    ..ModelInfo::default()
                })
                .collect(),
            default_model: (!default_model.is_empty()).then_some(default_model),
            command: self.command.get_untracked().trim().to_owned(),
        }
    }
}

/// What is known of the agent a provider runs: found on this machine or
/// not, and how it is started.
fn agent_of(agents: &[AgentStatus], provider: &ProviderConfig) -> Option<AgentStatus> {
    let preset = provider.preset_id.as_deref()?;
    agents.iter().find(|agent| agent.id == preset).cloned()
}

/// The line under an agent's name: the command it is started with.
fn agent_line(provider: &ProviderConfig, agent: Option<&AgentStatus>) -> String {
    if !provider.command.trim().is_empty() {
        return provider.command.clone();
    }
    match agent.and_then(|agent| agent.launch.clone()) {
        Some(launch) => launch,
        None => "Cannot be started yet".to_owned(),
    }
}

/// What the page is showing besides the list.
// A draft is a bundle of signal handles that is copied around by value; the
// one `Mode` lives in a signal, so its size is of no consequence.
#[allow(clippy::large_enum_variant)]
#[derive(Clone, Copy)]
enum Mode {
    List,
    Choosing,
    Editing(Draft),
}

fn auth_chip(provider: &ProviderConfig) -> (&'static str, String, bool) {
    match &provider.auth {
        AuthState::ApiKey { source } if source == "env" => (
            "key",
            format!(
                "Key from {}",
                provider
                    .api_key_env
                    .clone()
                    .unwrap_or_else(|| "the environment".to_owned())
            ),
            true,
        ),
        AuthState::ApiKey { .. } => ("key", "Key stored".to_owned(), true),
        AuthState::SignedIn { account, .. } => (
            "verified_user",
            account
                .clone()
                .map(|account| format!("Signed in as {account}"))
                .unwrap_or_else(|| "Signed in".to_owned()),
            true,
        ),
        AuthState::SignedOut => ("login", "Not signed in".to_owned(), false),
        AuthState::None if provider.kind == ProviderKind::Ollama => {
            ("lock_open", "No key needed".to_owned(), true)
        }
        AuthState::None => ("key_off", "No key".to_owned(), true),
    }
}

#[component]
fn ProviderCard(
    provider: ProviderConfig,
    mode: RwSignal<Mode>,
    probes: RwSignal<HashMap<String, ProviderProbe>>,
) -> impl IntoView {
    let app = use_app();
    let assistant = use_assistant();
    let id = StoredValue::new(provider.id.clone());
    let config = StoredValue::new(provider.clone());
    let testing = RwSignal::new(false);
    let chatgpt = provider.kind == ProviderKind::ChatGpt;
    let is_agent = provider.kind.is_agent();
    let signed_in = matches!(provider.auth, AuthState::SignedIn { .. });
    let (auth_icon, auth_text, auth_ok) = auth_chip(&provider);
    // An agent signs in by itself: what is told of it is whether its
    // harness was found here, and in which version.
    let agent = Memo::new(move |_| {
        assistant
            .agents
            .with(|agents| config.with_value(|provider| agent_of(agents, provider)))
    });
    let test = move |_| {
        testing.set(true);
        spawn(async move {
            match api::ai_probe_provider(&id.get_value()).await {
                Ok(probe) => probes.update(|probes| {
                    probes.insert(id.get_value(), probe);
                }),
                Err(error) => app.error("Could not test the connection", &error),
            }
            testing.set(false);
            assistant.load_providers();
        });
    };
    let toggle = Callback::new(move |enabled: bool| {
        let provider = config.get_value();
        spawn(async move {
            let input = ProviderInput {
                id: Some(provider.id),
                name: provider.name,
                kind: provider.kind,
                base_url: provider.base_url,
                wire_api: provider.wire_api,
                api_key: None,
                api_key_env: provider.api_key_env,
                headers: provider.headers,
                preset_id: provider.preset_id,
                enabled,
                models: Vec::new(),
                default_model: provider.default_model,
                command: provider.command,
            };
            if let Err(error) = api::ai_save_provider(&input).await {
                app.error("Could not change the provider", &error);
            }
            assistant.load_providers();
        });
    });
    let remove = move |_| {
        let name = config.with_value(|provider| provider.name.clone());
        confirm(
            app,
            format!("Remove {name}?"),
            if is_agent {
                "The agent itself stays installed and signed in; Quark only stops offering it. Conversations stay."
            } else {
                "Its stored key or sign-in is deleted from this computer. Conversations stay."
            },
            "Remove",
            true,
            move || {
                spawn(async move {
                    if let Err(error) = api::ai_delete_provider(&id.get_value()).await {
                        app.error("Could not remove the provider", &error);
                    }
                    assistant.load_providers();
                });
            },
        );
    };
    let sign = move |_| {
        spawn(async move {
            let outcome = if signed_in {
                api::ai_sign_out(&id.get_value()).await
            } else {
                api::ai_sign_in(Some(&id.get_value())).await.map(|_| ())
            };
            if let Err(error) = outcome {
                app.error(
                    if signed_in {
                        "Could not sign out"
                    } else {
                        "Could not start the sign-in"
                    },
                    &error,
                );
            }
            assistant.load_providers();
        });
    };
    let model_count = provider.models.len();
    view! {
        <article class="flex flex-col gap-3 rounded-xl bg-surface-container p-4">
            <header class="flex items-start gap-3">
                {match provider.kind {
                    ProviderKind::Agent => view! {
                        <span class="grid size-10 flex-none place-items-center rounded-full bg-tertiary-container text-on-tertiary-container">
                            <BrandMark agent=provider.preset_id.clone().unwrap_or_default() size=1.375 />
                        </span>
                    }
                        .into_any(),
                    kind => view! {
                        <span class="icon grid size-10 flex-none place-items-center rounded-full bg-secondary-container text-[1.375rem] text-on-secondary-container" aria-hidden="true">
                            {match kind {
                                ProviderKind::Ollama => "memory",
                                ProviderKind::ChatGpt => "account_circle",
                                _ => "cloud",
                            }}
                        </span>
                    }
                        .into_any(),
                }}
                <div class="min-w-0 flex-1">
                    <h3 class="truncate text-base font-[640]">{provider.name.clone()}</h3>
                    <p class="selectable truncate font-mono text-xs text-on-surface-variant">
                        {move || {
                            config.with_value(|provider| {
                                if chatgpt {
                                    "Uses your ChatGPT plan".to_owned()
                                } else if is_agent {
                                    agent_line(provider, agent.get().as_ref())
                                } else {
                                    provider.base_url.clone()
                                }
                            })
                        }}
                    </p>
                </div>
                <Switch
                    checked=Signal::stored(provider.enabled)
                    on_change=toggle
                    label=format!("Use {}", provider.name)
                />
            </header>
            <div class="flex flex-wrap items-center gap-1.5">
                <span class="chip">{provider.kind.label()}</span>
                {if is_agent {
                    view! {
                        {move || {
                            // Found or not, and what it says its version is.
                            let (icon, text, ok) = match agent.get() {
                                Some(AgentStatus { program: Some(_), version: Some(version), name, .. }) => {
                                    ("check_circle", format!("{name} {version} found"), true)
                                }
                                Some(AgentStatus { program: Some(_), name, .. }) => ("check_circle", format!("{name} found"), true),
                                Some(AgentStatus { launch: Some(_), .. }) => ("download", "Fetched when first used".to_owned(), true),
                                Some(AgentStatus { name, .. }) => ("error", format!("{name} not found"), false),
                                None => ("terminal", "Started by your command".to_owned(), true),
                            };
                            view! {
                                <span class="chip" class=(["bg-error-container", "text-on-error-container"], !ok) data-agent-status="">
                                    <span class="icon text-[1rem]" aria-hidden="true">{icon}</span>
                                    {text}
                                </span>
                            }
                        }}
                        <span class="chip">
                            {if model_count <= 1 { "Chooses its model itself".to_owned() } else { plural(model_count, "model", "models") }}
                        </span>
                    }
                        .into_any()
                } else {
                    view! {
                        <span class="chip" class=(["bg-error-container", "text-on-error-container"], !auth_ok)>
                            <span class="icon text-[1rem]" aria-hidden="true">{auth_icon}</span>
                            {auth_text}
                        </span>
                        <span class="chip">{if model_count == 0 { "No models listed".to_owned() } else { plural(model_count, "model", "models") }}</span>
                    }
                        .into_any()
                }}
            </div>
            // What stands in the way of starting it, and what to install.
            {move || {
                agent
                    .get()
                    .filter(|_| is_agent && config.with_value(|provider| provider.command.trim().is_empty()))
                    .and_then(|agent| agent.problem)
                    .map(|problem| {
                        view! {
                            <p class="selectable flex items-start gap-2 rounded-md bg-error-container px-3 py-2 text-sm text-on-error-container">
                                <span class="icon icon-fill mt-0.5 flex-none text-[1.125rem]" aria-hidden="true">"error"</span>
                                <span class="min-w-0 [overflow-wrap:anywhere]">{problem}</span>
                            </p>
                        }
                    })
            }}
            // What to know before using it: that it acts without asking.
            {move || {
                agent
                    .get()
                    .filter(|_| is_agent)
                    .and_then(|agent| agent.note)
                    .map(|note| {
                        view! {
                            <p class="flex items-start gap-2 rounded-md bg-surface-container-high px-3 py-2 text-sm text-on-surface" data-agent-note="">
                                <span class="icon mt-0.5 flex-none text-[1.125rem]" aria-hidden="true">"bolt"</span>
                                <span class="min-w-0 [overflow-wrap:anywhere]">{note}</span>
                            </p>
                        }
                    })
            }}
            {move || {
                probes
                    .with(|probes| probes.get(&id.get_value()).cloned())
                    .map(|probe| {
                        let latency = probe.latency_ms.map(|ms| format!(" ({ms} ms)")).unwrap_or_default();
                        view! {
                            <p
                                class="selectable flex items-start gap-2 rounded-md px-3 py-2 text-sm"
                                class=(["bg-error-container", "text-on-error-container"], !probe.ok)
                                class=(["bg-surface-container-high", "text-on-surface"], probe.ok)
                            >
                                <span class="icon icon-fill mt-0.5 flex-none text-[1.125rem]" class:text-success=probe.ok aria-hidden="true">
                                    {if probe.ok { "check_circle" } else { "error" }}
                                </span>
                                <span class="min-w-0 [overflow-wrap:anywhere]">{format!("{}{latency}", probe.message)}</span>
                            </p>
                        }
                    })
            }}
            <footer class="flex flex-wrap items-center gap-1.5">
                {chatgpt
                    .then(|| {
                        view! {
                            <Button
                                label=if signed_in { "Sign out" } else { "Sign in with ChatGPT" }
                                kind=if signed_in { ButtonKind::Outlined } else { ButtonKind::Filled }
                                small=true
                                icon=if signed_in { "logout" } else { "login" }
                                on_click=sign
                            />
                        }
                    })}
                <Button
                    label=Signal::derive(move || match (testing.get(), is_agent) {
                        (true, true) => "Starting\u{2026}".to_owned(),
                        (true, false) => "Testing\u{2026}".to_owned(),
                        (false, true) => "Start and test".to_owned(),
                        (false, false) => "Test connection".to_owned(),
                    })
                    kind=ButtonKind::Tonal
                    small=true
                    icon=if is_agent { "play_circle" } else { "network_check" }
                    tip=if is_agent { "Start the agent, open a session with it and read the models it offers. The first start may fetch its adapter." } else { "" }
                    disabled=Signal::derive(move || testing.get())
                    on_click=test
                />
                {(!chatgpt)
                    .then(|| {
                        view! {
                            <Button
                                label="Edit"
                                kind=ButtonKind::Text
                                small=true
                                icon="edit"
                                on_click=move |_| mode.set(Mode::Editing(Draft::from_config(app, &config.get_value())))
                            />
                        }
                    })}
                <span class="flex-1"></span>
                <IconButton icon="delete" label="Remove this provider" small=true on_click=remove />
            </footer>
        </article>
    }
}

/// Choosing what to add: a known provider, a custom server or ChatGPT.
#[component]
fn Chooser(mode: RwSignal<Mode>) -> impl IntoView {
    let app = use_app();
    let assistant = use_assistant();
    let presets = RwSignal::new(None::<Vec<ProviderPreset>>);
    let filter = RwSignal::new(String::new());
    spawn(async move {
        match api::ai_presets().await {
            Ok(list) => presets.set(Some(list)),
            Err(error) => {
                presets.set(Some(Vec::new()));
                app.error("Could not load the list of providers", &error);
            }
        }
    });
    let known = Memo::new(move |_| {
        let needle = filter.get().trim().to_lowercase();
        presets.with(|presets| {
            presets
                .iter()
                .flatten()
                // The agents have their places above.
                .filter(|preset| !preset.kind.is_agent())
                .filter(|preset| {
                    needle.is_empty()
                        || preset.name.to_lowercase().contains(&needle)
                        || preset.id.contains(&needle)
                })
                .cloned()
                .collect::<Vec<_>>()
        })
    });
    let version = RwSignal::new(0u64);
    Effect::new(move |_| {
        known.track();
        version.update(|version| *version += 1);
    });
    let known_row = move |index: usize| {
        let preset = known.with_untracked(|known| known.get(index).cloned())?;
        let chosen = preset.clone();
        Some(view! {
            <button
                type="button"
                class="row state h-full w-full gap-3 text-left"
                on:click=move |_| mode.set(Mode::Editing(Draft::from_preset(app, &chosen)))
            >
                <span class="min-w-0 flex-1">
                    <span class="block truncate">{preset.name.clone()}</span>
                    <span class="block truncate font-mono text-xs text-on-surface-variant">{preset.base_url.clone()}</span>
                </span>
                {preset.local.then(|| view! { <span class="badge bg-tertiary-container text-on-tertiary-container">"Local"</span> })}
                <span class="flex-none text-xs text-on-surface-variant">
                    {if preset.models.is_empty() { String::new() } else { plural(preset.models.len(), "model", "models") }}
                </span>
            </button>
        })
    };
    let custom = move |kind: ProviderKind, name: &'static str, url: &'static str| {
        let draft = Draft::new(app, kind);
        draft.name.set(name.to_owned());
        draft.base_url.set(url.to_owned());
        mode.set(Mode::Editing(draft));
    };
    let sign_in = move |_| {
        spawn(async move {
            match api::ai_sign_in(None).await {
                Ok(_) => {
                    app.info("Finish signing in to ChatGPT in your web browser.");
                    mode.set(Mode::List);
                }
                Err(error) => app.error("Could not start the sign-in", &error),
            }
            assistant.load_providers();
        });
    };
    // An agent Quark knows by name: added as it is, and tried at once.
    let add_agent = move |preset: &'static str| {
        spawn(async move {
            let input = ProviderInput {
                kind: ProviderKind::Agent,
                preset_id: Some(preset.to_owned()),
                enabled: true,
                ..ProviderInput::default()
            };
            match api::ai_save_provider(&input).await {
                Ok(_) => mode.set(Mode::List),
                Err(error) => app.error("Could not add the agent", &error),
            }
            assistant.load_providers();
        });
    };
    let found = move |preset: &str| {
        assistant.agents.with(|agents| {
            agents
                .iter()
                .any(|agent| agent.id == preset && agent.program.is_some())
        })
    };
    let agent_entry = move |preset: &'static str, title: &'static str, text: &'static str| {
        view! {
            <button
                type="button"
                class="state flex items-center gap-3 rounded-lg bg-surface-container-high p-3"
                data-agent=preset
                on:click=move |_| add_agent(preset)
            >
                <span class="grid size-10 flex-none place-items-center rounded-full bg-tertiary-container text-on-tertiary-container">
                    <BrandMark agent=preset size=1.375 />
                </span>
                <span class="min-w-0 flex-1 text-left">
                    <span class="flex items-center gap-1.5 font-[620]">
                        {title}
                        <Show when=move || found(preset)>
                            <span class="badge bg-tertiary-container text-on-tertiary-container">"Found"</span>
                        </Show>
                    </span>
                    <span class="block text-xs text-on-surface-variant">{text}</span>
                </span>
            </button>
        }
    };
    let entry = |icon: &'static str, title: &'static str, text: &'static str| {
        view! {
            <span class="icon grid size-10 flex-none place-items-center rounded-full bg-secondary-container text-[1.375rem] text-on-secondary-container" aria-hidden="true">
                {icon}
            </span>
            <span class="min-w-0 flex-1 text-left">
                <span class="block font-[620]">{title}</span>
                <span class="block text-xs text-on-surface-variant">{text}</span>
            </span>
        }
    };
    view! {
        <section class="flex flex-col gap-3 rounded-xl bg-surface-container p-4">
            <header class="flex items-center gap-2">
                <h3 class="flex-1 text-base font-[640]">"Add a provider"</h3>
                <IconButton icon="close" label="Cancel" small=true on_click=move |_| mode.set(Mode::List) />
            </header>
            <div class="grid gap-1.5 sm:grid-cols-3">
                {agent_entry(quark_protocol::ai::AGENT_CLAUDE, "Claude Code", "Anthropic's agent, in its own harness")}
                {agent_entry(quark_protocol::ai::AGENT_CODEX, "Codex", "OpenAI's agent, in its own harness")}
                {agent_entry(quark_protocol::ai::AGENT_OPENCODE, "OpenCode", "The open agent, with any provider")}
                {agent_entry(quark_protocol::ai::AGENT_PI, "Pi", "A minimal agent that never asks")}
                {agent_entry(quark_protocol::ai::AGENT_OH_MY_PI, "Oh My Pi", "Pi with everything built in")}
                <button
                    type="button"
                    class="state flex items-center gap-3 rounded-lg bg-surface-container-high p-3"
                    on:click=move |_| custom(ProviderKind::Agent, "", "")
                >
                    {entry("smart_toy", "Another agent", "Any program that speaks ACP")}
                </button>
                <button type="button" class="state flex items-center gap-3 rounded-lg bg-surface-container-high p-3" on:click=sign_in>
                    {entry("account_circle", "Sign in with ChatGPT", "Use your ChatGPT plan")}
                </button>
                <button
                    type="button"
                    class="state flex items-center gap-3 rounded-lg bg-surface-container-high p-3"
                    on:click=move |_| custom(ProviderKind::OpenAiCompatible, "", "")
                >
                    {entry("cloud", "OpenAI-compatible", "Any server with that API")}
                </button>
                <button
                    type="button"
                    class="state flex items-center gap-3 rounded-lg bg-surface-container-high p-3"
                    on:click=move |_| custom(ProviderKind::Ollama, "Ollama", "http://localhost:11434")
                >
                    {entry("memory", "Ollama", "Models on your machine")}
                </button>
            </div>
            <TextField value=filter placeholder="Search known providers" icon="search" label="Search known providers" />
            <Show
                when=move || presets.with(Option::is_some)
                fallback=|| view! { <div class="grid h-24 place-items-center"><Quarks /></div> }
            >
                <Show
                    when=move || known.with(|known| !known.is_empty())
                    fallback=|| {
                        view! {
                            <p class="px-2 py-3 text-sm text-on-surface-variant">
                                "No known provider matches. Add it as an OpenAI-compatible server."
                            </p>
                        }
                    }
                >
                    <div class="-mx-1 flex h-80 flex-col" data-presets="">
                        <VirtualList
                            count=Signal::derive(move || known.with(Vec::len))
                            version=version
                            row_rem=3.25
                            class="px-1"
                            render=known_row
                        />
                    </div>
                </Show>
            </Show>
        </section>
    }
}

#[component]
fn Editor(
    draft: Draft,
    mode: RwSignal<Mode>,
    probes: RwSignal<HashMap<String, ProviderProbe>>,
) -> impl IntoView {
    let app = use_app();
    let assistant: Assistant = use_assistant();
    let kind = draft.kind.get_value();
    let editing = draft.id.with_value(Option::is_some);
    let env_hint = draft.env_names.with_value(|names| names.first().cloned());
    let save = move |_| {
        if draft.name.with_untracked(|name| name.trim().is_empty()) {
            return app.toast(Toast::warning("Give the provider a name."));
        }
        if kind.is_agent() {
            if draft.preset.with_value(Option::is_none)
                && draft
                    .command
                    .with_untracked(|command| command.trim().is_empty())
            {
                return app.toast(Toast::warning("Enter the command that starts the agent."));
            }
        } else if draft.base_url.with_untracked(|url| url.trim().is_empty()) {
            return app.toast(Toast::warning("Enter the server's address."));
        }
        draft.saving.set(true);
        spawn(async move {
            match api::ai_save_provider(&draft.input()).await {
                Ok(saved) => {
                    mode.set(Mode::List);
                    assistant.load_providers();
                    // Checking the connection also finds the models.
                    if let Ok(probe) = api::ai_probe_provider(&saved.id).await {
                        probes.update(|probes| {
                            probes.insert(saved.id.clone(), probe);
                        });
                        assistant.load_providers();
                    }
                }
                Err(error) => {
                    draft.saving.set(false);
                    app.error("Could not save the provider", &error);
                }
            }
        });
    };
    let field = |title: &'static str, hint: String, control: AnyView| {
        view! {
            <label class="flex flex-col gap-1">
                <span class="text-sm font-[620]">{title}</span>
                {control}
                {(!hint.is_empty()).then(|| view! { <span class="text-xs text-on-surface-variant">{hint}</span> })}
            </label>
        }
    };
    let key_hint = if draft.has_key.get_value() {
        "A key is stored. Leave this empty to keep it.".to_owned()
    } else if kind == ProviderKind::Ollama {
        "Only needed for Ollama Cloud or a server behind a proxy.".to_owned()
    } else {
        "Stored on this computer only, in a file that only you can read. Local servers usually need none.".to_owned()
    };
    let env_text = match env_hint {
        Some(name) => {
            format!("Read the key from an environment variable instead, for example {name}.")
        }
        None => "Read the key from an environment variable instead of storing it.".to_owned(),
    };
    let url_hint = match kind {
        ProviderKind::Ollama => "The address of the Ollama server, without /v1.".to_owned(),
        _ => "The API's base address, usually ending in /v1.".to_owned(),
    };
    // An agent is a program with a command; a server has an address, a key
    // and models.
    let form = if kind.is_agent() {
        let command_hint = if draft.preset.with_value(Option::is_some) {
            "Leave empty to start it the usual way. Variables may come first: NAME=value program arguments."
        } else {
            "The program that speaks the Agent Client Protocol on its standard streams, with its arguments."
        };
        view! {
            <div class="grid gap-4 sm:grid-cols-2">
                {field("Name", String::new(), view! { <TextField value=draft.name placeholder="My agent" label="Name" /> }.into_any())}
                {field(
                    "Command",
                    command_hint.to_owned(),
                    view! { <TextField value=draft.command placeholder="gemini --experimental-acp" label="Command" mono=true /> }.into_any(),
                )}
            </div>
            <p class="text-sm text-on-surface-variant">
                "An agent brings its own tools, sign-in and settings. Quark starts it in the open folder, shows what it does and passes on what it asks."
            </p>
        }
        .into_any()
    } else {
        view! {
            <div class="grid gap-4 sm:grid-cols-2">
                {field("Name", String::new(), view! { <TextField value=draft.name placeholder="My provider" label="Name" /> }.into_any())}
                {field("Address", url_hint, view! { <TextField value=draft.base_url placeholder="https://api.example.com/v1" label="Address" mono=true /> }.into_any())}
                {field("API key", key_hint, view! { <TextField value=draft.api_key placeholder="sk-\u{2026}" label="API key" password=true mono=true /> }.into_any())}
                {field(
                    "Environment variable",
                    env_text,
                    view! { <TextField value=draft.api_key_env placeholder="PROVIDER_API_KEY" label="Environment variable" mono=true /> }.into_any(),
                )}
            </div>
            {(kind == ProviderKind::OpenAiCompatible)
                .then(|| {
                    field(
                        "API",
                        "Most servers speak chat completions. OpenAI's newest models work best with the Responses API.".to_owned(),
                        view! {
                            <Segmented
                                value=Signal::derive(move || draft.wire_api.get())
                                options=vec![(WireApi::ChatCompletions, "Chat completions", ""), (WireApi::Responses, "Responses", "")]
                                on_change=move |api| draft.wire_api.set(api)
                            />
                        }
                            .into_any(),
                    )
                })}
            <div class="grid gap-4 sm:grid-cols-2">
                {field(
                    "Models",
                    "One per line. Leave empty to use the models the server lists.".to_owned(),
                    view! { <TextArea value=draft.models label="Models" placeholder="model-name" min_rows=2 max_rows=6 mono=true /> }.into_any(),
                )}
                {field(
                    "Default model",
                    "The model new chats start with.".to_owned(),
                    view! { <TextField value=draft.default_model placeholder="Optional" label="Default model" mono=true /> }.into_any(),
                )}
            </div>
        }
        .into_any()
    };
    view! {
        <section class="flex flex-col gap-4 rounded-xl bg-surface-container p-4">
            <header class="flex items-center gap-2">
                <h3 class="flex-1 text-base font-[640]">
                    {if editing { format!("Edit {}", draft.name.get_untracked()) } else { format!("Add {}", kind.label()) }}
                </h3>
                <IconButton icon="close" label="Cancel" small=true on_click=move |_| mode.set(Mode::List) />
            </header>
            {form}
            <footer class="flex items-center justify-end gap-2">
                <Button label="Cancel" kind=ButtonKind::Text on_click=move |_| mode.set(Mode::List) />
                <Button
                    label=Signal::derive(move || if draft.saving.get() { "Saving\u{2026}".to_owned() } else { "Save provider".to_owned() })
                    kind=ButtonKind::Filled
                    icon="check"
                    disabled=Signal::derive(move || draft.saving.get())
                    on_click=save
                />
            </footer>
        </section>
    }
}

/// The agents Quark knows by name that are not providers: one that is on
/// this computer and was removed can be added again, one that is not is
/// named with what it would take.
#[component]
fn AgentsFound(mode: RwSignal<Mode>) -> impl IntoView {
    let app = use_app();
    let assistant = use_assistant();
    let looking = RwSignal::new(false);
    let unused = Memo::new(move |_| {
        assistant.agents.with(|agents| {
            agents
                .iter()
                .filter(|agent| agent.provider_id.is_none())
                .cloned()
                .collect::<Vec<_>>()
        })
    });
    let look = move |_| {
        looking.set(true);
        spawn(async move {
            match api::ai_detect_agents().await {
                Ok(agents) => {
                    let found = agents
                        .iter()
                        .filter(|agent| agent.program.is_some())
                        .count();
                    assistant.agents.set(agents);
                    app.info(match found {
                        0 => "No agent that Quark knows was found on this computer.".to_owned(),
                        1 => "One agent was found on this computer.".to_owned(),
                        count => format!("{count} agents were found on this computer."),
                    });
                }
                Err(error) => app.error("Could not look for agents", &error),
            }
            looking.set(false);
            assistant.load_providers();
        });
    };
    let add = move |preset: String| {
        spawn(async move {
            let input = ProviderInput {
                kind: ProviderKind::Agent,
                preset_id: Some(preset),
                enabled: true,
                ..ProviderInput::default()
            };
            if let Err(error) = api::ai_save_provider(&input).await {
                app.error("Could not add the agent", &error);
            }
            assistant.load_providers();
        });
    };
    view! {
        <Show when=move || matches!(mode.get(), Mode::List)>
            <section class="flex flex-col gap-1 rounded-xl bg-surface-container px-4 py-3" data-agents="">
                <header class="flex items-center gap-2">
                    <h3 class="flex-1 text-sm font-[640]">"Agents on this computer"</h3>
                    <Button
                        label=Signal::derive(move || if looking.get() { "Looking\u{2026}".to_owned() } else { "Look again".to_owned() })
                        kind=ButtonKind::Text
                        small=true
                        icon="refresh"
                        disabled=Signal::derive(move || looking.get())
                        on_click=look
                    />
                </header>
                <Show
                    when=move || !unused.with(Vec::is_empty)
                    fallback=|| view! { <p class="pb-1 text-sm text-on-surface-variant">"Every agent Quark knows by name is in the list below."</p> }
                >
                    <ul class="flex flex-col">
                        <For each=move || unused.get() key=|agent| (agent.id.clone(), agent.program.clone(), agent.launch.clone()) let:agent>
                            {
                                let id = agent.id.clone();
                                let found = agent.program.is_some();
                                let detail = match (&agent.program, &agent.version, &agent.problem) {
                                    (Some(_), Some(version), _) => format!("Version {version} found. Not in use."),
                                    (Some(_), None, _) => "Found. Not in use.".to_owned(),
                                    (None, _, _) => format!("Not found. Install {} and look again.", agent.name),
                                };
                                view! {
                                    <li class="flex items-center gap-3 py-1.5" data-agent=agent.id.clone()>
                                        <span class="grid size-8 flex-none place-items-center rounded-full bg-surface-container-highest text-on-surface-variant">
                                            <BrandMark agent=agent.id.clone() size=1.0 />
                                        </span>
                                        <span class="min-w-0 flex-1">
                                            <span class="block truncate text-sm font-[620]">{agent.name.clone()}</span>
                                            <span class="block truncate text-xs text-on-surface-variant">{detail}</span>
                                        </span>
                                        {found
                                            .then(|| {
                                                view! { <Button label="Add" kind=ButtonKind::Tonal small=true icon="add" on_click=move |_| add(id.clone()) /> }
                                            })}
                                    </li>
                                }
                            }
                        </For>
                    </ul>
                </Show>
            </section>
        </Show>
    }
}

#[component]
pub fn ProvidersPage() -> impl IntoView {
    let assistant = use_assistant();
    let mode = RwSignal::new(Mode::List);
    let probes = RwSignal::new(HashMap::<String, ProviderProbe>::new());
    assistant.load_providers();
    assistant.load_agents();
    view! {
        <div class="flex flex-col gap-4">
            <header class="flex items-start gap-4">
                <div class="min-w-0 flex-1">
                    <h2 class="text-2xl font-[680]">"Providers"</h2>
                    <p class="mt-1 text-sm text-on-surface-variant">
                        "What the assistant can work with: OpenAI-compatible servers, Ollama, your ChatGPT plan, and coding agents that run in their own harness (Claude Code, Codex, OpenCode, Pi, Oh My Pi). Agents found on this computer are added by themselves."
                    </p>
                </div>
                <Show when=move || matches!(mode.get(), Mode::List)>
                    <Button label="Add provider" kind=ButtonKind::Filled icon="add" on_click=move |_| mode.set(Mode::Choosing) />
                </Show>
            </header>
            {move || {
                assistant
                    .oauth
                    .get()
                    .and_then(|progress| match progress {
                        OAuthProgress::Waiting { url, .. } => Some(url),
                        _ => None,
                    })
                    .map(|url| {
                        view! {
                            <div class="flex flex-wrap items-center gap-3 rounded-xl bg-tertiary-container p-4 text-on-tertiary-container">
                                <Spinner />
                                <p class="min-w-0 flex-1 text-sm">"Waiting for you to sign in to ChatGPT in your web browser."</p>
                                <Button
                                    label="Open the page again"
                                    kind=ButtonKind::Surface
                                    small=true
                                    on_click=move |_| {
                                        let url = url.clone();
                                        spawn(async move {
                                            _ = api::open_external(&url).await;
                                        });
                                    }
                                />
                                <Button
                                    label="Cancel"
                                    kind=ButtonKind::Text
                                    small=true
                                    on_click=move |_| {
                                        spawn(async move {
                                            _ = api::ai_cancel_sign_in().await;
                                        });
                                    }
                                />
                            </div>
                        }
                    })
            }}
            {move || match mode.get() {
                Mode::List => ().into_any(),
                Mode::Choosing => view! { <Chooser mode=mode /> }.into_any(),
                Mode::Editing(draft) => view! { <Editor draft=draft mode=mode probes=probes /> }.into_any(),
            }}
            <AgentsFound mode=mode />
            <Show
                when=move || !assistant.providers.with(Vec::is_empty)
                fallback=move || {
                    view! {
                        <Show when=move || matches!(mode.get(), Mode::List)>
                            <EmptyState
                                icon="hub"
                                title="No providers yet"
                                hint="Add one to start using the assistant. A local Ollama server needs no account at all."
                            />
                        </Show>
                    }
                }
            >
                <div class="grid gap-3 lg:grid-cols-2">
                    <For
                        each=move || assistant.providers.get()
                        key=|provider| serde_json::to_string(provider).unwrap_or_default()
                        let:provider
                    >
                        <ProviderCard provider=provider mode=mode probes=probes />
                    </For>
                </div>
            </Show>
        </div>
    }
}
