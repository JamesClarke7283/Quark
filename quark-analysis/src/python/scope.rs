// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! Python's scoping rules over one syntax tree.
//!
//! Every name occurrence is recorded with the scope it appears in and is
//! resolved to the scope that owns the variable, following the language:
//! a name bound anywhere in a function is local to it, class bodies are not
//! visible from the functions inside them, comprehensions and lambdas have
//! scopes of their own, and `global` / `nonlocal` redirect bindings.
//!
//! The result answers "which names are visible here", "what binds this name"
//! and "where else is this variable used" — the basis of completion,
//! inference, references and rename.

use std::collections::{HashMap, HashSet};

use ruff_python_ast::{
    self as ast, Alias, Comprehension, ExceptHandler, Expr, ExprContext, ModModule, Parameter,
    Parameters, Pattern, Stmt, StmtClassDef, StmtFunctionDef, StmtImportFrom,
    visitor::{self, Visitor},
};
use ruff_text_size::{Ranged, TextRange, TextSize};

use super::model::ParamKind;
use crate::util::Doc;

/// What kind of syntax opened a scope.
#[derive(Debug, Clone, Copy)]
pub(crate) enum ScopeKind<'a> {
    Module,
    Function(&'a StmtFunctionDef),
    Lambda,
    Class(&'a StmtClassDef),
    Comprehension,
}

#[derive(Debug)]
pub(crate) struct Scope<'a> {
    pub kind: ScopeKind<'a>,
    pub parent: Option<usize>,
    /// The source the scope's syntax covers.
    pub range: TextRange,
    /// Bindings of the variables this scope owns, by name, in source order.
    pub names: HashMap<&'a str, Vec<usize>>,
    /// Names in order of first binding, for stable listings.
    pub order: Vec<&'a str>,
    globals: HashSet<&'a str>,
    nonlocals: HashSet<&'a str>,
}

/// The function a parameter belongs to.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Owner<'a> {
    Function(&'a StmtFunctionDef),
    Lambda,
}

/// What created a binding, with what is needed to infer its type.
/// Which part of a value a target takes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Part {
    /// All of it.
    Whole,
    /// The item at this place: `b` in `a, b = value`.
    Item(usize),
    /// Something further inside, or more than one item.
    Other,
}

impl Part {
    /// The part of the item at `index` of this part.
    pub fn item(self, index: usize) -> Self {
        match self {
            Self::Whole => Self::Item(index),
            _ => Self::Other,
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub(crate) enum BindingKind<'a> {
    Parameter {
        owner: Owner<'a>,
        parameter: &'a Parameter,
        default: Option<&'a Expr>,
        kind: ParamKind,
        /// Position among the positional parameters.
        index: usize,
    },
    /// An assignment; `value` is the expression assigned to exactly this
    /// name, when there is one.
    Variable {
        value: Option<&'a Expr>,
        annotation: Option<&'a Expr>,
    },
    /// One of several names a value is unpacked into: `a, b = value`.
    Unpacked {
        value: &'a Expr,
        part: Part,
    },
    /// The target of a `for` loop or comprehension.
    Loop {
        iter: &'a Expr,
        part: Part,
    },
    /// `with context as name`.
    With {
        context: &'a Expr,
        part: Part,
    },
    /// `except type_ as name`.
    Except {
        type_: Option<&'a Expr>,
    },
    /// `import a.b` or `import a.b as name`.
    Import {
        alias: &'a Alias,
    },
    /// `from module import name`.
    ImportFrom {
        import: &'a StmtImportFrom,
        alias: &'a Alias,
    },
    Function(&'a StmtFunctionDef),
    Class(&'a StmtClassDef),
    /// A capture in a `match` pattern.
    Capture,
    TypeParam,
    TypeAlias {
        value: &'a Expr,
    },
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct Binding<'a> {
    pub name: &'a str,
    /// The name token.
    pub range: TextRange,
    /// The scope the binding appears in.
    pub lexical: usize,
    /// The scope that owns the variable.
    pub scope: usize,
    pub kind: BindingKind<'a>,
}

/// A name that is read (or deleted, or declared `global`).
#[derive(Debug, Clone, Copy)]
pub(crate) struct Use<'a> {
    pub name: &'a str,
    pub range: TextRange,
    /// The scope the name appears in.
    pub lexical: usize,
    /// The scope owning the variable it refers to; `None` for builtins and
    /// undefined names.
    pub scope: Option<usize>,
}

/// An attribute access `value.name`.
#[derive(Debug, Clone, Copy)]
pub(crate) struct AttributeUse<'a> {
    pub name: &'a str,
    /// The attribute name token.
    pub range: TextRange,
    pub value: &'a Expr,
    /// The scope the access appears in.
    pub lexical: usize,
}

/// A name occurrence found at a position.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Occurrence {
    Binding(usize),
    Use(usize),
}

#[derive(Debug)]
pub(crate) struct Scopes<'a> {
    pub scopes: Vec<Scope<'a>>,
    pub bindings: Vec<Binding<'a>>,
    pub uses: Vec<Use<'a>>,
    pub attributes: Vec<AttributeUse<'a>>,
}

