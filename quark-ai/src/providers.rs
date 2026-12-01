// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! The provider registry and the credential store.
//!
//! Two files hold everything the user configures:
//!
//! * `providers.json` — every provider with its name, kind, base URL, headers
//!   and model lists. Nothing secret.
//! * `credentials.json` — API keys and OAuth tokens, keyed by provider id.
//!   Written atomically, readable by the owner only, never logged and never
//!   returned through the public API: a [`ProviderConfig`] only says which
//!   kind of credential exists.
//!
//! A key may also come from the environment (`api_key_env`), so that an
//! `OPENROUTER_API_KEY` exported in the user's shell works without being
//! copied into a file.
//!
//! A provider can also be an *agent* ([`ProviderKind::Agent`]): a program
//! with a harness of its own, started by Quark and spoken to through the
//! Agent Client Protocol (`crate::acp`). It has no address and no key, only
//! the command that starts it. The agents found on this machine are added
//! by themselves ([`Registry::adopt_agents`]); one the user removed stays
//! removed.

use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::OsStr,
    fmt,
    path::{Path, PathBuf},
    sync::Arc,
};

use parking_lot::Mutex;
use quark_protocol::{
    Error, ErrorKind, Result,
    ai::{
        AGENT_DEFAULT_MODEL, AuthState, ModelInfo, ProviderConfig, ProviderInput, ProviderKind,
        WireApi,
    },
};
use serde::{Deserialize, Serialize};

use crate::{net, presets, store};

/// Looks up an environment variable. Injected so that tests do not depend on
/// (or leak into) the real environment.
pub(crate) type EnvLookup = Arc<dyn Fn(&str) -> Option<String> + Send + Sync>;

/// The environment of this process, falling back to the environment Quark
/// gives its child processes (which is what the user's shell would see).
pub(crate) fn process_env() -> EnvLookup {
    Arc::new(|name: &str| {
        let non_empty = |value: String| (!value.trim().is_empty()).then_some(value);
        std::env::var(name).ok().and_then(non_empty).or_else(|| {
            quark_proc::child_env()
                .into_iter()
                .find(|(key, _)| key.as_os_str() == OsStr::new(name))
                .and_then(|(_, value)| value.into_string().ok())
                .and_then(non_empty)
        })
    })
}

/// A provider as stored in `providers.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct StoredProvider {
    pub id: String,
    pub name: String,
    pub kind: ProviderKind,
    pub base_url: String,
    #[serde(default)]
    pub wire_api: WireApi,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key_env: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub headers: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preset_id: Option<String>,
    #[serde(default = "enabled_by_default")]
    pub enabled: bool,
    /// Models the user entered. Empty means "ask the server".
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub models: Vec<ModelInfo>,
    /// What the server answered the last time it was asked, kept so that the
    /// model picker is filled before the network is.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub discovered: Vec<ModelInfo>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_model: Option<String>,
    /// For an agent: the command line that starts it, when the user gave
    /// one. Empty means the usual way for its preset.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub command: String,
}

fn enabled_by_default() -> bool {
    true
}

/// The one model an agent has before it has been asked for its own: the
/// choice is left to the harness.
pub(crate) fn agent_default_model() -> ModelInfo {
    ModelInfo {
        id: AGENT_DEFAULT_MODEL.to_owned(),
        name: "Default".to_owned(),
        tools: true,
        ..ModelInfo::default()
    }
}

impl StoredProvider {
    /// The preset this provider was created from, if it still exists.
    pub(crate) fn preset(&self) -> Option<&'static quark_protocol::ai::ProviderPreset> {
        self.preset_id.as_deref().and_then(presets::find)
    }

    /// The models to offer: the user's list, else the server's last answer,
    /// else what the preset (or, for ChatGPT, the catalogue) knows.
    pub(crate) fn effective_models(&self) -> Vec<ModelInfo> {
        if !self.models.is_empty() {
            return self
                .models
                .iter()
                .map(|model| self.enriched(model))
                .collect();
        }
        if !self.discovered.is_empty() {
            return self.discovered.clone();
        }
        match self.kind {
            ProviderKind::ChatGpt => presets::chatgpt_fallback_models(),
            // An agent always has a model: the one its harness chooses.
            ProviderKind::Agent => vec![agent_default_model()],
            _ => self
                .preset()
                .map(|preset| preset.models.clone())
                .unwrap_or_default(),
        }
    }

    /// What is known about `model_id`: the effective list's entry, or a
    /// permissive default for a model nobody has described.
    pub(crate) fn model(&self, model_id: &str) -> ModelInfo {
        self.effective_models()
            .into_iter()
            .find(|model| model.id == model_id)
            .or_else(|| self.known(model_id))
            .unwrap_or_else(|| ModelInfo {
                id: model_id.to_owned(),
                name: model_id.to_owned(),
                tools: true,
                ..ModelInfo::default()
            })
    }

    /// Metadata for a model id from the server's last answer or the preset.
    fn known(&self, model_id: &str) -> Option<ModelInfo> {
        self.discovered
            .iter()
            .find(|model| model.id == model_id)
            .cloned()
            .or_else(|| match self.kind {
                ProviderKind::ChatGpt => presets::chatgpt_fallback_models()
                    .into_iter()
                    .find(|model| model.id == model_id),
                _ => self
                    .preset()
                    .and_then(|preset| preset.models.iter().find(|model| model.id == model_id))
                    .cloned(),
            })
    }

    /// A user-entered model usually is just an id; fill in what is known about
    /// it unless the user described the model themselves.
    fn enriched(&self, model: &ModelInfo) -> ModelInfo {
        let bare = model.context_window.is_none()
            && model.max_output.is_none()
            && model.efforts.is_empty()
            && !model.reasoning
            && !model.vision;
        if !bare {
            return model.clone();
        }
        match self.known(&model.id) {
            Some(mut known) => {
                if !model.name.is_empty() && model.name != model.id {
                    known.name = model.name.clone();
                }
                known
            }
            None => model.clone(),
        }
    }
}

