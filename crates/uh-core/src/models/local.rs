//! Local model servers: Ollama, LM Studio, llama.cpp, vLLM, or any server
//! with the `OpenAI` chat completions API. [`scan`] finds the ones running at
//! their usual addresses, [`probe`] reads what one serves, and
//! [`save_server`] and [`remove_server`] keep its entry in models.toml: one
//! custom provider per server, with the models picked from it.
//!
//! models.toml is written whole again: comments in it do not survive a
//! save.

use std::collections::HashMap;
use std::path::Path;
use std::time::Duration;

use futures::future::join_all;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::custom::{load_custom_models, parse_models_config, resolve_models_toml_path};

/// What the servers speak.
const API: &str = "openai-completions";

/// The key of a server that asks for none: sent, and ignored.
const NO_KEY: &str = "local";

/// The servers [`scan`] looks for, at their default addresses: Ollama, LM
/// Studio, llama.cpp and vLLM.
const USUAL: [&str; 4] = [
    "http://localhost:11434/v1",
    "http://localhost:1234/v1",
    "http://localhost:8080/v1",
    "http://localhost:8000/v1",
];

const LIST_TIMEOUT: Duration = Duration::from_secs(3);
const DETAIL_TIMEOUT: Duration = Duration::from_secs(4);

/// The longest answer asked of a model: the agent's default, or a quarter
/// of a small context.
const MAX_TOKENS: u64 = 16_384;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Ollama,
    LmStudio,
    LlamaCpp,
    Vllm,
    Other,
}

impl Kind {
    /// The provider id a new server of this kind gets in models.toml.
    fn id(self) -> &'static str {
        match self {
            Kind::Ollama => "ollama",
            Kind::LmStudio => "lmstudio",
            Kind::LlamaCpp => "llama-cpp",
            Kind::Vllm => "vllm",
            Kind::Other => "local",
        }
    }

    fn name(self) -> Option<&'static str> {
        match self {
            Kind::Ollama => Some("Ollama"),
            Kind::LmStudio => Some("LM Studio"),
            Kind::LlamaCpp => Some("llama.cpp"),
            Kind::Vllm => Some("vLLM"),
            Kind::Other => None,
        }
    }
}

/// A server and the models it serves.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LocalServer {
    /// The provider id it gets in models.toml, when it is not there yet.
    pub id: String,
    /// What the server is (`Ollama`), else its address (`localhost:9000`).
    pub name: String,
    pub base_url: String,
    pub models: Vec<LocalModel>,
}

/// One model of a server, with what the server tells of it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct LocalModel {
    pub id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context_window: Option<u64>,
    pub image: bool,
    pub reasoning: bool,
}

/// Why a server could not be read: `{ kind, message }`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ProbeError {
    pub kind: ProbeErrorKind,
    pub message: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum ProbeErrorKind {
    /// Not an address, or something answers there that lists no models.
    Invalid,
    /// Nothing answers there.
    Unreachable,
    /// The server asks for an API key, or refused the one given.
    NeedsKey,
}

impl ProbeError {
    fn new(kind: ProbeErrorKind, message: String) -> Self {
        ProbeError { kind, message }
    }
}

impl std::fmt::Display for ProbeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

/// The servers running at their usual addresses on this machine, each with
/// its models (none yet, for a server that has none).
pub async fn scan() -> Vec<LocalServer> {
    join_all(USUAL.iter().map(|address| probe(address, None)))
        .await
        .into_iter()
        .filter_map(Result::ok)
        .collect()
}

