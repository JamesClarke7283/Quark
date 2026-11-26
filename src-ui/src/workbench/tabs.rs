// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! The strip of editor tabs.

use leptos::prelude::*;
use quark_ui_kit::{
    prelude::*,
    ui::{
        button::ButtonKind,
        dialog::{DialogButton, DialogState},
    },
    util::relative_path,
};
use wasm_bindgen::JsCast;

/// Close a tab, asking first when it has unsaved changes.
pub fn request_close(app: App, id: TabId) {
    let Some(tab) = app
        .tabs
        .with_untracked(|tabs| tabs.iter().find(|tab| tab.id == id).cloned())
    else {
        return;
    };
    if !tab.dirty {
        app.close_tab(id);
        return;
    }
    let title = tab.title();
    let path = tab.path().map(str::to_owned);
    app.dialog.set(Some(DialogState {
        icon: "",
        title: format!("Save changes to {title}?"),
        message: "Your changes will be lost if you close without saving.".to_owned(),
        input: None,
        buttons: vec![
            DialogButton::new("Close without saving", ButtonKind::Text, move |_| {
                app.close_tab(id)
            }),
            DialogButton::cancel(),
            DialogButton::new("Save and close", ButtonKind::Filled, move |_| {
                let Some(path) = path.clone() else {
                    return app.close_tab(id);
                };
                let done = Callback::new(move |saved: bool| {
                    if saved {
                        app.close_tab(id);
                    }
                });
                app.hooks().save.run((path, done));
            })
            .primary(),
        ],
    }));
}

fn tab_menu(app: App, tab: &Tab) -> Vec<MenuItem> {
    let id = tab.id;
    let pinned = tab.pinned;
    let mut items = vec![
        MenuItem::action("Close", move || request_close(app, id)).keys(app.key_label("tab.close")),
        MenuItem::action("Close other tabs", move || {
            let others: Vec<TabId> = app.tabs.with_untracked(|tabs| {
                tabs.iter()
                    .filter(|tab| tab.id != id && !tab.dirty && !tab.pinned)
                    .map(|tab| tab.id)
                    .collect()
            });
            if !others.is_empty() {
                app.active_tab.set(Some(id));
                for other in others {
                    app.close_tab(other);
                }
            }
        }),
        MenuItem::command(app, "tab.closeAll"),
        MenuItem::Separator,
        MenuItem::action(if pinned { "Unpin tab" } else { "Pin tab" }, move || {
            app.tabs.update(|tabs| {
                if let Some(tab) = tabs.iter_mut().find(|tab| tab.id == id) {
                    tab.pinned = !tab.pinned;
                    tab.preview = false;
                }
            });
        })
        .icon(if pinned { "keep_off" } else { "keep" }),
    ];
    if let Some(path) = tab.path().map(str::to_owned) {
        let root = app
            .workspace
            .with_untracked(|workspace| workspace.as_ref().map(|w| w.root.clone()));
        let copy = |text: String| {
            move || {
                let text = text.clone();
                spawn(async move {
                    _ = api::clipboard_write(&text).await;
                });
            }
        };
        items.push(MenuItem::Separator);
        items.push(MenuItem::action("Copy path", copy(path.clone())).icon("content_copy"));
        if let Some(root) = root {
            items.push(MenuItem::action(
                "Copy relative path",
                copy(relative_path(&root, &path).to_owned()),
            ));
        }
        let reveal = path.clone();
        items.push(
            MenuItem::action("Show in file manager", move || {
                let path = reveal.clone();
                spawn(async move {
                    if let Err(error) = api::reveal_in_file_manager(&path).await {
                        app.error("Could not show the file", &error);
                    }
                });
            })
            .icon("open_in_new"),
        );
    }
    items
}

