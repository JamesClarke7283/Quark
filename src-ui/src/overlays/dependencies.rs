// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! What a Rust, Go or JavaScript project depends on: see it, add to it and
//! take away from it with the project's own tool.

use leptos::{ev, html, prelude::*};
use quark_protocol::dependencies::{
    Dependency, DependencyAction, DependencyGroup, DependencyProject, Ecosystem, split_dependencies,
};
use quark_ui_kit::prelude::*;

use super::python::Progress;
use crate::dependencies::{group_label, heading, use_dependencies};

#[component]
pub(super) fn DependenciesDialog() -> impl IntoView {
    let app = use_app();
    let store = use_dependencies();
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

    let projects = RwSignal::new(None::<Result<Vec<DependencyProject>, String>>);
    let chosen = RwSignal::new(match app.overlay.get_untracked() {
        Overlay::Dependencies(Some(manifest)) => manifest,
        _ => String::new(),
    });
    let active = app.active_path_untracked();
    // Again after every change: the first package a project gets may decide
    // which tool looks after it.
    Effect::new(move |_| {
        store.changed.track();
        let active = active.clone();
        spawn(async move {
            let found = api::dependency_projects(active.as_deref())
                .await
                .map_err(|error| error.message);
            if let Ok(found) = &found
                && let Some(first) = found.first()
                && chosen
                    .try_with_untracked(|chosen| {
                        !found.iter().any(|project| project.manifest == *chosen)
                    })
                    .unwrap_or(false)
            {
                chosen.set(first.manifest.clone());
            }
            projects.try_set(Some(found));
        });
    });
    let project = Memo::new(move |_| {
        let chosen = chosen.get();
        projects.with(|projects| {
            projects
                .as_ref()?
                .as_ref()
                .ok()?
                .iter()
                .find(|project| project.manifest == chosen)
                .cloned()
        })
    });
    let options = Signal::derive(move || {
        projects.with(|projects| match projects {
            Some(Ok(projects)) => projects
                .iter()
                .map(|project| {
                    let label = format!("{} \u{00b7} {}", project.name, project.place);
                    (project.manifest.clone(), label)
                })
                .collect::<Vec<_>>(),
            _ => Vec::new(),
        })
    });
    let several = Memo::new(move |_| options.with(|options| options.len() > 1));
    // The choice between several says it already.
    let subtitle = move || {
        if several.get() {
            return String::new();
        }
        project.with(|project| {
            project
                .as_ref()
                .map(|project| format!("{} \u{00b7} {}", project.name, project.place))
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
                class="dialog max-h-[80vh] w-[36rem] overflow-hidden outline-none"
                role="dialog"
                aria-modal="true"
                aria-label="Dependencies"
                data-dependencies=""
            >
                <header class="flex flex-none items-center gap-3 px-5 pt-4">
                    <Icon name="package_2" class="text-primary" />
                    <div class="min-w-0 flex-1">
                        <h2 class="text-base font-[650]">"Dependencies"</h2>
                        <p class="truncate text-xs text-on-surface-variant">{subtitle}</p>
                    </div>
                    <IconButton icon="close" label="Close" small=true on_click=move |_| close() />
                </header>
                <div class="flex min-h-0 flex-1 flex-col gap-4 overflow-y-auto px-5 pb-5 pt-4">
                    <Show when=move || several.get()>
                        <Select
                            value=chosen
                            options=options
                            on_change=move |manifest| chosen.set(manifest)
                            label="Project"
                        />
                    </Show>
                    <Progress busy=store.busy failed=store.failed />
                    {move || match projects.with(|projects| projects.as_ref().map(|found| found.as_ref().err().cloned())) {
                        None => view! { <Spinner class="size-4" /> }.into_any(),
                        Some(Some(reason)) => view! { <p class="text-sm text-error">{reason}</p> }.into_any(),
                        Some(None) => match project.get() {
                            Some(project) => view! { <Project project=project /> }.into_any(),
                            None => view! { <Nothing /> }.into_any(),
                        },
                    }}
                </div>
            </div>
        </div>
    }
}

#[component]
fn Nothing() -> impl IntoView {
    let app = use_app();
    view! {
        <p class="text-sm text-on-surface-variant text-pretty">
            "This folder has no Cargo.toml, go.mod or package.json. Create one in a terminal with cargo init, go mod init or bun init, and its dependencies are listed here."
        </p>
        <div class="flex justify-end">
            <Button
                label="Python environment"
                kind=ButtonKind::Text
                on_click=move |_| app.overlay.set(Overlay::Python)
            />
        </div>
    }
}

#[component]
fn Project(project: DependencyProject) -> impl IntoView {
    let app = use_app();
    let store = use_dependencies();
    let kind = project.kind;
    let manifest = StoredValue::new(project.manifest.clone());
    let list = RwSignal::new(None::<Result<Vec<Dependency>, String>>);
    Effect::new(move |_| {
        store.changed.track();
        spawn(async move {
            let found = api::dependencies_of(&manifest.get_value())
                .await
                .map_err(|error| error.message);
            list.try_set(Some(found));
        });
    });
    let usable = project.missing.is_none();
    let busy = Signal::derive(move || !usable || store.busy.with(Option::is_some));
    let run = move |action: DependencyAction| store.run(app, manifest.get_value(), action);
    let typed = RwSignal::new(String::new());
    let features = RwSignal::new(String::new());
    let group = RwSignal::new(DependencyGroup::Normal);
    let add = move || {
        let packages = typed.with_untracked(|typed| split_dependencies(typed));
        if packages.is_empty() || busy.get_untracked() {
            return;
        }
        let wanted = features.with_untracked(|features| {
            features
                .split([',', ' '])
                .filter(|feature| !feature.is_empty())
                .map(str::to_owned)
                .collect()
        });
        typed.set(String::new());
        features.set(String::new());
        run(DependencyAction::Add {
            packages,
            group: group.get_untracked(),
            features: wanted,
        });
    };
    let groups: Vec<_> = project
        .groups
        .iter()
        .map(|group| (*group, group_label(*group), ""))
        .collect();
    let example = match kind {
        Ecosystem::Rust => "serde, tokio@1",
        Ecosystem::Go => "golang.org/x/text@latest",
        Ecosystem::JavaScript => "react, zod@4",
    };
    view! {
        {project.missing.clone().map(|missing| view! {
            <div class="flex items-center gap-3 rounded-xl bg-surface-container-highest px-4 py-3 text-sm" role="alert">
                <Icon name="download" class="text-on-surface-variant" />
                <p class="selectable min-w-0 flex-1 [overflow-wrap:anywhere]">{missing}</p>
            </div>
        })}
        <div class="flex flex-wrap items-center gap-2">
            <p class="min-w-0 flex-1 text-xs text-on-surface-variant">
                {format!("Changed with {}", project.tool)}
            </p>
            {(kind == Ecosystem::Go).then(|| view! {
                <Button
                    label="Tidy"
                    tip="List what the code imports, and nothing else"
                    kind=ButtonKind::Text
                    small=true
                    disabled=busy
                    on_click=move |_| run(DependencyAction::Tidy)
                />
            })}
            <Button
                label="Update all"
                kind=ButtonKind::Text
                small=true
                disabled=busy
                on_click=move |_| run(DependencyAction::Update)
            />
            <Button
                label=if kind == Ecosystem::JavaScript { "Install" } else { "Download" }
                kind=ButtonKind::Text
                small=true
                disabled=busy
                on_click=move |_| run(DependencyAction::Install)
            />
        </div>
        <section class="flex flex-none flex-col gap-2.5" aria-label="Add">
            <div class="flex items-center gap-2">
                <TextField
                    value=typed
                    icon="package_2"
                    label="Packages to add"
                    placeholder=example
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
            {(kind != Ecosystem::Go).then(|| view! {
            <div class="flex flex-wrap items-center gap-2">
                <Segmented value=group options=groups on_change=move |chosen| group.set(chosen) />
                {(kind == Ecosystem::Rust).then(|| view! {
                    <TextField
                        value=features
                        label="Features"
                        placeholder="Features, such as derive"
                        class="min-w-40 flex-1"
                        on_enter=move |_| add()
                    />
                })}
            </div>
            })}
        </section>
        {move || match list.get() {
            None => view! { <Spinner class="size-4" /> }.into_any(),
            Some(Err(reason)) => view! { <p class="text-sm text-error" role="alert">{reason}</p> }.into_any(),
            Some(Ok(list)) if list.is_empty() => {
                view! { <p class="text-sm text-on-surface-variant">"This project depends on nothing yet."</p> }
                    .into_any()
            }
            Some(Ok(list)) => {
                let mut above = "";
                let rows = list
                    .into_iter()
                    .map(|dependency| {
                        let title = heading(kind, &dependency);
                        let title = (title != above).then_some(title);
                        above = title.unwrap_or(above);
                        view! {
                            {title.map(|title| view! {
                                <li class="px-2 pb-1 pt-2 text-xs font-[640] text-on-surface-variant">{title}</li>
                            })}
                            <Row kind=kind dependency=dependency busy=busy on_remove=run />
                        }
                    })
                    .collect_view();
                view! { <ul class="-mx-2">{rows}</ul> }.into_any()
            }
        }}
    }
}

#[component]
fn Row(
    kind: Ecosystem,
    dependency: Dependency,
    #[prop(into)] busy: Signal<bool>,
    #[prop(into)] on_remove: Callback<DependencyAction>,
) -> impl IntoView {
    let Dependency {
        name,
        wanted,
        version,
        group,
        target,
        indirect,
    } = dependency;
    // Only a JavaScript project keeps its packages beside itself.
    let absent = version.is_none() && kind == Ecosystem::JavaScript;
    let tip = match &version {
        Some(version) if !wanted.is_empty() && *version != wanted => {
            Some(format!("The project asks for {wanted}"))
        }
        _ => None,
    };
    let remove = DependencyAction::Remove {
        package: name.clone(),
        group,
        target: target.clone(),
    };
    view! {
        <li class="row group h-8 gap-2 px-2 text-sm" data-dependency=name.clone()>
            <span class="min-w-0 truncate" class:opacity-70=indirect>{name.clone()}</span>
            <span class="min-w-0 flex-none truncate text-xs text-on-surface-variant tabular-nums" data-tip=tip>
                {version.unwrap_or(wanted)}
            </span>
            <span class="min-w-0 flex-1 truncate text-xs text-on-surface-variant">
                {target.map(|target| format!("only for {target}"))}
                {absent.then_some("not installed")}
            </span>
            {(!indirect).then(|| view! {
                <IconButton
                    icon="delete"
                    label=format!("Remove {name}")
                    small=true
                    disabled=busy
                    on_click=move |_| on_remove.run(remove.clone())
                />
            })}
        </li>
    }
}
