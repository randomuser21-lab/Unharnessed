//! Outbound request frames: the newline-delimited JSON the manager writes to
//! the kernel's stdin, in the exact field order the runtime expects.

use serde::Serialize;
use serde_json::Value;

/// One request frame. This is the single wire definition: variant and field
/// order are the contract (`type` tag first, fields in declaration order, the
/// request id added last by [`Self::to_frame`]).
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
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
            Request::Shutdown => "shutdown",
        }
    }

    /// The frame as a JSON `Value`, without its request id: the reference the
    /// byte-level [`Self::to_frame`] test compares against.
    ///
    /// # Panics
    ///
    /// Panics when a payload cannot be serialized (a request frame always
    /// serializes, so this only fires on a programming error).
    #[cfg(test)]
    #[must_use]
    pub fn to_json(&self) -> Value {
        serde_json::to_value(self).expect("request frames serialize")
    }

    /// Serialize one wire frame, including its request id, in the exact field
    /// order `to_json` plus `frame["id"]` produces. Writing straight into the
    /// output buffer avoids building a `Value` for every request.
    ///
    /// # Errors
    ///
    /// Returns a `serde_json::Error` when a payload cannot be serialized.
    pub fn to_frame(&self, id: &str) -> serde_json::Result<String> {
        /// A frame with its trailing request id.
        #[derive(Serialize)]
        struct WithId<'a> {
            #[serde(flatten)]
            frame: &'a Request,
            id: &'a str,
        }
        serde_json::to_string(&WithId { frame: self, id })
    }
}