/// What the server at `address` serves. `localhost:11434` stands for
/// `http://localhost:11434`; a server's root stands for its `/v1`.
///
/// # Errors
///
/// [`ProbeErrorKind::Invalid`] when `address` is not an http address or
/// what answers lists no models, [`ProbeErrorKind::Unreachable`] when
/// nothing answers, [`ProbeErrorKind::NeedsKey`] when the server refuses
/// the request without a key or with `api_key`.
pub async fn probe(address: &str, api_key: Option<&str>) -> Result<LocalServer, ProbeError> {
    let base = normalize(address)?;
    let api_key = api_key.map(str::trim).filter(|key| !key.is_empty());
    let client = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(1))
        // A redirect must not carry the key elsewhere.
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap_or_default();
    let (base, rows) = match list(&client, &base, api_key).await {
        Ok(rows) => (base, rows),
        Err(error) if error.kind == ProbeErrorKind::Invalid && !base.ends_with("/v1") => {
            let v1 = format!("{base}/v1");
            match list(&client, &v1, api_key).await {
                Ok(rows) => (v1, rows),
                Err(_) => return Err(error),
            }
        }
        Err(error) => return Err(error),
    };
    let mut models: Vec<LocalModel> = rows.iter().filter_map(model_of).collect();
    let root = base.strip_suffix("/v1").unwrap_or(&base);
    let owner = rows
        .iter()
        .find_map(|row| row.get("owned_by").and_then(Value::as_str));
    let kind = match owner {
        Some("llamacpp") => {
            llama_cpp(&client, root, api_key, &mut models).await;
            Kind::LlamaCpp
        }
        Some("vllm") => Kind::Vllm,
        _ => {
            let version = get(&client, &format!("{root}/api/version"), api_key).await;
            if version.is_some_and(|body| body.get("version").is_some()) {
                ollama(&client, root, api_key, &mut models).await;
                Kind::Ollama
            } else if let Some(listed) = get(&client, &format!("{root}/api/v0/models"), api_key)
                .await
                .and_then(|body| body.get("data").and_then(Value::as_array).cloned())
            {
                lm_studio(&listed, &mut models);
                Kind::LmStudio
            } else {
                Kind::Other
            }
        }
    };
    Ok(LocalServer {
        id: kind.id().to_string(),
        name: kind
            .name()
            .map_or_else(|| host_of(&base), ToString::to_string),
        base_url: base,
        models,
    })
}

/// `localhost:11434/` → `http://localhost:11434`.
fn normalize(address: &str) -> Result<String, ProbeError> {
    let trimmed = address.trim().trim_end_matches('/');
    let full = if trimmed.contains("://") {
        trimmed.to_string()
    } else {
        format!("http://{trimmed}")
    };
    match url::Url::parse(&full) {
        Ok(url) if matches!(url.scheme(), "http" | "https") && url.host().is_some() => Ok(full),
        _ => Err(ProbeError::new(
            ProbeErrorKind::Invalid,
            format!(
                "\"{}\" is not an address, like http://localhost:11434/v1.",
                address.trim()
            ),
        )),
    }
}

fn host_of(base: &str) -> String {
    url::Url::parse(base)
        .ok()
        .and_then(|url| {
            let host = url.host_str()?.to_string();
            Some(
                url.port()
                    .map_or_else(|| host.clone(), |port| format!("{host}:{port}")),
            )
        })
        .unwrap_or_else(|| base.to_string())
}

fn authorized(request: reqwest::RequestBuilder, api_key: Option<&str>) -> reqwest::RequestBuilder {
    match api_key {
        Some(key) => request.bearer_auth(key),
        None => request,
    }
}

/// The rows of `GET <base>/models`.
async fn list(
    client: &reqwest::Client,
    base: &str,
    api_key: Option<&str>,
) -> Result<Vec<Value>, ProbeError> {
    let request = authorized(client.get(format!("{base}/models")), api_key);
    let response = request.timeout(LIST_TIMEOUT).send().await.map_err(|_| {
        ProbeError::new(
            ProbeErrorKind::Unreachable,
            format!("Nothing answers at {base}."),
        )
    })?;
    let status = response.status();
    if matches!(status.as_u16(), 401 | 403) {
        let message = if api_key.is_some() {
            format!("{base} refused this API key.")
        } else {
            format!("{base} asks for an API key.")
        };
        return Err(ProbeError::new(ProbeErrorKind::NeedsKey, message));
    }
    let not_a_server = |what: &str| {
        ProbeError::new(
            ProbeErrorKind::Invalid,
            format!("{base} answers, but lists no models ({what})."),
        )
    };
    if !status.is_success() {
        return Err(not_a_server(&format!("HTTP {}", status.as_u16())));
    }
    let body: Value = response
        .json()
        .await
        .map_err(|_| not_a_server("not JSON"))?;
    body.get("data")
        .and_then(Value::as_array)
        .cloned()
        .ok_or_else(|| not_a_server("no data"))
}

/// A JSON answer, or `None`: the details are a bonus.
async fn get(client: &reqwest::Client, url: &str, api_key: Option<&str>) -> Option<Value> {
    send(authorized(client.get(url), api_key)).await
}

