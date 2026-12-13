//! The ACP session servers: owner-fenced replacement of the configs an ACP
//! client supplied for this session, plus the read the `mcp.config` handler
//! and the connection inventory use.

use std::collections::HashMap;

use super::{AcpMcpServerConfig, McpManager};

impl McpManager {
    /// Whether ACP server configs owned by `owner_id` may be released.
    ///
    /// # Panics
    ///
    /// Panics if the ACP owner mutex is poisoned.
    #[must_use]
    pub fn can_release_acp_servers(&self, owner_id: &str) -> bool {
        self.acp_owner_id
            .lock()
            .unwrap()
            .as_deref()
            .is_none_or(|owner| owner == owner_id)
    }

    /// Replace the ACP-supplied session servers, fenced by owner. Returns
    /// `false` when nothing changed (or when clearing servers the owner does
    /// not own), and `true` after a replacement.
    ///
    /// The owner fence is read and written under the ACP server lock, so the
    /// check and the replacement are one critical section: two owners cannot
    /// both pass the fence.
    ///
    /// # Errors
    ///
    /// Returns an error when `owner_id` is empty, another client owns the
    /// ACP server configuration, or two servers share a name.
    ///
    /// # Panics
    ///
    /// Panics if the ACP server or ACP owner mutexes are poisoned.
    pub fn replace_acp_servers(
        &self,
        servers: &[AcpMcpServerConfig],
        owner_id: &str,
    ) -> anyhow::Result<bool> {
        if owner_id.is_empty() {
            anyhow::bail!("ACP MCP owner id is required");
        }
        let mut next: HashMap<String, AcpMcpServerConfig> = HashMap::new();
        for server in servers {
            if next.contains_key(server.name()) {
                anyhow::bail!("Duplicate ACP MCP server: {}", server.name());
            }
            next.insert(server.name().to_string(), server.clone());
        }
        // Lock order: the servers mutex, then the owner mutex. Every other
        // reader takes at most one of the two.
        let mut acp_servers = self.acp_servers.lock().unwrap();
        let mut owner = self.acp_owner_id.lock().unwrap();
        if servers.is_empty() && owner.as_deref() != Some(owner_id) {
            return Ok(false);
        }
        if !servers.is_empty() && owner.as_deref().is_some_and(|current| current != owner_id) {
            anyhow::bail!("ACP MCP configuration is owned by another client");
        }
        let unchanged = next.len() == acp_servers.len()
            && next.iter().all(|(name, config)| {
                acp_servers
                    .get(name)
                    .is_some_and(|current| current == config)
            });
        if unchanged {
            return Ok(false);
        }
        *acp_servers = next;
        *owner = (!servers.is_empty()).then(|| owner_id.to_string());
        Ok(true)
    }

    /// The ACP session servers currently admitted, one config per server
    /// name.
    ///
    /// # Panics
    ///
    /// Panics if the ACP server mutex is poisoned.
    #[must_use]
    pub fn get_acp_servers(&self) -> Vec<AcpMcpServerConfig> {
        self.acp_servers.lock().unwrap().values().cloned().collect()
    }
}
