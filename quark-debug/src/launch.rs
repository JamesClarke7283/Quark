// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! How each debugger is started and what its `launch` request looks like.
//!
//! The Debug Adapter Protocol leaves launch arguments to every adapter, so
//! each one has its own dialect. The shapes below were checked against the
//! adapters' behaviour or sources:
//!
//! * **GDB** (18.1, and `gdb/python/lib/gdb/dap/launch.py`): `env` *replaces*
//!   the inferior's whole environment, `stopOnEntry` stops in the dynamic
//!   loader (useless) while `stopAtBeginningOfMainSubprogram` stops in
//!   `main`, and the inferior's standard input is `/dev/null` unless it is
//!   given a terminal with `set inferior-tty`.
//! * **lldb-dap** (LLVM 19 and main): `env` is a list of `NAME=value`
//!   strings in every version (newer ones also take an object), added to the
//!   inherited environment; standard streams can be redirected with the
//!   `target.*-path` settings in every version.
//! * **CodeLLDB** (manual and adapter sources): `env` is an object of
//!   additions, `terminal: "console"` keeps it from asking for a terminal,
//!   `stdio` redirects the standard streams, and its Rust support (including
//!   the "on panic" exception filter) is switched on by `sourceLanguages`.
//! * **debugpy** (1.8.22): with `console: "internalConsole"` the debuggee's
//!   standard input is `/dev/null`; with `"integratedTerminal"` debugpy asks
//!   the client to run its launcher, whose standard streams the debuggee
//!   inherits — that is the only way to give a Python program input.
//! * **Delve** (1.27, `service/dap/server.go`): speaks the protocol over a
//!   socket only, which with `--client-addr` it dials itself. `program` is
//!   the directory of a package or a source file, which it builds into
//!   `output` (`mode` `debug`, or `test` for the package's tests), or a
//!   finished executable (`exec`). `env` is added to its own environment,
//!   `outputMode: "remote"` sends what the program prints as events, and
//!   the program's standard input is Delve's own. `stopOnEntry` stops in
//!   the runtime's start-up code, before any Go of the program has run.

use std::{
    collections::BTreeMap,
    ffi::OsString,
    path::{Path, PathBuf},
};

use quark_protocol::debug::DebugSpec;
use serde_json::{Map, Value, json};

use crate::adapters::AdapterKind;

/// The facts about one debug run that the launch builders need.
#[derive(Debug, Clone)]
pub(crate) struct LaunchPlan<'a> {
    /// What the user asked for.
    pub(crate) spec: &'a DebugSpec,
    /// The program to debug, resolved to an absolute path (or, for debugpy,
    /// possibly a module name).
    pub(crate) program: &'a Path,
    /// The debuggee's working directory.
    pub(crate) cwd: Option<&'a Path>,
    /// The program is built from Rust.
    pub(crate) rust: bool,
    /// The slave side of the pseudo-terminal the debuggee runs on, when
    /// Quark provides one.
    pub(crate) tty: Option<&'a str>,
}

impl LaunchPlan<'_> {
    fn program(&self) -> String {
        self.program.to_string_lossy().into_owned()
    }

    fn cwd(&self) -> Option<String> {
        self.cwd.map(|cwd| cwd.to_string_lossy().into_owned())
    }

    /// The fields every editor sends along with a launch configuration.
    fn base(&self, adapter_type: &str) -> Map<String, Value> {
        let mut args = Map::new();
        args.insert("name".into(), json!(self.spec.name));
        args.insert("type".into(), json!(adapter_type));
        args.insert("request".into(), json!("launch"));
        args
    }

    /// Environment additions for a debuggee whose output Quark shows as plain
    /// text: the user's variables, plus `TERM=dumb` when the program runs on
    /// Quark's pseudo-terminal so that it does not emit colour codes.
    fn extra_env(&self) -> BTreeMap<String, String> {
        let mut env = self.spec.env.clone();
        if self.tty.is_some() && !has_key(&env, "TERM") {
            env.insert("TERM".into(), "dumb".into());
        }
        env
    }
}

/// True when `env` sets `name` (ignoring case on Windows, as the system does).
fn has_key(env: &BTreeMap<String, String>, name: &str) -> bool {
    env.keys().any(|key| env_key_eq(key, name))
}

fn env_key_eq(a: &str, b: &str) -> bool {
    if cfg!(windows) {
        a.eq_ignore_ascii_case(b)
    } else {
        a == b
    }
}

/// `base` with `extra` applied on top, as text. Variables whose name or value
/// is not valid Unicode cannot be sent over JSON and are left out.
pub(crate) fn merged_env(
    base: Vec<(OsString, OsString)>,
    extra: &BTreeMap<String, String>,
) -> BTreeMap<String, String> {
    let mut env: BTreeMap<String, String> = base
        .into_iter()
        .filter_map(|(key, value)| Some((key.into_string().ok()?, value.into_string().ok()?)))
        .collect();
    for (key, value) in extra {
        if let Some(existing) = env.keys().find(|k| env_key_eq(k, key)).cloned() {
            env.remove(&existing);
        }
        env.insert(key.clone(), value.clone());
    }
    env
}

