// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! The file tree.
//!
//! Files and folders are moved by dragging them: onto a folder, onto a file
//! (which stands for the folder it is in), or to the top level, for which
//! the empty part of the tree and a strip at its foot stand. Like the tabs
//! and the panels this uses pointer events rather than HTML drag and drop,
//! which webviews implement inconsistently.

use std::collections::{BTreeSet, HashMap, HashSet};

use leptos::{ev, prelude::*};
use quark_protocol::{Severity, fs::DirEntry, git::GitChange};
use quark_ui_kit::{
    prelude::*,
    ui::dialog,
    util::{file_name, is_within, join_path, later, now_ms, parent_dir, relative_path},
};

/// Distance in pixels the pointer must travel before a press becomes a drag.
const DRAG_THRESHOLD: f64 = 6.0;
/// How long the pointer rests on a closed folder before it opens, in
/// milliseconds.
const SPRING_OPEN_MS: u32 = 700;

/// An entry of the tree on its way to another folder.
#[derive(Debug, Clone, PartialEq)]
struct FileDrag {
    from: String,
    name: String,
    /// Pointer position in viewport pixels.
    x: f64,
    y: f64,
    /// The folder it would land in, when it can land where the pointer is.
    into: Option<String>,
}

/// The folder an entry at `from` lands in when it is let go over `over` (a
/// folder, or a file, which stands for the folder it is in) or, with
/// `None`, over the part of the tree that stands for the top level.
/// `None` when it cannot go there: it is there already, or the folder is
/// the entry itself or lies inside it.
fn landing(root: &str, from: &str, over: Option<(&str, bool)>) -> Option<String> {
    let into = match over {
        Some((path, true)) => path,
        Some((path, false)) => parent_dir(path).unwrap_or(root),
        None => root,
    };
    if !is_within(root, into) && into != root {
        return None;
    }
    if parent_dir(from) == Some(into) || into == from || is_within(from, into) {
        return None;
    }
    Some(into.to_owned())
}

use crate::workspace::{self, use_session};

#[derive(Debug, Clone, PartialEq)]
struct Row {
    entry: DirEntry,
    depth: u16,
    expanded: bool,
}

/// Everything the tree's rows and actions share.
#[derive(Clone, Copy)]
struct Tree {
    app: App,
    /// Listings of the directories loaded so far.
    dirs: RwSignal<HashMap<String, Vec<DirEntry>>>,
    expanded: RwSignal<BTreeSet<String>>,
    selected: RwSignal<Option<String>>,
    rows: Memo<Vec<Row>>,
}

impl Tree {
    fn root(&self) -> Option<String> {
        self.app
            .workspace
            .with_untracked(|workspace| workspace.as_ref().map(|w| w.root.clone()))
    }

    fn load(&self, dir: String) {
        let tree = *self;
        spawn(async move {
            match api::fs_read_dir(&dir).await {
                Ok(entries) => {
                    tree.dirs.try_update(|dirs| {
                        dirs.insert(dir, entries);
                    });
                }
                Err(error) => {
                    // The directory is gone or unreadable: forget it.
                    log::debug!("Could not list {dir}: {error}");
                    tree.dirs.try_update(|dirs| {
                        dirs.remove(&dir);
                    });
                    tree.expanded.try_update(|expanded| {
                        expanded.remove(&dir);
                    });
                }
            }
        });
    }

    fn toggle(&self, dir: &str) {
        let open = self
            .expanded
            .with_untracked(|expanded| expanded.contains(dir));
        if open {
            self.expanded.update(|expanded| {
                expanded.remove(dir);
            });
        } else {
            self.expand(dir);
        }
    }

    fn expand(&self, dir: &str) {
        if !self.dirs.with_untracked(|dirs| dirs.contains_key(dir)) {
            self.load(dir.to_owned());
        }
        if !self
            .expanded
            .with_untracked(|expanded| expanded.contains(dir))
        {
            self.expanded.update(|expanded| {
                expanded.insert(dir.to_owned());
            });
        }
    }

    /// Expand every ancestor of `path` and select it.
    fn reveal(&self, path: &str) {
        let Some(root) = self.root() else { return };
        if !is_within(&root, path) || path == root {
            return;
        }
        let mut ancestors = Vec::new();
        let mut current = parent_dir(path);
        while let Some(dir) = current {
            if dir == root || !is_within(&root, dir) {
                break;
            }
            ancestors.push(dir.to_owned());
            current = parent_dir(dir);
        }
        for dir in ancestors.iter().rev() {
            self.expand(dir);
        }
        self.selected.set(Some(path.to_owned()));
    }

    /// The directory new entries go into: the selected directory, the
    /// selected file's directory, or the root.
    fn target_dir(&self) -> Option<String> {
        let root = self.root()?;
        let selected = self.selected.get_untracked();
        let row = selected.and_then(|path| {
            self.rows.with_untracked(|rows| {
                rows.iter()
                    .find(|row| row.entry.path == path)
                    .map(|row| row.entry.clone())
            })
        });
        Some(match row {
            Some(entry) if entry.is_dir_like => entry.path,
            Some(entry) => parent_dir(&entry.path).map(str::to_owned).unwrap_or(root),
            None => root,
        })
    }

