// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! The service against scripted language servers wired up with in-memory
//! pipes, and against the real rust-analyzer when it is installed.

use std::{
    collections::{HashMap, HashSet},
    future::Future,
    path::{Path, PathBuf},
    pin::Pin,
    sync::Arc,
    time::Duration,
};

use parking_lot::Mutex;
use quark_protocol::{
    Language, Pos, Range, Result,
    events::{self, EventSink},
    lang::{CompletionItem, CompletionList, DocChange, DocOpen, FileDiagnostics, ServerState},
    settings::LangSettings,
};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncWriteExt, DuplexStream},
    runtime::Handle,
    sync::{Notify, mpsc},
    task::JoinHandle,
};

use super::{LangService, features::merge_completions};
use crate::{
    diff::apply_edits,
    lsp::framing::{FrameReader, frame},
    platform::{LaunchCommand, Launched, Platform, ServerProcess},
    uri,
};

const LONG: Duration = Duration::from_secs(20);

/// Records the events the service emits.
#[derive(Default)]
struct Recorder {
    events: Mutex<Vec<(String, Value)>>,
    arrived: Notify,
}

impl EventSink for Recorder {
    fn emit(&self, event: &str, payload: Value) {
        self.events.lock().push((event.to_owned(), payload));
        self.arrived.notify_waiters();
    }
}

impl Recorder {
    /// The first recorded `event` whose payload satisfies `wanted`.
    async fn wait_for(&self, event: &str, wanted: impl Fn(&Value) -> bool) -> Value {
        let found = tokio::time::timeout(LONG, async {
            loop {
                let arrived = self.arrived.notified();
                tokio::pin!(arrived);
                arrived.as_mut().enable();
                let hit = self
                    .events
                    .lock()
                    .iter()
                    .find(|(name, payload)| name == event && wanted(payload))
                    .map(|(_, payload)| payload.clone());
                if let Some(hit) = hit {
                    return hit;
                }
                arrived.await;
            }
        })
        .await;
        found
            .unwrap_or_else(|_| panic!("no `{event}` event matched; got {:#?}", self.events.lock()))
    }

    async fn status(&self, id: &str, state: ServerState) -> Value {
        let state = serde_json::to_value(state).unwrap();
        self.wait_for(events::LANG_STATUS, |status| {
            status["id"] == id && status["state"] == state
        })
        .await
    }
}

enum Outgoing {
    Message(Value),
    Crash,
}

/// A scripted language server: it answers requests from a table and
/// records everything it is sent.
#[derive(Clone)]
struct Script {
    capabilities: Arc<Mutex<Value>>,
    /// Answers by method; other requests are answered with `null`.
    answers: Arc<Mutex<HashMap<String, Value>>>,
    /// Requests of these methods are never answered.
    silent: Arc<Mutex<HashSet<String>>>,
    /// Messages sent to the client just before a method is answered.
    before: Arc<Mutex<HashMap<String, Vec<Value>>>>,
    received: Arc<Mutex<Vec<Value>>>,
    arrived: Arc<Notify>,
    outbox: Arc<Mutex<Option<mpsc::UnboundedSender<Outgoing>>>>,
    launches: Arc<Mutex<Vec<LaunchCommand>>>,
}

impl Script {
    fn new(capabilities: Value) -> Script {
        Script {
            capabilities: Arc::new(Mutex::new(capabilities)),
            answers: Arc::default(),
            silent: Arc::default(),
            before: Arc::default(),
            received: Arc::default(),
            arrived: Arc::default(),
            outbox: Arc::default(),
            launches: Arc::default(),
        }
    }

    fn answer(&self, method: &str, result: Value) {
        self.answers.lock().insert(method.to_owned(), result);
    }

    /// Send a message to the client.
    fn send(&self, message: Value) {
        let outbox = self.outbox.lock();
        outbox
            .as_ref()
            .expect("the server is running")
            .send(Outgoing::Message(message))
            .ok();
    }

    fn notify(&self, method: &str, params: Value) {
        self.send(json!({ "jsonrpc": "2.0", "method": method, "params": params }));
    }

    fn crash(&self) {
        if let Some(outbox) = self.outbox.lock().as_ref() {
            outbox.send(Outgoing::Crash).ok();
        }
    }

    /// The `nth` (from 0) received message that satisfies `wanted`.
    async fn nth(&self, nth: usize, wanted: impl Fn(&Value) -> bool) -> Value {
        let found = tokio::time::timeout(LONG, async {
            loop {
                let arrived = self.arrived.notified();
                tokio::pin!(arrived);
                arrived.as_mut().enable();
                let hit = self
                    .received
                    .lock()
                    .iter()
                    .filter(|message| wanted(message))
                    .nth(nth)
                    .cloned();
                if let Some(hit) = hit {
                    return hit;
                }
                arrived.await;
            }
        })
        .await;
        found.unwrap_or_else(|_| {
            panic!(
                "the server never got it; it got {:#?}",
                self.received.lock()
            )
        })
    }

    async fn method(&self, method: &str) -> Value {
        self.nth(0, |message| message["method"] == method).await
    }

    fn count(&self, method: &str) -> usize {
        self.received
            .lock()
            .iter()
            .filter(|message| message["method"] == method)
            .count()
    }

    async fn run(
        self,
        mut frames: FrameReader<DuplexStream>,
        mut writer: DuplexStream,
        mut outbox: mpsc::UnboundedReceiver<Outgoing>,
    ) {
        async fn write(writer: &mut DuplexStream, message: &Value) {
            let _ = writer
                .write_all(&frame(&serde_json::to_vec(message).unwrap()))
                .await;
        }
        loop {
            tokio::select! {
                body = frames.read() => {
                    let Ok(Some(body)) = body else {
                        return;
                    };
                    let message: Value = serde_json::from_slice(&body).unwrap();
                    self.received.lock().push(message.clone());
                    self.arrived.notify_waiters();
                    let method = message["method"].as_str().map(str::to_owned);
                    match (method.as_deref(), message.get("id")) {
                        (Some("initialize"), Some(id)) => {
                            let capabilities = self.capabilities.lock().clone();
                            let result = json!({ "capabilities": capabilities });
                            write(&mut writer, &json!({ "jsonrpc": "2.0", "id": id, "result": result })).await;
                        }
                        (Some("exit"), None) => return,
                        (Some(method), Some(id)) => {
                            if self.silent.lock().contains(method) {
                                continue;
                            }
                            let before = self.before.lock().get(method).cloned().unwrap_or_default();
                            for message in before {
                                write(&mut writer, &message).await;
                            }
                            let result = self.answers.lock().get(method).cloned().unwrap_or(Value::Null);
                            write(&mut writer, &json!({ "jsonrpc": "2.0", "id": id, "result": result })).await;
                        }
                        _ => {}
                    }
                }
                out = outbox.recv() => match out {
                    Some(Outgoing::Message(message)) => write(&mut writer, &message).await,
                    Some(Outgoing::Crash) | None => return,
                },
            }
        }
    }
}

/// A machine on which the listed programs exist and run `script`.
struct FakePlatform {
    programs: Vec<&'static str>,
    script: Script,
}

struct FakeProcess {
    task: Option<JoinHandle<()>>,
}

