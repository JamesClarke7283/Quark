// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! JavaScript and TypeScript analysis.
//!
//! Syntax and early semantic errors come from oxc's parser and semantic
//! checker — the same front end as the oxc linter. The outline, the tests
//! and entry points, in-file navigation and identifier completion are found
//! lexically, which keeps them available while the code does not parse (as
//! it rarely does in the middle of typing).

use std::collections::BTreeSet;

use oxc_allocator::Allocator;
use oxc_ast::{
    AstKind,
    ast::{BindingPattern, Statement},
};
use oxc_diagnostics::{OxcDiagnostic, Severity as OxcSeverity};
use oxc_parser::Parser;
use oxc_semantic::{Semantic, SemanticBuilder};
use oxc_span::SourceType;
use oxc_syntax::symbol::SymbolFlags;
use quark_protocol::{
    Language, Location, Pos, Range, Severity,
    lang::{
        CompletionItem, CompletionList, Diagnostic, DiagnosticTag, DocSymbol, Hover, RunnableKind,
        RunnableSite, SymbolKind,
    },
    text::LineIndex,
};

use crate::{
    Source,
    util::{ident_at, ident_start_before, is_ident_continue, is_ident_start, location, sort_key},
};

const KEYWORDS: &[&str] = &[
    "async",
    "await",
    "break",
    "case",
    "catch",
    "class",
    "const",
    "continue",
    "debugger",
    "default",
    "delete",
    "do",
    "else",
    "export",
    "extends",
    "false",
    "finally",
    "for",
    "from",
    "function",
    "if",
    "import",
    "in",
    "instanceof",
    "let",
    "new",
    "null",
    "of",
    "return",
    "static",
    "super",
    "switch",
    "this",
    "throw",
    "true",
    "try",
    "typeof",
    "undefined",
    "var",
    "void",
    "while",
    "yield",
];
const TS_KEYWORDS: &[&str] = &[
    "abstract",
    "any",
    "as",
    "boolean",
    "declare",
    "enum",
    "implements",
    "interface",
    "keyof",
    "namespace",
    "never",
    "number",
    "private",
    "protected",
    "public",
    "readonly",
    "satisfies",
    "string",
    "type",
    "unknown",
];
const GLOBALS: &[&str] = &[
    "Array",
    "Boolean",
    "Date",
    "Error",
    "JSON",
    "Map",
    "Math",
    "Number",
    "Object",
    "Promise",
    "RegExp",
    "Set",
    "String",
    "Symbol",
    "console",
    "document",
    "fetch",
    "globalThis",
    "process",
    "setTimeout",
    "window",
];

fn source_type(source: &Source<'_>) -> SourceType {
    SourceType::from_path(source.path).unwrap_or_else(|_| match source.language {
        Language::TypeScript => SourceType::ts(),
        Language::Tsx => SourceType::tsx(),
        Language::Jsx => SourceType::jsx(),
        _ => SourceType::mjs(),
    })
}

fn convert(diagnostic: &OxcDiagnostic, text: &str, index: &LineIndex) -> Diagnostic {
    let range = diagnostic
        .labels
        .first()
        .map(|label| {
            let start = (label.offset() as usize).min(text.len());
            let end = (start + label.len() as usize).min(text.len());
            index.range_at(text, start..end)
        })
        .unwrap_or_default();
    let mut message = diagnostic.message.to_string();
    if let Some(help) = &diagnostic.help {
        message.push('\n');
        message.push_str(help);
    }
    Diagnostic {
        range,
        severity: match diagnostic.severity {
            OxcSeverity::Error => Severity::Error,
            OxcSeverity::Warning => Severity::Warning,
            OxcSeverity::Advice => Severity::Info,
        },
        message,
        source: "oxc".to_owned(),
        code: None,
        code_href: None,
        tags: Vec::new(),
        related: Vec::new(),
    }
}

