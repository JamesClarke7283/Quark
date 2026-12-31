// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! The settings. Every change applies immediately and is saved; there is no
//! "Apply" button.

use leptos::{ev, html, prelude::*};
use quark_protocol::{
    ai::{AiMode, ApprovalPolicy},
    lang::ServerState,
    settings::{
        AutoSave, ColorStyle, Contrast, GitSettings, SearchEngine, Settings, ThemeMode, WordWrap,
        search_address,
    },
};
use quark_theme::FLAVORS;
use quark_ui_kit::{
    keys::Chord,
    prelude::*,
    ui::{button::ButtonKind, color_picker::ColorPicker, field::TextArea},
};

const SECTIONS: [(SettingsSection, &str, &str); 12] = [
    (SettingsSection::Appearance, "Appearance", "palette"),
    (SettingsSection::Editor, "Editor", "edit_square"),
    (SettingsSection::Terminal, "Terminal", "terminal"),
    (SettingsSection::Files, "Files", "folder"),
    (SettingsSection::Languages, "Languages", "code_blocks"),
    (SettingsSection::Browser, "Browser", "travel_explore"),
    (
        SettingsSection::SourceControl,
        "Source control",
        "account_tree",
    ),
    (SettingsSection::Assistant, "Assistant", "auto_awesome"),
    (SettingsSection::Providers, "Providers", "hub"),
    (SettingsSection::Mcp, "MCP servers", "extension"),
    (SettingsSection::Skills, "Skills", "menu_book"),
    (SettingsSection::Keyboard, "Keyboard", "keyboard"),
];

/// One setting: what it is, a sentence about it, and its control.
#[component]
fn Setting(
    #[prop(into)] title: String,
    #[prop(optional, into)] description: String,
    /// Put the control below the text instead of beside it.
    #[prop(optional)]
    stacked: bool,
    children: Children,
) -> impl IntoView {
    view! {
        <div class=if stacked { "flex flex-col gap-2.5 py-3" } else { "flex items-center gap-6 py-3" }>
            <div class="min-w-0 flex-1">
                <p class="text-sm font-[620]">{title}</p>
                {(!description.is_empty())
                    .then(|| view! { <p class="mt-0.5 text-xs text-on-surface-variant text-pretty">{description}</p> })}
            </div>
            <div class=if stacked { "min-w-0" } else { "flex flex-none items-center gap-2" }>{children()}</div>
        </div>
    }
}

#[component]
fn Group(#[prop(into)] title: String, children: Children) -> impl IntoView {
    view! {
        <section class="mb-5">
            <h3 class="mb-1 font-display text-base font-[760]">{title}</h3>
            <div class="divide-y divide-hairline rounded-xl bg-surface-container px-4">{children()}</div>
        </section>
    }
}

/// An on/off setting bound to a field of [`Settings`].
fn toggle(
    app: App,
    title: &'static str,
    description: &'static str,
    get: fn(&Settings) -> bool,
    set: fn(&mut Settings, bool),
) -> impl IntoView {
    view! {
        <Setting title=title description=description>
            <Switch
                checked=Signal::derive(move || app.settings.with(get))
                label=title
                on_change=move |value| app.update_settings(|settings| set(settings, value))
            />
        </Setting>
    }
}

/// A text setting, saved when the field loses focus or Enter is pressed.
fn text(
    app: App,
    title: &'static str,
    description: &'static str,
    placeholder: &'static str,
    get: fn(&Settings) -> String,
    set: fn(&mut Settings, String),
) -> impl IntoView {
    let value = RwSignal::new(app.settings.with_untracked(get));
    let commit = move || {
        let text = value.get_untracked();
        if app.settings.with_untracked(get) != text {
            app.update_settings(|settings| set(settings, text));
        }
    };
    view! {
        <Setting title=title description=description>
            <span on:focusout=move |_| commit()>
                <TextField
                    value=value
                    placeholder=placeholder
                    label=title
                    class="w-64"
                    on_enter=move |_: String| commit()
                />
            </span>
        </Setting>
    }
}

/// A number setting with a slider and its current value.
fn number(
    app: App,
    title: &'static str,
    description: &'static str,
    (min, max, step): (f64, f64, f64),
    format: fn(f64) -> String,
    get: fn(&Settings) -> f64,
    set: fn(&mut Settings, f64),
) -> impl IntoView {
    let live = RwSignal::new(app.settings.with_untracked(get));
    Effect::new(move |_| live.set(app.settings.with(get)));
    view! {
        <Setting title=title description=description>
            <span class="w-14 text-right text-sm text-on-surface-variant tabular-nums">{move || format(live.get())}</span>
            <span class="w-44">
                <Slider
                    value=live
                    min=min
                    max=max
                    step=step
                    label=title
                    on_input=move |value| live.set(value)
                    on_commit=move |value| app.update_settings(|settings| set(settings, value))
                />
            </span>
        </Setting>
    }
}

