// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! Translating what debug adapters say into Quark's debug protocol.
//!
//! Everything here is a pure function of JSON, so that the quirks of each
//! adapter can be pinned down by tests on recorded messages.

use quark_protocol::{
    Error, Result,
    debug::{
        BreakpointStatus, DebugThread, EvalResult, OutputCategory, Scope, SourceBreakpoint,
        StackFrame, Variable,
    },
};
use serde_json::{Map, Value, json};

use crate::{
    adapters::AdapterKind,
    session::unverified,
    util::{last_nonblank_line, to_one_based, to_zero_based},
};

fn text(value: &Value, key: &str) -> Option<String> {
    value
        .get(key)
        .and_then(Value::as_str)
        .map(str::to_owned)
        .filter(|text| !text.is_empty())
}

fn integer(value: &Value, key: &str) -> Option<i64> {
    let field = value.get(key)?;
    field
        .as_i64()
        // Some adapters send whole numbers as floats.
        .or_else(|| field.as_f64().map(|number| number as i64))
}

/// The console category of an `output` event; `None` for output that is not
/// meant for people (telemetry).
pub(crate) fn output_category(category: Option<&str>) -> Option<OutputCategory> {
    match category.unwrap_or("console") {
        "stdout" => Some(OutputCategory::Stdout),
        "stderr" => Some(OutputCategory::Stderr),
        "important" => Some(OutputCategory::Important),
        "telemetry" => None,
        _ => Some(OutputCategory::Console),
    }
}

/// A thread from a `threads` response.
pub(crate) fn thread(value: &Value) -> Option<DebugThread> {
    let id = integer(value, "id")?;
    Some(DebugThread {
        id,
        name: text(value, "name").unwrap_or_else(|| format!("Thread {id}")),
    })
}

/// A frame from a `stackTrace` response.
///
/// `path` is whatever the adapter put in `source.path`; the session decides
/// whether that is a file the editor can open.
pub(crate) fn stack_frame(value: &Value) -> StackFrame {
    let source = value.get("source").filter(|source| source.is_object());
    let frame_hint = value.get("presentationHint").and_then(Value::as_str);
    let source_hint = source
        .and_then(|source| source.get("presentationHint"))
        .and_then(Value::as_str);
    let subtle =
        matches!(frame_hint, Some("subtle" | "label")) || source_hint == Some("deemphasize");
    StackFrame {
        id: integer(value, "id").unwrap_or_default(),
        name: text(value, "name").unwrap_or_else(|| "(unknown)".to_owned()),
        // A label is a separator between stacks, not a place in a file.
        path: source
            .filter(|_| frame_hint != Some("label"))
            .and_then(|source| text(source, "path")),
        line: to_zero_based(integer(value, "line").unwrap_or(0)),
        col: to_zero_based(integer(value, "column").unwrap_or(0)),
        subtle,
    }
}

/// A scope from a `scopes` response.
pub(crate) fn scope(value: &Value) -> Scope {
    let hint = value.get("presentationHint").and_then(Value::as_str);
    Scope {
        name: text(value, "name").unwrap_or_else(|| "Scope".to_owned()),
        variables_ref: integer(value, "variablesReference").unwrap_or(0),
        expensive: value
            .get("expensive")
            .and_then(Value::as_bool)
            .unwrap_or(false)
            // GDB claims its sixty-odd registers are cheap; they are not
            // something to fetch on every step either.
            || hint == Some("registers"),
    }
}

/// How many named and indexed children an adapter announced for a variable,
/// scope or evaluation result.
pub(crate) fn child_counts(value: &Value) -> (u64, u64) {
    let count = |key| {
        integer(value, key)
            .and_then(|number| u64::try_from(number).ok())
            .unwrap_or(0)
    };
    (count("namedVariables"), count("indexedVariables"))
}

/// What to show for a value: the adapter's text, or a placeholder when it
/// has nothing to say about a structured value (GDB sends an empty string
/// for every struct without a pretty-printer).
pub(crate) fn display_value(value: &str, type_name: Option<&str>, has_children: bool) -> String {
    if value.is_empty() && has_children && type_name.is_some_and(|name| !name.is_empty()) {
        "{…}".to_owned()
    } else {
        value.to_owned()
    }
}

/// A variable from a `variables` response.
pub(crate) fn variable(value: &Value) -> Variable {
    let variables_ref = integer(value, "variablesReference").unwrap_or(0).max(0);
    let type_name = text(value, "type");
    Variable {
        name: text(value, "name").unwrap_or_default(),
        value: display_value(
            value.get("value").and_then(Value::as_str).unwrap_or(""),
            type_name.as_deref(),
            variables_ref != 0,
        ),
        type_name,
        variables_ref,
        evaluate_name: text(value, "evaluateName"),
    }
}

