// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! Hover, signature help, go to definition, references and rename for
//! Python.

use std::{path::PathBuf, sync::Arc};

use quark_protocol::{
    Location, Pos, Range, TextEdit, WorkspaceEdit,
    lang::{Hover, ParameterInfo, RenameTarget, SignatureHelp, SignatureInfo},
};
use ruff_python_ast::{
    Stmt,
    statement_visitor::{StatementVisitor, walk_stmt},
};
use ruff_text_size::{Ranged, TextRange, TextSize};

use super::{
    Analysis, Cx, env,
    infer::{ClassRef, Engine, FuncRef, Ty},
    is_reserved,
    model::{self, Detail, Module, Origin, Param, ParamKind, Signature, Symbol},
    scope::{Binding, BindingKind, Occurrence, ScopeKind, Scopes},
    syntax::{self, Region},
    text_size,
};
use crate::{
    Source,
    index::Inner,
    util::{hover_markdown, ident_at, is_identifier, location, primary_before, single_file_edit},
};

/// How many attribute accesses are evaluated when looking for the uses of a
/// member.
const MAX_MEMBER_CANDIDATES: usize = 600;

/// What a position refers to.
enum Target<'a> {
    /// Something defined at module or class level of some module.
    Symbol {
        module: Arc<Module>,
        symbol: Arc<Symbol>,
        /// The class defining it, for members.
        owner: Option<ClassRef>,
        /// The value it was reached through, for members.
        receiver: Option<Ty>,
    },
    Module(Arc<Module>),
    /// A name bound inside a function of this document.
    Local(Binding<'a>),
    /// A keyword argument: a parameter of the function being called.
    Parameter {
        function: FuncRef,
        param: Param,
    },
}

struct Found<'a> {
    target: Target<'a>,
    /// The identifier under the cursor.
    range: std::ops::Range<usize>,
}

/// Run `body` with the analysis context of `source`.
fn with_cx<T>(source: &Source<'_>, index: &Inner, body: impl FnOnce(&Cx<'_>) -> T) -> T {
    let file = Analysis::new(source);
    let scopes = Scopes::build(file.parsed.syntax());
    let engine = Engine::new(index, source.root, source.path);
    body(&Cx {
        file: &file,
        scopes: &scopes,
        engine: &engine,
    })
}

/// Collects the import statements containing an offset.
struct ImportFinder<'a> {
    offset: TextSize,
    found: Option<&'a Stmt>,
}

impl<'a> StatementVisitor<'a> for ImportFinder<'a> {
    fn visit_stmt(&mut self, stmt: &'a Stmt) {
        if self.found.is_some() {
            return;
        }
        let range = stmt.range();
        if !(range.start() <= self.offset && self.offset <= range.end()) {
            return;
        }
        match stmt {
            Stmt::Import(_) | Stmt::ImportFrom(_) => self.found = Some(stmt),
            other => walk_stmt(self, other),
        }
    }
}

/// The dotted prefix of `name` (which starts at `start`) up to and including
/// the segment containing `offset`, with that segment's range.
fn dotted_segment(
    name: &str,
    start: usize,
    offset: usize,
) -> Option<(String, std::ops::Range<usize>)> {
    let mut at = start;
    let mut path = String::new();
    for segment in name.split('.') {
        let end = at + segment.len();
        if !path.is_empty() {
            path.push('.');
        }
        path.push_str(segment);
        if at <= offset && offset <= end && !segment.is_empty() {
            return Some((path, at..end));
        }
        at = end + 1;
    }
    None
}