/// OAuth tokens of a "Sign in with ChatGPT" provider.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct OAuthCredential {
    /// Empty when the sign-in has expired or was revoked; the client id is
    /// kept so that signing in again re-authorises the same client.
    #[serde(default)]
    pub access_token: String,
    #[serde(default)]
    pub refresh_token: String,
    /// When the access token expires, in milliseconds since the Unix epoch.
    #[serde(default)]
    pub expires_ms: u64,
    /// The client OpenAI issued to this installation on first sign-in.
    pub client_id: String,
    #[serde(default)]
    pub scopes: Vec<String>,
    /// Who signed in (the e-mail address or name from the ID token), for display.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account: Option<String>,
}

impl OAuthCredential {
    /// True while there are tokens to use.
    pub(crate) fn is_signed_in(&self) -> bool {
        !self.access_token.is_empty() && !self.refresh_token.is_empty()
    }
}

impl fmt::Debug for OAuthCredential {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Tokens must never reach a log.
        f.debug_struct("OAuthCredential")
            .field("access_token", &"<redacted>")
            .field("refresh_token", &"<redacted>")
            .field("expires_ms", &self.expires_ms)
            .field("client_id", &self.client_id)
            .field("scopes", &self.scopes)
            .field("account", &self.account)
            .finish()
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct ProvidersFile {
    #[serde(default)]
    version: u32,
    /// The identifier OpenAI knows this installation by (`urn:uuid:…`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    chatgpt_host_id: Option<String>,
    #[serde(default)]
    providers: Vec<StoredProvider>,
    /// The presets of agents the user removed: found on the machine or
    /// not, they are not added again by themselves.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    dismissed_agents: Vec<String>,
}

#[derive(Default, Serialize, Deserialize)]
struct CredentialsFile {
    #[serde(default)]
    version: u32,
    #[serde(default)]
    api_keys: BTreeMap<String, String>,
    #[serde(default)]
    oauth: BTreeMap<String, OAuthCredential>,
}

const FILE_VERSION: u32 = 1;

struct State {
    providers: ProvidersFile,
    credentials: CredentialsFile,
}

/// The providers the user has configured, with their credentials.
pub(crate) struct Registry {
    providers_path: PathBuf,
    credentials_path: PathBuf,
    env: EnvLookup,
    /// The API base of ChatGPT sign-in providers.
    chatgpt_api_base: String,
    state: Mutex<State>,
}

impl Registry {
    /// Load the registry from `config_dir`. A file that cannot be parsed is
    /// moved aside (so that nothing the user typed is destroyed) and the
    /// registry starts empty.
    pub(crate) fn load(config_dir: &Path, env: EnvLookup, chatgpt_api_base: String) -> Self {
        let providers_path = config_dir.join("providers.json");
        let credentials_path = config_dir.join("credentials.json");
        let providers = load_or_set_aside::<ProvidersFile>(&providers_path);
        let credentials = load_or_set_aside::<CredentialsFile>(&credentials_path);
        Self {
            providers_path,
            credentials_path,
            env,
            chatgpt_api_base,
            state: Mutex::new(State {
                providers,
                credentials,
            }),
        }
    }

    /// Every provider as the UI sees it.
    pub(crate) fn list(&self) -> Vec<ProviderConfig> {
        let state = self.state.lock();
        state
            .providers
            .providers
            .iter()
            .map(|stored| self.config_of(&state, stored))
            .collect()
    }

    /// The stored form of one provider.
    pub(crate) fn get(&self, id: &str) -> Result<StoredProvider> {
        self.state
            .lock()
            .providers
            .providers
            .iter()
            .find(|provider| provider.id == id)
            .cloned()
            .ok_or_else(|| not_found(id))
    }

    /// One provider as the UI sees it.
    #[cfg(test)]
    pub(crate) fn config(&self, id: &str) -> Result<ProviderConfig> {
        let state = self.state.lock();
        state
            .providers
            .providers
            .iter()
            .find(|provider| provider.id == id)
            .map(|stored| self.config_of(&state, stored))
            .ok_or_else(|| not_found(id))
    }

