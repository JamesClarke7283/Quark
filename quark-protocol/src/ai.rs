// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! The AI assistant: providers, models, sessions and streaming events.
//!
//! All logic lives in the `quark-ai` crate; these are only the shapes that
//! cross the IPC bridge.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::Range;

// ---------------------------------------------------------------------------
// Providers
// ---------------------------------------------------------------------------

/// The protocol family a provider speaks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderKind {
    /// Any server implementing the OpenAI HTTP API (OpenAI itself, OpenRouter,
    /// Moonshot/Kimi, DeepSeek, Groq, LM Studio, vLLM, llama.cpp …).
    #[default]
    OpenAiCompatible,
    /// An Ollama server, spoken to through its native API.
    Ollama,
    /// OpenAI through "Sign in with ChatGPT" (the Codex OAuth flow): no API
    /// key, usage is billed to the user's ChatGPT plan.
    ChatGpt,
}

impl ProviderKind {
    pub fn label(self) -> &'static str {
        match self {
            ProviderKind::OpenAiCompatible => "OpenAI-compatible",
            ProviderKind::Ollama => "Ollama",
            ProviderKind::ChatGpt => "ChatGPT sign-in",
        }
    }
}

/// Which OpenAI endpoint family to use for generation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WireApi {
    /// `POST /chat/completions` — understood by every compatible server.
    #[default]
    ChatCompletions,
    /// `POST /responses` — OpenAI's newer API, required for ChatGPT sign-in.
    Responses,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ModelInfo {
    pub id: String,
    /// Display name; equals `id` when the provider has none.
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub context_window: Option<u32>,
    #[serde(default)]
    pub max_output: Option<u32>,
    #[serde(default = "yes")]
    pub tools: bool,
    #[serde(default)]
    pub reasoning: bool,
    #[serde(default)]
    pub vision: bool,
    /// Reasoning effort levels the model accepts, weakest first.
    #[serde(default)]
    pub efforts: Vec<String>,
}

fn yes() -> bool {
    true
}

impl ModelInfo {
    pub fn display(&self) -> &str {
        if self.name.is_empty() {
            &self.id
        } else {
            &self.name
        }
    }
}

/// A ready-made provider definition imported from opencode's model catalogue.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ProviderPreset {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub kind: ProviderKind,
    pub base_url: String,
    /// Environment variables that conventionally hold the API key.
    #[serde(default)]
    pub env: Vec<String>,
    /// Documentation URL.
    #[serde(default)]
    pub doc: Option<String>,
    #[serde(default)]
    pub wire_api: WireApi,
    /// True for local servers that need no key (Ollama, LM Studio …).
    #[serde(default)]
    pub local: bool,
    /// Lower is more prominent in the "Add provider" list; `None` sorts last.
    #[serde(default)]
    pub rank: Option<u32>,
    #[serde(default)]
    pub models: Vec<ModelInfo>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AuthState {
    /// Local server, or nothing configured yet.
    None,
    /// A key is stored (or found in the environment variable named in
    /// `ProviderConfig::api_key_env`).
    ApiKey {
        /// Where the key comes from: `stored` or `env`.
        source: String,
    },
    /// Signed in through OAuth.
    SignedIn {
        #[serde(default)]
        account: Option<String>,
        #[serde(default)]
        expires_ms: Option<u64>,
    },
    /// OAuth provider that still needs the user to sign in.
    SignedOut,
}

/// A provider as configured by the user. Secrets never leave the backend.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderConfig {
    pub id: String,
    pub name: String,
    pub kind: ProviderKind,
    pub base_url: String,
    #[serde(default)]
    pub wire_api: WireApi,
    /// Name of an environment variable to read the key from when none is
    /// stored.
    #[serde(default)]
    pub api_key_env: Option<String>,
    pub auth: AuthState,
    /// Extra HTTP headers sent with every request.
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    #[serde(default)]
    pub preset_id: Option<String>,
    #[serde(default = "yes")]
    pub enabled: bool,
    #[serde(default)]
    pub models: Vec<ModelInfo>,
    #[serde(default)]
    pub default_model: Option<String>,
}

