//! The shared ACP unit-test bed: one armed prompt turn over an in-process
//! faux engine, wrapped exactly like `session/new` does. Both the
//! compaction arms and the continuation batteries drive it; only the
//! compaction settings and the session manager differ between them.
//! The faux provider registry is process-global, so every test holds
//! `crate::FAUX_TEST_LOCK` like the daemon engine tests.

// A shared bed serves batteries that use different parts of it.
#![allow(dead_code)]

use serde_json::json;
use tokio::sync::Mutex;
use uh_agent::stream::{ModelStream, StreamFn};
use uh_core::session::manager::SessionManager;
use uh_core::session_engine::engine::{create_session, SessionEngineConfig};
use uh_core::session_engine::provider_adapter::real_stream_fn;

use super::producer::{self, FrameStream, UpdateProducer};
use super::prompt::handle_session_prompt;
use super::{AcpModeState, ConnectionState, SessionEntry};

/// The ACP meta namespace on the wire.
pub(super) const META: &str = "unharnessed";

/// The faux model's per-request output budget (maxTokens `16_384` under the
/// `32_000` compaction output reserve): threshold fixtures subtract it from
/// the window alongside the headroom (the combined input+output ceiling).
pub(super) const FAUX_REQUEST_BUDGET: u64 = 16_384;

/// How the bed's engine persists its session.
pub(super) enum BedPersistence {
    /// No session manager (the compaction-arms shape).
    None,
    /// An in-memory manager over a materialized `sessions` directory (the
    /// CLI-built ACP engine shape).
    Materialized,
}

/// The per-frame response deadline for the test beds' `next_response`:
/// a fired prompt whose answer never arrives (the channel stays open)
/// fails the battery instead of hanging it.
const RESPONSE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// A provider stream that blocks its run until the test releases it and
/// never yields to the daemon's abort: `abort()` is only a request, so the
/// run stays registered for as long as the block lasts. `entered` fires once
/// the run is inside the provider (the run slot is registered by then).
///
/// It blocks the calling worker, so use it from a multi-thread runtime
/// (`block_in_place` panics on the current-thread one).
pub(super) fn blocked_stream_fn(
    entered: tokio::sync::oneshot::Sender<()>,
    release: std::sync::mpsc::Receiver<()>,
) -> StreamFn {
    let release = std::sync::Mutex::new(release);
    let entered = std::sync::Mutex::new(Some(entered));
    std::sync::Arc::new(move |_model, _context, _options| {
        if let Some(entered) = entered.lock().unwrap().take() {
            let _ = entered.send(());
        }
        tokio::task::block_in_place(|| {
            let _ = release.lock().unwrap().recv();
        });
        Box::pin(async {
            Err::<Box<dyn ModelStream>, _>(anyhow::anyhow!("the provider ignored the abort"))
        })
    })
}

/// One armed ACP prompt turn over an in-process faux engine. The faux
/// provider registry is process-global, so every test holds the shared
/// lock like the daemon engine tests.
pub(super) struct AcpBed {
    mode: AcpModeState,
    state: std::sync::Arc<Mutex<ConnectionState>>,
    session_id: String,
    tx: super::producer::FrameSink,
    frames: FrameStream,
    next_request_id: u64,
    pending_id: Option<serde_json::Value>,
    pub(super) engine: std::sync::Arc<uh_core::session_engine::engine::SessionEngine>,
    /// Held so the engine's cwd outlives the test.
    _dir: tempfile::TempDir,
}

impl AcpBed {
    /// Build the bed: the faux script drives the provider, the compaction
    /// settings come from the agent dir, and the ACP session wraps the
    /// engine exactly like `session/new` does.
    pub(super) async fn new(
        script: serde_json::Value,
        reserve_tokens: u64,
        keep_recent_tokens: u64,
        persistence: BedPersistence,
    ) -> AcpBed {
        Self::with_stream_fn(
            script,
            reserve_tokens,
            keep_recent_tokens,
            persistence,
            None,
        )
        .await
    }

