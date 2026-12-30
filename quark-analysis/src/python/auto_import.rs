// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! Names that are not imported yet: what to offer for them, and the edit
//! that imports them.
//!
//! Four sources are looked through: what the project's own modules define,
//! what those modules import from elsewhere (a project that uses
//! `from fastapi import FastAPI` in one file will want it in the next), the
//! modules of the standard library people reach for most, and what the
//! installed packages offer at their top. Of the packages the project uses
//! already, the modules inside are looked through too, for names such as
//! `sqlalchemy.orm.Session`.

use std::{
    collections::HashSet,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};

use quark_protocol::{
    TextEdit,
    lang::{CodeAction, CompletionItem, SymbolKind},
};
use ruff_python_ast::{Stmt, StmtImportFrom};
use ruff_text_size::{Ranged, TextRange};

use super::{
    Analysis,
    env::{self, ModuleSource},
    infer::Engine,
    model::{Detail, Module, Origin, Symbol, is_constant_name},
};
use crate::{
    Source,
    index::Inner,
    util::{Completions, is_identifier, single_file_edit},
};

/// How long a completion may spend on reading modules it has not seen yet.
/// What it did not get to is there the next time.
const COMPLETION_BUDGET: Duration = Duration::from_millis(120);

/// The same for a fix the user has asked for.
const FIX_BUDGET: Duration = Duration::from_millis(1500);

/// The same for reading ahead, in the background.
const WARM_BUDGET: Duration = Duration::from_secs(20);

/// Packages that are tools for installing others, not libraries.
const NOT_LIBRARIES: &[&str] = &["pip", "setuptools", "pkg_resources", "wheel", "distutils"];

/// Modules looked at inside one package.
const MAX_INSIDE: usize = 60;

/// Imports offered at most in one completion list.
const MAX_OFFERED: usize = 120;

/// The modules of the standard library whose contents are offered.
const POPULAR: &[&str] = &[
    "abc",
    "argparse",
    "ast",
    "asyncio",
    "base64",
    "collections",
    "collections.abc",
    "concurrent.futures",
    "contextlib",
    "copy",
    "csv",
    "dataclasses",
    "datetime",
    "decimal",
    "enum",
    "fractions",
    "functools",
    "hashlib",
    "heapq",
    "http",
    "inspect",
    "io",
    "itertools",
    "json",
    "logging",
    "math",
    "operator",
    "os",
    "os.path",
    "pathlib",
    "pprint",
    "queue",
    "random",
    "re",
    "secrets",
    "shutil",
    "statistics",
    "string",
    "subprocess",
    "sys",
    "tempfile",
    "textwrap",
    "threading",
    "time",
    "traceback",
    "types",
    "typing",
    "unittest",
    "unittest.mock",
    "urllib.parse",
    "urllib.request",
    "uuid",
    "warnings",
    "weakref",
    "zoneinfo",
];

/// Abbreviations everybody uses, offered when the package is installed.
const ALIASES: &[(&str, &str)] = &[
    ("np", "numpy"),
    ("pd", "pandas"),
    ("pl", "polars"),
    ("plt", "matplotlib.pyplot"),
    ("sns", "seaborn"),
    ("sp", "scipy"),
    ("tf", "tensorflow"),
];

/// One way to bring a name into the module.
#[derive(Debug, Clone)]
struct Candidate {
    /// The name as the module would use it.
    bound: String,
    module: String,
    /// The member imported from `module`; `None` imports the module itself.
    name: Option<String>,
    symbol: Option<Arc<Symbol>>,
    /// Lower is likelier to be what is meant.
    rank: u8,
}

impl Candidate {
    fn statement(&self) -> String {
        match &self.name {
            Some(name) if *name == self.bound => format!("from {} import {name}", self.module),
            Some(name) => format!("from {} import {name} as {}", self.module, self.bound),
            None if self.module == self.bound => format!("import {}", self.module),
            None => format!("import {} as {}", self.module, self.bound),
        }
    }

    /// The name as an `import from` lists it.
    fn listed(&self) -> Option<String> {
        self.name.as_ref().map(|name| {
            if *name == self.bound {
                name.clone()
            } else {
                format!("{name} as {}", self.bound)
            }
        })
    }

