// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! The browser panel: the address bar and console around the native pane
//! that shows the web application under test.
//!
//! The page itself is not drawn by this interface. The backend places a
//! second webview over the area this panel reserves; the panel reports
//! where that area is and hides the pane whenever something of the
//! interface has to appear above it.

use leptos::{html, prelude::*};
use quark_protocol::{
    ErrorKind,
    ai::AiAttachment,
    browser::{Annotations, BrowserBounds, BrowserState, ConsoleEntry},
    events,
};
use quark_ui_kit::{
    ipc,
    prelude::*,
    util::{plural, sleep, spawn, use_element_size},
};

use crate::shell::PanelVisible;

/// Browser state that outlives the panel (for example, while it is dragged
/// to another dock).
#[derive(Clone, Copy)]
pub struct BrowserStore {
    state: RwSignal<BrowserState>,
    address: RwSignal<String>,
    /// Navigation requested before the browser has measured its bounds.
    pending: RwSignal<Option<String>>,
    available: RwSignal<bool>,
    console_open: RwSignal<bool>,
    console: RwSignal<Vec<ConsoleEntry>>,
    /// The notes pinned to pages, and whether the page is taking more.
    notes: RwSignal<Annotations>,
}

impl BrowserStore {
    /// Open a documentation link in the isolated native pane.
    pub fn open(self, app: App, url: String) {
        if !self.available.get_untracked() {
            open_external(app, url);
            return;
        }
        self.address.set(url.clone());
        self.pending.set(Some(url));
        app.reveal_panel(quark_protocol::settings::PanelId::Browser);
    }

    pub fn provide() -> Self {
        let store = Self {
            state: RwSignal::new(BrowserState::default()),
            address: RwSignal::new(String::new()),
            pending: RwSignal::new(None),
            available: RwSignal::new(true),
            console_open: RwSignal::new(false),
            console: RwSignal::new(Vec::new()),
            notes: RwSignal::new(Annotations::default()),
        };
        provide_context(store);
        ipc::on::<BrowserState>(events::BROWSER_STATE, move |new| {
            // The address follows the page, unless the user is typing one.
            let typing = quark_ui_kit::util::active_element().is_some_and(|element| {
                element.get_attribute("aria-label").as_deref() == Some("Address")
            });
            if !typing && store.state.with_untracked(|old| old.url != new.url) {
                store.address.set(new.url.clone());
            }
            store.state.set(new);
        });
        store
    }
}

fn open_external(app: App, url: String) {
    spawn(async move {
        if let Err(error) = api::open_external(&url).await {
            app.error("Could not open the documentation", &error);
        }
    });
}

