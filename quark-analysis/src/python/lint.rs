// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! Python diagnostics and fixes: Ruff's linter, run in-process.

use quark_protocol::{
    Range, Severity, TextEdit,
    lang::{CodeAction, Diagnostic, DiagnosticTag},
};
use ruff_db::diagnostic::{Diagnostic as RuffDiagnostic, DiagnosticTag as RuffTag};
use ruff_diagnostics::{Applicability, Fix};
use ruff_linter::{
    linter::{ParseSource, lint_fix, lint_only},
    package::PackageRoot,
    packaging::detect_package_root,
    registry::Rule,
    settings::{LinterSettings, flags, rule_table::RuleTable, types::UnsafeFixes},
    source_kind::SourceKind,
};
use ruff_python_ast::PySourceType;
use ruff_text_size::Ranged;
use ruff_workspace::resolver::match_any_exclusion;

use super::{
    auto_import,
    settings::{self, Resolved},
};
use crate::{
    Options, Source,
    index::Inner,
    util::{Doc, single_file_edit},
};

/// The `source` of Python diagnostics.
const SOURCE: &str = "ruff";

/// Everything needed to lint one document.
struct Job<'a> {
    source: &'a Source<'a>,
    resolved: Resolved,
    kind: SourceKind,
    source_type: PySourceType,
    /// The project excludes this file from linting (`exclude`,
    /// `extend-exclude`, `lint.exclude`): only syntax errors are reported.
    excluded: bool,
}

impl<'a> Job<'a> {
    fn new(source: &'a Source<'a>, options: &Options) -> Self {
        let resolved = settings::resolve(source.path, source.root, options);
        let source_type = PySourceType::from(source.path);
        let kind = SourceKind::Python {
            code: source.text.to_string(),
            is_stub: source_type.is_stub(),
        };
        let excluded = excludes(&resolved, source.path);
        Self {
            source,
            resolved,
            kind,
            source_type,
            excluded,
        }
    }

    fn package(&self) -> Option<PackageRoot<'a>> {
        let directory = self.source.path.parent()?;
        detect_package_root(directory, &self.resolved.settings.linter.namespace_packages)
            .map(PackageRoot::root)
    }

    fn lint(&self, settings: &LinterSettings) -> Vec<RuffDiagnostic> {
        lint_only(
            self.source.path,
            self.package(),
            settings,
            flags::Noqa::Enabled,
            &self.kind,
            self.source_type,
            ParseSource::None,
        )
        .diagnostics
    }

    /// The document after applying every safe fix of the rules enabled in
    /// `settings`, when that changes anything.
    fn fixed(&self, settings: &LinterSettings) -> Option<String> {
        let result = lint_fix(
            self.source.path,
            self.package(),
            flags::Noqa::Enabled,
            UnsafeFixes::Disabled,
            settings,
            &self.kind,
            self.source_type,
        )
        .ok()?;
        if result.fixed.is_empty() {
            return None;
        }
        let fixed = result.transformed.source_code();
        (fixed != self.source.text).then(|| fixed.to_string())
    }
}

/// Whether the project keeps `path` from being linted.
fn excludes(resolved: &Resolved, path: &std::path::Path) -> bool {
    match_any_exclusion(
        path,
        &resolved.settings.file_resolver,
        Some(&resolved.settings.linter.exclude),
        None,
    )
    .is_some()
}

/// Whether the project keeps this file from being linted.
pub(crate) fn is_excluded(source: &Source<'_>, options: &Options) -> bool {
    excludes(
        &settings::resolve(source.path, source.root, options),
        source.path,
    )
}

/// Settings that report syntax errors and nothing else.
fn syntax_only(settings: &LinterSettings) -> LinterSettings {
    LinterSettings {
        rules: RuleTable::empty(),
        ..settings.clone()
    }
}

