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
    /// A coding agent that runs in its own harness (Claude Code, Codex …):
    /// a program Quark starts and speaks to through the Agent Client
    /// Protocol. The harness has its own tools, sign-in and settings; Quark
    /// shows what it does and passes on what it asks.
    Agent,
}

impl ProviderKind {
    pub fn label(self) -> &'static str {
        match self {
            ProviderKind::OpenAiCompatible => "OpenAI-compatible",
            ProviderKind::Ollama => "Ollama",
            ProviderKind::ChatGpt => "ChatGPT sign-in",
            ProviderKind::Agent => "Agent (ACP)",
        }
    }

    /// Whether the provider is a program with a harness of its own rather
    /// than a server that is asked for completions.
    pub fn is_agent(self) -> bool {
        self == ProviderKind::Agent
    }
}

/// The preset of the agent that runs Claude Code.
pub const AGENT_CLAUDE: &str = "claude-code";
/// The preset of the agent that runs Codex.
pub const AGENT_CODEX: &str = "codex";
/// The preset of the agent that runs OpenCode.
pub const AGENT_OPENCODE: &str = "opencode";
/// The preset of the agent that runs Pi.
pub const AGENT_PI: &str = "pi";
/// The preset of the agent that runs Oh My Pi.
pub const AGENT_OH_MY_PI: &str = "oh-my-pi";
/// The model an agent is asked for when the choice is left to it.
pub const AGENT_DEFAULT_MODEL: &str = "default";
/// What the names of an agent's tool calls begin with: `agent_read`,
/// `agent_edit`, `agent_execute` … The harness has tools of its own, of which
/// Quark knows the kind and a title.
pub const AGENT_TOOL_PREFIX: &str = "agent_";
/// The name under which an agent's plan (its list of steps) is shown.
pub const AGENT_PLAN_TOOL: &str = "agent_plan";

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
    /// For an agent: the command line that starts it. Empty means the usual
    /// way for its preset (see [`AgentStatus::launch`]).
    #[serde(default)]
    pub command: String,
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
    /// For an agent: the command line that starts it; empty for the usual
    /// way of its preset.
    #[serde(default)]
    pub command: String,
}

/// A coding agent Quark knows how to start (Claude Code, Codex, OpenCode …),
/// and what was found of it on this machine.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct AgentStatus {
    /// The id of its preset: [`AGENT_CLAUDE`], [`AGENT_CODEX`] …
    pub id: String,
    pub name: String,
    /// The harness's own program (`claude`, `codex`) where it was found.
    #[serde(default)]
    pub program: Option<String>,
    /// What that program says its version is.
    #[serde(default)]
    pub version: Option<String>,
    /// The command line Quark starts the agent with, when it can.
    #[serde(default)]
    pub launch: Option<String>,
    /// Why it cannot be started, and what to install.
    #[serde(default)]
    pub problem: Option<String>,
    /// What the user should know before using it, where there is something:
    /// that it acts without asking.
    #[serde(default)]
    pub note: Option<String>,
    /// The provider that uses this agent, when there is one.
    #[serde(default)]
    pub provider_id: Option<String>,
}

impl AgentStatus {
    /// Whether the harness, or the program that speaks for it, is on this
    /// machine.
    pub fn found(&self) -> bool {
        self.program.is_some() || self.launch.is_some()
    }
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
    /// The call is a question to the user, who has not answered yet.
    AwaitingAnswer,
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

/// The tool with which the assistant puts questions to the user.
pub const ASK_TOOL: &str = "ask_user";

/// The most questions one call may put, and the most options one question
/// may offer.
pub const MAX_QUESTIONS: usize = 4;
pub const MAX_OPTIONS: usize = 6;

/// One of the answers a question offers.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct AiQuestionOption {
    /// The answer itself, in a few words.
    pub label: String,
    /// What choosing it means.
    #[serde(default)]
    pub description: String,
}

/// A question the assistant puts to the user with [`ASK_TOOL`]. Whatever
/// options it offers, the user can always write an answer of their own.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct AiQuestion {
    pub question: String,
    /// A word or two naming what is being decided: "Database".
    #[serde(default)]
    pub header: String,
    #[serde(default)]
    pub options: Vec<AiQuestionOption>,
    /// More than one option may be chosen.
    #[serde(default)]
    pub multi_select: bool,
}

