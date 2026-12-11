//! The manager body: options, the resolved-integration record, auth gating and
//! the ACP/generic-server queries. The `mcp.*` host-request handlers live in
//! [`host_requests`], the ACP session-server fence in [`acp`], and the
//! cards/inventory views in [`super::plugin_views`].

use std::collections::HashMap;
use std::sync::Arc;


use crate::auth::manager::AuthStorage;

use super::config::{AcpMcpServerConfig, McpServerConfig};
use super::connection_store::{McpConnectionRecord, McpConnectionStore};
use super::plugin_views::{build_connection_views, build_plugin_views, AcpServerRow};

mod acp;
mod host_requests;

#[cfg(test)]
mod tests;

/// A resolved integration: a user-declared server entry plus auth state.
#[derive(Debug, Clone)]
// The mirrored TS API shape is deliberate (the booleans are the
// product's own surface, not a refactor target).
#[allow(clippy::struct_excessive_bools)]
pub(crate) struct ResolvedIntegration {
    pub(crate) server: String,
    pub(crate) config: McpServerConfig,
    pub(crate) uses_oauth: bool,
}

/// Options for constructing an [`McpManager`].
pub struct McpManagerOptions {
    pub auth_storage: AuthStorage,
    /// Reads the current `mcpServers` setting; re-read on refresh.
    pub get_user_servers: Box<dyn Fn() -> Option<HashMap<String, McpServerConfig>> + Send + Sync>,
    /// The agent dir: connection records (`mcp-connections.json`) live
    /// here. `None` in embedded hosts (in-memory records).
    pub agent_dir: Option<std::path::PathBuf>,
}

/// Host-side MCP manager: auth gating, config resolution, `mcp.*` host
/// requests, and ACP session servers.
pub struct McpManager {
    auth_storage: Arc<tokio::sync::Mutex<AuthStorage>>,
    pub(crate) get_user_servers:
        Box<dyn Fn() -> Option<HashMap<String, McpServerConfig>> + Send + Sync>,
    pub(crate) integrations: HashMap<String, ResolvedIntegration>,
    pub(crate) connection_store:
        std::sync::Arc<std::sync::Mutex<McpConnectionStore>>,
    acp_servers: std::sync::Arc<std::sync::Mutex<HashMap<String, AcpMcpServerConfig>>>,
    acp_owner_id: std::sync::Mutex<Option<String>>,
}

impl McpManager {
    pub fn new(options: McpManagerOptions) -> Self {
        let agent_dir = options.agent_dir;
        let connection_store = std::sync::Arc::new(std::sync::Mutex::new(match &agent_dir {
            Some(dir) => {
                McpConnectionStore::open(dir.join("mcp-connections.json"))
            }
            None => McpConnectionStore::in_memory(),
        }));
        let mut manager = Self {
            auth_storage: Arc::new(tokio::sync::Mutex::new(options.auth_storage)),
            get_user_servers: options.get_user_servers,
            integrations: HashMap::new(),
            connection_store,
            acp_servers: std::sync::Arc::new(std::sync::Mutex::new(HashMap::new())),
            acp_owner_id: std::sync::Mutex::new(None),
        };
        manager.resolve_integrations();
        manager
    }

    /// The manager over an agent dir's files: its auth store, the
    /// `mcpServers` setting of `cwd` (re-read on each resolve), and its
    /// connection records. No interactive login exists (MCP OAuth was
    /// removed).
    #[must_use]
    pub fn from_settings(cwd: &std::path::Path, agent_dir: &std::path::Path) -> Self {
        let (servers_cwd, servers_agent_dir) = (cwd.to_path_buf(), agent_dir.to_path_buf());
        Self::new(McpManagerOptions {
            auth_storage: AuthStorage::create(agent_dir),
            get_user_servers: Box::new(move || {
                let settings =
                    crate::settings::SettingsManager::create(&servers_cwd, &servers_agent_dir);
                Some(
                    settings
                        .settings()
                        .mcp_servers
                        .clone()
                        .unwrap_or_default()
                        .into_iter()
                        .filter_map(|(server, config)| {
                            match serde_json::from_value::<McpServerConfig>(config) {
                                Ok(parsed) => Some((server, parsed)),
                                Err(error) => {
                                    tracing::warn!(
                                        event = "mcp_error",
                                        server = %server,
                                        "ignoring invalid MCP server config: {error}"
                                    );
                                    None
                                }
                            }
                        })
                        .collect(),
                )
            }),
            agent_dir: Some(agent_dir.to_path_buf()),
        })
    }

    /// Re-read settings and re-resolve integrations; call after a reload.
    pub fn refresh(&mut self) {
        self.resolve_integrations();
    }

    /// The shared auth store the login flow persists into.
    pub(crate) fn auth_storage_handle(&self) -> Arc<tokio::sync::Mutex<AuthStorage>> {
        Arc::clone(&self.auth_storage)
    }

