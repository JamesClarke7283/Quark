// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! Best-effort type inference for Python.
//!
//! This is not a type checker. It answers one question — "what is this
//! expression, roughly?" — well enough to list members after a dot, show a
//! signature and jump to a definition: modules, classes and their instances,
//! functions and their annotated return types, literals, and the generic
//! arguments of containers. Whenever it is unsure it says
//! [`Ty::Unknown`] rather than guess.

use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
    path::{Path, PathBuf},
    rc::Rc,
    sync::Arc,
};

use ruff_python_ast::{self as ast, Expr, ModExpression, Number, Operator, StmtClassDef, UnaryOp};
use ruff_python_parser::{Parsed, parse_expression};
use ruff_text_size::TextSize;

use super::{
    env::{self, PyEnv},
    model::{
        self, ClassInfo, Detail, FunctionInfo, ImportRef, Module, Origin, ParamKind, Signature,
        Symbol,
    },
    scope::{Binding, BindingKind, Owner, ScopeKind, Scopes},
};
use crate::{index::Inner, util::Doc};

/// How deep evaluation may recurse before giving up.
const MAX_DEPTH: u8 = 24;
/// How many evaluation steps one request may spend.
const MAX_STEPS: u32 = 40_000;
/// How many classes a method resolution order may list.
const MAX_MRO: usize = 64;

/// A class together with the type arguments it is used with.
#[derive(Debug, Clone)]
pub(crate) struct ClassRef {
    pub module: Arc<Module>,
    pub symbol: Arc<Symbol>,
    /// Type arguments in the order of the class's type parameters; empty
    /// when unknown.
    pub args: Vec<Ty>,
}

impl ClassRef {
    pub fn info(&self) -> Option<&ClassInfo> {
        self.symbol.as_class()
    }

    pub fn name(&self) -> &str {
        &self.symbol.name
    }

    /// Whether both refer to the same class definition.
    pub fn same_class(&self, other: &ClassRef) -> bool {
        Arc::ptr_eq(&self.symbol, &other.symbol)
            || (self.module.origin == other.module.origin
                && self.symbol.name == other.symbol.name
                && self.symbol.selection == other.symbol.selection)
    }

    fn is_builtin(&self, name: &str) -> bool {
        self.symbol.name == name && self.module.name == "builtins"
    }
}

/// A function, possibly reached through a class or an instance.
#[derive(Debug, Clone)]
pub(crate) struct FuncRef {
    pub module: Arc<Module>,
    pub symbol: Arc<Symbol>,
    /// The class that defines the method.
    pub owner: Option<ClassRef>,
    /// The class of the object the method was looked up on (`Self`).
    pub receiver: Option<ClassRef>,
    /// Whether the first parameter is already supplied.
    pub bound: bool,
}

impl FuncRef {
    pub fn info(&self) -> Option<&FunctionInfo> {
        self.symbol.as_function()
    }
}

/// What an expression evaluates to, as far as it can be told.
#[derive(Debug, Clone)]
pub(crate) enum Ty {
    Unknown,
    Module(Arc<Module>),
    /// A class object.
    Class(ClassRef),
    /// An instance of a class.
    Instance(ClassRef),
    Function(FuncRef),
}

impl Ty {
    pub fn is_unknown(&self) -> bool {
        matches!(self, Ty::Unknown)
    }

    fn or_else(self, other: impl FnOnce() -> Ty) -> Ty {
        if self.is_unknown() { other() } else { self }
    }
}

/// A member found on a type.
#[derive(Debug, Clone)]
pub(crate) struct Member {
    pub symbol: Arc<Symbol>,
    /// The module that defines the member.
    pub module: Arc<Module>,
    /// The class that defines the member, with its type arguments as seen
    /// from the receiver; `None` for module members.
    pub owner: Option<ClassRef>,
    /// A submodule of a package rather than a symbol.
    pub submodule: Option<Arc<Module>>,
}

/// Where names are looked up while evaluating an expression.
pub(crate) trait Names {
    /// The type of the variable `name`.
    fn lookup(&self, engine: &Engine<'_>, name: &str, depth: u8) -> Ty;

    /// The symbol `name` refers to and the module defining it, when it is
    /// bound at module level somewhere.
    fn symbol(
        &self,
        engine: &Engine<'_>,
        name: &str,
        depth: u8,
    ) -> Option<(Arc<Module>, Arc<Symbol>)>;

    /// The class `Self` stands for.
    fn self_class(&self, _engine: &Engine<'_>) -> Option<ClassRef> {
        None
    }

    /// The class `super()` starts from.
    fn super_class(&self, _engine: &Engine<'_>) -> Option<ClassRef> {
        None
    }
}

/// Module-level name lookup, optionally inside a class (for its type
/// parameters and `Self`).
pub(crate) struct ModuleEnv<'e> {
    pub module: &'e Arc<Module>,
    /// The class whose member is being evaluated.
    pub owner: Option<&'e ClassRef>,
    /// The class of the object the member was reached through.
    pub receiver: Option<&'e ClassRef>,
}

impl<'e> ModuleEnv<'e> {
    pub fn new(module: &'e Arc<Module>) -> Self {
        Self {
            module,
            owner: None,
            receiver: None,
        }
    }
}

impl Names for ModuleEnv<'_> {
    fn lookup(&self, engine: &Engine<'_>, name: &str, depth: u8) -> Ty {
        if let Some(owner) = self.owner {
            // A type parameter of the class stands for its argument.
            let params = engine.type_params(owner);
            if let Some(position) = params.iter().position(|p| p == name) {
                return owner.args.get(position).cloned().unwrap_or(Ty::Unknown);
            }
            // Names of the class body (nested classes) are visible to its
            // annotations in stubs.
            if let Some(member) = owner.info().and_then(|info| info.member(name))
                && matches!(member.detail, Detail::Class(_))
            {
                return Ty::Class(ClassRef {
                    module: owner.module.clone(),
                    symbol: member.clone(),
                    args: Vec::new(),
                });
            }
        }
        engine.global(self.module, name, depth)
    }

    fn symbol(
        &self,
        engine: &Engine<'_>,
        name: &str,
        depth: u8,
    ) -> Option<(Arc<Module>, Arc<Symbol>)> {
        if let Some(owner) = self.owner
            && engine.type_params(owner).iter().any(|p| p == name)
        {
            return None;
        }
        engine.global_symbol(self.module, name, depth)
    }

    fn self_class(&self, _engine: &Engine<'_>) -> Option<ClassRef> {
        self.receiver.or(self.owner).cloned()
    }
}

/// Name lookup at a position of the document being edited.
#[derive(Clone, Copy)]
pub(crate) struct LocalEnv<'e, 'a> {
    /// The summary of the document.
    pub module: &'e Arc<Module>,
    pub scopes: &'e Scopes<'a>,
    pub doc: &'e Doc<'a>,
    /// The scope names are looked up from.
    pub scope: usize,
    /// The position of the read, which decides between several bindings.
    pub offset: TextSize,
}

impl<'e, 'a> LocalEnv<'e, 'a> {
    /// The class of `class`, from the document's summary when it is a
    /// module-level class and summarised on the spot otherwise.
    pub fn class_ref(&self, class: &StmtClassDef) -> ClassRef {
        let selection = self.doc.range(
            class.name.range.start().to_usize(),
            class.name.range.end().to_usize(),
        );
        let symbol = match self.module.get(class.name.as_str()) {
            Some(symbol)
                if symbol.selection == selection && matches!(symbol.detail, Detail::Class(_)) =>
            {
                symbol.clone()
            }
            _ => Arc::new(model::class_symbol(class, self.doc, self.module.is_stub)),
        };
        ClassRef {
            module: self.module.clone(),
            symbol,
            args: Vec::new(),
        }
    }

