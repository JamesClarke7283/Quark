// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

use std::{path::Path, sync::Arc};

use quark_protocol::ai::ApprovalPolicy;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use super::*;
use crate::{mcp::McpPaths, testing::FakeHost};

struct Bench {
    dir: tempfile::TempDir,
    /// Where the user's own configuration would be.
    user: tempfile::TempDir,
    host: Arc<FakeHost>,
    context: ToolContext,
}

/// What the tools work with, for the folder `host` has open and a user
/// whose configuration is in `user`.
fn context(host: Arc<FakeHost>, user: &Path) -> ToolContext {
    let http = HttpClients::new(&Default::default());
    ToolContext {
        mcp: Arc::new(Mcp::new(
            McpPaths {
                user_file: user.join("mcp.json"),
                trust_file: user.join("mcp-trust.json"),
            },
            Arc::new(quark_protocol::events::NullSink),
            host.clone(),
            tokio::runtime::Handle::current(),
            http.clone(),
            Arc::new(|_| None),
        )),
        skills: SkillDirs {
            user: user.to_path_buf(),
            home: None,
        },
        journal: None,
        told: Default::default(),
        host,
        http,
        cancel: CancellationToken::new(),
    }
}

impl Bench {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let user = tempfile::tempdir().unwrap();
        let host = FakeHost::with_root(dir.path());
        let context = context(host.clone(), user.path());
        Self {
            dir,
            user,
            host,
            context,
        }
    }

    fn write(&self, name: &str, content: &str) {
        let path = self.dir.path().join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, content).unwrap();
    }

    fn read(&self, name: &str) -> String {
        std::fs::read_to_string(self.dir.path().join(name)).unwrap()
    }

    async fn call(&self, name: &str, args: Value) -> ToolOutcome {
        run(&self.context, name, &args.to_string()).await
    }

    /// The output of a call that must succeed.
    async fn ok(&self, name: &str, args: Value) -> String {
        let outcome = self.call(name, args).await;
        assert!(outcome.result.ok, "{name} failed: {}", outcome.model_output);
        outcome.model_output
    }

    /// The message of a call that must fail.
    async fn err(&self, name: &str, args: Value) -> String {
        let outcome = self.call(name, args).await;
        assert!(
            !outcome.result.ok,
            "{name} succeeded: {}",
            outcome.model_output
        );
        outcome.model_output
    }
}

#[tokio::test]
async fn files_are_read_with_line_numbers_and_only_inside_the_workspace() {
    let bench = Bench::new();
    bench.write(
        "src/main.rs",
        "fn main() {\r\n    println!(\"hi\");\r\n}\r\n",
    );
    let text = bench
        .ok("read_file", json!({ "path": "src/main.rs" }))
        .await;
    assert_eq!(
        text,
        "     1\tfn main() {\n     2\t    println!(\"hi\");\n     3\t}\n"
    );
    let part = bench
        .ok(
            "read_file",
            json!({ "path": "src/main.rs", "offset": 2, "limit": "1" }),
        )
        .await;
    assert!(part.starts_with("     2\t    println!"), "{part}");
    assert!(part.contains("Lines 2–2 of 3"), "{part}");
    assert!(
        bench
            .err("read_file", json!({ "path": "src/main.rs", "offset": 9 }))
            .await
            .contains("only 3 lines")
    );
    assert!(
        bench
            .err("read_file", json!({ "path": "nope.rs" }))
            .await
            .contains("does not exist")
    );
    assert!(
        bench
            .err("read_file", json!({ "path": "src" }))
            .await
            .contains("directory")
    );
    bench.write("blob.bin", "a\0b");
    assert!(
        bench
            .err("read_file", json!({ "path": "blob.bin" }))
            .await
            .contains("binary")
    );
    // The editor's unsaved text wins over the disk.
    bench
        .host
        .documents
        .lock()
        .insert(bench.dir.path().join("src/main.rs"), "unsaved\n".into());
    assert_eq!(
        bench
            .ok("read_file", json!({ "path": "src/main.rs" }))
            .await,
        "     1\tunsaved\n"
    );

    // Nothing outside the workspace can be reached.
    let outside = tempfile::tempdir().unwrap();
    std::fs::write(outside.path().join("secret.txt"), "secret").unwrap();
    let secret = outside.path().join("secret.txt");
    for path in [
        "../secret.txt",
        "src/../../x",
        secret.to_str().unwrap(),
        "/etc/passwd",
    ] {
        let message = bench.err("read_file", json!({ "path": path })).await;
        assert!(
            message.contains("outside the workspace"),
            "{path}: {message}"
        );
    }
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(&secret, bench.dir.path().join("link.txt")).unwrap();
        std::os::unix::fs::symlink(outside.path(), bench.dir.path().join("linked")).unwrap();
        for path in ["link.txt", "linked/secret.txt"] {
            let message = bench.err("read_file", json!({ "path": path })).await;
            assert!(
                message.contains("outside the workspace"),
                "{path}: {message}"
            );
            let message = bench
                .err("write_file", json!({ "path": path, "content": "x" }))
                .await;
            assert!(
                message.contains("outside the workspace"),
                "{path}: {message}"
            );
        }
        assert_eq!(std::fs::read_to_string(&secret).unwrap(), "secret");
    }
}

