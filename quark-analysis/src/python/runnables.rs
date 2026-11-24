// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! Entry points and tests in a Python document.

use std::path::Path;

use quark_protocol::lang::{RunnableKind, RunnableSite};
use ruff_python_ast::{self as ast, CmpOp, Expr, PySourceType, Stmt, StmtClassDef};
use ruff_python_parser::parse_unchecked_source;
use ruff_text_size::{Ranged, TextRange};

use super::model::dotted_name;
use crate::{Source, util::Doc};

/// Whether pytest would collect tests from a file at `path`.
fn is_test_file(path: &Path, root: Option<&Path>) -> bool {
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default();
    if name == "conftest.py" || name == "__init__.py" {
        return false;
    }
    let stem = name.strip_suffix(".py").unwrap_or(&name);
    if stem.starts_with("test_") || stem.ends_with("_test") {
        return true;
    }
    // Anything in a `tests` directory of the project.
    let relative = root
        .and_then(|root| path.strip_prefix(root).ok())
        .unwrap_or(path);
    relative
        .parent()
        .into_iter()
        .flat_map(Path::components)
        .any(|c| matches!(c.as_os_str().to_str(), Some("tests" | "test")))
}

/// Whether `class` derives from a `unittest`-style `TestCase`.
fn is_test_case(class: &StmtClassDef) -> bool {
    class.arguments.as_deref().is_some_and(|arguments| {
        arguments.args.iter().any(|base| {
            dotted_name(base).is_some_and(|name| {
                name.rsplit('.')
                    .next()
                    .is_some_and(|last| last.ends_with("TestCase"))
            })
        })
    })
}

/// `__name__ == "__main__"`, either way round.
fn is_main_guard(test: &Expr) -> bool {
    let Expr::Compare(compare) = test else {
        return false;
    };
    if compare.ops.len() != 1 || compare.ops[0] != CmpOp::Eq || compare.operands.len() != 2 {
        return false;
    }
    let is_name = |e: &Expr| matches!(e, Expr::Name(n) if n.id.as_str() == "__name__");
    let is_main = |e: &Expr| matches!(e, Expr::StringLiteral(s) if s.value.to_str() == "__main__");
    let (left, right) = (&compare.operands[0], &compare.operands[1]);
    (is_name(left) && is_main(right)) || (is_main(left) && is_name(right))
}

struct Finder<'a> {
    doc: Doc<'a>,
    /// Whether plain `test…` functions and `Test…` classes count.
    test_file: bool,
    out: Vec<RunnableSite>,
}

impl Finder<'_> {
    fn site(
        &mut self,
        label: &str,
        kind: RunnableKind,
        range: TextRange,
        path: &[String],
        suite: bool,
    ) {
        if label.is_empty() || range.is_empty() {
            return;
        }
        self.out.push(RunnableSite {
            label: label.to_string(),
            kind,
            range: self
                .doc
                .range(range.start().to_usize(), range.end().to_usize()),
            test_path: path.to_vec(),
            is_suite: suite,
        });
    }

    fn class(&mut self, class: &StmtClassDef, path: &mut Vec<String>) {
        let test_case = is_test_case(class);
        if !(test_case || (self.test_file && class.name.as_str().starts_with("Test"))) {
            return;
        }
        path.push(class.name.to_string());
        self.site(
            class.name.as_str(),
            RunnableKind::Test,
            class.name.range,
            path,
            true,
        );
        for stmt in &class.body {
            match stmt {
                Stmt::FunctionDef(method) if method.name.as_str().starts_with("test") => {
                    path.push(method.name.to_string());
                    self.site(
                        method.name.as_str(),
                        RunnableKind::Test,
                        method.name.range,
                        path,
                        false,
                    );
                    path.pop();
                }
                Stmt::ClassDef(nested) => self.class(nested, path),
                _ => {}
            }
        }
        path.pop();
    }

    fn module(&mut self, body: &[Stmt]) {
        for stmt in body {
            match stmt {
                Stmt::If(branch) if is_main_guard(&branch.test) => {
                    let header = TextRange::new(branch.range.start(), branch.test.range().end());
                    self.site("main", RunnableKind::Run, header, &[], false);
                }
                Stmt::FunctionDef(function)
                    if self.test_file && function.name.as_str().starts_with("test") =>
                {
                    let path = [function.name.to_string()];
                    self.site(
                        function.name.as_str(),
                        RunnableKind::Test,
                        function.name.range,
                        &path,
                        false,
                    );
                }
                Stmt::ClassDef(class) => self.class(class, &mut Vec::new()),
                // Tests guarded by a condition are still tests.
                Stmt::If(branch) => {
                    self.module(&branch.body);
                    for clause in &branch.elif_else_clauses {
                        self.module(&clause.body);
                    }
                }
                Stmt::Try(block) => {
                    self.module(&block.body);
                    for handler in &block.handlers {
                        let ast::ExceptHandler::ExceptHandler(handler) = handler;
                        self.module(&handler.body);
                    }
                    self.module(&block.orelse);
                }
                _ => {}
            }
        }
    }
}

