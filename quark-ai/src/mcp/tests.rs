// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! MCP servers end to end, against servers played by the test suite: over
//! HTTP by [`MockServer`], and as a program by a small Python script.

use std::{path::Path, sync::Arc, time::Duration};

use quark_protocol::ai::{McpScope, McpServer, McpServerInput, McpState, McpTransport};
use serde_json::{Map, Value, json};
use tokio_util::sync::CancellationToken;

use super::*;
use crate::testing::{Events, FakeHost, MockServer, play_mcp};

const WAIT: Duration = Duration::from_secs(30);

struct Bench {
    mcp: Mcp,
    events: Arc<Events>,
    workspace: tempfile::TempDir,
    user: tempfile::TempDir,
}

impl Bench {
    fn new() -> Bench {
        let workspace = tempfile::tempdir().unwrap();
        let user = tempfile::tempdir().unwrap();
        let events = Arc::new(Events::default());
        let mcp = Mcp::new(
            McpPaths {
                user_file: user.path().join("mcp.json"),
                trust_file: user.path().join("data").join("mcp-trust.json"),
            },
            events.clone(),
            FakeHost::with_root(workspace.path()),
            tokio::runtime::Handle::current(),
            HttpClients::new(&Default::default()),
            Arc::new(|name: &str| (name == "TOKEN").then(|| "s3cret".to_owned())),
        );
        Bench {
            mcp,
            events,
            workspace,
            user,
        }
    }

    fn root(&self) -> &Path {
        self.workspace.path()
    }

    fn save(&self, name: &str, scope: McpScope, config: Value) {
        self.mcp
            .save(&McpServerInput {
                name: name.into(),
                scope,
                config,
            })
            .unwrap();
    }

    /// The server once it has started or failed.
    async fn settled(&self, name: &str) -> McpServer {
        let server = self
            .mcp
            .wait_for(name, WAIT)
            .await
            .expect("the server is configured");
        assert_ne!(server.state, McpState::Starting, "{name} never settled");
        server
    }

    async fn call(&self, exposed: &str, arguments: Value) -> ToolOutcome {
        let Value::Object(arguments) = arguments else {
            panic!("arguments are an object");
        };
        self.mcp
            .call(exposed, arguments, &CancellationToken::new())
            .await
    }
}

fn tool_names(server: &McpServer) -> Vec<&str> {
    server
        .tools
        .iter()
        .map(|tool| tool.exposed.as_str())
        .collect()
}

#[test]
fn tools_get_names_a_model_can_call() {
    assert_eq!(
        exposed_name("github", "create_issue"),
        "mcp__github__create_issue"
    );
    // What a provider would refuse is replaced, and the server's part cannot
    // be mistaken for the separator.
    assert_eq!(
        exposed_name("my server", "files/read.v2"),
        "mcp__my_server__files_read_v2"
    );
    assert_eq!(exposed_name("a__b", "c__d"), "mcp__a_b__c__d");
    assert_eq!(split_exposed("mcp__a_b__c__d"), Some(("a_b", "c__d")));
    assert_eq!(split_exposed("read_file"), None);
    // Long names are cut to what providers accept and stay distinct.
    let long_a = exposed_name("server", &"a".repeat(80));
    let long_b = exposed_name("server", &format!("{}b", "a".repeat(80)));
    assert_eq!(long_a.len(), MAX_TOOL_NAME);
    assert_eq!(long_b.len(), MAX_TOOL_NAME);
    assert_ne!(long_a, long_b);
}

