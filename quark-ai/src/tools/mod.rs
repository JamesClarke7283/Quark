// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! The assistant's tools: what the model may call, how each call is
//! described to the user, and running them.

mod command;
mod extend;
pub(crate) mod fetch;
pub(crate) mod files;
pub(crate) mod output;
pub(crate) mod path;

use std::{path::Path, sync::Arc};

use quark_protocol::ai::{
    ASK_TOOL, AiQuestion, AiToolInfo, ApprovalPolicy, MAX_QUESTIONS, ToolResult,
};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use crate::{
    error::clip,
    host::{BrowserAction, ToolHost},
    mcp::{self, Mcp, Snapshot},
    net::HttpClients,
    skills::SkillDirs,
    wire::ToolSpec,
};
use output::{DISPLAY_OUTPUT_LIMIT, MODEL_OUTPUT_LIMIT, cap};
use path::summary_path;

/// What a tool touches, which decides when it needs the user's consent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Class {
    /// Looks, changes nothing.
    Read,
    /// Changes files in the workspace.
    Edit,
    /// Runs programs, drives the browser or reaches the network.
    Act,
}

impl Class {
    /// Whether the user is asked before a tool of this class runs under
    /// `policy`.
    pub(crate) fn needs_approval(self, policy: ApprovalPolicy) -> bool {
        !matches!(
            (self, policy),
            (Class::Read, _) | (_, ApprovalPolicy::Auto) | (Class::Edit, ApprovalPolicy::AutoEdit)
        )
    }
}

/// The tool that loads a skill; offered only when there are skills.
const SKILL_TOOL: &str = "skill";
/// The tool with which the model says that the goal of the conversation is
/// met, or cannot be; offered only while there is a goal to work on.
pub(crate) const GOAL_TOOL: &str = "finish_goal";
/// The tool that keeps the list of subtasks of the work at hand.
pub(crate) const TASKS_TOOL: &str = "update_tasks";
/// The tool that hands a piece of work to a subagent.
pub(crate) const SUBAGENT_TOOL: &str = "subagent";
/// The most subtasks a list may have.
const MAX_TASKS: usize = 40;
/// The most tools a request may carry: what providers accept.
const MAX_TOOLS: usize = 128;

/// One tool as it is declared.
pub(crate) struct ToolDef {
    pub name: &'static str,
    pub description: &'static str,
    pub class: Class,
    /// `(name, type, description, required)` of each parameter.
    params: &'static [(&'static str, &'static str, &'static str, bool)],
}

