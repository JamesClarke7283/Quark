// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! The state every part of the interface shares, and the actions on it.
//!
//! [`App`] is a bundle of signals handed around by context. It holds only
//! plain data from `quark-protocol`; the feature crates keep their own
//! detailed state (text buffers, terminal screens, chat transcripts) and
//! plug into the shared one through commands and hooks.

use std::collections::{BTreeMap, BTreeSet};

use leptos::prelude::*;
use quark_protocol::{
    Error, Range, Severity,
    debug::{
        BreakpointStatus, DebugSessionId, DebugSessionInfo, SessionState, SourceBreakpoint,
        StackFrame,
    },
    fs::{AppInfo, Eol, RecentWorkspace, WorkspaceInfo},
    git::{DiffTarget, GitStatus},
    lang::{Diagnostic, FileDiagnostics, ServerStatus},
    settings::{DockSide, Layout, PanelId, Settings},
    task::{RunTargets, TaskKind, TaskRun, TaskSpec},
};

use crate::{
    api,
    keys::Chord,
    nav::{NavHistory, NavPoint},
    tabs::{ClosedTabs, TabSet},
    ui::{dialog::DialogState, menu::MenuState, toast::Toast},
    util::{file_name, spawn},
};

// ---------------------------------------------------------------------------
// Tabs
// ---------------------------------------------------------------------------

/// Identifies an editor tab for as long as it is open.
pub type TabId = u32;

/// What an editor tab shows.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum TabKind {
    /// The start page.
    Welcome,
    /// A file: text editor, image viewer or a notice for binary files.
    File { path: String },
    /// Working-tree or index changes of a file.
    Diff { path: String, target: DiffTarget },
    /// What a commit did to a file.
    CommitDiff {
        commit: String,
        short_id: String,
        rel_path: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tab {
    pub id: TabId,
    pub kind: TabKind,
    /// A preview tab is replaced by the next file opened with a single click.
    pub preview: bool,
    pub pinned: bool,
    /// Has unsaved changes.
    pub dirty: bool,
    /// Which editor group holds the tab: 0 is the first, 1 the one beside
    /// it (see [`crate::tabs`]).
    pub group: u8,
}

impl Tab {
    /// The file this tab is about, if any.
    pub fn path(&self) -> Option<&str> {
        match &self.kind {
            TabKind::File { path } | TabKind::Diff { path, .. } => Some(path),
            TabKind::Welcome | TabKind::CommitDiff { .. } => None,
        }
    }

    /// The label on the tab.
    pub fn title(&self) -> String {
        match &self.kind {
            TabKind::Welcome => "Welcome".to_owned(),
            TabKind::File { path } => file_name(path).to_owned(),
            TabKind::Diff { path, target } => {
                let which = match target {
                    DiffTarget::Staged => "staged",
                    DiffTarget::Unstaged => "changes",
                    DiffTarget::Head => "since last commit",
                };
                format!("{} ({which})", file_name(path))
            }
            TabKind::CommitDiff {
                short_id, rel_path, ..
            } => format!("{} ({short_id})", file_name(rel_path)),
        }
    }
}

/// A request to show part of a file, consumed by the editor once the file's
/// tab is active.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reveal {
    pub path: String,
    /// What to select and scroll to; `None` leaves the cursor where it is.
    pub range: Option<Range>,
    /// Take keyboard focus as well.
    pub focus: bool,
    /// Distinguishes repeated requests for the same place.
    pub nonce: u32,
}

/// What the status bar shows about the focused editor.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CursorInfo {
    pub path: String,
    pub line: u32,
    pub col: u32,
    /// Number of selected characters (0 when nothing is selected).
    pub selected: u32,
    pub cursors: u32,
    pub language: String,
    pub eol: Eol,
    pub encoding: String,
    pub insert_spaces: bool,
    pub tab_size: u8,
}

// ---------------------------------------------------------------------------
// Diagnostics
// ---------------------------------------------------------------------------

/// Every problem the backend has reported, by file and producer.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Diagnostics {
    files: BTreeMap<String, Vec<FileDiagnostics>>,
    /// The files and producers heard from since the store was last
    /// emptied, whether they had anything to report or not.
    heard: BTreeSet<(String, String)>,
}

/// What the identifier of a task that installs a language server starts
/// with; the server's follows.
const INSTALL_TASK: &str = "quark:install:";

/// The language server that `task` installs, if that is what it does.
pub fn installs_server(task: &TaskSpec) -> Option<&str> {
    task.id.strip_prefix(INSTALL_TASK)
}

/// Which problems the Problems panel lists.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProblemFilter {
    pub errors: bool,
    pub warnings: bool,
    /// What linters suggest, and hints.
    pub suggestions: bool,
}

impl Default for ProblemFilter {
    fn default() -> Self {
        Self {
            errors: true,
            warnings: true,
            suggestions: true,
        }
    }
}

impl ProblemFilter {
    pub fn shows(self, severity: Severity) -> bool {
        match severity {
            Severity::Error => self.errors,
            Severity::Warning => self.warnings,
            Severity::Info | Severity::Hint => self.suggestions,
        }
    }
}

impl Diagnostics {
    /// Replace what one producer says about one file.
    pub fn update(&mut self, report: FileDiagnostics) {
        self.heard
            .insert((report.path.clone(), report.producer.clone()));
        self.place(report);
    }

    fn place(&mut self, report: FileDiagnostics) {
        let path = report.path.clone();
        let entry = self.files.entry(path.clone()).or_default();
        entry.retain(|existing| existing.producer != report.producer);
        if !report.diagnostics.is_empty() {
            entry.push(report);
        }
        if entry.is_empty() {
            self.files.remove(&path);
        }
    }

    /// Take in a list of everything the backend knew when it was asked.
    /// The answer travelled for a moment, and reports may have arrived
    /// meanwhile: what a producer has said about a file since the store was
    /// emptied is newer than the list and stays.
    pub fn seed(&mut self, reports: Vec<FileDiagnostics>) {
        for report in reports {
            let key = (report.path.clone(), report.producer.clone());
            if !self.heard.contains(&key) {
                self.place(report);
            }
        }
    }

    pub fn clear(&mut self) {
        self.files.clear();
        self.heard.clear();
    }

    /// Whether anything is reported for `path`.
    pub fn has(&self, path: &str) -> bool {
        self.files.contains_key(path)
    }

    /// The text in `replaced` of `path` became `text`: move the problems
    /// reported there along with it, so that they stay on the code they are
    /// about until the tools report again. A problem whose text was removed
    /// goes with it.
    pub fn shift(&mut self, path: &str, replaced: Range, text: &str) {
        let Some(reports) = self.files.get_mut(path) else {
            return;
        };
        for report in reports.iter_mut() {
            report.diagnostics.retain_mut(|diagnostic| {
                match diagnostic.range.after_edit(replaced, text) {
                    Some(range) => {
                        diagnostic.range = range;
                        true
                    }
                    None => false,
                }
            });
        }
        reports.retain(|report| !report.diagnostics.is_empty());
        if reports.is_empty() {
            self.files.remove(path);
        }
    }

