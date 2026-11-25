// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! The formatting style a JavaScript or TypeScript project asks for.
//!
//! Projects say how their code is to look in one of three places, which the
//! formatters of that world all understand: `.editorconfig` (indentation
//! and line length, for every editor), a Prettier configuration
//! (`.prettierrc`, or `prettier` in `package.json`) and a Biome
//! configuration (`biome.json`). They are read here so that formatting a
//! file in Quark gives what the project's own tools would give.
//!
//! Configuration that has to be executed (`prettier.config.js`) is not
//! read: Quark runs no JavaScript.

use std::path::{Path, PathBuf};

use globset::GlobBuilder;
use serde_json::Value;

use crate::Source;

/// How many folders above a file are searched when no workspace root says
/// where to stop.
const MAX_LEVELS: usize = 24;
/// Configuration files larger than this are not read.
const MAX_BYTES: u64 = 256 * 1024;

/// Where trailing commas go.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Commas {
    All,
    Es5,
    None,
}

/// The style to format in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Style {
    pub tabs: bool,
    pub indent_width: u8,
    pub line_width: u16,
    pub single_quotes: bool,
    pub jsx_single_quotes: bool,
    /// False: only where leaving one out would change the meaning.
    pub semicolons: bool,
    pub commas: Commas,
    pub bracket_spacing: bool,
    /// False: `x => x` rather than `(x) => x`.
    pub arrow_parentheses: bool,
}

impl Default for Style {
    /// What Prettier does when told nothing, and what most code looks like.
    fn default() -> Self {
        Style {
            tabs: false,
            indent_width: 2,
            line_width: 80,
            single_quotes: false,
            jsx_single_quotes: false,
            semicolons: true,
            commas: Commas::All,
            bracket_spacing: true,
            arrow_parentheses: true,
        }
    }
}

fn read(path: &Path) -> Option<String> {
    let meta = std::fs::metadata(path).ok()?;
    if !meta.is_file() || meta.len() > MAX_BYTES {
        return None;
    }
    std::fs::read_to_string(path).ok()
}

/// JSON as configuration files write it: comments and trailing commas
/// allowed.
fn relaxed_json(text: &str) -> Option<Value> {
    let mut clean = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    let mut in_string = false;
    while let Some(c) = chars.next() {
        if in_string {
            clean.push(c);
            match c {
                '\\' => {
                    if let Some(next) = chars.next() {
                        clean.push(next);
                    }
                }
                '"' => in_string = false,
                _ => {}
            }
            continue;
        }
        match c {
            '"' => {
                in_string = true;
                clean.push(c);
            }
            '/' if chars.peek() == Some(&'/') => {
                for skipped in chars.by_ref() {
                    if skipped == '\n' {
                        clean.push('\n');
                        break;
                    }
                }
            }
            '/' if chars.peek() == Some(&'*') => {
                chars.next();
                let mut star = false;
                for skipped in chars.by_ref() {
                    if star && skipped == '/' {
                        break;
                    }
                    star = skipped == '*';
                }
                clean.push(' ');
            }
            // A comma with only white space before the closing bracket.
            ',' => {
                let mut ahead = chars.clone();
                let closes = loop {
                    match ahead.next() {
                        Some(next) if next.is_whitespace() => {}
                        Some('}' | ']') => break true,
                        _ => break false,
                    }
                };
                if !closes {
                    clean.push(',');
                }
            }
            _ => clean.push(c),
        }
    }
    serde_json::from_str(&clean).ok()
}

/// The simple `key: value` lines of a YAML `.prettierrc`, as an object.
fn simple_yaml(text: &str) -> Value {
    let mut object = serde_json::Map::new();
    for line in text.lines() {
        let line = line.split(" #").next().unwrap_or(line).trim();
        if line.starts_with('#') {
            continue;
        }
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        let value = value.trim().trim_matches(['"', '\'']);
        let value = match value {
            "true" => Value::Bool(true),
            "false" => Value::Bool(false),
            other => other
                .parse::<u64>()
                .map_or_else(|_| Value::String(other.to_owned()), Value::from),
        };
        object.insert(key.trim().to_owned(), value);
    }
    Value::Object(object)
}

impl Style {
    /// Apply what an `.editorconfig` section says.
    fn editorconfig(&mut self, key: &str, value: &str) {
        match (key, value) {
            ("indent_style", "tab") => self.tabs = true,
            ("indent_style", "space") => self.tabs = false,
            ("indent_size" | "tab_width", size) => {
                if let Ok(size) = size.parse::<u8>()
                    && (1..=16).contains(&size)
                {
                    self.indent_width = size;
                }
            }
            ("max_line_length", width) => {
                if let Ok(width) = width.parse::<u16>()
                    && (20..=320).contains(&width)
                {
                    self.line_width = width;
                }
            }
            ("quote_type", "single") => self.single_quotes = true,
            ("quote_type", "double") => self.single_quotes = false,
            _ => {}
        }
    }