/// Syntax errors and lint findings of a Python document.
pub(crate) fn diagnostics(source: &Source<'_>, options: &Options) -> Vec<Diagnostic> {
    let job = Job::new(source, options);
    let doc = Doc::new(source.text);
    let found = if job.excluded {
        job.lint(&syntax_only(&job.resolved.settings.linter))
    } else {
        job.lint(&job.resolved.settings.linter)
    };
    let mut out: Vec<Diagnostic> = found.iter().map(|d| convert(&doc, d)).collect();
    if let Some(reason) = &job.resolved.config_error {
        out.push(Diagnostic {
            range: first_line(&doc),
            severity: Severity::Warning,
            message: reason.clone(),
            source: SOURCE.to_string(),
            code: None,
            code_href: None,
            tags: Vec::new(),
            related: Vec::new(),
        });
    }
    out.sort_by_key(|d| (d.range.start, d.range.end));
    out
}

/// The first line of the document, for findings about the file as a whole.
fn first_line(doc: &Doc<'_>) -> Range {
    let end = doc.line_range_at(0).end;
    doc.visible_range(0, end)
}

fn convert(doc: &Doc<'_>, diagnostic: &RuffDiagnostic) -> Diagnostic {
    let code = diagnostic.secondary_code().map(|c| c.as_str().to_string());
    let range = match diagnostic.range() {
        Some(range) => doc.visible_range(range.start().to_usize(), range.end().to_usize()),
        None => first_line(doc),
    };
    let mut tags = Vec::new();
    for tag in diagnostic.primary_tags().unwrap_or_default() {
        let tag = match tag {
            RuffTag::Unnecessary => DiagnosticTag::Unnecessary,
            RuffTag::Deprecated => DiagnosticTag::Deprecated,
        };
        if !tags.contains(&tag) {
            tags.push(tag);
        }
    }
    if let Some(code) = code.as_deref() {
        let extra = match code {
            "F401" | "F811" | "F841" | "F842" | "RUF100" => Some(DiagnosticTag::Unnecessary),
            "W605" => Some(DiagnosticTag::Deprecated),
            _ => None,
        };
        if let Some(extra) = extra
            && !tags.contains(&extra)
        {
            tags.push(extra);
        }
    }
    Diagnostic {
        range,
        severity: severity(diagnostic, code.as_deref()),
        message: diagnostic.concise_message().to_string(),
        source: SOURCE.to_string(),
        code_href: diagnostic.documentation_url().map(str::to_string),
        code,
        tags,
        related: Vec::new(),
    }
}

/// Findings that mean the program is broken are errors, likely mistakes are
/// warnings; what is only about style, or about a better way to write
/// something, is mentioned as information.
fn severity(diagnostic: &RuffDiagnostic, code: Option<&str>) -> Severity {
    if diagnostic.is_invalid_syntax() {
        return Severity::Error;
    }
    match code {
        Some(code)
            if code.starts_with("E9")
                || code.starts_with("F7")
                || matches!(code, "F821" | "F822" | "F823" | "F621" | "F622") =>
        {
            Severity::Error
        }
        Some(code) => {
            let group = code.trim_end_matches(|c: char| c.is_ascii_digit());
            if matches!(group, "F" | "B" | "S" | "PLE" | "ASYNC") || code == "W605" {
                Severity::Warning
            } else {
                Severity::Info
            }
        }
        None => Severity::Warning,
    }
}

/// The edits of `fix` as protocol edits.
fn fix_edits(doc: &Doc<'_>, fix: &Fix) -> Vec<TextEdit> {
    fix.edits()
        .iter()
        .map(|edit| TextEdit {
            range: doc.range(edit.start().to_usize(), edit.end().to_usize()),
            text: edit.content().unwrap_or_default().to_string(),
        })
        .collect()
}