    /// Create or update a provider.
    pub(crate) fn save(&self, input: ProviderInput) -> Result<ProviderConfig> {
        let mut state = self.state.lock();
        let existing = match &input.id {
            Some(id) => Some(
                state
                    .providers
                    .providers
                    .iter()
                    .find(|provider| &provider.id == id)
                    .cloned()
                    .ok_or_else(|| not_found(id))?,
            ),
            None => None,
        };
        let preset = input.preset_id.as_deref().and_then(presets::find);

        let name = match input.name.trim() {
            "" => match (&existing, preset) {
                (Some(existing), _) => existing.name.clone(),
                (None, Some(preset)) => preset.name.clone(),
                (None, None) => return Err(Error::invalid("Give the provider a name.")),
            },
            name => name.to_owned(),
        };
        if let Some(existing) = &existing {
            let was_chatgpt = existing.kind == ProviderKind::ChatGpt;
            if was_chatgpt != (input.kind == ProviderKind::ChatGpt) {
                return Err(Error::invalid(
                    "A ChatGPT sign-in cannot be turned into another kind of provider, or the \
                     other way round. Add a new provider instead.",
                ));
            }
            if existing.kind.is_agent() != input.kind.is_agent() {
                return Err(Error::invalid(
                    "An agent cannot be turned into a server, or the other way round. Add a \
                     new provider instead.",
                ));
            }
        }
        let command = input.command.trim().to_owned();
        if input.kind.is_agent() {
            match quark_proc::split_command_line(&command) {
                Ok(words) if words.is_empty() && preset.is_none() => {
                    return Err(Error::invalid(
                        "Enter the command that starts the agent, e.g. gemini --experimental-acp.",
                    ));
                }
                Ok(_) => {}
                Err(problem) => {
                    return Err(Error::invalid(format!(
                        "The command cannot be read: {problem}."
                    )));
                }
            }
        }

        let (base_url, wire_api) = match input.kind {
            ProviderKind::ChatGpt => (self.chatgpt_api_base.clone(), WireApi::Responses),
            // An agent is a program, not an address.
            ProviderKind::Agent => (String::new(), WireApi::default()),
            kind => {
                let typed = input.base_url.trim();
                let url = if typed.is_empty() {
                    preset.map(|preset| preset.base_url.as_str()).unwrap_or("")
                } else {
                    typed
                };
                let wire_api = match kind {
                    ProviderKind::Ollama => WireApi::ChatCompletions,
                    _ => input.wire_api,
                };
                (normalize_base_url(kind, url)?, wire_api)
            }
        };
        net::header_map(&input.headers, "provider headers")?;
        let headers: BTreeMap<String, String> = input
            .headers
            .iter()
            .map(|(name, value)| (name.trim().to_owned(), value.trim().to_owned()))
            .filter(|(name, _)| !name.is_empty())
            .collect();

        let typed_key = match input.api_key.as_deref().map(str::trim) {
            Some("") => Some(None),
            Some(key) => Some(Some(validate_secret(key, "The API key")?)),
            None => None,
        };
        let mut api_key_env = match input.api_key_env.as_deref().map(str::trim) {
            None | Some("") => None,
            Some(name) => Some(validate_env_name(name)?),
        };
        if existing.is_none() && api_key_env.is_none() && !matches!(typed_key, Some(Some(_))) {
            // A provider made from a preset picks up the key the user already
            // exports, e.g. OPENROUTER_API_KEY.
            api_key_env = preset.and_then(|preset| {
                preset
                    .env
                    .iter()
                    .find(|name| (self.env)(name).is_some())
                    .cloned()
            });
        }

        let mut models = clean_models(input.models);
        // The UI shows the effective model list and sends it back unchanged
        // when another field is edited. That must not freeze the server's or
        // the preset's list into a hand-written one.
        let unchanged = match &existing {
            Some(existing) => existing.models.is_empty() && models == existing.effective_models(),
            None => preset.is_some_and(|preset| models == preset.models),
        };
        // An agent's models are its own to list.
        if unchanged || input.kind.is_agent() {
            models.clear();
        }

        let id = match &existing {
            Some(existing) => existing.id.clone(),
            None => {
                let taken: BTreeSet<&str> = state
                    .providers
                    .providers
                    .iter()
                    .map(|p| p.id.as_str())
                    .collect();
                unique_slug(&name, &taken)
            }
        };
        let stored = StoredProvider {
            id: id.clone(),
            name,
            kind: input.kind,
            // The cached server answer belongs to the server it came from,
            // and an agent's to the program that gave it.
            discovered: existing
                .as_ref()
                .filter(|existing| {
                    existing.base_url == base_url
                        && existing.kind == input.kind
                        && existing.command == command
                })
                .map(|existing| existing.discovered.clone())
                .unwrap_or_default(),
            base_url,
            wire_api,
            api_key_env,
            headers,
            preset_id: input.preset_id.filter(|id| !id.trim().is_empty()),
            enabled: input.enabled,
            models,
            default_model: input
                .default_model
                .map(|model| model.trim().to_owned())
                .filter(|model| !model.is_empty()),
            command: if input.kind.is_agent() {
                command
            } else {
                String::new()
            },
        };
        // Added by hand, an agent is wanted again.
        if let Some(preset) = stored
            .preset_id
            .as_deref()
            .filter(|_| stored.kind.is_agent())
        {
            state
                .providers
                .dismissed_agents
                .retain(|dismissed| dismissed != preset);
        }

        // Secrets first: a provider entry without its key is harmless, a key
        // that failed to reach the disk after the entry did would be lost.
        if !matches!(input.kind, ProviderKind::ChatGpt | ProviderKind::Agent)
            && let Some(key) = typed_key
        {
            match key {
                Some(key) => state.credentials.api_keys.insert(id.clone(), key),
                None => state.credentials.api_keys.remove(&id),
            };
            self.write_credentials(&state)?;
        }
        match state
            .providers
            .providers
            .iter_mut()
            .find(|provider| provider.id == id)
        {
            Some(slot) => *slot = stored.clone(),
            None => state.providers.providers.push(stored.clone()),
        }
        self.write_providers(&state)?;
        Ok(self.config_of(&state, &stored))
    }

    /// Remove a provider and its credentials. Returns the OAuth credential it
    /// had, so that the caller can revoke it.
    pub(crate) fn delete(&self, id: &str) -> Result<Option<OAuthCredential>> {
        let mut state = self.state.lock();
        let Some(at) = state
            .providers
            .providers
            .iter()
            .position(|provider| provider.id == id)
        else {
            return Err(not_found(id));
        };
        let removed = state.providers.providers.remove(at);
        // An agent that was found on this machine would be added again at
        // the next start: the user's word that it is not wanted is kept.
        if let Some(preset) = removed.preset_id.filter(|_| removed.kind.is_agent())
            && !state
                .providers
                .providers
                .iter()
                .any(|other| other.preset_id.as_deref() == Some(preset.as_str()))
            && !state.providers.dismissed_agents.contains(&preset)
        {
            state.providers.dismissed_agents.push(preset);
        }
        self.write_providers(&state)?;
        let key = state.credentials.api_keys.remove(id);
        let oauth = state.credentials.oauth.remove(id);
        if key.is_some() || oauth.is_some() {
            self.write_credentials(&state)?;
        }
        Ok(oauth)
    }

    /// The API key of a provider: the stored one, else the one in the
    /// environment variable it names.
    pub(crate) fn api_key(&self, provider: &StoredProvider) -> Option<String> {
        let stored = self
            .state
            .lock()
            .credentials
            .api_keys
            .get(&provider.id)
            .cloned();
        stored.filter(|key| !key.is_empty()).or_else(|| {
            provider
                .api_key_env
                .as_deref()
                .and_then(|name| (self.env)(name))
                .map(|key| key.trim().to_owned())
                .filter(|key| !key.is_empty())
        })
    }

    /// The OAuth credential of a provider, signed in or not.
    pub(crate) fn oauth(&self, id: &str) -> Option<OAuthCredential> {
        self.state.lock().credentials.oauth.get(id).cloned()
    }

    /// Store (or, with `None`, forget) a provider's OAuth credential.
    pub(crate) fn set_oauth(&self, id: &str, credential: Option<OAuthCredential>) -> Result<()> {
        let mut state = self.state.lock();
        match credential {
            Some(credential) => {
                state.credentials.oauth.insert(id.to_owned(), credential);
            }
            None => {
                if state.credentials.oauth.remove(id).is_none() {
                    return Ok(());
                }
            }
        }
        self.write_credentials(&state)
    }

