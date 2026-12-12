//! Host side of MCP integrations. The protocol itself runs Python-side in the
//! kernel; the host only gates user-declared servers by auth and serves
//! `mcp.*` host requests. (The MCP OAuth login/refresh machinery, the
//! paste-token flow and the external service catalog were removed:
//! only servers declared in the `mcpServers` setting, plus ACP
//! session servers, are dispatchable.)
//!
//! Layout: the settings wire shapes are in [`config`], the manager in
//! [`manager`] (its `mcp.*` host-request handlers in [`manager::host_requests`],
//! its ACP session-server fence in [`manager::acp`]), and the cards /
//! inventory rows for the declared servers in [`plugin_views`].

mod config;
mod connection_store;
pub(crate) mod manager;
mod plugin_views;

pub use config::{AcpMcpServerConfig, EnvRef, McpServerConfig};
pub use manager::{McpManager, McpManagerOptions};
pub use plugin_views::{McpConnectionView, ViewSource};

/// Remove one server's connection record from
/// `<agent_dir>/mcp-connections.json`, under the store's file lock. A
/// missing record (or missing file) is `Ok(false)`, not an error: the
/// settings entry and the record are independent stores.
///
/// # Errors
///
/// Returns a human-readable error when the record file cannot be written
/// (an unreadable or corrupt file is never overwritten).
pub fn remove_connection_record(agent_dir: &std::path::Path, server: &str) -> Result<bool, String> {
    let mut store =
        connection_store::McpConnectionStore::open(agent_dir.join("mcp-connections.json"));
    if !store
        .records()
        .iter()
        .any(|record| record.connection_id == server)
    {
        return Ok(false);
    }
    store
        .remove(server)
        .map_err(|error| format!("connection record write failed: {error}"))?;
    Ok(true)
}

fn uses_oauth(config: &McpServerConfig) -> bool {
    matches!(
        config,
        McpServerConfig::Http {
            oauth: Some(true),
            ..
        }
    )
}

/// Wall-clock milliseconds since the Unix epoch, saturating to `0` on an
/// unreadable clock (the shared `now_ms` shape). Test-only: the record
/// builders that used it were removed with the external service catalog.
#[cfg(test)]
pub(crate) fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or_default(|since| since.as_millis() as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    // How remove_connection_record can fail: it reports a record that was
    // not there, leaves the record on disk, or rewrites a missing file.
    #[test]
    fn connection_records_are_removed_by_server() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mcp-connections.json");
        std::fs::write(
            &path,
            serde_json::json!({
                "version": 1,
                "connections": {
                    "demo": {
                        "connectionId": "demo",
                        "serviceId": "demo",
                        "endpoint": "https://demo.example/mcp",
                        "label": "Demo",
                        "status": "connected",
                        "createdAt": 1,
                        "updatedAt": 2
                    }
                }
            })
            .to_string(),
        )
        .unwrap();
        assert_eq!(remove_connection_record(dir.path(), "demo"), Ok(true));
        assert_eq!(remove_connection_record(dir.path(), "demo"), Ok(false));
        let document: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert!(document["connections"].as_object().unwrap().is_empty());
        // A missing file is a missing record, not an error (and the no-op
        // does not create it).
        let empty = tempfile::tempdir().unwrap();
        assert_eq!(remove_connection_record(empty.path(), "demo"), Ok(false));
        assert!(!empty.path().join("mcp-connections.json").exists());
    }
}