    fn kind(&self) -> SymbolKind {
        match (&self.symbol, &self.name) {
            (Some(symbol), _) => symbol.kind(false),
            (None, None) => SymbolKind::Module,
            (None, Some(name)) if is_constant_name(name) => SymbolKind::Constant,
            (None, Some(name)) if name.starts_with(char::is_uppercase) => SymbolKind::Class,
            (None, Some(_)) => SymbolKind::Function,
        }
    }
}

/// Whether `typed` can still become `name`: its letters occur in it in
/// order, starting with the first, whatever their case.
fn could_be(name: &str, typed: &str) -> bool {
    let mut letters = name.chars().flat_map(char::to_lowercase);
    let mut wanted = typed.chars().flat_map(char::to_lowercase);
    if letters.next() != wanted.next() {
        return false;
    }
    wanted.all(|c| letters.any(|letter| letter == c))
}

/// The dotted name by which the file at `path` is imported, given the
/// directories imports are resolved against.
fn import_name(path: &Path, roots: &[PathBuf]) -> Option<String> {
    let root = roots
        .iter()
        .filter(|root| path.starts_with(root))
        .max_by_key(|root| root.components().count())?;
    let relative = path.strip_prefix(root).ok()?.with_extension("");
    let mut parts: Vec<String> = Vec::new();
    for part in relative.components() {
        let part = part.as_os_str().to_str()?;
        if !is_identifier(part, false) {
            return None;
        }
        parts.push(part.to_owned());
    }
    if parts.last().is_some_and(|last| last == "__init__") {
        parts.pop();
    }
    let last = parts.last()?;
    // Nobody imports from these.
    if last == "__main__" || last == "conftest" || last == "setup" || last.starts_with("test_") {
        return None;
    }
    Some(parts.join("."))
}

