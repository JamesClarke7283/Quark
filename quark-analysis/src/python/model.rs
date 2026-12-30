// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! What a Python module defines: the summary every cross-file feature works
//! from.
//!
//! A [`Module`] lists the names bound at the top level of one file together
//! with enough about each — signature, annotation, docstring, class members —
//! to complete, hover and navigate without keeping the syntax tree around.
//! Annotations and simple values are kept as source text and evaluated lazily
//! by the inference engine in the context of the defining module.

use std::{collections::HashMap, path::PathBuf, sync::Arc};

use quark_protocol::{Range, lang::SymbolKind};
use ruff_python_ast::visitor::{self, Visitor};
use ruff_python_ast::{
    self as ast, Expr, ModModule, Parameters, PySourceType, Stmt, StmtClassDef, StmtFunctionDef,
};
use ruff_python_parser::parse_unchecked_source;
use ruff_text_size::Ranged;

use super::scope::Part;
use crate::util::{Doc, clean_doc};

/// Longest expression kept verbatim for lazy evaluation.
const MAX_VALUE_LEN: usize = 320;
/// The same for the list of values a `Literal` alias stands for.
const MAX_LITERAL_LEN: usize = 4000;
/// How much of an unannotated function is kept for finding out what it
/// returns: expressions it returns, and variables those are made of.
const MAX_RETURNED: usize = 6;
const MAX_LOCALS: usize = 12;
/// Longest default value shown in a signature.
const MAX_DEFAULT_LEN: usize = 40;

/// Where a module's source lives.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) enum Origin {
    /// A file on disk, or the editor buffer open for it.
    File(PathBuf),
    /// A typeshed stub bundled with Quark, by its path inside the archive
    /// (`stdlib/os/__init__.pyi`).
    Bundled(String),
    /// A namespace package: one or more directories without `__init__.py`.
    Namespace(Vec<PathBuf>),
}

impl Origin {
    /// Whether the source is a type stub.
    pub fn is_stub(&self) -> bool {
        match self {
            Origin::File(path) => path.extension().is_some_and(|e| e == "pyi"),
            Origin::Bundled(_) => true,
            Origin::Namespace(_) => false,
        }
    }

    /// Whether the source is the `__init__` file of a package.
    pub fn is_package_init(&self) -> bool {
        match self {
            Origin::File(path) => path.file_stem().is_some_and(|stem| stem == "__init__"),
            Origin::Bundled(path) => path.ends_with("/__init__.pyi"),
            Origin::Namespace(_) => true,
        }
    }
}

/// The target of an import statement.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ImportRef {
    /// Dotted module name; empty for `from . import x`.
    pub module: String,
    /// Number of leading dots of a relative import.
    pub level: u32,
    /// The imported member for `from module import name`; `None` when the
    /// module itself is bound.
    pub name: Option<String>,
    /// Whether the importing module re-exports the name.
    pub reexport: bool,
}