impl AiQuestion {
    /// The questions in the arguments of an [`ASK_TOOL`] call, tidied: no
    /// empty questions, labels or duplicates, and no more of anything than
    /// can be shown. `Err` says what is wrong, in words for the model.
    pub fn parse_all(args: &str) -> std::result::Result<Vec<AiQuestion>, String> {
        #[derive(Deserialize)]
        struct Asked {
            #[serde(default)]
            questions: Vec<AiQuestion>,
        }
        let asked: Asked = serde_json::from_str(args)
            .map_err(|error| format!("The arguments are not what `{ASK_TOOL}` takes: {error}."))?;
        let mut questions = Vec::new();
        for mut question in asked.questions.into_iter().take(MAX_QUESTIONS) {
            question.question = question.question.trim().to_owned();
            question.header = question.header.trim().to_owned();
            if question.question.is_empty() {
                continue;
            }
            let mut options: Vec<AiQuestionOption> = Vec::new();
            for mut option in question.options.drain(..) {
                option.label = option.label.trim().to_owned();
                option.description = option.description.trim().to_owned();
                // The user can always write another answer: an option that
                // stands for that would be there twice.
                let other = matches!(
                    option.label.to_lowercase().as_str(),
                    "other" | "other…" | "other..." | "something else" | "none of the above"
                );
                if option.label.is_empty()
                    || other
                    || options.iter().any(|known| known.label == option.label)
                {
                    continue;
                }
                options.push(option);
            }
            options.truncate(MAX_OPTIONS);
            question.options = options;
            questions.push(question);
        }
        if questions.is_empty() {
            return Err(format!(
                "`{ASK_TOOL}` needs at least one question: \"questions\": [{{\"question\": …, \"options\": [{{\"label\": …}}]}}]."
            ));
        }
        Ok(questions)
    }
}

/// How far an answer to an agent's request reaches.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChoiceKind {
    /// Yes, this once.
    #[default]
    AllowOnce,
    /// Yes, and the agent need not ask for the like again.
    AllowAlways,
    /// No, this once.
    RejectOnce,
    /// No, and the agent need not ask for the like again.
    RejectAlways,
}

impl ChoiceKind {
    pub fn allows(self) -> bool {
        matches!(self, ChoiceKind::AllowOnce | ChoiceKind::AllowAlways)
    }
}

/// One of the answers an agent offers when it asks before acting. The
/// words are the agent's own.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct AiChoice {
    pub id: String,
    pub label: String,
    #[serde(default)]
    pub kind: ChoiceKind,
}

/// A command of an agent's harness, called with a slash at the start of a
/// message: `/review`, `/compact` …
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct AiCommand {
    /// The command without its slash.
    pub name: String,
    #[serde(default)]
    pub description: String,
    /// What to write after it, when it takes something.
    #[serde(default)]
    pub hint: Option<String>,
}

/// What the user answered to one question: the options they chose and what
/// they wrote themselves. Both empty: the question was passed over.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct AiAnswer {
    #[serde(default)]
    pub chosen: Vec<String>,
    #[serde(default)]
    pub other: String,
}

impl AiAnswer {
    /// Whether the question was passed over.
    pub fn is_empty(&self) -> bool {
        self.chosen.is_empty() && self.other.trim().is_empty()
    }

    /// The answer in one line, for the model and for the transcript.
    pub fn line(&self) -> String {
        let mut parts: Vec<String> = self.chosen.clone();
        let other = self.other.trim();
        if !other.is_empty() {
            parts.push(other.to_owned());
        }
        if parts.is_empty() {
            "(no answer)".to_owned()
        } else {
            parts.join("; ")
        }
    }
}

/// How the work on a goal stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GoalState {
    /// The assistant is sent back to work until the goal is met.
    #[default]
    Active,
    /// The assistant has said the goal is met, and with what.
    Met,
    /// The assistant has said the goal cannot be met, and why.
    Blocked,
    /// The work stopped short: the user stopped it, a request failed, or it
    /// went on for too many rounds. The next message takes it up again.
    Paused,
}