    /// The type a binding gives its name.
    pub fn binding_ty(&self, engine: &Engine<'_>, binding: &Binding<'a>, depth: u8) -> Ty {
        if !engine.enter(depth) {
            return Ty::Unknown;
        }
        // A binding's expressions are read where the binding stands.
        let env = LocalEnv {
            scope: binding.lexical,
            offset: binding.range.start(),
            ..*self
        };
        match binding.kind {
            BindingKind::Parameter {
                owner,
                parameter,
                default,
                kind,
                index,
            } => {
                if let Some(annotation) = parameter.annotation.as_deref() {
                    let annotated = engine.annotation(annotation, &env, depth + 1);
                    return match kind {
                        ParamKind::VarArgs => engine.builtin_instance("tuple", vec![annotated]),
                        ParamKind::KwArgs => engine.builtin_instance(
                            "dict",
                            vec![engine.builtin_instance("str", Vec::new()), annotated],
                        ),
                        _ => annotated,
                    };
                }
                match kind {
                    ParamKind::VarArgs => return engine.builtin_instance("tuple", Vec::new()),
                    ParamKind::KwArgs => {
                        return engine.builtin_instance(
                            "dict",
                            vec![engine.builtin_instance("str", Vec::new()), Ty::Unknown],
                        );
                    }
                    _ => {}
                }
                // The receiver of a method.
                if index == 0
                    && kind != ParamKind::KeywordOnly
                    && let Owner::Function(function) = owner
                    && let Some(parent) = self.scopes.scopes[binding.lexical].parent
                    && let ScopeKind::Class(class) = self.scopes.scopes[parent].kind
                {
                    let decorated = |name: &str| {
                        function.decorator_list.iter().any(|d| {
                            model::dotted_name(&d.expression)
                                .is_some_and(|d| d.rsplit('.').next() == Some(name))
                        })
                    };
                    if !decorated("staticmethod") {
                        let class = self.class_ref(class);
                        let on_class = decorated("classmethod")
                            || matches!(
                                function.name.as_str(),
                                "__new__" | "__init_subclass__" | "__class_getitem__"
                            );
                        return if on_class {
                            Ty::Class(class)
                        } else {
                            Ty::Instance(class)
                        };
                    }
                }
                match default {
                    Some(default) => engine.eval(default, &env, depth + 1),
                    None => Ty::Unknown,
                }
            }
            BindingKind::Variable { value, annotation } => {
                let annotated = match annotation {
                    Some(annotation) => engine.annotation(annotation, &env, depth + 1),
                    None => Ty::Unknown,
                };
                annotated.or_else(|| match value {
                    Some(value) => engine.eval(value, &env, depth + 1),
                    None => Ty::Unknown,
                })
            }
            BindingKind::Loop { iter, direct } => {
                if !direct {
                    return Ty::Unknown;
                }
                let iterable = engine.eval(iter, &env, depth + 1);
                engine.element(&iterable, depth + 1)
            }
            BindingKind::With { context, direct } => {
                if !direct {
                    return Ty::Unknown;
                }
                let manager = engine.eval(context, &env, depth + 1);
                engine.entered(&manager, depth + 1)
            }
            BindingKind::Except { type_ } => {
                let Some(mut type_) = type_ else {
                    return Ty::Unknown;
                };
                if let Expr::Tuple(tuple) = type_ {
                    match tuple.elts.first() {
                        Some(first) => type_ = first,
                        None => return Ty::Unknown,
                    }
                }
                match engine.eval(type_, &env, depth + 1) {
                    Ty::Class(class) => Ty::Instance(class),
                    _ => Ty::Unknown,
                }
            }
            BindingKind::Import { alias } => {
                let full = alias.name.as_str();
                let module = if alias.asname.is_some() {
                    full
                } else {
                    full.split('.').next().unwrap_or(full)
                };
                engine.resolve_import(
                    self.module,
                    &ImportRef {
                        module: module.to_string(),
                        level: 0,
                        name: None,
                        reexport: false,
                    },
                    depth + 1,
                )
            }
            BindingKind::ImportFrom { import, alias } => engine.resolve_import(
                self.module,
                &ImportRef {
                    module: import
                        .module
                        .as_ref()
                        .map(|m| m.to_string())
                        .unwrap_or_default(),
                    level: import.level,
                    name: Some(alias.name.to_string()),
                    reexport: false,
                },
                depth + 1,
            ),
            BindingKind::Function(function) => {
                let owner = match self.scopes.scopes[binding.lexical].kind {
                    ScopeKind::Class(class) => Some(self.class_ref(class)),
                    _ => None,
                };
                let symbol = owner
                    .as_ref()
                    .and_then(|o| o.info())
                    .and_then(|info| info.member(function.name.as_str()))
                    .filter(|s| matches!(s.detail, Detail::Function(_)))
                    .cloned()
                    .or_else(|| {
                        (binding.scope == 0)
                            .then(|| self.module.get(function.name.as_str()))
                            .flatten()
                            .filter(|s| matches!(s.detail, Detail::Function(_)))
                            .cloned()
                    })
                    .unwrap_or_else(|| {
                        Arc::new(model::function_symbol(
                            function,
                            self.doc,
                            self.module.is_stub,
                        ))
                    });
                Ty::Function(FuncRef {
                    module: self.module.clone(),
                    symbol,
                    owner,
                    receiver: None,
                    bound: false,
                })
            }
            BindingKind::Class(class) => Ty::Class(self.class_ref(class)),
            BindingKind::TypeAlias { value } => match engine.annotation(value, &env, depth + 1) {
                Ty::Instance(class) => Ty::Class(class),
                _ => Ty::Unknown,
            },
            BindingKind::Capture | BindingKind::TypeParam => Ty::Unknown,
        }
    }
}

impl Names for LocalEnv<'_, '_> {
    fn lookup(&self, engine: &Engine<'_>, name: &str, depth: u8) -> Ty {
        let Some(binding) = self.scopes.binding_for(self.scope, name, self.offset) else {
            // Star imports and builtins.
            return engine.global(self.module, name, depth);
        };
        // Module-level names are in the summary, which applies the same
        // rules to this document as to every other module.
        if binding.scope == 0
            && !matches!(
                binding.kind,
                BindingKind::Loop { .. } | BindingKind::With { .. } | BindingKind::Except { .. }
            )
            && self.module.get(name).is_some()
        {
            return engine.global(self.module, name, depth);
        }
        self.binding_ty(engine, binding, depth)
    }

    fn symbol(
        &self,
        engine: &Engine<'_>,
        name: &str,
        depth: u8,
    ) -> Option<(Arc<Module>, Arc<Symbol>)> {
        match self.scopes.resolve(self.scope, name) {
            Some(0) | None => engine.global_symbol(self.module, name, depth),
            Some(_) => None,
        }
    }

    fn self_class(&self, _engine: &Engine<'_>) -> Option<ClassRef> {
        if let ScopeKind::Class(class) = self.scopes.scopes[self.scope].kind {
            return Some(self.class_ref(class));
        }
        self.scopes
            .method_context(self.scope)
            .map(|(class, _)| self.class_ref(class))
    }

