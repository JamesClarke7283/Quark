// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! The debugger: forwards to `quark-debug`.

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::Arc,
};

use quark_protocol::{
    Result,
    debug::{
        BreakpointStatus, DebugAdapterInfo, DebugSessionId, DebugSessionInfo, DebugSpec,
        DebugThread, EvalResult, Scope, SourceBreakpoint, StackFrame, Variable,
    },
};

use quark_run::RunContext;

use super::App;

/// The Python interpreter for programs in `dir`, or in the workspace, for
/// finding debugpy and running what is debugged. Looks at the file system:
/// call it from a blocking thread.
fn python(ctx: Option<RunContext>, dir: Option<&Path>) -> Option<PathBuf> {
    quark_run::python_interpreter(&ctx?, dir)
}

/// Every debugger Quark knows, and whether it is installed. Asking each
/// tool for its version takes a moment, so this runs off the async threads.
#[tauri::command(rename_all = "snake_case")]
pub async fn debug_adapters(state: App<'_>) -> Result<Vec<DebugAdapterInfo>> {
    let debug = Arc::clone(&state.debug);
    let ctx = state.run_context(None).ok();
    super::blocking(move || Ok(debug.adapters(python(ctx, None).as_deref()))).await
}

#[tauri::command(rename_all = "snake_case")]
pub async fn debug_start(state: App<'_>, spec: DebugSpec) -> Result<DebugSessionInfo> {
    let root = state.root_opt();
    let ctx = state.run_context(None).ok();
    let dir = spec.cwd.clone().map(PathBuf::from);
    let python = super::blocking(move || Ok(python(ctx, dir.as_deref()))).await?;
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
