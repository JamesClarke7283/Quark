// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! Icons and file-type badges.

use leptos::prelude::*;
use quark_protocol::Language;

use crate::util::{extension, file_name};

/// A Material Symbol by name. The name must be listed in
/// `src-ui/assets/icons.txt` (then run `cargo xtask icons`).
#[component]
pub fn Icon(
    name: &'static str,
    /// Extra classes, e.g. a size (`text-[16px]`) or a colour.
    #[prop(optional, into)]
    class: String,
    /// Draw the filled variant.
    #[prop(optional)]
    fill: bool,
) -> impl IntoView {
    let class = if fill {
        format!("icon icon-fill {class}")
    } else {
        format!("icon {class}")
    };
    view! { <span class=class aria-hidden="true">{name}</span> }
}

/// How a file is badged in trees, tabs and lists.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Badge {
    /// Two letters in a tint taken from the syntax palette.
    Letters(&'static str, &'static str),
    /// A Material Symbol in a tint.
    Symbol(&'static str, &'static str),
}

/// The badge for a file name.
pub fn badge_for(path: &str) -> Badge {
    use Badge::{Letters, Symbol};
    let name = file_name(path);
    let lower = name.to_ascii_lowercase();
    match lower.as_str() {
        "cargo.toml" | "cargo.lock" => return Symbol("package_2", "var(--color-tok-number)"),
        "package.json" | "package-lock.json" | "bun.lock" | "bun.lockb" | "pnpm-lock.yaml"
        | "yarn.lock" => {
            return Symbol("package_2", "var(--color-tok-string)");
        }
        "pyproject.toml" | "requirements.txt" | "uv.lock" | "pipfile" => {
            return Symbol("package_2", "var(--color-tok-function)");
        }
        "dockerfile" | "containerfile" => {
            return Symbol("deployed_code", "var(--color-tok-function)");
        }
        "makefile" | "justfile" => return Symbol("construction", "var(--color-tok-attribute)"),
        "license" | "license.md" | "license.txt" | "copying" | "copyright.md" => {
            return Symbol("verified_user", "var(--color-tok-attribute)");
        }
        "readme.md" | "readme" => return Symbol("menu_book", "var(--color-tok-function)"),
        "agents.md" | "claude.md" => return Symbol("smart_toy", "var(--color-tok-keyword)"),
        ".gitignore" | ".gitattributes" | ".gitmodules" => {
            return Symbol("commit", "var(--color-tok-regex)");
        }
        _ => {}
    }
    let ext = extension(name).unwrap_or_default();
    match ext.as_str() {
        "rs" => Letters("rs", "var(--color-tok-number)"),
        "py" | "pyi" | "pyw" => Letters("py", "var(--color-tok-function)"),
        "js" | "mjs" | "cjs" => Letters("js", "var(--color-tok-attribute)"),
        "jsx" => Letters("jx", "var(--color-tok-attribute)"),
        "ts" | "mts" | "cts" => Letters("ts", "var(--color-tok-function)"),
        "tsx" => Letters("tx", "var(--color-tok-function)"),
        "json" | "jsonc" | "json5" => Symbol("data_object", "var(--color-tok-attribute)"),
        "toml" | "ini" | "cfg" | "conf" | "env" => Symbol("tune", "var(--color-tok-type)"),
        "yaml" | "yml" => Symbol("tune", "var(--color-tok-macro)"),
        "md" | "markdown" | "mdx" => Symbol("markdown", "var(--color-tok-function)"),
        "html" | "htm" | "xhtml" => Symbol("html", "var(--color-tok-tag)"),
        "css" | "scss" | "sass" | "less" => Symbol("css", "var(--color-tok-keyword)"),
        "svg" | "png" | "jpg" | "jpeg" | "gif" | "webp" | "bmp" | "ico" | "avif" => {
            Symbol("image", "var(--color-tok-string)")
        }
        "sh" | "bash" | "zsh" | "fish" | "ps1" | "bat" | "cmd" => {
            Symbol("terminal", "var(--color-tok-string)")
        }
        "c" | "h" => Letters("c", "var(--color-tok-type)"),
        "cpp" | "cc" | "cxx" | "hpp" | "hh" => Letters("c+", "var(--color-tok-type)"),
        "go" => Letters("go", "var(--color-tok-type)"),
        "java" | "kt" | "kts" => Letters("jv", "var(--color-tok-regex)"),
        "sql" | "db" | "sqlite" => Symbol("database", "var(--color-tok-constant)"),
        "xml" | "plist" => Symbol("code", "var(--color-tok-tag)"),
        "lock" => Symbol("lock", "var(--color-on-surface-variant)"),
        "zip" | "tar" | "gz" | "xz" | "zst" | "7z" | "rar" => {
            Symbol("folder_zip", "var(--color-on-surface-variant)")
        }
        "txt" | "log" | "" => Symbol("description", "var(--color-on-surface-variant)"),
        "diff" | "patch" => Symbol("difference", "var(--color-tok-inserted)"),
        "wasm" => Symbol("memory", "var(--color-tok-keyword)"),
        "pdf" => Symbol("article", "var(--color-tok-deleted)"),
        _ => match Language::from_path(path) {
            Language::PlainText => Symbol("draft", "var(--color-on-surface-variant)"),
            _ => Symbol("code", "var(--color-on-surface-variant)"),
        },
    }
}

