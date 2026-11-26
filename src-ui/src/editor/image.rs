// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! The image viewer.

use leptos::prelude::*;
use quark_protocol::fs::FileBytes;
use quark_ui_kit::{
    prelude::*,
    util::{file_name, format_bytes},
};

#[component]
pub fn ImageView(path: String) -> impl IntoView {
    let app = use_app();
    let file = RwSignal::new(None::<Result<FileBytes, String>>);
    // `None` fits the image to the window; otherwise a zoom factor.
    let zoom = RwSignal::new(None::<f64>);
    let load = {
        let path = path.clone();
        move || {
            let path = path.clone();
            spawn(async move {
                file.try_set(Some(
                    api::fs_read_bytes(&path)
                        .await
                        .map_err(|error| error.message),
                ));
            });
        }
    };
    load();
    // Show the new picture when the file changes on disk.
    {
        let path = path.clone();
        let load = load.clone();
        let fs_seen = StoredValue::new(app.fs_changed.with_untracked(|log| log.serial()));
        Effect::new(move |_| {
            let mut seen = fs_seen.get_value();
            let changed = app.fs_changed.with(|log| log.since(&mut seen));
            fs_seen.set_value(seen);
            if changed.iter().any(|item| item == &path) {
                load();
            }
        });
    }
    let step = move |factor: f64| {
        zoom.update(|zoom| *zoom = Some((zoom.unwrap_or(1.0) * factor).clamp(0.05, 32.0)))
    };
    let name = file_name(&path).to_owned();

    view! {
        {move || match file.get() {
            None => view! { <div class="grid min-h-0 flex-1 place-items-center"><Quarks color=true class="size-6" /></div> }.into_any(),
            Some(Err(message)) => view! { <EmptyState icon="image" title="This image could not be shown" hint=message /> }.into_any(),
            Some(Ok(image)) => {
                let source = format!("data:{};base64,{}", image.meta.mime, image.base64);
                let facts = match (image.width, image.height) {
                    (Some(width), Some(height)) => format!("{width} × {height}, {}", format_bytes(image.meta.size)),
                    _ => format_bytes(image.meta.size),
                };
                let natural_width = image.width;
                view! {
                    <div class="flex h-9 flex-none items-center gap-1 pl-4 pr-2 text-xs text-on-surface-variant">
                        <span class="font-[620] text-on-surface">{name.clone()}</span>
                        <span class="flex-1 pl-2 tabular-nums">{facts}</span>
                        <span class="w-12 text-right tabular-nums">
                            {move || zoom.get().map_or_else(|| "Fit".to_owned(), |zoom| format!("{:.0}%", zoom * 100.0))}
                        </span>
                        <IconButton icon="zoom_out" label="Zoom out" small=true on_click=move |_| step(1.0 / 1.25) />
                        <IconButton icon="zoom_in" label="Zoom in" small=true on_click=move |_| step(1.25) />
                        <IconButton icon="fit_screen" label="Fit to window" small=true on_click=move |_| zoom.set(None) />
                        <button type="button" class="btn btn-text btn-sm" on:click=move |_| zoom.set(Some(1.0))>"100%"</button>
                    </div>
                    <div
                        class="checkerboard grid min-h-0 flex-1 place-items-center overflow-auto p-6"
                        on:wheel=move |event| {
                            if event.ctrl_key() || event.meta_key() {
                                event.prevent_default();
                                step(if event.delta_y() < 0.0 { 1.1 } else { 1.0 / 1.1 });
                            }
                        }
                    >
                        <img
                            src=source
                            alt=name.clone()
                            draggable="false"
                            class="rounded-xs shadow-2"
                            style=move || match (zoom.get(), natural_width) {
                                (None, _) => "max-width:100%;max-height:100%;object-fit:contain".to_owned(),
                                (Some(zoom), Some(width)) => format!("width:{:.0}px;max-width:none", f64::from(width) * zoom),
                                (Some(zoom), None) => format!("zoom:{zoom}"),
                            }
                        />
                    </div>
                }
                    .into_any()
            }
        }}
    }
}