/// Syntax errors and early semantic errors (redeclarations, illegal `await`,
/// invalid assignment targets …).
pub(crate) fn diagnostics(source: &Source<'_>) -> Vec<Diagnostic> {
    // oxc works with 32-bit offsets.
    if u32::try_from(source.text.len()).is_err() {
        return Vec::new();
    }
    let allocator = Allocator::default();
    let parsed = Parser::new(&allocator, source.text, source_type(source)).parse();
    let index = LineIndex::new(source.text);
    let mut out: Vec<Diagnostic> = parsed
        .diagnostics
        .iter()
        .map(|error| convert(error, source.text, &index))
        .collect();
    if out.is_empty() {
        let checked = SemanticBuilder::new()
            .with_check_syntax_error(true)
            // The nodes are needed to tell how a name was declared.
            .with_build_nodes(true)
            .build(&parsed.program);
        out.extend(
            checked
                .diagnostics
                .iter()
                .map(|error| convert(error, source.text, &index)),
        );
        // What is declared and never used is worth a hint, in code that
        // is otherwise sound.
        if out.is_empty() {
            let module = parsed.program.body.iter().any(|statement| {
                matches!(
                    statement,
                    Statement::ImportDeclaration(_)
                        | Statement::ExportDeclaration(_)
                        | Statement::ExportNamedDeclaration(_)
                        | Statement::ExportFromDeclaration(_)
                        | Statement::ExportDefaultDeclaration(_)
                        | Statement::ExportAllDeclaration(_)
                )
            });
            out.extend(unused(&checked.semantic, source, &index, module));
        }
    }
    out.sort_by_key(|diagnostic| diagnostic.range.start);
    out.dedup_by(|a, b| a.range == b.range && a.message == b.message);
    out
}

/// Hints for what is declared and never used: variables, functions,
/// classes, types and imports.
///
/// Deliberately conservative, so that a hint is worth reading: nothing
/// that is exported, nothing whose name starts with an underscore, no
/// parameters (an unused one is often part of a signature someone else
/// decides), no top-level names of a script without imports or exports
/// (other scripts may use them), and no names taken out of an object
/// beside a `...rest` (that is how properties are left out).
fn unused(
    semantic: &Semantic<'_>,
    source: &Source<'_>,
    index: &LineIndex,
    module: bool,
) -> Vec<Diagnostic> {
    if semantic.source_type().is_typescript_definition() {
        return Vec::new();
    }
    let jsx = matches!(source.language, Language::Jsx | Language::Tsx)
        || source
            .path
            .extension()
            .is_some_and(|extension| extension == "js");
    let (scoping, nodes) = (semantic.scoping(), semantic.nodes());
    let root = scoping.root_scope_id();
    let mut out = Vec::new();
    for symbol in scoping.symbol_ids() {
        let flags = scoping.symbol_flags(symbol);
        let name = scoping.symbol_name(symbol);
        if name.starts_with('_')
            // The classic JSX transform uses `React` without naming it.
            || (jsx && name == "React")
            || flags.intersects(
                SymbolFlags::CatchVariable
                    | SymbolFlags::EnumMember
                    | SymbolFlags::TypeParameter
                    | SymbolFlags::Ambient
                    | SymbolFlags::NamespaceModule
                    | SymbolFlags::ValueModule
                    | SymbolFlags::FunctionExpression,
            )
            || (!module && scoping.symbol_scope_id(symbol) == root)
        {
            continue;
        }
        let declaration = scoping.symbol_declaration(symbol);
        let imported = match nodes.kind(declaration) {
            AstKind::FormalParameter(_) | AstKind::CatchParameter(_) => continue,
            AstKind::VariableDeclarator(declarator) if matches!(&declarator.id, BindingPattern::ObjectPattern(pattern) if pattern.rest.is_some()) =>
            {
                continue;
            }
            AstKind::ImportSpecifier(_)
            | AstKind::ImportDefaultSpecifier(_)
            | AstKind::ImportNamespaceSpecifier(_) => true,
            _ => false,
        };
        // What is exported is used by definition: the declaration itself
        // (`export function f`), or the statement its declarator is in
        // (`export const a = 1`).
        if nodes.ancestor_kinds(declaration).take(2).any(|kind| {
            matches!(
                kind,
                AstKind::ExportDeclaration(_)
                    | AstKind::ExportNamedDeclaration(_)
                    | AstKind::ExportDefaultDeclaration(_)
            )
        }) {
            continue;
        }
        // Names taken out of a parameter are parameters too, and what a
        // namespace declares is there for those who open it. Looked for
        // up to the function the declaration is in, not beyond.
        if nodes
            .ancestor_kinds(declaration)
            .take_while(|kind| !matches!(kind, AstKind::FunctionBody(_)))
            .any(|kind| {
                matches!(
                    kind,
                    AstKind::FormalParameter(_) | AstKind::TSModuleBlock(_)
                )
            })
        {
            continue;
        }
        let mut written = false;
        let mut used = false;
        for reference in scoping.get_resolved_references(symbol) {
            used |= reference.is_read() || reference.is_type();
            written |= reference.is_write();
        }
        if used {
            continue;
        }
        let span = scoping.symbol_span(symbol);
        let (start, end) = (span.start as usize, span.end as usize);
        if end > source.text.len() || start > end {
            continue;
        }
        let message = if imported {
            format!("`{name}` is imported but never used.")
        } else if written {
            format!("`{name}` is assigned a value that is never used.")
        } else {
            format!("`{name}` is declared but never used.")
        };
        out.push(Diagnostic {
            range: index.range_at(source.text, start..end),
            severity: Severity::Hint,
            message,
            source: "oxc".to_owned(),
            code: Some("unused".to_owned()),
            code_href: None,
            tags: vec![DiagnosticTag::Unnecessary],
            related: Vec::new(),
        });
    }
    out
}

