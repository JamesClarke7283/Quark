// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! User settings, the panel layout and per-workspace session state.
//!
//! Every field has a default so that settings files written by older or newer
//! versions of Quark keep loading.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::{
    Pos,
    ai::{AiMode, ApprovalPolicy},
    debug::SourceBreakpoint,
};

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub theme: ThemeSettings,
    pub editor: EditorSettings,
    pub terminal: TerminalSettings,
    pub files: FileSettings,
    pub lang: LangSettings,
    pub git: GitSettings,
    pub ai: AiSettings,
    pub layout: Layout,
    /// Command id → key chord, overriding the built-in keymap.
    /// An empty chord removes the binding.
    pub keymap: BTreeMap<String, String>,
}

// ---------------------------------------------------------------------------
// Appearance
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ThemeMode {
    /// Follow the operating system.
    #[default]
    System,
    Light,
    Dark,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Contrast {
    #[default]
    Standard,
    Medium,
    High,
}

impl Contrast {
    /// The Material contrast level this maps to.
    pub fn level(self) -> f64 {
        match self {
            Contrast::Standard => 0.0,
            Contrast::Medium => 0.5,
            Contrast::High => 1.0,
        }
    }
}

/// How strongly the accent colours the interface. These are the scheme
/// variants of Material's dynamic colour system.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ColorStyle {
    /// Saturated accents on clearly tinted surfaces.
    #[default]
    Vibrant,
    /// Calm, muted accents on faintly tinted surfaces.
    Tonal,
    /// Playful: secondary and tertiary colours move away from the accent.
    Expressive,
    /// Nearly grey; the accent only touches controls.
    Neutral,
}

impl ColorStyle {
    pub const ALL: [ColorStyle; 4] = [
        ColorStyle::Vibrant,
        ColorStyle::Tonal,
        ColorStyle::Expressive,
        ColorStyle::Neutral,
    ];

    /// Name shown in the settings.
    pub fn label(self) -> &'static str {
        match self {
            ColorStyle::Vibrant => "Vibrant",
            ColorStyle::Tonal => "Tonal",
            ColorStyle::Expressive => "Expressive",
            ColorStyle::Neutral => "Neutral",
        }
    }
}

/// The default accent: "Strange", the violet quarks wear on the Standard
/// Model chart.
pub const DEFAULT_ACCENT: &str = "#6750F0";

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ThemeSettings {
    pub mode: ThemeMode,
    /// Seed colour of the Material colour scheme, `#RRGGBB`.
    pub accent: String,
    pub style: ColorStyle,
    pub contrast: Contrast,
    /// Interface zoom factor.
    pub zoom: f32,
    /// Interface font family; empty uses the bundled typeface.
    pub ui_font: String,
    /// Honour the system's reduced-motion preference even more strictly:
    /// disable all animation.
    pub reduce_motion: bool,
}

impl Default for ThemeSettings {
    fn default() -> Self {
        Self {
            mode: ThemeMode::System,
            accent: DEFAULT_ACCENT.to_owned(),
            style: ColorStyle::default(),
            contrast: Contrast::Standard,
            zoom: 1.0,
            ui_font: String::new(),
            reduce_motion: false,
        }
    }
}