    /// enablement; TS `isAuthed` over the declared servers).
    ///
    /// MCP OAuth was removed: a service that requires an OAuth
    /// credential has no credential shape left to authorize dispatch
    /// and stays gated until the MCP surface is reworked.
    fn is_authed(integration: &ResolvedIntegration) -> bool {
        if !integration.config.is_enabled() {
            return false;
        }
        if matches!(integration.config, McpServerConfig::Stdio { .. }) {
            return true;
        }
        let McpServerConfig::Http {
            bearer_token_env_var,
            ..
        } = &integration.config
        else {
            // Stdio returned above; a non-HTTP config cannot reach here, and
            // the fail-closed answer is the safe one if it ever does.
            return false;
        };
        if let Some(env_var) = bearer_token_env_var {
            // The configured env var is the ONLY credential source for this
            // server.
            return std::env::var(env_var).is_ok_and(|value| !value.trim().is_empty());
        }
        // A user server with neither OAuth nor a token env var is a
        // declared no-auth endpoint: nothing to hold, the kernel handshakes
        // (the views' `declared_no_auth` rule).
        !integration.uses_oauth
    }

    /// The enabled persistent generic servers the system prompt's MCP
    /// guidance names, and the manager the caller keeps for `mcp.*` host
    /// requests.
    #[must_use]
    pub fn prompt_gating(
        user_servers: std::collections::HashMap<String, McpServerConfig>,
        agent_dir: &std::path::Path,
    ) -> (Vec<String>, McpManager) {
        let manager = McpManager::new(McpManagerOptions {
            auth_storage: crate::auth::AuthStorage::create(agent_dir),
            get_user_servers: Box::new(move || Some(user_servers.clone())),
            agent_dir: Some(agent_dir.to_path_buf()),
        });
        (manager.get_enabled_persistent_generic_servers(), manager)
    }

    /// Enabled servers available through the generic kernel API: the
    /// user-declared servers that pass the auth gate.
    pub fn get_enabled_persistent_generic_servers(&self) -> Vec<String> {
        let mut servers: Vec<String> = self
            .integrations
            .values()
            .filter(|integration| {
                // The name check first: `is_authed` reads the auth store and
                // must not run for integrations filtered out anyway (async
                // callers).
                is_generic_server_name(&integration.server) && Self::is_authed(integration)
            })
            .map(|integration| integration.server.clone())
            .collect();
        servers.sort();
        servers
    }

    /// Resolve integrations from the user-declared servers only (the
    /// external service catalog was removed).
    pub(crate) fn resolve_integrations(&mut self) {
        let user_servers = (self.get_user_servers)().unwrap_or_default();
        let mut integrations: HashMap<String, ResolvedIntegration> = HashMap::new();
        for (server, config) in user_servers {
            integrations.insert(
                server.clone(),
                ResolvedIntegration {
                    server: server.clone(),
                    uses_oauth: super::uses_oauth(&config),
                    config,
                },
            );
        }
        self.integrations = integrations;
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

    /// The plugin views for the `/mcp` surface: the user-declared servers,
    /// connected-first.
    pub fn plugin_views(&self) -> Vec<super::plugin_views::McpPluginView> {
        let records = self.records_by_id();
        let user_servers = (self.get_user_servers)().unwrap_or_default();
        build_plugin_views(&user_servers, &records)
    }

    /// The kernel connection inventory for `mcp.list_connections`: the
    /// user-declared servers plus the session-scoped ACP servers, one row
    /// per dispatchable account.
    pub fn connection_views(
        &self,
        acp_servers: &[super::AcpMcpServerConfig],
    ) -> Vec<super::plugin_views::McpConnectionView> {
        let records = self.records_by_id();
        let user_servers = (self.get_user_servers)().unwrap_or_default();
        build_connection_views(
            &user_servers,
            &records,
            &AcpServerRow::from_configs(acp_servers),
        )
    }

    /// The async handles one connection acts through (credential store,
    /// records): gathered under a short manager lock, used freely.
    pub fn connection_handles(&self) -> McpConnectionHandles {
        McpConnectionHandles {
            auth_storage: self.auth_storage_handle(),
            store: Arc::clone(&self.connection_store),
        }
    }
}

/// The async handles for one connection's install/remove flow.
#[derive(Clone)]
pub struct McpConnectionHandles {
    auth_storage: Arc<tokio::sync::Mutex<crate::auth::AuthStorage>>,
    store: Arc<std::sync::Mutex<McpConnectionStore>>,
}

/// Remove one connection: delete its credential and its connection record
/// in one step — the view's remove-account action. Returns whether the
/// credential was removed.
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
    let provider_id = format!("mcp:{server}");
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

fn is_generic_server_name(name: &str) -> bool {
    if name.is_empty() || name.len() > 64 {
        return false;
    }
    let mut chars = name.chars();
    let first = chars.next().expect("checked non-empty");
    if !(first.is_ascii_alphanumeric()) {
        return false;
    }
    chars.all(|char| char.is_ascii_alphanumeric() || char == '_' || char == '-')
}
