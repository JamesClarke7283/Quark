// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! What the model is told: the system prompt, the conversation in wire form
//! and the trimming that keeps it inside the model's context window.

use std::path::Path;

use quark_protocol::ai::{
    AGENT_TOOL_PREFIX, AiAttachment, AiMessage, AiMode, AiPart, AiRole, ModelInfo, ToolStatus,
};

use crate::{
    host::ToolHost,
    instructions::Instructions,
    mcp::Snapshot,
    sessions::StoredSession,
    skills::{self, Skill},
    store::{now_ms, utc_date},
    tools::{files::tree, path::Workspace},
    wire::{ToolSpec, WireCall, WireMessage},
};

/// The most of an attached file that goes into a message.
const MAX_ATTACHED_CHARS: usize = 60_000;
/// How much of an attached folder is listed: this many levels, this many
/// entries.
const FOLDER_DEPTH: usize = 3;
const FOLDER_ENTRIES: usize = 300;
/// What a denied call tells the model, and nothing else.
pub(crate) const DECLINED: &str = "The user declined this action";
/// What replaces a tool result that had to make room.
const STUB: &str =
    "(This tool result was removed to save space. Call the tool again if you need it.)";

/// The kinds of project found in `root`, for the model's orientation.
fn project_kinds(root: &Path) -> Vec<&'static str> {
    let has = |name: &str| root.join(name).exists();
    let mut kinds = Vec::new();
    if has("Cargo.toml") {
        kinds.push("Rust (Cargo)");
    }
    if has("go.mod") {
        kinds.push("Go");
    }
    if has("pyproject.toml") || has("requirements.txt") || has("setup.py") {
        kinds.push("Python");
    }
    if has("package.json") {
        kinds.push(if has("bun.lock") || has("bun.lockb") {
            "JavaScript/TypeScript (Bun)"
        } else {
            "JavaScript/TypeScript (Node.js)"
        });
    }
    kinds
}

/// What a turn's system prompt is written from.
pub(crate) struct Situation<'a> {
    /// The open folder.
    pub root: Option<&'a Path>,
    pub mode: AiMode,
    /// Whether the model is given tools in this round.
    pub can_act: bool,
    /// What the user is looking at.
    pub active_file: Option<&'a str>,
    /// The user's standing instructions from the settings.
    pub user_instructions: &'a str,
    /// The line that ends the message of a commit the assistant makes,
    /// when the user wants the model credited.
    pub co_author: Option<&'a str>,
    /// What the conversation works towards, while that is not done.
    pub goal: Option<&'a str>,
    /// The skills there are.
    pub skills: &'a [Skill],
    /// What the running MCP servers offer.
    pub servers: &'a Snapshot,
    /// What the project tells its agents: its `AGENTS.md` files.
    pub project: &'a Instructions,
    /// The instructions of the directory the user's file is in, when it has
    /// an `AGENTS.md` of its own: the directory and what the file says.
    pub near: Option<&'a (String, String)>,
    /// The prompt is for a subagent, which the assistant handed one task.
    pub subagent: bool,
}

