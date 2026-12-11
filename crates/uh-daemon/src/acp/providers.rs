//! Provider credentials over ACP: the `_unharnessed/providers/*` methods
//! the terminal UI's provider screens drive. The flows are the
//! composition root's ([`ProviderAuthCommands`], implemented in uh-cli);
//! this module lists the providers and stores/removes API-key
//! credentials. (The browser/panel login relay was removed: no flow
//! produces a sign-in URL or paste prompt anymore.)
//!
//! - `_unharnessed/providers/list` answers `{ providers }`.
//! - `_unharnessed/providers/reload` reads the credentials and the local
//!   servers again, as after a login here, and answers `{ providers }`:
//!   the client sends it after a login or logout in another agent on the
//!   same agent dir (the pickers follow once the models are found again).
//! - `_unharnessed/providers/set_api_key` `{ providerId, apiKey }` and
//!   `_unharnessed/providers/logout` `{ providerId }` answer
//!   `{ providers, outcome, message? }` (outcome `done`, `failed` or
//!   `cancelled`; `message` is the status line, or the error to show).
//! - The local model servers ([`uh_core::models::local`]):
//!   `_unharnessed/providers/local_scan` answers `{ servers }`, those
//!   running at their usual addresses; `_unharnessed/providers/local_probe`
//!   `{ baseUrl, apiKey? }` answers `{ server }` or `{ error: { kind,
//!   message } }`; `_unharnessed/providers/local_save` (a `SaveServer`) and
//!   `_unharnessed/providers/local_remove` `{ providerId }` write
//!   models.json and answer as `set_api_key`. A local server's row carries
//!   `local: { baseUrl, models }`.

use std::path::PathBuf;
use std::sync::Arc;

use serde::Serialize;
use serde_json::{json, Value};

use crate::provider_auth::{
    AuthStatusStyle, ProviderAuthCommands, ProviderAuthOutcome, ProviderRow,
};

use uh_core::models::local;

use super::jsonrpc;
use super::producer::FrameSink;

pub(super) const LIST: &str = "_unharnessed/providers/list";
pub(super) const RELOAD: &str = "_unharnessed/providers/reload";
pub(super) const SET_API_KEY: &str = "_unharnessed/providers/set_api_key";
pub(super) const LOGOUT: &str = "_unharnessed/providers/logout";
const LOCAL_SCAN: &str = "_unharnessed/providers/local_scan";
const LOCAL_PROBE: &str = "_unharnessed/providers/local_probe";
const LOCAL_SAVE: &str = "_unharnessed/providers/local_save";
const LOCAL_REMOVE: &str = "_unharnessed/providers/local_remove";

/// The provider surface of one connection: the composition root's flows.
#[derive(Clone)]
pub(super) struct Providers {
    auth: Arc<dyn ProviderAuthCommands>,
    /// Where models.json is, with the local servers.
    agent_dir: Arc<PathBuf>,
    /// Signalled when an API key or a logout changed the stored
    /// credentials: the model pickers follow.
    auth_changes: Arc<tokio::sync::Notify>,
}

/// What a credential is: the only kind is an API key (TS `method`).
const METHOD_API_KEY: &str = "apiKey";

/// How the client logs the row in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
enum Login {
    /// The client asks for the key and calls `set_api_key`.
    ApiKey,
}

/// One provider row as the client shows it.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct ProviderEntry {
    id: String,
    name: String,
    method: &'static str,
    login: Login,
    /// A usable credential of this kind exists.
    connected: bool,
    /// The credential is in auth.json, so `logout` removes it. A key from
    /// the environment or models.json is connected but not removable.
    removable: bool,
    /// Where an outside credential comes from (`env: OPENAI_API_KEY`), or
    /// why the row is not connected (`expired`).
    #[serde(skip_serializing_if = "Option::is_none")]
    note: Option<String>,
    /// A local server's address and models, from models.json.
    #[serde(skip_serializing_if = "Option::is_none")]
    local: Option<LocalEntry>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct LocalEntry {
    base_url: String,
    models: Vec<String>,
}

impl Providers {
    pub(super) fn new(auth: Arc<dyn ProviderAuthCommands>, agent_dir: PathBuf) -> Self {
        Providers {
            auth,
            agent_dir: Arc::new(agent_dir),
            auth_changes: Arc::new(tokio::sync::Notify::new()),
        }
    }

    /// Signalled after each API key or logout that went through.
    pub(super) fn auth_changes(&self) -> Arc<tokio::sync::Notify> {
        Arc::clone(&self.auth_changes)
    }

    /// Handle one `_unharnessed/providers/*` request. `false`: not one of
    /// ours.
    pub(super) async fn handle_request(
        &self,
        id: &Value,
        method: &str,
        params: &Value,
        tx: &FrameSink,
    ) -> bool {
        let reply = match method {
            LIST => Ok(json!({ "providers": self.entries().await })),
            RELOAD => {
                self.auth_changes.notify_one();
                Ok(json!({ "providers": self.entries().await }))
            }
            SET_API_KEY => self.set_api_key(params).await,
            LOGOUT => self.logout(params).await,
            LOCAL_SCAN => Ok(json!({ "servers": local::scan().await })),
            LOCAL_PROBE => local_probe(params).await,
            LOCAL_SAVE => self.local_save(params).await,
            LOCAL_REMOVE => self.local_remove(params).await,
            _ => return false,
        };
        let _ = tx
            .send_response(match reply {
                Ok(result) => jsonrpc::response(id, &result),
                Err(details) => super::mcp::invalid_params(id, &details),
            })
            .await;
        true
    }

