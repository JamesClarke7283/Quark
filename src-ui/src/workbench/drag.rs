// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! Dragging tabs: to another place among their neighbours, or to the other
//! editor group.
//!
//! A drag starts on a tab ([`begin`]). Once the pointer has moved a few
//! pixels a chip follows it; over a strip of tabs a mark shows where the
//! tab would go, and over the editors the side it would move to lights up.
//! With one group, its right half stands for the second group that the
//! drop makes. Escape cancels.
//!
//! Like the panels (`shell::dnd`), this uses pointer events rather than
//! HTML drag and drop, which webviews implement inconsistently.

use leptos::{ev, prelude::*};
use quark_ui_kit::{prelude::*, util::now_ms};
use wasm_bindgen::JsCast;

/// Distance in pixels the pointer must travel before a press becomes a drag.
const THRESHOLD: f64 = 6.0;

/// Where a dragged tab would land.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Landing {
    /// Among the tabs of a group: in front of `before`, or after the last.
    /// The rest places the mark that shows where.
    Strip {
        group: u8,
        before: Option<TabId>,
        x: f64,
        top: f64,
        height: f64,
    },
    /// In an editor group, after its last tab. The rectangle is the part of
    /// the window that lights up.
    Group {
        group: u8,
        left: f64,
        top: f64,
        width: f64,
        height: f64,
    },
}

/// A tab on its way.
#[derive(Debug, Clone, PartialEq)]
pub struct TabDrag {
    pub tab: TabId,
    pub title: String,
    /// Pointer position in viewport pixels.
    pub x: f64,
    pub y: f64,
    pub landing: Option<Landing>,
}

#[derive(Clone)]
struct Pending {
    tab: TabId,
    title: String,
    start_x: f64,
    start_y: f64,
}

thread_local! {
    static PENDING: std::cell::RefCell<Option<Pending>> = const { std::cell::RefCell::new(None) };
    static LAST_DROP_MS: std::cell::Cell<f64> = const { std::cell::Cell::new(f64::NEG_INFINITY) };
}

/// Call from `pointerdown` on a tab.
pub fn begin(tab: TabId, title: String, event: &web_sys::PointerEvent) {
    if event.button() != 0 {
        return;
    }
    PENDING.set(Some(Pending {
        tab,
        title,
        start_x: f64::from(event.client_x()),
        start_y: f64::from(event.client_y()),
    }));
}

/// Whether a drag ended a moment ago, so the click that follows the release
/// should be ignored.
pub fn just_dropped() -> bool {
    now_ms() - LAST_DROP_MS.get() < 250.0
}

fn elements(parent: &web_sys::Element, selector: &str) -> Vec<web_sys::Element> {
    let Ok(list) = parent.query_selector_all(selector) else {
        return Vec::new();
    };
    (0..list.length())
        .filter_map(|index| list.item(index))
        .filter_map(|node| node.dyn_into::<web_sys::Element>().ok())
        .collect()
}

/// The place among the tabs of `strip` that the pointer indicates.
fn strip_landing(strip: &web_sys::Element, group: u8, x: f64, dragged: TabId) -> Landing {
    let band = strip.get_bounding_client_rect();
    let mut before = None;
    // Where the mark goes when the tab would be the last: after the others.
    let mut mark = band.left() + 2.0;
    for tab in elements(strip, "[data-tab]") {
        let Some(id) = tab
            .get_attribute("data-tab")
            .and_then(|id| id.parse::<TabId>().ok())
        else {
            continue;
        };
        if id == dragged {
            continue;
        }
        let rect = tab.get_bounding_client_rect();
        if x < rect.left() + rect.width() / 2.0 {
            before = Some(id);
            mark = rect.left() - 2.0;
            break;
        }
        mark = rect.right() + 1.0;
    }
    Landing::Strip {
        group,
        before,
        x: mark.clamp(band.left(), band.right()),
        top: band.top() + 6.0,
        height: (band.height() - 12.0).max(8.0),
    }
}

