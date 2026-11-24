// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! Tooltips, by delegation.
//!
//! Any element can have a tooltip by carrying attributes:
//!
//! - `data-tip="Explorer"` — the text;
//! - `data-tip-keys="Ctrl+Shift+E"` — an optional shortcut shown after it;
//! - `data-tip-side="right"` — where it appears (`bottom` by default).
//!
//! One set of window listeners serves the whole interface, so components do
//! not need per-element handlers.

use std::{cell::Cell, rc::Rc, time::Duration};

use leptos::{ev, prelude::*};

use crate::util::{event_closest, now_ms, viewport};

#[derive(Debug, Clone, PartialEq)]
struct Tip {
    text: String,
    keys: Option<String>,
    style: String,
}

const SHOW_DELAY: Duration = Duration::from_millis(480);
/// After a tooltip was visible, the next one appears without delay for this long.
const WARM_MS: f64 = 400.0;

fn place(anchor: &web_sys::Element) -> String {
    let rect = anchor.get_bounding_client_rect();
    let (vw, vh) = viewport();
    let side = anchor.get_attribute("data-tip-side").unwrap_or_default();
    let gap = 6.0;
    match side.as_str() {
        "right" => format!(
            "left:{:.0}px;top:{:.0}px;transform:translateY(-50%)",
            rect.right() + gap,
            (rect.top() + rect.height() / 2.0).clamp(14.0, vh - 14.0)
        ),
        "left" => format!(
            "right:{:.0}px;top:{:.0}px;transform:translateY(-50%)",
            vw - rect.left() + gap,
            (rect.top() + rect.height() / 2.0).clamp(14.0, vh - 14.0)
        ),
        "top" => format!(
            "left:{:.0}px;bottom:{:.0}px;transform:translateX(-50%)",
            (rect.left() + rect.width() / 2.0).clamp(70.0, vw - 70.0),
            vh - rect.top() + gap
        ),
        _ => {
            // Below, unless that would leave the window.
            let center = (rect.left() + rect.width() / 2.0).clamp(70.0, vw - 70.0);
            if rect.bottom() + 36.0 > vh {
                format!(
                    "left:{center:.0}px;bottom:{:.0}px;transform:translateX(-50%)",
                    vh - rect.top() + gap
                )
            } else {
                format!(
                    "left:{center:.0}px;top:{:.0}px;transform:translateX(-50%)",
                    rect.bottom() + gap
                )
            }
        }
    }
}

/// Renders the tooltip and installs the listeners. Mount once, at the root.
#[component]
pub fn TooltipHost() -> impl IntoView {
    let tip = RwSignal::new(None::<Tip>);
    // The element the pointer is over, to notice when it changes.
    let anchor: Rc<Cell<Option<web_sys::Element>>> = Rc::new(Cell::new(None));
    let generation = Rc::new(Cell::new(0u32));
    let last_visible = Rc::new(Cell::new(f64::NEG_INFINITY));

    let hide = {
        let (anchor, generation, last_visible) =
            (anchor.clone(), generation.clone(), last_visible.clone());
        move || {
            anchor.set(None);
            generation.set(generation.get().wrapping_add(1));
            if tip.with_untracked(Option::is_some) {
                last_visible.set(now_ms());
                tip.set(None);
            }
        }
    };

    let over = window_event_listener(ev::pointerover, {
        let (anchor, generation, last_visible, hide) = (
            anchor.clone(),
            generation.clone(),
            last_visible.clone(),
            hide.clone(),
        );
        move |event| {
            if event.pointer_type() == "touch" {
                return;
            }
            let Some(element) = event_closest(&event, "[data-tip]") else {
                hide();
                return;
            };
            let current = anchor.take();
            let same = current.as_ref() == Some(&element);
            anchor.set(Some(element.clone()));
            if same {
                return;
            }
            let text = element.get_attribute("data-tip").unwrap_or_default();
            if text.is_empty() {
                hide();
                return;
            }
            let ticket = generation.get().wrapping_add(1);
            generation.set(ticket);
            let show = {
                let generation = generation.clone();
                move || {
                    if generation.get() != ticket || !element.is_connected() {
                        return;
                    }
                    // Read the attributes late: they may have changed while waiting.
                    let text = element.get_attribute("data-tip").unwrap_or_default();
                    if text.is_empty() {
                        return;
                    }
                    let keys = element
                        .get_attribute("data-tip-keys")
                        .filter(|keys| !keys.is_empty());
                    tip.set(Some(Tip {
                        text,
                        keys,
                        style: place(&element),
                    }));
                }
            };
            if tip.with_untracked(Option::is_some) || now_ms() - last_visible.get() < WARM_MS {
                show();
            } else {
                tip.set(None);
                _ = set_timeout(show, SHOW_DELAY);
            }
        }
    });
    let down = window_event_listener(ev::pointerdown, {
        let hide = hide.clone();
        move |_| hide()
    });
    let key = window_event_listener(ev::keydown, {
        let hide = hide.clone();
        move |_| hide()
    });
    let wheel = window_event_listener(ev::wheel, {
        let hide = hide.clone();
        move |_| hide()
    });
    let leave = window_event_listener(ev::blur, move |_| hide());
    on_cleanup(move || {
        over.remove();
        down.remove();
        key.remove();
        wheel.remove();
        leave.remove();
    });

    view! {
        {move || {
            tip.get()
                .map(|tip| {
                    view! {
                        <div class="tooltip" role="tooltip" style=tip.style>
                            <span>{tip.text}</span>
                            {tip.keys.map(|keys| view! { <kbd>{keys}</kbd> })}
                        </div>
                    }
                })
        }}
    }
}
