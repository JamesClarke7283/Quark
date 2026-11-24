// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 James David Clarke <james@jamesdavidclarke.com>

//! Regenerates the AI provider presets from opencode's model catalogue.
//!
//! opencode (MIT licence) embeds a snapshot of the models.dev catalogue:
//! several hundred providers with their models, limits and capabilities. Quark
//! offers the ones that speak the OpenAI chat-completions protocol with a plain
//! API key as ready-made entries of its "Add provider" list.
//!
//! `cargo xtask import-presets <path>` reads that snapshot (`<path>` is an
//! opencode checkout or the snapshot file itself) and writes
//!
//! * `quark-ai/presets/providers.json` — an array of
//!   `quark_protocol::ai::ProviderPreset`, and
//! * `quark-ai/presets/chatgpt-models.json` — an array of
//!   `quark_protocol::ai::ModelInfo`: the models "Sign in with ChatGPT" can
//!   use, which the catalogue lists under a hidden provider.
//!
//! Both files are embedded in `quark-ai`. The output is deterministic: the
//! same snapshot always produces the same bytes, providers and models are
//! sorted, and every model sits on one line so that a refreshed catalogue
//! yields a small, readable diff. Fields are omitted when they hold the value
//! the protocol types default to.

use std::{
    collections::BTreeMap,
    fmt::Write as _,
    fs,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail, ensure};
use serde_json::Value;

/// Where the snapshot lives inside an opencode checkout.
const SNAPSHOT_IN_CHECKOUT: &str = "packages/core/src/models-dev/snapshot.txt";
const PROVIDERS_OUTPUT: &str = "quark-ai/presets/providers.json";
const CHATGPT_OUTPUT: &str = "quark-ai/presets/chatgpt-models.json";

/// The wire API a preset must offer.
const CHAT_COMPLETIONS: &str = "chat-completions";
/// The catalogue's hidden list of models available through ChatGPT sign-in.
const CHATGPT_PROVIDER: &str = "openai-chatgpt";
/// At most this many models are kept per provider, newest first.
const MAX_MODELS: usize = 40;

/// Providers that cannot work with a base URL and an API key alone, although
/// the catalogue gives them a usable-looking URL: they need OAuth, cloud SDK
/// credentials or per-account endpoints. Providers whose URL contains a
/// placeholder are recognised without being listed. opencode's own gateways
/// are left out as well; they are that product's service.
const SKIPPED: &[&str] = &[
    "amazon-bedrock",
    "azure",
    "cloudflare-ai-gateway",
    "cloudflare-workers-ai",
    "databricks",
    "github-copilot",
    "gitlab",
    "google-vertex",
    "opencode",
    "opencode-go",
    "sap-ai-core",
    "snowflake-cortex",
];

/// The well-known providers, in the order they lead the "Add provider" list.
/// Everything else follows alphabetically.
const RANKED: &[&str] = &[
    "openai",
    "ollama",
    "lmstudio",
    "openrouter",
    "moonshotai",
    "moonshotai-cn",
    "kimi-code-plan-global",
    "kimi-code-plan-cn",
    "deepseek",
    "google",
    "anthropic",
    "xai",
    "mistral",
    "groq",
    "cerebras",
    "zai",
    "zai-coding-plan",
    "zhipuai",
    "zhipuai-coding-plan",
    "togetherai",
    "fireworks-ai",
];

/// Display names that read better than the catalogue's.
const RENAMED: &[(&str, &str)] = &[("lmstudio", "LM Studio (local)")];

/// Reasoning efforts from weakest to strongest. Values outside this list are
/// not efforts a request can name and are dropped.
const EFFORT_ORDER: &[&str] = &["none", "minimal", "low", "medium", "high", "xhigh", "max"];