    /// Remember what the server listed. Returns whether the list changed.
    pub(crate) fn set_discovered(&self, id: &str, models: Vec<ModelInfo>) -> Result<bool> {
        let mut state = self.state.lock();
        let Some(provider) = state.providers.providers.iter_mut().find(|p| p.id == id) else {
            return Err(not_found(id));
        };
        if provider.discovered == models {
            return Ok(false);
        }
        provider.discovered = models;
        self.write_providers(&state)?;
        Ok(true)
    }

    /// Add a provider for each of `found` (the ids of agent presets whose
    /// harness is on this machine) that has none yet and that the user has
    /// not removed. Returns the names of the agents added.
    pub(crate) fn adopt_agents(&self, found: &[String]) -> Result<Vec<String>> {
        let wanted: Vec<&'static quark_protocol::ai::ProviderPreset> = {
            let state = self.state.lock();
            found
                .iter()
                .filter(|id| !state.providers.dismissed_agents.contains(id))
                .filter(|id| {
                    !state.providers.providers.iter().any(|provider| {
                        provider.kind.is_agent() && provider.preset_id.as_deref() == Some(id)
                    })
                })
                .filter_map(|id| presets::find(id))
                .filter(|preset| preset.kind.is_agent())
                .collect()
        };
        let mut added = Vec::new();
        for preset in wanted {
            self.save(ProviderInput {
                name: preset.name.clone(),
                kind: ProviderKind::Agent,
                preset_id: Some(preset.id.clone()),
                enabled: true,
                ..ProviderInput::default()
            })?;
            added.push(preset.name.clone());
        }
        Ok(added)
    }

    /// The identifier OpenAI knows this installation by, created on first use.
    pub(crate) fn chatgpt_host_id(&self) -> Result<String> {
        let mut state = self.state.lock();
        if let Some(id) = state
            .providers
            .chatgpt_host_id
            .clone()
            .filter(|id| !id.is_empty())
        {
            return Ok(id);
        }
        let id = format!("urn:uuid:{}", uuid::Uuid::new_v4());
        state.providers.chatgpt_host_id = Some(id.clone());
        self.write_providers(&state)?;
        Ok(id)
    }

    /// The ChatGPT provider to sign in to: the named one, else one that is
    /// waiting for a sign-in, else a new entry.
    pub(crate) fn chatgpt_provider(&self, provider_id: Option<&str>) -> Result<StoredProvider> {
        if let Some(id) = provider_id {
            let provider = self.get(id)?;
            if provider.kind != ProviderKind::ChatGpt {
                return Err(Error::invalid(format!(
                    "\"{}\" is not a ChatGPT sign-in provider.",
                    provider.name
                )));
            }
            return Ok(provider);
        }
        let waiting = {
            let state = self.state.lock();
            state
                .providers
                .providers
                .iter()
                .find(|provider| {
                    provider.kind == ProviderKind::ChatGpt
                        && !state
                            .credentials
                            .oauth
                            .get(&provider.id)
                            .is_some_and(OAuthCredential::is_signed_in)
                })
                .cloned()
        };
        if let Some(provider) = waiting {
            return Ok(provider);
        }
        let config = self.save(ProviderInput {
            name: "ChatGPT".into(),
            kind: ProviderKind::ChatGpt,
            wire_api: WireApi::Responses,
            enabled: true,
            ..ProviderInput::default()
        })?;
        self.get(&config.id)
    }

    fn config_of(&self, state: &State, stored: &StoredProvider) -> ProviderConfig {
        let auth = match stored.kind {
            ProviderKind::ChatGpt => match state.credentials.oauth.get(&stored.id) {
                Some(credential) if credential.is_signed_in() => AuthState::SignedIn {
                    account: credential.account.clone(),
                    expires_ms: Some(credential.expires_ms),
                },
                _ => AuthState::SignedOut,
            },
            // The harness signs in by itself; Quark holds nothing for it.
            ProviderKind::Agent => AuthState::None,
            _ => {
                if state
                    .credentials
                    .api_keys
                    .get(&stored.id)
                    .is_some_and(|key| !key.is_empty())
                {
                    AuthState::ApiKey {
                        source: "stored".into(),
                    }
                } else if stored
                    .api_key_env
                    .as_deref()
                    .is_some_and(|name| (self.env)(name).is_some())
                {
                    AuthState::ApiKey {
                        source: "env".into(),
                    }
                } else {
                    AuthState::None
                }
            }
        };
        ProviderConfig {
            id: stored.id.clone(),
            name: stored.name.clone(),
            kind: stored.kind,
            base_url: stored.base_url.clone(),
            wire_api: stored.wire_api,
            api_key_env: stored.api_key_env.clone(),
            auth,
            headers: stored.headers.clone(),
            preset_id: stored.preset_id.clone(),
            enabled: stored.enabled,
            models: stored.effective_models(),
            default_model: stored.default_model.clone(),
            command: stored.command.clone(),
        }
    }

    fn write_providers(&self, state: &State) -> Result<()> {
        let file = ProvidersFile {
            version: FILE_VERSION,
            chatgpt_host_id: state.providers.chatgpt_host_id.clone(),
            providers: state.providers.providers.clone(),
            dismissed_agents: state.providers.dismissed_agents.clone(),
        };
        store::write_json(&self.providers_path, &file)
    }

    fn write_credentials(&self, state: &State) -> Result<()> {
        let file = CredentialsFile {
            version: FILE_VERSION,
            api_keys: state.credentials.api_keys.clone(),
            oauth: state.credentials.oauth.clone(),
        };
        store::write_json(&self.credentials_path, &file)
    }
}

fn not_found(id: &str) -> Error {
    Error::not_found(format!("There is no provider with the id \"{id}\"."))
}

fn load_or_set_aside<T: serde::de::DeserializeOwned + Default>(path: &Path) -> T {
    match store::read_json::<T>(path) {
        Ok(Some(value)) => value,
        Ok(None) => T::default(),
        Err(error) => {
            let aside = path.with_extension(format!("damaged-{}.json", store::now_ms()));
            log::error!(
                "{error} Moving it to {} and starting empty.",
                aside.display()
            );
            let _ = std::fs::rename(path, &aside);
            T::default()
        }
    }
}

