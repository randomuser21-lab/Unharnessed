//! The connection's shared state: the hosted session slot ([`ConnectionState`]),
//! the composition-root inputs ([`AcpModeState`]) and the session-file lease
//! bookkeeping ([`AcpSessionLease`]).

use std::path::{Path, PathBuf};
use std::sync::Arc;

use tokio::sync::Mutex;

use uh_core::session_engine::engine::SessionEngine;

use super::config_options::{self, ProviderTargetSlot};
use super::in_process_config::InProcessConfig;
use super::producer;
use super::session::AcpSession;

/// The hosted-session slot plus the in-flight admission bookkeeping.
#[derive(Default)]
pub(crate) struct ConnectionState {
    pub(super) session: Option<SessionEntry>,
    pub(super) session_new_in_flight: bool,
    pub(super) session_close_in_flight: bool,
}

/// Composition-root inputs shared by every handler: the engine plus the
/// fixed process identity (cwd, version) and the session-command inputs
/// (resolved model, api key, agent dir).
#[derive(Clone)]
pub(crate) struct AcpModeState {
    pub(super) engine: Arc<SessionEngine>,
    pub(super) actual_cwd: Arc<PathBuf>,
    pub(super) product_version: Arc<String>,
    /// The session's live model (TS `state.model`): the composition's
    /// resolved model at admission, updated by a picker model switch so
    /// the session-command executors (`/compact`) follow the
    /// switched model, exactly like the TS session's own calls.
    pub(super) model: Arc<Mutex<Option<uh_types::ai::Model>>>,
    /// The session's live request key: follows a picker model switch's
    /// registry resolution, so the session-command executors authenticate
    /// against the switched model's provider (TS re-resolves auth with
    /// the model).
    pub(super) api_key: Arc<Mutex<Option<String>>>,
    /// The serialized config queue (TS `configTask`): picker switches and
    /// the trigger-consuming arms observe one another through it, so an
    /// arm never reads the pre-switch model mid-switch.
    pub(super) config_queue: Arc<tokio::sync::Mutex<()>>,
    /// Count of config refreshes still running (agent-end, auth change,
    /// login/logout, `session/set_config_option`). The turn's terminal
    /// framing waits on this (not just the queue mutex): a refresh task
    /// can be spawned but not yet have taken the mutex when the turn
    /// settles, and waiting on the mutex alone would let its
    /// `config_option_update` land after terminal quiescence.
    pub(super) config_refresh_pending: Arc<tokio::sync::watch::Sender<u64>>,
    pub(super) agent_dir: Arc<PathBuf>,
    pub(super) provider_target: ProviderTargetSlot,
    /// The service-tier preference (the fast-mode toggle, persisted as
    /// the settings default): the live target carries it clamped to the
    /// current model.
    pub(super) service_tier: Arc<Mutex<uh_types::ai::ServiceTier>>,
    /// Session-scoped MCP servers live on the connection, exactly like the
    /// TS process-lifetime manager: one owner id fences them and
    /// `session/close` releases. Shared with the engine's prompt gating.
    pub(super) mcp: Arc<std::sync::Mutex<uh_core::mcp::McpManager>>,
    pub(super) mcp_owner_id: Arc<String>,
    /// The names admitted on this connection. A std mutex: the lock is never
    /// held across an await, so the release can run from a drop guard (an
    /// async mutex could not be taken there).
    pub(super) mcp_server_names: Arc<std::sync::Mutex<Vec<String>>>,
    /// The session file's runtime lease, released by `session/close` and
    /// re-taken before a replacement session is admitted.
    pub(super) session_lease: Arc<std::sync::Mutex<AcpSessionLease>>,
    /// The cached model discovery (TS `refreshAvailableModels`'s memo): a
    /// fresh registry per discovery rebuilds the whole catalog, so the
    /// available list is reused until the auth document or `models.toml`
    /// changes (or a catalog refresh forces it). Guarded by the config
    /// queue like the rest of the picker state.
    pub(super) model_catalog: Arc<tokio::sync::Mutex<config_options::ModelCatalogCache>>,
    /// Publication counters shared by every session on this connection.
    /// `session/close` fences a producer and a replacement `session/new`
    /// builds a new one, so reusing these keeps both `eventSequence` and
    /// `promptTurnId` strictly increasing across the whole connection.
    pub(super) counters: Arc<producer::ConnectionCounters>,
}

impl AcpModeState {
    /// Take back the lease a previous `session/close` gave up, before a
    /// replacement session writes the same backing file. A refusal is an
    /// admission error, never a second writer. The lease work (file I/O,
    /// fsync, retry sleeps) blocks, so it runs on the blocking pool, and the
    /// lease lock is only ever taken there.
    pub(super) async fn reacquire_session_lease(&self) -> std::result::Result<(), String> {
        let current = {
            let persistence = self.engine.session.shared_persistence();
            let guard = persistence.lock().await;
            guard.get_session_file().map(Path::to_path_buf)
        };
        let lease = Arc::clone(&self.session_lease);
        let agent_dir = Arc::clone(&self.agent_dir);
        tokio::task::spawn_blocking(move || {
            let mut lease = lease
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            lease.reacquire(current.as_deref(), &agent_dir)
        })
        .await
        .map_err(|error| format!("session lease task failed: {error}"))?
    }

    /// Give up the session file once it is fenced and its kernel flushed:
    /// another process may resume it while this connection stays open. The
    /// release fsyncs the file tail, so it runs on the blocking pool too.
    pub(super) async fn release_session_lease(&self) {
        let lease = Arc::clone(&self.session_lease);
        let _ = tokio::task::spawn_blocking(move || {
            lease
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .release();
        })
        .await;
    }

