// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! Reading the output of `cargo … --message-format=json`.
//!
//! When a debug target is built by Cargo, the path of the program to debug is
//! not known in advance (test executables carry a hash in their name). Cargo
//! reports it in a stream of JSON objects, one per line, which this module
//! picks apart: build artifacts on one side, human-readable diagnostics on
//! the other.

use std::path::{Path, PathBuf};

use serde_json::Value;

/// An executable Cargo produced.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Artifact {
    /// The target's name: the binary, example, test file or library crate.
    pub(crate) name: String,
    /// The target kinds: `bin`, `lib`, `test`, `example`, `bench` …
    pub(crate) kinds: Vec<String>,
    /// Built with the test harness (`cargo test --no-run`).
    pub(crate) test: bool,
    /// Where the executable is.
    pub(crate) executable: PathBuf,
}

/// What one line of Cargo's standard output means.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum CargoLine {
    /// An executable was built (or was already up to date).
    Artifact(Artifact),
    /// A compiler diagnostic, rendered for people.
    Diagnostic(String),
    /// The build is over.
    Finished {
        /// Whether everything compiled.
        success: bool,
    },
    /// A JSON message of no interest here.
    Ignored,
    /// Not JSON: something a build script or Cargo itself printed.
    Text(String),
}

/// Interpret one line of standard output of a Cargo invocation.
pub(crate) fn parse_line(line: &str) -> CargoLine {
    let trimmed = line.trim();
    if !trimmed.starts_with('{') {
        return if trimmed.is_empty() {
            CargoLine::Ignored
        } else {
            CargoLine::Text(line.trim_end().to_owned())
        };
    }
    let Ok(message) = serde_json::from_str::<Value>(trimmed) else {
        return CargoLine::Text(line.trim_end().to_owned());
    };
    match message.get("reason").and_then(Value::as_str) {
        Some("compiler-artifact") => {
            let Some(executable) = message.get("executable").and_then(Value::as_str) else {
                // Libraries, build scripts and proc macros have none.
                return CargoLine::Ignored;
            };
            let target = message.get("target");
            let name = target
                .and_then(|t| t.get("name"))
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            let kinds = target
                .and_then(|t| t.get("kind"))
                .and_then(Value::as_array)
                .map(|kinds| {
                    kinds
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::to_owned)
                        .collect()
                })
                .unwrap_or_default();
            let test = message
                .get("profile")
                .and_then(|p| p.get("test"))
                .and_then(Value::as_bool)
                .unwrap_or(false);
            CargoLine::Artifact(Artifact {
                name,
                kinds,
                test,
                executable: PathBuf::from(executable),
            })
        }
        Some("compiler-message") => {
            match message
                .get("message")
                .and_then(|m| m.get("rendered"))
                .and_then(Value::as_str)
            {
                Some(rendered) if !rendered.trim().is_empty() => {
                    CargoLine::Diagnostic(strip_ansi(rendered))
                }
                _ => CargoLine::Ignored,
            }
        }
        Some("build-finished") => CargoLine::Finished {
            success: message
                .get("success")
                .and_then(Value::as_bool)
                .unwrap_or(false),
        },
        Some(_) => CargoLine::Ignored,
        None => CargoLine::Text(line.trim_end().to_owned()),
    }
}

/// Choose the executable to debug among the artifacts of one build.
///
/// `program` names the wanted target (a path is reduced to its file stem);
/// when it is empty the last executable built wins. A name is matched
/// exactly first, then with `-` and `_` treated alike (Cargo spells library
/// test targets with underscores), then against the target kind (`bin`,
/// `test`, `example` …). When a build produced both the plain binary and its
/// test harness, as `cargo test --no-run` does, the test executable is the
/// one that was asked for.
pub(crate) fn select_executable<'a>(
    artifacts: &'a [Artifact],
    program: &str,
) -> Option<&'a Artifact> {
    let path = Path::new(program.trim());
    let part = |part: Option<&std::ffi::OsStr>| {
        part.map(|p| p.to_string_lossy().into_owned())
            .filter(|p| !p.is_empty())
    };
    // The file name as given, then without an extension such as `.exe`.
    let mut wanted: Vec<String> = [part(path.file_name()), part(path.file_stem())]
        .into_iter()
        .flatten()
        .collect();
    wanted.dedup();
    if wanted.is_empty() {
        return artifacts.last();
    }
    let by = |matches: &dyn Fn(&Artifact, &str) -> bool| -> Option<&'a Artifact> {
        wanted.iter().find_map(|name| {
            let found: Vec<&Artifact> = artifacts.iter().filter(|a| matches(a, name)).collect();
            found
                .iter()
                .rev()
                .find(|a| a.test)
                .or(found.last())
                .copied()
        })
    };
    by(&|a, name| a.name == name)
        .or_else(|| by(&|a, name| a.name.replace('-', "_") == name.replace('-', "_")))
        .or_else(|| by(&|a, name| a.kinds.iter().any(|kind| kind == name)))
}

