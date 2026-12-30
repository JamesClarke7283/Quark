// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! Python completion: names in scope, members after a dot, import
//! statements and keyword arguments.

use std::sync::Arc;

use quark_protocol::lang::{CompletionItem, CompletionList, SymbolKind};
use ruff_text_size::Ranged;

use super::{
    Analysis, Cx, KEYWORDS, auto_import,
    env::{self, ModuleSource},
    infer::{Engine, Member, Ty},
    model::{self, Detail, Module, ParamKind, Symbol},
    scope::{Binding, BindingKind, ScopeKind, Scopes},
    syntax::{self, CallSite, ImportContext, Region},
    text_size,
};
use crate::{
    Options, Source,
    index::Inner,
    util::{Completions, ellipsize, ident_start_before, primary_before},
};

/// Completion tiers: lower sorts first.
mod tier {
    pub const ARGUMENT: u8 = 0;
    pub const LOCAL: u8 = 1;
    pub const MODULE: u8 = 5;
    pub const STAR: u8 = 6;
    pub const BUILTIN: u8 = 7;
    pub const KEYWORD: u8 = 8;
    pub const SNIPPET: u8 = 9;
    pub const TEXT: u8 = 10;
    /// Names that would have to be imported; `auto_import` adds a rank.
    pub const IMPORT: u8 = 11;
}

/// Names of `builtins.pyi` that exist for the type checker only.
const NOT_REALLY_BUILTINS: &[&str] = &["function", "ellipsis", "reveal_type", "reveal_locals"];

/// Keywords that can continue an expression.
const EXPRESSION_KEYWORDS: &[&str] = &[
    "False", "None", "True", "and", "as", "async", "await", "else", "for", "from", "if", "in",
    "is", "lambda", "not", "or", "yield",
];

/// `(label, description, body)` of the snippets offered where a statement
/// can start.
const SNIPPETS: &[(&str, &str, &str)] = &[
    (
        "def",
        "Function definition",
        "def ${1:name}(${2}):\n    ${0:pass}",
    ),
    (
        "async def",
        "Coroutine definition",
        "async def ${1:name}(${2}):\n    ${0:pass}",
    ),
    (
        "class",
        "Class definition",
        "class ${1:Name}:\n    def __init__(self${2}):\n        ${0:pass}",
    ),
    (
        "for",
        "For loop",
        "for ${1:item} in ${2:items}:\n    ${0:pass}",
    ),
    (
        "while",
        "While loop",
        "while ${1:condition}:\n    ${0:pass}",
    ),
    (
        "with",
        "With statement",
        "with ${1:expression} as ${2:name}:\n    ${0:pass}",
    ),
    (
        "if __name__ == \"__main__\":",
        "Run when executed as a script",
        "if __name__ == \"__main__\":\n    ${0:main()}",
    ),
    (
        "try",
        "Try / except",
        "try:\n    ${1:pass}\nexcept ${2:Exception} as ${3:error}:\n    ${0:raise}",
    ),
];