/// The body of an `evaluate` response.
pub(crate) fn eval_result(body: &Value) -> EvalResult {
    let variables_ref = integer(body, "variablesReference").unwrap_or(0).max(0);
    let type_name = text(body, "type");
    EvalResult {
        result: display_value(
            body.get("result").and_then(Value::as_str).unwrap_or(""),
            type_name.as_deref(),
            variables_ref != 0,
        ),
        type_name,
        variables_ref,
    }
}

/// The status of a breakpoint the user asked for on `requested_line`, from
/// the adapter's description of it.
pub(crate) fn breakpoint_status(requested_line: u32, breakpoint: &Value) -> BreakpointStatus {
    let verified = breakpoint
        .get("verified")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let message = text(breakpoint, "message").or_else(|| {
        if verified {
            return None;
        }
        // GDB explains itself with a `reason` only.
        match breakpoint.get("reason").and_then(Value::as_str) {
            Some("pending") => Some("No code has been loaded for this line yet.".to_owned()),
            Some("failed") => Some("The debugger could not set this breakpoint.".to_owned()),
            _ => None,
        }
    });
    BreakpointStatus {
        requested_line,
        line: integer(breakpoint, "line")
            .filter(|line| *line > 0)
            .map(to_zero_based)
            .unwrap_or(requested_line),
        verified,
        message,
    }
}

/// Decide which of the user's breakpoints of one file to send to an adapter.
///
/// Returns the breakpoints to send, each with its index in `wanted`, and a
/// status for every wanted breakpoint: the ones that are sent start out
/// unverified, the others carry the reason they were held back. Disabled
/// breakpoints are not sent at all, and neither is anything the adapter did
/// not announce support for — a condition silently ignored would turn a
/// conditional breakpoint into one that always stops.
pub(crate) fn plan_breakpoints(
    wanted: &[SourceBreakpoint],
    capabilities: &Value,
) -> (Vec<(usize, Value)>, Vec<BreakpointStatus>) {
    let supports = |capability: &str| {
        capabilities
            .get(capability)
            .and_then(Value::as_bool)
            .unwrap_or(false)
    };
    let given = |text: &Option<String>| {
        text.as_deref()
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .map(str::to_owned)
    };
    let mut requests = Vec::new();
    let mut statuses = Vec::with_capacity(wanted.len());
    for (index, breakpoint) in wanted.iter().enumerate() {
        if !breakpoint.enabled {
            statuses.push(unverified(breakpoint, None));
            continue;
        }
        let condition = given(&breakpoint.condition);
        let hit_condition = given(&breakpoint.hit_condition);
        let log_message = given(&breakpoint.log_message);
        let unsupported = if condition.is_some() && !supports("supportsConditionalBreakpoints") {
            Some("This debugger does not support conditional breakpoints.")
        } else if hit_condition.is_some() && !supports("supportsHitConditionalBreakpoints") {
            Some("This debugger does not support hit counts on breakpoints.")
        } else if log_message.is_some() && !supports("supportsLogPoints") {
            Some("This debugger does not support log points.")
        } else {
            None
        };
        if unsupported.is_some() {
            statuses.push(unverified(breakpoint, unsupported));
            continue;
        }
        let mut request = Map::new();
        request.insert("line".into(), json!(to_one_based(breakpoint.line)));
        if let Some(condition) = condition {
            request.insert("condition".into(), json!(condition));
        }
        if let Some(hit_condition) = hit_condition {
            request.insert("hitCondition".into(), json!(hit_condition));
        }
        if let Some(log_message) = log_message {
            request.insert("logMessage".into(), json!(log_message));
        }
        requests.push((index, Value::Object(request)));
        statuses.push(unverified(breakpoint, None));
    }
    (requests, statuses)
}

/// What a `stopped` event says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Stop {
    /// The reason, with the kinds of breakpoint folded into `breakpoint`.
    pub(crate) reason: String,
    /// A sentence about the stop, when the adapter offers one.
    pub(crate) description: Option<String>,
    /// The thread that caused the stop.
    pub(crate) thread: Option<i64>,
    /// The adapter's ids of the breakpoints that were hit.
    pub(crate) hit_breakpoints: Vec<i64>,
}

/// Read the body of a `stopped` event.
pub(crate) fn stop(body: &Value) -> Stop {
    let reason = match body
        .get("reason")
        .and_then(Value::as_str)
        .unwrap_or("pause")
    {
        "function breakpoint" | "instruction breakpoint" | "data breakpoint" => "breakpoint",
        other => other,
    }
    .to_owned();
    let description = text(body, "description");
    let detail = text(body, "text");
    let description = match (detail, description) {
        // debugpy: text is the exception type, description its message.
        (Some(detail), Some(description)) if reason == "exception" => {
            if description.contains(&detail) {
                Some(description)
            } else if detail.contains(&description) {
                Some(detail)
            } else {
                Some(format!("{detail}: {description}"))
            }
        }
        (detail, description) => description.or(detail),
    };
    Stop {
        reason,
        description,
        thread: integer(body, "threadId"),
        hit_breakpoints: body
            .get("hitBreakpointIds")
            .and_then(Value::as_array)
            .map(|ids| ids.iter().filter_map(Value::as_i64).collect())
            .unwrap_or_default(),
    }
}