/// What the module part or an original name of an import statement at
/// `offset` refers to.
fn import_target<'a>(cx: &Cx<'a>, offset: usize) -> Option<Found<'a>> {
    let mut finder = ImportFinder {
        offset: text_size(offset),
        found: None,
    };
    finder.visit_body(&cx.file.parsed.syntax().body);
    let current = &cx.file.module;
    let touches =
        |range: TextRange| range.start().to_usize() <= offset && offset <= range.end().to_usize();
    match finder.found? {
        Stmt::Import(import) => {
            let alias = import.names.iter().find(|a| touches(a.name.range))?;
            let (path, range) = dotted_segment(
                alias.name.as_str(),
                alias.name.range.start().to_usize(),
                offset,
            )?;
            let module = cx.engine.import_module(current, 0, &path)?;
            Some(Found {
                target: Target::Module(module),
                range,
            })
        }
        Stmt::ImportFrom(import) => {
            if let Some(module) = &import.module
                && touches(module.range)
            {
                let (path, range) =
                    dotted_segment(module.as_str(), module.range.start().to_usize(), offset)?;
                let module = cx.engine.import_module(current, import.level, &path)?;
                return Some(Found {
                    target: Target::Module(module),
                    range,
                });
            }
            // The original name of `from m import name as alias`.
            let alias = import
                .names
                .iter()
                .find(|a| a.asname.is_some() && touches(a.name.range))?;
            let module_name = import.module.as_ref().map(|m| m.as_str()).unwrap_or("");
            let target = imported_name(
                cx.engine,
                current,
                import.level,
                module_name,
                alias.name.as_str(),
            )?;
            Some(Found {
                target,
                range: alias.name.range.start().to_usize()..alias.name.range.end().to_usize(),
            })
        }
        _ => None,
    }
}

/// What `from module import name` names: a symbol of the module or one of
/// its submodules.
fn imported_name<'a>(
    engine: &Engine<'_>,
    from: &Arc<Module>,
    level: u32,
    module: &str,
    name: &str,
) -> Option<Target<'a>> {
    if let Some(target) = engine.import_module(from, level, module)
        && let Some(found) = engine.module_symbol(&target, name, 0)
        && let Some((module, symbol)) = engine.follow(found, 0)
    {
        return Some(symbol_target(engine, module, symbol, None));
    }
    let full = if module.is_empty() {
        name.to_string()
    } else {
        format!("{module}.{name}")
    };
    engine.import_module(from, level, &full).map(Target::Module)
}

/// The target for a summary symbol, following imports to what they name.
fn symbol_target<'a>(
    engine: &Engine<'_>,
    module: Arc<Module>,
    symbol: Arc<Symbol>,
    owner: Option<ClassRef>,
) -> Target<'a> {
    if let Detail::Import(import) = &symbol.detail {
        match &import.name {
            None => {
                if let Some(target) = engine.import_module(&module, import.level, &import.module) {
                    return Target::Module(target);
                }
            }
            Some(name) => {
                if let Some(target) =
                    imported_name(engine, &module, import.level, &import.module, name)
                {
                    return target;
                }
            }
        }
    }
    Target::Symbol {
        module,
        symbol,
        owner,
        receiver: None,
    }
}