#[component]
fn Appearance() -> impl IntoView {
    let app = use_app();
    let accent = Memo::new(move |_| {
        app.settings
            .with(|settings| settings.theme.accent.to_ascii_uppercase())
    });
    let is_custom = Memo::new(move |_| !FLAVORS.iter().any(|flavor| flavor.hex == accent.get()));
    let picker_open = RwSignal::new(is_custom.get_untracked());
    let set_accent = move |hex: String| app.settings.update(|settings| settings.theme.accent = hex);

    view! {
        <Group title="Theme">
            <Setting title="Mode" description="Follow the system, or always use a light or a dark theme.">
                <Segmented
                    value=Signal::derive(move || app.settings.with(|settings| settings.theme.mode))
                    options=vec![
                        (ThemeMode::System, "System", "brightness_auto"),
                        (ThemeMode::Light, "Light", "light_mode"),
                        (ThemeMode::Dark, "Dark", "dark_mode"),
                    ]
                    on_change=move |mode| app.update_settings(|settings| settings.theme.mode = mode)
                />
            </Setting>
            <Setting
                title="Accent"
                description="Every colour in Quark is derived from this one. The six presets are named after the flavours of quark."
                stacked=true
            >
                <div class="flex flex-wrap items-start gap-3">
                    {FLAVORS
                        .iter()
                        .map(|flavor| {
                            let hex = flavor.hex;
                            let selected = move || accent.get() == hex;
                            view! {
                                <button
                                    type="button"
                                    class="group flex w-14 flex-col items-center gap-1.5 text-xs text-on-surface-variant"
                                    aria-pressed=move || if selected() { "true" } else { "false" }
                                    on:click=move |_| {
                                        picker_open.set(false);
                                        app.update_settings(|settings| settings.theme.accent = hex.to_owned());
                                    }
                                >
                                    <span
                                        class="grid size-11 place-items-center rounded-full text-white transition-[border-radius,box-shadow] duration-300 group-aria-pressed:rounded-[0.875rem] group-aria-pressed:shadow-[0_0_0_2px_var(--color-surface-container),0_0_0_4px_var(--color-primary)]"
                                        style=format!("background:{hex}")
                                    >
                                        <span
                                            class="icon text-[1.25rem] transition-opacity duration-200"
                                            style:opacity=move || if selected() { "1" } else { "0" }
                                            aria-hidden="true"
                                        >
                                            "check"
                                        </span>
                                    </span>
                                    <span class="group-aria-pressed:font-[640] group-aria-pressed:text-on-surface">{flavor.name}</span>
                                </button>
                            }
                        })
                        .collect_view()}
                    <button
                        type="button"
                        class="group flex w-14 flex-col items-center gap-1.5 text-xs text-on-surface-variant"
                        aria-pressed=move || if is_custom.get() || picker_open.get() { "true" } else { "false" }
                        aria-expanded=move || if picker_open.get() { "true" } else { "false" }
                        on:click=move |_| picker_open.update(|open| *open = !*open)
                    >
                        <span
                            class="grid size-11 place-items-center rounded-full bg-surface-container-highest text-on-surface-variant transition-[border-radius,box-shadow] duration-300 group-aria-pressed:rounded-[0.875rem] group-aria-pressed:shadow-[0_0_0_2px_var(--color-surface-container),0_0_0_4px_var(--color-primary)]"
                            style:background=move || is_custom.get().then(|| accent.get())
                        >
                            <span class="icon text-[1.25rem]" class:text-white=move || is_custom.get() aria-hidden="true">"colorize"</span>
                        </span>
                        <span class="group-aria-pressed:font-[640] group-aria-pressed:text-on-surface">"Custom"</span>
                    </button>
                </div>
                <Show when=move || picker_open.get()>
                    <div class="mt-3 w-72 animate-slide-up rounded-xl bg-surface-container-high p-3">
                        <ColorPicker
                            value=Signal::derive(move || app.settings.with(|settings| settings.theme.accent.clone()))
                            on_change=set_accent
                            on_commit=move |_: String| app.save_settings()
                        />
                    </div>
                </Show>
            </Setting>
            <Setting title="Colour style" description="How strongly the accent colours the interface.">
                <Segmented
                    value=Signal::derive(move || app.settings.with(|settings| settings.theme.style))
                    options=ColorStyle::ALL.iter().map(|style| (*style, style.label(), "")).collect()
                    on_change=move |style| app.update_settings(|settings| settings.theme.style = style)
                />
            </Setting>
            <Setting title="Contrast" description="Higher contrast makes text and controls stand out more.">
                <Segmented
                    value=Signal::derive(move || app.settings.with(|settings| settings.theme.contrast))
                    options=vec![
                        (Contrast::Standard, "Standard", ""),
                        (Contrast::Medium, "Medium", ""),
                        (Contrast::High, "High", ""),
                    ]
                    on_change=move |contrast| app.update_settings(|settings| settings.theme.contrast = contrast)
                />
            </Setting>
        </Group>
        <Group title="Interface">
            {number(
                app,
                "Zoom",
                "The size of everything in the window.",
                (70.0, 160.0, 5.0),
                |value| format!("{value:.0}%"),
                |settings| f64::from(settings.theme.zoom) * 100.0,
                |settings, value| settings.theme.zoom = (value / 100.0) as f32,
            )}
            {text(
                app,
                "Interface font",
                "A font installed on this computer. Leave empty for the bundled typeface, Recursive.",
                "Recursive",
                |settings| settings.theme.ui_font.clone(),
                |settings, value| settings.theme.ui_font = value.trim().to_owned(),
            )}
            {toggle(
                app,
                "Reduce motion",
                "Turn off animations. Quark also honours the system's reduced-motion setting.",
                |settings| settings.theme.reduce_motion,
                |settings, value| settings.theme.reduce_motion = value,
            )}
            <Setting
                title="Panel layout"
                description="Panels can be dragged between the left, right and bottom docks by their icons. This puts them all back."
            >
                <Button
                    label="Reset panel layout"
                    kind=ButtonKind::Tonal
                    icon="restart_alt"
                    on_click=move |_| {
                        app.exec("view.resetLayout");
                    }
                />
            </Setting>
        </Group>
    }
}

