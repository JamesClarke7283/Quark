// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! The docks: islands that hold panels.
//!
//! A dock keeps every panel it has shown mounted and merely hides the
//! inactive ones, so terminals keep their scroll position and half-written
//! messages survive a detour to another panel.

use leptos::prelude::*;
use quark_protocol::settings::{DockSide, PanelId};
use quark_ui_kit::{prelude::*, ui::splitter::Splitter};

use super::{dnd, rail};
use crate::panels;

/// Whether the panel a view belongs to is showing. Panels read this from
/// context to pause work while hidden.
#[derive(Clone, Copy)]
pub struct PanelVisible(pub Signal<bool>);

/// The panels of a dock, the active one visible.
#[component]
fn PanelStack(side: DockSide) -> impl IntoView {
    let app = use_app();
    let active = Memo::new(move |_| app.layout.with(|layout| layout.dock(side).active));
    let dock_visible = Memo::new(move |_| app.layout.with(|layout| layout.dock(side).visible));
    // Panels are mounted the first time they are shown and unmounted when
    // they move to another dock.
    let mounted = RwSignal::new(Vec::<PanelId>::new());
    Effect::new(move |_| {
        let panels = app.layout.with(|layout| layout.dock(side).panels.clone());
        let current = active.get().filter(|_| dock_visible.get());
        mounted.update(|mounted| {
            mounted.retain(|panel| panels.contains(panel));
            if let Some(panel) = current
                && !mounted.contains(&panel)
            {
                mounted.push(panel);
            }
        });
    });
    view! {
        <For each=move || mounted.get() key=|panel| *panel let:panel>
            {
                let visible = Signal::derive(move || dock_visible.get() && active.get() == Some(panel));
                provide_context(PanelVisible(visible));
                view! {
                    <div
                        class="flex min-h-0 min-w-0 flex-1 flex-col"
                        class:hidden=move || active.get() != Some(panel)
                        role="region"
                        aria-label=panel.title()
                    >
                        {panels::view(panel)}
                    </div>
                }
            }
        </For>
    }
}

/// The left or right dock with its resize handle.
#[component]
pub fn SideDock(side: DockSide) -> impl IntoView {
    let app = use_app();
    let visible = Memo::new(move |_| app.layout.with(|layout| layout.dock(side).visible));
    let width = Memo::new(move |_| app.layout.with(|layout| layout.dock(side).size));
    let resize = move |delta: f64| {
        let delta = if side == DockSide::Left {
            delta
        } else {
            -delta
        };
        app.layout.update(|layout| {
            let dock = layout.dock_mut(side);
            dock.size = (dock.size + delta as f32).clamp(200.0, 1200.0);
        });
    };
    let handle = move || {
        view! {
            <Splitter
                vertical=true
                label="Resize panel"
                on_drag=resize
                on_end=move |()| app.save_settings()
                on_reset=move |()| {
                    app.update_layout(|layout| {
                        layout.dock_mut(side).size = quark_protocol::settings::Layout::default().dock(side).size;
                    })
                }
            />
        }
    };
    view! {
        <div class="flex min-h-0 flex-none" class:hidden=move || !visible.get()>
            {(side == DockSide::Right).then(handle)}
            <aside
                class="island flex flex-col"
                style:width=move || format!("{}px", width.get())
                style:max-width="calc(100vw - 22rem)"
            >
                <PanelStack side=side />
            </aside>
            {(side == DockSide::Left).then(handle)}
        </div>
    }
}

/// The bottom dock: a tab per panel, then the active panel.
#[component]
pub fn BottomDock() -> impl IntoView {
    let app = use_app();
    let side = DockSide::Bottom;
    let visible = Memo::new(move |_| app.layout.with(|layout| layout.dock(side).visible));
    let height = Memo::new(move |_| app.layout.with(|layout| layout.dock(side).size));
    let panels = Memo::new(move |_| app.layout.with(|layout| layout.dock(side).panels.clone()));
    let active = Memo::new(move |_| app.layout.with(|layout| layout.dock(side).active));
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
                class="h-5 w-0.5 flex-none rounded-full bg-primary transition-opacity duration-100"
                style:opacity=move || {
                    let count = panels.with(Vec::len);
                    if insertion.get().is_some_and(|at| at.min(count) == index) { "1" } else { "0" }
                }
            ></span>
        }
    };

    view! {
        <div class="flex min-w-0 flex-none flex-col" class:hidden=move || !visible.get()>
            <Splitter
                label="Resize panel"
                on_drag=move |delta: f64| {
                    app.layout.update(|layout| {
                        let dock = layout.dock_mut(side);
                        dock.size = (dock.size - delta as f32).clamp(120.0, 900.0);
                    });
                }
                on_end=move |()| app.save_settings()
                on_reset=move |()| {
                    app.update_layout(|layout| {
                        layout.dock_mut(side).size = quark_protocol::settings::Layout::default().dock(side).size;
                    })
                }
            />
            <section
                class="island flex flex-col"
                style:height=move || format!("{}px", height.get())
                style:max-height="calc(100vh - 12rem)"
            >
                <header class="flex h-10 flex-none items-center gap-0.5 pl-2 pr-1.5">
                    <div class="flex min-w-0 flex-1 items-center overflow-x-auto" role="tablist" data-bottom-tabs="">
                        {move || {
                            let list = panels.get();
                            let count = list.len();
                            view! {
                                {list
                                    .into_iter()
                                    .enumerate()
                                    .map(|(index, panel)| {
                                        let badge = Memo::new(move |_| rail::badge_of(app, panel));
                                        view! {
                                            {marker(index)}
                                            <button
                                                type="button"
                                                class="tab"
                                                role="tab"
                                                aria-selected=move || if active.get() == Some(panel) { "true" } else { "false" }
                                                data-panel=format!("{panel:?}")
                                                data-tip-keys=move || app.key_label(rail::toggle_command(panel))
                                                on:pointerdown=move |event| dnd::begin(panel, &event)
                                                on:click=move |_| {
                                                    if !dnd::just_dropped() {
                                                        app.reveal_panel(panel);
                                                    }
                                                }
                                            >
                                                <span class="icon" aria-hidden="true">{panel.icon()}</span>
                                                <span>{panel.title()}</span>
                                                {move || {
                                                    badge
                                                        .get()
                                                        .map(|badge| match badge {
                                                            rail::PanelBadge::Count(count) => {
                                                                view! { <span class="badge bg-surface-container-highest text-on-surface-variant">{count}</span> }
                                                                    .into_any()
                                                            }
                                                            rail::PanelBadge::Dot => {
                                                                view! { <span class="size-1.5 rounded-full bg-tertiary"></span> }.into_any()
                                                            }
                                                        })
                                                }}
                                            </button>
                                        }
                                    })
                                    .collect_view()}
                                {marker(count)}
                            }
                        }}
                    </div>
                    <IconButton
                        icon="keyboard_arrow_down"
                        label="Hide panel"
                        keys=Signal::derive(move || app.key_label("view.toggleBottomDock"))
                        small=true
                        tip_side="top"
                        on_click=move |_| app.toggle_dock(side)
                    />
                </header>
                <PanelStack side=side />
            </section>
        </div>
    }
}