/// The badge shown before a file name.
#[component]
pub fn FileBadge(
    /// File name or path.
    #[prop(into)]
    path: String,
) -> impl IntoView {
    match badge_for(&path) {
        Badge::Letters(letters, tint) => {
            view! { <span class="file-badge" style=format!("--badge:{tint}") aria-hidden="true">{letters}</span> }
                .into_any()
        }
        Badge::Symbol(icon, tint) => view! {
            <span class="file-badge" style=format!("--badge:{tint};background:none") aria-hidden="true">
                <span class="icon" style="font-size:1.0625rem">{icon}</span>
            </span>
        }
        .into_any(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn badges() {
        assert!(matches!(
            badge_for("/w/src/main.rs"),
            Badge::Letters("rs", _)
        ));
        assert!(matches!(badge_for("app.test.tsx"), Badge::Letters("tx", _)));
        assert!(matches!(
            badge_for("/w/Cargo.toml"),
            Badge::Symbol("package_2", _)
        ));
        assert!(matches!(
            badge_for("/w/README.md"),
            Badge::Symbol("menu_book", _)
        ));
        assert!(matches!(
            badge_for("notes.md"),
            Badge::Symbol("markdown", _)
        ));
        assert!(matches!(badge_for("photo.JPG"), Badge::Symbol("image", _)));
        assert!(matches!(
            badge_for("unknown.xyz"),
            Badge::Symbol("draft", _)
        ));
    }
}

/// Letters and tint that stand for a kind of symbol in outlines, the symbol
/// picker and completions.
pub fn symbol_badge(kind: quark_protocol::lang::SymbolKind) -> (&'static str, &'static str) {
    use quark_protocol::lang::SymbolKind as K;
    match kind {
        K::Function | K::Method | K::Constructor => ("ƒ", "var(--color-tok-function)"),
        K::Struct | K::Class | K::Object => ("S", "var(--color-tok-type)"),
        K::Enum => ("E", "var(--color-tok-type)"),
        K::EnumMember => ("e", "var(--color-tok-constant)"),
        K::Interface => ("I", "var(--color-tok-keyword)"),
        K::Module | K::Namespace | K::Package => ("M", "var(--color-tok-namespace)"),
        K::Field | K::Property | K::Key => ("p", "var(--color-tok-property)"),
        K::Variable | K::Value | K::Reference => ("v", "var(--color-tok-variable)"),
        K::Constant | K::Number | K::Boolean | K::Null | K::Unit => {
            ("c", "var(--color-tok-constant)")
        }
        K::String | K::Text => ("s", "var(--color-tok-string)"),
        K::TypeParameter => ("T", "var(--color-tok-type)"),
        K::Macro => ("m!", "var(--color-tok-macro)"),
        K::Keyword | K::Operator => ("k", "var(--color-tok-keyword)"),
        K::Snippet => ("…", "var(--color-tok-attribute)"),
        K::Event => ("ev", "var(--color-tok-attribute)"),
        K::Array => ("[]", "var(--color-tok-punctuation)"),
        K::Color => ("#", "var(--color-tok-number)"),
        K::File | K::Folder => ("F", "var(--color-on-surface-variant)"),
    }
}

/// The badge for a kind of symbol.
#[component]
pub fn SymbolBadge(kind: quark_protocol::lang::SymbolKind) -> impl IntoView {
    let (letters, tint) = symbol_badge(kind);
    view! { <span class="file-badge" style=format!("--badge:{tint}") aria-hidden="true">{letters}</span> }
}