impl ServerProcess for FakeProcess {
    fn id(&self) -> Option<u32> {
        None
    }

    fn wait(&mut self) -> Pin<Box<dyn Future<Output = String> + Send + '_>> {
        Box::pin(async move {
            if let Some(task) = self.task.as_mut() {
                let _ = task.await;
                self.task = None;
            }
            "exit status: 0".to_owned()
        })
    }

    fn kill(&mut self) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
        Box::pin(async move {
            if let Some(task) = self.task.take() {
                task.abort();
                let _ = task.await;
            }
        })
    }
}

impl Platform for FakePlatform {
    fn find(&self, program: &str, _extra_dirs: &[PathBuf]) -> Option<PathBuf> {
        self.programs
            .contains(&program)
            .then(|| PathBuf::from(format!("/fake/bin/{program}")))
    }

    fn is_rustup_proxy(&self, _path: &Path) -> bool {
        false
    }

    fn rustup_which(&self, _tool: &str, _cwd: Option<&Path>) -> Option<PathBuf> {
        None
    }

    fn launch(&self, command: &LaunchCommand) -> Result<Launched> {
        self.script.launches.lock().push(command.clone());
        let (client_writer, server_reader) = tokio::io::duplex(1 << 20);
        let (server_writer, client_reader) = tokio::io::duplex(1 << 20);
        let (outbox, outgoing) = mpsc::unbounded_channel();
        *self.script.outbox.lock() = Some(outbox);
        let task = tokio::spawn(self.script.clone().run(
            FrameReader::new(server_reader),
            server_writer,
            outgoing,
        ));
        Ok(Launched {
            stdin: Box::new(client_writer),
            stdout: Box::new(client_reader),
            stderr: None,
            process: Box::new(FakeProcess { task: Some(task) }),
        })
    }
}

struct Bench {
    service: Arc<LangService>,
    events: Arc<Recorder>,
    script: Script,
    dir: tempfile::TempDir,
}