/// How a parameter can be passed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ParamKind {
    PositionalOnly,
    Positional,
    VarArgs,
    KeywordOnly,
    KwArgs,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Param {
    pub name: String,
    pub annotation: Option<String>,
    pub default: Option<String>,
    pub kind: ParamKind,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct Signature {
    pub params: Vec<Param>,
    pub returns: Option<String>,
}

impl Signature {
    /// `(a, b: int = 0, *args, key=None) -> str`, and the `char` range of
    /// each listed parameter inside that label. `skip_first` leaves out the
    /// receiver of a bound method.
    pub fn label(&self, skip_first: bool) -> (String, Vec<(String, u32, u32)>) {
        let mut out = String::from("(");
        let mut ranges = Vec::new();
        let mut chars = 1u32;
        let mut first = true;
        let mut push = |out: &mut String, text: &str, name: Option<&str>| {
            if !first {
                out.push_str(", ");
                chars += 2;
            }
            first = false;
            let len = text.chars().count() as u32;
            if let Some(name) = name {
                ranges.push((name.to_string(), chars, chars + len));
            }
            out.push_str(text);
            chars += len;
        };
        let params: Vec<&Param> = self
            .params
            .iter()
            .skip(usize::from(
                skip_first
                    && self.params.first().is_some_and(|p| {
                        matches!(p.kind, ParamKind::Positional | ParamKind::PositionalOnly)
                    }),
            ))
            .collect();
        let mut previous: Option<ParamKind> = None;
        let mut star_seen = false;
        for param in &params {
            if previous == Some(ParamKind::PositionalOnly)
                && param.kind != ParamKind::PositionalOnly
            {
                push(&mut out, "/", None);
            }
            if param.kind == ParamKind::KeywordOnly && !star_seen {
                push(&mut out, "*", None);
                star_seen = true;
            }
            if param.kind == ParamKind::VarArgs {
                star_seen = true;
            }
            let mut text = match param.kind {
                ParamKind::VarArgs => format!("*{}", param.name),
                ParamKind::KwArgs => format!("**{}", param.name),
                _ => param.name.clone(),
            };
            match (&param.annotation, &param.default) {
                (Some(annotation), Some(default)) => {
                    text.push_str(&format!(": {annotation} = {default}"));
                }
                (Some(annotation), None) => text.push_str(&format!(": {annotation}")),
                (None, Some(default)) => text.push_str(&format!("={default}")),
                (None, None) => {}
            }
            push(&mut out, &text, Some(&param.name));
            previous = Some(param.kind);
        }
        if previous == Some(ParamKind::PositionalOnly) {
            push(&mut out, "/", None);
        }
        out.push(')');
        if let Some(returns) = &self.returns {
            out.push_str(" -> ");
            out.push_str(returns);
        }
        (out, ranges)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct FunctionInfo {
    /// One signature, or several for `@overload`ed functions.
    pub signatures: Vec<Signature>,
    pub is_async: bool,
    /// Dotted names of the decorators (`property`, `functools.wraps`).
    pub decorators: Vec<String>,
    /// Whether calling it gives a generator.
    pub is_generator: bool,
    /// For a function that does not say what it returns: what can be read
    /// from its body and its documentation.
    pub body: Option<Box<Body>>,
}

/// How a local variable of a function gets its value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Local {
    /// `name: annotation = …`
    Annotated(String),
    /// `name = value`
    Value(String),
    /// `with value as name`
    Entered(String),
    /// `for name in value`
    Item(String),
}

/// What an unannotated function has to say about its result.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct Body {
    /// The expressions it returns; for a context manager made of a
    /// generator, those it yields.
    pub returned: Vec<String>,
    /// The variables these are made of, in the order they are assigned.
    pub locals: Vec<(String, Local, Part)>,
    /// The type its documentation names.
    pub documented: Option<String>,
}

impl FunctionInfo {
    fn has_decorator(&self, names: &[&str]) -> bool {
        self.decorators.iter().any(|d| {
            let last = d.rsplit('.').next().unwrap_or(d);
            names.contains(&last)
        })
    }

    /// Accessed like an attribute.
    pub fn is_property(&self) -> bool {
        self.has_decorator(&["property", "cached_property", "abstractproperty"])
            || self.decorators.iter().any(|d| {
                d.ends_with(".setter") || d.ends_with(".getter") || d.ends_with(".deleter")
            })
    }

    pub fn is_static(&self) -> bool {
        self.has_decorator(&["staticmethod"])
    }

    pub fn is_classmethod(&self) -> bool {
        self.has_decorator(&["classmethod"])
    }

    /// Made a context manager by `contextlib`.
    pub fn is_context_manager(&self) -> bool {
        self.has_decorator(&["contextmanager", "asynccontextmanager"])
    }

    pub fn is_overload(&self) -> bool {
        self.has_decorator(&["overload"])
    }

    /// The first signature, which is what a single-line summary shows.
    pub fn signature(&self) -> Option<&Signature> {
        self.signatures.first()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct ClassInfo {
    /// Source of each base class expression (`Base`, `abc.ABC`, `Generic[T]`).
    pub bases: Vec<String>,
    /// Dotted names of the decorators (`dataclass`).
    pub decorators: Vec<String>,
    /// Names of PEP 695 type parameters, in order.
    pub type_params: Vec<String>,
    pub members: Vec<Arc<Symbol>>,
    index: HashMap<String, usize>,
}

impl ClassInfo {
    pub fn member(&self, name: &str) -> Option<&Arc<Symbol>> {
        self.index.get(name).map(|&i| &self.members[i])
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct VariableInfo {
    /// Source of the annotation, when there is one.
    pub annotation: Option<String>,
    /// Source of the assigned expression, when it is short.
    pub value: Option<String>,
    /// Assigned through `self` inside a method rather than in the class body.
    pub is_instance: bool,
    /// Declared with a `type X = …` statement.
    pub is_type_alias: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Detail {
    Class(ClassInfo),
    Function(FunctionInfo),
    Variable(VariableInfo),
    Import(ImportRef),
}

/// One name bound at the top level of a module or in a class body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Symbol {
    pub name: String,
    pub detail: Detail,
    pub doc: Option<String>,
    /// The whole definition.
    pub range: Range,
    /// Just the name.
    pub selection: Range,
}

impl Symbol {
    /// The kind to show for this symbol; `member` when it belongs to a class.
    pub fn kind(&self, member: bool) -> SymbolKind {
        match &self.detail {
            Detail::Class(_) => SymbolKind::Class,
            Detail::Function(function) => {
                if !member {
                    SymbolKind::Function
                } else if function.is_property() {
                    SymbolKind::Property
                } else if self.name == "__init__" || self.name == "__new__" {
                    SymbolKind::Constructor
                } else {
                    SymbolKind::Method
                }
            }
            Detail::Variable(variable) => {
                if variable.is_type_alias {
                    SymbolKind::Class
                } else if is_constant_name(&self.name) {
                    SymbolKind::Constant
                } else if member {
                    SymbolKind::Field
                } else {
                    SymbolKind::Variable
                }
            }
            Detail::Import(import) => {
                if import.name.is_some() {
                    SymbolKind::Reference
                } else {
                    SymbolKind::Module
                }
            }
        }
    }

    pub fn as_class(&self) -> Option<&ClassInfo> {
        match &self.detail {
            Detail::Class(class) => Some(class),
            _ => None,
        }
    }

    pub fn as_function(&self) -> Option<&FunctionInfo> {
        match &self.detail {
            Detail::Function(function) => Some(function),
            _ => None,
        }
    }

    /// Whether the name is private by convention.
    pub fn is_private(&self) -> bool {
        self.name.starts_with('_')
    }
}

/// `ALL_CAPS` names are constants by convention.
pub(crate) fn is_constant_name(name: &str) -> bool {
    let mut letters = name.chars().filter(|c| c.is_alphabetic()).peekable();
    letters.peek().is_some() && letters.all(char::is_uppercase)
}

/// Everything a module binds at its top level.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Module {
    /// Dotted name when known (`os.path`), otherwise the file stem.
    pub name: String,
    pub origin: Origin,
    pub is_stub: bool,
    pub doc: Option<String>,
    pub symbols: Vec<Arc<Symbol>>,
    index: HashMap<String, usize>,
    /// The names listed in `__all__`, when the module declares it.
    pub all: Option<Vec<String>>,
    /// The modules of `from … import *` statements.
    pub star_imports: Vec<ImportRef>,
}

impl Module {
    /// An empty module, for namespace packages and unreadable files.
    pub fn empty(name: &str, origin: Origin) -> Self {
        Self {
            name: name.to_string(),
            is_stub: origin.is_stub(),
            origin,
            doc: None,
            symbols: Vec::new(),
            index: HashMap::new(),
            all: None,
            star_imports: Vec::new(),
        }
    }

    pub fn get(&self, name: &str) -> Option<&Arc<Symbol>> {
        self.index.get(name).map(|&i| &self.symbols[i])
    }

    /// Whether `symbol` is part of the module's public interface: what
    /// `module.` and `from module import` should offer.
    pub fn exports(&self, symbol: &Symbol) -> bool {
        if let Some(all) = &self.all
            && all.iter().any(|name| name == &symbol.name)
        {
            return true;
        }
        match &symbol.detail {
            Detail::Import(import) => import.reexport,
            _ => {
                !symbol.is_private()
                    || (symbol.name.starts_with("__") && symbol.name.ends_with("__"))
            }
        }
    }
}

impl Module {
    /// Take over the documentation of `source`, the module this one is a
    /// stub of: stubs rarely carry any.
    pub fn document_from(&mut self, source: &Module) {
        if self.doc.is_none() {
            self.doc = source.doc.clone();
        }
        document(&mut self.symbols, &|name| source.get(name));
    }
}

/// Give the `symbols` without documentation that of their namesakes.
fn document<'s>(symbols: &mut [Arc<Symbol>], of: &dyn Fn(&str) -> Option<&'s Arc<Symbol>>) {
    for symbol in symbols {
        let Some(source) = of(&symbol.name) else {
            continue;
        };
        let members = symbol.as_class().is_some() && source.as_class().is_some();
        if (symbol.doc.is_some() || source.doc.is_none()) && !members {
            continue;
        }
        let symbol = Arc::make_mut(symbol);
        if symbol.doc.is_none() {
            symbol.doc = source.doc.clone();
        }
        if let (Detail::Class(class), Some(other)) = (&mut symbol.detail, source.as_class()) {
            document(&mut class.members, &|name| other.member(name));
        }
    }
}

/// Parse `text` and summarise it.
pub(crate) fn summarise(text: &str, name: &str, origin: Origin) -> Module {
    let source_type = if origin.is_stub() {
        PySourceType::Stub
    } else {
        PySourceType::Python
    };
    let parsed = parse_unchecked_source(text, source_type);
    summarise_ast(parsed.syntax(), text, name, origin)
}

/// Summarise an already parsed module.
pub(crate) fn summarise_ast(module: &ModModule, text: &str, name: &str, origin: Origin) -> Module {
    let builder = Builder {
        doc: Doc::new(text),
        is_stub: origin.is_stub(),
        is_init: origin.is_package_init(),
    };
    let mut scope = ScopeOut::default();
    builder.collect(&module.body, &mut scope);
    // `__all__` decides which imports are re-exported.
    if let Some(all) = &scope.all {
        for symbol in &mut scope.symbols {
            if let Detail::Import(import) = &symbol.detail
                && !import.reexport
                && all.iter().any(|n| n == &symbol.name)
                && let Some(symbol) = Arc::get_mut(symbol)
                && let Detail::Import(import) = &mut symbol.detail
            {
                import.reexport = true;
            }
        }
    }
    Module {
        name: name.to_string(),
        is_stub: builder.is_stub,
        origin,
        doc: docstring(&module.body),
        symbols: scope.symbols,
        index: scope.index,
        all: scope.all,
        star_imports: scope.star_imports,
    }
}

/// The docstring that starts `body`.
pub(crate) fn docstring(body: &[Stmt]) -> Option<String> {
    let Stmt::Expr(first) = body.first()? else {
        return None;
    };
    let Expr::StringLiteral(literal) = first.value.as_ref() else {
        return None;
    };
    let doc = clean_doc(literal.value.to_str());
    (!doc.is_empty()).then_some(doc)
}

/// The dotted name of `expr` (`a.b.c`), when it is one.
pub(crate) fn dotted_name(expr: &Expr) -> Option<String> {
    match expr {
        Expr::Name(name) => Some(name.id.to_string()),
        Expr::Attribute(attribute) => {
            let mut base = dotted_name(&attribute.value)?;
            base.push('.');
            base.push_str(attribute.attr.as_str());
            Some(base)
        }
        _ => None,
    }
}

/// Source text on one line with single spaces.
pub(crate) fn compact(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[derive(Default)]
struct ScopeOut {
    symbols: Vec<Arc<Symbol>>,
    index: HashMap<String, usize>,
    all: Option<Vec<String>>,
    star_imports: Vec<ImportRef>,
}

impl ScopeOut {
    /// Add `symbol`, deciding what happens when the name is already bound:
    /// overloads accumulate, a real definition beats a plain variable, and
    /// otherwise the first binding wins (in stubs that is the branch for the
    /// newest Python version).
    fn insert(&mut self, symbol: Symbol) {
        let Some(&at) = self.index.get(&symbol.name) else {
            self.index.insert(symbol.name.clone(), self.symbols.len());
            self.symbols.push(Arc::new(symbol));
            return;
        };
        let existing = &self.symbols[at];
        match (&existing.detail, &symbol.detail) {
            (Detail::Function(old), Detail::Function(new))
                if old.is_overload() && !old.is_property() =>
            {
                if new.is_overload() {
                    let mut merged = (**existing).clone();
                    if let Detail::Function(function) = &mut merged.detail {
                        function.signatures.extend(new.signatures.iter().cloned());
                    }
                    if merged.doc.is_none() {
                        merged.doc = symbol.doc.clone();
                    }
                    self.symbols[at] = Arc::new(merged);
                } else if existing.doc.is_none() && symbol.doc.is_some() {
                    // The implementation carries the documentation (what it
                    // returns, the overloads say).
                    let mut merged = (**existing).clone();
                    merged.doc = symbol.doc.clone();
                    merged.range = symbol.range;
                    merged.selection = symbol.selection;
                    self.symbols[at] = Arc::new(merged);
                }
            }
            (Detail::Variable(old), Detail::Variable(new)) => {
                if old.annotation.is_none()
                    && (new.annotation.is_some() || (old.value.is_none() && new.value.is_some()))
                {
                    self.symbols[at] = Arc::new(symbol);
                }
            }
            (Detail::Variable(_), _) => self.symbols[at] = Arc::new(symbol),
            _ => {}
        }
    }
}

struct Builder<'a> {
    doc: Doc<'a>,
    is_stub: bool,
    is_init: bool,
}

impl Builder<'_> {
    fn range(&self, node: &impl Ranged) -> Range {
        let range = node.range();
        self.doc
            .range(range.start().to_usize(), range.end().to_usize())
    }

    fn text(&self, node: &impl Ranged) -> &str {
        let range = node.range();
        self.doc
            .text
            .get(range.start().to_usize()..range.end().to_usize())
            .unwrap_or("")
    }

    /// Source of an expression kept for lazy evaluation, when short enough.
    fn value_text(&self, expr: &Expr) -> Option<String> {
        let text = self.text(expr);
        // The modes of `open` are an alias for a long `Literal`, which is
        // needed to tell its overloads apart.
        let limit = if text.starts_with("Literal[") {
            MAX_LITERAL_LEN
        } else {
            MAX_VALUE_LEN
        };
        // Layout does not count, but nothing huge is worth looking at.
        if text.is_empty() || text.len() > limit.saturating_mul(4) {
            return None;
        }
        let text = compact(text);
        (text.len() <= limit).then_some(text)
    }

    fn annotation_text(&self, expr: &Expr) -> Option<String> {
        let text = compact(self.text(expr));
        (!text.is_empty()).then_some(text)
    }

    fn collect(&self, body: &[Stmt], out: &mut ScopeOut) {
        for stmt in body {
            self.statement(stmt, out);
        }
    }

    fn statement(&self, stmt: &Stmt, out: &mut ScopeOut) {
        match stmt {
            Stmt::FunctionDef(function) => out.insert(self.function(function)),
            Stmt::ClassDef(class) => out.insert(self.class(class)),
            Stmt::Assign(assign) => {
                for target in &assign.targets {
                    if let Expr::Name(name) = target
                        && name.id.as_str() == "__all__"
                    {
                        out.all = Some(string_elements(&assign.value));
                    }
                    self.bind_target(target, Some(&assign.value), stmt, out);
                }
            }
            Stmt::AnnAssign(assign) => {
                if let Expr::Name(name) = assign.target.as_ref() {
                    if name.id.as_str() == "__all__"
                        && let Some(value) = &assign.value
                    {
                        out.all = Some(string_elements(value));
                    }
                    out.insert(Symbol {
                        name: name.id.to_string(),
                        detail: Detail::Variable(VariableInfo {
                            annotation: self.annotation_text(&assign.annotation),
                            value: assign.value.as_deref().and_then(|v| self.value_text(v)),
                            ..VariableInfo::default()
                        }),
                        doc: None,
                        range: self.range(stmt),
                        selection: self.range(name),
                    });
                }
            }
            Stmt::AugAssign(assign) => {
                if let Expr::Name(name) = assign.target.as_ref()
                    && name.id.as_str() == "__all__"
                {
                    out.all
                        .get_or_insert_with(Vec::new)
                        .extend(string_elements(&assign.value));
                }
            }
            Stmt::Expr(expr) => {
                // `__all__.extend([...])`, `__all__.append("x")`.
                if let Expr::Call(call) = expr.value.as_ref()
                    && let Expr::Attribute(attribute) = call.func.as_ref()
                    && let Expr::Name(name) = attribute.value.as_ref()
                    && name.id.as_str() == "__all__"
                    && let Some(argument) = call.arguments.args.first()
                {
                    let names = match attribute.attr.as_str() {
                        "extend" => string_elements(argument),
                        "append" | "remove" => match argument {
                            Expr::StringLiteral(s) => vec![s.value.to_str().to_string()],
                            _ => Vec::new(),
                        },
                        _ => Vec::new(),
                    };
                    let all = out.all.get_or_insert_with(Vec::new);
                    if attribute.attr.as_str() == "remove" {
                        all.retain(|n| !names.contains(n));
                    } else {
                        all.extend(names);
                    }
                }
            }
            Stmt::TypeAlias(alias) => {
                if let Expr::Name(name) = alias.name.as_ref() {
                    out.insert(Symbol {
                        name: name.id.to_string(),
                        detail: Detail::Variable(VariableInfo {
                            value: self.value_text(&alias.value),
                            is_type_alias: true,
                            ..VariableInfo::default()
                        }),
                        doc: None,
                        range: self.range(stmt),
                        selection: self.range(name),
                    });
                }
            }
            Stmt::Import(import) => {
                for alias in &import.names {
                    let full = alias.name.as_str();
                    if full.is_empty() {
                        continue;
                    }
                    let (name, module, selection) = match &alias.asname {
                        Some(asname) => (asname.to_string(), full.to_string(), self.range(asname)),
                        None => {
                            let top = full.split('.').next().unwrap_or(full);
                            (top.to_string(), top.to_string(), self.range(&alias.name))
                        }
                    };
                    let reexport = self.is_stub
                        && alias
                            .asname
                            .as_ref()
                            .is_some_and(|asname| asname.as_str() == full);
                    out.insert(Symbol {
                        name,
                        detail: Detail::Import(ImportRef {
                            module,
                            level: 0,
                            name: None,
                            reexport,
                        }),
                        doc: None,
                        range: self.range(stmt),
                        selection,
                    });
                }
            }
            Stmt::ImportFrom(import) => {
                let module = import
                    .module
                    .as_ref()
                    .map(|m| m.to_string())
                    .unwrap_or_default();
                for alias in &import.names {
                    let imported = alias.name.as_str();
                    if imported == "*" {
                        out.star_imports.push(ImportRef {
                            module: module.clone(),
                            level: import.level,
                            name: None,
                            reexport: true,
                        });
                        continue;
                    }
                    if imported.is_empty() {
                        continue;
                    }
                    let bound = alias.asname.as_ref().unwrap_or(&alias.name);
                    let reexport = if self.is_stub {
                        alias
                            .asname
                            .as_ref()
                            .is_some_and(|asname| asname.as_str() == imported)
                    } else {
                        import.level > 0 || self.is_init
                    };
                    out.insert(Symbol {
                        name: bound.to_string(),
                        detail: Detail::Import(ImportRef {
                            module: module.clone(),
                            level: import.level,
                            name: Some(imported.to_string()),
                            reexport,
                        }),
                        doc: None,
                        range: self.range(stmt),
                        selection: self.range(bound),
                    });
                }
            }
            // Definitions inside control flow still bind names of the scope:
            // version checks in stubs, optional imports, context managers.
            Stmt::If(branch) => {
                self.collect(&branch.body, out);
                for clause in &branch.elif_else_clauses {
                    self.collect(&clause.body, out);
                }
            }
            Stmt::Try(block) => {
                self.collect(&block.body, out);
                for handler in &block.handlers {
                    let ast::ExceptHandler::ExceptHandler(handler) = handler;
                    self.collect(&handler.body, out);
                }
                self.collect(&block.orelse, out);
                self.collect(&block.finalbody, out);
            }
            Stmt::With(with) => {
                for item in &with.items {
                    if let Some(target) = &item.optional_vars {
                        self.bind_target(target, None, stmt, out);
                    }
                }
                self.collect(&with.body, out);
            }
            Stmt::For(looped) => {
                self.bind_target(&looped.target, None, stmt, out);
                self.collect(&looped.body, out);
                self.collect(&looped.orelse, out);
            }
            Stmt::While(looped) => {
                self.collect(&looped.body, out);
                self.collect(&looped.orelse, out);
            }
            Stmt::Match(matched) => {
                for case in &matched.cases {
                    self.collect(&case.body, out);
                }
            }
            _ => {}
        }
    }

    /// Bind the names of an assignment target.
    fn bind_target(&self, target: &Expr, value: Option<&Expr>, stmt: &Stmt, out: &mut ScopeOut) {
        match target {
            Expr::Name(name) => {
                if name.id.is_empty() {
                    return;
                }
                out.insert(Symbol {
                    name: name.id.to_string(),
                    detail: Detail::Variable(VariableInfo {
                        value: value.and_then(|v| self.value_text(v)),
                        ..VariableInfo::default()
                    }),
                    doc: None,
                    range: self.range(stmt),
                    selection: self.range(name),
                });
            }
            Expr::Tuple(ast::ExprTuple { elts, .. }) | Expr::List(ast::ExprList { elts, .. }) => {
                // `a, b = 1, "x"` pairs up; anything else binds without a value.
                let values: Option<&[Expr]> = match value {
                    Some(Expr::Tuple(tuple)) if tuple.elts.len() == elts.len() => Some(&tuple.elts),
                    Some(Expr::List(list)) if list.elts.len() == elts.len() => Some(&list.elts),
                    _ => None,
                };
                for (i, element) in elts.iter().enumerate() {
                    let value = values.and_then(|v| v.get(i));
                    self.bind_target(element, value, stmt, out);
                }
            }
            Expr::Starred(starred) => self.bind_target(&starred.value, None, stmt, out),
            _ => {}
        }
    }

    /// The summary of a function definition.
    pub fn function(&self, function: &StmtFunctionDef) -> Symbol {
        let doc = docstring(&function.body);
        let mut info = FunctionInfo {
            signatures: vec![self.signature(&function.parameters, function.returns.as_deref())],
            is_async: function.is_async,
            decorators: function
                .decorator_list
                .iter()
                .filter_map(|d| decorator_name(&d.expression))
                .collect(),
            is_generator: false,
            body: None,
        };
        if !self.is_stub {
            let mut reader = BodyReader::default();
            reader.visit_body(&function.body);
            info.is_generator = reader.is_generator;
            if function.returns.is_none() {
                let body = self.body(&reader, info.is_context_manager(), doc.as_deref());
                info.body = (body != Body::default()).then(|| Box::new(body));
            }
        }
        Symbol {
            name: function.name.to_string(),
            detail: Detail::Function(info),
            doc,
            range: self.range(function),
            selection: self.range(&function.name),
        }
    }

    /// What is kept of a function's body: the returned expressions, and the
    /// variables they need.
    fn body(&self, reader: &BodyReader<'_>, yields: bool, doc: Option<&str>) -> Body {
        let results = if yields {
            &reader.yielded
        } else if reader.is_generator {
            // What it returns is not what a call gives.
            return Body::default();
        } else {
            &reader.returned
        };
        let mut wanted: Vec<&str> = Vec::new();
        let mut returned: Vec<String> = Vec::new();
        for expr in results {
            if returned.len() >= MAX_RETURNED {
                break;
            }
            if expr.is_none_literal_expr() {
                continue;
            }
            if let Some(text) = self.value_text(expr)
                && !returned.contains(&text)
            {
                returned.push(text);
                names_in(expr, &mut wanted);
            }
        }
        // Later assignments can need variables assigned earlier.
        let mut locals: Vec<(String, Local, Part)> = Vec::new();
        for (name, how, expr, part) in reader.assigned.iter().rev() {
            if locals.len() >= MAX_LOCALS || !wanted.contains(name) {
                continue;
            }
            let text = match how {
                How::Annotated => self.annotation_text(expr),
                _ => self.value_text(expr),
            };
            let Some(text) = text else { continue };
            locals.push((
                (*name).to_owned(),
                match how {
                    How::Annotated => Local::Annotated(text),
                    How::Value => Local::Value(text),
                    How::Entered => Local::Entered(text),
                    How::Item => Local::Item(text),
                },
                *part,
            ));
            names_in(expr, &mut wanted);
        }
        locals.reverse();
        Body {
            returned,
            locals,
            documented: doc.and_then(documented_type),
        }
    }

    fn param(&self, p: &ast::ParameterWithDefault, kind: ParamKind) -> Param {
        Param {
            name: p.parameter.name.to_string(),
            annotation: p
                .parameter
                .annotation
                .as_deref()
                .and_then(|a| self.annotation_text(a)),
            default: p.default.as_deref().map(|d| {
                let text = compact(self.text(d));
                if text.chars().count() > MAX_DEFAULT_LEN {
                    "...".to_string()
                } else {
                    text
                }
            }),
            kind,
        }
    }

    fn variadic(&self, p: &ast::Parameter, kind: ParamKind) -> Param {
        Param {
            name: p.name.to_string(),
            annotation: p
                .annotation
                .as_deref()
                .and_then(|a| self.annotation_text(a)),
            default: None,
            kind,
        }
    }

    fn signature(&self, parameters: &Parameters, returns: Option<&Expr>) -> Signature {
        let mut params = Vec::new();
        for p in &parameters.posonlyargs {
            params.push(self.param(p, ParamKind::PositionalOnly));
        }
        for p in &parameters.args {
            params.push(self.param(p, ParamKind::Positional));
        }
        if let Some(vararg) = &parameters.vararg {
            params.push(self.variadic(vararg, ParamKind::VarArgs));
        }
        for p in &parameters.kwonlyargs {
            params.push(self.param(p, ParamKind::KeywordOnly));
        }
        if let Some(kwarg) = &parameters.kwarg {
            params.push(self.variadic(kwarg, ParamKind::KwArgs));
        }
        Signature {
            params,
            returns: returns.and_then(|r| self.annotation_text(r)),
        }
    }

    /// The summary of a class definition, members included.
    pub fn class(&self, class: &StmtClassDef) -> Symbol {
        let mut body = ScopeOut::default();
        self.collect(&class.body, &mut body);
        // Attributes assigned through the receiver, `__init__` first.
        let mut methods: Vec<&StmtFunctionDef> = Vec::new();
        collect_methods(&class.body, &mut methods);
        methods.sort_by_key(|m| m.name.as_str() != "__init__");
        for method in methods {
            self.instance_attributes(method, &mut body);
        }
        let bases = class
            .arguments
            .as_deref()
            .map(|arguments| {
                arguments
                    .args
                    .iter()
                    .filter(|base| !matches!(base, Expr::Starred(_)))
                    .map(|base| compact(self.text(base)))
                    .filter(|base| !base.is_empty())
                    .collect()
            })
            .unwrap_or_default();
        let type_params = class
            .type_params
            .as_deref()
            .map(|params| {
                params
                    .type_params
                    .iter()
                    .map(|p| p.name().to_string())
                    .collect()
            })
            .unwrap_or_default();
        Symbol {
            name: class.name.to_string(),
            detail: Detail::Class(ClassInfo {
                bases,
                decorators: class
                    .decorator_list
                    .iter()
                    .filter_map(|d| decorator_name(&d.expression))
                    .collect(),
                type_params,
                members: body.symbols,
                index: body.index,
            }),
            doc: docstring(&class.body),
            range: self.range(class),
            selection: self.range(&class.name),
        }
    }

    /// Record `self.x = …` assignments of `method` as members.
    fn instance_attributes(&self, method: &StmtFunctionDef, out: &mut ScopeOut) {
        let decorated = |name: &str| {
            method
                .decorator_list
                .iter()
                .filter_map(|d| decorator_name(&d.expression))
                .any(|d| d.rsplit('.').next() == Some(name))
        };
        if decorated("staticmethod") || decorated("classmethod") {
            return;
        }
        let Some(receiver) = method
            .parameters
            .posonlyargs
            .first()
            .or_else(|| method.parameters.args.first())
        else {
            return;
        };
        let receiver = receiver.parameter.name.as_str();
        let mut found = Vec::new();
        receiver_assignments(&method.body, receiver, &mut found);
        for (attribute, annotation, value, stmt) in found {
            if out.index.contains_key(attribute.attr.as_str()) || attribute.attr.is_empty() {
                continue;
            }
            // `self.x = x` takes the annotation of the parameter `x`.
            let from_parameter = match value {
                Some(Expr::Name(name)) => method
                    .parameters
                    .iter_non_variadic_params()
                    .find(|p| p.parameter.name.as_str() == name.id.as_str())
                    .and_then(|p| p.parameter.annotation.as_deref())
                    .and_then(|a| self.annotation_text(a)),
                _ => None,
            };
            let is_parameter = matches!(value, Some(Expr::Name(name)) if method
                .parameters
                .iter_non_variadic_params()
                .any(|p| p.parameter.name.as_str() == name.id.as_str()));
            out.insert(Symbol {
                name: attribute.attr.to_string(),
                detail: Detail::Variable(VariableInfo {
                    annotation: annotation
                        .and_then(|a| self.annotation_text(a))
                        .or(from_parameter),
                    // A parameter's name means nothing outside the method.
                    value: if is_parameter {
                        None
                    } else {
                        value.and_then(|v| self.value_text(v))
                    },
                    is_instance: true,
                    is_type_alias: false,
                }),
                doc: None,
                range: self.range(stmt),
                selection: self.range(&attribute.attr),
            });
        }
    }
}

/// Summarise a function definition of the document `doc`.
pub(crate) fn function_symbol(function: &StmtFunctionDef, doc: &Doc<'_>, is_stub: bool) -> Symbol {
    Builder {
        doc: doc.clone(),
        is_stub,
        is_init: false,
    }
    .function(function)
}

/// Summarise a class definition of the document `doc`.
pub(crate) fn class_symbol(class: &StmtClassDef, doc: &Doc<'_>, is_stub: bool) -> Symbol {
    Builder {
        doc: doc.clone(),
        is_stub,
        is_init: false,
    }
    .class(class)
}

/// The methods defined directly in a class body, including those inside
/// `if` blocks.
fn collect_methods<'a>(body: &'a [Stmt], out: &mut Vec<&'a StmtFunctionDef>) {
    for stmt in body {
        match stmt {
            Stmt::FunctionDef(function) => out.push(function),
            Stmt::If(branch) => {
                collect_methods(&branch.body, out);
                for clause in &branch.elif_else_clauses {
                    collect_methods(&clause.body, out);
                }
            }
            _ => {}
        }
    }
}

type ReceiverAssignment<'a> = (
    &'a ast::ExprAttribute,
    Option<&'a Expr>,
    Option<&'a Expr>,
    &'a Stmt,
);