/// The system prompt of a turn.
pub(crate) fn system_prompt(situation: &Situation<'_>) -> String {
    let Situation {
        root,
        mode,
        can_act,
        active_file,
        user_instructions,
        co_author,
        goal,
        skills: known_skills,
        servers,
        project,
        near,
        subagent,
    } = *situation;
    let mut prompt = String::from(if subagent {
        "You are a subagent of the coding assistant built into Quark, a desktop IDE. The \
         assistant handed you one task, in the message below; you have not seen its \
         conversation with the user, and the user does not read what you write. Do the task, \
         then answer with a report for the assistant: what you found or did, with paths and \
         line numbers where they help, and what is left open. You cannot ask anyone anything.\n\n"
    } else {
        "You are Quark's built-in coding assistant. Quark is a desktop IDE; you work inside the \
         project the user has open, alongside them.\n\n"
    });
    match root {
        Some(root) => {
            prompt.push_str(&format!("Workspace root: {}\n", root.display()));
            let kinds = project_kinds(root);
            if !kinds.is_empty() {
                prompt.push_str(&format!("Project: {}\n", kinds.join(", ")));
            }
        }
        None => prompt.push_str("No folder is open in the IDE.\n"),
    }
    prompt.push_str(&format!("Operating system: {}\n", std::env::consts::OS));
    prompt.push_str(&format!("Date: {}\n", utc_date(now_ms())));
    if let Some(active) = active_file.filter(|active| !active.is_empty()) {
        let shown = root
            .and_then(|root| Path::new(active).strip_prefix(root).ok())
            .map(|inside| inside.to_string_lossy().replace('\\', "/"))
            .unwrap_or_else(|| active.to_owned());
        prompt.push_str(&format!("The user is looking at: {shown}\n"));
    }
    prompt.push('\n');
    if mode == AiMode::Agent && can_act {
        prompt.push_str(
            "You can act through tools: read, search and edit files, run commands, check the \
             IDE's diagnostics and drive the IDE's browser pane to try out the user's web \
             application.\n\
             - Read a file before changing it, and look around before assuming how the project \
             works.\n\
             - Make small, focused changes that fit the code around them. Prefer edit_file over \
             rewriting whole files.\n\
             - After changing code, verify it where you can: build, run the tests or check the \
             diagnostics.\n\
             - Paths are relative to the workspace root. You cannot work outside the workspace.\n\
             - Some actions need the user's consent. If one is declined, do not try to reach the \
             same end another way; ask how to proceed.\n\
             - The project's AGENTS.md files are its standing instructions for you: follow \
             them, the one closest to a file for that file.\n\
             - Tools named mcp__<server>__<tool> come from Model Context Protocol servers the \
             user connected. When a task needs a service you have no tool for and an MCP server \
             for it exists, you may connect it yourself with mcp_add_server; mcp_servers shows \
             the servers there are and why one failed.\n",
        );
        if subagent {
            prompt.push_str(
                "- An action that needs the user's consent is refused to you: nobody is there \
                 to give it. Do what can be done without, and say in your report what you would \
                 have done.\n",
            );
        } else {
            prompt.push_str(
                "- For work of three steps or more, write the subtasks down with update_tasks \
                 before you start and keep that list current: the user follows the work by it.\n\
                 - A subtask that stands on its own (a question to look into across many files, a \
                 change that needs nothing from the others) can be handed to a subagent, and \
                 several at once; what you need to decide yourself, do yourself.\n\
                 - When a decision is the user's to make and nothing in the request or the code \
                 settles it, put it to them with ask_user instead of guessing. They can always \
                 write an answer of their own.\n",
            );
        }
        if let Some(line) = co_author.map(str::trim).filter(|line| !line.is_empty()) {
            prompt.push_str(&format!(
                "- When you make a Git commit, end its message with this line, set off by an \
                 empty line: `{line}`\n"
            ));
        }
    } else {
        prompt.push_str(
            "In this conversation you cannot read files, run commands or change anything: you \
             answer from what the user shows you. If a task needs you to act, say what you would \
             do and suggest switching the assistant to Agent mode.\n",
        );
    }
    prompt.push_str(
        "- Be concise and direct. Lead with the answer or the result.\n\
         - Write Markdown. Put code in fenced blocks with the language named, and refer to code \
         as `path:line`.\n",
    );
    if can_act {
        prompt.push_str(&skills::prompt_section(known_skills));
        if !servers.instructions.is_empty() {
            prompt.push_str(
                "\n# MCP servers\n\nWhat the connected servers say about using their tools:\n",
            );
            for (server, instructions) in &servers.instructions {
                prompt.push_str(&format!("\n## {server}\n\n{instructions}\n"));
            }
        }
    }
    prompt.push_str(&project.section());
    if let Some((dir, text)) = near {
        prompt.push_str(&format!(
            "\n## Instructions for `{dir}/`\n\nThe file the user is looking at is below \
             `{dir}/`, which has an AGENTS.md of its own. For files there it takes precedence \
             over the project's general instructions:\n\n{text}\n"
        ));
    }
    let user_instructions = user_instructions.trim();
    if !user_instructions.is_empty() {
        prompt.push_str(&format!(
            "\n# The user's instructions\n\n{user_instructions}\n"
        ));
    }
    if let Some(goal) = goal.map(str::trim).filter(|goal| !goal.is_empty())
        && mode == AiMode::Agent
        && can_act
        && !subagent
    {
        prompt.push_str(&format!(
            "\n# Goal\n\nThe user set a goal for this conversation:\n\n{goal}\n\nWork until it \
             is met. Begin by breaking it into subtasks with update_tasks, and keep that list \
             current as you go: it is how the user sees where the work stands. Hand subtasks \
             that stand on their own to subagents where that gets the work done sooner. When a \
             decision on the way is the user's to make (which of several real alternatives, \
             something only they can know), ask them with ask_user, where they can pick an \
             option or write an answer of their own; do not guess at it, and do not ask \
             whether to go on. Do not hand the work back half done: when you end a turn without \
             having called finish_goal, you are sent back to work. When the goal is met and \
             you have checked that it is, call finish_goal with what shows it. If it cannot be \
             met, call finish_goal with met set to false and say what stands in the way.\n"
        ));
    }
    prompt
}

