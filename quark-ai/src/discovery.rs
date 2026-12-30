// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! Asking a provider which models it has.

use std::{collections::HashMap, time::Duration};

use futures::StreamExt;
use quark_protocol::ai::{ModelInfo, ProviderKind};
use serde_json::{Value, json};

use crate::{
    error::{Failure, FailureKind},
    net::{self, HttpClients},
    presets,
    providers::StoredProvider,
    wire::{
        self, Endpoint,
        ollama::{self, failure_from_ollama},
    },
};

const LIST_TIMEOUT: Duration = Duration::from_secs(20);
/// The most Ollama models whose details are asked for in one go.
const MAX_SHOWN: usize = 80;

/// How many models are asked about at the same time.
const SHOWN_AT_ONCE: usize = 8;

/// What an Ollama server says of one of its models.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Shown {
    /// `completion`, `tools`, `vision`, `thinking` … Empty when an old
    /// server says nothing of the kind.
    capabilities: Vec<String>,
    context_window: Option<u32>,
    /// The levels its thinking can be set to; `None` when it does not say.
    efforts: Option<Vec<String>>,
    never_thinks: bool,
}

impl Shown {
    fn of(answer: &Value) -> Self {
        let thinking = answer.get("thinking").unwrap_or(&Value::Null);
        Self {
            capabilities: answer
                .get("capabilities")
                .and_then(Value::as_array)
                .map(|names| {
                    names
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::to_owned)
                        .collect()
                })
                .unwrap_or_default(),
            context_window: answer
                .get("model_info")
                .and_then(Value::as_object)
                .and_then(|info| {
                    info.iter()
                        .find(|(key, _)| key.ends_with(".context_length"))
                })
                .and_then(|(_, value)| value.as_u64())
                .and_then(|tokens| u32::try_from(tokens).ok()),
            efforts: ollama::efforts_of(thinking),
            never_thinks: ollama::never_thinks(thinking),
        }
    }

    /// Fill in what the server says. It knows its own models better than a
    /// catalogue does.
    fn describe(&self, model: &mut ModelInfo) {
        if !self.capabilities.is_empty() {
            let can = |what: &str| self.capabilities.iter().any(|name| name == what);
            model.tools = can("tools");
            model.vision = can("vision");
            model.reasoning = can("thinking");
        }
        if self.context_window.is_some() {
            model.context_window = self.context_window;
        }
        if let Some(efforts) = &self.efforts {
            model.efforts.clone_from(efforts);
            model.reasoning |= !efforts.is_empty();
        }
        model.reasoning &= !self.never_thinks;
        if !model.reasoning {
            model.efforts.clear();
        }
    }
}

/// Whether `provider` is an Ollama server, going by its settings: one that
/// is spoken to natively, or Ollama's own service, whose preset uses the
/// OpenAI-compatible API.
pub(crate) fn is_ollama(provider: &StoredProvider) -> bool {
    match provider.kind {
        ProviderKind::Ollama => true,
        ProviderKind::OpenAiCompatible => url::Url::parse(&provider.base_url)
            .is_ok_and(|url| matches!(url.host_str(), Some("ollama.com" | "www.ollama.com"))),
        ProviderKind::ChatGpt | ProviderKind::Agent => false,
    }
}

/// Ask an Ollama server about each of `models` and fill in what it says. A
/// model it says nothing about stays as it is.
async fn ask_ollama(
    endpoint: &Endpoint,
    http: &HttpClients,
    models: &mut [ModelInfo],
) -> Result<(), Failure> {
    let url = ollama::native_url(&endpoint.base_url, "/api/show");
    let headers = endpoint.header_map(&[])?;
    let ids: Vec<String> = models
        .iter()
        .take(MAX_SHOWN)
        .map(|model| model.id.clone())
        .collect();
    let answers = ids.into_iter().map(|id| {
        let request = http
            .for_url(&url)
            .post(&url)
            .headers(headers.clone())
            .json(&json!({ "model": id }));
        async move {
            let response = request.send().await.ok()?;
            if !response.status().is_success() {
                return None;
            }
            let answer: Value = response.json().await.ok()?;
            Some((id, Shown::of(&answer)))
        }
    });
    let shown: HashMap<String, Shown> = futures::stream::iter(answers)
        .buffer_unordered(SHOWN_AT_ONCE)
        .filter_map(|answer| async move { answer })
        .collect()
        .await;
    for model in models {
        if let Some(shown) = shown.get(&model.id) {
            shown.describe(model);
        }
    }
    Ok(())
}