    /// Apply a Prettier configuration object.
    fn prettier(&mut self, config: &Value) {
        let flag = |key: &str| config.get(key).and_then(Value::as_bool);
        let number = |key: &str| config.get(key).and_then(Value::as_u64);
        if let Some(tabs) = flag("useTabs") {
            self.tabs = tabs;
        }
        if let Some(width) = number("tabWidth").and_then(|width| u8::try_from(width).ok()) {
            self.indent_width = width.clamp(1, 16);
        }
        if let Some(width) = number("printWidth").and_then(|width| u16::try_from(width).ok()) {
            self.line_width = width.clamp(20, 320);
        }
        if let Some(single) = flag("singleQuote") {
            self.single_quotes = single;
        }
        if let Some(single) = flag("jsxSingleQuote") {
            self.jsx_single_quotes = single;
        }
        if let Some(semicolons) = flag("semi") {
            self.semicolons = semicolons;
        }
        if let Some(spacing) = flag("bracketSpacing") {
            self.bracket_spacing = spacing;
        }
        match config.get("trailingComma").and_then(Value::as_str) {
            Some("all") => self.commas = Commas::All,
            Some("es5") => self.commas = Commas::Es5,
            Some("none") => self.commas = Commas::None,
            _ => {}
        }
        match config.get("arrowParens").and_then(Value::as_str) {
            Some("always") => self.arrow_parentheses = true,
            Some("avoid") => self.arrow_parentheses = false,
            _ => {}
        }
    }

    /// Apply a Biome configuration: the general `formatter` section, then
    /// what `javascript.formatter` says for these languages.
    fn biome(&mut self, config: &Value) {
        let general = config.get("formatter");
        let own = config
            .get("javascript")
            .and_then(|javascript| javascript.get("formatter"));
        for section in [general, own].into_iter().flatten() {
            let text = |key: &str| section.get(key).and_then(Value::as_str);
            let number = |key: &str| section.get(key).and_then(Value::as_u64);
            match text("indentStyle") {
                Some("tab") => self.tabs = true,
                Some("space") => self.tabs = false,
                _ => {}
            }
            if let Some(width) = number("indentWidth").and_then(|width| u8::try_from(width).ok()) {
                self.indent_width = width.clamp(1, 16);
            }
            if let Some(width) = number("lineWidth").and_then(|width| u16::try_from(width).ok()) {
                self.line_width = width.clamp(20, 320);
            }
            if let Some(spacing) = section.get("bracketSpacing").and_then(Value::as_bool) {
                self.bracket_spacing = spacing;
            }
            match text("quoteStyle") {
                Some("single") => self.single_quotes = true,
                Some("double") => self.single_quotes = false,
                _ => {}
            }
            match text("jsxQuoteStyle") {
                Some("single") => self.jsx_single_quotes = true,
                Some("double") => self.jsx_single_quotes = false,
                _ => {}
            }
            match text("semicolons") {
                Some("always") => self.semicolons = true,
                Some("asNeeded") => self.semicolons = false,
                _ => {}
            }
            match text("trailingCommas") {
                Some("all") => self.commas = Commas::All,
                Some("es5") => self.commas = Commas::Es5,
                Some("none") => self.commas = Commas::None,
                _ => {}
            }
            match text("arrowParentheses") {
                Some("always") => self.arrow_parentheses = true,
                Some("asNeeded") => self.arrow_parentheses = false,
                _ => {}
            }
        }
    }
}

/// Whether an `.editorconfig` section header matches a file, given the
/// file's path relative to the folder the `.editorconfig` is in.
fn section_matches(pattern: &str, relative: &str) -> bool {
    // A pattern without a slash matches the name at any depth; one with a
    // slash is anchored at the folder of the `.editorconfig`.
    let anchored = pattern.trim_start_matches('/');
    let glob = if pattern.contains('/') {
        anchored.to_owned()
    } else {
        format!("**/{anchored}")
    };
    GlobBuilder::new(&glob)
        .literal_separator(true)
        .build()
        .is_ok_and(|glob| glob.compile_matcher().is_match(relative))
}