/// A declaration found by scanning a line.
struct Declaration<'a> {
    name: &'a str,
    kind: SymbolKind,
    /// Byte offset of the name in the line.
    at: usize,
}

/// The identifier at the start of `text`.
fn leading_ident(text: &str) -> &str {
    let end = text
        .char_indices()
        .find(|(index, c)| {
            if *index == 0 {
                !is_ident_start(*c, true)
            } else {
                !is_ident_continue(*c, true)
            }
        })
        .map_or(text.len(), |(index, _)| index);
    &text[..end]
}

/// What a line declares, if it starts with a declaration.
fn declaration(line: &str) -> Option<Declaration<'_>> {
    let indent = line.len() - line.trim_start().len();
    let mut rest = &line[indent..];
    let mut offset = indent;
    for prefix in ["export ", "default ", "declare ", "abstract ", "async "] {
        if let Some(stripped) = rest.strip_prefix(prefix) {
            offset += rest.len() - stripped.trim_start().len();
            rest = stripped.trim_start();
        }
    }
    let keywords: [(&str, SymbolKind); 9] = [
        ("function* ", SymbolKind::Function),
        ("function ", SymbolKind::Function),
        ("class ", SymbolKind::Class),
        ("interface ", SymbolKind::Interface),
        ("type ", SymbolKind::Interface),
        ("enum ", SymbolKind::Enum),
        ("namespace ", SymbolKind::Namespace),
        ("const ", SymbolKind::Constant),
        ("let ", SymbolKind::Variable),
    ];
    for (keyword, kind) in keywords.into_iter().chain([("var ", SymbolKind::Variable)]) {
        let Some(after) = rest.strip_prefix(keyword) else {
            continue;
        };
        let skipped = after.len() - after.trim_start().len();
        let name = leading_ident(after.trim_start());
        if name.is_empty() {
            return None;
        }
        // `const f = () => …` and `const f = function …` are functions.
        let tail = after.trim_start()[name.len()..].trim_start();
        let is_function = matches!(kind, SymbolKind::Constant | SymbolKind::Variable)
            && tail
                .strip_prefix('=')
                .or_else(|| {
                    tail.split_once('=')
                        .filter(|(annotation, _)| annotation.starts_with(':'))
                        .map(|(_, value)| value)
                })
                .map(str::trim_start)
                .is_some_and(|value| {
                    value.starts_with("function")
                        || value.starts_with("async")
                        || value.contains("=>")
                });
        return Some(Declaration {
            name,
            kind: if is_function {
                SymbolKind::Function
            } else {
                kind
            },
            at: offset + keyword.len() + skipped,
        });
    }
    None
}

