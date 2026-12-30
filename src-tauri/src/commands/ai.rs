// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! The assistant: forwards to `quark-ai`.

use quark_protocol::{
    Result,
    ai::{
        AgentStatus, AiAnswer, AiCheckpoint, AiCommand, AiCommitRequest, AiSendRequest, AiSession,
        AiSessionSummary, AiSkill, AiToolInfo, ApprovalPolicy, McpOverview, McpScope,
        McpServerInput, ModelInfo, ProviderConfig, ProviderInput, ProviderPreset, ProviderProbe,
        SkillScope, ToolDecision,
    },
};

use super::App;

#[tauri::command(rename_all = "snake_case")]
pub fn ai_presets(state: App<'_>) -> Vec<ProviderPreset> {
    state.ai.presets()
}

#[tauri::command(rename_all = "snake_case")]
pub fn ai_providers(state: App<'_>) -> Vec<ProviderConfig> {
    state.ai.providers()
}

#[tauri::command(rename_all = "snake_case")]
pub async fn ai_save_provider(state: App<'_>, input: ProviderInput) -> Result<ProviderConfig> {
    state.ai.save_provider(input).await
}

#[tauri::command(rename_all = "snake_case")]
pub async fn ai_delete_provider(state: App<'_>, id: String) -> Result<()> {
    state.ai.delete_provider(&id).await
}

#[tauri::command(rename_all = "snake_case")]
pub async fn ai_probe_provider(state: App<'_>, id: String) -> Result<ProviderProbe> {
    state.ai.probe_provider(&id).await
}

#[tauri::command(rename_all = "snake_case")]
pub async fn ai_models(state: App<'_>, id: String, refresh: bool) -> Result<Vec<ModelInfo>> {
    state.ai.models(&id, refresh).await
}

/// The agents Quark knows how to start (Claude Code, Codex …) and what was
/// found of each on this machine.
#[tauri::command(rename_all = "snake_case")]
pub fn ai_agents(state: App<'_>) -> Vec<AgentStatus> {
    state.ai.agents()
}

/// Look for those agents again; one that is found and has no provider yet
/// gets one.
#[tauri::command(rename_all = "snake_case")]
pub async fn ai_detect_agents(state: App<'_>) -> Result<Vec<AgentStatus>> {
    Ok(state.ai.detect_agents().await)
}

/// The commands the harness of an agent understands.
#[tauri::command(rename_all = "snake_case")]
pub fn ai_agent_commands(state: App<'_>, provider_id: String) -> Vec<AiCommand> {
    state.ai.agent_commands(&provider_id)
}

#[tauri::command(rename_all = "snake_case")]
pub async fn ai_sign_in(state: App<'_>, provider_id: Option<String>) -> Result<String> {
    state.ai.sign_in(provider_id).await
}

#[tauri::command(rename_all = "snake_case")]
pub fn ai_cancel_sign_in(state: App<'_>) {
    state.ai.cancel_sign_in();
}

#[tauri::command(rename_all = "snake_case")]
pub async fn ai_sign_out(state: App<'_>, provider_id: String) -> Result<()> {
    state.ai.sign_out(&provider_id).await
}

/// The conversations of the open workspace (all of them when no folder is
/// open), newest first.
#[tauri::command(async, rename_all = "snake_case")]
pub fn ai_sessions(state: App<'_>) -> Vec<AiSessionSummary> {
    let workspace = state
        .root_opt()
        .map(|root| root.to_string_lossy().into_owned());
    state.ai.sessions(workspace.as_deref())
}

#[tauri::command(async, rename_all = "snake_case")]
pub fn ai_session(state: App<'_>, id: String) -> Result<AiSession> {
    state.ai.session(&id)
}

#[tauri::command(async, rename_all = "snake_case")]
pub fn ai_create_session(state: App<'_>) -> Result<AiSession> {
    let workspace = state
        .root_opt()
        .map(|root| root.to_string_lossy().into_owned());
    state.ai.create_session(workspace)
}

#[tauri::command(async, rename_all = "snake_case")]
pub fn ai_delete_session(state: App<'_>, id: String) -> Result<()> {
    state.ai.delete_session(&id)
}

#[tauri::command(async, rename_all = "snake_case")]
pub fn ai_rename_session(state: App<'_>, id: String, title: String) -> Result<()> {
    state.ai.rename_session(&id, &title)
}

/// Hand the assistant what the settings say about it now: the settings
/// file may have been changed by hand since they were last applied.
fn apply_settings(state: &App<'_>) {
    let (instructions, co_author) = {
        let settings = state.settings.read();
        (
            settings.ai.instructions.clone(),
            settings.git.co_author_template(),
        )
    };
    state.ai.set_instructions(instructions);
    state.ai.set_co_author(co_author);
}

#[tauri::command(rename_all = "snake_case")]
pub async fn ai_send(state: App<'_>, request: AiSendRequest) -> Result<()> {
    apply_settings(&state);
    state.ai.send(request).await
}

/// Go on with a turn that ended in an error, without a new message.
#[tauri::command(rename_all = "snake_case")]
pub async fn ai_retry(state: App<'_>, request: AiSendRequest) -> Result<()> {
    apply_settings(&state);
    state.ai.retry(request).await
}

/// Take up the work of a conversation that was cut off by closing Quark.
#[tauri::command(rename_all = "snake_case")]
pub async fn ai_resume(state: App<'_>, request: AiSendRequest) -> Result<()> {
    apply_settings(&state);
    state.ai.resume(request).await
}

