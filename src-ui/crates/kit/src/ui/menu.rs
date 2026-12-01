// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! Menus: context menus, dropdowns and overflow menus.
//!
//! There is one menu at a time. Build a list of [`MenuItem`]s and open it
//! with [`context_menu`], [`open_menu_for`] or [`open_menu_at`]; the
//! [`MenuHost`] mounted at the root renders it.

use crate::util::Handler;
use leptos::{html, prelude::*};
use wasm_bindgen::JsCast;

use crate::{
    state::{App, use_app},
    util::viewport,
};

#[derive(Clone)]
pub enum MenuItem {
    Action {
        label: String,
        icon: &'static str,
        /// Shortcut, formatted for display.
        keys: Option<String>,
        /// `Some` makes this a checkable item.
        checked: Option<bool>,
        disabled: bool,
        /// A destructive action.
        danger: bool,
        run: Handler<()>,
    },
    Separator,
    /// A quiet heading for the items below it.
    Label(String),
    /// A heading with the mark of an agent beside it: the text, and the id
    /// of the agent's preset.
    Marked(String, String),
}

impl MenuItem {
    pub fn action(label: impl Into<String>, run: impl Fn() + Send + Sync + 'static) -> Self {
        MenuItem::Action {
            label: label.into(),
            icon: "",
            keys: None,
            checked: None,
            disabled: false,
            danger: false,
            run: Handler::new(move |()| run()),
        }
    }

    /// An item that runs a registered command, with its title and shortcut.
    pub fn command(app: App, id: &'static str) -> Self {
        let (label, icon) = app
            .commands()
            .into_iter()
            .find(|command| command.id == id)
            .map(|command| (command.title.to_owned(), command.icon))
            .unwrap_or_else(|| (id.to_owned(), ""));
        let keys = app.key_label(id);
        MenuItem::Action {
            label,
            icon,
            keys,
            checked: None,
            disabled: false,
            danger: false,
            run: Handler::new(move |()| {
                app.exec(id);
            }),
        }
    }

    pub fn label(text: impl Into<String>) -> Self {
        MenuItem::Label(text.into())
    }

    /// A heading that carries the mark of the agent whose preset is `agent`.
    pub fn marked(text: impl Into<String>, agent: impl Into<String>) -> Self {
        MenuItem::Marked(text.into(), agent.into())
    }

    pub fn icon(mut self, name: &'static str) -> Self {
        if let MenuItem::Action { icon, .. } = &mut self {
            *icon = name;
        }
        self
    }
    pub fn keys(mut self, shortcut: Option<String>) -> Self {
        if let MenuItem::Action { keys, .. } = &mut self {
            *keys = shortcut;
        }
        self
    }
    pub fn checked(mut self, value: bool) -> Self {
        if let MenuItem::Action { checked, .. } = &mut self {
            *checked = Some(value);
        }
        self
    }
    pub fn disabled(mut self, value: bool) -> Self {
        if let MenuItem::Action { disabled, .. } = &mut self {
            *disabled = value;
        }
        self
    }
    pub fn danger(mut self) -> Self {
        if let MenuItem::Action { danger, .. } = &mut self {
            *danger = true;
        }
        self
    }
    /// Rename the item (useful after [`MenuItem::command`]).
    pub fn titled(mut self, text: impl Into<String>) -> Self {
        if let MenuItem::Action { label, .. } = &mut self {
            *label = text.into();
        }
        self
    }

    fn is_enabled_action(&self) -> bool {
        matches!(
            self,
            MenuItem::Action {
                disabled: false,
                ..
            }
        )
    }
}

/// An open menu.
#[derive(Clone)]
pub struct MenuState {
    pub items: Vec<MenuItem>,
    /// Viewport position of the anchor corner.
    pub x: f64,
    pub y: f64,
    /// Align the menu's right edge to `x` instead of its left.
    pub align_right: bool,
    /// Make the menu at least this wide (to match the control that opened it).
    pub min_width: f64,
    /// If the menu has to open upwards, it keeps clear of this many pixels
    /// above `y` (the height of the control that opened it).
    pub anchor_height: f64,
}

/// Open a menu with its top-left corner at a viewport position.
pub fn open_menu_at(app: App, x: f64, y: f64, items: Vec<MenuItem>) {
    if items.is_empty() {
        return;
    }
    app.menu.set(Some(MenuState {
        items,
        x,
        y,
        align_right: false,
        min_width: 0.0,
        anchor_height: 0.0,
    }));
}

/// Open a menu at the pointer for a `contextmenu` event (and suppress the
/// webview's own menu).
pub fn context_menu(app: App, event: &web_sys::MouseEvent, items: Vec<MenuItem>) {
    event.prevent_default();
    event.stop_propagation();
    open_menu_at(
        app,
        f64::from(event.client_x()),
        f64::from(event.client_y()),
        items,
    );
}

/// Open a menu below the element that was clicked (a dropdown). The element
/// is the event's `currentTarget`.
pub fn open_menu_for(app: App, event: &web_sys::MouseEvent, items: Vec<MenuItem>) {
    let Some(element) = event
        .current_target()
        .and_then(|target| target.dyn_into::<web_sys::Element>().ok())
    else {
        return context_menu(app, event, items);
    };
    open_menu_below(app, &element, items);
}

/// Open a menu below an element, aligned to whichever edge keeps it on
/// screen.
pub fn open_menu_below(app: App, element: &web_sys::Element, items: Vec<MenuItem>) {
    if items.is_empty() {
        return;
    }
    let rect = element.get_bounding_client_rect();
    let (vw, _) = viewport();
    let align_right = rect.left() > vw * 0.6;
    app.menu.set(Some(MenuState {
        items,
        x: if align_right {
            rect.right()
        } else {
            rect.left()
        },
        y: rect.bottom() + 4.0,
        align_right,
        min_width: rect.width(),
        anchor_height: rect.height() + 8.0,
    }));
}