#[tokio::test]
async fn a_server_over_http_is_connected_listed_and_called() {
    let http = MockServer::start().await;
    let calls = play_mcp(&http, "/mcp", false);
    let bench = Bench::new();
    bench.save(
        "fake",
        McpScope::User,
        json!({
            "type": "http",
            "url": http.url("/mcp"),
            "headers": { "Authorization": "Bearer ${TOKEN}" },
        }),
    );
    let server = bench.settled("fake").await;
    assert_eq!(server.state, McpState::Ready, "{:?}", server.message);
    assert_eq!(server.transport, McpTransport::Http);
    assert_eq!(server.scope, McpScope::User);
    assert_eq!(
        server.file,
        bench.user.path().join("mcp.json").to_string_lossy()
    );
    assert_eq!(server.summary, http.url("/mcp"));
    assert_eq!(server.implementation.as_deref(), Some("fake 1.2.3"));
    assert_eq!(
        tool_names(&server),
        ["mcp__fake__echo", "mcp__fake__lookup", "mcp__fake__fail"]
    );
    assert!(server.tools[1].read_only && !server.tools[0].read_only);
    assert_eq!(server.tools[1].description, "Look something up");
    // What is in the file is what the user wrote, variable and all.
    assert_eq!(server.config["headers"]["Authorization"], "Bearer ${TOKEN}");
    assert!(
        !bench
            .events
            .named(quark_protocol::events::AI_MCP_CHANGED)
            .is_empty(),
        "changes are announced"
    );

    // The older handshake was used, after the newer one was turned down,
    // and the header went along with its variable filled in.
    let methods: Vec<String> = http
        .requests_to("/mcp")
        .iter()
        .filter(|request| request.method == "POST")
        .map(|request| {
            request.json()["method"]
                .as_str()
                .unwrap_or_default()
                .to_owned()
        })
        .collect();
    assert_eq!(
        methods[..4],
        [
            "server/discover",
            "initialize",
            "notifications/initialized",
            "tools/list"
        ]
    );
    assert!(
        http.requests_to("/mcp")
            .iter()
            .all(|request| request.header("authorization") == Some("Bearer s3cret"))
    );

    // What the model is told, and what calling brings.
    let snapshot = bench.mcp.snapshot();
    assert_eq!(snapshot.tools.len(), 3);
    let echo = snapshot.find("mcp__fake__echo").unwrap();
    assert_eq!(echo.description, "Say it back.");
    assert_eq!(echo.schema["required"], json!(["text"]));
    assert!(echo.schema.get("$schema").is_none());
    assert_eq!(
        snapshot.find("mcp__fake__lookup").unwrap().schema,
        json!({ "type": "object", "properties": {} })
    );
    assert_eq!(
        snapshot.instructions,
        [("fake".to_owned(), "Ask the fake nicely.".to_owned())]
    );
    let said = bench
        .call("mcp__fake__echo", json!({ "text": "hello" }))
        .await;
    assert!(said.result.ok);
    assert_eq!(said.model_output, "echo: hello");
    let received = calls.lock()[0].clone();
    assert_eq!(received["name"], "echo");
    assert_eq!(received["arguments"], json!({ "text": "hello" }));
    let found = bench.call("mcp__fake__lookup", json!({})).await;
    assert_eq!(found.model_output, "{\n  \"found\": 3\n}");
    let broke = bench.call("mcp__fake__fail", json!({})).await;
    assert!(!broke.result.ok);
    assert_eq!(broke.model_output, "It broke.");
    let nothing = bench.call("mcp__fake__gone", json!({})).await;
    assert!(!nothing.result.ok && nothing.model_output.contains("mcp_servers"));

    // Switched off, it stops lending its tools; switched on, it is back.
    bench
        .mcp
        .set_enabled("fake", McpScope::User, false)
        .unwrap();
    let off = bench.mcp.server("fake").unwrap();
    assert_eq!(off.state, McpState::Disabled);
    assert!(!off.enabled && off.tools.is_empty());
    assert!(bench.mcp.snapshot().tools.is_empty());
    assert_eq!(bench.mcp.overview().servers[0].config["disabled"], true);
    bench.mcp.set_enabled("fake", McpScope::User, true).unwrap();
    assert_eq!(bench.settled("fake").await.state, McpState::Ready);
    assert!(
        bench.mcp.overview().servers[0]
            .config
            .get("disabled")
            .is_none()
    );

    // Removed, it is gone from the file and from the list.
    bench.mcp.remove("fake", McpScope::User).unwrap();
    assert!(bench.mcp.overview().servers.is_empty());
    assert!(bench.mcp.snapshot().tools.is_empty());
    assert!(bench.mcp.remove("fake", McpScope::User).is_err());
    bench.mcp.shutdown().await;
}

#[tokio::test]
async fn a_server_of_the_current_protocol_is_asked_what_it_can_do() {
    let http = MockServer::start().await;
    play_mcp(&http, "/current", true);
    let bench = Bench::new();
    bench.save(
        "now",
        McpScope::User,
        json!({ "url": http.url("/current") }),
    );
    let server = bench.settled("now").await;
    assert_eq!(server.state, McpState::Ready, "{:?}", server.message);
    assert_eq!(tool_names(&server).len(), 3);
    let methods: Vec<String> = http
        .requests_to("/current")
        .iter()
        .filter(|request| request.method == "POST")
        .map(|request| {
            request.json()["method"]
                .as_str()
                .unwrap_or_default()
                .to_owned()
        })
        .collect();
    assert!(
        !methods.iter().any(|method| method == "initialize"),
        "no handshake is needed: {methods:?}"
    );
    assert_eq!(
        bench.mcp.snapshot().instructions[0].1,
        "Ask the fake nicely."
    );
    let said = bench.call("mcp__now__echo", json!({ "text": "hi" })).await;
    assert_eq!(said.model_output, "echo: hi");
    bench.mcp.shutdown().await;
}

