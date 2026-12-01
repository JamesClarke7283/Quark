// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! Translating the inspector protocol of JavaScript runtimes into Quark's
//! debug protocol.
//!
//! Node speaks V8's protocol (the Chrome DevTools Protocol); Bun speaks
//! WebKit's, which shares its ancestry and most of its shapes. Everything
//! here is a pure function of JSON so that it can be tested on messages
//! recorded from a real runtime.

use quark_protocol::debug::{OutputCategory, SourceBreakpoint};
use serde_json::Value;

use crate::util::{ellipsize, first_line};

/// Which inspector protocol a runtime speaks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Dialect {
    /// V8's protocol: Node.js.
    V8,
    /// WebKit's protocol: Bun.
    WebKit,
}

/// The longest string value shown in full. A variable holding a megabyte of
/// text would otherwise travel to the UI on every step.
const MAX_STRING_CHARS: usize = 10_000;

/// How many characters of a function's signature are shown.
const MAX_SIGNATURE_CHARS: usize = 100;

fn str_field<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value.get(key).and_then(Value::as_str)
}

/// A string literal the way JavaScript would print it, shortened if huge.
pub(crate) fn quote(text: &str) -> String {
    let shown = ellipsize(text, MAX_STRING_CHARS);
    serde_json::to_string(&shown).unwrap_or_else(|_| format!("\"{shown}\""))
}

/// The number of indexed elements of an array or typed array, read from its
/// description (`Array(3)`, `Uint8Array(1024)`, `Buffer(16)`).
pub(crate) fn indexed_length(object: &Value) -> Option<u64> {
    if !matches!(str_field(object, "subtype"), Some("array" | "typedarray")) {
        return None;
    }
    trailing_count(str_field(object, "description")?)
}

/// The number in parentheses at the end of `Array(3)`.
fn trailing_count(description: &str) -> Option<u64> {
    let inner = description.strip_suffix(')')?;
    let (_, digits) = inner.rsplit_once('(')?;
    digits.parse().ok()
}

/// A compact signature for a function from its source text:
/// `ƒ add(a, b)`, `async ƒ load()`, `ƒ* walk(tree)`, `class Point`.
pub(crate) fn function_signature(description: &str) -> String {
    let text = description.trim_start();
    if let Some(rest) = text.strip_prefix("class")
        && (rest.starts_with(char::is_whitespace) || rest.starts_with('{') || rest.is_empty())
    {
        let name: String = rest
            .trim_start()
            .chars()
            .take_while(|c| !c.is_whitespace() && *c != '{')
            .collect();
        return if name.is_empty() || name == "extends" {
            "class (anonymous)".to_owned()
        } else {
            format!("class {name}")
        };
    }
    let (is_async, text) = match text.strip_prefix("async") {
        Some(rest) if rest.starts_with(char::is_whitespace) || rest.starts_with('(') => {
            (true, rest.trim_start())
        }
        _ => (false, text),
    };
    let (generator, text) = match text.strip_prefix("function") {
        Some(rest) => {
            let rest = rest.trim_start();
            match rest.strip_prefix('*') {
                Some(rest) => (true, rest.trim_start()),
                None => (false, rest),
            }
        }
        None => match text.strip_prefix('*') {
            Some(rest) => (true, rest.trim_start()),
            None => (false, text),
        },
    };
    let arrow = text.find("=>");
    let open = text
        .find('(')
        .filter(|open| arrow.is_none_or(|arrow| *open < arrow));
    let signature = match open {
        Some(open) => {
            // The parameter list ends at the parenthesis matching the first.
            let mut depth = 0usize;
            let mut close = None;
            for (index, c) in text[open..].char_indices() {
                match c {
                    '(' => depth += 1,
                    ')' => {
                        depth -= 1;
                        if depth == 0 {
                            close = Some(open + index);
                            break;
                        }
                    }
                    _ => {}
                }
            }
            let name = text[..open].trim();
            let parameters = match close {
                Some(close) => text[open..=close].to_owned(),
                None => "(…)".to_owned(),
            };
            let parameters = parameters.split_whitespace().collect::<Vec<_>>().join(" ");
            if name.is_empty() {
                parameters
            } else {
                format!("{name}{parameters}")
            }
        }
        None => match arrow {
            Some(arrow) => format!("({})", text[..arrow].trim()),
            None => "()".to_owned(),
        },
    };
    let signature = ellipsize(&signature, MAX_SIGNATURE_CHARS);
    let star = if generator { "*" } else { "" };
    let prefix = if is_async { "async " } else { "" };
    format!("{prefix}ƒ{star} {signature}")
}

/// How a nested value appears inside a preview.
fn preview_property(property: &Value) -> String {
    let value = str_field(property, "value").unwrap_or("");
    match str_field(property, "type") {
        Some("string") => quote(value),
        Some("function") => "ƒ".to_owned(),
        Some("accessor") => "(…)".to_owned(),
        Some("undefined") => "undefined".to_owned(),
        Some("object") => match str_field(property, "subtype") {
            Some("null") => "null".to_owned(),
            _ if value.is_empty() || value == "Object" => "{…}".to_owned(),
            _ => value.to_owned(),
        },
        _ => value.to_owned(),
    }
}

/// Render the abbreviated contents a runtime sends along with an object.
fn render_preview(preview: &Value, object: &Value) -> Option<String> {
    let description = str_field(preview, "description")
        .or_else(|| str_field(object, "description"))
        .unwrap_or("Object");
    let subtype = str_field(preview, "subtype").or_else(|| str_field(object, "subtype"));
    let overflow = preview
        .get("overflow")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let properties = preview
        .get("properties")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default();
    let more = |mut parts: Vec<String>| {
        if overflow {
            parts.push("…".to_owned());
        }
        parts.join(", ")
    };
    match subtype {
        Some("error") => Some(error_line(description, str_field(object, "className")).to_owned()),
        Some("date" | "regexp") => Some(description.to_owned()),
        Some("array" | "typedarray") => {
            let items: Vec<String> = properties
                .iter()
                .map(|property| {
                    let name = str_field(property, "name").unwrap_or("");
                    if name.bytes().all(|b| b.is_ascii_digit()) && !name.is_empty() {
                        preview_property(property)
                    } else {
                        format!("{name}: {}", preview_property(property))
                    }
                })
                .collect();
            let body = more(items);
            Some(match trailing_count(description) {
                Some(length) => format!("({length}) [{body}]"),
                None => format!("{description} [{body}]"),
            })
        }
        Some("map" | "set" | "weakmap" | "weakset") => {
            let entries = preview.get("entries").and_then(Value::as_array)?;
            let items: Vec<String> = entries
                .iter()
                .map(|entry| {
                    let value = entry.get("value").map(describe_preview).unwrap_or_default();
                    match entry.get("key") {
                        Some(key) => format!("{} => {value}", describe_preview(key)),
                        None => value,
                    }
                })
                .collect();
            Some(format!("{description} {{{}}}", more(items)))
        }
        Some("promise") => {
            let find = |name: &str| {
                properties
                    .iter()
                    .find(|property| str_field(property, "name") == Some(name))
            };
            let state = find("[[PromiseState]]")
                .and_then(|property| str_field(property, "value"))
                .unwrap_or("pending");
            Some(
                match find("[[PromiseResult]]").filter(|_| state != "pending") {
                    Some(result) => format!("Promise {{<{state}>: {}}}", preview_property(result)),
                    None => format!("Promise {{<{state}>}}"),
                },
            )
        }
        _ => {
            let items: Vec<String> = properties
                .iter()
                .map(|property| {
                    format!(
                        "{}: {}",
                        str_field(property, "name").unwrap_or(""),
                        preview_property(property)
                    )
                })
                .collect();
            let body = format!("{{{}}}", more(items));
            Some(if description == "Object" {
                body
            } else {
                format!("{description} {body}")
            })
        }
    }
}

/// Render an object preview that stands for a value by itself (a map key,
/// a set member).
fn describe_preview(preview: &Value) -> String {
    let description = str_field(preview, "description").unwrap_or("");
    match str_field(preview, "type") {
        Some("string") => quote(description),
        Some("function") => "ƒ".to_owned(),
        Some("object") => match str_field(preview, "subtype") {
            Some("null") => "null".to_owned(),
            _ => render_preview(preview, preview).unwrap_or_else(|| description.to_owned()),
        },
        _ => description.to_owned(),
    }
}

