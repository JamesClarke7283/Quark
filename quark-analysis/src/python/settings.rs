// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! Ruff settings for a Python file.
//!
//! A project's own configuration (`.ruff.toml`, `ruff.toml` or `[tool.ruff]`
//! in `pyproject.toml`, searched from the file's directory up to the workspace
//! root) wins; without one the user's rule selection applies. Resolved
//! settings are cached per configuration file and re-read when the file
//! changes.

use std::{
    collections::HashMap,
    panic::AssertUnwindSafe,
    path::{Path, PathBuf},
    sync::{Arc, LazyLock},
    time::SystemTime,
};

use parking_lot::Mutex;
use ruff_linter::{UnresolvedRuleSelector, settings::types::PreviewMode};
use ruff_workspace::{
    Settings,
    configuration::{Configuration, RuleSelection},
    resolver::{ConfigurationOrigin, ConfigurationTransformer, resolve_root_settings},
};

/// The rule selection used when neither the project nor the user chose one.
const DEFAULT_SELECT: [&str; 3] = ["E", "F", "W"];

/// The settings to analyse one file with.
#[derive(Debug, Clone)]
pub(crate) struct Resolved {
    pub settings: Arc<Settings>,
    /// Why the project's configuration file was not used, when it exists but
    /// could not be loaded (the settings are the defaults in that case).
    pub config_error: Option<String>,
}

/// What identifies one version of a file on disk.
type Stamp = (Option<SystemTime>, u64);

#[derive(Default)]
struct Cache {
    /// Whether a `pyproject.toml` has a `[tool.ruff]` table.
    pyproject: HashMap<PathBuf, (Stamp, bool)>,
    /// Settings resolved from a configuration file.
    configured: HashMap<PathBuf, (Stamp, Result<Arc<Settings>, String>)>,
    /// Settings built from the user's rule selection, per project root.
    defaults: HashMap<(PathBuf, Vec<String>), (Stamp, Arc<Settings>)>,
}

static CACHE: LazyLock<Mutex<Cache>> = LazyLock::new(Mutex::default);

fn stamp(path: &Path) -> Option<Stamp> {
    let meta = std::fs::metadata(path).ok()?;
    meta.is_file().then(|| (meta.modified().ok(), meta.len()))
}

/// Applies nothing: Quark has no command line overriding the configuration.
struct Unchanged;

impl ConfigurationTransformer for Unchanged {
    fn transform(&self, config: Configuration) -> Configuration {
        config
    }
}

/// The settings for `path`, a file of the workspace at `root`.
pub(crate) fn resolve(path: &Path, root: Option<&Path>, select: &[String]) -> Resolved {
    let directory = path.parent().unwrap_or(path);
    let mut config_error = None;
    if let Some(config) = find_config(directory, root) {
        match configured(&config) {
            Ok(settings) => {
                return Resolved {
                    settings,
                    config_error: None,
                };
            }
            Err(reason) => {
                config_error = Some(format!(
                    "Could not load the Ruff configuration in {}: {reason}. Using the default rules.",
                    config.display()
                ));
            }
        }
    }
    let project_root = match root {
        Some(root) if path.starts_with(root) => root,
        _ => directory,
    };
    Resolved {
        settings: defaults(project_root, select),
        config_error,
    }
}

