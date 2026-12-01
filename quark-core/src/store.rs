// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! Persistence: the settings, the list of recent folders and what was open
//! in each folder.
//!
//! Settings live in the platform's configuration directory as a
//! pretty-printed `settings.json` that users may edit by hand; everything
//! else lives in the data directory.

use std::{
    fs,
    path::{Path, PathBuf},
};

use quark_protocol::{
    Error, Result,
    fs::RecentWorkspace,
    settings::{Settings, WorkspaceSession},
};
use serde::{Serialize, de::DeserializeOwned};

use crate::{
    fs::atomic,
    util::{canonical, display_name, fnv1a64, io_error, now_ms, path_string},
};

/// Recent folders remembered.
const MAX_RECENT: usize = 20;

/// The settings as loaded, and what went wrong if the file was unusable.
#[derive(Debug, Clone, PartialEq)]
pub struct LoadedSettings {
    pub settings: Settings,
    /// Set when the file on disk could not be used; says what happened to it.
    pub warning: Option<String>,
}

/// Where Quark keeps its files. `Send + Sync`: every operation reads or
/// writes whole files atomically.
#[derive(Debug, Clone)]
pub struct Store {
    config_dir: PathBuf,
    data_dir: PathBuf,
}

impl Store {
    /// The platform's default locations (`…/quark`), overridable with the
    /// `QUARK_CONFIG_DIR` and `QUARK_DATA_DIR` environment variables.
    pub fn new() -> Result<Store> {
        let from_env = |name: &str| {
            std::env::var_os(name)
                .filter(|value| !value.is_empty())
                .map(PathBuf::from)
        };
        let config_dir = from_env("QUARK_CONFIG_DIR")
            .or_else(|| dirs::config_dir().map(|dir| dir.join("quark")))
            .ok_or_else(|| {
                Error::other("Could not find a place to keep the settings on this system.")
            })?;
        let data_dir = from_env("QUARK_DATA_DIR")
            .or_else(|| dirs::data_dir().map(|dir| dir.join("quark")))
            .unwrap_or_else(|| config_dir.clone());
        Ok(Store {
            config_dir,
            data_dir,
        })
    }

    /// A store in explicit directories.
    pub fn at(config_dir: PathBuf, data_dir: PathBuf) -> Store {
        Store {
            config_dir,
            data_dir,
        }
    }

    pub fn config_dir(&self) -> &Path {
        &self.config_dir
    }

    pub fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    pub fn settings_path(&self) -> PathBuf {
        self.config_dir.join("settings.json")
    }

    /// Read the settings. Never fails: a missing file gives the defaults,
    /// and a file that cannot be parsed is copied to `settings.json.bak`
    /// before the defaults are returned with a warning.
    pub fn load_settings(&self) -> LoadedSettings {
        let path = self.settings_path();
        let text = match fs::read_to_string(&path) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return LoadedSettings {
                    settings: Settings::default(),
                    warning: None,
                };
            }
            Err(error) => {
                return LoadedSettings {
                    settings: Settings::default(),
                    warning: Some(format!(
                        "The settings file {} could not be read ({error}). Default settings are in use.",
                        path.display()
                    )),
                };
            }
        };
        match serde_json::from_str::<Settings>(&text) {
            Ok(mut settings) => {
                settings.layout.sanitize();
                LoadedSettings {
                    settings,
                    warning: None,
                }
            }
            Err(error) => {
                let backup = self.config_dir.join("settings.json.bak");
                let kept = fs::copy(&path, &backup).is_ok();
                let mut warning = format!(
                    "The settings file has a mistake at line {}: {error}.",
                    error.line()
                );
                if kept {
                    warning.push_str(&format!(
                        " Default settings are in use; your file was kept as {}.",
                        backup.display()
                    ));
                } else {
                    warning.push_str(" Default settings are in use.");
                }
                LoadedSettings {
                    settings: Settings::default(),
                    warning: Some(warning),
                }
            }
        }
    }

    pub fn save_settings(&self, settings: &Settings) -> Result<()> {
        write_json(&self.settings_path(), settings)
    }

    /// Recently opened folders, most recent first. Folders that no longer
    /// exist are left out.
    pub fn recent(&self) -> Vec<RecentWorkspace> {
        let mut list: Vec<RecentWorkspace> = read_json(&self.recent_path()).unwrap_or_default();
        list.retain(|recent| Path::new(&recent.path).is_dir());
        list
    }

    /// Put `root` at the top of the recent folders.
    pub fn add_recent(&self, root: &Path) -> Result<()> {
        let root = canonical(root);
        let path = path_string(&root);
        let mut list: Vec<RecentWorkspace> = read_json(&self.recent_path()).unwrap_or_default();
        list.retain(|recent| recent.path != path && Path::new(&recent.path).is_dir());
        list.insert(
            0,
            RecentWorkspace {
                name: display_name(&root),
                path,
                last_opened_ms: now_ms(),
            },
        );
        list.truncate(MAX_RECENT);
        write_json(&self.recent_path(), &list)
    }

    pub fn remove_recent(&self, root: &Path) -> Result<()> {
        let path = path_string(&canonical(root));
        let given = path_string(root);
        let mut list: Vec<RecentWorkspace> = read_json(&self.recent_path()).unwrap_or_default();
        list.retain(|recent| recent.path != path && recent.path != given);
        write_json(&self.recent_path(), &list)
    }

    /// What was open in a folder last time. A missing or damaged file gives
    /// an empty session.
    pub fn load_session(&self, root: &Path) -> WorkspaceSession {
        read_json(&self.session_path(root)).unwrap_or_default()
    }

    pub fn save_session(&self, root: &Path, session: &WorkspaceSession) -> Result<()> {
        write_json(&self.session_path(root), session)
    }

    fn recent_path(&self) -> PathBuf {
        self.data_dir.join("recent.json")
    }

    /// One file per folder, named by a hash of its canonical path that is
    /// the same on every run and every version of Quark.
    fn session_path(&self, root: &Path) -> PathBuf {
        let key = path_string(&canonical(root));
        self.data_dir
            .join("sessions")
            .join(format!("{:016x}.json", fnv1a64(key.as_bytes())))
    }
}

