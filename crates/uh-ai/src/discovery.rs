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

/// Hard cap on a `/models` response body. Discovery reads the body before
/// parsing, so the read is chunk-capped: a misbehaving endpoint must not
/// stream an unbounded catalog into memory (the client's 15s timeout is
/// the only other bound). 2 MiB is far beyond any real model catalog.
const MAX_DISCOVERY_BODY_BYTES: usize = 2 * 1024 * 1024;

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
/// The wire shape is the `OpenAI` catalog object — `{"object": "list",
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
    let entries: &[Value] = if let Some(entries) = parsed.get("data").and_then(Value::as_array) {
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
    let context_window = first_u64(entry, &["context_length", "context_window", "context_size"])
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
    // Negative and non-finite prices are endpoint garbage, and a finite
    // per-token price can still overflow to infinity per million tokens:
    // reject all of them (the caller falls back to zero cost).
    let per_million = per_token * 1_000_000.0;
    (per_token >= 0.0 && per_million.is_finite()).then_some(per_million)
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
        .map_err(std::clone::Clone::clone)
}

/// The endpoint label for error messages: scheme + host (+ port) only.
/// The full base URL is never embedded in an error -- it may carry
/// `user:pass@` userinfo or a query-string key. An unparseable base URL
/// yields a placeholder that echoes nothing.
fn sanitized_endpoint(base_url: &str) -> String {
    match reqwest::Url::parse(base_url) {
        Ok(url) => match url.host_str() {
            Some(host) => {
                let host = if host.contains(':') {
                    format!("[{host}]")
                } else {
                    host.to_string()
                };
                match url.port() {
                    Some(port) => format!("{}://{host}:{port}", url.scheme()),
                    None => format!("{}://{host}", url.scheme()),
                }
            }
            None => "<invalid base_url>".to_string(),
        },
        Err(_) => "<invalid base_url>".to_string(),
    }
}

/// Strip the raw request URL (and any userinfo in URLs the transport
/// echoes) from error text, leaving the sanitized endpoint.
fn sanitize_discovery_error(text: &str, raw_url: &str, endpoint: &str) -> String {
    let replaced = if raw_url.is_empty() {
        text.to_string()
    } else {
        text.replace(raw_url, endpoint)
    };
    let mut out = String::with_capacity(replaced.len());
    let mut rest = &replaced[..];
    while let Some(pos) = rest.find("://") {
        let after = &rest[pos + 3..];
        let authority_end = after
            .find(|ch: char| ch == '/' || ch == '?' || ch == '#' || ch.is_whitespace() || ch == ')')
            .unwrap_or(after.len());
        let authority = &after[..authority_end];
        out.push_str(&rest[..pos + 3]);
        if let Some(at) = authority.rfind('@') {
            out.push_str(&authority[at + 1..]);
        } else {
            out.push_str(authority);
        }
        rest = &after[authority_end..];
    }
    out.push_str(rest);
    out
}

/// The headers a discovery request sends: the provider headers with auth
/// resolved by the shared bearer rule (`apply_bearer_authorization`) --
/// a configured `Authorization` never wins over the `Bearer` key here
/// either, exactly as on the completion path.
fn discovery_headers(
    provider_headers: Option<&BTreeMap<String, String>>,
    api_key: Option<&str>,
) -> Vec<(String, String)> {
    let mut headers: Vec<(String, String)> = provider_headers.map_or_else(Vec::new, |headers| {
        headers
            .iter()
            .map(|(name, value)| (name.clone(), value.clone()))
            .collect()
    });
    let api_key = api_key.filter(|key| !key.trim().is_empty()).unwrap_or("");
    crate::providers::openai_completions::apply_bearer_authorization(&mut headers, api_key);
    headers
}