    fn super_class(&self, engine: &Engine<'_>) -> Option<ClassRef> {
        let class = self.self_class(engine)?;
        engine.bases(&class, 0).into_iter().next()
    }
}

/// A parsed annotation string, or `None` when it does not parse.
type ParsedAnnotation = Option<Rc<Parsed<ModExpression>>>;
/// What identifies an import: where it is written, how many dots lead it,
/// and the dotted name.
type ImportKey = (Option<Origin>, u32, String);
/// The symbol that owns a list of type parameters, and their names.
type TypeParams = (Arc<Symbol>, Rc<Vec<String>>);

/// The inference engine for one request.
pub(crate) struct Engine<'i> {
    index: &'i Inner,
    root: Option<PathBuf>,
    env: Arc<PyEnv>,
    steps: Cell<u32>,
    parsed: RefCell<HashMap<String, ParsedAnnotation>>,
    imports: RefCell<HashMap<ImportKey, Option<Arc<Module>>>>,
    type_params: RefCell<HashMap<usize, TypeParams>>,
}

impl<'i> Engine<'i> {
    pub fn new(index: &'i Inner, root: Option<&Path>) -> Self {
        let root = root.map(Path::to_path_buf).or_else(|| index.root());
        let env = index.python_envs.get(root.as_deref());
        Self {
            index,
            root,
            env,
            steps: Cell::new(0),
            parsed: RefCell::new(HashMap::new()),
            imports: RefCell::new(HashMap::new()),
            type_params: RefCell::new(HashMap::new()),
        }
    }

    pub fn root(&self) -> Option<&Path> {
        self.root.as_deref()
    }

    pub fn env(&self) -> &PyEnv {
        &self.env
    }

    /// Account for one evaluation step at `depth`; false when the request
    /// has used up its budget.
    fn enter(&self, depth: u8) -> bool {
        let steps = self.steps.get() + 1;
        self.steps.set(steps);
        depth < MAX_DEPTH && steps < MAX_STEPS
    }

    /// The parsed form of an expression kept as text in a summary.
    fn parse(&self, text: &str) -> Option<Rc<Parsed<ModExpression>>> {
        if let Some(cached) = self.parsed.borrow().get(text) {
            return cached.clone();
        }
        let parsed = parse_expression(text).ok().map(Rc::new);
        self.parsed
            .borrow_mut()
            .insert(text.to_string(), parsed.clone());
        parsed
    }

    // ----- modules ------------------------------------------------------

    /// Load the module at `origin`.
    pub fn load(&self, origin: &Origin, name: &str) -> Option<Arc<Module>> {
        match origin {
            Origin::File(path) => {
                self.index
                    .derive(&self.index.python, path.clone(), path, |text| {
                        Some(model::summarise(text, name, origin.clone()))
                    })
            }
            Origin::Bundled(path) => env::bundled_module(path),
            Origin::Namespace(_) => Some(Arc::new(Module::empty(name, origin.clone()))),
        }
    }

    /// Where the module `name` imported by `from` lives.
    pub fn locate(&self, from: &Module, level: u32, name: &str) -> Option<Origin> {
        if level > 0 {
            return env::resolve_relative(&from.origin, level, name);
        }
        if name.is_empty() {
            return None;
        }
        let first_party = match &from.origin {
            Origin::File(path) => env::first_party_roots(Some(path), self.root()),
            Origin::Namespace(_) => env::first_party_roots(None, self.root()),
            // Bundled stubs only import the standard library.
            Origin::Bundled(_) => Vec::new(),
        };
        env::resolve_absolute(name, &first_party, &self.env)
    }

    /// The module `name` as imported by `from` (`level` leading dots).
    pub fn import_module(&self, from: &Module, level: u32, name: &str) -> Option<Arc<Module>> {
        // Absolute imports of the standard library do not depend on the
        // importer; everything else is remembered per importing module.
        let key = (Some(from.origin.clone()), level, name.to_string());
        if let Some(cached) = self.imports.borrow().get(&key) {
            return cached.clone();
        }
        let module = self.locate(from, level, name).and_then(|origin| {
            let qualified = match &origin {
                Origin::Bundled(path) => env::bundled_name(path),
                _ if level == 0 => name.to_string(),
                _ => {
                    let leaf = name.rsplit('.').next().unwrap_or(name);
                    if leaf.is_empty() {
                        from.name.clone()
                    } else {
                        leaf.to_string()
                    }
                }
            };
            self.load(&origin, &qualified)
        });
        self.imports.borrow_mut().insert(key, module.clone());
        module
    }

    /// The submodule `name` of the package `module`.
    pub fn submodule(&self, module: &Arc<Module>, name: &str) -> Option<Arc<Module>> {
        if !module.origin.is_package_init() {
            return None;
        }
        let origin = match &module.origin {
            Origin::Namespace(dirs) => dirs.iter().find_map(|dir| {
                env::resolve_relative(&Origin::Namespace(vec![dir.clone()]), 1, name)
            })?,
            other => env::resolve_relative(other, 1, name)?,
        };
        self.load(&origin, &format!("{}.{}", module.name, name))
    }

    /// The `builtins` module.
    pub fn builtins(&self) -> Option<Arc<Module>> {
        env::bundled_module("stdlib/builtins.pyi")
    }

    fn builtin_class(&self, name: &str, args: Vec<Ty>) -> Option<ClassRef> {
        let module = self.builtins()?;
        let symbol = module.get(name)?.clone();
        matches!(symbol.detail, Detail::Class(_)).then_some(ClassRef {
            module,
            symbol,
            args,
        })
    }

    /// An instance of the builtin class `name`.
    pub fn builtin_instance(&self, name: &str, args: Vec<Ty>) -> Ty {
        self.builtin_class(name, args)
            .map(Ty::Instance)
            .unwrap_or(Ty::Unknown)
    }

    fn stdlib_class(&self, module: &str, name: &str, args: Vec<Ty>) -> Option<ClassRef> {
        let origin = env::resolve_absolute(module, &[], &PyEnv::default())?;
        let module = self.load(&origin, module)?;
        let (module, symbol) = self.global_symbol(&module, name, 0)?;
        matches!(symbol.detail, Detail::Class(_)).then_some(ClassRef {
            module,
            symbol,
            args,
        })
    }

    // ----- symbols ------------------------------------------------------

    /// The symbol `name` of `module`, looking through `from … import *`.
    pub fn module_symbol(
        &self,
        module: &Arc<Module>,
        name: &str,
        depth: u8,
    ) -> Option<(Arc<Module>, Arc<Symbol>)> {
        if let Some(symbol) = module.get(name) {
            return Some((module.clone(), symbol.clone()));
        }
        if !self.enter(depth) {
            return None;
        }
        for star in &module.star_imports {
            let Some(target) = self.import_module(module, star.level, &star.module) else {
                continue;
            };
            if Arc::ptr_eq(&target, module) {
                continue;
            }
            if let Some((found_in, symbol)) = self.module_symbol(&target, name, depth + 1)
                && self.star_exports(&target, &found_in, &symbol)
            {
                return Some((found_in, symbol));
            }
        }
        None
    }

    /// Whether `from target import *` brings in `symbol` (found in
    /// `found_in`, which is `target` or something it star-imports).
    fn star_exports(&self, target: &Arc<Module>, found_in: &Arc<Module>, symbol: &Symbol) -> bool {
        match &target.all {
            Some(all) => all.iter().any(|n| n == &symbol.name),
            None => !symbol.is_private() && found_in.exports(symbol),
        }
    }