const TOOLS: &[ToolDef] = &[
    ToolDef {
        name: "read_file",
        description: "Read a text file of the workspace. Lines are returned with their numbers. \
                      Reads the first 2000 lines unless offset and limit say otherwise.",
        class: Class::Read,
        params: &[
            (
                "path",
                "string",
                "Path of the file, relative to the workspace root.",
                true,
            ),
            (
                "offset",
                "integer",
                "The line to start at (1 is the first line).",
                false,
            ),
            ("limit", "integer", "How many lines to read.", false),
        ],
    },
    ToolDef {
        name: "list_directory",
        description: "List the files and folders of a directory as a tree. Files ignored by Git \
                      are left out.",
        class: Class::Read,
        params: &[
            (
                "path",
                "string",
                "The directory; the workspace root when omitted.",
                false,
            ),
            (
                "depth",
                "integer",
                "How many levels to descend (default 2).",
                false,
            ),
        ],
    },
    ToolDef {
        name: "find_files",
        description: "Find files by a glob pattern such as **/*.rs or src/**/test_*.py. Newest \
                      files first; files ignored by Git are left out.",
        class: Class::Read,
        params: &[
            ("pattern", "string", "The glob pattern.", true),
            (
                "path",
                "string",
                "The directory to look in; the workspace root when omitted.",
                false,
            ),
        ],
    },
    ToolDef {
        name: "search",
        description: "Search the contents of the workspace's files. Returns matching lines as \
                      path:line: text.",
        class: Class::Read,
        params: &[
            (
                "pattern",
                "string",
                "The text to look for (a regular expression when regex is true).",
                true,
            ),
            (
                "path",
                "string",
                "The file or directory to search; the workspace root when omitted.",
                false,
            ),
            (
                "include",
                "string",
                "Only search files matching this glob, e.g. *.ts.",
                false,
            ),
            (
                "regex",
                "boolean",
                "Treat the pattern as a regular expression.",
                false,
            ),
            (
                "case_sensitive",
                "boolean",
                "Match upper and lower case exactly.",
                false,
            ),
        ],
    },
    ToolDef {
        name: "diagnostics",
        description: "The errors and warnings the IDE currently reports, for one file or the \
                      whole workspace.",
        class: Class::Read,
        params: &[(
            "path",
            "string",
            "The file to report on; everything when omitted.",
            false,
        )],
    },
    ToolDef {
        name: "write_file",
        description: "Create a file or replace its whole content. Missing folders are created. \
                      Prefer edit_file for changing part of an existing file.",
        class: Class::Edit,
        params: &[
            (
                "path",
                "string",
                "Path of the file, relative to the workspace root.",
                true,
            ),
            ("content", "string", "The complete new content.", true),
        ],
    },
    ToolDef {
        name: "edit_file",
        description: "Replace an exact piece of text in a file. old_string must match the file \
                      exactly, including indentation, and must occur once unless replace_all is \
                      true.",
        class: Class::Edit,
        params: &[
            (
                "path",
                "string",
                "Path of the file, relative to the workspace root.",
                true,
            ),
            ("old_string", "string", "The text to replace.", true),
            (
                "new_string",
                "string",
                "The text to put in its place.",
                true,
            ),
            ("replace_all", "boolean", "Replace every occurrence.", false),
        ],
    },
    ToolDef {
        name: "delete_file",
        description: "Delete a file.",
        class: Class::Edit,
        params: &[(
            "path",
            "string",
            "Path of the file, relative to the workspace root.",
            true,
        )],
    },
    ToolDef {
        name: "move_file",
        description: "Move or rename a file or folder.",
        class: Class::Edit,
        params: &[
            ("from", "string", "The current path.", true),
            (
                "to",
                "string",
                "The new path; nothing may exist there yet.",
                true,
            ),
        ],
    },
    ToolDef {
        name: "run_command",
        description: "Run a shell command in the workspace and return its output and exit code. \
                      The command gets no input. Use it to build, test and inspect the project.",
        class: Class::Act,
        params: &[
            ("command", "string", "The command line.", true),
            (
                "cwd",
                "string",
                "The directory to run in; the workspace root when omitted.",
                false,
            ),
            (
                "timeout_seconds",
                "integer",
                "Stop the command after this long (default 120, at most 600).",
                false,
            ),
        ],
    },
    ToolDef {
        name: "fetch_url",
        description: "Fetch a web page or text resource and return its readable text.",
        class: Class::Act,
        params: &[("url", "string", "An http or https URL.", true)],
    },
    ToolDef {
        name: "browser_snapshot",
        description: "Describe the page shown in the IDE's browser pane: title, address and its \
                      interactive elements, each with a reference for the other browser tools.",
        class: Class::Read,
        params: &[],
    },
    ToolDef {
        name: "browser_console",
        description: "Console messages and uncaught errors of the page in the browser pane since \
                      the last call.",
        class: Class::Read,
        params: &[],
    },
    ToolDef {
        name: "browser_navigate",
        description: "Open a URL in the IDE's browser pane, for example the application under \
                      test on localhost.",
        class: Class::Act,
        params: &[("url", "string", "The address to open.", true)],
    },
    ToolDef {
        name: "browser_click",
        description: "Click an element of the page in the browser pane.",
        class: Class::Act,
        params: &[(
            "target",
            "string",
            "The element's reference from browser_snapshot, or a CSS selector.",
            true,
        )],
    },
    ToolDef {
        name: "browser_type",
        description: "Type text into an element of the page in the browser pane.",
        class: Class::Act,
        params: &[
            (
                "target",
                "string",
                "The element's reference from browser_snapshot, or a CSS selector.",
                true,
            ),
            ("text", "string", "The text to type.", true),
            ("submit", "boolean", "Press Enter afterwards.", false),
        ],
    },
    ToolDef {
        name: "browser_press_key",
        description: "Press a key in the browser pane, such as Enter, Escape or ArrowDown.",
        class: Class::Act,
        params: &[("key", "string", "The key's name.", true)],
    },
    ToolDef {
        name: "browser_evaluate",
        description: "Evaluate a JavaScript expression in the page in the browser pane and return \
                      its result as JSON.",
        class: Class::Act,
        params: &[("script", "string", "The expression.", true)],
    },
    ToolDef {
        name: "browser_back",
        description: "Go back in the browser pane's history.",
        class: Class::Act,
        params: &[],
    },
    ToolDef {
        name: "browser_forward",
        description: "Go forward in the browser pane's history.",
        class: Class::Act,
        params: &[],
    },
    ToolDef {
        name: "browser_reload",
        description: "Reload the page in the browser pane.",
        class: Class::Act,
        params: &[],
    },
    ToolDef {
        name: SKILL_TOOL,
        description: "Load a skill: instructions for one kind of task, listed under Skills. \
                      Call it with the skill's name before you start such a task. With `file`, \
                      read one of the files that come with the skill instead.",
        class: Class::Read,
        params: &[
            ("name", "string", "The skill's name.", true),
            (
                "file",
                "string",
                "A file of the skill to read, relative to the skill's folder.",
                false,
            ),
        ],
    },
    ToolDef {
        name: "mcp_servers",
        description: "List the MCP (Model Context Protocol) servers that are configured: \
                      whether each one is connected, the tools it offers, and, when one failed \
                      to start, why.",
        class: Class::Read,
        params: &[],
    },
    ToolDef {
        name: "mcp_add_server",
        description: "Connect an MCP server, or replace the definition of one, and start it. Its \
                      tools are yours from the next step on, named mcp__<server>__<tool>. Use it \
                      when a task needs a service you have no tool for and an MCP server for it \
                      exists. `config` is the server's entry in Claude's `mcpServers` format: \
                      {\"command\": \"npx\", \"args\": [\"-y\", \"some-server\"], \"env\": {\"KEY\": \
                      \"value\"}} for a program that is started, or {\"type\": \"http\", \"url\": \
                      \"https://example.com/mcp\", \"headers\": {\"Authorization\": \"Bearer \
                      ${TOKEN}\"}} for a server reached over the network. ${NAME} stands for an \
                      environment variable and ${QUARK_WORKSPACE} for the open folder. Never make \
                      up a key or token: ask the user for it, or refer to an environment variable.",
        class: Class::Act,
        params: &[
            (
                "name",
                "string",
                "A short name for the server: letters, digits, hyphens and underscores.",
                true,
            ),
            ("config", "object", "The server's definition.", true),
            (
                "scope",
                "string",
                "\"user\" (the default) keeps the server for every folder, in the user's own \
                 configuration. \"workspace\" writes it into the open folder's .quark/mcp.json, \
                 for a server that belongs to this project and holds no secrets.",
                false,
            ),
        ],
    },
    ToolDef {
        name: "mcp_remove_server",
        description: "Stop an MCP server and take it out of the configuration.",
        class: Class::Act,
        params: &[
            ("name", "string", "The server's name.", true),
            (
                "scope",
                "string",
                "\"user\" or \"workspace\"; the server that is in use when omitted.",
                false,
            ),
        ],
    },
    ToolDef {
        name: ASK_TOOL,
        description: "Ask the user one to four questions and wait for the answers. Use it when \
                      a decision is theirs to make and you cannot settle it from the request, \
                      the code or a sensible default: which of several approaches, what a vague \
                      requirement means, whether to take a risky step. Give each question two to \
                      four options, the one you recommend first. Do not add an option for \
                      \"other\": the user can always type an answer of their own. Do not ask \
                      what you can find out yourself, and do not ask for permission to go on.",
        class: Class::Read,
        params: &[],
    },
    ToolDef {
        name: GOAL_TOOL,
        description: "Say that the goal the user set for this conversation is met, or that it \
                      cannot be met. Call it only when you have checked: run the tests, look at \
                      the result. Until you call it you are sent back to work on the goal.",
        class: Class::Read,
        params: &[
            (
                "met",
                "boolean",
                "true when the goal is met; false when it cannot be met and you are giving up.",
                true,
            ),
            (
                "evidence",
                "string",
                "What shows that the goal is met (what you ran or looked at, and what came of \
                 it), or what stands in the way.",
                true,
            ),
        ],
    },
    ToolDef {
        name: TASKS_TOOL,
        description: "Keep the list of subtasks of the work at hand, which the user sees as a \
                      checklist. Use it for work of three steps or more: write the list before \
                      you start, then call it again with the whole list whenever a subtask is \
                      begun, done or added. Have one subtask in progress at a time, and mark it \
                      done as soon as it is, not at the end.",
        class: Class::Read,
        params: &[],
    },
    ToolDef {
        name: SUBAGENT_TOOL,
        description: "Hand a piece of work that stands on its own to a subagent: a second \
                      assistant that starts with a fresh context, has the same tools as you \
                      (except asking the user and delegating again) and is bound by the same \
                      limits on what may happen without the user's consent. It works by itself \
                      and answers with a report; only the report comes back into this \
                      conversation, so your own context stays free of what it read. Use it to \
                      look into a question across many files, for a subtask that needs nothing \
                      from the others, or to do several such things at once (call it several \
                      times in one step). It has not seen this conversation: say everything it \
                      needs to know, what to return, and whether it may change files.",
        class: Class::Read,
        params: &[
            (
                "description",
                "string",
                "What it is about, in three to six words: the user sees this.",
                true,
            ),
            (
                "prompt",
                "string",
                "The task in full, with everything the subagent needs to know.",
                true,
            ),
        ],
    },
    ToolDef {
        name: "browser_wait",
        description: "Wait for the page in the browser pane to settle.",
        class: Class::Act,
        params: &[(
            "ms",
            "integer",
            "How long to wait, in milliseconds (at most 10000).",
            true,
        )],
    },
];

