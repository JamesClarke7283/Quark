// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! User settings, the panel layout and per-workspace session state.
//!
//! Every field has a default so that settings files written by older or newer
//! versions of Quark keep loading.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::{
    Error, Pos, Result,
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
    pub browser: BrowserSettings,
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

/// Whether lines that are wider than the editor continue on the next row.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WordWrap {
    /// Never: long lines are scrolled sideways.
    Off,
    /// In files of prose (Markdown, plain text), where a paragraph is one
    /// long line.
    #[default]
    Prose,
    /// In every file.
    On,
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
    /// Which files wrap their long lines; "Toggle word wrap" overrides it
    /// for one file.
    pub word_wrap: WordWrap,
    /// Blocks of code can be folded away from the gutter.
    pub folding: bool,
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
    /// Write the worst problem of the cursor's line after its text.
    pub inline_problems: bool,
    /// Mark the other places in view where the name at the cursor, or the
    /// selected text, occurs.
    pub highlight_occurrences: bool,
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
            word_wrap: WordWrap::Prose,
            folding: true,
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
            inline_problems: true,
            highlight_occurrences: true,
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
    /// Start new terminals in the project's Python environment.
    pub python_environment: bool,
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
            python_environment: true,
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
    /// Check Rust with `cargo clippy`, where it is installed, instead of
    /// `cargo check`. What Clippy merely advises is reported as a
    /// suggestion, below the compiler's errors and warnings.
    pub rust_lint: bool,
    /// Look up public dependencies on the crates.io sparse index on hover.
    pub crate_version_lookup: bool,
    /// External Python language server command for type-aware features, e.g.
    /// `ty server` or `basedpyright-langserver --stdio`. `auto` picks the
    /// first one installed; `off` uses only Quark's built-in analysis.
    pub python_server: String,
    /// Ruff rule selectors used when the project has no Ruff configuration.
    pub ruff_select: Vec<String>,
    /// Beside those, check Ruff's rules on style, naming, import order and
    /// simpler ways to write something, reported as suggestions. Projects
    /// with a Ruff configuration decide for themselves.
    pub python_suggestions: bool,
    /// Lint every Python file of the open folder, not only the open ones.
    pub python_lint_workspace: bool,
    /// External JavaScript/TypeScript language server command, `auto` or
    /// `off` (see `python_server`).
    pub typescript_server: String,
    /// Python interpreter; empty auto-detects (`.venv`, `uv`, `python3`).
    pub python: String,
    /// Preferred JavaScript runtime: `auto`, `bun` or `node`.
    pub js_runtime: String,
    /// The Go language server command: `auto` looks for `gopls` (also where
    /// `go install` puts it), `off` leaves Go to syntax highlighting.
    pub go_server: String,
    /// Have gopls run staticcheck's analyses beside those of `go vet`.
    pub go_staticcheck: bool,
    /// Accepting a function from the completion list also writes the
    /// parentheses of the call and puts the cursor between them.
    pub complete_calls: bool,
}

