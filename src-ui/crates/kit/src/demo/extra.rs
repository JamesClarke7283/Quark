// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! The demo backend's answers for source control history and diffs, the
//! test explorer and the outline.

use quark_protocol::{
    Pos, Range, Result,
    ai::{
        AiCheckpoint, AiEvent, AiEventEnvelope, AiMessage, AiMode, AiPart, AiRole, AiSession,
        AiSessionSummary, AiSkill, AuthState, McpOverview, McpScope, McpServer, McpState, McpTool,
        McpTransport, ModelInfo, ProviderConfig, ProviderKind, ProviderPreset, ProviderProbe,
        SkillScope, TokenUsage, ToolResult, ToolStatus, WireApi,
    },
    debug::{
        DebugEvent, DebugEventEnvelope, DebugSessionInfo, DebugThread, EvalResult, OutputCategory,
        Scope, SessionState, StackFrame, Variable,
    },
    events,
    git::{
        BlameLine, DiffHunk, DiffLine, DiffLineKind, FileDiff, GitBranch, GitChange, GitCommit,
        GitFileStatus, GitOutput,
    },
    lang::{DocSymbol, InlayHint, InlayKind, SymbolKind},
    testing::{TestEvent, TestNode, TestNodeKind, TestOutput, TestRunSummary, TestState},
};
use serde::Serialize;
use serde_json::Value;

use super::{data, emit};

fn later(ms: u64, run: impl FnOnce() + 'static) {
    crate::util::later(u32::try_from(ms).unwrap_or(u32::MAX), run);
}

fn test(
    id: &str,
    label: &str,
    kind: TestNodeKind,
    file: Option<(&str, u32)>,
    children: Vec<TestNode>,
) -> TestNode {
    TestNode {
        id: id.to_owned(),
        label: label.to_owned(),
        kind,
        runner: "cargo".to_owned(),
        path: file.map(|(path, _)| format!("{}/{path}", data::ROOT)),
        range: file.map(|(_, line)| Range::point(Pos::new(line, 0))),
        children,
    }
}

fn test_tree() -> Vec<TestNode> {
    use TestNodeKind::{File, Project, Suite, Test};
    vec![
        test(
            "rust",
            "hadron",
            Project,
            None,
            vec![
                test(
                    "rust/main",
                    "src/main.rs",
                    File,
                    Some(("src/main.rs", 0)),
                    vec![test(
                        "rust/main/tests",
                        "tests",
                        Suite,
                        Some(("src/main.rs", 42)),
                        vec![
                            test(
                                "rust/main/tests/proton",
                                "a_proton_has_charge_one",
                                Test,
                                Some(("src/main.rs", 46)),
                                vec![],
                            ),
                            test(
                                "rust/main/tests/neutron",
                                "a_neutron_is_neutral",
                                Test,
                                Some(("src/main.rs", 51)),
                                vec![],
                            ),
                            test(
                                "rust/main/tests/census",
                                "the_census_counts_flavours",
                                Test,
                                Some(("src/main.rs", 56)),
                                vec![],
                            ),
                        ],
                    )],
                ),
                test(
                    "rust/flavor",
                    "src/flavor.rs",
                    File,
                    Some(("src/flavor.rs", 0)),
                    vec![
                        test(
                            "rust/flavor/charges",
                            "charges_sum_to_thirds",
                            Test,
                            Some(("src/flavor.rs", 30)),
                            vec![],
                        ),
                        test(
                            "rust/flavor/masses",
                            "masses_are_ordered",
                            Test,
                            Some(("src/flavor.rs", 36)),
                            vec![],
                        ),
                    ],
                ),
            ],
        ),
        test(
            "py",
            "scripts",
            Project,
            None,
            vec![test(
                "py/plot",
                "scripts/test_plot.py",
                File,
                Some(("scripts/plot.py", 0)),
                vec![
                    test(
                        "py/plot/scale",
                        "test_log_scale",
                        Test,
                        Some(("scripts/plot.py", 12)),
                        vec![],
                    ),
                    test(
                        "py/plot/labels",
                        "test_axis_labels",
                        Test,
                        Some(("scripts/plot.py", 20)),
                        vec![],
                    ),
                ],
            )],
        ),
    ]
}

/// Play a test run: each test starts, takes a moment and reports.
fn play_tests(run_id: u32) {
    let script: [(&str, TestState, u64, Option<&str>); 7] = [
        ("rust/main/tests/proton", TestState::Passed, 3, None),
        ("rust/main/tests/neutron", TestState::Passed, 2, None),
        (
            "rust/main/tests/census",
            TestState::Failed,
            5,
            Some("assertion `left == right` failed\n  left: 2\n right: 3\nat src/main.rs:58:9"),
        ),
        ("rust/flavor/charges", TestState::Passed, 1, None),
        ("rust/flavor/masses", TestState::Passed, 1, None),
        ("py/plot/scale", TestState::Passed, 41, None),
        ("py/plot/labels", TestState::Skipped, 0, None),
    ];
    for (index, (id, state, duration, message)) in script.into_iter().enumerate() {
        let at = 250 + index as u64 * 260;
        later(at, move || {
            emit(
                events::TEST_EVENT,
                &TestEvent {
                    run_id,
                    test_id: id.to_owned(),
                    state: TestState::Running,
                    duration_ms: None,
                    message: None,
                },
            );
        });
        later(at + 220, move || {
            emit(
                events::TEST_EVENT,
                &TestEvent {
                    run_id,
                    test_id: id.to_owned(),
                    state,
                    duration_ms: Some(duration),
                    message: message.map(|message| message.replace("\\n", "\n")),
                },
            );
            let word = match state {
                TestState::Passed => "ok",
                TestState::Skipped => "ignored",
                _ => "FAILED",
            };
            emit(
                events::TEST_OUTPUT,
                &TestOutput {
                    run_id,
                    text: format!("test {} ... {word}\n", id.rsplit('/').next().unwrap_or(id)),
                },
            );
        });
    }
    later(2300, move || {
        emit(
            events::TEST_RUN_FINISHED,
            &TestRunSummary {
                run_id,
                passed: 5,
                failed: 1,
                skipped: 1,
                errored: 0,
                duration_ms: 1840,
                cancelled: false,
            },
        );
    });
}