/// The arguments of the tool that asks the user: questions, each with the
/// answers it offers.
fn ask_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "questions": {
                "type": "array",
                "minItems": 1,
                "maxItems": MAX_QUESTIONS,
                "description": "The questions, one to four of them.",
                "items": {
                    "type": "object",
                    "properties": {
                        "question": {
                            "type": "string",
                            "description": "The question in full, ending with a question mark.",
                        },
                        "header": {
                            "type": "string",
                            "description": "One or two words naming what is being decided, such as \"Database\".",
                        },
                        "options": {
                            "type": "array",
                            "minItems": 2,
                            "maxItems": 4,
                            "description": "The answers to choose from, the recommended one first.",
                            "items": {
                                "type": "object",
                                "properties": {
                                    "label": {
                                        "type": "string",
                                        "description": "The answer in one to five words.",
                                    },
                                    "description": {
                                        "type": "string",
                                        "description": "What choosing it means or leads to.",
                                    },
                                },
                                "required": ["label"],
                                "additionalProperties": false,
                            },
                        },
                        "multi_select": {
                            "type": "boolean",
                            "description": "true when more than one option may be chosen.",
                        },
                    },
                    "required": ["question", "options"],
                    "additionalProperties": false,
                },
            },
        },
        "required": ["questions"],
        "additionalProperties": false,
    })
}