impl Default for LangSettings {
    fn default() -> Self {
        Self {
            rust_analyzer: String::new(),
            rust_lint: true,
            crate_version_lookup: true,
            python_server: "auto".into(),
            ruff_select: vec!["E".into(), "F".into(), "W".into(), "B".into(), "UP".into()],
            python_suggestions: true,
            python_lint_workspace: true,
            typescript_server: "auto".into(),
            python: String::new(),
            js_runtime: "auto".into(),
            go_server: "auto".into(),
            go_staticcheck: true,
            complete_calls: true,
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
    /// End the commit messages the assistant writes — the ones it is asked
    /// for in the Source Control panel and the ones of commits it makes
    /// itself — with a line that credits the model.
    pub co_author: bool,
    /// That line. `{model}` stands for the name of the model.
    pub co_author_line: String,
}

impl GitSettings {
    /// The line that credits the model when the user has written none.
    pub const CO_AUTHOR_LINE: &'static str = "Co-Authored-By: {model}";

    /// The line that credits a model in a commit message, with `{model}`
    /// still standing for its name; `None` unless the user wants one.
    pub fn co_author_template(&self) -> Option<String> {
        if !self.co_author {
            return None;
        }
        // A commit trailer is one line.
        let line = self.co_author_line.lines().next().unwrap_or("").trim();
        Some(if line.is_empty() {
            Self::CO_AUTHOR_LINE.to_owned()
        } else {
            line.to_owned()
        })
    }

    /// The line that credits `model` in a commit message, when the user
    /// wants one.
    pub fn co_author_for(&self, model: &str) -> Option<String> {
        self.co_author_template()
            .map(|template| credit_line(&template, model))
    }
}

/// A line crediting a model, from its template: `{model}` becomes the
/// model's name.
pub fn credit_line(template: &str, model: &str) -> String {
    let model = model.trim();
    let model = if model.is_empty() {
        "the assistant"
    } else {
        model
    };
    template.replace("{model}", model)
}

impl Default for GitSettings {
    fn default() -> Self {
        Self {
            inline_blame: false,
            gutter: true,
            auto_fetch: false,
            confirm_discard: true,
            sign_off: false,
            co_author: false,
            co_author_line: Self::CO_AUTHOR_LINE.to_owned(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AiSettings {
    pub provider_id: Option<String>,
    pub model: Option<String>,
    pub mode: AiMode,
    pub approval: ApprovalPolicy,
    pub effort: Option<String>,
    /// Extra instructions appended to the assistant's system prompt.
    pub instructions: String,
    /// When a folder is opened, take up the assistant's work again if it
    /// was cut off by closing Quark.
    pub resume: bool,
}

impl Default for AiSettings {
    fn default() -> Self {
        Self {
            provider_id: None,
            model: None,
            mode: AiMode::default(),
            approval: ApprovalPolicy::default(),
            effort: None,
            instructions: String::new(),
            resume: true,
        }
    }
}

/// Where the browser pane looks up what is typed into its address field and
/// is not an address.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SearchEngine {
    #[default]
    DuckDuckGo,
    Google,
    Bing,
    Brave,
    Startpage,
    /// The one whose address is in [`BrowserSettings::custom`].
    Custom,
    /// Nowhere: only addresses are accepted.
    Off,
}

impl SearchEngine {
    pub const ALL: [SearchEngine; 7] = [
        SearchEngine::DuckDuckGo,
        SearchEngine::Google,
        SearchEngine::Bing,
        SearchEngine::Brave,
        SearchEngine::Startpage,
        SearchEngine::Custom,
        SearchEngine::Off,
    ];

    pub fn label(self) -> &'static str {
        match self {
            SearchEngine::DuckDuckGo => "DuckDuckGo",
            SearchEngine::Google => "Google",
            SearchEngine::Bing => "Bing",
            SearchEngine::Brave => "Brave",
            SearchEngine::Startpage => "Startpage",
            SearchEngine::Custom => "Custom",
            SearchEngine::Off => "None",
        }
    }
}

/// What stands for the words in the address of a search engine.
const WORDS: &str = "%s";

/// Make what was typed the address of a search engine: one of the web, with
/// `%s` where the words go. `example.org/?q=` will do.
pub fn search_address(typed: &str) -> Result<String> {
    let typed = typed.trim();
    let mut address = if typed.contains("://") {
        typed.to_owned()
    } else {
        format!("https://{typed}")
    };
    if !address.contains(WORDS) && address.ends_with('=') {
        address.push_str(WORDS);
    }
    let rest = ["https://", "http://"].iter().find_map(|scheme| {
        let head = address.get(..scheme.len())?;
        head.eq_ignore_ascii_case(scheme)
            .then(|| &address[scheme.len()..])
    });
    let Some(rest) = rest else {
        return Err(Error::invalid(
            "The address of a search engine begins with https:// or http://.",
        ));
    };
    let host = rest.split(['/', '?', '#']).next().unwrap_or_default();
    if host.is_empty() || host.contains(WORDS) || address.contains(char::is_whitespace) {
        return Err(Error::invalid("That is not a web address."));
    }
    if !address.contains(WORDS) {
        return Err(Error::invalid(
            "Put %s where the words go, as in https://example.org/search?q=%s.",
        ));
    }
    Ok(address)
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct BrowserSettings {
    pub search: SearchEngine,
    /// The address of the custom search engine, with `%s` for the words.
    pub custom: String,
}

impl BrowserSettings {
    /// The address that answers `words`; `None` when nothing is to be
    /// searched for.
    pub fn results(&self, words: &str) -> Result<Option<String>> {
        let address = match self.search {
            SearchEngine::DuckDuckGo => "https://duckduckgo.com/?q=%s",
            SearchEngine::Google => "https://www.google.com/search?q=%s",
            SearchEngine::Bing => "https://www.bing.com/search?q=%s",
            SearchEngine::Brave => "https://search.brave.com/search?q=%s",
            SearchEngine::Startpage => "https://www.startpage.com/sp/search?query=%s",
            SearchEngine::Custom if self.custom.trim().is_empty() => {
                return Err(Error::invalid(
                    "Your own search engine has no address yet. Enter it in the settings, under Browser.",
                ));
            }
            SearchEngine::Custom => &search_address(&self.custom).map_err(|error| {
                Error::invalid(format!(
                    "Your own search engine does not work. {} Change it in the settings, under Browser.",
                    error.message
                ))
            })?,
            SearchEngine::Off => return Ok(None),
        };
        let mut escaped = String::with_capacity(words.len());
        for byte in words.bytes() {
            if byte.is_ascii_alphanumeric() || b"-_.~".contains(&byte) {
                escaped.push(char::from(byte));
            } else {
                escaped.push_str(&format!("%{byte:02X}"));
            }
        }
        Ok(Some(address.replace(WORDS, &escaped)))
    }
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
    /// The editor group the tab is in: 0, or 1 for the one beside it.
    #[serde(default)]
    pub group: u8,
}

/// What Quark restores when a workspace is reopened.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct WorkspaceSession {
    pub tabs: Vec<TabState>,
    pub active: Option<usize>,
    /// The tab the other editor group shows, when the editors are side by
    /// side.
    pub side: Option<usize>,
    /// The share of the editor area the first group takes beside the
    /// second; `None` for an even split.
    pub split: Option<f32>,
    /// Expanded directories of the explorer.
    pub expanded: Vec<String>,
    pub breakpoints: BTreeMap<String, Vec<SourceBreakpoint>>,
    /// Identifier of the run target last chosen with the Run button.
    pub last_run: Option<String>,
    pub last_build: Option<String>,
    /// The assistant's conversation that was on show.
    pub conversation: Option<String>,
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
    fn any_search_engine_with_a_place_for_the_words_will_do() {
        for (typed, address) in [
            (
                "https://kagi.com/search?q=%s",
                "https://kagi.com/search?q=%s",
            ),
            (" example.org/?q= ", "https://example.org/?q=%s"),
            (
                "http://localhost:8080/%s/all",
                "http://localhost:8080/%s/all",
            ),
        ] {
            assert_eq!(search_address(typed).unwrap(), address);
        }
        for wrong in [
            "",
            "example.org",
            "%s.example.org/",
            "file:///%s",
            "javascript://x/%s",
            "https:///%s",
            "example.org/a b?q=%s",
        ] {
            assert!(search_address(wrong).is_err(), "{wrong}");
        }
        let mut settings = BrowserSettings {
            search: SearchEngine::Custom,
            ..BrowserSettings::default()
        };
        assert!(
            settings
                .results("a")
                .unwrap_err()
                .message
                .contains("settings")
        );
        settings.custom = "https://example.org/?q=%s".into();
        assert_eq!(
            settings.results("a+b \u{e9}").unwrap().as_deref(),
            Some("https://example.org/?q=a%2Bb%20%C3%A9")
        );
        // Files written before there was a custom one keep their choice.
        let old: Settings = serde_json::from_str(r#"{"browser":{"search":"brave"}}"#).unwrap();
        assert_eq!(old.browser.search, SearchEngine::Brave);
    }

    #[test]
    fn the_model_is_credited_only_when_asked() {
        let mut git = GitSettings::default();
        assert_eq!(git.co_author_for("Sonnet"), None, "off unless switched on");
        git.co_author = true;
        assert_eq!(
            git.co_author_for("Claude Sonnet 4.5").as_deref(),
            Some("Co-Authored-By: Claude Sonnet 4.5")
        );
        // The user's own line, with an address; only its first line counts.
        git.co_author_line = " Co-Authored-By: {model} <noreply@example.com> \nmore".into();
        assert_eq!(
            git.co_author_for("GPT").as_deref(),
            Some("Co-Authored-By: GPT <noreply@example.com>")
        );
        // An emptied field falls back on the usual line.
        git.co_author_line = "  ".into();
        assert_eq!(
            git.co_author_for("").as_deref(),
            Some("Co-Authored-By: the assistant")
        );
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
