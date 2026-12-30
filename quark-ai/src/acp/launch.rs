// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! The agents Quark knows how to start, and how it starts them.
//!
//! OpenCode and Oh My Pi speak the Agent Client Protocol themselves: their
//! own program is started, told to do so. Claude Code, Codex and Pi do not:
//! each has an adapter that does, which runs the harness and uses the
//! sign-in and the settings the user already has for it. An adapter that is
//! installed is started directly; otherwise `npx` or `bunx` fetches and runs
//! it. Any other agent is started by the command the user gives.
//!
//! A harness asks before it acts, or is started so that it does; what it
//! asks is put to the user or answered by the approval policy. One that has
//! no way of asking is known here as such ([`KnownAgent::asks`]) and is only
//! used where the user has said that nothing is to be asked.

use std::path::PathBuf;

use quark_protocol::ai::{
    AGENT_CLAUDE, AGENT_CODEX, AGENT_OH_MY_PI, AGENT_OPENCODE, AGENT_PI, AgentStatus, ModelInfo,
    ProviderKind, ProviderPreset, WireApi,
};

use crate::providers::{StoredProvider, agent_default_model};

/// What speaks the protocol for an agent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Speaker {
    /// The harness's own program, started like this.
    Itself {
        args: &'static [&'static str],
        env: &'static [(&'static str, &'static str)],
    },
    /// A program of its own.
    Adapter {
        /// What it is called where it is installed.
        program: &'static str,
        /// The package that holds it, for `npx` and `bunx`.
        package: &'static str,
        /// Whether it brings the harness along. One that does not needs the
        /// harness's program to be there.
        complete: bool,
    },
}

/// An agent Quark knows by name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct KnownAgent {
    /// The id of its preset.
    pub id: &'static str,
    pub name: &'static str,
    /// The harness's own program: finding it says the user has the harness.
    pub program: &'static str,
    /// A word in what `program --help` prints, where other software has a
    /// program of the same name: only one that says it is the harness.
    pub says: Option<&'static str>,
    pub speaker: Speaker,
    /// Where its way of speaking the protocol is documented.
    pub doc: &'static str,
    /// How the harness is installed.
    pub install: &'static str,
    /// How the user signs in to the harness.
    pub sign_in: &'static str,
    /// Whether the harness reads a project's `AGENTS.md` by itself. One
    /// that does not is handed the file by Quark.
    pub reads_agents_md: bool,
    /// Whether the harness asks before it changes files and runs commands,
    /// started the way it is started here.
    pub asks: bool,
}

/// The agents Quark looks for.
pub(crate) const KNOWN: [KnownAgent; 5] = [
    KnownAgent {
        id: AGENT_CLAUDE,
        name: "Claude Code",
        program: "claude",
        says: None,
        speaker: Speaker::Adapter {
            program: "claude-agent-acp",
            package: "@agentclientprotocol/claude-agent-acp",
            complete: true,
        },
        doc: "https://github.com/agentclientprotocol/claude-agent-acp",
        install: "See https://claude.com/claude-code.",
        sign_in: "Run `claude` in a terminal and sign in there with /login.",
        // Claude Code reads `CLAUDE.md`.
        reads_agents_md: false,
        asks: true,
    },
    KnownAgent {
        id: AGENT_CODEX,
        name: "Codex",
        program: "codex",
        says: None,
        speaker: Speaker::Adapter {
            program: "codex-acp",
            package: "@agentclientprotocol/codex-acp",
            complete: true,
        },
        doc: "https://github.com/agentclientprotocol/codex-acp",
        install: "See https://developers.openai.com/codex.",
        sign_in: "Run `codex login` in a terminal.",
        reads_agents_md: true,
        asks: true,
    },
    KnownAgent {
        id: AGENT_OPENCODE,
        name: "OpenCode",
        program: "opencode",
        says: None,
        speaker: Speaker::Itself {
            args: &["acp"],
            // By itself it edits and runs commands without a word.
            env: &[(
                "OPENCODE_CONFIG_CONTENT",
                r#"{"permission":{"edit":"ask","bash":"ask"}}"#,
            )],
        },
        doc: "https://opencode.ai/docs/acp",
        install: "See https://opencode.ai/docs.",
        sign_in: "Run `opencode auth login` in a terminal.",
        reads_agents_md: true,
        asks: true,
    },
    KnownAgent {
        id: AGENT_PI,
        name: "Pi",
        program: "pi",
        says: Some("coding"),
        speaker: Speaker::Adapter {
            program: "pi-acp",
            package: "pi-acp",
            complete: false,
        },
        doc: "https://github.com/svkozak/pi-acp",
        install: "Run `npm install -g @earendil-works/pi-coding-agent`.",
        sign_in: "Run `pi` in a terminal and sign in there with /login.",
        reads_agents_md: true,
        // Pi has no permissions at all, by design.
        asks: false,
    },
    KnownAgent {
        id: AGENT_OH_MY_PI,
        name: "Oh My Pi",
        program: "omp",
        says: None,
        speaker: Speaker::Itself {
            // By itself it writes files without a word.
            args: &["acp", "--approval-mode", "always-ask"],
            env: &[],
        },
        doc: "https://github.com/can1357/oh-my-pi",
        install: "See https://github.com/can1357/oh-my-pi.",
        sign_in: "Run `omp` in a terminal and sign in there with /login.",
        reads_agents_md: true,
        asks: true,
    },
];

