//! The `mcp.*` host-request handlers the kernel reaches: `mcp.config`
//! and `mcp.list_connections`. (`mcp.begin_login` and `mcp.refresh` were
//! removed with the MCP OAuth login flow.)

use std::sync::Arc;

use serde_json::{json, Value};

use crate::kernel::shared::{host_handler, HostRequestHandlers};

use super::McpManager;

impl McpManager {
    /// Register the `mcp.*` host-request handlers onto a handler map
    /// (TS `McpManager.hostHandlers`): `config` dispatch plumbing plus
    /// `mcp.list_connections`, the user's connections the
    /// kernel's generic `mcp` module reaches for.
    ///
    /// The inventory handler captures this manager so each request serves
    /// LIVE views; view computation reads the blocking auth-store snapshot,
    /// so it runs on a blocking thread.
    ///
    /// # Panics
    ///
    /// The registered handlers panic at request time if the manager or ACP
    /// server mutex is poisoned.
    pub fn register_host_handlers(
        manager: &Arc<std::sync::Mutex<Self>>,
        handlers: &mut HostRequestHandlers,
    ) {
        let (acp_servers_for_config, integrations) = {
            let manager = manager.lock().unwrap();
            (
                manager.acp_servers.clone(),
                manager.integrations.clone(),
            )
        };
        handlers.register(
            "mcp.config",
            host_handler(move |payload| {
                let integrations = integrations.clone();
                let acp_servers = acp_servers_for_config.clone();
                Box::pin(async move {
                    let server = payload
                        .data
                        .get("server")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string();
                    if server.is_empty() {
                        return Err(anyhow::anyhow!("mcp.config requires a server"));
                    }
                    let acp = acp_servers.lock().unwrap().get(&server).cloned();
                    if let Some(acp) = acp {
                        let mut config = serde_json::to_value(acp).unwrap_or(Value::Null);
                        if let Value::Object(map) = &mut config {
                            map.insert("credentialSource".to_string(), json!("acp"));
                        }
                        return Ok(config);
                    }
                    let Some(integration) = integrations.get(&server) else {
                        return Ok(json!({}));
                    };
                    if !integration.user_declared {
                        // A catalog service: the kernel dispatches it through
                        // the same generic API once the host resolves it.
                        let config = serde_json::to_value(&integration.config)
                            .map_err(anyhow::Error::new)?;
                        return Ok(config);
                    }
                    serde_json::to_value(&integration.config).map_err(anyhow::Error::new)
                })
            }),
        );
        let manager = std::sync::Arc::clone(manager);
        handlers.register(
            "mcp.list_connections",
            host_handler(move |_payload| {
                let manager = std::sync::Arc::clone(&manager);
                Box::pin(async move {
                    let connections = tokio::task::spawn_blocking(move || {
                        let manager = manager.lock().unwrap();
                        let acp_servers = manager.get_acp_servers();
                        manager.service_catalog_connection_views(&acp_servers)
                    })
                    .await
                    .map_err(|error| anyhow::anyhow!("MCP inventory read failed: {error}"))?;
                    Ok(json!({ "connections": connections }))
                })
            }),
        );
    }
}
