// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! What the model is told: the system prompt, the conversation in wire form
//! and the trimming that keeps it inside the model's context window.

use std::path::Path;

use quark_protocol::ai::{AiAttachment, AiMessage, AiMode, AiPart, AiRole, ModelInfo, ToolStatus};

use crate::{
    host::ToolHost,
    sessions::StoredSession,
    store::{now_ms, utc_date},
    tools::path::Workspace,
    wire::{ToolSpec, WireCall, WireMessage},
};

/// The most of a project's instruction file that goes into the prompt.
const MAX_INSTRUCTIONS: usize = 16 * 1024;
/// The most of an attached file that goes into a message.
const MAX_ATTACHED_CHARS: usize = 60_000;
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

/// The project's own instructions for assistants: `AGENTS.md`, else
/// `CLAUDE.md`.
fn project_instructions(root: &Path) -> Option<(String, String)> {
    ["AGENTS.md", "CLAUDE.md"].iter().find_map(|name| {
        let text = std::fs::read_to_string(root.join(name)).ok()?;
        let text = text.trim();
        if text.is_empty() {
            return None;
        }
        let mut clipped: String = text.chars().take(MAX_INSTRUCTIONS).collect();
        if clipped.len() < text.len() {
            clipped.push_str("\n… (the rest of the file was left out)");
        }
        Some(((*name).to_owned(), clipped))
    })
}

/// The system prompt of a turn. Reads the workspace's instruction file.
pub(crate) fn system_prompt(
    root: Option<&Path>,
    mode: AiMode,
    can_act: bool,
    active_file: Option<&str>,
    user_instructions: &str,
) -> String {
    let mut prompt = String::from(
        "You are Quark's built-in coding assistant. Quark is a desktop IDE; you work inside the \
         project the user has open, alongside them.\n\n",
    );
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
             same end another way; ask how to proceed.\n",
        );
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
    if let Some((name, text)) = root.and_then(project_instructions) {
        prompt.push_str(&format!("\n# Project instructions ({name})\n\n{text}\n"));
    }
    let user_instructions = user_instructions.trim();
    if !user_instructions.is_empty() {
        prompt.push_str(&format!(
            "\n# The user's instructions\n\n{user_instructions}\n"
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
/// from the editor when they are open there.
pub(crate) async fn expand_attachments(
    host: &dyn ToolHost,
    attachments: &[AiAttachment],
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
                let calls: Vec<(WireCall, String)> = message
                    .parts
                    .iter()
                    .filter_map(|part| match part {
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
                let text = text_of(message);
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
        // Tighter still: whole exchanges go, the first message stays and
        // calls keep their results.
        let tight = fit(messages.clone(), 12_000);
        assert_eq!(tight[0], user("first question"));
        assert_eq!(tight.last(), Some(&tool("d", &big)));
        assert!(tight.contains(&tool("c", STUB)));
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
        let agent = system_prompt(
            Some(dir.path()),
            AiMode::Agent,
            true,
            Some(&active.to_string_lossy()),
            "Answer in British English.",
        );
        assert!(agent.contains("Rust (Cargo)"));
        assert!(agent.contains("The user is looking at: src/main.rs"));
        assert!(agent.contains("edit_file"));
        assert!(agent.contains("# Project instructions (AGENTS.md)\n\nAlways run `cargo fmt`."));
        assert!(agent.contains("British English"));
        let ask = system_prompt(None, AiMode::Ask, true, None, "");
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
        let text = expand_attachments(host.as_ref(), &[AiAttachment::File { path }]).await;
        assert!(text.contains("Unsaved") && !text.contains("On disk"));
    }
}
