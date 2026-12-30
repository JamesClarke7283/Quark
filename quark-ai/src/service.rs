// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! The assistant's public face: providers, sign-in, sessions and turns.

use std::{
    collections::{BTreeMap, HashMap, HashSet, VecDeque},
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use parking_lot::Mutex;
use quark_protocol::{
    Error, Result,
    ai::{
        AgentStatus, AiAnswer, AiCheckpoint, AiChoice, AiCommand, AiCommitRequest, AiEvent,
        AiEventEnvelope, AiMode, AiRole, AiSendRequest, AiSession, AiSessionSummary, AiSkill,
        AiToolInfo, ApprovalPolicy, ChoiceKind, McpOverview, McpScope, McpServerInput, ModelInfo,
        OAuthProgress, ProviderConfig, ProviderInput, ProviderKind, ProviderPreset, ProviderProbe,
        SkillScope, ToolDecision, ToolStatus, WireApi,
    },
    events::{self, EventSink},
};
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

use crate::{
    acp::{self, Agents, Begin},
    agent,
    checkpoints::{self, Blobs},
    discovery,
    error::{Failure, FailureKind},
    host::ToolHost,
    mcp::{Mcp, McpPaths},
    net::{self, HttpClients},
    oauth::{self, OAuthConfig},
    presets,
    providers::{self, Registry, StoredProvider},
    sessions::SessionStore,
    skills::{self, SkillDirs},
    store::now_ms,
    tools,
    turns::{self, GoalCommand, Queued},
    wire::Endpoint,
};

/// A token is renewed when it has less than this left.
const REFRESH_MARGIN_MS: u64 = 5 * 60 * 1000;
const SIGN_IN_TIMEOUT: Duration = Duration::from_secs(10 * 60);

/// Where the crate keeps its files: `config_dir/providers.json`,
/// `config_dir/credentials.json` and `data_dir/sessions/<id>.json`. The
/// directories are created on demand.
#[derive(Debug, Clone)]
pub struct AiPaths {
    pub config_dir: PathBuf,
    pub data_dir: PathBuf,
    /// Quark's own configuration directory, where the user keeps what they
    /// write by hand: `mcp.json` (the MCP servers for every folder) and
    /// `skills/` (their skills).
    pub user_dir: PathBuf,
    /// The user's home directory, where other assistants keep skills that
    /// Quark reads too (`~/.agents/skills`, `~/.claude/skills`,
    /// `~/.codex/skills`). `None` leaves those out.
    pub home_dir: Option<PathBuf>,
}

/// Settings of the harness that only tests and unusual deployments change.
#[derive(Debug, Clone)]
pub struct AiOptions {
    /// Headers sent with every request the harness makes.
    pub default_headers: BTreeMap<String, String>,
    /// The accounts service behind "Sign in with ChatGPT".
    pub chatgpt_issuer: String,
    /// The API that ChatGPT sign-in talks to.
    pub chatgpt_api_base: String,
    /// Ask the model for a short title once a conversation's first answer
    /// is complete. Costs one small request per conversation.
    pub generate_titles: bool,
}

impl Default for AiOptions {
    fn default() -> Self {
        Self {
            default_headers: BTreeMap::new(),
            chatgpt_issuer: "https://auth.openai.com".into(),
            chatgpt_api_base: "https://api.openai.com/v1".into(),
            generate_titles: true,
        }
    }
}

/// What a tool call waits for from the user.
pub(crate) enum Waiting {
    /// Consent to run: the tool, and where the decision goes.
    Consent(String, oneshot::Sender<ToolDecision>),
    /// Answers to the questions it puts.
    Answers(oneshot::Sender<Vec<AiAnswer>>),
    /// The user's pick among the answers an agent offers before it acts:
    /// the id of one of `choices`, or `None` for no answer at all.
    Choice {
        choices: Vec<AiChoice>,
        /// What waits is a change to files, which "edit files freely"
        /// covers.
        changes: bool,
        answer: oneshot::Sender<Option<String>>,
    },
}

/// The answer an agent offers that says what `decision` says.
fn choice_for(choices: &[AiChoice], decision: ToolDecision) -> Option<String> {
    let kinds: &[ChoiceKind] = match decision {
        ToolDecision::AllowOnce => &[ChoiceKind::AllowOnce, ChoiceKind::AllowAlways],
        ToolDecision::AllowSession => &[ChoiceKind::AllowAlways, ChoiceKind::AllowOnce],
        ToolDecision::Deny => &[ChoiceKind::RejectOnce, ChoiceKind::RejectAlways],
    };
    kinds
        .iter()
        .find_map(|kind| choices.iter().find(|choice| choice.kind == *kind))
        .map(|choice| choice.id.clone())
}

/// A turn in progress.
pub(crate) struct ActiveTurn {
    pub cancel: CancellationToken,
    /// Calls waiting for the user's word, by call id.
    pub pending: HashMap<String, Waiting>,
    /// What the turn may do without asking. It starts as the message asked
    /// and follows the user when they change their mind while it runs.
    pub approval: ApprovalPolicy,
    /// The user interrupted the turn with a message, which follows it.
    pub steered: bool,
}

pub(crate) struct Inner {
    pub events: Arc<dyn EventSink>,
    pub host: Arc<dyn ToolHost>,
    pub runtime: tokio::runtime::Handle,
    pub http: HttpClients,
    pub registry: Registry,
    pub sessions: SessionStore,
    /// The files kept for undoing what the assistant changed.
    pub blobs: Blobs,
    pub oauth: OAuthConfig,
    /// Serialises token refreshes, so that two requests do not both use up
    /// the same refresh token.
    refresh: tokio::sync::Mutex<()>,
    pub active: Mutex<HashMap<String, ActiveTurn>>,
    /// The messages that wait for a turn to end, by session id. Locked
    /// after `active`, never before it.
    pub queue: Mutex<HashMap<String, VecDeque<Queued>>>,
    /// Tools the user allowed for the rest of a session, by session id.
    pub allowed: Mutex<HashMap<String, HashSet<String>>>,
    sign_in: Mutex<Option<(u64, CancellationToken)>>,
    pub instructions: Mutex<String>,
    /// The line that credits the model in commit messages, with `{model}`
    /// standing for its name; `None` unless the user wants one.
    pub co_author: Mutex<Option<String>>,
    /// The commit message being written, for stopping it.
    commit_writer: Mutex<Option<(u64, CancellationToken)>>,
    pub generate_titles: bool,
    counter: AtomicU64,
    /// The Model Context Protocol servers and the tools they lend.
    pub mcp: Arc<Mcp>,
    /// Where the user's skills are.
    pub skills: SkillDirs,
    /// The agents that run in a harness of their own.
    pub agents: Arc<Agents>,
    /// What the open project tells its agents (`AGENTS.md`).
    pub project: crate::instructions::Known,
}

/// The AI harness. Everything the assistant panel and the Providers page do
/// goes through here; what happens during a turn arrives as events.
pub struct AiService {
    inner: Arc<Inner>,
}

impl Inner {
    pub(crate) fn emit_ai(&self, session_id: &str, event: AiEvent) {
        let envelope = AiEventEnvelope {
            session_id: session_id.to_owned(),
            event,
        };
        match serde_json::to_value(&envelope) {
            Ok(payload) => self.events.emit(events::AI_EVENT, payload),
            Err(error) => log::error!("an assistant event could not be serialised: {error}"),
        }
    }

    pub(crate) fn providers_changed(&self) {
        self.events
            .emit(events::AI_PROVIDERS_CHANGED, serde_json::Value::Null);
    }

    /// Look for the agents Quark knows by name and add a provider for each
    /// one found that has none yet (and that the user has not removed).
    async fn look_for_agents(&self) -> Vec<AgentStatus> {
        let found = self.agents.detect().await;
        let ids: Vec<String> = found
            .iter()
            .filter(|agent| agent.program.is_some())
            .map(|agent| agent.id.clone())
            .collect();
        match self.registry.adopt_agents(&ids) {
            Ok(added) if !added.is_empty() => log::info!("added the agents {}", added.join(", ")),
            Ok(_) => {}
            Err(error) => log::warn!("an agent could not be added: {}", error.message),
        }
        // What was found is news to the interface either way.
        self.providers_changed();
        self.agent_statuses()
    }

    /// Ask the Ollama servers among the providers what they have now: their
    /// models come and go with what the user pulls, and what a model can do,
    /// the levels of its thinking included, is only known from the server.
    /// One that does not answer keeps the list it had.
    pub(crate) async fn refresh_ollama(&self) {
        let servers = self
            .registry
            .list()
            .into_iter()
            .filter(|provider| provider.enabled)
            .filter_map(|provider| self.registry.get(&provider.id).ok())
            .filter(discovery::is_ollama);
        futures::future::join_all(servers.map(|provider| async move {
            if let Err(failure) = self.discover(&provider).await {
                log::debug!(
                    "{} was not asked for its models: {:?}",
                    provider.name,
                    failure.kind
                );
            }
        }))
        .await;
    }

    /// The agents Quark knows by name, each with the provider that uses it.
    fn agent_statuses(&self) -> Vec<AgentStatus> {
        let providers = self.registry.list();
        let mut found = self.agents.found();
        for agent in &mut found {
            agent.provider_id = providers
                .iter()
                .find(|provider| {
                    provider.kind.is_agent() && provider.preset_id.as_deref() == Some(&agent.id)
                })
                .map(|provider| provider.id.clone());
        }
        found
    }

    fn oauth_progress(&self, progress: &OAuthProgress) {
        if let Ok(payload) = serde_json::to_value(progress) {
            self.events.emit(events::AI_OAUTH, payload);
        }
    }

    /// The credential to present to `provider` now. ChatGPT tokens are
    /// renewed when they are about to expire, or at once when `renew` says
    /// the server just refused the current one.
    pub(crate) async fn bearer(
        &self,
        provider: &StoredProvider,
        renew: bool,
    ) -> std::result::Result<Option<String>, Failure> {
        if provider.kind != ProviderKind::ChatGpt {
            return Ok(self.registry.api_key(provider));
        }
        let signed_out = || {
            Failure::new(
                FailureKind::Auth,
                "Sign in to ChatGPT first: open Settings, then Providers.",
            )
        };
        let seen = self
            .registry
            .oauth(&provider.id)
            .filter(|credential| credential.is_signed_in())
            .ok_or_else(signed_out)?;
        let fresh = |expires_ms: u64| expires_ms > now_ms().saturating_add(REFRESH_MARGIN_MS);
        if !renew && fresh(seen.expires_ms) {
            return Ok(Some(seen.access_token));
        }
        let _guard = self.refresh.lock().await;
        // Someone else may have renewed it while this request waited.
        let current = self
            .registry
            .oauth(&provider.id)
            .filter(|credential| credential.is_signed_in())
            .ok_or_else(signed_out)?;
        if current.access_token != seen.access_token && fresh(current.expires_ms) {
            return Ok(Some(current.access_token));
        }
        match oauth::refresh(&self.oauth, &self.http, &current).await {
            Ok(renewed) => {
                let token = renewed.access_token.clone();
                if let Err(error) = self.registry.set_oauth(&provider.id, Some(renewed)) {
                    log::warn!(
                        "the renewed ChatGPT sign-in could not be saved: {}",
                        error.message
                    );
                }
                Ok(Some(token))
            }
            Err(message) if message == oauth::EXPIRED => {
                let _ = self.registry.set_oauth(&provider.id, None);
                self.providers_changed();
                Err(Failure::new(FailureKind::Auth, message))
            }
            // The service is unreachable: a token that still works is used.
            Err(_) if !renew && current.expires_ms > now_ms() => Ok(Some(current.access_token)),
            Err(message) => Err(Failure::new(FailureKind::Connection, message)),
        }
    }

    /// Everything needed to talk to `provider` right now.
    pub(crate) async fn endpoint(
        &self,
        provider: &StoredProvider,
        renew: bool,
    ) -> std::result::Result<Endpoint, Failure> {
        let chatgpt = provider.kind == ProviderKind::ChatGpt;
        Ok(Endpoint {
            provider_id: provider.id.clone(),
            provider_name: provider.name.clone(),
            kind: provider.kind,
            wire_api: if chatgpt {
                WireApi::Responses
            } else {
                provider.wire_api
            },
            base_url: if chatgpt {
                self.oauth.resource.clone()
            } else {
                provider.base_url.clone()
            },
            bearer: self.bearer(provider, renew).await?,
            headers: provider.headers.clone(),
        })
    }

    /// Ask the provider for its models and remember the answer.
    async fn discover(
        &self,
        provider: &StoredProvider,
    ) -> std::result::Result<Vec<ModelInfo>, Failure> {
        let endpoint = self.endpoint(provider, false).await?;
        let models = match discovery::list_models(&endpoint, &self.http, provider).await {
            // A token the server no longer accepts gets one renewal.
            Err(failure)
                if failure.kind == FailureKind::Auth && provider.kind == ProviderKind::ChatGpt =>
            {
                let endpoint = self.endpoint(provider, true).await?;
                discovery::list_models(&endpoint, &self.http, provider).await?
            }
            other => other?,
        };
        match self.registry.set_discovered(&provider.id, models.clone()) {
            Ok(true) => self.providers_changed(),
            Ok(false) => {}
            Err(error) => log::warn!("the model list could not be saved: {}", error.message),
        }
        Ok(models)
    }
}

impl AiService {
    /// Create the harness with its default options.
    pub fn new(
        paths: AiPaths,
        events: Arc<dyn EventSink>,
        host: Arc<dyn ToolHost>,
        runtime: tokio::runtime::Handle,
    ) -> Arc<AiService> {
        Self::with_options(paths, events, host, runtime, AiOptions::default())
    }

    /// Create the harness. Unusable `default_headers` are left out with a
    /// note in the log. The agents this machine has (Claude Code, Codex …)
    /// are looked for in the background and added as providers, and Ollama
    /// servers are asked for their models.
    pub fn with_options(
        paths: AiPaths,
        events: Arc<dyn EventSink>,
        host: Arc<dyn ToolHost>,
        runtime: tokio::runtime::Handle,
        options: AiOptions,
    ) -> Arc<AiService> {
        let service = Self::build(
            paths,
            events,
            host,
            runtime,
            options,
            providers::process_env(),
        );
        let inner = Arc::clone(&service.inner);
        service.inner.runtime.spawn(async move {
            tokio::join!(inner.look_for_agents(), inner.refresh_ollama());
        });
        service
    }

    pub(crate) fn build(
        paths: AiPaths,
        events: Arc<dyn EventSink>,
        host: Arc<dyn ToolHost>,
        runtime: tokio::runtime::Handle,
        options: AiOptions,
        env: providers::EnvLookup,
    ) -> Arc<AiService> {
        Self::build_with(
            paths,
            events,
            host,
            runtime,
            options,
            env,
            Agents::of_this_machine(),
        )
    }

    /// [`AiService::build`] with the agents given: tests say which ones are
    /// "installed" and put agents of their own behind them.
    pub(crate) fn build_with(
        paths: AiPaths,
        events: Arc<dyn EventSink>,
        host: Arc<dyn ToolHost>,
        runtime: tokio::runtime::Handle,
        options: AiOptions,
        env: providers::EnvLookup,
        agents: Agents,
    ) -> Arc<AiService> {
        let headers =
            net::header_map(&options.default_headers, "default headers").unwrap_or_else(|error| {
                log::warn!("{}", error.message);
                Default::default()
            });
        let issuer = options.chatgpt_issuer.trim_end_matches('/').to_owned();
        let resource = options.chatgpt_api_base.trim_end_matches('/').to_owned();
        let http = HttpClients::new(&headers);
        let mcp = Arc::new(Mcp::new(
            McpPaths {
                user_file: paths.user_dir.join("mcp.json"),
                trust_file: paths.data_dir.join("mcp-trust.json"),
            },
            Arc::clone(&events),
            Arc::clone(&host),
            runtime.clone(),
            http.clone(),
            Arc::clone(&env),
        ));
        Arc::new(AiService {
            inner: Arc::new(Inner {
                mcp,
                skills: SkillDirs {
                    user: paths.user_dir.clone(),
                    home: paths.home_dir.clone(),
                },
                agents: Arc::new(agents),
                project: crate::instructions::Known::default(),
                events,
                host,
                runtime,
                http,
                registry: Registry::load(&paths.config_dir, env, resource.clone()),
                sessions: SessionStore::new(&paths.data_dir),
                blobs: Blobs::new(&paths.data_dir),
                oauth: OAuthConfig { issuer, resource },
                refresh: tokio::sync::Mutex::new(()),
                active: Mutex::new(HashMap::new()),
                queue: Mutex::new(HashMap::new()),
                allowed: Mutex::new(HashMap::new()),
                sign_in: Mutex::new(None),
                instructions: Mutex::new(String::new()),
                co_author: Mutex::new(None),
                commit_writer: Mutex::new(None),
                generate_titles: options.generate_titles,
                counter: AtomicU64::new(0),
            }),
        })
    }

    /// The user's own standing instructions, appended to every system
    /// prompt.
    pub fn set_instructions(&self, text: String) {
        *self.inner.instructions.lock() = text;
    }

    /// The line that credits the model in the commit messages the
    /// assistant writes, with `{model}` standing for the model's name;
    /// `None` when the user wants no such line (which is the default).
    pub fn set_co_author(&self, line: Option<String>) {
        *self.inner.co_author.lock() = line
            .map(|line| line.trim().to_owned())
            .filter(|line| !line.is_empty());
    }

    // ----- Commit messages ------------------------------------------------

    /// Have a model write the message for the commit the user is about to
    /// make, from what the IDE says that commit would record. Nothing is
    /// committed: the message is returned for the user to read and change.
    /// Asking again while a message is being written stops the earlier one.
    pub async fn commit_message(&self, request: AiCommitRequest) -> Result<String> {
        let inner = &self.inner;
        let ticket = inner.counter.fetch_add(1, Ordering::Relaxed) + 1;
        let cancel = CancellationToken::new();
        if let Some((_, earlier)) = inner.commit_writer.lock().replace((ticket, cancel.clone())) {
            earlier.cancel();
        }
        let outcome = crate::commit::write(inner, &request, &cancel).await;
        let mut writer = inner.commit_writer.lock();
        if writer
            .as_ref()
            .is_some_and(|(current, _)| *current == ticket)
        {
            *writer = None;
        }
        outcome
    }

    /// Stop writing a commit message, if one is being written.
    pub fn cancel_commit_message(&self) {
        if let Some((_, cancel)) = self.inner.commit_writer.lock().take() {
            cancel.cancel();
        }
    }

    // ----- Providers ------------------------------------------------------

    /// The built-in list of known providers, most popular first.
    pub fn presets(&self) -> Vec<ProviderPreset> {
        presets::all().to_vec()
    }

    /// [`Inner::refresh_ollama`], for the tests: it runs by itself when the
    /// service is created for real.
    #[cfg(test)]
    pub(crate) async fn refresh_ollama(&self) {
        self.inner.refresh_ollama().await;
    }

    /// The providers the user has set up. Secrets are never part of this.
    pub fn providers(&self) -> Vec<ProviderConfig> {
        self.inner.registry.list()
    }

    /// Create a provider (no `id`) or change one.
    pub async fn save_provider(&self, input: ProviderInput) -> Result<ProviderConfig> {
        let config = self.inner.registry.save(input)?;
        if config.kind.is_agent() && !config.enabled {
            // Switched off, an agent does not go on running. One whose
            // command changed is started afresh when it is next used.
            self.inner.agents.stop(&config.id);
        }
        self.inner.providers_changed();
        Ok(config)
    }

    /// The agents Quark knows how to start (Claude Code, Codex …): what was
    /// found of each on this machine when it was last looked for, and the
    /// provider that uses it.
    pub fn agents(&self) -> Vec<AgentStatus> {
        self.inner.agent_statuses()
    }

    /// Look for those agents again. One that is found and has no provider
    /// yet gets one, unless the user removed it before.
    pub async fn detect_agents(&self) -> Vec<AgentStatus> {
        self.inner.look_for_agents().await
    }

    /// The commands the harness of an agent understands, called with a
    /// slash at the start of a message. Known once a conversation with the
    /// agent has begun.
    pub fn agent_commands(&self, provider_id: &str) -> Vec<AiCommand> {
        self.inner.agents.commands(provider_id)
    }

    /// Remove a provider and its stored secrets. A ChatGPT sign-in is
    /// revoked, an agent stopped.
    pub async fn delete_provider(&self, id: &str) -> Result<()> {
        let credential = self.inner.registry.delete(id)?;
        self.inner.agents.stop(id);
        self.inner.providers_changed();
        if let Some(credential) = credential {
            oauth::revoke(&self.inner.oauth, &self.inner.http, &credential).await;
        }
        Ok(())
    }

    /// Start the agent of `provider`, open a session with it and read the
    /// models it offers there. Returns them with what the agent calls
    /// itself.
    async fn ask_agent(
        &self,
        provider: &StoredProvider,
    ) -> std::result::Result<(Vec<ModelInfo>, String), String> {
        let inner = &self.inner;
        // Without an open folder a scratch one will do: nothing is asked
        // of the agent there.
        let scratch;
        let cwd = match inner.host.workspace_root() {
            Some(root) => root,
            None => {
                scratch = tempfile::tempdir().map_err(|error| error.to_string())?;
                scratch.path().to_owned()
            }
        };
        let cancel = CancellationToken::new();
        let connection = inner
            .agents
            .connect(provider, &cwd, &inner.runtime, &cancel)
            .await?;
        let said = match &connection.info.agent_info {
            Some(info) => format!(
                "{} {}",
                info.title.as_deref().unwrap_or(&info.name),
                info.version
            ),
            None => provider.name.clone(),
        };
        let probe = crate::store::new_id("probe");
        let (live, _) = match inner
            .agents
            .open(&connection, &probe, None, &cwd, None)
            .await
        {
            Ok(opened) => opened,
            Err(acp::OpenError::SignIn) => {
                let how = acp::launch::known_for(provider)
                    .map_or("Sign in with the agent's own program.", |agent| {
                        agent.sign_in
                    });
                return Err(format!("{said} answers, but is not signed in. {how}"));
            }
            Err(acp::OpenError::Other(problem)) => {
                return Err(format!(
                    "{said} answers, but could not open a session: {problem}"
                ));
            }
        };
        let models = acp::models_of(&live.options);
        Agents::close(&connection, live);
        match inner.registry.set_discovered(&provider.id, models.clone()) {
            Ok(true) => inner.providers_changed(),
            Ok(false) => {}
            Err(error) => log::warn!("the model list could not be saved: {}", error.message),
        }
        Ok((models, said))
    }

    /// Check that the provider's server answers and list its models. An
    /// agent is started for it and asked.
    pub async fn probe_provider(&self, id: &str) -> Result<ProviderProbe> {
        let provider = self.inner.registry.get(id)?;
        let started = Instant::now();
        if provider.kind.is_agent() {
            let outcome = self.ask_agent(&provider).await;
            let latency_ms = Some(u32::try_from(started.elapsed().as_millis()).unwrap_or(u32::MAX));
            return Ok(match outcome {
                Ok((models, said)) => ProviderProbe {
                    ok: true,
                    message: match models.len() {
                        1 => format!("Started {said}. It chooses its model itself."),
                        count => format!("Started {said}. {count} models are available."),
                    },
                    models,
                    latency_ms,
                },
                Err(message) => ProviderProbe {
                    ok: false,
                    message,
                    models: Vec::new(),
                    latency_ms,
                },
            });
        }
        let outcome = self.inner.discover(&provider).await;
        let latency_ms = Some(u32::try_from(started.elapsed().as_millis()).unwrap_or(u32::MAX));
        Ok(match outcome {
            Ok(models) => ProviderProbe {
                ok: true,
                message: match models.len() {
                    0 => "Connected. The server lists no models; add their names by hand.".into(),
                    1 => "Connected. 1 model is available.".into(),
                    count => format!("Connected. {count} models are available."),
                },
                models,
                latency_ms,
            },
            Err(failure) => ProviderProbe {
                ok: false,
                message: failure.user_message(
                    &provider.name,
                    &net::host_of(&provider.base_url),
                    "",
                ),
                models: Vec::new(),
                latency_ms,
            },
        })
    }

    /// The models of a provider. With `refresh` the server is asked;
    /// otherwise the list known so far is returned (asking the server when
    /// nothing is known yet).
    pub async fn models(&self, id: &str, refresh: bool) -> Result<Vec<ModelInfo>> {
        let provider = self.inner.registry.get(id)?;
        let known = provider.effective_models();
        if !refresh && !known.is_empty() {
            return Ok(known);
        }
        if provider.kind.is_agent() {
            return match self.ask_agent(&provider).await {
                Ok((models, _)) => Ok(models),
                Err(problem) => Err(Error::other(problem)),
            };
        }
        match self.inner.discover(&provider).await {
            // The user's own list, when there is one, stays in charge.
            Ok(_) => Ok(self.inner.registry.get(id)?.effective_models()),
            Err(_) if !refresh => Ok(known),
            Err(failure) => {
                Err(failure.into_error(&provider.name, &net::host_of(&provider.base_url), ""))
            }
        }
    }

    // ----- Sign in with ChatGPT ---------------------------------------------

    /// Start the browser sign-in for a ChatGPT provider, creating the
    /// provider when `provider_id` is `None`. Returns the page to visit,
    /// which is also opened through the host. The outcome is reported with
    /// [`events::AI_OAUTH`].
    pub async fn sign_in(&self, provider_id: Option<String>) -> Result<String> {
        let inner = &self.inner;
        let provider = inner.registry.chatgpt_provider(provider_id.as_deref())?;
        inner.providers_changed();
        let host_id = inner.registry.chatgpt_host_id()?;
        let saved_client = inner
            .registry
            .oauth(&provider.id)
            .map(|credential| credential.client_id)
            .filter(|client| !client.is_empty());
        let attempt = oauth::begin(&inner.oauth, saved_client, &host_id)
            .await
            .map_err(Error::other)?;
        let url = attempt.url.clone();

        // One attempt at a time: a new one replaces the one before.
        let serial = inner.counter.fetch_add(1, Ordering::Relaxed) + 1;
        let cancel = CancellationToken::new();
        if let Some((_, previous)) = inner.sign_in.lock().replace((serial, cancel.clone())) {
            previous.cancel();
        }
        inner.oauth_progress(&OAuthProgress::Waiting {
            provider_id: provider.id.clone(),
            url: url.clone(),
        });
        if let Err(error) = inner.host.open_external(&url).await {
            log::warn!("the sign-in page could not be opened: {}", error.message);
        }

        let task = Arc::clone(inner);
        let provider_id = provider.id.clone();
        inner.runtime.spawn(async move {
            let outcome = tokio::select! {
                outcome = attempt.complete(&task.oauth, &task.http) => outcome,
                () = tokio::time::sleep(SIGN_IN_TIMEOUT) => {
                    Err("The sign-in was not completed within ten minutes. Start it again.".to_owned())
                }
                () = cancel.cancelled() => Err("The sign-in was cancelled.".to_owned()),
            };
            {
                let mut current = task.sign_in.lock();
                if current.as_ref().is_some_and(|(current, _)| *current == serial) {
                    *current = None;
                }
            }
            let progress = match outcome {
                Ok(credential) => {
                    let account = credential.account.clone();
                    match task.registry.set_oauth(&provider_id, Some(credential)) {
                        Ok(()) => OAuthProgress::Success { provider_id, account },
                        Err(error) => OAuthProgress::Failed {
                            provider_id,
                            message: error.message,
                        },
                    }
                }
                Err(message) => OAuthProgress::Failed { provider_id, message },
            };
            task.providers_changed();
            task.oauth_progress(&progress);
            // The plan's models, for the model picker.
            if let OAuthProgress::Success { provider_id, .. } = &progress
                && let Ok(provider) = task.registry.get(provider_id)
            {
                let _ = task.discover(&provider).await;
            }
        });
        Ok(url)
    }

    /// Give up the sign-in that is waiting for the browser.
    pub fn cancel_sign_in(&self) {
        if let Some((_, cancel)) = self.inner.sign_in.lock().take() {
            cancel.cancel();
        }
    }

    /// Forget the tokens of a ChatGPT provider and revoke them.
    pub async fn sign_out(&self, provider_id: &str) -> Result<()> {
        let inner = &self.inner;
        let credential = inner.registry.oauth(provider_id);
        inner.registry.set_oauth(provider_id, None)?;
        inner.providers_changed();
        if let Some(credential) = credential {
            oauth::revoke(&inner.oauth, &inner.http, &credential).await;
        }
        Ok(())
    }

    // ----- Sessions -------------------------------------------------------------

    /// The stored conversations, newest first; those of one workspace when
    /// `workspace` is given.
    pub fn sessions(&self, workspace: Option<&str>) -> Vec<AiSessionSummary> {
        self.inner.sessions.list(workspace)
    }

    /// A conversation as it stands now: what is stored of it, the messages
    /// that wait in it, and whether its work was cut off by closing Quark.
    pub fn session(&self, id: &str) -> Result<AiSession> {
        let stored = self.inner.sessions.get(id)?;
        let mut session = stored.session;
        session.queued = turns::queued(&self.inner, id);
        session.interrupted = stored.running && !self.is_busy(id);
        Ok(session)
    }

    pub fn create_session(&self, workspace: Option<String>) -> Result<AiSession> {
        self.inner.sessions.create(workspace)
    }

    pub fn delete_session(&self, id: &str) -> Result<()> {
        self.cancel(id);
        turns::forget(&self.inner, id);
        self.inner.agents.forget(id);
        self.inner.allowed.lock().remove(id);
        self.inner.sessions.delete(id)?;
        self.inner.blobs.delete_session(id);
        Ok(())
    }

    /// Take back what the assistant's file tools changed in the latest turn
    /// that is not undone yet: the files are as they were before that
    /// turn. What commands changed that the assistant ran is not known and
    /// stays.
    pub async fn undo_changes(&self, session_id: &str) -> Result<AiCheckpoint> {
        checkpoints::travel(&self.inner, session_id, true).await
    }

    /// Bring back the changes that [`AiService::undo_changes`] took back
    /// last.
    pub async fn redo_changes(&self, session_id: &str) -> Result<AiCheckpoint> {
        checkpoints::travel(&self.inner, session_id, false).await
    }

    pub fn rename_session(&self, id: &str, title: &str) -> Result<()> {
        let title = title.trim();
        if title.is_empty() {
            return Err(Error::invalid("Give the conversation a name."));
        }
        let title: String = title.chars().take(120).collect();
        self.inner
            .sessions
            .update(id, |stored| stored.session.title = title.clone())?;
        self.inner.emit_ai(id, AiEvent::TitleChanged { title });
        Ok(())
    }

    // ----- Conversation ------------------------------------------------------------

    /// Take in the user's message. In an idle session it is recorded and
    /// answered: this returns as soon as the turn runs, and the rest
    /// arrives as [`events::AI_EVENT`]. While the assistant works the
    /// message waits its turn instead ([`AiEvent::Queue`]) and is sent when
    /// the turn in progress has ended well; [`AiService::steer`] sends it
    /// at once.
    ///
    /// `/goal …` at the start of a message sets what the conversation works
    /// towards: the assistant is sent back to it, turn after turn, until it
    /// says the goal is met or cannot be. `/goal clear` ends that.
    pub async fn send(&self, request: AiSendRequest) -> Result<()> {
        if request.text.trim().is_empty() && request.attachments.is_empty() {
            return Err(Error::invalid("Write a message first."));
        }
        // An agent has commands of its own, `/goal` among them: what begins
        // with a slash is its harness's to read.
        if !turns::is_agent(&self.inner, &request) {
            match turns::goal_command(&request.text) {
                // Said and done, also while the assistant works.
                Some(GoalCommand::Clear) => return self.clear_goal(&request.session_id),
                Some(GoalCommand::Missing) => return Err(Error::invalid(turns::GOAL_USAGE)),
                Some(GoalCommand::Set(_)) if request.mode != AiMode::Agent => {
                    return Err(Error::invalid(
                        "A goal needs the assistant to act: switch it to Agent mode first.",
                    ));
                }
                _ => {}
            }
        }
        turns::submit(&self.inner, request).await
    }

    /// Send a message that waits its turn now. While the assistant works
    /// this interrupts it: the turn is stopped, and the message follows at
    /// once, told to the model as an interruption.
    pub async fn steer(&self, session_id: &str, queued_id: &str) -> Result<()> {
        turns::steer(&self.inner, session_id, queued_id).await
    }

    /// Take a message that waits its turn out of the queue.
    pub fn unqueue(&self, session_id: &str, queued_id: &str) -> Result<()> {
        turns::unqueue(&self.inner, session_id, queued_id)
    }

    /// Drop the goal of a conversation: when the turn in progress ends, the
    /// assistant is not sent back to work.
    pub fn clear_goal(&self, session_id: &str) -> Result<()> {
        turns::clear_goal(&self.inner, session_id)
    }

    /// Take up the work of a conversation that was cut off by closing
    /// Quark: tool calls that never finished are said to have been cut off,
    /// and the turn goes on from there. The text of `request` is not used.
    pub async fn resume(&self, request: AiSendRequest) -> Result<()> {
        let inner = &self.inner;
        let stored = inner.sessions.get(&request.session_id)?;
        let turn = stored
            .session
            .messages
            .iter()
            .rev()
            .find(|message| message.role == AiRole::User)
            .map(|message| message.id.clone());
        let (Some(turn), true) = (turn, stored.running) else {
            return Err(Error::invalid(
                "Nothing was cut off in this conversation: there is no work to take up.",
            ));
        };
        let (provider, cancel) = turns::claim(inner, &request)?;
        let closed = inner.sessions.update(&request.session_id, |stored| {
            stored.session.provider_id = Some(request.provider_id.clone());
            stored.session.model = Some(request.model.clone());
            stored.session.mode = request.mode;
            turns::unfinished_calls(&mut stored.session.messages, &mut stored.tool_outputs)
        });
        let closed = match closed {
            Ok(closed) => closed,
            Err(error) => {
                inner.active.lock().remove(&request.session_id);
                return Err(error);
            }
        };
        for (call_id, result) in closed {
            inner.emit_ai(
                &request.session_id,
                AiEvent::ToolResult {
                    call_id,
                    status: ToolStatus::Failed,
                    result,
                },
            );
        }
        let task = Arc::clone(inner);
        inner.runtime.spawn(agent::run_turn(
            task,
            request,
            turn,
            provider,
            cancel,
            false,
            Begin::Resume,
        ));
        Ok(())
    }

    /// Go on with a turn that ended in an error, without a new message:
    /// the request that failed is made again, with the conversation as it
    /// stands. What a failed answer had got to is taken out first, so that
    /// the model starts that answer afresh; everything before it (the
    /// tools it ran, what they returned) stays. The text of `request` is
    /// not used.
    pub async fn retry(&self, request: AiSendRequest) -> Result<()> {
        let inner = &self.inner;
        let stored = inner.sessions.get(&request.session_id)?;
        let Some(turn) = stored
            .session
            .messages
            .iter()
            .rev()
            .find(|message| message.role == AiRole::User)
            .map(|message| message.id.clone())
        else {
            return Err(Error::invalid(
                "There is nothing to try again: the conversation has no message yet.",
            ));
        };
        let (provider, cancel) = turns::claim(inner, &request)?;
        let removed = inner.sessions.update(&request.session_id, |stored| {
            let messages = &mut stored.session.messages;
            let keep = messages
                .iter()
                .rposition(|message| message.role != AiRole::Assistant || message.error.is_none())
                .map_or(0, |last| last + 1);
            let removed: Vec<String> = messages.drain(keep..).map(|message| message.id).collect();
            for id in &removed {
                stored.replay.remove(id);
            }
            stored.session.provider_id = Some(request.provider_id.clone());
            stored.session.model = Some(request.model.clone());
            stored.session.mode = request.mode;
            stored.running = true;
            removed
        });
        let removed = match removed {
            Ok(removed) => removed,
            Err(error) => {
                inner.active.lock().remove(&request.session_id);
                return Err(error);
            }
        };
        if !removed.is_empty() {
            inner.emit_ai(
                &request.session_id,
                AiEvent::MessagesRemoved {
                    message_ids: removed,
                },
            );
        }
        let task = Arc::clone(inner);
        inner.runtime.spawn(agent::run_turn(
            task,
            request,
            turn,
            provider,
            cancel,
            false,
            Begin::Retry,
        ));
        Ok(())
    }

    /// Stop the turn in progress, if there is one.
    pub fn cancel(&self, session_id: &str) {
        if let Some(turn) = self.inner.active.lock().get(session_id) {
            turn.cancel.cancel();
        }
    }

    /// Answer a tool call that waits for approval.
    pub fn decide(&self, session_id: &str, call_id: &str, decision: ToolDecision) -> Result<()> {
        let waiting = {
            let mut active = self.inner.active.lock();
            let pending = active.get_mut(session_id).map(|turn| &mut turn.pending);
            match pending {
                // A question is answered with `answer`, not allowed.
                Some(pending)
                    if matches!(
                        pending.get(call_id),
                        Some(Waiting::Consent(..) | Waiting::Choice { .. })
                    ) =>
                {
                    pending.remove(call_id)
                }
                _ => None,
            }
        };
        match waiting {
            Some(Waiting::Consent(tool, answer)) => {
                if decision == ToolDecision::AllowSession {
                    self.inner
                        .allowed
                        .lock()
                        .entry(session_id.to_owned())
                        .or_default()
                        .insert(tool);
                }
                // The turn may have been cancelled in this very moment.
                let _ = answer.send(decision);
                Ok(())
            }
            // An agent asked: it is given the one of its own answers that
            // says the same. What "always" covers is the agent's to keep.
            Some(Waiting::Choice {
                choices, answer, ..
            }) => {
                let _ = answer.send(choice_for(&choices, decision));
                Ok(())
            }
            _ => Err(Error::not_found(
                "This action is no longer waiting for an answer.",
            )),
        }
    }

    /// Answer an agent that asks before it acts with one of the answers it
    /// offers ([`AiEvent::Choices`]).
    pub fn choose(&self, session_id: &str, call_id: &str, choice_id: &str) -> Result<()> {
        let mut active = self.inner.active.lock();
        let pending = active.get_mut(session_id).map(|turn| &mut turn.pending);
        let offered = match pending.as_ref().and_then(|pending| pending.get(call_id)) {
            Some(Waiting::Choice { choices, .. }) => {
                choices.iter().any(|choice| choice.id == choice_id)
            }
            _ => {
                return Err(Error::not_found(
                    "This action is no longer waiting for an answer.",
                ));
            }
        };
        if !offered {
            return Err(Error::invalid("The agent does not offer this answer."));
        }
        if let Some(Waiting::Choice { answer, .. }) =
            pending.and_then(|pending| pending.remove(call_id))
        {
            // The turn may have been cancelled in this very moment.
            let _ = answer.send(Some(choice_id.to_owned()));
        }
        Ok(())
    }

    /// Answer the questions the assistant put with its `ask_user` tool:
    /// one answer per question, in their order. An answer without anything
    /// in it passes its question over.
    pub fn answer(&self, session_id: &str, call_id: &str, answers: Vec<AiAnswer>) -> Result<()> {
        let waiting = {
            let mut active = self.inner.active.lock();
            let pending = active.get_mut(session_id).map(|turn| &mut turn.pending);
            match pending {
                Some(pending) if matches!(pending.get(call_id), Some(Waiting::Answers(_))) => {
                    pending.remove(call_id)
                }
                _ => None,
            }
        };
        let Some(Waiting::Answers(answer)) = waiting else {
            return Err(Error::not_found(
                "These questions are no longer waiting for an answer.",
            ));
        };
        // The turn may have been cancelled in this very moment.
        let _ = answer.send(answers);
        Ok(())
    }

    /// Change what the turn in progress may do without asking. Calls that
    /// are waiting for an answer and need none under the new policy go
    /// ahead at once: switching to "never ask" (YOLO mode) while the
    /// assistant waits is saying yes. Questions go on waiting: nobody but
    /// the user can answer those.
    pub fn set_approval(&self, session_id: &str, policy: ApprovalPolicy) {
        let servers = self.inner.mcp.snapshot();
        let released: Vec<Waiting> = {
            let mut active = self.inner.active.lock();
            let Some(turn) = active.get_mut(session_id) else {
                return;
            };
            turn.approval = policy;
            let free: Vec<String> = turn
                .pending
                .iter()
                .filter(|(_, waiting)| match waiting {
                    Waiting::Consent(tool, _) => !tools::class_of(tool, &servers)
                        .is_some_and(|class| class.needs_approval(policy)),
                    Waiting::Answers(_) => false,
                    // What an agent asks: everything under "never ask",
                    // changes to files under "edit files freely".
                    Waiting::Choice { changes, .. } => match policy {
                        ApprovalPolicy::Auto => true,
                        ApprovalPolicy::AutoEdit => *changes,
                        ApprovalPolicy::Ask => false,
                    },
                })
                .map(|(call_id, _)| call_id.clone())
                .collect();
            free.iter()
                .filter_map(|call_id| turn.pending.remove(call_id))
                .collect()
        };
        for waiting in released {
            // The turn may have been cancelled in this very moment.
            match waiting {
                Waiting::Consent(_, answer) => {
                    let _ = answer.send(ToolDecision::AllowOnce);
                }
                Waiting::Choice {
                    choices, answer, ..
                } => {
                    let _ = answer.send(choice_for(&choices, ToolDecision::AllowOnce));
                }
                Waiting::Answers(_) => {}
            }
        }
    }

    /// Whether a turn is in progress in the session.
    pub fn is_busy(&self, session_id: &str) -> bool {
        self.inner.active.lock().contains_key(session_id)
    }

    /// The tools the assistant has in Agent mode.
    pub fn tools(&self) -> Vec<AiToolInfo> {
        tools::infos()
    }

    // ----- Skills -------------------------------------------------------------------

    /// The skills there are for the open folder, sorted by name: what a `$`
    /// in a message can call.
    pub fn skills(&self) -> Vec<AiSkill> {
        let root = self.inner.host.workspace_root();
        skills::discover(root.as_deref(), &self.inner.skills)
            .into_iter()
            .map(|skill| skill.info)
            .collect()
    }

    /// Start a new skill from a template, in the open folder or among the
    /// user's own. Returns the path of its `SKILL.md`, to be opened in an
    /// editor.
    pub fn create_skill(&self, name: &str, scope: SkillScope) -> Result<String> {
        let root = self.inner.host.workspace_root();
        skills::create(name, scope, root.as_deref(), &self.inner.skills)
            .map(|path| path.to_string_lossy().into_owned())
    }

    // ----- MCP servers --------------------------------------------------------------

    /// The MCP servers that are configured, how each one is doing and the
    /// tools it offers. Changes arrive as [`events::AI_MCP_CHANGED`].
    pub fn mcp_overview(&self) -> McpOverview {
        self.inner.mcp.overview()
    }

    /// Add an MCP server or replace its definition, and start it.
    pub fn mcp_save(&self, input: McpServerInput) -> Result<()> {
        self.inner.mcp.save(&input)
    }

    /// Stop an MCP server and take it out of the file that defines it.
    pub fn mcp_remove(&self, name: &str, scope: McpScope) -> Result<()> {
        self.inner.mcp.remove(name, scope)
    }

    /// Switch an MCP server on or off.
    pub fn mcp_set_enabled(&self, name: &str, scope: McpScope, enabled: bool) -> Result<()> {
        self.inner.mcp.set_enabled(name, scope, enabled)
    }

    /// Allow a server that the open folder defines to start, as it is
    /// defined now.
    pub fn mcp_trust(&self, name: &str) -> Result<()> {
        self.inner.mcp.trust(name)
    }

    /// Stop an MCP server and start it again.
    pub fn mcp_restart(&self, name: &str) -> Result<()> {
        self.inner.mcp.restart(name)
    }

    /// Another folder was opened, or the open one was closed: the servers
    /// it defines stop, those of the new one start, and programs that run
    /// in the folder are started again there.
    pub fn workspace_changed(&self) {
        self.inner.mcp.refresh(true);
    }

    /// Files changed on disk. When one of them configures MCP servers, the
    /// servers are brought in line with it.
    pub fn files_changed(&self, paths: &[String]) {
        self.inner.project.forget(paths);
        if paths
            .iter()
            .any(|path| self.inner.mcp.is_config_file(std::path::Path::new(path)))
        {
            self.inner.mcp.refresh(false);
        }
    }

    /// Stop the agents and the MCP servers, and wait for the servers to be
    /// gone. Call it before the application exits, so that nothing Quark
    /// started outlives it.
    pub async fn shutdown(&self) {
        self.inner.agents.shutdown();
        self.inner.mcp.shutdown().await;
    }
}
