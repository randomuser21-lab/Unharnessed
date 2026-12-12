//! The manager body: options, the resolved-integration record, auth gating and
//! the ACP/generic-server queries. The `mcp.*` host-request handlers live in
//! [`host_requests`], the ACP session-server fence in [`acp`], and the
//! cards/inventory views in [`super::plugin_views`].

use std::collections::HashMap;
use std::sync::Arc;

use crate::auth::manager::AuthStorage;

use super::config::{AcpMcpServerConfig, McpServerConfig};
use super::connection_store::{McpConnectionRecord, McpConnectionStore};
use super::plugin_views::{
    bearer_token_present, build_connection_views, build_plugin_views, AcpServerRow,
};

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
    /// Legacy auth shim: the MCP manager keeps no credential store (there
    /// is nothing left that persists an MCP credential), so it is accepted
    /// and ignored. It stays on the struct only for its remaining callers;
    /// delete it with them.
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
    pub(crate) get_user_servers:
        Box<dyn Fn() -> Option<HashMap<String, McpServerConfig>> + Send + Sync>,
    pub(crate) integrations: HashMap<String, ResolvedIntegration>,
    pub(crate) connection_store: std::sync::Arc<std::sync::Mutex<McpConnectionStore>>,
    acp_servers: std::sync::Arc<std::sync::Mutex<HashMap<String, AcpMcpServerConfig>>>,
    acp_owner_id: std::sync::Mutex<Option<String>>,
}

impl McpManager {
    #[must_use]
    pub fn new(options: McpManagerOptions) -> Self {
        // `options.auth_storage` is deliberately dropped: see its field doc.
        let agent_dir = options.agent_dir;
        let connection_store = std::sync::Arc::new(std::sync::Mutex::new(match &agent_dir {
            Some(dir) => McpConnectionStore::open(dir.join("mcp-connections.json")),
            None => McpConnectionStore::in_memory(),
        }));
        let mut manager = Self {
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

    /// Re-read settings and re-resolve [`Self::integrations`] in place.
    ///
    /// The integrations are this session's snapshot: host handlers
    /// registered before the refresh keep the copy they captured, and the
    /// views read the snapshot too. A settings edit therefore reaches the
    /// running MCP surface only through a restart (the product already
    /// answers `restart: true`).
    pub fn refresh(&mut self) {
        self.resolve_integrations();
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
            return bearer_token_present(env_var);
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
                // The name check first: `is_authed` reads the environment and
                // must not run for integrations filtered out anyway.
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
                    server,
                    uses_oauth: super::uses_oauth(&config),
                    config,
                },
            );
        }
        self.integrations = integrations;
    }

    /// Records keyed by connectionId (view + status computations). Re-reads
    /// the file first: another process (the interactive client, another
    /// daemon worker) may have written since this store opened.
    pub(crate) fn records_by_id(&self) -> HashMap<String, McpConnectionRecord> {
        let mut store = self.connection_store.lock().unwrap();
        store.load();
        store
            .records()
            .into_iter()
            .map(|record| (record.connection_id.clone(), record))
            .collect()
    }

    /// The user-declared servers of this manager's resolved snapshot (not a
    /// fresh settings read: the session keeps the photo it started with).
    fn resolved_user_servers(&self) -> HashMap<String, McpServerConfig> {
        self.integrations
            .iter()
            .map(|(name, integration)| (name.clone(), integration.config.clone()))
            .collect()
    }

    /// The plugin views for the `/mcp` surface: the user-declared servers,
    /// connected-first.
    pub fn plugin_views(&self) -> Vec<super::plugin_views::McpPluginView> {
        let records = self.records_by_id();
        build_plugin_views(&self.resolved_user_servers(), &records)
    }

    /// The kernel connection inventory for `mcp.list_connections`: the
    /// user-declared servers plus the session-scoped ACP servers, one row
    /// per dispatchable account.
    pub fn connection_views(
        &self,
        acp_servers: &[super::AcpMcpServerConfig],
    ) -> Vec<super::plugin_views::McpConnectionView> {
        let records = self.records_by_id();
        build_connection_views(
            &self.resolved_user_servers(),
            &records,
            &AcpServerRow::from_configs(acp_servers),
        )
    }

    /// The handles one connection acts through (records): gathered under a
    /// short manager lock, used freely.
    pub fn connection_handles(&self) -> McpConnectionHandles {
        McpConnectionHandles {
            store: Arc::clone(&self.connection_store),
        }
    }
}

/// The handles for one connection's remove flow.
#[derive(Clone)]
pub struct McpConnectionHandles {
    store: Arc<std::sync::Mutex<McpConnectionStore>>,
}

/// Remove one connection's record from the connections file - the view's
/// remove-account action. Blocking file I/O: callers on an async runtime
/// run it on a blocking thread.
///
/// # Errors
///
/// Returns a human-readable error when the connection record cannot be
/// written.
///
/// # Panics
///
/// Panics if the connection store mutex is poisoned.
pub fn remove_mcp_connection(handles: &McpConnectionHandles, server: &str) -> Result<(), String> {
    let mut store = handles.store.lock().unwrap();
    store
        .remove(server)
        .map_err(|error| format!("connection record write failed: {error}"))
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

#[cfg(test)]
mod records_reload_tests {
    use super::*;
    use serde_json::json;

    /// How it can fail: `records_by_id` serves the store's open-time cache,
    /// so a record written by another process after the manager started is
    /// invisible until a restart.
    #[test]
    fn records_by_id_reloads_the_connections_file() {
        let dir = tempfile::tempdir().unwrap();
        let manager = McpManager::new(McpManagerOptions {
            auth_storage: AuthStorage::default(),
            get_user_servers: Box::new(|| None),
            agent_dir: Some(dir.path().to_path_buf()),
        });
        assert!(manager.records_by_id().is_empty());
        std::fs::write(
            dir.path().join("mcp-connections.json"),
            json!({
                "version": 1,
                "connections": {
                    "fresh": {
                        "connectionId": "fresh",
                        "serviceId": "fresh",
                        "endpoint": "https://fresh.example/mcp",
                        "label": "Fresh",
                        "status": "connected",
                        "createdAt": 1,
                        "updatedAt": 2
                    }
                }
            })
            .to_string(),
        )
        .unwrap();
        assert!(manager.records_by_id().contains_key("fresh"));
    }
}
