// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! `mcp.json`: the files that say which MCP servers there are.
//!
//! The format is the one Claude uses, so that an entry copied from a server's
//! documentation, or a project's existing `.mcp.json`, works as it is:
//!
//! ```json
//! {
//!   "mcpServers": {
//!     "files": { "command": "npx", "args": ["-y", "some-server", "."], "env": { "KEY": "value" } },
//!     "tracker": { "type": "http", "url": "https://example.com/mcp", "headers": { "Authorization": "Bearer ${TOKEN}" } }
//!   }
//! }
//! ```
//!
//! `${NAME}` is replaced by the environment variable of that name and
//! `${NAME:-fallback}` falls back when it is not set. Quark adds one key of
//! its own to an entry, `"disabled": true`, for a server that is switched off.

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

use quark_protocol::{
    Error, Result,
    ai::{McpScope, McpTransport},
};
use serde_json::{Map, Value};

use crate::{error::clip, store};

/// The key of a file under which the servers are listed.
pub(crate) const KEY: &str = "mcpServers";
/// The variable that stands for the open folder in an entry.
pub(crate) const WORKSPACE_VAR: &str = "QUARK_WORKSPACE";

/// One server as a file defines it.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Entry {
    pub name: String,
    pub scope: McpScope,
    /// The file the entry is in.
    pub file: PathBuf,
    /// The entry exactly as written.
    pub raw: Value,
}

/// What it takes to reach a server, with every variable filled in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Launch {
    /// Start a program and talk to it over its standard input and output.
    Stdio {
        command: String,
        args: Vec<String>,
        env: BTreeMap<String, String>,
        cwd: Option<PathBuf>,
    },
    /// Connect over Streamable HTTP.
    Http {
        url: String,
        headers: BTreeMap<String, String>,
    },
}

/// Whether `name` can be the name of a server that Quark writes: letters,
/// digits, `-` and `_`, as Claude has it.
pub(crate) fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 48
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// Replace `${NAME}` and `${NAME:-fallback}` in `text`. A variable that is
/// not set and has no fallback is an error that names it; anything that is
/// not a variable reference stays as it is.
pub(crate) fn expand(
    text: &str,
    lookup: &dyn Fn(&str) -> Option<String>,
) -> std::result::Result<String, String> {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find("${") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 2..];
        let reference = after.find('}').map(|end| (&after[..end], end));
        let parsed = reference.and_then(|(inner, end)| {
            let (name, fallback) = match inner.split_once(":-") {
                Some((name, fallback)) => (name, Some(fallback)),
                None => (inner, None),
            };
            let is_name = name
                .chars()
                .next()
                .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
                && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
            is_name.then_some((name, fallback, end))
        });
        let Some((name, fallback, end)) = parsed else {
            out.push_str("${");
            rest = after;
            continue;
        };
        match lookup(name).filter(|value| !value.is_empty()) {
            Some(value) => out.push_str(&value),
            None => match fallback {
                Some(fallback) => out.push_str(fallback),
                None if name == WORKSPACE_VAR => {
                    return Err(format!(
                        "It uses ${{{WORKSPACE_VAR}}}, the open folder, and no folder is open."
                    ));
                }
                None => {
                    return Err(format!(
                        "The environment variable {name} is not set. Set it and start Quark \
                         again, or give a fallback as ${{{name}:-value}}."
                    ));
                }
            },
        }
        rest = &after[end + 1..];
    }
    out.push_str(rest);
    Ok(out)
}

/// A value that is written as text: a string, or a number or boolean that
/// somebody did not quote.
fn as_text(value: &Value) -> Option<String> {
    match value {
        Value::String(text) => Some(text.clone()),
        Value::Number(number) => Some(number.to_string()),
        Value::Bool(flag) => Some(flag.to_string()),
        _ => None,
    }
}

/// The name/value pairs under `key` (`env`, `headers`).
fn pairs(raw: &Value, key: &str) -> std::result::Result<BTreeMap<String, String>, String> {
    match raw.get(key) {
        None | Some(Value::Null) => Ok(BTreeMap::new()),
        Some(Value::Object(map)) => map
            .iter()
            .map(|(name, value)| {
                as_text(value)
                    .map(|value| (name.clone(), value))
                    .ok_or_else(|| format!("\"{key}\": the value of \"{name}\" must be text."))
            })
            .collect(),
        Some(_) => Err(format!(
            "\"{key}\" must be an object of names and values, like {{\"NAME\": \"value\"}}."
        )),
    }
}