/// A one-line description of an exception from an `exceptionInfo` response.
pub(crate) fn exception_description(body: &Value) -> Option<String> {
    let id = text(body, "exceptionId");
    let description = text(body, "description").or_else(|| {
        body.get("details")
            .and_then(|details| text(details, "message"))
    });
    match (id, description) {
        (Some(id), Some(description)) if !description.contains(&id) => {
            Some(format!("{id}: {description}"))
        }
        (_, Some(description)) => Some(description),
        (id, None) => id,
    }
}

/// Signals that end a program unless it handles them: stopping on one of
/// them is, for the user, an exception.
const FATAL_SIGNALS: [&str; 6] = ["SIGSEGV", "SIGBUS", "SIGILL", "SIGFPE", "SIGABRT", "SIGSYS"];

/// What GDB's `info program` says about the signal the program stopped
/// with: `(name, description)`, as in `("SIGSEGV", "Segmentation fault")`.
pub(crate) fn gdb_stop_signal(info_program: &str) -> Option<(String, String)> {
    let line = info_program
        .lines()
        .map(str::trim)
        .find(|line| line.starts_with("It stopped") && line.contains(" signal "))?;
    let (_, rest) = line.split_once(" signal ")?;
    let rest = rest.trim().trim_end_matches('.');
    let (name, description) = match rest.split_once(',') {
        Some((name, description)) => (name.trim(), description.trim()),
        None => (rest, ""),
    };
    if name.is_empty() {
        return None;
    }
    Some((name.to_owned(), description.to_owned()))
}

/// The reason and description to report for a stop on signal `name`.
pub(crate) fn signal_stop(name: &str, description: &str) -> (&'static str, String) {
    let reason = if FATAL_SIGNALS.contains(&name) {
        "exception"
    } else {
        "signal"
    };
    let text = if description.is_empty() {
        name.to_owned()
    } else {
        format!("{description} ({name})")
    };
    (reason, text)
}

/// The conventional name of signal `number` on Linux, where GDB's
/// `$_exitsignal` uses the system's numbering.
pub(crate) fn linux_signal_name(number: i64) -> Option<&'static str> {
    Some(match number {
        1 => "SIGHUP",
        2 => "SIGINT",
        3 => "SIGQUIT",
        4 => "SIGILL",
        5 => "SIGTRAP",
        6 => "SIGABRT",
        7 => "SIGBUS",
        8 => "SIGFPE",
        9 => "SIGKILL",
        10 => "SIGUSR1",
        11 => "SIGSEGV",
        12 => "SIGUSR2",
        13 => "SIGPIPE",
        14 => "SIGALRM",
        15 => "SIGTERM",
        _ => return None,
    })
}

/// True for the lines GDB prints about its own housekeeping, which say
/// nothing the UI does not already show (breakpoint markers) or that
/// matters to the user.
pub(crate) fn is_gdb_noise(line: &str) -> bool {
    let line = line.trim();
    // Errors are prefixed with an emoji when GDB's styling is on.
    let line = line
        .trim_start_matches(|c: char| !c.is_ascii())
        .trim_start();
    line.starts_with("Reading symbols from ")
        || is_breakpoint_notice(line, "Breakpoint ")
        || is_breakpoint_notice(line, "Temporary breakpoint ")
        || line.starts_with("No source file named ")
        || line.starts_with("No compiled code for line ")
        || (line.starts_with("Function \"") && line.ends_with("not defined."))
        || line.starts_with("[Thread debugging using libthread_db enabled]")
        || line.starts_with("Using host libthread_db library ")
}

/// True for GDB's confirmation that a breakpoint was created or left
/// pending: `Breakpoint 3 at 0x1ab2c: file src/main.rs, line 10.` or
/// `Breakpoint 2 (-source /w/src/main.rs -line 2) pending.`
fn is_breakpoint_notice(line: &str, prefix: &str) -> bool {
    let Some(rest) = line.strip_prefix(prefix) else {
        return false;
    };
    let after_number = rest.trim_start_matches(|c: char| c.is_ascii_digit());
    if after_number.len() == rest.len() {
        return false;
    }
    after_number.starts_with(" at ")
        || (after_number.starts_with(" (") && after_number.ends_with("pending."))
}

/// Make an adapter's error message fit for a status line.
pub(crate) fn clean_error(error: Error) -> Error {
    let message = error.message.trim();
    let message = if message == "notStopped" {
        "The program is running. Pause it first.".to_owned()
    } else if message.starts_with("Traceback (most recent call last)") {
        // debugpy answers with a whole Python traceback; its last line is
        // the exception.
        last_nonblank_line(message).to_owned()
    } else {
        message.to_owned()
    };
    Error::new(error.kind, message)
}

/// The escape that turns debug console input into a command for the
/// debugger itself instead of an expression of the program's language.
pub(crate) const COMMAND_PREFIX: char = '`';

