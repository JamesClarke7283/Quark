// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! What an agent says, in the shapes the conversation is made of.
//!
//! An agent reports its work as tool calls with a kind, a title, content
//! (text, a change to a file) and the places they touch. Quark shows them as
//! the tool cards it shows for its own tools: the kind becomes the name
//! (`agent_read`, `agent_edit` …), the title the summary, a change a unified
//! diff.

use std::path::Path;

use agent_client_protocol::v1::schema::{
    ContentBlock, EmbeddedResourceResource, PermissionOption, PermissionOptionKind, PlanEntry,
    PlanEntryStatus, SessionConfigKind, SessionConfigOption, SessionConfigOptionCategory,
    SessionConfigSelectOptions, StopReason as AgentStop, ToolCallContent, ToolCallLocation,
    ToolCallStatus, ToolKind,
};
use quark_protocol::ai::{
    AGENT_TOOL_PREFIX, AiChoice, ChoiceKind, ModelInfo, StopReason, ToolResult, ToolStatus,
};
use serde_json::Value;

use crate::tools::output::{DISPLAY_OUTPUT_LIMIT, cap, strip_terminal_codes, unified_diff};

/// The name a tool call of this kind goes by in the conversation.
pub(crate) fn tool_name(kind: ToolKind) -> String {
    let kind = match kind {
        ToolKind::Read => "read",
        ToolKind::Edit => "edit",
        ToolKind::Delete => "delete",
        ToolKind::Move => "move",
        ToolKind::Search => "search",
        ToolKind::Execute => "execute",
        ToolKind::Think => "think",
        ToolKind::Fetch => "fetch",
        ToolKind::SwitchMode => "switch_mode",
        _ => "other",
    };
    format!("{AGENT_TOOL_PREFIX}{kind}")
}

/// Where a tool call of the agent stands.
pub(crate) fn status(status: ToolCallStatus) -> ToolStatus {
    match status {
        ToolCallStatus::Pending => ToolStatus::Pending,
        ToolCallStatus::InProgress => ToolStatus::Running,
        ToolCallStatus::Completed => ToolStatus::Done,
        ToolCallStatus::Failed => ToolStatus::Failed,
        _ => ToolStatus::Running,
    }
}

/// Why the agent's turn ended, and what to tell the user when it did not
/// end well.
pub(crate) fn stop_reason(reason: AgentStop, agent: &str) -> (StopReason, Option<String>) {
    match reason {
        AgentStop::EndTurn => (StopReason::Complete, None),
        AgentStop::MaxTokens => (StopReason::Length, None),
        AgentStop::Cancelled => (StopReason::Cancelled, None),
        AgentStop::MaxTurnRequests => (
            StopReason::Error,
            Some(format!(
                "{agent} stopped at the most steps it takes in one turn. Send a message to let \
                 it go on."
            )),
        ),
        AgentStop::Refusal => (
            StopReason::Error,
            Some(format!("{agent} declined to go on with this.")),
        ),
        _ => (StopReason::Complete, None),
    }
}

/// The text a content block carries, or a word for what it is.
pub(crate) fn text_of(block: &ContentBlock) -> String {
    match block {
        ContentBlock::Text(text) => text.text.clone(),
        ContentBlock::Image(_) => "[image]".to_owned(),
        ContentBlock::Audio(_) => "[audio]".to_owned(),
        ContentBlock::ResourceLink(link) => format!("[{}]({})", link.name, link.uri),
        ContentBlock::Resource(resource) => match &resource.resource {
            EmbeddedResourceResource::TextResourceContents(text) => text.text.clone(),
            EmbeddedResourceResource::BlobResourceContents(blob) => format!("[{}]", blob.uri),
            _ => String::new(),
        },
        _ => String::new(),
    }
}

/// `path` as it is shown: inside the open folder, relative to it.
pub(crate) fn shown_path(path: &Path, root: Option<&Path>) -> String {
    root.and_then(|root| path.strip_prefix(root).ok())
        .filter(|inside| !inside.as_os_str().is_empty())
        .unwrap_or(path)
        .to_string_lossy()
        .replace('\\', "/")
}