    /// The same bed over an injected provider stream: a battery that must
    /// hold a run open past a daemon bound passes one that blocks instead of
    /// the faux provider's real stream.
    pub(super) async fn with_stream_fn(
        script: serde_json::Value,
        reserve_tokens: u64,
        keep_recent_tokens: u64,
        persistence: BedPersistence,
        stream_fn: Option<StreamFn>,
    ) -> AcpBed {
        let dir = tempfile::TempDir::new().unwrap();
        let agent_dir = dir.path().join("agent");
        std::fs::create_dir_all(&agent_dir).unwrap();
        std::fs::write(
            agent_dir.join("settings.json"),
            json!({
                "compaction": {
                    "enabled": true,
                    "reserveTokens": reserve_tokens,
                    "keepRecentTokens": keep_recent_tokens,
                }
            })
            .to_string(),
        )
        .unwrap();
        let parsed = uh_ai::faux::script::parse_faux_script(&script)
            .map_err(anyhow::Error::msg)
            .unwrap();
        let registration = uh_ai::faux::script::register_faux_provider_from_script(&parsed);
        let model = registration.get_model();
        let agent_model: uh_agent::types::Model = uh_agent::types::Model::from(model.clone());
        let stream_fn = stream_fn.unwrap_or_else(|| real_stream_fn(None, model.clone()));
        let session_manager = match persistence {
            BedPersistence::None => None,
            BedPersistence::Materialized => {
                let mut session_manager = SessionManager::in_memory(dir.path());
                session_manager.materialize_session_file(Some(dir.path().join("sessions")));
                Some(session_manager)
            }
        };
        let engine = std::sync::Arc::new(
            create_session(SessionEngineConfig {
                queued_steering_probe: None,
                image_model_router: None,
                cwd: dir.path().to_path_buf(),
                agent_dir: agent_dir.clone(),
                mcp_manager: None,
                model: Some(agent_model),
                thinking_level: None,
                stream_fn: Some(stream_fn),
                tools: Vec::new(),
                custom_system_prompt: None,
                prompt_guidelines: Vec::new(),
                session_manager,
                additional_skill_paths: Vec::new(),
                additional_prompt_paths: Vec::new(),
                extra_builtin_skill_overrides: Vec::new(),
                model_info: Some(model.clone()),
                prewarm_ipython_kernel: None,
            })
            .await
            .unwrap(),
        );
        let (tx, frames) = producer::frame_channel();
        let session_id = "acp-test-session".to_string();
        let producer = UpdateProducer::new(session_id.clone(), tx.clone());
        let session = std::sync::Arc::new(
            super::session::AcpSession::new(
                session_id.clone(),
                engine.clone(),
                std::sync::Arc::new(Mutex::new(None)),
                producer.clone(),
            )
            .await,
        );
        producer.commit_session_new_response().await;
        let state = std::sync::Arc::new(Mutex::new(ConnectionState {
            session: Some(SessionEntry {
                session,
                prompt_task: None,
                prompt_task_signal: std::sync::Arc::new(tokio::sync::Notify::new()),
                prompt_is_wake: false,
                config: std::sync::Arc::new(super::InProcessConfig {
                    published: tokio::sync::Mutex::new(Vec::new()),
                    models: tokio::sync::Mutex::new(Vec::new()),
                    model_options: tokio::sync::Mutex::new(
                        super::config_options::ModelOptionsCache::default(),
                    ),
                }),
                config_refresh: None,
            }),
            session_close_in_flight: false,
            ..Default::default()
        }));
        let mode = AcpModeState {
            engine: engine.clone(),
            actual_cwd: std::sync::Arc::new(dir.path().to_path_buf()),
            product_version: std::sync::Arc::new("test".to_string()),
            model: std::sync::Arc::new(Mutex::new(Some(model))),
            api_key: std::sync::Arc::new(Mutex::new(None)),
            config_queue: std::sync::Arc::new(tokio::sync::Mutex::new(())),
            config_refresh_pending: std::sync::Arc::new(tokio::sync::watch::channel(0u64).0),
            agent_dir: std::sync::Arc::new(agent_dir),
            provider_target: std::sync::Arc::new(std::sync::RwLock::new(None)),
            service_tier: std::sync::Arc::new(Mutex::new(uh_types::ai::ServiceTier::Default)),
            mcp: engine.mcp_manager.clone(),
            mcp_owner_id: std::sync::Arc::new("acp-test-owner".to_string()),
            mcp_server_names: std::sync::Arc::new(std::sync::Mutex::new(Vec::new())),
            session_lease: std::sync::Arc::new(std::sync::Mutex::new(
                super::AcpSessionLease::default(),
            )),
            model_catalog: std::sync::Arc::new(tokio::sync::Mutex::new(
                super::config_options::ModelCatalogCache::new(),
            )),
            counters: std::sync::Arc::new(producer::ConnectionCounters::new()),
        };
        AcpBed {
            mode,
            state,
            session_id,
            tx,
            frames,
            next_request_id: 0,
            pending_id: None,
            engine,
            _dir: dir,
        }
    }

    /// The composition state, for tests that drive the handlers directly.
    pub(super) fn mode(&self) -> &AcpModeState {
        &self.mode
    }

    /// The hosted-session slot the handlers mutate.
    pub(super) fn state(&self) -> &std::sync::Arc<Mutex<ConnectionState>> {
        &self.state
    }

    /// The connection's write queue, for handlers that answer directly.
    pub(super) fn tx(&self) -> &super::producer::FrameSink {
        &self.tx
    }

    /// The id of the session the bed installed.
    pub(super) fn session_id(&self) -> &str {
        &self.session_id
    }