/// What the `.editorconfig` at `file` says about `relative`: the pairs of
/// every matching section in order, and whether it is the topmost one.
fn editorconfig_pairs(text: &str, relative: &str) -> (Vec<(String, String)>, bool) {
    let mut pairs = Vec::new();
    let mut root = false;
    // Before the first section header come the file's own properties.
    let mut applies: Option<bool> = None;
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with(['#', ';']) {
            continue;
        }
        if let Some(pattern) = line
            .strip_prefix('[')
            .and_then(|rest| rest.strip_suffix(']'))
        {
            applies = Some(section_matches(pattern, relative));
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let (key, value) = (
            key.trim().to_ascii_lowercase(),
            value.trim().to_ascii_lowercase(),
        );
        match applies {
            None if key == "root" => root = value == "true",
            Some(true) => pairs.push((key, value)),
            _ => {}
        }
    }
    (pairs, root)
}

/// The folders to look in: the file's own and those above it, nearest
/// first, up to the workspace root (or a repository's top, or a sensible
/// number of levels where there is no root).
fn folders(source: &Source<'_>) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut folder = source.path.parent();
    while let Some(current) = folder {
        if current.as_os_str().is_empty() {
            break;
        }
        found.push(current.to_path_buf());
        let top = match source.root {
            Some(root) => current == root || !current.starts_with(root),
            None => current.join(".git").exists() || found.len() >= MAX_LEVELS,
        };
        if top {
            break;
        }
        folder = current.parent();
    }
    found
}

/// The Prettier configuration in `folder`, if it has one that can be read
/// without running code.
fn prettier_config(folder: &Path) -> Option<Value> {
    for name in [".prettierrc", ".prettierrc.json", ".prettierrc.json5"] {
        if let Some(text) = read(&folder.join(name)) {
            return Some(relaxed_json(&text).unwrap_or_else(|| simple_yaml(&text)));
        }
    }
    for name in [".prettierrc.yaml", ".prettierrc.yml"] {
        if let Some(text) = read(&folder.join(name)) {
            return Some(simple_yaml(&text));
        }
    }
    let package = relaxed_json(&read(&folder.join("package.json"))?)?;
    package
        .get("prettier")
        .filter(|config| config.is_object())
        .cloned()
}

fn biome_config(folder: &Path) -> Option<Value> {
    ["biome.json", "biome.jsonc"]
        .into_iter()
        .find_map(|name| relaxed_json(&read(&folder.join(name))?))
}