/// One edit that turns `old` into `new`, covering only the lines that differ.
pub(crate) fn replace_edit(old: &str, new: &str) -> Option<TextEdit> {
    if old == new {
        return None;
    }
    // Common prefix and suffix, both cut back to line starts so the edit
    // replaces whole lines.
    let prefix = old
        .bytes()
        .zip(new.bytes())
        .take_while(|(a, b)| a == b)
        .count();
    let prefix = old[..crate::util::floor_boundary(old, prefix)]
        .rfind('\n')
        .map_or(0, |i| i + 1);
    let max_suffix = (old.len() - prefix).min(new.len() - prefix);
    let mut suffix = old
        .bytes()
        .rev()
        .zip(new.bytes().rev())
        .take(max_suffix)
        .take_while(|(a, b)| a == b)
        .count();
    while suffix > 0 && !old.is_char_boundary(old.len() - suffix) {
        suffix -= 1;
    }
    // Start the suffix at a line start unless it already is one.
    let tail_start = old.len() - suffix;
    let at_line_start = tail_start == 0 || old.as_bytes().get(tail_start - 1) == Some(&b'\n');
    if !at_line_start {
        suffix = match old[tail_start..].find('\n') {
            Some(i) => suffix - i - 1,
            None => 0,
        };
    }
    let doc = Doc::new(old);
    let old_end = old.len() - suffix;
    let new_end = new.len() - suffix;
    if !new.is_char_boundary(prefix) || !new.is_char_boundary(new_end) || new_end < prefix {
        return Some(TextEdit {
            range: doc.range(0, old.len()),
            text: new.to_string(),
        });
    }
    Some(TextEdit {
        range: doc.range(prefix, old_end),
        text: new[prefix..new_end].to_string(),
    })
}

fn ranges_touch(a: Range, b: Range) -> bool {
    a.start <= b.end && b.start <= a.end
}

