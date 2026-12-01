// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! Run, Build and Debug: the controls at the top right of the editor.
//!
//! Run is a split button. Its main part starts the selected target — by
//! default the best match for the focused file — and turns into Stop while
//! something is running; the arrow lists everything that can be run.

use leptos::prelude::*;
use quark_protocol::task::TaskSpec;
use quark_ui_kit::prelude::*;

fn target_menu(app: App) -> Vec<MenuItem> {
    let targets = app.run_targets.get_untracked();
    let current = app.current_run_target().map(|task| task.id);
    let mut items = Vec::new();
    let mut group = |label: &str, tasks: &[TaskSpec], selectable: bool| {
        if tasks.is_empty() {
            return;
        }
        if !items.is_empty() {
            items.push(MenuItem::Separator);
        }
        items.push(MenuItem::label(label));
        for task in tasks {
            let spec = task.clone();
            let id = task.id.clone();
            let item = MenuItem::action(task.label.clone(), move || {
                if selectable {
                    app.selected_run.set(Some(id.clone()));
                }
                app.run_task(spec.clone());
            });
            items.push(if selectable {
                item.checked(current.as_deref() == Some(task.id.as_str()))
            } else {
                item.icon("play_arrow")
            });
        }
    };
    group("Run", &targets.run, true);
    group("Test", &targets.test, false);
    group("Tasks", &targets.custom, true);
    group("Build", &targets.build, false);
    if !items.is_empty() {
        items.push(MenuItem::Separator);
    }
    items.push(MenuItem::command(app, "run.configure").titled("Configure tasks…"));
    for problem in targets.config_errors {
        items.push(
            MenuItem::action(problem, || {})
                .icon("warning")
                .disabled(true),
        );
    }
    items
}

#[component]
pub fn RunControls() -> impl IntoView {
    let app = use_app();
    let has_workspace = Memo::new(move |_| app.workspace.with(Option::is_some));
    let target = Memo::new(move |_| app.current_run_target());
    let running = Memo::new(move |_| {
        app.tasks
            .with(|tasks| tasks.last().map(|run| (run.run_id, run.task.label.clone())))
    });
    let has_build = Memo::new(move |_| {
        app.run_targets
            .with(|targets| targets.has_build_step && !targets.build.is_empty())
    });
    let can_debug = Memo::new(move |_| {
        target.with(|target| target.as_ref().is_some_and(|task| task.debug.is_some()))
    });
    let debugging = Memo::new(move |_| app.debug.with(|debug| debug.is_active()));

    view! {
        <Show when=move || has_workspace.get()>
            <div class="flex flex-none items-center gap-1.5 pl-2">
                <div class="flex items-center gap-0.5">
                    <button
                        type="button"
                        class="btn ripple max-w-64 rounded-r-[0.375rem] pr-3 transition-[border-radius,background-color,color] duration-300"
                        class=(["bg-primary", "text-on-primary"], move || running.with(Option::is_none))
                        class=(
                            ["bg-tertiary-container", "text-on-tertiary-container", "!rounded-l-[0.875rem]"],
                            move || running.with(Option::is_some),
                        )
                        data-tip=move || match (running.get(), target.get()) {
                            (Some((_, label)), _) => format!("Stop “{label}”"),
                            (None, Some(task)) => task.detail.clone(),
                            (None, None) => "Nothing to run yet".to_owned(),
                        }
                        data-tip-keys=move || {
                            app.key_label(if running.with(Option::is_some) { "run.stop" } else { "run.run" })
                        }
                        on:click=move |_| match running.get_untracked() {
                            Some((run_id, _)) => app.stop_task(run_id),
                            None => {
                                app.exec("run.run");
                            }
                        }
                    >
                        {move || {
                            if running.with(Option::is_some) {
                                view! { <Quarks class="-ml-0.5 size-4" /> }.into_any()
                            } else {
                                view! { <span class="icon icon-fill" aria-hidden="true">"play_arrow"</span> }.into_any()
                            }
                        }}
                        // Beside a second editor group there is no
                        // room for words: the icon and the tooltip say it.
                        <span class="min-w-0 truncate @max-[38rem]:hidden">
                            {move || match (running.get(), target.get()) {
                                (Some(_), _) => "Stop".to_owned(),
                                (None, Some(task)) => task.label,
                                (None, None) => "Run".to_owned(),
                            }}
                        </span>
                    </button>
                    <button
                        type="button"
                        class="btn ripple w-7 rounded-l-[0.375rem] px-0 transition-[border-radius,background-color,color] duration-300"
                        class=(["bg-primary", "text-on-primary"], move || running.with(Option::is_none))
                        class=(
                            ["bg-tertiary-container", "text-on-tertiary-container"],
                            move || running.with(Option::is_some),
                        )
                        aria-label="Choose what to run"
                        aria-haspopup="menu"
                        data-tip="Choose what to run"
                        on:click=move |event| open_menu_for(app, &event, target_menu(app))
                    >
                        <span class="icon !m-0" aria-hidden="true">"keyboard_arrow_down"</span>
                    </button>
                </div>
                <Show when=move || has_build.get()>
                    <button
                        type="button"
                        class="btn btn-tonal ripple"
                        data-tip=move || app.current_build_target().map(|task| task.detail).unwrap_or_default()
                        data-tip-keys=move || app.key_label("run.build")
                        on:click=move |_| {
                            app.exec("run.build");
                        }
                    >
                        <span class="icon" aria-hidden="true">"build"</span>
                        <span class="@max-[38rem]:hidden">"Build"</span>
                    </button>
                </Show>
                <IconButton
                    icon="bug_report"
                    label=Signal::derive(move || {
                        if debugging.get() {
                            "Debugging".to_owned()
                        } else if can_debug.get() {
                            "Debug".to_owned()
                        } else {
                            "Debug (nothing to debug yet)".to_owned()
                        }
                    })
                    keys=Signal::derive(move || app.key_label("debug.start"))
                    pressed=Signal::derive(move || debugging.get())
                    disabled=Signal::derive(move || !can_debug.get() && !debugging.get())
                    on_click=move |_| {
                        if debugging.get_untracked() {
                            app.reveal_panel(quark_protocol::settings::PanelId::Debug);
                        } else {
                            app.exec("debug.start");
                        }
                    }
                />
            </div>
        </Show>
    }
}
