//! ACP stdio mode: a thin JSON-RPC transport over the session engine.
//!
//! One connection hosts at most one session. `session/new` admits the
//! session (reporting a cwd mismatch instead of adopting one) and
//! advertises the model, reasoning-effort and fast-mode pickers, which
//! follow the provider logins and the model catalog refreshes,
//! `session/prompt`
//! drives one engine turn with follow-up queueing semantics,
//! `session/set_config_option` applies a picker selection, and
//! `session/cancel` / `session/close` stop work. The
//! `_unharnessed/providers/*` methods list the providers
//! (`providers.rs`); the `_unharnessed/settings/*` ones read
//! and write the global settings file (`settings.rs`), the
//! `_unharnessed/mcp/*` ones list the MCP servers and remove their
//! sign-ins (`mcp_servers.rs`), and the `_unharnessed/skills/*` ones list
//! the skills and turn them on or off (`skills.rs`). `session/list` lists
//! the saved conversations, `session/load` replays the one this process
//! resumed, and `_unharnessed/sessions/delete` deletes one (`history.rs`);
//! `_unharnessed/session/rewind` takes the conversation back to before a
//! prompt, to send it again changed (`rewind.rs`). The
//! `_unharnessed/kernel/*` ones show the kernel's background commands and
//! variables (`kernel.rs`). Every frame leaves
//! through one ordered
//! write queue, so responses and `session/update` notifications interleave
//! exactly in publication order. The process exits when stdin closes or
//! SIGTERM comes, after the final kernel snapshot.

/// True when a faux script is driving this process. Debug builds only: the
/// seam is compiled out of release, so a shipped daemon can never be steered
/// by an environment variable.
pub(crate) fn faux_script_active() -> bool {
    cfg!(debug_assertions) && std::env::var_os("UNHARNESSED_FAUX_SCRIPT").is_some()
}

mod commands;
mod compaction_arms;
mod config_options;
mod connection;
mod context_events;
mod events;
mod handler;
mod history;
mod in_process_config;
mod jsonrpc;
mod kernel;
mod mcp;
mod mcp_servers;
pub(crate) use uh_types::acp::{meta, types};
mod producer;
mod prompt;
mod providers;
mod rewind;
mod session;
mod settings;
mod skills;
mod state;
mod steer;
mod transport;
mod usage;

use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde_json::{json, Value};

use config_options::ProviderTargetSlot;
use types::{AcpStopReason, AcpStopReasonResponse};

pub use connection::run_acp_mode;
// The connection state and its session slot are crate-visible: the ACP
// unit-test beds build them directly, exactly as `session/new` does.
#[cfg(test)]
pub(crate) use in_process_config::InProcessConfig;
pub(crate) use state::{AcpModeState, AcpSessionLease, ConnectionState, SessionEntry};

/// Everything the mode needs from the composition root.
pub struct AcpOptions {
    /// The running session engine (`create_session` output).
    pub engine: Arc<uh_core::session_engine::engine::SessionEngine>,
    /// The runtime lease the composition root acquired for this process's
    /// session file. The connection releases it on `session/close` (and at
    /// exit), then re-acquires it before admitting a replacement session.
    pub session_lease: Option<crate::lease::SessionLease>,
    /// The cwd the session actually runs in, fixed at startup.
    pub actual_cwd: PathBuf,
    /// The product version reported in `initialize`.
    pub product_version: String,
    /// The session's resolved model, for session-command executors
    /// (`/compact`) that run their own provider calls.
    pub model: Option<uh_types::ai::Model>,
    /// Resolved request API key for those executors.
    pub api_key: Option<String>,
    /// The agent dir (auth, settings, model catalog).
    pub agent_dir: PathBuf,
    /// The switchable provider target the session's stream reads per call
    /// (the composition's create-time output): a picker model switch swaps
    /// it so the next turn streams on the selected model (TS `setModel`'s
    /// stream re-registration).
    pub provider_target: ProviderTargetSlot,
    /// The provider catalog (the composition root's reader over the
    /// agent dir), served as `_unharnessed/providers/*`.
    pub provider_auth: Arc<crate::provider_auth::ProviderCatalog>,
}

/// The `session/prompt` success response: the terminal stop reason.
pub(super) fn stop_reason_response(stop_reason: AcpStopReason) -> Value {
    serde_json::to_value(AcpStopReasonResponse { stop_reason }).expect("serializes")
}

pub(super) fn internal_error(id: &Value, details: &str) -> Value {
    tracing::error!(event = "acp_error", id = %id, error = %truncate(details));
    jsonrpc::error_response(
        id,
        jsonrpc::INTERNAL_ERROR,
        "Internal error",
        Some(&json!({ "details": details })),
    )
}

/// An error message short enough for one log line: the diagnostic log
/// carries identifiers and counts, never a payload.
fn truncate(text: &str) -> &str {
    text.char_indices()
        .nth(200)
        .map_or(text, |(at, _)| &text[..at])
}

/// Two paths are the same cwd when their canonical forms match, or when they
/// are the same directory on disk (dev/inode) — the bind-mount and
/// case-normalized-FS cases a lexical comparison misses.
pub(super) fn same_cwd(requested: &Path, actual: &Path) -> bool {
    let canonical = |path: &Path| -> PathBuf {
        std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
    };
    let requested = canonical(requested);
    let actual = canonical(actual);
    if requested == actual {
        return true;
    }
    #[cfg(unix)]
    {
        let identity = |path: &Path| -> Option<(u64, u64)> {
            use std::os::unix::fs::MetadataExt;
            let metadata = std::fs::metadata(path).ok()?;
            if metadata.dev() == 0 || metadata.ino() == 0 {
                return None;
            }
            Some((metadata.dev(), metadata.ino()))
        };
        if let (Some(left), Some(right)) = (identity(&requested), identity(&actual)) {
            return left == right;
        }
    }
    false
}
