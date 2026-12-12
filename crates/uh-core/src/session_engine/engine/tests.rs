//! The engine unit battery: the scripted tool loop,
//! the MCP-gating unlock, and the ipython tool
//! registration.
use super::*;
use crate::session_engine::tool_bridge::{bridge_tool, ToolDefinitionBridge};
use crate::session_engine::{PromptOptions, PromptOutcome};
use crate::tools::tool_definition::{ExecutionMode, ToolDefinition, ToolExecutionResult};
use uh_agent::scripted::ScriptedProvider;

fn echo_definition() -> ToolDefinition {
    ToolDefinition {
        name: "echo".to_string(),
        label: "Echo".to_string(),
        description: "Echoes its input".to_string(),
        prompt_snippet: String::new(),
        parameters: serde_json::json!({
            "type": "object",
            "properties": { "text": { "type": "string" } },
            "required": ["text"]
        }),
        execution_mode: Some(ExecutionMode::Sequential),
        prepare_arguments: None,
        execute: Arc::new(|_id, params, _signal, _on_update| {
            let text = params
                .get("text")
                .and_then(|t| t.as_str())
                .unwrap_or_default()
                .to_string();
            Box::pin(async move { Ok(ToolExecutionResult::text(format!("echo: {text}"))) })
        }),
    }
}

#[tokio::test]
async fn engine_runs_tool_loop_and_persists() {
    let model = uh_agent::types::Model {
        id: "m".into(),
        name: "m".into(),
        api: "test".into(),
        provider: "test".into(),
        base_url: "http://localhost".into(),
        reasoning: false,
        cost: uh_agent::types::UsageCost::default(),
        context_window: 1_000,
        max_tokens: 100,
    };
    let provider = Arc::new(ScriptedProvider::new(model.clone()));
    // First turn: call the tool. Second turn: final text.
    provider.push_tool_call_turn(
        Some("checking"),
        vec![("call-1", "echo", serde_json::json!({ "text": "hi" }))],
    );
    provider.push_text_turn("all done");

    let tmp = tempfile::tempdir().unwrap();
    let cwd = tmp.path().join("project");
    std::fs::create_dir_all(&cwd).unwrap();
    let engine = create_session(SessionEngineConfig {
        queued_steering_probe: None,
        image_model_router: None,
        cwd: cwd.clone(),
        agent_dir: tmp.path().join("agent"),
        mcp_manager: None,
        model: Some(model),
        thinking_level: None,
        stream_fn: Some(provider.stream_fn()),
        tools: vec![bridge_tool(echo_definition())],
        custom_system_prompt: None,
        prompt_guidelines: vec![],
        session_manager: None,
        additional_skill_paths: vec![],
        additional_prompt_paths: vec![],
        extra_builtin_skill_overrides: vec![],
        model_info: None,
        prewarm_ipython_kernel: None,
    })
    .await
    .unwrap();

    // The system prompt is the layered assembly: static core layer
    // first, dynamic tail after.
    assert!(engine.system_prompt.starts_with("# Unharnessed"));

    let outcome = engine
        .session
        .prompt("run the echo tool", PromptOptions::default())
        .await
        .unwrap();
    assert_eq!(outcome, PromptOutcome::Prompt);
    engine.session.agent().wait_for_idle().await;

    // The loop executed the tool and produced the final message.
    let state = engine.session.agent().state().await;
    assert!(state.messages.iter().any(|message| match message {
        uh_agent::types::AgentMessage::Standard(uh_agent::types::Message::ToolResult(result)) => {
            result.tool_name == "echo"
        }
        _ => false,
    }));
    assert!(state.messages.iter().any(|message| match message {
        uh_agent::types::AgentMessage::Standard(uh_agent::types::Message::Assistant(assistant)) => {
            assistant.content.iter().any(|block| {
                matches!(
                    block,
                    uh_agent::types::AssistantContent::Text(text) if text.text == "all done"
                )
            })
        }
        _ => false,
    }));
    // The session persisted user + assistant turns.
    let entries = engine.session.entries().await;
    assert!(entries.iter().any(|entry| matches!(
        entry,
        uh_types::session::FileEntry::Message {
            message: uh_types::session::AgentMessage::User(user),
            ..
        } if user.content.text() == "run the echo tool"
    )));
    let _ = ToolDefinitionBridge::new;
}