/// Fetch `{base_url}/models` and parse the catalog. Request auth mirrors
/// the request-time resolution through the shared bearer rule (see
/// `discovery_headers`). The key itself is never logged. The old text
/// follows for reference of the previous (divergent) resolution:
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
    let endpoint = sanitized_endpoint(base_url);
    let mut request = client.get(&url);
    for (name, value) in discovery_headers(provider_headers, api_key) {
        if name.eq_ignore_ascii_case("authorization") {
            match reqwest::header::HeaderValue::from_str(&value) {
                Ok(mut sensitive) => {
                    sensitive.set_sensitive(true);
                    request = request.header(name.as_str(), sensitive);
                }
                Err(_) => {
                    request = request.header(name.as_str(), value.as_str());
                }
            }
        } else {
            request = request.header(name.as_str(), value.as_str());
        }
    }
    let mut response = match request.send().await {
        Ok(response) => response,
        Err(error) => {
            let cause = sanitize_discovery_error(&error.without_url().to_string(), &url, &endpoint);
            return failed(format!("Provider {provider}: GET {endpoint} failed: {cause}"));
        }
    };
    let status = response.status();
    // Chunk-capped body read: never materialize an unbounded catalog.
    let mut body_bytes: Vec<u8> = Vec::new();
    loop {
        match response.chunk().await {
            Ok(Some(chunk)) => {
                if body_bytes.len().saturating_add(chunk.len()) > MAX_DISCOVERY_BODY_BYTES {
                    return failed(format!(
                        "Provider {provider}: GET {endpoint} response exceeded {MAX_DISCOVERY_BODY_BYTES} bytes"
                    ));
                }
                body_bytes.extend_from_slice(&chunk);
            }
            Ok(None) => break,
            Err(error) => {
                let cause =
                    sanitize_discovery_error(&error.without_url().to_string(), &url, &endpoint);
                return failed(format!(
                    "Provider {provider}: GET {endpoint} body read failed: {cause}"
                ));
            }
        }
    }
    if !status.is_success() {
        // The body never joins the error: it may echo request auth or
        // provider-internal details.
        return failed(format!("Provider {provider}: GET {endpoint} returned {status}"));
    }
    let body = match String::from_utf8(body_bytes) {
        Ok(body) => body,
        Err(_) => {
            return failed(format!(
                "Provider {provider}: GET {endpoint} returned invalid UTF-8"
            ))
        }
    };
    models_from_v1_response(provider, base_url, &body)
}


#[cfg(test)]
mod tests {
    use super::*;

    fn entry_with_pricing(prompt: serde_json::Value) -> Value {
        serde_json::json!({"id": "m1", "pricing": {"prompt": prompt, "completion": 0}})
    }

    #[test]
    fn pricing_rejects_negative_and_overflowing_values() {
        let negative = model_from_v1_entry("p", "https://x.test", &entry_with_pricing(serde_json::json!(-1.5))).unwrap();
        assert_eq!(negative.cost.input.as_f64(), 0.0);
        let negative_str = model_from_v1_entry("p", "https://x.test", &entry_with_pricing(serde_json::json!("-2"))).unwrap();
        assert_eq!(negative_str.cost.input.as_f64(), 0.0);
        // Finite per-token price whose per-million product overflows to inf.
        let huge = model_from_v1_entry("p", "https://x.test", &entry_with_pricing(serde_json::json!("1e308"))).unwrap();
        assert_eq!(huge.cost.input.as_f64(), 0.0);
        let ok = model_from_v1_entry("p", "https://x.test", &entry_with_pricing(serde_json::json!(0.000001))).unwrap();
        assert_eq!(ok.cost.input.as_f64(), 1.0);
    }

    #[test]
    fn sanitized_endpoint_drops_userinfo_and_query() {
        let out = sanitized_endpoint("https://user:pass@example.com:8443/v1?key=secret");
        assert_eq!(out, "https://example.com:8443");
        assert!(!out.contains("pass") && !out.contains("secret"));
        assert_eq!(sanitized_endpoint("not a url"), "<invalid base_url>");
    }

    #[test]
    fn discovery_auth_forces_bearer_like_the_completion_path() {
        let mut headers = BTreeMap::new();
        headers.insert("Authorization".to_string(), "Token custom".to_string());
        headers.insert("X-Test".to_string(), "1".to_string());
        let resolved = discovery_headers(Some(&headers), Some("sk-live"));
        let auth: Vec<&String> = resolved.iter().filter(|(n, _)| n.eq_ignore_ascii_case("authorization")).map(|(_, v)| v).collect();
        assert_eq!(auth, vec!["Bearer sk-live"]);
        let no_key = discovery_headers(Some(&headers), None);
        assert!(no_key.iter().all(|(n, _)| !n.eq_ignore_ascii_case("authorization")));
    }
}
