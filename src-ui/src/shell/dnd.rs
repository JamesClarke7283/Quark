// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! Dragging panels between docks.
//!
//! A drag starts on a panel's rail icon or bottom tab ([`begin`]). Once the
//! pointer has moved a few pixels, a chip follows it and the three docks
//! light up as drop zones; releasing over one moves the panel there, at the
//! position among its neighbours that the pointer indicates. Escape cancels.
//!
//! Pointer events are used rather than HTML drag and drop, which webviews
//! implement inconsistently.

use leptos::{ev, prelude::*};
use quark_protocol::settings::{DockSide, PanelId};
use quark_ui_kit::{prelude::*, state::PanelDrag, util::now_ms};

/// Distance in pixels the pointer must travel before a press becomes a drag.
const THRESHOLD: f64 = 6.0;

#[derive(Clone, Copy)]
struct Pending {
    panel: PanelId,
    start_x: f64,
    start_y: f64,
}

thread_local! {
    static PENDING: std::cell::Cell<Option<Pending>> = const { std::cell::Cell::new(None) };
    static LAST_DROP_MS: std::cell::Cell<f64> = const { std::cell::Cell::new(f64::NEG_INFINITY) };
}

/// Call from `pointerdown` on something that represents a panel.
pub fn begin(panel: PanelId, event: &web_sys::PointerEvent) {
    if event.button() != 0 {
        return;
    }
    PENDING.set(Some(Pending {
        panel,
        start_x: f64::from(event.client_x()),
        start_y: f64::from(event.client_y()),
    }));
}

/// Whether a drag ended a moment ago, so the click that follows the release
/// should be ignored.
pub fn just_dropped() -> bool {
    now_ms() - LAST_DROP_MS.get() < 250.0
}

/// The name used in `data-rail` / `data-dock-zone` attributes.
pub fn side_name(side: DockSide) -> &'static str {
    match side {
        DockSide::Left => "left",
        DockSide::Right => "right",
        DockSide::Bottom => "bottom",
    }
}

struct Geometry {
    left: f64,
    top: f64,
    right: f64,
    bottom: f64,
    /// Width of the left and right zones, height of the bottom zone.
    left_zone: f64,
    right_zone: f64,
    bottom_zone: f64,
}

fn geometry(app: App) -> Option<Geometry> {
    let row = document()
        .query_selector("[data-main-row]")
        .ok()
        .flatten()?;
    let rect = row.get_bounding_client_rect();
    let rail = document()
        .query_selector("[data-rail]")
        .ok()
        .flatten()
        .map(|rail| rail.get_bounding_client_rect().width())
        .unwrap_or(48.0);
    let layout = app.layout.get_untracked();
    let zone = |side: DockSide, minimum: f64| {
        let dock = layout.dock(side);
        if dock.visible {
            f64::from(dock.size).max(minimum)
        } else {
            minimum
        }
    };
    Some(Geometry {
        left: rect.left(),
        top: rect.top(),
        right: rect.right(),
        bottom: rect.bottom(),
        left_zone: rail + zone(DockSide::Left, 190.0),
        right_zone: rail + zone(DockSide::Right, 190.0),
        bottom_zone: zone(DockSide::Bottom, 150.0),
    })
}

/// Where a panel released at this point would go.
fn target_at(app: App, x: f64, y: f64, dragged: PanelId) -> Option<(DockSide, usize)> {
    let g = geometry(app)?;
    if x < g.left || x > g.right || y < g.top || y > g.bottom {
        return None;
    }
    let side = if x < g.left + g.left_zone {
        DockSide::Left
    } else if x > g.right - g.right_zone {
        DockSide::Right
    } else if y > g.bottom - g.bottom_zone {
        DockSide::Bottom
    } else {
        return None;
    };
    Some((side, index_at(side, x, y, dragged)))
}

/// The position among the dock's other panels that the pointer indicates.
fn index_at(side: DockSide, x: f64, y: f64, dragged: PanelId) -> usize {
    let selector = match side {
        DockSide::Bottom => "[data-bottom-tabs] [data-panel]".to_owned(),
        _ => format!("[data-rail='{}'] [data-panel]", side_name(side)),
    };
    let Ok(items) = document().query_selector_all(&selector) else {
        return usize::MAX;
    };
    let dragged = format!("{dragged:?}");
    let mut index = 0;
    for i in 0..items.length() {
        let Some(element) = items
            .item(i)
            .and_then(|node| wasm_bindgen::JsCast::dyn_into::<web_sys::Element>(node).ok())
        else {
            continue;
        };
        if element.get_attribute("data-panel").as_deref() == Some(dragged.as_str()) {
            continue;
        }
        let rect = element.get_bounding_client_rect();
        if rect.width() == 0.0 && rect.height() == 0.0 {
            // The dock is hidden: append.
            return usize::MAX;
        }
        let before = match side {
            DockSide::Bottom => x > rect.left() + rect.width() / 2.0,
            _ => y > rect.top() + rect.height() / 2.0,
        };
        if before {
            index += 1;
        }
    }
    index
}