/// The target a binding of this document stands for.
fn binding_target<'a>(cx: &Cx<'a>, binding: &Binding<'a>) -> Target<'a> {
    let file = cx.file;
    let env = cx.env(binding.range.start().to_usize());
    let flow_bound = matches!(
        binding.kind,
        BindingKind::Loop { .. } | BindingKind::With { .. } | BindingKind::Except { .. }
    );
    if binding.scope == 0
        && !flow_bound
        && let Some(symbol) = file.module.get(binding.name)
    {
        return symbol_target(cx.engine, file.module.clone(), symbol.clone(), None);
    }
    let class_scope = match cx.scopes.scopes[binding.scope].kind {
        ScopeKind::Class(class) => Some(env.class_ref(class)),
        _ => None,
    };
    match binding.kind {
        BindingKind::Import { alias } => {
            let full = alias.name.as_str();
            let name = if alias.asname.is_some() {
                full
            } else {
                full.split('.').next().unwrap_or(full)
            };
            match cx.engine.import_module(&file.module, 0, name) {
                Some(module) => Target::Module(module),
                None => Target::Local(*binding),
            }
        }
        BindingKind::ImportFrom { import, alias } => imported_name(
            cx.engine,
            &file.module,
            import.level,
            import.module.as_ref().map(|m| m.as_str()).unwrap_or(""),
            alias.name.as_str(),
        )
        .unwrap_or(Target::Local(*binding)),
        BindingKind::Class(class) => Target::Symbol {
            module: file.module.clone(),
            symbol: env.class_ref(class).symbol,
            owner: None,
            receiver: None,
        },
        BindingKind::Function(function) => {
            let symbol = class_scope
                .as_ref()
                .and_then(|class| class.info())
                .and_then(|info| info.member(binding.name))
                .filter(|s| matches!(s.detail, Detail::Function(_)))
                .cloned()
                .unwrap_or_else(|| {
                    Arc::new(model::function_symbol(
                        function,
                        &file.doc,
                        file.module.is_stub,
                    ))
                });
            Target::Symbol {
                module: file.module.clone(),
                symbol,
                owner: class_scope,
                receiver: None,
            }
        }
        _ => {
            if let Some(class) = class_scope
                && let Some(member) = class.info().and_then(|info| info.member(binding.name))
            {
                return Target::Symbol {
                    module: file.module.clone(),
                    symbol: member.clone(),
                    owner: Some(class),
                    receiver: None,
                };
            }
            Target::Local(*binding)
        }
    }
}

/// Resolve what the identifier at `offset` refers to.
fn target_at<'a>(cx: &Cx<'a>, offset: usize) -> Option<Found<'a>> {
    let file = cx.file;
    let text = file.source.text;
    let (start, end) = ident_at(text, offset, false)?;
    let word = &text[start..end];
    if is_reserved(word) {
        return None;
    }
    let tokens = file.tokens();
    if syntax::region_at(tokens, text, text_size(start + 1)) != Region::Code {
        return None;
    }
    if let Some(found) = import_target(cx, offset) {
        return Some(found);
    }
    let bytes = text.as_bytes();
    // A member access.
    if start > 0 && bytes[start - 1] == b'.' && !(start > 1 && bytes[start - 2] == b'.') {
        let receiver_range = primary_before(text, start - 1, false)?;
        let receiver = cx.ty_of(receiver_range, start);
        let member = cx.engine.member(&receiver, word)?;
        let target = match member.submodule {
            Some(module) => Target::Module(module),
            None if member.owner.is_none() => {
                symbol_target(cx.engine, member.module, member.symbol, None)
            }
            None => Target::Symbol {
                module: member.module,
                symbol: member.symbol,
                owner: member.owner,
                receiver: Some(receiver),
            },
        };
        return Some(Found {
            target,
            range: start..end,
        });
    }
    // A keyword argument names a parameter of the callee.
    let after = text[end..].trim_start();
    if after.starts_with('=')
        && !after.starts_with("==")
        && let Some(site) = syntax::call_site(tokens, text, text_size(end))
        && site.keyword.as_deref() == Some(word)
        && cx.scopes.occurrence_at(text_size(start)).is_none()
    {
        let callee = cx.ty_of(site.callee.clone(), start);
        if let Some((function, _)) = cx.engine.signatures(&callee)
            && let Some(param) = function.info().and_then(|info| {
                info.signatures
                    .iter()
                    .flat_map(|s| s.params.iter())
                    .find(|p| p.name == word)
                    .cloned()
            })
        {
            return Some(Found {
                target: Target::Parameter { function, param },
                range: start..end,
            });
        }
        return None;
    }
    // A name.
    let at = text_size(offset.clamp(start, end));
    let scope = cx.scopes.scope_at(at, &file.doc);
    let binding = match cx.scopes.occurrence_at(at) {
        Some(Occurrence::Binding(index)) => Some(cx.scopes.bindings[index]),
        Some(Occurrence::Use(index)) => {
            let usage = cx.scopes.uses[index];
            cx.scopes
                .binding_for(usage.lexical, usage.name, usage.range.start())
                .copied()
        }
        // Not a name the tree knows (error recovery dropped it): go by text.
        None => cx.scopes.binding_for(scope, word, at).copied(),
    };
    let target = match binding {
        Some(binding) => binding_target(cx, &binding),
        None => {
            // Star imports and builtins.
            let found = cx.engine.global_symbol(&file.module, word, 0)?;
            symbol_target(cx.engine, found.0, found.1, None)
        }
    };
    Some(Found {
        target,
        range: start..end,
    })
}

