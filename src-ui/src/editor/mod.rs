// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! What a file tab shows: the code editor, a Markdown preview, an image.

pub mod docs;
mod find;
mod image;
mod inlay;
mod intel;
mod minimap;
pub mod preview;
mod render;
mod rows;
pub mod view;

use leptos::prelude::*;
use quark_protocol::Language;
use quark_ui_kit::{
    prelude::*,
    util::{file_name, relative_path},
};

use docs::{Load, use_docs};

/// How a Markdown file is shown.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MarkdownMode {
    Source,
    Split,
    Preview,
}

/// The path of the file as crumbs, relative to the open folder.
#[component]
fn Breadcrumbs(path: String, children: Children) -> impl IntoView {
    let app = use_app();
    let root = app
        .workspace
        .with_untracked(|workspace| workspace.as_ref().map(|w| w.root.clone()))
        .unwrap_or_default();
    let relative = relative_path(&root, &path).to_owned();
    let parts: Vec<String> = relative
        .split(['/', '\\'])
        .filter(|part| !part.is_empty())
        .map(str::to_owned)
        .collect();
    let count = parts.len();
    view! {
        <div class="flex h-7 flex-none items-center gap-0.5 pl-3 pr-2 font-sans text-xs text-on-surface-variant">
            <div class="flex min-w-0 flex-1 items-center gap-0.5 overflow-hidden">
                {parts
                    .into_iter()
                    .enumerate()
                    .map(|(index, part)| {
                        let last = index + 1 == count;
                        view! {
                            <span class=if last { "truncate font-[620] text-on-surface" } else { "truncate" }>{part}</span>
                            {(!last).then(|| view! { <span class="icon text-[0.875rem] opacity-60" aria-hidden="true">"chevron_right"</span> })}
                        }
                    })
                    .collect_view()}
            </div>
            {children()}
        </div>
    }
}

/// The view for a file tab.
#[component]
pub fn FileView(path: String) -> impl IntoView {
    let app = use_app();
    let docs = use_docs();
    let handle = docs.open(&path);
    let is_markdown = Language::from_path(&path) == Language::Markdown;
    let mode = RwSignal::new(MarkdownMode::Source);
    let path = StoredValue::new(path);

    // Images, binary files and failed loads have no text cursor to show in
    // the status bar.
    Effect::new(move |_| {
        if handle.load.get() != Load::Text
            && app.active_path_untracked().as_deref() == Some(path.get_value().as_str())
            && app.cursor.with_untracked(Option::is_some)
        {
            app.cursor.set(None);
        }
    });

    view! {
        {move || match handle.load.get() {
            Load::Loading => view! { <div class="grid min-h-0 flex-1 place-items-center"><Quarks color=true class="size-6" /></div> }.into_any(),
            Load::Failed(message) => {
                view! { <EmptyState icon="error" title="This file could not be opened" hint=message /> }.into_any()
            }
            Load::Unsupported(message) => {
                let name = file_name(&path.get_value()).to_owned();
                view! {
                    <EmptyState icon="draft" title=format!("{name} is not text") hint=message>
                        <Button
                            label="Open with the default application"
                            icon="open_in_new"
                            on_click=move |_| {
                                let path = path.get_value();
                                spawn(async move {
                                    _ = api::open_external(&path).await;
                                });
                            }
                        />
                    </EmptyState>
                }
                    .into_any()
            }
            Load::Image => view! { <image::ImageView path=path.get_value() /> }.into_any(),
            Load::Text => {
                view! {
                    <Breadcrumbs path=path.get_value()>
                        {is_markdown
                            .then(|| {
                                view! {
                                    <Segmented
                                        value=mode
                                        options=vec![
                                            (MarkdownMode::Source, "Source", "code"),
                                            (MarkdownMode::Split, "Side by side", "splitscreen_right"),
                                            (MarkdownMode::Preview, "Preview", "preview"),
                                        ]
                                        icons_only=true
                                        on_change=move |next| mode.set(next)
                                    />
                                }
                            })}
                    </Breadcrumbs>
                    <div class="flex min-h-0 flex-1">
                        <Show when=move || mode.get() != MarkdownMode::Preview>
                            <view::CodeEditor path=path.get_value() handle=handle />
                        </Show>
                        <Show when=move || is_markdown && mode.get() != MarkdownMode::Source>
                            <preview::MarkdownPreview path=path.get_value() handle=handle split=Signal::derive(move || mode.get() == MarkdownMode::Split) />
                        </Show>
                    </div>
                }
                    .into_any()
            }
        }}
    }
}