fn list(raw: &Value, key: &str) -> std::result::Result<Vec<String>, String> {
    match raw.get(key) {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::Array(items)) => items
            .iter()
            .map(|item| as_text(item).ok_or_else(|| format!("\"{key}\" must be a list of texts.")))
            .collect(),
        Some(_) => Err(format!(
            "\"{key}\" must be a list, like [\"-y\", \"some-server\"]."
        )),
    }
}

/// The transport an entry asks for.
pub(crate) fn transport_of(raw: &Value) -> std::result::Result<McpTransport, String> {
    if !raw.is_object() {
        return Err("A server is described by an object, like {\"command\": \"…\"}.".to_owned());
    }
    let has = |key: &str| raw.get(key).is_some_and(|value| !value.is_null());
    let kind = raw
        .get("type")
        .or_else(|| raw.get("transport"))
        .and_then(Value::as_str)
        .map(|kind| kind.trim().to_ascii_lowercase().replace(['_', '-'], ""));
    match kind.as_deref() {
        None if has("command") => Ok(McpTransport::Stdio),
        None if has("url") => Ok(McpTransport::Http),
        None => Err(
            "It needs a \"command\" (a program to start) or a \"url\" (a server to connect to)."
                .to_owned(),
        ),
        Some("stdio" | "local") => Ok(McpTransport::Stdio),
        Some("http" | "streamablehttp" | "streamable") => Ok(McpTransport::Http),
        Some("sse") => Ok(McpTransport::Sse),
        Some(other) => Err(format!(
            "\"type\": \"{other}\" is not a kind of server Quark knows. Use \"stdio\" for a \
             program or \"http\" for a server reached over the network."
        )),
    }
}

impl Entry {
    /// How the entry wants to be reached; `Stdio` when it does not make sense
    /// at all, so that it still shows up in the list with its problem.
    pub(crate) fn transport(&self) -> McpTransport {
        transport_of(&self.raw).unwrap_or_default()
    }

    /// Whether the entry is switched on.
    pub(crate) fn enabled(&self) -> bool {
        !self
            .raw
            .get("disabled")
            .and_then(Value::as_bool)
            .unwrap_or(false)
    }

    /// One line that says what the server is, without the values of its
    /// environment or headers, which may be secret.
    pub(crate) fn summary(&self) -> String {
        let text = |key: &str| self.raw.get(key).and_then(Value::as_str).unwrap_or("");
        let line = if self.raw.get("command").is_some() {
            let mut line = text("command").to_owned();
            for arg in list(&self.raw, "args").unwrap_or_default() {
                line.push(' ');
                if arg.contains(char::is_whitespace) {
                    line.push_str(&format!("\"{arg}\""));
                } else {
                    line.push_str(&arg);
                }
            }
            line
        } else {
            text("url").to_owned()
        };
        clip(line.trim(), 160)
    }

    /// The same definition gives the same fingerprint, however its keys are
    /// ordered and whether or not it is switched off. A folder's server may
    /// start only while its fingerprint is the one the user agreed to.
    pub(crate) fn fingerprint(&self) -> String {
        fn canonical(value: &Value, out: &mut String) {
            match value {
                Value::Object(map) => {
                    let mut keys: Vec<&String> = map.keys().collect();
                    keys.sort();
                    out.push('{');
                    for key in keys {
                        out.push_str(&Value::String(key.clone()).to_string());
                        out.push(':');
                        canonical(&map[key], out);
                        out.push(',');
                    }
                    out.push('}');
                }
                Value::Array(items) => {
                    out.push('[');
                    for item in items {
                        canonical(item, out);
                        out.push(',');
                    }
                    out.push(']');
                }
                other => out.push_str(&other.to_string()),
            }
        }
        let mut definition = self.raw.clone();
        if let Some(map) = definition.as_object_mut() {
            map.remove("disabled");
        }
        let mut text = String::new();
        canonical(&definition, &mut text);
        ring::digest::digest(&ring::digest::SHA256, text.as_bytes())
            .as_ref()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect()
    }