/// Completions at `pos`.
pub(crate) fn completions(
    source: &Source<'_>,
    pos: quark_protocol::Pos,
    index: &Inner,
    options: &Options,
) -> CompletionList {
    let file = Analysis::new(source);
    let text = source.text;
    let offset = file.offset(pos);
    let at = text_size(offset);
    let tokens = file.tokens();
    if syntax::region_at(tokens, text, at) != Region::Code {
        return CompletionList::default();
    }
    let word_start = ident_start_before(text, offset, false);
    let word = &text[word_start..offset];
    if word.chars().next().is_some_and(|c| c.is_ascii_digit()) {
        // A number is being typed.
        return CompletionList::default();
    }
    let scopes = Scopes::build(file.parsed.syntax());
    let engine = Engine::new(index, source.root, source.path);
    let cx = Cx {
        file: &file,
        scopes: &scopes,
        engine: &engine,
    };
    let mut out = Completions::new();

    if let Some(context) = syntax::import_context(tokens, text, at) {
        import_items(&cx, &context, &mut out);
        return finish(out);
    }

    let before = &text[..word_start];
    if before.ends_with('.') {
        if before.ends_with("..") {
            return CompletionList::default();
        }
        let dot = word_start - 1;
        let Some(receiver) = primary_before(text, dot, false) else {
            return CompletionList::default();
        };
        if text[receiver.clone()]
            .chars()
            .all(|c| c.is_ascii_digit() || c == '_')
        {
            // `1.` is the start of a float.
            return CompletionList::default();
        }
        let ty = cx.ty_of(receiver, offset);
        member_items(&cx, &ty, &mut out);
        if out.is_empty() {
            // Nothing is known about the receiver: offer the attribute names
            // this document already uses, which is never wrong to insert.
            for attribute in &scopes.attributes {
                if attribute.range.end().to_usize() == offset && attribute.name == word {
                    continue;
                }
                out.name(tier::TEXT, attribute.name, SymbolKind::Text, None, None);
            }
        }
        return calls(finish(out), &file, offset, word_start, options);
    }

    if syntax::declares_name(tokens, at) {
        return CompletionList::default();
    }

    if let Some(site) = syntax::call_site(tokens, text, at)
        && site.keyword.is_none()
    {
        argument_items(&cx, &site, offset, &mut out);
    }
    scope_items(&cx, offset, &mut out);
    let statement = syntax::at_statement_start(text, word_start);
    for keyword in KEYWORDS {
        if statement || EXPRESSION_KEYWORDS.contains(keyword) {
            out.name(tier::KEYWORD, keyword, SymbolKind::Keyword, None, None);
        }
    }
    if statement {
        for (label, detail, body) in SNIPPETS {
            out.snippet(tier::SNIPPET, label, detail, body);
        }
    }
    // What is not imported yet. One letter would match nearly everything,
    // so that is left for when there are two: the list says there is more.
    let complete = match word.chars().count() {
        0 => true,
        1 => false,
        _ => auto_import::complete(&file, &engine, index, word, tier::IMPORT, &mut out),
    };
    let mut list = calls(finish(out), &file, offset, word_start, options);
    list.incomplete = !complete;
    list
}

/// Turn the functions of the list into calls where a call is likely meant:
/// accepting `print` gives `print()` with the cursor between the
/// parentheses.
fn calls(
    mut list: CompletionList,
    file: &Analysis<'_>,
    offset: usize,
    word_start: usize,
    options: &Options,
) -> CompletionList {
    let text = file.source.text;
    let line_start = text[..word_start].rfind('\n').map_or(0, |at| at + 1);
    // A decorator names a function, and so does an argument such as `key=`.
    let names_a_function = text[line_start..word_start].trim_start().starts_with('@')
        || syntax::call_site(file.tokens(), text, text_size(offset))
            .is_some_and(|site| site.keyword.is_some())
            && text[..word_start].trim_end().ends_with('=');
    // Within a word, or with the parentheses there already, only the name
    // is wanted.
    let continues = text[offset..]
        .chars()
        .next()
        .is_some_and(|c| c == '(' || c == '_' || c.is_alphanumeric());
    if !options.complete_calls || names_a_function || continues {
        return list;
    }
    for item in &mut list.items {
        if !matches!(
            item.kind,
            Some(SymbolKind::Function | SymbolKind::Method | SymbolKind::Constructor)
        ) || item.insert_text.is_some()
        {
            continue;
        }
        let nothing_to_pass = item
            .detail
            .as_deref()
            .is_some_and(|detail| detail.starts_with("()") && !detail.contains("overloads"));
        if nothing_to_pass {
            item.insert_text = Some(format!("{}()", item.label));
        } else {
            item.insert_text = Some(format!("{}($0)", item.label));
            item.is_snippet = true;
        }
    }
    list
}

fn finish(out: Completions) -> CompletionList {
    CompletionList {
        items: out.into_items(),
        incomplete: false,
    }
}

/// The short text shown next to a symbol's name.
pub(crate) fn symbol_detail(symbol: &Symbol, skip_first: bool) -> Option<String> {
    match &symbol.detail {
        Detail::Function(function) => {
            let signature = function.signature()?;
            let mut label = signature.label(skip_first && !function.is_static()).0;
            if function.is_property() {
                return signature.returns.clone();
            }
            // The strings of typeshed have two of everything, which differ in
            // the type of `self` alone: one to whoever reads this.
            let from = usize::from(skip_first && !function.is_static());
            let taken = |signature: &'_ model::Signature| {
                signature.params.get(from..).unwrap_or(&[]).to_vec()
            };
            let first = taken(signature);
            let others = function
                .signatures
                .iter()
                .filter(|other| taken(other) != first)
                .count();
            if others > 0 {
                label.push_str(&format!(" (+{others} overloads)"));
            }
            Some(label)
        }
        Detail::Class(class) => {
            if class.bases.is_empty() {
                Some("class".to_string())
            } else {
                Some(ellipsize(&format!("class({})", class.bases.join(", ")), 60))
            }
        }
        Detail::Variable(variable) => match (&variable.annotation, &variable.value) {
            (Some(annotation), _) => Some(ellipsize(annotation, 60)),
            (None, Some(value)) => Some(ellipsize(&format!("= {value}"), 40)),
            (None, None) => None,
        },
        Detail::Import(import) => Some(match &import.name {
            Some(name) => format!(
                "from {}{} import {name}",
                ".".repeat(import.level as usize),
                import.module
            ),
            None => format!("module {}", import.module),
        }),
    }
}

