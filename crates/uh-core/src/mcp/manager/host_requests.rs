//! The `mcp.*` host-request handlers the kernel reaches: `mcp.refresh`,
//! `mcp.config`, `mcp.begin_login` and `mcp.list_connections`.

use std::sync::Arc;

use serde_json::{json, Value};

use crate::kernel::shared::{host_handler, HostRequestHandlers};

use super::catalog_views;
use super::McpManager;

impl McpManager {
    /// Register the `mcp.*` host-request handlers onto a handler map
    /// (TS `McpManager.hostHandlers`): `refresh`/`config`/`begin_login` dispatch
    /// plumbing plus `mcp.list_connections`, the user's connections the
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
        let (auth, acp_servers, acp_servers_for_config, integrations, begin_login) = {
            let manager = manager.lock().unwrap();
            (
                manager.auth_storage.clone(),
                manager.acp_servers.clone(),
                manager.acp_servers.clone(),
                manager.integrations.clone(),
                manager.begin_login.clone(),
            )
        };
        handlers.register(
            "mcp.refresh",
            host_handler(move |payload| {
                let auth = auth.clone();
                let acp_servers = acp_servers.clone();
                Box::pin(async move {
                    let server = payload
                        .data
                        .get("server")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string();
                    if server.is_empty() {
                        return Err(anyhow::anyhow!("mcp.refresh requires a server"));
                    }
                    if acp_servers.lock().unwrap().contains_key(&server) {
                        return Err(anyhow::anyhow!(
                            "ACP MCP server {server} does not use host OAuth"
                        ));
                    }
                    // Re-read the file first: a login from another process
                    // (the interactive client's `/mcp login`) wrote the
                    // credential after this manager cached its store. The
                    // TS manager shares one in-process store; the daemon
                    // worker's store must not serve the stale snapshot.
                    //
                    // The reload reads (and, under contention, retries the
                    // lock on) auth.json: run it on a blocking thread so the
                    // async worker never stalls on disk and the auth mutex is
                    // never held across blocking I/O (which would also stall
                    // the `spawn_blocking` snapshot readers waiting on it).
                    let key = {
                        let auth = auth.clone();
                        let server = server.clone();
                        tokio::task::spawn_blocking(move || {
                            let mut store = auth.blocking_lock();
                            store.reload();
                            store.get_api_key(&catalog_views::mcp_credential_key(&server))
                        })
                        .await
                        .map_err(|error| {
                            anyhow::anyhow!("MCP credential refresh failed: {error}")
                        })?
                    };
                    if key.is_none() {
                        return Err(anyhow::anyhow!(
                            "Could not refresh credentials for {server}"
                        ));
                    }
                    Ok(json!({}))
                })
            }),
        );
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
                        // The static-token marker tells the kernel which
                        // credential store the bearer comes from.
                        let mut config = serde_json::to_value(&integration.config)
                            .map_err(anyhow::Error::new)?;
                        if integration.static_token_eligible {
                            if let Value::Object(map) = &mut config {
                                map.insert("credentialSource".to_string(), json!("static-token"));
                            }
                        }
                        return Ok(config);
                    }
                    serde_json::to_value(&integration.config).map_err(anyhow::Error::new)
                })
            }),
        );
        // Only expose begin_login when an interactive login is actually wired.
        if let Some(begin_login) = begin_login {
            handlers.register(
                "mcp.begin_login",
                host_handler(move |payload| {
                    let begin_login = begin_login.clone();
                    Box::pin(async move {
                        let server = payload
                            .data
                            .get("server")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string();
                        if server.is_empty() {
                            return Err(anyhow::anyhow!("mcp.begin_login requires a server"));
                        }
                        let mut future = std::pin::Pin::from(begin_login(server));
                        future.as_mut().await?;
                        Ok(json!({}))
                    })
                }),
            );
        }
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