/// Where a tab released at this point would go.
fn landing_at(app: App, x: f64, y: f64, dragged: TabId) -> Option<Landing> {
    let area = document()
        .query_selector("[data-editor-area]")
        .ok()
        .flatten()?;
    let tabs = app.tab_set();
    let own = tabs.group_of(dragged)?;
    for element in elements(&area, "[data-editor-group]") {
        let rect = element.get_bounding_client_rect();
        if x < rect.left() || x > rect.right() || y < rect.top() || y > rect.bottom() {
            continue;
        }
        let group = element
            .get_attribute("data-editor-group")
            .and_then(|group| group.parse::<u8>().ok())?;
        // Over the tabs: a place among them.
        if let Some(strip) = element.query_selector("[data-tab-strip]").ok().flatten()
            && y <= strip.get_bounding_client_rect().bottom() + 4.0
        {
            return Some(strip_landing(&strip, group, x, dragged));
        }
        let zone = |group: u8, left: f64, width: f64| Landing::Group {
            group,
            left,
            top: rect.top(),
            width,
            height: rect.height(),
        };
        // Over what a group shows: to that group, when it is the other one.
        if tabs.is_split() {
            return (own != group).then(|| zone(group, rect.left(), rect.width()));
        }
        // With one group, its right half is where a second one would be —
        // for a tab that leaves others behind.
        let half = rect.width() / 2.0;
        return (tabs.can_move_across(dragged) && x > rect.left() + half)
            .then(|| zone(1, rect.left() + half, half));
    }
    None
}

/// The drag in progress, for whoever draws it.
#[derive(Clone, Copy)]
pub struct TabDragging(pub RwSignal<Option<TabDrag>>);

/// Install the window listeners that drive a drag. Called once by the
/// editor area.
pub fn install(app: App) -> TabDragging {
    let drag = RwSignal::new(None::<TabDrag>);
    let moved = window_event_listener(ev::pointermove, move |event| {
        let Some(pending) = PENDING.with_borrow(Clone::clone) else {
            return;
        };
        let (x, y) = (f64::from(event.client_x()), f64::from(event.client_y()));
        let dragging = drag.with_untracked(Option::is_some);
        if !dragging && (x - pending.start_x).hypot(y - pending.start_y) < THRESHOLD {
            return;
        }
        event.prevent_default();
        drag.set(Some(TabDrag {
            tab: pending.tab,
            title: pending.title,
            x,
            y,
            landing: landing_at(app, x, y, pending.tab),
        }));
    });
    let released = window_event_listener(ev::pointerup, move |_| {
        if PENDING.take().is_none() {
            return;
        }
        let Some(dropped) = drag.get_untracked() else {
            return;
        };
        drag.set(None);
        LAST_DROP_MS.set(now_ms());
        match dropped.landing {
            Some(Landing::Strip { group, before, .. }) => app.move_tab(dropped.tab, group, before),
            Some(Landing::Group { group, .. }) => app.move_tab(dropped.tab, group, None),
            None => {}
        }
    });
    let cancelled = window_event_listener(ev::keydown, move |event| {
        if event.key() == "Escape" && drag.with_untracked(Option::is_some) {
            PENDING.set(None);
            drag.set(None);
            LAST_DROP_MS.set(now_ms());
        }
    });
    let lost = window_event_listener(ev::blur, move |_| {
        PENDING.set(None);
        if drag.with_untracked(Option::is_some) {
            drag.set(None);
        }
    });
    on_cleanup(move || {
        moved.remove();
        released.remove();
        cancelled.remove();
        lost.remove();
    });
    TabDragging(drag)
}

/// The chip that follows the pointer while a tab is dragged, and the mark
/// or the lit side that shows where the tab would go.
#[component]
pub fn DragLayer(drag: TabDragging) -> impl IntoView {
    view! {
        {move || {
            drag.0
                .get()
                .map(|drag| {
                    let landing = match drag.landing {
                        Some(Landing::Strip { x, top, height, .. }) => {
                            view! {
                                <div
                                    class="tab-drop-mark"
                                    style=format!("left:{x:.0}px;top:{top:.0}px;height:{height:.0}px")
                                ></div>
                            }
                                .into_any()
                        }
                        Some(Landing::Group { left, top, width, height, .. }) => {
                            view! {
                                <div
                                    class="drop-zone grid place-items-center"
                                    data-hover=""
                                    data-tab-drop=""
                                    style=format!(
                                        "position:fixed;left:{:.0}px;top:{:.0}px;width:{:.0}px;height:{:.0}px",
                                        left + 4.0,
                                        top + 4.0,
                                        (width - 8.0).max(0.0),
                                        (height - 8.0).max(0.0),
                                    )
                                >
                                    <span class="rounded-full bg-primary px-3 py-1 text-xs font-[640] text-on-primary shadow-2">
                                        "Move here"
                                    </span>
                                </div>
                            }
                                .into_any()
                        }
                        None => ().into_any(),
                    };
                    view! {
                        {landing}
                        <div class="drag-ghost" style=format!("left:{:.0}px;top:{:.0}px", drag.x, drag.y)>
                            <span class="icon" aria-hidden="true">"drag_indicator"</span>
                            <span class="max-w-56 truncate">{drag.title}</span>
                        </div>
                    }
                })
        }}
    }
}