thread_local! {
    /// The line the demo debuggee is paused on.
    static DEBUG_LINE: std::cell::Cell<u32> = const { std::cell::Cell::new(21) };
}

fn debug_event(event: DebugEvent) {
    emit(
        events::DEBUG_EVENT,
        &DebugEventEnvelope { session: 1, event },
    );
}

fn frame(line: u32) -> StackFrame {
    StackFrame {
        id: 1,
        name: "hadron::Hadron::charge_thirds".to_owned(),
        path: Some(format!("{}/src/main.rs", data::ROOT)),
        line,
        col: 8,
        subtle: false,
    }
}

fn debug_stop(reason: &str, line: u32) {
    DEBUG_LINE.with(|at| at.set(line));
    debug_event(DebugEvent::Stopped {
        reason: reason.to_owned(),
        description: None,
        thread: Some(1),
        frame: Some(frame(line)),
    });
}

fn variable(name: &str, value: &str, kind: &str, reference: i64) -> Variable {
    Variable {
        name: name.to_owned(),
        value: value.to_owned(),
        type_name: Some(kind.to_owned()),
        variables_ref: reference,
        evaluate_name: Some(name.to_owned()),
    }
}

const CHAT: &str = "demo-chat";

fn ai(event: AiEvent) {
    emit(
        events::AI_EVENT,
        &AiEventEnvelope {
            session_id: CHAT.to_owned(),
            event,
        },
    );
}

fn model(id: &str, name: &str, efforts: &[&str]) -> ModelInfo {
    ModelInfo {
        id: id.to_owned(),
        name: name.to_owned(),
        context_window: Some(400_000),
        max_output: Some(32_000),
        tools: true,
        reasoning: !efforts.is_empty(),
        vision: true,
        efforts: efforts.iter().map(|effort| (*effort).to_owned()).collect(),
    }
}

fn providers() -> Vec<ProviderConfig> {
    let provider = |id: &str,
                    name: &str,
                    kind: ProviderKind,
                    url: &str,
                    auth: AuthState,
                    models: Vec<ModelInfo>| ProviderConfig {
        id: id.to_owned(),
        name: name.to_owned(),
        kind,
        base_url: url.to_owned(),
        wire_api: WireApi::ChatCompletions,
        api_key_env: None,
        auth,
        headers: Default::default(),
        preset_id: None,
        enabled: true,
        default_model: models.first().map(|model| model.id.clone()),
        models,
        command: String::new(),
    };
    // An agent that was found on the machine and added by itself.
    let mut claude = provider(
        "claude-code",
        "Claude Code",
        ProviderKind::Agent,
        "",
        AuthState::None,
        vec![
            model(
                "default",
                "Default (recommended)",
                &["low", "medium", "high"],
            ),
            model("sonnet", "Sonnet 5.5", &["low", "medium", "high"]),
        ],
    );
    claude.preset_id = Some(quark_protocol::ai::AGENT_CLAUDE.to_owned());
    let mut opencode = provider(
        "opencode",
        "OpenCode",
        ProviderKind::Agent,
        "",
        AuthState::None,
        vec![model("default", "Default", &["low", "high", "max"])],
    );
    opencode.preset_id = Some(quark_protocol::ai::AGENT_OPENCODE.to_owned());
    let mut pi = provider(
        "pi",
        "Pi",
        ProviderKind::Agent,
        "",
        AuthState::None,
        vec![model("default", "Default", &["off", "low", "high"])],
    );
    pi.preset_id = Some(quark_protocol::ai::AGENT_PI.to_owned());
    let mut list = vec![claude, opencode, pi];
    list.extend(servers(provider));
    list
}

/// The agents Quark knows by name: three in use, one that
/// was removed, and one that is not on this computer.
fn agents() -> Vec<quark_protocol::ai::AgentStatus> {
    use quark_protocol::ai::{
        AGENT_CLAUDE, AGENT_CODEX, AGENT_OH_MY_PI, AGENT_OPENCODE, AGENT_PI, AgentStatus,
    };
    let found = |id: &str, name: &str, program: &str, version: &str, launch: &str| AgentStatus {
        id: id.to_owned(),
        name: name.to_owned(),
        program: Some(format!("/usr/bin/{program}")),
        version: Some(version.to_owned()),
        launch: Some(launch.to_owned()),
        ..AgentStatus::default()
    };
    vec![
        AgentStatus {
            provider_id: Some("claude-code".to_owned()),
            ..found(
                AGENT_CLAUDE,
                "Claude Code",
                "claude",
                "2.1.331",
                "npx -y @agentclientprotocol/claude-agent-acp",
            )
        },
        found(
            AGENT_CODEX,
            "Codex",
            "codex",
            "0.172.0",
            "npx -y @agentclientprotocol/codex-acp",
        ),
        AgentStatus {
            provider_id: Some("opencode".to_owned()),
            ..found(
                AGENT_OPENCODE,
                "OpenCode",
                "opencode",
                "2.6.7",
                "opencode acp",
            )
        },
        AgentStatus {
            provider_id: Some("pi".to_owned()),
            note: Some(
                "Pi changes files and runs commands without asking first. Quark uses it only in \
                 agent mode with \"Never ask (YOLO mode)\"."
                    .to_owned(),
            ),
            ..found(AGENT_PI, "Pi", "pi", "1.12.0", "npx -y pi-acp")
        },
        AgentStatus {
            id: AGENT_OH_MY_PI.to_owned(),
            name: "Oh My Pi".to_owned(),
            problem: Some("Oh My Pi is not installed.".to_owned()),
            ..AgentStatus::default()
        },
    ]
}