async fn send(request: reqwest::RequestBuilder) -> Option<Value> {
    let response = request.timeout(DETAIL_TIMEOUT).send().await.ok()?;
    if !response.status().is_success() {
        return None;
    }
    response.json().await.ok()
}

fn positive(value: Option<&Value>) -> Option<u64> {
    value.and_then(Value::as_u64).filter(|tokens| *tokens > 0)
}

/// A row of `/models`, with the context vLLM (`max_model_len`) and
/// llama.cpp (`meta.n_ctx_train`) give there.
fn model_of(row: &Value) -> Option<LocalModel> {
    let id = row.get("id")?.as_str()?.trim();
    if id.is_empty() {
        return None;
    }
    let context_window = ["max_model_len", "context_length", "max_context_length"]
        .iter()
        .find_map(|key| positive(row.get(*key)))
        .or_else(|| positive(row.pointer("/meta/n_ctx_train")));
    Some(LocalModel {
        id: id.to_string(),
        context_window,
        ..LocalModel::default()
    })
}

/// Ollama's `/api/show`: what each model can do and its context. A model
/// that cannot chat (an embedding model) is left out.
async fn ollama(
    client: &reqwest::Client,
    root: &str,
    api_key: Option<&str>,
    models: &mut Vec<LocalModel>,
) {
    let url = format!("{root}/api/show");
    let shows = join_all(models.iter().map(|model| {
        let request = client.post(&url).json(&json!({ "model": model.id }));
        send(authorized(request, api_key))
    }))
    .await;
    let mut kept = Vec::with_capacity(models.len());
    for (mut model, show) in models.drain(..).zip(shows) {
        if let Some(show) = show {
            let capabilities: Vec<&str> = show
                .get("capabilities")
                .and_then(Value::as_array)
                .map_or_default(|list| list.iter().filter_map(Value::as_str).collect());
            if !capabilities.is_empty() && !capabilities.contains(&"completion") {
                continue;
            }
            model.image = capabilities.contains(&"vision");
            model.reasoning = capabilities.contains(&"thinking");
            model.context_window = model.context_window.or_else(|| ollama_context(&show));
        }
        kept.push(model);
    }
    *models = kept;
}

/// `model_info["<architecture>.context_length"]`.
fn ollama_context(show: &Value) -> Option<u64> {
    let info = show.get("model_info")?.as_object()?;
    let architecture = info.get("general.architecture").and_then(Value::as_str);
    let named = architecture.and_then(|name| info.get(&format!("{name}.context_length")));
    positive(named.or_else(|| {
        info.iter()
            .find(|(key, _)| key.ends_with(".context_length"))
            .map(|(_, value)| value)
    }))
}

/// LM Studio's `/api/v0/models`: the loaded context, else the longest;
/// `vlm` models read images; embedding models are left out.
fn lm_studio(listed: &[Value], models: &mut Vec<LocalModel>) {
    models.retain_mut(|model| {
        let Some(row) = listed
            .iter()
            .find(|row| row.get("id").and_then(Value::as_str) == Some(model.id.as_str()))
        else {
            return true;
        };
        let kind = row.get("type").and_then(Value::as_str);
        if kind == Some("embeddings") {
            return false;
        }
        model.image = kind == Some("vlm");
        model.context_window = model.context_window.or_else(|| {
            positive(row.get("loaded_context_length"))
                .or_else(|| positive(row.get("max_context_length")))
        });
        true
    });
}

/// llama.cpp's `/props`: the context it runs with, and whether it reads
/// images.
async fn llama_cpp(
    client: &reqwest::Client,
    root: &str,
    api_key: Option<&str>,
    models: &mut [LocalModel],
) {
    let Some(props) = get(client, &format!("{root}/props"), api_key).await else {
        return;
    };
    let context = positive(props.pointer("/default_generation_settings/n_ctx"));
    let image = props
        .pointer("/modalities/vision")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    for model in models {
        model.context_window = context.or(model.context_window);
        model.image |= image;
    }
}

/// A server added here or by hand: a custom provider of models.toml with
/// models of its own.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LocalProvider {
    pub id: String,
    pub name: String,
    pub base_url: String,
    pub models: Vec<String>,
}