/// Everything that could be imported under a name `wanted` accepts, and
/// whether every module was looked at within `budget`.
fn candidates(
    file: &Analysis<'_>,
    engine: &Engine<'_>,
    index: &Inner,
    budget: Duration,
    wanted: &dyn Fn(&str) -> bool,
) -> (Vec<Candidate>, bool) {
    let started = Instant::now();
    let mut complete = true;
    let mut out: Vec<Candidate> = Vec::new();
    let mut seen: HashSet<(String, String, Option<String>)> = HashSet::new();
    let mut add = |candidate: Candidate| {
        if seen.insert((
            candidate.bound.clone(),
            candidate.module.clone(),
            candidate.name.clone(),
        )) {
            out.push(candidate);
        }
    };
    let path = file.source.path;
    let roots = env::first_party_roots(Some(path), engine.root());

    // The project's modules, and what they import.
    let mut borrowed: Vec<Candidate> = Vec::new();
    for source in index.python_files(engine.root()).iter() {
        if source == path {
            continue;
        }
        let Some(name) = import_name(source, &roots) else {
            continue;
        };
        if started.elapsed() > budget {
            complete = false;
            break;
        }
        let Some(module) = engine.load(&Origin::File(source.clone()), &name) else {
            continue;
        };
        for symbol in &module.symbols {
            if symbol.is_private() || !wanted(&symbol.name) {
                continue;
            }
            match &symbol.detail {
                Detail::Import(import) => {
                    let plain = import.name.is_some()
                        || import.module == symbol.name
                        || !import.module.starts_with(&format!("{}.", symbol.name));
                    if import.level == 0 && import.module != "__future__" && plain {
                        borrowed.push(Candidate {
                            bound: symbol.name.clone(),
                            module: import.module.clone(),
                            name: import.name.clone(),
                            symbol: None,
                            rank: 1,
                        });
                    }
                }
                _ => add(Candidate {
                    bound: symbol.name.clone(),
                    module: name.clone(),
                    name: Some(symbol.name.clone()),
                    symbol: Some(symbol.clone()),
                    rank: 0,
                }),
            }
        }
    }

    // The standard library. Before the borrowed names: the same name from
    // the same module is better described by the module itself.
    for name in POPULAR {
        if started.elapsed() > budget {
            complete = false;
            break;
        }
        let Some(module) = env::resolve_absolute(name, &[], engine.env())
            .and_then(|origin| engine.load(&origin, name))
        else {
            continue;
        };
        for symbol in &module.symbols {
            if symbol.is_private() || !wanted(&symbol.name) || !offered(&module, symbol) {
                continue;
            }
            add(Candidate {
                bound: symbol.name.clone(),
                module: (*name).to_owned(),
                name: Some(symbol.name.clone()),
                symbol: Some(symbol.clone()),
                rank: 2,
            });
        }
    }
    let mut used: HashSet<String> = borrowed
        .iter()
        .map(|candidate| top(&candidate.module).to_owned())
        .collect();
    for symbol in &file.module.symbols {
        if let Detail::Import(import) = &symbol.detail
            && import.level == 0
        {
            used.insert(top(&import.module).to_owned());
        }
    }
    borrowed.into_iter().for_each(&mut add);

    // What the installed packages offer, those in use first: should the
    // time run out, it was spent on the likelier ones.
    let modules = env::top_level_modules(&roots, engine.env());
    let mut packages: Vec<&str> = modules
        .iter()
        .filter(|(name, source)| {
            *source == ModuleSource::Installed
                && !name.starts_with('_')
                && !NOT_LIBRARIES.contains(&name.as_str())
        })
        .map(|(name, _)| name.as_str())
        .collect();
    packages.sort_by_key(|name| !used.contains(*name));
    for package in packages {
        if started.elapsed() > budget {
            complete = false;
            break;
        }
        let Some(module) = env::resolve_absolute(package, &[], engine.env())
            .and_then(|origin| engine.load(&origin, package))
        else {
            continue;
        };
        let in_use = used.contains(package);
        let mut names: HashSet<String> = HashSet::new();
        for (found_in, symbol) in engine.public_symbols(&module) {
            if !wanted(&symbol.name) || !belongs(&module, &symbol, package) {
                continue;
            }
            // Mostly the names of a package are imported from inside it:
            // what they are says the module that defines them.
            let bound = symbol.name.clone();
            let symbol = engine.follow((found_in, symbol.clone()), 0).map_or(
                symbol.clone(),
                |(_, target)| {
                    if matches!(target.detail, Detail::Import(_)) {
                        symbol.clone()
                    } else {
                        target
                    }
                },
            );
            names.insert(bound.clone());
            add(Candidate {
                module: package.to_owned(),
                name: Some(bound.clone()),
                bound,
                symbol: (!matches!(symbol.detail, Detail::Import(_))).then_some(symbol),
                rank: if in_use { 1 } else { 3 },
            });
        }
        if !in_use {
            continue;
        }
        for inside in env::submodules(&module.origin).iter().take(MAX_INSIDE) {
            if inside.starts_with('_') || matches!(inside.as_str(), "tests" | "test" | "conftest") {
                continue;
            }
            if started.elapsed() > budget {
                complete = false;
                break;
            }
            let Some(submodule) = engine.submodule(&module, inside) else {
                continue;
            };
            let name = format!("{package}.{inside}");
            for (_, symbol) in engine.public_symbols(&submodule) {
                // Offered from the top already, where it is meant to be
                // taken from.
                if !wanted(&symbol.name)
                    || names.contains(&symbol.name)
                    || !belongs(&submodule, &symbol, package)
                {
                    continue;
                }
                add(Candidate {
                    bound: symbol.name.clone(),
                    module: name.clone(),
                    name: Some(symbol.name.clone()),
                    symbol: (!matches!(symbol.detail, Detail::Import(_))).then_some(symbol),
                    rank: 2,
                });
            }
        }
    }

    // Modules by their own names.
    for (name, source) in &modules {
        if name.starts_with('_') || !wanted(name) || *name == file.module.name {
            continue;
        }
        add(Candidate {
            bound: name.clone(),
            module: name.clone(),
            name: None,
            symbol: None,
            rank: match source {
                ModuleSource::Project => 0,
                ModuleSource::Stdlib => 2,
                ModuleSource::Installed => 3,
            },
        });
    }
    for (alias, module) in ALIASES {
        if wanted(alias) && modules.iter().any(|(name, _)| name == top(module)) {
            add(Candidate {
                bound: (*alias).to_owned(),
                module: (*module).to_owned(),
                name: None,
                symbol: None,
                rank: 1,
            });
        }
    }
    (out, complete)
}