/// A one-line rendering of a value for the variables view and the console:
/// strings quoted, `(3) [1, "two", {…}]`, `Point {x: 3, y: 4}`,
/// `ƒ add(a, b)`, `Map(1) {"k" => 1}`.
pub(crate) fn describe(object: &Value) -> String {
    let description = str_field(object, "description");
    match str_field(object, "type") {
        Some("undefined") | None => "undefined".to_owned(),
        Some("string") => quote(str_field(object, "value").unwrap_or("")),
        Some("number" | "bigint") => str_field(object, "unserializableValue")
            .or(description)
            .map(str::to_owned)
            .or_else(|| object.get("value").map(Value::to_string))
            .unwrap_or_default(),
        Some("boolean") => object
            .get("value")
            .map(Value::to_string)
            .or_else(|| description.map(str::to_owned))
            .unwrap_or_default(),
        Some("symbol") => description.unwrap_or("Symbol()").to_owned(),
        Some("function") => function_signature(description.unwrap_or("")),
        Some("object") => {
            if str_field(object, "subtype") == Some("null") {
                return "null".to_owned();
            }
            if let Some(rendered) = object
                .get("preview")
                .filter(|preview| preview.is_object())
                .and_then(|preview| render_preview(preview, object))
            {
                return rendered;
            }
            match (str_field(object, "subtype"), description) {
                (Some("error"), Some(description)) => first_line(description).to_owned(),
                (_, Some(description)) if !description.is_empty() => {
                    ellipsize(first_line(description), MAX_STRING_CHARS)
                }
                _ => str_field(object, "className")
                    .unwrap_or("Object")
                    .to_owned(),
            }
        }
        Some(_) => description.unwrap_or("").to_owned(),
    }
}

/// The text of a value the way `console.log` shows it at the top level:
/// like [`describe`], but strings are not quoted.
fn console_argument(object: &Value) -> String {
    match str_field(object, "type") {
        Some("string") => str_field(object, "value").unwrap_or("").to_owned(),
        _ => describe(object),
    }
}

/// What to show as the type of a value.
pub(crate) fn type_label(object: &Value) -> Option<String> {
    match str_field(object, "type")? {
        "undefined" => None,
        "object" => match str_field(object, "subtype") {
            Some("null") => None,
            _ => Some(
                str_field(object, "className")
                    .filter(|name| !name.is_empty())
                    .unwrap_or("Object")
                    .to_owned(),
            ),
        },
        "function" => Some("Function".to_owned()),
        other => Some(other.to_owned()),
    }
}

/// The id under which the children of a value can be fetched, when it has
/// any.
pub(crate) fn object_id(object: &Value) -> Option<&str> {
    match str_field(object, "type") {
        Some("object" | "function") => str_field(object, "objectId"),
        _ => None,
    }
}

/// One entry of a property listing.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Property {
    /// The property's name, as the runtime prints it.
    pub(crate) name: String,
    /// What is known about its value.
    pub(crate) value: PropertyValue,
    /// An internal slot (`[[Prototype]]`) or a private field (`#count`):
    /// there is no expression that names it from outside.
    pub(crate) hidden: bool,
}

/// The value of a property.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum PropertyValue {
    /// A value the runtime reported.
    Known(Value),
    /// An accessor: the getter function to call when the user asks.
    Getter(Value),
    /// A binding that exists but has no value yet (a `let` before its
    /// declaration ran) or cannot be read.
    Unavailable,
}

/// Read the response of `Runtime.getProperties`.
///
/// `accessors_only` is for the second listing a V8 object gets, the one of
/// accessors inherited from its prototypes: only getters defined by a class
/// are interesting there, not `__proto__`.
pub(crate) fn properties(
    response: &Value,
    dialect: Dialect,
    accessors_only: bool,
) -> Vec<Property> {
    let own = match dialect {
        Dialect::V8 => response.get("result"),
        // WebKit calls the same list `properties`; older builds used
        // `result` as well.
        Dialect::WebKit => response
            .get("properties")
            .or_else(|| response.get("result")),
    };
    let list = |value: Option<&Value>| -> Vec<Value> {
        value.and_then(Value::as_array).cloned().unwrap_or_default()
    };
    let mut out = Vec::new();
    for descriptor in list(own) {
        let Some(name) = str_field(&descriptor, "name") else {
            continue;
        };
        if name == "__proto__" && descriptor.get("value").is_none() {
            continue;
        }
        let getter = descriptor
            .get("get")
            .filter(|get| str_field(get, "type") == Some("function"));
        let value = match (descriptor.get("value"), getter) {
            // In the accessor listing a value is a native accessor the
            // runtime evaluated itself, such as the `size` of a map.
            (Some(value), _) => PropertyValue::Known(value.clone()),
            (None, Some(getter)) => PropertyValue::Getter(getter.clone()),
            (None, None) if accessors_only => continue,
            (None, None) if descriptor.get("set").is_some() => continue,
            (None, None) => PropertyValue::Unavailable,
        };
        out.push(Property {
            name: name.to_owned(),
            value,
            hidden: false,
        });
    }
    if accessors_only {
        return out;
    }
    for key in ["privateProperties", "internalProperties"] {
        for descriptor in list(response.get(key)) {
            let Some(name) = str_field(&descriptor, "name") else {
                continue;
            };
            let getter = descriptor
                .get("get")
                .filter(|get| str_field(get, "type") == Some("function"));
            let value = match (descriptor.get("value"), getter) {
                (Some(value), _) => PropertyValue::Known(value.clone()),
                (None, Some(getter)) => PropertyValue::Getter(getter.clone()),
                (None, None) => continue,
            };
            out.push(Property {
                name: name.to_owned(),
                value,
                hidden: true,
            });
        }
    }
    out
}

/// An expression that evaluates to the member `name` of the value that
/// `parent` evaluates to: `user.name`, `items[2]`, `headers["content-type"]`.
pub(crate) fn member_expression(parent: Option<&str>, name: &str) -> Option<String> {
    let parent = parent?;
    if name.is_empty() {
        return None;
    }
    if is_identifier(name) {
        Some(format!("{parent}.{name}"))
    } else if name.bytes().all(|b| b.is_ascii_digit()) {
        Some(format!("{parent}[{name}]"))
    } else if name.starts_with("Symbol(") {
        None
    } else {
        Some(format!("{parent}[{}]", serde_json::to_string(name).ok()?))
    }
}

/// True when `name` can be written as a bare JavaScript identifier.
pub(crate) fn is_identifier(name: &str) -> bool {
    let mut chars = name.chars();
    chars
        .next()
        .is_some_and(|first| first.is_alphabetic() || first == '_' || first == '$')
        && chars.all(|c| c.is_alphanumeric() || c == '_' || c == '$')
}

/// The display name of a scope and whether it is expensive to list.
///
/// `first_closure` tells WebKit's function scopes apart: it has no `local`
/// type, the innermost `closure` scope is the function's own.
pub(crate) fn scope_label(scope: &Value, first_closure: bool, dialect: Dialect) -> (String, bool) {
    let kind = str_field(scope, "type").unwrap_or("scope");
    let name = str_field(scope, "name").filter(|name| !name.is_empty());
    let label = match kind {
        "local" => "Local".to_owned(),
        "closure" if dialect == Dialect::WebKit && first_closure => "Local".to_owned(),
        "closure" => match name {
            Some(name) => format!("Closure ({name})"),
            None => "Closure".to_owned(),
        },
        "block" | "nestedLexical" => "Block".to_owned(),
        "module" => "Module".to_owned(),
        "script" | "globalLexicalEnvironment" => "Script".to_owned(),
        "global" => "Global".to_owned(),
        "catch" => "Catch".to_owned(),
        "with" => "With".to_owned(),
        "eval" => "Eval".to_owned(),
        "functionName" => "Function".to_owned(),
        other => {
            let mut chars = other.chars();
            match chars.next() {
                Some(first) => first.to_uppercase().chain(chars).collect(),
                None => "Scope".to_owned(),
            }
        }
    };
    (label, kind == "global")
}

/// The name of a call frame: its function, or `(anonymous)`.
pub(crate) fn frame_name(frame: &Value) -> String {
    match str_field(frame, "functionName").map(str::trim) {
        Some(name) if !name.is_empty() => name.to_owned(),
        _ => "(anonymous)".to_owned(),
    }
}

/// Why a runtime paused, as far as the UI is concerned.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PauseKind {
    /// The pause every program starts with when it waits for the debugger.
    Entry,
    /// One of the user's breakpoints.
    Breakpoint,
    /// A step finished.
    Step,
    /// The user asked to pause.
    Pause,
    /// A `debugger` statement.
    DebuggerStatement,
    /// An exception, with a description of what was thrown.
    Exception(Option<String>),
    /// Anything else, under the runtime's own name for it.
    Other(String),
}

/// What Quark knows that a `paused` event does not say.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct PauseContext {
    /// No pause has been seen in this session yet.
    pub(crate) first: bool,
    /// Quark asked the runtime to pause.
    pub(crate) pause_requested: bool,
    /// Quark asked for a step.
    pub(crate) stepping: bool,
    /// The event names one of the breakpoints Quark set.
    pub(crate) hit_known_breakpoint: bool,
}