/// The arguments of the `initialize` request.
///
/// `run_in_terminal` advertises that Quark will run a command for the adapter
/// (see `runInTerminal` in the session); it is only offered to adapters that
/// are meant to use it, because others take it as a cue to demand a terminal.
pub(crate) fn initialize_arguments(kind: AdapterKind, run_in_terminal: bool) -> Value {
    json!({
        "clientID": "quark",
        "clientName": "Quark",
        "adapterID": kind.id(),
        "locale": "en-US",
        "linesStartAt1": true,
        "columnsStartAt1": true,
        "pathFormat": "path",
        "supportsVariableType": true,
        "supportsVariablePaging": true,
        "supportsRunInTerminalRequest": run_in_terminal,
        "supportsMemoryReferences": false,
        "supportsProgressReporting": false,
        "supportsInvalidatedEvent": false,
        "supportsMemoryEvent": false,
        "supportsArgsCanBeInterpretedByShell": false,
        "supportsStartDebuggingRequest": false,
        "supportsANSIStyling": false,
    })
}

/// The command-line arguments GDB is started with.
///
/// The program is named on the command line as well as in the launch request
/// so that its symbols are loaded before breakpoints are sent: they are then
/// verified (or rejected, with a reason) immediately instead of staying
/// pending until the program runs. Loading it twice costs nothing, GDB keeps
/// the symbols it read.
pub(crate) fn gdb_arguments(program: &Path, tty: Option<&str>) -> Vec<OsString> {
    let mut args: Vec<OsString> = vec!["--interpreter=dap".into(), "-q".into()];
    if let Some(tty) = tty {
        args.push("-iex".into());
        args.push(format!("set inferior-tty {tty}").into());
    }
    args.push(program.as_os_str().to_owned());
    args
}

/// GDB's `launch` arguments.
///
/// `environment` is the complete environment of the debuggee; it is only
/// sent when the user set variables, because GDB replaces rather than
/// extends the environment it would otherwise pass on.
pub(crate) fn gdb_launch(plan: &LaunchPlan<'_>, environment: &BTreeMap<String, String>) -> Value {
    let mut args = plan.base("gdb");
    args.insert("program".into(), json!(plan.program()));
    args.insert("args".into(), json!(plan.spec.args));
    if let Some(cwd) = plan.cwd() {
        args.insert("cwd".into(), json!(cwd));
    }
    if !plan.spec.env.is_empty() {
        args.insert("env".into(), json!(environment));
    }
    args.insert(
        "stopAtBeginningOfMainSubprogram".into(),
        json!(plan.spec.stop_on_entry),
    );
    Value::Object(args)
}

/// The LLDB commands that load the Rust standard library formatters of the
/// toolchain at `sysroot`, as `rust-lldb` would. Empty when the toolchain
/// does not ship them.
pub(crate) fn rust_lldb_commands(sysroot: &Path) -> Vec<String> {
    let etc = sysroot.join("lib").join("rustlib").join("etc");
    let lookup = etc.join("lldb_lookup.py");
    if !lookup.is_file() {
        return Vec::new();
    }
    let mut commands = vec![format!("command script import {}", lldb_quote(&lookup))];
    // Older toolchains keep the type summaries in a separate command file;
    // current ones register them from the Python module itself.
    let summaries = etc.join("lldb_commands");
    if summaries.is_file() {
        commands.push(format!("command source -s 1 {}", lldb_quote(&summaries)));
    }
    commands
}

/// Quote a path for LLDB's command line. Forward slashes are used throughout
/// because a backslash is an escape character inside LLDB's quotes.
fn lldb_quote(path: &Path) -> String {
    let text = path.to_string_lossy().replace('\\', "/");
    format!("\"{}\"", text.replace('"', "\\\""))
}

/// lldb-dap's `launch` arguments. `rust_commands` come from
/// [`rust_lldb_commands`].
pub(crate) fn lldb_dap_launch(plan: &LaunchPlan<'_>, rust_commands: &[String]) -> Value {
    let mut args = plan.base("lldb-dap");
    args.insert("program".into(), json!(plan.program()));
    args.insert("args".into(), json!(plan.spec.args));
    if let Some(cwd) = plan.cwd() {
        args.insert("cwd".into(), json!(cwd));
    }
    let env: Vec<String> = plan
        .extra_env()
        .iter()
        .map(|(key, value)| format!("{key}={value}"))
        .collect();
    if !env.is_empty() {
        args.insert("env".into(), json!(env));
    }
    args.insert("stopOnEntry".into(), json!(plan.spec.stop_on_entry));
    if !rust_commands.is_empty() {
        args.insert("initCommands".into(), json!(rust_commands));
    }
    if let Some(tty) = plan.tty {
        // Honoured by `Target::Launch` in every LLDB release, unlike the
        // `stdio` launch argument that only lldb-dap 22 and newer know.
        args.insert(
            "preRunCommands".into(),
            json!([
                format!("settings set target.input-path {tty}"),
                format!("settings set target.output-path {tty}"),
                format!("settings set target.error-path {tty}"),
            ]),
        );
    }
    Value::Object(args)
}

