// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! What the interface knows about the Python environment of the project in
//! view, and the tasks that change it. The dialog that shows it is
//! `overlays::python`.

use leptos::prelude::*;
use quark_protocol::{
    Error, events,
    python::{PYTHON_TASK, PythonAction, PythonPackage, PythonProject, PythonVersion},
    task::{TaskFinished, TaskRun},
};
use quark_ui_kit::{ipc, prelude::*, util};

/// How often to look whether an environment was made or removed elsewhere,
/// in a terminal say, while a Python file is in view.
const LOOK_AGAIN_MS: u32 = 4000;

/// The environment of the project in view, kept for the whole application.
#[derive(Clone, Copy)]
pub struct Python {
    pub project: RwSignal<Option<PythonProject>>,
    /// The task that is changing the environment: its run and its name.
    pub busy: RwSignal<Option<(u32, String)>>,
    /// What the last such task was called, if it failed.
    pub failed: RwSignal<Option<String>>,
    /// Counts the times what is installed may have changed.
    pub filled: RwSignal<u32>,
    /// Install the project's dependencies once the environment is made.
    install_next: StoredValue<bool>,
}

pub fn use_python() -> Python {
    expect_context::<Python>()
}

/// What the status bar calls a Python file.
pub fn label(project: &Option<PythonProject>) -> &'static str {
    match project {
        Some(project) if uses_environment(project) => "Python (venv)",
        _ => "Python",
    }
}

fn uses_environment(project: &PythonProject) -> bool {
    project.configured.is_none()
        && project
            .environment
            .as_ref()
            .is_some_and(|environment| !environment.broken)
}

/// Which Python that is.
pub fn describe(project: &Option<PythonProject>) -> String {
    let Some(project) = project else {
        return "Python environment".to_owned();
    };
    if let Some(configured) = &project.configured {
        return format!("Python from the settings: {configured}");
    }
    match &project.environment {
        Some(environment) if environment.broken => {
            format!("The environment {} no longer works", environment.name)
        }
        Some(environment) => match &environment.version {
            Some(version) => format!("Python {version} in {}", environment.name),
            None => format!("Python in {}", environment.name),
        },
        None => "The system\u{2019}s Python. Click to create a virtual environment".to_owned(),
    }
}

impl Python {
    pub fn provide(app: App) {
        let python = Python {
            project: RwSignal::new(None),
            busy: RwSignal::new(None),
            failed: RwSignal::new(None),
            filled: RwSignal::new(0),
            install_next: StoredValue::new(false),
        };
        provide_context(python);
        Effect::new(move |_| {
            app.workspace.track();
            app.active_path();
            python.look(app);
        });
        python.look_again(app);
        ipc::on::<TaskRun>(events::TASK_STARTED, move |run| {
            if run.task.id.starts_with(PYTHON_TASK) {
                python.failed.set(None);
                python.busy.set(Some((run.run_id, run.task.label)));
            }
        });
        ipc::on::<TaskFinished>(events::TASK_FINISHED, move |finished| {
            python.finished(app, &finished);
        });
    }

    fn look_again(self, app: App) {
        util::later(LOOK_AGAIN_MS, move || {
            let wanted = app.overlay.with_untracked(|open| *open == Overlay::Python)
                || app
                    .active_path_untracked()
                    .is_some_and(|path| path.ends_with(".py"));
            // A task that is at work says when it is done.
            if wanted && self.busy.with_untracked(Option::is_none) {
                self.look(app);
            }
            self.look_again(app);
        });
    }

    /// Ask what environment the project in view has now.
    fn look(self, app: App) {
        if app.workspace.with_untracked(Option::is_none) {
            self.project.set(None);
            return;
        }
        let active = app.active_path_untracked();
        spawn(async move {
            let project = match api::python_project(active.as_deref()).await {
                Ok(project) => project,
                Err(error) => {
                    log::warn!("Could not look for a Python environment: {error}");
                    return;
                }
            };
            // The answer to an older question is not about this project.
            if app.active_path_untracked() != active {
                return;
            }
            let changed = self.project.with_untracked(|known| {
                let known = known.as_ref().filter(|known| known.dir == project.dir)?;
                (known.environment != project.environment).then(|| {
                    [&project.environment, &known.environment]
                        .into_iter()
                        .flatten()
                        .map(|environment| environment.path.clone())
                        .next()
                })?
            });
            if self
                .project
                .with_untracked(|known| known.as_ref() != Some(&project))
            {
                self.project.set(Some(project));
            }
            if let Some(path) = changed {
                self.changed(app, path);
            }
        });
    }

    /// The environment in `path` is another than before: imports resolve
    /// anew and programs run with its Python.
    fn changed(self, app: App, path: String) {
        self.filled.update(|count| *count += 1);
        app.refresh_run_targets();
        spawn(async move {
            if let Err(error) = api::python_changed(&path).await {
                log::warn!("Could not read the Python environment again: {error}");
            }
        });
    }