fn symbol_item(
    tier: u8,
    symbol: &Symbol,
    kind: SymbolKind,
    skip_first: bool,
    out: &mut Completions,
) {
    out.push(
        tier,
        CompletionItem {
            label: symbol.name.clone(),
            kind: Some(kind),
            detail: symbol_detail(symbol, skip_first),
            documentation: symbol.doc.clone(),
            ..CompletionItem::default()
        },
    );
}

/// The members of a value of type `ty`.
fn member_items(cx: &Cx<'_>, ty: &Ty, out: &mut Completions) {
    let receiver = match ty {
        Ty::Class(class) | Ty::Instance(class) => Some(class),
        _ => None,
    };
    for Member {
        symbol,
        owner,
        submodule,
        module,
    } in cx.engine.members(ty)
    {
        if submodule.is_some() {
            out.push(
                0,
                CompletionItem {
                    label: symbol.name.clone(),
                    kind: Some(SymbolKind::Module),
                    detail: Some("module".to_string()),
                    documentation: symbol.doc.clone(),
                    ..CompletionItem::default()
                },
            );
            continue;
        }
        // Own members first, inherited ones next, the universal ones last.
        // Below them all what others keep to themselves.
        let foreign = symbol.name.starts_with('_') && !Arc::ptr_eq(&module, &cx.file.module);
        let tier = match (&owner, receiver) {
            (Some(owner), Some(receiver)) if owner.same_class(receiver) => 0,
            (Some(owner), _)
                if owner.module.name == "builtins"
                    && matches!(owner.name(), "object" | "type" | "function") =>
            {
                2
            }
            (Some(_), _) => 1,
            (None, _) => 0,
        } + if foreign { 3 } else { 0 };
        let bound = match (ty, symbol.as_function()) {
            (Ty::Instance(_), Some(function)) => !function.is_static(),
            (Ty::Class(_), Some(function)) => function.is_classmethod(),
            _ => false,
        };
        symbol_item(tier, &symbol, symbol.kind(owner.is_some()), bound, out);
    }
}

/// `name=` for the parameters of the call the cursor is in.
fn argument_items(cx: &Cx<'_>, site: &CallSite, offset: usize, out: &mut Completions) {
    let callee = cx.ty_of(site.callee.clone(), offset);
    let (signatures, bound) = match cx.engine.signatures(&callee) {
        Some((function, bound)) => (
            function
                .info()
                .map(|info| info.signatures.clone())
                .unwrap_or_default(),
            bound,
        ),
        None => match &callee {
            Ty::Class(class) => (
                cx.engine.synthesized_init(class).into_iter().collect(),
                false,
            ),
            _ => return,
        },
    };
    for signature in &signatures {
        for (i, param) in signature.params.iter().enumerate() {
            if bound
                && i == 0
                && matches!(
                    param.kind,
                    ParamKind::Positional | ParamKind::PositionalOnly
                )
            {
                continue;
            }
            if !matches!(param.kind, ParamKind::Positional | ParamKind::KeywordOnly)
                || site.used.contains(&param.name)
            {
                continue;
            }
            let label = format!("{}=", param.name);
            out.push(
                tier::ARGUMENT,
                CompletionItem {
                    label: label.clone(),
                    kind: Some(SymbolKind::Variable),
                    detail: param.annotation.clone(),
                    insert_text: Some(label),
                    filter_text: Some(param.name.clone()),
                    ..CompletionItem::default()
                },
            );
        }
    }
}

