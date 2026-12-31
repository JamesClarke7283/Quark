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
        /// Shown at the end of the row: a shortcut, formatted for display, or
        /// a word about the item, such as when it was last used.
        keys: Option<String>,
        /// `Some` makes this a checkable item.
        checked: Option<bool>,
        disabled: bool,
        /// A destructive action.
        danger: bool,
        /// What a search finds the item by besides its label.
        terms: String,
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
            terms: String::new(),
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
            terms: String::new(),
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
    /// Let a search find the item by `text` too: an identifier, say.
    pub fn terms(mut self, text: impl Into<String>) -> Self {
        if let MenuItem::Action { terms, .. } = &mut self {
            *terms = text.into();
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
    /// A menu to search in, for lists of any length.
    pub search: Option<MenuSearch>,
}

/// What a menu that can be searched has besides its items.
#[derive(Clone)]
pub struct MenuSearch {
    /// Shown in the empty search field.
    pub placeholder: String,
    /// Stays in view below the list.
    pub pinned: MenuItem,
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
        search: None,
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
    open_below(app, element, items, None);
}

/// More items than this are easier to search than to look through.
const SEARCH_FROM: usize = 16;

/// Open a menu of any length below the element that was clicked. A long one
/// has a search field, and only the rows in view exist in the document.
/// `search.pinned` comes last in a short one.
pub fn open_list_for(
    app: App,
    event: &web_sys::MouseEvent,
    mut items: Vec<MenuItem>,
    search: MenuSearch,
) {
    let element = event
        .current_target()
        .and_then(|target| target.dyn_into::<web_sys::Element>().ok());
    match element {
        Some(element) if items.len() > SEARCH_FROM => {
            open_below(app, &element, items, Some(search));
        }
        _ => {
            items.push(search.pinned);
            open_menu_for(app, event, items);
        }
    }
}

fn open_below(
    app: App,
    element: &web_sys::Element,
    items: Vec<MenuItem>,
    search: Option<MenuSearch>,
) {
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
        search,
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
                .map(|menu| match menu.search.clone() {
                    Some(search) => view! { <SearchMenu menu=menu search=search /> }.into_any(),
                    None => view! { <OpenMenu menu=menu /> }.into_any(),
                })
        }}
    }
}

/// Where a menu of the size of `element` goes: left, top, and whether it
/// opens upwards.
fn place(
    element: &web_sys::Element,
    x: f64,
    y: f64,
    align_right: bool,
    anchor_height: f64,
) -> (f64, f64, bool) {
    let rect = element.get_bounding_client_rect();
    let (vw, vh) = viewport();
    let (width, height) = (rect.width(), rect.height());
    let left = if align_right { x - width } else { x };
    let left = left.min(vw - width - 8.0).max(8.0);
    if y + height <= vh - 8.0 {
        return (left, y, false);
    }
    let above = y - anchor_height - height;
    if above >= 8.0 {
        (left, above, true)
    } else {
        (left, (vh - height - 8.0).max(8.0), false)
    }
}

/// The items that contain every word of `typed`, by index, each below its
/// heading. A heading's own words count for the items below it.
fn matching(items: &[MenuItem], typed: &str) -> Vec<usize> {
    let typed = typed.to_lowercase();
    let words: Vec<&str> = typed.split_whitespace().collect();
    if words.is_empty() {
        return (0..items.len()).collect();
    }
    let mut found = Vec::new();
    let mut heading = None;
    let mut above = String::new();
    for (index, item) in items.iter().enumerate() {
        match item {
            MenuItem::Separator => {}
            MenuItem::Label(text) | MenuItem::Marked(text, _) => {
                heading = Some(index);
                above = text.to_lowercase();
            }
            MenuItem::Action { label, terms, .. } => {
                let (label, terms) = (label.to_lowercase(), terms.to_lowercase());
                if words.iter().all(|word| {
                    label.contains(word) || terms.contains(word) || above.contains(word)
                }) {
                    found.extend(heading.take());
                    found.push(index);
                }
            }
        }
    }
    found
}

