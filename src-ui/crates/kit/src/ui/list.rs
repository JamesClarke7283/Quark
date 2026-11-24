// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! A windowed list: only the rows in view exist in the document, so trees
//! and result lists with tens of thousands of rows stay fast.

use leptos::{html, prelude::*};

use crate::{state::use_app, util::use_element_size};

/// A vertically scrolling list of `count` rows of equal height.
///
/// `render(index)` builds one row. Rows are created as they scroll into view
/// and dropped when they leave; when the data behind the indices changes,
/// change `version` so the visible rows are rebuilt.
#[component]
pub fn VirtualList<F, V>(
    #[prop(into)] count: Signal<usize>,
    /// Row height in rem (follows the zoom setting).
    #[prop(default = 1.75)]
    row_rem: f64,
    #[prop(optional, into)] version: Signal<u64>,
    render: F,
    /// Scroll this row into view whenever the signal changes to `Some`.
    #[prop(optional, into)]
    reveal: Signal<Option<usize>>,
    #[prop(optional, into)] class: String,
    /// Padding inside the scroll area, in rem (top and bottom).
    #[prop(default = 0.25)]
    pad_rem: f64,
    #[prop(optional)] node_ref: NodeRef<html::Div>,
) -> impl IntoView
where
    F: Fn(usize) -> V + Send + Sync + 'static,
    V: IntoView + 'static,
{
    let app = use_app();
    let render = StoredValue::new(render);
    let scroll_top = RwSignal::new(0.0_f64);
    let (_, height) = use_element_size(node_ref);
    let rem = Memo::new(move |_| {
        16.0 * f64::from(
            app.settings
                .with(|settings| settings.theme.zoom.clamp(0.7, 1.6)),
        )
    });
    let row_px = move || row_rem * rem.get();

    let range = Memo::new(move |_| {
        let row = row_px().max(1.0);
        let total = count.get();
        let top = (scroll_top.get() - pad_rem * rem.get()).max(0.0);
        let first = (top / row).floor() as usize;
        let visible = (height.get().max(row) / row).ceil() as usize + 1;
        let start = first.saturating_sub(4).min(total);
        let end = (first + visible + 4).min(total);
        (start, end)
    });

    Effect::new(move |_| {
        let Some(index) = reveal.get() else { return };
        let Some(element) = node_ref.get_untracked() else {
            return;
        };
        let row = row_px();
        let top = pad_rem * rem.get_untracked() + index as f64 * row;
        let view_top = f64::from(element.scroll_top());
        let view_height = f64::from(element.client_height());
        if top < view_top {
            element.set_scroll_top(top as i32);
        } else if top + row > view_top + view_height {
            element.set_scroll_top((top + row - view_height).ceil() as i32);
        }
    });

    view! {
        <div
            node_ref=node_ref
            class=format!("min-h-0 flex-1 overflow-y-auto overflow-x-hidden {class}")
            on:scroll=move |event| {
                if let Some(element) = crate::util::event_element(&event) {
                    scroll_top.set(f64::from(element.scroll_top()));
                }
            }
        >
            <div
                class="relative"
                style:height=move || format!("{}rem", count.get() as f64 * row_rem + 2.0 * pad_rem)
            >
                <For
                    each=move || {
                        let version = version.get();
                        let (start, end) = range.get();
                        (start..end).map(move |index| (index, version))
                    }
                    key=|key| *key
                    children=move |(index, _)| {
                        view! {
                            <div
                                class="absolute inset-x-0"
                                style:top=format!("{}rem", index as f64 * row_rem + pad_rem)
                                style:height=format!("{row_rem}rem")
                            >
                                {render.with_value(|render| render(index))}
                            </div>
                        }
                    }
                />
            </div>
        </div>
    }
}