/// CodeLLDB's `launch` arguments.
pub(crate) fn codelldb_launch(plan: &LaunchPlan<'_>) -> Value {
    let mut args = plan.base("lldb");
    args.insert("program".into(), json!(plan.program()));
    args.insert("args".into(), json!(plan.spec.args));
    if let Some(cwd) = plan.cwd() {
        args.insert("cwd".into(), json!(cwd));
    }
    let env = plan.extra_env();
    if !env.is_empty() {
        args.insert("env".into(), json!(env));
    }
    args.insert("stopOnEntry".into(), json!(plan.spec.stop_on_entry));
    args.insert("terminal".into(), json!("console"));
    if let Some(tty) = plan.tty {
        args.insert("stdio".into(), json!([tty, tty, tty]));
    }
    if plan.rust {
        args.insert("sourceLanguages".into(), json!(["rust"]));
    }
    Value::Object(args)
}

/// True when `text` is a dotted Python module name (`package.tool`) rather
/// than a path to a script.
pub(crate) fn looks_like_python_module(text: &str) -> bool {
    !text.is_empty()
        && !text.to_ascii_lowercase().ends_with(".py")
        && text.split('.').all(|part| {
            let mut chars = part.chars();
            chars
                .next()
                .is_some_and(|first| first.is_alphabetic() || first == '_')
                && chars.all(|c| c.is_alphanumeric() || c == '_')
        })
}

/// debugpy's `launch` arguments.
///
/// With `terminal` the debuggee is started through a `runInTerminal` request
/// that Quark serves with pipes: the program's input and output are then
/// Quark's, and debugpy must not capture the output a second time. Without
/// it debugpy captures the output itself and the program cannot read input.
/// `module` runs `python -m <module>` instead of a script.
pub(crate) fn debugpy_launch(
    plan: &LaunchPlan<'_>,
    python: &Path,
    terminal: bool,
    module: Option<&str>,
) -> Value {
    let mut args = plan.base("debugpy");
    match module {
        Some(module) => args.insert("module".into(), json!(module)),
        None => args.insert("program".into(), json!(plan.program())),
    };
    args.insert("args".into(), json!(plan.spec.args));
    if let Some(cwd) = plan.cwd() {
        args.insert("cwd".into(), json!(cwd));
    }
    let mut env = plan.spec.env.clone();
    // Python buffers its output when it is not a terminal; a debugger that
    // shows a `print` only when the program ends is of little use. The
    // encoding is pinned because the pipes are decoded as UTF-8.
    for (key, value) in [("PYTHONUNBUFFERED", "1"), ("PYTHONIOENCODING", "utf-8")] {
        if !has_key(&env, key) {
            env.insert(key.into(), value.into());
        }
    }
    args.insert("env".into(), json!(env));
    args.insert(
        "console".into(),
        json!(if terminal {
            "integratedTerminal"
        } else {
            "internalConsole"
        }),
    );
    args.insert("redirectOutput".into(), json!(!terminal));
    args.insert("justMyCode".into(), json!(true));
    args.insert("stopOnEntry".into(), json!(plan.spec.stop_on_entry));
    args.insert("python".into(), json!([python.to_string_lossy()]));
    // Child processes are not followed: that needs one debug session per
    // process, which Quark does not offer yet.
    args.insert("subProcess".into(), json!(false));
    Value::Object(args)
}

/// What Delve does with the program it is given.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DelveMode {
    /// Build the package and debug its program.
    Debug,
    /// Build the package's tests and debug those.
    Test,
    /// Debug an executable that is built already.
    Exec,
}

impl DelveMode {
    /// The value of `mode` in the launch request.
    fn name(self) -> &'static str {
        match self {
            DelveMode::Debug => "debug",
            DelveMode::Test => "test",
            DelveMode::Exec => "exec",
        }
    }

    /// Whether Delve builds something first, for which it runs `go`.
    pub(crate) fn builds(self) -> bool {
        self != DelveMode::Exec
    }
}

