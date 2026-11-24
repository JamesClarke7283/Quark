// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! The panels that live in the docks.

mod explorer;

use leptos::prelude::*;
use quark_protocol::settings::PanelId;
use quark_ui_kit::prelude::*;

/// The view of a panel.
pub fn view(panel: PanelId) -> AnyView {
    match panel {
        PanelId::Explorer => view! { <explorer::Explorer /> }.into_any(),
        other => view! { <Placeholder panel=other /> }.into_any(),
    }
}

/// Stands in for a panel whose view is not linked in.
#[component]
fn Placeholder(panel: PanelId) -> impl IntoView {
    view! {
        <PanelHeader title=panel.title() />
        <EmptyState icon=panel.icon() title=panel.title() hint="This panel is not available in this build." />
    }
}

/// The "Providers" page of the settings.
pub fn providers_view() -> AnyView {
    view! {
        <EmptyState
            icon="hub"
            title="Providers"
            hint="Assistant providers are not available in this build."
        />
    }
    .into_any()
}