/// What a conversation works towards until it is done, set with `/goal`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct AiGoal {
    /// What has to be true for the work to be done, in the user's words.
    pub text: String,
    #[serde(default)]
    pub state: GoalState,
    /// How many times the assistant was sent back to work on it.
    #[serde(default)]
    pub rounds: u32,
    /// What the assistant gave as proof, why it gave up, or why the work
    /// paused.
    #[serde(default)]
    pub note: String,
}

/// A message that waits its turn: sent while the assistant was working.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AiQueued {
    pub id: String,
    pub text: String,
    /// How many things the message brings along.
    #[serde(default)]
    pub attachments: u32,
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
    /// The conversation was made shorter for the model at this point.
    Compaction {
        compaction: AiCompaction,
    },
}

/// The conversation outgrew the model's context window and was made shorter
/// for the model. The user keeps all of it.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct AiCompaction {
    /// Its identity within the message: what is told later about the same
    /// one takes the place of what was told before.
    pub id: String,
    pub state: CompactionState,
    /// The summary the model goes on with, or why it failed. Often empty:
    /// not every agent tells.
    #[serde(default)]
    pub text: String,
    /// For [`CompactionState::Shortened`]: how many messages and results of
    /// tools the model no longer gets.
    #[serde(default)]
    pub left_out: u32,
}

/// How far making a conversation shorter has come.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CompactionState {
    /// An agent is summing the conversation up; it can take a minute.
    Running,
    /// The model goes on with a summary.
    #[default]
    Done,
    /// The oldest parts are left out, without a summary: what Quark's own
    /// harness does.
    Shortened,
    Failed,
    Cancelled,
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
    /// A message Quark wrote in the user's place: what sends the assistant
    /// back to work on a goal.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub automatic: bool,
}

/// The files the assistant's tools changed while answering one message, kept
/// as they were before so that the changes can be undone.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AiCheckpoint {
    /// The user message the turn began with.
    pub turn: String,
    /// The files that were changed, created, moved or deleted: absolute
    /// paths, in the order they were first touched.
    pub files: Vec<String>,
    /// The changes have been undone, and can be brought back.
    #[serde(default)]
    pub undone: bool,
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
    /// What the assistant changed, turn by turn, oldest first. The turns
    /// that are undone are always the latest ones.
    #[serde(default)]
    pub checkpoints: Vec<AiCheckpoint>,
    /// What the conversation works towards, when a goal was set.
    #[serde(default)]
    pub goal: Option<AiGoal>,
    /// The messages that wait for the assistant to finish. Told with the
    /// session as it is now, never stored: in a session on disk the list is
    /// empty, and an empty list is not written.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub queued: Vec<AiQueued>,
    /// A turn was under way when Quark was closed, and nothing has taken it
    /// up since. Told with the session as well, and not stored either.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub interrupted: bool,
}

impl AiSession {
    /// The turn whose changes "Undo" would take back: the latest one that
    /// is not undone.
    pub fn undoable(&self) -> Option<&AiCheckpoint> {
        self.checkpoints.iter().rev().find(|point| !point.undone)
    }