#[component]
pub fn BrowserPanel() -> impl IntoView {
    let app = use_app();
    let store = expect_context::<BrowserStore>();
    let visible = use_context::<PanelVisible>()
        .map(|visible| visible.0)
        .unwrap_or(Signal::stored(true));
    let area = NodeRef::<html::Div>::new();
    let (width, height) = use_element_size(area);
    let state = store.state;
    let address = store.address;
    let available = store.available;
    let console_open = store.console_open;
    let console = store.console;
    let serial = StoredValue::new(0u32);

    // Anything of the interface that floats would be hidden behind the
    // native pane, so the pane steps aside for it.
    let covered = Memo::new(move |_| {
        !matches!(app.overlay.get(), Overlay::None)
            || app.menu.with(Option::is_some)
            || app.dialog.with(Option::is_some)
            || app.panel_drag.with(Option::is_some)
    });
    let shown = Memo::new(move |_| visible.get() && !covered.get() && available.get());

    Effect::new(move |_| {
        store.pending.track();
        width.track();
        height.track();
        app.layout.track();
        let show = shown.get();
        let ticket = serial.get_value().wrapping_add(1);
        serial.set_value(ticket);
        spawn(async move {
            // Let the layout settle; only the newest request goes through.
            sleep(40).await;
            if serial.try_get_value() != Some(ticket) {
                return;
            }
            if !show {
                _ = api::browser_hide().await;
                return;
            }
            let Some(element) = area.try_get_untracked().flatten() else {
                return;
            };
            let rect = element.get_bounding_client_rect();
            if rect.width() < 8.0 || rect.height() < 8.0 {
                return;
            }
            let bounds = BrowserBounds {
                x: rect.left(),
                y: rect.top(),
                width: rect.width(),
                height: rect.height(),
            };
            let requested = store.pending.write_untracked().take();
            match api::browser_show(requested.as_deref(), bounds).await {
                Ok(now) => {
                    if serial.try_get_value() != Some(ticket) {
                        return;
                    }
                    let typing = quark_ui_kit::util::active_element().is_some_and(|element| {
                        element.get_attribute("aria-label").as_deref() == Some("Address")
                    });
                    if !typing
                        && !now.url.is_empty()
                        && (state.with_untracked(|old| old.url != now.url)
                            || address.with_untracked(String::is_empty))
                    {
                        address.set(now.url.clone());
                    }
                    state.set(now);
                }
                Err(error) if error.kind == ErrorKind::Unsupported => {
                    available.set(false);
                    if let Some(url) = requested {
                        open_external(app, url);
                    }
                }
                Err(error) => app.error("Could not show the browser pane", &error),
            }
        });
    });
    on_cleanup(move || {
        spawn(async move {
            _ = api::browser_hide().await;
        });
    });

    // The console is read while its drawer is open.
    Effect::new(move |_| {
        if !console_open.get() || !visible.get() {
            return;
        }
        spawn(async move {
            while console_open.get_untracked() && visible.try_get_untracked() == Some(true) {
                if let Ok(entries) = api::browser_console().await
                    && console.with_untracked(|old| old.len() != entries.len())
                {
                    console.set(entries);
                }
                sleep(1000).await;
            }
        });
    });

    // Notes pinned to the page. The page takes them itself (a click asks
    // for one); what it has taken is fetched while it is at it.
    let assistant = crate::assistant::use_assistant();
    let notes = store.notes;
    let picking = Memo::new(move |_| notes.with(|notes| notes.picking));
    let take = move |now: Annotations| {
        if notes.with_untracked(|old| *old != now) {
            notes.set(now);
        }
    };
    Effect::new(move |_| {
        if !picking.get() || !visible.get() {
            return;
        }
        spawn(async move {
            while picking.try_get_untracked() == Some(true)
                && visible.try_get_untracked() == Some(true)
            {
                sleep(400).await;
                if let Ok(now) = api::browser_annotations().await {
                    take(now);
                }
            }
        });
    });
    let annotate = move |on: bool| {
        // The marks wear the interface's accent.
        let (color, ink) = quark_ui_kit::theme::accent_colors();
        spawn(async move {
            match api::browser_annotate(on, &color, &ink).await {
                Ok(now) => take(now),
                Err(error) => app.error("Could not take notes on this page", &error),
            }
        });
    };
    let forget = move |number: u32| {
        spawn(async move {
            if let Ok(now) = api::browser_forget_annotation(number).await {
                take(now);
            }
        });
    };
    let send_notes = move || {
        let pinned = notes.get_untracked();
        if pinned.notes.is_empty() {
            return;
        }
        let count = pinned.notes.len();
        assistant.attach(
            app,
            AiAttachment::Text {
                label: plural(count, "note on the page", "notes on the page"),
                text: pinned.for_assistant(),
            },
        );
        // Handed over: the page is clean for the next round of notes.
        annotate(false);
        forget(0);
    };

    let go = Callback::new(move |typed: String| {
        let typed = typed.trim().to_owned();
        if typed.is_empty() {
            return;
        }
        spawn(async move {
            if let Err(error) = api::browser_navigate(&typed).await {
                app.error("Could not open that address", &error);
            }
        });
    });
    let act = move |what: &'static str| {
        spawn(async move {
            let outcome = match what {
                "back" => api::browser_back().await,
                "forward" => api::browser_forward().await,
                _ => api::browser_reload().await,
            };
            if let Err(error) = outcome {
                log::debug!("browser {what}: {error}");
            }
        });
    };
    let has_page = Signal::derive(move || state.with(|state| !state.url.is_empty()));
    let no_page = Signal::derive(move || !has_page.get());
    let errors = Signal::derive(move || {
        console.with(|entries| {
            entries
                .iter()
                .filter(|entry| entry.level == "error")
                .count()
        })
    });
    let title = Signal::derive(move || {
        state.with(|state| {
            if state.title.is_empty() {
                "Browser".to_owned()
            } else {
                state.title.clone()
            }
        })
    });

    view! {
        <PanelHeader title=title>
            <IconButton icon="menu_book" label="Search documentation" small=true
                on_click=move |_| app.overlay.set(Overlay::Documentation) />
            <IconButton
                icon="add_comment"
                label=Signal::derive(move || {
                    if picking.get() {
                        "Stop taking notes".to_owned()
                    } else {
                        "Pin notes to the page: click what a note is about".to_owned()
                    }
                })
                small=true
                disabled=no_page
                pressed=Signal::derive(move || picking.get())
                on_click=move |_| annotate(!picking.get_untracked())
            />
            <IconButton
                icon="terminal"
                label="Show the page's console"
                small=true
                pressed=Signal::derive(move || console_open.get())
                on_click=move |_| console_open.update(|open| *open = !*open)
            />
            <IconButton
                icon="open_in_new"
                label="Open in your web browser"
                small=true
                disabled=no_page
                on_click=move |_| {
                    let url = state.with_untracked(|state| state.url.clone());
                    spawn(async move {
                        if let Err(error) = api::open_external(&url).await {
                            app.error("Could not open your web browser", &error);
                        }
                    });
                }
            />
        </PanelHeader>
        <div class="flex flex-none items-center gap-0.5 px-2 pb-2">
            <IconButton icon="arrow_back" label="Back" small=true disabled=no_page on_click=move |_| act("back") />
            <IconButton icon="arrow_forward" label="Forward" small=true disabled=no_page on_click=move |_| act("forward") />
            <IconButton icon="refresh" label="Reload" small=true disabled=no_page on_click=move |_| act("reload") />
            <div class="ml-1 min-w-0 flex-1">
                <TextField value=address placeholder="localhost:3000" icon="language" label="Address" on_enter=go />
            </div>
        </div>
        <Show when=move || state.with(|state| state.loading)>
            <div class="progress-linear mx-2 mb-1 flex-none" data-indeterminate role="progressbar" aria-label="Loading the page"></div>
        </Show>
        // The notes pinned so far, and what to do with them.
        <Show when=move || picking.get() || notes.with(|notes| !notes.notes.is_empty())>
            <div class="mx-2 mb-2 flex flex-none flex-col gap-1.5 rounded-xl bg-surface-container-high p-2 text-sm" data-notes="">
                <Show when=move || picking.get()>
                    <p class="flex items-center gap-1.5 px-1 text-xs text-on-surface-variant">
                        <span class="icon icon-fill text-[1rem] text-primary" aria-hidden="true">"add_comment"</span>
                        "Click anything on the page to pin a note to it. Escape, or the button above, ends it."
                    </p>
                </Show>
                <div class="flex max-h-40 flex-col gap-0.5 overflow-y-auto">
                    <For each=move || notes.with(|notes| notes.notes.clone()) key=|note| (note.number, note.note.clone()) let:note>
                        {
                            let number = note.number;
                            let about = if note.text.is_empty() {
                                note.element.clone()
                            } else {
                                format!("{} \u{201c}{}\u{201d}", note.element, note.text)
                            };
                            view! {
                                <div class="flex items-start gap-2 rounded-lg px-1 py-0.5" data-note=number>
                                    <span class="mt-0.5 grid h-5 min-w-5 flex-none place-items-center rounded-full bg-primary px-1 text-[0.6875rem] font-[720] text-on-primary">
                                        {number}
                                    </span>
                                    <div class="min-w-0 flex-1">
                                        <p class="selectable [overflow-wrap:anywhere]">{note.note.clone()}</p>
                                        <p class="truncate font-mono text-[0.6875rem] text-on-surface-variant" data-tip=note.selector.clone()>{about}</p>
                                    </div>
                                    <IconButton icon="close" label="Remove this note" small=true on_click=move |_| forget(number) />
                                </div>
                            }
                        }
                    </For>
                </div>
                <Show when=move || notes.with(|notes| !notes.notes.is_empty())>
                    <div class="flex items-center justify-end gap-1.5">
                        <Button label="Remove all" kind=ButtonKind::Text small=true on_click=move |_| forget(0) />
                        <Button
                            label="Send to the assistant"
                            kind=ButtonKind::Filled
                            small=true
                            icon="auto_awesome"
                            tip="The notes go with your next message to the assistant, each with the element it is pinned to."
                            on_click=move |_| send_notes()
                        />
                    </div>
                </Show>
            </div>
        </Show>
        <div node_ref=area class="relative mx-2 mb-2 min-h-0 flex-1 overflow-hidden rounded-lg bg-surface-container-high">
            <Show
                when=move || available.get()
                fallback=|| {
                    view! {
                        <EmptyState
                            icon="language"
                            title="The browser pane is not available here"
                            hint="It needs the desktop application. Use \u{201c}Open in your web browser\u{201d} instead."
                        />
                    }
                }
            >
                {move || {
                    if covered.get() {
                        view! {
                            <EmptyState
                                icon="language"
                                title="The page is hidden for a moment"
                                hint="It comes back when the dialog or menu in front of it closes."
                            />
                        }
                            .into_any()
                    } else if no_page.get() {
                        view! {
                            <EmptyState
                                icon="language"
                                title="Try out your application"
                                hint="Enter an address, such as localhost:3000, to open a page here. The assistant can use this pane too: it can click, type and read the page to test your work."
                            />
                        }
                            .into_any()
                    } else {
                        ().into_any()
                    }
                }}
            </Show>
        </div>
        <Show when=move || console_open.get()>
            <div class="mx-2 mb-2 flex h-40 flex-none flex-col overflow-hidden rounded-lg bg-surface-container-high">
                <div class="flex flex-none items-center gap-2 px-3 pt-2 text-xs font-[640] text-on-surface-variant">
                    "Console"
                    {move || {
                        let count = errors.get();
                        (count > 0).then(|| view! { <span class="badge bg-error-container text-on-error-container">{count}</span> })
                    }}
                </div>
                <div class="selectable min-h-0 flex-1 overflow-y-auto px-3 py-1 font-mono text-xs leading-relaxed">
                    <Show
                        when=move || !console.with(Vec::is_empty)
                        fallback=|| view! { <p class="py-2 font-sans text-on-surface-variant">"The page has written nothing to its console."</p> }
                    >
                        <For each=move || console.get().into_iter().enumerate() key=|(index, _)| *index let:entry>
                            {
                                let (_, entry) = entry;
                                let tone = match entry.level.as_str() {
                                    "error" => "text-error",
                                    "warn" => "text-warning",
                                    "debug" => "text-on-surface-variant",
                                    _ => "text-on-surface",
                                };
                                view! { <div class=format!("whitespace-pre-wrap break-all {tone}")>{entry.text}</div> }
                            }
                        </For>
                    </Show>
                </div>
            </div>
        </Show>
    }
}