/// Decide how to send `expression` to an adapter: `(context, expression)`.
///
/// `context` is Quark's: `repl`, `watch` or `hover`. Native debuggers treat
/// the `repl` context as their own command line (typing `n` in GDB's would
/// step the program rather than show a variable called `n`), so there Quark
/// evaluates console input as an expression and reserves the backtick prefix
/// for debugger commands. Hovers are only sent to adapters that promise to
/// evaluate them without side effects.
pub(crate) fn plan_evaluation(
    kind: AdapterKind,
    capabilities: &Value,
    expression: &str,
    context: &str,
) -> Result<(String, String)> {
    let expression = expression.trim();
    if expression.is_empty() {
        return Err(Error::invalid("There is nothing to evaluate."));
    }
    let supports = |capability: &str| {
        capabilities
            .get(capability)
            .and_then(Value::as_bool)
            .unwrap_or(false)
    };
    match context {
        "hover" => {
            if supports("supportsEvaluateForHovers") {
                Ok(("hover".to_owned(), expression.to_owned()))
            } else {
                Err(Error::unsupported(
                    "This debugger cannot evaluate expressions under the pointer.",
                ))
            }
        }
        "repl" if kind.is_native() => match expression.strip_prefix(COMMAND_PREFIX) {
            Some(command) => {
                let command = command.trim();
                if command.is_empty() {
                    return Err(Error::invalid(
                        "Type a debugger command after the backtick.",
                    ));
                }
                let text = match kind {
                    // lldb-dap strips its own escape prefix, which is the
                    // same character.
                    AdapterKind::LldbDap => format!("{COMMAND_PREFIX}{command}"),
                    _ => command.to_owned(),
                };
                Ok(("repl".to_owned(), text))
            }
            None => Ok(("watch".to_owned(), expression.to_owned())),
        },
        "repl" => Ok(("repl".to_owned(), expression.to_owned())),
        _ => Ok(("watch".to_owned(), expression.to_owned())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use quark_protocol::ErrorKind;
    use serde_json::json;

    #[test]
    fn output_categories_map_and_telemetry_is_dropped() {
        assert_eq!(
            output_category(Some("stdout")),
            Some(OutputCategory::Stdout)
        );
        assert_eq!(
            output_category(Some("stderr")),
            Some(OutputCategory::Stderr)
        );
        assert_eq!(
            output_category(Some("console")),
            Some(OutputCategory::Console)
        );
        assert_eq!(
            output_category(Some("important")),
            Some(OutputCategory::Important)
        );
        assert_eq!(output_category(None), Some(OutputCategory::Console));
        assert_eq!(
            output_category(Some("something new")),
            Some(OutputCategory::Console)
        );
        assert_eq!(output_category(Some("telemetry")), None);
    }

    #[test]
    fn threads_always_have_a_name() {
        assert_eq!(
            thread(&json!({"id": 1, "name": "MainThread"})),
            Some(DebugThread {
                id: 1,
                name: "MainThread".into()
            })
        );
        assert_eq!(
            thread(&json!({"id": 4})),
            Some(DebugThread {
                id: 4,
                name: "Thread 4".into()
            })
        );
        assert_eq!(thread(&json!({"name": "no id"})), None);
    }

    #[test]
    fn gdb_frames_become_zero_based() {
        // GDB 18: column 0 means "unknown", frame ids start at 0.
        let frame = stack_frame(&json!({
            "id": 0, "line": 10, "column": 0,
            "instructionPointerReference": "0x55555556eb2c",
            "moduleId": "/w/target/debug/probe",
            "source": {"name": "main.rs", "path": "/w/src/main.rs"},
            "name": "probe::add"
        }));
        assert_eq!(
            frame,
            StackFrame {
                id: 0,
                name: "probe::add".into(),
                path: Some("/w/src/main.rs".into()),
                line: 9,
                col: 0,
                subtle: false,
            }
        );
        // A frame in libc: no source, line 0.
        let frame = stack_frame(&json!({
            "id": 1, "line": 0, "column": 0,
            "instructionPointerReference": "0x7ffff7c3e5d0",
            "moduleId": "/usr/lib/libc.so.6", "name": "raise"
        }));
        assert_eq!(frame.path, None);
        assert_eq!((frame.line, frame.col), (0, 0));
        assert_eq!(frame.name, "raise");
    }

    #[test]
    fn debugpy_frames_keep_their_columns_and_hints_dim_frames() {
        let frame = stack_frame(&json!({
            "id": 3, "name": "main", "line": 28, "column": 9,
            "source": {"path": "/w/py/target.py", "sourceReference": 0}, "endColumn": 42
        }));
        assert_eq!((frame.id, frame.line, frame.col), (3, 27, 8));
        assert_eq!(frame.path.as_deref(), Some("/w/py/target.py"));
        assert!(!frame.subtle);

        let dimmed = stack_frame(&json!({
            "id": 9, "name": "run", "line": 1, "column": 1, "presentationHint": "subtle",
            "source": {"path": "/usr/lib/python3/runpy.py"}
        }));
        assert!(dimmed.subtle);
        let deemphasized = stack_frame(&json!({
            "id": 9, "name": "run", "line": 1, "column": 1,
            "source": {"path": "/usr/lib/x.py", "presentationHint": "deemphasize"}
        }));
        assert!(deemphasized.subtle);
        let label = stack_frame(&json!({
            "id": 10, "name": "[External code]", "line": 0, "column": 0, "presentationHint": "label",
            "source": {"path": "/somewhere"}
        }));
        assert!(label.subtle);
        assert_eq!(label.path, None);
        assert_eq!(stack_frame(&json!({})).name, "(unknown)");
    }

    #[test]
    fn scopes_keep_their_references_and_registers_are_expensive() {
        assert_eq!(
            scope(&json!({"variablesReference": 1, "name": "Arguments",
                "presentationHint": "arguments", "expensive": false, "namedVariables": 2})),
            Scope {
                name: "Arguments".into(),
                variables_ref: 1,
                expensive: false
            }
        );
        assert!(
            scope(&json!({"variablesReference": 2, "name": "Registers",
            "presentationHint": "registers", "expensive": false}))
            .expensive
        );
        assert!(
            scope(&json!({"variablesReference": 6, "name": "Globals", "expensive": true}))
                .expensive
        );
        assert_eq!(scope(&json!({})).variables_ref, 0);
    }

    #[test]
    fn variables_carry_type_children_and_watch_expression() {
        // debugpy
        assert_eq!(
            variable(
                &json!({"name": "items", "value": "[1, 2, 3]", "type": "list",
                "evaluateName": "items", "variablesReference": 7})
            ),
            Variable {
                name: "items".into(),
                value: "[1, 2, 3]".into(),
                type_name: Some("list".into()),
                variables_ref: 7,
                evaluate_name: Some("items".into()),
            }
        );
        // GDB with the Rust pretty-printers
        let vec = json!({"variablesReference": 8, "name": "items", "value": "Vec(size=3)",
            "indexedVariables": 3, "type": "alloc::vec::Vec<i32, alloc::alloc::Global>"});
        assert_eq!(variable(&vec).value, "Vec(size=3)");
        assert_eq!(child_counts(&vec), (0, 3));
        // GDB has no text for a plain struct.
        let point = json!({"variablesReference": 7, "name": "point", "value": "",
            "namedVariables": 2, "type": "probe::Point"});
        assert_eq!(variable(&point).value, "{…}");
        assert_eq!(variable(&point).type_name.as_deref(), Some("probe::Point"));
        assert_eq!(child_counts(&point), (2, 0));
        // debugpy's grouping rows have neither value nor type: left empty.
        let group = variable(
            &json!({"name": "special variables", "value": "", "type": "",
            "variablesReference": 9}),
        );
        assert_eq!(group.value, "");
        assert_eq!(group.type_name, None);
        // A leaf with an empty string stays an empty string.
        assert_eq!(
            variable(&json!({"name": "s", "value": "", "type": "str", "variablesReference": 0}))
                .value,
            ""
        );
        assert_eq!(child_counts(&json!({"namedVariables": -3})), (0, 0));
    }

    #[test]
    fn evaluation_results_are_converted() {
        assert_eq!(
            eval_result(&json!({"variablesReference": 0, "result": "0", "type": "int"})),
            EvalResult {
                result: "0".into(),
                type_name: Some("int".into()),
                variables_ref: 0
            }
        );
        assert_eq!(
            eval_result(
                &json!({"variablesReference": 17, "result": "", "namedVariables": 2, "type": "probe::Point"})
            ),
            EvalResult {
                result: "{…}".into(),
                type_name: Some("probe::Point".into()),
                variables_ref: 17
            }
        );
        // GDB's command output has no type.
        assert_eq!(
            eval_result(&json!({"result": "$1 = 0\n", "variablesReference": 0})).type_name,
            None
        );
    }

    #[test]
    fn breakpoints_report_where_they_ended_up() {
        // Verified and moved from line 9 (zero-based 8) to 10.
        assert_eq!(
            breakpoint_status(
                8,
                &json!({"id": 3, "verified": true, "line": 10,
                "source": {"name": "main.rs", "path": "/w/src/main.rs"}})
            ),
            BreakpointStatus {
                requested_line: 8,
                line: 9,
                verified: true,
                message: None
            }
        );
        // Pending in GDB: no line, a reason instead of a message.
        assert_eq!(
            breakpoint_status(1, &json!({"id": 2, "verified": false, "reason": "pending"})),
            BreakpointStatus {
                requested_line: 1,
                line: 1,
                verified: false,
                message: Some("No code has been loaded for this line yet.".into())
            }
        );
        // Rejected, with GDB's explanation.
        let failed = breakpoint_status(
            28,
            &json!({"verified": false, "reason": "failed",
            "message": "No symbol 'nosuchvar' in current context"}),
        );
        assert!(!failed.verified);
        assert_eq!(
            failed.message.as_deref(),
            Some("No symbol 'nosuchvar' in current context")
        );
        assert_eq!(
            breakpoint_status(4, &json!({"verified": false, "reason": "failed"}))
                .message
                .as_deref(),
            Some("The debugger could not set this breakpoint.")
        );
        // Nonsense from an adapter never panics or goes negative.
        assert_eq!(
            breakpoint_status(4, &json!({"verified": true, "line": 0})).line,
            4
        );
        assert!(!breakpoint_status(4, &json!(null)).verified);
    }

    fn breakpoint(line: u32) -> SourceBreakpoint {
        SourceBreakpoint {
            line,
            condition: None,
            hit_condition: None,
            log_message: None,
            enabled: true,
        }
    }

    #[test]
    fn breakpoints_are_sent_one_based_with_their_options() {
        let all = json!({"supportsConditionalBreakpoints": true,
            "supportsHitConditionalBreakpoints": true, "supportsLogPoints": true});
        let wanted = vec![
            breakpoint(9),
            SourceBreakpoint {
                condition: Some(" total > 2 ".into()),
                ..breakpoint(20)
            },
            SourceBreakpoint {
                hit_condition: Some("3".into()),
                ..breakpoint(21)
            },
            SourceBreakpoint {
                log_message: Some("total is {total}".into()),
                ..breakpoint(22)
            },
            // Blank options count as absent.
            SourceBreakpoint {
                condition: Some("   ".into()),
                log_message: Some(String::new()),
                ..breakpoint(23)
            },
        ];
        let (requests, statuses) = plan_breakpoints(&wanted, &all);
        assert_eq!(
            requests,
            vec![
                (0, json!({"line": 10})),
                (1, json!({"line": 21, "condition": "total > 2"})),
                (2, json!({"line": 22, "hitCondition": "3"})),
                (3, json!({"line": 23, "logMessage": "total is {total}"})),
                (4, json!({"line": 24})),
            ]
        );
        assert_eq!(statuses.len(), 5);
        assert!(
            statuses
                .iter()
                .all(|status| !status.verified && status.message.is_none())
        );
        assert_eq!(statuses[1].requested_line, 20);
    }

    #[test]
    fn disabled_breakpoints_are_not_sent() {
        let wanted = vec![
            breakpoint(1),
            SourceBreakpoint {
                enabled: false,
                ..breakpoint(2)
            },
            breakpoint(3),
        ];
        let (requests, statuses) = plan_breakpoints(&wanted, &json!({}));
        assert_eq!(
            requests,
            vec![(0, json!({"line": 2})), (2, json!({"line": 4}))]
        );
        assert_eq!(statuses.len(), 3);
        assert_eq!(statuses[1], unverified(&wanted[1], None));
        assert!(plan_breakpoints(&[], &json!({})).0.is_empty());
    }

    #[test]
    fn options_the_adapter_lacks_hold_a_breakpoint_back_with_a_reason() {
        let wanted = vec![
            SourceBreakpoint {
                condition: Some("x > 1".into()),
                ..breakpoint(1)
            },
            SourceBreakpoint {
                hit_condition: Some("5".into()),
                ..breakpoint(2)
            },
            SourceBreakpoint {
                log_message: Some("here".into()),
                ..breakpoint(3)
            },
            breakpoint(4),
        ];
        let (requests, statuses) = plan_breakpoints(&wanted, &json!({"supportsLogPoints": false}));
        assert_eq!(requests, vec![(3, json!({"line": 5}))]);
        assert_eq!(
            statuses[0].message.as_deref(),
            Some("This debugger does not support conditional breakpoints.")
        );
        assert_eq!(
            statuses[1].message.as_deref(),
            Some("This debugger does not support hit counts on breakpoints.")
        );
        assert_eq!(
            statuses[2].message.as_deref(),
            Some("This debugger does not support log points.")
        );
        assert!(statuses.iter().all(|status| !status.verified));
        assert_eq!(statuses[3].message, None);

        // Each option is gated by its own capability.
        let (requests, _) =
            plan_breakpoints(&wanted, &json!({"supportsConditionalBreakpoints": true}));
        assert_eq!(
            requests,
            vec![
                (0, json!({"line": 2, "condition": "x > 1"})),
                (3, json!({"line": 5}))
            ]
        );
    }

    #[test]
    fn stops_are_read_with_their_reason_thread_and_breakpoints() {
        assert_eq!(
            stop(
                &json!({"threadId": 1, "allThreadsStopped": true, "hitBreakpointIds": [1, 3], "reason": "breakpoint"})
            ),
            Stop {
                reason: "breakpoint".into(),
                description: None,
                thread: Some(1),
                hit_breakpoints: vec![1, 3]
            }
        );
        assert_eq!(
            stop(&json!({"reason": "function breakpoint", "threadId": 2})).reason,
            "breakpoint"
        );
        assert_eq!(
            stop(&json!({"reason": "data breakpoint"})).reason,
            "breakpoint"
        );
        assert_eq!(
            stop(&json!({"reason": "step", "threadId": 1})).reason,
            "step"
        );
        assert_eq!(stop(&json!({})).reason, "pause");
        assert_eq!(stop(&json!({})).thread, None);
    }

    #[test]
    fn exception_stops_combine_type_and_message() {
        // debugpy 1.8
        let python = stop(
            &json!({"reason": "exception", "description": "uncaught boom",
            "threadId": 1, "text": "ValueError", "allThreadsStopped": true}),
        );
        assert_eq!(
            python.description.as_deref(),
            Some("ValueError: uncaught boom")
        );
        // LLDB repeats itself.
        let lldb = stop(&json!({"reason": "exception", "threadId": 1,
            "description": "signal SIGSEGV: invalid address", "text": "signal SIGSEGV: invalid address"}));
        assert_eq!(
            lldb.description.as_deref(),
            Some("signal SIGSEGV: invalid address")
        );
        let partial = stop(
            &json!({"reason": "exception", "description": "EXC_BAD_ACCESS", "text": "EXC_BAD_ACCESS (code=1)"}),
        );
        assert_eq!(
            partial.description.as_deref(),
            Some("EXC_BAD_ACCESS (code=1)")
        );
        // Other reasons just pass a description along.
        let step = stop(&json!({"reason": "step", "description": "step over"}));
        assert_eq!(step.description.as_deref(), Some("step over"));
        let only_text = stop(&json!({"reason": "pause", "text": "Paused"}));
        assert_eq!(only_text.description.as_deref(), Some("Paused"));
    }

    #[test]
    fn exception_info_is_summarised_in_one_line() {
        let body = json!({"exceptionId": "ValueError", "breakMode": "unhandled",
            "description": "uncaught boom",
            "details": {"message": "uncaught boom", "typeName": "ValueError", "stackTrace": "…"}});
        assert_eq!(
            exception_description(&body).as_deref(),
            Some("ValueError: uncaught boom")
        );
        assert_eq!(
            exception_description(
                &json!({"exceptionId": "E", "details": {"message": "E: already there"}})
            )
            .as_deref(),
            Some("E: already there")
        );
        assert_eq!(
            exception_description(&json!({"exceptionId": "SIGSEGV"})).as_deref(),
            Some("SIGSEGV")
        );
        assert_eq!(exception_description(&json!({})), None);
    }

    #[test]
    fn gdb_names_the_signal_a_program_stopped_with() {
        let info = "Last stopped for thread 1 (Thread 0x7ffff7f687c0 (LWP 199565)).\n\tUsing the running image of child process 199565.\nProgram stopped at 0x7ffff7c9a11c.\nIt stopped with signal SIGABRT, Aborted.\nType \"info stack\" or \"info registers\" for more information.\n";
        assert_eq!(
            gdb_stop_signal(info),
            Some(("SIGABRT".to_owned(), "Aborted".to_owned()))
        );
        assert_eq!(
            gdb_stop_signal("It stopped at signal SIGSEGV, Segmentation fault."),
            Some(("SIGSEGV".to_owned(), "Segmentation fault".to_owned()))
        );
        assert_eq!(
            gdb_stop_signal("It stopped with signal SIGUSR1"),
            Some(("SIGUSR1".to_owned(), String::new()))
        );
        // Stops that are not about a signal.
        assert_eq!(
            gdb_stop_signal(
                "Program stopped at 0x1.\nIt stopped at a breakpoint that has since been deleted.\n"
            ),
            None
        );
        assert_eq!(
            gdb_stop_signal("The program being debugged is not being run."),
            None
        );

        assert_eq!(
            signal_stop("SIGSEGV", "Segmentation fault"),
            ("exception", "Segmentation fault (SIGSEGV)".to_owned())
        );
        assert_eq!(signal_stop("SIGABRT", "Aborted").0, "exception");
        assert_eq!(
            signal_stop("SIGUSR1", "User defined signal 1"),
            ("signal", "User defined signal 1 (SIGUSR1)".to_owned())
        );
        assert_eq!(signal_stop("SIGTRAP", "").0, "signal");
        assert_eq!(signal_stop("SIGINT", ""), ("signal", "SIGINT".to_owned()));
        assert_eq!(linux_signal_name(11), Some("SIGSEGV"));
        assert_eq!(linux_signal_name(6), Some("SIGABRT"));
        assert_eq!(linux_signal_name(0), None);
        assert_eq!(linux_signal_name(64), None);
    }

    #[test]
    fn gdb_housekeeping_is_noise_and_real_messages_are_not() {
        for noise in [
            "Reading symbols from /w/target/debug/probe...\n",
            "Breakpoint 1 at 0x1ab2c: file src/main.rs, line 10.\n",
            "Breakpoint 4 at 0x1853b: -source /w/src/main.rs -line 24. (2 locations)\n",
            "Breakpoint 2 (-source /w/src/main.rs -line 2) pending.\n",
            "\u{274c}\u{fe0f} No source file named /w/src/main.rs.\n",
            "\u{274c}\u{fe0f} No compiled code for line 2 in file \"/w/src/main.rs\".\n",
            "No source file named /w/src/main.rs.",
            "Function \"rust_panic\" not defined.",
            "Temporary breakpoint 2 at 0x166e7: file src/main.rs, line 6.",
            "[Thread debugging using libthread_db enabled]\n",
            "Using host libthread_db library \"/usr/lib/libthread_db.so.1\".\n",
        ] {
            assert!(is_gdb_noise(noise), "{noise:?}");
        }
        // Blank lines may be the program's own; the caller decides.
        assert!(!is_gdb_noise("\n"));
        assert!(!is_gdb_noise(""));
        for signal in [
            "warning: Source file is more recent than executable.\n",
            "warning: Missing auto-load script at offset 0 in section .debug_gdb_scripts\n",
            "(No debugging symbols found in /usr/bin/true)\n",
            "Breakpoint reached, hello from a log point\n",
            "Breakpoint hit at the gate\n",
            "Breakpoint 12 was here\n",
            "total 3\n",
            "Python Exception <class 'gdb.MemoryError'>: Cannot access memory at address 0x0\n",
        ] {
            assert!(!is_gdb_noise(signal), "{signal:?}");
        }
    }

    #[test]
    fn adapter_errors_are_made_presentable() {
        let cleaned = clean_error(Error::other(
            "Traceback (most recent call last):\n  File \"<string>\", line 1, in <module>\nNameError: name 'nosuch' is not defined\n",
        ));
        assert_eq!(cleaned.message, "NameError: name 'nosuch' is not defined");
        assert_eq!(cleaned.kind, ErrorKind::Other);
        assert_eq!(
            clean_error(Error::other("notStopped")).message,
            "The program is running. Pause it first."
        );
        assert_eq!(
            clean_error(Error::other("  No symbol 'x' in current context \n")).message,
            "No symbol 'x' in current context"
        );
        assert_eq!(clean_error(Error::cancelled()).kind, ErrorKind::Cancelled);
    }

    #[test]
    fn console_input_is_an_expression_unless_escaped_for_native_debuggers() {
        let caps = json!({"supportsEvaluateForHovers": true});
        let plan = |kind, expression, context| plan_evaluation(kind, &caps, expression, context);
        // GDB's own repl is a command line: `n` would step the program.
        assert_eq!(
            plan(AdapterKind::Gdb, " n ", "repl").unwrap(),
            ("watch".to_owned(), "n".to_owned())
        );
        assert_eq!(
            plan(AdapterKind::Gdb, "` info registers rip", "repl").unwrap(),
            ("repl".to_owned(), "info registers rip".to_owned())
        );
        assert_eq!(
            plan(AdapterKind::LldbDap, "`bt", "repl").unwrap(),
            ("repl".to_owned(), "`bt".to_owned())
        );
        assert_eq!(
            plan(AdapterKind::CodeLldb, "`bt", "repl").unwrap(),
            ("repl".to_owned(), "bt".to_owned())
        );
        assert_eq!(
            plan(AdapterKind::CodeLldb, "total + 1", "repl").unwrap(),
            ("watch".to_owned(), "total + 1".to_owned())
        );
        assert_eq!(
            plan(AdapterKind::Gdb, "`", "repl").unwrap_err().kind,
            ErrorKind::InvalidInput
        );
        // Python's repl context runs statements; it is passed through, and a
        // backtick means nothing special there.
        assert_eq!(
            plan(AdapterKind::Debugpy, "a = 40", "repl").unwrap(),
            ("repl".to_owned(), "a = 40".to_owned())
        );
        assert_eq!(
            plan(AdapterKind::Debugpy, "`x`", "repl").unwrap(),
            ("repl".to_owned(), "`x`".to_owned())
        );
        // Watches and unknown contexts are plain expressions everywhere.
        assert_eq!(plan(AdapterKind::Gdb, "a + b", "watch").unwrap().0, "watch");
        assert_eq!(
            plan(AdapterKind::Debugpy, "a + b", "clipboard").unwrap().0,
            "watch"
        );
        assert_eq!(
            plan(AdapterKind::Gdb, "  ", "watch").unwrap_err().kind,
            ErrorKind::InvalidInput
        );
    }

    #[test]
    fn hovers_are_only_sent_to_adapters_that_support_them() {
        assert_eq!(
            plan_evaluation(
                AdapterKind::Gdb,
                &json!({"supportsEvaluateForHovers": true}),
                "x",
                "hover"
            )
            .unwrap(),
            ("hover".to_owned(), "x".to_owned())
        );
        let error = plan_evaluation(AdapterKind::Gdb, &json!({}), "x", "hover").unwrap_err();
        assert_eq!(error.kind, ErrorKind::Unsupported);
        let error = plan_evaluation(
            AdapterKind::Debugpy,
            &json!({"supportsEvaluateForHovers": false}),
            "x",
            "hover",
        )
        .unwrap_err();
        assert_eq!(error.kind, ErrorKind::Unsupported);
    }
}