#[component]
fn Editor() -> impl IntoView {
    let app = use_app();
    view! {
        <Group title="Text">
            {text(
                app,
                "Font",
                "A monospaced font installed on this computer. Leave empty for the bundled Recursive Mono.",
                "Recursive Mono",
                |settings| settings.editor.font_family.clone(),
                |settings, value| settings.editor.font_family = value.trim().to_owned(),
            )}
            {number(
                app,
                "Font size",
                "",
                (9.0, 28.0, 0.5),
                |value| format!("{value} px"),
                |settings| f64::from(settings.editor.font_size),
                |settings, value| settings.editor.font_size = value as f32,
            )}
            {number(
                app,
                "Line height",
                "Relative to the font size.",
                (1.1, 2.2, 0.05),
                |value| format!("{value:.2}"),
                |settings| f64::from(settings.editor.line_height),
                |settings, value| settings.editor.line_height = value as f32,
            )}
            {toggle(
                app,
                "Ligatures",
                "Draw sequences such as -> and != as single glyphs.",
                |settings| settings.editor.ligatures,
                |settings, value| settings.editor.ligatures = value,
            )}
            {toggle(
                app,
                "Cursive comments",
                "Set comments in Recursive's cursive italic.",
                |settings| settings.editor.cursive_comments,
                |settings, value| settings.editor.cursive_comments = value,
            )}
        </Group>
        <Group title="Indentation">
            <Setting title="Tab size" description="Width of a tab, and of one indentation step.">
                <Segmented
                    value=Signal::derive(move || app.settings.with(|settings| settings.editor.tab_size))
                    options=vec![(2u8, "2", ""), (4u8, "4", ""), (8u8, "8", "")]
                    on_change=move |size| app.update_settings(|settings| settings.editor.tab_size = size)
                />
            </Setting>
            {toggle(
                app,
                "Indent with spaces",
                "Insert spaces when you press Tab.",
                |settings| settings.editor.insert_spaces,
                |settings, value| settings.editor.insert_spaces = value,
            )}
            {toggle(
                app,
                "Detect indentation",
                "Use what a file already uses instead of the two settings above.",
                |settings| settings.editor.detect_indentation,
                |settings, value| settings.editor.detect_indentation = value,
            )}
            {toggle(
                app,
                "Indent automatically",
                "Keep the indentation of the previous line and indent after an opening bracket.",
                |settings| settings.editor.auto_indent,
                |settings, value| settings.editor.auto_indent = value,
            )}
            {toggle(
                app,
                "Close brackets and quotes",
                "Typing an opening bracket or quote inserts its partner.",
                |settings| settings.editor.auto_close_brackets,
                |settings, value| settings.editor.auto_close_brackets = value,
            )}
        </Group>
        <Group title="Display">
            {toggle(app, "Line numbers", "", |settings| settings.editor.line_numbers, |settings, value| settings.editor.line_numbers = value)}
            <Setting
                title="Wrap long lines"
                description="Continue a line that is wider than the editor on the next row. \u{201c}Prose\u{201d} does so in Markdown and plain text. Alt+Z switches it for the file you are in."
            >
                <Segmented
                    value=Signal::derive(move || app.settings.with(|settings| settings.editor.word_wrap))
                    options=vec![(WordWrap::Off, "Off", ""), (WordWrap::Prose, "Prose", ""), (WordWrap::On, "On", "")]
                    on_change=move |mode| app.update_settings(|settings| settings.editor.word_wrap = mode)
                />
            </Setting>
            {toggle(
                app,
                "Folding",
                "Fold blocks of code away from the gutter, or with the keyboard.",
                |settings| settings.editor.folding,
                |settings, value| settings.editor.folding = value,
            )}
            {toggle(
                app,
                "Minimap",
                "An overview of the file at the right edge.",
                |settings| settings.editor.minimap,
                |settings, value| settings.editor.minimap = value,
            )}
            {toggle(app, "Indent guides", "", |settings| settings.editor.indent_guides, |settings, value| settings.editor.indent_guides = value)}
            {toggle(
                app,
                "Show whitespace",
                "Draw spaces and tabs.",
                |settings| settings.editor.render_whitespace,
                |settings, value| settings.editor.render_whitespace = value,
            )}
            {toggle(
                app,
                "Highlight the current line",
                "",
                |settings| settings.editor.highlight_current_line,
                |settings, value| settings.editor.highlight_current_line = value,
            )}
            {toggle(
                app,
                "Highlight matching brackets",
                "",
                |settings| settings.editor.bracket_matching,
                |settings, value| settings.editor.bracket_matching = value,
            )}
            {toggle(
                app,
                "Highlight occurrences",
                "Mark where else the name at the cursor or the selected text stands.",
                |settings| settings.editor.highlight_occurrences,
                |settings, value| settings.editor.highlight_occurrences = value,
            )}
            {toggle(app, "Blinking cursor", "", |settings| settings.editor.cursor_blink, |settings, value| settings.editor.cursor_blink = value)}
            {toggle(
                app,
                "Scroll past the end",
                "Let the last line scroll up to the top of the editor.",
                |settings| settings.editor.scroll_past_end,
                |settings, value| settings.editor.scroll_past_end = value,
            )}
        </Group>
        <Group title="Assistance">
            {toggle(
                app,
                "Suggest while typing",
                "Show completions without pressing a key.",
                |settings| settings.editor.suggest_on_type,
                |settings, value| settings.editor.suggest_on_type = value,
            )}
            {toggle(
                app,
                "Complete calls",
                "Accepting a function adds its parentheses, with the cursor where the first argument goes.",
                |settings| settings.lang.complete_calls,
                |settings, value| settings.lang.complete_calls = value,
            )}
            {toggle(
                app,
                "Problems beside the code",
                "Say what is wrong on the line the cursor is on, after its text.",
                |settings| settings.editor.inline_problems,
                |settings, value| settings.editor.inline_problems = value,
            )}
            {toggle(
                app,
                "Inlay hints",
                "Show inferred types and parameter names inside the code.",
                |settings| settings.editor.inlay_hints,
                |settings, value| settings.editor.inlay_hints = value,
            )}
            {toggle(
                app,
                "Run and test buttons in the code",
                "Show Run, Debug and Test above functions that can be started.",
                |settings| settings.editor.code_lens,
                |settings, value| settings.editor.code_lens = value,
            )}
            {number(
                app,
                "Hover delay",
                "How long the pointer rests on a name before its documentation appears.",
                (100.0, 1500.0, 50.0),
                |value| format!("{value:.0} ms"),
                |settings| f64::from(settings.editor.hover_delay_ms),
                |settings, value| settings.editor.hover_delay_ms = value as u32,
            )}
        </Group>
        <Group title="Saving">
            {toggle(
                app,
                "Format on save",
                "Run the language's formatter whenever a file is saved.",
                |settings| settings.editor.format_on_save,
                |settings, value| settings.editor.format_on_save = value,
            )}
            <Setting title="Save automatically" description="Save files without being asked.">
                <Segmented
                    value=Signal::derive(move || app.settings.with(|settings| settings.editor.auto_save))
                    options=vec![
                        (AutoSave::Off, "Off", ""),
                        (AutoSave::AfterDelay, "After a pause", ""),
                        (AutoSave::OnFocusChange, "On leaving the file", ""),
                    ]
                    on_change=move |mode| app.update_settings(|settings| settings.editor.auto_save = mode)
                />
            </Setting>
        </Group>
    }
}