#[tokio::test]
async fn the_workspace_is_listed_found_and_searched_without_ignored_files() {
    let bench = Bench::new();
    bench.write(".gitignore", "target/\n*.log\n");
    bench.write("src/main.rs", "fn main() {\n    let Answer = 42;\n}\n");
    bench.write("src/util/text.rs", "pub fn answer() -> u32 { 42 }\n");
    bench.write("target/debug/out.rs", "fn answer() {}\n");
    bench.write("debug.log", "answer\n");
    bench.write("README.md", "# The answer\n");

    let tree = bench.ok("list_directory", json!({})).await;
    assert_eq!(tree, ".gitignore\nREADME.md\nsrc/\n  main.rs\n  util/\n");
    let deep = bench
        .ok("list_directory", json!({ "path": "src", "depth": 3 }))
        .await;
    assert_eq!(deep, "main.rs\nutil/\n  text.rs\n");
    assert!(
        bench
            .err("list_directory", json!({ "path": "README.md" }))
            .await
            .contains("not a directory")
    );

    let found = bench.ok("find_files", json!({ "pattern": "*.rs" })).await;
    let mut lines: Vec<&str> = found.lines().collect();
    lines.sort_unstable();
    assert_eq!(lines, ["src/main.rs", "src/util/text.rs"]);
    assert_eq!(
        bench
            .ok("find_files", json!({ "pattern": "src/util/**/*.rs" }))
            .await,
        "src/util/text.rs\n"
    );
    assert!(
        bench
            .ok("find_files", json!({ "pattern": "*.py" }))
            .await
            .contains("No files match")
    );
    assert!(
        bench
            .err("find_files", json!({ "pattern": "[" }))
            .await
            .contains("not a valid glob")
    );

    let hits = bench.ok("search", json!({ "pattern": "answer" })).await;
    assert!(hits.contains("README.md:1: # The answer"), "{hits}");
    assert!(
        hits.contains("src/main.rs:2:     let Answer = 42;"),
        "{hits}"
    );
    assert!(
        hits.contains("src/util/text.rs:1: pub fn answer() -> u32 { 42 }"),
        "{hits}"
    );
    assert!(hits.contains("(3 matches in 3 files.)"), "{hits}");
    assert!(
        !hits.contains("target") && !hits.contains("debug.log"),
        "{hits}"
    );
    let exact = bench
        .ok(
            "search",
            json!({ "pattern": "Answer", "case_sensitive": true, "include": "*.rs" }),
        )
        .await;
    assert!(exact.contains("(1 match in 1 file.)"), "{exact}");
    let regex = bench
        .ok(
            "search",
            json!({ "pattern": "fn \\w+\\(\\) ->", "regex": true, "path": "src" }),
        )
        .await;
    assert!(regex.starts_with("src/util/text.rs:1:"), "{regex}");
    // Without `regex` the pattern is literal text.
    assert!(
        bench
            .ok("search", json!({ "pattern": "u32 { 42 }" }))
            .await
            .contains("text.rs:1")
    );
    assert!(
        bench
            .ok("search", json!({ "pattern": "zebra" }))
            .await
            .contains("No matches")
    );
    assert!(
        bench
            .err("search", json!({ "pattern": "(", "regex": true }))
            .await
            .contains("regular expression")
    );
}

