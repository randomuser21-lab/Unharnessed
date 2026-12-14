//! Provider catalog over ACP: the `_unharnessed/providers/*` methods
//! the terminal UI's model pickers read. There is no key management
//! surface anymore — no key-saving, credential-removal or local-server
//! management methods: the API key and the local servers live in the
//! user's `models.toml`, edited by hand.
//!
//! - `_unharnessed/providers/list` answers `{ providers }`: one row per
//!   provider of the catalog ([`crate::provider_auth::ProviderCatalog`]),
//!   with the local model servers (`uh_core::models::local`) merged in.
//! - `_unharnessed/providers/reload` re-reads the catalog and answers
//!   `{ providers }`: the client sends it after the configuration changed
//!   in another agent on the same agent dir (the pickers follow once the
//!   models are found again).

use std::path::PathBuf;
use std::sync::Arc;

use serde_json::{json, Value};

use crate::provider_auth::ProviderCatalog;

use uh_core::models::local;

use super::jsonrpc;
use super::producer::FrameSink;

pub(super) const LIST: &str = "_unharnessed/providers/list";
pub(super) const RELOAD: &str = "_unharnessed/providers/reload";

/// The provider surface of one connection: the catalog rows.
#[derive(Clone)]
pub(super) struct Providers {
    catalog: Arc<ProviderCatalog>,
    /// Where models.toml is, with the local servers.
    agent_dir: Arc<PathBuf>,
    /// Signalled on a reload: the model pickers follow.
    catalog_changes: Arc<tokio::sync::Notify>,
}

use uh_types::acp::types::{LocalEntry, ProviderEntry};

impl Providers {
    pub(super) fn new(catalog: Arc<ProviderCatalog>, agent_dir: PathBuf) -> Self {
        Providers {
            catalog,
            agent_dir: Arc::new(agent_dir),
            catalog_changes: Arc::new(tokio::sync::Notify::new()),
        }
    }

    /// Signalled after each reload.
    pub(super) fn auth_changes(&self) -> Arc<tokio::sync::Notify> {
        Arc::clone(&self.catalog_changes)
    }

    /// Handle one `_unharnessed/providers/*` request. `false`: not one of
    /// ours.
    pub(super) async fn handle_request(
        &self,
        id: &Value,
        method: &str,
        _params: &Value,
        tx: &FrameSink,
    ) -> bool {
        let reply: Result<Value, String> = match method {
            LIST => Ok(json!({ "providers": self.entries().await })),
            RELOAD => {
                self.catalog_changes.notify_one();
                Ok(json!({ "providers": self.entries().await }))
            }
            _ => return false,
        };
        let _ = tx
            .send_response(match reply {
                Ok(result) => jsonrpc::response(id, &result),
                Err(details) => super::jsonrpc::invalid_params(id, &details),
            })
            .await;
        true
    }

    /// The catalog rows (connected first), with the local servers merged in.
    async fn entries(&self) -> Vec<ProviderEntry> {
        let models_toml = self.agent_dir.join("models.toml");
        let servers = tokio::task::spawn_blocking(move || local::local_providers(&models_toml));
        let (rows, servers) = tokio::join!(self.catalog.rows(), servers);
        let servers = match servers {
            Ok(servers) => servers,
            Err(error) => {
                // Degrade to the catalog rows, but loudly: a panicked
                // local-servers task must not look like "no local servers".
                tracing::warn!(
                    event = "local_providers_failed",
                    "local provider discovery failed: {error}"
                );
                Vec::new()
            }
        };
        rows.iter()
            .map(|row| {
                let server = servers.iter().find(|server| server.id == row.id);
                ProviderEntry {
                    id: row.id.clone(),
                    name: server.map_or_else(|| row.name.clone(), |server| server.name.clone()),
                    connected: row.connected || server.is_some(),
                    local: server.map(|server| LocalEntry {
                        base_url: server.base_url.clone(),
                        models: server.models.clone(),
                    }),
                }
            })
            .collect()
    }
}