/// A fence that cannot be closed by anything inside `text`.
fn fence(text: &str) -> String {
    let longest = text.split(|c| c != '`').map(str::len).max().unwrap_or(0);
    "`".repeat(longest.max(2) + 1)
}

fn block(heading: &str, text: &str) -> String {
    let fence = fence(text);
    format!(
        "{heading}\n{fence}\n{}\n{fence}\n",
        text.trim_end_matches('\n')
    )
}

/// The attachments of a message as text for the model. Files are read now,
/// from the editor when they are open there; `skills` are the ones a
/// [`AiAttachment::Skill`] can name.
pub(crate) async fn expand_attachments(
    host: &dyn ToolHost,
    attachments: &[AiAttachment],
    skills: &[Skill],
) -> String {
    let workspace = Workspace::open(host.workspace_root()).ok();
    let shown = |path: &str| match &workspace {
        Some(workspace) => workspace.display(Path::new(path)),
        None => path.to_owned(),
    };
    let mut out = String::new();
    for attachment in attachments {
        let piece = match attachment {
            AiAttachment::File { path } => {
                let text = match host.open_document_text(Path::new(path)).await {
                    Some(text) => Ok(text),
                    None => tokio::fs::read(path)
                        .await
                        .map_err(|error| error.to_string())
                        .and_then(|bytes| {
                            if bytes.iter().take(8192).any(|byte| *byte == 0) {
                                Err("it is a binary file".to_owned())
                            } else {
                                Ok(String::from_utf8_lossy(&bytes).into_owned())
                            }
                        }),
                };
                match text {
                    Ok(text) => {
                        let total = text.chars().count();
                        let mut clipped: String = text.chars().take(MAX_ATTACHED_CHARS).collect();
                        if total > MAX_ATTACHED_CHARS {
                            clipped.push_str("\n… (the rest of the file was left out)");
                        }
                        block(&format!("File {}:", shown(path)), &clipped)
                    }
                    Err(problem) => {
                        format!("File {} could not be attached: {problem}.\n", shown(path))
                    }
                }
            }
            AiAttachment::Selection { path, range, text } => block(
                &format!(
                    "Selection from {} (lines {}–{}):",
                    shown(path),
                    range.start.line + 1,
                    range.end.line + 1
                ),
                text,
            ),
            AiAttachment::Diagnostics { path, text } => {
                block(&format!("Problems reported in {}:", shown(path)), text)
            }
            AiAttachment::Text { label, text } => block(&format!("{label}:"), text),
            AiAttachment::Folder { path } => {
                let dir = std::path::PathBuf::from(path);
                let listed =
                    tokio::task::spawn_blocking(move || tree(&dir, FOLDER_DEPTH, FOLDER_ENTRIES))
                        .await;
                match listed {
                    Ok((listing, _)) if listing.is_empty() => {
                        format!("Folder {} is empty.\n", shown(path))
                    }
                    Ok((mut listing, more)) => {
                        if more {
                            listing.push_str(&format!(
                                "… (only the first {FOLDER_ENTRIES} entries are shown)\n"
                            ));
                        }
                        block(
                            &format!(
                                "Folder {} (what is in it, {FOLDER_DEPTH} levels deep; read the \
                                 files you need):",
                                shown(path)
                            ),
                            &listing,
                        )
                    }
                    Err(_) => format!("Folder {} could not be listed.\n", shown(path)),
                }
            }
            AiAttachment::Skill { name } => match skills::find(skills, name) {
                Some(skill) => match skill.instructions() {
                    Ok(instructions) => format!(
                        "The user called the skill `{name}`. Its instructions:\n\n{instructions}"
                    ),
                    Err(problem) => format!("{problem}\n"),
                },
                None => format!("There is no skill called `{name}`.\n"),
            },
        };
        if !out.is_empty() {
            out.push('\n');
        }
        out.push_str(&piece);
    }
    out
}