/// Quick fixes for the findings in `range`, and whole-file source actions.
pub(crate) fn code_actions(
    source: &Source<'_>,
    range: Range,
    options: &Options,
    index: &Inner,
) -> Vec<CodeAction> {
    let job = Job::new(source, options);
    if job.excluded {
        return Vec::new();
    }
    let doc = Doc::new(source.text);
    let linter = &job.resolved.settings.linter;
    let mut out = Vec::new();

    for diagnostic in job.lint(linter) {
        if diagnostic.secondary_code().is_some_and(|c| *c == "F821")
            && let Some(found) = diagnostic.range()
        {
            let at = doc.visible_range(found.start().to_usize(), found.end().to_usize());
            if ranges_touch(at, range) {
                out.extend(auto_import::fixes(source, found, index));
            }
            continue;
        }
        let Some(fix) = diagnostic.fix() else {
            continue;
        };
        if !fix.applies(Applicability::Unsafe) {
            // Display-only fixes are suggestions Ruff itself would not apply.
            continue;
        }
        let Some(found) = diagnostic.range() else {
            continue;
        };
        let at = doc.visible_range(found.start().to_usize(), found.end().to_usize());
        if !ranges_touch(at, range) {
            continue;
        }
        let code = diagnostic.secondary_code().map(|c| c.as_str().to_string());
        let title = match (diagnostic.first_help_text(), &code) {
            (Some(help), _) => help.to_string(),
            (None, Some(code)) => format!("Fix {code}"),
            (None, None) => "Apply fix".to_string(),
        };
        let edit = single_file_edit(source.path, fix_edits(&doc, fix));
        if edit.is_empty() || out.iter().any(|a: &CodeAction| a.title == title) {
            continue;
        }
        out.push(CodeAction {
            title,
            kind: Some("quickfix".to_string()),
            preferred: fix.applies(Applicability::Safe),
            edit: Some(edit),
            token: None,
        });
    }

    if let Some(edit) = job
        .fixed(linter)
        .and_then(|fixed| replace_edit(source.text, &fixed))
    {
        out.push(CodeAction {
            title: "Fix all auto-fixable problems".to_string(),
            kind: Some("source.fixAll".to_string()),
            preferred: false,
            edit: Some(single_file_edit(source.path, vec![edit])),
            token: None,
        });
    }

    let mut imports = RuleTable::empty();
    imports.enable(Rule::UnsortedImports, true);
    imports.enable(Rule::MissingRequiredImport, true);
    let organise = LinterSettings {
        rules: imports,
        ..linter.clone()
    };
    if let Some(edit) = job
        .fixed(&organise)
        .and_then(|fixed| replace_edit(source.text, &fixed))
    {
        out.push(CodeAction {
            title: "Organize imports".to_string(),
            kind: Some("source.organizeImports".to_string()),
            preferred: false,
            edit: Some(single_file_edit(source.path, vec![edit])),
            token: None,
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;
    use quark_protocol::{Language, Pos};

    fn source<'a>(path: &'a Path, text: &'a str, root: Option<&'a Path>) -> Source<'a> {
        Source {
            path,
            text,
            language: Language::Python,
            root,
        }
    }

    fn lint(text: &str) -> Vec<Diagnostic> {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mod.py");
        diagnostics(&source(&path, text, Some(dir.path())), &Options::default())
    }

    fn apply(text: &str, edit: &quark_protocol::WorkspaceEdit) -> String {
        let doc = Doc::new(text);
        let mut out = text.to_string();
        let mut edits = edit.files[0].edits.clone();
        edits.sort_by_key(|e| std::cmp::Reverse(e.range.start));
        for e in edits {
            out.replace_range(doc.byte_range(e.range), &e.text);
        }
        out
    }

    #[test]
    fn clean_modern_python_has_no_findings() {
        let text = r#"from dataclasses import dataclass


@dataclass
class Point[T]:
    x: T
    y: T


type Pair[T] = tuple[T, T]


def describe(value: object) -> str:
    match value:
        case Point(x=0, y=0):
            return "origin"
        case [first, *rest] if rest:
            return f"{first} and {len(rest)} more"
        case {"kind": str(kind)}:
            return kind
        case _:
            return "something"


def first[T](items: list[T]) -> T:
    return items[0]


async def main() -> None:
    async with open_things() as (a, b):
        print(a, b, describe(a), first([1]))
    if (n := len("abc")) > 2:
        print(n)
    try:
        pass
    except* ValueError as group:
        print(group)


def open_things():
    raise NotImplementedError
"#;
        assert_eq!(lint(text), Vec::new());
    }

    #[test]
    fn findings_have_codes_ranges_and_severities() {
        let text = "import os\nimport sys\n\n\ndef f(x):\n    y = 1\n    return missing + x\n\n\nprint(sys.argv)\n";
        let found = lint(text);
        let brief: Vec<_> = found
            .iter()
            .map(|d| (d.code.as_deref().unwrap_or(""), d.range, d.severity))
            .collect();
        assert_eq!(
            brief,
            [
                ("F401", Range::on_line(0, 7, 9), Severity::Warning),
                ("F841", Range::on_line(5, 4, 5), Severity::Warning),
                ("F821", Range::on_line(6, 11, 18), Severity::Error),
            ]
        );
        assert!(found.iter().all(|d| d.source == "ruff"));
        assert_eq!(found[0].message, "`os` imported but unused");
        assert_eq!(found[0].tags, [DiagnosticTag::Unnecessary]);
        assert_eq!(
            found[0].code_href.as_deref(),
            Some("https://docs.astral.sh/ruff/rules/unused-import")
        );
        assert_eq!(found[1].tags, [DiagnosticTag::Unnecessary]);
        assert!(found[2].tags.is_empty());
    }

    #[test]
    fn suggestions_are_reported_as_information() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mod.py");
        let options = Options {
            suggestions: true,
            ..Options::default()
        };
        let text = "import sys\nimport os\n\n\ndef doIt(x):\n    if x == None:\n        return \\\n            True\n    else:\n        return os.sep, sys.argv, \"\\d\"\n";
        let found = diagnostics(&source(&path, text, Some(dir.path())), &options);
        let severity = |code: &str| {
            found
                .iter()
                .find(|d| d.code.as_deref() == Some(code))
                .unwrap_or_else(|| panic!("{code} is missing from {found:?}"))
                .severity
        };
        for code in ["I001", "N802", "E711", "RET505"] {
            assert_eq!(severity(code), Severity::Info, "{code}");
        }
        assert_eq!(severity("W605"), Severity::Warning);
        // Without them only the usual rules apply.
        let quiet = diagnostics(&source(&path, text, Some(dir.path())), &Options::default());
        assert!(quiet.iter().all(|d| d.code.as_deref() != Some("N802")));
    }

    #[test]
    fn syntax_errors_are_errors_with_precise_ranges() {
        let found = lint("x = (1 +\nprint(x)\n");
        assert!(!found.is_empty());
        assert!(found.iter().all(|d| d.severity == Severity::Error));
        assert!(
            found
                .iter()
                .all(|d| d.code.is_none() && !d.range.is_empty())
        );

        // An unterminated construct at the very end still gets a visible range.
        let found = lint("def f(:\n");
        assert!(!found.is_empty());
        assert!(found.iter().all(|d| !d.range.is_empty()), "{found:?}");
    }

    #[test]
    fn unsupported_syntax_is_reported_for_the_target_version() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("pyproject.toml"),
            "[project]\nname = \"x\"\nrequires-python = \">=3.8\"\n",
        )
        .unwrap();
        let path = dir.path().join("a.py");
        let text = "command = 1\nmatch command:\n    case _:\n        pass\n";
        let found = diagnostics(&source(&path, text, Some(dir.path())), &Options::default());
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].severity, Severity::Error);
        assert!(found[0].message.contains("3.8"), "{}", found[0].message);
        assert_eq!(found[0].range, Range::on_line(1, 0, 5));
    }

    #[test]
    fn noqa_comments_are_honoured() {
        let found = lint("import os  # noqa: F401\nimport sys  # noqa\nimport re\n");
        let codes: Vec<_> = found
            .iter()
            .map(|d| (d.code.as_deref(), d.range.start.line))
            .collect();
        assert_eq!(codes, [(Some("F401"), 2)]);
        assert!(lint("# ruff: noqa\nimport os\n").is_empty());
    }

    #[test]
    fn project_configuration_selects_the_rules() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("ruff.toml"),
            "line-length = 20\n\n[lint]\nselect = [\"E501\"]\n",
        )
        .unwrap();
        let path = dir.path().join("a.py");
        let text = "import os\nvalue = 'a long line of text'\n";
        let found = diagnostics(&source(&path, text, Some(dir.path())), &Options::default());
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].code.as_deref(), Some("E501"));
        assert_eq!(found[0].range, Range::on_line(1, 20, 29));

        // The user's selection applies only without project configuration.
        let other = tempfile::tempdir().unwrap();
        let path = other.path().join("a.py");
        let options = Options {
            ruff_select: vec!["I".to_string()],
            ..Options::default()
        };
        let found = diagnostics(
            &source(
                &path,
                "import sys\nimport os\nprint(os, sys)\n",
                Some(other.path()),
            ),
            &options,
        );
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].code.as_deref(), Some("I001"));
    }

    #[test]
    fn a_broken_configuration_is_reported_once() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("ruff.toml"), "line-length = \"wide\"\n").unwrap();
        let path = dir.path().join("a.py");
        let found = diagnostics(
            &source(&path, "import os\n", Some(dir.path())),
            &Options::default(),
        );
        let config: Vec<_> = found.iter().filter(|d| d.code.is_none()).collect();
        assert_eq!(config.len(), 1, "{found:?}");
        assert!(config[0].message.contains("ruff.toml"));
        assert_eq!(config[0].severity, Severity::Warning);
        assert!(found.iter().any(|d| d.code.as_deref() == Some("F401")));
    }

    #[test]
    fn excluded_files_only_report_syntax_errors() {
        let dir = tempfile::tempdir().unwrap();
        let vendored = dir.path().join("node_modules").join("pkg");
        std::fs::create_dir_all(&vendored).unwrap();
        let path = vendored.join("a.py");
        let options = Options::default();
        let found = diagnostics(&source(&path, "import os\n", Some(dir.path())), &options);
        assert_eq!(found, Vec::new());
        let found = diagnostics(&source(&path, "import (\n", Some(dir.path())), &options);
        assert!(!found.is_empty());
        assert!(found.iter().all(|d| d.severity == Severity::Error));
    }

    #[test]
    fn quick_fixes_apply_ruffs_edits() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.py");
        let text = "import os\nimport sys\n\nprint(sys.argv)\n";
        let src = source(&path, text, Some(dir.path()));
        let actions = code_actions(
            &src,
            Range::on_line(0, 7, 9),
            &Options::default(),
            &Inner::default(),
        );
        let fix = actions
            .iter()
            .find(|a| a.kind.as_deref() == Some("quickfix"))
            .expect("a quick fix");
        assert_eq!(fix.title, "Remove unused import: `os`");
        assert!(fix.preferred);
        assert_eq!(
            apply(text, fix.edit.as_ref().unwrap()),
            "import sys\n\nprint(sys.argv)\n"
        );
        // Nothing to fix on a line without findings.
        let elsewhere = code_actions(
            &src,
            Range::point(Pos::new(3, 2)),
            &Options::default(),
            &Inner::default(),
        );
        assert!(
            elsewhere
                .iter()
                .all(|a| a.kind.as_deref() != Some("quickfix"))
        );
    }

    #[test]
    fn source_actions_fix_everything_and_organise_imports() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.py");
        let text = "import sys\nimport os\nimport json\n\nprint(sys.argv, os.sep)\n";
        let src = source(&path, text, Some(dir.path()));
        let actions = code_actions(
            &src,
            Range::point(Pos::ZERO),
            &Options::default(),
            &Inner::default(),
        );
        let fix_all = actions
            .iter()
            .find(|a| a.kind.as_deref() == Some("source.fixAll"))
            .expect("fix all");
        assert_eq!(fix_all.title, "Fix all auto-fixable problems");
        assert_eq!(
            apply(text, fix_all.edit.as_ref().unwrap()),
            "import sys\nimport os\n\nprint(sys.argv, os.sep)\n"
        );
        let organise = actions
            .iter()
            .find(|a| a.kind.as_deref() == Some("source.organizeImports"))
            .expect("organize imports");
        assert_eq!(
            apply(text, organise.edit.as_ref().unwrap()),
            "import json\nimport os\nimport sys\n\nprint(sys.argv, os.sep)\n"
        );

        // A tidy file offers neither.
        let tidy = "import os\n\nprint(os.sep)\n";
        let actions = code_actions(
            &source(&path, tidy, Some(dir.path())),
            Range::point(Pos::ZERO),
            &Options::default(),
            &Inner::default(),
        );
        assert_eq!(actions, Vec::new());
    }

    #[test]
    fn replace_edits_cover_only_changed_lines() {
        let old = "a\nb\nc\nd\n";
        let edit = replace_edit(old, "a\nB\nc\nd\n").unwrap();
        assert_eq!(edit.range, Range::new(Pos::new(1, 0), Pos::new(2, 0)));
        assert_eq!(edit.text, "B\n");
        let edit = replace_edit(old, "a\nd\n").unwrap();
        assert_eq!(edit.range, Range::new(Pos::new(1, 0), Pos::new(3, 0)));
        assert_eq!(edit.text, "");
        let edit = replace_edit("x = 1", "x = 1\n").unwrap();
        assert_eq!(edit.text, "x = 1\n");
        assert!(replace_edit(old, old).is_none());
        // Repeated lines must not confuse the prefix/suffix split.
        let edit = replace_edit("a\na\na\n", "a\na\n").unwrap();
        let doc = Doc::new("a\na\na\n");
        let mut out = "a\na\na\n".to_string();
        out.replace_range(doc.byte_range(edit.range), &edit.text);
        assert_eq!(out, "a\na\n");
    }
}