    fn open(&self, entry: &DirEntry, preview: bool) {
        if entry.is_dir_like {
            self.toggle(&entry.path);
        } else {
            self.app
                .open_file_with(entry.path.clone(), None, preview, !preview);
        }
    }

    fn create(&self, folder: bool) {
        let tree = *self;
        let app = self.app;
        let Some(dir) = self.target_dir() else {
            app.info("Open a folder first: new files are created inside it.");
            return;
        };
        let siblings: Vec<String> = self
            .dirs
            .with_untracked(|dirs| {
                dirs.get(&dir)
                    .map(|entries| entries.iter().map(|entry| entry.name.clone()).collect())
            })
            .unwrap_or_default();
        let validate = quark_ui_kit::util::Handler::new(move |name: String| {
            validate_name(&name, &siblings, true)
        });
        let root = self.root().unwrap_or_default();
        let location = relative_path(&root, &dir);
        let label = if location.is_empty() {
            "Name".to_owned()
        } else {
            format!("Name, in {location}")
        };
        dialog::prompt(
            app,
            if folder { "New folder" } else { "New file" },
            label,
            "",
            if folder {
                "Create folder"
            } else {
                "Create file"
            },
            Some(validate),
            move |name| {
                let path = join_path(&dir, name.trim());
                let dir = dir.clone();
                spawn(async move {
                    let result = if folder {
                        api::fs_create_dir(&path).await
                    } else {
                        api::fs_create_file(&path).await
                    };
                    match result {
                        Ok(()) => {
                            tree.expand(&dir);
                            tree.load(dir);
                            tree.reveal(&path);
                            if !folder {
                                app.open_file(path, None);
                            }
                        }
                        Err(error) => app.error(
                            if folder {
                                "Could not create the folder"
                            } else {
                                "Could not create the file"
                            },
                            &error,
                        ),
                    }
                });
            },
        );
    }

    /// Whether a file at or below `path` is open with changes that are
    /// not saved: such an entry stays where it is until they are.
    fn has_unsaved(&self, path: &str) -> bool {
        self.app.tabs.with_untracked(|tabs| {
            tabs.iter()
                .any(|tab| tab.dirty && tab.path().is_some_and(|open| is_within(path, open)))
        })
    }

    /// An entry went from `from` to `to`: open tabs, expanded folders,
    /// breakpoints and the places to go back to follow it.
    fn follow(&self, from: &str, to: &str) {
        let app = self.app;
        app.nav.update(|nav| nav.renamed(from, to));
        app.closed_tabs.update(|closed| closed.renamed(from, to));
        app.tabs.update(|tabs| {
            for tab in tabs.iter_mut() {
                match &mut tab.kind {
                    TabKind::File { path } | TabKind::Diff { path, .. }
                        if is_within(from, path) =>
                    {
                        *path = format!("{to}{}", &path[from.len()..]);
                    }
                    _ => {}
                }
            }
        });
        self.expanded.update(|expanded| {
            let moved: Vec<String> = expanded
                .iter()
                .filter(|path| is_within(from, path))
                .cloned()
                .collect();
            for old in moved {
                expanded.remove(&old);
                expanded.insert(format!("{to}{}", &old[from.len()..]));
            }
        });
        app.breakpoints.update(|all| {
            let moved: Vec<String> = all
                .keys()
                .filter(|path| is_within(from, path))
                .cloned()
                .collect();
            for old in moved {
                if let Some(points) = all.remove(&old) {
                    all.insert(format!("{to}{}", &old[from.len()..]), points);
                }
            }
        });
    }

    /// Move the entry at `from` into the folder `into`. Nothing is ever
    /// replaced: a name that is taken there is said, and nothing moves.
    fn move_into(&self, from: String, into: String) {
        let tree = *self;
        let app = self.app;
        let name = file_name(&from).to_owned();
        if self.has_unsaved(&from) {
            return app.info(format!("Save your changes to {name} before moving it."));
        }
        let to = join_path(&into, &name);
        let Some(old_dir) = parent_dir(&from).map(str::to_owned) else {
            return;
        };
        let root = self.root().unwrap_or_default();
        spawn(async move {
            match api::fs_rename(&from, &to).await {
                Ok(()) => {
                    tree.follow(&from, &to);
                    tree.load(old_dir);
                    if into != root {
                        tree.expand(&into);
                    }
                    tree.load(into.clone());
                    tree.selected.set(Some(to));
                    let place = relative_path(&root, &into);
                    app.success(if place.is_empty() {
                        format!("Moved {name} to the top level.")
                    } else {
                        format!("Moved {name} into {place}.")
                    });
                }
                Err(error) => app.error(&format!("Could not move {name}"), &error),
            }
        });
    }