/// How Delve is to treat `program`: as tests when the spec asks for them,
/// as something to build when it is a directory (a package) or a Go source
/// file, and as a finished executable otherwise.
pub(crate) fn delve_mode(spec: &DebugSpec, program: &Path) -> DelveMode {
    let is_source = program
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("go"));
    if spec.tests {
        DelveMode::Test
    } else if is_source || program.is_dir() {
        DelveMode::Debug
    } else {
        DelveMode::Exec
    }
}

/// The function a Go program starts in, as Delve names it.
pub(crate) const GO_ENTRY_FUNCTION: &str = "main.main";

/// The arguments Delve is started with to serve one debug session, for
/// which it connects to `address`: `127.0.0.1:<port>`, or `unix:<path>` for
/// a Unix domain socket.
pub(crate) fn delve_arguments(address: &str) -> Vec<OsString> {
    vec!["dap".into(), format!("--client-addr={address}").into()]
}

/// Delve's `launch` arguments. `output` is where it puts what it builds.
pub(crate) fn delve_launch(plan: &LaunchPlan<'_>, mode: DelveMode, output: Option<&Path>) -> Value {
    let mut args = plan.base("go");
    args.insert("mode".into(), json!(mode.name()));
    args.insert("program".into(), json!(plan.program()));
    args.insert("args".into(), json!(plan.spec.args));
    if let Some(cwd) = plan.cwd() {
        args.insert("cwd".into(), json!(cwd));
    }
    if !plan.spec.env.is_empty() {
        args.insert("env".into(), json!(plan.spec.env));
    }
    if let Some(output) = output.filter(|_| mode.builds()) {
        args.insert("output".into(), json!(output.to_string_lossy()));
    }
    // Without this the program would write to Delve's own standard
    // streams, where its output could not be told from Delve's.
    args.insert("outputMode".into(), json!("remote"));
    // Stopping at the start is done with a breakpoint on `main.main`:
    // Delve's own idea of the entry is the runtime's assembly.
    args.insert("stopOnEntry".into(), json!(false));
    // The runtime's own goroutines (the garbage collector's workers, the
    // finalizer …) are of no interest when debugging a program.
    args.insert("hideSystemGoroutines".into(), json!(true));
    Value::Object(args)
}

/// The arguments a JavaScript runtime is started with so that it waits for a
/// debugger before running the first line of `program`.
///
/// `endpoint` is the address the inspector listens on: `127.0.0.1:0` lets
/// Node choose a free port and print it.
pub(crate) fn inspector_arguments(
    endpoint: &str,
    program: &Path,
    args: &[String],
) -> Vec<OsString> {
    let mut command: Vec<OsString> = vec![format!("--inspect-brk={endpoint}").into()];
    command.push(program.as_os_str().to_owned());
    command.extend(args.iter().map(OsString::from));
    command
}

/// Exception breakpoint filters Quark switches on by default: uncaught
/// exceptions, Rust panics, and for Go the panics nobody recovers from and
/// the fatal errors of the runtime (as Delve calls them). Everything else
/// an adapter offers (every raised or caught exception, C++ throws …)
/// interrupts too often to be a default.
const DEFAULT_EXCEPTION_FILTERS: [&str; 4] = [
    "uncaught",
    "rust_panic",
    "unrecovered-panic",
    "runtime-fatal-throw",
];

