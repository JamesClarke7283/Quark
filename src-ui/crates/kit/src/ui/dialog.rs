// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! Modal dialogs: confirmations and one-line prompts.
//!
//! Dialogs interrupt, so they are reserved for decisions that cannot be
//! undone (deleting, discarding) and for input that an action needs (a new
//! file's name). Everything else uses inline UI or a snackbar.

use crate::util::Handler;
use leptos::{html, prelude::*};

use super::button::ButtonKind;
use crate::state::{App, use_app};

#[derive(Clone)]
pub struct DialogInput {
    pub label: String,
    pub value: RwSignal<String>,
    pub placeholder: String,
    /// Returns a message when the value is not acceptable.
    pub validate: Option<Handler<String, Option<String>>>,
    /// Select only the part before the extension when the dialog opens
    /// (renaming files).
    pub select_stem: bool,
    /// Allow submitting an empty string (e.g. clearing an optional setting).
    pub allow_empty: bool,
}

#[derive(Clone)]
pub struct DialogButton {
    pub label: String,
    pub kind: ButtonKind,
    /// The button Enter activates; it is disabled while the input is invalid.
    pub primary: bool,
    /// Receives the input's value (empty when there is no input).
    pub run: Handler<String>,
}

#[derive(Clone)]
pub struct DialogState {
    pub icon: &'static str,
    pub title: String,
    pub message: String,
    pub input: Option<DialogInput>,
    /// Shown right to left: the last one is the main action.
    pub buttons: Vec<DialogButton>,
}

impl DialogButton {
    pub fn new(
        label: impl Into<String>,
        kind: ButtonKind,
        run: impl Fn(String) + Send + Sync + 'static,
    ) -> Self {
        Self {
            label: label.into(),
            kind,
            primary: false,
            run: Handler::new(run),
        }
    }
    pub fn primary(mut self) -> Self {
        self.primary = true;
        self
    }
    /// A button that only closes the dialog.
    pub fn cancel() -> Self {
        Self::new("Cancel", ButtonKind::Text, |_| {})
    }
}

/// Ask the user to confirm an action. `confirm_label` names the action
/// ("Delete file"); `danger` styles it as destructive.
pub fn confirm(
    app: App,
    title: impl Into<String>,
    message: impl Into<String>,
    confirm_label: impl Into<String>,
    danger: bool,
    on_confirm: impl Fn() + Send + Sync + 'static,
) {
    let kind = if danger {
        ButtonKind::Danger
    } else {
        ButtonKind::Filled
    };
    app.dialog.set(Some(DialogState {
        icon: if danger { "warning" } else { "" },
        title: title.into(),
        message: message.into(),
        input: None,
        buttons: vec![
            DialogButton::cancel(),
            DialogButton::new(confirm_label, kind, move |_| on_confirm()).primary(),
        ],
    }));
}

/// Ask for one line of text.
pub fn prompt(
    app: App,
    title: impl Into<String>,
    label: impl Into<String>,
    initial: impl Into<String>,
    confirm_label: impl Into<String>,
    validate: Option<Handler<String, Option<String>>>,
    on_submit: impl Fn(String) + Send + Sync + 'static,
) {
    prompt_with(
        app,
        title,
        label,
        initial,
        confirm_label,
        validate,
        false,
        on_submit,
    );
}

/// Ask for one line of text that may be left empty (for example, to clear a
/// condition).
pub fn prompt_optional(
    app: App,
    title: impl Into<String>,
    label: impl Into<String>,
    initial: impl Into<String>,
    confirm_label: impl Into<String>,
    validate: Option<Handler<String, Option<String>>>,
    on_submit: impl Fn(String) + Send + Sync + 'static,
) {
    prompt_with(
        app,
        title,
        label,
        initial,
        confirm_label,
        validate,
        true,
        on_submit,
    );
}

#[allow(clippy::too_many_arguments)]
fn prompt_with(
    app: App,
    title: impl Into<String>,
    label: impl Into<String>,
    initial: impl Into<String>,
    confirm_label: impl Into<String>,
    validate: Option<Handler<String, Option<String>>>,
    allow_empty: bool,
    on_submit: impl Fn(String) + Send + Sync + 'static,
) {
    let initial = initial.into();
    app.dialog.set(Some(DialogState {
        icon: "",
        title: title.into(),
        message: String::new(),
        input: Some(DialogInput {
            label: label.into(),
            select_stem: !allow_empty && initial.contains('.'),
            allow_empty,
            // Prompts are often opened from a menu, whose scope ends as it
            // closes; the dialog's text must outlive it.
            value: app.lasting(|| RwSignal::new(initial)),
            placeholder: String::new(),
            validate,
        }),
        buttons: vec![
            DialogButton::cancel(),
            DialogButton::new(confirm_label, ButtonKind::Filled, on_submit).primary(),
        ],
    }));
}

/// Renders the open dialog. Mount once, at the root.
#[component]
pub fn DialogHost() -> impl IntoView {
    let app = use_app();
    view! {
        {move || app.dialog.get().map(|dialog| view! { <OpenDialog dialog=dialog /> })}
    }
}