#[component]
pub fn TabStrip() -> impl IntoView {
    let app = use_app();

    // Keep the active tab in view.
    Effect::new(move |_| {
        let Some(id) = app.active_tab.get() else {
            return;
        };
        _ = request_animation_frame(move || {
            let selector = format!("[data-tab='{id}']");
            if let Ok(Some(element)) = document().query_selector(&selector) {
                let options = web_sys::ScrollIntoViewOptions::new();
                options.set_block(web_sys::ScrollLogicalPosition::Nearest);
                options.set_inline(web_sys::ScrollLogicalPosition::Nearest);
                element.scroll_into_view_with_scroll_into_view_options(&options);
            }
        });
    });

    view! {
        <div
            class="flex h-full min-w-0 flex-1 items-center gap-0.5 overflow-x-auto [scrollbar-width:none]"
            role="tablist"
            on:wheel=move |event| {
                // A vertical wheel scrolls the strip sideways.
                if event.delta_x() == 0.0
                    && let Some(strip) = event
                        .current_target()
                        .and_then(|target| target.dyn_into::<web_sys::Element>().ok())
                    {
                        strip.set_scroll_left(strip.scroll_left() + event.delta_y() as i32);
                    }
            }
            on:dblclick=move |event| {
                // Double click on the empty part of the strip: new file.
                if event.target() == event.current_target() {
                    app.exec("file.new");
                }
            }
        >
            <For each=move || app.tabs.get() key=|tab| (tab.id, tab.kind.clone(), tab.preview, tab.pinned) let:tab>
                <TabButton tab=tab />
            </For>
        </div>
    }
}

#[component]
fn TabButton(tab: Tab) -> impl IntoView {
    let app = use_app();
    let id = tab.id;
    let selected = Memo::new(move |_| app.active_tab.get() == Some(id));
    let dirty = Memo::new(move |_| {
        app.tabs
            .with(|tabs| tabs.iter().any(|tab| tab.id == id && tab.dirty))
    });
    let title = tab.title();
    let tip = tab
        .path()
        .map(str::to_owned)
        .unwrap_or_else(|| title.clone());
    let badge = match &tab.kind {
        TabKind::Welcome => view! { <span class="icon text-[1.0625rem] text-primary" aria-hidden="true">"home"</span> }.into_any(),
        TabKind::File { path } => view! { <FileBadge path=path.clone() /> }.into_any(),
        TabKind::Diff { .. } | TabKind::CommitDiff { .. } => {
            view! { <span class="icon text-[1.0625rem] text-tertiary" aria-hidden="true">"difference"</span> }.into_any()
        }
    };
    let menu_tab = tab.clone();
    view! {
        <div
            class="group/tab relative flex h-8 max-w-56 flex-none cursor-pointer items-center gap-1.5 rounded-[0.625rem] pl-2 pr-1 text-sm text-on-surface-variant transition-colors duration-150 aria-selected:bg-surface-container-high aria-selected:font-[620] aria-selected:text-on-surface"
            role="tab"
            tabindex="0"
            aria-selected=move || if selected.get() { "true" } else { "false" }
            data-tab=id
            data-tip=tip
            on:click=move |_| app.active_tab.set(Some(id))
            on:dblclick=move |_| {
                // Double click keeps a preview tab open.
                app.tabs.update(|tabs| {
                    if let Some(tab) = tabs.iter_mut().find(|tab| tab.id == id) {
                        tab.preview = false;
                    }
                });
            }
            on:auxclick=move |event| {
                if event.button() == 1 {
                    event.prevent_default();
                    request_close(app, id);
                }
            }
            on:contextmenu=move |event| context_menu(app, &event, tab_menu(app, &menu_tab))
            on:keydown=move |event| {
                if event.key() == "Enter" || event.key() == " " {
                    event.prevent_default();
                    app.active_tab.set(Some(id));
                }
            }
        >
            <span class="state absolute inset-0 rounded-[0.625rem]"></span>
            {badge}
            <span class="min-w-0 truncate" class:italic=tab.preview>{title}</span>
            {tab.pinned.then(|| view! { <span class="icon text-[0.875rem] text-on-surface-variant" aria-hidden="true">"keep"</span> })}
            <button
                type="button"
                class="icon-btn icon-btn-sm relative size-5 flex-none"
                aria-label="Close tab"
                on:click=move |event| {
                    event.stop_propagation();
                    request_close(app, id);
                }
            >
                // A dot while there are unsaved changes; the cross on hover.
                <span
                    class="absolute size-2 rounded-full bg-primary transition-opacity group-hover/tab:opacity-0"
                    class:opacity-0=move || !dirty.get()
                ></span>
                <span
                    class="icon text-[0.9375rem] transition-opacity group-hover/tab:opacity-100"
                    class:opacity-0=move || dirty.get() || !selected.get()
                    aria-hidden="true"
                >
                    "close"
                </span>
            </button>
            // The active tab's indicator.
            <span
                class="pointer-events-none absolute inset-x-3 bottom-0 h-[3px] rounded-t-full bg-primary transition-[opacity,transform] duration-200"
                style:opacity=move || if selected.get() { "1" } else { "0" }
                style:transform=move || if selected.get() { "scaleX(1)" } else { "scaleX(0.3)" }
            ></span>
        </div>
    }
}