    /// Admit one prompt through the real ACP prompt handler and read
    /// frames until its response: (response, notifications in order).
    pub(super) async fn prompt(
        &mut self,
        text: String,
    ) -> (serde_json::Value, Vec<serde_json::Value>) {
        self.next_request_id += 1;
        let id = serde_json::Value::from(self.next_request_id);
        handle_session_prompt(
            id.clone(),
            json!({
                "sessionId": self.session_id,
                "prompt": [{ "type": "text", "text": text }],
            }),
            self.state.clone(),
            self.mode.clone(),
            self.tx.clone(),
        )
        .await;
        let mut notifications = Vec::new();
        loop {
            let Some(frame) = self.frames.recv().await else {
                panic!("ACP frame channel closed before the response");
            };
            if frame.get("id") == Some(&id)
                && (frame.get("result").is_some() || frame.get("error").is_some())
            {
                return (frame, notifications);
            }
            notifications.push(frame);
        }
    }

    /// Fire one prompt without waiting for its response (the settle
    /// loop may hold the turn open; pair with `next_response`).
    pub(super) async fn fire_prompt(&mut self, text: String) {
        self.next_request_id += 1;
        let id = serde_json::Value::from(self.next_request_id);
        self.pending_id = Some(id.clone());
        handle_session_prompt(
            id,
            json!({
                "sessionId": self.session_id,
                "prompt": [{ "type": "text", "text": text }],
            }),
            self.state.clone(),
            self.mode.clone(),
            self.tx.clone(),
        )
        .await;
    }

    /// Send the `session/cancel` notification for the hosted session.
    pub(super) async fn notify_cancel(&self) {
        super::handler::handle_notification(
            "session/cancel".to_string(),
            json!({ "sessionId": self.session_id }),
            self.state.clone(),
        )
        .await;
    }

    /// Read frames until the pending fired prompt answers, or fail after
    /// `RESPONSE_TIMEOUT` so a missing frame cannot hang the battery
    /// forever (the channel stays open, so `recv()` alone would await
    /// indefinitely).
    pub(super) async fn next_response(&mut self) -> serde_json::Value {
        let id = self.pending_id.clone().expect("a fired prompt");
        loop {
            let frame = tokio::time::timeout(RESPONSE_TIMEOUT, self.frames.recv())
                .await
                .unwrap_or_else(|_| {
                    panic!("no ACP response for request {id} within {RESPONSE_TIMEOUT:?}")
                })
                .unwrap_or_else(|| panic!("ACP frame channel closed before the response"));
            if frame.get("id") == Some(&id)
                && (frame.get("result").is_some() || frame.get("error").is_some())
            {
                return frame;
            }
        }
    }

    /// Read the next frame, failing the battery after `RESPONSE_TIMEOUT`
    /// instead of hanging it (the channel stays open, so `recv()` alone
    /// would await indefinitely).
    pub(super) async fn next_frame(&mut self) -> serde_json::Value {
        tokio::time::timeout(RESPONSE_TIMEOUT, self.frames.recv())
            .await
            .unwrap_or_else(|_| panic!("no ACP frame within {RESPONSE_TIMEOUT:?}"))
            .unwrap_or_else(|| panic!("ACP frame channel closed"))
    }

    /// Read frames until the response (result or error) carrying `id`.
    pub(super) async fn response(&mut self, id: &serde_json::Value) -> serde_json::Value {
        loop {
            let frame = self.next_frame().await;
            if frame.get("id") == Some(id)
                && (frame.get("result").is_some() || frame.get("error").is_some())
            {
                return frame;
            }
        }
    }

    /// The published `compaction` metas (the ACP `compaction_end`
    /// mapping) among a turn's notifications.
    pub(super) fn compaction_metas(notifications: &[serde_json::Value]) -> Vec<serde_json::Value> {
        notifications
            .iter()
            .filter_map(|frame| {
                Some(
                    frame
                        .get("params")?
                        .get("update")?
                        .get("_meta")?
                        .get(META)?
                        .get("compaction")?
                        .clone(),
                )
            })
            .collect()
    }

    /// The compaction frame kinds, for ordering
    /// assertions.
    pub(super) fn frame_kinds(notifications: &[serde_json::Value]) -> Vec<&'static str> {
        notifications
            .iter()
            .filter_map(|frame| {
                let meta = frame
                    .get("params")?
                    .get("update")?
                    .get("_meta")?
                    .get(META)?;
                if meta.get("compaction").is_some_and(|value| !value.is_null()) {
                    Some("compaction")
                } else {
                    None
                }
            })
            .collect()
    }

    /// The streamed text answers among a turn's notifications.
    pub(super) fn streamed_answers(notifications: &[serde_json::Value]) -> Vec<String> {
        notifications
            .iter()
            .filter_map(|frame| {
                frame
                    .get("params")?
                    .get("update")?
                    .get("content")?
                    .get("text")?
                    .as_str()
                    .map(str::to_string)
            })
            .collect()
    }

    /// The settled assistant usage of the newest assistant turn.
    pub(super) async fn latest_usage(&self) -> u64 {
        super::session::latest_assistant_message(self.engine.session.agent())
            .await
            .expect("an assistant message")
            .usage
            .total_tokens
    }

    /// The durable entry chain.
    pub(super) async fn entries(&self) -> Vec<uh_types::session::FileEntry> {
        self.engine
            .session
            .shared_persistence()
            .lock()
            .await
            .get_entries()
    }
}