/// Send a message that waits its turn now, interrupting the assistant if it
/// is working.
#[tauri::command(rename_all = "snake_case")]
pub async fn ai_steer(state: App<'_>, session_id: String, queued_id: String) -> Result<()> {
    apply_settings(&state);
    state.ai.steer(&session_id, &queued_id).await
}

/// Take a message that waits its turn out of the queue.
#[tauri::command(rename_all = "snake_case")]
pub fn ai_unqueue(state: App<'_>, session_id: String, queued_id: String) -> Result<()> {
    state.ai.unqueue(&session_id, &queued_id)
}

/// Answer the questions the assistant put to the user.
#[tauri::command(rename_all = "snake_case")]
pub fn ai_answer(
    state: App<'_>,
    session_id: String,
    call_id: String,
    answers: Vec<AiAnswer>,
) -> Result<()> {
    state.ai.answer(&session_id, &call_id, answers)
}

/// Drop the goal a conversation works towards.
#[tauri::command(rename_all = "snake_case")]
pub fn ai_clear_goal(state: App<'_>, session_id: String) -> Result<()> {
    state.ai.clear_goal(&session_id)
}

/// Have the model write the message for the commit the user is about to
/// make. Nothing is committed.
#[tauri::command(rename_all = "snake_case")]
pub async fn ai_commit_message(state: App<'_>, request: AiCommitRequest) -> Result<String> {
    apply_settings(&state);
    state.ai.commit_message(request).await
}

/// Stop writing a commit message.
#[tauri::command(rename_all = "snake_case")]
pub fn ai_commit_message_cancel(state: App<'_>) {
    state.ai.cancel_commit_message();
}

#[tauri::command(rename_all = "snake_case")]
pub fn ai_cancel(state: App<'_>, session_id: String) {
    state.ai.cancel(&session_id);
}

#[tauri::command(rename_all = "snake_case")]
pub fn ai_decide(
    state: App<'_>,
    session_id: String,
    call_id: String,
    decision: ToolDecision,
) -> Result<()> {
    state.ai.decide(&session_id, &call_id, decision)
}

/// Answer an agent that asks before it acts with one of the answers it
/// offers.
#[tauri::command(rename_all = "snake_case")]
pub fn ai_choose(
    state: App<'_>,
    session_id: String,
    call_id: String,
    choice_id: String,
) -> Result<()> {
    state.ai.choose(&session_id, &call_id, &choice_id)
}

/// Change what the turn in progress may do without asking; calls that wait
/// for an answer and need none any more go ahead.
#[tauri::command(rename_all = "snake_case")]
pub fn ai_set_approval(state: App<'_>, session_id: String, approval: ApprovalPolicy) {
    state.ai.set_approval(&session_id, approval);
}

/// Take back what the assistant's file tools changed in its latest turn
/// that is not undone yet.
#[tauri::command(rename_all = "snake_case")]
pub async fn ai_undo_changes(state: App<'_>, session_id: String) -> Result<AiCheckpoint> {
    state.ai.undo_changes(&session_id).await
}

/// Bring back the changes that were undone last.
#[tauri::command(rename_all = "snake_case")]
pub async fn ai_redo_changes(state: App<'_>, session_id: String) -> Result<AiCheckpoint> {
    state.ai.redo_changes(&session_id).await
}

#[tauri::command(rename_all = "snake_case")]
pub fn ai_tools(state: App<'_>) -> Vec<AiToolInfo> {
    state.ai.tools()
}

/// The skills a `$` in a message can call.
#[tauri::command(async, rename_all = "snake_case")]
pub fn ai_skills(state: App<'_>) -> Vec<AiSkill> {
    state.ai.skills()
}

/// Start a new skill from a template; returns the path of its `SKILL.md`.
#[tauri::command(async, rename_all = "snake_case")]
pub fn ai_create_skill(state: App<'_>, name: String, scope: SkillScope) -> Result<String> {
    state.ai.create_skill(&name, scope)
}

/// The MCP servers that are configured and how each one is doing.
#[tauri::command(async, rename_all = "snake_case")]
pub fn ai_mcp_servers(state: App<'_>) -> McpOverview {
    state.ai.mcp_overview()
}

#[tauri::command(async, rename_all = "snake_case")]
pub fn ai_mcp_save(state: App<'_>, input: McpServerInput) -> Result<()> {
    state.ai.mcp_save(input)
}

#[tauri::command(async, rename_all = "snake_case")]
pub fn ai_mcp_remove(state: App<'_>, name: String, scope: McpScope) -> Result<()> {
    state.ai.mcp_remove(&name, scope)
}

#[tauri::command(async, rename_all = "snake_case")]
pub fn ai_mcp_set_enabled(
    state: App<'_>,
    name: String,
    scope: McpScope,
    enabled: bool,
) -> Result<()> {
    state.ai.mcp_set_enabled(&name, scope, enabled)
}

/// Allow a server that the open folder defines to start.
#[tauri::command(async, rename_all = "snake_case")]
pub fn ai_mcp_trust(state: App<'_>, name: String) -> Result<()> {
    state.ai.mcp_trust(&name)
}

#[tauri::command(async, rename_all = "snake_case")]
pub fn ai_mcp_restart(state: App<'_>, name: String) -> Result<()> {
    state.ai.mcp_restart(&name)
}