/// The package a dotted module name starts with.
fn top(module: &str) -> &str {
    module.split('.').next().unwrap_or(module)
}

/// Whether `symbol`, which `module` of `package` makes public, is the
/// package's own rather than something it uses itself.
fn belongs(module: &Module, symbol: &Symbol, package: &str) -> bool {
    if module
        .all
        .as_ref()
        .is_some_and(|all| all.contains(&symbol.name))
    {
        return true;
    }
    match &symbol.detail {
        Detail::Import(import) => {
            import.name.is_some() && (import.level > 0 || top(&import.module) == package)
        }
        // `T = TypeVar("T")`, `logger = getLogger(…)`: of no use elsewhere.
        Detail::Variable(variable) => !variable
            .value
            .as_deref()
            .is_some_and(|value| value.contains("TypeVar(") || value.contains("getLogger(")),
        _ => true,
    }
}

/// Read all that completions could offer to import in the project at
/// `root`, ahead of the first one.
pub(crate) fn warm(root: &Path, index: &Inner) {
    // Asked for from a file at the top of the project.
    let path = root.join("__main__.py");
    let source = Source {
        path: &path,
        text: "",
        language: quark_protocol::Language::Python,
        root: Some(root),
    };
    let file = Analysis::new(&source);
    let engine = Engine::new(index, source.root, source.path);
    candidates(&file, &engine, index, WARM_BUDGET, &|_| false);
}

/// Whether a module of the standard library offers `symbol` as its own.
fn offered(module: &Module, symbol: &Symbol) -> bool {
    module.exports(symbol)
        && match &module.all {
            Some(all) => all.contains(&symbol.name),
            None => !matches!(symbol.detail, Detail::Import(_)),
        }
}

/// Offer the names starting like `word` that would have to be imported.
/// `known` says which names mean something here already. Returns whether the
/// list is complete.
pub(crate) fn complete(
    file: &Analysis<'_>,
    engine: &Engine<'_>,
    index: &Inner,
    word: &str,
    tier: u8,
    out: &mut Completions,
) -> bool {
    let (mut found, mut complete) = candidates(file, engine, index, COMPLETION_BUDGET, &|name| {
        could_be(name, word)
    });
    found.retain(|candidate| !out.has(&candidate.bound));
    let lower = word.to_lowercase();
    found.sort_by_cached_key(|candidate| {
        (
            !candidate.bound.to_lowercase().starts_with(&lower),
            candidate.rank,
            candidate.bound.to_lowercase(),
            candidate.module.len(),
        )
    });
    if found.len() > MAX_OFFERED {
        found.truncate(MAX_OFFERED);
        complete = false;
    }
    let place = Imports::of(file, engine);
    for candidate in found {
        let detail = match &candidate.name {
            Some(_) => format!("from {}", candidate.module),
            None => candidate.statement(),
        };
        out.push_from(
            tier + candidate.rank,
            &candidate.module,
            CompletionItem {
                label: candidate.bound.clone(),
                kind: Some(candidate.kind()),
                detail: Some(detail),
                documentation: candidate
                    .symbol
                    .as_ref()
                    .and_then(|symbol| symbol.doc.clone()),
                additional_edits: vec![place.edit(&candidate)],
                ..CompletionItem::default()
            },
        );
    }
    complete
}

/// Quick fixes that import the undefined name at `range`.
pub(crate) fn fixes(source: &Source<'_>, range: TextRange, index: &Inner) -> Vec<CodeAction> {
    let Some(word) = source
        .text
        .get(range.start().to_usize()..range.end().to_usize())
        .filter(|word| is_identifier(word, false))
    else {
        return Vec::new();
    };
    let file = Analysis::new(source);
    let engine = Engine::new(index, source.root, source.path);
    let (mut found, _) = candidates(&file, &engine, index, FIX_BUDGET, &|name| name == word);
    found.sort_by_key(|candidate| (candidate.rank, candidate.module.len()));
    found.truncate(8);
    let only = found.len() == 1;
    let place = Imports::of(&file, &engine);
    found
        .iter()
        .map(|candidate| CodeAction {
            title: format!("Add `{}`", candidate.statement()),
            kind: Some("quickfix".to_owned()),
            preferred: only,
            edit: Some(single_file_edit(source.path, vec![place.edit(candidate)])),
            token: None,
        })
        .collect()
}

