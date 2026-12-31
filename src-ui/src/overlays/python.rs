// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! The Python environment of the project in view: make one with `uv`, or
//! stay with the system's Python; see and change what is installed.

use leptos::{ev, html, prelude::*};
use quark_protocol::python::{
    PythonAction, PythonEnvironment, PythonPackage, PythonProject, PythonVersion, split_packages,
};
use quark_protocol::settings::PanelId;
use quark_ui_kit::{prelude::*, ui::dialog::confirm};

use crate::{
    panels::browser::BrowserStore,
    python::{preferred, reason, sorted, use_python, version_label},
};

const INSTALL_UV: &str = "https://docs.astral.sh/uv/getting-started/installation/";

#[component]
pub(super) fn PythonDialog() -> impl IntoView {
    let app = use_app();
    let python = use_python();
    let close = move || app.overlay.set(Overlay::None);
    let dialog = NodeRef::<html::Div>::new();
    Effect::new(move |_| {
        if let Some(element) = dialog.get() {
            _ = element.focus();
        }
    });
    let escape = window_event_listener(ev::keydown, move |event| {
        if event.key() == "Escape"
            && !event.default_prevented()
            && app.dialog.with_untracked(Option::is_none)
            && app.menu.with_untracked(Option::is_none)
        {
            event.prevent_default();
            close();
        }
    });
    on_cleanup(move || escape.remove());
    // Whether to show the form that makes an environment although there is one.
    let changing = RwSignal::new(false);
    let environment = Memo::new(move |_| {
        python
            .project
            .with(|project| project.as_ref()?.environment.clone())
    });
    Effect::new(move |_| {
        environment.track();
        changing.set(false);
    });
    let project = Memo::new(move |_| python.project.get());
    let name = move || {
        project.with(|project| {
            project
                .as_ref()
                .map(|project| project.name.clone())
                .unwrap_or_default()
        })
    };
    view! {
        <div
            class="scrim"
            on:pointerdown=move |event| {
                if event.target() == event.current_target() {
                    close();
                }
            }
        >
            <div
                node_ref=dialog
                tabindex="-1"
                class="dialog max-h-[80vh] w-[34rem] overflow-hidden outline-none"
                role="dialog"
                aria-modal="true"
                aria-label="Python environment"
                data-python=""
            >
                <header class="flex flex-none items-center gap-3 px-5 pt-4">
                    <Icon name="deployed_code" class="text-primary" />
                    <div class="min-w-0 flex-1">
                        <h2 class="text-base font-[650]">"Python environment"</h2>
                        <p class="truncate text-xs text-on-surface-variant">{name}</p>
                    </div>
                    <IconButton icon="close" label="Close" small=true on_click=move |_| close() />
                </header>
                <div class="flex min-h-0 flex-1 flex-col gap-4 overflow-y-auto px-5 pb-5 pt-4">
                    {move || {
                        let Some(project) = project.get() else {
                            return view! {
                                <p class="text-sm text-on-surface-variant">
                                    "Open a folder to give it a Python environment."
                                </p>
                            }
                                .into_any();
                        };
                        let has_uv = project.has_uv;
                        let working = project
                            .environment
                            .clone()
                            .filter(|environment| !environment.broken);
                        let configured = project.configured.clone();
                        let form = project.clone();
                        let missing = working.is_none();
                        view! {
                            {configured.map(|configured| view! { <Configured configured /> })}
                            <Current project=project.clone() changing />
                            {(!has_uv).then(|| view! { <MissingUv /> })}
                            <Progress busy=python.busy failed=python.failed />
                            <Show when=move || has_uv && (missing || changing.get())>
                                <Create project=form.clone() changing />
                            </Show>
                            {(has_uv && !missing).then(|| view! { <Packages project=project.clone() /> })}
                        }
                            .into_any()
                    }}
                </div>
            </div>
        </div>
    }
}