    /// The watcher gave up on the old writer: keep the hold but refuse any
    /// replacement session (a live writer must not gain a second one).
    pub(super) fn abandon_session_lease(&self) {
        self.session_lease
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .abandoned = true;
    }

    /// The session's current model (the live slot the picker switch
    /// updates).
    pub(super) async fn current_model(&self) -> Option<uh_types::ai::Model> {
        self.model.lock().await.clone()
    }

    /// The session's current request key (the live slot the picker switch
    /// updates).
    pub(super) async fn current_api_key(&self) -> Option<String> {
        self.api_key.lock().await.clone()
    }

    /// The session's model and request key read as ONE pair through the
    /// serialized config queue: a picker model switch holds the same
    /// queue while it swaps the slots, so a boundary arm or a
    /// session-command executor cannot authenticate with the pre-switch
    /// model and the switched provider's key (a torn pair).
    pub(super) async fn model_and_api_key(&self) -> (Option<uh_types::ai::Model>, Option<String>) {
        let _guard = self.config_queue.lock().await;
        (
            self.model.lock().await.clone(),
            self.api_key.lock().await.clone(),
        )
    }
}

/// The runtime lease for this process's one session file. ACP's engine
/// keeps the same backing file across a close and a replacement
/// `session/new`/`session/load`, so the lease follows the admitted session
/// rather than the process: close gives it up, admission takes it again.
#[derive(Default)]
pub(crate) struct AcpSessionLease {
    /// The file the startup lease guarded. Set only when a lease was
    /// actually acquired (`--no-session` and a failed fresh acquire leave
    /// it unset, so admission never introduces a hold that was not ours).
    pub(super) path: Option<PathBuf>,
    pub(super) held: Option<crate::lease::SessionLease>,
    /// A close watcher could not prove the old writer gone: the lease is
    /// kept (releasing it would admit a second writer) but no replacement
    /// may take it back.
    pub(super) abandoned: bool,
}

impl AcpSessionLease {
    pub(super) fn new(held: Option<crate::lease::SessionLease>) -> Self {
        Self {
            path: held.as_ref().map(|lease| lease.session_path.clone()),
            held,
            abandoned: false,
        }
    }

    /// Drop our hold. `SessionLease::release` is token-checked, so a
    /// replacement lease acquired by another process in the gap is never
    /// removed here.
    pub(super) fn release(&mut self) {
        if self.abandoned {
            // The abandoned lease may still guard a live writer: giving it
            // up would admit a second writer on the same file. Leak the
            // hold so its `Drop` cannot release it either; once this
            // process is gone, the next acquisition's dead-pid reclaim
            // removes the directory.
            if let Some(held) = self.held.take() {
                std::mem::forget(held);
            }
            return;
        }
        if let Some(held) = self.held.take() {
            held.release();
        }
    }

    /// Take the lease back before a replacement session can write the
    /// same file. Another live owner in the gap answers with the normal
    /// session-hold refusal instead of an admitted second writer. The
    /// manager's current path is preferred so a symlinked sessions dir
    /// keeps the same opened-path form the window cache was keyed by.
    fn reacquire(
        &mut self,
        current_path: Option<&Path>,
        agent_dir: &Path,
    ) -> std::result::Result<(), String> {
        // An abandoned lease still belongs to a writer that never stopped:
        // taking it back would let a second writer into the same file.
        if self.abandoned {
            return Err(
                "the previous ACP session's writer never stopped; restart unharnessed to reuse this session file"
                    .to_string(),
            );
        }
        // No startup lease (`--no-session`, or a failed fresh acquire):
        // never introduce a hold this process did not already own.
        let Some(leased_path) = self.path.as_deref() else {
            return Ok(());
        };
        if self.held.is_some() {
            return Ok(());
        }
        let path = current_path.unwrap_or(leased_path);
        match crate::lease::acquire_runtime_session_lease(path, agent_dir) {
            Ok(lease) => {
                self.held = Some(lease);
                Ok(())
            }
            Err(error) => {
                let Some(active) = error.downcast_ref::<crate::lease::SessionAlreadyActiveError>()
                else {
                    return Err(format!(
                        "could not verify the session file is not held: {error:#}"
                    ));
                };
                Err(crate::hold_refusal::refusal_message(
                    &crate::hold_refusal::HoldIdentity {
                        pid: active.holder_pid,
                        active_session_id: active.active_session_id.clone(),
                    },
                    Some(path),
                ))
            }
        }
    }
}

impl Drop for AcpSessionLease {
    fn drop(&mut self) {
        // Route the field's drop through `release`: an abandoned lease must
        // not be released by `SessionLease`'s own `Drop` (a live writer may
        // still own the file; the dead-pid reclaim handles it later).
        self.release();
    }
}

/// One hosted session and its in-flight prompt turn, if any.
pub(crate) struct SessionEntry {
    pub(super) session: Arc<AcpSession>,
    pub(super) prompt_task: Option<tokio::task::JoinHandle<()>>,
    /// Woken whenever `prompt_task` is set or cleared. A client prompt that
    /// found a wake turn holding the session parks on this instead of polling
    /// the slot, so an idle session parked behind a wake wakes zero times a
    /// second (the previous 50 ms poll woke ~20 times a second).
    pub(super) prompt_task_signal: Arc<tokio::sync::Notify>,
    /// The running turn is a wake the agent started (a client prompt
    /// waits for it instead of being refused).
    pub(super) prompt_is_wake: bool,
    /// The picker state (TS `AcpSessionEntry`'s configOptions/models).
    pub(super) config: Arc<InProcessConfig>,
    /// The agent-end refresh subscription (unsubscribed at close so a
    /// closed session stops refreshing — the listener would otherwise
    /// outlive the session and pin its state).
    pub(super) config_refresh: Option<uh_agent::agent::Subscription>,
}