    /// The problems of one file, all producers merged, in document order.
    pub fn of(&self, path: &str) -> Vec<Diagnostic> {
        let mut all: Vec<Diagnostic> = self
            .files
            .get(path)
            .into_iter()
            .flatten()
            .flat_map(|report| report.diagnostics.iter().cloned())
            .collect();
        all.sort_by(|a, b| {
            (a.range.start, a.severity as u8).cmp(&(b.range.start, b.severity as u8))
        });
        all.dedup_by(|a, b| a.range == b.range && a.message == b.message);
        all
    }

    /// Files that have problems, with them, sorted by path.
    pub fn files(&self) -> Vec<(String, Vec<Diagnostic>)> {
        self.files
            .keys()
            .map(|path| (path.clone(), self.of(path)))
            .filter(|(_, list)| !list.is_empty())
            .collect()
    }

    /// `(errors, warnings)` in one file.
    pub fn counts_of(&self, path: &str) -> (usize, usize) {
        count(self.files.get(path).into_iter().flatten())
    }

    /// `(errors, warnings)` in the whole workspace.
    pub fn counts(&self) -> (usize, usize) {
        count(self.files.values().flatten())
    }

    /// How many suggestions there are in the whole workspace: what is
    /// neither an error nor a warning.
    pub fn suggestions(&self) -> usize {
        self.files
            .values()
            .flatten()
            .flat_map(|report| &report.diagnostics)
            .filter(|diagnostic| matches!(diagnostic.severity, Severity::Info | Severity::Hint))
            .count()
    }

    /// The worst severity at or below a directory or file path, for the
    /// explorer's decorations.
    pub fn worst_within(&self, path: &str) -> Option<Severity> {
        let mut worst: Option<Severity> = None;
        for (file, reports) in &self.files {
            if !crate::util::is_within(path, file) {
                continue;
            }
            for diagnostic in reports.iter().flat_map(|report| &report.diagnostics) {
                match diagnostic.severity {
                    Severity::Error => return Some(Severity::Error),
                    Severity::Warning => worst = Some(Severity::Warning),
                    _ => {}
                }
            }
        }
        worst
    }
}

fn count<'a>(reports: impl Iterator<Item = &'a FileDiagnostics>) -> (usize, usize) {
    let mut errors = 0;
    let mut warnings = 0;
    for diagnostic in reports.flat_map(|report| &report.diagnostics) {
        match diagnostic.severity {
            Severity::Error => errors += 1,
            Severity::Warning => warnings += 1,
            _ => {}
        }
    }
    (errors, warnings)
}

/// File-system change batches reported by the watcher, kept in a short
/// ring so that rapid events arriving before an effect runs are never lost.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct FsChanges {
    serial: u64,
    batches: Vec<(u64, Vec<String>)>,
}

impl FsChanges {
    const KEEP: usize = 64;

    pub fn push(&mut self, paths: Vec<String>) {
        if paths.is_empty() {
            return;
        }
        self.serial += 1;
        self.batches.push((self.serial, paths));
        if self.batches.len() > Self::KEEP {
            let excess = self.batches.len() - Self::KEEP;
            self.batches.drain(..excess);
        }
    }

    pub fn serial(&self) -> u64 {
        self.serial
    }

    /// Every path reported after `seen`, advancing `seen` to the latest batch.
    pub fn since(&self, seen: &mut u64) -> Vec<String> {
        let mut out = Vec::new();
        for (serial, paths) in &self.batches {
            if *serial > *seen {
                out.extend(paths.iter().cloned());
                *seen = *serial;
            }
        }
        out
    }
}

// ---------------------------------------------------------------------------
// Debugging
// ---------------------------------------------------------------------------

/// The debugger as the whole interface needs to know it.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct DebugState {
    pub sessions: Vec<DebugSessionInfo>,
    /// The session the toolbar and panels act on.
    pub active: Option<DebugSessionId>,
    /// Where the active session is stopped.
    pub stopped: Option<StoppedAt>,
    /// Verification status reported by the active debugger, per source file.
    pub breakpoints: BTreeMap<String, Vec<BreakpointStatus>>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct StoppedAt {
    pub session: DebugSessionId,
    pub thread: Option<i64>,
    pub reason: String,
    pub description: Option<String>,
    /// The frame selected in the call stack; the editor marks its line.
    pub frame: Option<StackFrame>,
}

impl DebugState {
    pub fn active_session(&self) -> Option<&DebugSessionInfo> {
        let id = self.active?;
        self.sessions.iter().find(|session| session.id == id)
    }

    /// Whether a debug session is alive.
    pub fn is_active(&self) -> bool {
        self.active_session()
            .is_some_and(|session| session.state != SessionState::Ended)
    }

    pub fn is_stopped(&self) -> bool {
        self.active_session()
            .is_some_and(|session| session.state == SessionState::Stopped)
    }

    /// The status the debugger reported for the breakpoint at `line` of `path`.
    pub fn breakpoint_status(&self, path: &str, line: u32) -> Option<&BreakpointStatus> {
        self.breakpoints
            .get(path)?
            .iter()
            .find(|status| status.requested_line == line || status.line == line)
    }
}

// ---------------------------------------------------------------------------
// Overlays, commands, drag state
// ---------------------------------------------------------------------------

/// The modal surface currently open above the workbench.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum Overlay {
    #[default]
    None,
    /// The command palette and its modes.
    Palette(PaletteMode),
    Settings(SettingsSection),
    /// Search the official language references.
    Documentation,
    /// The Python environment of the project in view.
    Python,
    /// What a project depends on: that of this manifest, or of the file in
    /// view.
    Dependencies(Option<String>),
    About,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PaletteMode {
    /// Go to file.
    Files,
    /// Run a command (`>`).
    Commands,
    /// Go to a symbol in the workspace (`#`).
    Symbols,
    /// Go to a symbol in the file (`@`).
    Outline,
    /// Go to a line (`:`).
    Line,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum SettingsSection {
    #[default]
    Appearance,
    Editor,
    Terminal,
    Files,
    Languages,
    Browser,
    SourceControl,
    Assistant,
    Providers,
    /// The Model Context Protocol servers that lend the assistant tools.
    Mcp,
    /// The skills the assistant can be given with `$name`.
    Skills,
    Keyboard,
}

/// Where a command may be triggered from the keyboard.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum When {
    /// Anywhere.
    #[default]
    Always,
    /// Only while a code editor has focus.
    EditorFocus,
    /// Only while a file tab is active.
    EditorOpen,
    /// Only while a debug session is alive.
    Debugging,
}