/// An interpreter in the settings stands above every environment.
#[component]
fn Configured(configured: String) -> impl IntoView {
    let app = use_app();
    view! {
        <div class="flex items-center gap-3 rounded-xl bg-surface-container-highest px-4 py-3 text-sm">
            <Icon name="info" class="text-on-surface-variant" />
            <p class="min-w-0 flex-1">
                "The settings name another Python, which is used instead: " <code class="break-all">{configured}</code>
            </p>
            <Button
                label="Use the project\u{2019}s"
                kind=ButtonKind::Text
                small=true
                on_click=move |_| app.update_settings(|settings| settings.lang.python.clear())
            />
        </div>
    }
}

#[component]
fn Current(project: PythonProject, changing: RwSignal<bool>) -> impl IntoView {
    let has_uv = project.has_uv;
    let (icon, title, detail) = match &project.environment {
        Some(PythonEnvironment {
            broken: true, name, ..
        }) => (
            "error",
            format!("{name} no longer works"),
            "The Python it was made from is gone. Create it again.".to_owned(),
        ),
        Some(PythonEnvironment { version, path, .. }) => (
            "check_circle",
            match version {
                Some(version) => format!("Virtual environment \u{00b7} Python {version}"),
                None => "Virtual environment".to_owned(),
            },
            path.clone(),
        ),
        None => (
            "computer",
            "System Python".to_owned(),
            project
                .system
                .clone()
                .unwrap_or_else(|| "No Python was found on this computer.".to_owned()),
        ),
    };
    let working = project
        .environment
        .as_ref()
        .is_some_and(|environment| !environment.broken);
    view! {
        <div class="flex items-center gap-3 rounded-xl bg-surface-container-highest px-4 py-3">
            <Icon name=icon class=if icon == "error" { "text-error" } else { "text-primary" } />
            <div class="min-w-0 flex-1">
                <p class="text-sm font-[620]">{title}</p>
                <p class="truncate text-xs text-on-surface-variant">{detail}</p>
            </div>
            <Show when=move || working && has_uv && !changing.get()>
                <Button
                    label="Change version"
                    kind=ButtonKind::Text
                    small=true
                    on_click=move |_| changing.set(true)
                />
            </Show>
        </div>
    }
}

#[component]
fn MissingUv() -> impl IntoView {
    let app = use_app();
    let browser = expect_context::<BrowserStore>();
    view! {
        <div class="flex items-center gap-3 rounded-xl bg-surface-container-highest px-4 py-3 text-sm">
            <Icon name="download" class="text-on-surface-variant" />
            <p class="min-w-0 flex-1">
                "Creating environments and installing packages needs uv, which was not found."
            </p>
            <Button
                label="How to install uv"
                kind=ButtonKind::Text
                small=true
                on_click=move |_| {
                    app.overlay.set(Overlay::None);
                    browser.open(app, INSTALL_UV.to_owned());
                }
            />
        </div>
    }
}

/// What is being done, or what went wrong. The output is in the run log.
#[component]
pub(super) fn Progress(
    busy: RwSignal<Option<(u32, String)>>,
    failed: RwSignal<Option<String>>,
) -> impl IntoView {
    let app = use_app();
    let output = move || {
        app.overlay.set(Overlay::None);
        app.reveal_panel(PanelId::RunLog);
    };
    move || {
        if let Some((run, label)) = busy.get() {
            return Some(
                view! {
                    <div class="flex items-center gap-3 text-sm" role="status">
                        <Spinner class="size-4" />
                        <span class="min-w-0 flex-1 truncate">{label}</span>
                        <Button label="Show output" kind=ButtonKind::Text small=true on_click=move |_| output() />
                        <Button label="Stop" kind=ButtonKind::Text small=true on_click=move |_| app.stop_task(run) />
                    </div>
                }
                .into_any(),
            );
        }
        failed.get().map(|label| {
            view! {
                <div class="flex items-center gap-3 text-sm text-error" role="alert">
                    <Icon name="error" />
                    <span class="min-w-0 flex-1">{format!("\u{201c}{label}\u{201d} did not work.")}</span>
                    <Button label="Show output" kind=ButtonKind::Text small=true on_click=move |_| output() />
                </div>
            }
            .into_any()
        })
    }
}