impl<'a> Scopes<'a> {
    /// Analyse a module.
    pub fn build(module: &'a ModModule) -> Self {
        let mut walker = Walker {
            scopes: vec![Scope {
                kind: ScopeKind::Module,
                parent: None,
                range: TextRange::new(TextSize::new(0), TextSize::new(u32::MAX)),
                names: HashMap::new(),
                order: Vec::new(),
                globals: HashSet::new(),
                nonlocals: HashSet::new(),
            }],
            bindings: Vec::new(),
            uses: Vec::new(),
            attributes: Vec::new(),
            current: 0,
        };
        walker.visit_body(&module.body);
        let Walker {
            mut scopes,
            mut bindings,
            mut uses,
            attributes,
            ..
        } = walker;

        // Decide which scope owns each bound variable.
        for index in 0..bindings.len() {
            let binding = bindings[index];
            let lexical = binding.lexical;
            let owner = if scopes[lexical].globals.contains(binding.name) {
                0
            } else if scopes[lexical].nonlocals.contains(binding.name) {
                enclosing_function_binding(&scopes, &bindings, lexical, binding.name)
                    .unwrap_or(lexical)
            } else {
                lexical
            };
            bindings[index].scope = owner;
        }
        for (index, binding) in bindings.iter().enumerate() {
            let scope = &mut scopes[binding.scope];
            let entry = scope.names.entry(binding.name).or_default();
            if entry.is_empty() {
                scope.order.push(binding.name);
            }
            entry.push(index);
        }
        for names in scopes.iter_mut().flat_map(|s| s.names.values_mut()) {
            names.sort_by_key(|&i| bindings[i].range.start());
        }
        // Resolve every use.
        for usage in &mut uses {
            usage.scope = resolve(&scopes, usage.lexical, usage.name);
        }
        Self {
            scopes,
            bindings,
            uses,
            attributes,
        }
    }

    /// The scope that owns `name` as seen from `scope`.
    pub fn resolve(&self, scope: usize, name: &str) -> Option<usize> {
        resolve(&self.scopes, scope, name)
    }

    /// The bindings of the variable `name` owned by `scope`.
    pub fn bindings_of(&self, scope: usize, name: &str) -> &[usize] {
        self.scopes
            .get(scope)
            .and_then(|s| s.names.get(name))
            .map(Vec::as_slice)
            .unwrap_or(&[])
    }