#[component]
fn OpenDialog(dialog: DialogState) -> impl IntoView {
    let app = use_app();
    let input_ref = NodeRef::<html::Input>::new();
    let primary_ref = NodeRef::<html::Button>::new();
    let close = move || app.dialog.set(None);

    let input = dialog.input.clone();
    let value = input.as_ref().map(|input| input.value);
    // The handlers are kept in this view's own scope while it is shown.
    let validate = input
        .as_ref()
        .and_then(|input| input.validate.clone())
        .map(StoredValue::new);
    let problem = Memo::new(move |_| match (value, validate) {
        (Some(value), Some(validate)) => validate.with_value(|validate| validate.run(value.get())),
        _ => None,
    });
    let allow_empty = input.as_ref().is_some_and(|input| input.allow_empty);
    let blocked = Memo::new(move |_| {
        problem.get().is_some()
            || (!allow_empty
                && value.is_some_and(|value| value.with(|text| text.trim().is_empty())))
    });

    let select_stem = input.as_ref().is_some_and(|input| input.select_stem);
    Effect::new(move |_| {
        if let Some(element) = input_ref.get() {
            _ = element.focus();
            let text = element.value();
            let end = if select_stem {
                text.rfind('.')
                    .filter(|index| *index > 0)
                    .unwrap_or(text.len())
            } else {
                text.len()
            };
            // Selection offsets are UTF-16 code units.
            let end = text[..end].encode_utf16().count() as u32;
            _ = element.set_selection_range(0, end);
        } else if let Some(button) = primary_ref.get() {
            _ = button.focus();
        }
    });

    let primary = dialog
        .buttons
        .iter()
        .find(|button| button.primary)
        .map(|button| StoredValue::new(button.run.clone()));
    let submit = move || {
        if blocked.get_untracked() {
            return;
        }
        if let Some(run) = primary {
            let text = value.map(|value| value.get_untracked()).unwrap_or_default();
            // Closing ends this view's scope: take the handler out first.
            let run = run.get_value();
            close();
            run.run(text);
        }
    };

    let buttons = dialog
        .buttons
        .iter()
        .map(|button| {
            let run = StoredValue::new(button.run.clone());
            let is_primary = button.primary;
            let class = match button.kind {
                ButtonKind::Filled => "btn btn-filled",
                ButtonKind::Tonal => "btn btn-tonal",
                ButtonKind::Surface => "btn btn-surface",
                ButtonKind::Outlined => "btn btn-outlined",
                ButtonKind::Text => "btn btn-text",
                ButtonKind::Danger => "btn btn-danger",
            };
            let node = if is_primary {
                primary_ref
            } else {
                NodeRef::new()
            };
            view! {
                <button
                    type="button"
                    node_ref=node
                    class=class
                    disabled=move || is_primary && blocked.get()
                    on:click=move |_| {
                        let text = value.map(|value| value.get_untracked()).unwrap_or_default();
                        let run = run.get_value();
                        close();
                        run.run(text);
                    }
                >
                    {button.label.clone()}
                </button>
            }
        })
        .collect_view();

    view! {
        <div
            class="scrim"
            on:pointerdown=move |event| {
                // Only a press on the scrim itself dismisses.
                if event.target() == event.current_target() {
                    close();
                }
            }
            on:keydown=move |event| {
                match event.key().as_str() {
                    "Escape" => {
                        event.stop_propagation();
                        close();
                    }
                    "Enter" => {
                        event.prevent_default();
                        event.stop_propagation();
                        submit();
                    }
                    _ => event.stop_propagation(),
                }
            }
        >
            <div class="dialog w-[26rem] p-6" role="alertdialog" aria-modal="true" aria-labelledby="dialog-title">
                {(!dialog.icon.is_empty())
                    .then(|| view! { <span class="icon mb-3 text-[1.75rem] text-error" aria-hidden="true">{dialog.icon}</span> })}
                <h2 id="dialog-title" class="font-display text-xl font-[760] tracking-[-0.01em]">{dialog.title.clone()}</h2>
                {(!dialog.message.is_empty())
                    .then(|| view! { <p class="selectable mt-2 whitespace-pre-wrap text-base text-on-surface-variant [overflow-wrap:anywhere]">{dialog.message.clone()}</p> })}
                {input
                    .map(|input| {
                        let value = input.value;
                        view! {
                            <label class="mt-4 block">
                                <span class="mb-1.5 block text-xs font-[620] text-on-surface-variant">{input.label}</span>
                                <span class="field h-10" data-invalid=move || problem.get().map(|_| "")>
                                    <input
                                        node_ref=input_ref
                                        type="text"
                                        spellcheck="false"
                                        autocomplete="off"
                                        placeholder=input.placeholder
                                        prop:value=move || value.get()
                                        on:input=move |event| value.set(event_target_value(&event))
                                    />
                                </span>
                                <span class="mt-1.5 block min-h-4 text-xs text-error">{move || problem.get()}</span>
                            </label>
                        }
                    })}
                <div class="mt-6 flex justify-end gap-2">{buttons}</div>
            </div>
        </div>
    }
}