/// A menu with a search field above a list of any length.
#[component]
fn SearchMenu(menu: MenuState, search: MenuSearch) -> impl IntoView {
    let app = use_app();
    let node = NodeRef::<html::Div>::new();
    let input = NodeRef::<html::Input>::new();
    let position = RwSignal::new((menu.x, menu.y, false));
    let (x, y, align_right, anchor_height) = (menu.x, menu.y, menu.align_right, menu.anchor_height);
    let close = move || app.menu.set(None);

    let checked = menu.items.iter().position(|item| {
        matches!(
            item,
            MenuItem::Action {
                checked: Some(true),
                ..
            }
        )
    });
    // As high as the whole list, within the menu's limits, and so it stays
    // while a search makes the list shorter.
    let height = menu.items.len() as f64 * ROW_REM + 6.0;
    let shown = RwSignal::new(matching(&menu.items, ""));
    let items = StoredValue::new(menu.items);
    let pinned = StoredValue::new(search.pinned);
    // A place in `shown`; the pinned item comes after the last one.
    let active = RwSignal::new(checked);
    let reveal = RwSignal::new(checked);
    let version = RwSignal::new(0u64);
    let typed = RwSignal::new(String::new());

    Effect::new(move |_| {
        let Some(element) = node.get() else { return };
        position.set(place(&element, x, y, align_right, anchor_height));
        if let Some(input) = input.get() {
            _ = input.focus();
        }
    });

    let item_at = move |place: usize| {
        let index = shown.with_untracked(|shown| {
            if place == shown.len() {
                None
            } else {
                Some(shown.get(place).copied())
            }
        });
        match index {
            None => Some(pinned.get_value()),
            Some(index) => items.with_value(|items| items.get(index?).cloned()),
        }
    };
    let run = move |place: usize| {
        if let Some(MenuItem::Action {
            run,
            disabled: false,
            ..
        }) = item_at(place)
        {
            close();
            run.run(());
        }
    };
    let step = move |direction: isize| {
        let count = shown.with_untracked(Vec::len) as isize + 1;
        let mut place = match active.get_untracked() {
            Some(place) => place as isize,
            None if direction > 0 => -1,
            None => count,
        };
        for _ in 0..count {
            place = (place + direction).rem_euclid(count);
            if item_at(place as usize).is_some_and(|item| item.is_enabled_action()) {
                active.set(Some(place as usize));
                // The pinned item is always in view.
                reveal.set(Some(place as usize).filter(|place| *place as isize != count - 1));
                return;
            }
        }
    };
    let look = move |text: String| {
        let found = items.with_value(|items| matching(items, &text));
        let first = if text.trim().is_empty() {
            checked
        } else {
            items.with_value(|items| {
                found
                    .iter()
                    .position(|index| items[*index].is_enabled_action())
            })
        };
        typed.set(text);
        shown.set(found);
        version.update(|version| *version += 1);
        active.set(first);
        // Also when it is the same place as before: the list is another.
        reveal.set(None);
        reveal.set(first.map(|place| if place == 1 { 0 } else { place }));
    };
    let on_keydown = move |event: web_sys::KeyboardEvent| {
        if event.is_composing() {
            return;
        }
        match event.key().as_str() {
            "ArrowDown" => step(1),
            "ArrowUp" => step(-1),
            "Enter" => {
                if let Some(place) = active.get_untracked() {
                    run(place);
                }
            }
            "Escape" | "Tab" => close(),
            // Letters are for the field, not for the application's shortcuts.
            _ => return event.stop_propagation(),
        }
        event.prevent_default();
        event.stop_propagation();
    };

    let row = move |place: usize| {
        let item = item_at(place)?;
        Some(match item {
            MenuItem::Separator => {
                view! { <div class="menu-sep" role="separator"></div> }.into_any()
            }
            MenuItem::Label(text) => {
                view! { <div class="menu-label flex h-full items-end">{text}</div> }.into_any()
            }
            MenuItem::Marked(text, agent) => view! {
                <div class="menu-label flex h-full items-end gap-1.5">
                    <super::brand::BrandMark agent=agent size=0.875 />
                    {text}
                </div>
            }
            .into_any(),
            MenuItem::Action {
                label,
                icon,
                keys,
                checked,
                disabled,
                danger,
                ..
            } => {
                let leading = match checked {
                    Some(true) => "check",
                    Some(false) => "",
                    None => icon,
                };
                view! {
                    <button
                        type="button"
                        class="menu-item"
                        role="option"
                        aria-disabled=disabled.then_some("true")
                        aria-selected=if checked == Some(true) { "true" } else { "false" }
                        data-danger=danger.then_some("")
                        data-active=move || (active.get() == Some(place)).then_some("")
                        tabindex="-1"
                        title=label
                        on:pointermove=move |_| {
                            if !disabled && active.get_untracked() != Some(place) {
                                active.set(Some(place));
                            }
                        }
                        on:click=move |event| {
                            event.stop_propagation();
                            run(place);
                        }
                    >
                        <span class="icon" aria-hidden="true">{leading}</span>
                        <span class="min-w-0 truncate">{label.clone()}</span>
                        {keys.map(|keys| view! { <span class="menu-kbd flex-none">{keys}</span> })}
                    </button>
                }
                .into_any()
            }
        })
    };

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
                class="menu fixed flex w-[26rem] max-w-[calc(100vw-1rem)] flex-col !overflow-hidden outline-none"
                role="dialog"
                aria-label=search.placeholder
                data-search-menu=""
                style:left=move || format!("{:.0}px", position.get().0)
                style:top=move || format!("{:.0}px", position.get().1)
                style:height=format!("{height}rem")
                style=("--menu-origin", move || if position.get().2 { "bottom left" } else { "top left" })
                on:pointerdown=move |event| event.stop_propagation()
                on:keydown=on_keydown
            >
                <label class="field m-1 flex-none">
                    <span class="icon" aria-hidden="true">"search"</span>
                    <input
                        node_ref=input
                        type="text"
                        spellcheck="false"
                        autocomplete="off"
                        placeholder=search.placeholder.clone()
                        aria-label=search.placeholder.clone()
                        prop:value=move || typed.get()
                        on:input=move |event| look(event_target_value(&event))
                    />
                </label>
                <Show when=move || shown.with(Vec::is_empty)>
                    <p class="px-3 py-2 text-sm text-on-surface-variant">"Nothing matches."</p>
                </Show>
                <super::list::VirtualList
                    count=Signal::derive(move || shown.with(Vec::len))
                    row_rem=ROW_REM
                    version=version
                    reveal=reveal
                    render=row
                />
                <div class="flex-none border-t border-hairline pt-1">
                    {move || {
                        // Its place is behind the last match.
                        shown.with(Vec::len);
                        row(shown.with_untracked(Vec::len))
                    }}
                </div>
            </div>
        </div>
    }
}

/// The height of a row in a menu that can be searched.
const ROW_REM: f64 = 2.0;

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
        position.set(place(&element, x, y, align_right, anchor_height));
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
                        {keys.map(|keys| view! { <span class="menu-kbd flex-none">{keys}</span> })}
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_search_finds_items_by_name_identifier_and_heading() {
        let items = [
            MenuItem::label("OpenRouter"),
            MenuItem::action("Claude Opus", || {}).terms("anthropic/claude-opus"),
            MenuItem::action("Kimi K3", || {}).terms("moonshotai/kimi-k3"),
            MenuItem::Separator,
            MenuItem::label("Ollama"),
            MenuItem::action("kimi-small", || {}),
        ];
        assert_eq!(matching(&items, "  "), [0, 1, 2, 3, 4, 5]);
        assert_eq!(matching(&items, "kimi"), [0, 2, 4, 5]);
        assert_eq!(matching(&items, "KIMI router"), [0, 2]);
        assert_eq!(matching(&items, "anthropic"), [0, 1]);
        assert_eq!(matching(&items, "ollama"), [4, 5]);
        assert!(matching(&items, "gemini").is_empty());
    }
}