    /// The symbol a module-level `name` of `module` finally refers to,
    /// following `from … import` chains, or the builtin of that name.
    pub fn global_symbol(
        &self,
        module: &Arc<Module>,
        name: &str,
        depth: u8,
    ) -> Option<(Arc<Module>, Arc<Symbol>)> {
        let found = self.module_symbol(module, name, depth).or_else(|| {
            let builtins = self.builtins()?;
            let symbol = builtins.get(name)?.clone();
            Some((builtins, symbol))
        })?;
        self.follow(found, depth)
    }

    /// Follow `from module import name` to the symbol it names.
    pub fn follow(
        &self,
        (module, symbol): (Arc<Module>, Arc<Symbol>),
        depth: u8,
    ) -> Option<(Arc<Module>, Arc<Symbol>)> {
        let Detail::Import(import) = &symbol.detail else {
            return Some((module, symbol));
        };
        let Some(name) = &import.name else {
            return Some((module, symbol));
        };
        if !self.enter(depth) {
            return Some((module, symbol));
        }
        let Some(target) = self.import_module(&module, import.level, &import.module) else {
            return Some((module, symbol));
        };
        match self.module_symbol(&target, name, depth + 1) {
            Some(found)
                if !(Arc::ptr_eq(&found.1, &symbol)
                    || (found.0.origin == module.origin && found.1.name == symbol.name)) =>
            {
                self.follow(found, depth + 1)
            }
            // A submodule, or an import that cannot be followed.
            _ => Some((module, symbol)),
        }
    }

    /// The type of the module-level `name` of `module`, or of the builtin
    /// with that name.
    pub fn global(&self, module: &Arc<Module>, name: &str, depth: u8) -> Ty {
        if let Some((found_in, symbol)) = self.module_symbol(module, name, depth) {
            return self.symbol_ty(&found_in, &symbol, None, None, depth);
        }
        let Some(builtins) = self.builtins() else {
            return Ty::Unknown;
        };
        match builtins.get(name) {
            Some(symbol) => self.symbol_ty(&builtins, &symbol.clone(), None, None, depth),
            None => Ty::Unknown,
        }
    }

    /// What an import statement binds.
    pub fn resolve_import(&self, from: &Arc<Module>, import: &ImportRef, depth: u8) -> Ty {
        if !self.enter(depth) {
            return Ty::Unknown;
        }
        let module = self.import_module(from, import.level, &import.module);
        let Some(name) = &import.name else {
            return module.map(Ty::Module).unwrap_or(Ty::Unknown);
        };
        if let Some(module) = &module
            && !Arc::ptr_eq(module, from)
            && let Some((found_in, symbol)) = self.module_symbol(module, name, depth + 1)
        {
            return self.symbol_ty(&found_in, &symbol, None, None, depth + 1);
        }
        // `from package import submodule`.
        let full = if import.module.is_empty() {
            name.clone()
        } else {
            format!("{}.{name}", import.module)
        };
        self.import_module(from, import.level, &full)
            .map(Ty::Module)
            .unwrap_or(Ty::Unknown)
    }

    /// The type of the value `symbol` is bound to. `owner` is the class
    /// defining it and `receiver` the class it was reached through.
    pub fn symbol_ty(
        &self,
        module: &Arc<Module>,
        symbol: &Arc<Symbol>,
        owner: Option<&ClassRef>,
        receiver: Option<&ClassRef>,
        depth: u8,
    ) -> Ty {
        if !self.enter(depth) {
            return Ty::Unknown;
        }
        match &symbol.detail {
            Detail::Class(_) => Ty::Class(ClassRef {
                module: module.clone(),
                symbol: symbol.clone(),
                args: Vec::new(),
            }),
            Detail::Function(_) => Ty::Function(FuncRef {
                module: module.clone(),
                symbol: symbol.clone(),
                owner: owner.cloned(),
                receiver: receiver.cloned(),
                bound: false,
            }),
            Detail::Import(import) => self.resolve_import(module, import, depth + 1),
            Detail::Variable(variable) => {
                let env = ModuleEnv {
                    module,
                    owner,
                    receiver,
                };
                if variable.is_type_alias {
                    return match variable.value.as_deref() {
                        Some(value) => match self.annotation_text(value, &env, depth + 1) {
                            Ty::Instance(class) => Ty::Class(class),
                            _ => Ty::Unknown,
                        },
                        None => Ty::Unknown,
                    };
                }
                let annotated = match variable.annotation.as_deref() {
                    Some(annotation) => self.annotation_text(annotation, &env, depth + 1),
                    None => Ty::Unknown,
                };
                annotated.or_else(|| match variable.value.as_deref() {
                    Some(value) => self.eval_text(value, &env, depth + 1),
                    None => Ty::Unknown,
                })
            }
        }
    }

    // ----- classes ------------------------------------------------------

    /// The names of the type parameters of `class`, in order.
    pub fn type_params(&self, class: &ClassRef) -> Rc<Vec<String>> {
        let key = Arc::as_ptr(&class.symbol) as usize;
        if let Some((_, cached)) = self.type_params.borrow().get(&key) {
            return cached.clone();
        }
        let params = Rc::new(self.compute_type_params(class));
        self.type_params
            .borrow_mut()
            .insert(key, (class.symbol.clone(), params.clone()));
        params
    }

    fn compute_type_params(&self, class: &ClassRef) -> Vec<String> {
        let Some(info) = class.info() else {
            return Vec::new();
        };
        if !info.type_params.is_empty() {
            return info.type_params.clone();
        }
        let mut explicit: Option<Vec<String>> = None;
        let mut found: Vec<String> = Vec::new();
        for base in &info.bases {
            let Some(parsed) = self.parse(base) else {
                continue;
            };
            let Expr::Subscript(subscript) = parsed.expr() else {
                continue;
            };
            let mut names = Vec::new();
            collect_names(&subscript.slice, &mut names);
            names.retain(|name| self.is_type_variable(&class.module, name));
            let head = model::dotted_name(&subscript.value).unwrap_or_default();
            if matches!(head.rsplit('.').next(), Some("Generic" | "Protocol")) {
                explicit = Some(names);
            } else {
                for name in names {
                    if !found.contains(&name) {
                        found.push(name);
                    }
                }
            }
        }
        explicit.unwrap_or(found)
    }

    /// Whether the module-level `name` of `module` is a `TypeVar` or alike.
    fn is_type_variable(&self, module: &Arc<Module>, name: &str) -> bool {
        let Some((_, symbol)) = self.global_symbol(module, name, MAX_DEPTH - 4) else {
            return false;
        };
        match &symbol.detail {
            Detail::Variable(variable) => variable.value.as_deref().is_some_and(|value| {
                ["TypeVar(", "ParamSpec(", "TypeVarTuple("]
                    .iter()
                    .any(|constructor| value.contains(constructor))
            }),
            _ => false,
        }
    }

    /// The direct base classes of `class`, with their type arguments.
    pub fn bases(&self, class: &ClassRef, depth: u8) -> Vec<ClassRef> {
        let Some(info) = class.info() else {
            return Vec::new();
        };
        if !self.enter(depth) {
            return Vec::new();
        }
        let env = ModuleEnv {
            module: &class.module,
            owner: Some(class),
            receiver: None,
        };
        let mut out = Vec::new();
        for base in &info.bases {
            let Some(parsed) = self.parse(base) else {
                continue;
            };
            // `metaclass=…` and other keywords are not bases; the summary
            // only lists positional arguments, so each one is a base.
            match self.eval(parsed.expr(), &env, depth + 1) {
                Ty::Class(found) if !found.same_class(class) => out.push(found),
                _ => {}
            }
        }
        out
    }