/// The models `provider` offers right now.
pub(crate) async fn list_models(
    endpoint: &Endpoint,
    http: &HttpClients,
    provider: &StoredProvider,
) -> Result<Vec<ModelInfo>, Failure> {
    let listing = async {
        match provider.kind {
            ProviderKind::Ollama => ollama_models(endpoint, http).await,
            ProviderKind::ChatGpt => chatgpt_models(endpoint, http).await,
            ProviderKind::OpenAiCompatible => openai_models(endpoint, http, provider).await,
            // An agent lists its models when a session is opened with it.
            ProviderKind::Agent => Ok(provider.effective_models()),
        }
    };
    match tokio::time::timeout(LIST_TIMEOUT, listing).await {
        Ok(result) => result,
        Err(_) => Err(Failure::new(FailureKind::Timeout, "")),
    }
}

async fn get_json(endpoint: &Endpoint, http: &HttpClients, url: &str) -> Result<Value, Failure> {
    let response = http
        .for_url(url)
        .get(url)
        .headers(endpoint.header_map(&[])?)
        .send()
        .await
        .map_err(|error| net::failure_from_reqwest(&error))?;
    if !response.status().is_success() {
        let failure = net::read_failure(response).await;
        return Err(Failure::from_http(
            failure.status,
            failure.retry_after,
            &failure.body,
        ));
    }
    response
        .json()
        .await
        .map_err(|_| Failure::protocol("The server's list of models could not be read."))
}

/// `GET {base}/models`, merged with what the preset knows about each id.
async fn openai_models(
    endpoint: &Endpoint,
    http: &HttpClients,
    provider: &StoredProvider,
) -> Result<Vec<ModelInfo>, Failure> {
    let url = format!("{}/models", endpoint.base_url.trim_end_matches('/'));
    let preset_models = provider
        .preset()
        .map(|preset| preset.models.clone())
        .unwrap_or_default();
    let body = match get_json(endpoint, http, &url).await {
        Ok(body) => body,
        // Some compatible servers have no model list; the preset's will do.
        Err(failure)
            if matches!(failure.status, Some(404 | 405 | 501)) && !preset_models.is_empty() =>
        {
            return Ok(preset_models);
        }
        Err(failure) => return Err(failure),
    };
    let entries = body
        .get("data")
        .or_else(|| body.get("models"))
        .and_then(Value::as_array)
        .or_else(|| body.as_array())
        .cloned()
        .unwrap_or_default();
    let mut models = Vec::with_capacity(entries.len());
    for entry in &entries {
        let Some(id) = wire::string(entry, "id").or_else(|| wire::string(entry, "name")) else {
            continue;
        };
        // Embedding, speech and image models are of no use in a chat.
        let lower = id.to_ascii_lowercase();
        if ["embed", "whisper", "tts", "dall-e", "moderation", "rerank"]
            .iter()
            .any(|other| lower.contains(other))
        {
            continue;
        }
        let mut model = preset_models
            .iter()
            .find(|known| known.id == id)
            .cloned()
            .unwrap_or_else(|| ModelInfo {
                id: id.to_owned(),
                name: wire::string(entry, "name").unwrap_or(id).to_owned(),
                tools: true,
                ..ModelInfo::default()
            });
        // What generous servers (OpenRouter, LM Studio) say about a model.
        let context = [
            "context_length",
            "context_window",
            "max_context_length",
            "loaded_context_length",
        ]
        .iter()
        .find_map(|key| wire::number(entry, key))
        .and_then(|tokens| u32::try_from(tokens).ok());
        if model.context_window.is_none() {
            model.context_window = context;
        }
        if let Some(parameters) = entry.get("supported_parameters").and_then(Value::as_array) {
            let has = |name: &str| {
                parameters
                    .iter()
                    .any(|parameter| parameter.as_str() == Some(name))
            };
            model.tools = has("tools");
            model.reasoning |= has("reasoning") || has("include_reasoning");
        }
        if let Some(inputs) = entry
            .get("architecture")
            .and_then(|architecture| architecture.get("input_modalities"))
            .and_then(Value::as_array)
        {
            model.vision |= inputs.iter().any(|input| input.as_str() == Some("image"));
        }
        presets::normalize(&mut model);
        if !models.iter().any(|known: &ModelInfo| known.id == model.id) {
            models.push(model);
        }
    }
    // An Ollama server behind its OpenAI-compatible address says who owns a
    // model in its own way: `library` on a computer, `ollama` in the cloud.
    // What its models can do it only tells through its native API.
    let ollama = is_ollama(provider)
        || entries
            .iter()
            .any(|entry| wire::string(entry, "owned_by") == Some("library"));
    if ollama {
        ask_ollama(endpoint, http, &mut models).await?;
    }
    Ok(models)
}