/// Remove ANSI escape sequences (colours, cursor movement) from `text`.
///
/// Cargo can be asked to render diagnostics with colours; the debug console
/// is plain text.
pub(crate) fn strip_ansi(text: &str) -> String {
    if !text.contains('\u{1b}') {
        return text.to_owned();
    }
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '\u{1b}' {
            out.push(c);
            continue;
        }
        match chars.peek() {
            // Control Sequence Introducer: parameters, then one final byte.
            Some('[') => {
                chars.next();
                for c in chars.by_ref() {
                    if ('\u{40}'..='\u{7e}').contains(&c) {
                        break;
                    }
                }
            }
            // Operating System Command: up to BEL or ESC \.
            Some(']') => {
                chars.next();
                while let Some(c) = chars.next() {
                    if c == '\u{7}' {
                        break;
                    }
                    if c == '\u{1b}' {
                        if chars.peek() == Some(&'\\') {
                            chars.next();
                        }
                        break;
                    }
                }
            }
            // A two-character escape.
            Some(_) => {
                chars.next();
            }
            None => {}
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const BIN: &str = r#"{"reason":"compiler-artifact","package_id":"path+file:///w/demo#0.1.0","manifest_path":"/w/demo/Cargo.toml","target":{"kind":["bin"],"crate_types":["bin"],"name":"demo-app","src_path":"/w/demo/src/main.rs","edition":"2024","doc":true,"doctest":false,"test":true},"profile":{"opt_level":"0","debuginfo":2,"debug_assertions":true,"overflow_checks":true,"test":false},"features":[],"filenames":["/w/demo/target/debug/demo-app"],"executable":"/w/demo/target/debug/demo-app","fresh":false}"#;
    const BIN_TEST: &str = r#"{"reason":"compiler-artifact","package_id":"path+file:///w/demo#0.1.0","target":{"kind":["bin"],"crate_types":["bin"],"name":"demo-app","src_path":"/w/demo/src/main.rs","test":true},"profile":{"opt_level":"0","debuginfo":2,"test":true},"filenames":["/w/demo/target/debug/deps/demo_app-0f3a9c1d2e4b5a67"],"executable":"/w/demo/target/debug/deps/demo_app-0f3a9c1d2e4b5a67","fresh":false}"#;
    const LIB: &str = r#"{"reason":"compiler-artifact","package_id":"path+file:///w/demo#0.1.0","target":{"kind":["lib"],"crate_types":["lib"],"name":"demo_app","src_path":"/w/demo/src/lib.rs"},"profile":{"test":false},"filenames":["/w/demo/target/debug/libdemo_app.rlib","/w/demo/target/debug/deps/libdemo_app-aa.rmeta"],"executable":null,"fresh":true}"#;
    const LIB_TEST: &str = r#"{"reason":"compiler-artifact","target":{"kind":["lib"],"crate_types":["lib"],"name":"demo_app","src_path":"/w/demo/src/lib.rs"},"profile":{"test":true},"filenames":["/w/demo/target/debug/deps/demo_app-1111"],"executable":"/w/demo/target/debug/deps/demo_app-1111","fresh":false}"#;
    const INTEGRATION_TEST: &str = r#"{"reason":"compiler-artifact","target":{"kind":["test"],"crate_types":["bin"],"name":"round_trip","src_path":"/w/demo/tests/round_trip.rs"},"profile":{"test":true},"filenames":["/w/demo/target/debug/deps/round_trip-2222"],"executable":"/w/demo/target/debug/deps/round_trip-2222","fresh":false}"#;
    const EXAMPLE: &str = r#"{"reason":"compiler-artifact","target":{"kind":["example"],"crate_types":["bin"],"name":"hello","src_path":"/w/demo/examples/hello.rs"},"profile":{"test":false},"filenames":["/w/demo/target/debug/examples/hello"],"executable":"/w/demo/target/debug/examples/hello","fresh":false}"#;
    const BUILD_SCRIPT: &str = r#"{"reason":"build-script-executed","package_id":"x","linked_libs":[],"linked_paths":[],"cfgs":[],"env":[],"out_dir":"/w/demo/target/debug/build/x/out"}"#;
    const ERROR: &str = r#"{"reason":"compiler-message","package_id":"path+file:///w/demo#0.1.0","manifest_path":"/w/demo/Cargo.toml","target":{"kind":["bin"],"name":"demo-app"},"message":{"rendered":"error[E0425]: cannot find value `nope` in this scope\n --> src/main.rs:2:5\n  |\n2 |     nope;\n  |     ^^^^ not found in this scope\n\n","$message_type":"diagnostic","children":[],"code":{"code":"E0425","explanation":null},"level":"error","message":"cannot find value `nope` in this scope","spans":[]}}"#;
    const COLOURED: &str = "{\"reason\":\"compiler-message\",\"message\":{\"rendered\":\"\\u001b[1m\\u001b[33mwarning\\u001b[0m\\u001b[1m: unused variable: `x`\\u001b[0m\\n\",\"level\":\"warning\"}}";
    const NO_RENDERING: &str =
        r#"{"reason":"compiler-message","message":{"rendered":null,"level":"note"}}"#;
    const FINISHED_OK: &str = r#"{"reason":"build-finished","success":true}"#;
    const FINISHED_FAILED: &str = r#"{"reason":"build-finished","success":false}"#;

    fn artifacts(lines: &[&str]) -> Vec<Artifact> {
        lines
            .iter()
            .filter_map(|line| match parse_line(line) {
                CargoLine::Artifact(artifact) => Some(artifact),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn executables_are_read_from_artifact_messages() {
        assert_eq!(
            parse_line(BIN),
            CargoLine::Artifact(Artifact {
                name: "demo-app".into(),
                kinds: vec!["bin".into()],
                test: false,
                executable: PathBuf::from("/w/demo/target/debug/demo-app"),
            })
        );
        let CargoLine::Artifact(test) = parse_line(BIN_TEST) else {
            panic!("expected an artifact");
        };
        assert!(test.test);
        assert_eq!(
            test.executable,
            PathBuf::from("/w/demo/target/debug/deps/demo_app-0f3a9c1d2e4b5a67")
        );
    }

    #[test]
    fn artifacts_without_an_executable_and_other_messages_are_ignored() {
        assert_eq!(parse_line(LIB), CargoLine::Ignored);
        assert_eq!(parse_line(BUILD_SCRIPT), CargoLine::Ignored);
        assert_eq!(parse_line(NO_RENDERING), CargoLine::Ignored);
        assert_eq!(parse_line(""), CargoLine::Ignored);
        assert_eq!(parse_line("   "), CargoLine::Ignored);
    }

    #[test]
    fn diagnostics_are_rendered_for_people() {
        let CargoLine::Diagnostic(text) = parse_line(ERROR) else {
            panic!("expected a diagnostic");
        };
        assert!(text.starts_with("error[E0425]: cannot find value `nope` in this scope\n"));
        assert!(text.contains(" --> src/main.rs:2:5"));
        assert_eq!(
            parse_line(COLOURED),
            CargoLine::Diagnostic("warning: unused variable: `x`\n".into())
        );
    }

    #[test]
    fn the_end_of_the_build_reports_success_or_failure() {
        assert_eq!(
            parse_line(FINISHED_OK),
            CargoLine::Finished { success: true }
        );
        assert_eq!(
            parse_line(FINISHED_FAILED),
            CargoLine::Finished { success: false }
        );
    }

    #[test]
    fn lines_that_are_not_cargo_messages_are_passed_through() {
        assert_eq!(
            parse_line("running a build script…  \n"),
            CargoLine::Text("running a build script…".into())
        );
        // Braces do not make JSON, and JSON without a `reason` is not Cargo's.
        assert_eq!(
            parse_line("{not json at all"),
            CargoLine::Text("{not json at all".into())
        );
        assert_eq!(
            parse_line(r#"{"hello":"world"}"#),
            CargoLine::Text(r#"{"hello":"world"}"#.into())
        );
    }

    #[test]
    fn a_plain_build_selects_the_binary_by_name() {
        let built = artifacts(&[LIB, BIN, EXAMPLE]);
        let chosen = select_executable(&built, "demo-app").unwrap();
        assert_eq!(
            chosen.executable,
            PathBuf::from("/w/demo/target/debug/demo-app")
        );
        let example = select_executable(&built, "hello").unwrap();
        assert_eq!(
            example.executable,
            PathBuf::from("/w/demo/target/debug/examples/hello")
        );
        assert!(select_executable(&built, "missing").is_none());
    }

    #[test]
    fn a_test_build_selects_the_test_executable_of_the_target() {
        // `cargo test --no-run` builds the binary as well as its harness.
        let built = artifacts(&[LIB, LIB_TEST, BIN, BIN_TEST, INTEGRATION_TEST]);
        assert_eq!(
            select_executable(&built, "demo-app").unwrap().executable,
            PathBuf::from("/w/demo/target/debug/deps/demo_app-0f3a9c1d2e4b5a67")
        );
        // The library's unit tests are found under its underscore name.
        assert_eq!(
            select_executable(&built, "demo_app").unwrap().executable,
            PathBuf::from("/w/demo/target/debug/deps/demo_app-1111")
        );
        assert_eq!(
            select_executable(&built, "round_trip").unwrap().executable,
            PathBuf::from("/w/demo/target/debug/deps/round_trip-2222")
        );
    }

    #[test]
    fn dashes_and_underscores_are_interchangeable_when_nothing_matches_exactly() {
        let built = artifacts(&[LIB_TEST]);
        assert_eq!(
            select_executable(&built, "demo-app").unwrap().executable,
            PathBuf::from("/w/demo/target/debug/deps/demo_app-1111")
        );
    }

    #[test]
    fn a_target_kind_or_a_path_can_stand_in_for_the_name() {
        let built = artifacts(&[BIN, EXAMPLE, INTEGRATION_TEST]);
        assert_eq!(select_executable(&built, "example").unwrap().name, "hello");
        assert_eq!(
            select_executable(&built, "test").unwrap().name,
            "round_trip"
        );
        assert_eq!(select_executable(&built, "bin").unwrap().name, "demo-app");
        assert_eq!(
            select_executable(&built, "target/debug/demo-app.exe")
                .unwrap()
                .name,
            "demo-app"
        );
        // A dot in a target name is not mistaken for an extension.
        let mut dotted = built.clone();
        dotted[0].name = "demo.app".into();
        assert_eq!(
            select_executable(&dotted, "demo.app").unwrap().name,
            "demo.app"
        );
    }

    #[test]
    fn an_empty_name_selects_the_last_executable() {
        let built = artifacts(&[BIN, EXAMPLE]);
        assert_eq!(select_executable(&built, "").unwrap().name, "hello");
        assert_eq!(select_executable(&built, "  ").unwrap().name, "hello");
        assert!(select_executable(&[], "").is_none());
    }

    #[test]
    fn a_failed_build_yields_diagnostics_and_no_executable() {
        let lines = [LIB, ERROR, FINISHED_FAILED];
        assert!(artifacts(&lines).is_empty());
        assert!(matches!(parse_line(lines[1]), CargoLine::Diagnostic(_)));
        assert!(select_executable(&artifacts(&lines), "demo-app").is_none());
    }

    #[test]
    fn escape_sequences_are_stripped() {
        assert_eq!(strip_ansi("plain"), "plain");
        assert_eq!(strip_ansi("\u{1b}[1;31merror\u{1b}[0m: x"), "error: x");
        assert_eq!(
            strip_ansi("\u{1b}]8;;https://doc.rust-lang.org\u{1b}\\link\u{1b}]8;;\u{7}!"),
            "link!"
        );
        assert_eq!(strip_ansi("a\u{1b}Mb\u{1b}"), "ab");
    }
}