/// How a preset's server is spoken to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    OpenAiCompatible,
    Ollama,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Preset {
    id: String,
    name: String,
    kind: Kind,
    base_url: String,
    env: Vec<String>,
    doc: Option<String>,
    local: bool,
    rank: Option<u32>,
    models: Vec<Model>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Model {
    id: String,
    name: String,
    context_window: Option<u32>,
    max_output: Option<u32>,
    tools: bool,
    reasoning: bool,
    vision: bool,
    efforts: Vec<String>,
    release_date: String,
}

pub fn import(root: &Path, source: &Path) -> Result<()> {
    let snapshot = locate(source)?;
    let text = fs::read_to_string(&snapshot)
        .with_context(|| format!("Could not read {}", snapshot.display()))?;
    let catalogue: Value = serde_json::from_str(&text)
        .with_context(|| format!("{} is not valid JSON", snapshot.display()))?;

    let presets = build_presets(&catalogue)?;
    ensure!(
        presets.iter().any(|preset| preset.id == "openai"),
        "The catalogue has no usable `openai` provider; refusing to overwrite the presets"
    );
    let chatgpt = chatgpt_models(&catalogue);

    let providers_json = render_presets(&presets);
    write(root, PROVIDERS_OUTPUT, &providers_json)?;
    let chatgpt_json = render_model_list(&chatgpt);
    write(root, CHATGPT_OUTPUT, &chatgpt_json)?;

    let models: usize = presets.iter().map(|preset| preset.models.len()).sum();
    println!(
        "{PROVIDERS_OUTPUT}: {} providers, {models} models, {} KiB",
        presets.len(),
        providers_json.len() / 1024
    );
    println!("{CHATGPT_OUTPUT}: {} models", chatgpt.len());
    Ok(())
}

/// Accept an opencode checkout or the snapshot file itself.
fn locate(source: &Path) -> Result<PathBuf> {
    if source.is_dir() {
        let snapshot = source.join(SNAPSHOT_IN_CHECKOUT);
        ensure!(
            snapshot.is_file(),
            "{} is not an opencode checkout: {SNAPSHOT_IN_CHECKOUT} is missing",
            source.display()
        );
        return Ok(snapshot);
    }
    ensure!(source.is_file(), "{} does not exist", source.display());
    Ok(source.to_path_buf())
}

fn write(root: &Path, relative: &str, content: &str) -> Result<()> {
    let path = root.join(relative);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("Could not create {}", parent.display()))?;
    }
    fs::write(&path, content).with_context(|| format!("Could not write {relative}"))
}

/// Every preset, in the order of the "Add provider" list.
fn build_presets(catalogue: &Value) -> Result<Vec<Preset>> {
    let Some(providers) = catalogue.as_object() else {
        bail!("The catalogue is not a JSON object keyed by provider id");
    };
    let mut presets: Vec<Preset> = providers
        .iter()
        .filter_map(|(id, provider)| preset_from(id, provider))
        .collect();
    presets.retain(|preset| preset.id != "ollama");
    presets.push(ollama_preset());
    for preset in &mut presets {
        preset.rank = RANKED
            .iter()
            .position(|id| *id == preset.id)
            .and_then(|position| u32::try_from(position + 1).ok());
    }
    presets.sort_by(|a, b| {
        let key = |preset: &Preset| {
            (
                preset.rank.unwrap_or(u32::MAX),
                preset.name.to_lowercase(),
                preset.id.clone(),
            )
        };
        key(a).cmp(&key(b))
    });
    Ok(presets)
}

/// Ollama's native API is not in the catalogue (which only knows its
/// OpenAI-compatible cloud endpoint), so the local server is added by hand.
/// Its models are discovered from the running server.
fn ollama_preset() -> Preset {
    Preset {
        id: "ollama".into(),
        name: "Ollama (local)".into(),
        kind: Kind::Ollama,
        base_url: "http://localhost:11434".into(),
        env: Vec::new(),
        doc: Some("https://docs.ollama.com".into()),
        local: true,
        rank: None,
        models: Vec::new(),
    }
}