#[tokio::test]
async fn files_are_written_edited_moved_and_deleted() {
    let bench = Bench::new();
    let created = bench
        .call(
            "write_file",
            json!({ "path": "docs/guide.md", "content": "# Guide\n\nOne.\n" }),
        )
        .await;
    assert!(created.result.ok);
    assert_eq!(created.model_output, "Created docs/guide.md (3 lines).");
    assert!(created.result.diff.as_deref().unwrap().contains("+# Guide"));
    assert_eq!(
        created.result.paths,
        [bench
            .dir
            .path()
            .join("docs")
            .join("guide.md")
            .to_string_lossy()]
    );
    assert_eq!(bench.host.changed.lock().len(), 1);

    let edited = bench
        .call(
            "edit_file",
            json!({ "path": "docs/guide.md", "old_string": "One.", "new_string": "One.\nTwo." }),
        )
        .await;
    assert_eq!(edited.model_output, "Edited docs/guide.md (+1 −0).");
    let diff = edited.result.diff.unwrap();
    assert!(diff.contains(" One.") && diff.contains("+Two."), "{diff}");
    assert_eq!(bench.read("docs/guide.md"), "# Guide\n\nOne.\nTwo.\n");

    bench.write("twice.txt", "same\nsame\n");
    let message = bench
        .err(
            "edit_file",
            json!({ "path": "twice.txt", "old_string": "same", "new_string": "other" }),
        )
        .await;
    assert!(message.contains("matches 2 places"), "{message}");
    assert!(
        bench
            .err(
                "edit_file",
                json!({ "path": "twice.txt", "old_string": "absent", "new_string": "x" })
            )
            .await
            .contains("was not found")
    );
    assert!(
        bench
            .err(
                "edit_file",
                json!({ "path": "twice.txt", "old_string": "same", "new_string": "same" })
            )
            .await
            .contains("nothing to change")
    );
    let all = bench.ok("edit_file", json!({ "path": "twice.txt", "old_string": "same", "new_string": "other", "replace_all": true })).await;
    assert!(all.contains("2 places were changed"), "{all}");
    assert_eq!(bench.read("twice.txt"), "other\nother\n");

    // Windows line endings survive an edit made with `\n`.
    bench.write("win.txt", "one\r\ntwo\r\nthree\r\n");
    bench
        .ok(
            "edit_file",
            json!({ "path": "win.txt", "old_string": "one\ntwo", "new_string": "1\n2" }),
        )
        .await;
    assert_eq!(bench.read("win.txt"), "1\r\n2\r\nthree\r\n");

    // An open document is edited as the editor has it.
    bench
        .host
        .documents
        .lock()
        .insert(bench.dir.path().join("twice.txt"), "draft\n".into());
    bench
        .ok(
            "edit_file",
            json!({ "path": "twice.txt", "old_string": "draft", "new_string": "final" }),
        )
        .await;
    assert_eq!(bench.read("twice.txt"), "final\n");

    let same = bench
        .ok(
            "write_file",
            json!({ "path": "win.txt", "content": "1\r\n2\r\nthree\r\n" }),
        )
        .await;
    assert!(same.contains("nothing changed"), "{same}");

    assert_eq!(
        bench
            .ok(
                "move_file",
                json!({ "from": "win.txt", "to": "moved/unix.txt" })
            )
            .await,
        "Moved win.txt to moved/unix.txt."
    );
    assert!(
        bench
            .err("move_file", json!({ "from": "win.txt", "to": "x.txt" }))
            .await
            .contains("does not exist")
    );
    assert!(
        bench
            .err(
                "move_file",
                json!({ "from": "twice.txt", "to": "moved/unix.txt" })
            )
            .await
            .contains("already exists")
    );
    assert_eq!(
        bench
            .ok("delete_file", json!({ "path": "moved/unix.txt" }))
            .await,
        "Deleted moved/unix.txt."
    );
    assert!(
        bench
            .err("delete_file", json!({ "path": "moved" }))
            .await
            .contains("is a directory")
    );
    assert!(
        bench
            .err("delete_file", json!({ "path": "." }))
            .await
            .contains("cannot be deleted")
    );
    assert!(
        bench
            .err("delete_file", json!({ "path": "gone.txt" }))
            .await
            .contains("does not exist")
    );
}

