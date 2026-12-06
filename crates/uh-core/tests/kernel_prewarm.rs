// The Tier-C/D ruling (fleet-uniform, 2026-09-28) - this target's own
// crate root: the same bounded-boundary disposition as src/lib.rs
// (large_futures/too_many_lines/the cast family; details there).
#![allow(
    clippy::large_futures,
    clippy::too_many_lines,
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_sign_loss,
    clippy::cast_precision_loss
)]

//! Verifier integration test for the session-creation kernel prewarm (TS
//! `prewarmIpythonKernel` from `createDefaultRuntimeFactory`): a session
//! whose engine config requests the prewarm boots its
//!   kernel in the background at creation — observable through the
//!   provisioner's running kernel — so a compaction with NO `ipython`
//!   tool use still lands the `ipython_state` notice row (TS parity: the
//!   TS daemon prewarms, so its sessions always have the running kernel the
//!   post-compaction notice reads).
//!
//! The kernel Python is ambient product state (the auto-bootstrapped kernel
//! venv); like `kernel_lifecycle.rs`, these tests skip (with a note) on
//! machines without a live install so the suite stays hermetic elsewhere.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use uh_core::session_engine::compact_session::CompactOutcome;
use uh_core::session_engine::engine::{create_session, SessionEngine, SessionEngineConfig};
use uh_core::session_engine::provider_adapter::real_stream_fn;
use uh_core::session_engine::{PromptOptions, PromptOutcome};
use uh_types::session::FileEntry;

/// The faux provider registry is process-global and both tests drive it:
/// the std lock serializes them (they are the only contenders, so holding
/// it across awaits is safe).
static FAUX_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// The kernel Python with unharnessed-runtime installed (the interpreter
/// the session-path provisioner resolves). Skipped (with a note) on
/// machines without a live install; set `UH_CORE_KERNEL_PYTHON` to point at
/// an explicit interpreter instead.
fn kernel_python() -> Option<PathBuf> {
    if let Some(explicit) = std::env::var_os("UH_CORE_KERNEL_PYTHON") {
        let explicit = PathBuf::from(explicit);
        assert!(
            explicit.exists(),
            "UH_CORE_KERNEL_PYTHON {} not found",
            explicit.display()
        );
        return Some(explicit);
    }
    let candidate = PathBuf::from(std::env::var("HOME").map_or_else(
        |_| "/home/ubuntu/.unharnessed/kernel-venv/bin/python".to_string(),
        |home| format!("{home}/.unharnessed/kernel-venv/bin/python"),
    ));
    if candidate.exists() {
        return Some(candidate);
    }
    eprintln!(
        "kernel python {} not found; skipping live prewarm test",
        candidate.display()
    );
    None
}

/// One faux provider session: the model, its agent-loop shape, and the
/// stream function, with the scripted responses queued.
struct FauxSession {
    model: uh_types::ai::Model,
    stream_fn: uh_agent::stream::StreamFn,
}

fn faux_session(responses: Vec<String>) -> FauxSession {
    let registration =
        uh_ai::faux::register_faux_provider(uh_ai::faux::RegisterFauxProviderOptions {
            models: Some(vec![uh_ai::faux::FauxModelDefinition {
                id: "faux-1".to_string(),
                name: Some("Faux".to_string()),
                reasoning: Some(false),
                input: Some(vec![uh_types::ai::ModelInput::Text]),
                cost: None,
                context_window: Some(100_000),
                max_tokens: Some(4_096),
            }]),
            ..Default::default()
        });
    registration.set_responses(
        responses
            .into_iter()
            .map(|text| {
                uh_ai::faux::FauxResponseStep::Message(uh_ai::faux::faux_assistant_text_message(
                    &text,
                    uh_ai::faux::FauxAssistantMessageOptions::default(),
                ))
            })
            .collect(),
    );
    // Repeat-last keeps the scripted budget non-exhaustible: a compaction
    // that splits the turn makes a second (turn-prefix) summarizer call, and
    // the finite budget raced it (flaky). The assertions are unchanged.
    registration.set_repeat_last_response(true);
    let model = registration.get_model();
    let stream_fn = real_stream_fn(None, model.clone());
    FauxSession { model, stream_fn }
}