/// The code line and the documentation that describe a symbol.
fn describe_symbol(
    engine: &Engine<'_>,
    module: &Arc<Module>,
    symbol: &Arc<Symbol>,
    owner: Option<&ClassRef>,
    receiver: Option<&Ty>,
) -> (String, Option<String>) {
    let name = &symbol.name;
    let receiver_class = match receiver {
        Some(Ty::Class(class) | Ty::Instance(class)) => Some(class),
        _ => None,
    };
    match &symbol.detail {
        Detail::Function(function) => {
            if function.is_property() {
                let returns = function.signature().and_then(|s| s.returns.clone());
                let code = match returns {
                    Some(returns) => format!("(property) {name}: {returns}"),
                    None => format!("(property) {name}"),
                };
                return (code, symbol.doc.clone());
            }
            let keyword = if function.is_async {
                "async def"
            } else {
                "def"
            };
            let mut lines: Vec<String> = function
                .signatures
                .iter()
                .take(6)
                .map(|s| format!("{keyword} {name}{}", s.label(false).0))
                .collect();
            if function.signatures.len() > 6 {
                lines.push(format!(
                    "# … {} more overloads",
                    function.signatures.len() - 6
                ));
            }
            if owner.is_some()
                && let Some(first) = lines.first_mut()
            {
                *first = format!("(method) {first}");
            }
            (lines.join("\n"), symbol.doc.clone())
        }
        Detail::Class(class) => {
            let code = if class.bases.is_empty() {
                format!("class {name}")
            } else {
                format!("class {name}({})", class.bases.join(", "))
            };
            let doc = symbol
                .doc
                .clone()
                .or_else(|| class.member("__init__").and_then(|init| init.doc.clone()));
            (code, doc)
        }
        Detail::Variable(variable) => {
            if variable.is_type_alias {
                let value = variable.value.as_deref().unwrap_or("…");
                return (format!("(type alias) {name} = {value}"), None);
            }
            let ty = variable.annotation.clone().or_else(|| {
                let ty = engine.symbol_ty(module, symbol, owner, receiver_class, 0);
                engine.display(&ty)
            });
            let label = if owner.is_some() {
                "(attribute)"
            } else if model::is_constant_name(name) {
                "(constant)"
            } else {
                "(variable)"
            };
            let mut code = format!("{label} {name}");
            if let Some(ty) = ty {
                code.push_str(": ");
                code.push_str(&ty);
            }
            if model::is_constant_name(name)
                && let Some(value) = &variable.value
                && value.chars().count() <= 40
            {
                code.push_str(" = ");
                code.push_str(value);
            }
            (code, None)
        }
        Detail::Import(import) => {
            let code = match &import.name {
                Some(imported) => format!(
                    "(import) from {}{} import {imported}",
                    ".".repeat(import.level as usize),
                    import.module
                ),
                None => format!("(module) {}", import.module),
            };
            (code, symbol.doc.clone())
        }
    }
}