    /// The turn whose changes "Redo" would bring back: the earliest one
    /// that is undone.
    pub fn redoable(&self) -> Option<&AiCheckpoint> {
        self.checkpoints.iter().find(|point| point.undone)
    }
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

/// A request to write the message of the commit the user is about to make.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AiCommitRequest {
    pub provider_id: String,
    pub model: String,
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
    /// The conversation is being made shorter for the model, or has been:
    /// an [`AiPart::Compaction`] that is new or takes the place of the one
    /// with its id.
    Compaction {
        message_id: String,
        compaction: AiCompaction,
    },
    MessageFinished {
        message_id: String,
        #[serde(default)]
        usage: Option<TokenUsage>,
    },
    TitleChanged {
        title: String,
    },
    /// Messages were taken out of the conversation: the answers that
    /// failed, when the user asks to try again.
    MessagesRemoved {
        message_ids: Vec<String>,
    },
    /// What can be undone changed: a tool changed a file, or changes were
    /// undone or brought back.
    Checkpoints {
        checkpoints: Vec<AiCheckpoint>,
    },
    /// The goal of the conversation was set, changed or dropped.
    Goal {
        #[serde(default)]
        goal: Option<AiGoal>,
    },
    /// The messages that wait their turn, as they stand now.
    Queue {
        queued: Vec<AiQueued>,
    },
    /// An agent asks before it acts, and these are the answers it offers
    /// for the call that waits. Without this event a waiting call takes the
    /// three answers of [`ToolDecision`].
    Choices {
        call_id: String,
        choices: Vec<AiChoice>,
    },
    /// The turn is over. With `next` another one follows at once (a
    /// message that waited, or more work on a goal); without it the session
    /// is idle again.
    TurnFinished {
        reason: StopReason,
        #[serde(default)]
        error: Option<String>,
        #[serde(default)]
        next: bool,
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn questions_are_tidied_before_they_are_asked() {
        let asked = AiQuestion::parse_all(
            r#"{"questions": [
                {"question": " Which database? ", "header": " Database ", "options": [
                    {"label": "SQLite", "description": " One file. "},
                    {"label": "SQLite"},
                    {"label": "  "},
                    {"label": "Other"},
                    {"label": "Postgres"}
                ]},
                {"question": "   ", "options": [{"label": "A"}]},
                {"question": "Anything else?", "multi_select": true}
            ]}"#,
        )
        .unwrap();
        assert_eq!(asked.len(), 2, "a question without words is none");
        assert_eq!(asked[0].question, "Which database?");
        assert_eq!(asked[0].header, "Database");
        let labels: Vec<&str> = asked[0]
            .options
            .iter()
            .map(|option| option.label.as_str())
            .collect();
        // No empty label, nothing twice, and no option for what the field
        // that is always there is for.
        assert_eq!(labels, ["SQLite", "Postgres"]);
        assert_eq!(asked[0].options[0].description, "One file.");
        // A question may come without options: it is answered in words.
        assert!(asked[1].options.is_empty() && asked[1].multi_select);

        // No more than can be shown.
        let many: Vec<serde_json::Value> = (0..9)
            .map(|n| serde_json::json!({ "question": format!("Q{n}?"), "options": (0..9).map(|m| serde_json::json!({ "label": format!("o{m}") })).collect::<Vec<_>>() }))
            .collect();
        let asked =
            AiQuestion::parse_all(&serde_json::json!({ "questions": many }).to_string()).unwrap();
        assert_eq!(asked.len(), MAX_QUESTIONS);
        assert_eq!(asked[0].options.len(), MAX_OPTIONS);

        // What is wrong is said in words the model can act on.
        assert!(
            AiQuestion::parse_all("{}")
                .unwrap_err()
                .contains("at least one question")
        );
        assert!(
            AiQuestion::parse_all("[1]")
                .unwrap_err()
                .contains("ask_user")
        );
    }

    #[test]
    fn an_answer_is_what_was_chosen_and_what_was_written() {
        let answer = AiAnswer {
            chosen: vec!["Search".into(), "Tags".into()],
            other: "  and an export ".into(),
        };
        assert_eq!(answer.line(), "Search; Tags; and an export");
        assert!(!answer.is_empty());
        let passed_over = AiAnswer {
            chosen: Vec::new(),
            other: "  ".into(),
        };
        assert!(passed_over.is_empty());
        assert_eq!(passed_over.line(), "(no answer)");
    }

    #[test]
    fn sessions_stored_before_goals_and_queues_still_load() {
        let old = r#"{"id":"s1","title":"T","created_ms":1,"updated_ms":2,"messages":[
            {"id":"m1","role":"user","parts":[{"type":"text","text":"hi"}],"created_ms":1}]}"#;
        let session: AiSession = serde_json::from_str(old).unwrap();
        assert!(session.goal.is_none() && session.queued.is_empty() && !session.interrupted);
        assert!(!session.messages[0].automatic);
        // What is only told with a session leaves no trace in a file
        // while there is nothing to tell…
        let written = serde_json::to_string(&session).unwrap();
        assert!(
            !written.contains("interrupted") && !written.contains("queued"),
            "{written}"
        );
        assert!(!written.contains("automatic"), "{written}");
        // …and reaches the interface when there is.
        let mut session = session;
        session.interrupted = true;
        session.queued.push(AiQueued {
            id: "q1".into(),
            text: "later".into(),
            attachments: 0,
        });
        let told: AiSession =
            serde_json::from_str(&serde_json::to_string(&session).unwrap()).unwrap();
        assert!(told.interrupted);
        assert_eq!(told.queued.len(), 1);
    }
}