    /// What the entry asks for, as written: the shape is checked, variables
    /// are not filled in yet.
    fn shape(&self) -> std::result::Result<Launch, String> {
        let text = |key: &str| -> std::result::Result<String, String> {
            match self.raw.get(key) {
                Some(Value::String(text)) if !text.trim().is_empty() => Ok(text.trim().to_owned()),
                Some(Value::String(_)) | Some(Value::Null) | None => {
                    Err(format!("\"{key}\" is missing."))
                }
                Some(_) => Err(format!("\"{key}\" must be text.")),
            }
        };
        match transport_of(&self.raw)? {
            McpTransport::Stdio => Ok(Launch::Stdio {
                command: text("command")?,
                args: list(&self.raw, "args")?,
                env: pairs(&self.raw, "env")?,
                cwd: match self.raw.get("cwd") {
                    None | Some(Value::Null) => None,
                    Some(Value::String(cwd)) if cwd.trim().is_empty() => None,
                    Some(Value::String(cwd)) => Some(PathBuf::from(cwd.trim())),
                    Some(_) => return Err("\"cwd\" must be text.".to_owned()),
                },
            }),
            McpTransport::Http => Ok(Launch::Http {
                url: text("url")?,
                headers: pairs(&self.raw, "headers")?,
            }),
            McpTransport::Sse => Err(
                "It uses the older SSE transport, which Quark does not speak. Most servers also \
                 offer Streamable HTTP: use that address with \"type\": \"http\"."
                    .to_owned(),
            ),
        }
    }

    /// What the entry asks for, with its variables filled in from `env` and
    /// the open folder. The error says what is wrong with the entry.
    pub(crate) fn launch(
        &self,
        env: &dyn Fn(&str) -> Option<String>,
        root: Option<&Path>,
    ) -> std::result::Result<Launch, String> {
        let lookup = |name: &str| {
            if name == WORKSPACE_VAR {
                root.map(|root| root.to_string_lossy().into_owned())
            } else {
                env(name)
            }
        };
        let filled = |text: &str| expand(text, &lookup);
        let filled_pairs = |pairs: BTreeMap<String, String>| {
            pairs
                .into_iter()
                .map(|(name, value)| Ok((name, filled(&value)?)))
                .collect::<std::result::Result<BTreeMap<_, _>, String>>()
        };
        match self.shape()? {
            Launch::Stdio {
                command,
                args,
                env,
                cwd,
            } => {
                // A program runs in the open folder unless it says otherwise.
                let cwd = match cwd {
                    Some(cwd) => {
                        let cwd = PathBuf::from(filled(&cwd.to_string_lossy())?);
                        Some(match root {
                            Some(root) if cwd.is_relative() => root.join(cwd),
                            _ => cwd,
                        })
                    }
                    None => root.map(Path::to_path_buf),
                };
                Ok(Launch::Stdio {
                    command: filled(&command)?,
                    args: args
                        .iter()
                        .map(|arg| filled(arg))
                        .collect::<std::result::Result<_, _>>()?,
                    env: filled_pairs(env)?,
                    cwd,
                })
            }
            Launch::Http { url, headers } => {
                let url = filled(&url)?;
                check_url(&url)?;
                Ok(Launch::Http {
                    url,
                    headers: filled_pairs(headers)?,
                })
            }
        }
    }
}

fn check_url(url: &str) -> std::result::Result<(), String> {
    let parsed =
        url::Url::parse(url).map_err(|_| format!("\"url\": {url} is not a web address."))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(format!(
            "\"url\": {url} must start with http:// or https://."
        ));
    }
    Ok(())
}

/// Check a definition that Quark is about to write: the name can be typed and
/// the entry describes a server that could be started. Variables are looked
/// at when the server starts, so that a definition can be saved before the
/// token it refers to exists.
pub(crate) fn validate(name: &str, raw: &Value) -> Result<()> {
    if !valid_name(name) {
        return Err(Error::invalid(
            "Name the server with letters, digits, hyphens and underscores only (48 at most).",
        ));
    }
    let entry = Entry {
        name: name.to_owned(),
        scope: McpScope::User,
        file: PathBuf::new(),
        raw: raw.clone(),
    };
    let checked = entry.shape().and_then(|shape| match shape {
        Launch::Http { url, .. } if !url.contains("${") => check_url(&url),
        _ => Ok(()),
    });
    checked.map_err(|problem| Error::invalid(format!("The server `{name}` cannot work: {problem}")))
}

