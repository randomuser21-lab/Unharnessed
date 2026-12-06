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
//! `_unharnessed/providers/*` methods list the providers and run
//! their logins (`providers.rs`); the `_unharnessed/settings/*` ones read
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

mod commands;
mod compaction_arms;
mod config_options;
mod events;
mod goal_continuation;
mod history;
mod in_process_config;
mod jsonrpc;
mod kernel;
mod mcp;
mod mcp_servers;
mod meta;
mod producer;
mod prompt;
mod providers;
mod rewind;
mod session;
mod settings;
mod skills;
mod steer;
mod transport;
mod types;
mod usage;

use std::collections::HashMap;
use tokio::io::AsyncWriteExt;

use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::Result;
use agent_client_protocol::Responder;
use serde_json::{json, Value};
use tokio::sync::Mutex;

use uh_core::autonomous::create_autonomous_runtime_state;
use uh_core::session_engine::engine::SessionEngine;

use meta::UnharnessedSessionMeta;
use producer::UpdateProducer;
use session::AcpSession;
use types::{
    initialize_result, session_id_params, AcpSessionUpdate, AcpStopReason, AcpStopReasonResponse,
    NewSessionParams,
};

use config_options::ProviderTargetSlot;
use in_process_config::{admit_session_config, InProcessConfig};

/// Everything the mode needs from the composition root.
pub struct AcpOptions {
    /// The running session engine (`create_session` output).
    pub engine: Arc<SessionEngine>,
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
    /// The autonomous runtime configuration from the CLI flags.
    pub autonomous_config: Option<uh_core::autonomous::AgentAutonomousConfig>,
    /// The switchable provider target the session's stream reads per call
    /// (the composition's create-time output): a picker model switch swaps
    /// it so the next turn streams on the selected model (TS `setModel`'s
    /// stream re-registration).
    pub provider_target: ProviderTargetSlot,
    /// The provider logins (the composition root's flows over the agent
    /// dir), served as `_unharnessed/providers/*`.
    pub provider_auth: Arc<dyn crate::provider_auth::ProviderAuthCommands>,
}

/// The hosted-session slot plus the in-flight admission bookkeeping.
#[derive(Default)]
struct ConnectionState {
    session: Option<SessionEntry>,
    session_new_in_flight: bool,
    session_close_in_flight: bool,
}

/// Composition-root inputs shared by every handler: the engine plus the
/// fixed process identity (cwd, version) and the session-command inputs
/// (resolved model, api key, agent dir, autonomous config).
#[derive(Clone)]
struct AcpModeState {
    engine: Arc<SessionEngine>,
    actual_cwd: Arc<PathBuf>,
    product_version: Arc<String>,
    /// The session's live model (TS `state.model`): the composition's
    /// resolved model at admission, updated by a picker model switch so
    /// the session-command executors (`/compact`) follow the
    /// switched model, exactly like the TS session's own calls.
    model: Arc<Mutex<Option<uh_types::ai::Model>>>,
    /// The session's live request key: follows a picker model switch's
    /// registry resolution, so the session-command executors authenticate
    /// against the switched model's provider (TS re-resolves auth with
    /// the model).
    api_key: Arc<Mutex<Option<String>>>,
    /// The serialized config queue (TS `configTask`): picker switches and
    /// the trigger-consuming arms observe one another through it, so an
    /// arm never reads the pre-switch model mid-switch.
    config_queue: Arc<tokio::sync::Mutex<()>>,
    /// Count of config refreshes still running (agent-end, auth change,
    /// login/logout, `session/set_config_option`). The turn's terminal
    /// framing waits on this (not just the queue mutex): a refresh task
    /// can be spawned but not yet have taken the mutex when the turn
    /// settles, and waiting on the mutex alone would let its
    /// `config_option_update` land after terminal quiescence.
    config_refresh_pending: Arc<tokio::sync::watch::Sender<u64>>,
    agent_dir: Arc<PathBuf>,
    provider_target: ProviderTargetSlot,
    /// The service-tier preference (the fast-mode toggle, persisted as
    /// the settings default): the live target carries it clamped to the
    /// current model.
    service_tier: Arc<Mutex<uh_types::ai::ServiceTier>>,
    autonomous_config: Option<uh_core::autonomous::AgentAutonomousConfig>,
    /// Session-scoped MCP servers live on the connection, exactly like the
    /// TS process-lifetime manager: one owner id fences them and
    /// `session/close` releases. Shared with the engine's prompt gating.
    mcp: Arc<std::sync::Mutex<uh_core::mcp::McpManager>>,
    mcp_owner_id: Arc<String>,
    mcp_server_names: Arc<Mutex<Vec<String>>>,
    /// The session file's runtime lease, released by `session/close` and
    /// re-taken before a replacement session is admitted.
    session_lease: Arc<Mutex<AcpSessionLease>>,
    /// The cached model discovery (TS `refreshAvailableModels`'s memo): a
    /// fresh registry per discovery rebuilds the whole catalog, so the
    /// available list is reused until the auth document or `models.json`
    /// changes (or a catalog refresh forces it). Guarded by the config
    /// queue like the rest of the picker state.
    model_catalog: Arc<tokio::sync::Mutex<config_options::ModelCatalogCache>>,
    /// Publication counters shared by every session on this connection.
    /// `session/close` fences a producer and a replacement `session/new`
    /// builds a new one, so reusing these keeps both `eventSequence` and
    /// `promptTurnId` strictly increasing across the whole connection.
    counters: Arc<producer::ConnectionCounters>,
}