impl KnownAgent {
    /// What a user is told of an agent that acts without asking.
    pub(crate) fn note(&self) -> Option<String> {
        (!self.asks).then(|| {
            format!(
                "{} changes files and runs commands without asking first. Quark uses it only in \
                 agent mode with \"Never ask (YOLO mode)\".",
                self.name
            )
        })
    }
}

/// The agent a preset id names.
pub(crate) fn known(id: &str) -> Option<&'static KnownAgent> {
    KNOWN.iter().find(|agent| agent.id == id)
}

/// The agent a provider runs, when it is one Quark knows by name.
pub(crate) fn known_for(provider: &StoredProvider) -> Option<&'static KnownAgent> {
    provider.preset_id.as_deref().and_then(known)
}

/// The presets of the agents, for the "Add provider" list.
pub(crate) fn presets() -> Vec<ProviderPreset> {
    KNOWN
        .iter()
        .enumerate()
        .map(|(rank, agent)| ProviderPreset {
            id: agent.id.to_owned(),
            name: agent.name.to_owned(),
            kind: ProviderKind::Agent,
            base_url: String::new(),
            env: Vec::new(),
            doc: Some(agent.doc.to_owned()),
            wire_api: WireApi::default(),
            // No key is asked for: the harness signs in by itself.
            local: true,
            rank: u32::try_from(rank).ok(),
            models: vec![agent_default_model()],
        })
        .collect()
}

/// Finds a program on this machine. Injected so that tests do not depend on
/// what is installed.
pub(crate) type Finder = std::sync::Arc<dyn Fn(&str) -> Option<PathBuf> + Send + Sync>;

/// Programs as Quark's child processes would find them.
pub(crate) fn system_finder() -> Finder {
    std::sync::Arc::new(|program: &str| quark_proc::find(program))
}

/// `word` as it is written in a command line, such that
/// [`quark_proc::split_command_line`] reads it back.
fn quoted(word: &str) -> String {
    let plain =
        !word.is_empty() && !word.contains(|c: char| c.is_whitespace() || matches!(c, '"' | '\''));
    if plain {
        word.to_owned()
    } else if word.contains('"') && !word.contains('\'') {
        format!("'{word}'")
    } else {
        format!("\"{}\"", word.replace('"', "\\\""))
    }
}

/// How an agent is started.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Launch {
    pub program: String,
    pub args: Vec<String>,
    /// Variables set for the agent on top of Quark's child environment.
    pub env: Vec<(String, String)>,
}

impl Launch {
    /// The command line, as the user would type it.
    pub(crate) fn shown(&self) -> String {
        self.env
            .iter()
            .map(|(name, value)| format!("{name}={}", quoted(value)))
            .chain(std::iter::once(quoted(&self.program)))
            .chain(self.args.iter().map(|arg| quoted(arg)))
            .collect::<Vec<_>>()
            .join(" ")
    }
}

/// `NAME=value` at the start of a command line, as a shell takes it.
fn assignment(word: &str) -> Option<(String, String)> {
    let (name, value) = word.split_once('=')?;
    let mut chars = name.chars();
    let valid = chars
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_');
    valid.then(|| (name.to_owned(), value.to_owned()))
}