    async fn set_api_key(&self, params: &Value) -> Result<Value, String> {
        let provider_id = super::mcp::string_param(params, "providerId")?;
        let row = self
            .row(&provider_id)
            .await
            .ok_or_else(|| format!("no API key login for provider {provider_id}"))?;
        // A pasted key often carries a trailing newline.
        let api_key = params.get("apiKey").and_then(Value::as_str).map(str::trim);
        let outcome = self.auth.login(&row, api_key).await;
        Ok(self.settled(outcome).await)
    }

    async fn logout(&self, params: &Value) -> Result<Value, String> {
        let provider_id = super::mcp::string_param(params, "providerId")?;
        let row = self
            .auth
            .logout_options()
            .await
            .into_iter()
            .find(|row| row.id == provider_id)
            .ok_or_else(|| format!("no stored credential for provider {provider_id}"))?;
        let outcome = self.auth.logout(&row).await;
        Ok(self.settled(outcome).await)
    }

    async fn local_save(&self, params: &Value) -> Result<Value, String> {
        let request: local::SaveServer =
            serde_json::from_value(params.clone()).map_err(|error| error.to_string())?;
        let models_json = self.agent_dir.join("models.json");
        let saved = tokio::task::spawn_blocking(move || {
            let id = local::save_server(&models_json, &request)?;
            let count = request.models.len();
            Ok(format!(
                "{count} model{} of {id} in the model menu",
                if count == 1 { "" } else { "s" }
            ))
        })
        .await
        .map_err(|error| error.to_string())?;
        Ok(self.settled(local_outcome(saved)).await)
    }

    async fn local_remove(&self, params: &Value) -> Result<Value, String> {
        let provider_id = super::mcp::string_param(params, "providerId")?;
        let models_json = self.agent_dir.join("models.json");
        let removed = tokio::task::spawn_blocking(move || {
            local::remove_server(&models_json, &provider_id)?;
            Ok(format!("{provider_id} removed"))
        })
        .await
        .map_err(|error| error.to_string())?;
        Ok(self.settled(local_outcome(removed)).await)
    }

    /// The row the client means, by provider id.
    async fn row(&self, provider_id: &str) -> Option<ProviderRow> {
        self.auth
            .login_options()
            .await
            .into_iter()
            .find(|row| row.id == provider_id)
    }

    async fn settled(&self, outcome: ProviderAuthOutcome) -> Value {
        if matches!(outcome, ProviderAuthOutcome::Status(_)) {
            self.auth_changes.notify_one();
        }
        let (outcome, message) = match outcome {
            ProviderAuthOutcome::Status(message) => ("done", Some(message)),
            ProviderAuthOutcome::Error(message) => ("failed", Some(message)),
            ProviderAuthOutcome::Cancelled => ("cancelled", None),
        };
        let mut result = json!({ "providers": self.entries().await, "outcome": outcome });
        if let Some(message) = message {
            result["message"] = json!(message);
        }
        result
    }

    /// The login rows (connected first), with what removes or explains them.
    async fn entries(&self) -> Vec<ProviderEntry> {
        let models_json = self.agent_dir.join("models.json");
        let servers = tokio::task::spawn_blocking(move || local::local_providers(&models_json));
        let (rows, stored, servers) = tokio::join!(
            self.auth.login_options(),
            self.auth.logout_options(),
            servers,
        );
        let servers = servers.unwrap_or_default();
        let entries: Vec<ProviderEntry> = rows
            .iter()
            .map(|row| {
                let server = servers.iter().find(|server| server.id == row.id);
                // A local server's key is in models.json, which the agent's
                // auth status does not read: its models are in the pickers.
                let connected = server.is_some()
                    || matches!(
                        row.status.as_ref().map(|status| status.style),
                        Some(AuthStatusStyle::Success)
                    );
                let removable = stored.iter().any(|credential| credential.id == row.id);
                let note = row.status.as_ref().and_then(|status| {
                    let outside = connected && !removable;
                    (outside || status.style == AuthStatusStyle::Warning)
                        .then(|| status.label.clone())
                });
                ProviderEntry {
                    id: row.id.clone(),
                    name: server.map_or_else(|| row.name.clone(), |server| server.name.clone()),
                    method: METHOD_API_KEY,
                    login: Login::ApiKey,
                    connected,
                    removable,
                    note,
                    local: server.map(|server| LocalEntry {
                        base_url: server.base_url.clone(),
                        models: server.models.clone(),
                    }),
                }
            })
            .collect();
        entries
    }
}

/// `local_probe`: the server, or why it could not be read, as a result
/// the client shows.
async fn local_probe(params: &Value) -> Result<Value, String> {
    let base_url = super::mcp::string_param(params, "baseUrl")?;
    let api_key = params.get("apiKey").and_then(Value::as_str);
    Ok(match local::probe(&base_url, api_key).await {
        Ok(server) => json!({ "server": server }),
        Err(error) => json!({ "error": error }),
    })
}

fn local_outcome(written: Result<String, String>) -> ProviderAuthOutcome {
    match written {
        Ok(message) => ProviderAuthOutcome::Status(message),
        Err(message) => ProviderAuthOutcome::Error(message),
    }
}
