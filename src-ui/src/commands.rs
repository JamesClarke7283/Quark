// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! The workbench's commands and their default key bindings.
//!
//! Feature crates register their own commands (`editor.*`, `terminal.*`,
//! `git.*`, `assistant.*`) when they are mounted.

use quark_protocol::{
    ai::ApprovalPolicy,
    settings::{DockSide, PanelId, ThemeMode},
};
use quark_ui_kit::{prelude::*, ui::dialog};

use crate::workspace;

/// Quit, after asking what to do with unsaved changes.
pub fn quit(app: App) {
    workspace::confirm_unsaved(
        app,
        "Save your changes before quitting?",
        "Quit without saving",
        "Save all and quit",
        move || {
            spawn(async move {
                workspace::save_now(app).await;
                _ = api::app_quit().await;
            });
        },
    );
}

pub fn register(app: App) {
    let panel = |id: &'static str, title: &'static str, keys: &'static str, panel: PanelId| {
        Command::new(id, "View", title, move || app.toggle_panel(panel))
            .icon(panel.icon())
            .keys(keys)
    };
    let overlay = move |overlay: Overlay| move || app.overlay.set(overlay.clone());
    let zoom = move |change: fn(f32) -> f32| {
        move || {
            app.update_settings(|settings| {
                settings.theme.zoom = (change(settings.theme.zoom) * 20.0).round() / 20.0;
                settings.theme.zoom = settings.theme.zoom.clamp(0.7, 1.6);
            });
        }
    };

    app.register_all([
        // ---- Go to ---------------------------------------------------------
        Command::new("workbench.goToFile", "Go", "Go to file", overlay(Overlay::Palette(PaletteMode::Files)))
            .icon("search")
            .keys("Mod+P"),
        Command::new("workbench.commands", "Go", "Show all commands", overlay(Overlay::Palette(PaletteMode::Commands)))
            .icon("keyboard_command_key")
            .keys("Mod+Shift+P|F1")
            .hidden(),
        Command::new(
            "workbench.goToSymbol",
            "Go",
            "Go to symbol in workspace",
            overlay(Overlay::Palette(PaletteMode::Symbols)),
        )
        .icon("function")
        .keys("Mod+T"),
        Command::new(
            "workbench.goToOutline",
            "Go",
            "Go to symbol in file",
            overlay(Overlay::Palette(PaletteMode::Outline)),
        )
        .icon("segment")
        .keys("Mod+Shift+O")
        .when(When::EditorOpen),
        Command::new("workbench.goToLine", "Go", "Go to line", overlay(Overlay::Palette(PaletteMode::Line)))
            .icon("tag")
            .keys("Ctrl+G")
            .when(When::EditorOpen),
        // Alt+arrow moves by words on Apple systems, so the pair is bound
        // there as Xcode and VS Code bind it.
        Command::new("nav.back", "Go", "Go back", move || app.go_back())
            .icon("arrow_back")
            .keys("pc:Alt+Left|pc:Ctrl+Alt+-|mac:Ctrl+-"),
        Command::new("nav.forward", "Go", "Go forward", move || app.go_forward())
            .icon("arrow_forward")
            .keys("pc:Alt+Right|pc:Ctrl+Shift+-|mac:Ctrl+Shift+-"),
        // ---- Folder ----------------------------------------------------------
        Command::new("workspace.openFolder", "File", "Open folder", move || workspace::pick_and_open(app))
            .icon("folder_open")
            .keys("Mod+O"),
        Command::new("workspace.close", "File", "Close folder", move || workspace::close(app)).icon("close"),
        Command::new("workbench.welcome", "Help", "Show the start page", move || {
            app.open_tab(TabKind::Welcome, false);
        })
        .icon("home"),
        // ---- Tabs ------------------------------------------------------------
        Command::new("tab.close", "Tab", "Close tab", move || {
            if let Some(tab) = app.active_untracked() {
                crate::workbench::tabs::request_close(app, tab.id);
            }
        })
        .icon("close")
        .keys("Mod+W"),
        Command::new("tab.closeOthers", "Tab", "Close other tabs", move || {
            if let Some(active) = app.active_tab.get_untracked() {
                crate::workbench::tabs::close_others(app, active);
            }
        }),
        Command::new("tab.closeAll", "Tab", "Close all saved tabs", move || {
            let closable: Vec<TabId> = app
                .tabs
                .with_untracked(|tabs| tabs.iter().filter(|tab| !tab.dirty && !tab.pinned).map(|tab| tab.id).collect());
            for id in closable {
                app.close_tab(id);
            }
        }),
        Command::new("tab.reopenClosed", "Tab", "Reopen closed tab", move || {
            if !app.reopen_closed_tab() {
                app.info("No closed tab to open again.");
            }
        })
        .icon("history")
        .keys("Mod+Shift+T"),
        Command::new("tab.moveAcross", "Tab", "Move tab to the other editor group", move || {
            if let Some(active) = app.active_tab.get_untracked() {
                crate::workbench::tabs::move_across(app, active);
            }
        })
        .icon("splitscreen_right")
        .keys("Mod+\\"),
        Command::new("tab.focusOtherGroup", "Tab", "Go to the other editor group", move || {
            if !app.focus_other_group() {
                app.info("There is one editor group. Move a tab beside the others to have two.");
            }
        })
        .icon("compare_arrows")
        .keys("Mod+Alt+\\"),
        Command::new("tab.next", "Tab", "Next tab", move || app.cycle_tab(1)).keys("Ctrl+Tab|Ctrl+PageDown"),
        Command::new("tab.previous", "Tab", "Previous tab", move || app.cycle_tab(-1))
            .keys("Ctrl+Shift+Tab|Ctrl+PageUp"),
        // ---- Panels ------------------------------------------------------------
        panel("view.explorer", "Toggle Explorer", "Mod+Shift+E", PanelId::Explorer),
        panel("view.search", "Toggle Search", "Mod+Shift+F", PanelId::Search),
        panel("view.sourceControl", "Toggle Source control", "Ctrl+Shift+G", PanelId::SourceControl),
        panel("view.testing", "Toggle Testing", "", PanelId::Testing),
        panel("view.debug", "Toggle Run and debug", "Mod+Shift+D", PanelId::Debug),
        panel("view.outline", "Toggle Outline", "", PanelId::Outline),
        panel("view.terminal", "Toggle Terminal", "Ctrl+`", PanelId::Terminal),
        panel("view.problems", "Toggle Problems", "Mod+Shift+M", PanelId::Problems),
        panel("view.runLog", "Toggle Run log", "", PanelId::RunLog),
        panel("view.debugConsole", "Toggle Debug console", "Mod+Shift+Y", PanelId::DebugConsole),
        panel("view.assistant", "Toggle Assistant", "Mod+Alt+I", PanelId::Assistant),
        panel("view.browser", "Toggle Browser", "", PanelId::Browser),
        Command::new("view.toggleLeftDock", "View", "Toggle left panels", move || app.toggle_dock(DockSide::Left))
            .icon("left_panel_close")
            .keys("Mod+B"),
        Command::new("view.toggleBottomDock", "View", "Toggle bottom panels", move || {
            app.toggle_dock(DockSide::Bottom)
        })
        .icon("bottom_panel_close")
        .keys("Mod+J"),
        Command::new("view.toggleRightDock", "View", "Toggle right panels", move || app.toggle_dock(DockSide::Right))
            .icon("right_panel_close")
            .keys("Mod+Alt+B"),
        Command::new("view.resetLayout", "View", "Reset panel layout", move || {
            app.reset_layout();
            app.info("Panels are back in their default places");
        })
        .icon("restart_alt"),
        // ---- Appearance ----------------------------------------------------------
        Command::new("view.zoomIn", "View", "Zoom in", zoom(|zoom| zoom + 0.1)).icon("zoom_in").keys("Mod+=|Mod++|Mod+Shift+="),
        Command::new("view.zoomOut", "View", "Zoom out", zoom(|zoom| zoom - 0.1)).icon("zoom_out").keys("Mod+-"),
        Command::new("view.zoomReset", "View", "Reset zoom", zoom(|_| 1.0)).keys("Mod+0"),
        Command::new("theme.toggle", "Appearance", "Switch between light and dark", move || {
            let dark = quark_theme::resolve_dark(app.settings.with_untracked(|s| s.theme.mode), app.system_dark.get_untracked());
            app.update_settings(|settings| {
                settings.theme.mode = if dark { ThemeMode::Light } else { ThemeMode::Dark };
            });
        })
        .icon("contrast"),
        Command::new("theme.followSystem", "Appearance", "Follow the system's light or dark mode", move || {
            app.update_settings(|settings| settings.theme.mode = ThemeMode::System);
        })
        .icon("brightness_auto"),
        Command::new("settings.open", "Settings", "Open settings", overlay(Overlay::Settings(SettingsSection::Appearance)))
            .icon("settings")
            .keys("Mod+,"),
        Command::new(
            "settings.keyboard",
            "Settings",
            "Keyboard shortcuts",
            overlay(Overlay::Settings(SettingsSection::Keyboard)),
        )
        .icon("keyboard"),
        Command::new(
            "settings.browser",
            "Settings",
            "Browser search engine",
            overlay(Overlay::Settings(SettingsSection::Browser)),
        )
        .icon("travel_explore"),
        Command::new(
            "settings.providers",
            "Settings",
            "Assistant providers",
            overlay(Overlay::Settings(SettingsSection::Providers)),
        )
        .icon("hub"),
        Command::new(
            "settings.mcp",
            "Settings",
            "Assistant MCP servers",
            overlay(Overlay::Settings(SettingsSection::Mcp)),
        )
        .icon("extension"),
        Command::new(
            "settings.skills",
            "Settings",
            "Assistant skills",
            overlay(Overlay::Settings(SettingsSection::Skills)),
        )
        .icon("menu_book"),
        Command::new("assistant.yolo", "Assistant", "Toggle YOLO mode (never ask before acting)", move || {
            let on = !app.settings.with_untracked(|settings| settings.ai.approval.is_yolo());
            app.update_settings(|settings| {
                settings.ai.approval = if on { ApprovalPolicy::Auto } else { ApprovalPolicy::Ask };
            });
            app.info(if on {
                "YOLO mode is on: the agent acts without asking."
            } else {
                "YOLO mode is off: the agent asks before it changes or runs anything."
            });
        })
        .icon("bolt"),
        Command::new("help.documentation", "Help", "Search documentation", overlay(Overlay::Documentation))
            .icon("menu_book")
            .keys("Shift+F1"),
        Command::new("python.environment", "Python", "Python environment", overlay(Overlay::Python))
            .icon("deployed_code"),
        Command::new("dependencies.manage", "Project", "Dependencies: add, remove, update", move || {
            let of_file = app.active_path_untracked();
            let dialog = of_file.and_then(|path| crate::dependencies::dialog_for(&path));
            app.overlay.set(dialog.unwrap_or(Overlay::Dependencies(None)));
        })
        .icon("package_2"),
        Command::new("app.about", "Help", "About Quark", overlay(Overlay::About)).icon("info"),
        Command::new("app.fullscreen", "View", "Toggle full screen", || {
            spawn(async {
                _ = api::window_toggle_fullscreen().await;
            });
        })
        .keys("F11")
        .hidden(),
        // ---- Build and run --------------------------------------------------------
        Command::new("run.run", "Run", "Run", move || match app.current_run_target() {
            Some(task) => app.run_task(task),
            None => app.info("Nothing to run here yet. Open a project, or describe a run task in .quark/tasks.toml."),
        })
        .icon("play_arrow")
        .keys("Ctrl+F5"),
        Command::new("run.build", "Run", "Build", move || match app.current_build_target() {
            Some(task) => app.run_task(task),
            None => app.info("This project has no build step."),
        })
        .icon("build")
        .keys("Mod+Shift+B"),
        Command::new("run.stop", "Run", "Stop the running task", move || {
            if let Some(run) = app.tasks.with_untracked(|tasks| tasks.last().map(|run| run.run_id)) {
                app.stop_task(run);
            }
        })
        .icon("stop")
        .keys("Shift+F5"),
        Command::new("run.configure", "Run", "Configure build and run tasks", move || {
            let active = app.active_path_untracked();
            spawn(async move {
                match api::tasks_configure(active.as_deref()).await {
                    Ok(path) => app.open_file(path, None),
                    Err(error) => app.error("Could not create .quark/tasks.toml", &error),
                }
            });
        })
        .icon("tune"),
        // ---- Files ---------------------------------------------------------------------
        Command::new("file.open", "File", "Open file\u{2026}", move || {
            spawn(async move {
                match api::dialog_pick_file().await {
                    Ok(Some(path)) => app.open_file(path, None),
                    Ok(None) => {}
                    Err(error) => app.error("Could not open the file", &error),
                }
            });
        })
        .icon("file_open"),
        Command::new(
            "git.toggleBlame",
            "Source control",
            "Show or hide who changed the line",
            move || {
                app.update_settings(|settings| {
                    settings.git.inline_blame = !settings.git.inline_blame;
                });
            },
        )
        .icon("history"),
        Command::new("app.quit", "File", "Quit Quark", move || quit(app))
            .icon("logout")
            .keys("Mod+Q"),
        Command::new("file.new", "File", "New file", move || {
            let Some(root) = app.workspace.with_untracked(|workspace| workspace.as_ref().map(|w| w.root.clone())) else {
                app.info("Open a folder first: new files are created inside it.");
                return;
            };
            dialog::prompt(
                app,
                "New file",
                "Path, relative to the folder",
                "",
                "Create file",
                None,
                move |name| {
                    let path = quark_ui_kit::util::join_path(&root, name.trim());
                    spawn(async move {
                        match api::fs_create_file(&path).await {
                            Ok(()) => app.open_file(path, None),
                            Err(error) => app.error("Could not create the file", &error),
                        }
                    });
                },
            );
        })
        .icon("note_add")
        .keys("Mod+N"),
    ]);
}