fn servers(
    provider: impl Fn(&str, &str, ProviderKind, &str, AuthState, Vec<ModelInfo>) -> ProviderConfig,
) -> Vec<ProviderConfig> {
    // As many as the services that pass requests on to all others have.
    let many = (1..=540)
        .map(|number| {
            let maker = ["Aurora", "Borealis", "Cirrus", "Dune", "Ember", "Fjord"][number % 6];
            let id = format!("{}/model-{number}", maker.to_lowercase());
            model(&id, &format!("{maker}: Model {number}"), &[])
        })
        .collect();
    vec![
        provider(
            "openrouter",
            "OpenRouter",
            ProviderKind::OpenAiCompatible,
            "https://openrouter.ai/api/v1",
            AuthState::ApiKey {
                source: "stored".to_owned(),
            },
            many,
        ),
        provider(
            "moonshot",
            "Moonshot AI",
            ProviderKind::OpenAiCompatible,
            "https://api.moonshot.ai/v1",
            AuthState::ApiKey {
                source: "stored".to_owned(),
            },
            vec![
                model("kimi-k3", "Kimi K3", &["low", "medium", "high"]),
                model("kimi-k3-turbo", "Kimi K3 Turbo", &[]),
            ],
        ),
        provider(
            "ollama",
            "Ollama",
            ProviderKind::Ollama,
            "http://localhost:11434",
            AuthState::None,
            vec![
                model("qwen3-coder:30b", "qwen3-coder:30b", &["none", "on"]),
                model("gpt-oss:20b", "gpt-oss:20b", &["low", "medium", "high"]),
                model("devstral:24b", "devstral:24b", &[]),
            ],
        ),
        provider(
            "chatgpt",
            "ChatGPT",
            ProviderKind::ChatGpt,
            "",
            AuthState::SignedIn {
                account: Some("ada@example.org".to_owned()),
                expires_ms: None,
            },
            vec![model(
                "gpt-6.2-sol",
                "GPT-6.2 Sol",
                &["low", "medium", "high"],
            )],
        ),
    ]
}

fn presets() -> Vec<ProviderPreset> {
    let preset = |id: &str, name: &str, url: &str, local: bool, models: usize| ProviderPreset {
        id: id.to_owned(),
        name: name.to_owned(),
        kind: if id == "ollama" {
            ProviderKind::Ollama
        } else {
            ProviderKind::OpenAiCompatible
        },
        base_url: url.to_owned(),
        env: vec![format!("{}_API_KEY", id.to_uppercase())],
        doc: None,
        wire_api: WireApi::ChatCompletions,
        local,
        rank: None,
        models: (0..models)
            .map(|n| model(&format!("model-{n}"), "", &[]))
            .collect(),
    };
    vec![
        preset("openai", "OpenAI", "https://api.openai.com/v1", false, 24),
        preset(
            "ollama",
            "Ollama (local)",
            "http://localhost:11434",
            true,
            0,
        ),
        preset("lmstudio", "LM Studio", "http://127.0.0.1:1234/v1", true, 0),
        preset(
            "openrouter",
            "OpenRouter",
            "https://openrouter.ai/api/v1",
            false,
            40,
        ),
        preset(
            "moonshotai",
            "Moonshot AI",
            "https://api.moonshot.ai/v1",
            false,
            9,
        ),
        preset(
            "deepseek",
            "DeepSeek",
            "https://api.deepseek.com/v1",
            false,
            4,
        ),
        preset(
            "google",
            "Google",
            "https://generativelanguage.googleapis.com/v1beta/openai",
            false,
            18,
        ),
        preset(
            "anthropic",
            "Anthropic",
            "https://api.anthropic.com/v1",
            false,
            12,
        ),
        preset("xai", "xAI", "https://api.x.ai/v1", false, 10),
        preset("mistral", "Mistral", "https://api.mistral.ai/v1", false, 16),
        preset("groq", "Groq", "https://api.groq.com/openai/v1", false, 14),
    ]
}

/// Stream `text` into message `id` in small pieces starting at `at` ms;
/// returns when the last piece has been sent.
fn stream_text(id: &'static str, text: &'static str, at: u64) -> u64 {
    let mut when = at;
    let mut rest = text;
    while !rest.is_empty() {
        let cut = rest
            .char_indices()
            .nth(14)
            .map_or(rest.len(), |(index, _)| index);
        let (piece, tail) = rest.split_at(cut);
        rest = tail;
        later(when, move || {
            ai(AiEvent::TextDelta {
                message_id: id.to_owned(),
                text: piece.to_owned(),
            })
        });
        when += 24;
    }
    when
}

const EDIT_DIFF: &str = "--- a/src/main.rs\n+++ b/src/main.rs\n@@ -20,5 +20,6 @@\n     /// Electric charge in units of e, times three.\n     fn charge_thirds(&self) -> i32 {\n-        self.quarks.iter().map(|quark| quark.charge_thirds()).sum()\n+        let thirds: i32 = self.quarks.iter().map(|quark| quark.charge_thirds()).sum();\n+        debug_assert_eq!(thirds % 3, 0, \"hadrons have whole charges\");\n+        thirds\n     }\n";

/// Play the assistant's side of the demo conversation.
/// What the demo conversation's edit can be undone by.
fn demo_checkpoint(undone: bool) -> AiCheckpoint {
    AiCheckpoint {
        turn: "u1".to_owned(),
        files: vec![format!("{}/src/main.rs", data::ROOT)],
        undone,
    }
}