// ---------------------------------------------------------------------------
// Where an import goes
// ---------------------------------------------------------------------------

/// The sections isort (and Ruff) keep imports in.
fn section(module: &str, level: u32, local: &HashSet<String>) -> u8 {
    let top = top(module);
    if level > 0 {
        4
    } else if top == "__future__" {
        0
    } else if local.contains(top) {
        3
    } else if env::stdlib_modules().iter().any(|name| name == top) {
        1
    } else {
        2
    }
}

/// How the names of one `from … import` are ordered: constants, then
/// classes, then the rest.
fn name_order(name: &str) -> (u8, &str) {
    let class = if is_constant_name(name) && name.chars().count() > 1 {
        0
    } else if name.starts_with(char::is_uppercase) {
        1
    } else {
        2
    };
    (class, name)
}

/// An import statement at the top of the document.
struct Existing<'a> {
    range: TextRange,
    section: u8,
    /// Its place within the section: `import x` before `from x import y`.
    order: (bool, String),
    from: Option<&'a StmtImportFrom>,
}

/// The import statements of a document, for finding the place of a new one.
struct Imports<'a> {
    file: &'a Analysis<'a>,
    local: HashSet<String>,
    found: Vec<Existing<'a>>,
}

impl<'a> Imports<'a> {
    fn of(file: &'a Analysis<'a>, engine: &Engine<'_>) -> Self {
        let local: HashSet<String> = {
            let mut names = std::collections::BTreeSet::new();
            for root in env::first_party_roots(Some(file.source.path), engine.root()) {
                env::modules_in_dir(&root, &mut names);
            }
            names.into_iter().collect()
        };
        let mut found = Vec::new();
        for statement in &file.parsed.syntax().body {
            match statement {
                Stmt::Import(import) => {
                    let Some(first) = import.names.first() else {
                        continue;
                    };
                    let module = first.name.as_str();
                    found.push(Existing {
                        range: import.range(),
                        section: section(module, 0, &local),
                        order: (false, module.to_lowercase()),
                        from: None,
                    });
                }
                Stmt::ImportFrom(import) => {
                    let module = import.module.as_ref().map_or("", |name| name.as_str());
                    found.push(Existing {
                        range: import.range(),
                        section: section(module, import.level, &local),
                        order: (true, module.to_lowercase()),
                        from: Some(import),
                    });
                }
                // Imports further down serve a purpose of their own.
                Stmt::FunctionDef(_) | Stmt::ClassDef(_) => break,
                _ => {}
            }
        }
        Imports { file, local, found }
    }

    fn insert(&self, offset: usize, text: String) -> TextEdit {
        TextEdit {
            range: self.file.doc.range(offset, offset),
            text,
        }
    }

    /// The edit that adds the import.
    fn edit(&self, candidate: &Candidate) -> TextEdit {
        let statement = candidate.statement();
        if let Some(listed) = candidate.listed()
            && let Some(edit) = self.join(&candidate.module, &listed)
        {
            return edit;
        }
        let section = section(&candidate.module, 0, &self.local);
        let order = (candidate.name.is_some(), candidate.module.to_lowercase());
        let end_of = |range: TextRange| self.file.doc.line_range_at(range.end().to_usize()).end;
        let start_of =
            |range: TextRange| self.file.doc.line_range_at(range.start().to_usize()).start;
        let same: Vec<&Existing<'_>> = self
            .found
            .iter()
            .filter(|existing| existing.section == section)
            .collect();
        if let Some(before) = same.iter().rev().find(|existing| existing.order <= order) {
            return self.insert(end_of(before.range), format!("\n{statement}"));
        }
        if let Some(after) = same.first() {
            return self.insert(start_of(after.range), format!("{statement}\n"));
        }
        // The first import of its section, set off by an empty line.
        if let Some(before) = self
            .found
            .iter()
            .rev()
            .find(|existing| existing.section < section)
        {
            return self.insert(end_of(before.range), format!("\n\n{statement}"));
        }
        if let Some(after) = self.found.first() {
            return self.insert(start_of(after.range), format!("{statement}\n\n"));
        }
        self.first(&statement)
    }

