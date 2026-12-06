//! Outbound request frames: the newline-delimited JSON the manager writes to
//! the kernel's stdin, in the exact field order the runtime expects.

use serde::ser::{Error as _, SerializeMap, Serializer as _};
#[cfg(test)]
use serde_json::json;
use serde_json::Value;

/// One request frame.
#[derive(Debug, Clone)]
pub enum Request {
    Execute {
        code: String,
    },
    Interrupt,
    HostReply {
        data: Value,
    },
    Snapshot {
        path: String,
        manifest_path: String,
        max_bytes: u64,
        max_variable_bytes: u64,
        prune_oversized: bool,
    },
    Restore {
        path: String,
        /// The snapshot's own byte caps bound the restore's record reads:
        /// a corrupt or sparse snapshot file cannot force a huge allocation
        /// (the writer enforced these when it framed the payload; the
        /// reader enforces the same limits before every blob read).
        max_bytes: u64,
        max_variable_bytes: u64,
        /// Replace the user namespace wholesale instead of merging into it:
        /// names created after the snapshot was taken are dropped, so a
        /// rewind/fork restores the namespace as it stood at the target
        /// message. The injected surface and `_`-prefixed names always stay.
        replace: bool,
    },
    ListNames,
    McpStatus {
        servers: Vec<String>,
        timeout_ms: u64,
    },
    Shutdown,
}

impl Request {
    #[must_use]
    pub fn type_name(&self) -> &'static str {
        match self {
            Request::Execute { .. } => "execute",
            Request::Interrupt => "interrupt",
            Request::HostReply { .. } => "host_reply",
            Request::Snapshot { .. } => "snapshot",
            Request::Restore { .. } => "restore",
            Request::ListNames => "list_names",
            Request::McpStatus { .. } => "mcp_status",
            Request::Shutdown => "shutdown",
        }
    }

    #[cfg(test)]
    #[must_use]
    pub fn to_json(&self) -> Value {
        match self {
            Request::Execute { code } => json!({ "type": "execute", "code": code }),
            Request::Interrupt => json!({ "type": "interrupt" }),
            Request::HostReply { data } => json!({ "type": "host_reply", "data": data }),
            Request::Snapshot {
                path,
                manifest_path,
                max_bytes,
                max_variable_bytes,
                prune_oversized,
            } => json!({
                "type": "snapshot",
                "path": path,
                "manifest_path": manifest_path,
                "max_bytes": max_bytes,
                "max_variable_bytes": max_variable_bytes,
                "prune_oversized": prune_oversized,
            }),
            Request::Restore {
                path,
                max_bytes,
                max_variable_bytes,
                replace,
            } => json!({
                "type": "restore",
                "path": path,
                "max_bytes": max_bytes,
                "max_variable_bytes": max_variable_bytes,
                "replace": replace,
            }),
            Request::ListNames => json!({ "type": "list_names" }),
            Request::McpStatus {
                servers,
                timeout_ms,
            } => json!({
                "type": "mcp_status",
                "servers": servers,
                "timeout_ms": timeout_ms,
            }),
            Request::Shutdown => json!({ "type": "shutdown" }),
        }
    }

    /// Serialize one wire frame, including its request id, in the exact field
    /// order `to_json` plus `frame["id"]` produces. Writing straight into the
    /// output buffer avoids building a `Value` (and cloning the cell code or
    /// the host reply payload) for every request.
    ///
    /// # Errors
    ///
    /// Returns a `serde_json::Error` when a payload cannot be serialized.
    pub fn to_frame(&self, id: &str) -> serde_json::Result<String> {
        let mut buffer = Vec::with_capacity(128);
        {
            let mut serializer = serde_json::Serializer::new(&mut buffer);
            let mut map = serializer.serialize_map(None)?;
            map.serialize_entry("type", self.type_name())?;
            match self {
                Request::Execute { code } => map.serialize_entry("code", code)?,
                Request::Interrupt | Request::ListNames | Request::Shutdown => {}
                Request::HostReply { data } => map.serialize_entry("data", data)?,
                Request::Snapshot {
                    path,
                    manifest_path,
                    max_bytes,
                    max_variable_bytes,
                    prune_oversized,
                } => {
                    map.serialize_entry("path", path)?;
                    map.serialize_entry("manifest_path", manifest_path)?;
                    map.serialize_entry("max_bytes", max_bytes)?;
                    map.serialize_entry("max_variable_bytes", max_variable_bytes)?;
                    map.serialize_entry("prune_oversized", prune_oversized)?;
                }
                Request::Restore {
                    path,
                    max_bytes,
                    max_variable_bytes,
                    replace,
                } => {
                    map.serialize_entry("path", path)?;
                    map.serialize_entry("max_bytes", max_bytes)?;
                    map.serialize_entry("max_variable_bytes", max_variable_bytes)?;
                    map.serialize_entry("replace", replace)?;
                }
                Request::McpStatus {
                    servers,
                    timeout_ms,
                } => {
                    map.serialize_entry("servers", servers)?;
                    map.serialize_entry("timeout_ms", timeout_ms)?;
                }
            }
            map.serialize_entry("id", id)?;
            map.end()?;
        }
        String::from_utf8(buffer).map_err(serde_json::Error::custom)
    }
}