    fn rename(&self, entry: &DirEntry) {
        let tree = *self;
        let app = self.app;
        let from = entry.path.clone();
        if self.has_unsaved(&from) {
            app.info(format!(
                "Save your changes to {} before renaming it.",
                entry.name
            ));
            return;
        }
        let Some(dir) = parent_dir(&from).map(str::to_owned) else {
            return;
        };
        let current = entry.name.clone();
        let siblings: Vec<String> = self
            .dirs
            .with_untracked(|dirs| {
                dirs.get(&dir)
                    .map(|entries| entries.iter().map(|entry| entry.name.clone()).collect())
            })
            .unwrap_or_default();
        let validate = {
            let current = current.clone();
            quark_ui_kit::util::Handler::new(move |name: String| {
                if name.trim() == current {
                    None
                } else {
                    validate_name(&name, &siblings, false)
                }
            })
        };
        dialog::prompt(
            app,
            format!("Rename {current}"),
            "New name",
            current.clone(),
            "Rename",
            Some(validate),
            move |name| {
                let name = name.trim().to_owned();
                if name == current {
                    return;
                }
                let (from, to) = (from.clone(), join_path(&dir, &name));
                let dir = dir.clone();
                spawn(async move {
                    match api::fs_rename(&from, &to).await {
                        Ok(()) => {
                            tree.follow(&from, &to);
                            tree.load(dir);
                            tree.selected.set(Some(to));
                        }
                        Err(error) => app.error("Could not rename", &error),
                    }
                });
            },
        );
    }

    fn delete(&self, entry: &DirEntry) {
        let tree = *self;
        let app = self.app;
        let path = entry.path.clone();
        let name = entry.name.clone();
        let run = move || {
            let path = path.clone();
            spawn(async move {
                match api::fs_delete(&path).await {
                    Ok(()) => {
                        let closing: Vec<TabId> = app.tabs.with_untracked(|tabs| {
                            tabs.iter()
                                .filter(|tab| tab.path().is_some_and(|open| is_within(&path, open)))
                                .map(|tab| tab.id)
                                .collect()
                        });
                        for id in closing {
                            app.close_tab(id);
                        }
                        // What is gone cannot be opened again.
                        app.closed_tabs.update(|closed| closed.forget(&path));
                        tree.expanded
                            .update(|expanded| expanded.retain(|open| !is_within(&path, open)));
                        app.breakpoints
                            .update(|all| all.retain(|open, _| !is_within(&path, open)));
                        if let Some(dir) = parent_dir(&path) {
                            tree.load(dir.to_owned());
                        }
                        tree.selected.set(None);
                    }
                    Err(error) => app.error("Could not delete", &error),
                }
            });
        };
        let (confirm, trash) = app
            .settings
            .with_untracked(|settings| (settings.files.confirm_delete, settings.files.use_trash));
        if !confirm {
            return run();
        }
        let what = if entry.is_dir_like {
            "folder and everything in it"
        } else {
            "file"
        };
        let message = if trash {
            format!("The {what} will be moved to the trash.")
        } else {
            format!("The {what} will be deleted permanently. This cannot be undone.")
        };
        dialog::confirm(
            app,
            format!("Delete {name}?"),
            message,
            if trash { "Move to trash" } else { "Delete" },
            true,
            run,
        );
    }

    fn menu(&self, entry: Option<&DirEntry>) -> Vec<MenuItem> {
        let tree = *self;
        let app = self.app;
        let mut items = vec![
            MenuItem::action("New file…", move || tree.create(false)).icon("note_add"),
            MenuItem::action("New folder…", move || tree.create(true)).icon("create_new_folder"),
        ];
        if let Some(entry) = entry {
            let copy = |text: String| {
                move || {
                    let text = text.clone();
                    spawn(async move {
                        _ = api::clipboard_write(&text).await;
                    });
                }
            };
            let root = self.root().unwrap_or_default();
            let (for_rename, for_delete, for_duplicate) =
                (entry.clone(), entry.clone(), entry.clone());
            let reveal = entry.path.clone();
            if !entry.is_dir_like {
                let beside = entry.path.clone();
                items.extend([
                    MenuItem::Separator,
                    MenuItem::action("Open to the side", move || {
                        app.open_file_beside(beside.clone())
                    })
                    .icon("splitscreen_right")
                    .keys(Some("Alt+Click".into())),
                ]);
                let lists_packages = matches!(
                    quark_ui_kit::util::file_name(&entry.path),
                    "Cargo.toml"
                        | "go.mod"
                        | "package.json"
                        | "pyproject.toml"
                        | "requirements.txt"
                );
                if lists_packages && let Some(dialog) = crate::dependencies::dialog_for(&entry.path)
                {
                    items.push(
                        MenuItem::action("Dependencies\u{2026}", move || {
                            app.overlay.set(dialog.clone());
                        })
                        .icon("package_2"),
                    );
                }
            }
            items.extend([
                MenuItem::Separator,
                MenuItem::action("Rename…", move || tree.rename(&for_rename))
                    .icon("edit")
                    .keys(Some("F2".into())),
                MenuItem::action("Duplicate", move || {
                    let from = for_duplicate.path.clone();
                    let Some(dir) = parent_dir(&from).map(str::to_owned) else {
                        return;
                    };
                    spawn(async move {
                        match api::fs_copy_into(&from, &dir).await {
                            Ok(created) => {
                                tree.load(dir);
                                tree.selected.set(Some(created));
                            }
                            Err(error) => app.error("Could not duplicate", &error),
                        }
                    });
                })
                .icon("content_copy"),
                MenuItem::action("Delete", move || tree.delete(&for_delete))
                    .icon("delete")
                    .keys(Some("Del".into()))
                    .danger(),
                MenuItem::Separator,
                MenuItem::action("Copy path", copy(entry.path.clone())),
                MenuItem::action(
                    "Copy relative path",
                    copy(relative_path(&root, &entry.path).to_owned()),
                ),
                MenuItem::action("Show in file manager", move || {
                    let path = reveal.clone();
                    spawn(async move {
                        if let Err(error) = api::reveal_in_file_manager(&path).await {
                            app.error("Could not show the file", &error);
                        }
                    });
                })
                .icon("open_in_new"),
            ]);
        }
        items
    }
}