    /// `class` followed by everything it inherits from, nearest first, with
    /// `object` last.
    pub fn mro(&self, class: &ClassRef) -> Vec<ClassRef> {
        let mut out: Vec<ClassRef> = Vec::new();
        let mut object: Option<ClassRef> = None;
        let mut stack = vec![(class.clone(), 0u8)];
        while let Some((current, depth)) = stack.pop() {
            if out.len() >= MAX_MRO {
                break;
            }
            if current.is_builtin("object") {
                object = Some(current);
                continue;
            }
            if out.iter().any(|seen| seen.same_class(&current)) {
                continue;
            }
            let bases = self.bases(&current, depth);
            out.push(current);
            // Depth first, left to right.
            for base in bases.into_iter().rev() {
                stack.push((base, depth.saturating_add(1)));
            }
        }
        if let Some(object) = object.or_else(|| self.builtin_class("object", Vec::new())) {
            out.push(object);
        }
        out
    }

    /// Whether `class` is, or inherits from, the class `name` of the
    /// standard-library module `module`.
    pub fn inherits(&self, class: &ClassRef, module: &str, name: &str) -> bool {
        self.mro(class)
            .iter()
            .any(|c| c.symbol.name == name && c.module.name == module)
    }

    /// The member `name` of `class` or of the nearest base defining it.
    pub fn class_member(&self, class: &ClassRef, name: &str) -> Option<Member> {
        // Most lookups end in the class itself; only then walk the bases.
        if let Some(symbol) = class.info().and_then(|info| info.member(name)) {
            return Some(Member {
                symbol: symbol.clone(),
                module: class.module.clone(),
                owner: Some(class.clone()),
                submodule: None,
            });
        }
        self.mro(class).into_iter().skip(1).find_map(|base| {
            let symbol = base.info()?.member(name)?.clone();
            Some(Member {
                symbol,
                module: base.module.clone(),
                owner: Some(base),
                submodule: None,
            })
        })
    }

    // ----- members ------------------------------------------------------

    /// The member `name` of a value of type `ty`.
    pub fn member(&self, ty: &Ty, name: &str) -> Option<Member> {
        match ty {
            Ty::Unknown => None,
            Ty::Module(module) => {
                if let Some((found_in, symbol)) = self.module_symbol(module, name, 0) {
                    return Some(Member {
                        symbol,
                        module: found_in,
                        owner: None,
                        submodule: None,
                    });
                }
                let submodule = self.submodule(module, name)?;
                Some(Member {
                    symbol: Arc::new(Symbol {
                        name: name.to_string(),
                        detail: Detail::Import(ImportRef {
                            module: submodule.name.clone(),
                            level: 0,
                            name: None,
                            reexport: true,
                        }),
                        doc: submodule.doc.clone(),
                        range: Default::default(),
                        selection: Default::default(),
                    }),
                    module: module.clone(),
                    owner: None,
                    submodule: Some(submodule),
                })
            }
            Ty::Class(class) => self.class_member(class, name).or_else(|| {
                let meta = self.builtin_class("type", Vec::new())?;
                self.class_member(&meta, name)
            }),
            Ty::Instance(class) => self.class_member(class, name),
            Ty::Function(_) => {
                let function = self.builtin_class("function", Vec::new())?;
                self.class_member(&function, name)
            }
        }
    }

    /// Add the members of `class` and of its bases that are not listed yet.
    fn add_class_members(
        &self,
        class: &ClassRef,
        instance: bool,
        seen: &mut std::collections::HashSet<String>,
        out: &mut Vec<Member>,
    ) {
        for base in self.mro(class) {
            let Some(info) = base.info() else {
                continue;
            };
            for symbol in &info.members {
                // Attributes set on `self` do not exist on the class.
                if !instance && matches!(&symbol.detail, Detail::Variable(v) if v.is_instance) {
                    continue;
                }
                if seen.insert(symbol.name.clone()) {
                    out.push(Member {
                        symbol: symbol.clone(),
                        module: base.module.clone(),
                        owner: Some(base.clone()),
                        submodule: None,
                    });
                }
            }
        }
    }

    /// Every member of a value of type `ty`, nearest definition first and
    /// one per name.
    pub fn members(&self, ty: &Ty) -> Vec<Member> {
        let mut out: Vec<Member> = Vec::new();
        let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
        match ty {
            Ty::Unknown => {}
            Ty::Module(module) => {
                let mut visited = vec![module.clone()];
                let mut queue = vec![(module.clone(), true)];
                while let Some((current, direct)) = queue.pop() {
                    for symbol in &current.symbols {
                        let listed = if direct {
                            current.exports(symbol)
                        } else {
                            match &current.all {
                                Some(all) => all.iter().any(|n| n == &symbol.name),
                                None => !symbol.is_private() && current.exports(symbol),
                            }
                        };
                        if listed && seen.insert(symbol.name.clone()) {
                            out.push(Member {
                                symbol: symbol.clone(),
                                module: current.clone(),
                                owner: None,
                                submodule: None,
                            });
                        }
                    }
                    for star in &current.star_imports {
                        if let Some(target) = self.import_module(&current, star.level, &star.module)
                            && !visited.iter().any(|v| Arc::ptr_eq(v, &target))
                            && visited.len() < 64
                        {
                            visited.push(target.clone());
                            queue.push((target, false));
                        }
                    }
                }
                for name in env::submodules(&module.origin) {
                    if seen.contains(&name) {
                        continue;
                    }
                    if let Some(member) = self.member(ty, &name) {
                        seen.insert(name);
                        out.push(member);
                    }
                }
            }
            Ty::Class(class) => {
                self.add_class_members(class, false, &mut seen, &mut out);
                if let Some(meta) = self.builtin_class("type", Vec::new()) {
                    self.add_class_members(&meta, true, &mut seen, &mut out);
                }
            }
            Ty::Instance(class) => self.add_class_members(class, true, &mut seen, &mut out),
            Ty::Function(_) => {
                if let Some(function) = self.builtin_class("function", Vec::new()) {
                    self.add_class_members(&function, true, &mut seen, &mut out);
                }
            }
        }
        out
    }

    /// The type of `receiver.<member>`.
    pub fn member_ty(&self, receiver: &Ty, member: &Member, depth: u8) -> Ty {
        if !self.enter(depth) {
            return Ty::Unknown;
        }
        if let Some(submodule) = &member.submodule {
            return Ty::Module(submodule.clone());
        }
        let receiver_class = match receiver {
            Ty::Class(class) | Ty::Instance(class) => Some(class),
            _ => None,
        };
        match &member.symbol.detail {
            Detail::Function(function) => {
                let func = FuncRef {
                    module: member.module.clone(),
                    symbol: member.symbol.clone(),
                    owner: member.owner.clone(),
                    receiver: receiver_class.cloned(),
                    bound: match receiver {
                        Ty::Instance(_) => !function.is_static(),
                        Ty::Class(_) => {
                            function.is_classmethod()
                                || matches!(
                                    member.symbol.name.as_str(),
                                    "__new__" | "__init_subclass__" | "__class_getitem__"
                                )
                        }
                        _ => false,
                    },
                };
                if function.is_property() && matches!(receiver, Ty::Instance(_)) {
                    return self.returns(&func, depth + 1);
                }
                Ty::Function(func)
            }
            Detail::Variable(variable) => {
                // Members of an enumeration are instances of it.
                if let (Ty::Class(class), Some(owner)) = (receiver, &member.owner)
                    && !variable.is_instance
                    && variable.annotation.is_none()
                    && !member.symbol.is_private()
                    && owner.same_class(class)
                    && self.inherits(class, "enum", "Enum")
                {
                    return Ty::Instance(class.clone());
                }
                self.symbol_ty(
                    &member.module,
                    &member.symbol,
                    member.owner.as_ref(),
                    receiver_class,
                    depth + 1,
                )
            }
            _ => self.symbol_ty(
                &member.module,
                &member.symbol,
                member.owner.as_ref(),
                receiver_class,
                depth + 1,
            ),
        }
    }