/// Assignments to `receiver.<name>` in `body`, not descending into nested
/// functions and classes.
fn receiver_assignments<'a>(
    body: &'a [Stmt],
    receiver: &str,
    out: &mut Vec<ReceiverAssignment<'a>>,
) {
    let on_receiver = |target: &'a Expr| -> Option<&'a ast::ExprAttribute> {
        let Expr::Attribute(attribute) = target else {
            return None;
        };
        match attribute.value.as_ref() {
            Expr::Name(name) if name.id.as_str() == receiver => Some(attribute),
            _ => None,
        }
    };
    for stmt in body {
        match stmt {
            Stmt::Assign(assign) => {
                for target in &assign.targets {
                    match target {
                        Expr::Tuple(ast::ExprTuple { elts, .. })
                        | Expr::List(ast::ExprList { elts, .. }) => {
                            for element in elts {
                                if let Some(attribute) = on_receiver(element) {
                                    out.push((attribute, None, None, stmt));
                                }
                            }
                        }
                        _ => {
                            if let Some(attribute) = on_receiver(target) {
                                out.push((attribute, None, Some(&assign.value), stmt));
                            }
                        }
                    }
                }
            }
            Stmt::AnnAssign(assign) => {
                if let Some(attribute) = on_receiver(&assign.target) {
                    out.push((
                        attribute,
                        Some(&assign.annotation),
                        assign.value.as_deref(),
                        stmt,
                    ));
                }
            }
            Stmt::AugAssign(assign) => {
                if let Some(attribute) = on_receiver(&assign.target) {
                    out.push((attribute, None, None, stmt));
                }
            }
            Stmt::If(branch) => {
                receiver_assignments(&branch.body, receiver, out);
                for clause in &branch.elif_else_clauses {
                    receiver_assignments(&clause.body, receiver, out);
                }
            }
            Stmt::For(looped) => {
                receiver_assignments(&looped.body, receiver, out);
                receiver_assignments(&looped.orelse, receiver, out);
            }
            Stmt::While(looped) => {
                receiver_assignments(&looped.body, receiver, out);
                receiver_assignments(&looped.orelse, receiver, out);
            }
            Stmt::With(with) => {
                for item in &with.items {
                    if let Some(target) = item.optional_vars.as_deref()
                        && let Some(attribute) = on_receiver(target)
                    {
                        out.push((attribute, None, None, stmt));
                    }
                }
                receiver_assignments(&with.body, receiver, out);
            }
            Stmt::Try(block) => {
                receiver_assignments(&block.body, receiver, out);
                for handler in &block.handlers {
                    let ast::ExceptHandler::ExceptHandler(handler) = handler;
                    receiver_assignments(&handler.body, receiver, out);
                }
                receiver_assignments(&block.orelse, receiver, out);
                receiver_assignments(&block.finalbody, receiver, out);
            }
            Stmt::Match(matched) => {
                for case in &matched.cases {
                    receiver_assignments(&case.body, receiver, out);
                }
            }
            _ => {}
        }
    }
}