/// Create or update a provider.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ProviderInput {
    /// `None` creates a new provider.
    #[serde(default)]
    pub id: Option<String>,
    pub name: String,
    #[serde(default)]
    pub kind: ProviderKind,
    #[serde(default)]
    pub base_url: String,
    #[serde(default)]
    pub wire_api: WireApi,
    /// `None` keeps the stored key, `Some("")` removes it.
    #[serde(default)]
    pub api_key: Option<String>,
    #[serde(default)]
    pub api_key_env: Option<String>,
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    #[serde(default)]
    pub preset_id: Option<String>,
    #[serde(default = "yes")]
    pub enabled: bool,
    /// Models to offer. Empty means "ask the server".
    #[serde(default)]
    pub models: Vec<ModelInfo>,
    #[serde(default)]
    pub default_model: Option<String>,
}

/// Result of probing a provider.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderProbe {
    pub ok: bool,
    pub message: String,
    #[serde(default)]
    pub models: Vec<ModelInfo>,
    #[serde(default)]
    pub latency_ms: Option<u32>,
}

/// Payload of [`crate::events::AI_OAUTH`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum OAuthProgress {
    /// The browser was opened on `url`; waiting for the user.
    Waiting { provider_id: String, url: String },
    Success {
        provider_id: String,
        #[serde(default)]
        account: Option<String>,
    },
    Failed {
        provider_id: String,
        message: String,
    },
}

// ---------------------------------------------------------------------------
// Sessions
// ---------------------------------------------------------------------------

/// How much the assistant may do on its own.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AiMode {
    /// Conversation only: no tools.
    Ask,
    /// May read the workspace, edit files, run commands and drive the
    /// browser, subject to the approval policy.
    #[default]
    Agent,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalPolicy {
    /// Ask before every edit, command or browser action.
    #[default]
    Ask,
    /// Apply file edits without asking; still ask before running commands.
    AutoEdit,
    /// Never ask: "YOLO mode". Everything the assistant wants to do is
    /// accepted as it comes: edits, commands, the browser, the tools of MCP
    /// servers, connecting a new server.
    #[serde(alias = "yolo")]
    Auto,
}