    /// The type of `base.name`.
    pub fn attribute(&self, base: &Ty, name: &str, depth: u8) -> Ty {
        match self.member(base, name) {
            Some(member) => self.member_ty(base, &member, depth),
            None => Ty::Unknown,
        }
    }

    // ----- calls --------------------------------------------------------

    /// What calling a function returns, from its annotation.
    pub fn returns(&self, function: &FuncRef, depth: u8) -> Ty {
        if !self.enter(depth) {
            return Ty::Unknown;
        }
        let Some(info) = function.info() else {
            return Ty::Unknown;
        };
        let env = ModuleEnv {
            module: &function.module,
            owner: function.owner.as_ref(),
            receiver: function.receiver.as_ref(),
        };
        // The first overload that says something wins.
        let result = info
            .signatures
            .iter()
            .filter_map(|s| s.returns.as_deref())
            .map(|returns| self.annotation_text(returns, &env, depth + 1))
            .find(|ty| !ty.is_unknown())
            .unwrap_or(Ty::Unknown);
        if info.is_async {
            return self
                .stdlib_class(
                    "typing",
                    "Coroutine",
                    vec![Ty::Unknown, Ty::Unknown, result],
                )
                .map(Ty::Instance)
                .unwrap_or(Ty::Unknown);
        }
        result
    }

    /// The signatures a call to `callee` is checked against, and whether the
    /// first parameter is already bound.
    pub fn signatures(&self, callee: &Ty) -> Option<(FuncRef, bool)> {
        match callee {
            Ty::Function(function) => Some((function.clone(), function.bound)),
            Ty::Class(class) => {
                // `__init__`, unless only `object` has one; then `__new__`.
                for name in ["__init__", "__new__"] {
                    if let Some(member) = self.class_member(class, name)
                        && member
                            .owner
                            .as_ref()
                            .is_some_and(|owner| !owner.is_builtin("object"))
                        && matches!(member.symbol.detail, Detail::Function(_))
                    {
                        return Some((
                            FuncRef {
                                module: member.module,
                                symbol: member.symbol,
                                owner: member.owner,
                                receiver: Some(class.clone()),
                                bound: true,
                            },
                            true,
                        ));
                    }
                }
                None
            }
            Ty::Instance(_) => {
                let member = self.member(callee, "__call__")?;
                match self.member_ty(callee, &member, 0) {
                    Ty::Function(function) => Some((function, true)),
                    _ => None,
                }
            }
            _ => None,
        }
    }

    /// The fields a dataclass-like class takes as constructor arguments,
    /// when `class` has no `__init__` of its own.
    pub fn synthesized_init(&self, class: &ClassRef) -> Option<Signature> {
        let dataclass_like = self.mro(class).iter().any(|c| {
            c.info().is_some_and(|info| {
                info.decorators
                    .iter()
                    .any(|d| matches!(d.rsplit('.').next(), Some("dataclass" | "define" | "attrs")))
            }) || matches!(
                c.symbol.name.as_str(),
                "NamedTuple" | "TypedDict" | "BaseModel"
            )
        });
        if !dataclass_like {
            return None;
        }
        let mut params = Vec::new();
        for base in self.mro(class).iter().rev() {
            let Some(info) = base.info() else {
                continue;
            };
            if base.module.is_stub && base.module.name != class.module.name {
                continue;
            }
            for member in &info.members {
                let Detail::Variable(variable) = &member.detail else {
                    continue;
                };
                let Some(annotation) = &variable.annotation else {
                    continue;
                };
                if variable.is_instance || annotation.starts_with("ClassVar") {
                    continue;
                }
                params.retain(|p: &model::Param| p.name != member.name);
                params.push(model::Param {
                    name: member.name.clone(),
                    annotation: Some(annotation.clone()),
                    default: variable.value.clone(),
                    kind: ParamKind::Positional,
                });
            }
        }
        Some(Signature {
            params,
            returns: None,
        })
    }

    /// The result of calling a value of type `callee`.
    pub fn call(&self, callee: &Ty, depth: u8) -> Ty {
        if !self.enter(depth) {
            return Ty::Unknown;
        }
        match callee {
            Ty::Class(class) => Ty::Instance(class.clone()),
            Ty::Function(function) => self.returns(function, depth + 1),
            Ty::Instance(_) => match self.member(callee, "__call__") {
                Some(member) => match self.member_ty(callee, &member, depth + 1) {
                    Ty::Function(function) => self.returns(&function, depth + 1),
                    _ => Ty::Unknown,
                },
                None => Ty::Unknown,
            },
            _ => Ty::Unknown,
        }
    }

    /// The result of calling the method `name` of `receiver`.
    fn call_method(&self, receiver: &Ty, name: &str, depth: u8) -> Ty {
        match self.member(receiver, name) {
            Some(member) => match self.member_ty(receiver, &member, depth + 1) {
                Ty::Function(function) => self.returns(&function, depth + 1),
                _ => Ty::Unknown,
            },
            None => Ty::Unknown,
        }
    }

    /// The type of the items produced by iterating `iterable`.
    pub fn element(&self, iterable: &Ty, depth: u8) -> Ty {
        if !self.enter(depth) {
            return Ty::Unknown;
        }
        let Ty::Instance(class) = iterable else {
            return Ty::Unknown;
        };
        let iterator = self.call_method(iterable, "__iter__", depth + 1);
        let item = self.call_method(&iterator, "__next__", depth + 1);
        item.or_else(|| class.args.first().cloned().unwrap_or(Ty::Unknown))
    }

    /// What `with manager as name` binds.
    pub fn entered(&self, manager: &Ty, depth: u8) -> Ty {
        if !self.enter(depth) {
            return Ty::Unknown;
        }
        let entered = self.call_method(manager, "__enter__", depth + 1);
        if !entered.is_unknown() {
            return entered;
        }
        let entered = self.call_method(manager, "__aenter__", depth + 1);
        if !entered.is_unknown() {
            return self.awaited(&entered, depth + 1);
        }
        // Without an annotated `__enter__`, "returns itself" is the best bet.
        manager.clone()
    }

    /// The result of awaiting a value of type `awaitable`.
    pub fn awaited(&self, awaitable: &Ty, depth: u8) -> Ty {
        if !self.enter(depth) {
            return Ty::Unknown;
        }
        let Ty::Instance(class) = awaitable else {
            return Ty::Unknown;
        };
        if matches!(class.name(), "Coroutine" | "Awaitable" | "Future" | "Task")
            && let Some(last) = class.args.last()
        {
            return last.clone();
        }
        match self.call_method(awaitable, "__await__", depth + 1) {
            Ty::Instance(generator) => generator.args.last().cloned().unwrap_or(Ty::Unknown),
            _ => Ty::Unknown,
        }
    }