#[cfg(unix)]
#[tokio::test]
async fn commands_run_in_the_shell_with_their_output_and_exit_code() {
    use std::time::Duration;

    let bench = Bench::new();
    bench.write("sub/file.txt", "x");
    let out = bench
        .ok(
            "run_command",
            json!({ "command": "echo out; echo err >&2; ls", "cwd": "sub" }),
        )
        .await;
    assert!(
        out.contains("out\n") && out.contains("err\n") && out.contains("file.txt\n"),
        "{out}"
    );
    assert!(out.ends_with("Exit code: 0"), "{out}");
    let failed = bench
        .err(
            "run_command",
            json!({ "command": "printf 'no newline'; exit 3" }),
        )
        .await;
    assert_eq!(failed, "no newline\nExit code: 3");
    // Input is closed: a command that reads gets end of file at once.
    assert!(
        bench
            .ok("run_command", json!({ "command": "cat; echo done" }))
            .await
            .starts_with("done\n")
    );

    let started = std::time::Instant::now();
    let slow = bench
        .err(
            "run_command",
            json!({ "command": "echo first; sleep 30", "timeout_seconds": 1 }),
        )
        .await;
    assert!(
        slow.starts_with("first\n") && slow.contains("did not finish within 1 seconds"),
        "{slow}"
    );
    assert!(started.elapsed() < Duration::from_secs(10));

    let cancel = bench.context.cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(300)).await;
        cancel.cancel();
    });
    let started = std::time::Instant::now();
    let stopped = bench
        .err("run_command", json!({ "command": "sleep 30 & sleep 30" }))
        .await;
    assert!(stopped.contains("the user cancelled"), "{stopped}");
    assert!(started.elapsed() < Duration::from_secs(10));

    assert!(
        bench
            .err("run_command", json!({ "command": "  " }))
            .await
            .contains("empty")
    );
    assert!(
        bench
            .err("run_command", json!({ "command": "ls", "cwd": "../.." }))
            .await
            .contains("outside the workspace")
    );
}

#[tokio::test]
async fn bad_calls_are_explained_to_the_model() {
    let bench = Bench::new();
    let unknown = bench.err("make_coffee", json!({})).await;
    assert!(
        unknown.contains("no tool called `make_coffee`") && unknown.contains("read_file"),
        "{unknown}"
    );
    let broken = run(&bench.context, "read_file", "{\"path\": ").await;
    assert!(!broken.result.ok);
    assert!(
        broken.model_output.contains("not valid JSON")
            && broken.model_output.contains("\"required\":[\"path\"]"),
        "{}",
        broken.model_output
    );
    assert!(
        run(&bench.context, "read_file", "[1]")
            .await
            .model_output
            .contains("JSON object")
    );
    assert!(
        bench
            .err("read_file", json!({}))
            .await
            .contains("`path` is missing")
    );
    assert!(
        bench
            .err("read_file", json!({ "path": 7 }))
            .await
            .contains("must be a string")
    );
    assert!(
        bench
            .err("read_file", json!({ "path": "a", "limit": "many" }))
            .await
            .contains("whole number")
    );
    assert!(
        bench
            .err(
                "edit_file",
                json!({ "path": "a", "old_string": "x", "new_string": "y", "replace_all": "maybe" })
            )
            .await
            .contains("true or false")
    );
    // No arguments at all is fine for tools that need none.
    assert!(run(&bench.context, "browser_snapshot", "").await.result.ok);
    assert!(
        run(&bench.context, "list_directory", "null")
            .await
            .result
            .ok
    );

    // Without a folder the file tools say so.
    let homeless = context(FakeHost::without_root(), bench.user.path());
    let message = run(&homeless, "read_file", "{\"path\":\"a\"}")
        .await
        .model_output;
    assert!(message.contains("No folder is open"), "{message}");
}