/// The local servers in `models_path`; none when it cannot be read.
#[must_use]
pub fn local_providers(models_path: &Path) -> Vec<LocalProvider> {
    let resolved = resolve_models_toml_path(models_path);
    let Ok(content) = std::fs::read_to_string(&resolved) else {
        return Vec::new();
    };
    let Ok(config) = parse_models_config(&content) else {
        return Vec::new();
    };
    config
        .providers
        .into_iter()
        .filter_map(|(id, provider)| {
            let models: Vec<String> = provider.models?.into_iter().map(|model| model.id).collect();
            if models.is_empty() {
                return None;
            }
            Some(LocalProvider {
                name: provider.name.unwrap_or_else(|| id.clone()),
                base_url: provider.base_url.unwrap_or_default(),
                id,
                models,
            })
        })
        .collect()
}

/// A server to write into models.toml, with the models picked from it.
#[derive(Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct SaveServer {
    /// The server's provider id, when it is in models.toml already.
    pub provider_id: Option<String>,
    /// The id a new server gets ([`LocalServer::id`]), made unique.
    pub id: String,
    pub name: String,
    pub base_url: String,
    /// Kept as it is when absent.
    pub api_key: Option<String>,
    pub models: Vec<LocalModel>,
}

// Manual `Debug`: the derived impl would print the saved API key into
// logs and panics.
impl std::fmt::Debug for SaveServer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SaveServer")
            .field("provider_id", &self.provider_id)
            .field("id", &self.id)
            .field("name", &self.name)
            .field("base_url", &self.base_url)
            .field("api_key", &self.api_key.as_ref().map(|_| "[redacted]"))
            .field("models", &self.models)
            .finish()
    }
}

/// Write the server into `models_path`: a new provider, or the one already
/// there for its address, whose models become those picked. A model that
/// was there keeps its definition; the others get what the server told of
/// them. Answers the provider id.
///
/// # Errors
///
/// When the address is not one, no model is picked, `provider_id` names no
/// local server, models.toml cannot be read or is not valid, or it cannot
/// be written.
pub fn save_server(models_path: &Path, request: &SaveServer) -> Result<String, String> {
    let models_path = resolve_models_toml_path(models_path);
    let base_url = normalize(&request.base_url).map_err(|error| error.message)?;
    let mut picked: Vec<&LocalModel> = Vec::new();
    for model in &request.models {
        if !model.id.trim().is_empty() && !picked.iter().any(|seen| seen.id == model.id) {
            picked.push(model);
        }
    }
    if picked.is_empty() {
        return Err("Pick at least one model.".to_string());
    }
    let api_key = request
        .api_key
        .as_deref()
        .map(str::trim)
        .filter(|key| !key.is_empty());
    let lock = acquire_models_lock(&models_path)?;
    let mut document = read_document(&models_path)?;
    let providers = providers_of(&mut document)?;
    let existing = match &request.provider_id {
        Some(id) if is_local(providers.get(id)) => Some(id.clone()),
        Some(id) => return Err(format!("No local server {id} in models.toml.")),
        None => providers
            .iter()
            .find(|(_id, provider)| {
                provider
                    .get("base_url")
                    .and_then(toml::Value::as_str)
                    .is_some_and(|url| url.trim_end_matches('/') == base_url)
            })
            .map(|(id, _)| id.clone()),
    };
    let id = if let Some(id) = existing {
        let provider = providers
            .get_mut(&id)
            .and_then(toml::Value::as_table_mut)
            .ok_or_else(|| format!("models.toml: provider {id} is not a table."))?;
        let mut kept: HashMap<String, toml::Value> = provider
            .get("models")
            .and_then(toml::Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|model| Some((model.get("id")?.as_str()?.to_string(), model.clone())))
            .collect();
        let models = picked
            .iter()
            .map(|model| kept.remove(&model.id).unwrap_or_else(|| definition(model)))
            .collect();
        provider.insert("base_url".to_string(), toml::Value::String(base_url));
        if let Some(key) = api_key {
            provider.insert("api_key".to_string(), toml::Value::String(key.to_string()));
        }
        provider.insert("models".to_string(), toml::Value::Array(models));
        id
    } else {
        let id = unique_id(providers, &request.id);
        let name = match request.name.trim() {
            "" => host_of(&base_url),
            name => name.to_string(),
        };
        let models: Vec<toml::Value> = picked.iter().map(|model| definition(model)).collect();
        let mut compat = toml::Table::new();
        // What every local server takes: the system role, no `store`, and
        // `max_tokens`. Keys stay camelCase: `compat` is an opaque map
        // the provider reads by those names.
        compat.insert(
            "supportsDeveloperRole".to_string(),
            toml::Value::Boolean(false),
        );
        compat.insert("supportsStore".to_string(), toml::Value::Boolean(false));
        compat.insert(
            "maxTokensField".to_string(),
            toml::Value::String("max_tokens".to_string()),
        );
        let mut entry = toml::Table::new();
        entry.insert("name".to_string(), toml::Value::String(name));
        entry.insert("base_url".to_string(), toml::Value::String(base_url));
        entry.insert("api".to_string(), toml::Value::String(API.to_string()));
        entry.insert(
            "api_key".to_string(),
            toml::Value::String(api_key.unwrap_or(NO_KEY).to_string()),
        );
        entry.insert("compat".to_string(), toml::Value::Table(compat));
        entry.insert("models".to_string(), toml::Value::Array(models));
        providers.insert(id.clone(), toml::Value::Table(entry));
        id
    };
    refresh_models_lock(&lock, &models_path)?;
    write_document(&models_path, &document)?;
    drop(lock);
    Ok(id)
}