    // ----- expressions --------------------------------------------------

    /// Evaluate expression source kept in a summary.
    pub fn eval_text(&self, text: &str, env: &dyn Names, depth: u8) -> Ty {
        match self.parse(text) {
            Some(parsed) => self.eval(parsed.expr(), env, depth),
            None => Ty::Unknown,
        }
    }

    /// Evaluate annotation source kept in a summary.
    pub fn annotation_text(&self, text: &str, env: &dyn Names, depth: u8) -> Ty {
        match self.parse(text) {
            Some(parsed) => self.annotation(parsed.expr(), env, depth),
            None => Ty::Unknown,
        }
    }

    /// The type of the value of `expr`.
    pub fn eval(&self, expr: &Expr, env: &dyn Names, depth: u8) -> Ty {
        if !self.enter(depth) {
            return Ty::Unknown;
        }
        let depth = depth + 1;
        match expr {
            Expr::Name(name) => env.lookup(self, name.id.as_str(), depth),
            Expr::Attribute(attribute) => {
                let base = self.eval(&attribute.value, env, depth);
                self.attribute(&base, attribute.attr.as_str(), depth)
            }
            Expr::Call(call) => self.eval_call(call, env, depth),
            Expr::StringLiteral(_) | Expr::FString(_) => self.builtin_instance("str", Vec::new()),
            Expr::TString(_) => self
                .stdlib_class("string.templatelib", "Template", Vec::new())
                .map(Ty::Instance)
                .unwrap_or(Ty::Unknown),
            Expr::BytesLiteral(_) => self.builtin_instance("bytes", Vec::new()),
            Expr::NumberLiteral(number) => self.builtin_instance(
                match number.value {
                    Number::Int(_) => "int",
                    Number::Float(_) => "float",
                    Number::Complex { .. } => "complex",
                },
                Vec::new(),
            ),
            Expr::BooleanLiteral(_) | Expr::Compare(_) => self.builtin_instance("bool", Vec::new()),
            Expr::List(list) => {
                let item = list.elts.first().map(|e| self.eval(e, env, depth));
                self.builtin_instance("list", item.into_iter().collect())
            }
            Expr::ListComp(_) => self.builtin_instance("list", Vec::new()),
            Expr::Tuple(tuple) => {
                let items = tuple
                    .elts
                    .iter()
                    .take(8)
                    .map(|e| self.eval(e, env, depth))
                    .collect();
                self.builtin_instance("tuple", items)
            }
            Expr::Dict(dict) => {
                let args = match dict.items.first() {
                    Some(item) => vec![
                        item.key
                            .as_ref()
                            .map(|k| self.eval(k, env, depth))
                            .unwrap_or(Ty::Unknown),
                        self.eval(&item.value, env, depth),
                    ],
                    None => Vec::new(),
                };
                self.builtin_instance("dict", args)
            }
            Expr::DictComp(_) => self.builtin_instance("dict", Vec::new()),
            Expr::Set(set) => {
                let item = set.elts.first().map(|e| self.eval(e, env, depth));
                self.builtin_instance("set", item.into_iter().collect())
            }
            Expr::SetComp(_) => self.builtin_instance("set", Vec::new()),
            Expr::Subscript(subscript) => {
                let base = self.eval(&subscript.value, env, depth);
                match &base {
                    // A generic alias used as a value: `list[int]`.
                    Ty::Class(class) => {
                        let mut class = class.clone();
                        class.args = self.type_arguments(&subscript.slice, env, depth);
                        Ty::Class(class)
                    }
                    Ty::Instance(class) => {
                        // A constant index into a tuple of known items.
                        if class.is_builtin("tuple")
                            && let Expr::NumberLiteral(number) = subscript.slice.as_ref()
                            && let Number::Int(index) = &number.value
                            && let Some(index) = index.as_usize()
                            && let Some(item) = class.args.get(index)
                        {
                            return item.clone();
                        }
                        if matches!(subscript.slice.as_ref(), Expr::Slice(_)) {
                            return base;
                        }
                        self.call_method(&base, "__getitem__", depth)
                    }
                    _ => Ty::Unknown,
                }
            }
            Expr::BinOp(binary) => {
                let left = self.eval(&binary.left, env, depth);
                if left.is_unknown() {
                    return Ty::Unknown;
                }
                let method = match binary.op {
                    Operator::Add => "__add__",
                    Operator::Sub => "__sub__",
                    Operator::Mult => "__mul__",
                    Operator::MatMult => "__matmul__",
                    Operator::Div => "__truediv__",
                    Operator::Mod => "__mod__",
                    Operator::Pow => "__pow__",
                    Operator::LShift => "__lshift__",
                    Operator::RShift => "__rshift__",
                    Operator::BitOr => "__or__",
                    Operator::BitXor => "__xor__",
                    Operator::BitAnd => "__and__",
                    Operator::FloorDiv => "__floordiv__",
                };
                if !matches!(left, Ty::Instance(_)) {
                    return Ty::Unknown;
                }
                self.call_method(&left, method, depth).or_else(|| {
                    // Same-typed operands of builtin types stay that type.
                    match (&left, self.eval(&binary.right, env, depth)) {
                        (Ty::Instance(a), Ty::Instance(b)) if a.same_class(&b) => left.clone(),
                        _ => Ty::Unknown,
                    }
                })
            }
            Expr::UnaryOp(unary) => match unary.op {
                UnaryOp::Not => self.builtin_instance("bool", Vec::new()),
                _ => self.eval(&unary.operand, env, depth),
            },
            Expr::BoolOp(operation) => operation
                .values
                .iter()
                .map(|value| self.eval(value, env, depth))
                .find(|ty| !ty.is_unknown())
                .unwrap_or(Ty::Unknown),
            Expr::If(conditional) => self
                .eval(&conditional.body, env, depth)
                .or_else(|| self.eval(&conditional.orelse, env, depth)),
            Expr::Await(awaited) => {
                let value = self.eval(&awaited.value, env, depth);
                self.awaited(&value, depth)
            }
            Expr::Named(named) => self.eval(&named.value, env, depth),
            _ => Ty::Unknown,
        }
    }

    fn eval_call(&self, call: &ast::ExprCall, env: &dyn Names, depth: u8) -> Ty {
        // `super()` and friends are recognised by name when the name still
        // means the builtin.
        if let Expr::Name(name) = call.func.as_ref() {
            let builtin = |expected: &str| {
                name.id.as_str() == expected
                    && matches!(
                        env.lookup(self, expected, depth),
                        Ty::Class(c) if c.is_builtin(expected)
                    )
            };
            if builtin("super") {
                return env
                    .super_class(self)
                    .map(Ty::Instance)
                    .unwrap_or(Ty::Unknown);
            }
            if builtin("type")
                && call.arguments.args.len() == 1
                && call.arguments.keywords.is_empty()
            {
                return match self.eval(&call.arguments.args[0], env, depth) {
                    Ty::Instance(class) => Ty::Class(class),
                    _ => Ty::Unknown,
                };
            }
        }
        let callee = self.eval(&call.func, env, depth);
        match &callee {
            Ty::Function(function)
                if function.symbol.name == "cast"
                    && matches!(
                        function.module.name.as_str(),
                        "typing" | "typing_extensions"
                    ) =>
            {
                match call.arguments.args.first() {
                    Some(target) => self.annotation(target, env, depth),
                    None => Ty::Unknown,
                }
            }
            Ty::Class(class) if class.args.is_empty() => {
                // Element types of `list(x)`, `set(x)`, `tuple(x)` and the
                // like follow their argument.
                if matches!(
                    class.name(),
                    "list" | "set" | "frozenset" | "tuple" | "sorted" | "reversed"
                ) && class.module.name == "builtins"
                    && let Some(argument) = call.arguments.args.first()
                {
                    let item = self.element(&self.eval(argument, env, depth), depth);
                    if !item.is_unknown() {
                        let mut class = class.clone();
                        class.args = vec![item];
                        return Ty::Instance(class);
                    }
                }
                Ty::Instance(class.clone())
            }
            _ => self.call(&callee, depth),
        }
    }

