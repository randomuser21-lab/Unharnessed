//! The print-boundary tests (moved with their concern from the facade).

use super::*;
use serde_json::json;
use uh_core::session::manager::SessionManager;
use uh_core::session_engine::engine::{create_session, SessionEngineConfig};
use uh_types::session::FileEntry;

/// The faux model's per-request output budget (maxTokens `16_384` under the
/// `32_000` compaction output reserve): threshold fixtures subtract it from the window
/// alongside the headroom (the combined input+output ceiling).
const FAUX_REQUEST_BUDGET: u64 = 16_384;

/// The faux provider registers process-globally; one test at a time
/// keeps the queued responses deterministic. Async-aware: the guard
/// spans the whole await-driven test body.
static FAUX_TEST_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// The TS overflow error shape: an Anthropic token-overflow message.
/// The retry-turn entry paces the stream (`delayMs`), so its settled
/// message timestamp lands strictly after the compaction entry's (the
/// `assistantIsFromBeforeCompaction` guard compares millisecond
/// timestamps; a real provider round-trip spans more than one).
fn overflow_error(delay_ms: u64) -> Value {
    let mut entry = json!({
        "text": "",
        "stopReason": "error",
        "errorMessage": "prompt is too long: 213462 tokens > 200000 maximum",
    });
    if delay_ms > 0 {
        entry["delayMs"] = json!(delay_ms);
    }
    entry
}

/// The faux error text as it surfaces on the settled message.
const OVERFLOW_ERROR: &str = "prompt is too long: 213462 tokens > 200000 maximum";

/// The compactable compaction settings (the `keepRecentTokens` cut
/// keeps ~10 tokens, so an overflow recovery with pre-cut history
/// summarizes it).
fn compactable_settings() -> Value {
    json!({ "compaction": { "enabled": true, "reserveTokens": 1, "keepRecentTokens": 10 } })
}

/// One faux-driven engine over its own tempdir with explicit compaction
/// settings, optionally resuming a persisted session file (the
/// `--continue` shape).
async fn faux_engine_with_settings(
    script: Value,
    settings: Value,
    session_manager: Option<SessionManager>,
) -> (SessionEngine, tempfile::TempDir, Model) {
    let dir = tempfile::TempDir::new().unwrap();
    let agent_dir = dir.path().join("agent");
    std::fs::create_dir_all(&agent_dir).unwrap();
    std::fs::write(agent_dir.join("settings.json"), settings.to_string()).unwrap();
    let parsed = uh_ai::faux::script::parse_faux_script(&script).unwrap();
    let registration =
        uh_ai::faux::register_faux_provider(uh_ai::faux::RegisterFauxProviderOptions {
            models: Some(vec![parsed.model]),
            ..Default::default()
        });
    registration.set_responses(parsed.responses);
    registration.set_repeat_last_response(parsed.repeat_last_response);
    let model = registration.get_model();
    let stream_fn = uh_core::session_engine::provider_adapter::real_stream_fn(None, model.clone());
    let agent_model: uh_agent::types::Model = uh_agent::types::Model::from(model.clone());
    let session_manager = session_manager
        .or_else(|| {
            Some(SessionManager::persisted(
                dir.path(),
                &dir.path().join("sessions"),
            ))
        })
        .expect("a session manager");
    let engine = create_session(SessionEngineConfig {
        // The test engine never routes image turns (TS tests run the same
        // un-configured image-model default).
        image_model_router: None,
        cwd: dir.path().to_path_buf(),
        agent_dir,
        mcp_manager: None,
        model: Some(agent_model),
        thinking_level: None,
        stream_fn: Some(stream_fn),
        tools: Vec::new(),
        custom_system_prompt: None,
        prompt_guidelines: Vec::new(),
        session_manager: Some(session_manager),
        additional_skill_paths: Vec::new(),
        additional_prompt_paths: Vec::new(),
        extra_builtin_skill_overrides: Vec::new(),
        model_info: Some(model.clone()),
        prewarm_ipython_kernel: None,
        queued_goal_context_purge: None,
        queued_steering_probe: None,
    })
    .await
    .expect("the faux session assembles");
    (engine, dir, model)
}

/// Admit one prompt through the production flow: the pre-turn check,
/// the prompt, and the settled-turn boundary.
async fn admit(
    boundary: &mut TurnBoundary,
    engine: &SessionEngine,
    model: &Model,
    prompt: String,
) -> Result<(), String> {
    boundary.run_pre_turn(engine, model, None).await?;
    engine
        .session
        .prompt(&prompt, uh_core::session_engine::PromptOptions::default())
        .await
        .expect("the prompt admits");
    engine.session.agent().wait_for_idle().await;
    boundary.run_at_settled_turn(engine, model, None).await
}

/// The durable `compaction_outcome` rows, in order.
async fn outcome_rows(engine: &SessionEngine) -> Vec<uh_types::session::CustomMessageEntry> {
    engine
        .session
        .entries()
        .await
        .iter()
        .filter_map(|entry| match entry {
            FileEntry::CustomMessage { payload, .. }
                if payload.custom_type == "compaction_outcome" =>
            {
                Some(payload.clone())
            }
            _ => None,
        })
        .collect()
}

/// The number of persisted compaction entries.
async fn compaction_count(engine: &SessionEngine) -> usize {
    engine
        .session
        .entries()
        .await
        .iter()
        .filter(|entry| matches!(entry, FileEntry::Compaction { .. }))
        .count()
}

/// The persisted user messages (the retry must not re-add one).
async fn user_texts(engine: &SessionEngine) -> Vec<String> {
    engine
        .session
        .entries()
        .await
        .iter()
        .filter_map(|entry| match entry {
            FileEntry::Message {
                message: SessionAgentMessage::User(user),
                ..
            } => Some(user.content.text()),
            _ => None,
        })
        .collect()
}

/// The last assistant message of the live loop context, if any.
async fn last_assistant(engine: &SessionEngine) -> Option<uh_types::ai::AssistantMessage> {
    if let SessionAgentMessage::Assistant(assistant) =
        engine.session.last_assistant_message().await?
    {
        return Some(assistant);
    }
    None
}

/// A capturing sink for json-mode event verification.
fn capture_sink() -> (EventSink, std::sync::Arc<std::sync::Mutex<Vec<Value>>>) {
    let events = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let sink: EventSink = {
        let events = std::sync::Arc::clone(&events);
        std::sync::Arc::new(move |event: &Value| events.lock().unwrap().push(event.clone()))
    };
    (sink, events)
}

// The boundary batteries are split by concern into the child modules; the
// shared faux harness (the engine builder and the row readers) stays here.
mod autonomous;
mod overflow;
mod threshold;