/// How a variable is assigned; see [`Local`].
#[derive(Debug, Clone, Copy)]
enum How {
    Annotated,
    Value,
    Entered,
    Item,
}

/// Reads what a function returns, yields and assigns, leaving out the
/// functions and classes inside it.
#[derive(Default)]
struct BodyReader<'a> {
    returned: Vec<&'a Expr>,
    yielded: Vec<&'a Expr>,
    assigned: Vec<(&'a str, How, &'a Expr, Part)>,
    is_generator: bool,
}

impl<'a> Visitor<'a> for BodyReader<'a> {
    fn visit_stmt(&mut self, stmt: &'a Stmt) {
        let mut assign = |target: &'a Expr, how: How, value: &'a Expr| {
            match (target, value) {
                (Expr::Name(name), _) => {
                    self.assigned
                        .push((name.id.as_str(), how, value, Part::Whole));
                }
                // `a, b = x, y`
                (Expr::Tuple(names), Expr::Tuple(values))
                    if matches!(how, How::Value) && names.elts.len() == values.elts.len() =>
                {
                    for (name, value) in names.elts.iter().zip(&values.elts) {
                        if let Expr::Name(name) = name {
                            self.assigned
                                .push((name.id.as_str(), how, value, Part::Whole));
                        }
                    }
                }
                (Expr::Tuple(names), _) => {
                    let names = names.elts.iter().take_while(|name| !name.is_starred_expr());
                    for (index, name) in names.enumerate() {
                        if let Expr::Name(name) = name {
                            self.assigned
                                .push((name.id.as_str(), how, value, Part::Item(index)));
                        }
                    }
                }
                _ => {}
            }
        };
        match stmt {
            Stmt::FunctionDef(_) | Stmt::ClassDef(_) => return,
            Stmt::Return(returned) => self.returned.extend(returned.value.as_deref()),
            Stmt::Assign(assignment) => {
                for target in &assignment.targets {
                    assign(target, How::Value, &assignment.value);
                }
            }
            Stmt::AnnAssign(assignment) => {
                assign(&assignment.target, How::Annotated, &assignment.annotation);
            }
            Stmt::With(with) => {
                for item in &with.items {
                    if let Some(target) = item.optional_vars.as_deref() {
                        assign(target, How::Entered, &item.context_expr);
                    }
                }
            }
            Stmt::For(looped) => assign(&looped.target, How::Item, &looped.iter),
            _ => {}
        }
        visitor::walk_stmt(self, stmt);
    }

    fn visit_expr(&mut self, expr: &'a Expr) {
        match expr {
            Expr::Lambda(_) => return,
            Expr::Yield(yielded) => {
                self.is_generator = true;
                self.yielded.extend(yielded.value.as_deref());
            }
            Expr::YieldFrom(_) => self.is_generator = true,
            _ => {}
        }
        visitor::walk_expr(self, expr);
    }
}