/// Every name visible at `offset`.
fn scope_items(cx: &Cx<'_>, offset: usize, out: &mut Completions) {
    let at = text_size(offset);
    let scopes = cx.scopes;
    let file = cx.file;
    let scope = scopes.scope_at(at, &file.doc);
    for (distance, index) in scopes.visible_scopes(scope).into_iter().enumerate() {
        let level = &scopes.scopes[index];
        let tier = match level.kind {
            ScopeKind::Module => tier::MODULE,
            _ => (tier::LOCAL + distance as u8).min(tier::MODULE - 1),
        };
        for name in &level.order {
            let Some(&last) = level.names.get(name).and_then(|all| all.last()) else {
                continue;
            };
            let binding = &scopes.bindings[last];
            // The word being typed is not a suggestion for itself.
            if binding.range.end().to_usize() == offset
                && binding.range.start().to_usize()
                    == ident_start_before(file.source.text, offset, false)
                && level.names.get(name).is_some_and(|all| all.len() == 1)
            {
                continue;
            }
            binding_item(cx, tier, binding, index == 0, out);
        }
    }
    // Names that `from module import *` brings in.
    for star in &file.module.star_imports {
        let Some(target) = cx
            .engine
            .import_module(&file.module, star.level, &star.module)
        else {
            continue;
        };
        for member in cx.engine.members(&Ty::Module(target)) {
            if member.submodule.is_none() && !member.symbol.is_private() {
                symbol_item(
                    tier::STAR,
                    &member.symbol,
                    member.symbol.kind(false),
                    false,
                    out,
                );
            }
        }
    }
    if let Some(builtins) = cx.engine.builtins() {
        for symbol in &builtins.symbols {
            if symbol.is_private()
                || !builtins.exports(symbol)
                || NOT_REALLY_BUILTINS.contains(&symbol.name.as_str())
            {
                continue;
            }
            symbol_item(tier::BUILTIN, symbol, symbol.kind(false), false, out);
        }
    }
}

/// The completion item for a name bound in this document.
fn binding_item(
    cx: &Cx<'_>,
    tier: u8,
    binding: &Binding<'_>,
    module_level: bool,
    out: &mut Completions,
) {
    let file = cx.file;
    let source = |node: &dyn Ranged| -> String {
        let range = node.range();
        model::compact(
            file.source
                .text
                .get(range.start().to_usize()..range.end().to_usize())
                .unwrap_or(""),
        )
    };
    // Module-level definitions are in the summary, signature and docs
    // included.
    if module_level && let Some(symbol) = file.module.get(binding.name) {
        let (kind, detail, documentation) = match &symbol.detail {
            Detail::Import(import) if import.name.is_some() => {
                // Show what the imported name is, when its module is at hand.
                match cx.engine.follow((file.module.clone(), symbol.clone()), 0) {
                    Some((_, target)) if !matches!(target.detail, Detail::Import(_)) => (
                        target.kind(false),
                        symbol_detail(&target, false),
                        target.doc.clone(),
                    ),
                    _ => (SymbolKind::Reference, symbol_detail(symbol, false), None),
                }
            }
            _ => (
                symbol.kind(false),
                symbol_detail(symbol, false),
                symbol.doc.clone(),
            ),
        };
        out.push(
            tier,
            CompletionItem {
                label: symbol.name.clone(),
                kind: Some(kind),
                detail,
                documentation,
                ..CompletionItem::default()
            },
        );
        return;
    }
    let in_class = matches!(cx.scopes.scopes[binding.scope].kind, ScopeKind::Class(_));
    let (kind, detail, documentation) = match binding.kind {
        BindingKind::Parameter { parameter, .. } => (
            SymbolKind::Variable,
            parameter.annotation.as_deref().map(|a| source(a)),
            None,
        ),
        BindingKind::Variable { annotation, value } => (
            if model::is_constant_name(binding.name) {
                SymbolKind::Constant
            } else if in_class {
                SymbolKind::Field
            } else {
                SymbolKind::Variable
            },
            annotation
                .map(|a| source(a))
                .or_else(|| value.map(|v| ellipsize(&format!("= {}", source(v)), 40))),
            None,
        ),
        BindingKind::Function(function) => {
            let symbol = model::function_symbol(function, &file.doc, file.module.is_stub);
            (
                symbol.kind(in_class),
                symbol_detail(&symbol, false),
                symbol.doc,
            )
        }
        BindingKind::Class(class) => (
            SymbolKind::Class,
            Some("class".to_string()),
            model::docstring(&class.body),
        ),
        BindingKind::Import { alias } => (
            SymbolKind::Module,
            Some(format!("module {}", alias.name)),
            None,
        ),
        BindingKind::ImportFrom { import, alias } => (
            SymbolKind::Reference,
            Some(format!(
                "from {}{} import {}",
                ".".repeat(import.level as usize),
                import.module.as_ref().map(|m| m.as_str()).unwrap_or(""),
                alias.name
            )),
            None,
        ),
        BindingKind::TypeParam => (SymbolKind::TypeParameter, None, None),
        BindingKind::TypeAlias { .. } => (SymbolKind::Class, Some("type alias".to_string()), None),
        BindingKind::Unpacked { .. }
        | BindingKind::Loop { .. }
        | BindingKind::With { .. }
        | BindingKind::Except { .. }
        | BindingKind::Capture => (SymbolKind::Variable, None, None),
    };
    out.push(
        tier,
        CompletionItem {
            label: binding.name.to_string(),
            kind: Some(kind),
            detail,
            documentation,
            ..CompletionItem::default()
        },
    );
}