    /// The first import of the document: below its docstring, or below the
    /// comment it starts with.
    fn first(&self, statement: &str) -> TextEdit {
        let text = self.file.source.text;
        if let Some(Stmt::Expr(expression)) = self.file.parsed.syntax().body.first()
            && expression.value.is_string_literal_expr()
        {
            let end = self
                .file
                .doc
                .line_range_at(expression.range().end().to_usize())
                .end;
            return self.insert(end, format!("\n\n{statement}"));
        }
        let mut offset = 0;
        for line in text.split_inclusive('\n') {
            if !line.starts_with('#') || !line.ends_with('\n') {
                break;
            }
            offset += line.len();
        }
        let lead = if offset > 0 { "\n" } else { "" };
        let gap = if text[offset..].starts_with('\n') {
            "\n"
        } else {
            "\n\n"
        };
        self.insert(offset, format!("{lead}{statement}{gap}"))
    }

    /// Add `listed` to a `from module import …` that is there already.
    fn join(&self, module: &str, listed: &str) -> Option<TextEdit> {
        let existing = self.found.iter().filter_map(|e| e.from).find(|from| {
            from.level == 0
                && from
                    .module
                    .as_ref()
                    .is_some_and(|name| name.as_str() == module)
                && !from.names.is_empty()
                && from.names.iter().all(|alias| alias.name.as_str() != "*")
        })?;
        let text = self.file.source.text;
        let names = &existing.names;
        // One name to a line stays one name to a line.
        let between = names
            .get(1)
            .and_then(|second| {
                text.get(names[0].range().end().to_usize()..second.range().start().to_usize())
            })
            .filter(|between| !between.contains('#') && !between.contains('\\'))
            .unwrap_or(", ");
        let next = names
            .iter()
            .find(|alias| name_order(alias.name.as_str()) > name_order(listed));
        Some(match next {
            Some(next) => self.insert(
                next.range().start().to_usize(),
                format!("{listed}{between}"),
            ),
            None => self.insert(
                names.last()?.range().end().to_usize(),
                format!("{between}{listed}"),
            ),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Options, ProjectIndex, util::Doc};
    use quark_protocol::Language;

    /// A project in a temporary directory, with the text of `main.py`, the
    /// cursor at `|`.
    struct Project {
        dir: tempfile::TempDir,
        index: ProjectIndex,
    }

    impl Project {
        fn new(files: &[(&str, &str)]) -> Self {
            let dir = tempfile::tempdir().unwrap();
            for (path, text) in files {
                let path = dir.path().join(path);
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                std::fs::write(path, text).unwrap();
            }
            let index = ProjectIndex::new();
            index.set_root(Some(dir.path().to_path_buf()));
            Project { dir, index }
        }

        fn complete(&self, marked: &str) -> (String, Vec<CompletionItem>) {
            let offset = marked.find('|').expect("a cursor");
            let text = marked.replacen('|', "", 1);
            let path = self.dir.path().join("main.py");
            let source = Source {
                path: &path,
                text: &text,
                language: Language::Python,
                root: Some(self.dir.path()),
            };
            let pos = Doc::new(&text).pos(offset);
            // A slow machine may need more than one budget's worth of time.
            for _ in 0..100 {
                let list = crate::completions(&source, pos, &self.index, &Options::default());
                if !list.incomplete {
                    return (text, list.items);
                }
            }
            panic!("the list never became complete");
        }

        /// The document after accepting only the import of `label` from
        /// `from`.
        fn imported(&self, marked: &str, label: &str, from: &str) -> String {
            let (text, items) = self.complete(marked);
            let item = items
                .iter()
                .find(|item| item.label == label && item.detail.as_deref() == Some(from))
                .unwrap_or_else(|| panic!("{label} ({from}) is not offered"));
            apply(&text, &item.additional_edits)
        }
    }

    fn apply(text: &str, edits: &[TextEdit]) -> String {
        let doc = Doc::new(text);
        let mut out = text.to_owned();
        for edit in edits {
            out.replace_range(doc.byte_range(edit.range), &edit.text);
        }
        out
    }

    #[test]
    fn names_of_the_standard_library_are_offered_with_their_import() {
        let project = Project::new(&[]);
        assert_eq!(
            project.imported("Path|", "Path", "from pathlib"),
            "from pathlib import Path\n\nPath"
        );
        assert_eq!(
            project.imported("import os\n\ndatac|", "dataclass", "from dataclasses"),
            "import os\nfrom dataclasses import dataclass\n\ndatac"
        );
        // A name that means something already is not offered again.
        let (_, items) = project.complete("from pathlib import Path\n\nPath|");
        assert!(
            items
                .iter()
                .all(|item| item.label != "Path" || item.additional_edits.is_empty())
        );
        // One letter could be anything: the list says there is more.
        let path = project.dir.path().join("main.py");
        let list = crate::completions(
            &Source {
                path: &path,
                text: "P",
                language: Language::Python,
                root: Some(project.dir.path()),
            },
            quark_protocol::Pos::new(0, 1),
            &project.index,
            &Options::default(),
        );
        assert!(list.incomplete);
    }

    #[test]
    fn the_projects_own_names_and_imports_are_offered() {
        let project = Project::new(&[
            ("shop/__init__.py", ""),
            (
                "shop/cart.py",
                "from fastapi import FastAPI\nimport numpy as np\n\nclass Basket: ...\ndef total(items): ...\n",
            ),
            ("test_cart.py", "class BasketTest: ...\n"),
        ]);
        assert_eq!(
            project.imported("import os\n\nBask|", "Basket", "from shop.cart"),
            "import os\n\nfrom shop.cart import Basket\n\nBask"
        );
        assert_eq!(
            project.imported(
                "from shop.cart import total\n\nFast|",
                "FastAPI",
                "from fastapi"
            ),
            "from fastapi import FastAPI\n\nfrom shop.cart import total\n\nFast"
        );
        assert_eq!(
            project.imported("np|", "np", "import numpy as np"),
            "import numpy as np\n\nnp"
        );
        let (_, items) = project.complete("Bask|");
        assert!(items.iter().all(|item| item.label != "BasketTest"));
    }

    #[test]
    fn an_import_joins_the_one_that_is_there() {
        let project = Project::new(&[]);
        assert_eq!(
            project.imported(
                "from collections import OrderedDict, deque\n\nCount|",
                "Counter",
                "from collections"
            ),
            "from collections import Counter, OrderedDict, deque\n\nCount"
        );
        assert_eq!(
            project.imported(
                "from typing import (\n    Any,\n    cast,\n)\n\noverl|",
                "overload",
                "from typing"
            ),
            "from typing import (\n    Any,\n    cast,\n    overload,\n)\n\noverl"
        );
    }

    #[test]
    fn the_first_import_goes_below_what_heads_the_file() {
        let project = Project::new(&[]);
        assert_eq!(
            project.imported(
                "#!/usr/bin/env python3\n# A script.\n\nPath|",
                "Path",
                "from pathlib"
            ),
            "#!/usr/bin/env python3\n# A script.\n\nfrom pathlib import Path\n\nPath"
        );
        assert_eq!(
            project.imported("\"\"\"What it does.\"\"\"\n\nPath|", "Path", "from pathlib"),
            "\"\"\"What it does.\"\"\"\n\nfrom pathlib import Path\n\nPath"
        );
        assert_eq!(
            project.imported(
                "from __future__ import annotations\n\nPath|",
                "Path",
                "from pathlib"
            ),
            "from __future__ import annotations\n\nfrom pathlib import Path\n\nPath"
        );
    }

    #[test]
    fn undefined_names_can_be_imported() {
        let project = Project::new(&[("cart.py", "class Basket: ...\n")]);
        let path = project.dir.path().join("main.py");
        let text = "print(Basket())\n";
        let source = Source {
            path: &path,
            text,
            language: Language::Python,
            root: Some(project.dir.path()),
        };
        let actions = crate::code_actions(
            &source,
            quark_protocol::Range::on_line(0, 7, 7),
            &Options::default(),
            &project.index,
        );
        let fix = actions
            .iter()
            .find(|action| action.title == "Add `from cart import Basket`")
            .unwrap_or_else(|| panic!("{actions:?}"));
        assert!(fix.preferred);
        let edits = &fix.edit.as_ref().unwrap().files[0].edits;
        assert_eq!(
            apply(text, edits),
            "from cart import Basket\n\nprint(Basket())\n"
        );
    }
}