/// A checkbox with its text beside it.
#[component]
fn Choice(checked: RwSignal<bool>, #[prop(into)] label: String) -> impl IntoView {
    view! {
        <div class="flex items-center gap-2.5 text-sm">
            <Checkbox checked=checked on_change=move |on| checked.set(on) label=label.clone() />
            <span class="cursor-pointer" on:click=move |_| checked.update(|on| *on = !*on)>{label}</span>
        </div>
    }
}

#[component]
fn Create(project: PythonProject, changing: RwSignal<bool>) -> impl IntoView {
    let app = use_app();
    let python = use_python();
    let versions = RwSignal::new(None::<Result<Vec<PythonVersion>, String>>);
    let chosen = RwSignal::new(String::new());
    let install = RwSignal::new(true);
    let active = app.active_path_untracked();
    spawn(async move {
        let found = api::python_versions(active.as_deref())
            .await
            .map_err(|error| reason(&error));
        if let Ok(found) = &found
            && let Some(version) = preferred(found)
        {
            chosen.try_set(version.version.clone());
        }
        versions.try_set(Some(found));
    });
    let options = Signal::derive(move || {
        versions.with(|versions| match versions {
            Some(Ok(versions)) => versions
                .iter()
                .map(|version| (version.version.clone(), version_label(version)))
                .collect::<Vec<_>>(),
            _ => Vec::new(),
        })
    });
    let exists = project.environment.is_some();
    let old = project
        .environment
        .as_ref()
        .map(|environment| environment.name.clone())
        .unwrap_or_default();
    let create = move || {
        let wanted = chosen.get_untracked();
        // An installed Python is named by its place, so that it is this one.
        let place = versions.with_untracked(|versions| {
            let versions = versions.as_ref()?.as_ref().ok()?;
            versions
                .iter()
                .find(|version| version.version == wanted)?
                .path
                .clone()
        });
        let source = place.unwrap_or(wanted);
        let install = install.get_untracked();
        if exists {
            confirm(
                app,
                format!("Create {old} again?"),
                "The packages that are installed in it are removed. Those the project lists can be installed again.",
                "Create again",
                true,
                move || python.create(app, source.clone(), true, install),
            );
        } else {
            python.create(app, source, false, install);
        }
    };
    let manifest = project.manifest.clone();
    let requires = project.requires.clone();
    view! {
        <section class="flex flex-col gap-3" aria-label="New environment">
            <p class="text-sm text-on-surface-variant">
                "A virtual environment keeps the packages of this project in its .venv folder, apart from those of the system."
            </p>
            {move || match versions.get() {
                None => {
                    view! {
                        <div class="flex items-center gap-2 text-sm text-on-surface-variant">
                            <Spinner class="size-4" />
                            "Looking for versions of Python"
                        </div>
                    }
                        .into_any()
                }
                Some(Err(reason)) => view! { <p class="text-sm text-error">{reason}</p> }.into_any(),
                Some(Ok(_)) => {
                    view! {
                        <Select
                            value=chosen
                            options=options
                            on_change=move |version| chosen.set(version)
                            label="Version of Python"
                            placeholder="Choose a version"
                        />
                    }
                        .into_any()
                }
            }}
            {requires.map(|requires| view! {
                <p class="text-xs text-on-surface-variant">{format!("The project asks for Python {requires}.")}</p>
            })}
            {manifest.map(|manifest| view! {
                <Choice checked=install label=format!("Install what {manifest} lists") />
            })}
            <div class="flex justify-end gap-2">
                {if exists {
                    view! {
                        <Button label="Cancel" kind=ButtonKind::Text on_click=move |_| changing.set(false) />
                    }
                } else {
                    view! {
                        <Button
                            label="Keep using the system Python"
                            kind=ButtonKind::Text
                            on_click=move |_| app.overlay.set(Overlay::None)
                        />
                    }
                }}
                <Button
                    label="Create the environment"
                    disabled=Signal::derive(move || {
                        chosen.with(String::is_empty) || python.busy.with(Option::is_some)
                    })
                    on_click=move |_| create()
                />
            </div>
        </section>
    }
}

