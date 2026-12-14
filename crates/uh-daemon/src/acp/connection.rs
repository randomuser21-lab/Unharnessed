//! The connection lifecycle: the ordered write queue, the stdio entry point
//! and the background watchers (idle wakes, model-catalog refresh, teardown).

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use agent_client_protocol::Responder;
use anyhow::Result;
use serde_json::Value;
use tokio::io::AsyncWriteExt;
use tokio::sync::Mutex;

use super::handler::AcpHandler;
use super::{
    config_options, in_process_config, jsonrpc, kernel, producer, prompt, providers, transport,
    AcpModeState, AcpOptions, AcpSessionLease, ConnectionState,
};

/// Drain the write queue: write each frame in publication order, and answer
/// the SDK request a response frame belongs to. The response value was parked
/// by [`producer::FrameSink::send_response`] under the frame's id before the
/// frame was queued, so it is always here when the frame reaches the head.
///
/// Answering the SDK request makes the SDK serialize its own response frame
/// into this same queue (see `transport::QueueSink`), so each id answered
/// here is remembered and that second copy is dropped when it comes back
/// through the queue: the frame written below is the only copy on the wire,
/// in the publication order the queue gives it. (Before this, the SDK copy
/// reached the peer whenever the writer happened to drain the handler's
/// frame after the handler had parked the responder — a duplicate
/// `session/new` response among the session's first updates.)
async fn write_frames(
    mut rx: producer::FrameStream,
    pending: Arc<Mutex<HashMap<String, Value>>>,
    responders: Arc<Mutex<HashMap<String, Responder>>>,
) {
    let mut stdout = tokio::io::stdout();
    // Ids whose SDK copy is still coming back through this queue.
    let mut sdk_copies: HashSet<String> = HashSet::new();
    while let Some(frame) = rx.recv().await {
        // A response frame: answer the request whose responder the handler
        // parked under this id, with the value `send_response` parked.
        if frame.get("method").is_none() {
            if let Some(id) = frame.get("id") {
                let key = jsonrpc::id_key(id);
                let parked = pending.lock().await.remove(&key);
                let responder = responders.lock().await.remove(&key);
                if parked.is_none() && responder.is_none() && sdk_copies.remove(&key) {
                    // The SDK's copy of a response this writer already
                    // wrote: answering the request queued it behind that
                    // frame, and it must not reach the peer a second time.
                    continue;
                }
                if let Some(responder) = responder {
                    // Complete the SDK request with the parked value — or,
                    // for a frame queued with a plain `send`, the payload
                    // the frame itself carries — and remember to drop the
                    // copy the SDK sends back through the queue.
                    let value = parked
                        .or_else(|| frame.get("result").or_else(|| frame.get("error")).cloned())
                        .unwrap_or(Value::Null);
                    sdk_copies.insert(key.clone());
                    if responder.respond(value).is_err() {
                        // The SDK copy will never come back through the
                        // queue; forgetting it keeps the set from
                        // leaking an entry for the connection's life.
                        sdk_copies.remove(&key);
                    }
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
    // The connection is gone: parked responders/values have no writer
    // left to answer them, so drop them rather than pinning them in the
    // shared maps until process exit.
    pending.lock().await.clear();
    responders.lock().await.clear();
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
        session_lease: Arc::new(std::sync::Mutex::new(AcpSessionLease::new(
            options.session_lease,
        ))),
        model_catalog: Arc::new(tokio::sync::Mutex::new(
            config_options::ModelCatalogCache::new(),
        )),
        counters: Arc::new(producer::ConnectionCounters::new()),
    };
    // The idle wakes (UNHARNESSED_PLAN.md Q7): the agent starts a turn on
    // its own when a detached `bash()` finishes or a quota park resets
    // while no prompt runs.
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
                        _cx: transport::ClientConnection| {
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

    // Exit when the client disconnects or SIGTERM comes: stop the
    // resident work, release the subscription, fence the producer, and
    // let the writer drain. The teardown is bounded: a turn that does
    // not settle must not cost the kernel snapshot.
    wake_watcher.abort();
    kernel_watcher.abort();
    models_watcher.abort();
    let settled = tokio::time::timeout(TEARDOWN_TIMEOUT, teardown(&state, &mode))
        .await
        .is_ok();
    // The final namespace snapshot (TS session dispose): the next process
    // that resumes this session revives it. It writes the session, so the
    // lease is given up only after it (a timed-out teardown skips the
    // release here). An abandoned lease is never given up: its writer may
    // still be alive, and the release keeps the hold for the dead-pid
    // reclaim.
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
    // Whatever the teardown left held is given up on the blocking pool:
    // `SessionLease::drop` runs an fsync and may sleep on guard retries,
    // which must not happen on a runtime worker. An abandoned lease keeps
    // its hold (release forgets it) for the dead-pid reclaim.
    let lease = Arc::clone(&mode.session_lease);
    let _ = tokio::task::spawn_blocking(move || {
        let mut lease = lease
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if settled {
            lease.release();
        } else {
            // A timed-out teardown may still have a detached turn
            // writing the session file. The earlier
            // `release_session_lease` was deliberately skipped above;
            // this unconditional final release used to defeat that and
            // admit a second writer in another process. Keep the hold
            // (forgotten, for the dead-pid reclaim) instead.
            lease.abandon();
            lease.release();
        }
    })
    .await;
    Ok(0)
}

/// How long the exit waits for the session to settle before the kernel
/// snapshot, which has its own bounds.
pub(super) const TEARDOWN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// How long a timed-out `session/close` waits for the aborted turn task and
/// the agent run to actually stop before keeping the session lease.
pub(super) const TURN_ABORT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(1);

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
    // The model catalog is gone: the only models are the user's models.toml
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
        if let Some(entry) = state.session.as_ref() {
            entry.prompt_task_signal.notify_waiters();
        }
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