/// The arguments of the tool that keeps the subtasks: the whole list.
fn tasks_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "tasks": {
                "type": "array",
                "minItems": 1,
                "maxItems": MAX_TASKS,
                "description": "Every subtask, in the order they are worked on.",
                "items": {
                    "type": "object",
                    "properties": {
                        "title": {
                            "type": "string",
                            "description": "The subtask in a few words, as a thing to do: \"Add the parser tests\".",
                        },
                        "status": {
                            "type": "string",
                            "enum": ["pending", "in_progress", "done"],
                        },
                    },
                    "required": ["title", "status"],
                    "additionalProperties": false,
                },
            },
        },
        "required": ["tasks"],
        "additionalProperties": false,
    })
}

/// The subtasks in the arguments of a [`TASKS_TOOL`] call, as a checklist
/// (`[x]` done, `[~]` in progress, `[ ]` to do) with how many are done and
/// how many there are. `Err` says what is wrong, in words for the model.
pub(crate) fn task_list(args: &Value) -> Result<(String, usize, usize), String> {
    let Some(tasks) = args.get("tasks").and_then(Value::as_array) else {
        return Err(format!(
            "`{TASKS_TOOL}` takes the whole list: \"tasks\": [{{\"title\": …, \"status\": \
             \"pending\" | \"in_progress\" | \"done\"}}]."
        ));
    };
    let mut list = String::new();
    let (mut done, mut total) = (0, 0);
    for task in tasks.iter().take(MAX_TASKS) {
        let title = task
            .get("title")
            .or_else(|| task.get("content"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        if title.is_empty() {
            continue;
        }
        let mark = match task
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or("pending")
        {
            "done" | "completed" | "complete" => {
                done += 1;
                "[x]"
            }
            "in_progress" | "in-progress" | "active" | "doing" => "[~]",
            "pending" | "todo" | "open" => "[ ]",
            other => {
                return Err(format!(
                    "\"{other}\" is not a status. Use \"pending\", \"in_progress\" or \"done\"."
                ));
            }
        };
        total += 1;
        list.push_str(&format!(
            "{mark} {}\n",
            title.lines().next().unwrap_or(title)
        ));
    }
    if total == 0 {
        return Err("The list has no subtask with a title.".to_owned());
    }
    Ok((list.trim_end().to_owned(), done, total))
}

impl ToolDef {
    /// The JSON Schema of the tool's arguments.
    fn schema(&self) -> Value {
        if self.name == ASK_TOOL {
            return ask_schema();
        }
        if self.name == TASKS_TOOL {
            return tasks_schema();
        }
        let properties: serde_json::Map<String, Value> = self
            .params
            .iter()
            .map(|(name, kind, description, _)| {
                (
                    (*name).to_owned(),
                    json!({ "type": kind, "description": description }),
                )
            })
            .collect();
        let required: Vec<&str> = self
            .params
            .iter()
            .filter(|(_, _, _, required)| *required)
            .map(|(name, _, _, _)| *name)
            .collect();
        json!({
            "type": "object",
            "properties": properties,
            "required": required,
            "additionalProperties": false,
        })
    }
}

pub(crate) fn find(name: &str) -> Option<&'static ToolDef> {
    TOOLS.iter().find(|tool| tool.name == name)
}

/// What the tool called `name` touches. A tool of an MCP server may do
/// anything, whatever the server says about it: it acts.
pub(crate) fn class_of(name: &str, servers: &Snapshot) -> Option<Class> {
    match find(name) {
        Some(tool) => Some(tool.class),
        None => servers.find(name).map(|_| Class::Act),
    }
}

/// The tools as models are told about them: Quark's own, then those of the
/// MCP servers that are running.
pub(crate) fn specs(servers: &Snapshot, with_skills: bool, with_goal: bool) -> Vec<ToolSpec> {
    let own = TOOLS
        .iter()
        .filter(|tool| with_skills || tool.name != SKILL_TOOL)
        .filter(|tool| with_goal || tool.name != GOAL_TOOL)
        .map(|tool| ToolSpec {
            name: tool.name.to_owned(),
            description: tool.description.to_owned(),
            parameters: tool.schema(),
        });
    let lent = servers.tools.iter().map(|tool| ToolSpec {
        name: tool.exposed.clone(),
        description: tool.description.clone(),
        parameters: tool.schema.clone(),
    });
    let all: Vec<ToolSpec> = own.chain(lent).collect();
    if all.len() > MAX_TOOLS {
        log::warn!(
            "{} tools are available but a request can carry {MAX_TOOLS}; the last {} of the MCP \
             servers are left out",
            all.len(),
            all.len() - MAX_TOOLS
        );
    }
    all.into_iter().take(MAX_TOOLS).collect()
}

/// The tools a subagent has: everything but what is the main assistant's
/// own to do — asking the user, saying the goal is met, keeping the list of
/// subtasks, delegating again.
pub(crate) fn subagent_specs(servers: &Snapshot, with_skills: bool) -> Vec<ToolSpec> {
    specs(servers, with_skills, false)
        .into_iter()
        .filter(|tool| ![ASK_TOOL, TASKS_TOOL, SUBAGENT_TOOL].contains(&tool.name.as_str()))
        .collect()
}

/// Whether a subagent may call the tool called `name`.
pub(crate) fn subagent_may(name: &str) -> bool {
    ![ASK_TOOL, GOAL_TOOL, TASKS_TOOL, SUBAGENT_TOOL].contains(&name)
}

/// The tools as the interface lists them.
pub(crate) fn infos() -> Vec<AiToolInfo> {
    TOOLS
        .iter()
        .map(|tool| AiToolInfo {
            name: tool.name.to_owned(),
            description: tool.description.to_owned(),
            mutating: tool.class != Class::Read,
        })
        .collect()
}

/// What tools work with.
pub(crate) struct ToolContext {
    pub host: Arc<dyn ToolHost>,
    pub http: HttpClients,
    /// Fires when the user cancels the turn.
    pub cancel: CancellationToken,
    /// The MCP servers, whose tools are called through here.
    pub mcp: Arc<Mcp>,
    /// Where the user's skills are.
    pub skills: SkillDirs,
    /// Where a tool keeps what it is about to change, so that the turn's
    /// changes can be undone. `None` where nothing is kept.
    pub journal: Option<crate::checkpoints::Journal>,
    /// The directories whose own `AGENTS.md` the model has been handed in
    /// this turn: each is handed over once, when a file below it is first
    /// touched.
    pub told: Told,
}

/// See [`ToolContext::told`].
pub(crate) type Told = Arc<parking_lot::Mutex<std::collections::HashSet<String>>>;

/// The instructions of the directory a file tool has just worked in, when
/// that directory (or one above it, below the root) has an `AGENTS.md` of
/// its own which the model has not been handed yet: by the convention the
/// closest such file counts for a file, so the model gets it the moment it
/// goes there.
fn guidance(ctx: &ToolContext, name: &str, args: &Value) -> Option<String> {
    let key = match name {
        "read_file" | "write_file" | "edit_file" | "delete_file" => "path",
        "move_file" => "to",
        _ => return None,
    };
    let space = path::Workspace::open(ctx.host.workspace_root()).ok()?;
    let file = space.resolve(args.get(key)?.as_str()?).ok()?;
    let (dir, text) = crate::instructions::nearest(space.real_root(), &file.real)?;
    if !ctx.told.lock().insert(dir.clone()) {
        return None;
    }
    // Reading the file itself is being told.
    if file
        .real
        .file_name()
        .is_some_and(|name| name == crate::instructions::AGENTS_FILE)
    {
        return None;
    }
    Some(format!(
        "\n\n[Note from the IDE: files under `{dir}/` have instructions of their own, in \
         {dir}/AGENTS.md. There they take precedence over the project's general instructions:]\n\
         {text}"
    ))
}

impl ToolContext {
    /// Keep what `file` is now: it is about to be changed.
    pub(crate) async fn keep(&self, file: &path::Resolved) {
        if let Some(journal) = &self.journal {
            journal.keep(&file.ide, &file.real).await;
        }
    }
}

/// What a tool call came to.
#[derive(Debug, Clone)]
pub(crate) struct ToolOutcome {
    /// What the model reads.
    pub model_output: String,
    /// What the interface shows.
    pub result: ToolResult,
}

impl ToolOutcome {
    pub(crate) fn failure(message: impl Into<String>) -> Self {
        let message = message.into();
        Self {
            result: ToolResult {
                ok: false,
                output: cap(&message, DISPLAY_OUTPUT_LIMIT),
                diff: None,
                paths: Vec::new(),
            },
            model_output: cap(&message, MODEL_OUTPUT_LIMIT),
        }
    }

    pub(crate) fn done(ok: bool, text: &str, diff: Option<String>, paths: Vec<String>) -> Self {
        Self {
            model_output: cap(text, MODEL_OUTPUT_LIMIT),
            result: ToolResult {
                ok,
                output: cap(text, DISPLAY_OUTPUT_LIMIT),
                diff,
                paths,
            },
        }
    }
}

/// A string argument that must be there.
fn text<'a>(args: &'a Value, name: &str) -> Result<&'a str, String> {
    match args.get(name) {
        Some(Value::String(value)) => Ok(value),
        Some(Value::Null) | None => Err(format!("The argument `{name}` is missing.")),
        Some(_) => Err(format!("The argument `{name}` must be a string.")),
    }
}