/// What a tool call has produced so far, for its card.
pub(crate) fn result(
    ok: bool,
    content: &[ToolCallContent],
    locations: &[ToolCallLocation],
    raw_output: Option<&Value>,
    root: Option<&Path>,
) -> ToolResult {
    let mut output = String::new();
    let mut diff = String::new();
    let mut paths: Vec<String> = Vec::new();
    let mut touch = |path: &Path| {
        let path = path.to_string_lossy().into_owned();
        if !paths.contains(&path) {
            paths.push(path);
        }
    };
    for piece in content {
        match piece {
            ToolCallContent::Content(inner) => {
                let text = text_of(&inner.content);
                if !text.trim().is_empty() {
                    if !output.is_empty() && !output.ends_with('\n') {
                        output.push('\n');
                    }
                    output.push_str(&text);
                }
            }
            ToolCallContent::Diff(change) => {
                touch(&change.path);
                let shown = shown_path(&change.path, root);
                let old = change.old_text.as_deref().unwrap_or("");
                if let Some(text) = unified_diff(&shown, old, &change.new_text) {
                    diff.push_str(&text);
                    if !diff.ends_with('\n') {
                        diff.push('\n');
                    }
                }
            }
            // A terminal lives in the client, and Quark lends the agent none.
            _ => {}
        }
    }
    for location in locations {
        touch(&location.path);
    }
    // Some agents put what a tool printed only where the raw result is.
    if output.trim().is_empty()
        && diff.is_empty()
        && let Some(raw) = raw_output
    {
        output = match raw {
            Value::String(text) => text.clone(),
            Value::Null => String::new(),
            other => ["output", "stdout", "text", "result", "message"]
                .iter()
                .find_map(|key| other.get(key).and_then(Value::as_str))
                .map(str::to_owned)
                .unwrap_or_default(),
        };
    }
    ToolResult {
        ok,
        output: cap(
            &strip_terminal_codes(output.trim_end()),
            DISPLAY_OUTPUT_LIMIT,
        ),
        diff: (!diff.is_empty()).then_some(diff),
        paths,
    }
}

/// The arguments of a tool call as its card shows them.
pub(crate) fn arguments(raw_input: Option<&Value>) -> String {
    match raw_input {
        None | Some(Value::Null) => "{}".to_owned(),
        // Kept to what a card can show: a file being written is in the diff.
        Some(value) => cap(&value.to_string(), DISPLAY_OUTPUT_LIMIT * 4),
    }
}

/// An agent's plan as a list to read, and how far it has got: the steps
/// done and the steps there are.
pub(crate) fn plan(entries: &[PlanEntry]) -> (String, usize, usize) {
    let mut list = String::new();
    let mut done = 0;
    for entry in entries {
        let mark = match entry.status {
            PlanEntryStatus::Completed => {
                done += 1;
                "[x]"
            }
            PlanEntryStatus::InProgress => "[~]",
            _ => "[ ]",
        };
        list.push_str(&format!("{mark} {}\n", entry.content.trim()));
    }
    (list, done, entries.len())
}

/// The answers an agent offers, in the interface's terms.
pub(crate) fn choices(options: &[PermissionOption]) -> Vec<AiChoice> {
    options
        .iter()
        .map(|option| AiChoice {
            id: option.option_id.0.to_string(),
            label: option.name.clone(),
            kind: match option.kind {
                PermissionOptionKind::AllowOnce => ChoiceKind::AllowOnce,
                PermissionOptionKind::AllowAlways => ChoiceKind::AllowAlways,
                PermissionOptionKind::RejectOnce => ChoiceKind::RejectOnce,
                PermissionOptionKind::RejectAlways => ChoiceKind::RejectAlways,
                _ => ChoiceKind::RejectOnce,
            },
        })
        .collect()
}

/// The first of `choices` that is of one of `kinds`, in the order of `kinds`.
pub(crate) fn choice_of<'a>(choices: &'a [AiChoice], kinds: &[ChoiceKind]) -> Option<&'a AiChoice> {
    kinds
        .iter()
        .find_map(|kind| choices.iter().find(|choice| choice.kind == *kind))
}

/// One setting of an agent's session that is chosen from a list: a model, a
/// mode, how hard to think.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Select {
    pub id: String,
    pub current: String,
    /// The values on offer: `(value, name, description)`.
    pub values: Vec<(String, String, String)>,
}

impl Select {
    pub(crate) fn offers(&self, value: &str) -> bool {
        self.values.iter().any(|(known, _, _)| known == value)
    }
}