#[component]
fn Terminal() -> impl IntoView {
    let app = use_app();
    view! {
        <Group title="Terminal">
            {text(
                app,
                "Shell",
                "The program new terminals start. Leave empty for your login shell.",
                "Login shell",
                |settings| settings.terminal.shell.clone(),
                |settings, value| settings.terminal.shell = value.trim().to_owned(),
            )}
            {number(
                app,
                "Font size",
                "",
                (9.0, 28.0, 0.5),
                |value| format!("{value} px"),
                |settings| f64::from(settings.terminal.font_size),
                |settings, value| settings.terminal.font_size = value as f32,
            )}
            {number(
                app,
                "Scrollback",
                "Lines of output kept above the screen.",
                (500.0, 50_000.0, 500.0),
                |value| format!("{value:.0}"),
                |settings| f64::from(settings.terminal.scrollback),
                |settings, value| settings.terminal.scrollback = value as u32,
            )}
            {toggle(
                app,
                "Use the Python environment",
                "New terminals start with the project's virtual environment active.",
                |settings| settings.terminal.python_environment,
                |settings, value| settings.terminal.python_environment = value,
            )}
            {toggle(app, "Blinking cursor", "", |settings| settings.terminal.cursor_blink, |settings, value| settings.terminal.cursor_blink = value)}
            {toggle(
                app,
                "Copy on select",
                "Copy text to the clipboard as soon as it is selected.",
                |settings| settings.terminal.copy_on_select,
                |settings, value| settings.terminal.copy_on_select = value,
            )}
        </Group>
    }
}

#[component]
fn Files() -> impl IntoView {
    let app = use_app();
    view! {
        <Group title="Explorer">
            {toggle(
                app,
                "Show hidden files",
                "Files and folders whose name starts with a dot.",
                |settings| settings.files.show_hidden,
                |settings, value| settings.files.show_hidden = value,
            )}
            {toggle(
                app,
                "Show ignored files",
                "Files matched by .gitignore, shown dimmed.",
                |settings| settings.files.show_ignored,
                |settings, value| settings.files.show_ignored = value,
            )}
            {text(
                app,
                "Always hide",
                "Names that are never shown, separated by commas.",
                ".git, .DS_Store",
                |settings| settings.files.hidden_names.join(", "),
                |settings, value| {
                    settings.files.hidden_names =
                        value.split(',').map(str::trim).filter(|name| !name.is_empty()).map(str::to_owned).collect();
                },
            )}
        </Group>
        <Group title="Saving">
            {toggle(
                app,
                "Trim trailing whitespace",
                "Remove spaces at the ends of lines when saving.",
                |settings| settings.files.trim_trailing_whitespace,
                |settings, value| settings.files.trim_trailing_whitespace = value,
            )}
            {toggle(
                app,
                "End files with a newline",
                "",
                |settings| settings.files.insert_final_newline,
                |settings, value| settings.files.insert_final_newline = value,
            )}
        </Group>
        <Group title="Deleting">
            {toggle(
                app,
                "Ask before deleting",
                "",
                |settings| settings.files.confirm_delete,
                |settings, value| settings.files.confirm_delete = value,
            )}
            {toggle(
                app,
                "Move to the trash",
                "Deleted files can be restored from the system's trash.",
                |settings| settings.files.use_trash,
                |settings, value| settings.files.use_trash = value,
            )}
        </Group>
    }
}