fn text_of(message: &AiMessage) -> String {
    message
        .parts
        .iter()
        .filter_map(|part| match part {
            AiPart::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("")
}

/// The stored conversation as the messages sent to a model.
pub(crate) fn history(stored: &StoredSession) -> Vec<WireMessage> {
    let messages = &stored.session.messages;
    let last_user = messages
        .iter()
        .rposition(|message| message.role == AiRole::User);
    let mut out = Vec::with_capacity(messages.len() * 2);
    for (index, message) in messages.iter().enumerate() {
        match message.role {
            AiRole::User => {
                let mut text = text_of(message);
                if let Some(context) = stored
                    .context
                    .get(&message.id)
                    .filter(|context| !context.is_empty())
                {
                    if !text.is_empty() {
                        text.push_str("\n\n");
                    }
                    text.push_str(context);
                }
                out.push(WireMessage::User { text });
            }
            AiRole::Assistant => {
                let reasoning: String = message
                    .parts
                    .iter()
                    .filter_map(|part| match part {
                        AiPart::Reasoning { text } => Some(text.as_str()),
                        _ => None,
                    })
                    .collect();
                // What an agent did in its own harness is not a call this
                // model made: it is told as part of what was said.
                let done_elsewhere: Vec<String> = message
                    .parts
                    .iter()
                    .filter_map(|part| match part {
                        AiPart::ToolCall { name, summary, .. }
                            if name.starts_with(AGENT_TOOL_PREFIX) =>
                        {
                            Some(format!("[{summary}]"))
                        }
                        _ => None,
                    })
                    .collect();
                let calls: Vec<(WireCall, String)> = message
                    .parts
                    .iter()
                    .filter_map(|part| match part {
                        AiPart::ToolCall { name, .. } if name.starts_with(AGENT_TOOL_PREFIX) => {
                            None
                        }
                        AiPart::ToolCall {
                            call_id,
                            name,
                            args,
                            status,
                            result,
                            ..
                        } => {
                            let output = match stored.tool_outputs.get(call_id) {
                                Some(output) => output.clone(),
                                None if *status == ToolStatus::Denied => DECLINED.to_owned(),
                                None => match result {
                                    Some(result) => result.output.clone(),
                                    // Every call needs an answer, also one
                                    // that never ran.
                                    None => "The call was cancelled before it ran.".to_owned(),
                                },
                            };
                            Some((
                                WireCall {
                                    id: call_id.clone(),
                                    name: name.clone(),
                                    arguments: args.clone(),
                                },
                                output,
                            ))
                        }
                        _ => None,
                    })
                    .collect();
                let mut text = text_of(message);
                if !done_elsewhere.is_empty() {
                    if !text.is_empty() {
                        text.push_str("\n\n");
                    }
                    text.push_str(&done_elsewhere.join("\n"));
                }
                if text.is_empty() && calls.is_empty() {
                    // A message that failed before it said anything.
                    continue;
                }
                out.push(WireMessage::Assistant {
                    text,
                    reasoning,
                    calls: calls.iter().map(|(call, _)| call.clone()).collect(),
                    replay: stored.replay.get(&message.id).cloned(),
                    current_turn: last_user.is_some_and(|last_user| index > last_user),
                });
                for (call, output) in calls {
                    out.push(WireMessage::Tool {
                        call_id: call.id,
                        name: call.name,
                        output,
                    });
                }
            }
        }
    }
    out
}

fn chars_of(message: &WireMessage) -> usize {
    match message {
        WireMessage::User { text } => text.len(),
        WireMessage::Assistant {
            text,
            reasoning,
            calls,
            replay,
            ..
        } => {
            text.len()
                + reasoning.len()
                + calls
                    .iter()
                    .map(|call| call.name.len() + call.arguments.len() + 40)
                    .sum::<usize>()
                + replay
                    .as_ref()
                    .map(|replay| {
                        replay
                            .items
                            .iter()
                            .map(|item| item.to_string().len())
                            .sum::<usize>()
                    })
                    .unwrap_or(0)
        }
        WireMessage::Tool { output, name, .. } => output.len() + name.len() + 20,
    }
}

/// The characters a conversation takes, as [`budget`] counts them.
pub(crate) fn size(messages: &[WireMessage]) -> usize {
    messages.iter().map(chars_of).sum()
}

/// How many characters of conversation fit the model's context window next
/// to the system prompt, the tool definitions and room for the answer.
/// `None` when the window is not known.
pub(crate) fn budget(model: &ModelInfo, system: &str, tools: &[ToolSpec]) -> Option<usize> {
    let window = model.context_window? as f64;
    // Room for the answer: what the model may write, within reason.
    let answer = f64::from(model.max_output.unwrap_or(4096))
        .min(window / 4.0)
        .max(1024.0);
    let fixed: usize = system.len()
        + tools
            .iter()
            .map(|tool| {
                tool.name.len() + tool.description.len() + tool.parameters.to_string().len()
            })
            .sum::<usize>();
    // About three and a half characters per token; a tenth held in reserve.
    let chars = (window - answer) * 0.9 * 3.5 - fixed as f64;
    Some(chars.max(4000.0) as usize)
}

/// Make the conversation fit `budget` characters: old tool results are
/// replaced by a stub first, then the oldest exchanges are dropped. The
/// first user message and the latest exchanges always stay.
pub(crate) fn fit(mut messages: Vec<WireMessage>, budget: usize) -> Vec<WireMessage> {
    let total = |messages: &[WireMessage]| messages.iter().map(chars_of).sum::<usize>();
    if total(&messages) <= budget {
        return messages;
    }
    // The current turn (everything from the last user message on) is what
    // the model is working with: its results are shortened last.
    let last_user = messages
        .iter()
        .rposition(|message| matches!(message, WireMessage::User { .. }))
        .unwrap_or(0);
    for index in 0..messages.len() {
        if index >= last_user || total(&messages) <= budget {
            break;
        }
        if let WireMessage::Tool { output, .. } = &mut messages[index]
            && output.len() > STUB.len()
        {
            *output = STUB.to_owned();
        }
    }
    // Then whole exchanges go, oldest first: a user message, or an
    // assistant message together with the results of its calls.
    let mut units: Vec<Vec<WireMessage>> = Vec::new();
    for message in messages {
        match (&message, units.last_mut()) {
            (WireMessage::Tool { .. }, Some(unit)) => unit.push(message),
            _ => units.push(vec![message]),
        }
    }
    let size = |units: &[Vec<WireMessage>]| units.iter().flatten().map(chars_of).sum::<usize>();
    const KEEP_LATEST: usize = 4;
    while units.len() > KEEP_LATEST + 1 && size(&units) > budget {
        units.remove(1);
    }
    // Still too large: shorten the tool results of the current turn too,
    // oldest first, sparing the newest.
    let mut messages: Vec<WireMessage> = units.into_iter().flatten().collect();
    let newest_tool = messages
        .iter()
        .rposition(|message| matches!(message, WireMessage::Tool { .. }));
    for index in 0..messages.len() {
        if total(&messages) <= budget {
            break;
        }
        if Some(index) == newest_tool {
            continue;
        }
        if let WireMessage::Tool { output, .. } = &mut messages[index]
            && output.len() > STUB.len()
        {
            *output = STUB.to_owned();
        }
    }
    messages
}

/// How many messages and results of tools `whole` has that did not make it
/// into `sent`, which [`fit`] made of it.
pub(crate) fn left_out(whole: &[WireMessage], sent: &[WireMessage]) -> usize {
    let stubs = |messages: &[WireMessage]| {
        messages
            .iter()
            .filter(|message| matches!(message, WireMessage::Tool { output, .. } if output == STUB))
            .count()
    };
    (whole.len().saturating_sub(sent.len()) + stubs(sent)).saturating_sub(stubs(whole))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::FakeHost;
    use quark_protocol::{Pos, Range};

    fn user(text: &str) -> WireMessage {
        WireMessage::User { text: text.into() }
    }

    fn assistant(text: &str, calls: &[&str]) -> WireMessage {
        WireMessage::Assistant {
            text: text.into(),
            reasoning: String::new(),
            calls: calls
                .iter()
                .map(|id| WireCall {
                    id: (*id).into(),
                    name: "read_file".into(),
                    arguments: "{}".into(),
                })
                .collect(),
            replay: None,
            current_turn: false,
        }
    }

    fn tool(id: &str, output: &str) -> WireMessage {
        WireMessage::Tool {
            call_id: id.into(),
            name: "read_file".into(),
            output: output.into(),
        }
    }

    #[test]
    fn conversations_are_trimmed_oldest_first() {
        let big = "x".repeat(10_000);
        let messages = vec![
            user("first question"),
            assistant("", &["a"]),
            tool("a", &big),
            assistant("answer one", &[]),
            user("second question"),
            assistant("", &["b"]),
            tool("b", &big),
            assistant("answer two", &[]),
            user("third question"),
            assistant("", &["c", "d"]),
            tool("c", &big),
            tool("d", &big),
        ];
        // Everything fits: untouched.
        assert_eq!(fit(messages.clone(), 1_000_000), messages);
        // Old results become stubs; the current turn's stay.
        let trimmed = fit(messages.clone(), 25_000);
        assert_eq!(trimmed.len(), messages.len());
        assert_eq!(trimmed[2], tool("a", STUB));
        assert_eq!(trimmed[6], tool("b", STUB));
        assert_eq!(trimmed[10], tool("c", &big));
        assert_eq!(left_out(&messages, &messages), 0);
        assert_eq!(left_out(&messages, &trimmed), 2);
        // Tighter still: whole exchanges go, the first message stays and
        // calls keep their results.
        let tight = fit(messages.clone(), 12_000);
        assert_eq!(tight[0], user("first question"));
        assert_eq!(tight.last(), Some(&tool("d", &big)));
        assert!(tight.contains(&tool("c", STUB)));
        assert!(left_out(&messages, &tight) > messages.len() - tight.len());
        assert!(!tight.contains(&assistant("answer one", &[])));
        for (index, message) in tight.iter().enumerate() {
            if let WireMessage::Tool { call_id, .. } = message {
                let owner = tight[..index]
                    .iter()
                    .rev()
                    .find_map(|earlier| match earlier {
                        WireMessage::Assistant { calls, .. } => Some(calls),
                        _ => None,
                    });
                assert!(owner.is_some_and(|calls| calls.iter().any(|call| &call.id == call_id)));
            }
        }
    }

    #[test]
    fn the_budget_follows_the_context_window() {
        let mut model = ModelInfo {
            id: "m".into(),
            ..ModelInfo::default()
        };
        assert_eq!(budget(&model, "system", &[]), None);
        model.context_window = Some(8192);
        model.max_output = Some(1024);
        let small = budget(&model, "system", &[]).unwrap();
        assert!((20_000..23_000).contains(&small), "{small}");
        model.context_window = Some(200_000);
        assert!(budget(&model, "system", &[]).unwrap() > 600_000);
    }

    #[test]
    fn the_system_prompt_describes_the_workspace_and_the_mode() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("Cargo.toml"), "[package]").unwrap();
        std::fs::write(dir.path().join("AGENTS.md"), "Always run `cargo fmt`.").unwrap();
        let active = dir.path().join("src/main.rs");
        let nothing = Snapshot::default();
        let active = active.to_string_lossy().into_owned();
        let project = crate::instructions::Known::default().of(dir.path());
        let none = Instructions::default();
        let mut situation = Situation {
            root: Some(dir.path()),
            mode: AiMode::Agent,
            can_act: true,
            active_file: Some(&active),
            user_instructions: "Answer in British English.",
            co_author: None,
            goal: None,
            skills: &[],
            servers: &nothing,
            project: &project,
            near: None,
            subagent: false,
        };
        let agent = system_prompt(&situation);
        assert!(!agent.contains("Git commit"), "no credit unless asked for");
        // The model is told how to credit itself only when the user wants
        // that, and only where it can commit at all.
        situation.co_author = Some("Co-Authored-By: Model X");
        let crediting = system_prompt(&situation);
        assert!(
            crediting.contains(
                "When you make a Git commit, end its message with this line, set off by an \
                 empty line: `Co-Authored-By: Model X`"
            ),
            "{crediting}"
        );
        situation.can_act = false;
        assert!(!system_prompt(&situation).contains("Co-Authored-By"));
        situation.can_act = true;
        situation.co_author = None;
        // A goal is the last thing said, and how to be done with it.
        assert!(!agent.contains("# Goal"));
        situation.goal = Some("the tests pass");
        let driven = system_prompt(&situation);
        assert!(
            driven.contains(
                "# Goal\n\nThe user set a goal for this conversation:\n\nthe tests pass\n"
            ) && driven.contains("call finish_goal"),
            "{driven}"
        );
        situation.goal = None;
        assert!(agent.contains("Rust (Cargo)"));
        assert!(agent.contains("The user is looking at: src/main.rs"));
        assert!(agent.contains("edit_file"));
        assert!(agent.contains("# Project instructions (AGENTS.md)\n\nAlways run `cargo fmt`."));
        assert!(agent.contains("British English"));
        assert!(agent.contains("mcp_add_server"));
        assert!(!agent.contains("# Skills") && !agent.contains("# MCP servers"));

        // Skills and what MCP servers say about themselves are added for a
        // model that can act on them.
        crate::skills::tests::write_skill(
            &dir.path().join(".quark/skills"),
            "deploy",
            "---\nname: deploy\ndescription: Ship this project.\n---\nRun it.\n",
        );
        let known = skills::discover(Some(dir.path()), &skills::SkillDirs::default());
        let connected = Snapshot {
            tools: Vec::new(),
            instructions: vec![("tracker".into(), "Issue keys look like ABC-123.".into())],
        };
        situation.skills = &known;
        situation.servers = &connected;
        let extended = system_prompt(&situation);
        assert!(extended.contains("# Skills\n"), "{extended}");
        assert!(extended.contains("- deploy: Ship this project.\n"));
        assert!(extended.contains("# MCP servers\n"));
        assert!(extended.contains("## tracker\n\nIssue keys look like ABC-123.\n"));
        let before_project = extended.find("# Skills").unwrap();
        assert!(before_project < extended.find("# Project instructions").unwrap());
        situation.can_act = false;
        let told = system_prompt(&situation);
        assert!(!told.contains("# Skills") && !told.contains("# MCP servers"));

        let ask = system_prompt(&Situation {
            root: None,
            mode: AiMode::Ask,
            can_act: true,
            active_file: None,
            user_instructions: "",
            co_author: Some("Co-Authored-By: Model X"),
            goal: Some("the tests pass"),
            skills: &[],
            servers: &nothing,
            project: &none,
            near: None,
            subagent: false,
        });
        assert!(!ask.contains("Co-Authored-By"), "nothing to commit with");
        assert!(!ask.contains("# Goal"), "nothing to work on a goal with");
        assert!(ask.contains("cannot read files"));
        assert!(ask.contains("No folder is open"));
        assert!(!ask.contains("# Project instructions"));
    }

    #[tokio::test]
    async fn attachments_become_fenced_context() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("notes.md");
        std::fs::write(&file, "On disk\n```rust\nfn x() {}\n```\n").unwrap();
        let host = FakeHost::with_root(dir.path());
        let path = file.to_string_lossy().into_owned();
        let text = expand_attachments(
            host.as_ref(),
            &[
                AiAttachment::File { path: path.clone() },
                AiAttachment::Selection {
                    path: path.clone(),
                    range: Range::new(Pos::new(1, 0), Pos::new(2, 4)),
                    text: "fn x() {}".into(),
                },
                AiAttachment::Text {
                    label: "Terminal output".into(),
                    text: "error: nope".into(),
                },
                AiAttachment::File {
                    path: dir.path().join("missing.rs").to_string_lossy().into_owned(),
                },
            ],
            &[],
        )
        .await;
        // The fence is longer than any run of backticks inside.
        assert!(
            text.starts_with("File notes.md:\n````\nOn disk\n```rust\nfn x() {}\n```\n````\n"),
            "{text}"
        );
        assert!(text.contains("Selection from notes.md (lines 2–3):\n```\nfn x() {}\n```\n"));
        assert!(text.contains("Terminal output:\n```\nerror: nope\n```\n"));
        assert!(text.contains("File missing.rs could not be attached"));
        // An open document wins over the disk.
        host.documents.lock().insert(file.clone(), "Unsaved".into());
        let text = expand_attachments(host.as_ref(), &[AiAttachment::File { path }], &[]).await;
        assert!(text.contains("Unsaved") && !text.contains("On disk"));
    }

    #[tokio::test]
    async fn folders_and_skills_become_context_too() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("src/tools")).unwrap();
        std::fs::create_dir_all(root.join("empty")).unwrap();
        std::fs::write(root.join("src/main.rs"), "").unwrap();
        std::fs::write(root.join("src/tools/mod.rs"), "").unwrap();
        crate::skills::tests::write_skill(
            &root.join(".quark/skills"),
            "deploy",
            "---\nname: deploy\ndescription: Ship it.\n---\nRun the script.\n",
        );
        let skills = skills::discover(Some(root), &skills::SkillDirs::default());
        let host = FakeHost::with_root(root);
        let at = |name: &str| root.join(name).to_string_lossy().into_owned();
        let text = expand_attachments(
            host.as_ref(),
            &[
                AiAttachment::Folder { path: at("src") },
                AiAttachment::Folder { path: at("empty") },
                AiAttachment::Skill {
                    name: "deploy".into(),
                },
                AiAttachment::Skill {
                    name: "gone".into(),
                },
            ],
            &skills,
        )
        .await;
        assert!(
            text.contains("Folder src (what is in it, 3 levels deep; read the files you need):\n```\nmain.rs\ntools/\n  mod.rs\n```\n"),
            "{text}"
        );
        assert!(text.contains("Folder empty is empty."));
        assert!(text.contains(
            "The user called the skill `deploy`. Its instructions:\n\n# Skill: deploy\n\nRun the script."
        ));
        assert!(text.contains("There is no skill called `gone`."));
    }
}