/// The preset for one catalogue provider, or `None` when Quark cannot offer it.
fn preset_from(id: &str, provider: &Value) -> Option<Preset> {
    if SKIPPED.contains(&id) || id == CHATGPT_PROVIDER {
        return None;
    }
    let models = provider.get("models")?.as_object()?;
    // The provider's base URL is the one most of its chat models are served
    // from; ties go to the alphabetically first for a stable result.
    let mut urls: BTreeMap<&str, usize> = BTreeMap::new();
    for model in models.values().filter(|model| is_chat(model)) {
        if let Some(url) = chat_completions_url(model) {
            *urls.entry(url).or_default() += 1;
        }
    }
    let base_url = urls
        .iter()
        .max_by(|a, b| a.1.cmp(b.1).then_with(|| b.0.cmp(a.0)))
        .map(|(url, _)| (*url).to_owned())?;
    if !is_plain_url(&base_url) {
        return None;
    }
    let local = is_loopback(&base_url);

    let mut kept: Vec<Model> = models
        .iter()
        .filter(|(_, model)| is_chat(model) && !is_deprecated(model))
        .filter(|(_, model)| chat_completions_url(model) == Some(base_url.as_str()))
        .filter_map(|(key, model)| model_from(key, model))
        .collect();
    sort_newest_first(&mut kept);
    kept.truncate(MAX_MODELS);
    if kept.is_empty() {
        // Everything the catalogue lists for this provider is deprecated.
        return None;
    }
    if local {
        // A local server offers whatever the user has downloaded; the
        // catalogue's examples would only mislead.
        kept.clear();
    }

    let name = RENAMED
        .iter()
        .find(|(renamed, _)| *renamed == id)
        .map(|(_, name)| (*name).to_owned())
        .or_else(|| text(provider, "name"))
        .unwrap_or_else(|| id.to_owned());
    let env = provider
        .get("env")
        .and_then(Value::as_array)
        .map(|names| {
            names
                .iter()
                .filter_map(Value::as_str)
                .filter(|name| !name.is_empty())
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    Some(Preset {
        id: id.to_owned(),
        name,
        kind: Kind::OpenAiCompatible,
        base_url,
        env,
        doc: text(provider, "doc").filter(|doc| doc.starts_with("http")),
        local,
        rank: None,
        models: kept,
    })
}

/// The models of the catalogue's hidden "Sign in with ChatGPT" list.
fn chatgpt_models(catalogue: &Value) -> Vec<Model> {
    let mut models: Vec<Model> = catalogue
        .get(CHATGPT_PROVIDER)
        .and_then(|provider| provider.get("models"))
        .and_then(Value::as_object)
        .map(|models| {
            models
                .iter()
                .filter(|(_, model)| is_chat(model) && !is_deprecated(model))
                .filter_map(|(key, model)| model_from(key, model))
                .collect()
        })
        .unwrap_or_default();
    sort_newest_first(&mut models);
    models
}

fn sort_newest_first(models: &mut [Model]) {
    models.sort_by(|a, b| {
        b.release_date
            .cmp(&a.release_date)
            .then_with(|| a.id.cmp(&b.id))
    });
}

fn model_from(key: &str, model: &Value) -> Option<Model> {
    let id = text(model, "id").unwrap_or_else(|| key.to_owned());
    if id.is_empty() {
        return None;
    }
    let limit = |field: &str| {
        model
            .get("limit")
            .and_then(|limit| limit.get(field))
            .and_then(Value::as_u64)
            .filter(|tokens| *tokens > 0)
            .map(|tokens| u32::try_from(tokens).unwrap_or(u32::MAX))
    };
    let capabilities = model.get("capabilities");
    let reasoning = capabilities.and_then(|c| c.get("reasoning"));
    let supported = |value: Option<&Value>| {
        value
            .and_then(|v| v.get("supported"))
            .and_then(Value::as_bool)
            .unwrap_or(false)
    };
    let listed: Vec<&str> = reasoning
        .and_then(|r| r.get("effort"))
        .and_then(Value::as_array)
        .map(|efforts| efforts.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    let efforts = EFFORT_ORDER
        .iter()
        .filter(|effort| supported(reasoning) && listed.contains(effort))
        .map(|effort| (*effort).to_owned())
        .collect();
    let vision = model
        .get("modalities")
        .and_then(|m| m.get("input"))
        .and_then(Value::as_array)
        .is_some_and(|inputs| {
            inputs
                .iter()
                .filter_map(Value::as_str)
                .any(|input| input == "image" || input.starts_with("image/"))
        });
    Some(Model {
        name: text(model, "name")
            .filter(|name| !name.is_empty())
            .unwrap_or_else(|| id.clone()),
        id,
        context_window: limit("context"),
        max_output: limit("output"),
        tools: supported(capabilities.and_then(|c| c.get("tools"))),
        reasoning: supported(reasoning),
        vision,
        efforts,
        release_date: text(model, "release_date").unwrap_or_default(),
    })
}

fn text(value: &Value, field: &str) -> Option<String> {
    value
        .get(field)
        .and_then(Value::as_str)
        .map(|text| text.trim().to_owned())
}

fn is_chat(model: &Value) -> bool {
    model.get("type").and_then(Value::as_str) == Some("chat")
}

fn is_deprecated(model: &Value) -> bool {
    model.get("status").and_then(Value::as_str) == Some("deprecated")
}

fn chat_completions_url(model: &Value) -> Option<&str> {
    model
        .get("api")?
        .get(CHAT_COMPLETIONS)?
        .get("base_url")?
        .as_str()
        .map(|url| url.trim().trim_end_matches('/'))
        .filter(|url| !url.is_empty())
}

/// True for a complete http(s) URL without template placeholders such as
/// `${ACCOUNT_ID}` or `{region}`.
fn is_plain_url(url: &str) -> bool {
    (url.starts_with("https://") || url.starts_with("http://"))
        && !url.contains(['$', '{', '}', '<', '>', ' '])
}

/// True when the URL's host is this machine.
fn is_loopback(url: &str) -> bool {
    let Some(rest) = url.split_once("://").map(|(_, rest)| rest) else {
        return false;
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let host = match authority.strip_prefix('[') {
        Some(bracketed) => bracketed.split(']').next().unwrap_or(""),
        None => authority
            .rsplit_once(':')
            .map_or(authority, |(host, _)| host),
    };
    let host = host.to_ascii_lowercase();
    host == "localhost"
        || host == "::1"
        || host == "0.0.0.0"
        || host.strip_prefix("127.").is_some_and(|rest| {
            let parts: Vec<&str> = rest.split('.').collect();
            parts.len() == 3 && parts.iter().all(|part| part.parse::<u8>().is_ok())
        })
}

/// A JSON string literal.
fn quoted(text: &str) -> String {
    // Serialising a string cannot fail.
    serde_json::to_string(text).unwrap_or_else(|_| "\"\"".into())
}

fn quoted_list(items: &[String]) -> String {
    let items: Vec<String> = items.iter().map(|item| quoted(item)).collect();
    format!("[{}]", items.join(","))
}

/// One model as a single-line JSON object.
fn render_model(model: &Model) -> String {
    let mut fields = vec![format!("\"id\":{}", quoted(&model.id))];
    if model.name != model.id {
        fields.push(format!("\"name\":{}", quoted(&model.name)));
    }
    if let Some(context) = model.context_window {
        fields.push(format!("\"context_window\":{context}"));
    }
    if let Some(output) = model.max_output {
        fields.push(format!("\"max_output\":{output}"));
    }
    // `tools` defaults to true in the protocol type, the other flags to false.
    if !model.tools {
        fields.push("\"tools\":false".into());
    }
    if model.reasoning {
        fields.push("\"reasoning\":true".into());
    }
    if model.vision {
        fields.push("\"vision\":true".into());
    }
    if !model.efforts.is_empty() {
        fields.push(format!("\"efforts\":{}", quoted_list(&model.efforts)));
    }
    format!("{{{}}}", fields.join(","))
}

fn render_model_list(models: &[Model]) -> String {
    if models.is_empty() {
        return "[]\n".into();
    }
    let lines: Vec<String> = models
        .iter()
        .map(|model| format!("  {}", render_model(model)))
        .collect();
    format!("[\n{}\n]\n", lines.join(",\n"))
}

fn render_presets(presets: &[Preset]) -> String {
    let mut out = String::from("[\n");
    for (index, preset) in presets.iter().enumerate() {
        out.push_str("  {\n");
        let mut lines = vec![
            format!("\"id\": {}", quoted(&preset.id)),
            format!("\"name\": {}", quoted(&preset.name)),
        ];
        if preset.kind == Kind::Ollama {
            lines.push("\"kind\": \"ollama\"".into());
        }
        lines.push(format!("\"base_url\": {}", quoted(&preset.base_url)));
        if !preset.env.is_empty() {
            lines.push(format!("\"env\": {}", quoted_list(&preset.env)));
        }
        if let Some(doc) = &preset.doc {
            lines.push(format!("\"doc\": {}", quoted(doc)));
        }
        if preset.local {
            lines.push("\"local\": true".into());
        }
        if let Some(rank) = preset.rank {
            lines.push(format!("\"rank\": {rank}"));
        }
        if !preset.models.is_empty() {
            let models: Vec<String> = preset
                .models
                .iter()
                .map(|model| format!("      {}", render_model(model)))
                .collect();
            lines.push(format!("\"models\": [\n{}\n    ]", models.join(",\n")));
        }
        let _ = write!(out, "    {}", lines.join(",\n    "));
        out.push_str(if index + 1 == presets.len() {
            "\n  }\n"
        } else {
            "\n  },\n"
        });
    }
    out.push_str("]\n");
    out
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn chat_model(id: &str, date: &str, url: &str) -> Value {
        json!({
            "id": id,
            "type": "chat",
            "name": format!("Model {id}"),
            "release_date": date,
            "modalities": { "input": ["text"], "output": ["text"] },
            "capabilities": { "tools": { "supported": true }, "reasoning": { "supported": false } },
            "limit": { "context": 128000, "output": 8192 },
            "api": { "chat-completions": { "base_url": url } },
        })
    }

    fn provider(id: &str, name: &str, models: Vec<Value>) -> Value {
        let models: serde_json::Map<String, Value> = models
            .into_iter()
            .map(|model| (model["id"].as_str().unwrap().to_owned(), model))
            .collect();
        json!({
            "id": id,
            "name": name,
            "doc": format!("https://example.com/{id}"),
            "env": [format!("{}_API_KEY", id.to_uppercase().replace('-', "_"))],
            "models": models,
        })
    }

    fn synthetic() -> Value {
        let mut vision = chat_model("see-1", "2026-03-01", "https://api.acme.test/v1");
        vision["modalities"]["input"] = json!(["text", "image/png"]);
        vision["capabilities"]["reasoning"] =
            json!({ "supported": true, "effort": ["high", "default", "low", "medium"] });
        vision["capabilities"]["tools"] = json!({ "supported": false });
        let mut image = chat_model("paint-1", "2026-05-01", "https://api.acme.test/v1");
        image["type"] = json!("image");
        let mut old = chat_model("old-1", "2020-01-01", "https://api.acme.test/v1");
        old["status"] = json!("deprecated");
        let mut elsewhere = chat_model("elsewhere-1", "2026-06-01", "https://other.acme.test/v1");
        elsewhere["name"] = json!("Served elsewhere");
        let mut responses_only = chat_model("resp-1", "2026-07-01", "https://api.acme.test/v1");
        responses_only["api"] = json!({ "responses": { "base_url": "https://api.acme.test/v1" } });
        let mut unlimited = chat_model("plain", "2025-01-01", "https://api.acme.test/v1/");
        unlimited["limit"] = json!({ "context": 0 });
        unlimited["name"] = json!("plain");

        json!({
            "acme": provider("acme", "Acme AI", vec![
                chat_model("a-2", "2026-02-01", "https://api.acme.test/v1"),
                chat_model("a-1", "2026-02-01", "https://api.acme.test/v1"),
                vision, image, old, elsewhere, responses_only, unlimited,
            ]),
            "openai": provider("openai", "OpenAI", vec![
                chat_model("gpt-x", "2026-01-01", "https://api.openai.com/v1"),
            ]),
            "openrouter": provider("openrouter", "OpenRouter", vec![
                chat_model("or-1", "2026-01-01", "https://openrouter.ai/api/v1"),
            ]),
            "moonshotai": provider("moonshotai", "Moonshot AI", vec![
                chat_model("kimi-k9", "2026-01-01", "https://api.moonshot.ai/v1"),
            ]),
            "deepseek": provider("deepseek", "DeepSeek", vec![
                chat_model("deepseek-chat", "2026-01-01", "https://api.deepseek.com"),
            ]),
            "lmstudio": provider("lmstudio", "LMStudio", vec![
                chat_model("local/example", "2026-01-01", "http://127.0.0.1:1234/v1"),
            ]),
            "zebra": provider("zebra", "zebra labs", vec![
                chat_model("z-1", "2026-01-01", "https://api.zebra.test/v1"),
            ]),
            "azure": provider("azure", "Azure", vec![
                chat_model("az-1", "2026-01-01", "https://${AZURE_RESOURCE_NAME}.openai.azure.com/openai/v1"),
            ]),
            "templated": provider("templated", "Templated", vec![
                chat_model("t-1", "2026-01-01", "https://api.example.test/{account}/v1"),
            ]),
            "github-copilot": provider("github-copilot", "GitHub Copilot", vec![
                chat_model("gh-1", "2026-01-01", "https://api.githubcopilot.com"),
            ]),
            "opencode": provider("opencode", "OpenCode", vec![
                chat_model("oc-1", "2026-01-01", "https://opencode.ai/inference/openai/v1"),
            ]),
            "painter": provider("painter", "Painter", vec![{
                let mut model = chat_model("img", "2026-01-01", "https://api.painter.test/v1");
                model["type"] = json!("image");
                model
            }]),
            "messages-only": provider("messages-only", "Messages Only", vec![{
                let mut model = chat_model("m-1", "2026-01-01", "https://api.messages.test/v1");
                model["api"] = json!({ "messages": { "base_url": "https://api.messages.test/v1" } });
                model
            }]),
            "retired": provider("retired", "Retired", vec![{
                let mut model = chat_model("r-1", "2024-01-01", "https://api.retired.test/v1");
                model["status"] = json!("deprecated");
                model
            }]),
            "openai-chatgpt": provider("openai-chatgpt", "OpenAI (Sign in with ChatGPT)", vec![
                {
                    let mut model = chat_model("gpt-9-sol", "2026-09-01", "unused");
                    model["api"] = json!({ "responses": { "base_url": "https://api.openai.com/v1" } });
                    model["capabilities"]["reasoning"] =
                        json!({ "supported": true, "effort": ["low", "medium", "high", "xhigh", "max"] });
                    model
                },
                {
                    let mut model = chat_model("gpt-8-luna", "2026-07-01", "unused");
                    model["api"] = json!({ "responses": { "base_url": "https://api.openai.com/v1" } });
                    model
                },
            ]),
        })
    }

    #[test]
    fn providers_are_filtered_ranked_and_sorted() {
        let presets = build_presets(&synthetic()).unwrap();
        let ids: Vec<&str> = presets.iter().map(|preset| preset.id.as_str()).collect();
        assert_eq!(
            ids,
            [
                "openai",
                "ollama",
                "lmstudio",
                "openrouter",
                "moonshotai",
                "deepseek",
                "acme",
                "zebra"
            ]
        );
        let ranks: Vec<Option<u32>> = presets.iter().map(|preset| preset.rank).collect();
        assert_eq!(
            ranks,
            [
                Some(1),
                Some(2),
                Some(3),
                Some(4),
                Some(5),
                Some(9),
                None,
                None
            ]
        );
    }

    #[test]
    fn models_are_mapped_filtered_and_ordered_newest_first() {
        let presets = build_presets(&synthetic()).unwrap();
        let acme = presets.iter().find(|preset| preset.id == "acme").unwrap();
        assert_eq!(acme.base_url, "https://api.acme.test/v1");
        assert_eq!(acme.env, ["ACME_API_KEY"]);
        assert_eq!(acme.doc.as_deref(), Some("https://example.com/acme"));
        assert!(!acme.local);
        // The image model, the deprecated one, the one served from another
        // URL and the one without a chat-completions API are gone; equal
        // dates are ordered by id.
        let ids: Vec<&str> = acme.models.iter().map(|model| model.id.as_str()).collect();
        assert_eq!(ids, ["see-1", "a-1", "a-2", "plain"]);

        let vision = &acme.models[0];
        assert!(vision.vision && vision.reasoning && !vision.tools);
        assert_eq!(vision.efforts, ["low", "medium", "high"]);
        assert_eq!(
            (vision.context_window, vision.max_output),
            (Some(128_000), Some(8192))
        );

        let plain = &acme.models[3];
        assert_eq!((plain.context_window, plain.max_output), (None, None));
        assert!(plain.tools && !plain.reasoning && !plain.vision && plain.efforts.is_empty());
    }

    #[test]
    fn at_most_forty_models_are_kept_per_provider() {
        let models: Vec<Value> = (0..60)
            .map(|n| {
                chat_model(
                    &format!("m-{n:02}"),
                    &format!("2026-01-{:02}", n % 28 + 1),
                    "https://api.many.test/v1",
                )
            })
            .collect();
        let catalogue = json!({
            "many": provider("many", "Many", models),
            "openai": provider("openai", "OpenAI", vec![chat_model("g", "2026-01-01", "https://api.openai.com/v1")]),
        });
        let presets = build_presets(&catalogue).unwrap();
        let many = presets.iter().find(|preset| preset.id == "many").unwrap();
        assert_eq!(many.models.len(), MAX_MODELS);
        assert!(
            many.models
                .windows(2)
                .all(|pair| pair[0].release_date >= pair[1].release_date)
        );
    }

    #[test]
    fn local_servers_are_marked_and_carry_no_models() {
        let presets = build_presets(&synthetic()).unwrap();
        let ollama = presets.iter().find(|preset| preset.id == "ollama").unwrap();
        assert_eq!(ollama.kind, Kind::Ollama);
        assert_eq!(ollama.base_url, "http://localhost:11434");
        assert!(ollama.local && ollama.models.is_empty());

        let lmstudio = presets
            .iter()
            .find(|preset| preset.id == "lmstudio")
            .unwrap();
        assert_eq!(lmstudio.name, "LM Studio (local)");
        assert_eq!(lmstudio.kind, Kind::OpenAiCompatible);
        assert!(lmstudio.local && lmstudio.models.is_empty());

        for url in [
            "http://localhost:8080/v1",
            "http://127.0.0.1:1234/v1",
            "http://[::1]:9/v1",
            "http://0.0.0.0:1",
        ] {
            assert!(is_loopback(url), "{url}");
        }
        for url in [
            "https://api.openai.com/v1",
            "http://127.example.com/v1",
            "http://10.0.0.1/v1",
        ] {
            assert!(!is_loopback(url), "{url}");
        }
    }

    #[test]
    fn urls_with_placeholders_are_not_plain() {
        assert!(is_plain_url("https://api.deepseek.com"));
        assert!(is_plain_url("http://127.0.0.1:1234/v1"));
        assert!(!is_plain_url("https://${ACCOUNT}.example.com/v1"));
        assert!(!is_plain_url("${BASE_URL}/v1"));
        assert!(!is_plain_url("https://example.com/{region}/v1"));
        assert!(!is_plain_url("ftp://example.com"));
    }

    #[test]
    fn the_output_is_deterministic_compact_json() {
        let presets = build_presets(&synthetic()).unwrap();
        let first = render_presets(&presets);
        let second = render_presets(&build_presets(&synthetic()).unwrap());
        assert_eq!(first, second);

        let parsed: Value = serde_json::from_str(&first).unwrap();
        let list = parsed.as_array().unwrap();
        assert_eq!(list.len(), presets.len());
        assert_eq!(list[1]["kind"], "ollama");
        assert_eq!(list[1]["local"], true);
        assert!(list[1].get("models").is_none());
        // Defaults are left out; the protocol types fill them in.
        assert!(list[0].get("kind").is_none() && list[0].get("local").is_none());
        let acme = list.iter().find(|preset| preset["id"] == "acme").unwrap();
        assert!(acme.get("rank").is_none());
        assert_eq!(acme["models"][0]["tools"], false);
        assert!(acme["models"][1].get("tools").is_none());
        assert!(
            acme["models"][3].get("name").is_none(),
            "a name equal to the id is omitted"
        );
        // Every model occupies exactly one line.
        let model_lines = first
            .lines()
            .filter(|line| line.starts_with("      {\"id\":"))
            .count();
        let models: usize = presets.iter().map(|preset| preset.models.len()).sum();
        assert_eq!(model_lines, models);
        assert!(first.ends_with("]\n"));
    }

    #[test]
    fn the_chatgpt_list_is_extracted_newest_first() {
        let models = chatgpt_models(&synthetic());
        let ids: Vec<&str> = models.iter().map(|model| model.id.as_str()).collect();
        assert_eq!(ids, ["gpt-9-sol", "gpt-8-luna"]);
        assert_eq!(models[0].efforts, ["low", "medium", "high", "xhigh", "max"]);
        let rendered = render_model_list(&models);
        let parsed: Value = serde_json::from_str(&rendered).unwrap();
        assert_eq!(parsed.as_array().unwrap().len(), 2);
        assert_eq!(render_model_list(&[]), "[]\n");
        assert!(chatgpt_models(&json!({})).is_empty());
    }

    #[test]
    fn a_catalogue_of_the_wrong_shape_is_rejected() {
        assert!(build_presets(&json!([1, 2, 3])).is_err());
        // Providers of an unexpected shape are skipped rather than fatal.
        let presets = build_presets(&json!({ "odd": 42, "empty": {} })).unwrap();
        assert_eq!(
            presets.len(),
            1,
            "only the hand-added Ollama preset remains"
        );
    }

    #[test]
    fn the_snapshot_is_found_in_a_checkout_or_taken_as_given() {
        let dir = tempfile::tempdir().unwrap();
        assert!(locate(dir.path()).is_err());
        assert!(locate(&dir.path().join("missing.txt")).is_err());
        let snapshot = dir.path().join(SNAPSHOT_IN_CHECKOUT);
        fs::create_dir_all(snapshot.parent().unwrap()).unwrap();
        fs::write(&snapshot, "{}").unwrap();
        assert_eq!(locate(dir.path()).unwrap(), snapshot);
        assert_eq!(locate(&snapshot).unwrap(), snapshot);
    }

    #[test]
    fn importing_writes_both_files_and_refuses_a_useless_catalogue() {
        let dir = tempfile::tempdir().unwrap();
        let snapshot = dir.path().join("snapshot.txt");
        fs::write(&snapshot, synthetic().to_string()).unwrap();
        import(dir.path(), &snapshot).unwrap();
        let providers: Value =
            serde_json::from_str(&fs::read_to_string(dir.path().join(PROVIDERS_OUTPUT)).unwrap())
                .unwrap();
        assert_eq!(providers[0]["id"], "openai");
        let chatgpt: Value =
            serde_json::from_str(&fs::read_to_string(dir.path().join(CHATGPT_OUTPUT)).unwrap())
                .unwrap();
        assert_eq!(chatgpt[0]["id"], "gpt-9-sol");

        fs::write(&snapshot, "{}").unwrap();
        let before = fs::read_to_string(dir.path().join(PROVIDERS_OUTPUT)).unwrap();
        assert!(import(dir.path(), &snapshot).is_err());
        assert_eq!(
            fs::read_to_string(dir.path().join(PROVIDERS_OUTPUT)).unwrap(),
            before
        );
    }
}