    /// The binding that best tells what `name` is when read at `offset` from
    /// `scope`: an annotated one, else the nearest one before the read, else
    /// the first.
    pub fn binding_for(&self, scope: usize, name: &str, offset: TextSize) -> Option<&Binding<'a>> {
        let owner = self.resolve(scope, name)?;
        let all = self.bindings_of(owner, name);
        let annotated = all.iter().find(|&&i| {
            matches!(
                self.bindings[i].kind,
                BindingKind::Variable {
                    annotation: Some(_),
                    ..
                }
            )
        });
        let before = all
            .iter()
            .rev()
            .find(|&&i| self.bindings[i].range.start() <= offset);
        annotated
            .or(before)
            .or(all.first())
            .map(|&i| &self.bindings[i])
    }

    /// The innermost scope whose syntax contains `offset`, extended to the
    /// block the cursor is indented into when it sits after the last
    /// statement of a function or class body.
    pub fn scope_at(&self, offset: TextSize, doc: &Doc<'_>) -> usize {
        let mut current = 0;
        loop {
            let inner = self
                .scopes
                .iter()
                .enumerate()
                .filter(|(_, s)| s.parent == Some(current))
                .find(|(_, s)| s.range.start() <= offset && offset <= s.range.end())
                .map(|(i, _)| i);
            match inner {
                Some(inner) => current = inner,
                None => break,
            }
        }
        // A new line typed below a block belongs to it by indentation even
        // though no syntax node reaches that far yet.
        let position = offset.to_usize().min(doc.text.len());
        let line = doc.line_range_at(position);
        let before = doc.text.get(line.start..position).unwrap_or("");
        let line_text = doc.text.get(line.clone()).unwrap_or("");
        let indent = if before.trim().is_empty() {
            before.chars().count()
        } else {
            line_text.chars().take_while(|c| c.is_whitespace()).count()
        };
        loop {
            let candidate = self
                .scopes
                .iter()
                .enumerate()
                .filter(|(_, s)| s.parent == Some(current))
                .filter(|(_, s)| matches!(s.kind, ScopeKind::Function(_) | ScopeKind::Class(_)))
                .filter(|(_, s)| s.range.end() <= offset)
                .max_by_key(|(_, s)| s.range.end());
            let Some((index, scope)) = candidate else {
                break;
            };
            let end = scope.range.end().to_usize().min(doc.text.len());
            if end > line.start {
                break;
            }
            let between = doc.text.get(end..line.start).unwrap_or("x");
            let only_trivia = between.lines().all(|l| {
                let l = l.trim();
                l.is_empty() || l.starts_with('#')
            });
            let header = doc.line_range_at(scope.range.start().to_usize());
            let header_indent = doc
                .text
                .get(header)
                .unwrap_or("")
                .chars()
                .take_while(|c| c.is_whitespace())
                .count();
            if !only_trivia || indent <= header_indent {
                break;
            }
            current = index;
        }
        current
    }

    /// The scopes whose names are visible from `scope`, innermost first.
    /// Class scopes are visible only from their own body.
    pub fn visible_scopes(&self, scope: usize) -> Vec<usize> {
        let mut out = vec![scope];
        let mut current = self.scopes[scope].parent;
        while let Some(index) = current {
            if !matches!(self.scopes[index].kind, ScopeKind::Class(_)) {
                out.push(index);
            }
            current = self.scopes[index].parent;
        }
        out
    }

    /// The class whose body directly contains the function owning `scope`
    /// (looking through lambdas and comprehensions), with that function.
    pub fn method_context(&self, scope: usize) -> Option<(&'a StmtClassDef, &'a StmtFunctionDef)> {
        let mut current = Some(scope);
        while let Some(index) = current {
            let scope = &self.scopes[index];
            if let ScopeKind::Function(function) = scope.kind {
                let parent = scope.parent?;
                return match self.scopes[parent].kind {
                    ScopeKind::Class(class) => Some((class, function)),
                    _ => self.method_context(parent),
                };
            }
            if matches!(scope.kind, ScopeKind::Class(_)) {
                return None;
            }
            current = scope.parent;
        }
        None
    }

    /// The class scope index of the class `class`, when it was walked.
    #[cfg(test)]
    pub fn class_scope(&self, class: &StmtClassDef) -> Option<usize> {
        self.scopes
            .iter()
            .position(|s| matches!(s.kind, ScopeKind::Class(c) if std::ptr::eq(c, class)))
    }

    /// The name occurrence covering or touching `offset`.
    pub fn occurrence_at(&self, offset: TextSize) -> Option<Occurrence> {
        let touches = |range: TextRange| range.start() <= offset && offset <= range.end();
        if let Some(index) = self
            .bindings
            .iter()
            .position(|b| !b.range.is_empty() && touches(b.range))
        {
            return Some(Occurrence::Binding(index));
        }
        self.uses
            .iter()
            .position(|u| !u.range.is_empty() && touches(u.range))
            .map(Occurrence::Use)
    }

    /// Every occurrence of the variable `name` owned by `scope`: its
    /// bindings and the uses that resolve to it, in source order.
    pub fn occurrences(&self, scope: usize, name: &str) -> Vec<TextRange> {
        let mut out: Vec<TextRange> = self
            .bindings_of(scope, name)
            .iter()
            .map(|&i| self.bindings[i].range)
            .chain(
                self.uses
                    .iter()
                    .filter(|u| u.scope == Some(scope) && u.name == name)
                    .map(|u| u.range),
            )
            .collect();
        out.sort_by_key(|r| (r.start(), r.end()));
        out.dedup();
        out
    }

    /// Every use of the unresolved name `name` (a builtin or undefined).
    pub fn unresolved_occurrences(&self, name: &str) -> Vec<TextRange> {
        let mut out: Vec<TextRange> = self
            .uses
            .iter()
            .filter(|u| u.scope.is_none() && u.name == name)
            .map(|u| u.range)
            .collect();
        out.sort_by_key(|r| (r.start(), r.end()));
        out.dedup();
        out
    }
}