/// A method or property inside a class body, by indentation.
fn member(line: &str) -> Option<Declaration<'_>> {
    let indent = line.len() - line.trim_start().len();
    let mut rest = &line[indent..];
    let mut offset = indent;
    for prefix in [
        "public ",
        "private ",
        "protected ",
        "static ",
        "readonly ",
        "async ",
        "override ",
        "get ",
        "set ",
        "#",
    ] {
        if let Some(stripped) = rest.strip_prefix(prefix) {
            offset += rest.len() - stripped.len();
            rest = stripped;
        }
    }
    let name = leading_ident(rest);
    if name.is_empty() || KEYWORDS.contains(&name) {
        return None;
    }
    let tail = rest[name.len()..].trim_start();
    let kind = if tail.starts_with('(') || tail.starts_with('<') {
        if !line.trim_end().ends_with('{')
            && !line.contains("):")
            && !line.trim_end().ends_with(';')
        {
            return None;
        }
        if name == "constructor" {
            SymbolKind::Constructor
        } else {
            SymbolKind::Method
        }
    } else if tail.starts_with(':')
        || tail.starts_with('=')
        || tail.starts_with(';')
        || tail.starts_with('?')
    {
        SymbolKind::Property
    } else {
        return None;
    };
    Some(Declaration {
        name,
        kind,
        at: offset,
    })
}

fn brace_delta(line: &str) -> i32 {
    // Good enough for an outline: strings and comments with unbalanced
    // braces are rare, and the outline recovers at the next declaration.
    let code = line.split("//").next().unwrap_or(line);
    code.bytes().fold(0, |depth, b| match b {
        b'{' => depth + 1,
        b'}' => depth - 1,
        _ => depth,
    })
}

/// The outline: top-level declarations, with class members below classes.
pub(crate) fn document_symbols(source: &Source<'_>) -> Vec<DocSymbol> {
    let lines: Vec<&str> = source.text.split('\n').collect();
    let mut out: Vec<DocSymbol> = Vec::new();
    let mut depth = 0i32;
    // The class being read: its index in `out` and the depth of its body.
    let mut class: Option<(usize, i32)> = None;
    for (number, line) in lines.iter().enumerate() {
        let number = number as u32;
        let width = line.chars().count() as u32;
        let make = |declared: &Declaration<'_>| {
            let start = line[..declared.at].chars().count() as u32;
            DocSymbol {
                name: declared.name.to_owned(),
                detail: None,
                kind: declared.kind,
                range: Range::on_line(number, 0, width),
                selection: Range::on_line(
                    number,
                    start,
                    start + declared.name.chars().count() as u32,
                ),
                children: Vec::new(),
            }
        };
        if depth == 0 {
            if let Some(declared) = declaration(line) {
                out.push(make(&declared));
                class = matches!(
                    declared.kind,
                    SymbolKind::Class | SymbolKind::Interface | SymbolKind::Enum
                )
                .then_some((out.len() - 1, 1));
            }
        } else if let Some((index, body_depth)) = class
            && depth == body_depth
            && let Some(declared) = member(line)
        {
            out[index].children.push(make(&declared));
        }
        depth = (depth + brace_delta(line)).max(0);
        if depth == 0 {
            if let Some((index, _)) = class.take() {
                // The declaration covers its whole body.
                out[index].range.end = Pos::new(number, width);
            } else if let Some(last) = out.last_mut()
                && last.range.end.line < number
                && last.range.start.line < number
                && brace_delta(line) < 0
            {
                last.range.end = Pos::new(number, width);
            }
        }
    }
    out
}

/// The first string literal in `text`, without its quotes.
fn first_string(text: &str) -> Option<&str> {
    let start = text.find(['"', '\'', '`'])?;
    let quote = text[start..].chars().next()?;
    let rest = &text[start + 1..];
    let end = rest.find(quote)?;
    Some(&rest[..end])
}

/// Tests (`describe`, `test`, `it`, and their `.only`/`.skip`/`.each`
/// forms) with the suites they are nested in.
pub(crate) fn runnable_sites(source: &Source<'_>) -> Vec<RunnableSite> {
    let mut out = Vec::new();
    // Open `describe` blocks: name and the brace depth inside them.
    let mut suites: Vec<(String, i32)> = Vec::new();
    let mut depth = 0i32;
    for (number, line) in source.text.split('\n').enumerate() {
        let trimmed = line.trim_start();
        let call = leading_ident(trimmed);
        let is_suite = matches!(call, "describe" | "suite" | "context");
        let is_test = matches!(call, "test" | "it" | "bench");
        let after = &trimmed[call.len()..];
        let is_call = after.starts_with('(') || after.starts_with('.');
        if (is_suite || is_test)
            && is_call
            && let Some(name) = first_string(after)
        {
            let indent = (line.len() - trimmed.len()) as u32;
            let mut test_path: Vec<String> = suites.iter().map(|(name, _)| name.clone()).collect();
            test_path.push(name.to_owned());
            out.push(RunnableSite {
                label: name.to_owned(),
                kind: if call == "bench" {
                    RunnableKind::Bench
                } else {
                    RunnableKind::Test
                },
                range: Range::on_line(number as u32, indent, indent + call.chars().count() as u32),
                test_path,
                is_suite,
            });
            if is_suite {
                suites.push((name.to_owned(), depth + 1));
            }
        }
        depth = (depth + brace_delta(line)).max(0);
        while suites.last().is_some_and(|(_, inside)| depth < *inside) {
            suites.pop();
        }
    }
    out
}