/// The `if __name__ == "__main__":` block and the tests of a document.
pub(crate) fn runnable_sites(source: &Source<'_>) -> Vec<RunnableSite> {
    let parsed = parse_unchecked_source(source.text, PySourceType::from(source.path));
    let mut finder = Finder {
        doc: Doc::new(source.text),
        test_file: is_test_file(source.path, source.root),
        out: Vec::new(),
    };
    finder.module(&parsed.syntax().body);
    finder.out
}

#[cfg(test)]
mod tests {
    use super::*;
    use quark_protocol::{Language, Range};

    fn sites(path: &str, text: &str) -> Vec<RunnableSite> {
        runnable_sites(&Source {
            path: Path::new(path),
            text,
            language: Language::Python,
            root: Some(Path::new("/proj")),
        })
    }

    const TESTS: &str = r#"import unittest


def helper():
    pass


def test_addition():
    assert 1 + 1 == 2


async def test_async():
    pass


class TestMath:
    def test_mul(self):
        pass

    def helper(self):
        pass

    class TestNested:
        def test_deep(self):
            pass


class Legacy(unittest.TestCase):
    def testOld(self):
        pass

    def setUp(self):
        pass


class NotATest:
    def test_ignored(self):
        pass


if __name__ == "__main__":
    unittest.main()
"#;

    #[test]
    fn tests_and_main_are_found_in_test_files() {
        let found = sites("/proj/tests/test_math.py", TESTS);
        let brief: Vec<_> = found
            .iter()
            .map(|s| (s.label.as_str(), s.kind, s.test_path.join("::"), s.is_suite))
            .collect();
        assert_eq!(
            brief,
            [
                (
                    "test_addition",
                    RunnableKind::Test,
                    "test_addition".to_string(),
                    false
                ),
                (
                    "test_async",
                    RunnableKind::Test,
                    "test_async".to_string(),
                    false
                ),
                ("TestMath", RunnableKind::Test, "TestMath".to_string(), true),
                (
                    "test_mul",
                    RunnableKind::Test,
                    "TestMath::test_mul".to_string(),
                    false
                ),
                (
                    "TestNested",
                    RunnableKind::Test,
                    "TestMath::TestNested".to_string(),
                    true
                ),
                (
                    "test_deep",
                    RunnableKind::Test,
                    "TestMath::TestNested::test_deep".to_string(),
                    false
                ),
                ("Legacy", RunnableKind::Test, "Legacy".to_string(), true),
                (
                    "testOld",
                    RunnableKind::Test,
                    "Legacy::testOld".to_string(),
                    false
                ),
                ("main", RunnableKind::Run, String::new(), false),
            ]
        );
        assert_eq!(found[0].range, Range::on_line(7, 4, 17));
        let main = found.last().unwrap();
        assert_eq!(main.range, Range::on_line(40, 0, 25));
    }

    #[test]
    fn only_test_cases_count_outside_test_files() {
        let found = sites("/proj/app/math.py", TESTS);
        let labels: Vec<_> = found.iter().map(|s| s.label.as_str()).collect();
        assert_eq!(labels, ["Legacy", "testOld", "main"]);
        // `conftest.py` holds fixtures, not tests.
        let found = sites("/proj/tests/conftest.py", "def test_x(): pass\n");
        assert!(found.is_empty());
        // Recognised by file name or by directory.
        assert_eq!(
            sites("/proj/pkg/thing_test.py", "def test_x(): pass\n").len(),
            1
        );
        assert_eq!(
            sites("/proj/tests/unit/checks.py", "def test_x(): pass\n").len(),
            1
        );
        assert_eq!(
            sites("/proj/pkg/checks.py", "def test_x(): pass\n").len(),
            0
        );
    }

    #[test]
    fn the_main_guard_may_be_written_either_way() {
        let found = sites("/proj/run.py", "if '__main__' == __name__:\n    pass\n");
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].kind, RunnableKind::Run);
        assert!(sites("/proj/run.py", "if __name__ == 'other':\n    pass\n").is_empty());
        assert!(sites("/proj/run.py", "if __name__ ==\n").is_empty());
    }
}