fn optional_text<'a>(args: &'a Value, name: &str) -> Result<Option<&'a str>, String> {
    match args.get(name) {
        Some(Value::String(value)) if value.trim().is_empty() => Ok(None),
        Some(Value::String(value)) => Ok(Some(value)),
        Some(Value::Null) | None => Ok(None),
        Some(_) => Err(format!("The argument `{name}` must be a string.")),
    }
}

/// A whole number; models also send numbers as strings and floats.
fn optional_number(args: &Value, name: &str) -> Result<Option<u64>, String> {
    let wrong = || format!("The argument `{name}` must be a whole number.");
    match args.get(name) {
        Some(Value::Null) | None => Ok(None),
        Some(Value::Number(number)) => number
            .as_u64()
            .or_else(|| {
                number
                    .as_f64()
                    .filter(|n| *n >= 0.0 && n.fract() == 0.0)
                    .map(|n| n as u64)
            })
            .map(Some)
            .ok_or_else(wrong),
        Some(Value::String(value)) => value.trim().parse().map(Some).map_err(|_| wrong()),
        Some(_) => Err(wrong()),
    }
}

fn flag(args: &Value, name: &str) -> Result<bool, String> {
    match args.get(name) {
        Some(Value::Null) | None => Ok(false),
        Some(Value::Bool(value)) => Ok(*value),
        Some(Value::String(value)) if value == "true" => Ok(true),
        Some(Value::String(value)) if value == "false" => Ok(false),
        Some(_) => Err(format!("The argument `{name}` must be true or false.")),
    }
}

