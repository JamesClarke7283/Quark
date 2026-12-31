// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! The status bar: the state of the repository, problems and background
//! work on the left; facts about the focused editor on the right.

use leptos::prelude::*;
use quark_protocol::{Language, lang::ServerState, settings::PanelId};
use quark_ui_kit::prelude::*;

/// One clickable entry of the status bar.
#[component]
fn StatusItem(
    #[prop(into)] tip: Signal<String>,
    #[prop(into)] on_click: Callback<web_sys::MouseEvent>,
    children: Children,
) -> impl IntoView {
    view! {
        <button
            type="button"
            class="state flex h-5 min-w-0 flex-none items-center gap-1 rounded-sm px-1.5 tabular-nums"
            data-tip=move || tip.get()
            data-tip-side="top"
            on:click=move |event| on_click.run(event)
        >
            {children()}
        </button>
    }
}

/// The language of a Python file, and whether it runs in an environment of
/// its own. Opens the choice between that and the system's Python.
#[component]
fn PythonItem() -> impl IntoView {
    let app = use_app();
    let project = crate::python::use_python().project;
    view! {
        <StatusItem
            tip=Signal::derive(move || project.with(crate::python::describe))
            on_click=move |_| app.overlay.set(Overlay::Python)
        >
            <span class="font-[620] text-on-surface">{move || project.with(crate::python::label)}</span>
        </StatusItem>
    }
}

/// The language of a file whose project lists what it depends on. Opens
/// that list.
#[component]
fn ProjectItem(#[prop(into)] language: String, dialog: Overlay) -> impl IntoView {
    let app = use_app();
    view! {
        <StatusItem tip="Dependencies of the project" on_click=move |_| app.overlay.set(dialog.clone())>
            <span class="font-[620] text-on-surface">{language}</span>
        </StatusItem>
    }
}

