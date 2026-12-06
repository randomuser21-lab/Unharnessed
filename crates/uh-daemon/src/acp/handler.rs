//! The JSON-RPC request/notification handlers the SDK connection dispatches to:
//! method routing, `initialize`, and the `session/new`/`load`/`list`/`close`
//! lifecycle over the hosted session.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use agent_client_protocol::Responder;
use serde_json::{json, Value};
use tokio::sync::Mutex;

use uh_core::autonomous::create_autonomous_runtime_state;

use super::connection::{TEARDOWN_TIMEOUT, TURN_ABORT_TIMEOUT};
use super::in_process_config::admit_session_config;
use super::meta::UnharnessedSessionMeta;
use super::producer::UpdateProducer;
use super::same_cwd;
use super::session::AcpSession;
use super::types::{initialize_result, session_id_params, AcpSessionUpdate, NewSessionParams};
use super::{
    commands, history, in_process_config, internal_error, jsonrpc, kernel, mcp, mcp_servers, meta,
    producer, prompt, providers, rewind, settings, skills, steer, AcpModeState, ConnectionState,
    SessionEntry,
};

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
pub(super) struct AcpHandler {
    pub(super) state: Arc<Mutex<ConnectionState>>,
    pub(super) mode: AcpModeState,
    pub(super) providers: providers::Providers,
    pub(super) tx: producer::FrameSink,
    /// The SDK responders, keyed by request id: the writer answers the
    /// request whose response frame it just wrote.
    pub(super) responders: Arc<Mutex<HashMap<String, Responder>>>,
}

impl AcpHandler {
    pub(super) async fn handle(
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

pub(crate) async fn handle_notification(
    method: String,
    params: Value,
    state: Arc<Mutex<ConnectionState>>,
) {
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
        // Awaiting, not dropping: the replay is the whole conversation in one
        // pass, and a gap would truncate what the client shows.
        producer.publish_replay_many(&turn, turn_id).await;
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