/// Renders the open menu. Mount once, at the root.
#[component]
pub fn MenuHost() -> impl IntoView {
    let app = use_app();
    view! {
        {move || {
            app.menu
                .get()
                .map(|menu| view! { <OpenMenu menu=menu /> })
        }}
    }
}

#[component]
fn OpenMenu(menu: MenuState) -> impl IntoView {
    let app = use_app();
    let node = NodeRef::<html::Div>::new();
    let active = RwSignal::new(None::<usize>);
    let items = StoredValue::new(menu.items.clone());
    // Final position, corrected once the menu's size is known.
    let position = RwSignal::new((menu.x, menu.y, false));
    let (x, y, align_right, anchor_height) = (menu.x, menu.y, menu.align_right, menu.anchor_height);

    let close = move || app.menu.set(None);

    Effect::new(move |_| {
        let Some(element) = node.get() else { return };
        let rect = element.get_bounding_client_rect();
        let (vw, vh) = viewport();
        let width = rect.width();
        let height = rect.height();
        let mut left = if align_right { x - width } else { x };
        left = left.min(vw - width - 8.0).max(8.0);
        let mut top = y;
        let mut upward = false;
        if top + height > vh - 8.0 {
            let above = y - anchor_height - height;
            if above >= 8.0 {
                top = above;
                upward = true;
            } else {
                top = (vh - height - 8.0).max(8.0);
            }
        }
        position.set((left, top, upward));
        _ = element.focus();
    });

    let run = move |index: usize| {
        let action = items.with_value(|items| match items.get(index) {
            Some(MenuItem::Action {
                run,
                disabled: false,
                ..
            }) => Some(run.clone()),
            _ => None,
        });
        if let Some(action) = action {
            close();
            action.run(());
        }
    };

    let step = move |direction: isize| {
        items.with_value(|items| {
            let count = items.len() as isize;
            if count == 0 {
                return;
            }
            let mut index = match active.get_untracked() {
                Some(index) => index as isize,
                None if direction > 0 => -1,
                None => count,
            };
            for _ in 0..count {
                index = (index + direction).rem_euclid(count);
                if items[index as usize].is_enabled_action() {
                    active.set(Some(index as usize));
                    return;
                }
            }
        });
    };

    let on_keydown = move |event: web_sys::KeyboardEvent| {
        let handled = match event.key().as_str() {
            "ArrowDown" => {
                step(1);
                true
            }
            "ArrowUp" => {
                step(-1);
                true
            }
            "Home" => {
                active.set(None);
                step(1);
                true
            }
            "End" => {
                active.set(None);
                step(-1);
                true
            }
            "Enter" | " " => {
                if let Some(index) = active.get_untracked() {
                    run(index);
                }
                true
            }
            "Escape" | "Tab" => {
                close();
                true
            }
            _ => false,
        };
        if handled {
            event.prevent_default();
            event.stop_propagation();
        }
    };

    let rows = menu
        .items
        .iter()
        .enumerate()
        .map(|(index, item)| match item.clone() {
            MenuItem::Separator => view! { <div class="menu-sep" role="separator"></div> }.into_any(),
            MenuItem::Label(text) => view! { <div class="menu-label">{text}</div> }.into_any(),
            MenuItem::Marked(text, agent) => view! {
                <div class="menu-label flex items-center gap-1.5">
                    <super::brand::BrandMark agent=agent size=0.875 />
                    {text}
                </div>
            }
            .into_any(),
            MenuItem::Action { label, icon, keys, checked, disabled, danger, .. } => {
                let leading = match checked {
                    Some(true) => "check",
                    Some(false) => "",
                    None => icon,
                };
                // Reserve the icon column when any item of the menu uses it.
                let has_column = menu.items.iter().any(|item| {
                    matches!(item, MenuItem::Action { icon, checked, .. } if !icon.is_empty() || checked.is_some())
                });
                view! {
                    <button
                        type="button"
                        class="menu-item"
                        role=if checked.is_some() { "menuitemcheckbox" } else { "menuitem" }
                        aria-disabled=disabled.then_some("true")
                        aria-checked=checked.map(|checked| if checked { "true" } else { "false" })
                        data-danger=danger.then_some("")
                        data-active=move || (active.get() == Some(index)).then_some("")
                        tabindex="-1"
                        on:pointermove=move |_| {
                            if !disabled && active.get_untracked() != Some(index) {
                                active.set(Some(index));
                            }
                        }
                        on:click=move |event| {
                            event.stop_propagation();
                            run(index);
                        }
                    >
                        {has_column.then(|| view! { <span class="icon" aria-hidden="true">{leading}</span> })}
                        <span class="min-w-0 truncate">{label}</span>
                        {keys.map(|keys| view! { <span class="menu-kbd">{keys}</span> })}
                    </button>
                }
                .into_any()
            }
        })
        .collect_view();

    view! {
        <div
            class="fixed inset-0 z-[400]"
            on:pointerdown=move |_| close()
            on:contextmenu=move |event| {
                event.prevent_default();
                close();
            }
        >
            <div
                node_ref=node
                class="menu fixed outline-none"
                role="menu"
                tabindex="-1"
                style:left=move || format!("{:.0}px", position.get().0)
                style:top=move || format!("{:.0}px", position.get().1)
                style:min-width=format!("{:.0}px", menu.min_width.max(176.0))
                style=("--menu-origin", move || if position.get().2 { "bottom left" } else { "top left" })
                on:pointerdown=move |event| event.stop_propagation()
                on:keydown=on_keydown
                on:pointerleave=move |_| active.set(None)
            >
                {rows}
            </div>
        </div>
    }
}
