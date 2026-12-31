// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! The tasks that change what a Rust, Go or JavaScript project depends on,
//! followed for the whole application. The dialog that starts them is
//! `overlays::dependencies`.

use leptos::prelude::*;
use quark_protocol::{
    Language,
    dependencies::{DEPENDENCY_TASK, Dependency, DependencyAction, DependencyGroup, Ecosystem},
    events,
    task::{TaskFinished, TaskRun},
};
use quark_ui_kit::{ipc, prelude::*, util};

#[derive(Clone, Copy)]
pub struct Dependencies {
    /// The task that is at work: its run and its name.
    pub busy: RwSignal<Option<(u32, String)>>,
    /// What the last such task was called, if it failed.
    pub failed: RwSignal<Option<String>>,
    /// Counts the times the lists may have changed.
    pub changed: RwSignal<u32>,
}

pub fn use_dependencies() -> Dependencies {
    expect_context::<Dependencies>()
}

impl Dependencies {
    pub fn provide(app: App) {
        let store = Dependencies {
            busy: RwSignal::new(None),
            failed: RwSignal::new(None),
            changed: RwSignal::new(0),
        };
        provide_context(store);
        ipc::on::<TaskRun>(events::TASK_STARTED, move |run| {
            if run.task.id.starts_with(DEPENDENCY_TASK) {
                store.failed.set(None);
                store.busy.set(Some((run.run_id, run.task.label)));
            }
        });
        ipc::on::<TaskFinished>(events::TASK_FINISHED, move |finished| {
            let ours = store.busy.get_untracked();
            let Some((_, label)) = ours.filter(|(run, _)| *run == finished.run_id) else {
                return;
            };
            store.busy.set(None);
            if finished.exit_code != Some(0) && !finished.cancelled {
                store.failed.set(Some(label));
            }
            // Also after a failure: something may have been done by then.
            store.changed.update(|count| *count += 1);
            app.refresh_run_targets();
        });
    }

    /// Do `action` to the project of `manifest`, as a task in the run log.
    pub fn run(self, app: App, manifest: String, action: DependencyAction) {
        if self.busy.with_untracked(Option::is_some) {
            return;
        }
        self.failed.set(None);
        spawn(async move {
            match api::dependency_task(&manifest, &action).await {
                Ok(task) => app.run_task(task),
                Err(error) => app.error("Could not change the dependencies", &error),
            }
        });
    }
}

/// The dialog about what the project of the file at `path` depends on, if
/// its file or its language says that there is one.
pub fn dialog_for(path: &str) -> Option<Overlay> {
    let name = util::file_name(path);
    if Ecosystem::of_manifest(name).is_some() {
        return Some(Overlay::Dependencies(Some(path.to_owned())));
    }
    let language = Language::from_path(path);
    if matches!(name, "pyproject.toml" | "requirements.txt") || language == Language::Python {
        Some(Overlay::Python)
    } else if matches!(language, Language::Rust | Language::Go) || language.is_js_family() {
        Some(Overlay::Dependencies(None))
    } else {
        None
    }
}

/// What the rows of one group stand below. Go writes one list, in which
/// what other modules need is marked.
pub fn heading(kind: Ecosystem, dependency: &Dependency) -> &'static str {
    if dependency.indirect {
        return "Needed by the others";
    }
    match dependency.group {
        DependencyGroup::Normal if kind == Ecosystem::Go => "Modules",
        DependencyGroup::Normal => "Dependencies",
        DependencyGroup::Dev => "For development",
        DependencyGroup::Build => "For the build script",
        DependencyGroup::Optional => "Optional",
        DependencyGroup::Peer => "Expected of whoever uses it",
    }
}

/// What the choice of a group calls it.
pub fn group_label(group: DependencyGroup) -> &'static str {
    match group {
        DependencyGroup::Normal => "Normal",
        DependencyGroup::Dev => "Development",
        DependencyGroup::Build => "Build script",
        DependencyGroup::Optional => "Optional",
        DependencyGroup::Peer => "Peer",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_file_leads_to_the_dependencies_of_its_project() {
        for (path, dialog) in [
            ("/p/src/main.rs", Some(Overlay::Dependencies(None))),
            ("/p/web/app.tsx", Some(Overlay::Dependencies(None))),
            (
                "/p/go.mod",
                Some(Overlay::Dependencies(Some("/p/go.mod".into()))),
            ),
            ("/p/pyproject.toml", Some(Overlay::Python)),
            ("/p/run.py", Some(Overlay::Python)),
            ("/p/settings.json", None),
        ] {
            assert_eq!(dialog_for(path), dialog, "{path}");
        }
    }
}
