// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! The assistant: forwards to `quark-ai`.

use quark_protocol::{
    Result,
    ai::{
        AiSendRequest, AiSession, AiSessionSummary, AiToolInfo, ModelInfo, ProviderConfig,
        ProviderInput, ProviderPreset, ProviderProbe, ToolDecision,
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

#[tauri::command(rename_all = "snake_case")]
pub async fn ai_send(state: App<'_>, request: AiSendRequest) -> Result<()> {
    let instructions = state.settings.read().ai.instructions.clone();
    state.ai.set_instructions(instructions);
    state.ai.send(request).await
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

#[tauri::command(rename_all = "snake_case")]
pub fn ai_tools(state: App<'_>) -> Vec<AiToolInfo> {
    state.ai.tools()
}