/// Something the user can do: shown in the command palette, bound to a key,
/// run from menus.
#[derive(Clone)]
pub struct Command {
    /// Stable identifier, also the key in the settings' keymap: `file.save`.
    pub id: &'static str,
    /// Sentence-case title for the palette: "Save file".
    pub title: &'static str,
    /// Group shown before the title in the palette: "File".
    pub category: &'static str,
    pub icon: &'static str,
    /// Default key chord(s) in keymap notation, separated by `|`; empty for none.
    pub keys: &'static str,
    pub when: When,
    /// Hidden from the palette (still bindable).
    pub hidden: bool,
    /// A shortcut the focused view handles by itself (the editor's own
    /// keys): shown beside the command, never dispatched from here.
    pub shown_keys: &'static str,
    /// Which registration the command belongs to; zero for the commands
    /// that exist as long as the application does.
    pub scope: u32,
    pub run: Callback<()>,
}

impl Command {
    pub fn new(
        id: &'static str,
        category: &'static str,
        title: &'static str,
        run: impl Fn() + Send + Sync + 'static,
    ) -> Self {
        Self {
            id,
            title,
            category,
            icon: "",
            keys: "",
            when: When::Always,
            hidden: false,
            shown_keys: "",
            scope: 0,
            run: Callback::new(move |()| run()),
        }
    }
    pub fn icon(mut self, icon: &'static str) -> Self {
        self.icon = icon;
        self
    }
    pub fn keys(mut self, keys: &'static str) -> Self {
        self.keys = keys;
        self
    }
    pub fn when(mut self, when: When) -> Self {
        self.when = when;
        self
    }
    pub fn hidden(mut self) -> Self {
        self.hidden = true;
        self
    }
    /// Show `keys` as the command's shortcut without binding it: for keys
    /// the view the command acts on handles itself.
    pub fn shown_keys(mut self, keys: &'static str) -> Self {
        self.shown_keys = keys;
        self
    }
}

/// A panel being dragged to another dock.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PanelDrag {
    pub panel: PanelId,
    /// Pointer position in viewport pixels.
    pub x: f64,
    pub y: f64,
    /// The dock and index it would land in if released now.
    pub target: Option<(DockSide, usize)>,
}

/// What the editor crate tells the rest of the interface about the focused
/// document on request.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ActiveDocument {
    pub path: String,
    pub text: String,
    /// The primary selection, when it is not empty.
    pub selection: Option<(Range, String)>,
}

/// Functions the feature crates install so that shared code can reach them.
#[derive(Clone, Copy)]
pub struct Hooks {
    /// The focused document and selection (installed by the editor).
    pub active_document: Callback<(), Option<ActiveDocument>>,
    /// Save every modified document and report whether all saves succeeded
    /// (installed by the editor).
    pub save_all: Callback<Option<Callback<bool>>, ()>,
    /// Save the document at this path, then report whether it worked
    /// (installed by the editor).
    pub save: Callback<(String, Callback<bool>), ()>,
    /// Put text into the focused document at its cursor, replacing the
    /// selection; false when no document is open (installed by the editor).
    pub insert: Callback<String, bool>,
}

impl Default for Hooks {
    fn default() -> Self {
        Self {
            active_document: Callback::new(|()| None),
            save_all: Callback::new(|done: Option<Callback<bool>>| {
                if let Some(done) = done {
                    done.run(true);
                }
            }),
            save: Callback::new(|(_, done): (String, Callback<bool>)| done.run(true)),
            insert: Callback::new(|_: String| false),
        }
    }
}

// ---------------------------------------------------------------------------
// App
// ---------------------------------------------------------------------------

/// The shared state. Cheap to copy; get it with [`use_app`].
#[derive(Clone, Copy)]
pub struct App {
    pub info: RwSignal<AppInfo>,
    /// True until start-up has loaded the settings and reopened the folder:
    /// until then "nothing is open" is not yet a fact worth showing.
    pub starting: RwSignal<bool>,
    pub settings: RwSignal<Settings>,
    /// Incremented after `settings_save` has been applied by the backend, so
    /// views that ask the backend using settings (such as the file tree) reload
    /// after the new settings are in place.
    pub settings_saved: RwSignal<u64>,
    /// Whether the system asks for a dark appearance.
    pub system_dark: RwSignal<bool>,
    pub workspace: RwSignal<Option<WorkspaceInfo>>,
    pub recent: RwSignal<Vec<RecentWorkspace>>,
    pub layout: RwSignal<Layout>,

    pub tabs: RwSignal<Vec<Tab>>,
    /// The tab the user works in.
    pub active_tab: RwSignal<Option<TabId>>,
    /// The tab the other editor group shows, while there are two groups.
    pub side_tab: RwSignal<Option<TabId>>,
    /// The share of the editor area the first group takes beside the second.
    pub split: RwSignal<f64>,
    /// The files of tabs closed lately, for opening them again.
    pub closed_tabs: RwSignal<ClosedTabs>,
    pub reveal: RwSignal<Option<Reveal>>,
    pub cursor: RwSignal<Option<CursorInfo>>,
    /// Where the user has been, for going back and forward.
    pub nav: RwSignal<NavHistory>,
    /// The assistant's conversation on show, by id: remembered with the
    /// folder, and put back when the folder is opened again.
    pub conversation: RwSignal<Option<String>>,

    pub git: RwSignal<GitStatus>,
    pub diagnostics: RwSignal<Diagnostics>,
    /// What the Problems panel lists, kept while the panel is closed.
    pub problem_filter: RwSignal<ProblemFilter>,
    pub servers: RwSignal<Vec<ServerStatus>>,

    pub run_targets: RwSignal<RunTargets>,
    /// Tasks that are running now.
    pub tasks: RwSignal<Vec<TaskRun>>,
    /// The run target the Run button uses (its `TaskSpec::id`).
    pub selected_run: RwSignal<Option<String>>,
    pub selected_build: RwSignal<Option<String>>,
    pub breakpoints: RwSignal<BTreeMap<String, Vec<SourceBreakpoint>>>,
    pub debug: RwSignal<DebugState>,

    /// Paths reported changed on disk, kept in a short ring so rapid batches
    /// are never dropped before effects drain them.
    pub fs_changed: RwSignal<FsChanges>,

    pub overlay: RwSignal<Overlay>,
    pub toasts: RwSignal<Vec<Toast>>,
    pub menu: RwSignal<Option<MenuState>>,
    pub dialog: RwSignal<Option<DialogState>>,
    pub panel_drag: RwSignal<Option<PanelDrag>>,
    /// Which part of the interface has keyboard focus, for `When`.
    pub editor_focused: RwSignal<bool>,

    commands: RwSignal<Vec<Command>>,
    hooks: RwSignal<Hooks>,
    next_id: StoredValue<u32>,
    settings_saving: StoredValue<bool>,
    settings_dirty: StoredValue<bool>,
    /// The owner of everything that lives as long as the application.
    root: StoredValue<Owner>,
}

/// The shared state of the running application.
pub fn use_app() -> App {
    expect_context::<App>()
}