#[component]
fn Packages(project: PythonProject) -> impl IntoView {
    let app = use_app();
    let python = use_python();
    let packages = RwSignal::new(None::<Result<Vec<PythonPackage>, String>>);
    let typed = RwSignal::new(String::new());
    let record = RwSignal::new(true);
    let can_record = project.can_record;
    let has_manifest = project.manifest.is_some();
    Effect::new(move |_| {
        python.filled.track();
        let active = app.active_path_untracked();
        spawn(async move {
            let found = api::python_packages(active.as_deref())
                .await
                .map(sorted)
                .map_err(|error| reason(&error));
            packages.try_set(Some(found));
        });
    });
    let busy = Signal::derive(move || python.busy.with(Option::is_some));
    let add = move || {
        let wanted = typed.with_untracked(|typed| split_packages(typed));
        if wanted.is_empty() || busy.get_untracked() {
            return;
        }
        typed.set(String::new());
        python.run(
            app,
            PythonAction::Add {
                packages: wanted,
                record: can_record && record.get_untracked(),
            },
        );
    };
    view! {
        <section class="flex min-h-0 flex-col gap-3" aria-label="Packages">
            <div class="flex items-center gap-2">
                <h3 class="flex-1 text-sm font-[650]">"Packages"</h3>
                {project.manifest.clone().map(|manifest| view! {
                    <Button
                        label=format!("Install from {manifest}")
                        kind=ButtonKind::Text
                        small=true
                        disabled=busy
                        on_click=move |_| python.run(app, PythonAction::Install)
                    />
                })}
            </div>
            <div class="flex items-center gap-2">
                <TextField
                    value=typed
                    icon="package_2"
                    label="Packages to add"
                    placeholder="httpx, rich>=14"
                    class="flex-1"
                    on_enter=move |_| add()
                />
                <Button
                    label="Add"
                    kind=ButtonKind::Tonal
                    disabled=Signal::derive(move || busy.get() || typed.with(|typed| typed.trim().is_empty()))
                    on_click=move |_| add()
                />
            </div>
            {can_record.then(|| view! {
                <Choice checked=record label="Also write to pyproject.toml" />
            })}
            {move || match packages.get() {
                None => view! { <Spinner class="size-4" /> }.into_any(),
                Some(Err(reason)) => view! { <p class="text-sm text-error">{reason}</p> }.into_any(),
                Some(Ok(list)) if list.is_empty() => {
                    view! { <p class="text-sm text-on-surface-variant">"Nothing is installed yet."</p> }.into_any()
                }
                Some(Ok(list)) => {
                    let rows = list
                        .into_iter()
                        .map(|package| {
                            // What only came along goes with what brought it.
                            let along = has_manifest && !package.declared;
                            let removable = !package.editable && !along;
                            let name = package.name.clone();
                            view! {
                                <li class="row group h-8 gap-2 px-2 text-sm">
                                    <span class="min-w-0 truncate" class:opacity-70=along>{package.name.clone()}</span>
                                    <span class="flex-1 text-xs text-on-surface-variant tabular-nums">{package.version.clone()}</span>
                                    {removable.then(|| view! {
                                        <IconButton
                                            icon="delete"
                                            label=format!("Remove {name}")
                                            small=true
                                            disabled=busy
                                            on_click=move |_| python.run(app, PythonAction::Remove { package: name.clone() })
                                        />
                                    })}
                                </li>
                            }
                        })
                        .collect_view();
                    view! { <ul class="-mx-2 max-h-72 overflow-y-auto">{rows}</ul> }.into_any()
                }
            }}
        </section>
    }
}