/// Documentation and type information for the symbol at `pos`.
pub(crate) fn hover(source: &Source<'_>, pos: Pos, index: &Inner) -> Option<Hover> {
    with_cx(source, index, |cx| {
        let offset = cx.file.offset(pos);
        let found = target_at(cx, offset)?;
        let (code, doc) = match &found.target {
            Target::Symbol {
                module,
                symbol,
                owner,
                receiver,
            } => describe_symbol(cx.engine, module, symbol, owner.as_ref(), receiver.as_ref()),
            Target::Module(module) => (format!("(module) {}", module.name), module.doc.clone()),
            Target::Local(binding) => {
                let env = cx.env(binding.range.start().to_usize());
                let annotation = match binding.kind {
                    BindingKind::Parameter { parameter, .. } => parameter.annotation.as_deref(),
                    BindingKind::Variable { annotation, .. } => annotation,
                    _ => None,
                };
                let ty = annotation
                    .map(|a| {
                        let range = a.range();
                        model::compact(
                            source
                                .text
                                .get(range.start().to_usize()..range.end().to_usize())
                                .unwrap_or(""),
                        )
                    })
                    .filter(|t| !t.is_empty())
                    .or_else(|| cx.engine.display(&env.binding_ty(cx.engine, binding, 0)));
                let label = match binding.kind {
                    BindingKind::Parameter { .. } => "(parameter)",
                    BindingKind::TypeParam => "(type parameter)",
                    BindingKind::Import { .. } | BindingKind::ImportFrom { .. } => "(import)",
                    _ if model::is_constant_name(binding.name) => "(constant)",
                    _ => "(variable)",
                };
                let code = match ty {
                    Some(ty) => format!("{label} {}: {ty}", binding.name),
                    None => format!("{label} {}", binding.name),
                };
                (code, None)
            }
            Target::Parameter { param, .. } => {
                let mut code = format!("(parameter) {}", param.name);
                if let Some(annotation) = &param.annotation {
                    code.push_str(": ");
                    code.push_str(annotation);
                }
                if let Some(default) = &param.default {
                    code.push_str(" = ");
                    code.push_str(default);
                }
                (code, None)
            }
        };
        Some(Hover {
            crate_update: None,
            contents: hover_markdown("python", &code, doc.as_deref()),
            range: Some(cx.file.doc.range(found.range.start, found.range.end)),
        })
    })
}

/// The file to open for `module`.
fn module_file(module: &Module) -> Option<PathBuf> {
    match &module.origin {
        Origin::File(path) => Some(path.clone()),
        Origin::Bundled(path) => env::bundled_file(path),
        Origin::Namespace(_) => None,
    }
}

/// Where the symbol at `pos` is defined.
pub(crate) fn definition(source: &Source<'_>, pos: Pos, index: &Inner) -> Vec<Location> {
    with_cx(source, index, |cx| {
        let offset = cx.file.offset(pos);
        let Some(found) = target_at(cx, offset) else {
            return Vec::new();
        };
        let symbol_location = |module: &Module, symbol: &Symbol| {
            // The document being edited is located by its own path, which
            // may differ in spelling from the resolved one.
            let path = if module.origin == cx.file.module.origin {
                Some(source.path.to_path_buf())
            } else {
                module_file(module)
            };
            path.map(|path| location(&path, symbol.selection))
        };
        let found_location = match &found.target {
            Target::Symbol { module, symbol, .. } => symbol_location(module, symbol),
            Target::Module(module) => {
                module_file(module).map(|path| location(&path, Range::default()))
            }
            Target::Local(binding) => {
                // The first binding is the declaration.
                let first = cx
                    .scopes
                    .bindings_of(binding.scope, binding.name)
                    .first()
                    .map(|&i| cx.scopes.bindings[i].range)
                    .unwrap_or(binding.range);
                Some(location(source.path, cx.file.range(first)))
            }
            Target::Parameter { function, .. } => {
                symbol_location(&function.module, &function.symbol)
            }
        };
        found_location.into_iter().collect()
    })
}