/// Identifiers used in the document, keywords and well-known globals.
pub(crate) fn completions(source: &Source<'_>, pos: Pos) -> CompletionList {
    let index = LineIndex::new(source.text);
    let offset = index.offset_at(source.text, pos);
    let start = ident_start_before(source.text, offset, true);
    let prefix = &source.text[start..offset];
    // After a dot only members make sense, and those need type information.
    if source.text[..start].trim_end().ends_with('.') {
        return CompletionList::default();
    }
    let item = |label: &str, kind: SymbolKind, tier: u8| CompletionItem {
        label: label.to_owned(),
        kind: Some(kind),
        sort_text: Some(sort_key(tier, label)),
        source: "native".to_owned(),
        ..CompletionItem::default()
    };
    let lower = prefix.to_lowercase();
    let wanted =
        |candidate: &str| candidate.to_lowercase().starts_with(&lower) && candidate != prefix;
    let mut seen: BTreeSet<&str> = BTreeSet::new();
    let mut items = Vec::new();

    for symbol in document_symbols(source)
        .iter()
        .flat_map(|symbol| std::iter::once(symbol).chain(&symbol.children))
    {
        if wanted(&symbol.name) && seen.insert(leak_free(&symbol.name, source.text)) {
            items.push(item(&symbol.name, symbol.kind, 0));
        }
    }
    let mut cursor = 0;
    while cursor < source.text.len() {
        match ident_at(source.text, cursor, true) {
            Some((from, to)) if to > cursor => {
                let word = &source.text[from..to];
                if word.len() > 1
                    && wanted(word)
                    && !(from..=to).contains(&offset)
                    && seen.insert(word)
                {
                    items.push(item(word, SymbolKind::Text, 1));
                }
                cursor = to.max(cursor + 1);
            }
            _ => {
                cursor += source.text[cursor..]
                    .chars()
                    .next()
                    .map_or(1, char::len_utf8)
            }
        }
    }
    let typescript = matches!(source.language, Language::TypeScript | Language::Tsx);
    for keyword in KEYWORDS.iter().chain(if typescript {
        TS_KEYWORDS.iter()
    } else {
        [].iter()
    }) {
        if !prefix.is_empty() && wanted(keyword) && seen.insert(keyword) {
            items.push(item(keyword, SymbolKind::Keyword, 2));
        }
    }
    for global in GLOBALS {
        if !prefix.is_empty() && wanted(global) && seen.insert(global) {
            items.push(item(global, SymbolKind::Variable, 2));
        }
    }
    items.truncate(200);
    CompletionList {
        items,
        incomplete: false,
    }
}

/// A `&str` from `text` equal to `name`, so the set above can borrow.
fn leak_free<'a>(name: &str, text: &'a str) -> &'a str {
    text.find(name).map_or("", |at| &text[at..at + name.len()])
}

