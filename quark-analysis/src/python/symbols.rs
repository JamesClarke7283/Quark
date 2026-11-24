// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! The outline of a Python document.

use std::collections::HashSet;

use quark_protocol::lang::{DocSymbol, SymbolKind};
use ruff_python_ast::{self as ast, Expr, PySourceType, Stmt};
use ruff_python_parser::parse_unchecked_source;
use ruff_text_size::{Ranged, TextRange};

use super::model::{self, Detail};
use crate::{
    Source,
    util::{Doc, ellipsize},
};

/// Where a statement list sits, which decides what it contributes.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Level {
    Module,
    Class,
    Function,
}

struct Outline<'a> {
    doc: Doc<'a>,
    is_stub: bool,
}

/// Classes, functions and module-level variables of a document.
pub(crate) fn document_symbols(source: &Source<'_>) -> Vec<DocSymbol> {
    let source_type = PySourceType::from(source.path);
    let parsed = parse_unchecked_source(source.text, source_type);
    let outline = Outline {
        doc: Doc::new(source.text),
        is_stub: source_type.is_stub(),
    };
    let mut out = Vec::new();
    outline.collect(
        &parsed.syntax().body,
        Level::Module,
        true,
        &mut HashSet::new(),
        &mut out,
    );
    out
}

impl Outline<'_> {
    fn symbol(
        &self,
        name: &str,
        detail: Option<String>,
        kind: SymbolKind,
        range: TextRange,
        selection: TextRange,
        children: Vec<DocSymbol>,
    ) -> Option<DocSymbol> {
        if name.is_empty() || selection.is_empty() {
            // Error recovery produced a nameless definition.
            return None;
        }
        Some(DocSymbol {
            name: name.to_string(),
            detail: detail.filter(|d| !d.is_empty()),
            kind,
            range: self
                .doc
                .range(range.start().to_usize(), range.end().to_usize()),
            selection: self
                .doc
                .range(selection.start().to_usize(), selection.end().to_usize()),
            children,
        })
    }

    fn text(&self, node: &impl Ranged) -> String {
        let range = node.range();
        model::compact(
            self.doc
                .text
                .get(range.start().to_usize()..range.end().to_usize())
                .unwrap_or(""),
        )
    }

    /// Add what `body` defines. `variables` says whether assignments count
    /// here (not inside loops), `seen` remembers variables already listed.
    fn collect(
        &self,
        body: &[Stmt],
        level: Level,
        variables: bool,
        seen: &mut HashSet<String>,
        out: &mut Vec<DocSymbol>,
    ) {
        for stmt in body {
            match stmt {
                Stmt::FunctionDef(function) => {
                    let summary = model::function_symbol(function, &self.doc, self.is_stub);
                    let detail = match &summary.detail {
                        Detail::Function(info) => {
                            info.signature().map(|s| ellipsize(&s.label(false).0, 80))
                        }
                        _ => None,
                    };
                    let mut children = Vec::new();
                    self.collect(
                        &function.body,
                        Level::Function,
                        false,
                        &mut HashSet::new(),
                        &mut children,
                    );
                    out.extend(self.symbol(
                        function.name.as_str(),
                        detail,
                        summary.kind(level == Level::Class),
                        function.range,
                        function.name.range,
                        children,
                    ));
                }
                Stmt::ClassDef(class) => {
                    let detail = class.arguments.as_deref().map(|a| self.text(a));
                    let mut children = Vec::new();
                    self.collect(
                        &class.body,
                        Level::Class,
                        true,
                        &mut HashSet::new(),
                        &mut children,
                    );
                    out.extend(self.symbol(
                        class.name.as_str(),
                        detail,
                        SymbolKind::Class,
                        class.range,
                        class.name.range,
                        children,
                    ));
                }
                Stmt::Assign(assign) if variables && level != Level::Function => {
                    for target in &assign.targets {
                        self.variable(target, None, stmt.range(), level, seen, out);
                    }
                }
                Stmt::AnnAssign(assign) if variables && level != Level::Function => {
                    let annotation = self.text(assign.annotation.as_ref());
                    self.variable(
                        &assign.target,
                        Some(annotation),
                        stmt.range(),
                        level,
                        seen,
                        out,
                    );
                }
                Stmt::TypeAlias(alias) if variables && level != Level::Function => {
                    if let Expr::Name(name) = alias.name.as_ref()
                        && seen.insert(name.id.to_string())
                    {
                        out.extend(self.symbol(
                            name.id.as_str(),
                            Some("type alias".to_string()),
                            SymbolKind::Class,
                            stmt.range(),
                            name.range,
                            Vec::new(),
                        ));
                    }
                }
                // Definitions keep their place in the outline when they sit
                // inside control flow.
                Stmt::If(branch) => {
                    self.collect(&branch.body, level, variables, seen, out);
                    for clause in &branch.elif_else_clauses {
                        self.collect(&clause.body, level, variables, seen, out);
                    }
                }
                Stmt::Try(block) => {
                    self.collect(&block.body, level, variables, seen, out);
                    for handler in &block.handlers {
                        let ast::ExceptHandler::ExceptHandler(handler) = handler;
                        self.collect(&handler.body, level, variables, seen, out);
                    }
                    self.collect(&block.orelse, level, variables, seen, out);
                    self.collect(&block.finalbody, level, variables, seen, out);
                }
                Stmt::With(with) => self.collect(&with.body, level, variables, seen, out),
                Stmt::For(looped) => {
                    self.collect(&looped.body, level, false, seen, out);
                    self.collect(&looped.orelse, level, false, seen, out);
                }
                Stmt::While(looped) => {
                    self.collect(&looped.body, level, false, seen, out);
                    self.collect(&looped.orelse, level, false, seen, out);
                }
                Stmt::Match(matched) => {
                    for case in &matched.cases {
                        self.collect(&case.body, level, false, seen, out);
                    }
                }
                _ => {}
            }
        }
    }

    fn variable(
        &self,
        target: &Expr,
        annotation: Option<String>,
        statement: TextRange,
        level: Level,
        seen: &mut HashSet<String>,
        out: &mut Vec<DocSymbol>,
    ) {
        match target {
            Expr::Name(name) => {
                if !seen.insert(name.id.to_string()) {
                    return;
                }
                let kind = if model::is_constant_name(name.id.as_str()) {
                    SymbolKind::Constant
                } else if level == Level::Class {
                    SymbolKind::Field
                } else {
                    SymbolKind::Variable
                };
                out.extend(self.symbol(
                    name.id.as_str(),
                    annotation,
                    kind,
                    statement,
                    name.range,
                    Vec::new(),
                ));
            }
            Expr::Tuple(ast::ExprTuple { elts, .. }) | Expr::List(ast::ExprList { elts, .. }) => {
                for element in elts {
                    self.variable(element, None, statement, level, seen, out);
                }
            }
            Expr::Starred(starred) => {
                self.variable(&starred.value, None, statement, level, seen, out);
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use quark_protocol::{Language, Pos, Range};
    use std::path::Path;

    fn outline(text: &str) -> Vec<DocSymbol> {
        document_symbols(&Source {
            path: Path::new("/p/mod.py"),
            text,
            language: Language::Python,
            root: None,
        })
    }

    /// `name:kind:detail` per symbol, children indented.
    fn render(symbols: &[DocSymbol], depth: usize, out: &mut Vec<String>) {
        for symbol in symbols {
            out.push(format!(
                "{}{} {:?} {}",
                "  ".repeat(depth),
                symbol.name,
                symbol.kind,
                symbol.detail.as_deref().unwrap_or("-")
            ));
            render(&symbol.children, depth + 1, out);
        }
    }

    #[test]
    fn outlines_classes_functions_and_variables() {
        let text = r#"import os

VERSION = "1.0"
count: int = 0
a, b = 1, 2
type Pair = tuple[int, int]


def helper(path: str, *, strict=False) -> bool:
    cache = {}

    def inner(x):
        return x

    class Local:
        pass

    return inner(path)


@dataclass
class Shape(Base, metaclass=Meta):
    sides: int = 0
    NAME = "shape"

    def __init__(self, sides):
        self.sides = sides

    @property
    def area(self) -> float:
        return 0.0

    async def draw(self, canvas):
        pass

    class Meta:
        ordering = ()


if os.name == "nt":
    def platform():
        return "windows"
else:
    def platform():
        return "posix"

count = 1
"#;
        let symbols = outline(text);
        let mut lines = Vec::new();
        render(&symbols, 0, &mut lines);
        assert_eq!(
            lines,
            [
                "VERSION Constant -",
                "count Variable int",
                "a Variable -",
                "b Variable -",
                "Pair Class type alias",
                "helper Function (path: str, *, strict=False) -> bool",
                "  inner Function (x)",
                "  Local Class -",
                "Shape Class (Base, metaclass=Meta)",
                "  sides Field int",
                "  NAME Constant -",
                "  __init__ Constructor (self, sides)",
                "  area Property (self) -> float",
                "  draw Method (self, canvas)",
                "  Meta Class -",
                "    ordering Field -",
                "platform Function ()",
                "platform Function ()",
            ]
        );
        let shape = symbols.iter().find(|s| s.name == "Shape").unwrap();
        // The range covers the decorator; the selection is the name.
        assert_eq!(shape.range.start, Pos::new(20, 0));
        assert_eq!(shape.selection, Range::on_line(21, 6, 11));
        assert!(shape.range.end.line >= 35);
        let helper = symbols.iter().find(|s| s.name == "helper").unwrap();
        assert_eq!(helper.selection, Range::on_line(8, 4, 10));
    }

    #[test]
    fn broken_documents_still_outline() {
        let symbols =
            outline("class A:\n    def ok(self): pass\n    def (self):\n        pass\ndef f(:\n");
        assert_eq!(symbols[0].name, "A");
        assert!(symbols[0].children.iter().any(|c| c.name == "ok"));
        for symbol in &symbols {
            assert!(!symbol.name.is_empty());
            assert!(!symbol.selection.is_empty());
        }
        assert!(outline("").is_empty());
    }
}
