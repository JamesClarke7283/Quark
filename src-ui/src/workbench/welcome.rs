// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! The start page.

use leptos::prelude::*;
use quark_protocol::fs::ProjectKind;
use quark_ui_kit::{
    prelude::*,
    ui::logo::Logo,
    util::{display_path, format_ago},
};

use crate::workspace;

/// One row of the "start here" list: an icon, what it does, its shortcut.
#[component]
fn Shortcut(
    command: &'static str,
    icon: &'static str,
    #[prop(into)] label: String,
) -> impl IntoView {
    let app = use_app();
    view! {
        <button
            type="button"
            class="state flex h-10 w-full items-center gap-3 rounded-md px-3 text-left text-sm"
            on:click=move |_| {
                app.exec(command);
            }
        >
            <span class="icon text-primary" aria-hidden="true">{icon}</span>
            <span class="min-w-0 flex-1 truncate">{label}</span>
            {move || app.key_label(command).map(|keys| view! { <Kbd keys=keys /> })}
        </button>
    }
}

#[component]
pub fn Welcome() -> impl IntoView {
    let app = use_app();
    let home = Memo::new(move |_| app.info.with(|info| info.home_dir.clone()));
    let version = Memo::new(move |_| app.info.with(|info| info.version.clone()));

    view! {
        <div class="min-h-0 flex-1 overflow-y-auto">
            <div class="mx-auto flex min-h-full max-w-[60rem] flex-col justify-center gap-10 px-10 py-12">
                <header class="flex animate-slide-up items-center gap-5">
                    <span class="grid size-20 flex-none place-items-center rounded-3xl bg-primary-container text-on-primary-container">
                        <Logo size=3.25 />
                    </span>
                    <div class="min-w-0">
                        <h1 class="font-display text-4xl font-[860] tracking-[-0.03em]">"Quark"</h1>
                        <p class="mt-1 text-lg text-on-surface-variant">
                            "Everything you need to write, run and debug code, in one small package."
                        </p>
                    </div>
                </header>

                <div class="grid animate-slide-up gap-6 [animation-delay:60ms] md:grid-cols-2">
                    <section class="rounded-2xl bg-surface-container p-2">
                        <h2 class="px-3 pb-1 pt-2 font-display text-base font-[760]">"Start"</h2>
                        <Shortcut command="workspace.openFolder" icon="folder_open" label="Open a folder" />
                        <Shortcut command="file.new" icon="note_add" label="Create a file" />
                        <Shortcut command="workbench.goToFile" icon="search" label="Go to a file" />
                        <Shortcut command="workbench.commands" icon="keyboard_command_key" label="Run any command" />
                        <Shortcut command="view.terminal" icon="terminal" label="Open the terminal" />
                        <Shortcut command="view.assistant" icon="auto_awesome" label="Ask the assistant" />
                        <Shortcut command="settings.open" icon="palette" label="Choose your colours" />
                    </section>

                    <section class="flex min-h-0 flex-col rounded-2xl bg-surface-container p-2">
                        <h2 class="px-3 pb-1 pt-2 font-display text-base font-[760]">"Recent folders"</h2>
                        {move || {
                            let recent = app.recent.get();
                            if recent.is_empty() {
                                return view! {
                                    <p class="px-3 py-6 text-sm text-on-surface-variant">
                                        "Folders you open will be listed here, so you can pick up where you left off."
                                    </p>
                                }
                                    .into_any();
                            }
                            recent
                                .into_iter()
                                .take(7)
                                .map(|folder| {
                                    let path = folder.path.clone();
                                    let forgotten = folder.path.clone();
                                    let shown = display_path(&folder.path, Some(&home.get()));
                                    view! {
                                        <div class="group relative">
                                            <button
                                                type="button"
                                                class="state flex h-10 w-full items-center gap-3 rounded-md px-3 text-left text-sm"
                                                data-tip=folder.path.clone()
                                                on:click=move |_| {
                                                    workspace::open_confirmed(app, path.clone());
                                                }
                                            >
                                                <span class="icon text-on-surface-variant" aria-hidden="true">"folder"</span>
                                                <span class="min-w-0 flex-none font-[620]">{folder.name.clone()}</span>
                                                <span class="min-w-0 flex-1 truncate text-xs text-on-surface-variant">{shown}</span>
                                                <span class="flex-none text-xs text-on-surface-variant tabular-nums transition-opacity group-hover:opacity-0 group-focus-within:opacity-0">
                                                    {format_ago(folder.last_opened_ms as i64)}
                                                </span>
                                            </button>
                                            <button
                                                type="button"
                                                class="icon-btn icon-btn-sm absolute right-1.5 top-1.5 opacity-0 transition-opacity group-hover:opacity-100 focus-visible:opacity-100"
                                                aria-label="Remove from the list"
                                                data-tip="Remove from the list"
                                                on:click=move |_| {
                                                    let path = forgotten.clone();
                                                    spawn(async move {
                                                        if let Err(error) = api::workspace_remove_recent(&path).await {
                                                            return app.error("Could not remove the folder from the list", &error);
                                                        }
                                                        if let Ok(recent) = api::workspace_recent().await {
                                                            app.recent.set(recent);
                                                        }
                                                    });
                                                }
                                            >
                                                <span class="icon" aria-hidden="true">"close"</span>
                                            </button>
                                        </div>
                                    }
                                })
                                .collect_view()
                                .into_any()
                        }}
                    </section>
                </div>

                {move || {
                    app.workspace
                        .get()
                        .filter(|workspace| !workspace.projects.is_empty())
                        .map(|workspace| {
                            view! {
                                <section class="animate-slide-up [animation-delay:120ms]">
                                    <h2 class="px-1 pb-2 font-display text-base font-[760]">
                                        {format!("In {}", workspace.name)}
                                    </h2>
                                    <div class="flex flex-wrap gap-2">
                                        {workspace
                                            .projects
                                            .iter()
                                            .map(|project| {
                                                let (icon, kind) = match project.kind {
                                                    ProjectKind::Rust => ("deployed_code", "Rust"),
                                                    ProjectKind::Go => ("data_object", "Go"),
                                                    ProjectKind::Python => ("code_blocks", "Python"),
                                                    ProjectKind::Node => {
                                                        (
                                                            "javascript",
                                                            match project.js_runtime {
                                                                Some(quark_protocol::fs::JsRuntime::Bun) => "Bun",
                                                                Some(quark_protocol::fs::JsRuntime::Deno) => "Deno",
                                                                _ => "Node.js",
                                                            },
                                                        )
                                                    }
                                                };
                                                view! {
                                                    <span class="flex h-9 items-center gap-2 rounded-full bg-secondary-container pl-2.5 pr-3.5 text-sm text-on-secondary-container">
                                                        <span class="icon text-[1.125rem]" aria-hidden="true">{icon}</span>
                                                        <span class="font-[620]">{project.name.clone()}</span>
                                                        <span class="text-xs opacity-80">{kind}</span>
                                                    </span>
                                                }
                                            })
                                            .collect_view()}
                                    </div>
                                </section>
                            }
                        })
                }}

                <footer class="flex items-center gap-2 text-xs text-on-surface-variant">
                    <span class="rounded-full bg-tertiary-container px-2 py-0.5 font-[640] text-on-tertiary-container">"alpha"</span>
                    <span class="tabular-nums">{move || format!("Version {}", version.get())}</span>
                    <span>"Free software under the GNU GPL, version 3 or later."</span>
                </footer>
            </div>
        </div>
    }
}