// ---------------------------------------------------------------------------
// Editor
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AutoSave {
    #[default]
    Off,
    /// Save a moment after typing stops.
    AfterDelay,
    /// Save when the editor loses focus.
    OnFocusChange,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct EditorSettings {
    /// Code font family; empty uses the bundled typeface.
    pub font_family: String,
    pub font_size: f32,
    /// Line height as a multiple of the font size.
    pub line_height: f32,
    pub tab_size: u8,
    pub insert_spaces: bool,
    /// Guess indentation from the file's contents when it is opened.
    pub detect_indentation: bool,
    pub ligatures: bool,
    /// Set comments in the typeface's cursive italic.
    pub cursive_comments: bool,
    pub line_numbers: bool,
    pub minimap: bool,
    pub indent_guides: bool,
    pub render_whitespace: bool,
    pub highlight_current_line: bool,
    pub bracket_matching: bool,
    pub auto_close_brackets: bool,
    pub auto_indent: bool,
    pub cursor_blink: bool,
    pub scroll_past_end: bool,
    pub format_on_save: bool,
    pub auto_save: AutoSave,
    pub auto_save_delay_ms: u32,
    /// Show completions while typing (they are always available on demand).
    pub suggest_on_type: bool,
    pub inlay_hints: bool,
    /// Run and Debug links above runnable code.
    pub code_lens: bool,
    pub hover_delay_ms: u32,
}

impl Default for EditorSettings {
    fn default() -> Self {
        Self {
            font_family: String::new(),
            font_size: 13.5,
            line_height: 1.55,
            tab_size: 4,
            insert_spaces: true,
            detect_indentation: true,
            ligatures: false,
            cursive_comments: true,
            line_numbers: true,
            minimap: true,
            indent_guides: true,
            render_whitespace: false,
            highlight_current_line: true,
            bracket_matching: true,
            auto_close_brackets: true,
            auto_indent: true,
            cursor_blink: true,
            scroll_past_end: true,
            format_on_save: false,
            auto_save: AutoSave::Off,
            auto_save_delay_ms: 1000,
            suggest_on_type: true,
            inlay_hints: true,
            code_lens: true,
            hover_delay_ms: 350,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct TerminalSettings {
    /// Shell executable; empty uses the user's login shell.
    pub shell: String,
    pub shell_args: Vec<String>,
    pub font_size: f32,
    pub scrollback: u32,
    pub cursor_blink: bool,
    /// Copy the selection to the clipboard as soon as it is made.
    pub copy_on_select: bool,
}

impl Default for TerminalSettings {
    fn default() -> Self {
        Self {
            shell: String::new(),
            shell_args: Vec::new(),
            font_size: 13.0,
            scrollback: 5000,
            cursor_blink: true,
            copy_on_select: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct FileSettings {
    /// Names hidden from the explorer (exact file or directory names).
    pub hidden_names: Vec<String>,
    /// Show dot-files in the explorer.
    pub show_hidden: bool,
    /// Show files matched by `.gitignore` (dimmed).
    pub show_ignored: bool,
    pub trim_trailing_whitespace: bool,
    pub insert_final_newline: bool,
    pub confirm_delete: bool,
    /// Move deleted files to the system trash instead of removing them.
    pub use_trash: bool,
}

impl Default for FileSettings {
    fn default() -> Self {
        Self {
            hidden_names: vec![".git".into(), ".DS_Store".into(), "Thumbs.db".into()],
            show_hidden: true,
            show_ignored: true,
            trim_trailing_whitespace: false,
            insert_final_newline: true,
            confirm_delete: true,
            use_trash: true,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct LangSettings {
    /// Path to `rust-analyzer`; empty searches `PATH` and rustup.
    pub rust_analyzer: String,
    /// Run `cargo clippy` instead of `cargo check` for Rust diagnostics.
    pub rust_clippy: bool,
    /// External Python language server command for type-aware features, e.g.
    /// `ty server` or `basedpyright-langserver --stdio`. `auto` picks the
    /// first one installed; `off` uses only Quark's built-in analysis.
    pub python_server: String,
    /// Ruff rule selectors used when the project has no Ruff configuration.
    pub ruff_select: Vec<String>,
    /// External JavaScript/TypeScript language server command, `auto` or
    /// `off` (see `python_server`).
    pub typescript_server: String,
    /// Python interpreter; empty auto-detects (`.venv`, `uv`, `python3`).
    pub python: String,
    /// Preferred JavaScript runtime: `auto`, `bun` or `node`.
    pub js_runtime: String,
}

impl Default for LangSettings {
    fn default() -> Self {
        Self {
            rust_analyzer: String::new(),
            rust_clippy: false,
            python_server: "auto".into(),
            ruff_select: vec!["E".into(), "F".into(), "W".into(), "B".into(), "UP".into()],
            typescript_server: "auto".into(),
            python: String::new(),
            js_runtime: "auto".into(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct GitSettings {
    /// Show change markers in the editor gutter.
    pub gutter: bool,
    /// Fetch from the remote periodically.
    pub auto_fetch: bool,
    pub confirm_discard: bool,
    /// Add a `Signed-off-by` trailer to commits.
    pub sign_off: bool,
    /// Show, beside the line the cursor is on, who last changed it.
    pub inline_blame: bool,
}

impl Default for GitSettings {
    fn default() -> Self {
        Self {
            inline_blame: false,
            gutter: true,
            auto_fetch: false,
            confirm_discard: true,
            sign_off: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct AiSettings {
    pub provider_id: Option<String>,
    pub model: Option<String>,
    pub mode: AiMode,
    pub approval: ApprovalPolicy,
    pub effort: Option<String>,
    /// Extra instructions appended to the assistant's system prompt.
    pub instructions: String,
}

// ---------------------------------------------------------------------------
// Layout
// ---------------------------------------------------------------------------

/// Every dockable panel.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PanelId {
    Explorer,
    Search,
    SourceControl,
    Testing,
    Debug,
    Outline,
    Terminal,
    Problems,
    RunLog,
    DebugConsole,
    Assistant,
    Browser,
}

impl PanelId {
    pub const ALL: [PanelId; 12] = [
        PanelId::Explorer,
        PanelId::Search,
        PanelId::SourceControl,
        PanelId::Testing,
        PanelId::Debug,
        PanelId::Outline,
        PanelId::Terminal,
        PanelId::Problems,
        PanelId::RunLog,
        PanelId::DebugConsole,
        PanelId::Assistant,
        PanelId::Browser,
    ];

    pub fn title(self) -> &'static str {
        match self {
            PanelId::Explorer => "Explorer",
            PanelId::Search => "Search",
            PanelId::SourceControl => "Source control",
            PanelId::Testing => "Testing",
            PanelId::Debug => "Run and debug",
            PanelId::Outline => "Outline",
            PanelId::Terminal => "Terminal",
            PanelId::Problems => "Problems",
            PanelId::RunLog => "Run log",
            PanelId::DebugConsole => "Debug console",
            PanelId::Assistant => "Assistant",
            PanelId::Browser => "Browser",
        }
    }

    /// Material Symbols icon name.
    pub fn icon(self) -> &'static str {
        match self {
            PanelId::Explorer => "folder_open",
            PanelId::Search => "search",
            PanelId::SourceControl => "account_tree",
            PanelId::Testing => "science",
            PanelId::Debug => "bug_report",
            PanelId::Outline => "segment",
            PanelId::Terminal => "terminal",
            PanelId::Problems => "error",
            PanelId::RunLog => "receipt_long",
            PanelId::DebugConsole => "pest_control",
            PanelId::Assistant => "auto_awesome",
            PanelId::Browser => "language",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DockSide {
    Left,
    Right,
    Bottom,
}

impl DockSide {
    pub const ALL: [DockSide; 3] = [DockSide::Left, DockSide::Right, DockSide::Bottom];
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DockState {
    /// Panels in tab order.
    pub panels: Vec<PanelId>,
    #[serde(default)]
    pub active: Option<PanelId>,
    pub visible: bool,
    /// Width (left/right) or height (bottom) in logical pixels.
    pub size: f32,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Layout {
    pub left: DockState,
    pub right: DockState,
    pub bottom: DockState,
}

impl Default for Layout {
    fn default() -> Self {
        Self {
            left: DockState {
                panels: vec![
                    PanelId::Explorer,
                    PanelId::Search,
                    PanelId::SourceControl,
                    PanelId::Testing,
                    PanelId::Debug,
                    PanelId::Outline,
                ],
                active: Some(PanelId::Explorer),
                visible: true,
                size: 280.0,
            },
            right: DockState {
                panels: vec![PanelId::Assistant, PanelId::Browser],
                active: Some(PanelId::Assistant),
                visible: false,
                size: 400.0,
            },
            bottom: DockState {
                panels: vec![
                    PanelId::Terminal,
                    PanelId::Problems,
                    PanelId::RunLog,
                    PanelId::DebugConsole,
                ],
                active: Some(PanelId::Terminal),
                visible: false,
                size: 260.0,
            },
        }
    }
}

impl Layout {
    pub fn dock(&self, side: DockSide) -> &DockState {
        match side {
            DockSide::Left => &self.left,
            DockSide::Right => &self.right,
            DockSide::Bottom => &self.bottom,
        }
    }

    pub fn dock_mut(&mut self, side: DockSide) -> &mut DockState {
        match side {
            DockSide::Left => &mut self.left,
            DockSide::Right => &mut self.right,
            DockSide::Bottom => &mut self.bottom,
        }
    }

    /// Which dock a panel currently lives in.
    pub fn side_of(&self, panel: PanelId) -> Option<DockSide> {
        DockSide::ALL
            .into_iter()
            .find(|side| self.dock(*side).panels.contains(&panel))
    }

    /// Move `panel` to `side`, inserting it before `index` (or at the end),
    /// and make it the active panel there.
    pub fn move_panel(&mut self, panel: PanelId, side: DockSide, index: Option<usize>) {
        for s in DockSide::ALL {
            let dock = self.dock_mut(s);
            if let Some(i) = dock.panels.iter().position(|p| *p == panel) {
                dock.panels.remove(i);
                if dock.active == Some(panel) {
                    dock.active = dock
                        .panels
                        .get(i.min(dock.panels.len().saturating_sub(1)))
                        .copied();
                }
                if dock.panels.is_empty() {
                    dock.visible = false;
                }
            }
        }
        let dock = self.dock_mut(side);
        let at = index.unwrap_or(dock.panels.len()).min(dock.panels.len());
        dock.panels.insert(at, panel);
        dock.active = Some(panel);
        dock.visible = true;
    }

    /// Show `panel`, opening its dock if necessary.
    pub fn reveal(&mut self, panel: PanelId) {
        let side = match self.side_of(panel) {
            Some(side) => side,
            None => {
                // A panel missing from a stored layout goes back to its
                // default dock.
                let side = Layout::default().side_of(panel).unwrap_or(DockSide::Left);
                self.dock_mut(side).panels.push(panel);
                side
            }
        };
        let dock = self.dock_mut(side);
        dock.active = Some(panel);
        dock.visible = true;
    }

    /// Repair a stored layout: drop duplicates, restore panels that are
    /// missing (added in a newer version) and clamp sizes.
    pub fn sanitize(&mut self) {
        let mut seen = Vec::new();
        for side in DockSide::ALL {
            let dock = self.dock_mut(side);
            dock.panels.retain(|p| {
                if seen.contains(p) {
                    false
                } else {
                    seen.push(*p);
                    true
                }
            });
        }
        let defaults = Layout::default();
        for panel in PanelId::ALL {
            if !seen.contains(&panel) {
                let side = defaults.side_of(panel).unwrap_or(DockSide::Left);
                self.dock_mut(side).panels.push(panel);
            }
        }
        for side in DockSide::ALL {
            let dock = self.dock_mut(side);
            if !dock.active.is_some_and(|a| dock.panels.contains(&a)) {
                dock.active = dock.panels.first().copied();
            }
            if dock.panels.is_empty() {
                dock.visible = false;
            }
            let (min, max) = match side {
                DockSide::Bottom => (120.0, 900.0),
                _ => (200.0, 1200.0),
            };
            if !dock.size.is_finite() {
                dock.size = defaults.dock(side).size;
            }
            dock.size = dock.size.clamp(min, max);
        }
    }
}

// ---------------------------------------------------------------------------
// Per-workspace session
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TabState {
    pub path: String,
    #[serde(default)]
    pub cursor: Pos,
    #[serde(default)]
    pub scroll_top: f64,
    /// A Markdown file shown as a preview rather than as source.
    #[serde(default)]
    pub preview: bool,
    #[serde(default)]
    pub pinned: bool,
}

/// What Quark restores when a workspace is reopened.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct WorkspaceSession {
    pub tabs: Vec<TabState>,
    pub active: Option<usize>,
    /// Expanded directories of the explorer.
    pub expanded: Vec<String>,
    pub breakpoints: BTreeMap<String, Vec<SourceBreakpoint>>,
    /// Identifier of the run target last chosen with the Run button.
    pub last_run: Option<String>,
    pub last_build: Option<String>,
    /// URL last shown in the browser pane.
    pub browser_url: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_round_trip_and_tolerate_missing_fields() {
        let s = Settings::default();
        let json = serde_json::to_string(&s).unwrap();
        assert_eq!(serde_json::from_str::<Settings>(&json).unwrap(), s);
        let partial: Settings = serde_json::from_str(r#"{"editor":{"tab_size":2}}"#).unwrap();
        assert_eq!(partial.editor.tab_size, 2);
        assert_eq!(
            partial.editor.font_size,
            EditorSettings::default().font_size
        );
        assert_eq!(partial.layout, Layout::default());
    }

    #[test]
    fn moving_a_panel_updates_both_docks() {
        let mut layout = Layout::default();
        layout.move_panel(PanelId::Explorer, DockSide::Right, Some(0));
        assert_eq!(layout.side_of(PanelId::Explorer), Some(DockSide::Right));
        assert_eq!(layout.right.panels[0], PanelId::Explorer);
        assert_eq!(layout.right.active, Some(PanelId::Explorer));
        assert!(layout.right.visible);
        assert_eq!(layout.left.active, Some(PanelId::Search));
        assert!(!layout.left.panels.contains(&PanelId::Explorer));
    }

    #[test]
    fn sanitize_restores_missing_panels_and_removes_duplicates() {
        let mut layout = Layout::default();
        layout.left.panels = vec![PanelId::Explorer, PanelId::Explorer];
        layout.right.panels.clear();
        layout.right.active = Some(PanelId::Assistant);
        layout.bottom.size = f32::NAN;
        layout.sanitize();
        for panel in PanelId::ALL {
            assert_eq!(
                DockSide::ALL
                    .into_iter()
                    .filter(|s| layout.dock(*s).panels.contains(&panel))
                    .count(),
                1,
                "{panel:?}"
            );
        }
        assert_eq!(layout.right.active, layout.right.panels.first().copied());
        assert!(layout.bottom.size.is_finite());
    }

    #[test]
    fn emptying_a_dock_hides_it() {
        let mut layout = Layout::default();
        layout.move_panel(PanelId::Assistant, DockSide::Left, None);
        layout.move_panel(PanelId::Browser, DockSide::Left, None);
        assert!(layout.right.panels.is_empty());
        assert!(!layout.right.visible);
        assert_eq!(layout.right.active, None);
    }
}
