// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! Rust programs are debugged through the `rust-gdb` wrapper so that the
//! standard library's pretty-printers load. The wrapper is a shell script
//! that depends on a working toolchain; when it does not work, plain GDB
//! must take over without the user noticing more than a remark in the
//! console.
//!
//! This test puts a broken `rust-gdb` first on `PATH`, which has to happen
//! before anything else in the process looks for a program. It therefore
//! has a test binary to itself.

#![cfg(unix)]

mod common;

use std::{collections::BTreeMap, os::unix::fs::PermissionsExt, path::Path};

use common::*;
use quark_debug::DebugService;
use quark_protocol::debug::{DebugEvent, DebugSpec, OutputCategory};

const MAIN_RS: &str = r#"fn main() {
    let answer = 6 * 7;
    println!("the answer is {answer}"); // marker: print
}
"#;

#[test]
fn plain_gdb_takes_over_when_the_rust_wrapper_is_broken() {
    let tools = tempfile::tempdir().unwrap();
    let wrapper = tools.path().join("rust-gdb");
    std::fs::write(
        &wrapper,
        "#!/bin/sh\necho 'error: the toolchain is not installed' >&2\nexit 1\n",
    )
    .unwrap();
    std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755)).unwrap();
    let path = std::env::join_paths(std::iter::once(tools.path().to_path_buf()).chain(
        std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()),
    ))
    .unwrap();
    // SAFETY: this is the only test of this binary and nothing has been
    // started yet: no other thread reads or writes the environment while it
    // is changed here.
    unsafe {
        std::env::set_var("PATH", &path);
        // Keep the lookup from consulting a login shell, whose PATH would
        // come before this one.
        std::env::set_var("QUARK_NO_SHELL_ENV", "1");
    }
    assert_eq!(
        quark_proc::find("rust-gdb").as_deref(),
        Some(wrapper.as_path())
    );

    let runtime = own_runtime();
    runtime.block_on(async {
        let recorder = Recorder::new();
        let service = DebugService::new(recorder.clone(), tokio::runtime::Handle::current());
        let gdb = service
            .adapters(None)
            .into_iter()
            .find(|adapter| adapter.id == "gdb")
            .unwrap();
        if !gdb.available || quark_proc::find("cargo").is_none() {
            eprintln!("skipping: GDB or Cargo is missing ({})", gdb.detail);
            return;
        }

        let root = real(Path::new(env!("CARGO_TARGET_TMPDIR"))).join("quark-debug-gdb-fallback");
        std::fs::create_dir_all(root.join("src")).unwrap();
        let manifest = "[package]\nname = \"quark_gdb_fallback\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[workspace]\n\n[profile.dev]\ndebug = true\n";
        for (file, content) in [
            (root.join("Cargo.toml"), manifest),
            (root.join("src").join("main.rs"), MAIN_RS),
        ] {
            if std::fs::read_to_string(&file).ok().as_deref() != Some(content) {
                std::fs::write(&file, content).unwrap();
            }
        }
        let source = root.join("src").join("main.rs");
        let wanted = line_of(MAIN_RS, "marker: print");
        service
            .set_breakpoints(&source.to_string_lossy(), vec![breakpoint(wanted)])
            .await
            .unwrap();
        let id = service
            .start(
                DebugSpec {
                    name: "Fallback".into(),
                    adapter: "gdb".into(),
                    program: "quark_gdb_fallback".into(),
                    args: Vec::new(),
                    cwd: None,
                    env: BTreeMap::new(),
                    stop_on_entry: false,
                    pre_command: Some((
                        "cargo".into(),
                        vec!["build".into(), "--message-format=json".into()],
                    )),
                    cargo_artifact: true,
                    tests: false,
                },
                Some(root.clone()),
                None,
            )
            .await
            .unwrap()
            .id;

        // Debugging works as if nothing had happened.
        let (_, stop) = recorder.wait_stopped(id, 0).await;
        assert_eq!(stop.reason, "breakpoint");
        assert_eq!(stop.line_in(&source), wanted);
        let stack = service.stack(id, stop.thread.unwrap()).await.unwrap();
        let variables = locals(&service, id, stack[0].id).await;
        assert_eq!(variable(&variables, "answer").value, "42");
        service.resume(id, None).await.unwrap();
        let events = recorder.wait_ended(id).await;
        assert_well_formed(&events);
        assert!(events.contains(&DebugEvent::Exited { code: Some(0) }), "{events:#?}");
        assert_eq!(recorder.output(id, OutputCategory::Stdout), "the answer is 42\n");
        // What the wrapper said was shown; no error was raised over it.
        let console = recorder.output(id, OutputCategory::Console);
        assert!(console.contains("error: the toolchain is not installed"), "{console}");
        assert!(recorder.errors(id).is_empty(), "{:?}", recorder.errors(id));
    });
}
