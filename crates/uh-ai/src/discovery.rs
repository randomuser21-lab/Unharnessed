//! Auto-discovery of OpenAI-compatible model catalogs: `GET {base_url}/models`.
//!
//! A `models.toml` provider that configures only a `base_url`, request auth,
//! and an OpenAI-compatible `api` (or the default) has no `models` list: its
//! catalog comes from the provider's own `/models` endpoint instead. Every
//! setting the endpoint transmits is picked up (`name`, `context_length`,
//! `max_completion_tokens`, per-token `pricing`, input modalities, reasoning
//! parameters); anything it leaves out falls back to the same defaults the
//! explicit `models` path applies (128K context, 16,384 max tokens, zero
//! cost, text-only input).
//!
//! A failed discovery never fails the whole catalog load: the caller warns
//! and keeps the explicitly configured models.

use std::collections::BTreeMap;
use std::sync::OnceLock;
use std::time::Duration;

use serde_json::Value;

use uh_types::ai::{Model, ModelCost, ModelInput};
use uh_types::JsNumber;

/// The result of one discovery pass: the models the endpoint admitted, or
/// the error that failed it.
#[derive(Clone, Default)]
pub struct DiscoveredModels {
    pub models: Vec<Model>,
    pub error: Option<String>,
}

/// Defaults for the settings `v1/models` leaves out — the same defaults the
/// explicit `models.toml` path applies to a definition without them.
pub(crate) const DEFAULT_CONTEXT_WINDOW: u64 = 128_000;
pub(crate) const DEFAULT_MAX_TOKENS: u64 = 16_384;

/// The `api` every discovered model speaks: discovery is OpenAI-compatible
/// chat completions by definition.
const DISCOVERY_API: &str = "openai-completions";

/// Parse a `GET {base_url}/models` response body into discovered models.
///
/// The wire shape is the OpenAI catalog object — `{"object": "list",
/// "data": [{"id": ...}, ...]}` — with a bare entry array tolerated, since
/// several OpenAI-compatible servers serve one. Entries without an `id` are
/// skipped, never fail the pass.
pub fn models_from_v1_response(provider: &str, base_url: &str, body: &str) -> DiscoveredModels {
    let parsed: Value = match serde_json::from_str(body) {
        Ok(parsed) => parsed,
        Err(error) => {
            return DiscoveredModels {
                error: Some(format!(
                    "Provider {provider}: /models returned invalid JSON: {error}"
                )),
                ..Default::default()
            }
        }
    };
    let entries: &[Value] = if let Some(entries) = parsed.get("data").and_then(Value::as_array)
    {
        entries
    } else if let Some(entries) = parsed.as_array() {
        // A bare entry array (several OpenAI-compatible servers serve one)
        // is tolerated: the catalog is the array itself.
        entries
    } else {
        return DiscoveredModels {
            error: Some(format!(
                "Provider {provider}: /models returned no \"data\" list"
            )),
            ..Default::default()
        };
    };
    let models = entries
        .iter()
        .filter_map(|entry| model_from_v1_entry(provider, base_url, entry))
        .collect();
    DiscoveredModels {
        models,
        error: None,
    }
}