/// What a file holds.
#[derive(Debug, Default, PartialEq)]
pub(crate) struct FileRead {
    pub entries: Vec<Entry>,
    /// What is wrong with the file itself, when its servers could not be read.
    pub problem: Option<String>,
}

fn parse_file(path: &Path) -> std::result::Result<Option<Map<String, Value>>, String> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(format!("{} could not be read: {error}.", path.display())),
    };
    if text.trim().is_empty() {
        return Ok(None);
    }
    match serde_json::from_str::<Value>(&text) {
        Ok(Value::Object(map)) => Ok(Some(map)),
        Ok(_) => Err(format!(
            "{} must hold an object with \"{KEY}\" in it.",
            path.display()
        )),
        Err(error) => Err(format!(
            "{} is not valid JSON (line {}, column {}: {error}). Its servers are left out until \
             that is fixed.",
            path.display(),
            error.line(),
            error.column()
        )),
    }
}

/// Read the servers of `path`. A file that is not there holds none.
pub(crate) fn read(path: &Path, scope: McpScope) -> FileRead {
    let map = match parse_file(path) {
        Ok(Some(map)) => map,
        Ok(None) => return FileRead::default(),
        Err(problem) => {
            return FileRead {
                entries: Vec::new(),
                problem: Some(problem),
            };
        }
    };
    match map.get(KEY) {
        None | Some(Value::Null) => FileRead::default(),
        Some(Value::Object(servers)) => FileRead {
            entries: servers
                .iter()
                .map(|(name, raw)| Entry {
                    name: name.clone(),
                    scope,
                    file: path.to_path_buf(),
                    raw: raw.clone(),
                })
                .collect(),
            problem: None,
        },
        Some(_) => FileRead {
            entries: Vec::new(),
            problem: Some(format!(
                "In {}, \"{KEY}\" must be an object with one entry per server.",
                path.display()
            )),
        },
    }
}

