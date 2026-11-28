// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! The Skills page of the settings: the skills a `$` in a message can call,
//! where each one comes from, and a way to start a new one.

use leptos::prelude::*;
use quark_protocol::ai::{AiSkill, SkillScope};
use quark_ui_kit::{
    prelude::*,
    ui::dialog::prompt,
    util::{Handler, display_path, parent_dir, spawn},
};

/// Ask for a name and start a skill of that name from the template; its
/// `SKILL.md` opens in the editor to be filled in.
fn new_skill(app: App, scope: SkillScope) {
    let validate = Handler::new(|name: String| {
        let name = name.trim();
        let fine = !name.is_empty()
            && name.len() <= 64
            && name
                .chars()
                .next()
                .is_some_and(|c| c.is_ascii_alphanumeric())
            && name
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-');
        (!fine)
            .then(|| "Use lower-case letters, digits and hyphens, like release-notes.".to_owned())
    });
    prompt(
        app,
        match scope {
            SkillScope::Workspace => "New skill in this folder",
            SkillScope::User => "New skill for every folder",
        },
        "Name",
        "",
        "Create skill",
        Some(validate),
        move |name| {
            spawn(async move {
                match api::ai_create_skill(name.trim(), scope).await {
                    Ok(path) => {
                        app.overlay.set(Overlay::None);
                        app.open_file(path, None);
                        app.info("Say what the skill does and how: the assistant reads this file.");
                    }
                    Err(error) => app.error("Could not create the skill", &error),
                }
            });
        },
    );
}

#[component]
pub fn SkillsPage() -> impl IntoView {
    let app = use_app();
    let skills = RwSignal::new(None::<Vec<AiSkill>>);
    spawn(async move {
        match api::ai_skills().await {
            Ok(found) => skills.set(Some(found)),
            Err(error) => {
                skills.set(Some(Vec::new()));
                app.error("Could not list the skills", &error);
            }
        }
    });
    let add = move |event: web_sys::MouseEvent| {
        let folder_open = app.workspace.with_untracked(Option::is_some);
        let mut items = Vec::new();
        if folder_open {
            items.push(
                MenuItem::action("In this folder", move || {
                    new_skill(app, SkillScope::Workspace)
                })
                .icon("folder"),
            );
        }
        items.push(
            MenuItem::action("For every folder", move || new_skill(app, SkillScope::User))
                .icon("account_circle"),
        );
        open_menu_for(app, &event, items);
    };
    let home =
        Some(app.info.with_untracked(|info| info.home_dir.clone())).filter(|home| !home.is_empty());
    view! {
        <div class="flex flex-col gap-4">
            <header class="flex items-start gap-4">
                <div class="min-w-0 flex-1">
                    <h2 class="text-2xl font-[680]">"Skills"</h2>
                    <p class="mt-1 text-sm text-on-surface-variant text-pretty">
                        "A skill teaches the assistant one kind of task: a folder with a SKILL.md and whatever scripts and notes it needs. Call one with $name in a message; in Agent mode the assistant also picks one up when its description fits."
                    </p>
                </div>
                <Button label="New skill" kind=ButtonKind::Filled icon="add" on_click=add />
            </header>
            {move || match skills.get() {
                None => view! { <div class="grid h-24 place-items-center"><Quarks /></div> }.into_any(),
                Some(found) if found.is_empty() => view! {
                    <EmptyState
                        icon="menu_book"
                        title="No skills yet"
                        hint="Create one, or put a skill's folder into .quark/skills in a project. Skills made for Claude Code and Codex work as they are."
                    />
                }
                    .into_any(),
                Some(found) => {
                    let home = home.clone();
                    view! {
                        <ul class="flex flex-col divide-y divide-hairline rounded-xl bg-surface-container px-4">
                            {found
                                .into_iter()
                                .map(|skill| {
                                    let path = skill.path.clone();
                                    let folder = parent_dir(&skill.path).map(|dir| display_path(dir, home.as_deref())).unwrap_or_default();
                                    view! {
                                        <li class="flex items-center gap-3 py-3">
                                            <span class="icon grid size-9 flex-none place-items-center rounded-full bg-secondary-container text-[1.25rem] text-on-secondary-container" aria-hidden="true">
                                                "menu_book"
                                            </span>
                                            <div class="min-w-0 flex-1">
                                                <p class="flex min-w-0 items-center gap-2">
                                                    <span class="selectable truncate font-mono text-sm font-[640]">{format!("${}", skill.name)}</span>
                                                    <span class="chip flex-none" data-tip=folder>
                                                        {match skill.scope {
                                                            SkillScope::Workspace => "This folder",
                                                            SkillScope::User => "All folders",
                                                        }}
                                                    </span>
                                                </p>
                                                <p class="mt-0.5 line-clamp-2 text-xs text-on-surface-variant text-pretty">{skill.description.clone()}</p>
                                                <p class="mt-0.5 truncate font-mono text-[0.6875rem] text-on-surface-variant/80">{skill.origin.clone()}</p>
                                            </div>
                                            <IconButton
                                                icon="edit"
                                                label="Open its SKILL.md"
                                                small=true
                                                on_click=move |_| {
                                                    app.overlay.set(Overlay::None);
                                                    app.open_file(path.clone(), None);
                                                }
                                            />
                                        </li>
                                    }
                                })
                                .collect_view()}
                        </ul>
                    }
                        .into_any()
                }
            }}
        </div>
    }
}