/// Take the server out of `models_path`, with its models.
///
/// # Errors
///
/// When `provider_id` names no local server, or models.toml cannot be read,
/// is not valid, or cannot be written.
pub fn remove_server(models_path: &Path, provider_id: &str) -> Result<(), String> {
    let models_path = resolve_models_toml_path(models_path);
    let lock = acquire_models_lock(&models_path)?;
    let mut document = read_document(&models_path)?;
    let providers = providers_of(&mut document)?;
    if !is_local(providers.get(provider_id)) {
        return Err(format!("No local server {provider_id} in models.toml."));
    }
    providers.remove(provider_id);
    refresh_models_lock(&lock, &models_path)?;
    write_document(&models_path, &document)
}

fn is_local(provider: Option<&toml::Value>) -> bool {
    provider
        .and_then(|provider| provider.get("models"))
        .and_then(toml::Value::as_array)
        .is_some_and(|models| !models.is_empty())
}

fn definition(model: &LocalModel) -> toml::Value {
    let mut definition = toml::Table::new();
    definition.insert(
        "id".to_string(),
        toml::Value::String(model.id.trim().to_string()),
    );
    if let Some(window) = model.context_window {
        let int = |value: u64| toml::Value::Integer(i64::try_from(value).unwrap_or(i64::MAX));
        definition.insert("context_window".to_string(), int(window));
        definition.insert(
            "max_tokens".to_string(),
            int(MAX_TOKENS.min(window / 4).max(1)),
        );
    }
    if model.image {
        definition.insert(
            "input".to_string(),
            toml::Value::Array(vec![
                toml::Value::String("text".to_string()),
                toml::Value::String("image".to_string()),
            ]),
        );
    }
    if model.reasoning {
        definition.insert("reasoning".to_string(), toml::Value::Boolean(true));
    }
    toml::Value::Table(definition)
}

/// `wanted` as an id no other entry has.
fn unique_id(providers: &toml::Table, wanted: &str) -> String {
    let slug: String = wanted
        .trim()
        .to_ascii_lowercase()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    let slug = match slug.trim_matches('-') {
        "" => "local".to_string(),
        slug => slug.to_string(),
    };
    let free = |id: &str| !providers.contains_key(id);
    if free(&slug) {
        return slug;
    }
    let mut n = 2;
    loop {
        let id = format!("{slug}-{n}");
        if free(&id) {
            return id;
        }
        n += 1;
    }
}

/// Acquire the cross-process lock guarding one models.toml read-modify-write.
///
/// `atomic_write` alone only prevents torn files: two writers that both read
/// the old document, mutate their own copy and rename would silently lose
/// the other's update. The `{file}.lock` directory lock (the settings/auth
/// protocol) serializes the whole RMW; contention retries briefly, as a
/// held lock is only ever held for one small document rewrite.
fn acquire_models_lock(path: &Path) -> Result<crate::platform::LockDir, String> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)
            .map_err(|error| format!("models.toml could not be written: {error}"))?;
    }
    let mut last_error: Option<std::io::Error> = None;
    for _ in 0..50 {
        match crate::platform::LockDir::acquire(path, Duration::from_secs(10)) {
            Ok(guard) => return Ok(guard),
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                if last_error.is_none() {
                    last_error = Some(error);
                }
            }
            Err(error) => return Err(format!("models.toml could not be locked: {error}")),
        }
        crate::platform::retry_sleep(Duration::from_millis(20));
    }
    Err(format!(
        "models.toml is locked by another process ({}); try again",
        last_error.map_or_else(|| "busy".to_string(), |e| e.to_string())
    ))
}

