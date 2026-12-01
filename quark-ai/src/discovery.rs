// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! Asking a provider which models it has.

use std::{collections::HashMap, time::Duration};

use parking_lot::Mutex;
use quark_protocol::ai::{ModelInfo, ProviderKind};
use serde_json::Value;

use crate::{
    error::{Failure, FailureKind},
    net::{self, HttpClients},
    presets,
    providers::StoredProvider,
    wire::{self, Endpoint, ollama::failure_from_ollama},
};

const LIST_TIMEOUT: Duration = Duration::from_secs(20);
/// The most Ollama models whose details are asked for in one go.
const MAX_SHOWN: usize = 80;

/// What Ollama's show endpoint said about a model, by model name. A model
/// that is pulled again under the same name is rare enough to live with.
pub(crate) type OllamaCache = Mutex<HashMap<String, ModelInfo>>;

/// The models `provider` offers right now.
pub(crate) async fn list_models(
    endpoint: &Endpoint,
    http: &HttpClients,
    provider: &StoredProvider,
    cache: &OllamaCache,
) -> Result<Vec<ModelInfo>, Failure> {
    let listing = async {
        match provider.kind {
            ProviderKind::Ollama => ollama_models(endpoint, http, cache).await,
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
    Ok(models)
}

/// Ollama's tags, with capabilities and context length from its show
/// endpoint.
async fn ollama_models(
    endpoint: &Endpoint,
    http: &HttpClients,
    cache: &OllamaCache,
) -> Result<Vec<ModelInfo>, Failure> {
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
    let mut models = Vec::with_capacity(local.len());
    for (position, entry) in local.into_iter().enumerate() {
        if let Some(known) = cache.lock().get(&entry.name).cloned() {
            models.push(known);
            continue;
        }
        let mut model = ModelInfo {
            id: entry.name.clone(),
            name: entry.name.clone(),
            tools: true,
            ..ModelInfo::default()
        };
        if position < MAX_SHOWN
            && let Ok(shown) = client.show_model_info(entry.name.clone()).await
        {
            let can = |what: &str| {
                shown
                    .capabilities
                    .iter()
                    .any(|capability| capability == what)
            };
            if !shown.capabilities.is_empty() {
                model.tools = can("tools");
                model.vision = can("vision");
                model.reasoning = can("thinking");
            }
            model.context_window = shown
                .model_info
                .iter()
                .find(|(key, _)| key.ends_with(".context_length"))
                .and_then(|(_, value)| value.as_u64())
                .and_then(|tokens| u32::try_from(tokens).ok());
            cache.lock().insert(entry.name.clone(), model.clone());
        }
        models.push(model);
    }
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