fn play_chat(text: String) {
    ai(AiEvent::UserMessage {
        message: AiMessage {
            id: "u1".to_owned(),
            role: AiRole::User,
            parts: vec![AiPart::Text { text }],
            created_ms: 0,
            model: None,
            usage: None,
            error: None,
            automatic: false,
        },
    });
    ai(AiEvent::TitleChanged {
        title: "Check the charge calculation".to_owned(),
    });
    later(250, || {
        ai(AiEvent::MessageStarted {
            message_id: "a1".to_owned(),
            model: "kimi-k3".to_owned(),
        });
        ai(AiEvent::ReasoningDelta {
            message_id: "a1".to_owned(),
            text: "The charge is computed in src/main.rs. I should read it before saying anything."
                .to_owned(),
        });
    });
    let done = stream_text("a1", "I'll look at how the charge is worked out.", 500);
    later(done + 60, || {
        ai(AiEvent::ToolCall {
            message_id: "a1".to_owned(),
            call_id: "c1".to_owned(),
            name: "read_file".to_owned(),
            args: "{\"path\":\"src/main.rs\"}".to_owned(),
            summary: "Read src/main.rs".to_owned(),
            status: ToolStatus::Running,
        });
    });
    later(done + 420, || {
        ai(AiEvent::ToolResult {
            call_id: "c1".to_owned(),
            status: ToolStatus::Done,
            result: ToolResult {
                ok: true,
                output: "    21\t    /// Electric charge in units of e, times three.\n    22\t    fn charge_thirds(&self) -> i32 {\n    23\t        self.quarks.iter().map(|quark| quark.charge_thirds()).sum()\n    24\t    }".to_owned(),
                diff: None,
                paths: Vec::new(),
            },
        });
        ai(AiEvent::MessageFinished {
            message_id: "a1".to_owned(),
            usage: Some(TokenUsage {
                input: 2140,
                output: 96,
                cached: 0,
                reasoning: 31,
            }),
        });
        ai(AiEvent::MessageStarted {
            message_id: "a2".to_owned(),
            model: "kimi-k3".to_owned(),
        });
    });
    let done = stream_text(
        "a2",
        "`Hadron::charge_thirds` sums the charge of each quark in thirds of *e*:\n\n```rust\nself.quarks.iter().map(|quark| quark.charge_thirds()).sum()\n```\n\nThat is right for baryons and mesons alike. Two things are worth tightening:\n\n- nothing checks that the total is a **whole** charge;\n- `main` prints `{}/3` even when the thirds divide evenly.\n\nI'll add the check first.",
        done + 520,
    );
    later(done + 80, || {
        ai(AiEvent::ToolCall {
            message_id: "a2".to_owned(),
            call_id: "c2".to_owned(),
            name: "edit_file".to_owned(),
            args: "{\"path\":\"src/main.rs\"}".to_owned(),
            summary: "Edit src/main.rs".to_owned(),
            status: ToolStatus::Pending,
        });
        ai(AiEvent::ToolStatus {
            call_id: "c2".to_owned(),
            status: ToolStatus::AwaitingApproval,
        });
    });
}

fn symbols() -> Vec<DocSymbol> {
    let symbol = |name: &str,
                  detail: &str,
                  kind: SymbolKind,
                  lines: (u32, u32),
                  children: Vec<DocSymbol>| DocSymbol {
        name: name.to_owned(),
        detail: (!detail.is_empty()).then(|| detail.to_owned()),
        kind,
        range: Range::new(Pos::new(lines.0, 0), Pos::new(lines.1, 0)),
        selection: Range::point(Pos::new(lines.0, 4)),
        children,
    };
    vec![
        symbol("flavor", "", SymbolKind::Module, (4, 4), vec![]),
        symbol(
            "Hadron",
            "",
            SymbolKind::Struct,
            (10, 13),
            vec![
                symbol("name", "&'static str", SymbolKind::Field, (11, 11), vec![]),
                symbol("quarks", "Vec<Flavor>", SymbolKind::Field, (12, 12), vec![]),
            ],
        ),
        symbol(
            "impl Hadron",
            "",
            SymbolKind::Object,
            (15, 32),
            vec![
                symbol(
                    "proton",
                    "fn() -> Self",
                    SymbolKind::Function,
                    (16, 18),
                    vec![],
                ),
                symbol(
                    "charge_thirds",
                    "fn(&self) -> i32",
                    SymbolKind::Method,
                    (21, 23),
                    vec![],
                ),
                symbol(
                    "census",
                    "fn(&self) -> HashMap<Flavor, usize>",
                    SymbolKind::Method,
                    (25, 31),
                    vec![],
                ),
            ],
        ),
        symbol("main", "fn()", SymbolKind::Function, (34, 39), vec![]),
        symbol(
            "tests",
            "",
            SymbolKind::Module,
            (42, 50),
            vec![symbol(
                "a_proton_has_charge_one",
                "fn()",
                SymbolKind::Function,
                (46, 49),
                vec![],
            )],
        ),
    ]
}

fn ok<T: Serialize>(value: T) -> Option<Result<Value>> {
    Some(
        serde_json::to_value(value)
            .map_err(|error| quark_protocol::Error::other(error.to_string())),
    )
}

fn skills() -> Vec<AiSkill> {
    let skill = |name: &str, description: &str, scope, origin: &str| AiSkill {
        name: name.to_owned(),
        description: description.to_owned(),
        path: match scope {
            SkillScope::Workspace => format!("{}/{origin}/{name}/SKILL.md", data::ROOT),
            SkillScope::User => format!("/home/ada/{}/{name}/SKILL.md", &origin[2..]),
        },
        scope,
        origin: origin.to_owned(),
    };
    vec![
        skill(
            "particle-table",
            "Add a particle to the reference tables and keep the charge and mass columns consistent. Use when a hadron or quark is added or renamed.",
            SkillScope::Workspace,
            ".quark/skills",
        ),
        skill(
            "pdf-forms",
            "Fill in PDF forms and read the values that are already in them.",
            SkillScope::User,
            "~/.claude/skills",
        ),
        skill(
            "release-notes",
            "Write release notes from the Git log since the last tag, grouped by what users will notice.",
            SkillScope::User,
            "~/.config/quark/skills",
        ),
    ]
}