impl AcpModeState {
    /// Take back the lease a previous `session/close` gave up, before a
    /// replacement session writes the same backing file. A refusal is an
    /// admission error, never a second writer.
    async fn reacquire_session_lease(&self) -> std::result::Result<(), String> {
        let current = {
            let persistence = self.engine.session.shared_persistence();
            let guard = persistence.lock().await;
            guard.get_session_file().map(Path::to_path_buf)
        };
        self.session_lease
            .lock()
            .await
            .reacquire(current.as_deref(), &self.agent_dir)
    }

    /// Give up the session file once it is fenced and its kernel flushed:
    /// another process may resume it while this connection stays open.
    async fn release_session_lease(&self) {
        self.session_lease.lock().await.release();
    }

    /// The session's current model (the live slot the picker switch
    /// updates).
    async fn current_model(&self) -> Option<uh_types::ai::Model> {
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
struct AcpSessionLease {
    /// The file the startup lease guarded. Set only when a lease was
    /// actually acquired (`--no-session` and a failed fresh acquire leave
    /// it unset, so admission never introduces a hold that was not ours).
    path: Option<PathBuf>,
    held: Option<crate::lease::SessionLease>,
}

impl AcpSessionLease {
    fn new(held: Option<crate::lease::SessionLease>) -> Self {
        Self {
            path: held.as_ref().map(|lease| lease.session_path.clone()),
            held,
        }
    }

    /// Drop our hold. `SessionLease::release` is token-checked, so a
    /// replacement lease acquired by another process in the gap is never
    /// removed here.
    fn release(&mut self) {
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

/// One hosted session and its in-flight prompt turn, if any.
struct SessionEntry {
    session: Arc<AcpSession>,
    prompt_task: Option<tokio::task::JoinHandle<()>>,
    /// Woken whenever `prompt_task` is set or cleared. A client prompt that
    /// found a wake turn holding the session parks on this instead of polling
    /// the slot, so an idle session parked behind a wake wakes zero times a
    /// second (the previous 50 ms poll woke ~20 times a second).
    prompt_task_signal: Arc<tokio::sync::Notify>,
    /// The running turn is a wake the agent started (a client prompt
    /// waits for it instead of being refused).
    prompt_is_wake: bool,
    /// The picker state (TS `AcpSessionEntry`'s configOptions/models).
    config: Arc<InProcessConfig>,
    /// The agent-end refresh subscription (unsubscribed at close so a
    /// closed session stops refreshing — the listener would otherwise
    /// outlive the session and pin its state).
    config_refresh: Option<uh_agent::agent::Subscription>,
}

/// Drain the write queue: write each frame in publication order, and answer
/// the SDK request a response frame belongs to. The response value was parked
/// by [`producer::FrameSink::send_response`] under the frame's id before the
/// frame was queued, so it is always here when the frame reaches the head.
async fn write_frames(
    mut rx: producer::FrameStream,
    pending: Arc<Mutex<HashMap<String, Value>>>,
    responders: Arc<Mutex<HashMap<String, Responder>>>,
) {
    let mut stdout = tokio::io::stdout();
    while let Some(frame) = rx.recv().await {
        // A response frame: answer the request whose responder the handler
        // parked under this id, with the value `send_response` parked.
        if frame.get("method").is_none() {
            if let Some(id) = frame.get("id") {
                let key = jsonrpc::id_key(id);
                let value = pending.lock().await.remove(&key);
                let responder = responders.lock().await.remove(&key);
                if let (Some(value), Some(responder)) = (value, responder) {
                    let _ = responder.respond(value);
                }
            }
        }
        let Ok(mut line) = serde_json::to_string(&frame) else {
            continue;
        };
        line.push('\n');
        if stdout.write_all(line.as_bytes()).await.is_err() {
            break;
        }
        if stdout.flush().await.is_err() {
            break;
        }
    }
}

/// Run the ACP stdio mode until stdin closes or SIGTERM comes. Returns the
/// process exit code.
///
/// The connection itself is the official `agent-client-protocol` SDK's
/// (the `Agent` role over the stdio transport): it parses each frame,
/// dispatches it to the handler below and writes the answer. This mode
/// only supplies the handler, the bounded write queue the SDK writes into
/// (`transport::QueueTransport`) and the process identity.
///
/// # Errors
///
/// Never errors: a handler failure answers on stdout and stdin close (or
/// SIGTERM) settles the loop (the `Result` return keeps the stdio entry
/// points uniform).
pub async fn run_acp_mode(options: AcpOptions) -> Result<i32> {
    let (frame_tx, rx) = producer::frame_channel();
    // The write queue: one task drains it in publication order, writing each
    // frame and answering the SDK request whose response frame it just wrote
    // (the value was parked by `send_response`).
    let pending = Arc::new(Mutex::new(HashMap::new()));
    let responders = Arc::new(Mutex::new(HashMap::new()));
    let mut writer = tokio::spawn(write_frames(rx, pending.clone(), responders.clone()));

    let state = Arc::new(Mutex::new(ConnectionState::default()));
    let service_tier =
        uh_core::settings::SettingsManager::create(&options.actual_cwd, &options.agent_dir)
            .get_default_service_tier();
    let (config_refresh_pending, _) = tokio::sync::watch::channel(0u64);
    let mode = AcpModeState {
        engine: options.engine.clone(),
        actual_cwd: Arc::new(options.actual_cwd.clone()),
        product_version: Arc::new(options.product_version.clone()),
        model: Arc::new(Mutex::new(options.model.clone())),
        api_key: Arc::new(Mutex::new(options.api_key.clone())),
        config_queue: Arc::new(tokio::sync::Mutex::new(())),
        config_refresh_pending: Arc::new(config_refresh_pending),
        agent_dir: Arc::new(options.agent_dir.clone()),
        provider_target: options.provider_target.clone(),
        service_tier: Arc::new(Mutex::new(service_tier)),
        autonomous_config: options.autonomous_config.clone(),
        // One MCP store with the engine's prompt gating (the core engine
        // builds it at session assembly): admitted servers reach the model
        // through the same manager the kernel `mcp.*` handlers resolve.
        mcp: options.engine.mcp_manager.clone(),
        mcp_owner_id: Arc::new(uuid::Uuid::new_v4().to_string()),
        mcp_server_names: Arc::new(Mutex::new(Vec::new())),
        session_lease: Arc::new(Mutex::new(AcpSessionLease::new(options.session_lease))),
        model_catalog: Arc::new(tokio::sync::Mutex::new(
            config_options::ModelCatalogCache::new(),
        )),
        counters: Arc::new(producer::ConnectionCounters::new()),
    };
    // The idle wakes (UNHARNESSED_PLAN.md Q7): the agent starts a turn on
    // its own when a detached `bash()` finishes, a goal backoff passes or
    // a quota park resets while no prompt runs.
    let wake_watcher = tokio::spawn(watch_wakes(state.clone(), mode.clone(), frame_tx.clone()));
    let kernel_watcher = tokio::spawn(kernel::watch(state.clone(), mode.clone(), frame_tx.clone()));
    let providers =
        providers::Providers::new(options.provider_auth.clone(), options.agent_dir.clone());
    let models_watcher = tokio::spawn(watch_models(
        state.clone(),
        mode.clone(),
        providers.auth_changes(),
    ));
    let terminated = terminated();
    tokio::pin!(terminated);
    let handler = AcpHandler {
        state: state.clone(),
        mode: mode.clone(),
        providers: providers.clone(),
        tx: producer::FrameSink::with_pending(frame_tx.clone(), pending.clone()),
        responders: responders.clone(),
    };
    // The official SDK connection: it owns the read loop, the JSON-RPC framing
    // and the response correlation. The handler runs inside its dispatch loop
    // (one message at a time, like the previous read loop), so frames keep
    // request order; a prompt detaches its turn and `session/close` bounds
    // its teardown, so no request can park it indefinitely. SIGTERM aborts
    // the connection future, which drops the transport and the writer's
    // queue with it.
    let connection = agent_client_protocol::Builder::new(agent_client_protocol::UntypedRole)
        .name("unharnessed")
        .on_receive_dispatch(
            async move |dispatch: agent_client_protocol::Dispatch<
                agent_client_protocol::UntypedMessage,
                agent_client_protocol::UntypedMessage,
                agent_client_protocol::Raw,
            >,
            _cx: transport::ClientConnection,
        | {
                handler.handle(dispatch).await;
                Ok::<_, agent_client_protocol::Error>(agent_client_protocol::Handled::Yes)
            },
            agent_client_protocol::on_receive_dispatch!(),
        )
        .connect_to(transport::QueueTransport::new(frame_tx.clone()));
    tokio::select! {
        result = connection => {
            if let Err(error) = result {
                tracing::error!(event = "acp_error", error = %error, "the ACP connection ended");
            }
        }
        () = &mut terminated => {}
    }

    // Exit when the client disconnects or SIGTERM comes: stop a running
    // login (it writes no credential), stop the resident work, release the
    // subscription, fence the producer, and let the writer drain. The
    // teardown is bounded: a turn that does not settle must not cost the
    // kernel snapshot.
    providers.cancel_login();
    wake_watcher.abort();
    kernel_watcher.abort();
    models_watcher.abort();
    let settled = tokio::time::timeout(TEARDOWN_TIMEOUT, teardown(&state, &mode))
        .await
        .is_ok();
    // The final namespace snapshot (TS session dispose): the next process
    // that resumes this session revives it. It writes the session, so the
    // lease is given up only after it (a timed-out teardown leaves the
    // release to the dead-owner reclaim at process exit).
    mode.engine.dispose_kernel().await;
    if settled {
        mode.release_session_lease().await;
    }
    drop(frame_tx);
    // A teardown that timed out leaves the turn detached: it still owns a
    // `FrameSink` clone, so the writer's `recv()` never sees channel close.
    // Bound the final drain by the same deadline and abort the writer rather
    // than hanging process exit forever on a stuck producer. The handle is
    // awaited at most once: a writer that drained within the deadline has
    // already had its output taken, so re-polling it would panic.
    if tokio::time::timeout(TEARDOWN_TIMEOUT, &mut writer)
        .await
        .is_err()
    {
        writer.abort();
        let _ = writer.await;
    }
    Ok(0)
}

/// How long the exit waits for the session to settle before the kernel
/// snapshot, which has its own bounds.
const TEARDOWN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// How long a timed-out `session/close` waits for the aborted turn task and
/// the agent run to actually stop before keeping the session lease.
const TURN_ABORT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(1);

/// SIGTERM: the client stops the agent like it closes its input, the kernel
/// saved (a signal must not lose the namespace).
async fn terminated() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        if let Ok(mut terminate) = signal(SignalKind::terminate()) {
            terminate.recv().await;
            return;
        }
    }
    std::future::pending::<()>().await;
}

/// Start a wake turn for each wake that comes due. A wake that cannot run
/// yet (a prompt turn holds the session, or no session is open) goes back
/// to the queue until the next change: the turn's end is one.
async fn watch_wakes(
    state: Arc<Mutex<ConnectionState>>,
    mode: AcpModeState,
    tx: producer::FrameSink,
) {
    loop {
        let Some(wake) = mode.engine.next_wake(None).await else {
            continue;
        };
        if let Err(wake) = prompt::start_wake_turn(wake, &state, &mode, &tx).await {
            mode.engine.wakes().requeue(wake);
            mode.engine.wakes().changed().await;
        }
    }
}

/// Keep the pickers in step with what the agent can use. The model
/// catalog refreshes at startup and after each provider login or logout
/// (forced, like the TS registry's auth-change refresh), then hourly; the
/// models are discovered again after each refresh, and at once after a
/// login or logout, before its refresh lands.
async fn watch_models(
    state: Arc<Mutex<ConnectionState>>,
    mode: AcpModeState,
    auth_changes: Arc<tokio::sync::Notify>,
) {
    // The model catalog is gone: the only models are the user's models.json
    // entries. Rediscover them at startup (the interval's first tick is
    // immediate), hourly, and after each auth change.
    let mut hourly = tokio::time::interval(std::time::Duration::from_hours(1));
    loop {
        tokio::select! {
            _ = hourly.tick() => {}
            () = auth_changes.notified() => {}
        }
        in_process_config::refresh_after_auth_change(&state, &mode).await;
    }
}

/// Stop the hosted session after stdin closes: abort work, settle the prompt
/// task, release the subscription, and fence the producer.
async fn teardown(state: &Arc<Mutex<ConnectionState>>, mode: &AcpModeState) {
    let entry = {
        let mut state = state.lock().await;
        state.session.take()
    };
    let Some(mut entry) = entry else {
        return;
    };
    entry.session.abort_auto_compaction();
    entry.session.agent().abort();
    entry.session.agent().clear_all_queues();
    entry.session.agent().wait_for_idle().await;
    if let Some(task) = entry.prompt_task.take() {
        let _ = task.await;
    }
    // The refresh listener goes away with the session, then the
    // serialized config work settles before the producer fences.
    if let Some(subscription) = entry.config_refresh.take() {
        subscription.unsubscribe().await;
    }
    let _ = mode.config_queue.lock().await;
    entry.session.unsubscribe().await;
    entry.session.close_producer().await;
}

/// The SDK dispatch handler: every incoming frame the official
/// `agent-client-protocol` connection decodes lands here.
///
/// A request is answered by queueing its response frame on the same bounded
/// queue the session producers write to ([`FrameSink::send_response`]), so a
/// response and the `session/update` notifications published around it keep
/// publication order; the SDK connection's writer hands the parked value to
/// the request's responder when the frame reaches the head of the queue.
/// A notification is applied directly. A client's response to a
/// server-initiated request carries no method and is ignored, exactly like
/// the hand-rolled transport did.
struct AcpHandler {
    state: Arc<Mutex<ConnectionState>>,
    mode: AcpModeState,
    providers: providers::Providers,
    tx: producer::FrameSink,
    /// The SDK responders, keyed by request id: the writer answers the
    /// request whose response frame it just wrote.
    responders: Arc<Mutex<HashMap<String, Responder>>>,
}

impl AcpHandler {
    async fn handle(
        &self,
        dispatch: agent_client_protocol::Dispatch<
            agent_client_protocol::UntypedMessage,
            agent_client_protocol::UntypedMessage,
            agent_client_protocol::Raw,
        >,
    ) {
        match dispatch {
            agent_client_protocol::Dispatch::Request(request, responder) => {
                let method = request.method().to_string();
                let params = request.params().clone();
                let id = jsonrpc::id_value(responder.raw_id());
                let began = std::time::Instant::now();
                tracing::info!(event = "acp_request", method = %method, id = %id);
                let handled = if self
                    .providers
                    .handle_request(&id, &method, &params, &self.tx)
                    .await
                {
                    true
                } else {
                    handle_request(
                        id.clone(),
                        &method,
                        params,
                        self.state.clone(),
                        self.mode.clone(),
                        self.tx.clone(),
                    )
                    .await
                };
                tracing::info!(
                    event = "acp_response",
                    method = %method,
                    duration_ms = u64::try_from(began.elapsed().as_millis()).unwrap_or(u64::MAX),
                    ok = handled
                );
                // The handler already queued the response frame on the shared
                // write queue (`send_response`), which is what decides when the
                // peer sees it; a handler that detaches its turn
                // (`session/prompt`) queues it when the turn settles. Park the
                // responder under the request id so the writer answers it —
                // and only it — once that frame reaches the head of the queue.
                // Answering here instead would send a second, empty reply.
                self.responders
                    .lock()
                    .await
                    .insert(jsonrpc::id_key(&id), responder);
            }
            agent_client_protocol::Dispatch::Notification(notification) => {
                let method = notification.method().to_string();
                let params = notification.params().clone();
                if method == providers::LOGIN_CANCEL {
                    self.providers.cancel_login();
                } else {
                    handle_notification(method, params, self.state.clone()).await;
                }
            }
            // A client's reply to a server-initiated request is not a
            // request: there is nothing to answer, silently ignore it.
            agent_client_protocol::Dispatch::Response(..) => {}
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn handle_request(
    id: Value,
    method: &str,
    params: Value,
    state: Arc<Mutex<ConnectionState>>,
    mode: AcpModeState,
    tx: producer::FrameSink,
) -> bool {
    let (cwd, agent_dir) = (&mode.actual_cwd, &mode.agent_dir);
    if settings::handle_request(&id, method, &params, cwd, agent_dir, &tx).await
        || mcp_servers::handle_request(&id, method, &params, cwd, agent_dir, &tx).await
        || skills::handle_request(
            &id,
            method,
            &params,
            cwd,
            agent_dir,
            &mode.engine.skills,
            &tx,
        )
        .await
        || history::handle_request(&id, method, &params, &mode.engine, agent_dir, &tx).await
        || kernel::handle_request(&id, method, &params, &state, &mode, &tx).await
    {
        return true;
    }
    match method {
        "initialize" => {
            handle_initialize(&id, &params, &mode.product_version, &tx).await;
            true
        }
        "session/new" => {
            handle_session_new(id, params, state, mode, tx).await;
            true
        }
        "session/load" => {
            handle_session_load(id, params, state, mode, tx).await;
            true
        }
        "session/list" => {
            handle_session_list(&id, &params, &mode, &tx).await;
            true
        }
        "session/prompt" => {
            prompt::handle_session_prompt(id, params, state, mode, tx).await;
            true
        }
        "session/set_config_option" => {
            in_process_config::handle_set_config_option(id, params, state, mode, tx).await;
            true
        }
        "session/close" => {
            handle_session_close(id, params, state, mode, tx).await;
            true
        }
        rewind::REWIND => {
            rewind::handle_rewind(id, params, state, mode, tx).await;
            true
        }
        steer::STEER => {
            steer::handle_steer(id, params, state, mode, tx).await;
            true
        }
        other => {
            tracing::error!(
                event = "acp_error",
                method = %other,
                error = "method not found"
            );
            let _ = tx
                .send_response(jsonrpc::error_response(
                    &id,
                    jsonrpc::METHOD_NOT_FOUND,
                    &format!("\"Method not found\": {other}"),
                    Some(&json!({ "method": other })),
                ))
                .await;
            false
        }
    }
}

async fn handle_initialize(
    id: &Value,
    params: &Value,
    product_version: &str,
    tx: &producer::FrameSink,
) {
    if let Err(error_response) = validate_initialize(id, params) {
        tracing::error!(
            event = "acp_error",
            method = "initialize",
            error = "the protocol version is not a number"
        );
        let _ = tx.send(error_response).await;
        return;
    }
    let result = serde_json::to_value(initialize_result(product_version)).expect("serializes");
    let _ = tx.send_response(jsonrpc::response(id, &result)).await;
}

/// The `initialize` schema check the TS SDK performs: the protocol version
/// must be a number. The error body mirrors the observed TS response.
fn validate_initialize(id: &Value, params: &Value) -> std::result::Result<(), Value> {
    let field_error = |received: &str| {
        jsonrpc::error_response(
            id,
            jsonrpc::INVALID_PARAMS,
            "Invalid params",
            Some(&json!({
                "_errors": [],
                "protocolVersion": {
                    "_errors": [format!("Invalid input: expected number, received {received}")]
                },
            })),
        )
    };
    match params.get("protocolVersion") {
        None => Err(field_error("undefined")),
        Some(value) if value.is_number() => Ok(()),
        Some(Value::String(_)) => Err(field_error("string")),
        Some(Value::Bool(_)) => Err(field_error("boolean")),
        Some(Value::Null) => Err(field_error("null")),
        Some(_) => Err(field_error("object")),
    }
}

async fn handle_notification(method: String, params: Value, state: Arc<Mutex<ConnectionState>>) {
    if method != "session/cancel" {
        return;
    }
    let session_id = session_id_params(&params);
    // Only cancel the addressed session: aborting unconditionally would kill
    // whichever turn happens to be running, and leave the real turn's stop
    // reason wrong.
    let session = {
        let state = state.lock().await;
        let Some(entry) = state
            .session
            .as_ref()
            .filter(|entry| entry.session.id == session_id && entry.prompt_task.is_some())
        else {
            return;
        };
        if entry.session.cancel_requested() {
            return;
        }
        entry.session.clone()
    };
    session.request_cancel();
    // TS `requestAbort` aborts the in-flight auto-compaction too, not
    // just the agent loop: an arm summarizer must not outlive the turn
    // it was cancelling.
    session.abort_auto_compaction();
    session.agent().abort();
    session.agent().clear_all_queues();
}

/// The common admission gate for `session/new` and `session/load`: reserve
/// the single-session slot before the first await, so two concurrent
/// requests cannot both pass the empty-slot check while cwd reads are in
/// flight. Returns `false` (after queuing the connection-busy error) when a
/// session is already hosted or being admitted; `true` reserves the slot
/// (the caller clears `session_new_in_flight` when it installs the session
/// or gives up).
async fn admit_session(
    state: &Arc<Mutex<ConnectionState>>,
    id: &Value,
    tx: &producer::FrameSink,
) -> bool {
    let mut state = state.lock().await;
    if state.session.is_some() || state.session_new_in_flight || state.session_close_in_flight {
        let _ = tx
            .send_response(internal_error(
                id,
                "unharnessed ACP mode hosts one session per connection; start another unharnessed process for a second session",
            ))
            .await;
        return false;
    }
    state.session_new_in_flight = true;
    true
}

#[allow(clippy::too_many_arguments)]
async fn handle_session_new(
    id: Value,
    params: Value,
    state: Arc<Mutex<ConnectionState>>,
    mode: AcpModeState,
    tx: producer::FrameSink,
) {
    if !admit_session(&state, &id, &tx).await {
        return;
    }

    let result = session_new(&id, params, &mode, tx.clone(), None).await;
    match result {
        // An admission failure has already queued its own error response;
        // only the in-flight flag is left to clear.
        Err(()) => {
            let mut state = state.lock().await;
            state.session_new_in_flight = false;
        }
        Ok((entry, result)) => {
            // Install the session before the admission response leaves: a
            // client that immediately sends `session/set_config_option`
            // must resolve against the installed session, not "Unknown
            // ACP session" (TS assigns `session = entry` before returning
            // the response). The producer gate opens only after the
            // response is queued on the sink, so no held update can
            // precede the admission response.
            let producer = Arc::clone(entry.session.producer());
            let usage = Arc::clone(&entry.session.usage);
            let mut state = state.lock().await;
            state.session_new_in_flight = false;
            state.session = Some(entry);
            drop(state);
            let _ = tx.send_response(jsonrpc::response(&id, &result)).await;
            producer.commit_session_new_response().await;
            // The slash commands the prompt takes, once per session.
            let commands = AcpSessionUpdate::AvailableCommandsUpdate {
                available_commands: commands::available_commands(&mode.engine),
            };
            producer
                .publish(&commands, 0, meta::UnharnessedEventPhase::Event, None)
                .await;
            usage.changed().await;
        }
    }
}

/// `session/load`: admit the session this process was started on
/// (`--resume`) under its own id, replay its conversation, then answer
/// like `session/new`. The replay goes before the answer (ACP), so the
/// producer gate opens first.
async fn handle_session_load(
    id: Value,
    params: Value,
    state: Arc<Mutex<ConnectionState>>,
    mode: AcpModeState,
    tx: producer::FrameSink,
) {
    if !admit_session(&state, &id, &tx).await {
        return;
    }
    let requested = session_id_params(&params);
    let (held, file, leaf) = {
        let session = mode.engine.session.shared_persistence();
        let session = session.lock().await;
        (
            session.get_session_id().to_string(),
            session.get_session_file().map(Path::to_path_buf),
            session.get_leaf_id().map(str::to_string),
        )
    };
    if requested != held {
        let _ = tx
            .send_response(internal_error(
                &id,
                &format!("This process holds session {held}: start unharnessed with --resume <its file> to load {requested}."),
            ))
            .await;
        state.lock().await.session_new_in_flight = false;
        return;
    }
    let Ok((entry, result)) = session_new(&id, params, &mode, tx.clone(), Some(held)).await else {
        state.lock().await.session_new_in_flight = false;
        return;
    };
    let producer = Arc::clone(entry.session.producer());
    let usage = Arc::clone(&entry.session.usage);
    let loaded = Arc::clone(&entry.session);
    {
        let mut state = state.lock().await;
        state.session_new_in_flight = false;
        state.session = Some(entry);
    }
    producer.commit_session_new_response().await;
    let entries = match file {
        Some(file) => {
            match tokio::task::spawn_blocking(move || {
                uh_core::session::manager::load_entries_from_file(&file, false)
            })
            .await
            .unwrap_or_else(|error| Err(std::io::Error::other(error)))
            {
                Ok(entries) => entries,
                Err(error) => {
                    tracing::warn!(
                        event = "session_history_load_failed",
                        "session history load failed: {error}"
                    );
                    Vec::new()
                }
            }
        }
        None => Vec::new(),
    };
    for turn in history::replay(&entries, leaf.as_deref()) {
        let turn_id = producer.begin_prompt().await;
        for update in &turn {
            producer
                .publish(update, turn_id, meta::UnharnessedEventPhase::Event, None)
                .await;
        }
        producer.finish_prompt(turn_id).await;
    }
    // A kernel that revived the saved variables before the session opened.
    kernel::report_restore(&mode.engine, &loaded.id, &tx).await;
    let _ = tx.send_response(jsonrpc::response(&id, &result)).await;
    let commands = AcpSessionUpdate::AvailableCommandsUpdate {
        available_commands: commands::available_commands(&mode.engine),
    };
    producer
        .publish(&commands, 0, meta::UnharnessedEventPhase::Event, None)
        .await;
    usage.changed().await;
    loaded.publish_loaded_goal().await;
}

/// `session/list`: the saved conversations (`history.rs`), in the
/// sessions folder this process writes to.
async fn handle_session_list(
    id: &Value,
    params: &Value,
    mode: &AcpModeState,
    tx: &producer::FrameSink,
) {
    let cwd = params.get("cwd").and_then(Value::as_str).map(PathBuf::from);
    let (session_dir, current) = {
        let session = mode.engine.session.shared_persistence();
        let session = session.lock().await;
        (
            session.get_session_dir().to_path_buf(),
            session.get_session_id().to_string(),
        )
    };
    let sessions =
        tokio::task::spawn_blocking(move || history::list(&session_dir, cwd.as_deref(), &current))
            .await
            .unwrap_or_default();
    let _ = tx
        .send_response(jsonrpc::response(id, &json!({ "sessions": sessions })))
        .await;
}

/// Admit one session, under `session_id` (a loaded one) or a new id. On
/// failure the error response has already been queued; on success the
/// admission response is returned UNSENT: the caller installs the entry,
/// queues the response, then opens the producer gate, in that order.
async fn session_new(
    id: &Value,
    params: Value,
    mode: &AcpModeState,
    tx: producer::FrameSink,
    session_id: Option<String>,
) -> std::result::Result<(SessionEntry, Value), ()> {
    let params = NewSessionParams::parse(&params);
    // MCP admission precedes everything else in the session identity: a
    // rejected server list fails the request with the raw error payload.
    // The zod-shaped filter drops schema-invalid entries silently (SDK
    // `vecSkipError`); validation errors are `invalid params` with a
    // `reason`, admission failures internal errors with `details`.
    if let Err(mut response) = mcp::admit_session_servers(&params.mcp_servers, mode).await {
        if let Value::Object(_) = &response {
            if let Some(id_slot) = response.get_mut("id") {
                *id_slot = id.clone();
            }
        }
        let _ = tx.send(response).await;
        return Err(());
    }
    // Before subscribing anything to the engine, take back the file lease
    // `session/close` released: this connection keeps the same backing
    // session and must not admit a second writer over a live foreign hold.
    if let Err(error) = mode.reacquire_session_lease().await {
        let _ = tx.send_response(internal_error(id, &error)).await;
        return Err(());
    }
    // The agent's cwd is fixed at startup; a client-supplied cwd is reported
    // back in `_meta` when it differs, never adopted.
    let mut cwd_mismatch = None;
    if let Some(requested) = params.cwd.as_deref().filter(|cwd| !cwd.is_empty()) {
        if !same_cwd(Path::new(requested), &mode.actual_cwd) {
            cwd_mismatch = Some(meta::UnharnessedCwdMeta {
                requested: requested.to_string(),
                actual: mode.actual_cwd.display().to_string(),
            });
        }
    }

    // The session's picker state: discovery and the initial options must
    // not block admission (TS `entry.models = []` on a discovery failure).
    let config = admit_session_config(mode).await;

    let session_id = session_id.unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    let producer =
        UpdateProducer::with_counters(session_id.clone(), tx.clone(), Arc::clone(&mode.counters));
    // Autonomous state is session-scoped, like the TS session it backs.
    let autonomous = Arc::new(tokio::sync::Mutex::new(create_autonomous_runtime_state(
        mode.autonomous_config.as_ref(),
        None,
    )));
    let driver: Arc<dyn uh_core::autonomous::AutonomousDriver> = Arc::new(
        uh_core::autonomous::ShellAutonomousDriver::new(mode.actual_cwd.as_path()),
    );
    let session = Arc::new(
        AcpSession::new(
            session_id.clone(),
            mode.engine.clone(),
            mode.model.clone(),
            producer.clone(),
            autonomous,
            driver,
        )
        .await,
    );
    // The engine subscription refreshes the pickers at the end of every
    // agent run (the TS `agent_end` trigger), through the same serialized
    // queue as the request handler. The subscription is retained on the
    // entry so close removes it (a listener that outlives the session
    // keeps refreshing it).
    let config_refresh =
        in_process_config::wire_config_refresh(&session, Arc::clone(&config), mode.clone()).await;

    let saved = {
        let session = mode.engine.session.shared_persistence();
        let session = session.lock().await;
        meta::UnharnessedSavedMeta {
            session_id: session.get_session_id().to_string(),
            path: session
                .get_session_file()
                .map(|path| path.display().to_string()),
        }
    };
    let result = json!({
        "sessionId": session_id,
        "configOptions": *config.published.lock().await,
        "_meta": meta::unharnessed_meta(&UnharnessedSessionMeta {
            cwd: cwd_mismatch,
            saved: Some(saved),
            ..Default::default()
        }),
    });
    Ok((
        SessionEntry {
            session,
            prompt_task: None,
            prompt_task_signal: std::sync::Arc::new(tokio::sync::Notify::new()),
            prompt_is_wake: false,
            config,
            config_refresh: Some(config_refresh),
        },
        result,
    ))
}

async fn handle_session_close(
    id: Value,
    params: Value,
    state: Arc<Mutex<ConnectionState>>,
    mode: AcpModeState,
    tx: producer::FrameSink,
) {
    let session_id = session_id_params(&params);
    // Stop real work, not just local bookkeeping: closing aborts the
    // connection the same way session/cancel does.
    let taken = {
        let mut state = state.lock().await;
        if state.session_close_in_flight {
            None
        } else {
            match state.session.take() {
                Some(entry) if entry.session.id == session_id => {
                    state.session_close_in_flight = true;
                    Some(entry)
                }
                _ => {
                    let _ = tx
                        .send_response(internal_error(
                            &id,
                            &format!("Unknown ACP session: {session_id}"),
                        ))
                        .await;
                    return;
                }
            }
        }
    };
    let Some(mut entry) = taken else {
        let _ = tx
            .send_response(internal_error(
                &id,
                &format!("ACP session is already closing: {session_id}"),
            ))
            .await;
        return;
    };
    // Keep a fence handle and the turn's join handle outside the bounded
    // teardown. When its future times out it is dropped, detaching the turn
    // (and dropping the entry) before `close_producer()` runs. Without the
    // handles below a replacement `session/new` would be admitted over an
    // unfenced producer and a stale lease — two writers on one file.
    let producer = Arc::clone(entry.session.producer());
    let mut prompt_task = entry.prompt_task.take();
    // Teardown is bounded like the process-exit teardown: a turn whose
    // settlement never finishes (e.g. a stalled config refresh) must not
    // park the stdin read loop and hide EOF forever. Only this close's
    // wait has a deadline.
    let settled = tokio::time::timeout(TEARDOWN_TIMEOUT, async {
        entry.session.abort_auto_compaction();
        entry.session.agent().abort();
        entry.session.agent().clear_all_queues();
        entry.session.agent().wait_for_idle().await;
        // The cancelled prompt resolves before the close response: the
        // turn task is awaited first and its frames already sit in the
        // write queue.
        if let Some(task) = prompt_task.as_mut() {
            let _ = task.await;
        }
        // The refresh listener goes away with the session (no later agent
        // run refreshes a closed session), then the serialized config work
        // settles before the producer fences (TS `await configTask` in
        // `session/close`).
        if let Some(subscription) = entry.config_refresh.take() {
            subscription.unsubscribe().await;
        }
        let _ = mode.config_queue.lock().await;
        entry.session.unsubscribe().await;
        // Keep the backing session fenced until a replacement ACP session
        // is admitted.
        entry.session.close_producer().await;
        mcp::release_session_servers(&mode).await;
        // Flush the namespace snapshot and release the kernel, revivable:
        // a replacement session on this connection boots a fresh kernel
        // that revives it, and so does a later process resuming it.
        mode.engine.stop_kernel_snapshot().await;
    })
    .await
    .is_ok();
    let mut writer_gone = settled;
    if !settled {
        // The turn never settled: stop the detached task, then fence the
        // producer. `abort()` is asynchronous and the agent run is
        // independent of the turn task, so the lease is given up only once
        // both are provably gone (bounded): a replacement must not start
        // while the old writer can still touch the file.
        if let Some(task) = prompt_task {
            task.abort();
            let _ = tokio::time::timeout(TURN_ABORT_TIMEOUT, task).await;
        }
        producer.close().await;
        writer_gone =
            tokio::time::timeout(TURN_ABORT_TIMEOUT, entry.session.agent().wait_for_idle())
                .await
                .is_ok();
    }
    // The session is fenced on both paths. Give up the file while this
    // connection is still open, so another process can resume it and a
    // replacement session here can take the lease back with a fresh,
    // checked acquisition instead of inheriting a stale hold. A writer that
    // is still alive keeps the lease until this process exits (the mode's
    // drop releases it), so no second writer can be admitted.
    if writer_gone {
        mode.release_session_lease().await;
    }
    // Always answer: a stalled turn must not leave the client (or the
    // read loop waiting on this handler) hanging on `session/close`.
    let _ = tx.send_response(jsonrpc::response(&id, &json!({}))).await;
    if writer_gone {
        let mut state = state.lock().await;
        state.session_close_in_flight = false;
    } else {
        // The old writer is still alive: keep the session slot reserved so a
        // replacement cannot be admitted over it. A watcher releases the
        // lease and the slot as soon as the run stops.
        let state = Arc::clone(&state);
        let mode = mode.clone();
        tokio::spawn(async move {
            let () = entry.session.agent().wait_for_idle().await;
            mode.release_session_lease().await;
            state.lock().await.session_close_in_flight = false;
        });
    }
}

/// The `session/prompt` success response: the terminal stop reason.
fn stop_reason_response(stop_reason: AcpStopReason) -> Value {
    serde_json::to_value(AcpStopReasonResponse { stop_reason }).expect("serializes")
}

fn internal_error(id: &Value, details: &str) -> Value {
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
fn same_cwd(requested: &Path, actual: &Path) -> bool {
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