#[component]
fn Languages() -> impl IntoView {
    let app = use_app();
    spawn(async move {
        if let Ok(servers) = api::lang_servers().await {
            app.servers.update(|known| {
                for server in servers {
                    if !known.iter().any(|heard| heard.id == server.id) {
                        known.push(server);
                    }
                }
            });
        }
    });
    let debuggers = RwSignal::new(None::<Vec<quark_protocol::debug::DebugAdapterInfo>>);
    spawn(async move {
        debuggers.try_set(Some(api::debug_adapters().await.unwrap_or_default()));
    });
    let restart = move |id: String| {
        spawn(async move {
            match api::lang_restart_server(&id).await {
                Ok(()) => app.info("The language server is restarting"),
                Err(error) => app.error("Could not restart the language server", &error),
            }
        });
    };
    view! {
        <Group title="Language servers">
            {move || {
                let servers = app.servers.get();
                if servers.is_empty() {
                    return view! {
                        <p class="py-4 text-sm text-on-surface-variant">
                            "Open a folder to see which language servers are in use."
                        </p>
                    }
                        .into_any();
                }
                servers
                    .into_iter()
                    .map(|server| {
                        let (label, tone) = match server.state {
                            ServerState::Ready => ("Ready", "bg-success-container text-on-success-container"),
                            ServerState::Busy => ("Working", "bg-info-container text-on-info-container"),
                            ServerState::Starting => ("Starting", "bg-info-container text-on-info-container"),
                            ServerState::Missing => ("Not installed", "bg-surface-container-highest text-on-surface-variant"),
                            ServerState::Stopped => ("Stopped", "bg-surface-container-highest text-on-surface-variant"),
                            ServerState::Failed => ("Failed", "bg-error-container text-on-error-container"),
                        };
                        let detail = server.message.clone().or(server.command.clone()).unwrap_or_default();
                        let languages =
                            server.languages.iter().map(|language| language.display_name()).collect::<Vec<_>>().join(", ");
                        let id = server.id.clone();
                        let can_restart = !server.native && server.state != ServerState::Missing;
                        view! {
                            <div class="flex items-center gap-3 py-3">
                                <div class="min-w-0 flex-1">
                                    <p class="flex items-center gap-2 text-sm font-[620]">
                                        <span class="truncate">{server.name.clone()}</span>
                                        <span class=format!("rounded-full px-2 py-0.5 text-2xs font-[640] {tone}")>{label}</span>
                                        {server
                                            .native
                                            .then(|| view! { <span class="text-2xs font-normal text-on-surface-variant">"Built in"</span> })}
                                    </p>
                                    <p class="selectable mt-0.5 truncate text-xs text-on-surface-variant">
                                        {if detail.is_empty() { languages } else { format!("{languages}. {detail}") }}
                                    </p>
                                </div>
                                {server
                                    .install
                                    .is_some()
                                    .then(|| {
                                        let server = server.clone();
                                        view! {
                                            <Button
                                                label="Install"
                                                icon="download"
                                                kind=ButtonKind::Tonal
                                                small=true
                                                tip=server.install.clone().unwrap_or_default()
                                                on_click=move |_| {
                                                    app.overlay.set(Overlay::None);
                                                    app.install_server(&server);
                                                }
                                            />
                                        }
                                    })}
                                {can_restart
                                    .then(|| {
                                        view! {
                                            <IconButton
                                                icon="restart_alt"
                                                label="Restart"
                                                small=true
                                                on_click=move |_| restart(id.clone())
                                            />
                                        }
                                    })}
                            </div>
                        }
                    })
                    .collect_view()
                    .into_any()
            }}
        </Group>
        <Group title="Debuggers">
            {move || match debuggers.get() {
                None => view! { <p class="py-4 text-sm text-on-surface-variant">"Looking for debuggers\u{2026}"</p> }.into_any(),
                Some(found) if found.is_empty() => {
                    view! { <p class="py-4 text-sm text-on-surface-variant">"Debugging is not available on this device."</p> }.into_any()
                }
                Some(found) => found
                    .into_iter()
                    .map(|debugger| {
                        let (label, tone) = if debugger.available {
                            ("Installed", "bg-success-container text-on-success-container")
                        } else {
                            ("Not installed", "bg-surface-container-highest text-on-surface-variant")
                        };
                        view! {
                            <div class="py-3">
                                <p class="flex items-center gap-2 text-sm font-[620]">
                                    <span class="truncate">{debugger.name.clone()}</span>
                                    <span class=format!("rounded-full px-2 py-0.5 text-2xs font-[640] {tone}")>{label}</span>
                                    <span class="text-2xs font-normal text-on-surface-variant">{debugger.languages.clone()}</span>
                                </p>
                                <p class="selectable mt-0.5 text-xs text-on-surface-variant [overflow-wrap:anywhere]">{debugger.detail.clone()}</p>
                            </div>
                        }
                    })
                    .collect_view()
                    .into_any(),
            }}
        </Group>
        <Group title="Rust">
            {text(
                app,
                "rust-analyzer",
                "Path to the rust-analyzer program. Leave empty to find it on your PATH or through rustup.",
                "Found automatically",
                |settings| settings.lang.rust_analyzer.clone(),
                |settings, value| settings.lang.rust_analyzer = value.trim().to_owned(),
            )}
            {toggle(
                app,
                "Lint with Clippy",
                "List what Clippy suggests beside the compiler's errors, each time a file is saved. Without Clippy (rustup component add clippy), only cargo check runs.",
                |settings| settings.lang.rust_lint,
                |settings, value| settings.lang.rust_lint = value,
            )}
            {toggle(
                app,
                "Check crate versions online",
                "Hovering over a crates.io dependency sends its name to index.crates.io. Turn off to use Cargo’s local cache only.",
                |settings| settings.lang.crate_version_lookup,
                |settings, value| settings.lang.crate_version_lookup = value,
            )}
        </Group>
        <Group title="Go">
            {text(
                app,
                "Language server",
                "auto uses gopls, also where go install puts it; off leaves Go to syntax highlighting; or give a command.",
                "auto",
                |settings| settings.lang.go_server.clone(),
                |settings, value| settings.lang.go_server = value.trim().to_owned(),
            )}
            {toggle(
                app,
                "Check with staticcheck",
                "Have gopls report staticcheck's findings beside those of go vet.",
                |settings| settings.lang.go_staticcheck,
                |settings, value| settings.lang.go_staticcheck = value,
            )}
        </Group>
        <Group title="Python">
            {text(
                app,
                "Interpreter",
                "The python program used to run, test and debug. Leave empty to use the project's virtual environment.",
                "Found automatically",
                |settings| settings.lang.python.clone(),
                |settings, value| settings.lang.python = value.trim().to_owned(),
            )}
            {text(
                app,
                "Lint rules",
                "Ruff rule prefixes to check, separated by commas.",
                "E, F, W, B, UP",
                |settings| settings.lang.ruff_select.join(", "),
                |settings, value| {
                    settings.lang.ruff_select =
                        value.split(',').map(str::trim).filter(|rule| !rule.is_empty()).map(str::to_owned).collect();
                },
            )}
            {toggle(
                app,
                "Suggest improvements",
                "Also check Ruff's rules about simpler, faster and more usual code. They are listed as suggestions, below errors and warnings.",
                |settings| settings.lang.python_suggestions,
                |settings, value| settings.lang.python_suggestions = value,
            )}
            {toggle(
                app,
                "Check every file in the folder",
                "List the problems of Python files that are not open as well.",
                |settings| settings.lang.python_lint_workspace,
                |settings, value| settings.lang.python_lint_workspace = value,
            )}
            {text(
                app,
                "Type checker",
                "auto uses the first of ty, basedpyright, pyright or pylsp that is installed; off uses only the built-in analysis; or give a command.",
                "auto",
                |settings| settings.lang.python_server.clone(),
                |settings, value| settings.lang.python_server = value.trim().to_owned(),
            )}
        </Group>
        <Group title="JavaScript and TypeScript">
            <Setting title="Runtime" description="What runs your scripts. Automatic looks at the project's lockfile.">
                <Segmented
                    value=Signal::derive(move || app.settings.with(|settings| settings.lang.js_runtime.clone()))
                    options=vec![
                        ("auto".to_owned(), "Automatic", ""),
                        ("bun".to_owned(), "Bun", ""),
                        ("node".to_owned(), "Node.js", ""),
                        ("deno".to_owned(), "Deno", ""),
                    ]
                    on_change=move |runtime| app.update_settings(|settings| settings.lang.js_runtime = runtime)
                />
            </Setting>
            {text(
                app,
                "Language server",
                "auto uses typescript-language-server, vtsls or tsgo when installed; off uses only the built-in analysis; or give a command.",
                "auto",
                |settings| settings.lang.typescript_server.clone(),
                |settings, value| settings.lang.typescript_server = value.trim().to_owned(),
            )}
        </Group>
    }
}

