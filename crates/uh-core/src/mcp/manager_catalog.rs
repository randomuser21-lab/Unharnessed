//! The catalog-driven `McpManager` surface: service-catalog resolution
//! (compiled built-ins -> local sources -> remote snapshot) and
//! integrations over resolved descriptors with ENDPOINT PINNING (an
//! installed record keeps its approved endpoint even when the catalog
//! URL moves). Port of the catalog half of
//! `packages/coding-agent/src/core/mcp/mcp-manager.ts` `resolveIntegrations`.
//! The former static-token paste install was removed with the
//! `McpStaticToken` credential shape.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use super::catalog_plugin_views::{
    build_connection_views, build_plugin_views, AcpServerRow, BuildViewsInputs, McpPluginView,
};
use super::catalog_schema::{AuthStrategy, SetupStatus};
use super::connection_store::{McpConnectionRecord, McpConnectionStore};
use super::service_catalog::{
    default_local_catalog_source, resolve_mcp_service_catalog, LocalCatalogSource,
    McpServiceDescriptor,
};
use super::McpServerConfig;
use super::{McpManager, ResolvedIntegration};

/// The remote catalog seam: returns the parsed snapshot when one is
/// available (the default reads the disk cache, then the bundled asset).
pub type RemoteCatalogSourceFn =
    Box<dyn Fn() -> Option<super::catalog_schema::PluginsCatalog> + Send + Sync>;

impl McpManager {
    /// Resolve the service catalog now: compiled built-ins, declared local
    /// sources plus the default `mcp-services.json`, the remote snapshot,
    /// and the durable pins from the connection records. Visible
    /// diagnostics never fail the resolution.
    pub(crate) fn resolve_service_catalog(&mut self) {
        let mut sources: Vec<LocalCatalogSource> = Vec::new();
        if let Some(agent_dir) = self.agent_dir.as_deref() {
            sources.push(default_local_catalog_source(agent_dir));
        }
        if let Some(declared) = &self.get_catalog_sources {
            for path in (declared)() {
                sources.push(LocalCatalogSource {
                    path: expand_tilde(&path),
                    declared: true,
                });
            }
        }
        let remote = self.remote_source.as_ref().and_then(|source| source());
        let catalog_available = remote.is_some();
        let remote_entries = remote.map(|catalog| catalog.entries);
        let records = self.connection_store.lock().unwrap().records();
        self.service_catalog =
            resolve_mcp_service_catalog(&sources, remote_entries.as_deref(), &records);
        self.catalog_available = catalog_available;
    }

    /// The resolved descriptors (host integration + view surfaces).
    pub fn service_descriptors(&self) -> &[McpServiceDescriptor] {
        &self.service_catalog.descriptors
    }

    /// The resolution diagnostics (the picker banner / host logs).
    pub fn service_catalog_diagnostics(&self) -> &[String] {
        &self.service_catalog.diagnostics
    }

    /// Records keyed by connectionId (view + status computations).
    pub(crate) fn records_by_id(&self) -> HashMap<String, McpConnectionRecord> {
        self.connection_store
            .lock()
            .unwrap()
            .records()
            .into_iter()
            .map(|record| (record.connection_id.clone(), record))
            .collect()
    }

    /// The plugin views for the `/mcp` service-catalog surface: the resolved
    /// catalog plus user-declared servers, connected-first.
    pub fn service_catalog_views(&self) -> Vec<McpPluginView> {
        let records = self.records_by_id();
        let user_servers = (self.get_user_servers)().unwrap_or_default();
        build_plugin_views(&BuildViewsInputs {
            services: &self.service_catalog.descriptors,
            user_servers: Some(&user_servers),
            records: &records,
            catalog_available: self.catalog_available,
        })
    }

    /// The kernel connection inventory for `mcp.list_connections` (TS
    /// `buildConnectionViews`): the resolved services plus user-declared
    /// servers plus the session-scoped ACP servers, one row per
    /// dispatchable account.
    pub fn service_catalog_connection_views(
        &self,
        acp_servers: &[super::AcpMcpServerConfig],
    ) -> Vec<super::catalog_plugin_views::McpConnectionView> {
        let records = self.records_by_id();
        let user_servers = (self.get_user_servers)().unwrap_or_default();
        build_connection_views(
            &BuildViewsInputs {
                services: &self.service_catalog.descriptors,
                user_servers: Some(&user_servers),
                records: &records,
                catalog_available: self.catalog_available,
            },
            &AcpServerRow::from_configs(acp_servers),
        )
    }

    /// One descriptor by service id.
    pub fn service_descriptor(&self, service_id: &str) -> Option<&McpServiceDescriptor> {
        self.service_catalog
            .descriptors
            .iter()
            .find(|service| service.service_id == service_id)
    }

    /// The async handles one connection acts through (credential store,
    /// records): gathered under a short manager lock, used freely.
    pub fn connection_handles(&self) -> McpConnectionHandles {
        McpConnectionHandles {
            auth_storage: self.auth_storage_handle(),
            store: std::sync::Arc::clone(&self.connection_store),
        }
    }

}

fn expand_tilde(path: &str) -> PathBuf {
    let Some(home) = uh_types::platform::home_dir() else {
        return PathBuf::from(path);
    };
    if path == "~" {
        return home;
    }
    if let Some(rest) = path.strip_prefix("~/") {
        return home.join(rest);
    }
    PathBuf::from(path)
}

