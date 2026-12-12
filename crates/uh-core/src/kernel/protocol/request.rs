//! Outbound request frames: the newline-delimited JSON the manager writes to
//! the kernel's stdin, in the exact field order the runtime expects.

use serde::Serialize;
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
    Shutdown,
}

/// The borrowed wire view of one [`Request`]: the single definition behind
/// both [`Request::to_frame`] (production) and [`Request::to_json`] (tests),
/// so the two cannot drift. Variant and field order are the wire contract:
/// the `type` tag first, the request id (added by `to_frame`) last.
#[derive(Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Frame<'a> {
    Execute {
        code: &'a str,
    },
    Interrupt,
    HostReply {
        data: &'a Value,
    },
    Snapshot {
        path: &'a str,
        manifest_path: &'a str,
        max_bytes: u64,
        max_variable_bytes: u64,
        prune_oversized: bool,
    },
    Restore {
        path: &'a str,
        max_bytes: u64,
        max_variable_bytes: u64,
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

    /// Borrow the request as its wire view.
    fn frame(&self) -> Frame<'_> {
        match self {
            Request::Execute { code } => Frame::Execute { code },
            Request::Interrupt => Frame::Interrupt,
            Request::HostReply { data } => Frame::HostReply { data },
            Request::Snapshot {
                path,
                manifest_path,
                max_bytes,
                max_variable_bytes,
                prune_oversized,
            } => Frame::Snapshot {
                path,
                manifest_path,
                max_bytes: *max_bytes,
                max_variable_bytes: *max_variable_bytes,
                prune_oversized: *prune_oversized,
            },
            Request::Restore {
                path,
                max_bytes,
                max_variable_bytes,
                replace,
            } => Frame::Restore {
                path,
                max_bytes: *max_bytes,
                max_variable_bytes: *max_variable_bytes,
                replace: *replace,
            },
            Request::ListNames => Frame::ListNames,
            Request::Shutdown => Frame::Shutdown,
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
        serde_json::to_value(self.frame()).expect("request frames serialize")
    }

    /// Serialize one wire frame, including its request id, in the exact field
    /// order `to_json` plus `frame["id"]` produces. Borrowing the payloads and
    /// writing straight into the output buffer avoids building a `Value` (and
    /// cloning the cell code or the host reply payload) for every request.
    ///
    /// # Errors
    ///
    /// Returns a `serde_json::Error` when a payload cannot be serialized.
    pub fn to_frame(&self, id: &str) -> serde_json::Result<String> {
        /// A frame with its trailing request id.
        #[derive(Serialize)]
        struct WithId<'a> {
            #[serde(flatten)]
            frame: Frame<'a>,
            id: &'a str,
        }
        serde_json::to_string(&WithId {
            frame: self.frame(),
            id,
        })
    }
}