fn read_json<T: DeserializeOwned>(path: &Path) -> Option<T> {
    let text = fs::read_to_string(path).ok()?;
    serde_json::from_str(&text).ok()
}

fn write_json<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|error| io_error("Could not create", parent, &error))?;
    }
    let mut text = serde_json::to_string_pretty(value)?;
    text.push('\n');
    atomic::write(path, text.as_bytes()).map_err(|error| io_error("Could not write", path, &error))
}

#[cfg(test)]
mod tests {
    use quark_protocol::settings::{PanelId, TabState};

    use super::*;

    fn store() -> (tempfile::TempDir, Store) {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::at(dir.path().join("config"), dir.path().join("data"));
        (dir, store)
    }

    #[test]
    fn settings_round_trip_and_default_when_missing() {
        let (_dir, store) = store();
        let loaded = store.load_settings();
        assert_eq!(loaded.settings, Settings::default());
        assert_eq!(loaded.warning, None);

        let mut settings = Settings::default();
        settings.editor.tab_size = 2;
        settings.theme.accent = "#0E9C8A".into();
        store.save_settings(&settings).unwrap();
        assert_eq!(store.load_settings().settings, settings);
        // Hand-editable: pretty-printed, one key per line.
        let text = fs::read_to_string(store.settings_path()).unwrap();
        assert!(text.contains("\n  \"editor\": {\n"));
        assert!(text.ends_with("}\n"));
    }

    #[test]
    fn partial_settings_take_defaults_and_layouts_are_repaired() {
        let (_dir, store) = store();
        fs::create_dir_all(store.config_dir()).unwrap();
        fs::write(
            store.settings_path(),
            r#"{ "editor": { "font_size": 16 }, "layout": { "left": { "panels": [], "active": null, "visible": true, "size": 300 } } }"#,
        )
        .unwrap();
        let loaded = store.load_settings();
        assert_eq!(loaded.warning, None);
        assert_eq!(loaded.settings.editor.font_size, 16.0);
        assert_eq!(loaded.settings.editor.tab_size, 4);
        for panel in PanelId::ALL {
            assert!(
                loaded.settings.layout.side_of(panel).is_some(),
                "{panel:?} has a dock again"
            );
        }
    }

    #[test]
    fn a_broken_settings_file_is_kept_and_reported() {
        let (_dir, store) = store();
        fs::create_dir_all(store.config_dir()).unwrap();
        fs::write(
            store.settings_path(),
            "{ \"editor\": { \"tab_size\": 2, }\n",
        )
        .unwrap();
        let loaded = store.load_settings();
        assert_eq!(loaded.settings, Settings::default());
        let warning = loaded.warning.unwrap();
        assert!(
            warning.contains("line 1") && warning.contains("settings.json.bak"),
            "{warning}"
        );
        assert_eq!(
            fs::read_to_string(store.config_dir().join("settings.json.bak")).unwrap(),
            "{ \"editor\": { \"tab_size\": 2, }\n"
        );
    }

    #[test]
    fn recent_folders_are_ordered_deduplicated_capped_and_pruned() {
        let (dir, store) = store();
        let folders: Vec<PathBuf> = (0..MAX_RECENT + 3)
            .map(|index| {
                let path = dir.path().join(format!("project-{index}"));
                fs::create_dir_all(&path).unwrap();
                path
            })
            .collect();
        for folder in &folders {
            store.add_recent(folder).unwrap();
        }
        store.add_recent(&folders[5]).unwrap();
        let recent = store.recent();
        assert_eq!(recent.len(), MAX_RECENT);
        assert_eq!(recent[0].name, "project-5");
        assert_eq!(
            recent
                .iter()
                .filter(|recent| recent.name == "project-5")
                .count(),
            1
        );

        fs::remove_dir_all(&folders[5]).unwrap();
        assert!(
            store
                .recent()
                .iter()
                .all(|recent| recent.name != "project-5")
        );

        let last = folders.last().unwrap();
        store.remove_recent(last).unwrap();
        assert!(
            store
                .recent()
                .iter()
                .all(|recent| recent.path != path_string(&canonical(last)))
        );
    }

    #[test]
    fn sessions_are_per_folder_and_survive_damage() {
        let (dir, store) = store();
        let (a, b) = (dir.path().join("a"), dir.path().join("b"));
        fs::create_dir_all(&a).unwrap();
        fs::create_dir_all(&b).unwrap();
        let session = WorkspaceSession {
            tabs: vec![TabState {
                path: "/a/main.rs".into(),
                cursor: quark_protocol::Pos::new(3, 1),
                scroll_top: 0.0,
                preview: false,
                pinned: true,
                group: 1,
            }],
            active: Some(0),
            ..WorkspaceSession::default()
        };
        store.save_session(&a, &session).unwrap();
        assert_eq!(store.load_session(&a), session);
        assert_eq!(store.load_session(&b), WorkspaceSession::default());

        fs::write(store.session_path(&a), "not json").unwrap();
        assert_eq!(store.load_session(&a), WorkspaceSession::default());
        // The file name does not change between runs.
        assert_eq!(store.session_path(&a), store.session_path(&a));
        assert_ne!(store.session_path(&a), store.session_path(&b));
    }
}
