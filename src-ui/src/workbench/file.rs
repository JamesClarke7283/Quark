// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! What a file tab shows.

use leptos::prelude::*;
use quark_ui_kit::prelude::*;

/// The view for a file tab.
#[component]
pub fn FileView(tab: TabId, path: String) -> impl IntoView {
    let _ = tab;
    let text = LocalResource::new({
        let path = path.clone();
        move || {
            let path = path.clone();
            async move { api::fs_read_text(&path).await }
        }
    });
    view! {
        <div class="min-h-0 flex-1 overflow-auto">
            {move || match text.get() {
                None => view! { <div class="grid h-full place-items-center"><Quarks color=true class="size-6" /></div> }.into_any(),
                Some(Ok(file)) => view! { <pre class="code selectable px-4 py-2">{file.text}</pre> }.into_any(),
                Some(Err(error)) => {
                    view! { <EmptyState icon="error" title="This file could not be opened" hint=error.message /> }.into_any()
                }
            }}
        </div>
    }
}
