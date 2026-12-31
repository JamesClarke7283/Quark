// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! The browser panel: tabs, the address bar and the console around the
//! native pane that shows the web application under test, or any other page.
//!
//! The page itself is not drawn by this interface. The backend places
//! another webview over the area this panel reserves; the panel reports
//! where that area is and hides the pane whenever something of the
//! interface has to appear above it.

use leptos::{html, prelude::*};
use quark_protocol::{
    ErrorKind,
    ai::AiAttachment,
    browser::{
        Annotations, BrowserBounds, BrowserDownload, BrowserState, BrowserTab, ConsoleEntry,
    },
    events,
    settings::SearchEngine,
};
use quark_ui_kit::{
    ipc,
    keys::Chord,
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
    /// Counts the times the address field was asked for.
    address_wanted: RwSignal<u32>,
}

/// Whether the user is typing an address. The field stays the focused one
/// of this document when a page has the keyboard.
fn typing_address() -> bool {
    document().has_focus().unwrap_or(true)
        && quark_ui_kit::util::active_element().is_some_and(|element| {
            element.get_attribute("aria-label").as_deref() == Some("Address")
        })
}

/// What a tab is called: its page's title, or else where the page is from.
fn tab_name(tab: &BrowserTab) -> String {
    let title = tab.title.trim();
    if !title.is_empty() {
        return title.to_owned();
    }
    if tab.url.is_empty() {
        return "New tab".to_owned();
    }
    let place = tab
        .url
        .split_once("://")
        .map_or(tab.url.as_str(), |(_, rest)| rest);
    place.split('/').next().unwrap_or(place).to_owned()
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

    /// Take what the backend says about the tabs. The address follows the
    /// page, unless the user is typing one; another tab brings its own.
    fn receive(self, new: BrowserState) {
        let (turned, moved) = self
            .state
            .with_untracked(|old| (old.active != new.active, old.url != new.url));
        if turned || (moved && !typing_address()) {
            self.address.set(new.url.clone());
        }
        if turned {
            self.console.set(Vec::new());
            self.notes.update(|notes| notes.picking = false);
        }
        self.state.set(new);
    }

    fn new_tab(self, app: App) {
        spawn(async move {
            match api::browser_new_tab().await {
                Ok(()) => self.address_wanted.update(|count| *count += 1),
                Err(error) => app.error("Could not open a tab", &error),
            }
        });
    }

    fn select_tab(self, app: App, id: u64) {
        spawn(async move {
            if let Err(error) = api::browser_select_tab(id).await {
                app.error("Could not show that tab", &error);
            }
        });
    }

    fn close_tab(self, app: App, id: u64) {
        spawn(async move {
            if let Err(error) = api::browser_close_tab(id).await {
                app.error("Could not close the tab", &error);
            }
        });
    }

    /// Do what a key means in a browser when the panel has the keyboard.
    /// Returns whether it means anything there.
    pub fn handle_key(self, app: App, chord: &Chord) -> bool {
        let inside = quark_ui_kit::util::active_element()
            .and_then(|element| element.closest("[data-browser]").ok().flatten())
            .is_some();
        if !inside {
            return false;
        }
        let main = if quark_ui_kit::util::is_mac() {
            chord.meta && !chord.ctrl
        } else {
            chord.ctrl && !chord.meta
        };
        let active = self.state.with_untracked(|state| state.active);
        match chord.key.as_str() {
            "T" if main && !chord.shift && !chord.alt => self.new_tab(app),
            "W" if main && !chord.shift && !chord.alt => self.close_tab(app, active),
            "L" if main && !chord.shift && !chord.alt => {
                self.address_wanted.update(|count| *count += 1)
            }
            "R" if main && !chord.alt => spawn(async {
                _ = api::browser_reload().await;
            }),
            _ => return false,
        }
        true
    }

    pub fn provide(app: App) -> Self {
        let store = Self {
            state: RwSignal::new(BrowserState::default()),
            address: RwSignal::new(String::new()),
            pending: RwSignal::new(None),
            available: RwSignal::new(true),
            console_open: RwSignal::new(false),
            console: RwSignal::new(Vec::new()),
            notes: RwSignal::new(Annotations::default()),
            address_wanted: RwSignal::new(0),
        };
        provide_context(store);
        ipc::on::<BrowserState>(events::BROWSER_STATE, move |new| store.receive(new));
        ipc::on::<serde_json::Value>(events::BROWSER_ADDRESS, move |_| {
            store.address_wanted.update(|count| *count += 1);
        });
        ipc::on::<BrowserDownload>(events::BROWSER_DOWNLOAD, move |download| {
            let name = quark_ui_kit::util::file_name(&download.path).to_owned();
            match download.done {
                None => app.info(format!("Downloading {name}")),
                Some(false) => app.toast(Toast::error(format!("{name} could not be downloaded"))),
                Some(true) => app.toast(Toast::success(format!("Downloaded {name}")).action(
                    "Show in folder",
                    move || {
                        let path = download.path.clone();
                        spawn(async move {
                            if let Err(error) = api::reveal_in_file_manager(&path).await {
                                app.error("Could not show the file", &error);
                            }
                        });
                    },
                )),
            }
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
                    store.receive(now);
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
                    && console.with_untracked(|old| *old != entries)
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

    // Asked for by a new tab, or by the keyboard from inside a page.
    let field = NodeRef::<html::Input>::new();
    Effect::new(move |seen: Option<u32>| {
        let wanted = store.address_wanted.get();
        if let Some(field) = field.get()
            && seen.is_some_and(|seen| seen != wanted)
        {
            _ = field.focus();
            field.select();
        }
        wanted
    });

    let go = Callback::new(move |typed: String| {
        let typed = typed.trim().to_owned();
        if typed.is_empty() {
            return;
        }
        // The address follows the page from here on.
        if let Some(field) = field.get_untracked() {
            _ = field.blur();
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
                "stop" => api::browser_stop().await,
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
            if state.title.is_empty() || state.tabs.len() > 1 {
                "Browser".to_owned()
            } else {
                state.title.clone()
            }
        })
    });
    let loading = Memo::new(move |_| state.with(|state| state.loading));
    let waiting = Memo::new(move |_| state.with(|state| state.waiting));
    let no_way_back = Signal::derive(move || state.with(|state| !state.can_go_back));
    let no_way_forward = Signal::derive(move || state.with(|state| !state.can_go_forward));
    let page_menu = move |event: web_sys::MouseEvent| {
        let zoom = |steps: i32| {
            move || {
                spawn(async move {
                    if let Err(error) = api::browser_zoom(steps).await {
                        app.error("Could not zoom the page", &error);
                    }
                });
            }
        };
        let empty = no_page.get_untracked();
        let engine = app
            .settings
            .with_untracked(|settings| match settings.browser.search {
                SearchEngine::Custom => "your own engine",
                SearchEngine::Off => "nothing",
                engine => engine.label(),
            });
        let percent = state.with_untracked(|state| state.zoom.max(1));
        open_menu_for(
            app,
            &event,
            vec![
                MenuItem::label(format!("Page zoom: {percent}%")),
                MenuItem::action("Larger", zoom(1))
                    .icon("zoom_in")
                    .disabled(empty),
                MenuItem::action("Smaller", zoom(-1))
                    .icon("zoom_out")
                    .disabled(empty),
                MenuItem::action("Actual size", zoom(0))
                    .icon("fit_screen")
                    .disabled(empty),
                MenuItem::Separator,
                MenuItem::action(format!("Search with {engine}\u{2026}"), move || {
                    app.overlay.set(Overlay::Settings(SettingsSection::Browser));
                })
                .icon("search"),
            ],
        );
    };

    view! {
        <PanelHeader title=title>
            <IconButton icon="add" label="New tab" small=true on_click=move |_| store.new_tab(app) />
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
        <Show when=move || state.with(|state| state.tabs.len() > 1)>
            <BrowserTabs store=store />
        </Show>
        <div class="flex flex-none items-center gap-0.5 px-2 pb-2" data-browser="">
            <IconButton icon="arrow_back" label="Back" small=true disabled=no_way_back on_click=move |_| act("back") />
            <IconButton icon="arrow_forward" label="Forward" small=true disabled=no_way_forward on_click=move |_| act("forward") />
            {move || {
                if loading.get() {
                    view! { <IconButton icon="close" label="Stop loading" small=true on_click=move |_| act("stop") /> }
                } else {
                    view! { <IconButton icon="refresh" label="Reload" small=true disabled=no_page on_click=move |_| act("reload") /> }
                }
            }}
            <div class="ml-1 min-w-0 flex-1">
                <TextField
                    value=address
                    placeholder="Search or enter an address"
                    icon="language"
                    label="Address"
                    node_ref=field
                    on_enter=go
                    on_escape=move |()| {
                        // Back to where the page is.
                        address.set(state.with_untracked(|state| state.url.clone()));
                    }
                />
            </div>
            <IconButton icon="more_vert" label="Zoom and search engine" small=true on_click=page_menu />
        </div>
        // The bar has its place also without one: the page must not move
        // each time another begins to load.
        <div class="mx-2 mb-1 h-1 flex-none">
            <Show when=move || loading.get()>
                <div class="progress-linear" data-indeterminate role="progressbar" aria-label="Loading the page"></div>
            </Show>
        </div>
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
                                title="Browse from here"
                                hint="Enter the address of your application, such as localhost:3000, or anything to search the web for. The assistant can click, type and read in the tab in front to test your work."
                            />
                        }
                            .into_any()
                    } else if waiting.get() {
                        view! {
                            <EmptyState
                                icon="language"
                                title="This tab came with the folder"
                                hint="It was not opened by you on this computer, so its page is not loaded until you ask for it."
                            >
                                <Button
                                    label="Load the page"
                                    kind=ButtonKind::Tonal
                                    on_click=move |_| store.select_tab(app, state.with_untracked(|state| state.active))
                                />
                            </EmptyState>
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

/// The open tabs, once there is more than one.
#[component]
fn BrowserTabs(store: BrowserStore) -> impl IntoView {
    let app = use_app();
    let state = store.state;
    let ids = Memo::new(move |_| {
        state.with(|state| state.tabs.iter().map(|tab| tab.id).collect::<Vec<_>>())
    });
    let strip = NodeRef::<html::Div>::new();
    Effect::new(move |_| {
        let id = state.with(|state| state.active);
        ids.track();
        quark_ui_kit::util::next_frame(move || {
            if let Some(strip) = strip.try_get_untracked().flatten()
                && let Ok(Some(tab)) = strip.query_selector(&format!("[data-browser-tab='{id}']"))
            {
                let options = web_sys::ScrollIntoViewOptions::new();
                options.set_block(web_sys::ScrollLogicalPosition::Nearest);
                options.set_inline(web_sys::ScrollLogicalPosition::Nearest);
                tab.scroll_into_view_with_scroll_into_view_options(&options);
            }
        });
    });
    let menu = move |event: &web_sys::MouseEvent, id: u64| {
        let others: Vec<u64> = ids
            .get_untracked()
            .into_iter()
            .filter(|other| *other != id)
            .collect();
        let url = state.with_untracked(|state| {
            state
                .tabs
                .iter()
                .find(|tab| tab.id == id)
                .map(|tab| tab.url.clone())
                .unwrap_or_default()
        });
        context_menu(
            app,
            event,
            vec![
                MenuItem::action("Close", move || store.close_tab(app, id)),
                MenuItem::action("Close other tabs", move || {
                    for other in &others {
                        store.close_tab(app, *other);
                    }
                }),
                MenuItem::Separator,
                MenuItem::action("Copy address", move || {
                    let url = url.clone();
                    spawn(async move {
                        _ = api::clipboard_write(&url).await;
                    });
                })
                .icon("content_copy"),
            ],
        );
    };
    view! {
        <div
            node_ref=strip
            class="flex flex-none items-center gap-0.5 overflow-x-auto px-2 pb-1.5 [scrollbar-width:none]"
            role="tablist"
            aria-label="Browser tabs"
            data-browser=""
            on:wheel=move |event| {
                // A vertical wheel scrolls the strip sideways.
                if event.delta_x() == 0.0
                    && let Some(strip) = strip.get_untracked()
                {
                    strip.set_scroll_left(strip.scroll_left() + event.delta_y() as i32);
                }
            }
        >
            <For each=move || ids.get() key=|id| *id let:id>
                {
                    let tab = Memo::new(move |_| {
                        state.with(|state| state.tabs.iter().find(|tab| tab.id == id).cloned()).unwrap_or_default()
                    });
                    let selected = Memo::new(move |_| state.with(|state| state.active == id));
                    view! {
                        <div
                            class="group/tab relative flex h-7 min-w-20 max-w-44 flex-1 basis-32 cursor-pointer items-center gap-1.5 rounded-lg pl-2 pr-0.5 text-xs text-on-surface-variant transition-colors duration-150 aria-selected:bg-surface-container-highest aria-selected:font-[620] aria-selected:text-on-surface"
                            role="tab"
                            tabindex="0"
                            aria-selected=move || if selected.get() { "true" } else { "false" }
                            data-browser-tab=id
                            data-tip=move || tab.with(|tab| if tab.url.is_empty() { tab_name(tab) } else { format!("{}\n{}", tab_name(tab), tab.url) })
                            on:click=move |_| store.select_tab(app, id)
                            on:auxclick=move |event| {
                                if event.button() == 1 {
                                    event.prevent_default();
                                    store.close_tab(app, id);
                                }
                            }
                            on:contextmenu=move |event| menu(&event, id)
                            on:keydown=move |event| {
                                if event.key() == "Enter" || event.key() == " " {
                                    event.prevent_default();
                                    store.select_tab(app, id);
                                }
                            }
                        >
                            <span class="state absolute inset-0 rounded-lg"></span>
                            {move || {
                                if tab.with(|tab| tab.loading) {
                                    view! { <Spinner class="size-3 flex-none" /> }.into_any()
                                } else {
                                    view! { <span class="icon flex-none text-[0.9375rem]" aria-hidden="true">"language"</span> }.into_any()
                                }
                            }}
                            <span class="min-w-0 flex-1 truncate">{move || tab.with(tab_name)}</span>
                            <button
                                type="button"
                                class="icon-btn icon-btn-sm relative size-5 flex-none"
                                aria-label="Close tab"
                                on:click=move |event| {
                                    event.stop_propagation();
                                    store.close_tab(app, id);
                                }
                            >
                                <span class="icon text-[0.875rem]" aria-hidden="true">"close"</span>
                            </button>
                        </div>
                    }
                }
            </For>
        </div>
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_tab_is_called_what_its_page_is_called() {
        let name = |title: &str, url: &str| {
            tab_name(&BrowserTab {
                title: title.into(),
                url: url.into(),
                ..BrowserTab::default()
            })
        };
        assert_eq!(name(" Shop ", "http://localhost:3000/"), "Shop");
        assert_eq!(name("", "http://localhost:3000/cart?x=1"), "localhost:3000");
        assert_eq!(name("", ""), "New tab");
    }
}