/// A message when `name` cannot be used for a new entry.
fn validate_name(name: &str, siblings: &[String], allow_nested: bool) -> Option<String> {
    let name = name.trim();
    if name.is_empty() {
        return None;
    }
    if name == "." || name == ".." {
        return Some("That name is reserved.".to_owned());
    }
    if name.contains('\\') || (!allow_nested && name.contains('/')) {
        return Some("A name cannot contain slashes.".to_owned());
    }
    if name.contains('\0') || name.ends_with('/') {
        return Some("That is not a valid name.".to_owned());
    }
    let first = name.split('/').next().unwrap_or(name);
    if siblings.iter().any(|sibling| sibling == first) && !name.contains('/') {
        return Some(format!("{name} already exists here."));
    }
    None
}

/// Depth-first list of the visible entries.
fn flatten(
    root: &str,
    dirs: &HashMap<String, Vec<DirEntry>>,
    expanded: &BTreeSet<String>,
) -> Vec<Row> {
    fn walk(
        dir: &str,
        depth: u16,
        dirs: &HashMap<String, Vec<DirEntry>>,
        expanded: &BTreeSet<String>,
        out: &mut Vec<Row>,
    ) {
        let Some(entries) = dirs.get(dir) else { return };
        for entry in entries {
            let open = entry.is_dir_like && expanded.contains(&entry.path);
            out.push(Row {
                entry: entry.clone(),
                depth,
                expanded: open,
            });
            if open && depth < 64 {
                walk(&entry.path, depth + 1, dirs, expanded, out);
            }
        }
    }
    let mut rows = Vec::new();
    walk(root, 0, dirs, expanded, &mut rows);
    rows
}