/// Trim, de-duplicate and name a user-entered model list.
fn clean_models(models: Vec<ModelInfo>) -> Vec<ModelInfo> {
    let mut seen = BTreeSet::new();
    models
        .into_iter()
        .map(|mut model| {
            presets::normalize(&mut model);
            model
        })
        .filter(|model| !model.id.is_empty() && seen.insert(model.id.clone()))
        .collect()
}

/// A secret that will travel in an HTTP header: printable ASCII without
/// spaces. Anything else is a paste accident worth reporting at once.
fn validate_secret(secret: &str, what: &str) -> Result<String> {
    if secret.bytes().all(|byte| (0x21..=0x7e).contains(&byte)) {
        Ok(secret.to_owned())
    } else {
        Err(Error::invalid(format!(
            "{what} contains spaces or characters that cannot be sent in an HTTP header. Paste \
             it again without surrounding text."
        )))
    }
}

fn validate_env_name(name: &str) -> Result<String> {
    let mut chars = name.chars();
    let valid = chars
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_');
    if valid {
        Ok(name.to_owned())
    } else {
        Err(Error::invalid(format!(
            "\"{name}\" is not a valid environment variable name. Use letters, digits and \
             underscores, e.g. OPENROUTER_API_KEY."
        )))
    }
}

/// A lower-case identifier derived from a display name.
fn slugify(name: &str) -> String {
    let mut slug = String::new();
    for c in name.chars() {
        if c.is_ascii_alphanumeric() {
            slug.push(c.to_ascii_lowercase());
        } else if !slug.is_empty() && !slug.ends_with('-') {
            slug.push('-');
        }
        if slug.len() >= 40 {
            break;
        }
    }
    let slug = slug.trim_matches('-').to_owned();
    if slug.is_empty() {
        "provider".to_owned()
    } else {
        slug
    }
}

fn unique_slug(name: &str, taken: &BTreeSet<&str>) -> String {
    let base = slugify(name);
    if !taken.contains(base.as_str()) {
        return base;
    }
    (2u32..)
        .map(|n| format!("{base}-{n}"))
        .find(|candidate| !taken.contains(candidate.as_str()))
        // The range is unbounded and `taken` is finite.
        .unwrap_or(base)
}

/// Bring a base URL the user typed or pasted into the one form the rest of
/// the crate relies on: scheme and host present, no query, no trailing slash,
/// and no endpoint path that belongs to a request rather than to the server.
pub(crate) fn normalize_base_url(kind: ProviderKind, input: &str) -> Result<String> {
    let typed = input.trim();
    if typed.is_empty() {
        return Err(Error::invalid(match kind {
            ProviderKind::Ollama => "Enter the server's address, e.g. http://localhost:11434.",
            _ => "Enter the server's base URL, e.g. https://api.example.com/v1.",
        }));
    }
    let with_scheme = if typed.contains("://") {
        typed.to_owned()
    } else if looks_local(typed) {
        format!("http://{typed}")
    } else {
        format!("https://{typed}")
    };
    let invalid = || {
        Error::new(
            ErrorKind::InvalidInput,
            format!(
                "\"{typed}\" is not a valid URL. It should look like https://api.example.com/v1."
            ),
        )
    };
    let mut url = url::Url::parse(&with_scheme).map_err(|_| invalid())?;
    if !matches!(url.scheme(), "http" | "https") || url.host_str().is_none_or(str::is_empty) {
        return Err(invalid());
    }
    url.set_query(None);
    url.set_fragment(None);
    // Credentials in a URL would end up in logs and error messages.
    if !url.username().is_empty() || url.password().is_some() {
        return Err(Error::invalid(
            "Remove the user name and password from the URL and enter the key in its own field.",
        ));
    }

    let endpoint_suffixes: &[&str] = match kind {
        ProviderKind::Ollama => &[
            "/api/chat",
            "/api/generate",
            "/api/tags",
            "/api/show",
            "/v1/chat/completions",
            "/api",
            "/v1",
        ],
        _ => &[
            "/chat/completions",
            "/completions",
            "/responses",
            "/models",
            "/embeddings",
        ],
    };
    let mut path = url.path().trim_end_matches('/').to_owned();
    if let Some(stripped) = endpoint_suffixes.iter().find_map(|suffix| {
        path.to_ascii_lowercase()
            .ends_with(suffix)
            .then(|| path.len() - suffix.len())
    }) {
        path.truncate(stripped);
        path = path.trim_end_matches('/').to_owned();
    }
    url.set_path(&path);
    Ok(url.as_str().trim_end_matches('/').to_owned())
}