/// The style the project of `source` asks for; the common style where it
/// asks for nothing.
pub(crate) fn of(source: &Source<'_>) -> Style {
    let folders = folders(source);
    let biome = folders.iter().find_map(|folder| biome_config(folder));
    let prettier = folders.iter().find_map(|folder| prettier_config(folder));
    let mut style = Style::default();
    // Biome indents with tabs unless told otherwise.
    if biome.is_some() && prettier.is_none() {
        style.tabs = true;
    }
    // `.editorconfig`: the outermost file first, so that nearer ones win.
    let uses_editorconfig = biome.as_ref().is_none_or(|config| {
        prettier.is_some()
            || config
                .get("formatter")
                .and_then(|formatter| formatter.get("useEditorconfig"))
                .and_then(Value::as_bool)
                == Some(true)
    });
    if uses_editorconfig {
        let mut layers = Vec::new();
        for folder in &folders {
            let Some(text) = read(&folder.join(".editorconfig")) else {
                continue;
            };
            let relative = source
                .path
                .strip_prefix(folder)
                .unwrap_or(source.path)
                .to_string_lossy()
                .replace('\\', "/");
            let (pairs, root) = editorconfig_pairs(&text, &relative);
            layers.push(pairs);
            if root {
                break;
            }
        }
        for pairs in layers.iter().rev() {
            // `indent_size = tab` defers to `tab_width`.
            for (key, value) in pairs {
                if !(key == "indent_size" && value == "tab") {
                    style.editorconfig(key, value);
                }
            }
        }
    }
    if let Some(config) = &prettier {
        style.prettier(config);
    }
    if let Some(config) = &biome {
        style.biome(config);
    }
    style
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;
    use quark_protocol::Language;

    fn style_of(root: &Path, file: &str) -> Style {
        of(&Source {
            path: &root.join(file),
            text: "",
            language: Language::TypeScript,
            root: Some(root),
        })
    }

    #[test]
    fn with_no_configuration_the_common_style_applies() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(style_of(dir.path(), "src/a.ts"), Style::default());
    }

    #[test]
    fn editorconfig_sections_apply_by_pattern_and_nearest_wins() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join("web/vendor")).unwrap();
        fs::write(
            root.join(".editorconfig"),
            "root = true\n\n[*]\nindent_style = space\nindent_size = 4\nmax_line_length = 100\n\n[*.{js,ts}]\nquote_type = single\n\n[*.py]\nindent_size = 8\n\n[web/vendor/**]\nindent_style = tab\n",
        )
        .unwrap();
        let style = style_of(root, "web/app.ts");
        assert_eq!(
            (
                style.tabs,
                style.indent_width,
                style.line_width,
                style.single_quotes
            ),
            (false, 4, 100, true)
        );
        // A section anchored at a folder.
        assert!(style_of(root, "web/vendor/lib.js").tabs);
        // A nearer file overrides what it mentions and inherits the rest.
        fs::write(root.join("web/.editorconfig"), "[*.ts]\nindent_size = 2\n").unwrap();
        let nearer = style_of(root, "web/app.ts");
        assert_eq!((nearer.indent_width, nearer.line_width), (2, 100));
        // `root = true` stops the search going further up.
        fs::write(
            root.join("web/.editorconfig"),
            "root = true\n[*.ts]\nindent_size = 2\n",
        )
        .unwrap();
        assert_eq!(style_of(root, "web/app.ts").line_width, 80);
    }

    #[test]
    fn prettier_configuration_is_read_in_its_usual_places() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join("a")).unwrap();
        fs::create_dir_all(root.join("b")).unwrap();
        fs::create_dir_all(root.join("c")).unwrap();
        // JSON with a comment and a trailing comma.
        fs::write(
            root.join("a/.prettierrc"),
            "{\n  // house style\n  \"semi\": false,\n  \"singleQuote\": true,\n  \"tabWidth\": 4,\n  \"trailingComma\": \"es5\",\n  \"arrowParens\": \"avoid\",\n}\n",
        )
        .unwrap();
        let a = style_of(root, "a/x.ts");
        assert_eq!(
            (
                a.semicolons,
                a.single_quotes,
                a.indent_width,
                a.commas,
                a.arrow_parentheses
            ),
            (false, true, 4, Commas::Es5, false)
        );
        // YAML.
        fs::write(
            root.join("b/.prettierrc"),
            "# house style\nuseTabs: true\nprintWidth: 120\nbracketSpacing: false\n",
        )
        .unwrap();
        let b = style_of(root, "b/x.ts");
        assert_eq!(
            (b.tabs, b.line_width, b.bracket_spacing),
            (true, 120, false)
        );
        // `package.json`.
        fs::write(
            root.join("c/package.json"),
            r#"{ "name": "c", "prettier": { "singleQuote": true } }"#,
        )
        .unwrap();
        assert!(style_of(root, "c/x.ts").single_quotes);
        // Prettier takes indentation from `.editorconfig` where its own
        // configuration is silent.
        fs::write(root.join(".editorconfig"), "[*]\nindent_size = 3\n").unwrap();
        assert_eq!(style_of(root, "c/x.ts").indent_width, 3);
        assert_eq!(style_of(root, "a/x.ts").indent_width, 4);
    }

    #[test]
    fn biome_configuration_wins_and_brings_its_own_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::write(
            root.join(".editorconfig"),
            "[*]\nindent_style = space\nindent_size = 8\n",
        )
        .unwrap();
        // Told nothing, Biome indents with tabs and ignores `.editorconfig`.
        fs::write(root.join("biome.json"), "{}").unwrap();
        let plain = style_of(root, "src/a.ts");
        assert!(plain.tabs);
        assert_eq!(plain.indent_width, 2);
        fs::write(
            root.join("biome.json"),
            r#"{
  "formatter": { "indentStyle": "space", "indentWidth": 2, "lineWidth": 100 },
  /* per language */
  "javascript": { "formatter": { "quoteStyle": "single", "semicolons": "asNeeded", "trailingCommas": "none", "arrowParentheses": "asNeeded" } }
}"#,
        )
        .unwrap();
        let style = style_of(root, "src/a.ts");
        assert_eq!(
            style,
            Style {
                tabs: false,
                indent_width: 2,
                line_width: 100,
                single_quotes: true,
                jsx_single_quotes: false,
                semicolons: false,
                commas: Commas::None,
                bracket_spacing: true,
                arrow_parentheses: false,
            }
        );
        // Asked to, Biome reads `.editorconfig` too.
        fs::write(
            root.join("biome.json"),
            r#"{ "formatter": { "useEditorconfig": true } }"#,
        )
        .unwrap();
        let shared = style_of(root, "src/a.ts");
        assert_eq!((shared.tabs, shared.indent_width), (false, 8));
    }

    #[test]
    fn relaxed_json_keeps_what_looks_like_comments_inside_strings() {
        let value =
            relaxed_json(r#"{ "a": "http://x/y", "b": "/* no */", "c": [1, 2,], }"#).unwrap();
        assert_eq!(value["a"], "http://x/y");
        assert_eq!(value["b"], "/* no */");
        assert_eq!(value["c"].as_array().unwrap().len(), 2);
    }
}