/// Refuse the write when the lock was taken over mid-RMW, and keep the hold
/// fresh across the write (the settings-storage protocol).
fn refresh_models_lock(guard: &crate::platform::LockDir, path: &Path) -> Result<(), String> {
    if !guard.still_held() {
        return Err(format!(
            "the models.toml lock was taken over; refusing to write {}",
            path.display()
        ));
    }
    guard
        .refresh()
        .map_err(|error| format!("models.toml could not be locked: {error}"))
}

fn read_document(path: &Path) -> Result<toml::Table, String> {
    let path = resolve_models_toml_path(path);
    let content = match std::fs::read_to_string(&path) {
        Ok(content) => content,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(error) => return Err(format!("models.toml could not be read: {error}")),
    };
    if content.trim().is_empty() {
        let mut document = toml::Table::new();
        document.insert(
            "providers".to_string(),
            toml::Value::Table(toml::Table::new()),
        );
        return Ok(document);
    }
    let document: toml::Value = content.parse().map_err(|error| {
        format!("models.toml is not valid TOML ({error}). Fix it, then try again.")
    })?;
    match document {
        toml::Value::Table(table) => Ok(table),
        _ => Err("models.toml is not a table. Fix it, then try again.".to_string()),
    }
}

fn providers_of(document: &mut toml::Table) -> Result<&mut toml::Table, String> {
    document
        .entry("providers".to_string())
        .or_insert_with(|| toml::Value::Table(toml::Table::new()))
        .as_table_mut()
        .ok_or_else(|| {
            "models.toml: \"providers\" is not a table. Fix it, then try again.".to_string()
        })
}

/// Written only when the agent will load it: the whole file, checked as
/// the model registry checks it.
fn write_document(path: &Path, document: &toml::Table) -> Result<(), String> {
    let path = resolve_models_toml_path(path);
    let content = toml::to_string_pretty(&toml::Value::Table(document.clone()))
        .map_err(|error| format!("models.toml could not be written: {error}"))?;
    let loaded = load_custom_models(&content);
    if let Some(error) = loaded.error {
        return Err(error);
    }
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)
            .map_err(|error| format!("models.toml could not be written: {error}"))?;
    }
    crate::settings::storage::atomic_write(&path, &content)
        .map_err(|error| format!("models.toml could not be written: {error}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn save_remove_and_list_round_trip_through_models_toml() {
        let dir = tempfile::tempdir().unwrap();
        // A legacy models.json path resolves to the models.toml sibling.
        let path = dir.path().join("models.json");
        let request = SaveServer {
            provider_id: None,
            id: "ollama".to_string(),
            name: "Ollama".to_string(),
            base_url: "http://localhost:11434/v1".to_string(),
            api_key: None,
            models: vec![LocalModel {
                id: "llama3".to_string(),
                context_window: Some(128_000),
                image: false,
                reasoning: true,
            }],
        };
        let id = save_server(&path, &request).expect("save writes models.toml");
        assert_eq!(id, "ollama");
        let toml_path = dir.path().join("models.toml");
        assert!(toml_path.is_file(), "the sibling models.toml was written");
        assert!(!path.exists(), "no models.json is written");
        let content = std::fs::read_to_string(&toml_path).unwrap();
        let parsed = parse_models_config(&content).expect("written file parses");
        let provider = &parsed.providers["ollama"];
        assert_eq!(provider.api_key.as_deref(), Some(NO_KEY));
        assert_eq!(
            provider.base_url.as_deref(),
            Some("http://localhost:11434/v1")
        );
        // The compat table local servers need survives the TOML write.
        let compat = provider.compat.as_ref().expect("compat written");
        assert_eq!(compat["supportsDeveloperRole"], serde_json::json!(false));
        assert_eq!(compat["maxTokensField"], serde_json::json!("max_tokens"));

        let listed = local_providers(&path);
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].id, "ollama");
        assert_eq!(listed[0].models, vec!["llama3".to_string()]);

        remove_server(&path, "ollama").expect("remove works");
        assert!(local_providers(&path).is_empty());
        assert!(remove_server(&path, "ollama").is_err());
    }
}