/// The signature of the call `pos` is inside of.
pub(crate) fn signature_help(
    source: &Source<'_>,
    pos: Pos,
    index: &Inner,
) -> Option<SignatureHelp> {
    with_cx(source, index, |cx| {
        let text = source.text;
        let offset = cx.file.offset(pos);
        let tokens = cx.file.tokens();
        if syntax::region_at(tokens, text, text_size(offset)) == Region::Comment {
            return None;
        }
        let site = syntax::call_site(tokens, text, text_size(offset))?;
        let callee = cx.ty_of(site.callee.clone(), site.open);
        let (name, signatures, bound, doc): (String, Vec<Signature>, bool, Option<String>) =
            match cx.engine.signatures(&callee) {
                Some((function, bound)) => {
                    let info = function.info()?;
                    let (name, doc) = match &callee {
                        Ty::Class(class) => (
                            class.name().to_string(),
                            function
                                .symbol
                                .doc
                                .clone()
                                .or_else(|| class.symbol.doc.clone()),
                        ),
                        _ => (function.symbol.name.clone(), function.symbol.doc.clone()),
                    };
                    (name, info.signatures.clone(), bound, doc)
                }
                None => match &callee {
                    Ty::Class(class) => (
                        class.name().to_string(),
                        vec![cx.engine.synthesized_init(class).unwrap_or_default()],
                        false,
                        class.symbol.doc.clone(),
                    ),
                    _ => return None,
                },
            };
        if signatures.is_empty() {
            return None;
        }
        let prefix = name.chars().count() as u32;
        let mut infos = Vec::new();
        let mut actives: Vec<Option<u32>> = Vec::new();
        for signature in &signatures {
            let (label, ranges) = signature.label(bound);
            let listed: Vec<&Param> = signature
                .params
                .iter()
                .skip(usize::from(
                    bound
                        && signature.params.first().is_some_and(|p| {
                            matches!(p.kind, ParamKind::Positional | ParamKind::PositionalOnly)
                        }),
                ))
                .collect();
            let active = match &site.keyword {
                Some(keyword) => listed
                    .iter()
                    .position(|p| &p.name == keyword && p.kind != ParamKind::PositionalOnly)
                    .or_else(|| listed.iter().position(|p| p.kind == ParamKind::KwArgs)),
                None if site.keywords_only => None,
                None => {
                    let positional: Vec<usize> = listed
                        .iter()
                        .enumerate()
                        .filter(|(_, p)| {
                            matches!(p.kind, ParamKind::Positional | ParamKind::PositionalOnly)
                        })
                        .map(|(i, _)| i)
                        .collect();
                    positional
                        .get(site.index)
                        .copied()
                        .or_else(|| listed.iter().position(|p| p.kind == ParamKind::VarArgs))
                }
            };
            actives.push(active.map(|a| a as u32));
            infos.push(SignatureInfo {
                label: format!("{name}{label}"),
                documentation: doc.clone(),
                parameters: ranges
                    .iter()
                    .map(|(_, start, end)| ParameterInfo {
                        start: start + prefix,
                        end: end + prefix,
                        documentation: None,
                    })
                    .collect(),
            });
        }
        // Prefer the first overload that has a place for this argument.
        let active_signature = actives.iter().position(Option::is_some).unwrap_or(0);
        Some(SignatureHelp {
            active_parameter: actives[active_signature],
            active_signature: active_signature as u32,
            signatures: infos,
        })
    })
}

/// The occurrences of the variable or member at a position.
struct Occurrences<'a> {
    /// The identifier under the cursor.
    range: std::ops::Range<usize>,
    name: String,
    ranges: Vec<TextRange>,
    /// The bindings among `ranges`, which decide how a rename is written.
    bindings: Vec<Binding<'a>>,
    /// Whether the name can be renamed from this document.
    renamable: bool,
}

/// Whether two members are the same definition.
fn same_definition(a: (&Module, &Symbol), b: (&Module, &Symbol)) -> bool {
    a.0.origin == b.0.origin && a.1.name == b.1.name && a.1.selection == b.1.selection
}