/// The configuration file that applies to files in `directory`.
fn find_config(directory: &Path, root: Option<&Path>) -> Option<PathBuf> {
    for dir in directory.ancestors() {
        for name in [".ruff.toml", "ruff.toml"] {
            let candidate = dir.join(name);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
        let pyproject = dir.join("pyproject.toml");
        if pyproject_has_ruff(&pyproject) {
            return Some(pyproject);
        }
        if root.is_some_and(|root| root == dir) {
            break;
        }
    }
    None
}

/// Whether the `pyproject.toml` at `path` exists and configures Ruff.
fn pyproject_has_ruff(path: &Path) -> bool {
    let Some(current) = stamp(path) else {
        return false;
    };
    if let Some((cached, has)) = CACHE.lock().pyproject.get(path)
        && *cached == current
    {
        return *has;
    }
    let has = std::fs::read_to_string(path)
        .ok()
        .and_then(|text| text.parse::<toml::Table>().ok())
        .and_then(|table| {
            table
                .get("tool")
                .and_then(|tool| tool.get("ruff"))
                .map(|ruff| ruff.is_table())
        })
        .unwrap_or(false);
    CACHE
        .lock()
        .pyproject
        .insert(path.to_path_buf(), (current, has));
    has
}

/// Settings from the configuration file `config`.
fn configured(config: &Path) -> Result<Arc<Settings>, String> {
    let current = stamp(config).unwrap_or((None, 0));
    if let Some((cached, result)) = CACHE.lock().configured.get(config)
        && *cached == current
    {
        return result.clone();
    }
    // Ruff's configuration loader is not ours to vouch for: a panic in it
    // must not take the analysis thread down.
    let loaded = std::panic::catch_unwind(AssertUnwindSafe(|| {
        resolve_root_settings(config, &Unchanged, ConfigurationOrigin::Ancestor)
    }));
    let result = match loaded {
        Ok(Ok(resolved)) => Ok(Arc::new(resolved.settings)),
        Ok(Err(error)) => Err(error_chain(&error)),
        Err(_) => Err("the configuration could not be read".to_string()),
    };
    CACHE
        .lock()
        .configured
        .insert(config.to_path_buf(), (current, result.clone()));
    result
}

/// The innermost cause of a configuration error, which is the part that says
/// what is wrong (`unknown field …`), on one line.
fn error_chain(error: &anyhow::Error) -> String {
    let message = error
        .chain()
        .last()
        .map(ToString::to_string)
        .unwrap_or_else(|| error.to_string());
    let first_line = message.lines().next().unwrap_or("invalid configuration");
    first_line.trim().trim_end_matches('.').to_string()
}

/// Settings for a project without Ruff configuration.
fn defaults(project_root: &Path, select: &[String]) -> Arc<Settings> {
    // `requires-python` in the project's `pyproject.toml` still decides the
    // target version, so its stamp is part of the cache key.
    let pyproject_stamp = stamp(&project_root.join("pyproject.toml")).unwrap_or((None, 0));
    let key = (project_root.to_path_buf(), select.to_vec());
    if let Some((cached, settings)) = CACHE.lock().defaults.get(&key)
        && *cached == pyproject_stamp
    {
        return settings.clone();
    }
    let settings = Arc::new(build_defaults(project_root, select));
    CACHE
        .lock()
        .defaults
        .insert(key, (pyproject_stamp, settings.clone()));
    settings
}

fn build_defaults(project_root: &Path, select: &[String]) -> Settings {
    let mut selectors: Vec<UnresolvedRuleSelector> = select
        .iter()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .map(UnresolvedRuleSelector::cli)
        // An unknown selector in the user's settings must not disable linting.
        .filter(|selector| selector.resolve(PreviewMode::Disabled).is_ok())
        .collect();
    if selectors.is_empty() {
        selectors = DEFAULT_SELECT
            .into_iter()
            .map(UnresolvedRuleSelector::cli)
            .collect();
    }
    let mut configuration = Configuration::default();
    configuration.lint.rule_selections = vec![RuleSelection {
        select: Some(selectors),
        ..RuleSelection::default()
    }];
    if let Some(version) = ruff_workspace::pyproject::find_fallback_target_version(project_root) {
        configuration.target_version = Some(version.into());
    }
    let built = std::panic::catch_unwind(AssertUnwindSafe(|| {
        configuration.into_settings(project_root)
    }));
    match built {
        Ok(Ok(settings)) => settings,
        // Building the stock configuration cannot fail; if it ever does, the
        // linter's own defaults are the closest thing to it.
        _ => Settings::default(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ruff_linter::registry::Rule;

    #[test]
    fn user_selection_applies_without_project_configuration() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a.py");
        let resolved = resolve(&file, Some(dir.path()), &[]);
        assert!(resolved.config_error.is_none());
        let rules = &resolved.settings.linter.rules;
        assert!(rules.enabled(Rule::UnusedImport));
        assert!(rules.enabled(Rule::LineTooLong));
        assert!(!rules.enabled(Rule::UnsortedImports));

        let resolved = resolve(
            &file,
            Some(dir.path()),
            &["I".to_string(), "bogus".to_string()],
        );
        let rules = &resolved.settings.linter.rules;
        assert!(rules.enabled(Rule::UnsortedImports));
        assert!(!rules.enabled(Rule::UnusedImport));

        // Only unknown selectors: fall back to the stock selection.
        let resolved = resolve(&file, Some(dir.path()), &["nope".to_string()]);
        assert!(resolved.settings.linter.rules.enabled(Rule::UnusedImport));
    }

    #[test]
    fn project_configuration_wins_and_is_reloaded() {
        let dir = tempfile::tempdir().unwrap();
        let pkg = dir.path().join("pkg");
        std::fs::create_dir(&pkg).unwrap();
        let file = pkg.join("a.py");
        std::fs::write(
            dir.path().join("pyproject.toml"),
            "[project]\nname = \"x\"\n\n[tool.ruff]\nline-length = 120\n\n[tool.ruff.lint]\nselect = [\"I\"]\n",
        )
        .unwrap();
        let resolved = resolve(&file, Some(dir.path()), &[]);
        assert!(resolved.config_error.is_none());
        let linter = &resolved.settings.linter;
        assert!(linter.rules.enabled(Rule::UnsortedImports));
        assert!(!linter.rules.enabled(Rule::UnusedImport));
        assert_eq!(linter.line_length.value(), 120);

        // A nearer `ruff.toml` takes precedence over the root's pyproject.
        std::fs::write(pkg.join("ruff.toml"), "[lint]\nselect = [\"F401\"]\n").unwrap();
        let resolved = resolve(&file, Some(dir.path()), &[]);
        let linter = &resolved.settings.linter;
        assert!(linter.rules.enabled(Rule::UnusedImport));
        assert!(!linter.rules.enabled(Rule::UnsortedImports));
    }

    #[test]
    fn pyproject_without_ruff_table_is_not_configuration() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("pyproject.toml"),
            "[project]\nname = \"x\"\n",
        )
        .unwrap();
        let resolved = resolve(&dir.path().join("a.py"), Some(dir.path()), &[]);
        assert!(resolved.config_error.is_none());
        assert!(resolved.settings.linter.rules.enabled(Rule::UnusedImport));
    }

    #[test]
    fn broken_configuration_falls_back_and_says_why() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("ruff.toml"), "line-length = \"wide\"\n").unwrap();
        let resolved = resolve(&dir.path().join("a.py"), Some(dir.path()), &[]);
        let error = resolved.config_error.expect("an error is reported");
        assert!(error.contains("ruff.toml"), "{error}");
        assert!(resolved.settings.linter.rules.enabled(Rule::UnusedImport));
    }

    #[test]
    fn configuration_above_the_root_is_ignored() {
        let outer = tempfile::tempdir().unwrap();
        std::fs::write(outer.path().join("ruff.toml"), "[lint]\nselect = [\"I\"]\n").unwrap();
        let root = outer.path().join("project");
        std::fs::create_dir(&root).unwrap();
        let resolved = resolve(&root.join("a.py"), Some(&root), &[]);
        assert!(resolved.settings.linter.rules.enabled(Rule::UnusedImport));
        assert!(
            !resolved
                .settings
                .linter
                .rules
                .enabled(Rule::UnsortedImports)
        );
    }
}