/// The command the user gave for an agent, taken apart: variables first,
/// then the program and its arguments.
fn custom(command: &str) -> Result<Launch, String> {
    let words = quark_proc::split_command_line(command)
        .map_err(|problem| format!("The agent's command cannot be read: {problem}."))?;
    let mut env = Vec::new();
    let mut words = words.into_iter().peekable();
    while let Some(pair) = words.peek().and_then(|word| assignment(word)) {
        env.push(pair);
        words.next();
    }
    let Some(program) = words.next() else {
        return Err("The agent's command names no program.".to_owned());
    };
    Ok(Launch {
        program,
        args: words.collect(),
        env,
    })
}

/// How `provider` is started on this machine, or why it cannot be.
pub(crate) fn resolve(provider: &StoredProvider, find: &Finder) -> Result<Launch, String> {
    if !provider.command.trim().is_empty() {
        return custom(&provider.command);
    }
    let Some(agent) = known_for(provider) else {
        return Err(format!(
            "{} has no command to start it with. Give it one in Settings, under Providers.",
            provider.name
        ));
    };
    usual(agent, find)
}

/// The usual way to start an agent Quark knows by name.
fn usual(agent: &KnownAgent, find: &Finder) -> Result<Launch, String> {
    let owned = |words: &[&str]| words.iter().map(|word| (*word).to_owned()).collect();
    let (adapter, package) = match agent.speaker {
        Speaker::Itself { args, env } => {
            if find(agent.program).is_none() {
                return Err(missing(agent));
            }
            return Ok(Launch {
                program: agent.program.to_owned(),
                args: owned(args),
                env: env
                    .iter()
                    .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
                    .collect(),
            });
        }
        Speaker::Adapter {
            complete: false, ..
        } if find(agent.program).is_none() => return Err(missing(agent)),
        Speaker::Adapter {
            program, package, ..
        } => (program, package),
    };
    // Fetched and run by a package runner where it is not installed: `-y`
    // because nobody is there to answer npx's question.
    let ways: [(&str, &[&str]); 3] = [
        (adapter, &[]),
        ("npx", &["-y", package]),
        ("bunx", &[package]),
    ];
    for (program, args) in ways {
        if find(program).is_some() {
            return Ok(Launch {
                program: program.to_owned(),
                args: owned(args),
                env: Vec::new(),
            });
        }
    }
    Err(format!(
        "{name} speaks to Quark through a small adapter, `{adapter}`, which was not found, and \
         neither was `npx` to fetch it. Install Node.js (https://nodejs.org), or install the \
         adapter with `npm install -g {package}`.",
        name = agent.name,
    ))
}

/// What to say of an agent whose own program is needed and not there.
fn missing(agent: &KnownAgent) -> String {
    format!(
        "{} is not installed: its program `{}` was not found. {}",
        agent.name, agent.program, agent.install
    )
}

/// Whether what a program prints for `--help` is that of `agent`.
pub(crate) fn is_harness(agent: &KnownAgent, help: &str) -> bool {
    agent
        .says
        .is_none_or(|word| help.to_lowercase().contains(word))
}

/// What is found of `agent` on this machine. `version` is what its own
/// program says, when it was asked.
pub(crate) fn status(agent: &KnownAgent, find: &Finder, version: Option<String>) -> AgentStatus {
    let program = find(agent.program).map(|path| path.to_string_lossy().into_owned());
    let (launch, problem) = match usual(agent, find) {
        Ok(launch) => (Some(launch.shown()), None),
        Err(problem) => (None, Some(problem)),
    };
    AgentStatus {
        id: agent.id.to_owned(),
        name: agent.name.to_owned(),
        version: version.filter(|_| program.is_some()),
        program,
        launch,
        problem,
        note: agent.note(),
        provider_id: None,
    }
}

/// The version in what a program prints for `--version`: `2.1.331 (Claude
/// Code)`, `codex-cli 0.172.0` and `omp/19.8.16` all name one.
pub(crate) fn version_in(output: &str) -> Option<String> {
    output
        .split(|c: char| c.is_whitespace() || c == '/')
        .find(|word| {
            let word = word.trim_start_matches('v');
            word.chars().next().is_some_and(|c| c.is_ascii_digit()) && word.contains('.')
        })
        .map(|word| {
            word.trim_start_matches('v')
                .trim_end_matches([',', ';', ')'])
                .to_owned()
        })
}