impl App {
    /// Create the state with defaults and provide it to the component tree.
    pub fn provide() -> App {
        let app = App {
            info: RwSignal::new(AppInfo {
                version: env!("CARGO_PKG_VERSION").to_owned(),
                os: String::new(),
                arch: String::new(),
                home_dir: String::new(),
                desktop: true,
                startup_path: None,
            }),
            starting: RwSignal::new(true),
            settings: RwSignal::new(Settings::default()),
            settings_saved: RwSignal::new(0),
            system_dark: RwSignal::new(crate::theme::system_prefers_dark()),
            workspace: RwSignal::new(None),
            recent: RwSignal::new(Vec::new()),
            layout: RwSignal::new(Layout::default()),
            tabs: RwSignal::new(Vec::new()),
            active_tab: RwSignal::new(None),
            side_tab: RwSignal::new(None),
            split: RwSignal::new(0.5),
            closed_tabs: RwSignal::new(ClosedTabs::default()),
            reveal: RwSignal::new(None),
            cursor: RwSignal::new(None),
            nav: RwSignal::new(NavHistory::default()),
            conversation: RwSignal::new(None),
            git: RwSignal::new(GitStatus::default()),
            diagnostics: RwSignal::new(Diagnostics::default()),
            problem_filter: RwSignal::new(ProblemFilter::default()),
            servers: RwSignal::new(Vec::new()),
            run_targets: RwSignal::new(RunTargets::default()),
            tasks: RwSignal::new(Vec::new()),
            selected_run: RwSignal::new(None),
            selected_build: RwSignal::new(None),
            breakpoints: RwSignal::new(BTreeMap::new()),
            debug: RwSignal::new(DebugState::default()),
            fs_changed: RwSignal::new(FsChanges::default()),
            overlay: RwSignal::new(Overlay::None),
            toasts: RwSignal::new(Vec::new()),
            menu: RwSignal::new(None),
            dialog: RwSignal::new(None),
            panel_drag: RwSignal::new(None),
            editor_focused: RwSignal::new(false),
            commands: RwSignal::new(Vec::new()),
            hooks: RwSignal::new(Hooks::default()),
            next_id: StoredValue::new(1),
            settings_saving: StoredValue::new(false),
            settings_dirty: StoredValue::new(false),
            root: StoredValue::new(Owner::current().unwrap_or_default()),
        };
        provide_context(app);
        app
    }

    /// Run `create` under the application's own reactive owner, so that the
    /// signals it makes are not disposed with the component, menu or dialog
    /// that happened to ask for them.
    pub fn lasting<T>(&self, create: impl FnOnce() -> T) -> T {
        self.root.get_value().with(create)
    }

    /// A number unique within this run of the application.
    pub fn next_id(&self) -> u32 {
        let id = self.next_id.get_value();
        self.next_id.set_value(id.wrapping_add(1).max(1));
        id
    }

    // ---- Hooks -------------------------------------------------------------

    pub fn hooks(&self) -> Hooks {
        self.hooks.get_untracked()
    }

    pub fn install_hooks(&self, update: impl FnOnce(&mut Hooks)) {
        self.hooks.update(update);
    }

    // ---- Settings ----------------------------------------------------------

    /// Change the settings and store them.
    pub fn update_settings(&self, change: impl FnOnce(&mut Settings)) {
        self.settings.update(change);
        self.save_settings();
    }

    /// Write the current settings (including the panel layout) to disk.
    /// Concurrent saves are serialised so an earlier snapshot can never
    /// overwrite a later one.
    pub fn save_settings(&self) {
        self.settings_dirty.set_value(true);
        if self.settings_saving.get_value() {
            return;
        }
        self.settings_saving.set_value(true);
        let app = *self;
        spawn(async move {
            loop {
                app.settings_dirty.set_value(false);
                let mut settings = app.settings.get_untracked();
                settings.layout = app.layout.get_untracked();
                match api::settings_save(&settings).await {
                    Ok(()) => app.settings_saved.update(|n| *n = n.wrapping_add(1)),
                    Err(error) => log::error!("Could not save the settings: {error}"),
                }
                if !app.settings_dirty.get_value() {
                    app.settings_saving.set_value(false);
                    return;
                }
            }
        });
    }

    // ---- Layout ------------------------------------------------------------

    /// Change the panel layout and remember it.
    pub fn update_layout(&self, change: impl FnOnce(&mut Layout)) {
        self.layout.update(|layout| {
            change(layout);
            layout.sanitize();
        });
        self.save_settings();
    }

    /// Show a panel, opening its dock if needed.
    pub fn reveal_panel(&self, panel: PanelId) {
        let already = self.layout.with_untracked(|layout| {
            layout.side_of(panel).is_some_and(|side| {
                let dock = layout.dock(side);
                dock.visible && dock.active == Some(panel)
            })
        });
        if !already {
            self.update_layout(|layout| layout.reveal(panel));
        }
    }

    /// Show a panel, or hide its dock when it is already showing.
    pub fn toggle_panel(&self, panel: PanelId) {
        self.update_layout(|layout| {
            let side = layout.side_of(panel);
            match side {
                Some(side)
                    if layout.dock(side).visible && layout.dock(side).active == Some(panel) =>
                {
                    layout.dock_mut(side).visible = false;
                }
                _ => layout.reveal(panel),
            }
        });
    }

    pub fn toggle_dock(&self, side: DockSide) {
        self.update_layout(|layout| {
            let dock = layout.dock_mut(side);
            if !dock.panels.is_empty() {
                dock.visible = !dock.visible;
            }
        });
    }

    pub fn reset_layout(&self) {
        self.update_layout(|layout| *layout = Layout::default());
    }

    /// Whether a panel is showing right now.
    pub fn panel_visible(&self, panel: PanelId) -> bool {
        self.layout.with(|layout| {
            layout.side_of(panel).is_some_and(|side| {
                let dock = layout.dock(side);
                dock.visible && dock.active == Some(panel)
            })
        })
    }

    /// [`App::panel_visible`] for callbacks, which must not subscribe.
    pub fn panel_visible_untracked(&self, panel: PanelId) -> bool {
        self.layout.with_untracked(|layout| {
            layout.side_of(panel).is_some_and(|side| {
                let dock = layout.dock(side);
                dock.visible && dock.active == Some(panel)
            })
        })
    }

    // ---- Tabs --------------------------------------------------------------

    pub fn active(&self) -> Option<Tab> {
        let id = self.active_tab.get()?;
        self.tabs
            .with(|tabs| tabs.iter().find(|tab| tab.id == id).cloned())
    }

    pub fn active_untracked(&self) -> Option<Tab> {
        let id = self.active_tab.get_untracked()?;
        self.tabs
            .with_untracked(|tabs| tabs.iter().find(|tab| tab.id == id).cloned())
    }

    /// The path of the file in the active tab.
    pub fn active_path(&self) -> Option<String> {
        self.active().and_then(|tab| match tab.kind {
            TabKind::File { path } => Some(path),
            _ => None,
        })
    }

    pub fn active_path_untracked(&self) -> Option<String> {
        self.active_untracked().and_then(|tab| match tab.kind {
            TabKind::File { path } => Some(path),
            _ => None,
        })
    }

    /// The tabs and their groups as one, the way [`TabSet`] works on them.
    pub fn tab_set(&self) -> TabSet {
        TabSet::from_parts(
            self.tabs.get_untracked(),
            self.active_tab.get_untracked(),
            self.side_tab.get_untracked(),
        )
    }