/// The breakpoint ids a `paused` event says were hit.
pub(crate) fn hit_breakpoints(params: &Value, dialect: Dialect) -> Vec<String> {
    match dialect {
        Dialect::V8 => params
            .get("hitBreakpoints")
            .and_then(Value::as_array)
            .map(|ids| {
                ids.iter()
                    .filter_map(|id| id.as_str().map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default(),
        Dialect::WebKit => params
            .get("data")
            .and_then(|data| str_field(data, "breakpointId"))
            .map(|id| vec![id.to_owned()])
            .unwrap_or_default(),
    }
}

/// Classify a `Debugger.paused` event.
///
/// A program started with `--inspect-brk` always pauses once before its
/// first statement, and nothing can pause it earlier: the first pause of a
/// session is that one unless it hit a breakpoint the user put on the very
/// first line, or reports an exception.
pub(crate) fn classify_pause(params: &Value, context: PauseContext) -> PauseKind {
    let reason = str_field(params, "reason").unwrap_or("other");
    let data = params.get("data");
    let includes = |wanted: &str| {
        reason == wanted
            || data
                .and_then(|data| data.get("reasons"))
                .and_then(Value::as_array)
                .is_some_and(|reasons| {
                    reasons
                        .iter()
                        .any(|entry| str_field(entry, "reason") == Some(wanted))
                })
    };
    match reason {
        "exception" | "promiseRejection" => {
            return PauseKind::Exception(data.and_then(exception_text));
        }
        "assert" => return PauseKind::Exception(Some("An assertion failed.".to_owned())),
        "OOM" => return PauseKind::Exception(Some("The program is out of memory.".to_owned())),
        _ => {}
    }
    if context.hit_known_breakpoint {
        return PauseKind::Breakpoint;
    }
    if context.first {
        return PauseKind::Entry;
    }
    if reason == "Breakpoint" {
        return PauseKind::Breakpoint;
    }
    if context.pause_requested {
        return PauseKind::Pause;
    }
    if context.stepping || includes("step") {
        return PauseKind::Step;
    }
    match reason {
        "other" | "debugCommand" | "ambiguous" | "DebuggerStatement" => {
            PauseKind::DebuggerStatement
        }
        "PauseOnNextStatement" => PauseKind::Pause,
        other => PauseKind::Other(other.to_owned()),
    }
}

/// A one-line description of a thrown value: `TypeError: boom` for errors,
/// the value itself otherwise.
pub(crate) fn exception_text(thrown: &Value) -> Option<String> {
    if !thrown.is_object() {
        return None;
    }
    let text = match str_field(thrown, "type") {
        Some("string") => str_field(thrown, "value").unwrap_or("").to_owned(),
        Some("object") if str_field(thrown, "subtype") == Some("error") => error_line(
            str_field(thrown, "description").unwrap_or("Error"),
            str_field(thrown, "className"),
        )
        .to_owned(),
        Some(_) => describe(thrown),
        None => return None,
    };
    (!text.is_empty()).then_some(text)
}

/// The line of an error's description that says what went wrong:
/// `TypeError: boom`.
///
/// A description is the error's stack, which starts with that line — unless
/// the runtime has put the place of a syntax error in front of it, as Node 20
/// and 22 do for a file they cannot compile:
///
/// ```text
/// /w/broken.js:1
/// const = ;
///       ^
///
/// SyntaxError: Unexpected token '='
///     at wrapSafe (node:internal/modules/cjs/loader:1464:18)
/// ```
///
/// `class` is the name of the error's class, where the runtime gave one:
/// only a description that does not start with it is looked into, so that a
/// message which happens to quote source text is left alone.
fn error_line<'a>(description: &'a str, class: Option<&str>) -> &'a str {
    let first = first_line(description);
    let Some(class) = class.filter(|class| !class.is_empty()) else {
        return first;
    };
    if first.starts_with(class) {
        return first;
    }
    // The place, the text of the line and the mark under the offending part.
    let marks = |line: &str| !line.is_empty() && line.chars().all(|c| c == '^');
    let mut lines = description.lines().map(str::trim);
    if !lines.by_ref().take(3).any(marks) {
        return first;
    }
    lines
        .find(|line| !line.is_empty() && !marks(line))
        .unwrap_or(first)
}

/// The message of a failed evaluation, from the response of
/// `Runtime.evaluate` or `Debugger.evaluateOnCallFrame`; `None` when the
/// evaluation succeeded.
pub(crate) fn evaluation_error(response: &Value) -> Option<String> {
    let thrown = response
        .get("wasThrown")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let details = response.get("exceptionDetails");
    if !thrown && details.is_none() {
        return None;
    }
    let from_exception = details
        .and_then(|details| details.get("exception"))
        .or_else(|| response.get("result"))
        .and_then(exception_text);
    let from_text = details
        .and_then(|details| str_field(details, "text"))
        .filter(|text| !text.is_empty() && *text != "Uncaught")
        .map(str::to_owned);
    Some(
        from_exception
            .or(from_text)
            .unwrap_or_else(|| "The expression could not be evaluated.".to_owned()),
    )
}

/// The text and category of a console call (`Runtime.consoleAPICalled`);
/// `None` for calls that print nothing.
pub(crate) fn console_call(params: &Value) -> Option<(OutputCategory, String)> {
    let kind = str_field(params, "type").unwrap_or("log");
    let category = match kind {
        "error" | "warning" | "assert" | "trace" => OutputCategory::Stderr,
        "clear" | "endGroup" | "profile" | "profileEnd" | "timeStamp" => return None,
        _ => OutputCategory::Stdout,
    };
    let args = params
        .get("args")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default();
    let mut text = format_console(args);
    if kind == "assert" {
        text = if text.is_empty() {
            "Assertion failed".to_owned()
        } else {
            format!("Assertion failed: {text}")
        };
    }
    text.push('\n');
    Some((category, text))
}

/// The text and category of a console message in WebKit's shape
/// (`Console.messageAdded`).
pub(crate) fn console_message(params: &Value) -> Option<(OutputCategory, String)> {
    let message = params.get("message")?;
    let category = match str_field(message, "level") {
        Some("error" | "warning") => OutputCategory::Stderr,
        _ => OutputCategory::Stdout,
    };
    let mut text = match message.get("parameters").and_then(Value::as_array) {
        Some(parameters) if !parameters.is_empty() => format_console(parameters),
        _ => str_field(message, "text")?.to_owned(),
    };
    text.push('\n');
    Some((category, text))
}

/// Join console arguments the way `console.log` does, including the
/// `printf`-style placeholders of a leading format string.
fn format_console(args: &[Value]) -> String {
    let Some((first, rest)) = args.split_first() else {
        return String::new();
    };
    let mut rest = rest.iter();
    let mut out = String::new();
    match str_field(first, "type") {
        Some("string") => {
            let format = str_field(first, "value").unwrap_or("");
            let mut chars = format.chars().peekable();
            while let Some(c) = chars.next() {
                if c != '%' {
                    out.push(c);
                    continue;
                }
                match chars.peek().copied() {
                    Some('%') => {
                        chars.next();
                        out.push('%');
                    }
                    Some(spec @ ('s' | 'd' | 'i' | 'f' | 'o' | 'O' | 'c' | 'j')) => {
                        match rest.next() {
                            Some(arg) => {
                                chars.next();
                                // `%c` carries styling, which a text console
                                // has no use for.
                                if spec != 'c' {
                                    out.push_str(&console_argument(arg));
                                }
                            }
                            None => out.push('%'),
                        }
                    }
                    _ => out.push('%'),
                }
            }
        }
        _ => out.push_str(&console_argument(first)),
    }
    for arg in rest {
        out.push(' ');
        out.push_str(&console_argument(arg));
    }
    out
}

/// The WebSocket address of an inspector in what a runtime printed when it
/// started (`Debugger listening on ws://127.0.0.1:9229/…`).
pub(crate) fn find_ws_url(text: &str) -> Option<String> {
    let start = text.find("ws://")?;
    let url: String = text[start..]
        .chars()
        .take_while(|c| !c.is_whitespace() && !matches!(c, '"' | '\'' | '<' | '>'))
        .collect();
    (url.len() > "ws://".len()).then_some(url)
}

/// Turn a log message with `{expression}` placeholders into the body of a
/// JavaScript template literal.
pub(crate) fn log_template(message: &str) -> String {
    let mut out = String::new();
    let chars: Vec<char> = message.chars().collect();
    let mut index = 0;
    let literal = |out: &mut String, c: char, next: Option<char>| match c {
        '\\' => out.push_str("\\\\"),
        '`' => out.push_str("\\`"),
        '$' if next == Some('{') => out.push_str("\\$"),
        _ => out.push(c),
    };
    while index < chars.len() {
        let c = chars[index];
        if c == '{' {
            // Find the brace that closes the placeholder; braces of object
            // literals inside the expression nest.
            let mut depth = 0usize;
            let mut close = None;
            for (offset, inner) in chars[index..].iter().enumerate() {
                match inner {
                    '{' => depth += 1,
                    '}' => {
                        depth -= 1;
                        if depth == 0 {
                            close = Some(index + offset);
                            break;
                        }
                    }
                    _ => {}
                }
            }
            if let Some(close) = close {
                let expression: String = chars[index + 1..close].iter().collect();
                if !expression.trim().is_empty() {
                    out.push_str("${");
                    out.push_str(expression.trim());
                    out.push('}');
                    index = close + 1;
                    continue;
                }
            }
        }
        literal(&mut out, c, chars.get(index + 1).copied());
        index += 1;
    }
    out
}

/// Translate a hit count such as `5`, `>= 5` or `% 2` into a JavaScript
/// test on the number of hits so far, held in `n`.
///
/// A bare number means "from the n-th hit on".
pub(crate) fn hit_test(text: &str) -> Result<String, String> {
    let text = text.trim();
    let digits_at = text
        .find(|c: char| c.is_ascii_digit())
        .unwrap_or(text.len());
    let (operator, number) = text.split_at(digits_at);
    let operator = operator.trim();
    let invalid = || {
        format!(
            "The hit count `{text}` is not understood. Use a number such as `5`, a comparison such as `>= 5`, or `% 2` for every second hit."
        )
    };
    let number: u64 = number.trim().parse().map_err(|_| invalid())?;
    Ok(match operator {
        "" | ">=" => format!("n >= {number}"),
        ">" => format!("n > {number}"),
        "<" => format!("n < {number}"),
        "<=" => format!("n <= {number}"),
        "=" | "==" | "===" => format!("n === {number}"),
        "!=" | "!==" => format!("n !== {number}"),
        "%" if number > 0 => format!("n % {number} === 0"),
        _ => return Err(invalid()),
    })
}

/// The condition to give a runtime for `breakpoint`, or `None` when it
/// should simply stop every time.
///
/// Inspectors know conditions only, so hit counts and log points are
/// expressed as conditions: a hit count keeps its tally in a map on the
/// global object under `key`, and a log point prints with `console.log` and
/// then declines to stop.
pub(crate) fn breakpoint_condition(
    breakpoint: &SourceBreakpoint,
    key: &str,
) -> Result<Option<String>, String> {
    let given = |text: &Option<String>| {
        text.as_deref()
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .map(str::to_owned)
    };
    let condition = given(&breakpoint.condition);
    let hit = given(&breakpoint.hit_condition)
        .map(|text| hit_test(&text))
        .transpose()?;
    let log = given(&breakpoint.log_message);
    if hit.is_none() && log.is_none() {
        return Ok(condition);
    }
    let mut body = String::new();
    if let Some(condition) = condition {
        // The line break keeps a trailing `//` comment from swallowing the
        // rest of the statement.
        body.push_str(&format!("if(!({condition}\n))return false;"));
    }
    if let Some(test) = hit {
        let key = serde_json::to_string(key).map_err(|error| error.to_string())?;
        body.push_str(&format!(
            "const h=globalThis.__quarkHits||(globalThis.__quarkHits=new Map());const n=(h.get({key})||0)+1;h.set({key},n);if(!({test}))return false;"
        ));
    }
    match log {
        Some(message) => body.push_str(&format!(
            "try{{console.log(`{}`)}}catch(e){{console.log(\"Log point failed: \"+e)}}return false;",
            log_template(&message)
        )),
        None => body.push_str("return true;"),
    }
    Ok(Some(format!("(()=>{{{body}}})()")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn breakpoint() -> SourceBreakpoint {
        SourceBreakpoint {
            line: 3,
            condition: None,
            hit_condition: None,
            log_message: None,
            enabled: true,
        }
    }

    #[test]
    fn primitives_are_described_like_javascript_prints_them() {
        assert_eq!(
            describe(&json!({"type": "number", "value": 10, "description": "10"})),
            "10"
        );
        assert_eq!(
            describe(&json!({"type": "number", "value": 1.5, "description": "1.5"})),
            "1.5"
        );
        assert_eq!(
            describe(
                &json!({"type": "number", "unserializableValue": "NaN", "description": "NaN"})
            ),
            "NaN"
        );
        assert_eq!(
            describe(&json!({"type": "number", "unserializableValue": "-0", "description": "-0"})),
            "-0"
        );
        assert_eq!(
            describe(&json!({"type": "bigint", "unserializableValue": "5n", "description": "5n"})),
            "5n"
        );
        assert_eq!(
            describe(&json!({"type": "string", "value": "two"})),
            "\"two\""
        );
        assert_eq!(
            describe(&json!({"type": "string", "value": "line\n\"quoted\"\ttab"})),
            r#""line\n\"quoted\"\ttab""#
        );
        assert_eq!(describe(&json!({"type": "boolean", "value": true})), "true");
        assert_eq!(describe(&json!({"type": "undefined"})), "undefined");
        assert_eq!(
            describe(&json!({"type": "object", "subtype": "null", "value": null})),
            "null"
        );
        assert_eq!(
            describe(&json!({"type": "symbol", "description": "Symbol(six)", "objectId": "1.1.5"})),
            "Symbol(six)"
        );
        assert_eq!(describe(&json!({})), "undefined");
    }

    #[test]
    fn long_strings_are_cut_short() {
        let long = "x".repeat(MAX_STRING_CHARS + 500);
        let shown = describe(&json!({"type": "string", "value": long}));
        assert!(shown.starts_with("\"xxxx"));
        assert!(shown.ends_with("…\""));
        assert_eq!(shown.chars().count(), MAX_STRING_CHARS + 2);
    }

    #[test]
    fn functions_are_reduced_to_their_signature() {
        for (source, expected) in [
            (
                "function add(a, b) {\n  const sum = a + b;\n  return sum;\n}",
                "ƒ add(a, b)",
            ),
            ("function () {}", "ƒ ()"),
            (
                "function increment(step) {\n    count += step;\n    return count;\n  }",
                "ƒ increment(step)",
            ),
            (
                "function require(path) {\n    return mod.require(path);\n  }",
                "ƒ require(path)",
            ),
            (
                "function get __proto__() { [native code] }",
                "ƒ get __proto__()",
            ),
            ("async function load() { await 1 }", "async ƒ load()"),
            ("function* walk(tree) { yield tree }", "ƒ* walk(tree)"),
            (
                "async function* stream(source, { limit } = {}) {}",
                "async ƒ* stream(source, { limit } = {})",
            ),
            ("(a, b) => a + b", "ƒ (a, b)"),
            ("x => x * 2", "ƒ (x)"),
            ("async (x) => { await x }", "async ƒ (x)"),
            ("() => {\n  ticks += 1;\n}", "ƒ ()"),
            (
                "get length() {\n    return Math.hypot(this.x, this.y);\n  }",
                "ƒ get length()",
            ),
            ("increment(step) { return step }", "ƒ increment(step)"),
            ("function f(a = (1 + 2), b) { }", "ƒ f(a = (1 + 2), b)"),
            ("function broken(a, b", "ƒ broken(…)"),
            ("class Point {\n  constructor(x, y) {", "class Point"),
            ("class Square extends Shape { }", "class Square"),
            ("class {}", "class (anonymous)"),
            ("class extends Base {}", "class (anonymous)"),
            ("", "ƒ ()"),
        ] {
            assert_eq!(function_signature(source), expected, "{source:?}");
        }
        // A variable that merely starts with "class" or "async" is not one.
        assert_eq!(function_signature("classify(x) { }"), "ƒ classify(x)");
        assert_eq!(function_signature("asyncTask(x) { }"), "ƒ asyncTask(x)");
        // Absurd parameter lists are cut.
        let long = format!("function f({}) {{}}", "parameter, ".repeat(40));
        assert!(function_signature(&long).chars().count() <= MAX_SIGNATURE_CHARS + 2);
        assert_eq!(
            describe(&json!({"type": "function", "className": "Function",
                "description": "function add(a, b) {\n  return a + b;\n}", "objectId": "1"})),
            "ƒ add(a, b)"
        );
    }

    #[test]
    fn objects_are_previewed_with_their_first_properties() {
        // Recorded from Node 26 (`console.log(config)`).
        let config = json!({"type": "object", "className": "Object", "description": "Object",
        "objectId": "1.1.274", "preview": {"type": "object", "description": "Object", "overflow": false,
        "properties": [
            {"name": "name", "type": "string", "value": "quark"},
            {"name": "nested", "type": "object", "value": "Object"},
            {"name": "when", "type": "object", "value": "Thu Jan 01 1970 01:00:00 GMT+0100 (Greenwich Mean Time)", "subtype": "date"},
            {"name": "re", "type": "object", "value": "/x+/g", "subtype": "regexp"}
        ]}});
        assert_eq!(
            describe(&config),
            "{name: \"quark\", nested: {…}, when: Thu Jan 01 1970 01:00:00 GMT+0100 (Greenwich Mean Time), re: /x+/g}"
        );
        // A class instance keeps its class name; overflow adds an ellipsis.
        let module = json!({"type": "object", "className": "Module", "description": "Module",
        "preview": {"type": "object", "description": "Module", "overflow": true, "properties": [
            {"name": "id", "type": "string", "value": "."},
            {"name": "loaded", "type": "boolean", "value": "false"},
            {"name": "exports", "type": "object", "value": "Object"},
            {"name": "parent", "type": "object", "subtype": "null", "value": "null"},
            {"name": "load", "type": "function", "value": ""},
            {"name": "size", "type": "accessor"},
            {"name": "missing", "type": "undefined", "value": "undefined"}
        ]}});
        assert_eq!(
            describe(&module),
            "Module {id: \".\", loaded: false, exports: {…}, parent: null, load: ƒ, size: (…), missing: undefined, …}"
        );
        // Without a preview the class name has to do.
        assert_eq!(
            describe(
                &json!({"type": "object", "className": "Point", "description": "Point", "objectId": "1"})
            ),
            "Point"
        );
        assert_eq!(
            describe(
                &json!({"type": "object", "className": "Object", "description": "Object",
                "preview": {"type": "object", "description": "Object", "overflow": false, "properties": []}})
            ),
            "{}"
        );
    }

    #[test]
    fn arrays_show_their_length_and_first_items() {
        let items = json!({"type": "object", "subtype": "array", "className": "Array",
        "description": "Array(8)", "objectId": "1.1.77",
        "preview": {"type": "object", "subtype": "array", "description": "Array(8)", "overflow": true,
        "properties": [
            {"name": "0", "type": "number", "value": "1"},
            {"name": "1", "type": "string", "value": "two"},
            {"name": "2", "type": "object", "value": "Object"},
            {"name": "3", "type": "object", "value": "Array(1)", "subtype": "array"},
            {"name": "4", "type": "object", "value": "null", "subtype": "null"}
        ]}});
        assert_eq!(describe(&items), "(8) [1, \"two\", {…}, Array(1), null, …]");
        assert_eq!(indexed_length(&items), Some(8));
        // Without a preview: just the description, as V8 gives it.
        let bare = json!({"type": "object", "subtype": "array", "className": "Array", "description": "Array(3)"});
        assert_eq!(describe(&bare), "Array(3)");
        assert_eq!(indexed_length(&bare), Some(3));
        let buffer = json!({"type": "object", "subtype": "typedarray", "className": "Buffer",
            "description": "Buffer(1048576)"});
        assert_eq!(indexed_length(&buffer), Some(1_048_576));
        assert_eq!(
            indexed_length(&json!({"type": "object", "description": "Map(3)", "subtype": "map"})),
            None
        );
        assert_eq!(
            indexed_length(&json!({"type": "object", "subtype": "array", "description": "odd"})),
            None
        );
        // Named properties on an array are shown with their names.
        let tagged = json!({"type": "object", "subtype": "array", "description": "Array(1)",
        "preview": {"subtype": "array", "description": "Array(1)", "overflow": false, "properties": [
            {"name": "0", "type": "number", "value": "7"},
            {"name": "tag", "type": "string", "value": "x"}
        ]}});
        assert_eq!(describe(&tagged), "(1) [7, tag: \"x\"]");
    }

    #[test]
    fn collections_errors_and_promises_have_their_own_shapes() {
        let map = json!({"type": "object", "subtype": "map", "className": "Map", "description": "Map(1)",
            "preview": {"type": "object", "subtype": "map", "description": "Map(1)", "overflow": false,
            "properties": [], "entries": [{"key": {"type": "string", "description": "k", "overflow": false, "properties": []},
                "value": {"type": "number", "description": "1", "overflow": false, "properties": []}}]}});
        assert_eq!(describe(&map), "Map(1) {\"k\" => 1}");
        let set = json!({"type": "object", "subtype": "set", "className": "Set", "description": "Set(2)",
            "preview": {"type": "object", "subtype": "set", "description": "Set(2)", "overflow": false,
            "properties": [], "entries": [
                {"value": {"type": "number", "description": "1", "overflow": false, "properties": []}},
                {"value": {"type": "object", "description": "Object", "overflow": false,
                    "properties": [{"name": "a", "type": "number", "value": "1"}]}}]}});
        assert_eq!(describe(&set), "Set(2) {1, {a: 1}}");
        let error = json!({"type": "object", "subtype": "error", "className": "TypeError",
            "description": "TypeError: uncaught boom\n    at Object.<anonymous> (/w/js/target.js:51:9)\n    at Module._compile (node:internal/modules/cjs/loader:1965:14)",
            "objectId": "1"});
        assert_eq!(describe(&error), "TypeError: uncaught boom");
        let fulfilled = json!({"type": "object", "subtype": "promise", "className": "Promise", "description": "Promise",
            "preview": {"type": "object", "subtype": "promise", "description": "Promise", "overflow": false,
            "properties": [{"name": "[[PromiseState]]", "type": "string", "value": "fulfilled"},
                {"name": "[[PromiseResult]]", "type": "number", "value": "42"}]}});
        assert_eq!(describe(&fulfilled), "Promise {<fulfilled>: 42}");
        let pending = json!({"type": "object", "subtype": "promise", "description": "Promise",
            "preview": {"subtype": "promise", "description": "Promise", "overflow": false,
            "properties": [{"name": "[[PromiseState]]", "type": "string", "value": "pending"},
                {"name": "[[PromiseResult]]", "type": "undefined", "value": "undefined"}]}});
        assert_eq!(describe(&pending), "Promise {<pending>}");
        let date = json!({"type": "object", "subtype": "date", "className": "Date",
            "description": "Thu Jan 01 1970 01:00:00 GMT+0100", "preview": {"subtype": "date",
            "description": "Thu Jan 01 1970 01:00:00 GMT+0100", "overflow": false, "properties": []}});
        assert_eq!(describe(&date), "Thu Jan 01 1970 01:00:00 GMT+0100");
    }

    #[test]
    fn types_and_object_ids_are_reported_for_structured_values() {
        assert_eq!(
            type_label(&json!({"type": "number", "value": 1})).as_deref(),
            Some("number")
        );
        assert_eq!(
            type_label(&json!({"type": "string", "value": "x"})).as_deref(),
            Some("string")
        );
        assert_eq!(
            type_label(&json!({"type": "object", "className": "Point"})).as_deref(),
            Some("Point")
        );
        assert_eq!(
            type_label(&json!({"type": "object", "subtype": "array", "className": "Array"}))
                .as_deref(),
            Some("Array")
        );
        assert_eq!(
            type_label(&json!({"type": "object"})).as_deref(),
            Some("Object")
        );
        assert_eq!(
            type_label(&json!({"type": "function", "className": "Function"})).as_deref(),
            Some("Function")
        );
        assert_eq!(type_label(&json!({"type": "undefined"})), None);
        assert_eq!(
            type_label(&json!({"type": "object", "subtype": "null"})),
            None
        );
        assert_eq!(
            object_id(&json!({"type": "object", "objectId": "1.2.3"})),
            Some("1.2.3")
        );
        assert_eq!(
            object_id(&json!({"type": "function", "objectId": "1.2.4"})),
            Some("1.2.4")
        );
        // Symbols carry an object id but have nothing to expand.
        assert_eq!(
            object_id(&json!({"type": "symbol", "objectId": "1.2.5"})),
            None
        );
        assert_eq!(
            object_id(&json!({"type": "object", "subtype": "null"})),
            None
        );
    }

    #[test]
    fn v8_property_lists_are_read() {
        // Recorded from Node 26: the local scope of `makeCounter` paused on
        // `let count = start;`, where `count` has no value yet.
        let scope = json!({"result": [
            {"name": "start", "value": {"type": "number", "value": 10, "description": "10"},
             "writable": true, "configurable": true, "enumerable": true, "isOwn": true},
            {"name": "count", "configurable": true, "enumerable": true, "isOwn": true}
        ]});
        assert_eq!(
            properties(&scope, Dialect::V8, false),
            vec![
                Property {
                    name: "start".into(),
                    value: PropertyValue::Known(
                        json!({"type": "number", "value": 10, "description": "10"})
                    ),
                    hidden: false
                },
                Property {
                    name: "count".into(),
                    value: PropertyValue::Unavailable,
                    hidden: false
                },
            ]
        );
        // A class instance: own fields, then internal slots.
        let point = json!({"result": [
            {"name": "x", "value": {"type": "number", "value": 3, "description": "3"}, "isOwn": true},
            {"name": "y", "value": {"type": "number", "value": 4, "description": "4"}, "isOwn": true}
        ], "internalProperties": [
            {"name": "[[Prototype]]", "value": {"type": "object", "className": "Object", "description": "Object", "objectId": "1.1.92"}}
        ], "privateProperties": [
            {"name": "#secret", "value": {"type": "string", "value": "s"}}
        ]});
        let listed = properties(&point, Dialect::V8, false);
        assert_eq!(
            listed
                .iter()
                .map(|p| (p.name.as_str(), p.hidden))
                .collect::<Vec<_>>(),
            vec![
                ("x", false),
                ("y", false),
                ("#secret", true),
                ("[[Prototype]]", true)
            ]
        );
        // A map has no own properties, only internal ones.
        let map = json!({"result": [], "internalProperties": [
            {"name": "[[Prototype]]", "value": {"type": "object", "className": "Map", "description": "Map", "objectId": "1.1.88"}},
            {"name": "[[Entries]]", "value": {"type": "object", "subtype": "array", "className": "Array", "description": "Array(1)", "objectId": "1.1.89"}}
        ]});
        let listed = properties(&map, Dialect::V8, false);
        assert_eq!(listed.len(), 2);
        assert!(listed.iter().all(|p| p.hidden));
        assert_eq!(listed[1].name, "[[Entries]]");
    }

    #[test]
    fn inherited_accessors_are_listed_lazily() {
        // Recorded from Node 26: `ownProperties: false, accessorPropertiesOnly: true`
        // on an instance of a class with `get length()`.
        let accessors = json!({"result": [
            {"name": "length", "get": {"type": "function", "className": "Function",
                "description": "get length() {\n    return Math.hypot(this.x, this.y);\n  }", "objectId": "1.1.93"},
             "set": {"type": "undefined"}, "configurable": true, "enumerable": false, "isOwn": false},
            {"name": "__proto__", "get": {"type": "function", "className": "Function",
                "description": "function get __proto__() { [native code] }", "objectId": "1.1.94"},
             "set": {"type": "function", "className": "Function",
                "description": "function set __proto__() { [native code] }", "objectId": "1.1.95"},
             "configurable": true, "enumerable": false, "isOwn": false}
        ]});
        let listed = properties(&accessors, Dialect::V8, true);
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].name, "length");
        assert!(
            matches!(&listed[0].value, PropertyValue::Getter(getter) if getter["objectId"] == "1.1.93")
        );
        // The `size` of a map is evaluated by V8 itself and arrives as a value.
        let map_accessors = json!({"result": [
            {"name": "size", "value": {"type": "number", "value": 1, "description": "1"},
             "writable": false, "configurable": true, "enumerable": false, "isOwn": false},
            {"name": "__proto__", "get": {"type": "function", "objectId": "1"}, "set": {"type": "function", "objectId": "2"}, "isOwn": false}
        ]});
        let listed = properties(&map_accessors, Dialect::V8, true);
        assert_eq!(listed.len(), 1);
        assert!(matches!(&listed[0].value, PropertyValue::Known(value) if value["value"] == 1));
        // Internal slots are not repeated in the accessor listing.
        assert!(
            properties(
                &json!({"result": [], "internalProperties": [
            {"name": "[[Prototype]]", "value": {"type": "object"}}]}),
                Dialect::V8,
                true
            )
            .is_empty()
        );
    }

    #[test]
    fn webkit_property_lists_use_another_key() {
        let response = json!({"properties": [
            {"name": "a", "value": {"type": "number", "value": 1, "description": "1"}, "isOwn": true},
            {"name": "b", "get": {"type": "function", "objectId": "g"}, "isOwn": true},
            {"name": "write_only", "set": {"type": "function", "objectId": "s"}, "isOwn": true}
        ], "internalProperties": [
            {"name": "targetFunction", "value": {"type": "function", "objectId": "t", "description": "function f() {}"}}
        ]});
        let listed = properties(&response, Dialect::WebKit, false);
        assert_eq!(
            listed.iter().map(|p| p.name.as_str()).collect::<Vec<_>>(),
            vec!["a", "b", "targetFunction"]
        );
        assert!(matches!(listed[1].value, PropertyValue::Getter(_)));
        // V8 would not look under `properties`.
        assert!(
            properties(&response, Dialect::V8, false)
                .iter()
                .all(|p| p.hidden)
        );
        assert!(properties(&json!({}), Dialect::WebKit, false).is_empty());
    }

    #[test]
    fn member_expressions_follow_javascript_syntax() {
        assert_eq!(
            member_expression(Some("point"), "x").as_deref(),
            Some("point.x")
        );
        assert_eq!(
            member_expression(Some("items"), "2").as_deref(),
            Some("items[2]")
        );
        assert_eq!(
            member_expression(Some("headers"), "content-type").as_deref(),
            Some("headers[\"content-type\"]")
        );
        assert_eq!(
            member_expression(Some("a.b"), "$c_1").as_deref(),
            Some("a.b.$c_1")
        );
        assert_eq!(member_expression(Some("o"), "Symbol(tag)"), None);
        assert_eq!(member_expression(None, "x"), None);
        assert_eq!(member_expression(Some("o"), ""), None);
        assert!(
            is_identifier("total")
                && is_identifier("_x")
                && is_identifier("$")
                && is_identifier("café")
        );
        assert!(!is_identifier("2fast") && !is_identifier("a-b") && !is_identifier(""));
    }

    #[test]
    fn scopes_are_named_and_the_global_one_is_expensive() {
        let label = |scope: Value| scope_label(&scope, false, Dialect::V8);
        assert_eq!(
            label(json!({"type": "local", "name": "makeCounter"})),
            ("Local".to_owned(), false)
        );
        assert_eq!(
            label(json!({"type": "closure", "name": "makeCounter"})),
            ("Closure (makeCounter)".to_owned(), false)
        );
        assert_eq!(
            label(json!({"type": "closure"})),
            ("Closure".to_owned(), false)
        );
        assert_eq!(label(json!({"type": "block"})), ("Block".to_owned(), false));
        assert_eq!(
            label(json!({"type": "module"})),
            ("Module".to_owned(), false)
        );
        assert_eq!(
            label(json!({"type": "script"})),
            ("Script".to_owned(), false)
        );
        assert_eq!(
            label(json!({"type": "global"})),
            ("Global".to_owned(), true)
        );
        assert_eq!(label(json!({"type": "catch"})), ("Catch".to_owned(), false));
        assert_eq!(
            label(json!({"type": "wasm-expression-stack"})).0,
            "Wasm-expression-stack"
        );
        assert_eq!(label(json!({})).0, "Scope");
        // WebKit: the innermost closure scope is the function's own.
        assert_eq!(
            scope_label(
                &json!({"type": "closure", "name": "f"}),
                true,
                Dialect::WebKit
            )
            .0,
            "Local"
        );
        assert_eq!(
            scope_label(
                &json!({"type": "closure", "name": "f"}),
                false,
                Dialect::WebKit
            )
            .0,
            "Closure (f)"
        );
        assert_eq!(
            scope_label(&json!({"type": "closure", "name": "f"}), true, Dialect::V8).0,
            "Closure (f)"
        );
        assert_eq!(
            scope_label(&json!({"type": "nestedLexical"}), false, Dialect::WebKit).0,
            "Block"
        );
        assert_eq!(
            scope_label(
                &json!({"type": "globalLexicalEnvironment"}),
                false,
                Dialect::WebKit
            )
            .0,
            "Script"
        );
    }

    #[test]
    fn frames_are_named_after_their_function() {
        assert_eq!(
            frame_name(&json!({"functionName": "makeCounter"})),
            "makeCounter"
        );
        assert_eq!(frame_name(&json!({"functionName": ""})), "(anonymous)");
        assert_eq!(frame_name(&json!({})), "(anonymous)");
    }

    #[test]
    fn the_first_pause_is_the_entry_unless_a_breakpoint_was_hit() {
        let first = PauseContext {
            first: true,
            ..Default::default()
        };
        // Node 26, nothing on the first line.
        let on_start = json!({"reason": "Break on start", "hitBreakpoints": [], "callFrames": []});
        assert_eq!(classify_pause(&on_start, first), PauseKind::Entry);
        assert!(hit_breakpoints(&on_start, Dialect::V8).is_empty());
        // Node 26, with a breakpoint on the first line: both reasons at once.
        let both = json!({"reason": "ambiguous", "hitBreakpoints": ["1:0:0:file:///w/js/target.js"],
            "data": {"reasons": [{"reason": "Break on start"}, {"reason": "other"}]}});
        assert_eq!(
            hit_breakpoints(&both, Dialect::V8),
            vec!["1:0:0:file:///w/js/target.js"]
        );
        assert_eq!(
            classify_pause(
                &both,
                PauseContext {
                    hit_known_breakpoint: true,
                    ..first
                }
            ),
            PauseKind::Breakpoint
        );
        // Older runtimes do not name the entry pause; it is still the first.
        assert_eq!(
            classify_pause(&json!({"reason": "other"}), first),
            PauseKind::Entry
        );
        // An exception is never mistaken for the entry.
        assert!(matches!(
            classify_pause(
                &json!({"reason": "exception", "data": {"type": "string", "value": "x"}}),
                first
            ),
            PauseKind::Exception(_)
        ));
    }

    #[test]
    fn later_pauses_are_classified_by_what_caused_them() {
        let later = PauseContext::default();
        let hit = json!({"reason": "other", "hitBreakpoints": ["1:42:0:file:///w/js/target.js"]});
        assert_eq!(
            classify_pause(
                &hit,
                PauseContext {
                    hit_known_breakpoint: true,
                    ..later
                }
            ),
            PauseKind::Breakpoint
        );
        assert_eq!(
            classify_pause(&json!({"reason": "step", "hitBreakpoints": []}), later),
            PauseKind::Step
        );
        // Stepping onto a line with a breakpoint counts as the breakpoint.
        let step_onto = json!({"reason": "ambiguous", "hitBreakpoints": ["1:42:0:x"],
            "data": {"reasons": [{"reason": "step"}, {"reason": "other"}]}});
        assert_eq!(
            classify_pause(
                &step_onto,
                PauseContext {
                    hit_known_breakpoint: true,
                    stepping: true,
                    ..later
                }
            ),
            PauseKind::Breakpoint
        );
        assert_eq!(
            classify_pause(
                &json!({"reason": "ambiguous", "data": {"reasons": [{"reason": "step"}, {"reason": "other"}]}}),
                later
            ),
            PauseKind::Step
        );
        // `Debugger.pause` reports "other", like a `debugger` statement does.
        assert_eq!(
            classify_pause(
                &json!({"reason": "other"}),
                PauseContext {
                    pause_requested: true,
                    ..later
                }
            ),
            PauseKind::Pause
        );
        assert_eq!(
            classify_pause(&json!({"reason": "other"}), later),
            PauseKind::DebuggerStatement
        );
        assert_eq!(
            classify_pause(
                &json!({"reason": "other"}),
                PauseContext {
                    stepping: true,
                    ..later
                }
            ),
            PauseKind::Step
        );
        assert_eq!(
            classify_pause(&json!({"reason": "XHR"}), later),
            PauseKind::Other("XHR".into())
        );
        assert_eq!(
            classify_pause(&json!({}), later),
            PauseKind::DebuggerStatement
        );
    }

    #[test]
    fn exception_pauses_describe_what_was_thrown() {
        // Recorded from Node 26.
        let paused = json!({"reason": "exception", "hitBreakpoints": [], "data": {
            "type": "object", "subtype": "error", "className": "TypeError",
            "description": "TypeError: uncaught boom\n    at Object.<anonymous> (/w/js/target.js:51:9)",
            "objectId": "1.1.5", "uncaught": true}});
        assert_eq!(
            classify_pause(&paused, PauseContext::default()),
            PauseKind::Exception(Some("TypeError: uncaught boom".into()))
        );
        let thrown_string =
            json!({"reason": "exception", "data": {"type": "string", "value": "just text"}});
        assert_eq!(
            classify_pause(&thrown_string, PauseContext::default()),
            PauseKind::Exception(Some("just text".into()))
        );
        let rejected = json!({"reason": "promiseRejection", "data": {"type": "number", "value": 42, "description": "42"}});
        assert_eq!(
            classify_pause(&rejected, PauseContext::default()),
            PauseKind::Exception(Some("42".into()))
        );
        assert_eq!(
            classify_pause(&json!({"reason": "exception"}), PauseContext::default()),
            PauseKind::Exception(None)
        );
        assert_eq!(
            classify_pause(&json!({"reason": "assert"}), PauseContext::default()),
            PauseKind::Exception(Some("An assertion failed.".into()))
        );
    }

    #[test]
    fn a_syntax_error_is_named_whatever_stands_in_front_of_it() {
        // What Node 22 says of a file it cannot compile: the place comes
        // first, the error after it.
        let stack = "/w/js/broken.js:1\nconst = ;\n      ^\n\nSyntaxError: Unexpected token '='\n    at wrapSafe (node:internal/modules/cjs/loader:1464:18)\n    at Module._compile (node:internal/modules/cjs/loader:1495:20)";
        let paused = json!({"reason": "exception", "hitBreakpoints": [], "data": {
            "type": "object", "subtype": "error", "className": "SyntaxError",
            "description": stack, "objectId": "1.1.5", "uncaught": true}});
        assert_eq!(
            classify_pause(&paused, PauseContext::default()),
            PauseKind::Exception(Some("SyntaxError: Unexpected token '='".into()))
        );
        assert_eq!(
            error_line(stack, Some("SyntaxError")),
            "SyntaxError: Unexpected token '='"
        );
        // The line that fails may itself be nothing but marks.
        assert_eq!(
            error_line(
                "/w/a.js:1\n^^\n^^\n\nSyntaxError: Unexpected token '^'\n    at x",
                Some("SyntaxError")
            ),
            "SyntaxError: Unexpected token '^'"
        );

        // Everything else keeps its first line: a stack that starts with
        // the error, as nearly all do …
        assert_eq!(
            error_line("TypeError: boom\n    at f (/w/a.js:1:1)", Some("TypeError")),
            "TypeError: boom"
        );
        // … a message that quotes source text of its own …
        assert_eq!(
            error_line(
                "Error: cannot parse\nlet = 1\n    ^\n\nexpected a name\n    at parse (/w/p.js:9:3)",
                Some("Error")
            ),
            "Error: cannot parse"
        );
        // … an error whose name is not its class's, without a place in
        // front of it …
        assert_eq!(
            error_line(
                "Failure: gave up\nError: the cause\n    at g",
                Some("Error")
            ),
            "Failure: gave up"
        );
        // … and a description of which nothing is known.
        assert_eq!(
            error_line("/w/a.js:1\nx\n^\n\nSyntaxError: no", None),
            "/w/a.js:1"
        );
        assert_eq!(error_line("", Some("Error")), "");
    }

    #[test]
    fn webkit_pauses_name_their_breakpoint_in_the_data() {
        let paused = json!({"reason": "Breakpoint", "data": {"breakpointId": "file:///w/a.ts:3:0"}, "callFrames": []});
        assert_eq!(
            hit_breakpoints(&paused, Dialect::WebKit),
            vec!["file:///w/a.ts:3:0"]
        );
        assert!(hit_breakpoints(&paused, Dialect::V8).is_empty());
        let context = PauseContext::default();
        assert_eq!(classify_pause(&paused, context), PauseKind::Breakpoint);
        // The entry pause of `--inspect-brk`, whatever it is called.
        assert_eq!(
            classify_pause(
                &json!({"reason": "PauseOnNextStatement"}),
                PauseContext {
                    first: true,
                    ..context
                }
            ),
            PauseKind::Entry
        );
        assert_eq!(
            classify_pause(
                &json!({"reason": "Breakpoint", "data": {"breakpointId": "internal"}}),
                PauseContext {
                    first: true,
                    ..context
                }
            ),
            PauseKind::Entry
        );
        assert_eq!(
            classify_pause(&json!({"reason": "DebuggerStatement"}), context),
            PauseKind::DebuggerStatement
        );
        assert_eq!(
            classify_pause(&json!({"reason": "PauseOnNextStatement"}), context),
            PauseKind::Pause
        );
    }

    #[test]
    fn failed_evaluations_yield_their_first_line() {
        // Recorded from Node 26: `nosuch.x` evaluated on a call frame.
        let reference = json!({"result": {"type": "object", "subtype": "error", "className": "ReferenceError",
            "description": "ReferenceError: nosuch is not defined\n    at eval (eval at makeCounter (/w/js/target.js:9:15), <anonymous>:1:1)\n    at makeCounter (/w/js/target.js:9:15)",
            "objectId": "1.1.101"},
            "exceptionDetails": {"exceptionId": 2, "text": "Uncaught", "lineNumber": 0, "columnNumber": 0, "scriptId": "91",
            "exception": {"type": "object", "subtype": "error", "className": "ReferenceError",
                "description": "ReferenceError: nosuch is not defined\n    at eval", "objectId": "1.1.102"}}});
        assert_eq!(
            evaluation_error(&reference).as_deref(),
            Some("ReferenceError: nosuch is not defined")
        );
        let syntax = json!({"result": {"type": "object", "subtype": "error", "className": "SyntaxError",
            "description": "SyntaxError: Unexpected identifier 'error'\n    at makeCounter (/w/js/target.js:9:15)"},
            "exceptionDetails": {"exceptionId": 3, "text": "Uncaught", "lineNumber": 0, "columnNumber": 7}});
        assert_eq!(
            evaluation_error(&syntax).as_deref(),
            Some("SyntaxError: Unexpected identifier 'error'")
        );
        // A side effect refused during a hover.
        let side_effect = json!({"result": {"type": "object", "subtype": "error", "className": "EvalError",
            "description": "EvalError: Possible side-effect in debug-evaluate"},
            "exceptionDetails": {"text": "Uncaught"}});
        assert_eq!(
            evaluation_error(&side_effect).as_deref(),
            Some("EvalError: Possible side-effect in debug-evaluate")
        );
        // WebKit flags a throw instead of describing it.
        let webkit = json!({"result": {"type": "object", "subtype": "error", "className": "TypeError",
            "description": "TypeError: undefined is not an object"}, "wasThrown": true});
        assert_eq!(
            evaluation_error(&webkit).as_deref(),
            Some("TypeError: undefined is not an object")
        );
        assert_eq!(
            evaluation_error(&json!({"exceptionDetails": {"text": "Something odd"}})).as_deref(),
            Some("Something odd")
        );
        assert_eq!(
            evaluation_error(&json!({"exceptionDetails": {"text": "Uncaught"}})).as_deref(),
            Some("The expression could not be evaluated.")
        );
        // Success.
        assert_eq!(
            evaluation_error(
                &json!({"result": {"type": "number", "value": 40, "description": "40"}})
            ),
            None
        );
        assert_eq!(
            evaluation_error(
                &json!({"result": {"type": "number", "value": 1}, "wasThrown": false})
            ),
            None
        );
    }

    #[test]
    fn console_calls_are_rendered_like_the_console_prints_them() {
        // Recorded from Node 26: `console.log('total', total)`.
        let log = json!({"type": "log", "args": [{"type": "string", "value": "total"},
            {"type": "number", "value": 3, "description": "3"}], "executionContextId": 1,
            "timestamp": 1795531234831.712, "stackTrace": {"callFrames": []}});
        assert_eq!(
            console_call(&log),
            Some((OutputCategory::Stdout, "total 3\n".to_owned()))
        );
        // `console.error('on stderr')`.
        let error = json!({"type": "error", "args": [{"type": "string", "value": "on stderr"}]});
        assert_eq!(
            console_call(&error),
            Some((OutputCategory::Stderr, "on stderr\n".to_owned()))
        );
        // Objects use their preview; nested strings are quoted, top-level ones are not.
        let mixed = json!({"type": "log", "args": [
            {"type": "string", "value": "caught boom"},
            {"type": "object", "className": "Object", "description": "Object", "objectId": "1",
             "preview": {"type": "object", "description": "Object", "overflow": false,
             "properties": [{"name": "name", "type": "string", "value": "quark"}]}},
            {"type": "number", "value": 8, "description": "8"},
            {"type": "undefined"}]});
        assert_eq!(
            console_call(&mixed).unwrap().1,
            "caught boom {name: \"quark\"} 8 undefined\n"
        );
        assert_eq!(
            console_call(
                &json!({"type": "warning", "args": [{"type": "string", "value": "careful"}]})
            )
            .unwrap()
            .0,
            OutputCategory::Stderr
        );
        assert_eq!(
            console_call(&json!({"type": "info", "args": []})),
            Some((OutputCategory::Stdout, "\n".to_owned()))
        );
        assert_eq!(
            console_call(
                &json!({"type": "assert", "args": [{"type": "string", "value": "x > 1"}]})
            ),
            Some((
                OutputCategory::Stderr,
                "Assertion failed: x > 1\n".to_owned()
            ))
        );
        assert_eq!(console_call(&json!({"type": "clear", "args": []})), None);
        assert_eq!(console_call(&json!({"type": "endGroup", "args": []})), None);
    }

    #[test]
    fn console_format_strings_are_expanded() {
        let call = |args: Value| {
            console_call(&json!({"type": "log", "args": args}))
                .unwrap()
                .1
        };
        assert_eq!(
            call(
                json!([{"type": "string", "value": "%s is %d years and %i%% done"},
                {"type": "string", "value": "Ada"}, {"type": "number", "value": 36, "description": "36"},
                {"type": "number", "value": 50, "description": "50"}])
            ),
            "Ada is 36 years and 50% done\n"
        );
        // Styling is dropped, surplus arguments are appended, missing ones
        // leave the placeholder.
        assert_eq!(
            call(json!([{"type": "string", "value": "%cstyled%c %o %s"},
                {"type": "string", "value": "color: red"}, {"type": "string", "value": ""},
                {"type": "object", "subtype": "array", "description": "Array(2)"}])),
            "styled Array(2) %s\n"
        );
        assert_eq!(
            call(
                json!([{"type": "string", "value": "100%"}, {"type": "number", "value": 1, "description": "1"}])
            ),
            "100% 1\n"
        );
        // A first argument that is not a string is not a format.
        assert_eq!(
            call(
                json!([{"type": "number", "value": 1, "description": "1"}, {"type": "string", "value": "%s"}])
            ),
            "1 %s\n"
        );
    }

    #[test]
    fn webkit_console_messages_are_rendered() {
        let message = json!({"message": {"source": "console-api", "level": "log", "type": "log",
            "text": "total 3", "parameters": [{"type": "string", "value": "total"},
            {"type": "number", "value": 3, "description": "3"}]}});
        assert_eq!(
            console_message(&message),
            Some((OutputCategory::Stdout, "total 3\n".to_owned()))
        );
        let plain = json!({"message": {"source": "javascript", "level": "error", "text": "ReferenceError: x"}});
        assert_eq!(
            console_message(&plain),
            Some((OutputCategory::Stderr, "ReferenceError: x\n".to_owned()))
        );
        assert_eq!(console_message(&json!({})), None);
    }

    #[test]
    fn inspector_addresses_are_found_in_startup_output() {
        assert_eq!(
            find_ws_url("Debugger listening on ws://127.0.0.1:32987/0e0c8bed-5d96-48cd-9774-be15c3c27814\nFor help, see: https://nodejs.org/learn/getting-started/debugging\n").as_deref(),
            Some("ws://127.0.0.1:32987/0e0c8bed-5d96-48cd-9774-be15c3c27814")
        );
        assert_eq!(
            find_ws_url("--------------------- Bun Inspector ---------------------\nListening:\n  ws://localhost:6499/abc123\nInspect in browser:\n  https://debug.bun.sh/#localhost:6499/abc123\n").as_deref(),
            Some("ws://localhost:6499/abc123")
        );
        assert_eq!(find_ws_url("Debugger listening on ws://"), None);
        assert_eq!(find_ws_url("nothing here"), None);
        assert_eq!(
            find_ws_url("see \"ws://[::1]:9229/x\" now").as_deref(),
            Some("ws://[::1]:9229/x")
        );
    }

    #[test]
    fn log_messages_become_template_literals() {
        assert_eq!(log_template("total is {total}"), "total is ${total}");
        assert_eq!(
            log_template("{a} + {b} = {a + b}"),
            "${a} + ${b} = ${a + b}"
        );
        assert_eq!(log_template("plain text"), "plain text");
        // Nested braces belong to the expression.
        assert_eq!(
            log_template("{items.map(x => ({v: x}))} done"),
            "${items.map(x => ({v: x}))} done"
        );
        // Characters that mean something in a template literal are escaped;
        // a dollar sign in front of a placeholder is just a dollar sign.
        assert_eq!(
            log_template("a `tick` and \\ and ${x}"),
            "a \\`tick\\` and \\\\ and \\$${x}"
        );
        assert_eq!(
            log_template("costs $5 or ${ not closed"),
            "costs $5 or \\${ not closed"
        );
        // Braces that are not placeholders stay text.
        assert_eq!(
            log_template("empty {} and open { brace"),
            "empty {} and open { brace"
        );
        assert_eq!(log_template("{ }"), "{ }");
        assert_eq!(log_template(""), "");
    }

    #[test]
    fn hit_counts_are_translated_to_tests() {
        assert_eq!(hit_test("5").unwrap(), "n >= 5");
        assert_eq!(hit_test(" >= 5 ").unwrap(), "n >= 5");
        assert_eq!(hit_test(">3").unwrap(), "n > 3");
        assert_eq!(hit_test("< 3").unwrap(), "n < 3");
        assert_eq!(hit_test("<=3").unwrap(), "n <= 3");
        assert_eq!(hit_test("== 2").unwrap(), "n === 2");
        assert_eq!(hit_test("=2").unwrap(), "n === 2");
        assert_eq!(hit_test("!= 2").unwrap(), "n !== 2");
        assert_eq!(hit_test("% 2").unwrap(), "n % 2 === 0");
        for bad in ["", "often", "% 0", "5 times", ">> 2", "-1", "3.5"] {
            let error = hit_test(bad).unwrap_err();
            assert!(error.contains("not understood"), "{bad:?}: {error}");
        }
    }

    #[test]
    fn plain_and_conditional_breakpoints_need_no_wrapping() {
        assert_eq!(breakpoint_condition(&breakpoint(), "k"), Ok(None));
        let conditional = SourceBreakpoint {
            condition: Some("  step > 100 ".into()),
            ..breakpoint()
        };
        assert_eq!(
            breakpoint_condition(&conditional, "k"),
            Ok(Some("step > 100".into()))
        );
        let blank = SourceBreakpoint {
            condition: Some("  ".into()),
            log_message: Some(String::new()),
            hit_condition: Some(" ".into()),
            ..breakpoint()
        };
        assert_eq!(breakpoint_condition(&blank, "k"), Ok(None));
    }

    #[test]
    fn log_points_print_and_never_stop() {
        let log = SourceBreakpoint {
            log_message: Some("sum is {sum}".into()),
            ..breakpoint()
        };
        assert_eq!(
            breakpoint_condition(&log, "k").unwrap().unwrap(),
            "(()=>{try{console.log(`sum is ${sum}`)}catch(e){console.log(\"Log point failed: \"+e)}return false;})()"
        );
        // With a condition the message is only printed when it holds; a
        // trailing comment in the condition cannot swallow the rest.
        let conditional = SourceBreakpoint {
            condition: Some("sum > 1 // only big ones".into()),
            ..log
        };
        let expression = breakpoint_condition(&conditional, "k").unwrap().unwrap();
        assert!(
            expression.starts_with(
                "(()=>{if(!(sum > 1 // only big ones\n))return false;try{console.log("
            )
        );
        assert!(expression.ends_with("return false;})()"));
    }

    #[test]
    fn hit_counts_are_kept_in_the_runtime() {
        let counted = SourceBreakpoint {
            hit_condition: Some("3".into()),
            ..breakpoint()
        };
        let expression = breakpoint_condition(&counted, "/w/a.js:3")
            .unwrap()
            .unwrap();
        assert_eq!(
            expression,
            "(()=>{const h=globalThis.__quarkHits||(globalThis.__quarkHits=new Map());const n=(h.get(\"/w/a.js:3\")||0)+1;h.set(\"/w/a.js:3\",n);if(!(n >= 3))return false;return true;})()"
        );
        // Condition first, then the count, then the log.
        let everything = SourceBreakpoint {
            condition: Some("ok".into()),
            hit_condition: Some("% 2".into()),
            log_message: Some("hit".into()),
            ..breakpoint()
        };
        let expression = breakpoint_condition(&everything, "k").unwrap().unwrap();
        let condition_at = expression.find("if(!(ok").unwrap();
        let count_at = expression.find("n % 2 === 0").unwrap();
        let log_at = expression.find("console.log(`hit`)").unwrap();
        assert!(condition_at < count_at && count_at < log_at);
        // A hit count that makes no sense is reported, not ignored.
        let bad = SourceBreakpoint {
            hit_condition: Some("sometimes".into()),
            ..breakpoint()
        };
        assert!(
            breakpoint_condition(&bad, "k")
                .unwrap_err()
                .contains("not understood")
        );
    }
}