/// True for addresses that are served over plain HTTP by convention.
fn looks_local(address: &str) -> bool {
    let host = address.split(['/', '?', '#']).next().unwrap_or("");
    let host = match host.strip_prefix('[') {
        Some(bracketed) => bracketed.split(']').next().unwrap_or(""),
        None => host.rsplit_once(':').map_or(host, |(name, port)| {
            if port.chars().all(|c| c.is_ascii_digit()) {
                name
            } else {
                host
            }
        }),
    };
    let host = host.to_ascii_lowercase();
    host == "localhost"
        || host.ends_with(".localhost")
        || host.ends_with(".local")
        || host.ends_with(".lan")
        || host.ends_with(".internal")
        || host.parse::<std::net::IpAddr>().is_ok_and(|ip| match ip {
            std::net::IpAddr::V4(ip) => {
                ip.is_loopback() || ip.is_private() || ip.is_link_local() || ip.is_unspecified()
            }
            std::net::IpAddr::V6(ip) => ip.is_loopback() || ip.is_unspecified(),
        })
        || (!host.is_empty() && !host.contains('.'))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env_of(pairs: &[(&str, &str)]) -> EnvLookup {
        let map: BTreeMap<String, String> = pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect();
        Arc::new(move |name: &str| map.get(name).cloned().filter(|value| !value.is_empty()))
    }

    fn registry(dir: &Path, env: &[(&str, &str)]) -> Registry {
        Registry::load(dir, env_of(env), "https://api.openai.com/v1".into())
    }

    fn input(name: &str, base_url: &str) -> ProviderInput {
        ProviderInput {
            name: name.into(),
            base_url: base_url.into(),
            enabled: true,
            ..ProviderInput::default()
        }
    }

    #[test]
    fn base_urls_are_normalised() {
        let openai = |url: &str| normalize_base_url(ProviderKind::OpenAiCompatible, url).unwrap();
        assert_eq!(
            openai("https://api.moonshot.ai/v1"),
            "https://api.moonshot.ai/v1"
        );
        assert_eq!(
            openai(" https://api.moonshot.ai/v1/ "),
            "https://api.moonshot.ai/v1"
        );
        assert_eq!(
            openai("https://API.Example.com/v1//"),
            "https://api.example.com/v1"
        );
        assert_eq!(
            openai("https://api.example.com/v1/chat/completions"),
            "https://api.example.com/v1"
        );
        assert_eq!(
            openai("https://api.example.com/v1/chat/completions/"),
            "https://api.example.com/v1"
        );
        assert_eq!(
            openai("https://api.example.com/v1/models?limit=3#x"),
            "https://api.example.com/v1"
        );
        assert_eq!(
            openai("https://api.deepseek.com"),
            "https://api.deepseek.com"
        );
        assert_eq!(
            openai("https://api.deepseek.com/"),
            "https://api.deepseek.com"
        );
        assert_eq!(
            openai("http://localhost:1234/v1"),
            "http://localhost:1234/v1"
        );
        assert_eq!(openai("localhost:1234/v1"), "http://localhost:1234/v1");
        assert_eq!(
            openai("192.168.1.20:8000/v1"),
            "http://192.168.1.20:8000/v1"
        );
        assert_eq!(openai("gpu-box:8000/v1"), "http://gpu-box:8000/v1");
        assert_eq!(
            openai("api.groq.com/openai/v1"),
            "https://api.groq.com/openai/v1"
        );
        assert_eq!(
            openai("https://openrouter.ai/api/v1/responses"),
            "https://openrouter.ai/api/v1"
        );

        let ollama = |url: &str| normalize_base_url(ProviderKind::Ollama, url).unwrap();
        assert_eq!(ollama("http://localhost:11434"), "http://localhost:11434");
        assert_eq!(ollama("http://localhost:11434/"), "http://localhost:11434");
        assert_eq!(ollama("localhost:11434"), "http://localhost:11434");
        assert_eq!(
            ollama("http://localhost:11434/api"),
            "http://localhost:11434"
        );
        assert_eq!(
            ollama("http://localhost:11434/v1"),
            "http://localhost:11434"
        );
        assert_eq!(
            ollama("http://localhost:11434/api/chat"),
            "http://localhost:11434"
        );
        assert_eq!(ollama("https://ollama.com"), "https://ollama.com");
        assert_eq!(
            ollama("https://proxy.example.com/ollama/"),
            "https://proxy.example.com/ollama"
        );

        for bad in [
            "",
            "   ",
            "ftp://example.com",
            "https://",
            "http://exa mple.com",
            "https://user:pw@example.com/v1",
        ] {
            let error = normalize_base_url(ProviderKind::OpenAiCompatible, bad).unwrap_err();
            assert_eq!(error.kind, ErrorKind::InvalidInput, "{bad}");
        }
    }

    #[test]
    fn ids_are_unique_slugs() {
        assert_eq!(slugify("OpenRouter"), "openrouter");
        assert_eq!(slugify("  Moonshot AI (China) "), "moonshot-ai-china");
        assert_eq!(slugify("日本語"), "provider");
        assert_eq!(slugify("A".repeat(100).as_str()).len(), 40);

        let dir = tempfile::tempdir().unwrap();
        let registry = registry(dir.path(), &[]);
        let first = registry
            .save(input("My Server", "http://localhost:8000/v1"))
            .unwrap();
        let second = registry
            .save(input("My Server", "http://localhost:8001/v1"))
            .unwrap();
        let third = registry
            .save(input("my server!", "http://localhost:8002/v1"))
            .unwrap();
        assert_eq!(
            (first.id.as_str(), second.id.as_str(), third.id.as_str()),
            ("my-server", "my-server-2", "my-server-3")
        );
        assert_eq!(registry.list().len(), 3);
    }

    #[test]
    fn providers_are_created_updated_and_deleted() {
        let dir = tempfile::tempdir().unwrap();
        let registry = registry(dir.path(), &[]);
        assert!(registry.list().is_empty());

        let mut new = input("Kimi", "https://api.moonshot.ai/v1/");
        new.api_key = Some("sk-secret".into());
        new.headers.insert("X-Title".into(), "Quark".into());
        new.default_model = Some(" kimi-k2 ".into());
        let created = registry.save(new).unwrap();
        assert_eq!(created.id, "kimi");
        assert_eq!(created.base_url, "https://api.moonshot.ai/v1");
        assert_eq!(
            created.auth,
            AuthState::ApiKey {
                source: "stored".into()
            }
        );
        assert_eq!(created.default_model.as_deref(), Some("kimi-k2"));
        assert!(created.enabled);

        // Updating without a key keeps the stored one.
        let mut update = input("Kimi (work)", "https://api.moonshot.cn/v1");
        update.id = Some("kimi".into());
        update.wire_api = WireApi::Responses;
        let updated = registry.save(update).unwrap();
        assert_eq!(updated.name, "Kimi (work)");
        assert_eq!(updated.wire_api, WireApi::Responses);
        assert_eq!(
            updated.auth,
            AuthState::ApiKey {
                source: "stored".into()
            }
        );
        assert!(updated.headers.is_empty());

        // An empty key removes it.
        let mut update = input("Kimi (work)", "https://api.moonshot.cn/v1");
        update.id = Some("kimi".into());
        update.api_key = Some(String::new());
        assert_eq!(registry.save(update).unwrap().auth, AuthState::None);

        // Everything survives a restart.
        let reloaded =
            super::Registry::load(dir.path(), env_of(&[]), "https://api.openai.com/v1".into());
        assert_eq!(reloaded.list(), registry.list());

        let mut missing = input("Ghost", "https://example.com/v1");
        missing.id = Some("ghost".into());
        assert_eq!(
            registry.save(missing).unwrap_err().kind,
            ErrorKind::NotFound
        );
        assert_eq!(
            registry.delete("ghost").unwrap_err().kind,
            ErrorKind::NotFound
        );
        assert!(registry.delete("kimi").unwrap().is_none());
        assert!(registry.list().is_empty());
        assert_eq!(
            registry.config("kimi").unwrap_err().kind,
            ErrorKind::NotFound
        );
    }

    #[test]
    fn invalid_input_is_rejected_with_a_reason() {
        let dir = tempfile::tempdir().unwrap();
        let registry = registry(dir.path(), &[]);
        assert!(
            registry
                .save(input("  ", "https://example.com/v1"))
                .unwrap_err()
                .message
                .contains("name")
        );
        assert!(registry.save(input("X", "")).is_err());

        let mut bad_key = input("X", "https://example.com/v1");
        bad_key.api_key = Some("sk-abc\ndef".into());
        assert!(
            registry
                .save(bad_key)
                .unwrap_err()
                .message
                .contains("API key")
        );

        let mut bad_header = input("X", "https://example.com/v1");
        bad_header.headers.insert("Bad Header".into(), "v".into());
        assert!(
            registry
                .save(bad_header)
                .unwrap_err()
                .message
                .contains("Bad Header")
        );

        let mut bad_env = input("X", "https://example.com/v1");
        bad_env.api_key_env = Some("NOT A NAME".into());
        assert!(
            registry
                .save(bad_env)
                .unwrap_err()
                .message
                .contains("environment variable")
        );
        assert!(
            registry.list().is_empty(),
            "nothing was stored by the failed attempts"
        );
    }

    #[test]
    fn secrets_stay_in_the_credentials_file() {
        let dir = tempfile::tempdir().unwrap();
        let registry = registry(dir.path(), &[]);
        let mut new = input("OpenRouter", "https://openrouter.ai/api/v1");
        new.api_key = Some("sk-or-very-secret".into());
        let config = registry.save(new).unwrap();

        // Not in what the API returns…
        let listed = serde_json::to_string(&registry.list()).unwrap();
        assert!(!listed.contains("very-secret"), "{listed}");
        assert!(
            !serde_json::to_string(&config)
                .unwrap()
                .contains("very-secret")
        );
        // …and not in providers.json, only in credentials.json.
        let providers = std::fs::read_to_string(dir.path().join("providers.json")).unwrap();
        assert!(!providers.contains("very-secret"));
        let credentials = std::fs::read_to_string(dir.path().join("credentials.json")).unwrap();
        assert!(credentials.contains("sk-or-very-secret"));

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(dir.path().join("credentials.json"))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600);
        }

        let stored = registry.get(&config.id).unwrap();
        assert_eq!(
            registry.api_key(&stored).as_deref(),
            Some("sk-or-very-secret")
        );

        // Deleting the provider deletes the key.
        registry.delete(&config.id).unwrap();
        let credentials = std::fs::read_to_string(dir.path().join("credentials.json")).unwrap();
        assert!(!credentials.contains("very-secret"));
    }

    #[test]
    fn oauth_credentials_are_redacted_in_debug_output() {
        let credential = OAuthCredential {
            access_token: "access-secret".into(),
            refresh_token: "refresh-secret".into(),
            expires_ms: 1,
            client_id: "client".into(),
            scopes: vec!["openid".into()],
            account: Some("someone".into()),
        };
        let debug = format!("{credential:?}");
        assert!(!debug.contains("secret"), "{debug}");
        assert!(debug.contains("client"));
    }

    #[test]
    fn keys_come_from_the_environment_when_none_is_stored() {
        let dir = tempfile::tempdir().unwrap();
        let registry = registry(
            dir.path(),
            &[("OPENROUTER_API_KEY", "sk-from-env"), ("EMPTY", "")],
        );

        // Created from a preset without a typed key: the preset's variable is adopted.
        let from_preset = registry
            .save(ProviderInput {
                name: String::new(),
                preset_id: Some("openrouter".into()),
                enabled: true,
                ..ProviderInput::default()
            })
            .unwrap();
        assert_eq!(from_preset.name, "OpenRouter");
        assert_eq!(from_preset.base_url, "https://openrouter.ai/api/v1");
        assert_eq!(
            from_preset.api_key_env.as_deref(),
            Some("OPENROUTER_API_KEY")
        );
        assert_eq!(
            from_preset.auth,
            AuthState::ApiKey {
                source: "env".into()
            }
        );
        assert!(
            !from_preset.models.is_empty(),
            "the preset's models are offered"
        );
        let stored = registry.get(&from_preset.id).unwrap();
        assert_eq!(registry.api_key(&stored).as_deref(), Some("sk-from-env"));

        // A preset whose variable is not set gets none.
        let unset = registry
            .save(ProviderInput {
                name: String::new(),
                preset_id: Some("deepseek".into()),
                enabled: true,
                ..ProviderInput::default()
            })
            .unwrap();
        assert_eq!(unset.api_key_env, None);
        assert_eq!(unset.auth, AuthState::None);

        // A typed key wins over the environment and no variable is adopted.
        let typed = registry
            .save(ProviderInput {
                name: "OpenRouter (personal)".into(),
                preset_id: Some("openrouter".into()),
                api_key: Some("sk-typed".into()),
                enabled: true,
                ..ProviderInput::default()
            })
            .unwrap();
        assert_eq!(typed.api_key_env, None);
        assert_eq!(
            typed.auth,
            AuthState::ApiKey {
                source: "stored".into()
            }
        );

        // A named variable that is empty or missing does not count as a key.
        let mut named = input("Custom", "https://example.com/v1");
        named.api_key_env = Some("EMPTY".into());
        let named = registry.save(named).unwrap();
        assert_eq!(named.auth, AuthState::None);
        assert_eq!(registry.api_key(&registry.get(&named.id).unwrap()), None);
    }

    #[test]
    fn model_lists_prefer_the_user_then_the_server_then_the_preset() {
        let dir = tempfile::tempdir().unwrap();
        let registry = registry(dir.path(), &[]);
        let config = registry
            .save(ProviderInput {
                name: String::new(),
                preset_id: Some("deepseek".into()),
                enabled: true,
                ..ProviderInput::default()
            })
            .unwrap();
        let preset_models = presets::find("deepseek").unwrap().models.clone();
        assert_eq!(config.models, preset_models);

        // The server's answer replaces the preset's list…
        let discovered = vec![ModelInfo {
            id: "deepseek-new".into(),
            name: "deepseek-new".into(),
            tools: true,
            ..ModelInfo::default()
        }];
        assert!(
            registry
                .set_discovered(&config.id, discovered.clone())
                .unwrap()
        );
        assert!(
            !registry
                .set_discovered(&config.id, discovered.clone())
                .unwrap(),
            "unchanged lists are not rewritten"
        );
        assert_eq!(registry.config(&config.id).unwrap().models, discovered);

        // …and sending the effective list back unchanged does not freeze it.
        let mut edit = ProviderInput {
            id: Some(config.id.clone()),
            name: "DeepSeek".into(),
            base_url: config.base_url.clone(),
            preset_id: Some("deepseek".into()),
            enabled: false,
            models: discovered.clone(),
            ..ProviderInput::default()
        };
        let edited = registry.save(edit.clone()).unwrap();
        assert!(!edited.enabled);
        assert!(registry.get(&config.id).unwrap().models.is_empty());

        // A list the user really changed is kept, cleaned, and enriched from
        // what is known about the ids.
        let known = preset_models[0].clone();
        edit.models = vec![
            ModelInfo {
                id: format!(" {} ", known.id),
                tools: true,
                ..ModelInfo::default()
            },
            ModelInfo {
                id: known.id.clone(),
                tools: true,
                ..ModelInfo::default()
            },
            ModelInfo {
                id: String::new(),
                ..ModelInfo::default()
            },
            ModelInfo {
                id: "my-finetune".into(),
                tools: true,
                ..ModelInfo::default()
            },
        ];
        let edited = registry.save(edit).unwrap();
        assert_eq!(edited.models.len(), 2);
        assert_eq!(edited.models[0], known);
        assert_eq!(edited.models[1].name, "my-finetune");
        let stored = registry.get(&config.id).unwrap();
        assert_eq!(stored.model(&known.id), known);
        assert!(stored.model("never-heard-of-it").tools);

        // Changing the base URL forgets what the old server listed.
        let moved = registry
            .save(ProviderInput {
                id: Some(config.id.clone()),
                name: "DeepSeek".into(),
                base_url: "https://other.example.com/v1".into(),
                enabled: true,
                ..ProviderInput::default()
            })
            .unwrap();
        assert!(moved.models.is_empty());
    }

    #[test]
    fn chatgpt_providers_have_their_own_rules() {
        let dir = tempfile::tempdir().unwrap();
        let registry = registry(dir.path(), &[]);
        let provider = registry.chatgpt_provider(None).unwrap();
        assert_eq!(provider.id, "chatgpt");
        assert_eq!(provider.kind, ProviderKind::ChatGpt);
        assert_eq!(provider.base_url, "https://api.openai.com/v1");
        assert_eq!(provider.wire_api, WireApi::Responses);
        let config = registry.config("chatgpt").unwrap();
        assert_eq!(config.auth, AuthState::SignedOut);
        assert!(
            !config.models.is_empty(),
            "the catalogue's list is offered before sign-in"
        );

        // Asking again reuses the entry that still waits for a sign-in.
        assert_eq!(registry.chatgpt_provider(None).unwrap().id, "chatgpt");
        assert_eq!(
            registry.chatgpt_provider(Some("chatgpt")).unwrap().id,
            "chatgpt"
        );
        assert_eq!(
            registry.chatgpt_provider(Some("nope")).unwrap_err().kind,
            ErrorKind::NotFound
        );

        let credential = OAuthCredential {
            access_token: "a".into(),
            refresh_token: "r".into(),
            expires_ms: 42,
            client_id: "client-1".into(),
            scopes: vec![],
            account: Some("someone".into()),
        };
        registry
            .set_oauth("chatgpt", Some(credential.clone()))
            .unwrap();
        assert_eq!(
            registry.config("chatgpt").unwrap().auth,
            AuthState::SignedIn {
                account: Some("someone".into()),
                expires_ms: Some(42)
            }
        );
        // Signed in: a further sign-in without an id makes a second entry.
        assert_eq!(registry.chatgpt_provider(None).unwrap().id, "chatgpt-2");

        // An expired sign-in keeps the client id but shows as signed out.
        let expired = OAuthCredential {
            access_token: String::new(),
            refresh_token: String::new(),
            ..credential
        };
        registry.set_oauth("chatgpt", Some(expired)).unwrap();
        assert_eq!(
            registry.config("chatgpt").unwrap().auth,
            AuthState::SignedOut
        );
        assert_eq!(registry.oauth("chatgpt").unwrap().client_id, "client-1");

        // The kind cannot be changed, and API keys are not stored for it.
        let mut convert = input("ChatGPT", "https://example.com/v1");
        convert.id = Some("chatgpt".into());
        assert!(registry.save(convert).is_err());
        let other = registry
            .save(input("Plain", "https://example.com/v1"))
            .unwrap();
        assert!(registry.chatgpt_provider(Some(&other.id)).is_err());

        let removed = registry.delete("chatgpt").unwrap();
        assert_eq!(removed.unwrap().client_id, "client-1");
        assert!(registry.oauth("chatgpt").is_none());
    }

    #[test]
    fn the_installation_id_is_created_once() {
        let dir = tempfile::tempdir().unwrap();
        let registry = registry(dir.path(), &[]);
        let id = registry.chatgpt_host_id().unwrap();
        assert!(id.starts_with("urn:uuid:") && id.len() == 45, "{id}");
        assert_eq!(registry.chatgpt_host_id().unwrap(), id);
        let reloaded = super::Registry::load(dir.path(), env_of(&[]), String::new());
        assert_eq!(reloaded.chatgpt_host_id().unwrap(), id);
    }

    #[test]
    fn a_damaged_file_is_set_aside_instead_of_overwritten() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("providers.json"), b"{ damaged").unwrap();
        let registry = registry(dir.path(), &[]);
        assert!(registry.list().is_empty());
        let kept: Vec<String> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|name| name.contains("damaged"))
            .collect();
        assert_eq!(kept.len(), 1, "{kept:?}");
        registry.save(input("X", "https://example.com/v1")).unwrap();
        assert_eq!(registry.list().len(), 1);
    }
}