    /// Change the tabs and their groups, and tell whoever watches what has
    /// become different.
    fn edit_tabs<T>(&self, change: impl FnOnce(&mut TabSet) -> T) -> T {
        let tabs = self.tabs.get_untracked();
        let active = self.active_tab.get_untracked();
        let side = self.side_tab.get_untracked();
        let mut set = TabSet::from_parts(tabs.clone(), active, side);
        let out = change(&mut set);
        let (now_active, now_side) = (set.active(), set.side());
        if set.tabs != tabs {
            self.tabs.set(set.tabs);
        }
        if now_side != side {
            self.side_tab.set(now_side);
        }
        if now_active != active {
            self.active_tab.set(now_active);
        }
        out
    }

    /// The editor group the user works in: 0, or 1 for the one beside it.
    pub fn focused_group(&self) -> u8 {
        let active = self.active_tab.get();
        self.tabs.with(|tabs| {
            active
                .and_then(|id| tabs.iter().find(|tab| tab.id == id))
                .map_or(0, |tab| tab.group)
        })
    }

    /// The tab an editor group shows.
    pub fn group_tab(&self, group: u8) -> Option<TabId> {
        let side = self.side_tab.get();
        if self.focused_group() == group {
            self.active_tab.get()
        } else {
            side
        }
    }

    /// Whether two editor groups are showing.
    pub fn is_split(&self) -> bool {
        self.side_tab.with(Option::is_some)
    }

    /// Open (or switch to) a tab, in the group the user works in. What is
    /// open in the other group is shown there. A `preview` tab reuses the
    /// group's preview tab; opening the same thing again keeps it.
    pub fn open_tab(&self, kind: TabKind, preview: bool) -> TabId {
        let id = self.next_id();
        self.edit_tabs(|tabs| tabs.open(id, kind, preview))
    }

    /// Open (or bring over) a tab in the other editor group, making it if
    /// there is only one.
    pub fn open_tab_beside(&self, kind: TabKind) -> TabId {
        let id = self.next_id();
        self.edit_tabs(|tabs| tabs.open_beside(id, kind))
    }

    /// Open a file, optionally selecting a range in it.
    pub fn open_file(&self, path: impl Into<String>, range: Option<Range>) {
        self.open_file_with(path, range, false, true);
    }

    pub fn open_file_with(
        &self,
        path: impl Into<String>,
        range: Option<Range>,
        preview: bool,
        focus: bool,
    ) {
        let path = path.into();
        // Going to a place in a file, or to another file, is a jump: the
        // place it starts from is one to come back to.
        if range.is_some() || self.active_path_untracked().as_deref() != Some(path.as_str()) {
            self.nav_leave();
        }
        self.show_file(path, range, preview, focus);
    }

    /// [`App::open_file_with`] without a mark in the history of places: for
    /// showing where something is as it moves (a program being stepped
    /// through) and for going back and forward themselves.
    pub fn show_file(
        &self,
        path: impl Into<String>,
        range: Option<Range>,
        preview: bool,
        focus: bool,
    ) {
        let path = path.into();
        self.open_tab(TabKind::File { path: path.clone() }, preview);
        if range.is_some() || focus {
            self.ask_reveal(path, range, focus);
        }
    }

    /// Open a file beside what the user works in: in the other editor
    /// group, which appears if there is only one.
    pub fn open_file_beside(&self, path: impl Into<String>) {
        let path = path.into();
        self.nav_leave();
        self.open_tab_beside(TabKind::File { path: path.clone() });
        self.ask_reveal(path, None, true);
    }

    /// Ask the editor showing `path` to select `range` and scroll to it,
    /// and to take the keyboard when `focus` says so.
    fn ask_reveal(&self, path: String, range: Option<Range>, focus: bool) {
        let nonce = self.next_id();
        self.reveal.set(Some(Reveal {
            path,
            range,
            focus,
            nonce,
        }));
    }

    /// Give the keyboard to the tab the user works in, when it has an
    /// editor to give it to.
    fn focus_editor(&self) {
        if let Some(path) = self.active_path_untracked() {
            self.ask_reveal(path, None, true);
        }
    }

    /// Close a tab without asking (the caller has dealt with unsaved changes).
    pub fn close_tab(&self, id: TabId) {
        let closed = self.tabs.with_untracked(|tabs| {
            tabs.iter()
                .find(|tab| tab.id == id)
                .and_then(|tab| match &tab.kind {
                    TabKind::File { path } => Some(path.clone()),
                    _ => None,
                })
        });
        if let Some(path) = closed {
            // Where the cursor was, when this is the file the user is in.
            let pos = self.cursor.with_untracked(|cursor| {
                cursor
                    .as_ref()
                    .filter(|cursor| cursor.path == path)
                    .map(|cursor| quark_protocol::Pos::new(cursor.line, cursor.col))
            });
            self.closed_tabs
                .update(|closed| closed.closed(NavPoint::new(path, pos.unwrap_or_default())));
        }
        self.edit_tabs(|tabs| tabs.close(id));
    }

    /// Open the file whose tab was closed last, where the cursor was in it.
    /// False when there is none.
    pub fn reopen_closed_tab(&self) -> bool {
        let open: Vec<String> = self.tabs.with_untracked(|tabs| {
            tabs.iter()
                .filter_map(|tab| match &tab.kind {
                    TabKind::File { path } => Some(path.clone()),
                    _ => None,
                })
                .collect()
        });
        let place = self
            .closed_tabs
            .try_update(|closed| closed.reopen(|path| open.iter().any(|known| known == path)))
            .flatten();
        match place {
            Some(place) => {
                let range =
                    (place.pos != quark_protocol::Pos::default()).then(|| Range::point(place.pos));
                self.open_file(place.path, range);
                true
            }
            None => false,
        }
    }

    /// Give the keyboard to the editor of the tab the user works in, when
    /// it shows a file.
    pub fn focus_active_editor(&self) {
        self.focus_editor();
    }

    /// Mark every tab that shows `path` as having unsaved changes, or not.
    pub fn set_dirty(&self, path: &str, dirty: bool) {
        let is = |tab: &Tab| matches!(&tab.kind, TabKind::File { path: open } if open == path);
        let changed = self
            .tabs
            .with_untracked(|tabs| tabs.iter().any(|tab| is(tab) && tab.dirty != dirty));
        if changed {
            self.tabs.update(|tabs| {
                for tab in tabs.iter_mut().filter(|tab| is(tab)) {
                    tab.dirty = dirty;
                    if dirty {
                        tab.preview = false;
                    }
                }
            });
        }
    }

    /// Switch to the next (`step = 1`) or previous (`-1`) tab of the group
    /// the user works in.
    pub fn cycle_tab(&self, step: isize) {
        if let Some(next) = self.tab_set().step(step) {
            self.activate_tab(next);
        }
    }

    /// Switch to a tab the user chose.
    pub fn activate_tab(&self, id: TabId) {
        if self.active_tab.get_untracked() != Some(id) {
            self.nav_leave();
            self.focus_tab(id);
        }
    }