/// The agent-loop model shape the engine config takes.
fn agent_model(model: &uh_types::ai::Model) -> uh_agent::types::Model {
    uh_agent::types::Model::from(model.clone())
}

/// Whether the session's kernel finished booting and is running (the
/// provisioner the engine exposes for liveness probes).
fn kernel_running(engine: &SessionEngine) -> bool {
    engine
        .kernel_provisioner_weak()
        .upgrade()
        .is_some_and(|provisioner| provisioner.has_running_kernel())
}

/// Wait for the prewarmed boot to finish (the boot is a background task).
async fn wait_for_kernel_boot(engine: &SessionEngine) {
    let deadline = Instant::now() + Duration::from_mins(2);
    while !kernel_running(engine) {
        assert!(
            Instant::now() < deadline,
            "the prewarmed kernel never finished booting"
        );
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

/// The prewarm fires at creation (no `ipython` tool use anywhere): the
/// background boot completes, the session's compaction sees
/// a running kernel, and the hidden `ipython_state` notice lands on the
/// durable entries — with the empty-namespace arm, because the model never
/// ran a cell.
#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn prewarmed_kernel_lands_compaction_notice_without_tool_use() {
    let Some(_kernel_python) = kernel_python() else {
        return;
    };
    let _guard = FAUX_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let dir = tempfile::TempDir::new().expect("temp dir");
    let agent_dir = dir.path().join("agent");
    std::fs::create_dir_all(&agent_dir).expect("agent dir");
    let cwd = dir.path().join("project");
    std::fs::create_dir_all(&cwd).expect("cwd");
    std::fs::write(
        agent_dir.join("settings.json"),
        serde_json::json!({
            "compaction": { "enabled": true, "reserveTokens": 1000, "keepRecentTokens": 10 }
        })
        .to_string(),
    )
    .expect("settings");

    // Two plain text turns (a single turn is too short for a cut) and the
    // compaction summarizer's reply; no `ipython` tool call anywhere.
    let faux = faux_session(vec![
        "history one noted".to_string(),
        "history two noted".to_string(),
        "the compaction summary".to_string(),
    ]);
    let engine = create_session(SessionEngineConfig {
        cwd: cwd.clone(),
        agent_dir: agent_dir.clone(),
        model: Some(agent_model(&faux.model)),
        stream_fn: Some(faux.stream_fn),
        tools: Vec::new(),
        prewarm_ipython_kernel: Some(true),
        ..Default::default()
    })
    .await
    .expect("create the prewarmed session");

    // The prewarm's boot, without a single ipython tool call.
    wait_for_kernel_boot(&engine).await;

    // Plain text turns: history for the compaction, no tool use.
    for turn in ["history turn one", "history turn two"] {
        let outcome = engine
            .session
            .prompt(turn, PromptOptions::default())
            .await
            .expect("prompt");
        assert_eq!(outcome, PromptOutcome::Prompt);
        engine.session.agent().wait_for_idle().await;
    }

    let compacted = engine
        .session
        .compact(None, &faux.model, None, None)
        .await
        .expect("compact");
    let run = match compacted {
        CompactOutcome::Ran(run) => run,
        CompactOutcome::Skipped(reason) => panic!("compaction must run, skipped: {reason}"),
    };
    let notice = run
        .ipython_state
        .expect("the prewarmed kernel must land the ipython_state notice");
    assert_eq!(notice.custom_type, "ipython_state");
    assert!(!notice.display, "the notice is never rendered");
    let uh_types::ai::UserContent::Text(content) = &notice.content else {
        panic!("the notice content is text");
    };
    assert!(content.contains("[python-state]"), "{content}");
    assert!(
        content.contains("Your Python kernel persisted through compaction"),
        "{content}"
    );
    // The live-names detail arm is environment-dependent (the bootstrap
    // pre-imports the installed Python skills as live names), so only the
    // persistence sentence is pinned here — same scoping as the battery's
    // kernel-notice differential.
    // The durable row landed on the session entries.
    let entries = engine.session.entries().await;
    assert!(
        entries.iter().any(|entry| match entry {
            FileEntry::CustomMessage { payload, .. } => {
                payload.custom_type == "ipython_state"
            }
            _ => false,
        }),
        "the notice must be durable"
    );
}