impl ApprovalPolicy {
    /// Whether the assistant acts without ever asking.
    pub fn is_yolo(self) -> bool {
        self == ApprovalPolicy::Auto
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AiRole {
    User,
    Assistant,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct TokenUsage {
    #[serde(default)]
    pub input: u64,
    #[serde(default)]
    pub output: u64,
    #[serde(default)]
    pub cached: u64,
    #[serde(default)]
    pub reasoning: u64,
}

impl TokenUsage {
    pub fn add(&mut self, other: TokenUsage) {
        self.input += other.input;
        self.output += other.output;
        self.cached += other.cached;
        self.reasoning += other.reasoning;
    }
    pub fn total(&self) -> u64 {
        self.input + self.output
    }
}

/// Context the user attached to a message.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AiAttachment {
    /// A whole file, read by the backend when the message is sent.
    File { path: String },
    /// A selection from an editor.
    Selection {
        path: String,
        range: Range,
        text: String,
    },
    /// The current problems of a file.
    Diagnostics { path: String, text: String },
    /// Arbitrary pasted text with a label (terminal output, a stack trace …).
    Text { label: String, text: String },
    /// A folder named with `@` in the message: the backend attaches a listing
    /// of what it contains.
    Folder { path: String },
    /// A skill called with `$name` in the message: the backend attaches its
    /// instructions.
    Skill { name: String },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolStatus {
    /// Arguments are still streaming in.
    Pending,
    AwaitingApproval,
    Running,
    Done,
    Failed,
    Denied,
}

impl ToolStatus {
    pub fn is_final(self) -> bool {
        matches!(
            self,
            ToolStatus::Done | ToolStatus::Failed | ToolStatus::Denied
        )
    }
}

/// What a tool produced, shaped for display. The full output goes back to the
/// model; `output` here may be shortened.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ToolResult {
    pub ok: bool,
    #[serde(default)]
    pub output: String,
    /// For file edits: a unified diff of the change.
    #[serde(default)]
    pub diff: Option<String>,
    /// Files the tool touched, so the UI can refresh or reveal them.
    #[serde(default)]
    pub paths: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AiPart {
    Text {
        text: String,
    },
    /// The model's visible reasoning, shown collapsed.
    Reasoning {
        text: String,
    },
    Attachment {
        attachment: AiAttachment,
    },
    ToolCall {
        call_id: String,
        name: String,
        /// The raw JSON arguments.
        args: String,
        /// One human line: `Read src/main.rs`, `Run cargo test` …
        #[serde(default)]
        summary: String,
        status: ToolStatus,
        #[serde(default)]
        result: Option<ToolResult>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AiMessage {
    pub id: String,
    pub role: AiRole,
    pub parts: Vec<AiPart>,
    pub created_ms: u64,
    /// Model that produced an assistant message.
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub usage: Option<TokenUsage>,
    /// Set when generation failed or was cancelled part-way.
    #[serde(default)]
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AiSession {
    pub id: String,
    pub title: String,
    pub created_ms: u64,
    pub updated_ms: u64,
    /// Workspace root the session belongs to.
    #[serde(default)]
    pub workspace: Option<String>,
    #[serde(default)]
    pub provider_id: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub mode: AiMode,
    #[serde(default)]
    pub messages: Vec<AiMessage>,
    #[serde(default)]
    pub usage: TokenUsage,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AiSessionSummary {
    pub id: String,
    pub title: String,
    pub updated_ms: u64,
    pub message_count: u32,
    #[serde(default)]
    pub provider_id: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct AiSendRequest {
    pub session_id: String,
    pub text: String,
    #[serde(default)]
    pub attachments: Vec<AiAttachment>,
    pub provider_id: String,
    pub model: String,
    #[serde(default)]
    pub mode: AiMode,
    #[serde(default)]
    pub approval: ApprovalPolicy,
    /// Reasoning effort, when the model supports it.
    #[serde(default)]
    pub effort: Option<String>,
    /// What the user is looking at, so the assistant can resolve "this file".
    #[serde(default)]
    pub active_file: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolDecision {
    AllowOnce,
    /// Allow this tool for the rest of the session.
    AllowSession,
    Deny,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StopReason {
    /// The model finished its answer.
    Complete,
    /// The output limit was reached.
    Length,
    Cancelled,
    Error,
}

/// Payload of [`crate::events::AI_EVENT`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AiEventEnvelope {
    pub session_id: String,
    pub event: AiEvent,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AiEvent {
    /// The user's message was recorded.
    UserMessage {
        message: AiMessage,
    },
    /// A new assistant message begins. One user turn can produce several
    /// (one per model round-trip while tools are being called).
    MessageStarted {
        message_id: String,
        model: String,
    },
    TextDelta {
        message_id: String,
        text: String,
    },
    ReasoningDelta {
        message_id: String,
        text: String,
    },
    /// The model started calling a tool; arguments follow.
    ToolCallStarted {
        message_id: String,
        call_id: String,
        name: String,
    },
    /// The complete call. `status` says whether it waits for approval.
    ToolCall {
        message_id: String,
        call_id: String,
        name: String,
        args: String,
        summary: String,
        status: ToolStatus,
    },
    ToolStatus {
        call_id: String,
        status: ToolStatus,
    },
    ToolResult {
        call_id: String,
        status: ToolStatus,
        result: ToolResult,
    },
    MessageFinished {
        message_id: String,
        #[serde(default)]
        usage: Option<TokenUsage>,
    },
    TitleChanged {
        title: String,
    },
    /// The whole turn is over; the session is idle again.
    TurnFinished {
        reason: StopReason,
        #[serde(default)]
        error: Option<String>,
    },
}

/// A tool the assistant can call, for the "what can it do" list.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AiToolInfo {
    pub name: String,
    pub description: String,
    /// True when the tool changes files, runs programs or acts in the browser.
    pub mutating: bool,
}

// ---------------------------------------------------------------------------
// Skills
// ---------------------------------------------------------------------------

/// Where a skill was found.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SkillScope {
    /// In the open folder; it travels with the project.
    Workspace,
    /// In the user's own directories; available in every folder.
    #[default]
    User,
}

/// A skill: a folder with a `SKILL.md` that teaches the assistant how to do
/// one kind of task. Called with `$name` in a message, or picked up by the
/// assistant on its own when the description fits the task.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct AiSkill {
    /// What follows the `$`: lower-case letters, digits, `-`, `_`, `.` and `:`.
    pub name: String,
    /// What the skill is for and when to use it.
    pub description: String,
    /// Absolute path of its `SKILL.md`.
    pub path: String,
    #[serde(default)]
    pub scope: SkillScope,
    /// The directory it was found in, as the user would write it:
    /// `.quark/skills`, `~/.claude/skills` …
    #[serde(default)]
    pub origin: String,
}

// ---------------------------------------------------------------------------
// Model Context Protocol servers
// ---------------------------------------------------------------------------

/// Which file defines an MCP server.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Default, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum McpScope {
    /// `mcp.json` in Quark's configuration directory: available everywhere.
    #[default]
    User,
    /// `.quark/mcp.json` in the open folder.
    Workspace,
    /// `.mcp.json` in the root of the open folder, the file Claude Code
    /// reads. Quark reads it too.
    Project,
}

impl McpScope {
    /// Whether the definition comes with the folder rather than from the
    /// user, and so needs the user's word before it may start.
    pub fn is_shared(self) -> bool {
        self != McpScope::User
    }

    /// Where the server is available, in the interface's words.
    pub fn label(self) -> &'static str {
        match self {
            McpScope::User => "All folders",
            McpScope::Workspace => "This folder",
            McpScope::Project => "This folder, from .mcp.json",
        }
    }
}

/// How Quark talks to an MCP server.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum McpTransport {
    /// A program Quark starts and talks to over its standard input and output.
    #[default]
    Stdio,
    /// A server reached over Streamable HTTP.
    Http,
    /// The older HTTP+SSE transport, which Quark does not speak.
    Sse,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum McpState {
    /// Switched off (`"disabled": true`).
    Disabled,
    /// Defined by the open folder and not allowed to start yet.
    NeedsApproval,
    /// Being started or connected to.
    #[default]
    Starting,
    /// Connected; its tools are available to the assistant.
    Ready,
    /// Could not be started, or stopped unexpectedly. See `message`.
    Failed,
}

/// A tool an MCP server offers.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct McpTool {
    /// The server's own name for the tool.
    pub name: String,
    /// The name the model calls it by: `mcp__server__tool`.
    pub exposed: String,
    #[serde(default)]
    pub description: String,
    /// The server says the tool changes nothing. A hint, not a promise.
    #[serde(default)]
    pub read_only: bool,
}

/// An MCP server as configured, and how it is doing.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct McpServer {
    pub name: String,
    pub scope: McpScope,
    /// The file that defines it.
    pub file: String,
    /// Its entry under `mcpServers`, exactly as written.
    pub config: serde_json::Value,
    pub transport: McpTransport,
    /// One line that says what it is: the command line or the address.
    #[serde(default)]
    pub summary: String,
    pub enabled: bool,
    pub state: McpState,
    /// What went wrong, when `state` is `failed`.
    #[serde(default)]
    pub message: Option<String>,
    /// The last lines the server wrote to its standard error.
    #[serde(default)]
    pub log: String,
    /// The name and version the server gave for itself.
    #[serde(default)]
    pub implementation: Option<String>,
    #[serde(default)]
    pub tools: Vec<McpTool>,
    /// Another server of the same name, defined closer to the project, is
    /// used instead of this one.
    #[serde(default)]
    pub shadowed: bool,
}

/// Add an MCP server or replace its definition.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct McpServerInput {
    pub name: String,
    #[serde(default)]
    pub scope: McpScope,
    /// The entry to write under `mcpServers`, in the shape Claude uses:
    /// `{"command": …, "args": […], "env": {…}}` or
    /// `{"type": "http", "url": …, "headers": {…}}`.
    pub config: serde_json::Value,
}

/// The files MCP servers are read from, for the settings page.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct McpOverview {
    pub servers: Vec<McpServer>,
    /// `mcp.json` in Quark's configuration directory.
    pub user_file: String,
    /// `.quark/mcp.json` of the open folder, when a folder is open.
    #[serde(default)]
    pub workspace_file: Option<String>,
    /// Problems with the files themselves (a file that is not valid JSON …),
    /// one sentence each.
    #[serde(default)]
    pub problems: Vec<String>,
}