/// Completions inside an import statement.
fn import_items(cx: &Cx<'_>, context: &ImportContext, out: &mut Completions) {
    let engine = cx.engine;
    let current: &Arc<Module> = &cx.file.module;
    match context {
        ImportContext::ImportKeyword => {
            out.name(0, "import", SymbolKind::Keyword, None, None);
        }
        ImportContext::Alias => {
            out.name(0, "as", SymbolKind::Keyword, None, None);
        }
        ImportContext::Module { level: 0, parent } if parent.is_empty() => {
            let roots = env::first_party_roots(Some(cx.file.source.path), engine.root());
            for (name, source) in env::top_level_modules(&roots, engine.env()) {
                let (tier, detail) = match source {
                    ModuleSource::Project => (0, "project"),
                    ModuleSource::Stdlib => (1, "standard library"),
                    ModuleSource::Installed => (2, "installed package"),
                };
                out.name(
                    tier,
                    &name,
                    SymbolKind::Module,
                    Some(detail.to_string()),
                    None,
                );
            }
        }
        ImportContext::Module { level, parent } => {
            let origin = if parent.is_empty() {
                env::resolve_relative(&current.origin, *level, "")
            } else {
                engine.locate(current, *level, parent)
            };
            let Some(origin) = origin else {
                return;
            };
            for name in env::submodules(&origin) {
                out.name(0, &name, SymbolKind::Module, None, None);
            }
        }
        ImportContext::Names {
            level,
            module,
            listed,
        } => {
            let Some(target) = engine.import_module(current, *level, module) else {
                return;
            };
            for member in engine.members(&Ty::Module(target)) {
                if listed.contains(&member.symbol.name) {
                    continue;
                }
                let kind = if member.submodule.is_some() {
                    SymbolKind::Module
                } else {
                    member.symbol.kind(false)
                };
                symbol_item(0, &member.symbol, kind, false, out);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::util::Doc;
    use quark_protocol::Language;
    use std::path::Path;

    /// What accepting `label` at `|` inserts.
    fn inserted(marked: &str, label: &str, complete_calls: bool) -> (String, bool) {
        let offset = marked.find('|').expect("a cursor");
        let text = marked.replacen('|', "", 1);
        let source = Source {
            path: Path::new("/nowhere/a.py"),
            text: &text,
            language: Language::Python,
            root: None,
        };
        let options = Options {
            complete_calls,
            ..Options::default()
        };
        let list = completions(
            &source,
            Doc::new(&text).pos(offset),
            &Inner::default(),
            &options,
        );
        let item = list
            .items
            .into_iter()
            .find(|item| item.label == label)
            .unwrap_or_else(|| panic!("{label} is not offered"));
        (item.insert_text.unwrap_or(item.label), item.is_snippet)
    }

    #[test]
    fn functions_are_completed_as_calls() {
        let text = "def ready(): ...\ndef add(a, b): ...\n";
        let at = |rest: &str, label: &str| inserted(&format!("{text}{rest}"), label, true);
        assert_eq!(at("ad|", "add"), ("add($0)".into(), true));
        assert_eq!(at("rea|", "ready"), ("ready()".into(), false));
        assert_eq!(at("\"x\".upp|", "upper"), ("upper()".into(), false));
        // Not where the function itself is meant, or the call is there.
        for rest in ["ad|(1, 2)", "@ad|", "sorted([], key=ad|", "ad|dition"] {
            assert_eq!(at(rest, "add"), ("add".into(), false), "{rest}");
        }
        // Classes are used as types as often as they are called.
        assert_eq!(at("ValueErr|", "ValueError"), ("ValueError".into(), false));
        assert_eq!(
            inserted(&format!("{text}ad|"), "add", false),
            ("add".into(), false)
        );
    }
}