    /// Show a tab and work in it, without a mark in the history of places.
    pub fn focus_tab(&self, id: TabId) {
        self.edit_tabs(|tabs| tabs.focus_tab(id));
    }

    /// The user has turned to an editor group (pressed something in it):
    /// what it shows is what they work in now.
    pub fn focus_group(&self, group: u8) {
        let tabs = self.tab_set();
        if tabs.focus() != group && tabs.shown(group).is_some() {
            self.nav_leave();
            self.edit_tabs(|tabs| tabs.focus_group(group));
        }
    }

    /// The user has turned to the editor of `path` (it has the keyboard):
    /// its tab is the one they work in now.
    pub fn focus_file(&self, path: &str) {
        if self.active_path_untracked().as_deref() == Some(path) {
            return;
        }
        let tab = self.tabs.with_untracked(|tabs| {
            tabs.iter()
                .find(|tab| matches!(&tab.kind, TabKind::File { path: open } if open == path))
                .map(|tab| tab.id)
        });
        if let Some(tab) = tab {
            self.nav_leave();
            self.focus_tab(tab);
        }
    }

    /// Move to the other editor group and give its editor the keyboard.
    /// False when there is only one group.
    pub fn focus_other_group(&self) -> bool {
        let Some(side) = self.side_tab.get_untracked() else {
            return false;
        };
        self.nav_leave();
        self.focus_tab(side);
        self.focus_editor();
        true
    }

    /// Put a tab into an editor group, in front of the tab `before` or at
    /// the end, and work in it there.
    pub fn move_tab(&self, id: TabId, group: u8, before: Option<TabId>) {
        self.edit_tabs(|tabs| tabs.move_to(id, group, before));
        self.focus_editor();
    }

    /// Move a tab to the other editor group, which appears if there is only
    /// one. False when that would change nothing: the only tab there is has
    /// nothing to be beside.
    pub fn move_tab_across(&self, id: TabId) -> bool {
        let moved = self.edit_tabs(|tabs| {
            let Some(group) = tabs.group_of(id) else {
                return false;
            };
            if !tabs.can_move_across(id) {
                return false;
            }
            tabs.move_to(id, 1 - group, None);
            true
        });
        if moved {
            self.focus_editor();
        }
        moved
    }

    /// The tab an editor group shows, for callbacks, which must not
    /// subscribe.
    pub fn group_tab_untracked(&self, group: u8) -> Option<TabId> {
        self.tab_set().shown(group)
    }

    /// Put back the tabs of an earlier session, each with whether it was
    /// pinned and the group it was in; `active` and `side` are the places
    /// in that list of the tab the user worked in and of the one the other
    /// group showed. Returns the tab of each entry.
    pub fn restore_tabs(
        &self,
        stored: impl IntoIterator<Item = (TabKind, bool, u8)>,
        active: Option<usize>,
        side: Option<usize>,
    ) -> Vec<TabId> {
        let mut tabs: Vec<Tab> = Vec::new();
        let mut ids = Vec::new();
        for (kind, pinned, group) in stored {
            // The same thing twice is one tab.
            let id = match tabs.iter().find(|tab| tab.kind == kind) {
                Some(open) => open.id,
                None => {
                    let id = self.next_id();
                    tabs.push(Tab {
                        id,
                        kind,
                        preview: false,
                        pinned,
                        dirty: false,
                        group: group.min(1),
                    });
                    id
                }
            };
            ids.push(id);
        }
        let pick = |index: Option<usize>| index.and_then(|index| ids.get(index).copied());
        let set = TabSet::from_parts(tabs, pick(active).or(ids.last().copied()), pick(side));
        let (now_active, now_side) = (set.active(), set.side());
        self.tabs.set(set.tabs);
        self.side_tab.set(now_side);
        self.active_tab.set(now_active);
        ids
    }

    /// Forget every tab: the folder they belonged to is closing.
    pub fn clear_tabs(&self) {
        self.tabs.set(Vec::new());
        self.side_tab.set(None);
        self.active_tab.set(None);
        self.closed_tabs.update(ClosedTabs::clear);
    }

    // ---- Going back and forward --------------------------------------------

    /// Where the user is, when that is a place in a file.
    pub fn nav_here(&self) -> Option<NavPoint> {
        let path = self.active_path_untracked()?;
        let pos = self.cursor.with_untracked(|cursor| {
            cursor
                .as_ref()
                .filter(|cursor| cursor.path == path)
                .map(|cursor| quark_protocol::Pos::new(cursor.line, cursor.col))
        });
        // A file without a text cursor (an image, a file still loading) is
        // a place all the same.
        Some(NavPoint::new(path, pos.unwrap_or_default()))
    }

    /// Remember where the user is, before a jump takes them elsewhere.
    pub fn nav_leave(&self) {
        if let Some(here) = self.nav_here() {
            self.nav_leave_at(here);
        }
    }

    /// Remember `from` as a place the user jumped away from.
    pub fn nav_leave_at(&self, from: NavPoint) {
        self.nav.update(|nav| nav.leave(from));
    }

    /// Return to where the user was before the last jump.
    pub fn go_back(&self) {
        let here = self.nav_here();
        if let Some(target) = self.nav.try_update(|nav| nav.go_back(here)).flatten() {
            self.show_file(target.path, Some(Range::point(target.pos)), false, true);
        }
    }

    /// Undo the last "go back".
    pub fn go_forward(&self) {
        let here = self.nav_here();
        if let Some(target) = self.nav.try_update(|nav| nav.go_forward(here)).flatten() {
            self.show_file(target.path, Some(Range::point(target.pos)), false, true);
        }
    }

    // ---- Commands ----------------------------------------------------------

    pub fn register(&self, command: Command) {
        self.commands.update(|commands| {
            commands.retain(|existing| existing.id != command.id);
            commands.push(command);
        });
    }

    pub fn register_all(&self, list: impl IntoIterator<Item = Command>) {
        self.commands.update(|commands| {
            for command in list {
                commands.retain(|existing| existing.id != command.id);
                commands.push(command);
            }
        });
    }

    /// Register commands that act on the view being built: they are taken
    /// away again when that view goes, so that nothing can run a command
    /// whose view no longer exists. (A view of the same kind that has
    /// meanwhile registered the same commands keeps its own.)
    pub fn register_scoped(&self, list: impl IntoIterator<Item = Command>) {
        let scope = self.next_id();
        let commands = self.commands;
        self.register_all(list.into_iter().map(|command| Command { scope, ..command }));
        on_cleanup(move || {
            commands.try_update(|commands| commands.retain(|command| command.scope != scope));
        });
    }

    pub fn commands(&self) -> Vec<Command> {
        self.commands.get()
    }

    /// Whether a command makes sense right now, for lists of commands.
    /// (Asked while a palette or menu has the keyboard, so "the editor has
    /// focus" is taken to mean that an editor is open.)
    pub fn command_applies(&self, command: &Command) -> bool {
        match command.when {
            When::Always => true,
            When::EditorOpen | When::EditorFocus => self.active_path_untracked().is_some(),
            When::Debugging => self.debug.with_untracked(DebugState::is_active),
        }
    }