/// Where the name at `pos` is declared in this file.
pub(crate) fn definition(source: &Source<'_>, pos: Pos) -> Vec<Location> {
    let index = LineIndex::new(source.text);
    let offset = index.offset_at(source.text, pos);
    let Some((start, end)) = ident_at(source.text, offset, true) else {
        return Vec::new();
    };
    let name = &source.text[start..end];
    for symbol in document_symbols(source)
        .iter()
        .flat_map(|symbol| std::iter::once(symbol).chain(&symbol.children))
    {
        if symbol.name == name {
            return vec![location(source.path, symbol.selection)];
        }
    }
    // A parameter or local: the first `name` after `let`/`const`/`var`/`(`/`,`.
    for (number, line) in source.text.split('\n').enumerate() {
        let mut from = 0;
        while let Some(found) = line[from..].find(name) {
            let at = from + found;
            let before = line[..at].trim_end();
            let after = &line[at + name.len()..];
            let whole = !line[..at]
                .chars()
                .next_back()
                .is_some_and(|c| is_ident_continue(c, true))
                && !after
                    .chars()
                    .next()
                    .is_some_and(|c| is_ident_continue(c, true));
            let declares =
                before.ends_with("let") || before.ends_with("const") || before.ends_with("var");
            let parameter = (before.ends_with('(') || before.ends_with(','))
                && (after.trim_start().starts_with([':', ',', ')', '=']))
                && (line.contains("=>")
                    || line.contains("function")
                    || line.trim_end().ends_with('{'));
            if whole && (declares || parameter) {
                let column = line[..at].chars().count() as u32;
                let range =
                    Range::on_line(number as u32, column, column + name.chars().count() as u32);
                return vec![location(source.path, range)];
            }
            from = at + name.len();
        }
    }
    Vec::new()
}