/// Ollama's tags, with what its show endpoint says of each: capabilities,
/// context length and the levels of its thinking.
async fn ollama_models(endpoint: &Endpoint, http: &HttpClients) -> Result<Vec<ModelInfo>, Failure> {
    let client = endpoint.ollama_client(http)?;
    let mut local = client
        .list_local_models()
        .await
        .map_err(failure_from_ollama)?;
    local.sort_by(|a, b| {
        b.modified_at
            .cmp(&a.modified_at)
            .then_with(|| a.name.cmp(&b.name))
    });
    let mut models: Vec<ModelInfo> = local
        .into_iter()
        .map(|entry| ModelInfo {
            id: entry.name.clone(),
            name: entry.name,
            tools: true,
            ..ModelInfo::default()
        })
        .collect();
    ask_ollama(endpoint, http, &mut models).await?;
    Ok(models)
}

/// The models a ChatGPT plan may use, as the API lists them for its tokens.
async fn chatgpt_models(
    endpoint: &Endpoint,
    http: &HttpClients,
) -> Result<Vec<ModelInfo>, Failure> {
    let url = format!("{}/models", endpoint.base_url.trim_end_matches('/'));
    let body = get_json(endpoint, http, &url).await?;
    let entries = body
        .get("models")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut models = Vec::new();
    for entry in &entries {
        let listed = wire::string(entry, "visibility") == Some("list")
            && entry.get("supported_in_api").and_then(Value::as_bool) == Some(true);
        let Some(id) = wire::string(entry, "slug").filter(|_| listed) else {
            continue;
        };
        let mut model = presets::chatgpt_catalogue(id)
            .cloned()
            .unwrap_or_else(|| ModelInfo {
                id: id.to_owned(),
                name: id.to_owned(),
                tools: true,
                ..ModelInfo::default()
            });
        if let Some(name) = wire::string(entry, "display_name")
            && (model.name.is_empty() || model.name == model.id)
        {
            model.name = name.to_owned();
        }
        if let Some(window) =
            wire::number(entry, "context_window").and_then(|tokens| u32::try_from(tokens).ok())
        {
            model.context_window = Some(window);
        }
        if let Some(inputs) = entry.get("input_modalities").and_then(Value::as_array) {
            model.vision = inputs.iter().any(|input| input.as_str() == Some("image"));
        }
        let efforts: Vec<String> = entry
            .get("supported_reasoning_levels")
            .and_then(Value::as_array)
            .map(|levels| {
                levels
                    .iter()
                    .filter_map(|level| wire::string(level, "effort").map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default();
        if !efforts.is_empty() {
            model.reasoning = true;
            model.efforts = efforts;
        }
        presets::cap_chatgpt_context(&mut model);
        models.push(model);
    }
    if models.is_empty() {
        return Err(Failure::new(
            FailureKind::Other,
            "No ChatGPT models are available for this account.",
        ));
    }
    Ok(models)
}