impl Bench {
    /// A workspace in which `programs` are installed, all run by a server
    /// with `capabilities`.
    async fn new(programs: &[&'static str], capabilities: Value) -> Bench {
        let script = Script::new(capabilities);
        let events = Arc::new(Recorder::default());
        let service = LangService::with_platform(
            events.clone(),
            Handle::current(),
            Arc::new(FakePlatform {
                programs: programs.to_vec(),
                script: script.clone(),
            }),
            Duration::from_millis(20),
        );
        let dir = tempfile::tempdir().unwrap();
        service
            .set_workspace(Some(dir.path().to_path_buf()), LangSettings::default())
            .await;
        Bench {
            service,
            events,
            script,
            dir,
        }
    }

    fn path(&self, name: &str) -> String {
        self.dir.path().join(name).to_string_lossy().into_owned()
    }

    fn uri(&self, name: &str) -> String {
        uri::path_to_uri(&self.path(name)).unwrap()
    }

    async fn open(&self, name: &str, language: Language, text: &str) -> String {
        let path = self.path(name);
        self.service
            .did_open(DocOpen {
                path: path.clone(),
                language,
                version: 1,
                text: text.to_owned(),
            })
            .await
            .unwrap();
        path
    }
}

fn range(sl: u32, sc: u32, el: u32, ec: u32) -> Range {
    Range::new(Pos::new(sl, sc), Pos::new(el, ec))
}

fn rust_caps() -> Value {
    json!({
        "textDocumentSync": { "openClose": true, "change": 2, "save": { "includeText": false } },
        "hoverProvider": true,
        "completionProvider": { "resolveProvider": true, "triggerCharacters": [":", "."] },
        "definitionProvider": true,
        "renameProvider": { "prepareProvider": true },
        "documentFormattingProvider": true,
        "codeActionProvider": { "resolveProvider": true },
        "executeCommandProvider": { "commands": ["fake.fix"] },
    })
}

#[tokio::test]
async fn a_server_starts_with_the_first_document_and_follows_its_edits() {
    let bench = Bench::new(&["rust-analyzer"], rust_caps()).await;
    // Nothing runs until a Rust file is open.
    assert!(bench.script.launches.lock().is_empty());
    let rows = bench.service.servers();
    let rust = rows.iter().find(|row| row.id == "rust-analyzer").unwrap();
    assert_eq!(rust.state, ServerState::Stopped);
    assert_eq!(rust.command.as_deref(), Some("/fake/bin/rust-analyzer"));
    let python = rows.iter().find(|row| row.id == "python-lsp").unwrap();
    assert_eq!(python.state, ServerState::Missing);
    assert!(python.message.as_deref().unwrap().contains("install"));
    assert!(
        rows.iter()
            .any(|row| row.native && row.languages.contains(&Language::Python))
    );

    let path = bench
        .open(
            "main.rs",
            Language::Rust,
            "fn main() {\r\n    let s = \"😀\";\r\n}\r\n",
        )
        .await;
    let initialize = bench.script.method("initialize").await;
    assert_eq!(initialize["params"]["rootUri"], bench.uri(""));
    assert_eq!(initialize["params"]["clientInfo"]["name"], "Quark");
    bench.script.method("initialized").await;
    let opened = bench.script.method("textDocument/didOpen").await;
    assert_eq!(
        opened["params"]["textDocument"]["uri"],
        bench.uri("main.rs")
    );
    assert_eq!(opened["params"]["textDocument"]["languageId"], "rust");
    // Line endings are normalised in the mirror, and so for the server.
    assert_eq!(
        opened["params"]["textDocument"]["text"],
        "fn main() {\n    let s = \"😀\";\n}\n"
    );
    bench
        .events
        .status("rust-analyzer", ServerState::Ready)
        .await;

    // Two edits in one change; the second refers to the text the first
    // left. The emoji is one char for Quark and two UTF-16 units for the
    // server.
    bench
        .service
        .did_change(
            &path,
            2,
            vec![
                DocChange {
                    range: range(1, 14, 1, 14),
                    text: "!".into(),
                },
                DocChange {
                    range: range(1, 16, 1, 17),
                    text: ";\n    drop(s);".into(),
                },
            ],
        )
        .await
        .unwrap();
    let changed = bench.script.method("textDocument/didChange").await;
    assert_eq!(changed["params"]["textDocument"]["version"], 2);
    assert_eq!(
        changed["params"]["contentChanges"],
        json!([
            { "range": { "start": { "line": 1, "character": 15 }, "end": { "line": 1, "character": 15 } }, "text": "!" },
            { "range": { "start": { "line": 1, "character": 17 }, "end": { "line": 1, "character": 18 } }, "text": ";\n    drop(s);" },
        ])
    );
    assert_eq!(
        bench.service.document_text(&path).unwrap(),
        "fn main() {\n    let s = \"😀!\";\n    drop(s);\n}\n"
    );

    // Saving with different content heals the mirror and the server.
    bench
        .service
        .did_save(&path, Some("fn main() {}\n".into()))
        .await
        .unwrap();
    let healed = bench
        .script
        .nth(1, |m| m["method"] == "textDocument/didChange")
        .await;
    assert_eq!(
        healed["params"]["contentChanges"][0]["text"],
        "fn main() {}\n"
    );
    bench.script.method("textDocument/didSave").await;
    assert_eq!(
        bench.service.document_text(&path).unwrap(),
        "fn main() {}\n"
    );

    bench.service.did_close(&path).await.unwrap();
    bench.script.method("textDocument/didClose").await;
    assert!(bench.service.document_text(&path).is_none());
    assert!(
        bench
            .service
            .did_change(&path, 3, Vec::new())
            .await
            .is_err()
    );
}

#[tokio::test]
async fn servers_that_want_whole_documents_get_them() {
    let bench = Bench::new(&["rust-analyzer"], json!({ "textDocumentSync": 1 })).await;
    let path = bench.open("lib.rs", Language::Rust, "fn a() {}\n").await;
    bench
        .events
        .status("rust-analyzer", ServerState::Ready)
        .await;
    bench
        .service
        .did_change(
            &path,
            2,
            vec![DocChange {
                range: range(0, 3, 0, 4),
                text: "b".into(),
            }],
        )
        .await
        .unwrap();
    let changed = bench.script.method("textDocument/didChange").await;
    assert_eq!(
        changed["params"]["contentChanges"],
        json!([{ "text": "fn b() {}\n" }])
    );
    // The numeric form of the capability implies save notifications,
    // without the text.
    bench.service.did_save(&path, None).await.unwrap();
    let saved = bench.script.method("textDocument/didSave").await;
    assert!(saved["params"].get("text").is_none());
    bench.service.did_close(&path).await.unwrap();
    bench.script.method("textDocument/didClose").await;
    assert_eq!(bench.script.count("textDocument/didSave"), 1);
}

#[tokio::test]
async fn published_diagnostics_become_events_in_char_columns() {
    let bench = Bench::new(&["rust-analyzer"], rust_caps()).await;
    let path = bench
        .open("main.rs", Language::Rust, "let s = \"😀\" + 1;\n")
        .await;
    bench
        .events
        .status("rust-analyzer", ServerState::Ready)
        .await;
    bench.script.notify(
        "textDocument/publishDiagnostics",
        json!({
            "uri": bench.uri("main.rs"),
            "version": 1,
            "diagnostics": [{
                "range": { "start": { "line": 0, "character": 14 }, "end": { "line": 0, "character": 99 } },
                "severity": 1,
                "code": "E0369",
                "source": "rustc",
                "message": "cannot add `{integer}` to `&str`",
            }],
        }),
    );
    let event = bench
        .events
        .wait_for(events::LANG_DIAGNOSTICS, |file| {
            file["producer"] == "rust-analyzer"
        })
        .await;
    let file: FileDiagnostics = serde_json::from_value(event).unwrap();
    assert_eq!(file.path, path);
    assert_eq!(file.version, Some(1));
    // Column 14 in UTF-16 is char 13; the end is clamped to the line.
    assert_eq!(file.diagnostics[0].range, range(0, 13, 0, 16));
    assert_eq!(file.diagnostics[0].code.as_deref(), Some("E0369"));
    assert_eq!(bench.service.diagnostics(Some(&path)), vec![file.clone()]);
    assert_eq!(bench.service.diagnostics(None), vec![file]);

    // Diagnostics for a version the editor has moved past are dropped.
    bench
        .service
        .did_change(
            &path,
            2,
            vec![DocChange {
                range: range(0, 0, 0, 0),
                text: "// x\n".into(),
            }],
        )
        .await
        .unwrap();
    bench.script.notify(
        "textDocument/publishDiagnostics",
        json!({ "uri": bench.uri("main.rs"), "version": 1, "diagnostics": [] }),
    );
    bench.script.notify(
        "textDocument/publishDiagnostics",
        json!({ "uri": bench.uri("main.rs"), "version": 2, "diagnostics": [] }),
    );
    bench
        .events
        .wait_for(events::LANG_DIAGNOSTICS, |file| {
            file["producer"] == "rust-analyzer" && file["version"] == 2
        })
        .await;
    assert!(bench.service.diagnostics(None).is_empty());
}

#[tokio::test]
async fn compiler_findings_follow_the_edits_made_since_the_save() {
    let bench = Bench::new(&["rust-analyzer"], rust_caps()).await;
    let path = bench
        .open(
            "main.rs",
            Language::Rust,
            "fn main() {\n    let total: u32 = \"three\";\n    oops\n}\n",
        )
        .await;
    bench
        .events
        .status("rust-analyzer", ServerState::Ready)
        .await;
    // The compiler looked at the saved file; the server reports what it
    // found at the same places for as long as nothing is saved again,
    // together with what it sees itself in the text as it is now.
    let publish = |version: i32, own_line: u32| {
        bench.script.notify(
            "textDocument/publishDiagnostics",
            json!({
                "uri": bench.uri("main.rs"),
                "version": version,
                "diagnostics": [
                    {
                        "range": { "start": { "line": 1, "character": 21 }, "end": { "line": 1, "character": 28 } },
                        "severity": 1,
                        "code": "E0308",
                        "source": "rustc",
                        "message": "mismatched types",
                    },
                    {
                        "range": { "start": { "line": own_line, "character": 4 }, "end": { "line": own_line, "character": 8 } },
                        "severity": 1,
                        "source": "rust-analyzer",
                        "message": "expected SEMICOLON",
                    },
                ],
            }),
        );
    };
    let latest = |version: i32| {
        let events = &bench.events;
        async move {
            let event = events
                .wait_for(events::LANG_DIAGNOSTICS, |file| {
                    file["producer"] == "rust-analyzer" && file["version"] == version
                })
                .await;
            serde_json::from_value::<FileDiagnostics>(event).unwrap()
        }
    };
    publish(1, 2);
    let file = latest(1).await;
    assert_eq!(file.diagnostics[0].range, range(1, 21, 1, 28));

    // Two lines go in above and a word before the string on its line.
    let edit = |version: i32, at: Range, text: &str| {
        bench.service.did_change(
            &path,
            version,
            vec![DocChange {
                range: at,
                text: text.into(),
            }],
        )
    };
    edit(2, range(0, 0, 0, 0), "// one\n// two\n")
        .await
        .unwrap();
    edit(3, range(3, 4, 3, 4), "pub ").await.unwrap();
    publish(3, 4);
    let file = latest(3).await;
    // The compiler's finding is where its text went; the server's own was
    // reported for the current text and is taken as it is.
    assert_eq!(file.diagnostics[0].range, range(3, 25, 3, 32));
    assert_eq!(file.diagnostics[1].range, range(4, 4, 4, 8));
    assert_eq!(bench.service.diagnostics(Some(&path)), vec![file]);

    // Typing inside the string changes its extent; deleting the line
    // takes the finding with it.
    edit(4, range(3, 27, 3, 27), "xx").await.unwrap();
    publish(4, 4);
    assert_eq!(latest(4).await.diagnostics[0].range, range(3, 25, 3, 34));
    edit(5, range(3, 0, 4, 0), "").await.unwrap();
    publish(5, 3);
    let file = latest(5).await;
    assert_eq!(file.diagnostics.len(), 1);
    assert_eq!(file.diagnostics[0].source, "rust-analyzer");

    // After a save the document is the file again, and what the compiler
    // then reports is taken as it comes.
    bench.service.did_save(&path, None).await.unwrap();
    bench.script.notify(
        "textDocument/publishDiagnostics",
        json!({
            "uri": bench.uri("main.rs"),
            "version": 5,
            "diagnostics": [{
                "range": { "start": { "line": 3, "character": 4 }, "end": { "line": 3, "character": 8 } },
                "severity": 1,
                "code": "E0425",
                "source": "rustc",
                "message": "cannot find value `oops` in this scope",
            }],
        }),
    );
    for _ in 0..300 {
        let stored = bench.service.diagnostics(Some(&path));
        if let Some(found) = stored
            .first()
            .and_then(|file| file.diagnostics.first())
            .filter(|found| found.source == "rustc")
        {
            assert_eq!(found.range, range(3, 4, 3, 8));
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    panic!("the findings after the save never arrived");
}

#[tokio::test]
async fn answers_are_converted_and_superseded_requests_cancelled() {
    let bench = Bench::new(&["rust-analyzer"], rust_caps()).await;
    let path = bench
        .open(
            "main.rs",
            Language::Rust,
            "fn main() { helper(); }\nfn helper() {}\n",
        )
        .await;
    bench
        .events
        .status("rust-analyzer", ServerState::Ready)
        .await;

    bench.script.answer(
        "textDocument/hover",
        json!({ "contents": { "kind": "markdown", "value": "```rust\nfn helper()\n```" } }),
    );
    let hover = bench
        .service
        .hover(&path, Pos::new(0, 13))
        .await
        .unwrap()
        .unwrap();
    assert!(hover.contents.contains("fn helper()"));
    let asked = bench.script.method("textDocument/hover").await;
    assert_eq!(
        asked["params"]["position"],
        json!({ "line": 0, "character": 13 })
    );

    bench.script.answer(
        "textDocument/definition",
        json!([{
            "targetUri": bench.uri("main.rs"),
            "targetRange": { "start": { "line": 1, "character": 0 }, "end": { "line": 1, "character": 14 } },
            "targetSelectionRange": { "start": { "line": 1, "character": 3 }, "end": { "line": 1, "character": 9 } },
        }]),
    );
    let found = bench
        .service
        .definition(&path, Pos::new(0, 13))
        .await
        .unwrap();
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].path, path);
    assert_eq!(found[0].range, range(1, 3, 1, 9));
    // What the server cannot do is not asked of it.
    assert!(
        bench
            .service
            .references(&path, Pos::new(0, 13))
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(bench.script.count("textDocument/references"), 0);

    // Completion items keep their raw form on the service's side for
    // `completionItem/resolve`.
    bench.script.answer(
        "textDocument/completion",
        json!({ "isIncomplete": true, "items": [
            { "label": "helper", "kind": 3, "data": { "n": 7 } },
            { "label": "main", "kind": 3 },
        ] }),
    );
    bench.script.answer(
        "completionItem/resolve",
        json!({ "label": "helper", "kind": 3, "documentation": "Helps.", "data": { "n": 7 } }),
    );
    let list = bench
        .service
        .completions(&path, Pos::new(0, 12), Some(":".into()))
        .await
        .unwrap();
    assert!(list.incomplete);
    assert_eq!(list.items.len(), 2);
    let asked = bench.script.method("textDocument/completion").await;
    assert_eq!(
        asked["params"]["context"],
        json!({ "triggerKind": 2, "triggerCharacter": ":" })
    );
    let resolved = bench
        .service
        .resolve_completion(list.items[0].clone())
        .await
        .unwrap();
    assert_eq!(resolved.documentation.as_deref(), Some("Helps."));
    let asked = bench.script.method("completionItem/resolve").await;
    assert_eq!(asked["params"]["data"], json!({ "n": 7 }));

    // A newer hover for the same document ends the one before it.
    bench
        .script
        .silent
        .lock()
        .insert("textDocument/hover".into());
    let service = bench.service.clone();
    let first_path = path.clone();
    let first = tokio::spawn(async move { service.hover(&first_path, Pos::new(0, 1)).await });
    bench
        .script
        .nth(1, |m| m["method"] == "textDocument/hover")
        .await;
    let service = bench.service.clone();
    let second_path = path.clone();
    let second = tokio::spawn(async move { service.hover(&second_path, Pos::new(0, 2)).await });
    assert_eq!(first.await.unwrap().unwrap(), None);
    let cancelled = bench.script.method("$/cancelRequest").await;
    let first_request = bench
        .script
        .nth(1, |m| m["method"] == "textDocument/hover")
        .await;
    assert_eq!(cancelled["params"]["id"], first_request["id"]);
    second.abort();
}

#[tokio::test]
async fn what_the_server_asks_is_answered() {
    let bench = Bench::new(&["rust-analyzer"], rust_caps()).await;
    let path = bench
        .open("main.rs", Language::Rust, "fn main() {}\n")
        .await;
    bench
        .events
        .status("rust-analyzer", ServerState::Ready)
        .await;
    let response = |id: i64| {
        let script = bench.script.clone();
        async move {
            script
                .nth(0, |m| m["id"] == id && m.get("method").is_none())
                .await
        }
    };

    bench.script.send(json!({
        "jsonrpc": "2.0", "id": 100, "method": "workspace/configuration",
        "params": { "items": [{ "section": "rust-analyzer.check.command" }, { "section": "nothing.here" }] },
    }));
    assert_eq!(response(100).await["result"], json!(["check", null]));

    bench.script.send(json!({
        "jsonrpc": "2.0", "id": 101, "method": "window/workDoneProgress/create",
        "params": { "token": "index" },
    }));
    assert_eq!(response(101).await["result"], Value::Null);
    bench.script.notify(
        "$/progress",
        json!({ "token": "index", "value": { "kind": "begin", "title": "Indexing", "message": "3/10", "percentage": 30 } }),
    );
    let busy = bench
        .events
        .status("rust-analyzer", ServerState::Busy)
        .await;
    assert_eq!(busy["message"], "Indexing: 3/10");
    assert_eq!(busy["progress"], 30.0);
    bench.script.notify(
        "$/progress",
        json!({ "token": "index", "value": { "kind": "end" } }),
    );
    bench
        .events
        .wait_for(events::LANG_STATUS, |s| {
            s["state"] == "ready" && s["progress"].is_null() && s["message"].is_null()
        })
        .await;

    bench.script.send(json!({
        "jsonrpc": "2.0", "id": 102, "method": "workspace/applyEdit",
        "params": { "label": "Tidy", "edit": { "changes": { bench.uri("main.rs"): [
            { "range": { "start": { "line": 0, "character": 3 }, "end": { "line": 0, "character": 7 } }, "newText": "start" },
        ] } } },
    }));
    assert_eq!(response(102).await["result"], json!({ "applied": true }));
    let applied = bench
        .events
        .wait_for(events::LANG_APPLY_EDIT, |_| true)
        .await;
    assert_eq!(applied["label"], "Tidy");
    assert_eq!(applied["edit"]["files"][0]["path"], path);
    assert_eq!(applied["edit"]["files"][0]["edits"][0]["text"], "start");

    bench
        .script
        .send(json!({ "jsonrpc": "2.0", "id": 103, "method": "made/up", "params": {} }));
    assert_eq!(response(103).await["error"]["code"], -32601);

    // File events reach the server only for what it watches.
    bench.script.send(json!({
        "jsonrpc": "2.0", "id": 104, "method": "client/registerCapability",
        "params": { "registrations": [{
            "id": "w", "method": "workspace/didChangeWatchedFiles",
            "registerOptions": { "watchers": [{ "globPattern": "**/Cargo.toml" }] },
        }] },
    }));
    response(104).await;
    std::fs::write(bench.dir.path().join("Cargo.toml"), "[package]\n").unwrap();
    bench
        .service
        .files_changed(vec![bench.path("Cargo.toml"), bench.path("notes.txt")])
        .await;
    let watched = bench.script.method("workspace/didChangeWatchedFiles").await;
    assert_eq!(
        watched["params"]["changes"],
        json!([{ "uri": bench.uri("Cargo.toml"), "type": 1 }])
    );
}

#[tokio::test]
async fn code_actions_are_run_through_their_tokens() {
    let bench = Bench::new(&["rust-analyzer"], rust_caps()).await;
    let path = bench
        .open("main.rs", Language::Rust, "fn main() {}\n")
        .await;
    bench
        .events
        .status("rust-analyzer", ServerState::Ready)
        .await;
    let edit = |text: &str| {
        json!({ "changes": { bench.uri("main.rs"): [
            { "range": { "start": { "line": 0, "character": 0 }, "end": { "line": 0, "character": 0 } }, "newText": text },
        ] } })
    };
    bench.script.answer(
        "textDocument/codeAction",
        json!([
            { "title": "Add attribute", "kind": "quickfix", "isPreferred": true, "data": 1 },
            { "title": "Run fixer", "command": "fake.fix", "arguments": [1] },
            { "title": "Client only", "command": "editor.only" },
            { "title": "Not now", "kind": "refactor", "disabled": { "reason": "no" }, "data": 2 },
        ]),
    );
    bench.script.answer(
        "codeAction/resolve",
        json!({ "title": "Add attribute", "kind": "quickfix", "edit": edit("#[inline]\n") }),
    );
    bench.script.before.lock().insert(
        "workspace/executeCommand".into(),
        vec![json!({
            "jsonrpc": "2.0", "id": 500, "method": "workspace/applyEdit",
            "params": { "edit": edit("// fixed\n") },
        })],
    );
    let actions = bench
        .service
        .code_actions(&path, range(0, 0, 0, 2))
        .await
        .unwrap();
    let titles: Vec<&str> = actions.iter().map(|action| action.title.as_str()).collect();
    assert_eq!(titles, ["Add attribute", "Run fixer"]);
    assert!(actions[0].preferred);

    let resolved = bench
        .service
        .run_code_action(actions[0].token.as_deref().unwrap())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(resolved.files[0].path, path);
    assert_eq!(resolved.files[0].edits[0].text, "#[inline]\n");

    // The edit a command causes comes back to the caller, not as an event.
    let executed = bench
        .service
        .run_code_action(actions[1].token.as_deref().unwrap())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(executed.files[0].edits[0].text, "// fixed\n");
    assert!(
        !bench
            .events
            .events
            .lock()
            .iter()
            .any(|(name, _)| name == events::LANG_APPLY_EDIT)
    );
    assert!(bench.service.run_code_action("999999").await.is_err());
}

#[tokio::test]
async fn a_crashed_server_is_restarted_and_hears_about_the_documents_again() {
    let bench = Bench::new(&["rust-analyzer"], rust_caps()).await;
    bench
        .open("main.rs", Language::Rust, "fn main() {}\n")
        .await;
    bench
        .events
        .status("rust-analyzer", ServerState::Ready)
        .await;
    bench.script.notify(
        "textDocument/publishDiagnostics",
        json!({ "uri": bench.uri("main.rs"), "diagnostics": [{
            "range": { "start": { "line": 0, "character": 0 }, "end": { "line": 0, "character": 2 } },
            "message": "something",
        }] }),
    );
    bench
        .events
        .wait_for(events::LANG_DIAGNOSTICS, |file| {
            file["diagnostics"].as_array().is_some_and(|d| d.len() == 1)
        })
        .await;

    bench.script.crash();
    let failed = bench
        .events
        .status("rust-analyzer", ServerState::Failed)
        .await;
    assert!(
        failed["message"]
            .as_str()
            .unwrap()
            .contains("stopped unexpectedly")
    );
    // Its diagnostics go with it.
    bench
        .events
        .wait_for(events::LANG_DIAGNOSTICS, |file| {
            file["diagnostics"].as_array().is_some_and(Vec::is_empty)
        })
        .await;
    assert!(bench.service.diagnostics(None).is_empty());

    bench.script.nth(1, |m| m["method"] == "initialize").await;
    let reopened = bench
        .script
        .nth(1, |m| m["method"] == "textDocument/didOpen")
        .await;
    assert_eq!(reopened["params"]["textDocument"]["text"], "fn main() {}\n");
    assert_eq!(bench.script.launches.lock().len(), 2);
}

#[tokio::test]
async fn shutting_down_is_polite() {
    let bench = Bench::new(&["rust-analyzer"], rust_caps()).await;
    bench
        .open("main.rs", Language::Rust, "fn main() {}\n")
        .await;
    bench
        .events
        .status("rust-analyzer", ServerState::Ready)
        .await;
    bench.service.shutdown().await;
    let received = bench.script.received.lock().clone();
    let methods: Vec<&str> = received
        .iter()
        .filter_map(|m| m["method"].as_str())
        .collect();
    assert_eq!(&methods[methods.len() - 2..], ["shutdown", "exit"]);
    let rows = bench.service.servers();
    let rust = rows.iter().find(|row| row.id == "rust-analyzer").unwrap();
    assert_eq!(rust.state, ServerState::Stopped);
    // Stopped on purpose: no restart.
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert_eq!(bench.script.launches.lock().len(), 1);
}

#[tokio::test]
async fn settings_restart_or_reconfigure_servers() {
    let bench = Bench::new(
        &[
            "rust-analyzer",
            "cargo-clippy",
            "pyright-langserver",
            "pylsp",
        ],
        rust_caps(),
    )
    .await;
    bench
        .open("main.rs", Language::Rust, "fn main() {}\n")
        .await;
    bench
        .events
        .status("rust-analyzer", ServerState::Ready)
        .await;

    // The linter is a matter of configuration: same process, new settings.
    let settings = LangSettings {
        rust_lint: false,
        ..LangSettings::default()
    };
    bench.service.update_settings(settings.clone()).await;
    bench
        .script
        .method("workspace/didChangeConfiguration")
        .await;
    bench.script.send(json!({
        "jsonrpc": "2.0", "id": 1, "method": "workspace/configuration",
        "params": { "items": [{ "section": "rust-analyzer" }] },
    }));
    let answer = bench
        .script
        .nth(0, |m| m["id"] == 1 && m.get("method").is_none())
        .await;
    assert_eq!(answer["result"][0]["check"]["command"], "check");
    assert_eq!(bench.script.launches.lock().len(), 1);

    // Turning the Python server off and on again.
    let rows = bench.service.servers();
    let python = rows.iter().find(|row| row.id == "python-lsp").unwrap();
    assert_eq!(python.name, "Pyright");
    bench
        .service
        .update_settings(LangSettings {
            python_server: "off".into(),
            ..settings.clone()
        })
        .await;
    let rows = bench.service.servers();
    let python = rows.iter().find(|row| row.id == "python-lsp").unwrap();
    assert_eq!(python.state, ServerState::Stopped);
    assert!(python.message.as_deref().unwrap().contains("Settings"));
    bench
        .service
        .update_settings(LangSettings {
            python_server: "pylsp".into(),
            ..settings
        })
        .await;
    let rows = bench.service.servers();
    let python = rows.iter().find(|row| row.id == "python-lsp").unwrap();
    assert_eq!(python.name, "python-lsp-server");

    assert!(
        bench
            .service
            .restart_server("no-such-server")
            .await
            .is_err()
    );
    bench.service.restart_server("rust-analyzer").await.unwrap();
    bench.script.nth(1, |m| m["method"] == "initialize").await;
    bench.script.method("shutdown").await;
}

#[tokio::test]
async fn native_analysis_reports_and_formats_without_any_server() {
    let bench = Bench::new(&[], json!({})).await;
    let path = bench
        .open("app.py", Language::Python, "import os\nx=1\nprint(y)\n")
        .await;
    let event = bench
        .events
        .wait_for(events::LANG_DIAGNOSTICS, |file| {
            file["producer"] == "native"
        })
        .await;
    let file: FileDiagnostics = serde_json::from_value(event).unwrap();
    assert_eq!(file.path, path);
    assert!(
        file.diagnostics.iter().any(|d| d.message.contains('y')),
        "{file:#?}"
    );

    // Formatting comes back as small edits against the mirror.
    let edits = bench.service.format(&path, 4, true).await.unwrap();
    assert!(!edits.is_empty());
    assert!(
        edits.iter().all(|edit| edit.range.start.line == 1),
        "{edits:#?}"
    );
    let text = bench.service.document_text(&path).unwrap();
    assert_eq!(apply_edits(&text, &edits), "import os\n\nx = 1\nprint(y)\n");

    // Fixing the file clears its diagnostics.
    bench
        .service
        .did_change(
            &path,
            2,
            vec![DocChange {
                range: range(0, 0, 3, 0),
                text: "x = 1\nprint(x)\n".into(),
            }],
        )
        .await
        .unwrap();
    bench
        .events
        .wait_for(events::LANG_DIAGNOSTICS, |file| {
            file["producer"] == "native"
                && file["version"] == 2
                && file["diagnostics"].as_array().is_some_and(Vec::is_empty)
        })
        .await;
    assert!(bench.service.diagnostics(None).is_empty());

    let sites = bench.service.runnable_sites(&path).await.unwrap();
    assert!(sites.is_empty());
    // Languages nobody analyses get empty answers, not errors.
    let other = bench
        .open("notes.txt", Language::PlainText, "hello\n")
        .await;
    assert!(
        bench
            .service
            .completions(&other, Pos::new(0, 1), None)
            .await
            .unwrap()
            .items
            .is_empty()
    );
    assert!(
        bench
            .service
            .hover(&other, Pos::new(0, 1))
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        bench
            .service
            .format(&other, 4, true)
            .await
            .unwrap()
            .is_empty()
    );
    assert!(
        bench
            .service
            .hover("/not/open.py", Pos::new(0, 0))
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn server_and_native_completions_are_merged() {
    let bench = Bench::new(
        &["pyright-langserver"],
        json!({ "textDocumentSync": 2, "completionProvider": {} }),
    )
    .await;
    let path = bench
        .open(
            "app.py",
            Language::Python,
            "def alpha():\n    pass\n\ndef beta():\n    pass\n\nal\n",
        )
        .await;
    bench.events.status("python-lsp", ServerState::Ready).await;
    bench.script.answer(
        "textDocument/completion",
        // In no particular order, as servers send them: the sort keys say
        // which comes first.
        json!([
            { "label": "alchemy", "sortText": "b" },
            { "label": "alpha", "detail": "from the server", "sortText": "a" }
        ]),
    );
    let list = bench
        .service
        .completions(&path, Pos::new(6, 2), None)
        .await
        .unwrap();
    let labels: Vec<&str> = list.items.iter().map(|item| item.label.as_str()).collect();
    assert_eq!(&labels[..2], ["alpha", "alchemy"]);
    assert_eq!(labels.iter().filter(|label| **label == "alpha").count(), 1);
    assert!(labels.contains(&"beta"), "{labels:?}");
    assert_eq!(list.items[0].detail.as_deref(), Some("from the server"));

    // A server that does not answer in time is not waited for.
    bench
        .script
        .silent
        .lock()
        .insert("textDocument/completion".into());
    let list = bench
        .service
        .completions(&path, Pos::new(6, 2), None)
        .await
        .unwrap();
    assert!(list.incomplete);
    assert!(list.items.iter().any(|item| item.label == "alpha"));
}

#[test]
fn merging_keeps_the_servers_items_first() {
    let item = |label: &str, source: &str| CompletionItem {
        label: label.into(),
        source: source.into(),
        ..CompletionItem::default()
    };
    // The server sends its items in any order and ranks them by sort key
    // (rust-analyzer puts what needs an import behind what is in scope).
    let ranked = |label: &str, key: &str| CompletionItem {
        sort_text: Some(key.into()),
        ..item(label, "server")
    };
    let server = CompletionList {
        items: vec![
            ranked("type_id", "80000004"),
            ranked("len", "7ffffff0"),
            ranked("iter", "7ffffff0"),
            item("b", "server"),
            item("a", "server"),
        ],
        incomplete: false,
    };
    let native = CompletionList {
        items: vec![item("a", "native"), item("c", "native")],
        incomplete: false,
    };
    let merged = merge_completions(Some(server), false, Some(native.clone()));
    let got: Vec<(&str, &str)> = merged
        .items
        .iter()
        .map(|item| (item.label.as_str(), item.source.as_str()))
        .collect();
    assert_eq!(
        got,
        [
            ("len", "server"),
            ("iter", "server"),
            ("type_id", "server"),
            ("a", "server"),
            ("b", "server"),
            ("c", "native")
        ]
    );
    assert!(!merged.incomplete);
    let late = merge_completions(None, true, Some(native));
    assert!(late.incomplete);
    assert_eq!(late.items.len(), 2);
    // The built-in items have ranks of their own.
    let native = CompletionList {
        items: vec![ranked("_hidden", "03_hidden"), ranked("shown", "00shown")],
        incomplete: false,
    };
    let alone = merge_completions(None, false, Some(native));
    assert_eq!(alone.items[0].label, "shown");
    assert_eq!(
        merge_completions(None, false, None),
        CompletionList::default()
    );
}

#[tokio::test]
async fn manifests_start_workspace_checks_without_sending_toml_as_rust() {
    let bench = Bench::new(&["rust-analyzer"], rust_caps()).await;
    let path = bench
        .open("Cargo.toml", Language::Toml, "[workspace]\n")
        .await;
    bench
        .events
        .status("rust-analyzer", ServerState::Ready)
        .await;
    bench.service.did_save(&path, None).await.unwrap();
    let check = bench.script.method("rust-analyzer/runFlycheck").await;
    assert_eq!(check["params"], json!({"textDocument":null}));
    assert!(
        !bench
            .script
            .received
            .lock()
            .iter()
            .any(|m| m["method"] == "textDocument/didOpen")
    );
}

/// The whole stack against the real rust-analyzer. Skipped when it is not
/// installed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rust_analyzer_end_to_end() {
    quark_proc::init();
    let installed = quark_proc::find("rust-analyzer").is_some()
        && std::process::Command::new("rust-analyzer")
            .arg("--version")
            .output()
            .is_ok_and(|output| output.status.success());
    if !installed || quark_proc::find("cargo").is_none() {
        eprintln!("skipping: rust-analyzer or cargo is not installed");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let root = dunce::canonicalize(dir.path()).unwrap();
    std::fs::create_dir(root.join("src")).unwrap();
    std::fs::write(
        root.join("Cargo.toml"),
        "[package]\nname = \"probe\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[workspace]\n",
    )
    .unwrap();
    let source = "\
fn greet(name: &str) -> String {
    format!(\"hello {name}\")
}

fn main() {
    let count: u32 = \"three\";
    let text = String::new();
    println!(\"{}{}{}\", greet(\"you\"), count, text);
}

#[cfg(test)]
mod tests {
    #[test]
    fn greets() {
        assert_eq!(super::greet(\"x\"), \"hello x\");
    }
}
";
    let main = root.join("src").join("main.rs");
    std::fs::write(&main, source).unwrap();
    let path = main.to_string_lossy().into_owned();

    let events = Arc::new(Recorder::default());
    let service = LangService::new(events.clone(), Handle::current());
    service
        .set_workspace(Some(root.clone()), LangSettings::default())
        .await;
    service
        .did_open(DocOpen {
            path: path.clone(),
            language: Language::Rust,
            version: 1,
            text: source.into(),
        })
        .await
        .unwrap();

    // The type error is found by `cargo check`, which takes a while.
    let very_long = Duration::from_secs(240);
    let found = tokio::time::timeout(very_long, async {
        loop {
            let diagnostics = service.diagnostics(Some(&path));
            if diagnostics
                .iter()
                .flat_map(|file| &file.diagnostics)
                .any(|d| d.message.contains("mismatched types"))
            {
                return diagnostics;
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    })
    .await
    .expect("rust-analyzer reports the type error");
    let error = found
        .iter()
        .flat_map(|file| &file.diagnostics)
        .find(|d| d.message.contains("mismatched types"))
        .unwrap();
    assert_eq!(error.range.start.line, 5);
    assert_eq!(found[0].producer, "rust-analyzer");
    let rows = service.servers();
    let row = rows.iter().find(|row| row.id == "rust-analyzer").unwrap();
    assert!(
        matches!(row.state, ServerState::Ready | ServerState::Busy),
        "{row:?}"
    );

    // Hover, definition, symbols. The server can only answer once it has
    // read the standard library, and the first `cargo check` may be done
    // before that.
    let hover = tokio::time::timeout(very_long, async {
        loop {
            if let Some(hover) = service.hover(&path, Pos::new(7, 25)).await.unwrap() {
                return hover;
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    })
    .await
    .expect("a hover");
    assert!(hover.contents.contains("fn greet"), "{}", hover.contents);
    let definition = service.definition(&path, Pos::new(7, 25)).await.unwrap();
    assert_eq!(definition.len(), 1);
    assert_eq!(definition[0].path, path);
    assert_eq!(definition[0].range.start, Pos::new(0, 3));
    let symbols = service.document_symbols(&path).await.unwrap();
    let names: Vec<&str> = symbols.iter().map(|symbol| symbol.name.as_str()).collect();
    assert_eq!(names, ["greet", "main", "tests"]);
    assert_eq!(symbols[2].children[0].name, "greets");
    let references = service.references(&path, Pos::new(0, 4)).await.unwrap();
    assert!(references.len() >= 3, "{references:?}");

    // Completion after `String::` while typing.
    service
        .did_change(
            &path,
            2,
            vec![DocChange {
                range: range(6, 15, 6, 28),
                text: "String::".into(),
            }],
        )
        .await
        .unwrap();
    let list = service
        .completions(&path, Pos::new(6, 23), Some(":".into()))
        .await
        .unwrap();
    let new = list
        .items
        .iter()
        .find(|item| item.label.starts_with("new"))
        .expect("String::new");
    let resolved = service.resolve_completion(new.clone()).await.unwrap();
    assert_eq!(resolved.label, new.label);
    service
        .did_change(
            &path,
            3,
            vec![DocChange {
                range: range(6, 15, 6, 23),
                text: "String::new()".into(),
            }],
        )
        .await
        .unwrap();
    assert_eq!(service.document_text(&path).unwrap(), source);

    // Rename across the file.
    let target = service
        .prepare_rename(&path, Pos::new(0, 4))
        .await
        .unwrap()
        .expect("renamable");
    assert_eq!(target.placeholder, "greet");
    let edit = service
        .rename(&path, Pos::new(0, 4), "salute")
        .await
        .unwrap();
    assert_eq!(edit.files.len(), 1);
    assert_eq!(edit.files[0].edits.len(), 3);
    assert!(edit.files[0].edits.iter().all(|e| e.text == "salute"));

    // Formatting: mis-indent a line and get one small edit back.
    service
        .did_change(
            &path,
            4,
            vec![DocChange {
                range: range(6, 0, 6, 4),
                text: "            ".into(),
            }],
        )
        .await
        .unwrap();
    let edits = service.format(&path, 4, true).await.unwrap();
    assert_eq!(edits.len(), 1, "{edits:#?}");
    assert_eq!(edits[0].range.start.line, 6);
    assert_eq!(
        apply_edits(&service.document_text(&path).unwrap(), &edits),
        source
    );

    // Runnables: the binary and the test.
    let runnables = service.rust_runnables(&path).await.unwrap();
    let test = runnables
        .iter()
        .find(|runnable| runnable.label.contains("greets"))
        .unwrap_or_else(|| panic!("the test is runnable: {runnables:#?}"));
    assert_eq!(test.task.program, "cargo");
    assert!(test.task.args.contains(&"test".to_owned()));
    assert!(
        runnables
            .iter()
            .any(|runnable| runnable.task.args.first().map(String::as_str) == Some("run"))
    );

    service.shutdown().await;
    let rows = service.servers();
    let row = rows.iter().find(|row| row.id == "rust-analyzer").unwrap();
    assert_eq!(row.state, ServerState::Stopped);
}

/// The whole stack against the real gopls: what the compiler, `go vet` and
/// staticcheck find, and the features that make up IntelliSense. Skipped
/// when Go or gopls is not installed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn gopls_end_to_end() {
    quark_proc::init();
    let answers = |program: &str| {
        quark_proc::find(program).is_some_and(|path| {
            std::process::Command::new(path)
                .arg("version")
                .output()
                .is_ok_and(|output| output.status.success())
        })
    };
    if !answers("go") || !answers("gopls") {
        eprintln!("skipping: Go or gopls is not installed");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let root = dunce::canonicalize(dir.path()).unwrap();
    std::fs::write(root.join("go.mod"), "module example.com/probe\n\ngo 1.21\n").unwrap();
    // A variable nobody uses (the compiler's business), a comparison of a
    // value with itself (staticcheck's) and a number asked of a string
    // (vet's).
    let broken = "\
package main

import (
\t\"fmt\"
)

// greet says hello.
func greet(name string) string {
\tif name == name {
\t\treturn \"hello \" + name
\t}
\treturn name
}

func main() {
\tcount := 3
\tfmt.Printf(\"%d\\n\", greet(\"you\"))
}
";
    let source = broken.replace("count := 3", "_ = 3");
    let main = root.join("main.go");
    std::fs::write(&main, broken).unwrap();
    let path = main.to_string_lossy().into_owned();

    let events = Arc::new(Recorder::default());
    let service = LangService::new(events.clone(), Handle::current());
    service
        .set_workspace(Some(root.clone()), LangSettings::default())
        .await;
    service
        .did_open(DocOpen {
            path: path.clone(),
            language: Language::Go,
            version: 1,
            text: broken.into(),
        })
        .await
        .unwrap();

    let findings = |service: &LangService| -> Vec<quark_protocol::lang::Diagnostic> {
        service
            .diagnostics(Some(&path))
            .iter()
            .flat_map(|file| file.diagnostics.clone())
            .collect()
    };
    // Wait until gopls has said everything in `wanted`.
    let reported = async |service: &LangService, wanted: &[&str]| {
        let waited = tokio::time::timeout(Duration::from_secs(240), async {
            loop {
                let said = findings(service);
                if wanted
                    .iter()
                    .all(|part| said.iter().any(|d| d.message.contains(part)))
                {
                    return said;
                }
                tokio::time::sleep(Duration::from_millis(250)).await;
            }
        })
        .await;
        waited.unwrap_or_else(|_| {
            panic!(
                "gopls reports {wanted:?}; it said: {:#?}",
                findings(service)
            )
        })
    };

    // A file that does not compile: the compiler's word comes first.
    let said = reported(&service, &["declared and not used"]).await;
    let unused = said
        .iter()
        .find(|d| d.message.contains("declared and not used"))
        .unwrap();
    assert_eq!(unused.range.start.line, 15);
    assert_eq!(service.diagnostics(Some(&path))[0].producer, "gopls");
    let rows = service.servers();
    let row = rows.iter().find(|row| row.id == "gopls").unwrap();
    assert!(
        matches!(row.state, ServerState::Ready | ServerState::Busy),
        "{row:?}"
    );
    assert_eq!(row.name, "gopls");

    // Once it compiles, the linters have their say: `go vet`'s analyses
    // and staticcheck's, both run by gopls.
    service
        .did_change(
            &path,
            2,
            vec![DocChange {
                range: range(15, 1, 15, 11),
                text: "_ = 3".into(),
            }],
        )
        .await
        .unwrap();
    assert_eq!(service.document_text(&path).unwrap(), source);
    let said = reported(&service, &["Printf format %d", "identical expressions"]).await;
    assert!(
        !said
            .iter()
            .any(|d| d.message.contains("declared and not used")),
        "{said:#?}"
    );
    let vet = said
        .iter()
        .find(|d| d.message.contains("Printf format %d"))
        .unwrap();
    assert_eq!(vet.range.start.line, 16);
    let lint = said
        .iter()
        .find(|d| d.message.contains("identical expressions"))
        .unwrap();
    assert_eq!(lint.range.start.line, 8);

    // Hover, definition, symbols, references.
    let hover = service
        .hover(&path, Pos::new(16, 21))
        .await
        .unwrap()
        .expect("a hover");
    assert!(
        hover.contents.contains("func greet(name string) string"),
        "{}",
        hover.contents
    );
    assert!(
        hover.contents.contains("greet says hello."),
        "{}",
        hover.contents
    );
    let definition = service.definition(&path, Pos::new(16, 21)).await.unwrap();
    assert_eq!(definition.len(), 1);
    assert_eq!(definition[0].path, path);
    assert_eq!(definition[0].range.start, Pos::new(7, 5));
    let symbols = service.document_symbols(&path).await.unwrap();
    let names: Vec<&str> = symbols.iter().map(|symbol| symbol.name.as_str()).collect();
    assert_eq!(names, ["greet", "main"]);
    let references = service.references(&path, Pos::new(7, 6)).await.unwrap();
    assert!(references.len() >= 2, "{references:?}");

    // Completion of a package's members while typing.
    service
        .did_change(
            &path,
            3,
            vec![DocChange {
                range: range(15, 1, 15, 6),
                text: "fmt.".into(),
            }],
        )
        .await
        .unwrap();
    let list = service
        .completions(&path, Pos::new(15, 5), Some(".".into()))
        .await
        .unwrap();
    assert!(
        list.items.iter().any(|item| item.label == "Println"),
        "fmt.Println is offered: {:?}",
        list.items
            .iter()
            .map(|item| &item.label)
            .take(8)
            .collect::<Vec<_>>()
    );
    service
        .did_change(
            &path,
            4,
            vec![DocChange {
                range: range(15, 1, 15, 5),
                text: "_ = 3".into(),
            }],
        )
        .await
        .unwrap();
    assert_eq!(service.document_text(&path).unwrap(), source);

    // The colours that go beyond what the words alone say.
    let tokens = service.semantic_tokens(&path).await.unwrap();
    assert!(
        tokens
            .iter()
            .any(|token| token.line == 7 && token.col == 5 && token.kind == "function"),
        "greet is known to be a function: {:?}",
        tokens.iter().take(12).collect::<Vec<_>>()
    );

    // Rename across the file.
    let target = service
        .prepare_rename(&path, Pos::new(7, 6))
        .await
        .unwrap()
        .expect("renamable");
    assert_eq!(target.placeholder, "greet");
    let edit = service
        .rename(&path, Pos::new(7, 6), "salute")
        .await
        .unwrap();
    assert_eq!(edit.files.len(), 1);
    // The function, its call, and its name in the comment that documents it.
    assert_eq!(edit.files[0].edits.len(), 3);

    // Formatting is gofmt's: a line indented with spaces gets its tabs back.
    service
        .did_change(
            &path,
            5,
            vec![DocChange {
                range: range(9, 0, 9, 2),
                text: "        ".into(),
            }],
        )
        .await
        .unwrap();
    let edits = service.format(&path, 4, false).await.unwrap();
    assert!(!edits.is_empty(), "gofmt has something to say");
    assert_eq!(
        apply_edits(&service.document_text(&path).unwrap(), &edits),
        source
    );

    service.shutdown().await;
    let rows = service.servers();
    let row = rows.iter().find(|row| row.id == "gopls").unwrap();
    assert_eq!(row.state, ServerState::Stopped);
}

#[tokio::test]
async fn switching_workspace_closes_previous_documents() {
    let bench = Bench::new(&[], json!({})).await;
    let file = bench
        .open("a.py", Language::Python, "x = unknown_name\n")
        .await;
    assert!(bench.service.document_text(&file).is_some());

    let next = tempfile::tempdir().unwrap();
    bench
        .service
        .set_workspace(Some(next.path().to_path_buf()), LangSettings::default())
        .await;
    assert!(bench.service.document_text(&file).is_none());
    assert!(bench.service.diagnostics(Some(&file)).is_empty());
}