/// Add the names read in `expr` to `out`.
fn names_in<'a>(expr: &'a Expr, out: &mut Vec<&'a str>) {
    struct Names<'o, 'a>(&'o mut Vec<&'a str>);
    impl<'a> Visitor<'a> for Names<'_, 'a> {
        fn visit_expr(&mut self, expr: &'a Expr) {
            if let Expr::Name(name) = expr
                && !self.0.contains(&name.id.as_str())
            {
                self.0.push(name.id.as_str());
            }
            visitor::walk_expr(self, expr);
        }
    }
    Names(out).visit_expr(expr);
}

/// The type a docstring says is returned, in the notations of Sphinx
/// (`:rtype: Response`), Google (`Returns:` with `Response: …` below it) and
/// NumPy (`Returns` underlined, with `out : Response` or `Response` below).
/// Only what reads like a type is taken for one.
fn documented_type(doc: &str) -> Option<String> {
    let type_name = |text: &str| -> Option<String> {
        let text = text.trim().trim_end_matches('.');
        // `:class:`~pkg.Response``, `` `Response` ``
        let text = text
            .strip_prefix(":class:")
            .unwrap_or(text)
            .trim_matches('`')
            .trim_start_matches('~');
        let text = text.strip_suffix(" or None").unwrap_or(text);
        let name = text.split('[').next().unwrap_or(text);
        let dotted = !name.is_empty()
            && name.split('.').all(|part| {
                part.starts_with(|c: char| c.is_alphabetic() || c == '_')
                    && part.chars().all(|c| c.is_alphanumeric() || c == '_')
            });
        // Whatever follows has to be the arguments of a generic.
        (dotted && (name.len() == text.len() || text.ends_with(']'))).then(|| text.to_owned())
    };
    let lines: Vec<&str> = doc.lines().collect();
    for (at, line) in lines.iter().enumerate() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix(":rtype:") {
            return type_name(rest);
        }
        let below = |skip: usize| lines.get(at + skip).map(|line| line.trim());
        match trimmed {
            "Returns:" => return type_name(below(1)?.split_once(':')?.0),
            "Returns" if below(1)?.starts_with("---") => {
                let first = below(2)?;
                return match first.split_once(" : ") {
                    Some((_, named)) => type_name(named.split(',').next()?),
                    None => type_name(first),
                };
            }
            _ => {}
        }
    }
    None
}