    /// The type arguments written in a subscript.
    fn type_arguments(&self, slice: &Expr, env: &dyn Names, depth: u8) -> Vec<Ty> {
        match slice {
            Expr::Tuple(tuple) => tuple
                .elts
                .iter()
                .take(8)
                .map(|e| self.annotation(e, env, depth))
                .collect(),
            other => vec![self.annotation(other, env, depth)],
        }
    }

    /// The type of the values a type expression describes.
    pub fn annotation(&self, expr: &Expr, env: &dyn Names, depth: u8) -> Ty {
        if !self.enter(depth) {
            return Ty::Unknown;
        }
        let depth = depth + 1;
        match expr {
            // A forward reference.
            Expr::StringLiteral(literal) => {
                self.annotation_text(literal.value.to_str(), env, depth)
            }
            Expr::BinOp(binary) if binary.op == Operator::BitOr => self
                .annotation(&binary.left, env, depth)
                .or_else(|| self.annotation(&binary.right, env, depth)),
            Expr::Subscript(subscript) => {
                let head = model::dotted_name(&subscript.value).unwrap_or_default();
                let first = || match subscript.slice.as_ref() {
                    Expr::Tuple(tuple) => tuple.elts.first(),
                    other => Some(other),
                };
                match head.rsplit('.').next().unwrap_or("") {
                    "Optional" | "Annotated" | "Final" | "ClassVar" | "Required"
                    | "NotRequired" | "ReadOnly" | "InitVar" => match first() {
                        Some(inner) => self.annotation(inner, env, depth),
                        None => Ty::Unknown,
                    },
                    "Union" => match subscript.slice.as_ref() {
                        Expr::Tuple(tuple) => tuple
                            .elts
                            .iter()
                            .map(|e| self.annotation(e, env, depth))
                            .find(|ty| !ty.is_unknown())
                            .unwrap_or(Ty::Unknown),
                        other => self.annotation(other, env, depth),
                    },
                    "Literal" => match first() {
                        Some(value) => self.eval(value, env, depth),
                        None => Ty::Unknown,
                    },
                    "Type" | "type" => match first().map(|t| self.annotation(t, env, depth)) {
                        Some(Ty::Instance(class)) => Ty::Class(class),
                        _ => Ty::Unknown,
                    },
                    "TypeGuard" | "TypeIs" => self.builtin_instance("bool", Vec::new()),
                    "Callable" => Ty::Unknown,
                    _ => match self.named_type(&subscript.value, env, depth) {
                        Ty::Instance(mut class) => {
                            class.args = self.type_arguments(&subscript.slice, env, depth);
                            Ty::Instance(class)
                        }
                        other => other,
                    },
                }
            }
            Expr::Name(_) | Expr::Attribute(_) => self.named_type(expr, env, depth),
            _ => Ty::Unknown,
        }
    }

    /// The instance type a (possibly dotted) type name stands for.
    fn named_type(&self, expr: &Expr, env: &dyn Names, depth: u8) -> Ty {
        if let Expr::Name(name) = expr
            && name.id.as_str() == "Self"
            && let Some(class) = env.self_class(self)
        {
            return Ty::Instance(class);
        }
        match self.eval(expr, env, depth) {
            Ty::Class(class) => return Ty::Instance(class),
            // A type parameter that was substituted with its argument.
            Ty::Instance(class) if self.is_substituted(expr, env) => return Ty::Instance(class),
            _ => {}
        }
        // A type alias: a variable whose value is a type expression.
        let aliased = match expr {
            Expr::Name(name) => env.symbol(self, name.id.as_str(), depth),
            Expr::Attribute(attribute) => match self.eval(&attribute.value, env, depth) {
                Ty::Module(module) => self.global_symbol(&module, attribute.attr.as_str(), depth),
                _ => None,
            },
            _ => None,
        };
        let Some((module, symbol)) = aliased else {
            return Ty::Unknown;
        };
        let Detail::Variable(variable) = &symbol.detail else {
            return Ty::Unknown;
        };
        let explicit = variable.is_type_alias
            || variable
                .annotation
                .as_deref()
                .is_some_and(|a| a.ends_with("TypeAlias"));
        if !explicit && variable.annotation.is_some() {
            return Ty::Unknown;
        }
        match variable.value.as_deref() {
            Some(value) if value != "..." => {
                self.annotation_text(value, &ModuleEnv::new(&module), depth + 1)
            }
            _ => Ty::Unknown,
        }
    }

    /// Whether `expr` names a type parameter that `env` replaced with an
    /// argument (so its value is an instance type already).
    fn is_substituted(&self, expr: &Expr, env: &dyn Names) -> bool {
        let Expr::Name(name) = expr else {
            return false;
        };
        env.symbol(self, name.id.as_str(), MAX_DEPTH - 4).is_none()
            && self
                .builtins()
                .is_none_or(|builtins| builtins.get(name.id.as_str()).is_none())
    }

    // ----- presentation -------------------------------------------------

    /// A short rendering of `ty` for hovers: `list[str]`, `type[Foo]`.
    pub fn display(&self, ty: &Ty) -> Option<String> {
        self.display_at(ty, 0)
    }

    fn display_at(&self, ty: &Ty, depth: u8) -> Option<String> {
        if depth > 3 {
            return None;
        }
        match ty {
            Ty::Unknown => None,
            Ty::Module(module) => Some(format!("module {}", module.name)),
            Ty::Class(class) => Some(format!("type[{}]", class.name())),
            Ty::Instance(class) => {
                let args: Vec<String> = class
                    .args
                    .iter()
                    .map(|a| {
                        self.display_at(a, depth + 1)
                            .unwrap_or_else(|| "Any".into())
                    })
                    .collect();
                if args.is_empty() || args.iter().all(|a| a == "Any") {
                    Some(class.name().to_string())
                } else {
                    Some(format!("{}[{}]", class.name(), args.join(", ")))
                }
            }
            Ty::Function(function) => {
                let signature = function.info()?.signature()?;
                Some(signature.label(function.bound).0)
            }
        }
    }
}

/// The names read anywhere inside `expr`.
fn collect_names(expr: &Expr, out: &mut Vec<String>) {
    match expr {
        Expr::Name(name) => {
            let name = name.id.to_string();
            if !out.contains(&name) {
                out.push(name);
            }
        }
        Expr::Tuple(tuple) => tuple.elts.iter().for_each(|e| collect_names(e, out)),
        Expr::List(list) => list.elts.iter().for_each(|e| collect_names(e, out)),
        Expr::Subscript(subscript) => collect_names(&subscript.slice, out),
        Expr::Starred(starred) => collect_names(&starred.value, out),
        _ => {}
    }
}