/// The models of an agent before it has been asked: its own choice.
pub(crate) fn placeholder_models() -> Vec<ModelInfo> {
    vec![agent_default_model()]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn finder(installed: &'static [&'static str]) -> Finder {
        std::sync::Arc::new(move |program: &str| {
            installed
                .contains(&program)
                .then(|| PathBuf::from(format!("/usr/bin/{program}")))
        })
    }

    fn provider(preset: Option<&str>, command: &str) -> StoredProvider {
        StoredProvider {
            id: "agent".into(),
            name: "Agent".into(),
            kind: ProviderKind::Agent,
            base_url: String::new(),
            wire_api: WireApi::default(),
            api_key_env: None,
            headers: Default::default(),
            preset_id: preset.map(str::to_owned),
            enabled: true,
            models: Vec::new(),
            discovered: Vec::new(),
            default_model: None,
            command: command.into(),
        }
    }

    #[test]
    fn an_installed_adapter_is_started_directly() {
        let launch = resolve(
            &provider(Some(AGENT_CLAUDE), ""),
            &finder(&["claude", "claude-agent-acp", "npx"]),
        )
        .unwrap();
        assert_eq!(launch.shown(), "claude-agent-acp");
    }

    #[test]
    fn a_package_runner_fetches_the_adapter_otherwise() {
        let npx = resolve(&provider(Some(AGENT_CODEX), ""), &finder(&["codex", "npx"])).unwrap();
        assert_eq!(npx.shown(), "npx -y @agentclientprotocol/codex-acp");
        let bunx = resolve(&provider(Some(AGENT_CLAUDE), ""), &finder(&["bunx"])).unwrap();
        assert_eq!(bunx.shown(), "bunx @agentclientprotocol/claude-agent-acp");
        // Nothing to start it with: the message says what to install.
        let problem = resolve(&provider(Some(AGENT_CLAUDE), ""), &finder(&["claude"])).unwrap_err();
        assert!(problem.contains("Install Node.js"), "{problem}");
        assert!(
            problem.contains("npm install -g @agentclientprotocol/claude-agent-acp"),
            "{problem}"
        );
    }

    #[test]
    fn the_users_command_wins_and_may_set_variables() {
        let launch = resolve(
            &provider(
                Some(AGENT_CLAUDE),
                "CLAUDE_CODE_EXECUTABLE=/opt/claude DEBUG=\"a b\" node /srv/adapter.js --flag",
            ),
            &finder(&[]),
        )
        .unwrap();
        assert_eq!(launch.program, "node");
        assert_eq!(launch.args, ["/srv/adapter.js", "--flag"]);
        assert_eq!(
            launch.env,
            [
                (
                    "CLAUDE_CODE_EXECUTABLE".to_owned(),
                    "/opt/claude".to_owned()
                ),
                ("DEBUG".to_owned(), "a b".to_owned())
            ]
        );
        assert_eq!(
            launch.shown(),
            "CLAUDE_CODE_EXECUTABLE=/opt/claude DEBUG=\"a b\" node /srv/adapter.js --flag"
        );
        // A command that is all variables starts nothing.
        assert!(resolve(&provider(None, "A=1"), &finder(&[])).is_err());
        // An agent without a preset needs a command.
        let problem = resolve(&provider(None, ""), &finder(&["npx"])).unwrap_err();
        assert!(problem.contains("no command"), "{problem}");
        // Not everything with an equals sign is a variable.
        let launch = resolve(&provider(None, "./agent --mode=acp"), &finder(&[])).unwrap();
        assert_eq!(launch.program, "./agent");
        assert!(launch.env.is_empty());
    }

    #[test]
    fn what_is_found_is_told() {
        let found = status(
            &KNOWN[0],
            &finder(&["claude", "npx"]),
            Some("2.1.331".into()),
        );
        assert!(found.found());
        assert_eq!(found.program.as_deref(), Some("/usr/bin/claude"));
        assert_eq!(found.version.as_deref(), Some("2.1.331"));
        assert_eq!(
            found.launch.as_deref(),
            Some("npx -y @agentclientprotocol/claude-agent-acp")
        );
        assert_eq!(found.problem, None);
        let missing = status(&KNOWN[1], &finder(&[]), Some("9.9".into()));
        assert!(!missing.found());
        assert_eq!(missing.version, None, "nothing was asked for its version");
        assert!(missing.problem.is_some());
    }

    #[test]
    fn versions_are_read_from_what_programs_print() {
        assert_eq!(
            version_in("2.1.331 (Claude Code)").as_deref(),
            Some("2.1.331")
        );
        assert_eq!(
            version_in("codex-cli 0.172.0\n").as_deref(),
            Some("0.172.0")
        );
        assert_eq!(
            version_in("tool v1.2.3, built today").as_deref(),
            Some("1.2.3")
        );
        assert_eq!(version_in("omp/19.8.16\n").as_deref(), Some("19.8.16"));
        assert_eq!(version_in("2.6.7\n").as_deref(), Some("2.6.7"));
        assert_eq!(version_in("no number here"), None);
    }

    #[test]
    fn the_presets_are_agents_without_an_address() {
        let presets = presets();
        assert_eq!(presets.len(), KNOWN.len());
        for preset in &presets {
            assert_eq!(preset.kind, ProviderKind::Agent);
            assert!(preset.base_url.is_empty() && preset.env.is_empty());
            assert_eq!(preset.models.len(), 1);
        }
        assert_eq!(presets[0].id, AGENT_CLAUDE);
        assert_eq!(presets[1].id, AGENT_CODEX);
    }

    #[test]
    fn an_agent_that_speaks_for_itself_is_started_so_that_it_asks() {
        let opencode = resolve(
            &provider(Some(AGENT_OPENCODE), ""),
            &finder(&["opencode", "npx"]),
        )
        .unwrap();
        assert_eq!(
            (opencode.program.as_str(), opencode.args.as_slice()),
            ("opencode", ["acp".to_owned()].as_slice())
        );
        let (name, value) = &opencode.env[0];
        assert_eq!(name, "OPENCODE_CONFIG_CONTENT");
        let config: serde_json::Value = serde_json::from_str(value).unwrap();
        assert_eq!(config["permission"]["edit"], "ask");
        assert_eq!(config["permission"]["bash"], "ask");
        // What is shown can be copied into the provider's command.
        let again = resolve(&provider(None, &opencode.shown()), &finder(&[])).unwrap();
        assert_eq!(again, opencode);

        let omp = resolve(&provider(Some(AGENT_OH_MY_PI), ""), &finder(&["omp"])).unwrap();
        assert_eq!(omp.shown(), "omp acp --approval-mode always-ask");

        // `npx` is no help where the program itself is missing.
        let problem = resolve(&provider(Some(AGENT_OPENCODE), ""), &finder(&["npx"])).unwrap_err();
        assert!(problem.contains("OpenCode is not installed"), "{problem}");
    }

    #[test]
    fn an_adapter_that_needs_its_harness_is_not_started_without_it() {
        let pi = resolve(&provider(Some(AGENT_PI), ""), &finder(&["pi", "npx"])).unwrap();
        assert_eq!(pi.shown(), "npx -y pi-acp");
        let problem = resolve(&provider(Some(AGENT_PI), ""), &finder(&["npx"])).unwrap_err();
        assert!(problem.contains("npm install -g @earendil-works/pi-coding-agent"));
    }

    #[test]
    fn a_program_that_only_shares_the_name_is_not_the_harness() {
        let pi = known(AGENT_PI).unwrap();
        assert!(is_harness(pi, "pi - AI Coding assistant with read, bash"));
        assert!(!is_harness(
            pi,
            "Usage: pi [digits]\nPrint decimal digits of pi"
        ));
        assert!(is_harness(known(AGENT_CLAUDE).unwrap(), ""));
    }

    #[test]
    fn an_agent_that_never_asks_comes_with_a_warning() {
        for agent in &KNOWN {
            assert_eq!(agent.note().is_some(), agent.id == AGENT_PI, "{}", agent.id);
        }
        let found = status(known(AGENT_PI).unwrap(), &finder(&["pi", "npx"]), None);
        assert!(found.note.unwrap().contains("without asking"));
    }
}
