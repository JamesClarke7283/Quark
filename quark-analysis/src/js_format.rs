// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! Formatting JavaScript and TypeScript with Biome's formatter, in process.

use biome_formatter::{IndentStyle, IndentWidth};
use biome_js_formatter::{context::JsFormatOptions, format_node};
use biome_js_parser::{JsParserOptions, parse};
use biome_languages::{JsFileSource, javascript::ModuleKind};
use quark_protocol::{Error, Language, Result};

use crate::{Source, util::Doc};

/// How the file is to be read: the dialect follows the language, the module
/// kind the extension (`.cjs` and `.cts` are scripts, not modules).
fn file_source(source: &Source<'_>) -> JsFileSource {
    let name = source
        .path
        .file_name()
        .map(|name| name.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    let extension = name.rsplit('.').next().unwrap_or("");
    match source.language {
        Language::Tsx => JsFileSource::tsx(),
        Language::TypeScript if name.ends_with(".d.ts") || name.ends_with(".d.mts") => {
            JsFileSource::d_ts()
        }
        Language::TypeScript if extension == "cts" => {
            JsFileSource::ts().with_module_kind(ModuleKind::Script)
        }
        Language::TypeScript => JsFileSource::ts(),
        _ if extension == "cjs" => JsFileSource::js_script(),
        // Plain `.js` files hold JSX often enough that tools accept it there.
        _ => JsFileSource::jsx(),
    }
}

/// The formatted document, or an error naming the first syntax error.
/// The style is the common one: two spaces, double quotes, semicolons,
/// lines of eighty characters.
pub(crate) fn format(source: &Source<'_>) -> Result<Option<String>> {
    if source.text.trim().is_empty() {
        return Ok(None);
    }
    let file = file_source(source);
    let parsed = parse(source.text, file, JsParserOptions::default());
    if let Some(first) = parsed.diagnostics().first().filter(|_| parsed.has_errors()) {
        let doc = Doc::new(source.text);
        let offset = first
            .span()
            .map(|span| usize::from(span.start()))
            .unwrap_or(0);
        let line = doc.pos(offset).line + 1;
        let message = first
            .message
            .to_string()
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        return Err(Error::invalid(format!(
            "Cannot format: syntax error on line {line}: {message}"
        )));
    }
    let options = JsFormatOptions::new(file)
        .with_indent_style(IndentStyle::Space)
        .with_indent_width(IndentWidth::default());
    let failed =
        |error: &dyn std::fmt::Display| Error::other(format!("Cannot format this file: {error}"));
    let formatted =
        format_node(options, &parsed.syntax(), Vec::new()).map_err(|error| failed(&error))?;
    let printed = formatted.print().map_err(|error| failed(&error))?;
    Ok(Some(printed.into_code()))
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;
    use quark_protocol::ErrorKind;

    fn formatted(name: &str, language: Language, text: &str) -> Result<Option<String>> {
        format(&Source {
            path: Path::new(name),
            text,
            language,
            root: None,
        })
    }

    #[test]
    fn javascript_and_typescript_are_formatted_in_the_common_style() {
        let js = formatted(
            "/p/a.js",
            Language::JavaScript,
            "const  a = {b:1,c:'two'}\nfunction f( x ){return x+1}\n",
        )
        .unwrap();
        assert_eq!(
            js.as_deref(),
            Some("const a = { b: 1, c: \"two\" };\nfunction f(x) {\n  return x + 1;\n}\n")
        );
        let ts = formatted(
            "/p/a.ts",
            Language::TypeScript,
            "export function greet(name:string):string{return `Hello, ${name}`}\ninterface P{a:number;b?:string}\n",
        )
        .unwrap()
        .unwrap();
        assert!(
            ts.contains(
                "export function greet(name: string): string {\n  return `Hello, ${name}`;\n}"
            ),
            "{ts}"
        );
        assert!(
            ts.contains("interface P {\n  a: number;\n  b?: string;\n}"),
            "{ts}"
        );
        // JSX in `.js`, `.jsx` and `.tsx` files.
        for (name, language) in [
            ("/p/a.js", Language::JavaScript),
            ("/p/a.jsx", Language::Jsx),
            ("/p/a.tsx", Language::Tsx),
        ] {
            let jsx = formatted(
                name,
                language,
                "const el=<div className='x'>{ value }</div>\n",
            )
            .unwrap()
            .unwrap();
            assert_eq!(
                jsx, "const el = <div className=\"x\">{value}</div>;\n",
                "{name}"
            );
        }
        // Already formatted text comes back unchanged; nothing is nothing.
        let tidy = "const a = 1;\n";
        assert_eq!(
            formatted("/p/a.mjs", Language::JavaScript, tidy)
                .unwrap()
                .as_deref(),
            Some(tidy)
        );
        assert_eq!(
            formatted("/p/a.js", Language::JavaScript, "  \n").unwrap(),
            None
        );
    }

    #[test]
    fn broken_files_are_left_alone_with_a_reason() {
        let error = formatted(
            "/p/a.ts",
            Language::TypeScript,
            "const a = 1;\nfunction (\n",
        )
        .unwrap_err();
        assert_eq!(error.kind, ErrorKind::InvalidInput);
        assert!(
            error
                .message
                .starts_with("Cannot format: syntax error on line 2"),
            "{}",
            error.message
        );
    }
}