/// Build a [`Model`] from one `v1/models` entry: the settings the entry
/// transmits are picked up, the rest fall back to the defaults. `None` when
/// the entry carries no usable `id`.
#[must_use]
pub fn model_from_v1_entry(provider: &str, base_url: &str, entry: &Value) -> Option<Model> {
    let id = entry.get("id")?.as_str()?.trim();
    if id.is_empty() {
        return None;
    }
    let name = entry
        .get("name")
        .or_else(|| entry.get("display_name"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .unwrap_or(id);
    let context_window = first_u64(
        entry,
        &["context_length", "context_window", "context_size"],
    )
    .filter(|window| *window > 0)
    .unwrap_or(DEFAULT_CONTEXT_WINDOW);
    let max_tokens = first_u64(entry, &["max_completion_tokens", "max_output_tokens"])
        .filter(|max| *max > 0)
        .unwrap_or(DEFAULT_MAX_TOKENS);
    let reasoning = entry
        .get("supported_parameters")
        .and_then(Value::as_array)
        .is_some_and(|parameters| {
            parameters
                .iter()
                .filter_map(Value::as_str)
                .any(|parameter| parameter.eq_ignore_ascii_case("reasoning"))
        });
    Some(Model {
        id: id.to_string(),
        name: name.to_string(),
        api: DISCOVERY_API.to_string(),
        provider: provider.to_string(),
        base_url: base_url.to_string(),
        reasoning,
        thinking_level_map: None,
        input: input_modalities(entry),
        cost: ModelCost {
            input: JsNumber(price_per_million(entry, "prompt").unwrap_or(0.0)),
            output: JsNumber(price_per_million(entry, "completion").unwrap_or(0.0)),
            cache_read: JsNumber(0.0),
            cache_write: JsNumber(0.0),
        },
        context_window,
        max_tokens,
        featured: None,
        headers: None,
        compat: None,
    })
}

/// The first key of `keys` carrying a positive u64.
fn first_u64(entry: &Value, keys: &[&str]) -> Option<u64> {
    keys.iter()
        .find_map(|key| entry.get(*key).and_then(Value::as_u64))
}

/// Per-token pricing (`pricing.prompt` / `pricing.completion`, a JSON
/// number or numeric string) converted to the catalog's $/million tokens.
fn price_per_million(entry: &Value, key: &str) -> Option<f64> {
    let value = entry.get("pricing")?.get(key)?;
    let per_token = match value {
        Value::Number(number) => number.as_f64()?,
        Value::String(string) => string.trim().parse::<f64>().ok()?,
        _ => return None,
    };
    per_token.is_finite().then(|| per_token * 1_000_000.0)
}

/// Input modalities from `architecture.input_modalities`: image support is
/// picked up when the endpoint transmits it; anything else — including no
/// modalities at all — stays text-only.
fn input_modalities(entry: &Value) -> Vec<ModelInput> {
    let accepts_images = entry
        .get("architecture")
        .and_then(|architecture| architecture.get("input_modalities"))
        .and_then(Value::as_array)
        .is_some_and(|modalities| {
            modalities
                .iter()
                .filter_map(Value::as_str)
                .any(|modality| modality.eq_ignore_ascii_case("image"))
        });
    if accepts_images {
        vec![ModelInput::Text, ModelInput::Image]
    } else {
        vec![ModelInput::Text]
    }
}

static CLIENT: OnceLock<Result<reqwest::Client, String>> = OnceLock::new();

/// The discovery client: HTTP/1.1 like every provider transport, and —
/// unlike the streaming client — bounded by connect/request timeouts, so a
/// hung `/models` endpoint delays a catalog refresh by at most 15 seconds
/// per provider instead of hanging it.
fn client() -> Result<&'static reqwest::Client, String> {
    CLIENT
        .get_or_init(|| {
            reqwest::Client::builder()
                .http1_only()
                .connect_timeout(Duration::from_secs(10))
                .timeout(Duration::from_secs(15))
                .build()
                .map_err(|error| format!("reqwest client initialization failed: {error}"))
        })
        .as_ref()
        .map_err(|error| error.clone())
}

/// Fetch `{base_url}/models` and parse the catalog. Request auth mirrors
/// the request-time resolution: the provider headers go first, then a
/// `Bearer` key unless the headers already carry one. The key itself is
/// never logged.
pub async fn discover_openai_models(
    provider: &str,
    base_url: &str,
    api_key: Option<&str>,
    provider_headers: Option<&BTreeMap<String, String>>,
) -> DiscoveredModels {
    let url = format!("{}/models", base_url.trim_end_matches('/'));
    let failed = |error: String| DiscoveredModels {
        error: Some(error),
        ..Default::default()
    };
    let client = match client() {
        Ok(client) => client,
        Err(error) => return failed(format!("Provider {provider}: {error}")),
    };
    let mut request = client.get(&url);
    let has_authorization = provider_headers.is_some_and(|headers| {
        headers
            .keys()
            .any(|name| name.eq_ignore_ascii_case("authorization"))
    });
    if let Some(headers) = provider_headers {
        for (name, value) in headers {
            request = request.header(name.as_str(), value.as_str());
        }
    }
    if let Some(api_key) = api_key.filter(|key| !key.trim().is_empty()) {
        if !has_authorization {
            request = request.header(reqwest::header::AUTHORIZATION, format!("Bearer {api_key}"));
        }
    }
    let response = match request.send().await {
        Ok(response) => response,
        Err(error) => return failed(format!("Provider {provider}: GET {url} failed: {error}")),
    };
    let status = response.status();
    let body = match response.text().await {
        Ok(body) => body,
        Err(error) => {
            return failed(format!(
                "Provider {provider}: GET {url} body read failed: {error}"
            ))
        }
    };
    if !status.is_success() {
        // The body never joins the error: it may echo request auth or
        // provider-internal details.
        return failed(format!("Provider {provider}: GET {url} returned {status}"));
    }
    models_from_v1_response(provider, base_url, &body)
}