#[tokio::test]
async fn create_session_registers_ipython_tool() {
    let dir = tempfile::TempDir::new().unwrap();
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
    registration.set_responses(vec![uh_ai::faux::FauxResponseStep::Message(
        uh_ai::faux::faux_assistant_text_message(
            "ok",
            uh_ai::faux::FauxAssistantMessageOptions::default(),
        ),
    )]);
    let model = registration.get_model();
    let agent_model = uh_agent::types::Model::from(model.clone());
    let stream_fn = crate::session_engine::provider_adapter::real_stream_fn(None, model.clone());
    let engine = create_session(SessionEngineConfig {
        cwd: dir.path().to_path_buf(),
        agent_dir: dir.path().to_path_buf(),
        model: Some(agent_model),
        stream_fn: Some(stream_fn),
        tools: Vec::new(),
        ..Default::default()
    })
    .await
    .unwrap();
    // The agent loop gained the ipython tool backed by the kernel.
    let names: Vec<String> = engine
        .session
        .agent()
        .state()
        .await
        .tools
        .iter()
        .map(|tool| tool.name().to_string())
        .collect();
    assert!(
        names.iter().any(|name| name == "ipython"),
        "tools: {names:?}"
    );
}

// The `compaction.preset` knob (`balanced | aggressive | conservative`): a
// settings value the settings UI exposes and documents, whose failure list is
// written here before the code.
//
//  1. a preset is exposed and documented but no code reads it, so `aggressive`
//     folds exactly like `balanced` (the knob lies);
//  2. `conservative` does not keep more (neither a larger reserve nor a larger
//     resident tail);
//  3. `balanced` / no preset drifts from the engine's historical defaults;
//  4. an explicitly set `reserveTokens` is overridden by the preset;
//  5. an explicitly set `keepRecentTokens` is overridden by the preset;
//  6. a typo'd preset (`"yolo"`) does not fall back to the defaults (it would
//     take the budgets down with it).
mod compaction_preset {
    use super::*;