#[component]
fn Browser() -> impl IntoView {
    let app = use_app();
    let engine = Memo::new(move |_| app.settings.with(|settings| settings.browser.search));
    let options = Signal::derive(move || {
        let mut offered = vec![
            SearchEngine::DuckDuckGo,
            SearchEngine::Google,
            SearchEngine::Brave,
            SearchEngine::Custom,
        ];
        // One that was chosen in the settings file stays in sight.
        if !offered.contains(&engine.get()) {
            offered.push(engine.get());
        }
        offered
            .into_iter()
            .map(|engine| (engine, engine.label().to_owned()))
            .collect::<Vec<_>>()
    });
    let address = RwSignal::new(
        app.settings
            .with_untracked(|settings| settings.browser.custom.clone()),
    );
    let wrong = RwSignal::new(None::<String>);
    let commit = move || {
        let typed = address.get_untracked();
        if typed.trim().is_empty() {
            wrong.set(None);
            app.update_settings(|settings| settings.browser.custom.clear());
            return;
        }
        match search_address(&typed) {
            Ok(found) => {
                wrong.set(None);
                address.set(found.clone());
                if app
                    .settings
                    .with_untracked(|settings| settings.browser.custom != found)
                {
                    app.update_settings(|settings| settings.browser.custom = found);
                }
            }
            Err(error) => wrong.set(Some(error.message)),
        }
    };
    view! {
        <Group title="Search">
            <Setting
                title="Search engine"
                description="Where the browser panel looks up what you type that is not an address. It applies to every folder."
            >
                <Select
                    value=engine
                    options=options
                    on_change=move |engine| app.update_settings(|settings| settings.browser.search = engine)
                    label="Search engine"
                    class="w-48"
                />
            </Setting>
            <Show when=move || engine.get() == SearchEngine::Custom>
                <Setting
                    title="Address of your search engine"
                    description="Copy the address of its results page, and put %s where the words go."
                    stacked=true
                >
                    <div on:focusout=move |_| commit()>
                        <TextField
                            value=address
                            icon="search"
                            label="Address of your search engine"
                            placeholder="https://example.org/search?q=%s"
                            on_enter=move |_: String| commit()
                        />
                    </div>
                    {move || wrong.get().map(|wrong| view! {
                        <p class="mt-2 text-xs text-error" role="alert">{wrong}</p>
                    })}
                </Setting>
            </Show>
        </Group>
    }
}

#[component]
fn SourceControl() -> impl IntoView {
    let app = use_app();
    // The line that credits the model: one line, and never none.
    let line = RwSignal::new(
        app.settings
            .with_untracked(|settings| settings.git.co_author_line.clone()),
    );
    let keep_line = move || {
        let typed = line.get_untracked();
        let wanted = typed.lines().next().unwrap_or("").trim();
        let wanted = if wanted.is_empty() {
            GitSettings::CO_AUTHOR_LINE.to_owned()
        } else {
            wanted.to_owned()
        };
        if wanted != typed {
            line.set(wanted.clone());
        }
        if app
            .settings
            .with_untracked(|settings| settings.git.co_author_line != wanted)
        {
            app.update_settings(|settings| settings.git.co_author_line = wanted);
        }
    };
    view! {
        <Group title="Source control">
            {toggle(
                app,
                "Mark changes in the editor",
                "Show added, changed and removed lines beside the line numbers.",
                |settings| settings.git.gutter,
                |settings, value| settings.git.gutter = value,
            )}
            {toggle(
                app,
                "Show who changed the line",
                "Beside the line the cursor is on: the author, when, and the commit's summary.",
                |settings| settings.git.inline_blame,
                |settings, value| settings.git.inline_blame = value,
            )}
            {toggle(
                app,
                "Fetch automatically",
                "Check the remote for new commits from time to time.",
                |settings| settings.git.auto_fetch,
                |settings, value| settings.git.auto_fetch = value,
            )}
            {toggle(
                app,
                "Ask before discarding changes",
                "",
                |settings| settings.git.confirm_discard,
                |settings, value| settings.git.confirm_discard = value,
            )}
            {toggle(
                app,
                "Sign off commits",
                "Add a Signed-off-by line to commit messages.",
                |settings| settings.git.sign_off,
                |settings, value| settings.git.sign_off = value,
            )}
        </Group>
        <Group title="Commit messages by the assistant">
            {toggle(
                app,
                "Credit the model",
                "End the commit messages the assistant writes with a Co-Authored-By line that names the model: the ones it writes for you in the Source Control panel, and those of commits it makes itself in Agent mode.",
                |settings| settings.git.co_author,
                |settings, value| settings.git.co_author = value,
            )}
            <Show when=move || app.settings.with(|settings| settings.git.co_author)>
                <Setting
                    title="The line"
                    description="{model} stands for the model's name. Hosting sites show a co-author only when an address follows the name, as in: Co-Authored-By: {model} <noreply@example.com>"
                    stacked=true
                >
                    <span class="block" on:focusout=move |_| keep_line()>
                        <TextField
                            value=line
                            label="The line that credits the model"
                            placeholder=GitSettings::CO_AUTHOR_LINE
                            mono=true
                            class="w-full"
                            on_enter=move |_: String| keep_line()
                        />
                    </span>
                </Setting>
            </Show>
        </Group>
    }
}