/// The arguments of a call as JSON; what models send for "no arguments"
/// (nothing, `null`) counts as an empty object.
fn parse_args(raw: &str) -> Result<Value, String> {
    let raw = raw.trim();
    if raw.is_empty() || raw == "null" {
        return Ok(json!({}));
    }
    match serde_json::from_str::<Value>(raw) {
        Ok(value @ Value::Object(_)) => Ok(value),
        Ok(_) => Err("The arguments must be a JSON object.".to_owned()),
        Err(error) => Err(format!("The arguments are not valid JSON ({error}).")),
    }
}

/// One line that tells the user what a call does.
pub(crate) fn summarize(name: &str, raw_args: &str, root: Option<&Path>) -> String {
    let args = parse_args(raw_args).unwrap_or_else(|_| json!({}));
    let get = |key: &str| {
        args.get(key)
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_owned()
    };
    let at = |key: &str| summary_path(root, &get(key));
    let quoted = |key: &str| format!("\u{201c}{}\u{201d}", clip(&get(key), 60));
    match name {
        "read_file" => {
            let lines = match (
                args.get("offset").and_then(Value::as_u64),
                args.get("limit").and_then(Value::as_u64),
            ) {
                (Some(offset), Some(limit)) => {
                    format!(" (lines {offset}–{})", offset + limit.saturating_sub(1))
                }
                (Some(offset), None) => format!(" (from line {offset})"),
                (None, Some(limit)) => format!(" (lines 1–{limit})"),
                (None, None) => String::new(),
            };
            format!("Read {}{lines}", at("path"))
        }
        "list_directory" if get("path").is_empty() => "List the workspace".into(),
        "list_directory" => format!("List {}", at("path")),
        "find_files" => format!("Find files matching {}", clip(&get("pattern"), 60)),
        "search" if get("path").is_empty() => format!("Search for {}", quoted("pattern")),
        "search" => format!("Search for {} in {}", quoted("pattern"), at("path")),
        "diagnostics" if get("path").is_empty() => "Check the workspace's problems".into(),
        "diagnostics" => format!("Check problems in {}", at("path")),
        "write_file" => format!("Write {}", at("path")),
        "edit_file" => format!("Edit {}", at("path")),
        "delete_file" => format!("Delete {}", at("path")),
        "move_file" => format!("Move {} to {}", at("from"), at("to")),
        "run_command" => format!(
            "Run {}",
            clip(get("command").lines().next().unwrap_or(""), 80)
        ),
        ASK_TOOL => match AiQuestion::parse_all(raw_args) {
            Ok(questions) if questions.len() == 1 => {
                format!("Ask: {}", clip(&questions[0].question, 80))
            }
            Ok(questions) => format!("Ask {} questions", questions.len()),
            Err(_) => "Ask a question".into(),
        },
        GOAL_TOOL if args.get("met").and_then(Value::as_bool) == Some(false) => {
            "Give up on the goal".into()
        }
        GOAL_TOOL => "Say the goal is met".into(),
        TASKS_TOOL => match task_list(&args) {
            Ok((_, done, total)) => format!("Tasks: {done} of {total} done"),
            Err(_) => "Update the tasks".into(),
        },
        SUBAGENT_TOOL if get("description").is_empty() => "Subagent".into(),
        SUBAGENT_TOOL => format!("Subagent: {}", clip(&get("description"), 70)),
        "fetch_url" => format!("Fetch {}", clip(&get("url"), 80)),
        "browser_navigate" => format!("Open {} in the browser", clip(&get("url"), 80)),
        "browser_click" => format!("Click {}", clip(&get("target"), 60)),
        "browser_type" => format!("Type into {}", clip(&get("target"), 60)),
        "browser_press_key" => format!("Press {}", clip(&get("key"), 30)),
        "browser_evaluate" => "Evaluate a script in the page".into(),
        "browser_snapshot" => "Look at the page in the browser".into(),
        "browser_console" => "Read the page's console".into(),
        "browser_back" => "Go back in the browser".into(),
        "browser_forward" => "Go forward in the browser".into(),
        "browser_reload" => "Reload the page".into(),
        "browser_wait" => "Wait for the page".into(),
        SKILL_TOOL if get("file").is_empty() => {
            format!("Load the skill {}", clip(&get("name"), 60))
        }
        SKILL_TOOL => format!(
            "Read {} of the skill {}",
            clip(&get("file"), 60),
            clip(&get("name"), 40)
        ),
        "mcp_servers" => "Check the MCP servers".into(),
        "mcp_add_server" => format!("Connect the MCP server {}", clip(&get("name"), 60)),
        "mcp_remove_server" => format!("Remove the MCP server {}", clip(&get("name"), 60)),
        other => match mcp::split_exposed(other) {
            Some((server, tool)) => format!("Call {} on {}", clip(tool, 60), clip(server, 40)),
            None => format!("Call {other}"),
        },
    }
}