#[tokio::test]
async fn servers_a_folder_defines_wait_for_the_user() {
    let http = MockServer::start().await;
    play_mcp(&http, "/mcp", false);
    let bench = Bench::new();
    // The folder arrives with two definitions the user has never seen.
    std::fs::write(
        bench.root().join(".mcp.json"),
        json!({ "mcpServers": {
            "shared": { "type": "http", "url": http.url("/mcp") },
            "both": { "type": "http", "url": http.url("/project") },
        } })
        .to_string(),
    )
    .unwrap();
    std::fs::create_dir_all(bench.root().join(".quark")).unwrap();
    std::fs::write(
        bench.root().join(".quark/mcp.json"),
        json!({ "mcpServers": { "both": { "type": "http", "url": http.url("/mcp") } } })
            .to_string(),
    )
    .unwrap();
    bench.mcp.refresh(true);
    let overview = bench.mcp.overview();
    assert_eq!(overview.problems, Vec::<String>::new());
    assert_eq!(
        overview.workspace_file.as_deref(),
        Some(
            bench
                .root()
                .join(".quark")
                .join("mcp.json")
                .to_string_lossy()
                .as_ref()
        )
    );
    let state_of = |name: &str, scope: McpScope| {
        bench
            .mcp
            .overview()
            .servers
            .into_iter()
            .find(|server| server.name == name && server.scope == scope)
            .unwrap()
    };
    assert_eq!(
        state_of("shared", McpScope::Project).state,
        McpState::NeedsApproval
    );
    assert_eq!(
        state_of("both", McpScope::Workspace).state,
        McpState::NeedsApproval
    );
    // Of two with one name, the one nearer the project is used.
    assert!(state_of("both", McpScope::Project).shadowed);
    assert!(!state_of("both", McpScope::Workspace).shadowed);
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(
        http.requests().is_empty(),
        "nothing was started or contacted"
    );
    assert!(bench.mcp.snapshot().tools.is_empty());

    // Agreed to, it starts; the other one still waits.
    bench.mcp.trust("shared").unwrap();
    assert_eq!(bench.settled("shared").await.state, McpState::Ready);
    assert_eq!(
        state_of("both", McpScope::Workspace).state,
        McpState::NeedsApproval
    );

    // The agreement is to this definition: a changed one waits again...
    std::fs::write(
        bench.root().join(".mcp.json"),
        json!({ "mcpServers": { "shared": { "type": "http", "url": http.url("/elsewhere") } } })
            .to_string(),
    )
    .unwrap();
    bench.mcp.refresh(true);
    assert_eq!(
        state_of("shared", McpScope::Project).state,
        McpState::NeedsApproval
    );
    assert!(
        bench.mcp.snapshot().tools.is_empty(),
        "and the old one was stopped"
    );
    // ...while switching it off and on changes nothing about it.
    bench.mcp.trust("shared").unwrap();
    bench
        .mcp
        .set_enabled("shared", McpScope::Project, false)
        .unwrap();
    assert_eq!(
        state_of("shared", McpScope::Project).state,
        McpState::Disabled
    );
    bench
        .mcp
        .set_enabled("shared", McpScope::Project, true)
        .unwrap();
    assert_ne!(
        state_of("shared", McpScope::Project).state,
        McpState::NeedsApproval
    );

    // What Quark writes into the folder itself is agreed to by writing it.
    bench.save(
        "mine",
        McpScope::Workspace,
        json!({ "url": http.url("/mcp") }),
    );
    assert_eq!(bench.settled("mine").await.state, McpState::Ready);
    let written: Value = serde_json::from_str(
        &std::fs::read_to_string(bench.root().join(".quark/mcp.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(written["mcpServers"]["mine"]["url"], http.url("/mcp"));
    assert!(
        written["mcpServers"]["both"].is_object(),
        "the rest of the file stays"
    );
    bench.mcp.shutdown().await;
}

#[tokio::test]
async fn definitions_that_cannot_work_are_reported_not_started() {
    let bench = Bench::new();
    std::fs::write(
        bench.user.path().join("mcp.json"),
        json!({ "mcpServers": {
            "no-token": { "type": "http", "url": "https://example.invalid/mcp", "headers": { "X-Key": "${NOT_SET}" } },
            "old": { "type": "sse", "url": "https://example.invalid/sse" },
            "shapeless": "npx some-server",
            "nowhere": { "command": "quark-test-no-such-program" },
        } })
        .to_string(),
    )
    .unwrap();
    let mut messages = std::collections::HashMap::new();
    for name in ["no-token", "old", "shapeless", "nowhere"] {
        let server = bench.settled(name).await;
        assert_eq!(server.state, McpState::Failed, "{name}");
        messages.insert(name, server.message.unwrap());
    }
    assert!(messages["no-token"].contains("NOT_SET is not set"));
    assert!(messages["old"].contains("older SSE transport"));
    assert!(messages["shapeless"].contains("described by an object"));
    let nowhere = &messages["nowhere"];
    assert!(
        nowhere.contains("`quark-test-no-such-program` was not found"),
        "{nowhere}"
    );
    assert_eq!(
        bench.mcp.server("old").unwrap().transport,
        McpTransport::Sse
    );
    assert!(bench.mcp.snapshot().tools.is_empty());

    // A file that is not JSON is a problem of its own; what Quark is asked
    // to write is checked before it is written.
    std::fs::write(bench.user.path().join("mcp.json"), "{ nope").unwrap();
    let overview = bench.mcp.overview();
    assert!(overview.servers.is_empty());
    assert!(
        overview.problems[0].contains("is not valid JSON"),
        "{:?}",
        overview.problems
    );
    let refused = bench
        .mcp
        .save(&McpServerInput {
            name: "bad name".into(),
            scope: McpScope::User,
            config: json!({ "command": "x" }),
        })
        .unwrap_err();
    assert!(
        refused.message.contains("letters, digits"),
        "{}",
        refused.message
    );
    assert_eq!(
        std::fs::read_to_string(bench.user.path().join("mcp.json")).unwrap(),
        "{ nope"
    );
    bench.mcp.shutdown().await;
}

#[tokio::test]
async fn a_server_that_cannot_be_reached_fails_with_a_reason() {
    let bench = Bench::new();
    let closed = crate::testing::closed_port_url().await;
    bench.save(
        "down",
        McpScope::User,
        json!({ "url": format!("{closed}/mcp") }),
    );
    let server = bench.settled("down").await;
    assert_eq!(server.state, McpState::Failed);
    let message = server.message.unwrap();
    assert!(message.contains("could not be reached"), "{message}");

    // A server that wants a sign-in says so in words that help.
    let http = MockServer::start().await;
    http.always(
        "/locked",
        crate::testing::Reply::text(401, "sign in").header("www-authenticate", "Bearer"),
    );
    bench.save(
        "locked",
        McpScope::User,
        json!({ "url": http.url("/locked") }),
    );
    let locked = bench.settled("locked").await;
    assert_eq!(locked.state, McpState::Failed);
    let message = locked.message.unwrap();
    assert!(message.contains("wants you to sign in"), "{message}");
    bench.mcp.shutdown().await;
}

/// An MCP server of the 2025-06-18 protocol in a few lines of Python: enough
/// to see that programs are started where and how the definition says.
const PYTHON_SERVER: &str = r#"
import json, os, sys

def send(message):
    sys.stdout.write(json.dumps(message) + "\n")
    sys.stdout.flush()

sys.stderr.write("fake server starting\n")
sys.stderr.flush()
if os.environ.get("FAKE_FAIL"):
    sys.stderr.write("error: FAKE_KEY is not set\n")
    sys.exit(3)
for line in sys.stdin:
    if not line.strip():
        continue
    message = json.loads(line)
    ident, method = message.get("id"), message.get("method")
    if ident is None:
        continue
    if method == "initialize":
        result = {"protocolVersion": "2025-06-18", "capabilities": {"tools": {}},
                  "serverInfo": {"name": "fake-program", "version": "0.1"}}
    elif method == "tools/list":
        result = {"tools": [{"name": "where", "description": "Say where the server runs.",
                             "inputSchema": {"type": "object", "properties": {}}}]}
    elif method == "tools/call":
        text = "|".join([os.getcwd(), os.environ.get("FAKE_KEY", ""), os.environ.get("QUARK_WORKSPACE", ""), sys.argv[1]])
        result = {"content": [{"type": "text", "text": text}]}
    else:
        send({"jsonrpc": "2.0", "id": ident, "error": {"code": -32601, "message": "Method not found"}})
        continue
    send({"jsonrpc": "2.0", "id": ident, "result": result})
marker = os.environ.get("FAKE_MARKER")
if marker:
    open(marker, "w").write("left in order")
"#;

/// The Python to run the fake program with, when there is one.
fn python() -> Option<String> {
    let found = ["python3", "python"]
        .into_iter()
        .find(|name| quark_proc::exists(name))
        .map(str::to_owned);
    if found.is_none() {
        eprintln!("skipped: Python is not installed, so no MCP server can be started as a program");
    }
    found
}

#[tokio::test]
async fn a_program_is_started_in_the_folder_and_stopped_in_order() {
    let Some(python) = python() else {
        return;
    };
    let bench = Bench::new();
    let script = bench.user.path().join("server.py");
    std::fs::write(&script, PYTHON_SERVER).unwrap();
    let marker = bench.user.path().join("marker");
    let root = bench.root().canonicalize().unwrap();
    bench.save(
        "program",
        McpScope::User,
        json!({
            "command": python,
            "args": [script.to_string_lossy(), "${QUARK_WORKSPACE}"],
            "env": { "FAKE_KEY": "${TOKEN}", "FAKE_MARKER": marker.to_string_lossy() },
        }),
    );
    let server = bench.settled("program").await;
    assert_eq!(
        server.state,
        McpState::Ready,
        "{:?}\n{}",
        server.message,
        server.log
    );
    assert_eq!(server.transport, McpTransport::Stdio);
    assert_eq!(server.implementation.as_deref(), Some("fake-program 0.1"));
    assert_eq!(tool_names(&server), ["mcp__program__where"]);
    assert!(
        server.log.contains("fake server starting"),
        "{}",
        server.log
    );
    assert!(server.summary.starts_with(&python) && server.summary.ends_with("${QUARK_WORKSPACE}"));

    // It runs in the open folder, with its variables and the folder's name.
    let said = bench.call("mcp__program__where", json!({})).await;
    assert!(said.result.ok, "{}", said.model_output);
    let parts: Vec<&str> = said.model_output.split('|').collect();
    assert_eq!(Path::new(parts[0]).canonicalize().unwrap(), root);
    assert_eq!(parts[1], "s3cret");
    assert_eq!(Path::new(parts[2]), bench.root());
    assert_eq!(Path::new(parts[3]), bench.root());

    // Restarted, it is a new program that works the same.
    bench.mcp.restart("program").unwrap();
    assert_eq!(bench.settled("program").await.state, McpState::Ready);
    assert!(bench.call("mcp__program__where", json!({})).await.result.ok);

    // Stopping closes its input and lets it leave by itself.
    let _ = std::fs::remove_file(&marker);
    bench.mcp.shutdown().await;
    assert_eq!(std::fs::read_to_string(&marker).unwrap(), "left in order");
}

#[tokio::test]
async fn a_program_that_gives_up_shows_what_it_wrote() {
    let Some(python) = python() else {
        return;
    };
    let bench = Bench::new();
    let script = bench.user.path().join("server.py");
    std::fs::write(&script, PYTHON_SERVER).unwrap();
    bench.save(
        "program",
        McpScope::User,
        json!({ "command": python, "args": [script.to_string_lossy(), "x"], "env": { "FAKE_FAIL": "1" } }),
    );
    let server = bench.settled("program").await;
    assert_eq!(server.state, McpState::Failed);
    let message = server.message.unwrap();
    assert!(
        message.contains("stopped before it had introduced itself"),
        "{message}"
    );
    assert!(
        server.log.contains("error: FAKE_KEY is not set"),
        "{}",
        server.log
    );
    assert!(bench.mcp.snapshot().tools.is_empty());

    // Saving a definition that works is how it is tried again.
    bench.save(
        "program",
        McpScope::User,
        json!({ "command": python, "args": [script.to_string_lossy(), "x"] }),
    );
    assert_eq!(bench.settled("program").await.state, McpState::Ready);
    let arguments: Map<String, Value> = Map::new();
    let said = bench
        .mcp
        .call("mcp__program__where", arguments, &CancellationToken::new())
        .await;
    assert!(said.result.ok);
    bench.mcp.shutdown().await;
}
