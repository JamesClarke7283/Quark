// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! The live preview of a Markdown file.

use leptos::{html, prelude::*};
use quark_ui_kit::{
    prelude::*,
    util::{event_closest, join_path, parent_dir, sleep},
};
use wasm_bindgen::JsCast;

use super::docs::DocHandle;
use crate::markdown;

/// Scroll to a heading `#anchor` inside `container` (or the document).
fn scroll_to_anchor(container: Option<&web_sys::Element>, fragment: &str) {
    let target = fragment.trim_start_matches('#');
    if target.is_empty() {
        return;
    }
    let found = container
        .and_then(|root| root.query_selector_all("[id]").ok())
        .and_then(|list| {
            (0..list.length()).find_map(|index| {
                let el = list.item(index)?.dyn_into::<web_sys::Element>().ok()?;
                let id = el.id();
                (id == target || id.eq_ignore_ascii_case(target)).then_some(el)
            })
        })
        .or_else(|| document().get_element_by_id(target));
    if let Some(element) = found {
        let options = web_sys::ScrollIntoViewOptions::new();
        options.set_behavior(web_sys::ScrollBehavior::Smooth);
        options.set_block(web_sys::ScrollLogicalPosition::Start);
        element.scroll_into_view_with_scroll_into_view_options(&options);
    }
}

/// Follow a link clicked in rendered Markdown: web addresses open in the
/// system browser, `#anchors` scroll to the matching heading, and relative
/// paths open in the editor.
pub fn follow_link(app: App, base_dir: &str, event: &web_sys::MouseEvent) {
    let Some(anchor) = event_closest(event, "a[href]") else {
        return;
    };
    event.prevent_default();
    let Some(target) = anchor.get_attribute("href") else {
        return;
    };
    if target.starts_with('#') {
        let scope = event
            .current_target()
            .and_then(|node| node.dyn_into::<web_sys::Element>().ok());
        scroll_to_anchor(scope.as_ref(), &target);
        return;
    }
    if target.contains("://") || target.starts_with("mailto:") {
        spawn(async move {
            if let Err(error) = api::open_external(&target).await {
                log::warn!("{error}");
            }
        });
    } else {
        let path = target.split('#').next().unwrap_or(&target);
        app.open_file(join_path(base_dir, path), None);
    }
}

/// Fill in images whose source is a local path.
pub fn load_local_images(container: &web_sys::Element, base_dir: &str) {
    let Ok(images) = container.query_selector_all("img[data-src]") else {
        return;
    };
    for index in 0..images.length() {
        let Some(image) = images
            .item(index)
            .and_then(|node| wasm_bindgen::JsCast::dyn_into::<web_sys::Element>(node).ok())
        else {
            continue;
        };
        let Some(source) = image.get_attribute("data-src") else {
            continue;
        };
        _ = image.remove_attribute("data-src");
        let path = if source.starts_with('/') {
            source
        } else {
            join_path(base_dir, &source)
        };
        spawn(async move {
            if let Ok(file) = api::fs_read_bytes(&path).await {
                _ = image.set_attribute(
                    "src",
                    &format!("data:{};base64,{}", file.meta.mime, file.base64),
                );
            }
        });
    }
}

#[component]
pub fn MarkdownPreview(
    path: String,
    handle: DocHandle,
    #[prop(into)] split: Signal<bool>,
) -> impl IntoView {
    let app = use_app();
    let container = NodeRef::<html::Div>::new();
    let base_dir = StoredValue::new(parent_dir(&path).unwrap_or_default().to_owned());
    let rendered = RwSignal::new(String::new());

    // Re-render a moment after typing stops.
    Effect::new(move |_| {
        let stamp = handle.text_rev.get();
        let first = rendered.with_untracked(String::is_empty);
        spawn(async move {
            if !first {
                sleep(120).await;
                if handle.text_rev.try_get_untracked() != Some(stamp) {
                    return;
                }
            }
            if let Some(text) = handle.with(|doc| doc.editor.text()) {
                rendered.try_set(markdown::render(&text));
            }
        });
    });
    Effect::new(move |_| {
        rendered.track();
        if let Some(element) = container.get() {
            load_local_images(&element, &base_dir.get_value());
        }
    });

    view! {
        <div
            class="min-h-0 min-w-0 flex-1 overflow-y-auto font-sans"
            class=(["border-l", "border-hairline"], move || split.get())
        >
            <div
                node_ref=container
                class="prose mx-auto max-w-[52rem] px-10 py-8"
                inner_html=move || rendered.get()
                on:click=move |event| follow_link(app, &base_dir.get_value(), &event)
            ></div>
        </div>
    }
}
