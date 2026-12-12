//! The faux-script engine assembly: the headless session assembly driven by a
//! scripted provider (`UNHARNESSED_FAUX_SCRIPT`) instead of the network.
//! Verification harness only, never set by the product; split out of
//! `print_runtime`.

use crate::mode::RunOptions;
use crate::print_runtime::{resolve_thinking_level, HeadlessEngine, ProviderTargetSlot};
use uh_core::session_engine::provider_adapter::{switchable_stream_fn, ProviderTarget};

/// The faux-script engine: identical session assembly, scripted provider.
/// The faux assembly over one session-manager selection (the RPC mode's
/// replacement builds share it under the same script).
pub(crate) async fn build_faux_engine_with(
    options: &RunOptions,
    script: &str,
    session_manager: Option<uh_core::session::manager::SessionManager>,
) -> Result<HeadlessEngine, String> {
    let config = &options.config;
    let script: serde_json::Value = serde_json::from_str(script)
        .map_err(|error| format!("invalid UNHARNESSED_FAUX_SCRIPT: {error}"))?;
    // Response entries: a plain string answers with fixed text;
    // `{"systemPrompt": true}` answers with the request's system prompt
    // (binary-level verification of session assembly; never used by the
    // product); any other object goes through the shared faux-script
    // parser the daemon worker seam uses — `{"text": ...}`,
    // `{"content": [...]}` blocks (thinking, text, tool calls), and the
    // scripted `stopReason`/`errorMessage`/`delayMs` fields the
    // overflow-recovery harnesses script provider error turns with.
    let response_steps: Vec<uh_ai::faux::FauxResponseStep> = script
        .get("responses")
        .and_then(serde_json::Value::as_array)
        .map(|entries| {
            entries
                .iter()
                .map(|entry| match entry {
                    serde_json::Value::String(text) => Ok(uh_ai::faux::FauxResponseStep::Message(
                        uh_ai::faux::faux_assistant_text_message(
                            text,
                            uh_ai::faux::FauxAssistantMessageOptions::default(),
                        ),
                    )),
                    serde_json::Value::Object(map)
                        if map.get("echoContext").and_then(serde_json::Value::as_bool)
                            == Some(true) =>
                    {
                        // Verification harness only: answer with the request's
                        // model-visible messages (one line per message) so a
                        // binary-level test can assert on the `<acp>` history tags
                        // and the post-compaction collapse. Never used by the product.
                        Ok(uh_ai::faux::FauxResponseStep::Factory(std::sync::Arc::new(
                            |context, _options, _call, _model| {
                                let mut lines: Vec<String> = Vec::new();
                                for message in &context.messages {
                                    let text = match message {
                                        uh_types::ai::Message::User(user) => user.content.text(),
                                        uh_types::ai::Message::Assistant(assistant) => assistant
                                            .content
                                            .iter()
                                            .filter_map(|block| match block {
                                                uh_types::ai::AssistantContentBlock::Text(text) => {
                                                    Some(text.text.clone())
                                                }
                                                _ => None,
                                            })
                                            .collect::<Vec<_>>()
                                            .join("\n"),
                                        uh_types::ai::Message::ToolResult(result) => result
                                            .content
                                            .iter()
                                            .filter_map(|block| match block {
                                                uh_types::ai::UserContentBlock::Text(text) => {
                                                    Some(text.text.clone())
                                                }
                                                _ => None,
                                            })
                                            .collect::<Vec<_>>()
                                            .join("\n"),
                                        // Un-modeled row: its verbatim JSON is the
                                        // visible text.
                                        uh_types::ai::Message::Raw(value) => value.to_string(),
                                    };
                                    let role = match message {
                                        uh_types::ai::Message::User(_) => "user",
                                        uh_types::ai::Message::Assistant(_) => "assistant",
                                        uh_types::ai::Message::ToolResult(_) => "toolResult",
                                        uh_types::ai::Message::Raw(_) => "unknown",
                                    };
                                    lines.push(format!("{role}:{text}"));
                                }
                                Ok(uh_ai::faux::faux_assistant_text_message(
                                    &lines.join("\n"),
                                    uh_ai::faux::FauxAssistantMessageOptions::default(),
                                ))
                            },
                        )))
                    }
                    serde_json::Value::Object(map)
                        if map.get("systemPrompt").and_then(serde_json::Value::as_bool)
                            == Some(true) =>
                    {
                        Ok(uh_ai::faux::FauxResponseStep::Factory(std::sync::Arc::new(
                            |context, _options, _call, _model| {
                                Ok(uh_ai::faux::faux_assistant_text_message(
                                    context.system_prompt.as_deref().unwrap_or_default(),
                                    uh_ai::faux::FauxAssistantMessageOptions::default(),
                                ))
                            },
                        )))
                    }
                    serde_json::Value::Object(_) => {
                        uh_ai::faux::script::parse_faux_script(&serde_json::json!({
                            "responses": [entry]
                        }))
                        .map(|parsed| {
                            let mut steps = parsed.responses.into_iter();
                            let first = steps
                                .next()
                                .expect("an object entry parses into one response step");
                            debug_assert!(steps.next().is_none());
                            first
                        })
                    }
                    _ => Ok(uh_ai::faux::FauxResponseStep::Message(
                        uh_ai::faux::faux_assistant_text_message(
                            "",
                            uh_ai::faux::FauxAssistantMessageOptions::default(),
                        ),
                    )),
                })
                .collect::<Result<Vec<_>, String>>()
        })
        .ok_or_else(|| "UNHARNESSED_FAUX_SCRIPT requires a responses array".to_string())??;
    // The same faux-script model contract as the daemon worker seam: a
    // `reasoning` model makes the harness script thinking-capable turns so
    // thinking-level resolution can be verified without the network.
    let reasoning = script
        .get("reasoning")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);
    // The `repeatLastResponse` script key (shared with the daemon worker
    // seam): once the queued responses run out, the provider re-serves the
    // last response on every further call instead of erroring with "No more
    // faux responses queued". Opt-in for harnesses whose flow keeps calling
    // the model past the script's depth (an autonomous continuation churn,
    // or a summarizer arm that would otherwise starve the turn responses);
    // the default stays the finite response budget.
    let repeat_last_response = script
        .get("repeatLastResponse")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);
    // The script pins the context window (the harness contract):
    // threshold/overflow verifiers size it to the probe they run.
    let context_window = script
        .get("contextWindow")
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(100_000);
    // The script paces the stream like a model writing (the shared
    // script contract): a client sees each delta arrive on its own.
    let tokens_per_second = script
        .get("tokensPerSecond")
        .and_then(serde_json::Value::as_f64)
        .filter(|rate| *rate > 0.0);
    // The script prices the model in the catalog's shape (dollars per
    // million tokens: `input`, `output`, `cacheRead`, `cacheWrite`), so
    // what a conversation costs can be verified without a paid provider.
    let cost = script
        .get("cost")
        .cloned()
        .and_then(|cost| serde_json::from_value::<uh_types::ai::ModelCost>(cost).ok());
    // The stable faux identity (`api: "faux"`, `provider: "faux"`) the
    // daemon's scripted engine registers under: verification fixtures can
    // declare faux-provider models in models.toml, and the ACP pickers'
    // in-process discovery then resolves them like real auth-configured
    // models.
    let registration =
        uh_ai::faux::register_faux_provider(uh_ai::faux::RegisterFauxProviderOptions {
            api: Some("faux".to_string()),
            provider: Some("faux".to_string()),
            models: Some(vec![uh_ai::faux::FauxModelDefinition {
                id: "faux-1".to_string(),
                name: Some("Faux Model".to_string()),
                reasoning: Some(reasoning),
                input: Some(vec![uh_types::ai::ModelInput::Text]),
                cost,
                context_window: Some(context_window),
                max_tokens: Some(4_096),
            }]),
            tokens_per_second,
            ..Default::default()
        });
    registration.set_responses(response_steps);
    registration.set_repeat_last_response(repeat_last_response);
    let model = registration.get_model();
    let agent_model = uh_agent::types::Model::from(model.clone());
    let provider_target: ProviderTargetSlot =
        std::sync::Arc::new(std::sync::RwLock::new(Some(ProviderTarget {
            api_key: None,
            model: model.clone(),
            service_tier: None,
            headers: None,
        })));
    let stream_fn = switchable_stream_fn(std::sync::Arc::clone(&provider_target));
    // The faux path shares the session-manager wiring (persist / --no-session
    // / --resume / --continue) with the real provider path so binary-level
    // tests can verify persistence without the network.
    let engine = uh_core::session_engine::engine::create_session(
        uh_core::session_engine::engine::SessionEngineConfig {
            cwd: config.cwd.clone(),
            agent_dir: config.agent_dir.clone(),
            mcp_manager: None,
            model: Some(agent_model),
            thinking_level: Some(resolve_thinking_level(config, &model)),
            stream_fn: Some(stream_fn),
            // No model-facing built-ins: the engine adds the kernel-backed
            // `ipython` tool itself (the TS product exposes only the REPL tool).
            tools: Vec::new(),
            custom_system_prompt: config.system_prompt.clone(),
            prompt_guidelines: config.append_system_prompt.clone(),
            session_manager,
            additional_skill_paths: vec![],
            additional_prompt_paths: vec![],
            extra_builtin_skill_overrides: vec![],
            model_info: Some(model.clone()),
            // The faux engine is a Rust-only verification harness, not a
            // product surface: no background kernel boot in tests.
            prewarm_ipython_kernel: None,
            queued_steering_probe: None,
            image_model_router: None,
        },
    )
    .await
    .map_err(|error| format!("{error:#}"))?;
    Ok(HeadlessEngine {
        engine,
        model,
        api_key: None,
        provider_target,
    })
}
