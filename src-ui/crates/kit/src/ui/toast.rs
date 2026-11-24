// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! Snackbars: brief messages about something that just happened.

use crate::util::Handler;
use leptos::prelude::*;

use crate::state::use_app;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToastKind {
    Info,
    Success,
    Warning,
    Error,
}

#[derive(Clone)]
pub struct Toast {
    /// Assigned when shown.
    pub id: u32,
    pub kind: ToastKind,
    pub message: String,
    /// An optional action: its label and what it does.
    pub action: Option<(String, Handler<()>)>,
    /// How long it stays; 0 keeps it until dismissed.
    pub duration_ms: u32,
}

impl Toast {
    pub fn info(message: impl Into<String>) -> Self {
        Self {
            id: 0,
            kind: ToastKind::Info,
            message: message.into(),
            action: None,
            duration_ms: 4000,
        }
    }
    pub fn success(message: impl Into<String>) -> Self {
        Self {
            kind: ToastKind::Success,
            ..Self::info(message)
        }
    }
    pub fn warning(message: impl Into<String>) -> Self {
        Self {
            kind: ToastKind::Warning,
            duration_ms: 7000,
            ..Self::info(message)
        }
    }
    /// Errors stay longer: they usually need reading.
    pub fn error(message: impl Into<String>) -> Self {
        Self {
            kind: ToastKind::Error,
            duration_ms: 9000,
            ..Self::info(message)
        }
    }
    pub fn action(
        mut self,
        label: impl Into<String>,
        run: impl Fn() + Send + Sync + 'static,
    ) -> Self {
        self.action = Some((label.into(), Handler::new(move |()| run())));
        self.duration_ms = self.duration_ms.max(8000);
        self
    }
    pub fn sticky(mut self) -> Self {
        self.duration_ms = 0;
        self
    }
}

/// Renders the snackbar stack. Mount once, at the root.
#[component]
pub fn ToastHost() -> impl IntoView {
    let app = use_app();
    view! {
        <div class="pointer-events-none fixed inset-x-0 bottom-9 z-[300] flex flex-col items-center gap-2 px-4" aria-live="polite">
            <For each=move || app.toasts.get() key=|toast| toast.id let:toast>
                {
                    let id = toast.id;
                    let dismiss = move |_| app.toasts.update(|list| list.retain(|toast| toast.id != id));
                    let (surface, icon) = match toast.kind {
                        ToastKind::Info => ("bg-inverse-surface text-inverse-on-surface", ""),
                        ToastKind::Success => ("bg-inverse-surface text-inverse-on-surface", "check_circle"),
                        ToastKind::Warning => ("bg-warning-container text-on-warning-container", "warning"),
                        ToastKind::Error => ("bg-error-container text-on-error-container", "error"),
                    };
                    let action = toast.action.clone();
                    view! {
                        <div
                            class=format!(
                                "pointer-events-auto flex max-w-[44rem] animate-slide-up items-start gap-2.5 rounded-lg py-2 pl-3.5 pr-1.5 shadow-3 {surface}",
                            )
                            role=if toast.kind == ToastKind::Error { "alert" } else { "status" }
                        >
                            {(!icon.is_empty())
                                .then(|| view! { <span class="icon icon-fill mt-0.5 text-[1.125rem]" aria-hidden="true">{icon}</span> })}
                            <p class="selectable min-w-0 flex-1 whitespace-pre-wrap py-0.5 text-sm [overflow-wrap:anywhere]">
                                {toast.message.clone()}
                            </p>
                            {action
                                .map(|(label, run)| {
                                    view! {
                                        <button
                                            type="button"
                                            class="btn btn-text btn-sm text-current underline-offset-2 hover:underline"
                                            on:click=move |event| {
                                                run.run(());
                                                dismiss(event);
                                            }
                                        >
                                            {label}
                                        </button>
                                    }
                                })}
                            <button type="button" class="icon-btn icon-btn-sm text-current" aria-label="Dismiss" on:click=dismiss>
                                <span class="icon" aria-hidden="true">"close"</span>
                            </button>
                        </div>
                    }
                }
            </For>
        </div>
    }
}