    /// One engine built from a session settings document written to
    /// `agent_dir/settings.json` (the real loader path the daemon and the CLI
    /// take), and the compaction budgets it resolved. Each call registers its
    /// own faux provider under a unique model id, so the process-global faux
    /// seam never collides with a sibling test.
    async fn resolved(
        settings: serde_json::Value,
    ) -> crate::session_engine::compaction::CompactionSettings {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let id = format!("preset-{}", NEXT.fetch_add(1, Ordering::Relaxed));
        let registration =
            uh_ai::faux::register_faux_provider(uh_ai::faux::RegisterFauxProviderOptions {
                models: Some(vec![uh_ai::faux::FauxModelDefinition {
                    id: id.clone(),
                    name: Some("Preset Model".to_string()),
                    reasoning: Some(false),
                    input: Some(vec![uh_types::ai::ModelInput::Text]),
                    cost: None,
                    context_window: Some(200_000),
                    max_tokens: Some(4_096),
                }]),
                ..Default::default()
            });
        let model = registration.get_model();
        let stream_fn =
            crate::session_engine::provider_adapter::real_stream_fn(None, model.clone());
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("agent")).unwrap();
        std::fs::write(
            dir.path().join("agent").join("settings.json"),
            settings.to_string(),
        )
        .unwrap();
        let engine = create_session(SessionEngineConfig {
            cwd: dir.path().to_path_buf(),
            agent_dir: dir.path().join("agent"),
            model: Some(uh_agent::types::Model::from(model)),
            stream_fn: Some(stream_fn),
            tools: Vec::new(),
            ..Default::default()
        })
        .await
        .unwrap();
        let resolved = engine.session.compaction_settings();
        drop(engine);
        registration.unregister();
        resolved
    }

    fn defaults() -> crate::session_engine::compaction::CompactionSettings {
        crate::session_engine::compaction::CompactionSettings::default()
    }

    /// (1), (2), (3): each preset moves the two existing knobs in its stated
    /// direction, and `balanced` (or no preset at all) is the engine default.
    #[tokio::test]
    async fn each_preset_moves_the_folding_budgets_in_its_stated_direction() {
        let baseline = defaults();
        let balanced =
            resolved(serde_json::json!({ "compaction": { "preset": "balanced" } })).await;
        assert_eq!(balanced, baseline);

        let unset = resolved(serde_json::json!({})).await;
        assert_eq!(unset, baseline);

        // (1) aggressive: fold earlier, keep a smaller resident tail.
        let aggressive =
            resolved(serde_json::json!({ "compaction": { "preset": "aggressive" } })).await;
        assert!(
            aggressive.keep_recent_tokens < baseline.keep_recent_tokens,
            "aggressive keeps {} vs {}",
            aggressive.keep_recent_tokens,
            baseline.keep_recent_tokens
        );
        assert!(
            aggressive.reserve_tokens < baseline.reserve_tokens,
            "aggressive reserves {} vs {}",
            aggressive.reserve_tokens,
            baseline.reserve_tokens
        );

        // (2) conservative: keep more, reserve more.
        let conservative =
            resolved(serde_json::json!({ "compaction": { "preset": "conservative" } })).await;
        assert!(
            conservative.keep_recent_tokens > baseline.keep_recent_tokens,
            "conservative keeps {} vs {}",
            conservative.keep_recent_tokens,
            baseline.keep_recent_tokens
        );
        assert!(
            conservative.reserve_tokens > baseline.reserve_tokens,
            "conservative reserves {} vs {}",
            conservative.reserve_tokens,
            baseline.reserve_tokens
        );
    }

    /// (4), (5): a preset is a DEFAULT, never an override — each explicitly set
    /// knob wins, and the knob left unset still follows the preset.
    #[tokio::test]
    async fn explicitly_set_budgets_win_over_the_preset() {
        let baseline = defaults();
        let preset =
            resolved(serde_json::json!({ "compaction": { "preset": "aggressive" } })).await;
        let explicit = resolved(serde_json::json!({
            "compaction": {
                "preset": "aggressive",
                "reserveTokens": 12_345,
                "keepRecentTokens": 6_789
            }
        }))
        .await;
        assert_eq!(explicit.reserve_tokens, 12_345);
        assert_eq!(explicit.keep_recent_tokens, 6_789);
        // Each knob alone: the other keeps following the preset.
        let only_reserve = resolved(serde_json::json!({
            "compaction": { "preset": "aggressive", "reserveTokens": 12_345 }
        }))
        .await;
        assert_eq!(only_reserve.reserve_tokens, 12_345);
        assert_eq!(only_reserve.keep_recent_tokens, preset.keep_recent_tokens);
        assert_ne!(only_reserve.keep_recent_tokens, baseline.keep_recent_tokens);
        let only_tail = resolved(serde_json::json!({
            "compaction": { "preset": "conservative", "keepRecentTokens": 6_789 }
        }))
        .await;
        assert_eq!(only_tail.keep_recent_tokens, 6_789);
        let conservative =
            resolved(serde_json::json!({ "compaction": { "preset": "conservative" } })).await;
        assert_eq!(only_tail.reserve_tokens, conservative.reserve_tokens);
    }

    /// (6): a wrong preset value unsets the preset alone (the lenient
    /// deserializer's contract); the budgets stay the defaults and the rest of
    /// the `compaction` block survives.
    #[tokio::test]
    async fn a_typo_preset_falls_back_to_the_defaults() {
        let resolved = resolved(serde_json::json!({
            "compaction": { "preset": "yolo", "enabled": true }
        }))
        .await;
        assert_eq!(resolved, defaults());
        assert!(resolved.enabled);
    }
}
