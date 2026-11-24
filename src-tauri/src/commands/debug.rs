// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! The debugger: forwards to `quark-debug`.

use std::{collections::BTreeMap, path::PathBuf};

use quark_protocol::{
    Result,
    debug::{
        BreakpointStatus, DebugAdapterInfo, DebugSessionId, DebugSessionInfo, DebugSpec,
        DebugThread, EvalResult, Scope, SourceBreakpoint, StackFrame, Variable,
    },
};

use super::App;
use crate::state::AppState;

/// The workspace's Python interpreter, when it is a single program (and not
/// a launcher such as `uv run`), for finding debugpy.
fn python(state: &AppState) -> Option<PathBuf> {
    let ctx = state.run_context(None).ok()?;
    let (program, args) = quark_run::python_command(&ctx)?;
    args.is_empty().then(|| PathBuf::from(program))
}

#[tauri::command(async, rename_all = "snake_case")]
pub fn debug_adapters(state: App<'_>) -> Vec<DebugAdapterInfo> {
    state.debug.adapters(python(&state).as_deref())
}

#[tauri::command(rename_all = "snake_case")]
pub async fn debug_start(state: App<'_>, spec: DebugSpec) -> Result<DebugSessionInfo> {
    let root = state.root_opt();
    let python = python(&state);
    state.debug.start(spec, root, python).await
}

#[tauri::command(rename_all = "snake_case")]
pub async fn debug_set_breakpoints(
    state: App<'_>,
    path: String,
    breakpoints: Vec<SourceBreakpoint>,
) -> Result<Vec<BreakpointStatus>> {
    state.debug.set_breakpoints(&path, breakpoints).await
}

#[tauri::command(rename_all = "snake_case")]
pub fn debug_breakpoints(state: App<'_>) -> BTreeMap<String, Vec<SourceBreakpoint>> {
    state.debug.breakpoints()
}

#[tauri::command(rename_all = "snake_case")]
pub async fn debug_resume(
    state: App<'_>,
    session: DebugSessionId,
    thread: Option<i64>,
) -> Result<()> {
    state.debug.resume(session, thread).await
}

#[tauri::command(rename_all = "snake_case")]
pub async fn debug_pause(
    state: App<'_>,
    session: DebugSessionId,
    thread: Option<i64>,
) -> Result<()> {
    state.debug.pause(session, thread).await
}

#[tauri::command(rename_all = "snake_case")]
pub async fn debug_step_over(state: App<'_>, session: DebugSessionId, thread: i64) -> Result<()> {
    state.debug.step_over(session, thread).await
}

#[tauri::command(rename_all = "snake_case")]
pub async fn debug_step_into(state: App<'_>, session: DebugSessionId, thread: i64) -> Result<()> {
    state.debug.step_into(session, thread).await
}

#[tauri::command(rename_all = "snake_case")]
pub async fn debug_step_out(state: App<'_>, session: DebugSessionId, thread: i64) -> Result<()> {
    state.debug.step_out(session, thread).await
}

#[tauri::command(rename_all = "snake_case")]
pub async fn debug_stop(state: App<'_>, session: DebugSessionId) -> Result<()> {
    state.debug.stop(session).await
}

#[tauri::command(rename_all = "snake_case")]
pub async fn debug_restart(state: App<'_>, session: DebugSessionId) -> Result<DebugSessionInfo> {
    state.debug.restart(session).await
}

#[tauri::command(rename_all = "snake_case")]
pub async fn debug_threads(state: App<'_>, session: DebugSessionId) -> Result<Vec<DebugThread>> {
    state.debug.threads(session).await
}

#[tauri::command(rename_all = "snake_case")]
pub async fn debug_stack(
    state: App<'_>,
    session: DebugSessionId,
    thread: i64,
) -> Result<Vec<StackFrame>> {
    state.debug.stack(session, thread).await
}

#[tauri::command(rename_all = "snake_case")]
pub async fn debug_scopes(
    state: App<'_>,
    session: DebugSessionId,
    frame: i64,
) -> Result<Vec<Scope>> {
    state.debug.scopes(session, frame).await
}

#[tauri::command(rename_all = "snake_case")]
pub async fn debug_variables(
    state: App<'_>,
    session: DebugSessionId,
    variables_ref: i64,
) -> Result<Vec<Variable>> {
    state.debug.variables(session, variables_ref).await
}

#[tauri::command(rename_all = "snake_case")]
pub async fn debug_evaluate(
    state: App<'_>,
    session: DebugSessionId,
    frame: Option<i64>,
    expression: String,
    context: String,
) -> Result<EvalResult> {
    state
        .debug
        .evaluate(session, frame, &expression, &context)
        .await
}

#[tauri::command(rename_all = "snake_case")]
pub async fn debug_send_input(state: App<'_>, session: DebugSessionId, text: String) -> Result<()> {
    state.debug.send_input(session, &text).await
}

#[tauri::command(rename_all = "snake_case")]
pub fn debug_sessions(state: App<'_>) -> Vec<DebugSessionInfo> {
    state.debug.sessions()
}
