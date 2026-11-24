// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! The Quark mark, drawn in the current theme.

use leptos::prelude::*;

/// The logo without its app-icon background: the ring in the text colour,
/// the three quarks in the scheme's accent roles, so it follows the accent
/// the user picked. `size` is in rem.
#[component]
pub fn Logo(
    #[prop(default = 1.5)] size: f32,
    #[prop(optional, into)] class: String,
) -> impl IntoView {
    view! {
        <svg
            class=class
            style=format!("width:{size}rem;height:{size}rem;flex:none")
            viewBox="76 68 380 380"
            role="img"
            aria-label="Quark"
        >
            <g fill="none" stroke="currentColor" stroke-width="38" stroke-linecap="round">
                <circle cx="252" cy="244" r="146" />
                <path d="M316 308 416 408" />
            </g>
            <circle cx="246" cy="183" r="29" style="fill:var(--color-primary)" />
            <circle cx="200.1" cy="262.5" r="29" style="fill:var(--color-tertiary)" />
            <circle cx="291.9" cy="262.5" r="29" style="fill:var(--color-secondary)" />
        </svg>
    }
}
