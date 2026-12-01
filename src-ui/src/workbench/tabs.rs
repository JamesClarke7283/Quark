// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! The strip of editor tabs.

use leptos::{html, prelude::*};
use quark_ui_kit::{
    prelude::*,
    ui::{
        button::ButtonKind,
        dialog::{DialogButton, DialogState},
    },
    util::{relative_path, use_element_size},
};
use wasm_bindgen::JsCast;

/// Close a tab the way the user closes one: the editor that shows next
/// takes the keyboard, unless the user is typing somewhere else.
fn close_now(app: App, id: TabId) {
    let was_active = app.active_tab.get_untracked() == Some(id);
    let typing_elsewhere =
        !app.editor_focused.get_untracked() && quark_ui_kit::util::focus_in_text_input();
    app.close_tab(id);
    if was_active && !typing_elsewhere {
        app.focus_active_editor();
    }
}

/// Close a tab, asking first when it has unsaved changes.
pub fn request_close(app: App, id: TabId) {
    let Some(tab) = app
        .tabs
        .with_untracked(|tabs| tabs.iter().find(|tab| tab.id == id).cloned())
    else {
        return;
    };
    if !tab.dirty {
        close_now(app, id);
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
                close_now(app, id)
            }),
            DialogButton::cancel(),
            DialogButton::new("Save and close", ButtonKind::Filled, move |_| {
                let Some(path) = path.clone() else {
                    return close_now(app, id);
                };
                let done = Callback::new(move |saved: bool| {
                    if saved {
                        close_now(app, id);
                    }
                });
                app.hooks().save.run((path, done));
            })
            .primary(),
        ],
    }));
}

/// Close the tabs that share a group with `id`, except those with unsaved
/// changes and the pinned ones.
pub fn close_others(app: App, id: TabId) {
    let others: Vec<TabId> = app.tabs.with_untracked(|tabs| {
        let group = tabs.iter().find(|tab| tab.id == id).map(|tab| tab.group);
        tabs.iter()
            .filter(|tab| tab.id != id && Some(tab.group) == group && !tab.dirty && !tab.pinned)
            .map(|tab| tab.id)
            .collect()
    });
    if !others.is_empty() {
        app.focus_tab(id);
        for other in others {
            app.close_tab(other);
        }
    }
}

/// Move a tab to the other editor group, saying why when that cannot be.
pub fn move_across(app: App, id: TabId) {
    if !app.move_tab_across(id) {
        app.info("Open a second file first: one tab has nothing to be beside.");
    }
}

fn tab_menu(app: App, tab: &Tab) -> Vec<MenuItem> {
    let id = tab.id;
    let pinned = tab.pinned;
    let across = if !app.is_split() {
        "Move to a second group"
    } else if tab.group == 0 {
        "Move to the right group"
    } else {
        "Move to the left group"
    };
    let mut items = vec![
        MenuItem::action("Close", move || request_close(app, id)).keys(app.key_label("tab.close")),
        MenuItem::action("Close other tabs", move || close_others(app, id)),
        MenuItem::command(app, "tab.closeAll"),
        MenuItem::Separator,
        MenuItem::action(across, move || move_across(app, id))
            .icon("splitscreen_right")
            .keys(app.key_label("tab.moveAcross")),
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

/// The tabs of one editor group.
#[component]
pub fn TabStrip(group: u8) -> impl IntoView {
    let app = use_app();
    let shown = Memo::new(move |_| app.group_tab(group));
    let tabs = Memo::new(move |_| {
        app.tabs.with(|tabs| {
            tabs.iter()
                .filter(|tab| tab.group == group)
                .cloned()
                .collect::<Vec<_>>()
        })
    });

    // Keep the tab that shows in view.
    let strip = NodeRef::<html::Div>::new();
    let (width, _) = use_element_size(strip);
    Effect::new(move |_| {
        let Some(id) = shown.get() else {
            return;
        };
        // A tab that has just been moved here is not in the strip yet.
        tabs.track();
        // A strip that got narrower (a panel opened beside the editor, the
        // window shrank) may have pushed it out of sight.
        width.track();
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
            node_ref=strip
            class="flex h-full min-w-0 flex-1 items-center gap-0.5 overflow-x-auto [scrollbar-width:none]"
            role="tablist"
            data-tab-strip=group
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
                // Double click on the empty part of the strip: new file,
                // in this group.
                if event.target() == event.current_target() {
                    app.focus_group(group);
                    app.exec("file.new");
                }
            }
        >
            <For each=move || tabs.get() key=|tab| (tab.id, tab.kind.clone(), tab.preview, tab.pinned) let:tab>
                <TabButton tab=tab />
            </For>
        </div>
    }
}

#[component]
fn TabButton(tab: Tab) -> impl IntoView {
    let app = use_app();
    let id = tab.id;
    let group = tab.group;
    // Shown by its group; and the one the user works in.
    let selected = Memo::new(move |_| app.group_tab(group) == Some(id));
    let current = Memo::new(move |_| app.active_tab.get() == Some(id));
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
    let drag_title = title.clone();
    view! {
        <div
            class="group/tab relative flex h-8 max-w-56 flex-none cursor-pointer items-center gap-1.5 rounded-[0.625rem] pl-2 pr-1 text-sm text-on-surface-variant transition-colors duration-150 aria-selected:bg-surface-container-high aria-selected:font-[620] aria-selected:text-on-surface"
            role="tab"
            tabindex="0"
            aria-selected=move || if selected.get() { "true" } else { "false" }
            data-tab=id
            data-tip=tip
            on:pointerdown=move |event| {
                // A press on the tab may become a drag; one on the button
                // that closes it may not.
                if quark_ui_kit::util::event_closest(&event, "button").is_none() {
                    super::drag::begin(id, drag_title.clone(), &event);
                }
            }
            on:click=move |_| {
                if !super::drag::just_dropped() {
                    app.activate_tab(id);
                }
            }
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
                    app.activate_tab(id);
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
            // The indicator of the tab that shows: in the accent colour
            // where the user works, quieter in the group beside it.
            <span
                class="pointer-events-none absolute inset-x-3 bottom-0 h-[3px] rounded-t-full transition-[opacity,transform,background-color] duration-200"
                class=("bg-primary", move || current.get())
                class=("bg-outline", move || !current.get())
                style:opacity=move || if selected.get() { "1" } else { "0" }
                style:transform=move || if selected.get() { "scaleX(1)" } else { "scaleX(0.3)" }
            ></span>
        </div>
    }
}
