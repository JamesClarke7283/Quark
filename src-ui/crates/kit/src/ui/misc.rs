// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! Small shared pieces: loaders, key caps, empty states, panel headers.

use leptos::prelude::*;

/// The Quark loader: three quarks in orbit. Shown wherever Quark is busy.
#[component]
pub fn Quarks(
    /// Use the scheme's three accent colours instead of the text colour.
    #[prop(optional)]
    color: bool,
    #[prop(optional, into)] class: String,
) -> impl IntoView {
    let class = if color {
        format!("quarks quarks-color {class}")
    } else {
        format!("quarks {class}")
    };
    view! { <span class=class role="progressbar" aria-label="Working"><i></i><i></i><i></i></span> }
}

/// A plain circular activity indicator for small spaces.
#[component]
pub fn Spinner(#[prop(optional, into)] class: String) -> impl IntoView {
    view! { <span class=format!("spinner {class}") role="progressbar" aria-label="Loading"></span> }
}

/// A key chord shown as key caps: `Ctrl+Shift+P` becomes three caps.
#[component]
pub fn Kbd(#[prop(into)] keys: String) -> impl IntoView {
    // Apple's symbol notation has no separators; everything else uses "+".
    let parts: Vec<String> = if keys.contains('+') && keys.len() > 1 {
        let mut parts: Vec<String> = keys.split('+').map(str::to_owned).collect();
        // "Ctrl++" splits into trailing empties: restore the plus key.
        if parts.last().is_some_and(String::is_empty) {
            parts.retain(|part| !part.is_empty());
            parts.push("+".to_owned());
        }
        parts
    } else {
        keys.chars().map(|c| c.to_string()).collect()
    };
    view! {
        <span class="inline-flex items-center gap-0.5">
            {parts.into_iter().map(|part| view! { <kbd class="kbd">{part}</kbd> }).collect_view()}
        </span>
    }
}

/// What a panel shows when it has nothing to show: an icon, one line saying
/// what is missing, one saying what to do, and optionally an action.
#[component]
pub fn EmptyState(
    icon: &'static str,
    #[prop(into)] title: String,
    #[prop(optional, into)] hint: String,
    #[prop(optional)] children: Option<Children>,
) -> impl IntoView {
    view! {
        <div class="flex h-full min-h-0 flex-col items-center justify-center gap-2 px-6 py-8 text-center">
            <span class="icon text-[2.25rem] text-on-surface-variant/70" aria-hidden="true">{icon}</span>
            <p class="font-display text-base font-[720] text-on-surface">{title}</p>
            {(!hint.is_empty())
                .then(|| view! { <p class="max-w-[19rem] text-sm text-on-surface-variant text-balance">{hint}</p> })}
            {children.map(|children| view! { <div class="mt-2 flex flex-wrap justify-center gap-2">{children()}</div> })}
        </div>
    }
}

/// The title row of a side panel, with room for actions on the right.
#[component]
pub fn PanelHeader(
    #[prop(into)] title: Signal<String>,
    /// Shown after the title in a quieter voice (a count, a branch name).
    #[prop(optional, into)]
    detail: Signal<String>,
    #[prop(optional)] children: Option<Children>,
) -> impl IntoView {
    view! {
        <header class="flex h-11 flex-none items-center gap-1 pl-4 pr-2">
            <h2 class="min-w-0 truncate font-display text-base font-[760] tracking-[-0.01em]">{move || title.get()}</h2>
            <span class="min-w-0 flex-1 truncate pl-1 text-xs text-on-surface-variant tabular-nums">
                {move || detail.get()}
            </span>
            {children.map(|children| children())}
        </header>
    }
}

/// A collapsible group inside a panel ("Staged changes", "Variables").
#[component]
pub fn Section(
    #[prop(into)] title: Signal<String>,
    #[prop(optional, into)] count: Signal<Option<usize>>,
    /// Whether the section is expanded; toggled by clicking the title.
    open: RwSignal<bool>,
    /// Actions shown on the right of the title row.
    #[prop(optional)]
    actions: Option<ChildrenFn>,
    children: ChildrenFn,
) -> impl IntoView {
    view! {
        <section class="flex min-h-0 flex-col">
            <div class="group flex h-7 flex-none items-center gap-0.5 pr-1.5">
                <button
                    type="button"
                    class="state flex h-7 min-w-0 flex-1 items-center gap-0.5 rounded-sm pl-1.5 pr-2 text-left text-xs font-[640] text-on-surface-variant"
                    aria-expanded=move || if open.get() { "true" } else { "false" }
                    on:click=move |_| open.update(|open| *open = !*open)
                >
                    <span
                        class="icon text-[1.125rem] transition-transform duration-200"
                        style:transform=move || if open.get() { "rotate(90deg)" } else { "none" }
                        aria-hidden="true"
                    >
                        "chevron_right"
                    </span>
                    <span class="truncate">{move || title.get()}</span>
                    {move || {
                        count
                            .get()
                            .map(|count| view! { <span class="badge ml-1.5 bg-surface-container-highest text-on-surface-variant">{count}</span> })
                    }}
                </button>
                {actions.map(|actions| view! { <div class="flex items-center opacity-0 transition-opacity group-hover:opacity-100 group-focus-within:opacity-100">{actions()}</div> })}
            </div>
            <Show when=move || open.get()>{children()}</Show>
        </section>
    }
}