/// The accesses in this document to the member `symbol` defined in
/// `module`, including its definition when that is here.
fn member_occurrences(cx: &Cx<'_>, module: &Module, symbol: &Symbol) -> Vec<TextRange> {
    let file = cx.file;
    let mut ranges: Vec<TextRange> = Vec::new();
    if module.origin == file.module.origin {
        // A method or class variable is a binding of its class body.
        if let Some(binding) = cx
            .scopes
            .bindings
            .iter()
            .find(|b| b.name == symbol.name && file.range(b.range) == symbol.selection)
        {
            ranges.extend(cx.scopes.occurrences(binding.scope, binding.name));
        }
    }
    let candidates = cx
        .scopes
        .attributes
        .iter()
        .filter(|a| a.name == symbol.name)
        .take(MAX_MEMBER_CANDIDATES);
    for attribute in candidates {
        let at = attribute.range.start();
        let env = super::infer::LocalEnv {
            module: &file.module,
            scopes: cx.scopes,
            doc: &file.doc,
            scope: attribute.lexical,
            offset: at,
        };
        let receiver = cx.engine.eval(attribute.value, &env, 0);
        let Some(member) = cx.engine.member(&receiver, attribute.name) else {
            continue;
        };
        if same_definition((&member.module, &member.symbol), (module, symbol)) {
            ranges.push(attribute.range);
        }
    }
    ranges.sort_by_key(|r| (r.start(), r.end()));
    ranges.dedup();
    ranges
}

fn occurrences_at<'a>(cx: &Cx<'a>, offset: usize) -> Option<Occurrences<'a>> {
    let file = cx.file;
    let text = file.source.text;
    let (start, end) = ident_at(text, offset, false)?;
    let word = &text[start..end];
    if is_reserved(word) {
        return None;
    }
    if syntax::region_at(file.tokens(), text, text_size(start + 1)) != Region::Code {
        return None;
    }
    let dunder = word.starts_with("__") && word.ends_with("__");
    let bytes = text.as_bytes();
    let here = file.module.origin.clone();

    // A member access: every access to the same member.
    if start > 0 && bytes[start - 1] == b'.' && !(start > 1 && bytes[start - 2] == b'.') {
        let receiver_range = primary_before(text, start - 1, false)?;
        let receiver = cx.ty_of(receiver_range, start);
        let member = cx.engine.member(&receiver, word)?;
        if member.submodule.is_some() {
            return None;
        }
        let ranges = member_occurrences(cx, &member.module, &member.symbol);
        return Some(Occurrences {
            range: start..end,
            name: word.to_string(),
            renamable: member.module.origin == here && !dunder && !ranges.is_empty(),
            ranges,
            bindings: Vec::new(),
        });
    }

    let at = text_size(offset.clamp(start, end));
    let (owner, name) = match cx.scopes.occurrence_at(at)? {
        Occurrence::Binding(index) => {
            let binding = cx.scopes.bindings[index];
            (Some(binding.scope), binding.name)
        }
        Occurrence::Use(index) => {
            let usage = cx.scopes.uses[index];
            (usage.scope, usage.name)
        }
    };
    let Some(owner) = owner else {
        // A builtin or an undefined name: the places it is used.
        return Some(Occurrences {
            range: start..end,
            name: name.to_string(),
            ranges: cx.scopes.unresolved_occurrences(name),
            bindings: Vec::new(),
            renamable: false,
        });
    };
    let mut ranges = cx.scopes.occurrences(owner, name);
    let bindings: Vec<Binding<'a>> = cx
        .scopes
        .bindings_of(owner, name)
        .iter()
        .map(|&i| cx.scopes.bindings[i])
        .collect();
    // A method or class variable is also reached through its instances.
    if let ScopeKind::Class(class) = cx.scopes.scopes[owner].kind {
        let class = cx.env(class.range.start().to_usize()).class_ref(class);
        if let Some(member) = class.info().and_then(|info| info.member(name)) {
            ranges.extend(member_occurrences(cx, &file.module, member));
            ranges.sort_by_key(|r| (r.start(), r.end()));
            ranges.dedup();
        }
    }
    Some(Occurrences {
        range: start..end,
        name: name.to_string(),
        ranges,
        bindings,
        renamable: !dunder,
    })
}