#[component]
fn Assistant() -> impl IntoView {
    let app = use_app();
    let instructions = RwSignal::new(
        app.settings
            .with_untracked(|settings| settings.ai.instructions.clone()),
    );
    let commit = move || {
        let text = instructions.get_untracked();
        if app
            .settings
            .with_untracked(|settings| settings.ai.instructions != text)
        {
            app.update_settings(|settings| settings.ai.instructions = text);
        }
    };
    view! {
        <Group title="Assistant">
            <Setting title="New chats start in" description="Ask only answers. Agent can read, edit and run things in your folder.">
                <Segmented
                    value=Signal::derive(move || app.settings.with(|settings| settings.ai.mode))
                    options=vec![(AiMode::Ask, "Ask", "chat"), (AiMode::Agent, "Agent", "smart_toy")]
                    on_change=move |mode| app.update_settings(|settings| settings.ai.mode = mode)
                />
            </Setting>
            <Setting
                title="Approvals"
                description="What the agent may do without asking you first. Reading files never needs approval. In YOLO mode it never asks: it edits, runs commands, uses the tools of MCP servers and connects new ones on its own."
                stacked=true
            >
                <Segmented
                    value=Signal::derive(move || app.settings.with(|settings| settings.ai.approval))
                    options=vec![
                        (ApprovalPolicy::Ask, "Ask every time", ""),
                        (ApprovalPolicy::AutoEdit, "Edit files freely, ask for commands", ""),
                        (ApprovalPolicy::Auto, "Never ask (YOLO mode)", "bolt"),
                    ]
                    on_change=move |approval| app.update_settings(|settings| settings.ai.approval = approval)
                />
            </Setting>
            {toggle(
                app,
                "Take up interrupted work",
                "When Quark was closed while the assistant was working, it goes on where it was cut off the next time the folder is opened. What it may do without asking stays as you set it.",
                |settings| settings.ai.resume,
                |settings, value| settings.ai.resume = value,
            )}
            <Setting
                title="Your instructions"
                description="Added to every conversation: how you like answers, conventions to follow."
                stacked=true
            >
                <span class="block" on:focusout=move |_| commit()>
                    <TextArea
                        value=instructions
                        label="Your instructions"
                        placeholder="For example: answer briefly, and prefer the standard library."
                        min_rows=3
                        max_rows=10
                    />
                </span>
            </Setting>
            <Setting title="Providers" description="The servers and accounts the assistant can talk to.">
                <Button
                    label="Manage providers"
                    kind=ButtonKind::Tonal
                    icon="hub"
                    on_click=move |_| app.overlay.set(Overlay::Settings(SettingsSection::Providers))
                />
            </Setting>
            <Setting title="MCP servers" description="Servers that lend the assistant tools, such as an issue tracker or a documentation search.">
                <Button
                    label="Manage servers"
                    kind=ButtonKind::Tonal
                    icon="extension"
                    on_click=move |_| app.overlay.set(Overlay::Settings(SettingsSection::Mcp))
                />
            </Setting>
            <Setting title="Skills" description="Instructions for particular kinds of task, called with $name in a message.">
                <Button
                    label="Manage skills"
                    kind=ButtonKind::Tonal
                    icon="menu_book"
                    on_click=move |_| app.overlay.set(Overlay::Settings(SettingsSection::Skills))
                />
            </Setting>
        </Group>
    }
}