/// Put `raw` under `name` in the file at `path`, or take the entry out when
/// `raw` is `None`. Everything else in the file stays. A file that cannot be
/// parsed is not touched: somebody is editing it by hand.
pub(crate) fn write(path: &Path, name: &str, raw: Option<Value>) -> Result<()> {
    let mut map = parse_file(path)
        .map_err(|problem| {
            Error::invalid(format!("{problem} Fix the file by hand, then try again."))
        })?
        .unwrap_or_default();
    let servers = map
        .entry(KEY.to_owned())
        .or_insert_with(|| Value::Object(Map::new()));
    let Some(servers) = servers.as_object_mut() else {
        return Err(Error::invalid(format!(
            "In {}, \"{KEY}\" must be an object with one entry per server. Fix the file by \
             hand, then try again.",
            path.display()
        )));
    };
    match raw {
        Some(raw) => {
            servers.insert(name.to_owned(), raw);
        }
        None => {
            if servers.remove(name).is_none() {
                return Err(Error::not_found(format!(
                    "{} has no server called `{name}`.",
                    path.display()
                )));
            }
        }
    }
    store::write_json(path, &Value::Object(map))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn entry(raw: Value) -> Entry {
        Entry {
            name: "test".into(),
            scope: McpScope::User,
            file: PathBuf::from("/config/mcp.json"),
            raw,
        }
    }

    fn env(name: &str) -> Option<String> {
        match name {
            "TOKEN" => Some("s3cret".into()),
            "EMPTY" => Some(String::new()),
            _ => None,
        }
    }

    #[test]
    fn variables_are_filled_in() {
        let filled = |text: &str| expand(text, &env);
        assert_eq!(filled("Bearer ${TOKEN}").unwrap(), "Bearer s3cret");
        assert_eq!(
            filled("${TOKEN}${TOKEN:-x}/${MISSING:-fallback}").unwrap(),
            "s3crets3cret/fallback"
        );
        assert_eq!(filled("${EMPTY:-was empty}").unwrap(), "was empty");
        assert_eq!(filled("${MISSING:-}").unwrap(), "");
        let problem = filled("${MISSING}").unwrap_err();
        assert!(problem.contains("MISSING is not set") && problem.contains("${MISSING:-value}"));
        // Not variable references: left alone.
        for text in [
            "$TOKEN",
            "${",
            "${}",
            "${ TOKEN }",
            "${{ secrets.x }}",
            "a}b",
            "${1x}",
        ] {
            assert_eq!(filled(text).unwrap(), text, "{text}");
        }
    }

    #[test]
    fn a_program_entry_becomes_a_command() {
        let entry = entry(json!({
            "command": "npx",
            "args": ["-y", "some-server", "${QUARK_WORKSPACE}", 8080],
            "env": { "API_KEY": "${TOKEN}", "DEBUG": true },
        }));
        assert_eq!(entry.transport(), McpTransport::Stdio);
        assert!(entry.enabled());
        assert_eq!(
            entry.summary(),
            "npx -y some-server ${QUARK_WORKSPACE} 8080"
        );
        let root = Path::new("/work/project");
        assert_eq!(
            entry.launch(&env, Some(root)).unwrap(),
            Launch::Stdio {
                command: "npx".into(),
                args: vec![
                    "-y".into(),
                    "some-server".into(),
                    "/work/project".into(),
                    "8080".into()
                ],
                env: BTreeMap::from([
                    ("API_KEY".into(), "s3cret".into()),
                    ("DEBUG".into(), "true".into()),
                ]),
                cwd: Some(root.to_path_buf()),
            }
        );
        // Without a folder the variable for it cannot be filled in.
        assert!(
            entry
                .launch(&env, None)
                .unwrap_err()
                .contains("no folder is open")
        );
        // A working directory of its own, relative to the folder.
        let elsewhere = super::Entry {
            raw: json!({ "command": "server", "cwd": "tools" }),
            ..entry.clone()
        };
        let Launch::Stdio {
            cwd,
            args,
            env: vars,
            ..
        } = elsewhere.launch(&env, Some(root)).unwrap()
        else {
            panic!("a program");
        };
        assert_eq!(cwd, Some(root.join("tools")));
        assert!(args.is_empty() && vars.is_empty());
    }

    #[test]
    fn a_remote_entry_becomes_an_address() {
        let entry = entry(json!({
            "type": "http",
            "url": "https://example.com/mcp",
            "headers": { "Authorization": "Bearer ${TOKEN}" },
            "disabled": true,
        }));
        assert_eq!(entry.transport(), McpTransport::Http);
        assert!(!entry.enabled());
        assert_eq!(entry.summary(), "https://example.com/mcp");
        assert_eq!(
            entry.launch(&env, None).unwrap(),
            Launch::Http {
                url: "https://example.com/mcp".into(),
                headers: BTreeMap::from([("Authorization".into(), "Bearer s3cret".into())]),
            }
        );
        // The kind is worked out from what is there, and spelled as others spell it.
        for (raw, kind) in [
            (
                json!({ "url": "http://localhost:3000/mcp" }),
                McpTransport::Http,
            ),
            (
                json!({ "type": "streamable-http", "url": "http://x/" }),
                McpTransport::Http,
            ),
            (
                json!({ "transport": "streamableHttp", "url": "http://x/" }),
                McpTransport::Http,
            ),
            (
                json!({ "type": "stdio", "command": "x" }),
                McpTransport::Stdio,
            ),
            (
                json!({ "type": "sse", "url": "http://x/sse" }),
                McpTransport::Sse,
            ),
        ] {
            assert_eq!(transport_of(&raw).unwrap(), kind, "{raw}");
        }
    }

    #[test]
    fn entries_that_cannot_work_say_why() {
        let problem = |raw: Value| entry(raw).launch(&env, None).unwrap_err();
        assert!(problem(json!({})).contains("\"command\""));
        assert!(problem(json!("npx")).contains("described by an object"));
        assert!(problem(json!({ "type": "websocket", "url": "ws://x" })).contains("\"websocket\""));
        assert!(problem(json!({ "command": "" })).contains("\"command\" is missing"));
        assert!(
            problem(json!({ "command": "x", "args": "-y" })).contains("\"args\" must be a list")
        );
        assert!(
            problem(json!({ "command": "x", "env": ["A=b"] }))
                .contains("\"env\" must be an object")
        );
        assert!(
            problem(json!({ "command": "x", "env": { "A": {} } })).contains("\"A\" must be text")
        );
        assert!(
            problem(json!({ "type": "http", "url": "not a url" })).contains("not a web address")
        );
        assert!(problem(json!({ "type": "http", "url": "file:///etc" })).contains("http://"));
        assert!(
            problem(json!({ "type": "sse", "url": "https://x/sse" }))
                .contains("older SSE transport")
        );
        assert!(
            problem(json!({ "command": "x", "env": { "A": "${NOPE}" } }))
                .contains("NOPE is not set")
        );
        assert!(problem(json!({ "command": "x", "cwd": 3 })).contains("\"cwd\" must be text"));

        // What Quark writes is checked first, with its variables taken as set.
        validate(
            "files",
            &json!({ "command": "npx", "env": { "A": "${NOPE}" } }),
        )
        .unwrap();
        validate("remote", &json!({ "type": "http", "url": "${MCP_URL}" })).unwrap();
        assert!(validate("old", &json!({ "type": "sse", "url": "https://x/sse" })).is_err());
        assert!(validate("my server", &json!({ "command": "npx" })).is_err());
        assert!(validate("", &json!({ "command": "npx" })).is_err());
        let error = validate("x", &json!({ "url": "nope" })).unwrap_err();
        assert!(
            error.message.contains("`x` cannot work"),
            "{}",
            error.message
        );
    }

    #[test]
    fn fingerprints_follow_the_definition() {
        let a =
            entry(json!({ "command": "npx", "args": ["-y", "s"], "env": { "A": "1", "B": "2" } }));
        let same = entry(
            json!({ "env": { "B": "2", "A": "1" }, "args": ["-y", "s"], "command": "npx", "disabled": true }),
        );
        let other = entry(
            json!({ "command": "npx", "args": ["-y", "evil"], "env": { "A": "1", "B": "2" } }),
        );
        assert_eq!(a.fingerprint().len(), 64);
        assert_eq!(a.fingerprint(), same.fingerprint());
        assert_ne!(a.fingerprint(), other.fingerprint());
    }

    #[test]
    fn files_are_read_and_written_in_place() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested").join("mcp.json");
        assert_eq!(read(&path, McpScope::User), FileRead::default());

        write(&path, "files", Some(json!({ "command": "npx" }))).unwrap();
        write(
            &path,
            "tracker",
            Some(json!({ "type": "http", "url": "https://x/mcp" })),
        )
        .unwrap();
        let found = read(&path, McpScope::Workspace);
        assert_eq!(found.problem, None);
        let names: Vec<&str> = found
            .entries
            .iter()
            .map(|entry| entry.name.as_str())
            .collect();
        assert_eq!(names, ["files", "tracker"]);
        assert_eq!(found.entries[0].scope, McpScope::Workspace);
        assert_eq!(found.entries[0].file, path);
        assert!(std::fs::read_to_string(&path).unwrap().ends_with("}\n"));

        // Replacing and removing leave the rest of the file alone.
        std::fs::write(
            &path,
            r#"{ "note": "kept", "mcpServers": { "files": { "command": "npx" }, "tracker": { "url": "https://x/mcp" } } }"#,
        )
        .unwrap();
        write(&path, "files", Some(json!({ "command": "uvx" }))).unwrap();
        write(&path, "tracker", None).unwrap();
        let text: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(
            text,
            json!({ "note": "kept", "mcpServers": { "files": { "command": "uvx" } } })
        );
        assert!(
            write(&path, "tracker", None)
                .unwrap_err()
                .message
                .contains("no server called")
        );

        // A file somebody is in the middle of editing is reported, not replaced.
        std::fs::write(&path, "{ \"mcpServers\": { ").unwrap();
        let broken = read(&path, McpScope::User);
        assert!(broken.entries.is_empty());
        assert!(
            broken
                .problem
                .unwrap()
                .contains("is not valid JSON (line 1")
        );
        assert!(write(&path, "x", Some(json!({ "command": "y" }))).is_err());
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "{ \"mcpServers\": { "
        );
        std::fs::write(&path, r#"{ "mcpServers": [] }"#).unwrap();
        assert!(
            read(&path, McpScope::User)
                .problem
                .unwrap()
                .contains("must be an object")
        );
        // An empty file and one without servers are both fine.
        std::fs::write(&path, "").unwrap();
        assert_eq!(read(&path, McpScope::User), FileRead::default());
        std::fs::write(&path, "{}").unwrap();
        assert_eq!(read(&path, McpScope::User), FileRead::default());
    }
}