thread_local! {
    /// Whether the demo's folder-defined server has been allowed.
    static MCP_TRUSTED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

fn mcp_overview() -> McpOverview {
    let tool = |server: &str, name: &str, description: &str, read_only| McpTool {
        name: name.to_owned(),
        exposed: format!("mcp__{server}__{name}"),
        description: description.to_owned(),
        read_only,
    };
    let trusted = MCP_TRUSTED.with(std::cell::Cell::get);
    let user_file = "/home/ada/.config/quark/mcp.json".to_owned();
    let workspace_file = format!("{}/.quark/mcp.json", data::ROOT);
    McpOverview {
        servers: vec![
            McpServer {
                name: "docs".to_owned(),
                scope: McpScope::User,
                file: user_file.clone(),
                config: serde_json::json!({
                    "type": "http",
                    "url": "https://mcp.example.dev/docs",
                    "headers": { "Authorization": "Bearer ${DOCS_TOKEN}" },
                }),
                transport: McpTransport::Http,
                summary: "https://mcp.example.dev/docs".to_owned(),
                enabled: true,
                state: McpState::Ready,
                implementation: Some("Docs search 2.4.0".to_owned()),
                tools: vec![
                    tool("docs", "search", "Search the documentation of a library.", true),
                    tool("docs", "read_page", "Read one page of documentation as Markdown.", true),
                ],
                ..McpServer::default()
            },
            McpServer {
                name: "lattice".to_owned(),
                scope: McpScope::Workspace,
                file: workspace_file.clone(),
                config: serde_json::json!({
                    "command": "uvx",
                    "args": ["lattice-mcp", "--data", "${QUARK_WORKSPACE}/data"],
                }),
                transport: McpTransport::Stdio,
                summary: "uvx lattice-mcp --data ${QUARK_WORKSPACE}/data".to_owned(),
                enabled: true,
                state: if trusted {
                    McpState::Ready
                } else {
                    McpState::NeedsApproval
                },
                implementation: trusted.then(|| "lattice-mcp 0.7.1".to_owned()),
                tools: if trusted {
                    vec![
                        tool("lattice", "hadron_mass", "Look up the measured mass of a hadron.", true),
                        tool("lattice", "run_simulation", "Start a lattice run with the given spacing.", false),
                    ]
                } else {
                    Vec::new()
                },
                ..McpServer::default()
            },
            McpServer {
                name: "tracker".to_owned(),
                scope: McpScope::User,
                file: user_file.clone(),
                config: serde_json::json!({
                    "command": "npx",
                    "args": ["-y", "tracker-mcp"],
                    "env": { "TRACKER_TOKEN": "${TRACKER_TOKEN}" },
                }),
                transport: McpTransport::Stdio,
                summary: "npx -y tracker-mcp".to_owned(),
                enabled: true,
                state: McpState::Failed,
                message: Some("The program stopped before it had introduced itself as an MCP server.".to_owned()),
                log: "tracker-mcp 1.3.0\nerror: TRACKER_TOKEN is empty\n    at loadConfig (config.js:41)".to_owned(),
                ..McpServer::default()
            },
        ],
        user_file,
        workspace_file: Some(workspace_file),
        problems: Vec::new(),
    }
}

fn text(args: &Value, key: &str) -> String {
    args.get(key)
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned()
}

/// The demo file at an absolute or workspace-relative path.
fn file(path: &str) -> Option<(&'static str, &'static str)> {
    let relative = path
        .strip_prefix(data::ROOT)
        .unwrap_or(path)
        .trim_start_matches('/');
    data::FILES
        .iter()
        .copied()
        .find(|(name, _)| *name == relative)
}

/// What the file looked like before the demo's uncommitted changes.
fn before(relative: &str, now: &str) -> String {
    let lines: Vec<&str> = now.lines().collect();
    let mut old: Vec<String> = Vec::new();
    for (index, line) in lines.iter().enumerate() {
        match relative {
            "src/main.rs" if (20..23).contains(&index) => {
                if index == 20 {
                    old.push("    // TODO: work out the charge from the quarks".to_owned());
                }
            }
            "src/main.rs" if (37..41).contains(&index) => {}
            "README.md" if index == 2 => old.push("A toy model of hadrons.".to_owned()),
            "scripts/plot.py" | "web/app.tsx" => {}
            _ => old.push((*line).to_owned()),
        }
    }
    let mut text = old.join("\n");
    if !text.is_empty() {
        text.push('\n');
    }
    text
}

/// A line diff of two small texts with three lines of context.
fn diff(path: &str, relative: &str, old_text: &str, new_text: &str) -> FileDiff {
    let old: Vec<&str> = old_text.lines().collect();
    let new: Vec<&str> = new_text.lines().collect();
    // Longest common subsequence, by the textbook table.
    let mut table = vec![vec![0u32; new.len() + 1]; old.len() + 1];
    for i in (0..old.len()).rev() {
        for j in (0..new.len()).rev() {
            table[i][j] = if old[i] == new[j] {
                table[i + 1][j + 1] + 1
            } else {
                table[i + 1][j].max(table[i][j + 1])
            };
        }
    }
    let mut lines: Vec<DiffLine> = Vec::new();
    let (mut i, mut j) = (0, 0);
    while i < old.len() || j < new.len() {
        if i < old.len() && j < new.len() && old[i] == new[j] {
            lines.push(DiffLine {
                kind: DiffLineKind::Context,
                old_line: Some(i as u32 + 1),
                new_line: Some(j as u32 + 1),
                text: new[j].to_owned(),
            });
            i += 1;
            j += 1;
        } else if i < old.len() && (j == new.len() || table[i + 1][j] >= table[i][j + 1]) {
            lines.push(DiffLine {
                kind: DiffLineKind::Removed,
                old_line: Some(i as u32 + 1),
                new_line: None,
                text: old[i].to_owned(),
            });
            i += 1;
        } else {
            lines.push(DiffLine {
                kind: DiffLineKind::Added,
                old_line: None,
                new_line: Some(j as u32 + 1),
                text: new[j].to_owned(),
            });
            j += 1;
        }
    }
    let changed: Vec<usize> = lines
        .iter()
        .enumerate()
        .filter(|(_, line)| line.kind != DiffLineKind::Context)
        .map(|(at, _)| at)
        .collect();
    let mut hunks: Vec<DiffHunk> = Vec::new();
    let mut at = 0;
    while at < changed.len() {
        let start = changed[at].saturating_sub(3);
        let mut end = changed[at];
        while at + 1 < changed.len() && changed[at + 1] <= end + 7 {
            at += 1;
            end = changed[at];
        }
        at += 1;
        let slice = &lines[start..(end + 4).min(lines.len())];
        let count =
            |kind: DiffLineKind| slice.iter().filter(|line| line.kind != kind).count() as u32;
        hunks.push(DiffHunk {
            old_start: slice.iter().find_map(|line| line.old_line).unwrap_or(0),
            old_lines: count(DiffLineKind::Added),
            new_start: slice.iter().find_map(|line| line.new_line).unwrap_or(0),
            new_lines: count(DiffLineKind::Removed),
            header: String::new(),
            lines: slice.to_vec(),
        });
    }
    FileDiff {
        path: path.to_owned(),
        rel_path: relative.to_owned(),
        old_text: old_text.to_owned(),
        new_text: new_text.to_owned(),
        added: lines
            .iter()
            .filter(|line| line.kind == DiffLineKind::Added)
            .count() as u32,
        removed: lines
            .iter()
            .filter(|line| line.kind == DiffLineKind::Removed)
            .count() as u32,
        hunks,
        binary: false,
    }
}

fn commits() -> Vec<GitCommit> {
    let hour = 3_600_000.0;
    let now = js_sys::Date::now();
    let commit = |id: &str, summary: &str, author: &str, hours: f64, refs: &[&str]| GitCommit {
        id: format!("{id}0f4c2d8e1b7a9c3d5e6f"),
        short_id: id.to_owned(),
        summary: summary.to_owned(),
        body: String::new(),
        author: author.to_owned(),
        email: String::new(),
        time_ms: (now - hours * hour) as u64,
        parents: Vec::new(),
        refs: refs.iter().map(|name| (*name).to_owned()).collect(),
    };
    vec![
        commit(
            "3f9c2ab",
            "Give baryons a charge",
            "Ada Lovelace",
            0.6,
            &["main"],
        ),
        commit(
            "b81d04e",
            "Plot the quark masses on a log scale",
            "Ada Lovelace",
            5.0,
            &[],
        ),
        commit(
            "7a2e9c1",
            "Add the web viewer",
            "Grace Hopper",
            27.0,
            &["origin/main"],
        ),
        commit(
            "e4c7f20",
            "Model the six quark flavours",
            "Ada Lovelace",
            52.0,
            &[],
        ),
        commit(
            "19d3b6a",
            "Describe the project in the readme",
            "Grace Hopper",
            170.0,
            &[],
        ),
        commit(
            "0c5aa11",
            "Start hadron",
            "Ada Lovelace",
            900.0,
            &["v0.1.0"],
        ),
    ]
}

pub fn handle(command: &str, args: &Value) -> Option<Result<Value>> {
    match command {
        "git_diff_file" => {
            let path = text(args, "path");
            let (relative, now) = file(&path)?;
            ok(diff(&path, relative, &before(relative, now), now))
        }
        "git_diff_commit_file" => {
            let relative = text(args, "rel_path");
            let (relative, now) = file(&relative)?;
            ok(diff(
                &format!("{}/{relative}", data::ROOT),
                relative,
                &before("src/main.rs", now),
                now,
            ))
        }
        "git_log" => ok(commits()),
        "git_commit_files" => ok(vec![
            GitFileStatus {
                rel_path: "src/main.rs".into(),
                path: format!("{}/src/main.rs", data::ROOT),
                old_rel_path: None,
                staged: Some(GitChange::Modified),
                unstaged: None,
            },
            GitFileStatus {
                rel_path: "README.md".into(),
                path: format!("{}/README.md", data::ROOT),
                old_rel_path: None,
                staged: Some(GitChange::Modified),
                unstaged: None,
            },
        ]),
        "git_branches" => {
            let branch = |name: &str, current: bool, remote: bool| GitBranch {
                name: name.to_owned(),
                is_current: current,
                is_remote: remote,
                upstream: None,
                head: None,
            };
            ok(vec![
                branch("main", true, false),
                branch("feature/mesons", false, false),
                branch("fix/charge-rounding", false, false),
                branch("origin/main", false, true),
            ])
        }
        "git_commit" => ok(commits().remove(0)),
        "git_fetch" | "git_pull" | "git_push" => ok(GitOutput {
            ok: true,
            output: "Everything up-to-date".into(),
        }),
        "git_checkout" | "git_create_branch" | "git_delete_branch" | "git_stash"
        | "git_stash_pop" | "git_init" => ok(()),
        "tests_discover" => ok(test_tree()),
        "tests_run" => {
            play_tests(7);
            ok(7u32)
        }
        "debug_start" => {
            let info = DebugSessionInfo {
                id: 1,
                name: "hadron".to_owned(),
                adapter: "gdb".to_owned(),
                state: SessionState::Starting,
            };
            debug_event(DebugEvent::Started { info: info.clone() });
            later(250, || {
                debug_event(DebugEvent::Output {
                    category: OutputCategory::Console,
                    text: "   Compiling hadron v0.3.0 (/home/ada/hadron)\n    Finished `dev` profile in 0.42s\n".to_owned(),
                });
                debug_event(DebugEvent::Running { thread: None });
            });
            later(650, || {
                debug_event(DebugEvent::Output {
                    category: OutputCategory::Stdout,
                    text: "Counting the quarks of a proton\n".to_owned(),
                });
                debug_stop("breakpoint", 22);
            });
            ok(info)
        }
        "debug_adapters" => {
            let adapter = |id: &str, name: &str, languages: &str, available: bool, detail: &str| serde_json::json!({ "id": id, "name": name, "languages": languages, "available": available, "detail": detail });
            ok(vec![
                adapter(
                    "gdb",
                    "GDB",
                    "Rust, C, C++",
                    true,
                    "/usr/bin/rust-gdb (GDB 18.1)",
                ),
                adapter(
                    "lldb-dap",
                    "LLDB",
                    "Rust, C, C++",
                    false,
                    "Install LLVM's lldb-dap, for example with your package manager.",
                ),
                adapter(
                    "codelldb",
                    "CodeLLDB",
                    "Rust, C, C++",
                    false,
                    "Install the CodeLLDB extension, or put codelldb on your PATH.",
                ),
                adapter(
                    "debugpy",
                    "debugpy",
                    "Python",
                    true,
                    "/home/ada/hadron/.venv/bin/python (debugpy 1.8.22)",
                ),
                adapter(
                    "delve",
                    "Delve",
                    "Go",
                    false,
                    "Install Delve with `go install github.com/go-delve/delve/cmd/dlv@latest`. It needs Go itself, from https://go.dev/dl.",
                ),
                adapter(
                    "node",
                    "Node.js",
                    "JavaScript, TypeScript",
                    true,
                    "/usr/bin/node (v26.1.0)",
                ),
                adapter(
                    "bun",
                    "Bun",
                    "JavaScript, TypeScript",
                    false,
                    "Install Bun from bun.sh.",
                ),
            ])
        }
        "debug_threads" => ok(vec![DebugThread {
            id: 1,
            name: "main".to_owned(),
        }]),
        "debug_stack" => {
            let line = DEBUG_LINE.with(std::cell::Cell::get);
            ok(vec![
                frame(line),
                StackFrame {
                    id: 2,
                    name: "hadron::main".to_owned(),
                    path: Some(format!("{}/src/main.rs", data::ROOT)),
                    line: 37,
                    col: 4,
                    subtle: false,
                },
                StackFrame {
                    id: 3,
                    name: "core::ops::function::FnOnce::call_once".to_owned(),
                    path: None,
                    line: 0,
                    col: 0,
                    subtle: true,
                },
                StackFrame {
                    id: 4,
                    name: "std::rt::lang_start".to_owned(),
                    path: None,
                    line: 0,
                    col: 0,
                    subtle: true,
                },
            ])
        }
        "debug_scopes" => ok(vec![
            Scope {
                name: "Locals".to_owned(),
                variables_ref: 100,
                expensive: false,
            },
            Scope {
                name: "Statics".to_owned(),
                variables_ref: 200,
                expensive: false,
            },
            Scope {
                name: "Registers".to_owned(),
                variables_ref: 300,
                expensive: true,
            },
        ]),
        "debug_variables" => ok(match args.get("variables_ref").and_then(Value::as_i64) {
            Some(100) => vec![
                variable(
                    "self",
                    "Hadron { name: \"proton\", quarks: Vec(3) }",
                    "&hadron::Hadron",
                    101,
                ),
                variable("total", "3", "i32", 0),
                variable("label", "\"proton\"", "&str", 0),
            ],
            Some(101) => vec![
                variable("name", "\"proton\"", "&'static str", 0),
                variable(
                    "quarks",
                    "Vec(3)",
                    "alloc::vec::Vec<hadron::flavor::Flavor>",
                    102,
                ),
            ],
            Some(102) => vec![
                variable("[0]", "Up", "hadron::flavor::Flavor", 0),
                variable("[1]", "Up", "hadron::flavor::Flavor", 0),
                variable("[2]", "Down", "hadron::flavor::Flavor", 0),
            ],
            Some(200) => vec![variable("ELEMENTARY_CHARGE", "1.602176634e-19", "f64", 0)],
            _ => Vec::new(),
        }),
        "debug_evaluate" => {
            let expression = text(args, "expression");
            ok(EvalResult {
                result: match expression.as_str() {
                    "self.quarks.len()" => "3".to_owned(),
                    "total" => "3".to_owned(),
                    other => format!("{} = 3", other.trim()),
                },
                type_name: Some("usize".to_owned()),
                variables_ref: 0,
            })
        }
        "debug_step_over" | "debug_step_into" | "debug_step_out" => {
            debug_event(DebugEvent::Running { thread: Some(1) });
            let next = DEBUG_LINE.with(std::cell::Cell::get) + 1;
            later(160, move || debug_stop("step", next.min(23)));
            ok(())
        }
        "debug_resume" => {
            debug_event(DebugEvent::Running { thread: Some(1) });
            later(500, || {
                debug_event(DebugEvent::Output {
                    category: OutputCategory::Stdout,
                    text: "A proton has 3 quarks and charge 3/3\n".to_owned(),
                });
                debug_event(DebugEvent::Exited { code: Some(0) });
                debug_event(DebugEvent::Ended);
            });
            ok(())
        }
        "debug_stop" => {
            debug_event(DebugEvent::Ended);
            ok(())
        }
        "debug_pause" | "debug_send_input" => ok(()),
        "ai_providers" => ok(providers()),
        "ai_presets" => ok(presets()),
        "ai_agents" | "ai_detect_agents" => ok(agents()),
        "ai_agent_commands" => ok(vec![
            quark_protocol::ai::AiCommand {
                name: "review".to_owned(),
                description: "Review the changes of this branch".to_owned(),
                hint: None,
            },
            quark_protocol::ai::AiCommand {
                name: "compact".to_owned(),
                description: "Make room in the context".to_owned(),
                hint: Some("what to keep".to_owned()),
            },
        ]),
        "ai_choose" => ok(()),
        "ai_models" => ok(providers()
            .into_iter()
            .find(|provider| provider.id == text(args, "id"))
            .map(|provider| provider.models)
            .unwrap_or_default()),
        "ai_probe_provider" => ok(ProviderProbe {
            ok: true,
            message: "Connected. 2 models are available.".to_owned(),
            models: Vec::new(),
            latency_ms: Some(182),
        }),
        "ai_sessions" => ok(vec![
            AiSessionSummary {
                id: "older-1".to_owned(),
                title: "Plot the masses on a log scale".to_owned(),
                updated_ms: (js_sys::Date::now() - 5.0 * 3_600_000.0) as u64,
                message_count: 6,
                provider_id: Some("ollama".to_owned()),
                model: Some("qwen3-coder:30b".to_owned()),
            },
            AiSessionSummary {
                id: "older-2".to_owned(),
                title: "Why does the census miss strange quarks?".to_owned(),
                updated_ms: (js_sys::Date::now() - 30.0 * 3_600_000.0) as u64,
                message_count: 11,
                provider_id: Some("moonshot".to_owned()),
                model: Some("kimi-k3".to_owned()),
            },
        ]),
        "ai_create_session" | "ai_session" => ok(AiSession {
            id: CHAT.to_owned(),
            title: "New chat".to_owned(),
            created_ms: 0,
            updated_ms: 0,
            workspace: None,
            provider_id: None,
            model: None,
            mode: AiMode::Agent,
            messages: Vec::new(),
            usage: TokenUsage::default(),
            checkpoints: Vec::new(),
            goal: None,
            queued: Vec::new(),
            interrupted: false,
        }),
        "ai_send" => {
            let said = args
                .get("request")
                .and_then(|request| request.get("text"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            play_chat(said);
            ok(())
        }
        "ai_decide" => {
            ai(AiEvent::ToolStatus {
                call_id: "c2".to_owned(),
                status: ToolStatus::Running,
            });
            later(300, || {
                ai(AiEvent::ToolResult {
                    call_id: "c2".to_owned(),
                    status: ToolStatus::Done,
                    result: ToolResult {
                        ok: true,
                        output: "Edited src/main.rs (+3 \u{2212}1).".to_owned(),
                        diff: Some(EDIT_DIFF.replace("\\n", "\n").replace("\\\"", "\"")),
                        paths: vec![format!("{}/src/main.rs", data::ROOT)],
                    },
                });
                ai(AiEvent::Checkpoints {
                    checkpoints: vec![demo_checkpoint(false)],
                });
                ai(AiEvent::MessageFinished {
                    message_id: "a2".to_owned(),
                    usage: Some(TokenUsage {
                        input: 2480,
                        output: 212,
                        cached: 2140,
                        reasoning: 0,
                    }),
                });
                ai(AiEvent::MessageStarted {
                    message_id: "a3".to_owned(),
                    model: "kimi-k3".to_owned(),
                });
            });
            let done = stream_text(
                "a3",
                "Done. The check runs in debug builds only, so release builds pay nothing for it. Run the tests to confirm nothing else changed.",
                420,
            );
            later(done + 40, || {
                ai(AiEvent::MessageFinished {
                    message_id: "a3".to_owned(),
                    usage: Some(TokenUsage {
                        input: 2710,
                        output: 41,
                        cached: 2480,
                        reasoning: 0,
                    }),
                });
                ai(AiEvent::TurnFinished {
                    reason: quark_protocol::ai::StopReason::Complete,
                    error: None,
                    next: false,
                });
            });
            ok(())
        }
        "ai_skills" => ok(skills()),
        "ai_create_skill" => ok(format!(
            "{}/.quark/skills/{}/SKILL.md",
            data::ROOT,
            text(args, "name")
        )),
        "ai_undo_changes" | "ai_redo_changes" => {
            let point = demo_checkpoint(command == "ai_undo_changes");
            ai(AiEvent::Checkpoints {
                checkpoints: vec![point.clone()],
            });
            ok(point)
        }
        "ai_mcp_servers" => ok(mcp_overview()),
        "ai_mcp_save" | "ai_mcp_remove" | "ai_mcp_set_enabled" | "ai_mcp_restart"
        | "ai_set_approval" => ok(()),
        "ai_mcp_trust" => {
            MCP_TRUSTED.with(|trusted| trusted.set(true));
            emit(events::AI_MCP_CHANGED, &Value::Null);
            ok(())
        }
        "ai_save_provider" => ok(providers().remove(0)),
        "ai_delete_provider" | "ai_delete_session" | "ai_rename_session" | "ai_sign_out"
        | "ai_cancel" | "ai_cancel_sign_in" | "ai_retry" | "ai_commit_message_cancel"
        | "ai_resume" | "ai_steer" | "ai_unqueue" | "ai_answer" | "ai_clear_goal" => ok(()),
        "ai_commit_message" => ok(
            "Show the area of every shape\n\nThe list printed names only. Each line now carries the area too,\nand the total follows at the end."
                .to_owned(),
        ),
        "ai_sign_in" => ok("https://auth.openai.com/api/accounts/authorize".to_owned()),
        "lang_runnables" => {
            if !text(args, "path").ends_with("src/main.rs") {
                return ok(Vec::<Value>::new());
            }
            let runnable = |label: &str, kind: &str, line: u32, cargo: &[&str], debug: bool| {
                serde_json::json!({
                    "label": label,
                    "kind": kind,
                    "range": { "start": { "line": line, "col": 0 }, "end": { "line": line, "col": 0 } },
                    "task": {
                        "id": format!("lens:{line}"),
                        "label": label,
                        "detail": format!("cargo {}", cargo.join(" ")),
                        "kind": if kind == "test" { "test" } else { "run" },
                        "program": "cargo",
                        "args": cargo,
                        "cwd": data::ROOT,
                        "source": "cargo",
                        "debug": debug.then(|| serde_json::json!({ "name": label, "program": "hadron" })),
                    },
                })
            };
            ok(vec![
                runnable("hadron", "run", 34, &["run", "--bin", "hadron"], true),
                runnable("tests", "test", 42, &["test", "tests::"], false),
                runnable(
                    "a_proton_has_charge_one",
                    "test",
                    46,
                    &["test", "tests::a_proton_has_charge_one"],
                    true,
                ),
            ])
        }
        "lang_document_symbols" => {
            if text(args, "path").ends_with(".rs") {
                ok(symbols())
            } else {
                ok(Vec::<DocSymbol>::new())
            }
        }
        "git_blame" => {
            let path = text(args, "path");
            let lines = data::FILES
                .iter()
                .find(|(name, _)| path.ends_with(name))
                .map_or(0, |(_, text)| text.lines().count());
            const DAY: u64 = 86_400_000;
            let commits = [
                (
                    "9f3c2ab81d",
                    "Ada Lovelace",
                    3 * DAY,
                    "Count quarks by flavour",
                ),
                ("41be07c2e5", "Grace Hopper", 11 * DAY, "Start hadron"),
                (
                    "c08d1f6a37",
                    "Ada Lovelace",
                    40 * DAY,
                    "Describe charge in thirds",
                ),
            ];
            let now = js_sys::Date::now() as u64;
            let blame: Vec<BlameLine> = (0..lines)
                .map(|line| {
                    let (commit, author, ago, summary) = commits[(line / 9) % commits.len()];
                    BlameLine {
                        line: line as u32,
                        commit: commit.to_owned(),
                        author: author.to_owned(),
                        time_ms: now.saturating_sub(ago),
                        summary: summary.to_owned(),
                    }
                })
                .collect();
            ok(blame)
        }
        "lang_inlay_hints" => {
            // The types rust-analyzer would write into the sample program.
            let hints: Vec<InlayHint> = if text(args, "path").ends_with("src/main.rs") {
                [
                    (22, 37, ": &Flavor"),
                    (26, 22, ": HashMap<Flavor, usize>"),
                    (27, 17, ": &Flavor"),
                    (35, 14, ": Hadron"),
                    (38, 14, ": i32"),
                ]
                .into_iter()
                .map(|(line, col, label)| InlayHint {
                    pos: Pos::new(line, col),
                    label: label.to_owned(),
                    kind: InlayKind::Type,
                    pad_left: false,
                    pad_right: false,
                })
                .collect()
            } else {
                Vec::new()
            };
            ok(hints)
        }
        _ => None,
    }
}