/// Every reference to the symbol at `pos`, including its definition.
pub(crate) fn references(source: &Source<'_>, pos: Pos, index: &Inner) -> Vec<Location> {
    with_cx(source, index, |cx| {
        let offset = cx.file.offset(pos);
        let Some(found) = occurrences_at(cx, offset) else {
            return Vec::new();
        };
        found
            .ranges
            .iter()
            .map(|range| location(source.path, cx.file.range(*range)))
            .collect()
    })
}

/// How one occurrence is rewritten by a rename.
enum Rewrite {
    /// Replace the name.
    Replace(TextRange),
    /// Keep the imported name and bind it as the new one: `x` → `x as new`.
    Alias(TextSize),
}

/// The rewrites that rename the symbol at `offset`, or `None` when it must
/// not be renamed from here.
fn rename_plan<'a>(cx: &'a Cx<'a>, offset: usize) -> Option<(Occurrences<'a>, Vec<Rewrite>)> {
    let found = occurrences_at(cx, offset)?;
    if !found.renamable || found.ranges.is_empty() {
        return None;
    }
    let mut rewrites = Vec::new();
    let mut aliased: Vec<TextRange> = Vec::new();
    for binding in &found.bindings {
        match binding.kind {
            // An import without `as` names something that lives elsewhere:
            // only the local alias can change.
            BindingKind::Import { alias } if alias.asname.is_none() => {
                if alias.name.as_str().contains('.') {
                    return None;
                }
                rewrites.push(Rewrite::Alias(alias.name.range.end()));
                aliased.push(binding.range);
            }
            BindingKind::ImportFrom { alias, .. } if alias.asname.is_none() => {
                rewrites.push(Rewrite::Alias(alias.name.range.end()));
                aliased.push(binding.range);
            }
            _ => {}
        }
    }
    for range in &found.ranges {
        if !aliased.contains(range) {
            rewrites.push(Rewrite::Replace(*range));
        }
    }
    Some((found, rewrites))
}

/// The range and current name of the symbol at `pos`, if it can be renamed.
pub(crate) fn prepare_rename(source: &Source<'_>, pos: Pos) -> Option<RenameTarget> {
    // Renames stay inside the document, so no project state is needed.
    let index = Inner::default();
    with_cx(source, &index, |cx| {
        let offset = cx.file.offset(pos);
        let (found, _) = rename_plan(cx, offset)?;
        Some(RenameTarget {
            range: cx.file.doc.range(found.range.start, found.range.end),
            placeholder: found.name,
        })
    })
}

/// The edit that renames the symbol at `pos` to `new_name`.
pub(crate) fn rename(
    source: &Source<'_>,
    pos: Pos,
    new_name: &str,
    index: &Inner,
) -> Option<WorkspaceEdit> {
    if !is_identifier(new_name, false) || is_reserved(new_name) {
        return None;
    }
    with_cx(source, index, |cx| {
        let offset = cx.file.offset(pos);
        let (found, rewrites) = rename_plan(cx, offset)?;
        if found.name == new_name {
            return None;
        }
        let edits = rewrites
            .into_iter()
            .map(|rewrite| match rewrite {
                Rewrite::Replace(range) => TextEdit {
                    range: cx.file.range(range),
                    text: new_name.to_string(),
                },
                Rewrite::Alias(at) => TextEdit {
                    range: cx.file.range(TextRange::empty(at)),
                    text: format!(" as {new_name}"),
                },
            })
            .collect();
        Some(single_file_edit(source.path, edits))
    })
}
