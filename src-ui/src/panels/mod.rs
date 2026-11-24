// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! The panels that live in the docks.

mod explorer;
mod outline;
pub mod problems;
mod scm;
mod search;
pub mod testing;

use leptos::prelude::*;
use quark_protocol::settings::PanelId;
use quark_ui_kit::prelude::*;

/// The view of a panel.
pub fn view(panel: PanelId) -> AnyView {
    match panel {
        PanelId::Explorer => view! { <explorer::Explorer /> }.into_any(),
        PanelId::Search => view! { <search::SearchPanel /> }.into_any(),
        PanelId::SourceControl => view! { <scm::SourceControl /> }.into_any(),
        PanelId::Testing => view! { <testing::TestingPanel /> }.into_any(),
        PanelId::Outline => view! { <outline::OutlinePanel /> }.into_any(),
        PanelId::Debug => view! { <crate::debugger::DebugPanel /> }.into_any(),
        PanelId::DebugConsole => view! { <crate::debugger::DebugConsolePanel /> }.into_any(),
        PanelId::Problems => view! { <problems::ProblemsPanel /> }.into_any(),
        PanelId::Terminal => view! { <crate::terminal::TerminalPanel /> }.into_any(),
        PanelId::RunLog => view! { <crate::terminal::RunLogPanel /> }.into_any(),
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
