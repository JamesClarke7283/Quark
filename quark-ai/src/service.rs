// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! The assistant's public face: providers, sign-in, sessions and turns.

use std::{
    collections::{BTreeMap, HashMap, HashSet},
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
        AiEvent, AiEventEnvelope, AiMessage, AiPart, AiRole, AiSendRequest, AiSession,
        AiSessionSummary, AiSkill, AiToolInfo, ApprovalPolicy, McpOverview, McpScope,
        McpServerInput, ModelInfo, OAuthProgress, ProviderConfig, ProviderInput, ProviderKind,
        ProviderPreset, ProviderProbe, SkillScope, ToolDecision, WireApi,
    },
    events::{self, EventSink},
};
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

use crate::{
    agent,
    discovery::{self, OllamaCache},
    error::{Failure, FailureKind},
    host::ToolHost,
    mcp::{Mcp, McpPaths},
    mentions,
    net::{self, HttpClients},
    oauth::{self, OAuthConfig},
    presets, prompt,
    providers::{self, Registry, StoredProvider},
    sessions::SessionStore,
    skills::{self, SkillDirs},
    store::{new_id, now_ms},
    tools,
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

/// A turn in progress.
pub(crate) struct ActiveTurn {
    pub cancel: CancellationToken,
    /// Calls waiting for the user's word: call id → tool name and where the
    /// decision goes.
    pub pending: HashMap<String, (String, oneshot::Sender<ToolDecision>)>,
    /// What the turn may do without asking. It starts as the message asked
    /// and follows the user when they change their mind while it runs.
    pub approval: ApprovalPolicy,
}

pub(crate) struct Inner {
    pub events: Arc<dyn EventSink>,
    pub host: Arc<dyn ToolHost>,
    pub runtime: tokio::runtime::Handle,
    pub http: HttpClients,
    pub registry: Registry,
    pub sessions: SessionStore,
    pub oauth: OAuthConfig,
    /// Serialises token refreshes, so that two requests do not both use up
    /// the same refresh token.
    refresh: tokio::sync::Mutex<()>,
    ollama: OllamaCache,
    pub active: Mutex<HashMap<String, ActiveTurn>>,
    /// Tools the user allowed for the rest of a session, by session id.
    pub allowed: Mutex<HashMap<String, HashSet<String>>>,
    sign_in: Mutex<Option<(u64, CancellationToken)>>,
    pub instructions: Mutex<String>,
    pub generate_titles: bool,
    counter: AtomicU64,
    /// The Model Context Protocol servers and the tools they lend.
    pub mcp: Arc<Mcp>,
    /// Where the user's skills are.
    pub skills: SkillDirs,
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

    fn providers_changed(&self) {
        self.events
            .emit(events::AI_PROVIDERS_CHANGED, serde_json::Value::Null);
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
        let models = match discovery::list_models(&endpoint, &self.http, provider, &self.ollama)
            .await
        {
            // A token the server no longer accepts gets one renewal.
            Err(failure)
                if failure.kind == FailureKind::Auth && provider.kind == ProviderKind::ChatGpt =>
            {
                let endpoint = self.endpoint(provider, true).await?;
                discovery::list_models(&endpoint, &self.http, provider, &self.ollama).await?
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
    /// note in the log.
    pub fn with_options(
        paths: AiPaths,
        events: Arc<dyn EventSink>,
        host: Arc<dyn ToolHost>,
        runtime: tokio::runtime::Handle,
        options: AiOptions,
    ) -> Arc<AiService> {
        Self::build(
            paths,
            events,
            host,
            runtime,
            options,
            providers::process_env(),
        )
    }

    pub(crate) fn build(
        paths: AiPaths,
        events: Arc<dyn EventSink>,
        host: Arc<dyn ToolHost>,
        runtime: tokio::runtime::Handle,
        options: AiOptions,
        env: providers::EnvLookup,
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
                events,
                host,
                runtime,
                http,
                registry: Registry::load(&paths.config_dir, env, resource.clone()),
                sessions: SessionStore::new(&paths.data_dir),
                oauth: OAuthConfig { issuer, resource },
                refresh: tokio::sync::Mutex::new(()),
                ollama: OllamaCache::default(),
                active: Mutex::new(HashMap::new()),
                allowed: Mutex::new(HashMap::new()),
                sign_in: Mutex::new(None),
                instructions: Mutex::new(String::new()),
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

    // ----- Providers ------------------------------------------------------

    /// The built-in list of known providers, most popular first.
    pub fn presets(&self) -> Vec<ProviderPreset> {
        presets::all().to_vec()
    }

    /// The providers the user has set up. Secrets are never part of this.
    pub fn providers(&self) -> Vec<ProviderConfig> {
        self.inner.registry.list()
    }

    /// Create a provider (no `id`) or change one.
    pub async fn save_provider(&self, input: ProviderInput) -> Result<ProviderConfig> {
        let config = self.inner.registry.save(input)?;
        self.inner.providers_changed();
        Ok(config)
    }

    /// Remove a provider and its stored secrets. A ChatGPT sign-in is
    /// revoked.
    pub async fn delete_provider(&self, id: &str) -> Result<()> {
        let credential = self.inner.registry.delete(id)?;
        self.inner.providers_changed();
        if let Some(credential) = credential {
            oauth::revoke(&self.inner.oauth, &self.inner.http, &credential).await;
        }
        Ok(())
    }

    /// Check that the provider's server answers and list its models.
    pub async fn probe_provider(&self, id: &str) -> Result<ProviderProbe> {
        let provider = self.inner.registry.get(id)?;
        let started = Instant::now();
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

    pub fn session(&self, id: &str) -> Result<AiSession> {
        Ok(self.inner.sessions.get(id)?.session)
    }

    pub fn create_session(&self, workspace: Option<String>) -> Result<AiSession> {
        self.inner.sessions.create(workspace)
    }

    pub fn delete_session(&self, id: &str) -> Result<()> {
        self.cancel(id);
        self.inner.allowed.lock().remove(id);
        self.inner.sessions.delete(id)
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

    /// Record the user's message and start answering it. Returns as soon as
    /// the turn runs; the rest arrives as [`events::AI_EVENT`].
    pub async fn send(&self, request: AiSendRequest) -> Result<()> {
        let inner = &self.inner;
        if request.text.trim().is_empty() && request.attachments.is_empty() {
            return Err(Error::invalid("Write a message first."));
        }
        let stored = inner.sessions.get(&request.session_id)?;
        let provider = inner.registry.get(&request.provider_id).map_err(|_| {
            Error::invalid("Choose a provider first: open Settings, then Providers, and add one.")
        })?;
        if !provider.enabled {
            return Err(Error::invalid(format!(
                "{} is switched off. Switch it on in Settings, under Providers.",
                provider.name
            )));
        }
        if request.model.trim().is_empty() {
            return Err(Error::invalid("Choose a model first."));
        }
        // Claim the session before anything is awaited.
        let cancel = CancellationToken::new();
        {
            let mut active = inner.active.lock();
            if active.contains_key(&request.session_id) {
                return Err(Error::invalid(
                    "The assistant is still working on the previous message. Wait for it or stop it.",
                ));
            }
            active.insert(
                request.session_id.clone(),
                ActiveTurn {
                    cancel: cancel.clone(),
                    pending: HashMap::new(),
                    approval: request.approval,
                },
            );
        }
        // What the message points at with `@` and `$` comes along with what
        // was attached to it.
        let root = inner.host.workspace_root();
        let known_skills = skills::discover(root.as_deref(), &inner.skills);
        let mut attachments = request.attachments.clone();
        attachments.extend(mentions::resolve(
            &request.text,
            root.as_deref(),
            &known_skills,
            &attachments,
        ));
        let context =
            prompt::expand_attachments(inner.host.as_ref(), &attachments, &known_skills).await;
        let mut parts = Vec::with_capacity(1 + attachments.len());
        if !request.text.is_empty() {
            parts.push(AiPart::Text {
                text: request.text.clone(),
            });
        }
        parts.extend(
            attachments
                .into_iter()
                .map(|attachment| AiPart::Attachment { attachment }),
        );
        let message = AiMessage {
            id: new_id("m"),
            role: AiRole::User,
            parts,
            created_ms: now_ms(),
            model: None,
            usage: None,
            error: None,
        };
        let first = stored.session.messages.is_empty();
        let title = first.then(|| agent::quick_title(&request.text)).flatten();
        let saved = inner.sessions.update(&request.session_id, |stored| {
            stored.session.messages.push(message.clone());
            stored.session.provider_id = Some(request.provider_id.clone());
            stored.session.model = Some(request.model.clone());
            stored.session.mode = request.mode;
            if !context.is_empty() {
                stored.context.insert(message.id.clone(), context);
            }
            if let Some(title) = &title {
                stored.session.title = title.clone();
            }
        });
        if let Err(error) = saved {
            inner.active.lock().remove(&request.session_id);
            return Err(error);
        }
        inner.emit_ai(&request.session_id, AiEvent::UserMessage { message });
        if let Some(title) = title {
            inner.emit_ai(&request.session_id, AiEvent::TitleChanged { title });
        }
        let task = Arc::clone(inner);
        inner
            .runtime
            .spawn(agent::run_turn(task, request, provider, cancel, first));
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
        let waiting = self
            .inner
            .active
            .lock()
            .get_mut(session_id)
            .and_then(|turn| turn.pending.remove(call_id));
        let Some((tool, answer)) = waiting else {
            return Err(Error::not_found(
                "This action is no longer waiting for an answer.",
            ));
        };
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

    /// Change what the turn in progress may do without asking. Calls that
    /// are waiting for an answer and need none under the new policy go
    /// ahead at once: switching to "never ask" (YOLO mode) while the
    /// assistant waits is saying yes.
    pub fn set_approval(&self, session_id: &str, policy: ApprovalPolicy) {
        let servers = self.inner.mcp.snapshot();
        let released: Vec<oneshot::Sender<ToolDecision>> = {
            let mut active = self.inner.active.lock();
            let Some(turn) = active.get_mut(session_id) else {
                return;
            };
            turn.approval = policy;
            let free: Vec<String> = turn
                .pending
                .iter()
                .filter(|(_, (tool, _))| {
                    !tools::class_of(tool, &servers)
                        .is_some_and(|class| class.needs_approval(policy))
                })
                .map(|(call_id, _)| call_id.clone())
                .collect();
            free.iter()
                .filter_map(|call_id| turn.pending.remove(call_id))
                .map(|(_, answer)| answer)
                .collect()
        };
        for answer in released {
            // The turn may have been cancelled in this very moment.
            let _ = answer.send(ToolDecision::AllowOnce);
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
        if paths
            .iter()
            .any(|path| self.inner.mcp.is_config_file(std::path::Path::new(path)))
        {
            self.inner.mcp.refresh(false);
        }
    }

    /// Stop the MCP servers and wait for them to be gone. Call it before the
    /// application exits, so that no server outlives it.
    pub async fn shutdown(&self) {
        self.inner.mcp.shutdown().await;
    }
}