#[component]
fn Keyboard() -> impl IntoView {
    let app = use_app();
    let filter = RwSignal::new(String::new());
    // The command whose shortcut is being recorded.
    let recording = RwSignal::new(None::<&'static str>);
    let commands = Memo::new(move |_| {
        let needle = filter.get().to_lowercase();
        let mut list: Vec<_> = app
            .commands()
            .into_iter()
            .filter(|command| {
                let default_keys = if command.keys.is_empty() {
                    command.shown_keys
                } else {
                    command.keys
                };
                needle.is_empty()
                    || format!("{} {}", command.category, command.title)
                        .to_lowercase()
                        .contains(&needle)
                    || app
                        .chords_of(command)
                        .iter()
                        .any(|chord| chord.display().to_lowercase().contains(&needle))
                    || default_keys
                        .split('|')
                        .filter_map(Chord::parse)
                        .any(|chord| chord.display().to_lowercase().contains(&needle))
            })
            .map(|command| {
                let default_keys = if command.keys.is_empty() {
                    command.shown_keys
                } else {
                    command.keys
                };
                (command.id, command.category, command.title, default_keys)
            })
            .collect();
        list.sort_by(|a, b| (a.1, a.2).cmp(&(b.1, b.2)));
        list
    });
    view! {
        <section>
            <div class="mb-3 flex items-center gap-3">
                <h3 class="flex-1 font-display text-base font-[760]">"Keyboard shortcuts"</h3>
                <TextField value=filter placeholder="Filter commands or keys" icon="search" class="w-64" />
            </div>
            <p class="mb-3 text-xs text-on-surface-variant">
                "Click a shortcut, then press the keys you want. Escape cancels; Backspace removes the shortcut."
            </p>
            <div class="divide-y divide-hairline rounded-xl bg-surface-container px-4">
                <For each=move || commands.get() key=|command| command.0 let:command>
                    {
                        let (id, category, title, defaults) = command;
                        let custom = Memo::new(move |_| app.settings.with(|settings| settings.keymap.get(id).cloned()));
                        let shown = Memo::new(move |_| {
                            let notation = custom.get().unwrap_or_else(|| defaults.to_owned());
                            notation.split('|').filter_map(Chord::parse).map(|chord| chord.display()).collect::<Vec<_>>()
                        });
                        let is_recording = move || recording.get() == Some(id);
                        view! {
                            <div class="flex h-11 items-center gap-3">
                                <p class="min-w-0 flex-1 truncate text-sm">
                                    <span class="text-on-surface-variant">{category}": "</span>
                                    {title}
                                </p>
                                {move || {
                                    custom
                                        .get()
                                        .is_some()
                                        .then(|| {
                                            view! {
                                                <IconButton
                                                    icon="undo"
                                                    label="Use the default shortcut"
                                                    small=true
                                                    on_click=move |_| {
                                                        app.update_settings(|settings| {
                                                            settings.keymap.remove(id);
                                                        })
                                                    }
                                                />
                                            }
                                        })
                                }}
                                <button
                                    type="button"
                                    class="state flex h-8 min-w-28 items-center justify-end gap-1.5 rounded-md px-2 text-xs"
                                    class=(["bg-primary-container", "text-on-primary-container"], is_recording)
                                    on:click=move |_| recording.set(Some(id))
                                    on:blur=move |_| {
                                        if is_recording() {
                                            recording.set(None);
                                        }
                                    }
                                    on:keydown=move |event| {
                                        if !is_recording() {
                                            return;
                                        }
                                        event.prevent_default();
                                        event.stop_propagation();
                                        match event.key().as_str() {
                                            "Escape" => recording.set(None),
                                            "Backspace" | "Delete" => {
                                                app.update_settings(|settings| {
                                                    settings.keymap.insert(id.to_owned(), String::new());
                                                });
                                                recording.set(None);
                                            }
                                            _ => {
                                                if let Some(chord) = Chord::from_event(&event) {
                                                    app.update_settings(|settings| {
                                                        settings.keymap.insert(id.to_owned(), chord.notation());
                                                    });
                                                    recording.set(None);
                                                }
                                            }
                                        }
                                    }
                                >
                                    {move || {
                                        if is_recording() {
                                            return view! { <span class="font-[620]">"Press keys…"</span> }.into_any();
                                        }
                                        let chords = shown.get();
                                        if chords.is_empty() {
                                            view! { <span class="text-on-surface-variant">"None"</span> }.into_any()
                                        } else {
                                            chords.into_iter().map(|keys| view! { <Kbd keys=keys /> }).collect_view().into_any()
                                        }
                                    }}
                                </button>
                            </div>
                        }
                    }
                </For>
            </div>
        </section>
    }
}

#[component]
pub fn SettingsDialog() -> impl IntoView {
    let app = use_app();
    let section = Memo::new(move |_| match app.overlay.get() {
        Overlay::Settings(section) => section,
        _ => SettingsSection::default(),
    });
    let close = move || app.overlay.set(Overlay::None);
    let dialog = NodeRef::<html::Div>::new();
    Effect::new(move |_| {
        if let Some(element) = dialog.get() {
            _ = element.focus();
        }
    });
    let escape = window_event_listener(ev::keydown, move |event| {
        if event.key() == "Escape"
            && !event.default_prevented()
            && app.dialog.with_untracked(Option::is_none)
            && app.menu.with_untracked(Option::is_none)
        {
            event.prevent_default();
            close();
        }
    });
    on_cleanup(move || escape.remove());
    view! {
        <div
            class="scrim"
            on:pointerdown=move |event| {
                if event.target() == event.current_target() {
                    close();
                }
            }
        >
            <div
                node_ref=dialog
                tabindex="-1"
                class="dialog h-[44rem] w-[60rem] flex-row overflow-hidden outline-none"
                role="dialog"
                aria-modal="true"
                aria-label="Settings"
            >
                <nav class="flex w-56 flex-none flex-col gap-0.5 bg-surface-container p-3">
                    <h2 class="px-3 pb-3 pt-2 font-display text-xl font-[800] tracking-[-0.02em]">"Settings"</h2>
                    {SECTIONS
                        .iter()
                        .map(|(id, label, icon)| {
                            let id = *id;
                            view! {
                                <button
                                    type="button"
                                    class="tab h-9 justify-start gap-3 rounded-full px-3 text-sm"
                                    aria-selected=move || if section.get() == id { "true" } else { "false" }
                                    on:click=move |_| app.overlay.set(Overlay::Settings(id))
                                >
                                    <span class="icon" aria-hidden="true">{*icon}</span>
                                    <span>{*label}</span>
                                </button>
                            }
                        })
                        .collect_view()}
                </nav>
                <div class="flex min-w-0 flex-1 flex-col">
                    <header class="flex h-14 flex-none items-center justify-end px-3">
                        <IconButton icon="close" label="Close settings" keys=Signal::derive(|| Some("Esc".to_owned())) on_click=move |_| close() />
                    </header>
                    <div class="min-h-0 flex-1 overflow-y-auto px-8 pb-8">
                        {move || match section.get() {
                            SettingsSection::Appearance => view! { <Appearance /> }.into_any(),
                            SettingsSection::Editor => view! { <Editor /> }.into_any(),
                            SettingsSection::Terminal => view! { <Terminal /> }.into_any(),
                            SettingsSection::Files => view! { <Files /> }.into_any(),
                            SettingsSection::Languages => view! { <Languages /> }.into_any(),
                            SettingsSection::Browser => view! { <Browser /> }.into_any(),
                            SettingsSection::SourceControl => view! { <SourceControl /> }.into_any(),
                            SettingsSection::Assistant => view! { <Assistant /> }.into_any(),
                            SettingsSection::Providers => crate::panels::providers_view(),
                            SettingsSection::Mcp => view! { <crate::assistant::McpPage /> }.into_any(),
                            SettingsSection::Skills => view! { <crate::assistant::SkillsPage /> }.into_any(),
                            SettingsSection::Keyboard => view! { <Keyboard /> }.into_any(),
                        }}
                    </div>
                </div>
            </div>
        </div>
    }
}