    /// Run a command by id. Returns whether it exists.
    pub fn exec(&self, id: &str) -> bool {
        let run = self.commands.with_untracked(|commands| {
            commands
                .iter()
                .find(|command| command.id == id)
                .map(|c| c.run)
        });
        match run {
            Some(run) => {
                run.run(());
                true
            }
            None => {
                log::warn!("Unknown command `{id}`");
                false
            }
        }
    }

    /// The key chords bound to a command: the user's keymap entry if there
    /// is one, otherwise the defaults.
    pub fn chords_of(&self, command: &Command) -> Vec<Chord> {
        let custom = self
            .settings
            .with(|settings| settings.keymap.get(command.id).cloned());
        let notation = custom.as_deref().unwrap_or(command.keys);
        notation.split('|').filter_map(Chord::parse).collect()
    }

    /// How the first key chord of a command is written, for menus and tooltips.
    pub fn key_label(&self, id: &str) -> Option<String> {
        let command = self
            .commands
            .with(|commands| commands.iter().find(|command| command.id == id).cloned())?;
        self.chords_of(&command)
            .first()
            .map(Chord::display)
            .or_else(|| {
                command
                    .shown_keys
                    .split('|')
                    .find_map(Chord::parse)
                    .map(|chord| chord.display())
            })
    }

    /// The command a key chord triggers in the current focus context.
    pub fn command_for(&self, chord: &Chord) -> Option<Command> {
        let editor_focused = self.editor_focused.get_untracked();
        let editor_open = self.active_path_untracked().is_some();
        let debugging = self.debug.with_untracked(DebugState::is_active);
        self.commands.with_untracked(|commands| {
            commands
                .iter()
                .filter(|command| match command.when {
                    When::Always => true,
                    When::EditorFocus => editor_focused,
                    When::EditorOpen => editor_open,
                    When::Debugging => debugging,
                })
                .filter(|command| self.chords_of_untracked(command).contains(chord))
                // The narrower the condition, the stronger the claim on
                // the chord: F5 continues while debugging and starts
                // otherwise. Among equals the first registered wins.
                .rev()
                .max_by_key(|command| match command.when {
                    When::Debugging => 3,
                    When::EditorFocus => 2,
                    When::EditorOpen => 1,
                    When::Always => 0,
                })
                .cloned()
        })
    }

    fn chords_of_untracked(&self, command: &Command) -> Vec<Chord> {
        let custom = self
            .settings
            .with_untracked(|settings| settings.keymap.get(command.id).cloned());
        let notation = custom.as_deref().unwrap_or(command.keys);
        notation.split('|').filter_map(Chord::parse).collect()
    }

    // ---- Feedback ----------------------------------------------------------

    /// Tell the user something briefly.
    pub fn toast(&self, toast: Toast) {
        let id = self.next_id();
        let toasts = self.toasts;
        let duration = toast.duration_ms;
        toasts.update(|list| {
            list.push(Toast { id, ..toast });
            if list.len() > 4 {
                list.remove(0);
            }
        });
        if duration > 0 {
            // Not the scope's own timer: a toast raised from inside an
            // effect must still go away after that effect has run again.
            crate::util::later(duration, move || {
                toasts.update(|list| list.retain(|toast| toast.id != id))
            });
        }
    }

    pub fn info(&self, message: impl Into<String>) {
        self.toast(Toast::info(message));
    }

    pub fn success(&self, message: impl Into<String>) {
        self.toast(Toast::success(message));
    }

    /// Report a failed action. Cancelled operations are not reported.
    pub fn error(&self, context: &str, error: &Error) {
        if error.kind == quark_protocol::ErrorKind::Cancelled {
            return;
        }
        log::error!("{context}: {error}");
        let message = if context.is_empty() {
            error.message.clone()
        } else {
            format!("{context}: {}", error.message)
        };
        self.toast(Toast::error(message));
    }

    // ---- Running -----------------------------------------------------------

    /// The task the Run button would start.
    pub fn current_run_target(&self) -> Option<TaskSpec> {
        let selected = self.selected_run.get();
        self.run_targets.with(|targets| {
            let all = targets.run.iter().chain(&targets.custom);
            selected
                .and_then(|id| all.clone().find(|task| task.id == id).cloned())
                .or_else(|| targets.run.first().cloned())
        })
    }

    /// The task the Build button would start.
    pub fn current_build_target(&self) -> Option<TaskSpec> {
        let selected = self.selected_build.get();
        self.run_targets.with(|targets| {
            selected
                .and_then(|id| targets.build.iter().find(|task| task.id == id).cloned())
                .or_else(|| targets.build.first().cloned())
        })
    }

    /// Ask the backend again what can be built and run.
    pub fn refresh_run_targets(&self) {
        let app = *self;
        if app.workspace.with_untracked(Option::is_none) {
            app.run_targets.set(RunTargets::default());
            return;
        }
        let active = app.active_path_untracked();
        spawn(async move {
            match api::run_targets(active.as_deref()).await {
                Ok(targets) => app.run_targets.set(targets),
                Err(error) => log::warn!("Could not detect run targets: {error}"),
            }
        });
    }

    /// Save every modified document and wait until all writes finish;
    /// returns `false` if any save failed.
    pub async fn save_all(&self) -> bool {
        let (done, wait) = futures::channel::oneshot::channel::<bool>();
        let done = std::sync::Mutex::new(Some(done));
        let notify = self.lasting(|| {
            Callback::new(move |ok: bool| {
                if let Some(done) = done.lock().ok().and_then(|mut done| done.take()) {
                    let _ = done.send(ok);
                }
            })
        });
        self.hooks().save_all.run(Some(notify));
        wait.await.unwrap_or(false)
    }

    /// Start a task in the run log, saving modified files first.
    pub fn run_task(&self, task: TaskSpec) {
        let app = *self;
        app.reveal_panel(PanelId::RunLog);
        spawn(async move {
            if !app.save_all().await {
                return;
            }
            match api::task_run(&task, 120, 30).await {
                Ok(_) => {}
                Err(error) => app.error(&format!("Could not start “{}”", task.label), &error),
            }
        });
    }

    /// Run the command that installs a missing language server, in the run
    /// log: the user sees what happens. The server starts when it is done
    /// (see [`installs_server`]).
    pub fn install_server(&self, server: &ServerStatus) {
        let Some(command) = &server.install else {
            return;
        };
        let mut words = command.split_whitespace().map(str::to_owned);
        let Some(program) = words.next() else { return };
        self.run_task(TaskSpec {
            id: format!("{INSTALL_TASK}{}", server.id),
            label: format!("Install the {}", server.name),
            detail: command.clone(),
            kind: TaskKind::Custom,
            program,
            args: words.collect(),
            ..TaskSpec::default()
        });
    }

    pub fn stop_task(&self, run_id: u32) {
        let app = *self;
        spawn(async move {
            if let Err(error) = api::task_stop(run_id).await {
                app.error("Could not stop the task", &error);
            }
        });
    }