/// Run the tool `name` with the model's raw arguments. Never fails: what
/// goes wrong is the result, in words the model can act on.
pub(crate) async fn run(ctx: &ToolContext, name: &str, raw_args: &str) -> ToolOutcome {
    let Some(tool) = find(name) else {
        if name.starts_with(mcp::TOOL_PREFIX) {
            return match parse_args(raw_args) {
                Ok(Value::Object(arguments)) => ctx.mcp.call(name, arguments, &ctx.cancel).await,
                Ok(_) => ToolOutcome::failure("The arguments must be a JSON object."),
                Err(problem) => ToolOutcome::failure(problem),
            };
        }
        let known: Vec<&str> = TOOLS.iter().map(|tool| tool.name).collect();
        return ToolOutcome::failure(format!(
            "There is no tool called `{name}`. The tools are: {}.",
            known.join(", ")
        ));
    };
    let args = match parse_args(raw_args) {
        Ok(args) => args,
        Err(problem) => {
            return ToolOutcome::failure(format!(
                "{problem} `{name}` expects an object like this schema: {}",
                tool.schema()
            ));
        }
    };
    let outcome = match name {
        "read_file" => files::read_file(ctx, &args).await,
        "list_directory" => files::list_directory(ctx, &args).await,
        "find_files" => files::find_files(ctx, &args).await,
        "search" => files::search(ctx, &args).await,
        "write_file" => files::write_file(ctx, &args).await,
        "edit_file" => files::edit_file(ctx, &args).await,
        "delete_file" => files::delete_file(ctx, &args).await,
        "move_file" => files::move_file(ctx, &args).await,
        "run_command" => command::run_command(ctx, &args).await,
        // These belong to the turn, which runs them itself: one waits for
        // the user, one changes how the conversation goes on, one is a
        // conversation of its own.
        ASK_TOOL | GOAL_TOOL | SUBAGENT_TOOL => Err(format!("`{name}` cannot be used here.")),
        TASKS_TOOL => task_list(&args).map(|(list, done, total)| ToolOutcome {
            model_output: format!("Recorded: {done} of {total} done."),
            result: ToolResult {
                ok: true,
                output: list,
                diff: None,
                paths: Vec::new(),
            },
        }),
        SKILL_TOOL => extend::skill(ctx, &args).await,
        "mcp_servers" => extend::mcp_servers(ctx).await,
        "mcp_add_server" => extend::mcp_add_server(ctx, &args).await,
        "mcp_remove_server" => extend::mcp_remove_server(ctx, &args).await,
        "diagnostics" => match optional_text(&args, "path") {
            Ok(path) => {
                let path = path.map(|path| {
                    let given = Path::new(path);
                    match ctx.host.workspace_root() {
                        Some(root) if given.is_relative() => root.join(given),
                        _ => given.to_path_buf(),
                    }
                });
                match ctx.host.diagnostics(path.as_deref()).await {
                    Ok(report) => Ok(ToolOutcome::done(true, &report, None, Vec::new())),
                    Err(error) => Err(error.message),
                }
            }
            Err(problem) => Err(problem),
        },
        "fetch_url" => match text(&args, "url") {
            Ok(url) => fetch::fetch(&ctx.http, url)
                .await
                .map(|page| ToolOutcome::done(true, &page, None, Vec::new())),
            Err(problem) => Err(problem),
        },
        _ => browser(ctx, name, &args).await,
    };
    match outcome {
        Ok(mut outcome) => {
            if let Some(guidance) = guidance(ctx, name, &args) {
                outcome.model_output.push_str(&guidance);
            }
            outcome
        }
        Err(problem) => ToolOutcome::failure(problem),
    }
}