/// Install the window listeners that drive a drag. Called once by the shell.
pub fn install(app: App) {
    let moved = window_event_listener(ev::pointermove, move |event| {
        let Some(pending) = PENDING.get() else { return };
        let (x, y) = (f64::from(event.client_x()), f64::from(event.client_y()));
        let dragging = app.panel_drag.with_untracked(Option::is_some);
        if !dragging && (x - pending.start_x).hypot(y - pending.start_y) < THRESHOLD {
            return;
        }
        event.prevent_default();
        let target = target_at(app, x, y, pending.panel);
        app.panel_drag.set(Some(PanelDrag {
            panel: pending.panel,
            x,
            y,
            target,
        }));
    });
    let released = window_event_listener(ev::pointerup, move |_| {
        if PENDING.take().is_none() {
            return;
        }
        let Some(drag) = app.panel_drag.get_untracked() else {
            return;
        };
        app.panel_drag.set(None);
        LAST_DROP_MS.set(now_ms());
        if let Some((side, index)) = drag.target {
            app.update_layout(|layout| {
                let index = (index != usize::MAX).then_some(index);
                layout.move_panel(drag.panel, side, index);
            });
        }
    });
    let cancelled = window_event_listener(ev::keydown, move |event| {
        if event.key() == "Escape" && app.panel_drag.with_untracked(Option::is_some) {
            PENDING.set(None);
            app.panel_drag.set(None);
            LAST_DROP_MS.set(now_ms());
        }
    });
    let lost = window_event_listener(ev::blur, move |_| {
        PENDING.set(None);
        if app.panel_drag.with_untracked(Option::is_some) {
            app.panel_drag.set(None);
        }
    });
    on_cleanup(move || {
        moved.remove();
        released.remove();
        cancelled.remove();
        lost.remove();
    });
}

/// The chip that follows the pointer while a panel is dragged.
#[component]
pub fn Ghost() -> impl IntoView {
    let app = use_app();
    view! {
        {move || {
            app.panel_drag
                .get()
                .map(|drag| {
                    view! {
                        <div class="drag-ghost" style=format!("left:{:.0}px;top:{:.0}px", drag.x, drag.y)>
                            <span class="icon icon-fill" aria-hidden="true">{drag.panel.icon()}</span>
                            <span>{drag.panel.title()}</span>
                        </div>
                    }
                })
        }}
    }
}

/// The three highlighted regions shown while dragging.
#[component]
pub fn DropZones() -> impl IntoView {
    let app = use_app();
    let dragging = Memo::new(move |_| app.panel_drag.with(Option::is_some));
    let hovered = Memo::new(move |_| {
        app.panel_drag
            .with(|drag| drag.and_then(|drag| drag.target).map(|(side, _)| side))
    });
    view! {
        <Show when=move || dragging.get()>
            {move || {
                let Some(g) = geometry(app) else { return ().into_any() };
                let zone = |side: DockSide, style: String, label: &'static str| {
                    view! {
                        <div
                            class="drop-zone grid place-items-center"
                            style=style
                            data-hover=move || (hovered.get() == Some(side)).then_some("")
                        >
                            <span class="rounded-full bg-primary px-3 py-1 text-xs font-[640] text-on-primary shadow-2">
                                {label}
                            </span>
                        </div>
                    }
                };
                view! {
                    {zone(
                        DockSide::Left,
                        format!("left:4px;top:0;bottom:4px;width:{:.0}px", g.left_zone - 8.0),
                        "Left side",
                    )}
                    {zone(
                        DockSide::Right,
                        format!("right:4px;top:0;bottom:4px;width:{:.0}px", g.right_zone - 8.0),
                        "Right side",
                    )}
                    {zone(
                        DockSide::Bottom,
                        format!(
                            "left:{:.0}px;right:{:.0}px;bottom:4px;height:{:.0}px",
                            g.left_zone + 4.0,
                            g.right_zone + 4.0,
                            g.bottom_zone - 8.0,
                        ),
                        "Bottom",
                    )}
                }
                    .into_any()
            }}
        </Show>
    }
}