#[component]
pub fn StatusBar() -> impl IntoView {
    let app = use_app();
    let counts = Memo::new(move |_| app.diagnostics.with(|diagnostics| diagnostics.counts()));
    let suggestions = Memo::new(move |_| {
        app.diagnostics
            .with(|diagnostics| diagnostics.suggestions())
    });
    let git = Memo::new(move |_| {
        app.git.with(|git| {
            git.is_repo.then(|| {
                let name = git
                    .branch
                    .clone()
                    .or_else(|| git.head.as_ref().map(|head| head.chars().take(7).collect()))
                    .unwrap_or_else(|| "No commits yet".to_owned());
                (name, git.ahead, git.behind, git.operation.clone())
            })
        })
    });
    // The busiest language server, to show that something is happening.
    let server = Memo::new(move |_| {
        app.servers.with(|servers| {
            servers
                .iter()
                .find(|server| matches!(server.state, ServerState::Starting | ServerState::Busy))
                .map(|server| {
                    let message = server.message.clone().filter(|message| !message.is_empty());
                    (server.name.clone(), message, server.progress)
                })
        })
    });
    let failed = Memo::new(move |_| {
        app.servers.with(|servers| {
            servers
                .iter()
                .find(|server| server.state == ServerState::Failed)
                .map(|server| server.name.clone())
        })
    });
    // The server for the file in view, when it is not there but could be:
    // without it, little is known about the libraries the file uses.
    let missing = Memo::new(move |_| {
        let language = app
            .cursor
            .with(|cursor| cursor.as_ref().map(|cursor| cursor.language.clone()))?;
        app.servers.with(|servers| {
            servers
                .iter()
                .find(|server| {
                    server.state == ServerState::Missing
                        && server.install.is_some()
                        && server
                            .languages
                            .iter()
                            .any(|served| served.display_name() == language)
                })
                .cloned()
        })
    });
    let installing = Memo::new(move |_| {
        app.tasks.with(|tasks| {
            tasks
                .iter()
                .any(|run| quark_ui_kit::state::installs_server(&run.task).is_some())
        })
    });
    let running = Memo::new(move |_| {
        app.tasks
            .with(|tasks| tasks.last().map(|run| run.task.label.clone()))
    });
    let has_errors = move || counts.get().0 != 0;
    let has_warnings = move || counts.get().1 != 0;

    view! {
        <footer class="flex h-7 flex-none items-center gap-0.5 px-2.5 text-xs text-on-surface-variant">
            {move || {
                git.get()
                    .map(|(name, ahead, behind, operation)| {
                        view! {
                            <StatusItem
                                tip="Source control"
                                on_click=move |_| app.reveal_panel(PanelId::SourceControl)
                            >
                                <span class="icon text-[0.9375rem]" aria-hidden="true">"alt_route"</span>
                                <span class="max-w-40 truncate">{name}</span>
                                {(behind > 0)
                                    .then(|| view! { <span class="flex items-center"><span class="icon text-[0.875rem]">"arrow_downward"</span>{behind}</span> })}
                                {(ahead > 0)
                                    .then(|| view! { <span class="flex items-center"><span class="icon text-[0.875rem]">"arrow_upward"</span>{ahead}</span> })}
                                {operation
                                    .map(|operation| view! { <span class="rounded-full bg-warning-container px-1.5 text-on-warning-container">{operation}</span> })}
                            </StatusItem>
                        }
                    })
            }}
            <StatusItem
                tip=Signal::derive(move || {
                    let (errors, warnings) = counts.get();
                    let mut tip = format!(
                        "{}, {}",
                        quark_ui_kit::util::plural(errors, "error", "errors"),
                        quark_ui_kit::util::plural(warnings, "warning", "warnings"),
                    );
                    let more = suggestions.get();
                    if more > 0 {
                        tip.push_str(", ");
                        tip.push_str(&quark_ui_kit::util::plural(more, "suggestion", "suggestions"));
                    }
                    tip
                })
                on_click=move |_| app.toggle_panel(PanelId::Problems)
            >
                <span
                    class="icon text-[0.9375rem]"
                    class:text-error=has_errors
                    class:icon-fill=has_errors
                    aria-hidden="true"
                >
                    "error"
                </span>
                <span>{move || counts.get().0}</span>
                <span
                    class="icon ml-1 text-[0.9375rem]"
                    class:text-warning=has_warnings
                    class:icon-fill=has_warnings
                    aria-hidden="true"
                >
                    "warning"
                </span>
                <span>{move || counts.get().1}</span>
                {move || {
                    let more = suggestions.get();
                    (more > 0)
                        .then(|| {
                            view! {
                                <span class="icon ml-1 text-[0.9375rem] text-info" aria-hidden="true">"info"</span>
                                <span>{more}</span>
                            }
                        })
                }}
            </StatusItem>
            {move || {
                running
                    .get()
                    .map(|label| {
                        view! {
                            <StatusItem tip="Show the run log" on_click=move |_| app.reveal_panel(PanelId::RunLog)>
                                <Quarks color=true class="size-3.5" />
                                <span class="max-w-56 truncate">{label}</span>
                            </StatusItem>
                        }
                    })
            }}
            {move || {
                server
                    .get()
                    .map(|(name, message, progress)| {
                        let text = match (&message, progress) {
                            (Some(message), Some(percent)) => format!("{name}: {message} {percent:.0}%"),
                            (Some(message), None) => format!("{name}: {message}"),
                            (None, _) => format!("{name} is starting"),
                        };
                        view! {
                            <span class="flex h-5 min-w-0 items-center gap-1.5 px-1.5">
                                <Spinner class="size-3" />
                                <span class="max-w-80 truncate">{text}</span>
                            </span>
                        }
                    })
            }}
            {move || {
                failed
                    .get()
                    .map(|name| {
                        view! {
                            <StatusItem
                                tip="Language servers"
                                on_click=move |_| app.overlay.set(Overlay::Settings(SettingsSection::Languages))
                            >
                                <span class="icon icon-fill text-[0.9375rem] text-error" aria-hidden="true">"error"</span>
                                <span>{format!("{name} stopped")}</span>
                            </StatusItem>
                        }
                    })
            }}
            {move || {
                missing
                    .get()
                    .filter(|_| !installing.get())
                    .map(|server| {
                        let tip = format!(
                            "For completion and documentation of libraries. Runs: {}",
                            server.install.clone().unwrap_or_default(),
                        );
                        let label = format!("Install the {}", server.name);
                        view! {
                            <StatusItem tip=tip on_click=move |_| app.install_server(&server)>
                                <span class="icon text-[0.9375rem]" aria-hidden="true">"download"</span>
                                <span class="max-w-64 truncate">{label}</span>
                            </StatusItem>
                        }
                    })
            }}
            <div class="flex-1"></div>
            {move || {
                app.cursor
                    .get()
                    .map(|cursor| {
                        let position = if cursor.cursors > 1 {
                            format!("{} cursors", cursor.cursors)
                        } else if cursor.selected > 0 {
                            format!("Ln {}, Col {} ({} selected)", cursor.line + 1, cursor.col + 1, cursor.selected)
                        } else {
                            format!("Ln {}, Col {}", cursor.line + 1, cursor.col + 1)
                        };
                        let indentation = if cursor.insert_spaces {
                            format!("Spaces: {}", cursor.tab_size)
                        } else {
                            format!("Tab size: {}", cursor.tab_size)
                        };
                        view! {
                            <StatusItem
                                tip="Go to line"
                                on_click=move |_| app.overlay.set(Overlay::Palette(PaletteMode::Line))
                            >
                                {position}
                            </StatusItem>
                            <StatusItem
                                tip="Indentation"
                                on_click=move |_| app.overlay.set(Overlay::Settings(SettingsSection::Editor))
                            >
                                {indentation}
                            </StatusItem>
                            <span class="px-1.5" data-tip="Encoding" data-tip-side="top">{cursor.encoding.clone()}</span>
                            <span class="px-1.5" data-tip="Line endings" data-tip-side="top">{cursor.eol.label()}</span>
                            {if cursor.language == Language::Python.display_name() {
                                view! { <PythonItem /> }.into_any()
                            } else if let Some(dialog) = app
                                .active_path()
                                .and_then(|path| crate::dependencies::dialog_for(&path))
                            {
                                view! { <ProjectItem language=cursor.language.clone() dialog=dialog /> }.into_any()
                            } else {
                                view! {
                                    <span class="px-1.5 font-[620] text-on-surface" data-tip="Language" data-tip-side="top">
                                        {cursor.language.clone()}
                                    </span>
                                }
                                    .into_any()
                            }}
                        }
                    })
            }}
        </footer>
    }
}