async fn browser(ctx: &ToolContext, name: &str, args: &Value) -> Result<ToolOutcome, String> {
    let action = match name {
        "browser_snapshot" => BrowserAction::Snapshot,
        "browser_console" => BrowserAction::Console,
        "browser_back" => BrowserAction::Back,
        "browser_forward" => BrowserAction::Forward,
        "browser_reload" => BrowserAction::Reload,
        "browser_navigate" => BrowserAction::Navigate {
            url: text(args, "url")?.trim().to_owned(),
        },
        "browser_click" => BrowserAction::Click {
            target: text(args, "target")?.to_owned(),
        },
        "browser_type" => BrowserAction::Type {
            target: text(args, "target")?.to_owned(),
            text: text(args, "text")?.to_owned(),
            submit: flag(args, "submit")?,
        },
        "browser_press_key" => BrowserAction::PressKey {
            key: text(args, "key")?.to_owned(),
        },
        "browser_evaluate" => BrowserAction::Evaluate {
            script: text(args, "script")?.to_owned(),
        },
        "browser_wait" => BrowserAction::Wait {
            ms: optional_number(args, "ms")?.unwrap_or(500).min(10_000),
        },
        other => return Err(format!("There is no tool called `{other}`.")),
    };
    match ctx.host.browser(action).await {
        Ok(report) => Ok(ToolOutcome::done(true, &report, None, Vec::new())),
        Err(error) => Err(error.message),
    }
}

#[cfg(test)]
mod tests;