#[tokio::test]
async fn the_browser_and_the_diagnostics_go_through_the_host() {
    let bench = Bench::new();
    assert_eq!(
        bench
            .ok(
                "browser_navigate",
                json!({ "url": " http://localhost:3000 " })
            )
            .await,
        "ok"
    );
    bench
        .ok(
            "browser_type",
            json!({ "target": "e3", "text": "hello", "submit": true }),
        )
        .await;
    bench.ok("browser_click", json!({ "target": "#go" })).await;
    bench
        .ok("browser_press_key", json!({ "key": "Enter" }))
        .await;
    bench
        .ok("browser_evaluate", json!({ "script": "1 + 1" }))
        .await;
    bench.ok("browser_wait", json!({ "ms": 5 })).await;
    for tool in [
        "browser_snapshot",
        "browser_console",
        "browser_back",
        "browser_forward",
        "browser_reload",
    ] {
        bench.ok(tool, json!({})).await;
    }
    let actions = bench.host.browser.lock().clone();
    assert_eq!(
        actions[0],
        BrowserAction::Navigate {
            url: "http://localhost:3000".into()
        }
    );
    assert_eq!(
        actions[1],
        BrowserAction::Type {
            target: "e3".into(),
            text: "hello".into(),
            submit: true
        }
    );
    assert_eq!(actions[5], BrowserAction::Wait { ms: 5 });
    assert_eq!(actions.len(), 11);
    *bench.host.browser_reply.lock() = None;
    assert!(
        bench
            .err("browser_snapshot", json!({}))
            .await
            .contains("not open")
    );

    assert_eq!(bench.ok("diagnostics", json!({})).await, "No problems.");
    let report = bench.ok("diagnostics", json!({ "path": "src/a.rs" })).await;
    assert!(report.contains("unused variable"));
    assert_eq!(
        bench.host.diagnostics.lock()[1],
        Some(bench.dir.path().join("src/a.rs"))
    );
}

#[test]
fn tools_are_declared_for_strict_servers_and_classified_for_consent() {
    let specs = specs(&Snapshot::default(), true, true);
    assert_eq!(specs.len(), infos().len());
    for spec in &specs {
        assert_eq!(spec.parameters["type"], "object", "{}", spec.name);
        assert_eq!(
            spec.parameters["additionalProperties"], false,
            "{}",
            spec.name
        );
        assert!(spec.parameters["properties"].is_object(), "{}", spec.name);
        for required in spec.parameters["required"].as_array().unwrap() {
            assert!(
                spec.parameters["properties"]
                    .get(required.as_str().unwrap())
                    .is_some()
            );
        }
        assert!(
            spec.name
                .chars()
                .all(|c| c.is_ascii_lowercase() || c == '_')
        );
    }
    let asks = |name: &str, policy| find(name).unwrap().class.needs_approval(policy);
    for policy in [
        ApprovalPolicy::Ask,
        ApprovalPolicy::AutoEdit,
        ApprovalPolicy::Auto,
    ] {
        for read in [
            "read_file",
            "list_directory",
            "find_files",
            "search",
            "diagnostics",
            "browser_snapshot",
            "browser_console",
        ] {
            assert!(!asks(read, policy), "{read}");
        }
    }
    for tool in ["write_file", "edit_file", "delete_file", "move_file"] {
        assert!(asks(tool, ApprovalPolicy::Ask));
        assert!(!asks(tool, ApprovalPolicy::AutoEdit));
        assert!(!asks(tool, ApprovalPolicy::Auto));
    }
    for tool in [
        "run_command",
        "fetch_url",
        "browser_navigate",
        "browser_click",
        "browser_evaluate",
    ] {
        assert!(asks(tool, ApprovalPolicy::Ask));
        assert!(asks(tool, ApprovalPolicy::AutoEdit));
        assert!(!asks(tool, ApprovalPolicy::Auto));
    }
    assert!(
        infos()
            .iter()
            .find(|info| info.name == "edit_file")
            .unwrap()
            .mutating
    );
    assert!(
        !infos()
            .iter()
            .find(|info| info.name == "search")
            .unwrap()
            .mutating
    );
}

#[test]
fn calls_are_summarised_in_a_line() {
    let root = Path::new("/work/app");
    let line = |name: &str, args: Value| summarize(name, &args.to_string(), Some(root));
    assert_eq!(
        line("read_file", json!({ "path": "src/main.rs" })),
        "Read src/main.rs"
    );
    assert_eq!(
        line(
            "read_file",
            json!({ "path": "/work/app/src/main.rs", "offset": 10, "limit": 20 })
        ),
        "Read src/main.rs (lines 10–29)"
    );
    assert_eq!(line("list_directory", json!({})), "List the workspace");
    assert_eq!(
        line("search", json!({ "pattern": "TODO", "path": "src" })),
        "Search for “TODO” in src"
    );
    assert_eq!(line("edit_file", json!({ "path": "a.rs" })), "Edit a.rs");
    assert_eq!(
        line("move_file", json!({ "from": "a.rs", "to": "b.rs" })),
        "Move a.rs to b.rs"
    );
    assert_eq!(
        line("run_command", json!({ "command": "cargo test\n--all" })),
        "Run cargo test"
    );
    assert_eq!(
        line(
            "browser_navigate",
            json!({ "url": "http://localhost:3000" })
        ),
        "Open http://localhost:3000 in the browser"
    );
    assert_eq!(summarize("run_command", "not json", None), "Run ");
    assert_eq!(line("mystery", json!({})), "Call mystery");
}