/// The setting of `category` among an agent's session settings.
pub(crate) fn select(
    options: &[SessionConfigOption],
    category: &SessionConfigOptionCategory,
) -> Option<Select> {
    let option = options
        .iter()
        .find(|option| option.category.as_ref() == Some(category))?;
    let SessionConfigKind::Select(select) = &option.kind else {
        return None;
    };
    let values = match &select.options {
        SessionConfigSelectOptions::Ungrouped(values) => values.iter().collect::<Vec<_>>(),
        SessionConfigSelectOptions::Grouped(groups) => {
            groups.iter().flat_map(|group| &group.options).collect()
        }
        _ => Vec::new(),
    };
    Some(Select {
        id: option.id.0.to_string(),
        current: select.current_value.0.to_string(),
        values: values
            .into_iter()
            .map(|value| {
                (
                    value.value.0.to_string(),
                    value.name.clone(),
                    value.description.clone().unwrap_or_default(),
                )
            })
            .collect(),
    })
}

/// The values of "how hard to think" that are levels: not the entry that
/// leaves the choice to the model.
fn efforts(options: &[SessionConfigOption]) -> Vec<String> {
    select(options, &SessionConfigOptionCategory::ThoughtLevel)
        .map(|levels| {
            levels
                .values
                .into_iter()
                .map(|(value, _, _)| value)
                .filter(|value| value != "default" && value != "auto")
                .collect()
        })
        .unwrap_or_default()
}