    // ---- Source control ----------------------------------------------------

    pub fn refresh_git(&self) {
        let app = *self;
        if app.workspace.with_untracked(Option::is_none) {
            app.git.set(GitStatus::default());
            return;
        }
        spawn(async move {
            match api::git_status().await {
                Ok(status) => {
                    if app.git.with_untracked(|current| *current != status) {
                        app.git.set(status);
                    }
                }
                Err(error) => log::warn!("Could not read the repository status: {error}"),
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use quark_protocol::Pos;

    fn diagnostic(line: u32, severity: Severity, message: &str) -> Diagnostic {
        Diagnostic {
            range: Range::on_line(line, 0, 3),
            severity,
            message: message.to_owned(),
            source: String::new(),
            code: None,
            code_href: None,
            tags: Vec::new(),
            related: Vec::new(),
        }
    }

    fn report(path: &str, producer: &str, diagnostics: Vec<Diagnostic>) -> FileDiagnostics {
        FileDiagnostics {
            path: path.to_owned(),
            producer: producer.to_owned(),
            version: None,
            diagnostics,
        }
    }

    #[test]
    fn diagnostics_merge_producers_and_count() {
        let mut store = Diagnostics::default();
        store.update(report(
            "/w/a.rs",
            "rust-analyzer",
            vec![diagnostic(4, Severity::Error, "mismatched types")],
        ));
        store.update(report(
            "/w/a.rs",
            "native",
            vec![diagnostic(1, Severity::Warning, "unused")],
        ));
        store.update(report(
            "/w/src/b.py",
            "native",
            vec![diagnostic(0, Severity::Warning, "unused import")],
        ));
        assert_eq!(store.counts(), (1, 2));
        assert_eq!(store.counts_of("/w/a.rs"), (1, 1));
        let merged = store.of("/w/a.rs");
        assert_eq!(merged.len(), 2);
        assert_eq!(merged[0].range.start, Pos::new(1, 0), "sorted by position");
        assert_eq!(store.worst_within("/w"), Some(Severity::Error));
        assert_eq!(store.worst_within("/w/src"), Some(Severity::Warning));
        assert_eq!(store.worst_within("/elsewhere"), None);

        // A producer replacing its report with nothing clears its part only.
        store.update(report("/w/a.rs", "rust-analyzer", Vec::new()));
        assert_eq!(store.counts_of("/w/a.rs"), (0, 1));
        store.update(report("/w/a.rs", "native", Vec::new()));
        assert_eq!(store.files().len(), 1);

        // Suggestions are counted apart from what is wrong.
        assert_eq!(store.suggestions(), 0);
        store.update(report(
            "/w/a.rs",
            "native",
            vec![diagnostic(2, Severity::Info, "could be shorter")],
        ));
        assert_eq!((store.counts(), store.suggestions()), ((0, 1), 1));
    }

    #[test]
    fn a_late_list_does_not_undo_what_was_reported_since() {
        let mut store = Diagnostics::default();
        // While the list of everything was on its way, one file was
        // analysed and another was found to be clean.
        store.update(report(
            "/w/app.ts",
            "native",
            vec![diagnostic(3, Severity::Warning, "unused")],
        ));
        store.update(report("/w/fixed.py", "native", Vec::new()));
        // The list still has the old state of both, and a file nobody has
        // reported on since.
        store.seed(vec![
            report("/w/app.ts", "native", Vec::new()),
            report(
                "/w/fixed.py",
                "native",
                vec![diagnostic(1, Severity::Error, "gone by now")],
            ),
            report(
                "/w/old.rs",
                "rust-analyzer",
                vec![diagnostic(7, Severity::Error, "mismatched types")],
            ),
        ]);
        assert_eq!(store.of("/w/app.ts").len(), 1);
        assert!(store.of("/w/fixed.py").is_empty());
        assert_eq!(store.of("/w/old.rs").len(), 1);
        // Emptied, the store takes a list as it comes.
        store.clear();
        store.seed(vec![report("/w/app.ts", "native", Vec::new())]);
        assert!(store.of("/w/app.ts").is_empty());
    }

    #[test]
    fn problems_move_with_the_text_they_are_about() {
        let mut store = Diagnostics::default();
        store.update(report(
            "/w/a.rs",
            "rust-analyzer",
            vec![
                diagnostic(2, Severity::Error, "first"),
                diagnostic(5, Severity::Warning, "second"),
            ],
        ));
        // A line goes in above both, then the first one's line is deleted.
        store.shift("/w/a.rs", Range::point(Pos::new(0, 0)), "// new\n");
        let lines: Vec<u32> = store
            .of("/w/a.rs")
            .iter()
            .map(|found| found.range.start.line)
            .collect();
        assert_eq!(lines, [3, 6]);
        store.shift("/w/a.rs", Range::new(Pos::new(3, 0), Pos::new(4, 0)), "");
        let left = store.of("/w/a.rs");
        assert_eq!(left.len(), 1);
        assert_eq!(
            (left[0].message.as_str(), left[0].range.start.line),
            ("second", 5)
        );
        // Other files are not touched; a file left without problems is
        // forgotten.
        store.shift("/w/b.rs", Range::point(Pos::new(0, 0)), "x\n");
        store.shift("/w/a.rs", Range::new(Pos::new(0, 0), Pos::new(9, 0)), "");
        assert!(!store.has("/w/a.rs"));
    }

    #[test]
    fn identical_reports_from_two_producers_show_once() {
        let mut store = Diagnostics::default();
        store.update(report(
            "/w/a.py",
            "native",
            vec![diagnostic(2, Severity::Error, "undefined name")],
        ));
        store.update(report(
            "/w/a.py",
            "pyright",
            vec![diagnostic(2, Severity::Error, "undefined name")],
        ));
        assert_eq!(store.of("/w/a.py").len(), 1);
    }

    #[test]
    fn tab_titles() {
        let file = Tab {
            id: 1,
            kind: TabKind::File {
                path: "/w/src/main.rs".into(),
            },
            preview: false,
            pinned: false,
            dirty: false,
            group: 0,
        };
        assert_eq!(file.title(), "main.rs");
        assert_eq!(file.path(), Some("/w/src/main.rs"));
        let diff = Tab {
            kind: TabKind::Diff {
                path: "/w/a.rs".into(),
                target: DiffTarget::Staged,
            },
            ..file.clone()
        };
        assert_eq!(diff.title(), "a.rs (staged)");
    }

    #[test]
    fn rapid_fs_change_batches_are_not_lost() {
        let mut log = FsChanges::default();
        let mut reader_a = log.serial();
        log.push(vec!["/w/a.rs".into()]);
        log.push(vec!["/w/b.rs".into()]);
        let mut reader_b = log.serial();
        log.push(vec!["/w/c.rs".into()]);
        assert_eq!(
            log.since(&mut reader_a),
            vec!["/w/a.rs", "/w/b.rs", "/w/c.rs"]
        );
        assert!(log.since(&mut reader_a).is_empty());
        assert_eq!(log.since(&mut reader_b), vec!["/w/c.rs"]);
    }
}