/// The scope owning `name` as seen from `scope`. Because bindings are filed
/// under the scope that owns them, `global` and `nonlocal` need no special
/// treatment here: a redirected name is simply not found in between.
fn resolve(scopes: &[Scope<'_>], scope: usize, name: &str) -> Option<usize> {
    let mut current = Some(scope);
    let mut first = true;
    while let Some(index) = current {
        let scope = scopes.get(index)?;
        let visible = first || !matches!(scope.kind, ScopeKind::Class(_));
        if visible && scope.names.contains_key(name) {
            return Some(index);
        }
        first = false;
        current = scope.parent;
    }
    None
}

/// The nearest enclosing function scope of `scope` that binds `name`.
fn enclosing_function_binding(
    scopes: &[Scope<'_>],
    bindings: &[Binding<'_>],
    scope: usize,
    name: &str,
) -> Option<usize> {
    let mut current = scopes[scope].parent;
    while let Some(index) = current {
        let candidate = &scopes[index];
        let is_function = matches!(candidate.kind, ScopeKind::Function(_) | ScopeKind::Lambda);
        if is_function
            && !candidate.nonlocals.contains(name)
            && bindings
                .iter()
                .any(|b| b.lexical == index && b.name == name)
        {
            return Some(index);
        }
        current = candidate.parent;
    }
    None
}

struct Walker<'a> {
    scopes: Vec<Scope<'a>>,
    bindings: Vec<Binding<'a>>,
    uses: Vec<Use<'a>>,
    attributes: Vec<AttributeUse<'a>>,
    current: usize,
}

impl<'a> Walker<'a> {
    fn push_scope(&mut self, kind: ScopeKind<'a>, range: TextRange) {
        self.scopes.push(Scope {
            kind,
            parent: Some(self.current),
            range,
            names: HashMap::new(),
            order: Vec::new(),
            globals: HashSet::new(),
            nonlocals: HashSet::new(),
        });
        self.current = self.scopes.len() - 1;
    }

    fn pop_scope(&mut self) {
        if let Some(parent) = self.scopes[self.current].parent {
            self.current = parent;
        }
    }

    fn bind_in(&mut self, scope: usize, name: &'a str, range: TextRange, kind: BindingKind<'a>) {
        if name.is_empty() {
            return;
        }
        self.bindings.push(Binding {
            name,
            range,
            lexical: scope,
            scope,
            kind,
        });
    }

    fn bind(&mut self, name: &'a str, range: TextRange, kind: BindingKind<'a>) {
        self.bind_in(self.current, name, range, kind);
    }

    fn use_name(&mut self, name: &'a str, range: TextRange) {
        if name.is_empty() {
            return;
        }
        self.uses.push(Use {
            name,
            range,
            lexical: self.current,
            scope: None,
        });
    }

    /// Bind the names of an assignment-like target. `kind` builds the
    /// binding for a name; its argument says which part of the value the name
    /// takes.
    fn bind_target(
        &mut self,
        target: &'a Expr,
        kind: &dyn Fn(Part) -> BindingKind<'a>,
        part: Part,
    ) {
        match target {
            Expr::Name(name) => self.bind(name.id.as_str(), name.range, kind(part)),
            Expr::Tuple(ast::ExprTuple { elts, .. }) | Expr::List(ast::ExprList { elts, .. }) => {
                // Behind `*rest` places no longer count from the start.
                let starred = elts.iter().position(Expr::is_starred_expr);
                for (index, element) in elts.iter().enumerate() {
                    let part = match starred {
                        Some(at) if index >= at => Part::Other,
                        _ => part.item(index),
                    };
                    self.bind_target(element, kind, part);
                }
            }
            Expr::Starred(starred) => self.bind_target(&starred.value, kind, Part::Other),
            other => self.visit_expr(other),
        }
    }

    /// Bind an assignment target, pairing the elements of `a, b = x, y`.
    fn bind_assignment(&mut self, target: &'a Expr, value: Option<&'a Expr>) {
        match target {
            Expr::Name(name) => self.bind(
                name.id.as_str(),
                name.range,
                BindingKind::Variable {
                    value,
                    annotation: None,
                },
            ),
            Expr::Tuple(ast::ExprTuple { elts, .. }) | Expr::List(ast::ExprList { elts, .. }) => {
                let values: Option<&'a [Expr]> = match value {
                    Some(Expr::Tuple(tuple)) if tuple.elts.len() == elts.len() => Some(&tuple.elts),
                    Some(Expr::List(list)) if list.elts.len() == elts.len() => Some(&list.elts),
                    _ => None,
                };
                match (values, value) {
                    (None, Some(value)) => self.bind_target(
                        target,
                        &|part| BindingKind::Unpacked { value, part },
                        Part::Whole,
                    ),
                    _ => {
                        for (i, element) in elts.iter().enumerate() {
                            self.bind_assignment(element, values.and_then(|v| v.get(i)));
                        }
                    }
                }
            }
            Expr::Starred(starred) => self.bind_assignment(&starred.value, None),
            other => self.visit_expr(other),
        }
    }

    fn bind_parameters(&mut self, parameters: &'a Parameters, owner: Owner<'a>) {
        let mut index = 0;
        for (kind, list) in [
            (ParamKind::PositionalOnly, &parameters.posonlyargs),
            (ParamKind::Positional, &parameters.args),
        ] {
            for p in list.iter() {
                self.bind(
                    p.parameter.name.as_str(),
                    p.parameter.name.range,
                    BindingKind::Parameter {
                        owner,
                        parameter: &p.parameter,
                        default: p.default.as_deref(),
                        kind,
                        index,
                    },
                );
                index += 1;
            }
        }
        if let Some(vararg) = parameters.vararg.as_deref() {
            self.bind(
                vararg.name.as_str(),
                vararg.name.range,
                BindingKind::Parameter {
                    owner,
                    parameter: vararg,
                    default: None,
                    kind: ParamKind::VarArgs,
                    index,
                },
            );
        }
        for p in parameters.kwonlyargs.iter() {
            self.bind(
                p.parameter.name.as_str(),
                p.parameter.name.range,
                BindingKind::Parameter {
                    owner,
                    parameter: &p.parameter,
                    default: p.default.as_deref(),
                    kind: ParamKind::KeywordOnly,
                    index,
                },
            );
        }
        if let Some(kwarg) = parameters.kwarg.as_deref() {
            self.bind(
                kwarg.name.as_str(),
                kwarg.name.range,
                BindingKind::Parameter {
                    owner,
                    parameter: kwarg,
                    default: None,
                    kind: ParamKind::KwArgs,
                    index,
                },
            );
        }
    }

    /// Visit what a parameter list evaluates in the enclosing scope.
    fn visit_parameter_expressions(&mut self, parameters: &'a Parameters, annotations: bool) {
        for p in parameters.iter_non_variadic_params() {
            if let Some(default) = p.default.as_deref() {
                self.visit_expr(default);
            }
            if annotations && let Some(annotation) = p.parameter.annotation.as_deref() {
                self.visit_annotation(annotation);
            }
        }
        if annotations {
            for variadic in [parameters.vararg.as_deref(), parameters.kwarg.as_deref()]
                .into_iter()
                .flatten()
            {
                if let Some(annotation) = variadic.annotation.as_deref() {
                    self.visit_annotation(annotation);
                }
            }
        }
    }

    fn visit_parameter_annotations(&mut self, parameters: &'a Parameters) {
        for p in parameters.iter_non_variadic_params() {
            if let Some(annotation) = p.parameter.annotation.as_deref() {
                self.visit_annotation(annotation);
            }
        }
        for variadic in [parameters.vararg.as_deref(), parameters.kwarg.as_deref()]
            .into_iter()
            .flatten()
        {
            if let Some(annotation) = variadic.annotation.as_deref() {
                self.visit_annotation(annotation);
            }
        }
    }

    fn bind_type_params(&mut self, type_params: Option<&'a ast::TypeParams>) {
        let Some(type_params) = type_params else {
            return;
        };
        for param in &type_params.type_params {
            let name = param.name();
            self.bind(name.as_str(), name.range, BindingKind::TypeParam);
            match param {
                ast::TypeParam::TypeVar(var) => {
                    if let Some(bound) = var.bound.as_deref() {
                        self.visit_expr(bound);
                    }
                    if let Some(default) = var.default.as_deref() {
                        self.visit_expr(default);
                    }
                }
                ast::TypeParam::TypeVarTuple(var) => {
                    if let Some(default) = var.default.as_deref() {
                        self.visit_expr(default);
                    }
                }
                ast::TypeParam::ParamSpec(var) => {
                    if let Some(default) = var.default.as_deref() {
                        self.visit_expr(default);
                    }
                }
            }
        }
    }

    fn comprehension(
        &mut self,
        elements: &[&'a Expr],
        generators: &'a [Comprehension],
        range: TextRange,
    ) {
        // The first iterable is evaluated in the enclosing scope.
        if let Some(first) = generators.first() {
            self.visit_expr(&first.iter);
        }
        self.push_scope(ScopeKind::Comprehension, range);
        for (i, generator) in generators.iter().enumerate() {
            if i > 0 {
                self.visit_expr(&generator.iter);
            }
            let iter = &generator.iter;
            self.bind_target(
                &generator.target,
                &|part| BindingKind::Loop { iter, part },
                Part::Whole,
            );
            for condition in &generator.ifs {
                self.visit_expr(condition);
            }
        }
        for element in elements {
            self.visit_expr(element);
        }
        self.pop_scope();
    }

    /// The scope a walrus target is bound in: the nearest one that is not a
    /// comprehension.
    fn walrus_scope(&self) -> usize {
        let mut index = self.current;
        while matches!(self.scopes[index].kind, ScopeKind::Comprehension) {
            match self.scopes[index].parent {
                Some(parent) => index = parent,
                None => break,
            }
        }
        index
    }
}

impl<'a> Visitor<'a> for Walker<'a> {
    fn visit_stmt(&mut self, stmt: &'a Stmt) {
        match stmt {
            Stmt::FunctionDef(function) => {
                for decorator in &function.decorator_list {
                    self.visit_decorator(decorator);
                }
                self.bind(
                    function.name.as_str(),
                    function.name.range,
                    BindingKind::Function(function),
                );
                // Defaults and annotations are evaluated outside the
                // function, unless type parameters make them refer inside.
                let generic = function.type_params.is_some();
                self.visit_parameter_expressions(&function.parameters, !generic);
                if !generic && let Some(returns) = function.returns.as_deref() {
                    self.visit_annotation(returns);
                }
                self.push_scope(ScopeKind::Function(function), function.range);
                self.bind_type_params(function.type_params.as_deref());
                if generic {
                    self.visit_parameter_annotations(&function.parameters);
                    if let Some(returns) = function.returns.as_deref() {
                        self.visit_annotation(returns);
                    }
                }
                self.bind_parameters(&function.parameters, Owner::Function(function));
                self.visit_body(&function.body);
                self.pop_scope();
            }
            Stmt::ClassDef(class) => {
                for decorator in &class.decorator_list {
                    self.visit_decorator(decorator);
                }
                self.bind(
                    class.name.as_str(),
                    class.name.range,
                    BindingKind::Class(class),
                );
                let generic = class.type_params.is_some();
                if !generic && let Some(arguments) = class.arguments.as_deref() {
                    self.visit_arguments(arguments);
                }
                self.push_scope(ScopeKind::Class(class), class.range);
                self.bind_type_params(class.type_params.as_deref());
                if generic && let Some(arguments) = class.arguments.as_deref() {
                    self.visit_arguments(arguments);
                }
                self.visit_body(&class.body);
                self.pop_scope();
            }
            Stmt::Assign(assign) => {
                self.visit_expr(&assign.value);
                for target in &assign.targets {
                    self.bind_assignment(target, Some(&assign.value));
                }
            }
            Stmt::AugAssign(assign) => {
                self.visit_expr(&assign.value);
                match assign.target.as_ref() {
                    Expr::Name(name) => self.bind(
                        name.id.as_str(),
                        name.range,
                        BindingKind::Variable {
                            value: None,
                            annotation: None,
                        },
                    ),
                    other => self.visit_expr(other),
                }
            }
            Stmt::AnnAssign(assign) => {
                self.visit_annotation(&assign.annotation);
                if let Some(value) = assign.value.as_deref() {
                    self.visit_expr(value);
                }
                match assign.target.as_ref() {
                    Expr::Name(name) => self.bind(
                        name.id.as_str(),
                        name.range,
                        BindingKind::Variable {
                            value: assign.value.as_deref(),
                            annotation: Some(&assign.annotation),
                        },
                    ),
                    other => self.visit_expr(other),
                }
            }
            Stmt::For(looped) => {
                self.visit_expr(&looped.iter);
                let iter = looped.iter.as_ref();
                self.bind_target(
                    &looped.target,
                    &|part| BindingKind::Loop { iter, part },
                    Part::Whole,
                );
                self.visit_body(&looped.body);
                self.visit_body(&looped.orelse);
            }
            Stmt::With(with) => {
                for item in &with.items {
                    self.visit_expr(&item.context_expr);
                    if let Some(target) = item.optional_vars.as_deref() {
                        let context = &item.context_expr;
                        self.bind_target(
                            target,
                            &|part| BindingKind::With { context, part },
                            Part::Whole,
                        );
                    }
                }
                self.visit_body(&with.body);
            }
            Stmt::Import(import) => {
                for alias in &import.names {
                    match &alias.asname {
                        Some(asname) => {
                            self.bind(asname.as_str(), asname.range, BindingKind::Import { alias });
                        }
                        None => {
                            // `import a.b.c` binds `a`.
                            let full = alias.name.as_str();
                            let top = full.split('.').next().unwrap_or(full);
                            let start = alias.name.range.start();
                            let range = TextRange::at(start, TextSize::of(top));
                            self.bind(top, range, BindingKind::Import { alias });
                        }
                    }
                }
            }
            Stmt::ImportFrom(import) => {
                for alias in &import.names {
                    if alias.name.as_str() == "*" {
                        continue;
                    }
                    let bound = alias.asname.as_ref().unwrap_or(&alias.name);
                    self.bind(
                        bound.as_str(),
                        bound.range,
                        BindingKind::ImportFrom { import, alias },
                    );
                }
            }
            Stmt::Global(global) => {
                for name in &global.names {
                    self.scopes[self.current].globals.insert(name.as_str());
                    self.use_name(name.as_str(), name.range);
                }
            }
            Stmt::Nonlocal(nonlocal) => {
                for name in &nonlocal.names {
                    self.scopes[self.current].nonlocals.insert(name.as_str());
                    self.use_name(name.as_str(), name.range);
                }
            }
            Stmt::TypeAlias(alias) => {
                if let Expr::Name(name) = alias.name.as_ref() {
                    self.bind(
                        name.id.as_str(),
                        name.range,
                        BindingKind::TypeAlias {
                            value: &alias.value,
                        },
                    );
                }
                if alias.type_params.is_some() {
                    // The parameters are visible in the aliased type only.
                    self.push_scope(ScopeKind::Comprehension, alias.range);
                    self.bind_type_params(alias.type_params.as_deref());
                    self.visit_expr(&alias.value);
                    self.pop_scope();
                } else {
                    self.visit_expr(&alias.value);
                }
            }
            other => visitor::walk_stmt(self, other),
        }
    }

    fn visit_except_handler(&mut self, handler: &'a ExceptHandler) {
        let ExceptHandler::ExceptHandler(handler) = handler;
        if let Some(type_) = handler.type_.as_deref() {
            self.visit_expr(type_);
        }
        if let Some(name) = &handler.name {
            self.bind(
                name.as_str(),
                name.range,
                BindingKind::Except {
                    type_: handler.type_.as_deref(),
                },
            );
        }
        self.visit_body(&handler.body);
    }

    fn visit_pattern(&mut self, pattern: &'a Pattern) {
        match pattern {
            Pattern::MatchAs(matched) => {
                if let Some(name) = &matched.name {
                    self.bind(name.as_str(), name.range, BindingKind::Capture);
                }
            }
            Pattern::MatchStar(matched) => {
                if let Some(name) = &matched.name {
                    self.bind(name.as_str(), name.range, BindingKind::Capture);
                }
            }
            Pattern::MatchMapping(matched) => {
                if let Some(rest) = &matched.rest {
                    self.bind(rest.as_str(), rest.range, BindingKind::Capture);
                }
            }
            _ => {}
        }
        visitor::walk_pattern(self, pattern);
    }

    fn visit_expr(&mut self, expr: &'a Expr) {
        match expr {
            Expr::Name(name) => match name.ctx {
                ExprContext::Store => self.bind(
                    name.id.as_str(),
                    name.range,
                    BindingKind::Variable {
                        value: None,
                        annotation: None,
                    },
                ),
                _ => self.use_name(name.id.as_str(), name.range),
            },
            Expr::Named(named) => {
                self.visit_expr(&named.value);
                match named.target.as_ref() {
                    Expr::Name(name) => {
                        let scope = self.walrus_scope();
                        self.bind_in(
                            scope,
                            name.id.as_str(),
                            name.range,
                            BindingKind::Variable {
                                value: Some(&named.value),
                                annotation: None,
                            },
                        );
                    }
                    other => self.visit_expr(other),
                }
            }
            Expr::Lambda(lambda) => {
                if let Some(parameters) = lambda.parameters.as_deref() {
                    self.visit_parameter_expressions(parameters, true);
                }
                self.push_scope(ScopeKind::Lambda, lambda.range);
                if let Some(parameters) = lambda.parameters.as_deref() {
                    self.bind_parameters(parameters, Owner::Lambda);
                }
                self.visit_expr(&lambda.body);
                self.pop_scope();
            }
            Expr::ListComp(comp) => {
                self.comprehension(&[&comp.elt], &comp.generators, comp.range);
            }
            Expr::SetComp(comp) => {
                self.comprehension(&[&comp.elt], &comp.generators, comp.range);
            }
            Expr::Generator(comp) => {
                self.comprehension(&[&comp.elt], &comp.generators, comp.range);
            }
            Expr::DictComp(comp) => {
                let mut elements: Vec<&'a Expr> = Vec::with_capacity(2);
                if let Some(key) = comp.key.as_deref() {
                    elements.push(key);
                }
                elements.push(&comp.value);
                self.comprehension(&elements, &comp.generators, comp.range);
            }
            Expr::Attribute(attribute) => {
                self.attributes.push(AttributeUse {
                    name: attribute.attr.as_str(),
                    range: attribute.attr.range,
                    value: &attribute.value,
                    lexical: self.current,
                });
                self.visit_expr(&attribute.value);
            }
            other => visitor::walk_expr(self, other),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ruff_python_ast::PySourceType;
    use ruff_python_parser::parse_unchecked_source;

    /// The 1-based `nth` occurrence of `needle` as a text offset.
    fn at(text: &str, needle: &str, nth: usize) -> TextSize {
        let mut from = 0;
        let mut found = 0;
        for _ in 0..nth {
            found = from + text[from..].find(needle).expect("needle occurs");
            from = found + needle.len();
        }
        TextSize::try_from(found).unwrap()
    }

    /// The source lines (1-based) on which the variable found at the `nth`
    /// occurrence of `needle` occurs.
    fn lines_of(text: &str, needle: &str, nth: usize) -> Vec<u32> {
        let parsed = parse_unchecked_source(text, PySourceType::Python);
        let scopes = Scopes::build(parsed.syntax());
        let doc = Doc::new(text);
        let offset = at(text, needle, nth);
        let (scope, name) = match scopes.occurrence_at(offset).expect("an occurrence") {
            Occurrence::Binding(i) => (Some(scopes.bindings[i].scope), scopes.bindings[i].name),
            Occurrence::Use(i) => (scopes.uses[i].scope, scopes.uses[i].name),
        };
        assert!(needle.starts_with(name), "{needle} / {name}");
        let ranges = match scope {
            Some(scope) => scopes.occurrences(scope, name),
            None => scopes.unresolved_occurrences(name),
        };
        ranges
            .iter()
            .map(|r| doc.pos(r.start().to_usize()).line + 1)
            .collect()
    }

    #[test]
    fn locals_shadow_globals_per_function() {
        let text = "\
x = 1
def f():
    x = 2
    return x
def g():
    return x
print(x)
";
        assert_eq!(lines_of(text, "x", 1), [1, 6, 7]);
        assert_eq!(lines_of(text, "x", 2), [3, 4]);
        assert_eq!(lines_of(text, "x", 4), [1, 6, 7]);
    }

    #[test]
    fn global_and_nonlocal_redirect_bindings() {
        let text = "\
count = 0
def bump():
    global count
    count += 1
def outer():
    total = 0
    def inner():
        nonlocal total
        total += 1
        return total
    return inner
";
        assert_eq!(lines_of(text, "count", 1), [1, 3, 4]);
        assert_eq!(lines_of(text, "total", 1), [6, 8, 9, 10]);
        assert_eq!(lines_of(text, "total", 3), [6, 8, 9, 10]);
    }

    #[test]
    fn class_bodies_are_not_visible_from_methods() {
        let text = "\
name = 'module'
class A:
    name = 'class'
    alias = name
    def m(self):
        return name
    items = [name for _ in range(3)]
";
        // The module variable: its definition, the method's read and the
        // comprehension's element (comprehensions skip the class scope).
        assert_eq!(lines_of(text, "name", 1), [1, 6, 7]);
        // The class variable: only the class body itself.
        assert_eq!(lines_of(text, "name", 2), [3, 4]);
    }

    #[test]
    fn comprehensions_lambdas_and_walrus_have_their_rules() {
        let text = "\
i = 10
squares = [i * i for i in range(i)]
f = lambda i: i + 1
if (n := len(squares)) > 1:
    print(n, i)
total = [(last := v) for v in squares]
print(last)
";
        // The module `i`: definition, the first iterable, and the print.
        assert_eq!(lines_of(text, "i", 1), [1, 2, 5]);
        // The comprehension's own `i`.
        assert_eq!(lines_of(text, "i * i", 1), [2, 2, 2]);
        // The lambda parameter.
        assert_eq!(lines_of(text, "i: i", 1), [3, 3]);
        assert_eq!(lines_of(text, "n := ", 1), [4, 5]);
        // A walrus inside a comprehension binds in the enclosing scope.
        assert_eq!(lines_of(text, "last", 1), [6, 7]);
    }

    #[test]
    fn imports_parameters_handlers_and_patterns_bind() {
        let text = "\
import os.path
from json import loads as parse
def run(cmd, *args, flag=False, **options):
    try:
        with open(cmd) as handle:
            for line, number in handle:
                print(line, number, args, flag, options)
    except OSError as error:
        print(error, os.sep, parse)
    match cmd:
        case [first, *rest]:
            print(first, rest)
        case {'k': value, **others}:
            print(value, others)
        case str() as text:
            print(text)
    del handle
";
        assert_eq!(lines_of(text, "os", 1), [1, 9]);
        assert_eq!(lines_of(text, "parse", 1), [2, 9]);
        assert_eq!(lines_of(text, "cmd", 1), [3, 5, 10]);
        assert_eq!(lines_of(text, "args", 1), [3, 7]);
        assert_eq!(lines_of(text, "options", 1), [3, 7]);
        assert_eq!(lines_of(text, "handle", 1), [5, 6, 17]);
        assert_eq!(lines_of(text, "number", 1), [6, 7]);
        assert_eq!(lines_of(text, "error", 1), [8, 9]);
        assert_eq!(lines_of(text, "rest", 1), [11, 12]);
        assert_eq!(lines_of(text, "others", 1), [13, 14]);
        assert_eq!(lines_of(text, "text", 1), [15, 16]);
        // Builtins resolve to nothing and are grouped by name.
        assert_eq!(lines_of(text, "print", 1), [7, 9, 12, 14, 16]);
    }

    #[test]
    fn defaults_and_decorators_belong_to_the_enclosing_scope() {
        let text = "\
size = 3
def deco(fn): return fn
@deco
def make(size=size):
    return size
class Box[T]:
    def get(self) -> T: ...
";
        assert_eq!(lines_of(text, "size", 1), [1, 4]);
        assert_eq!(lines_of(text, "size=size", 1), [4, 5]);
        assert_eq!(lines_of(text, "deco", 1), [2, 3]);
        assert_eq!(lines_of(text, "T", 1), [6, 7]);
    }

    #[test]
    fn the_scope_at_a_position_follows_indentation() {
        // Lines 3, 4 and 7 hold only indentation, as while typing.
        let text =
            "class A:\n    def m(self):\n        x = 1\n        \n    \ndef f():\n    pass\n    \n";
        let parsed = parse_unchecked_source(text, PySourceType::Python);
        let scopes = Scopes::build(parsed.syntax());
        let doc = Doc::new(text);
        let kind_at = |line: u32, col: u32| {
            let offset = doc.offset(quark_protocol::Pos::new(line, col));
            let scope = scopes.scope_at(TextSize::try_from(offset).unwrap(), &doc);
            match scopes.scopes[scope].kind {
                ScopeKind::Module => "module".to_string(),
                ScopeKind::Function(f) => f.name.to_string(),
                ScopeKind::Class(c) => c.name.to_string(),
                _ => "other".to_string(),
            }
        };
        assert_eq!(kind_at(2, 10), "m");
        // The blank line after the method body, indented like the body.
        assert_eq!(kind_at(3, 8), "m");
        // Dedented to the class body.
        assert_eq!(kind_at(4, 4), "A");
        assert_eq!(kind_at(4, 0), "module");
        assert_eq!(kind_at(7, 4), "f");
        assert_eq!(kind_at(7, 0), "module");

        let (class, method) = scopes
            .method_context(scopes.scope_at(at(text, "x = 1", 1), &doc))
            .expect("inside a method");
        assert_eq!((class.name.as_str(), method.name.as_str()), ("A", "m"));
        assert!(scopes.class_scope(class).is_some());
    }

    #[test]
    fn the_best_binding_prefers_annotations_then_proximity() {
        let text = "\
v = 1
v = 'two'
print(v)
v = 3.0
w: int = 0
w = None
print(w)
";
        let parsed = parse_unchecked_source(text, PySourceType::Python);
        let scopes = Scopes::build(parsed.syntax());
        let doc = Doc::new(text);
        let line_of = |b: &Binding<'_>| doc.pos(b.range.start().to_usize()).line + 1;
        let v = scopes.binding_for(0, "v", at(text, "print(v)", 1)).unwrap();
        assert_eq!(line_of(v), 2);
        let w = scopes.binding_for(0, "w", at(text, "print(w)", 1)).unwrap();
        assert_eq!(line_of(w), 5);
        assert!(scopes.binding_for(0, "missing", TextSize::new(0)).is_none());
    }

    #[test]
    fn broken_code_is_walked_without_panicking() {
        for text in [
            "def f(:\n  x = \n",
            "class A(\n  def m(self): self.\n",
            "for in :\n  [x for x in]\n",
            "lambda: (yield\nimport\nfrom . import (\n",
            "match x:\n  case {**}:\n  case [*]:\n",
            "x: = 1\nglobal\nnonlocal y\ndel\n",
        ] {
            let parsed = parse_unchecked_source(text, PySourceType::Python);
            let scopes = Scopes::build(parsed.syntax());
            let doc = Doc::new(text);
            for offset in 0..=text.len() {
                let offset = TextSize::try_from(offset).unwrap();
                let scope = scopes.scope_at(offset, &doc);
                let _ = scopes.visible_scopes(scope);
                let _ = scopes.occurrence_at(offset);
                let _ = scopes.method_context(scope);
            }
        }
    }
}