/// The dotted name a decorator refers to, ignoring call arguments.
fn decorator_name(expr: &Expr) -> Option<String> {
    match expr {
        Expr::Call(call) => dotted_name(&call.func),
        other => dotted_name(other),
    }
}

/// The string elements of a list, tuple or set display; concatenations of
/// such displays are flattened.
fn string_elements(expr: &Expr) -> Vec<String> {
    match expr {
        Expr::List(ast::ExprList { elts, .. })
        | Expr::Tuple(ast::ExprTuple { elts, .. })
        | Expr::Set(ast::ExprSet { elts, .. }) => elts
            .iter()
            .filter_map(|e| match e {
                Expr::StringLiteral(s) => Some(s.value.to_str().to_string()),
                _ => None,
            })
            .collect(),
        Expr::BinOp(binary) => {
            let mut out = string_elements(&binary.left);
            out.extend(string_elements(&binary.right));
            out
        }
        _ => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use quark_protocol::Pos;

    fn module(text: &str) -> Module {
        summarise(text, "mod", Origin::File(PathBuf::from("/p/mod.py")))
    }

    #[test]
    fn summarises_definitions_with_signatures_and_docs() {
        let m = module(
            r#""""Module doc."""
import os.path
import numpy as np
from typing import Optional as Opt
from . import sibling

LIMIT: int = 10
name = "quark"
a, b = 1, "two"


def greet(who: str, /, greeting="hi", *rest, loud: bool = False, **extra) -> str:
    """Say hello.

    Twice.
    """
    return greeting


async def fetch(url):
    pass


class Base:
    """A base."""

    kind = "base"

    def __init__(self, size: int, label=None):
        self.size = size
        self.label = label
        self.items: list[str] = []
        self.cache = {}

    @property
    def area(self) -> int:
        return self.size

    @staticmethod
    def make() -> "Base":
        return Base(1)

    def grow(self):
        self.grown = True
"#,
        );
        assert_eq!(m.doc.as_deref(), Some("Module doc."));
        let names: Vec<_> = m.symbols.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(
            names,
            [
                "os", "np", "Opt", "sibling", "LIMIT", "name", "a", "b", "greet", "fetch", "Base"
            ]
        );
        let greet = m.get("greet").unwrap();
        let function = greet.as_function().unwrap();
        let (label, ranges) = function.signatures[0].label(false);
        assert_eq!(
            label,
            "(who: str, /, greeting=\"hi\", *rest, loud: bool = False, **extra) -> str"
        );
        let listed: Vec<_> = ranges.iter().map(|(n, ..)| n.as_str()).collect();
        assert_eq!(listed, ["who", "greeting", "rest", "loud", "extra"]);
        let (_, start, end) = &ranges[1];
        let chars: Vec<char> = label.chars().collect();
        let slice: String = chars[*start as usize..*end as usize].iter().collect();
        assert_eq!(slice, "greeting=\"hi\"");
        assert_eq!(greet.doc.as_deref(), Some("Say hello.\n\nTwice."));
        assert_eq!(greet.selection, Range::on_line(11, 4, 9));
        assert_eq!(greet.range.start, Pos::new(11, 0));
        assert!(m.get("fetch").unwrap().as_function().unwrap().is_async);

        assert_eq!(m.get("LIMIT").unwrap().kind(false), SymbolKind::Constant);
        match &m.get("b").unwrap().detail {
            Detail::Variable(v) => assert_eq!(v.value.as_deref(), Some("\"two\"")),
            other => panic!("{other:?}"),
        }
        match &m.get("np").unwrap().detail {
            Detail::Import(i) => {
                assert_eq!((i.module.as_str(), i.name.as_deref()), ("numpy", None));
                assert!(!i.reexport);
            }
            other => panic!("{other:?}"),
        }
        match &m.get("sibling").unwrap().detail {
            Detail::Import(i) => {
                assert_eq!((i.module.as_str(), i.level), ("", 1));
                assert_eq!(i.name.as_deref(), Some("sibling"));
                assert!(i.reexport);
            }
            other => panic!("{other:?}"),
        }

        let base = m.get("Base").unwrap();
        let class = base.as_class().unwrap();
        let members: Vec<_> = class.members.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(
            members,
            [
                "kind", "__init__", "area", "make", "grow", "size", "label", "items", "cache",
                "grown"
            ]
        );
        match &class.member("size").unwrap().detail {
            Detail::Variable(v) => {
                assert_eq!(v.annotation.as_deref(), Some("int"));
                assert!(v.is_instance && v.value.is_none());
            }
            other => panic!("{other:?}"),
        }
        match &class.member("cache").unwrap().detail {
            Detail::Variable(v) => assert_eq!(v.value.as_deref(), Some("{}")),
            other => panic!("{other:?}"),
        }
        assert_eq!(
            class.member("area").unwrap().kind(true),
            SymbolKind::Property
        );
        assert_eq!(
            class.member("__init__").unwrap().kind(true),
            SymbolKind::Constructor
        );
        assert_eq!(class.member("grow").unwrap().kind(true), SymbolKind::Method);
        assert_eq!(class.member("kind").unwrap().kind(true), SymbolKind::Field);
        let (label, _) = class
            .member("__init__")
            .unwrap()
            .as_function()
            .unwrap()
            .signatures[0]
            .label(true);
        assert_eq!(label, "(size: int, label=None)");
    }

    #[test]
    fn exports_follow_all_and_conventions() {
        let m = module(
            "import os\nfrom json import loads\n__all__ = ['loads', 'public']\n__all__ += ['extra']\n\ndef public(): ...\ndef _private(): ...\nextra = 1\nother = 2\n",
        );
        assert_eq!(
            m.all.as_deref(),
            Some(
                &[
                    "loads".to_string(),
                    "public".to_string(),
                    "extra".to_string()
                ][..]
            )
        );
        let exported = |name: &str| m.exports(m.get(name).unwrap());
        assert!(exported("loads"));
        assert!(exported("public"));
        assert!(exported("other"));
        assert!(!exported("os"));
        assert!(!exported("_private"));

        let stub = summarise(
            "import sys\nfrom typing import Any as Any, List\nfrom os import path as _path\nx: int\n",
            "s",
            Origin::Bundled("stdlib/s.pyi".into()),
        );
        assert!(stub.is_stub);
        assert!(stub.exports(stub.get("Any").unwrap()));
        assert!(!stub.exports(stub.get("List").unwrap()));
        assert!(!stub.exports(stub.get("sys").unwrap()));
        assert!(!stub.exports(stub.get("_path").unwrap()));
        assert!(stub.exports(stub.get("x").unwrap()));
    }

    #[test]
    fn overloads_accumulate_and_conditionals_bind() {
        let m = summarise(
            "import sys\nfrom typing import overload\n@overload\ndef f(x: int) -> int: ...\n@overload\ndef f(x: str) -> str: ...\nif sys.version_info >= (3, 12):\n    def g(a, b): ...\nelse:\n    def g(a): ...\ntry:\n    import fast\nexcept ImportError:\n    fast = None\nfrom os import *\n",
            "m",
            Origin::File(PathBuf::from("/p/m.pyi")),
        );
        let f = m.get("f").unwrap().as_function().unwrap();
        assert_eq!(f.signatures.len(), 2);
        assert_eq!(f.signatures[1].label(false).0, "(x: str) -> str");
        let g = m.get("g").unwrap().as_function().unwrap();
        assert_eq!(g.signatures[0].label(false).0, "(a, b)");
        assert!(matches!(m.get("fast").unwrap().detail, Detail::Import(_)));
        assert_eq!(m.star_imports.len(), 1);
        assert_eq!(m.star_imports[0].module, "os");
    }

    #[test]
    fn broken_source_still_summarises() {
        let m = module("class A:\n    def m(self, x\n        self.v = 1\n\ndef f(:\nx = \n");
        assert!(m.get("A").is_some());
        // Nothing here may panic; what is found depends on error recovery.
        let _ = m.get("f");
    }

    #[test]
    fn constant_names_are_recognised() {
        assert!(is_constant_name("MAX_SIZE"));
        assert!(is_constant_name("X1"));
        assert!(!is_constant_name("Max"));
        assert!(!is_constant_name("_"));
        assert!(!is_constant_name("__all__"));
    }
}