    fn finished(self, app: App, finished: &TaskFinished) {
        let Some((_, label)) = self
            .busy
            .get_untracked()
            .filter(|(run, _)| *run == finished.run_id)
        else {
            return;
        };
        self.busy.set(None);
        let install = self.install_next.get_value();
        self.install_next.set_value(false);
        if finished.exit_code == Some(0) && !finished.cancelled {
            if install {
                self.run(app, PythonAction::Install);
            }
        } else if !finished.cancelled {
            self.failed.set(Some(label));
        }
        // Also after a failure: something may have been done by then.
        let known = self.project.with_untracked(|project| {
            let environment = project.as_ref()?.environment.as_ref()?;
            Some(environment.path.clone())
        });
        match known {
            Some(path) => self.changed(app, path),
            None => self.filled.update(|count| *count += 1),
        }
        self.look(app);
    }

    /// Make the environment, and fill it when `install` is set.
    pub fn create(self, app: App, python: String, replace: bool, install: bool) {
        self.install_next.set_value(install);
        self.run(app, PythonAction::Create { python, replace });
    }

    /// Do `action` as a task in the run log.
    pub fn run(self, app: App, action: PythonAction) {
        if self.busy.with_untracked(Option::is_some) {
            return;
        }
        self.failed.set(None);
        let active = app.active_path_untracked();
        spawn(async move {
            match api::python_task(active.as_deref(), &action).await {
                Ok(task) => app.run_task(task),
                Err(error) => {
                    self.install_next.set_value(false);
                    app.error("Could not change the Python environment", &error);
                }
            }
        });
    }
}

/// The version to offer first: the newest installed one that suits the
/// project, or the newest that does.
pub fn preferred(versions: &[PythonVersion]) -> Option<&PythonVersion> {
    let suits = |version: &&PythonVersion| version.fits && !version.prerelease;
    versions
        .iter()
        .filter(suits)
        .find(|version| version.path.is_some())
        .or_else(|| versions.iter().find(suits))
        .or_else(|| versions.first())
}

/// What the list of versions says about one.
pub fn version_label(version: &PythonVersion) -> String {
    let mut label = format!("Python {}", version.version);
    label.push_str(match version.path {
        Some(_) => " \u{00b7} installed",
        None => " \u{00b7} download",
    });
    if !version.fits {
        label.push_str(" \u{00b7} not for this project");
    }
    label
}

/// Packages the project asked for come first, then by name.
pub fn sorted(mut packages: Vec<PythonPackage>) -> Vec<PythonPackage> {
    packages.sort_by_cached_key(|package| (!package.declared, package.name.to_lowercase()));
    packages
}

/// What to say when a list could not be had.
pub fn reason(error: &Error) -> String {
    error.message.clone()
}

#[cfg(test)]
mod tests {
    use super::*;
    use quark_protocol::python::PythonEnvironment;

    fn version(version: &str, installed: bool, fits: bool) -> PythonVersion {
        PythonVersion {
            version: version.into(),
            path: installed.then(|| format!("/usr/bin/{version}")),
            prerelease: version.contains('a'),
            fits,
        }
    }

    #[test]
    fn an_installed_version_that_suits_is_offered_first() {
        let mut versions = vec![
            version("3.16.0a3", true, true),
            version("3.15.3", false, true),
            version("3.14.2", true, true),
            version("3.9.1", true, false),
        ];
        assert_eq!(preferred(&versions).unwrap().version, "3.14.2");
        versions.remove(2);
        assert_eq!(preferred(&versions).unwrap().version, "3.15.3");
        assert_eq!(preferred(&[]), None);
        assert_eq!(
            version_label(&versions[2]),
            "Python 3.9.1 \u{00b7} installed \u{00b7} not for this project"
        );
    }

    #[test]
    fn the_status_bar_tells_an_environment_from_the_system() {
        let mut project = PythonProject::default();
        assert_eq!(label(&None), "Python");
        assert_eq!(label(&Some(project.clone())), "Python");
        project.environment = Some(PythonEnvironment {
            path: "/p/.venv".into(),
            name: ".venv".into(),
            version: Some("3.14.2".into()),
            broken: false,
        });
        assert_eq!(label(&Some(project.clone())), "Python (venv)");
        assert_eq!(describe(&Some(project.clone())), "Python 3.14.2 in .venv");
        // What the settings name goes first.
        project.configured = Some("/opt/python".into());
        assert_eq!(label(&Some(project.clone())), "Python");
        project.configured = None;
        project.environment.as_mut().unwrap().broken = true;
        assert_eq!(label(&Some(project)), "Python");
    }
}