/// The TS `resolveIntegrations` catalog path: every HTTP catalog service is
/// an integration whose config URL is the REPAIR endpoint (an installed
/// record or bound credential) when one exists — the endpoint pin — and the
/// catalog URL otherwise.
impl McpManager {
    pub(crate) fn resolve_integrations_over_catalog(&mut self) {
        self.resolve_service_catalog();
        // Resolution never takes the auth-store lock: construction may run
        // on an async runtime, and the durable RECORD endpoint is the pin.
        let records = self.records_by_id();
        let mut integrations: HashMap<String, ResolvedIntegration> = HashMap::new();
        for service in &self.service_catalog.descriptors {
            if service.transport.endpoint().is_none() {
                continue;
            }
            let uses_oauth = matches!(
                service.auth_strategy,
                AuthStrategy::Oauth | AuthStrategy::Unknown
            );
            // Endpoint pinning from the installed record alone (the
            // credential-bound repair path was removed with MCP OAuth).
            let config_url = records
                .get(&service.service_id)
                .map_or_else(
                    || service.transport.endpoint().expect("checked").to_string(),
                    |record| record.endpoint.clone(),
                );
            integrations.insert(
                service.service_id.clone(),
                ResolvedIntegration {
                    server: service.service_id.clone(),
                    config: http_config(&config_url, uses_oauth),
                    uses_oauth,
                    user_declared: false,
                    credential_free_eligible: service.auth_strategy == AuthStrategy::None
                        && service.setup.status == SetupStatus::Ready,
                },
            );
        }
        // Per-account connections (`acme-2`): each record of a catalog
        // service is its own dispatchable id pinned to its record endpoint.
        for record in records.values() {
            if record.connection_id == record.service_id {
                continue;
            }
            let Some(service) = self
                .service_catalog
                .descriptors
                .iter()
                .find(|service| service.service_id == record.service_id)
            else {
                continue;
            };
            if service.transport.endpoint().is_none() {
                continue;
            }
            if integrations.contains_key(&record.connection_id) {
                continue;
            }
            let uses_oauth = matches!(
                service.auth_strategy,
                AuthStrategy::Oauth | AuthStrategy::Unknown
            );
            let config_url = record.endpoint.clone();
            integrations.insert(
                record.connection_id.clone(),
                ResolvedIntegration {
                    server: record.connection_id.clone(),
                    config: http_config(&config_url, uses_oauth),
                    uses_oauth,
                    user_declared: false,
                    credential_free_eligible: service.auth_strategy == AuthStrategy::None
                        && service.setup.status == SetupStatus::Ready,
                },
            );
        }
        // User-declared servers own their id: one sharing a catalog
        // service's id replaces it.
        let user_servers = (self.get_user_servers)().unwrap_or_default();
        for (server, config) in user_servers {
            integrations.insert(
                server.clone(),
                ResolvedIntegration {
                    server: server.clone(),
                    uses_oauth: super::uses_oauth(&config),
                    user_declared: true,
                    config,
                    credential_free_eligible: false,
                },
            );
        }
        self.integrations = integrations;
    }

    /// The endpoint-pinned URL of an installed connection (the pinning
    /// verifier's read; the config handler serves the same value).
    #[cfg(test)]
    pub(crate) fn integration_endpoint(&self, server: &str) -> Option<String> {
        let integration = self.integrations.get(server)?;
        match &integration.config {
            McpServerConfig::Http { url, .. } => Some(url.clone()),
            McpServerConfig::Stdio { .. } => None,
        }
    }
}

fn http_config(url: &str, uses_oauth: bool) -> McpServerConfig {
    McpServerConfig::Http {
        url: url.to_string(),
        headers: None,
        bearer_token_env_var: None,
        oauth: uses_oauth.then_some(true),
        enabled: None,
        enabled_tools: None,
        disabled_tools: None,
        startup_timeout_ms: None,
        call_timeout_ms: None,
    }
}

/// The async handles for one connection's install/remove flow.
#[derive(Clone)]
pub struct McpConnectionHandles {
    auth_storage: Arc<tokio::sync::Mutex<crate::auth::AuthStorage>>,
    store: Arc<std::sync::Mutex<McpConnectionStore>>,
}

/// Remove one connection: delete its credential and its connection record
/// (the durable endpoint pin) in one step — the view's remove-account
/// action. Returns whether the credential was removed.
///
/// # Errors
///
/// Returns a human-readable error when the connection record cannot be
/// written.
///
/// # Panics
///
/// Panics if the connection store mutex is poisoned.
pub async fn remove_mcp_connection(
    handles: &McpConnectionHandles,
    server: &str,
) -> Result<bool, String> {
    let provider_id = super::catalog_views::mcp_credential_key(server);
    let credential_removed = {
        let mut auth = handles.auth_storage.lock().await;
        auth.remove(&provider_id);
        auth.drain_errors().is_empty()
    };
    let mut store = handles.store.lock().unwrap();
    store
        .remove(server)
        .map_err(|error| format!("connection record write failed: {error}"))?;
    Ok(credential_removed)
}

// The unit battery lives in the child module (manager_catalog::tests);
// its use-super glob resolves through this facade's bindings and re-exports.
#[cfg(test)]
mod tests;
