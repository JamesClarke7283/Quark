// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! Tools that extend what the assistant can do: loading a skill, and looking
//! after the MCP servers (seeing how they are doing, connecting a new one,
//! taking one out).

use std::time::Duration;

use quark_protocol::ai::{McpScope, McpServer, McpServerInput, McpState};
use serde_json::Value;

use super::{ToolContext, ToolOutcome, optional_text, text};
use crate::skills;

/// How long adding a server waits for it to come up before reporting.
const START_WAIT: Duration = Duration::from_secs(45);
/// Lines of a failed server's output that are shown to the model.
const LOG_TAIL: usize = 20;

pub(super) async fn skill(ctx: &ToolContext, args: &Value) -> Result<ToolOutcome, String> {
    let name = text(args, "name")?
        .trim()
        .trim_start_matches('$')
        .to_owned();
    let file = optional_text(args, "file")?.map(str::to_owned);
    let root = ctx.host.workspace_root();
    let dirs = ctx.skills.clone();
    // Looked up afresh, so that a skill written a moment ago is found.
    let loaded = tokio::task::spawn_blocking(move || {
        let found = skills::discover(root.as_deref(), &dirs);
        let Some(skill) = skills::find(&found, &name) else {
            let known: Vec<&str> = found.iter().map(|skill| skill.info.name.as_str()).collect();
            return Err(if known.is_empty() {
                format!("There is no skill called `{name}`: no skills are installed.")
            } else {
                format!(
                    "There is no skill called `{name}`. The skills are: {}.",
                    known.join(", ")
                )
            });
        };
        match file {
            Some(file) => skill.file(&file),
            None => skill.instructions(),
        }
    })
    .await
    .map_err(|_| "The tool stopped unexpectedly.".to_owned())??;
    Ok(ToolOutcome::done(true, &loaded, None, Vec::new()))
}

fn scope_name(scope: McpScope) -> &'static str {
    match scope {
        McpScope::User => "user",
        McpScope::Workspace => "workspace",
        McpScope::Project => "project (.mcp.json)",
    }
}

/// One server as the model reads about it.
fn describe(server: &McpServer) -> String {
    let state = match server.state {
        _ if server.shadowed => {
            "not used: another server of this name is defined nearer the project"
        }
        McpState::Disabled => "switched off",
        McpState::NeedsApproval => {
            "waiting for the user to allow it in Settings, under MCP servers (the open folder \
             defines it)"
        }
        McpState::Starting => "starting",
        McpState::Ready => "connected",
        McpState::Failed => "failed",
    };
    let mut out = format!(
        "- {} [{}] {}: {}\n",
        server.name,
        scope_name(server.scope),
        state,
        server.summary
    );
    if let Some(message) = &server.message {
        out.push_str(&format!("  Problem: {message}\n"));
    }
    if server.state == McpState::Failed && !server.log.trim().is_empty() {
        out.push_str("  What it wrote before it stopped:\n");
        let lines: Vec<&str> = server.log.lines().collect();
        for line in &lines[lines.len().saturating_sub(LOG_TAIL)..] {
            out.push_str(&format!("    {line}\n"));
        }
    }
    if !server.tools.is_empty() {
        let names: Vec<&str> = server
            .tools
            .iter()
            .map(|tool| tool.exposed.as_str())
            .collect();
        out.push_str(&format!("  Tools: {}\n", names.join(", ")));
    }
    out
}

pub(super) async fn mcp_servers(ctx: &ToolContext) -> Result<ToolOutcome, String> {
    let overview = ctx.mcp.overview();
    let mut out = String::new();
    if overview.servers.is_empty() {
        out.push_str("No MCP servers are configured.\n");
    }
    for server in &overview.servers {
        out.push_str(&describe(server));
    }
    for problem in &overview.problems {
        out.push_str(&format!("Problem: {problem}\n"));
    }
    out.push_str(&format!(
        "\nServers for every folder are kept in {}",
        overview.user_file
    ));
    match &overview.workspace_file {
        Some(file) => out.push_str(&format!(", servers of this folder in {file}.\n")),
        None => out.push_str(".\n"),
    }
    Ok(ToolOutcome::done(true, &out, None, Vec::new()))
}

fn scope_of(args: &Value) -> Result<McpScope, String> {
    match optional_text(args, "scope")?.map(str::trim) {
        None | Some("user") => Ok(McpScope::User),
        Some("workspace") => Ok(McpScope::Workspace),
        Some(other) => Err(format!(
            "The argument `scope` must be \"user\" or \"workspace\", not \"{other}\"."
        )),
    }
}

pub(super) async fn mcp_add_server(ctx: &ToolContext, args: &Value) -> Result<ToolOutcome, String> {
    let name = text(args, "name")?.trim().to_owned();
    let config = match args.get("config") {
        Some(config @ Value::Object(_)) => config.clone(),
        // Models sometimes send the object as a string of JSON.
        Some(Value::String(json)) => match serde_json::from_str::<Value>(json) {
            Ok(config @ Value::Object(_)) => config,
            _ => return Err("The argument `config` must be a JSON object.".to_owned()),
        },
        Some(Value::Null) | None => return Err("The argument `config` is missing.".to_owned()),
        Some(_) => return Err("The argument `config` must be a JSON object.".to_owned()),
    };
    let scope = scope_of(args)?;
    ctx.mcp
        .save(&McpServerInput {
            name: name.clone(),
            scope,
            config,
        })
        .map_err(|error| error.message)?;
    let Some(server) = ctx.mcp.wait_for(&name, START_WAIT).await else {
        return Err(format!(
            "The server `{name}` was written to the configuration but is not in use. Call \
             mcp_servers to see why."
        ));
    };
    let written = format!("The server `{name}` was saved in {}.", server.file);
    match server.state {
        McpState::Ready => {
            let tools: Vec<&str> = server
                .tools
                .iter()
                .map(|tool| tool.exposed.as_str())
                .collect();
            let offer = if tools.is_empty() {
                "It is connected and offers no tools.".to_owned()
            } else {
                format!(
                    "It is connected. From your next step on you can call its tools: {}.",
                    tools.join(", ")
                )
            };
            Ok(ToolOutcome::done(
                true,
                &format!("{written} {offer}"),
                None,
                vec![server.file.clone()],
            ))
        }
        McpState::Starting => Ok(ToolOutcome::done(
            true,
            &format!(
                "{written} It is still starting after {} seconds; call mcp_servers in a moment \
                 to see whether it came up.",
                START_WAIT.as_secs()
            ),
            None,
            vec![server.file.clone()],
        )),
        _ => Ok(ToolOutcome::done(
            false,
            &format!(
                "{written} It did not start:\n{}\nCorrect the definition by calling \
                 mcp_add_server again with the same name, or take it out with mcp_remove_server.",
                describe(&server)
            ),
            None,
            vec![server.file.clone()],
        )),
    }
}

pub(super) async fn mcp_remove_server(
    ctx: &ToolContext,
    args: &Value,
) -> Result<ToolOutcome, String> {
    let name = text(args, "name")?.trim().to_owned();
    // Without a scope, the server that is in use is the one meant.
    let scope = match optional_text(args, "scope")? {
        Some(_) => scope_of(args)?,
        None => ctx
            .mcp
            .server(&name)
            .map(|server| server.scope)
            .ok_or_else(|| format!("There is no MCP server called `{name}`."))?,
    };
    ctx.mcp
        .remove(&name, scope)
        .map_err(|error| error.message)?;
    Ok(ToolOutcome::done(
        true,
        &format!("The server `{name}` was removed and stopped."),
        None,
        Vec::new(),
    ))
}