#[component]
pub fn Explorer() -> impl IntoView {
    let app = use_app();
    let session = use_session();
    let dirs = RwSignal::new(HashMap::<String, Vec<DirEntry>>::new());
    let selected = RwSignal::new(None::<String>);
    let root = Memo::new(move |_| {
        app.workspace
            .with(|workspace| workspace.as_ref().map(|w| w.root.clone()))
    });
    let rows = Memo::new(move |_| match root.get() {
        Some(root) => dirs.with(|dirs| {
            session
                .expanded
                .with(|expanded| flatten(&root, dirs, expanded))
        }),
        None => Vec::new(),
    });
    let tree = Tree {
        app,
        dirs,
        expanded: session.expanded,
        selected,
        rows,
    };

    let filter_of = move || {
        app.settings.with_untracked(|settings| {
            (
                settings.files.show_hidden,
                settings.files.show_ignored,
                settings.files.hidden_names.clone(),
            )
        })
    };
    let loaded_filter = StoredValue::new(filter_of());

    // A new folder: load its root and whatever was expanded last time.
    Effect::new(move |_| {
        dirs.set(HashMap::new());
        selected.set(None);
        loaded_filter.set_value(filter_of());
        if let Some(root) = root.get() {
            tree.load(root);
        }
    });
    Effect::new(move |_| {
        // Expanded directories that are not loaded yet (after a restore).
        let missing: Vec<String> = session.expanded.with(|expanded| {
            dirs.with_untracked(|dirs| {
                expanded
                    .iter()
                    .filter(|dir| !dirs.contains_key(*dir))
                    .cloned()
                    .collect()
            })
        });
        if root.get_untracked().is_some() {
            for dir in missing {
                tree.load(dir);
            }
        }
    });

    // Changes on disk: reload the listings they affect.
    let fs_seen = StoredValue::new(app.fs_changed.with_untracked(|log| log.serial()));
    Effect::new(move |_| {
        let mut seen = fs_seen.get_value();
        let changed = app.fs_changed.with(|log| log.since(&mut seen));
        fs_seen.set_value(seen);
        let mut reload = BTreeSet::new();
        dirs.with_untracked(|dirs| {
            for path in &changed {
                if dirs.contains_key(path) {
                    reload.insert(path.clone());
                }
                if let Some(parent) = parent_dir(path)
                    && dirs.contains_key(parent)
                {
                    reload.insert(parent.to_owned());
                }
            }
        });
        for dir in reload {
            tree.load(dir);
        }
    });

    // Listing filters (hidden / ignored / excluded names) take effect once
    // the backend has accepted the saved settings.
    Effect::new(move |previous: Option<u64>| {
        let saved = app.settings_saved.get();
        if previous.is_none() || previous == Some(saved) {
            return saved;
        }
        let current = filter_of();
        if loaded_filter.get_value() != current {
            loaded_filter.set_value(current);
            let loaded: Vec<String> = dirs.with_untracked(|dirs| dirs.keys().cloned().collect());
            for dir in loaded {
                tree.load(dir);
            }
        }
        saved
    });

    // Follow the active editor.
    Effect::new(move |_| {
        if let Some(path) = app.active_path() {
            tree.reveal(&path);
        }
    });

    // Source-control state per path, and the directories containing changes.
    let git = Memo::new(move |_| {
        app.git.with(|git| {
            let mut files = HashMap::new();
            let mut folders = HashSet::new();
            for file in &git.files {
                let Some(change) = file.unstaged.or(file.staged) else {
                    continue;
                };
                let path = file.path.trim_end_matches(['/', '\\']).to_owned();
                let mut dir = parent_dir(&path);
                while let Some(parent) = dir {
                    if !folders.insert(parent.to_owned()) || parent == git.root {
                        break;
                    }
                    dir = parent_dir(parent);
                }
                files.insert(path, change);
            }
            (files, folders)
        })
    });

    let version = RwSignal::new(0u64);
    Effect::new(move |_| {
        rows.track();
        git.track();
        version.update(|version| *version += 1);
    });
    let reveal_row = Memo::new(move |_| {
        let selected = selected.get()?;
        rows.with(|rows| rows.iter().position(|row| row.entry.path == selected))
    });

    // Moving an entry by dragging it. A press on a row may become a drag
    // (`pressed`); once the pointer has travelled a little, `drag` says
    // where the entry is and where it would land.
    let pressed = StoredValue::new(None::<(String, f64, f64)>);
    let drag = RwSignal::new(None::<FileDrag>);
    let dropped_at = StoredValue::new(f64::NEG_INFINITY);
    // What the pointer rests on, for opening a closed folder under it.
    let resting = StoredValue::new((String::new(), 0u64));
    // The folder an entry let go at this point of the window would land in.
    let landing_at = move |from: &str, x: f64, y: f64| -> Option<String> {
        let root = root.get_untracked()?;
        let under = document().element_from_point(x as f32, y as f32)?;
        // The strip at the foot and the empty part of the tree both stand
        // for the top level.
        if under.closest("[data-drop-top]").ok().flatten().is_some() {
            return landing(&root, from, None);
        }
        if let Some(row) = under.closest("[data-entry]").ok().flatten() {
            let path = row.get_attribute("data-entry")?;
            let is_dir = row.has_attribute("data-dir");
            return landing(&root, from, Some((&path, is_dir)));
        }
        under.closest("[data-file-tree]").ok().flatten()?;
        landing(&root, from, None)
    };
    let end_drag = move || {
        pressed.set_value(None);
        if drag.with_untracked(Option::is_some) {
            drag.set(None);
            dropped_at.set_value(now_ms());
        }
    };
    let moved = window_event_listener(ev::pointermove, move |event| {
        let Some((from, start_x, start_y)) = pressed.get_value() else {
            return;
        };
        let (x, y) = (f64::from(event.client_x()), f64::from(event.client_y()));
        let dragging = drag.with_untracked(Option::is_some);
        if !dragging && (x - start_x).hypot(y - start_y) < DRAG_THRESHOLD {
            return;
        }
        event.prevent_default();
        let into = landing_at(&from, x, y);
        // A closed folder the pointer rests on opens, so that the entry
        // can go further in.
        let over_closed = document()
            .element_from_point(x as f32, y as f32)
            .and_then(|under| under.closest("[data-entry][data-dir]").ok().flatten())
            .filter(|row| row.get_attribute("aria-expanded").as_deref() == Some("false"))
            .and_then(|row| row.get_attribute("data-entry"))
            .unwrap_or_default();
        if resting.with_value(|(path, _)| *path != over_closed) {
            let serial = resting.with_value(|(_, serial)| serial + 1);
            resting.set_value((over_closed.clone(), serial));
            if !over_closed.is_empty() {
                later(SPRING_OPEN_MS, move || {
                    let still = resting.try_with_value(|(path, current)| {
                        *current == serial && *path == over_closed
                    });
                    if still == Some(true) && drag.try_with_untracked(Option::is_some) == Some(true)
                    {
                        tree.expand(&over_closed);
                    }
                });
            }
        }
        drag.set(Some(FileDrag {
            name: file_name(&from).to_owned(),
            from,
            x,
            y,
            into,
        }));
    });
    let released = window_event_listener(ev::pointerup, move |_| {
        let dropped = drag.get_untracked();
        end_drag();
        if let Some(FileDrag {
            from,
            into: Some(into),
            ..
        }) = dropped
        {
            tree.move_into(from, into);
        }
    });
    let cancelled = window_event_listener(ev::keydown, move |event| {
        if event.key() == "Escape" && drag.with_untracked(Option::is_some) {
            end_drag();
        }
    });
    let lost = window_event_listener(ev::blur, move |_| end_drag());
    on_cleanup(move || {
        moved.remove();
        released.remove();
        cancelled.remove();
        lost.remove();
    });
    // Whether the entry on its way could go to the top level: the strip
    // that stands for it shows only then.
    let can_go_top = Memo::new(move |_| {
        drag.with(|drag| {
            drag.as_ref().is_some_and(|drag| {
                root.get()
                    .is_some_and(|root| landing(&root, &drag.from, None).is_some())
            })
        })
    });
    let lands_top = Memo::new(move |_| {
        let into = drag.with(|drag| drag.as_ref().and_then(|drag| drag.into.clone()));
        into.is_some() && into == root.get()
    });

    let on_keydown = move |event: web_sys::KeyboardEvent| {
        let list = rows.get_untracked();
        let current = selected
            .get_untracked()
            .and_then(|path| list.iter().position(|row| row.entry.path == path));
        let select = |index: usize| {
            if let Some(row) = list.get(index) {
                selected.set(Some(row.entry.path.clone()));
            }
        };
        let handled = match (event.key().as_str(), current) {
            ("ArrowDown", Some(index)) => {
                select((index + 1).min(list.len().saturating_sub(1)));
                true
            }
            ("ArrowDown", None) | ("Home", _) => {
                select(0);
                true
            }
            ("ArrowUp", Some(index)) => {
                select(index.saturating_sub(1));
                true
            }
            ("End", _) => {
                select(list.len().saturating_sub(1));
                true
            }
            ("ArrowRight", Some(index)) => {
                let row = &list[index];
                if row.entry.is_dir_like {
                    if row.expanded {
                        select(index + 1);
                    } else {
                        tree.expand(&row.entry.path);
                    }
                }
                true
            }
            ("ArrowLeft", Some(index)) => {
                let row = &list[index];
                if row.entry.is_dir_like && row.expanded {
                    tree.toggle(&row.entry.path);
                } else if let Some(parent) = parent_dir(&row.entry.path)
                    && list.iter().any(|row| row.entry.path == parent)
                {
                    selected.set(Some(parent.to_owned()));
                }
                true
            }
            ("Enter", Some(index))
                if (event.ctrl_key() || event.meta_key()) && !list[index].entry.is_dir_like =>
            {
                app.open_file_beside(list[index].entry.path.clone());
                true
            }
            ("Enter" | " ", Some(index)) => {
                tree.open(&list[index].entry, false);
                true
            }
            ("F2", Some(index)) => {
                tree.rename(&list[index].entry);
                true
            }
            ("Delete", Some(index)) => {
                tree.delete(&list[index].entry);
                true
            }
            _ => false,
        };
        if handled {
            event.prevent_default();
            event.stop_propagation();
        }
    };

    let render = move |index: usize| {
        let Some(row) = rows.with_untracked(|rows| rows.get(index).cloned()) else {
            return ().into_any();
        };
        let entry = row.entry.clone();
        let path = entry.path.clone();
        let (change, has_changes) = git.with_untracked(|(files, folders)| {
            (files.get(&path).copied(), folders.contains(&path))
        });
        let is_selected = {
            let path = path.clone();
            move || selected.with(|selected| selected.as_deref() == Some(path.as_str()))
        };
        let worst = {
            let path = path.clone();
            Memo::new(move |_| {
                app.diagnostics
                    .with(|diagnostics| diagnostics.worst_within(&path))
            })
        };
        let tint = match change {
            Some(GitChange::Modified | GitChange::TypeChanged) => "var(--color-git-modified)",
            Some(GitChange::Added | GitChange::Copied) => "var(--color-git-added)",
            Some(GitChange::Untracked) => "var(--color-git-untracked)",
            Some(GitChange::Deleted) => "var(--color-git-deleted)",
            Some(GitChange::Renamed) => "var(--color-git-renamed)",
            Some(GitChange::Conflicted) => "var(--color-git-conflict)",
            None => "",
        };
        let (click_entry, double_entry, menu_entry) = (entry.clone(), entry.clone(), entry.clone());
        let select_path = path.clone();
        let press_path = path.clone();
        // The folder an entry on its way would land in lights up: this row
        // when it is that folder, and the rows inside it.
        let lit = {
            let path = path.clone();
            let is_dir = entry.is_dir_like;
            move || {
                drag.with(|drag| {
                    drag.as_ref()
                        .and_then(|drag| drag.into.as_deref())
                        .is_some_and(|into| {
                            (is_dir && into == path) || parent_dir(&path) == Some(into)
                        })
                })
            }
        };
        let carried = {
            let path = path.clone();
            move || drag.with(|drag| drag.as_ref().is_some_and(|drag| drag.from == path))
        };
        view! {
            <div
                class="row mx-1.5"
                class:opacity-55=entry.ignored
                role="treeitem"
                data-entry=path.clone()
                data-dir=entry.is_dir_like.then_some("")
                data-drop-into=move || (lit() && root.with(|root| root.as_deref() != drag.with(|drag| drag.as_ref().and_then(|drag| drag.into.clone())).as_deref())).then_some("")
                data-carried=move || carried().then_some("")
                on:pointerdown=move |event| {
                    if event.button() == 0 {
                        pressed.set_value(Some((press_path.clone(), f64::from(event.client_x()), f64::from(event.client_y()))));
                    }
                }
                aria-selected={
                    let is_selected = is_selected.clone();
                    move || if is_selected() { "true" } else { "false" }
                }
                aria-expanded=entry.is_dir_like.then_some(if row.expanded { "true" } else { "false" })
                style:padding-left=format!("{}rem", 0.25 + f64::from(row.depth) * 0.875)
                data-tip=(row.depth > 6).then(|| entry.name.clone())
                on:click=move |event| {
                    // The click that ends a drag is not a click on the row.
                    if now_ms() - dropped_at.get_value() < 250.0 {
                        return;
                    }
                    selected.set(Some(select_path.clone()));
                    // With Alt, a file opens beside what is open.
                    if event.alt_key() && !click_entry.is_dir_like {
                        app.open_file_beside(click_entry.path.clone());
                    } else {
                        tree.open(&click_entry, true);
                    }
                }
                on:dblclick=move |_| {
                    if !double_entry.is_dir_like {
                        tree.open(&double_entry, false);
                    }
                }
                on:contextmenu=move |event| {
                    selected.set(Some(menu_entry.path.clone()));
                    context_menu(app, &event, tree.menu(Some(&menu_entry)));
                }
            >
                // Indent guides.
                {(0..row.depth)
                    .map(|level| {
                        view! {
                            <span
                                class="pointer-events-none absolute inset-y-0 w-px bg-hairline"
                                style:left=format!("{}rem", 0.875 + f64::from(level) * 0.875)
                            ></span>
                        }
                    })
                    .collect_view()}
                {if entry.is_dir_like {
                    view! {
                        <span
                            class="icon -mr-1 text-[1.125rem] text-on-surface-variant transition-transform duration-150"
                            style:transform=if row.expanded { "rotate(90deg)" } else { "none" }
                            aria-hidden="true"
                        >
                            "chevron_right"
                        </span>
                        <span class="icon text-[1.125rem] text-primary" class:icon-fill=!row.expanded aria-hidden="true">
                            {if row.expanded { "folder_open" } else { "folder" }}
                        </span>
                    }
                        .into_any()
                } else {
                    view! {
                        <span class="w-3.5 flex-none"></span>
                        <FileBadge path=entry.name.clone() />
                    }
                        .into_any()
                }}
                <span
                    class="min-w-0 flex-1 truncate"
                    style:color=move || match worst.get() {
                        Some(Severity::Error) => "var(--color-error)",
                        Some(Severity::Warning) if tint.is_empty() => "var(--color-warning)",
                        _ => tint,
                    }
                >
                    {entry.name.clone()}
                </span>
                {change
                    .map(|change| {
                        view! {
                            <span
                                class="w-3 flex-none text-center text-2xs font-[720]"
                                style:color=tint
                                data-tip=change.label()
                            >
                                {change.letter()}
                            </span>
                        }
                    })}
                {(change.is_none() && has_changes)
                    .then(|| view! { <span class="mx-1 size-1.5 flex-none rounded-full bg-git-modified" data-tip="Contains changes"></span> })}
            </div>
        }
        .into_any()
    };

    view! {
        <PanelHeader
            title="Explorer"
            detail=Signal::derive(move || {
                app.workspace.with(|workspace| workspace.as_ref().map(|w| w.name.clone()).unwrap_or_default())
            })
        >
            <Show when=move || root.with(Option::is_some)>
                <IconButton icon="note_add" label="New file" small=true on_click=move |_| tree.create(false) />
                <IconButton icon="create_new_folder" label="New folder" small=true on_click=move |_| tree.create(true) />
                <IconButton
                    icon="refresh"
                    label="Refresh"
                    small=true
                    on_click=move |_| {
                        let loaded: Vec<String> = dirs.with_untracked(|dirs| dirs.keys().cloned().collect());
                        for dir in loaded {
                            tree.load(dir);
                        }
                        app.refresh_git();
                    }
                />
                <IconButton
                    icon="collapse_all"
                    label="Collapse all folders"
                    small=true
                    on_click=move |_| session.expanded.set(BTreeSet::new())
                />
            </Show>
        </PanelHeader>
        {move || {
            if root.with(Option::is_none) && app.starting.get() {
                return view! { <div class="grid min-h-0 flex-1 place-items-center"><Quarks /></div> }.into_any();
            }
            if root.with(Option::is_none) {
                view! {
                    <EmptyState icon="folder_open" title="No folder open" hint="Open a folder to see its files here.">
                        <Button
                            label="Open folder"
                            kind=quark_ui_kit::ui::button::ButtonKind::Filled
                            icon="folder_open"
                            on_click=move |_| workspace::pick_and_open(app)
                        />
                    </EmptyState>
                }
                    .into_any()
            } else {
                view! {
                    <div
                        class="flex min-h-0 flex-1 flex-col outline-none"
                        role="tree"
                        tabindex="0"
                        aria-label="Files"
                        data-file-tree=""
                        data-dragging=move || drag.with(Option::is_some).then_some("")
                        on:keydown=on_keydown
                        on:contextmenu=move |event| context_menu(app, &event, tree.menu(None))
                    >
                        <VirtualList
                            count=Signal::derive(move || rows.with(Vec::len))
                            version=version
                            reveal=reveal_row
                            render=render
                        />
                        // Where an entry goes to reach the top level: a tree
                        // full of rows has no empty part to drop it on.
                        <Show when=move || can_go_top.get()>
                            <div class="file-drop-top" data-drop-top="" data-hover=move || lands_top.get().then_some("")>
                                <span class="icon text-[1.125rem]" aria-hidden="true">"arrow_upward"</span>
                                "Move to the top level"
                            </div>
                        </Show>
                    </div>
                    // The entry on its way, and where it would go.
                    {move || {
                        drag.get()
                            .map(|drag| {
                                let place = drag.into.as_ref().map(|into| {
                                    let root = root.get_untracked().unwrap_or_default();
                                    if *into == root { "the top level".to_owned() } else { file_name(into).to_owned() }
                                });
                                view! {
                                    <div class="drag-ghost" data-file-drag="" style=format!("left:{:.0}px;top:{:.0}px", drag.x, drag.y)>
                                        <span class="icon" aria-hidden="true">{if place.is_some() { "drive_file_move" } else { "block" }}</span>
                                        <span class="max-w-48 truncate">{drag.name.clone()}</span>
                                        {place.map(|place| view! { <span class="max-w-40 truncate font-[450] opacity-80">{format!("to {place}")}</span> })}
                                    </div>
                                }
                            })
                    }}
                }
                    .into_any()
            }
        }}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use quark_protocol::fs::EntryKind;
    use quark_ui_kit::util::file_name;

    fn entry(path: &str, dir: bool) -> DirEntry {
        DirEntry {
            name: file_name(path).to_owned(),
            path: path.to_owned(),
            kind: if dir { EntryKind::Dir } else { EntryKind::File },
            is_dir_like: dir,
            hidden: false,
            ignored: false,
            size: 0,
        }
    }

    #[test]
    fn only_expanded_directories_contribute_rows() {
        let mut dirs = HashMap::new();
        dirs.insert(
            "/w".to_owned(),
            vec![entry("/w/src", true), entry("/w/Cargo.toml", false)],
        );
        dirs.insert(
            "/w/src".to_owned(),
            vec![entry("/w/src/bin", true), entry("/w/src/main.rs", false)],
        );
        dirs.insert(
            "/w/src/bin".to_owned(),
            vec![entry("/w/src/bin/tool.rs", false)],
        );

        let mut expanded = BTreeSet::new();
        let names = |rows: &[Row]| {
            rows.iter()
                .map(|row| (row.entry.name.clone(), row.depth))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            names(&flatten("/w", &dirs, &expanded)),
            [("src".to_owned(), 0), ("Cargo.toml".to_owned(), 0)]
        );

        expanded.insert("/w/src".to_owned());
        assert_eq!(
            names(&flatten("/w", &dirs, &expanded)),
            [
                ("src".to_owned(), 0),
                ("bin".to_owned(), 1),
                ("main.rs".to_owned(), 1),
                ("Cargo.toml".to_owned(), 0)
            ]
        );

        // An expanded directory whose parent is collapsed stays hidden.
        expanded.remove("/w/src");
        expanded.insert("/w/src/bin".to_owned());
        assert_eq!(flatten("/w", &dirs, &expanded).len(), 2);
    }

    #[test]
    fn a_dragged_entry_lands_in_the_folder_it_is_let_go_over() {
        let root = "/w";
        // On a folder: into it. On a file: into the folder the file is in.
        assert_eq!(
            landing(root, "/w/main.rs", Some(("/w/src", true))).as_deref(),
            Some("/w/src")
        );
        assert_eq!(
            landing(root, "/w/main.rs", Some(("/w/src/bin/tool.rs", false))).as_deref(),
            Some("/w/src/bin")
        );
        // Out of a folder to the top level: over a file that is there, or
        // over the part of the tree that stands for it.
        assert_eq!(
            landing(root, "/w/src/main.rs", Some(("/w/Cargo.toml", false))).as_deref(),
            Some("/w")
        );
        assert_eq!(landing(root, "/w/src/main.rs", None).as_deref(), Some("/w"));
        assert_eq!(landing(root, "/w/src/bin", None).as_deref(), Some("/w"));
        // Where it is already, it does not go.
        assert_eq!(landing(root, "/w/main.rs", None), None);
        assert_eq!(
            landing(root, "/w/src/main.rs", Some(("/w/src", true))),
            None
        );
        assert_eq!(
            landing(root, "/w/src/main.rs", Some(("/w/src/lib.rs", false))),
            None
        );
        // A folder goes neither into itself nor into what is inside it.
        assert_eq!(landing(root, "/w/src", Some(("/w/src", true))), None);
        assert_eq!(landing(root, "/w/src", Some(("/w/src/bin", true))), None);
        assert_eq!(
            landing(root, "/w/src", Some(("/w/src/bin/tool.rs", false))),
            None
        );
        // A folder whose name merely begins the same is another folder.
        assert_eq!(
            landing(root, "/w/src", Some(("/w/src-old", true))).as_deref(),
            Some("/w/src-old")
        );
        // Nothing lands outside the open folder.
        assert_eq!(
            landing(root, "/w/main.rs", Some(("/elsewhere", true))),
            None
        );
    }

    #[test]
    fn names_are_validated() {
        let siblings = vec!["main.rs".to_owned()];
        assert_eq!(validate_name("lib.rs", &siblings, false), None);
        assert_eq!(
            validate_name("", &siblings, false),
            None,
            "empty is handled by the dialog"
        );
        assert!(validate_name("main.rs", &siblings, false).is_some());
        assert!(validate_name("a/b.rs", &siblings, false).is_some());
        assert_eq!(validate_name("a/b.rs", &siblings, true), None);
        assert!(validate_name("..", &siblings, true).is_some());
        assert!(validate_name("a\\b", &siblings, true).is_some());
    }
}