/// The models an agent offers, as its session settings list them.
pub(crate) fn models(options: &[SessionConfigOption]) -> Vec<ModelInfo> {
    let Some(models) = select(options, &SessionConfigOptionCategory::Model) else {
        return Vec::new();
    };
    let efforts = efforts(options);
    models
        .values
        .into_iter()
        .map(|(id, name, _)| ModelInfo {
            name: if name.trim().is_empty() {
                id.clone()
            } else {
                name
            },
            id,
            context_window: None,
            max_output: None,
            tools: true,
            reasoning: !efforts.is_empty(),
            vision: false,
            efforts: efforts.clone(),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use agent_client_protocol::v1::schema::{
        Content, Diff, PermissionOptionId, PlanEntryPriority, TextContent,
    };

    fn text(text: &str) -> ToolCallContent {
        ToolCallContent::Content(Content::new(ContentBlock::Text(TextContent::new(text))))
    }

    #[test]
    fn a_change_becomes_a_unified_diff_with_its_file() {
        let root = Path::new("/work");
        let change = ToolCallContent::Diff(
            Diff::new("/work/src/main.rs", "fn main() {}\n").old_text("fn main() { }\n".to_owned()),
        );
        let shown = result(true, &[change], &[], None, Some(root));
        let diff = shown.diff.unwrap();
        assert!(diff.contains("--- a/src/main.rs"), "{diff}");
        assert!(diff.contains("-fn main() { }") && diff.contains("+fn main() {}"));
        assert_eq!(shown.paths, ["/work/src/main.rs"]);
        assert!(shown.ok && shown.output.is_empty());
    }

    #[test]
    fn output_is_gathered_cleaned_and_kept_short() {
        let shown = result(
            false,
            &[text("first"), text("\u{1b}[31msecond\u{1b}[0m\n")],
            &[ToolCallLocation::new("/elsewhere/a.txt")],
            None,
            Some(Path::new("/work")),
        );
        assert_eq!(shown.output, "first\nsecond");
        assert_eq!(shown.paths, ["/elsewhere/a.txt"]);
        assert!(!shown.ok);
        let long = "x".repeat(DISPLAY_OUTPUT_LIMIT * 3);
        let shown = result(true, &[text(&long)], &[], None, None);
        assert!(shown.output.len() < long.len() && shown.output.contains("omitted"));
        // What a tool printed may only be in its raw result.
        let raw = serde_json::json!({ "stdout": "from the raw result" });
        assert_eq!(
            result(true, &[], &[], Some(&raw), None).output,
            "from the raw result"
        );
        let plain = Value::String("just text".into());
        assert_eq!(
            result(true, &[], &[], Some(&plain), None).output,
            "just text"
        );
    }

    #[test]
    fn paths_are_shown_from_the_open_folder() {
        let root = Path::new("/work");
        assert_eq!(shown_path(Path::new("/work/a/b.rs"), Some(root)), "a/b.rs");
        assert_eq!(
            shown_path(Path::new("/other/b.rs"), Some(root)),
            "/other/b.rs"
        );
        assert_eq!(shown_path(Path::new("/work"), Some(root)), "/work");
        assert_eq!(shown_path(Path::new("/work/a"), None), "/work/a");
    }

    #[test]
    fn a_plan_is_a_list_with_marks() {
        let entry = |text: &str, status| PlanEntry::new(text, PlanEntryPriority::Medium, status);
        let (list, done, total) = plan(&[
            entry("Read the parser", PlanEntryStatus::Completed),
            entry(" Fix the token ", PlanEntryStatus::InProgress),
            entry("Run the tests", PlanEntryStatus::Pending),
        ]);
        assert_eq!(
            list,
            "[x] Read the parser\n[~] Fix the token\n[ ] Run the tests\n"
        );
        assert_eq!((done, total), (1, 3));
    }

    #[test]
    fn the_agents_answers_keep_their_words() {
        let option = |id: &str, name: &str, kind| {
            PermissionOption::new(PermissionOptionId::new(id), name, kind)
        };
        let offered = choices(&[
            option(
                "always",
                "Yes, always for `cargo`",
                PermissionOptionKind::AllowAlways,
            ),
            option("once", "Yes", PermissionOptionKind::AllowOnce),
            option(
                "no",
                "No, and tell it why",
                PermissionOptionKind::RejectOnce,
            ),
        ]);
        assert_eq!(offered[0].label, "Yes, always for `cargo`");
        assert_eq!(offered[1].kind, ChoiceKind::AllowOnce);
        // The narrower answer is preferred where both would do.
        let allow = choice_of(&offered, &[ChoiceKind::AllowOnce, ChoiceKind::AllowAlways]).unwrap();
        assert_eq!(allow.id, "once");
        let deny = choice_of(
            &offered,
            &[ChoiceKind::RejectOnce, ChoiceKind::RejectAlways],
        )
        .unwrap();
        assert_eq!(deny.id, "no");
        assert!(choice_of(&offered, &[ChoiceKind::RejectAlways]).is_none());
    }

    #[test]
    fn kinds_statuses_and_endings_are_named() {
        assert_eq!(tool_name(ToolKind::Execute), "agent_execute");
        assert_eq!(tool_name(ToolKind::Other), "agent_other");
        assert_eq!(status(ToolCallStatus::InProgress), ToolStatus::Running);
        assert_eq!(status(ToolCallStatus::Completed), ToolStatus::Done);
        assert_eq!(
            stop_reason(AgentStop::EndTurn, "Codex"),
            (StopReason::Complete, None)
        );
        assert_eq!(
            stop_reason(AgentStop::Cancelled, "Codex").0,
            StopReason::Cancelled
        );
        let (reason, told) = stop_reason(AgentStop::MaxTurnRequests, "Codex");
        assert_eq!(reason, StopReason::Error);
        assert!(told.unwrap().starts_with("Codex stopped"));
    }

    #[test]
    fn models_and_levels_come_from_the_session_settings() {
        let options: Vec<SessionConfigOption> = serde_json::from_value(serde_json::json!([
            { "id": "model", "name": "Model", "category": "model", "type": "select",
              "currentValue": "default", "options": [
                { "value": "default", "name": "Default (recommended)", "description": "Opus" },
                { "value": "sonnet", "name": "Sonnet" } ] },
            { "id": "effort", "name": "Effort", "category": "thought_level", "type": "select",
              "currentValue": "default", "options": [
                { "value": "default", "name": "Default" },
                { "value": "low", "name": "Low" }, { "value": "high", "name": "High" } ] },
            { "id": "fast", "name": "Fast mode", "category": "speed", "type": "select",
              "currentValue": "off", "options": [ { "value": "off", "name": "Off" } ] },
            { "id": "mode", "name": "Mode", "category": "mode", "type": "select",
              "currentValue": "auto", "options": [
                { "group": "safe", "name": "Safe", "options": [ { "value": "plan", "name": "Plan" } ] },
                { "group": "free", "name": "Free", "options": [ { "value": "auto", "name": "Auto" } ] } ] }
        ]))
        .unwrap();
        let models = models(&options);
        assert_eq!(models.len(), 2);
        assert_eq!(models[0].id, "default");
        assert_eq!(models[0].name, "Default (recommended)");
        assert_eq!(
            models[1].efforts,
            ["low", "high"],
            "not the entry that leaves it open"
        );
        assert!(models[1].reasoning && models[1].tools);
        let mode = select(&options, &SessionConfigOptionCategory::Mode).unwrap();
        assert_eq!((mode.id.as_str(), mode.current.as_str()), ("mode", "auto"));
        assert!(mode.offers("plan") && mode.offers("auto") && !mode.offers("yolo"));
        assert!(select(&options, &SessionConfigOptionCategory::ModelConfig).is_none());
    }
}
