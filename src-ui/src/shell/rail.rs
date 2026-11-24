// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! The navigation rails: one icon per panel of a side dock. Hovering an
//! icon names the panel; dragging it moves the panel to another dock.

use leptos::prelude::*;
use quark_protocol::settings::{DockSide, PanelId};
use quark_ui_kit::prelude::*;

use super::dnd;

/// The command that toggles a panel (for the shortcut in its tooltip).
pub fn toggle_command(panel: PanelId) -> &'static str {
    match panel {
        PanelId::Explorer => "view.explorer",
        PanelId::Search => "view.search",
        PanelId::SourceControl => "view.sourceControl",
        PanelId::Testing => "view.testing",
        PanelId::Debug => "view.debug",
        PanelId::Outline => "view.outline",
        PanelId::Terminal => "view.terminal",
        PanelId::Problems => "view.problems",
        PanelId::RunLog => "view.runLog",
        PanelId::DebugConsole => "view.debugConsole",
        PanelId::Assistant => "view.assistant",
        PanelId::Browser => "view.browser",
    }
}

/// A small count or dot shown on a panel's icon.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PanelBadge {
    Count(usize),
    Dot,
}

/// What deserves attention in a panel right now.
pub fn badge_of(app: App, panel: PanelId) -> Option<PanelBadge> {
    match panel {
        PanelId::SourceControl => {
            let changes = app.git.with(|git| git.files.len());
            (changes > 0).then_some(PanelBadge::Count(changes))
        }
        PanelId::Problems => {
            let (errors, warnings) = app.diagnostics.with(|diagnostics| diagnostics.counts());
            (errors + warnings > 0).then_some(PanelBadge::Count(errors + warnings))
        }
        PanelId::Debug => app
            .debug
            .with(|debug| debug.is_active())
            .then_some(PanelBadge::Dot),
        PanelId::RunLog => app
            .tasks
            .with(|tasks| !tasks.is_empty())
            .then_some(PanelBadge::Dot),
        _ => None,
    }
}

#[component]
pub fn Rail(side: DockSide) -> impl IntoView {
    let app = use_app();
    let panels = Memo::new(move |_| app.layout.with(|layout| layout.dock(side).panels.clone()));
    let tip_side = if side == DockSide::Left {
        "right"
    } else {
        "left"
    };
    // Where a dragged panel would be inserted in this rail.
    let insertion = Memo::new(move |_| {
        app.panel_drag.with(|drag| {
            drag.and_then(|drag| drag.target)
                .filter(|(target, _)| *target == side)
                .map(|(_, index)| index)
        })
    });
    let marker = move |index: usize| {
        view! {
            <span
                class="h-0.5 w-8 flex-none rounded-full bg-primary transition-opacity duration-100"
                style:opacity=move || {
                    let count = panels.with(Vec::len);
                    let here = insertion.get().is_some_and(|at| at.min(count) == index);
                    if here { "1" } else { "0" }
                }
            ></span>
        }
    };

    view! {
        <nav
            class="flex w-12 flex-none flex-col items-center pb-1"
            aria-label=if side == DockSide::Left { "Left panels" } else { "Right panels" }
            data-rail=dnd::side_name(side)
        >
            <div class="flex min-h-0 flex-1 flex-col items-center overflow-hidden pt-1">
                {move || {
                    let count = panels.with(Vec::len);
                    let list = panels.get();
                    view! {
                        {list
                            .into_iter()
                            .enumerate()
                            .map(|(index, panel)| {
                                view! {
                                    {marker(index)}
                                    <RailItem panel=panel side=side tip_side=tip_side />
                                }
                            })
                            .collect_view()}
                        {marker(count)}
                    }
                }}
            </div>
            {(side == DockSide::Left)
                .then(|| {
                    view! {
                        <IconButton
                            icon="settings"
                            label="Settings"
                            keys=Signal::derive(move || app.key_label("settings.open"))
                            tip_side="right"
                            on_click=move |_| app.overlay.set(Overlay::Settings(SettingsSection::default()))
                        />
                    }
                })}
        </nav>
    }
}

#[component]
fn RailItem(panel: PanelId, side: DockSide, tip_side: &'static str) -> impl IntoView {
    let app = use_app();
    let active = Memo::new(move |_| {
        app.layout.with(|layout| {
            let dock = layout.dock(side);
            dock.visible && dock.active == Some(panel)
        })
    });
    let badge = Memo::new(move |_| badge_of(app, panel));
    let dragged = Memo::new(move |_| {
        app.panel_drag
            .with(|drag| drag.is_some_and(|drag| drag.panel == panel))
    });
    view! {
        <button
            type="button"
            class="group relative my-0.5 grid h-8 w-10 flex-none place-items-center rounded-full text-on-surface-variant transition-[background-color,color,opacity] duration-200 aria-pressed:bg-secondary-container aria-pressed:text-on-secondary-container"
            class:opacity-40=move || dragged.get()
            aria-label=panel.title()
            aria-pressed=move || if active.get() { "true" } else { "false" }
            data-panel=format!("{panel:?}")
            data-tip=panel.title()
            data-tip-keys=move || app.key_label(super::rail::toggle_command(panel))
            data-tip-side=tip_side
            on:pointerdown=move |event| dnd::begin(panel, &event)
            on:click=move |_| {
                if !dnd::just_dropped() {
                    app.toggle_panel(panel);
                }
            }
        >
            <span class="state absolute inset-0 rounded-full"></span>
            <span class="icon text-[1.375rem]" class:icon-fill=move || active.get() aria-hidden="true">
                {panel.icon()}
            </span>
            {move || {
                badge
                    .get()
                    .map(|badge| match badge {
                        PanelBadge::Count(count) => {
                            let text = if count > 99 { "99+".to_owned() } else { count.to_string() };
                            view! { <span class="badge absolute -right-0.5 -top-0.5 ring-2 ring-field">{text}</span> }
                                .into_any()
                        }
                        PanelBadge::Dot => {
                            view! { <span class="absolute right-1.5 top-0.5 size-2 rounded-full bg-tertiary ring-2 ring-field"></span> }
                                .into_any()
                        }
                    })
            }}
        </button>
    }
}