/// The filters to enable among those the adapter advertises in
/// `capabilities.exceptionBreakpointFilters`.
pub(crate) fn exception_filters(capabilities: &Value) -> Vec<String> {
    capabilities
        .get("exceptionBreakpointFilters")
        .and_then(Value::as_array)
        .map(|filters| {
            filters
                .iter()
                .filter_map(|filter| filter.get("filter").and_then(Value::as_str))
                .filter(|id| DEFAULT_EXCEPTION_FILTERS.contains(id))
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

/// The function to break on so that a Rust program stops when it panics.
///
/// The standard library routes every unwinding panic through `rust_panic`,
/// "an unmangled function on which to slap yer breakpoints". GDB matches
/// Rust functions by their full path only (checked with GDB 18 and Rust
/// 1.100: the short name stays pending forever); LLDB matches the last
/// path segment.
pub(crate) fn panic_function(kind: AdapterKind) -> &'static str {
    match kind {
        AdapterKind::Gdb => "std::panicking::rust_panic",
        _ => "rust_panic",
    }
}

/// Where a relative `cwd` or program is resolved: the spec's working
/// directory if it has one, else the workspace root.
pub(crate) fn working_directory(
    spec: &DebugSpec,
    workspace_root: Option<&Path>,
) -> Option<PathBuf> {
    match spec
        .cwd
        .as_deref()
        .map(str::trim)
        .filter(|cwd| !cwd.is_empty())
    {
        Some(cwd) => Some(crate::util::absolute_path(Path::new(cwd), workspace_root)),
        None => workspace_root.map(Path::to_path_buf),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec() -> DebugSpec {
        DebugSpec {
            name: "Debug demo".into(),
            adapter: String::new(),
            program: "demo".into(),
            args: vec!["--verbose".into(), "two words".into()],
            cwd: None,
            env: BTreeMap::from([("DEMO_MODE".to_owned(), "1".to_owned())]),
            stop_on_entry: true,
            pre_command: None,
            cargo_artifact: false,
            tests: false,
        }
    }

    fn plan<'a>(spec: &'a DebugSpec, tty: Option<&'a str>, rust: bool) -> LaunchPlan<'a> {
        LaunchPlan {
            spec,
            program: Path::new("/w/target/debug/demo"),
            cwd: Some(Path::new("/w")),
            rust,
            tty,
        }
    }

    #[test]
    fn initialize_announces_one_based_lines_and_no_progress() {
        let args = initialize_arguments(AdapterKind::Gdb, false);
        assert_eq!(args["clientID"], "quark");
        assert_eq!(args["adapterID"], "gdb");
        assert_eq!(args["linesStartAt1"], true);
        assert_eq!(args["columnsStartAt1"], true);
        assert_eq!(args["pathFormat"], "path");
        assert_eq!(args["supportsVariableType"], true);
        assert_eq!(args["supportsProgressReporting"], false);
        assert_eq!(args["supportsRunInTerminalRequest"], false);
        assert_eq!(args["supportsStartDebuggingRequest"], false);
        let args = initialize_arguments(AdapterKind::Debugpy, true);
        assert_eq!(args["adapterID"], "debugpy");
        assert_eq!(args["supportsRunInTerminalRequest"], true);
    }

    #[test]
    fn gdb_is_started_as_a_dap_server_with_the_program_preloaded() {
        let program = Path::new("/w/target/debug/demo");
        assert_eq!(
            gdb_arguments(program, None),
            ["--interpreter=dap", "-q", "/w/target/debug/demo"].map(OsString::from)
        );
        assert_eq!(
            gdb_arguments(program, Some("/dev/pts/7")),
            [
                "--interpreter=dap",
                "-q",
                "-iex",
                "set inferior-tty /dev/pts/7",
                "/w/target/debug/demo"
            ]
            .map(OsString::from)
        );
    }

    #[test]
    fn gdb_launch_replaces_the_environment_and_stops_in_main() {
        let spec = spec();
        let environment = merged_env(
            vec![
                ("PATH".into(), "/usr/bin".into()),
                ("HOME".into(), "/home/me".into()),
            ],
            &spec.env,
        );
        let args = gdb_launch(&plan(&spec, Some("/dev/pts/7"), true), &environment);
        assert_eq!(
            args,
            json!({
                "name": "Debug demo",
                "type": "gdb",
                "request": "launch",
                "program": "/w/target/debug/demo",
                "args": ["--verbose", "two words"],
                "cwd": "/w",
                "env": {"DEMO_MODE": "1", "HOME": "/home/me", "PATH": "/usr/bin"},
                "stopAtBeginningOfMainSubprogram": true,
            })
        );
        // `stopOnEntry` would stop in the dynamic loader; it is never sent.
        assert!(args.get("stopOnEntry").is_none());
    }

    #[test]
    fn gdb_launch_leaves_the_environment_alone_when_nothing_is_set() {
        let mut spec = spec();
        spec.env.clear();
        spec.stop_on_entry = false;
        let mut bare = plan(&spec, None, false);
        bare.cwd = None;
        let args = gdb_launch(&bare, &BTreeMap::new());
        assert_eq!(
            args,
            json!({
                "name": "Debug demo",
                "type": "gdb",
                "request": "launch",
                "program": "/w/target/debug/demo",
                "args": ["--verbose", "two words"],
                "stopAtBeginningOfMainSubprogram": false,
            })
        );
    }

    #[test]
    fn environments_merge_with_the_users_variables_on_top() {
        let base = vec![
            (OsString::from("PATH"), OsString::from("/usr/bin")),
            (OsString::from("LANG"), OsString::from("C")),
        ];
        let extra = BTreeMap::from([
            ("LANG".to_owned(), "en_GB.UTF-8".to_owned()),
            ("NEW".to_owned(), "x".to_owned()),
        ]);
        let merged = merged_env(base, &extra);
        assert_eq!(merged["PATH"], "/usr/bin");
        assert_eq!(merged["LANG"], "en_GB.UTF-8");
        assert_eq!(merged["NEW"], "x");
        assert_eq!(merged.len(), 3);
    }

    #[cfg(windows)]
    #[test]
    fn environment_names_ignore_case_on_windows() {
        let base = vec![(OsString::from("Path"), OsString::from(r"C:\Windows"))];
        let extra = BTreeMap::from([("PATH".to_owned(), r"C:\tools".to_owned())]);
        let merged = merged_env(base, &extra);
        assert_eq!(merged.len(), 1);
        assert_eq!(merged["PATH"], r"C:\tools");
    }

    #[cfg(unix)]
    #[test]
    fn environment_entries_that_are_not_unicode_are_left_out() {
        use std::os::unix::ffi::OsStringExt;
        let base = vec![
            (OsString::from("GOOD"), OsString::from("1")),
            (OsString::from("BAD"), OsString::from_vec(vec![0xff, 0xfe])),
        ];
        let merged = merged_env(base, &BTreeMap::new());
        assert_eq!(merged.len(), 1);
        assert!(merged.contains_key("GOOD"));
    }

    #[test]
    fn lldb_dap_launch_uses_string_environment_entries() {
        let spec = spec();
        let args = lldb_dap_launch(&plan(&spec, None, false), &[]);
        assert_eq!(
            args,
            json!({
                "name": "Debug demo",
                "type": "lldb-dap",
                "request": "launch",
                "program": "/w/target/debug/demo",
                "args": ["--verbose", "two words"],
                "cwd": "/w",
                "env": ["DEMO_MODE=1"],
                "stopOnEntry": true,
            })
        );
    }

    #[test]
    fn lldb_dap_launch_loads_rust_formatters_and_redirects_to_the_terminal() {
        let mut spec = spec();
        spec.stop_on_entry = false;
        let commands =
            vec!["command script import \"/rust/lib/rustlib/etc/lldb_lookup.py\"".to_owned()];
        let args = lldb_dap_launch(&plan(&spec, Some("/dev/ttys004"), true), &commands);
        assert_eq!(args["initCommands"], json!(commands));
        assert_eq!(
            args["preRunCommands"],
            json!([
                "settings set target.input-path /dev/ttys004",
                "settings set target.output-path /dev/ttys004",
                "settings set target.error-path /dev/ttys004",
            ])
        );
        // The debug console is plain text, so the program is told not to
        // colour its output.
        assert_eq!(args["env"], json!(["DEMO_MODE=1", "TERM=dumb"]));
        assert_eq!(args["stopOnEntry"], false);
    }

    #[test]
    fn a_terminal_type_chosen_by_the_user_is_kept() {
        let mut spec = spec();
        spec.env.insert("TERM".into(), "xterm-256color".into());
        let args = lldb_dap_launch(&plan(&spec, Some("/dev/pts/1"), false), &[]);
        assert_eq!(args["env"], json!(["DEMO_MODE=1", "TERM=xterm-256color"]));
    }

    #[test]
    fn rust_formatters_are_taken_from_the_toolchain() {
        let sysroot = tempfile::tempdir().unwrap();
        assert!(rust_lldb_commands(sysroot.path()).is_empty());

        let etc = sysroot.path().join("lib").join("rustlib").join("etc");
        std::fs::create_dir_all(&etc).unwrap();
        std::fs::write(etc.join("lldb_lookup.py"), "").unwrap();
        let lookup = etc
            .join("lldb_lookup.py")
            .to_string_lossy()
            .replace('\\', "/");
        assert_eq!(
            rust_lldb_commands(sysroot.path()),
            vec![format!("command script import \"{lookup}\"")]
        );

        // Older toolchains ship the summaries as a command file as well.
        std::fs::write(etc.join("lldb_commands"), "").unwrap();
        let commands = etc
            .join("lldb_commands")
            .to_string_lossy()
            .replace('\\', "/");
        assert_eq!(
            rust_lldb_commands(sysroot.path()),
            vec![
                format!("command script import \"{lookup}\""),
                format!("command source -s 1 \"{commands}\""),
            ]
        );
    }

    #[test]
    fn lldb_paths_are_quoted_with_forward_slashes() {
        assert_eq!(
            lldb_quote(Path::new(r"C:\Users\me\.rustup\etc\lldb_lookup.py")),
            "\"C:/Users/me/.rustup/etc/lldb_lookup.py\""
        );
        assert_eq!(
            lldb_quote(Path::new("/odd/na\"me.py")),
            "\"/odd/na\\\"me.py\""
        );
    }

    #[test]
    fn codelldb_launch_uses_the_console_and_enables_rust() {
        let spec = spec();
        let args = codelldb_launch(&plan(&spec, None, true));
        assert_eq!(
            args,
            json!({
                "name": "Debug demo",
                "type": "lldb",
                "request": "launch",
                "program": "/w/target/debug/demo",
                "args": ["--verbose", "two words"],
                "cwd": "/w",
                "env": {"DEMO_MODE": "1"},
                "stopOnEntry": true,
                "terminal": "console",
                "sourceLanguages": ["rust"],
            })
        );
        let plain = codelldb_launch(&plan(&spec, Some("/dev/pts/3"), false));
        assert!(plain.get("sourceLanguages").is_none());
        assert_eq!(
            plain["stdio"],
            json!(["/dev/pts/3", "/dev/pts/3", "/dev/pts/3"])
        );
        assert_eq!(plain["env"], json!({"DEMO_MODE": "1", "TERM": "dumb"}));
        assert_eq!(plain["terminal"], "console");
    }

    #[test]
    fn debugpy_launch_runs_in_quarks_terminal_without_capturing_twice() {
        let spec = spec();
        let mut python_plan = plan(&spec, None, false);
        python_plan.program = Path::new("/w/app/main.py");
        let args = debugpy_launch(&python_plan, Path::new("/w/.venv/bin/python"), true, None);
        assert_eq!(
            args,
            json!({
                "name": "Debug demo",
                "type": "debugpy",
                "request": "launch",
                "program": "/w/app/main.py",
                "args": ["--verbose", "two words"],
                "cwd": "/w",
                "env": {"DEMO_MODE": "1", "PYTHONIOENCODING": "utf-8", "PYTHONUNBUFFERED": "1"},
                "console": "integratedTerminal",
                "redirectOutput": false,
                "justMyCode": true,
                "stopOnEntry": true,
                "python": ["/w/.venv/bin/python"],
                "subProcess": false,
            })
        );
    }

    #[test]
    fn debugpy_launch_falls_back_to_the_internal_console() {
        let mut spec = spec();
        spec.env.insert("PYTHONUNBUFFERED".into(), "0".into());
        let mut python_plan = plan(&spec, None, false);
        python_plan.program = Path::new("/w/app/main.py");
        let args = debugpy_launch(&python_plan, Path::new("python3"), false, None);
        assert_eq!(args["console"], "internalConsole");
        assert_eq!(args["redirectOutput"], true);
        // A value the user chose is not overridden.
        assert_eq!(args["env"]["PYTHONUNBUFFERED"], "0");
        assert_eq!(args["env"]["PYTHONIOENCODING"], "utf-8");
    }

    #[test]
    fn debugpy_launch_can_run_a_module() {
        let spec = spec();
        let args = debugpy_launch(
            &plan(&spec, None, false),
            Path::new("python3"),
            true,
            Some("pkg.tool"),
        );
        assert_eq!(args["module"], "pkg.tool");
        assert!(args.get("program").is_none());

        assert!(looks_like_python_module("pkg.tool"));
        assert!(looks_like_python_module("tool"));
        assert!(looks_like_python_module("_private.mod2"));
        assert!(!looks_like_python_module("main.py"));
        assert!(!looks_like_python_module("src/main"));
        assert!(!looks_like_python_module("pkg..tool"));
        assert!(!looks_like_python_module("2fast"));
        assert!(!looks_like_python_module(""));
        assert!(!looks_like_python_module(r"C:\app\main"));
    }

    #[test]
    fn runtimes_are_told_to_wait_for_the_debugger() {
        assert_eq!(
            inspector_arguments(
                "127.0.0.1:0",
                Path::new("/w/src/app.js"),
                &["--port".to_owned(), "8080".to_owned()]
            ),
            [
                "--inspect-brk=127.0.0.1:0",
                "/w/src/app.js",
                "--port",
                "8080"
            ]
            .map(OsString::from)
        );
    }

    #[test]
    fn only_uncaught_exceptions_and_rust_panics_break_by_default() {
        let debugpy = json!({"exceptionBreakpointFilters": [
            {"filter": "raised", "label": "Raised Exceptions", "default": false},
            {"filter": "uncaught", "label": "Uncaught Exceptions", "default": true},
            {"filter": "userUnhandled", "label": "User Uncaught Exceptions", "default": false},
        ]});
        assert_eq!(exception_filters(&debugpy), ["uncaught"]);

        let codelldb = json!({"exceptionBreakpointFilters": [
            {"filter": "cpp_throw", "label": "C++: on throw", "default": true},
            {"filter": "cpp_catch", "label": "C++: on catch", "default": false},
            {"filter": "rust_panic", "label": "Rust: on panic", "default": true},
        ]});
        assert_eq!(exception_filters(&codelldb), ["rust_panic"]);

        // GDB only offers Ada and C++ catchpoints: none of them is a default.
        let gdb = json!({"exceptionBreakpointFilters": [
            {"filter": "assert", "label": "Ada assertions"},
            {"filter": "unhandled", "label": "Ada exceptions without a handler"},
            {"filter": "throw", "label": "C++ exceptions, when thrown"},
        ]});
        assert!(exception_filters(&gdb).is_empty());

        // Delve: both of its filters, which are what "the program crashed"
        // means in Go.
        let delve = json!({"exceptionBreakpointFilters": [
            {"filter": "unrecovered-panic", "label": "Unrecovered Panics", "default": true},
            {"filter": "runtime-fatal-throw", "label": "Fatal Throws", "default": true},
        ]});
        assert_eq!(
            exception_filters(&delve),
            ["unrecovered-panic", "runtime-fatal-throw"]
        );
        assert!(exception_filters(&json!({})).is_empty());
        assert!(exception_filters(&json!({"exceptionBreakpointFilters": "bogus"})).is_empty());
    }

    #[test]
    fn delve_builds_packages_and_sources_and_runs_what_is_built() {
        let dir = tempfile::tempdir().unwrap();
        let package = dir.path().join("cmd");
        std::fs::create_dir(&package).unwrap();
        let source = package.join("main.go");
        std::fs::write(&source, "package main\n").unwrap();
        let binary = dir.path().join("shop");
        std::fs::write(&binary, "").unwrap();

        let mut spec = spec();
        assert_eq!(delve_mode(&spec, &package), DelveMode::Debug);
        assert_eq!(delve_mode(&spec, &source), DelveMode::Debug);
        // A source that does not exist yet is still a source.
        assert_eq!(
            delve_mode(&spec, &dir.path().join("later.GO")),
            DelveMode::Debug
        );
        assert_eq!(delve_mode(&spec, &binary), DelveMode::Exec);
        assert!(DelveMode::Debug.builds() && DelveMode::Test.builds());
        assert!(!DelveMode::Exec.builds());
        spec.tests = true;
        assert_eq!(delve_mode(&spec, &package), DelveMode::Test);

        assert_eq!(
            delve_arguments("127.0.0.1:4711"),
            ["dap", "--client-addr=127.0.0.1:4711"].map(OsString::from)
        );
        assert_eq!(
            delve_arguments("unix:/run/quark/dlv.sock"),
            ["dap", "--client-addr=unix:/run/quark/dlv.sock"].map(OsString::from)
        );
    }

    #[test]
    fn delve_launch_names_the_mode_and_takes_the_output_as_events() {
        let spec = spec();
        let mut plan = plan(&spec, None, false);
        plan.program = Path::new("/w/shop/cmd");
        plan.cwd = Some(Path::new("/w/shop"));
        let launch = delve_launch(&plan, DelveMode::Debug, Some(Path::new("/tmp/q/debug")));
        assert_eq!(
            launch,
            json!({
                "name": "Debug demo",
                "type": "go",
                "request": "launch",
                "mode": "debug",
                "program": "/w/shop/cmd",
                "args": ["--verbose", "two words"],
                "cwd": "/w/shop",
                "env": {"DEMO_MODE": "1"},
                "output": "/tmp/q/debug",
                "outputMode": "remote",
                // Quark stops in `main.main` itself.
                "stopOnEntry": false,
                "hideSystemGoroutines": true,
            })
        );

        let test = delve_launch(&plan, DelveMode::Test, None);
        assert_eq!(test["mode"], "test");
        assert!(test.get("output").is_none());

        // Nothing is built for a finished executable, so nothing is put
        // anywhere; and no variables means none are sent.
        let mut bare = spec.clone();
        bare.env.clear();
        let mut plan = super::LaunchPlan {
            spec: &bare,
            ..plan
        };
        plan.cwd = None;
        let exec = delve_launch(&plan, DelveMode::Exec, Some(Path::new("/tmp/q/debug")));
        assert_eq!(exec["mode"], "exec");
        assert!(exec.get("output").is_none());
        assert!(exec.get("env").is_none() && exec.get("cwd").is_none());
    }

    #[test]
    fn the_panic_hook_is_named_the_way_each_debugger_matches_functions() {
        assert_eq!(
            panic_function(AdapterKind::Gdb),
            "std::panicking::rust_panic"
        );
        assert_eq!(panic_function(AdapterKind::LldbDap), "rust_panic");
        assert_eq!(panic_function(AdapterKind::CodeLldb), "rust_panic");
    }

    #[test]
    fn the_working_directory_defaults_to_the_workspace() {
        let root = if cfg!(windows) { r"C:\w" } else { "/w" };
        let mut spec = spec();
        assert_eq!(
            working_directory(&spec, Some(Path::new(root))),
            Some(PathBuf::from(root))
        );
        assert_eq!(working_directory(&spec, None), None);
        spec.cwd = Some("sub/dir".into());
        assert_eq!(
            working_directory(&spec, Some(Path::new(root))),
            Some(Path::new(root).join("sub/dir"))
        );
        spec.cwd = Some("   ".into());
        assert_eq!(
            working_directory(&spec, Some(Path::new(root))),
            Some(PathBuf::from(root))
        );
        let elsewhere = if cfg!(windows) {
            r"D:\elsewhere"
        } else {
            "/elsewhere"
        };
        spec.cwd = Some(elsewhere.into());
        assert_eq!(
            working_directory(&spec, Some(Path::new(root))),
            Some(PathBuf::from(elsewhere))
        );
    }
}