/// The declaration line of the name at `pos`.
pub(crate) fn hover(source: &Source<'_>, pos: Pos) -> Option<Hover> {
    let target = definition(source, pos).into_iter().next()?;
    let line = source
        .text
        .split('\n')
        .nth(target.range.start.line as usize)?
        .trim();
    let shown = line.trim_end_matches('{').trim_end();
    let language = if matches!(source.language, Language::TypeScript | Language::Tsx) {
        "typescript"
    } else {
        "javascript"
    };
    Some(Hover {
        crate_update: None,
        contents: format!("```{language}\n{shown}\n```"),
        range: None,
    })
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;

    fn source<'a>(path: &'a str, text: &'a str) -> Source<'a> {
        Source {
            path: Path::new(path),
            text,
            language: Language::from_path(path),
            root: None,
        }
    }

    #[test]
    fn syntax_errors_are_reported_where_they_are() {
        let found = diagnostics(&source("a.ts", "const x: number = ;\n"));
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].severity, Severity::Error);
        assert_eq!(found[0].range.start.line, 0);
        assert!(diagnostics(&source("a.ts", "export const ok: number = 1;\n")).is_empty());
        assert!(
            diagnostics(&source(
                "a.tsx",
                "const el = <div className=\"x\">hi</div>;\n"
            ))
            .is_empty()
        );
    }

    #[test]
    fn what_is_never_used_gets_a_hint() {
        let text = "import { readFile, writeFile } from 'node:fs';\nimport type { Stats } from 'node:fs';\n\nexport function greet(name: string, _unused: number, extra: boolean): string {\n  const unused = 1;\n  let count = 0;\n  count = 2;\n  const { secret, ...rest } = { secret: 1, shown: 2 };\n  function helper() {}\n  type Local = string;\n  try { writeFile } catch (error) {}\n  return `Hello, ${name}` + JSON.stringify(rest);\n}\n";
        let found = diagnostics(&source("a.ts", text));
        let hints: Vec<(&str, u32)> = found
            .iter()
            .map(|hint| (hint.message.as_str(), hint.range.start.line))
            .collect();
        assert_eq!(
            hints,
            [
                ("`readFile` is imported but never used.", 0),
                ("`Stats` is imported but never used.", 1),
                ("`unused` is declared but never used.", 4),
                ("`count` is assigned a value that is never used.", 5),
                ("`helper` is declared but never used.", 8),
                ("`Local` is declared but never used.", 9),
            ],
            "{found:#?}"
        );
        assert!(found.iter().all(|hint| {
            hint.severity == Severity::Hint && hint.tags == [DiagnosticTag::Unnecessary]
        }));
        // The hint is on the name.
        assert_eq!(found[2].range, Range::on_line(4, 8, 14));

        // A script's top-level names may be used by other scripts.
        assert!(diagnostics(&source("a.js", "var shared = 1;\nfunction api() {}\n")).is_empty());
        // In a module they are its own.
        let own = diagnostics(&source("a.js", "export {};\nconst mine = 1;\n"));
        assert_eq!(own.len(), 1, "{own:?}");
        // Types used only as types, classic JSX, and declaration files.
        assert!(
            diagnostics(&source(
                "a.ts",
                "import type { A } from './a';\ninterface B { a: A }\nexport const b: B = { a: 1 as unknown as A };\n"
            ))
            .is_empty()
        );
        assert!(
            diagnostics(&source(
                "a.jsx",
                "import React from 'react';\nexport const el = <div />;\n"
            ))
            .is_empty()
        );
        assert!(
            diagnostics(&source(
                "types.d.ts",
                "declare const x: number;\ninterface Y {}\n"
            ))
            .is_empty()
        );
    }

    #[test]
    fn early_errors_come_from_the_semantic_pass() {
        let found = diagnostics(&source("a.js", "let a = 1;\nlet a = 2;\n"));
        assert!(!found.is_empty());
        assert!(
            found[0]
                .message
                .to_lowercase()
                .contains("already been declared"),
            "{found:?}"
        );
    }

    #[test]
    fn the_outline_lists_declarations_and_members() {
        let text = "import x from 'y';\nexport function load(id: number) {\n  return id;\n}\nconst add = (a, b) => a + b;\nexport class Store extends Base {\n  items: string[] = [];\n  constructor() {\n    super();\n  }\n  async refresh(): Promise<void> {\n  }\n}\ninterface Props { a: number }\ntype Id = string;\nlet count = 0;\n";
        let symbols = document_symbols(&source("a.ts", text));
        let names: Vec<(&str, SymbolKind)> = symbols
            .iter()
            .map(|symbol| (symbol.name.as_str(), symbol.kind))
            .collect();
        assert_eq!(
            names,
            [
                ("load", SymbolKind::Function),
                ("add", SymbolKind::Function),
                ("Store", SymbolKind::Class),
                ("Props", SymbolKind::Interface),
                ("Id", SymbolKind::Interface),
                ("count", SymbolKind::Variable),
            ]
        );
        let members: Vec<&str> = symbols[2]
            .children
            .iter()
            .map(|symbol| symbol.name.as_str())
            .collect();
        assert_eq!(members, ["items", "constructor", "refresh"]);
        assert_eq!(symbols[2].range.end.line, 12);
        assert_eq!(symbols[0].selection, Range::on_line(1, 16, 20));
    }

    #[test]
    fn tests_are_found_with_their_suites() {
        let text = "describe('math', () => {\n  it('adds', () => {});\n  describe(\"more\", () => {\n    test.only(`subtracts`, () => {});\n  });\n});\ntest('alone', () => {});\n";
        let sites = runnable_sites(&source("a.test.ts", text));
        let paths: Vec<Vec<&str>> = sites
            .iter()
            .map(|site| site.test_path.iter().map(String::as_str).collect())
            .collect();
        assert_eq!(
            paths,
            [
                vec!["math"],
                vec!["math", "adds"],
                vec!["math", "more"],
                vec!["math", "more", "subtracts"],
                vec!["alone"]
            ]
        );
        assert!(sites[0].is_suite && !sites[1].is_suite);
    }

    #[test]
    fn completion_offers_names_from_the_file() {
        let text = "function loadUser() {}\nconst limit = 3;\nlo";
        let list = completions(&source("a.js", text), Pos::new(2, 2));
        let labels: Vec<&str> = list.items.iter().map(|item| item.label.as_str()).collect();
        assert_eq!(labels.first(), Some(&"loadUser"));
        assert!(!labels.contains(&"limit"));
        assert!(
            completions(&source("a.js", "console."), Pos::new(0, 8))
                .items
                .is_empty()
        );
    }

    #[test]
    fn definitions_and_hover_within_the_file() {
        let text = "export function load(id: number) {\n  return id;\n}\nload(1);\n";
        let src = source("a.ts", text);
        let found = definition(&src, Pos::new(3, 1));
        assert_eq!(found[0].range, Range::on_line(0, 16, 20));
        let parameter = definition(&src, Pos::new(1, 10));
        assert_eq!(parameter[0].range, Range::on_line(0, 21, 23));
        assert!(
            hover(&src, Pos::new(3, 1))
                .unwrap()
                .contents
                .contains("export function load(id: number)")
        );
        assert!(definition(&src, Pos::new(1, 3)).is_empty());
    }
}
