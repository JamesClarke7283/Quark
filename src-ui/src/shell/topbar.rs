// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! The top bar: the application menu, the open folder, the search pill and
//! the dock toggles.

use leptos::prelude::*;
use quark_protocol::settings::DockSide;
use quark_ui_kit::{prelude::*, ui::logo::Logo, util::display_path};

use crate::workspace;

#[component]
pub fn TopBar() -> impl IntoView {
    let app = use_app();
    let folder = Memo::new(move |_| {
        app.workspace
            .with(|workspace| workspace.as_ref().map(|w| w.name.clone()))
    });
    let branch = Memo::new(move |_| {
        app.git
            .with(|git| {
                git.is_repo.then(|| {
                    git.branch
                        .clone()
                        .or_else(|| git.head.as_ref().map(|head| head.chars().take(7).collect()))
                })
            })
            .flatten()
    });

    let app_menu = move |event: web_sys::MouseEvent| {
        let items = vec![
            MenuItem::label("File"),
            MenuItem::command(app, "file.new"),
            MenuItem::command(app, "file.open"),
            MenuItem::command(app, "workspace.openFolder").titled("Open folder…"),
            MenuItem::command(app, "workspace.close")
                .disabled(app.workspace.with_untracked(Option::is_none)),
            MenuItem::Separator,
            MenuItem::label("Go"),
            MenuItem::command(app, "workbench.goToFile").titled("Go to file…"),
            MenuItem::command(app, "workbench.commands").titled("Show all commands…"),
            MenuItem::Separator,
            MenuItem::label("Quark"),
            MenuItem::command(app, "settings.open").titled("Settings"),
            MenuItem::command(app, "settings.keyboard"),
            MenuItem::command(app, "workbench.welcome").titled("Start page"),
            MenuItem::command(app, "help.documentation"),
            MenuItem::command(app, "app.about"),
            MenuItem::Separator,
            MenuItem::command(app, "app.quit"),
        ];
        open_menu_for(app, &event, items);
    };

    let folder_menu = move |event: web_sys::MouseEvent| {
        let mut items = vec![MenuItem::command(app, "workspace.openFolder").titled("Open folder…")];
        let home = app.info.with_untracked(|info| info.home_dir.clone());
        let current = app
            .workspace
            .with_untracked(|workspace| workspace.as_ref().map(|w| w.root.clone()));
        let recent: Vec<_> = app
            .recent
            .get_untracked()
            .into_iter()
            .filter(|recent| Some(&recent.path) != current.as_ref())
            .take(8)
            .collect();
        if !recent.is_empty() {
            items.push(MenuItem::Separator);
            items.push(MenuItem::label("Recent folders"));
            for recent in recent {
                let path = recent.path.clone();
                items.push(
                    MenuItem::action(display_path(&recent.path, Some(&home)), move || {
                        workspace::open_confirmed(app, path.clone());
                    })
                    .icon("folder"),
                );
            }
        }
        if current.is_some() {
            items.push(MenuItem::Separator);
            items.push(MenuItem::command(app, "workspace.close"));
        }
        open_menu_for(app, &event, items);
    };

    let dock_toggle = move |side: DockSide,
                            command: &'static str,
                            label: &'static str,
                            open: &'static str,
                            closed: &'static str| {
        let visible = Memo::new(move |_| app.layout.with(|layout| layout.dock(side).visible));
        let empty = Memo::new(move |_| {
            app.layout
                .with(|layout| layout.dock(side).panels.is_empty())
        });
        view! {
            <button
                type="button"
                class="icon-btn ripple"
                aria-label=label
                aria-pressed=move || if visible.get() { "true" } else { "false" }
                disabled=move || empty.get()
                data-tip=label
                data-tip-keys=move || app.key_label(command)
                on:click=move |_| app.toggle_dock(side)
            >
                <span class="icon" aria-hidden="true">{move || if visible.get() { open } else { closed }}</span>
            </button>
        }
    };

    let can_go_back = Memo::new(move |_| app.nav.with(|nav| nav.can_go_back()));
    let can_go_forward = Memo::new(move |_| app.nav.with(|nav| nav.can_go_forward()));
    let nav_button = move |command: &'static str,
                           label: &'static str,
                           icon: &'static str,
                           enabled: Memo<bool>| {
        view! {
            <button
                type="button"
                class="icon-btn ripple"
                aria-label=label
                disabled=move || !enabled.get()
                data-tip=label
                data-tip-keys=move || app.key_label(command)
                on:click=move |_| {
                    app.exec(command);
                }
            >
                <span class="icon" aria-hidden="true">{icon}</span>
            </button>
        }
    };

    view! {
        <header class="flex h-11 flex-none items-center gap-1 px-1.5">
            <button
                type="button"
                class="state grid size-9 flex-none place-items-center rounded-full text-on-surface"
                aria-label="Quark menu"
                data-tip="Menu"
                on:click=app_menu
            >
                <Logo size=1.375 />
            </button>
            <button
                type="button"
                class="state flex h-8 min-w-0 max-w-[16rem] items-center gap-1.5 rounded-full pl-2.5 pr-1.5 text-sm font-[640]"
                data-tip="Switch folder"
                on:click=folder_menu
            >
                <span class="truncate">{move || folder.get().unwrap_or_else(|| "No folder open".to_owned())}</span>
                <span class="icon text-[1.125rem] text-on-surface-variant" aria-hidden="true">"unfold_more"</span>
            </button>
            {move || {
                branch
                    .get()
                    .map(|branch| {
                        view! {
                            <button
                                type="button"
                                class="state flex h-8 min-w-0 max-w-[14rem] items-center gap-1 rounded-full px-2.5 text-xs font-[560] text-on-surface-variant"
                                data-tip="Source control"
                                on:click=move |_| app.reveal_panel(quark_protocol::settings::PanelId::SourceControl)
                            >
                                <span class="icon text-[1.0625rem]" aria-hidden="true">"alt_route"</span>
                                <span class="truncate">{branch}</span>
                            </button>
                        }
                    })
            }}
            <div class="min-w-2 flex-1"></div>
            <div class="flex flex-none items-center">
                {nav_button("nav.back", "Go back", "arrow_back", can_go_back)}
                {nav_button("nav.forward", "Go forward", "arrow_forward", can_go_forward)}
            </div>
            <button
                type="button"
                class="state flex h-8 w-[min(30rem,38vw)] min-w-40 flex-none items-center gap-2 rounded-full bg-pane pl-3 pr-2 text-sm text-on-surface-variant"
                aria-label="Search files and commands"
                on:click=move |_| app.overlay.set(Overlay::Palette(PaletteMode::Files))
            >
                <span class="icon text-[1.125rem]" aria-hidden="true">"search"</span>
                <span class="min-w-0 flex-1 truncate text-left">"Search files, symbols and commands"</span>
                {move || app.key_label("workbench.goToFile").map(|keys| view! { <Kbd keys=keys /> })}
            </button>
            <div class="min-w-2 flex-1"></div>
            <div class="flex flex-none items-center">
                {dock_toggle(DockSide::Left, "view.toggleLeftDock", "Left panels", "left_panel_close", "left_panel_open")}
                {dock_toggle(
                    DockSide::Bottom,
                    "view.toggleBottomDock",
                    "Bottom panels",
                    "bottom_panel_close",
                    "bottom_panel_open",
                )}
                {dock_toggle(
                    DockSide::Right,
                    "view.toggleRightDock",
                    "Right panels",
                    "right_panel_close",
                    "right_panel_open",
                )}
            </div>
        </header>
    }
}