#[tokio::test]
async fn skills_are_loaded_by_name_and_give_up_their_files() {
    let bench = Bench::new();
    let none = bench.err("skill", json!({ "name": "deploy" })).await;
    assert!(none.contains("no skills are installed"), "{none}");

    bench.write(
        ".quark/skills/deploy/SKILL.md",
        "---\nname: deploy\ndescription: Ship it.\n---\n\nRun scripts/ship.sh.\n",
    );
    bench.write(".quark/skills/deploy/scripts/ship.sh", "echo shipped\n");
    // The user's own skills are found next to the folder's.
    std::fs::create_dir_all(bench.user.path().join("skills/tidy")).unwrap();
    std::fs::write(
        bench.user.path().join("skills/tidy/SKILL.md"),
        "---\nname: tidy\ndescription: Tidy up.\n---\nSort the imports.\n",
    )
    .unwrap();

    let loaded = bench.ok("skill", json!({ "name": "deploy" })).await;
    assert!(
        loaded.starts_with("# Skill: deploy\n\nRun scripts/ship.sh."),
        "{loaded}"
    );
    assert!(loaded.contains("scripts/ship.sh."));
    assert!(
        bench
            .ok("skill", json!({ "name": "$tidy" }))
            .await
            .contains("Sort the imports.")
    );
    assert_eq!(
        bench
            .ok(
                "skill",
                json!({ "name": "deploy", "file": "scripts/ship.sh" })
            )
            .await,
        "echo shipped\n"
    );
    let unknown = bench.err("skill", json!({ "name": "nope" })).await;
    assert!(
        unknown.contains("The skills are: deploy, tidy."),
        "{unknown}"
    );
    let outside = bench
        .err(
            "skill",
            json!({ "name": "deploy", "file": "../../../etc/hostname" }),
        )
        .await;
    assert!(!outside.is_empty());

    // Loading a skill only reads; it is offered only when there are skills.
    assert_eq!(find("skill").unwrap().class, Class::Read);
    let named = |with_skills| -> Vec<String> {
        specs(&Snapshot::default(), with_skills, false)
            .into_iter()
            .map(|spec| spec.name)
            .collect()
    };
    assert!(named(true).contains(&"skill".to_owned()));
    assert!(!named(false).contains(&"skill".to_owned()));
    assert_eq!(
        summarize("skill", r#"{"name":"deploy"}"#, None),
        "Load the skill deploy"
    );
    assert_eq!(
        summarize(
            "skill",
            r#"{"name":"deploy","file":"scripts/ship.sh"}"#,
            None
        ),
        "Read scripts/ship.sh of the skill deploy"
    );
}

#[tokio::test]
async fn mcp_servers_are_connected_listed_and_removed_through_tools() {
    let bench = Bench::new();
    let http = crate::testing::MockServer::start().await;
    crate::testing::play_mcp(&http, "/mcp", false);

    let empty = bench.ok("mcp_servers", json!({})).await;
    assert!(
        empty.starts_with("No MCP servers are configured."),
        "{empty}"
    );
    assert!(
        empty.contains(
            &bench
                .user
                .path()
                .join("mcp.json")
                .to_string_lossy()
                .into_owned()
        )
    );
    assert!(empty.contains(".quark/mcp.json") || empty.contains(".quark\\mcp.json"));

    // Connecting waits for the server and says what it offers.
    let added = bench
        .ok(
            "mcp_add_server",
            json!({ "name": "fake", "config": { "type": "http", "url": http.url("/mcp") } }),
        )
        .await;
    assert!(added.contains("It is connected."), "{added}");
    assert!(added.contains("mcp__fake__echo, mcp__fake__lookup, mcp__fake__fail"));
    let listed = bench.ok("mcp_servers", json!({})).await;
    assert!(listed.contains("- fake [user] connected: "), "{listed}");
    assert!(listed.contains("Tools: mcp__fake__echo"));

    // Its tools are called like any other, and they count as acting.
    let servers = bench.context.mcp.snapshot();
    assert_eq!(class_of("mcp__fake__lookup", &servers), Some(Class::Act));
    assert_eq!(class_of("mcp__fake__nope", &servers), None);
    assert_eq!(class_of("read_file", &servers), Some(Class::Read));
    assert_eq!(
        bench.ok("mcp__fake__echo", json!({ "text": "hi" })).await,
        "echo: hi"
    );
    assert_eq!(bench.err("mcp__fake__fail", json!({})).await, "It broke.");
    assert!(
        specs(&servers, false, false)
            .iter()
            .any(|spec| spec.name == "mcp__fake__echo" && spec.description == "Say it back.")
    );
    assert_eq!(
        summarize("mcp__fake__echo", r#"{"text":"hi"}"#, None),
        "Call echo on fake"
    );

    // One that cannot start is reported with its reason, and stays in the
    // file to be corrected; a definition that makes no sense is not written.
    let closed = crate::testing::closed_port_url().await;
    let failed = bench
        .err(
            "mcp_add_server",
            json!({ "name": "down", "config": format!("{{\"url\": \"{closed}/mcp\"}}"), "scope": "workspace" }),
        )
        .await;
    assert!(failed.contains("It did not start"), "{failed}");
    assert!(failed.contains("could not be reached"));
    assert!(bench.read(".quark/mcp.json").contains("\"down\""));
    let refused = bench
        .err(
            "mcp_add_server",
            json!({ "name": "bad", "config": { "type": "sse", "url": "http://x/sse" } }),
        )
        .await;
    assert!(refused.contains("older SSE transport"), "{refused}");
    assert!(
        bench
            .err(
                "mcp_add_server",
                json!({ "name": "x", "config": {"command": "y"}, "scope": "everywhere" })
            )
            .await
            .contains("\"user\" or \"workspace\"")
    );
    assert!(
        bench
            .err("mcp_add_server", json!({ "name": "x" }))
            .await
            .contains("`config` is missing")
    );

    // Removing finds the server by name, wherever it is defined.
    assert!(
        bench
            .ok("mcp_remove_server", json!({ "name": "down" }))
            .await
            .contains("removed")
    );
    assert!(!bench.read(".quark/mcp.json").contains("\"down\""));
    bench
        .ok(
            "mcp_remove_server",
            json!({ "name": "fake", "scope": "user" }),
        )
        .await;
    assert!(
        bench
            .err("mcp_remove_server", json!({ "name": "fake" }))
            .await
            .contains("no MCP server")
    );
    assert!(bench.context.mcp.snapshot().tools.is_empty());

    // Connecting and removing are asked about unless the user never wants
    // to be asked; looking is free.
    assert_eq!(find("mcp_servers").unwrap().class, Class::Read);
    for tool in ["mcp_add_server", "mcp_remove_server"] {
        let class = find(tool).unwrap().class;
        assert!(class.needs_approval(ApprovalPolicy::Ask));
        assert!(class.needs_approval(ApprovalPolicy::AutoEdit));
        assert!(!class.needs_approval(ApprovalPolicy::Auto));
    }
    bench.context.mcp.shutdown().await;
}

#[tokio::test]
async fn the_list_of_subtasks_is_a_checklist_and_says_what_is_wrong_with_it() {
    let bench = Bench::new();
    let outcome = bench
        .call(
            "update_tasks",
            json!({ "tasks": [
                { "title": "  Read the parser ", "status": "completed" },
                { "title": "Fix the token\nand more", "status": "in_progress" },
                { "title": "", "status": "pending" },
                { "title": "Run the tests" }
            ] }),
        )
        .await;
    assert!(outcome.result.ok);
    assert_eq!(
        outcome.result.output,
        "[x] Read the parser\n[~] Fix the token\n[ ] Run the tests"
    );
    assert_eq!(outcome.model_output, "Recorded: 1 of 3 done.");
    let wrong = bench
        .call(
            "update_tasks",
            json!({ "tasks": [{ "title": "A", "status": "blocked" }] }),
        )
        .await;
    assert!(!wrong.result.ok);
    assert!(
        wrong.model_output.contains("\"blocked\" is not a status"),
        "{}",
        wrong.model_output
    );
    let empty = bench.call("update_tasks", json!({})).await;
    assert!(
        empty.model_output.contains("takes the whole list"),
        "{}",
        empty.model_output
    );
    assert_eq!(
        summarize(
            "update_tasks",
            r#"{"tasks":[{"title":"A","status":"done"},{"title":"B","status":"pending"}]}"#,
            None
        ),
        "Tasks: 1 of 2 done"
    );
    assert_eq!(
        summarize(
            "subagent",
            r#"{"description":"Map the modules","prompt":"…"}"#,
            None
        ),
        "Subagent: Map the modules"
    );
    // The schema says what a list is made of.
    let specs = specs(&Snapshot::default(), false, false);
    let tasks = specs
        .iter()
        .find(|tool| tool.name == "update_tasks")
        .unwrap();
    assert_eq!(
        tasks.parameters["properties"]["tasks"]["items"]["properties"]["status"]["enum"],
        json!(["pending", "in_progress", "done"])
    );
    // A subagent has the tools for work, not those for running the show.
    let sub: Vec<String> = subagent_specs(&Snapshot::default(), true)
        .into_iter()
        .map(|tool| tool.name)
        .collect();
    assert!(sub.contains(&"edit_file".to_owned()) && sub.contains(&"skill".to_owned()));
    for own in ["ask_user", "update_tasks", "subagent", "finish_goal"] {
        assert!(!sub.contains(&own.to_owned()), "{own}");
        assert!(!subagent_may(own));
    }
    assert!(subagent_may("run_command"));
}

#[tokio::test]
async fn a_directorys_own_instructions_come_with_the_first_file_touched_there() {
    let bench = Bench::new();
    let root = bench.dir.path();
    std::fs::create_dir_all(root.join("web/app")).unwrap();
    std::fs::write(root.join("AGENTS.md"), "Root rules.").unwrap();
    std::fs::write(root.join("web/AGENTS.md"), "Web rules.").unwrap();
    std::fs::write(root.join("web/app/AGENTS.md"), "App rules.").unwrap();
    std::fs::write(root.join("web/index.html"), "<p></p>\n").unwrap();
    std::fs::write(root.join("web/app/main.ts"), "export {};\n").unwrap();
    std::fs::write(root.join("README.md"), "Read me.\n").unwrap();
    // At the root nothing is added: its file is part of every request.
    let outcome = bench
        .call("read_file", json!({ "path": "README.md" }))
        .await;
    assert!(!outcome.model_output.contains("Note from the IDE"));
    // Below `web/`, that directory's file comes along, for the model only…
    let outcome = bench
        .call("read_file", json!({ "path": "web/index.html" }))
        .await;
    assert!(
        outcome.model_output.ends_with("Web rules."),
        "{}",
        outcome.model_output
    );
    assert!(
        outcome
            .model_output
            .contains("files under `web/` have instructions of their own, in web/AGENTS.md")
    );
    assert!(!outcome.result.output.contains("Web rules."));
    // …once: the model has it now.
    let again = bench
        .call(
            "edit_file",
            json!({ "path": "web/index.html", "old_string": "<p></p>", "new_string": "<p>x</p>" }),
        )
        .await;
    assert!(again.result.ok && !again.model_output.contains("Web rules."));
    // The closest file counts, also for a file that is only being written.
    let outcome = bench
        .call(
            "write_file",
            json!({ "path": "web/app/new.ts", "content": "1" }),
        )
        .await;
    assert!(
        outcome.model_output.ends_with("App rules."),
        "{}",
        outcome.model_output
    );
    // Reading the instructions themselves is being told.
    let bench = Bench::new();
    let root = bench.dir.path();
    std::fs::create_dir_all(root.join("api")).unwrap();
    std::fs::write(root.join("api/AGENTS.md"), "Api rules.").unwrap();
    std::fs::write(root.join("api/routes.rs"), "fn x() {}\n").unwrap();
    let outcome = bench
        .call("read_file", json!({ "path": "api/AGENTS.md" }))
        .await;
    assert!(!outcome.model_output.contains("Note from the IDE"));
    let outcome = bench
        .call("read_file", json!({ "path": "api/routes.rs" }))
        .await;
    assert!(!outcome.model_output.contains("Note from the IDE"));
}
