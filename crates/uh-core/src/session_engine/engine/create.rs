//! Session assembly: build a running agent session from a config (the
//! `createAgentSession` wiring: resources, prompt, model, tools, loop, and
//! persistence). Split out of the engine facade beside the handle type.

use std::path::PathBuf;
use std::sync::Arc;

use uh_agent::agent::{Agent, AgentInitialState, AgentOptions};
use uh_agent::types::ThinkingLevel;

use crate::resources::{load_resources, ResourceLoaderOptions};
use crate::session::manager::SessionManager;

use super::{AgentSession, SessionEngine, SessionEngineConfig};

/// Resolve the MCP gating the prompt needs: the enabled persistent generic
/// servers (prompt `mcp` guidance).
async fn mcp_gating(
    settings: &crate::settings::SettingsManager,
    agent_dir: std::path::PathBuf,
) -> anyhow::Result<(Vec<String>, crate::mcp::McpManager)> {
    let user_servers = settings
        .settings()
        .mcp_servers
        .clone()
        .unwrap_or_default()
        .into_iter()
        .filter_map(|(server, config)| match serde_json::from_value(config) {
            Ok(parsed) => Some((server, parsed)),
            Err(error) => {
                tracing::warn!("ignoring invalid MCP server config \"{server}\": {error}");
                None
            }
        })
        .collect::<std::collections::HashMap<String, crate::mcp::McpServerConfig>>();
    // The MCP manager snapshots auth with a blocking lock; run it off the
    // async runtime (session construction is async). The manager stays
    // alive on the session: it is the source for the `mcp.*` host
    // requests the kernel sends while serving generic MCP servers.
    // The task's handle lives in a `JoinSet` (R20): it is joined below and
    // the set is shut down before returning, so a panic in the blocking
    // closure surfaces as this function's error instead of being dropped
    // with an unawaited handle. The result is needed to build the prompt,
    // so the join cannot wait for engine shutdown — the handle is tracked
    // here, where the task is spawned.
    let mut gating_tasks = tokio::task::JoinSet::new();
    gating_tasks
        .spawn_blocking(move || crate::mcp::McpManager::prompt_gating(user_servers, &agent_dir));
    let joined = gating_tasks.join_next().await;
    gating_tasks.shutdown().await;
    let (generic_servers, manager) = joined
        .ok_or_else(|| anyhow::anyhow!("MCP gating task failed: no result"))?
        .map_err(|error| {
            if error.is_panic() {
                let payload = error.into_panic();
                let message = payload
                    .downcast_ref::<&str>()
                    .copied()
                    .map(str::to_owned)
                    .or_else(|| payload.downcast_ref::<String>().cloned())
                    .unwrap_or_else(|| String::from("unknown panic payload"));
                anyhow::anyhow!("MCP gating task panicked: {message}")
            } else {
                anyhow::anyhow!("MCP gating task failed: {error}")
            }
        })?;
    Ok((generic_servers, manager))
}

/// Assemble a session: load resources, build the system prompt, and start the
/// loop with persistence wiring.
///
/// # Errors
///
/// Returns an error when the MCP gating task fails, when the session
/// resources cannot be resolved or loaded, or when the runtime bootstrap
/// fails.
///
/// # Panics
///
/// Panics if an injected MCP manager's mutex is poisoned.
pub async fn create_session(mut config: SessionEngineConfig) -> anyhow::Result<SessionEngine> {
    let cwd = config.cwd.clone();
    // Session persistence first: the conversation-log path and the resume
    // context both come from the session manager (TS `_rebuildSystemPrompt`
    // reads `sessionManager.getSessionFile()`).
    let session_manager = config
        .session_manager
        .unwrap_or_else(|| SessionManager::in_memory(&cwd));
    let conversation_log = session_manager
        .get_session_file()
        .map(|path| path.display().to_string());
    let wiring = crate::session_engine::runtime_wiring::wire_session_runtime(session_manager);

    let settings = crate::settings::SettingsManager::create(&cwd, &config.agent_dir);
    let service_tier_preference = settings.get_default_service_tier();
    // Captured before `settings` moves into the resource loader. The preset
    // (`compaction.preset`) is consumed HERE, once: it supplies the two folding
    // budgets as defaults, and an explicitly set knob always wins over it, so
    // every consumer below (the agent-driven runtime, the engine's resolved
    // settings, the `acp_status` readout) reads the same numbers.
    let compaction_settings = settings.settings().compaction.clone().unwrap_or_default();
    let resolved_compaction =
        crate::session_engine::compaction::resolve_settings(&compaction_settings);
    // Isolated ipython cells and detached jobs share one permit budget; the
    // setting is fixed for the session, like the other resource bounds.
    let max_parallel_cells = crate::session_engine::ipython_jobs::resolve_max_parallel_cells(
        settings.settings().max_parallel_cells,
    );
    // Per-session spend cap (settings `cost.maxSessionUsd`): the turn
    // boundary warns at 80% and stops the session at 100% of it.
    let cost_cap = settings
        .settings()
        .cost
        .as_ref()
        .and_then(|cost| cost.max_session_usd);
    // The instructions per model, read once: a change waits for the next
    // session, a model switch in this one picks from these.
    let model_instructions = settings
        .settings()
        .model_instructions
        .clone()
        .unwrap_or_default();
    // Request timing (TS #2462): the settings half of the flag is read once
    // here — `settings` moves into the resource loader below and its merged
    // snapshot is fixed for the session anyway — while the `UNHARNESSED_REQUEST_TIMING`
    // env half stays live inside the wrappers' per-request check.
    let request_timing_settings = settings.get_request_timing();
    // `enableSkillCommands`: whether `/skill:<name>` expands (read once,
    // like the skills it expands against).
    let skill_commands = settings.get_enable_skill_commands();
    // The prompt's MCP guidance comes from the SAME manager the session
    // keeps for `mcp.*` host requests: an injected manager is served
    // without a second settings read and a second snapshot.
    let (mcp_manager, generic_mcp_servers) = if let Some(manager) = config.mcp_manager.take() {
        let servers = manager
            .lock()
            .unwrap()
            .get_enabled_persistent_generic_servers();
        (manager, servers)
    } else {
        let (servers, manager) = mcp_gating(&settings, config.agent_dir.clone()).await?;
        (std::sync::Arc::new(std::sync::Mutex::new(manager)), servers)
    };
    let extra_builtin_skill_overrides = config.extra_builtin_skill_overrides.clone();
    let resources = load_resources(ResourceLoaderOptions {
        cwd: cwd.clone(),
        agent_dir: config.agent_dir.clone(),
        settings: Some(settings),
        extra_builtin_skill_overrides,
        additional_skill_paths: config.additional_skill_paths.clone(),
        additional_prompt_paths: config.additional_prompt_paths.clone(),
        no_skills: false,
        no_prompt_templates: false,
        no_context_files: false,
        system_prompt: config.custom_system_prompt.clone(),
        ..Default::default()
    });

    let model = config
        .model
        .ok_or_else(|| anyhow::anyhow!("a resolved model is required"))?;
    let stream_fn = config
        .stream_fn
        .ok_or_else(|| anyhow::anyhow!("a provider stream_fn is required"))?;
    // `model.info` facts, captured before the model moves into the loop.
    let model_info = match config.model_info.clone() {
        Some(full) => crate::session_engine::turn_boundary::ModelInfo {
            id: full.id,
            provider: full.provider,
            input: full.input,
        },
        None => crate::session_engine::turn_boundary::ModelInfo {
            id: model.id.clone(),
            provider: model.provider.clone(),
            input: Vec::new(),
        },
    };

    // The runtime wiring: host handlers ride the kernel provisioner, and
    // the agent gains the `ipython` tool backed by that kernel (unless the
    // caller supplied one).
    let python_skills =
        crate::session_engine::runtime_wiring::kernel_python_skills(&resources.skills);
    let session_id = wiring.session.lock().await.get_session_id().to_string();
    let mut handlers = wiring.handlers.clone();
    // The `mcp.*` host requests (config/refresh/begin_login) the kernel's
    // generic MCP registry sends while listing or calling generic servers.
    // The registration takes the shared manager: the
    // inventory handler (list_connections) serves live views per request.
    crate::mcp::McpManager::register_host_handlers(&mcp_manager, &mut handlers);
    // The turn-boundary surface: `model.info`.
    let turn_boundary = Arc::new(crate::session_engine::turn_boundary::TurnBoundaryRequests::new());
    turn_boundary.register_model_info_handler(&mut handlers, model_info.clone());
    // The detached `bash()` completions (`bash.completed`/`bash.consumed`)
    // queue the wakes the idle host delivers.
    let wakes = Arc::new(crate::session_engine::wakes::SessionWakes::default());
    crate::session_engine::wakes::SessionWakes::register_host_handlers(&wakes, &mut handlers);
    // A job's terminal transition pokes the idle-session waiter and the
    // embedding's callback, exactly like a detached bash() completion.
    // The journal keeps the monotone handle counter and job states across
    // `--continue` and daemon restarts.
    let safe_session_id: String = session_id
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .collect();
    let journal_path = config
        .agent_dir
        .join("ipython-jobs")
        .join(format!("{safe_session_id}.json"));
    let ipython_jobs = Arc::new(
        crate::session_engine::ipython_jobs::IpythonJobRegistry::new(
            max_parallel_cells,
            Some(journal_path),
        ),
    );
    {
        let jobs = Arc::clone(&ipython_jobs);
        let wakes_for_jobs = Arc::downgrade(&wakes);
        let host = background_work_settled(&wakes);
        ipython_jobs.set_on_settled(Arc::new(move || {
            let notices = jobs
                .take_notices()
                .into_iter()
                .map(|notice| {
                    crate::session_engine::messages::create_async_ipython_completion_message(
                        &notice,
                        crate::session_engine::messages::now_millis(),
                    )
                })
                .collect();
            if let Some(wakes) = wakes_for_jobs.upgrade() {
                wakes.push_ipython_notices(notices);
            }
            host();
        }));
        let jobs_for_consume = Arc::downgrade(&ipython_jobs);
        let wakes_for_consume = Arc::downgrade(&wakes);
        ipython_jobs.set_on_consume(Arc::new(move |handle| {
            if let (Some(_jobs), Some(wakes)) =
                (jobs_for_consume.upgrade(), wakes_for_consume.upgrade())
            {
                wakes.withdraw_ipython_notice(handle);
            }
        }));
        let jobs = Arc::downgrade(&ipython_jobs);
        wakes.set_ipython_running_probe(Arc::new(move || {
            jobs.upgrade().is_some_and(|jobs| jobs.any_running())
        }));
    }
    // The REPL `bg` manager (list/output/join/kill detached background cells)
    // reaches the job registry through this host request.
    crate::session_engine::ipython_jobs::register_bg_handlers(&ipython_jobs, &mut handlers);
    // The session's artifact dir (TS `getSessionArtifactDir`), where the
    // kernel snapshot lives.
    let session_artifact_dir: Option<PathBuf> =
        wiring.session.lock().await.get_session_artifact_dir();
    // Kernel namespace snapshots (TS `_ipythonKernelSnapshotDir`): the
    // provisioner saves the Python namespace to the session's artifact
    // dir (a debounced flush after successful executions plus a final
    // flush on dispose) and revives it on the next boot of the same
    // session, so a resumed session continues where it left off. The
    // `hasSnapshot` probe (TS `existsSync(snapshotPathIn(dir))`) drives
    // the resume prewarm below.
    let has_snapshot = session_artifact_dir
        .as_ref()
        .is_some_and(|dir| crate::kernel::state_snapshot::snapshot_path_in(dir).exists());
    // The boot-notice mailbox (TS `deliverAs: "nextTurn"`): a boot's
    // `onRestore`/`onUnavailableSkills` fires from a background task that
    // can settle before the AgentSession exists (the resume prewarm starts
    // at build), so the rows park in a mailbox the session adopts once
    // constructed and shares afterwards.
    let boot_notice_rows = std::sync::Arc::new(std::sync::Mutex::new(Vec::<
        uh_types::session::CustomMessage,
    >::new()));
    let on_restore = {
        let boot_notice_rows = std::sync::Arc::clone(&boot_notice_rows);
        Some(std::sync::Arc::new(
            move |result: &crate::kernel::state_snapshot::RestoreResult| {
                // TS `_onIpythonStateRestored`: the notice only fires
                // for a genuine revive (the provisioner suppresses the
                // callback when no snapshot existed), and it rides the
                // next admitted turn ahead of its prompt.
                let row = crate::session_engine::state_restore_notice::notice_message(result);
                boot_notice_rows
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .push(row);
            },
        ) as crate::kernel::provisioner::RestoreCallback)
    };
    let on_unavailable_skills = {
        let boot_notice_rows = std::sync::Arc::clone(&boot_notice_rows);
        Some(std::sync::Arc::new(
            move |errors: &crate::kernel::bootstrap::UnavailablePythonSkills| {
                // TS `_onPythonSkillsUnavailable` (PR #2381): the broken
                // skills and their import errors ride the next admitted
                // turn, so the model learns before its first call
                // instead of from the placeholder's error.
                let row = crate::session_engine::skills_unavailable_notice::notice_message(errors);
                boot_notice_rows
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .push(row);
            },
        )
            as crate::kernel::provisioner::UnavailableSkillsCallback)
    };
    let provisioner = crate::session_engine::runtime_wiring::kernel_provisioner(
        session_id.clone(),
        handlers,
        python_skills,
        cwd.clone(),
        &config.agent_dir,
        session_artifact_dir,
        on_restore,
        Some(background_work_settled(&wakes)),
        on_unavailable_skills,
    );
    {
        let provisioner = Arc::downgrade(&provisioner);
        ipython_jobs.set_on_change(Arc::new(move || {
            if let Some(provisioner) = provisioner.upgrade() {
                provisioner.notify_change(crate::kernel::shared::KernelChange::IpythonJob);
            }
        }));
    }
    // Request timing (TS #2462, `sdk.ts` `requestTimingEnabled` + the
    // instrumented seams): one wiring per session owns the flag probe, the
    // JSONL log, and the prompt-build correlation state. The wrappers pass
    // straight through while the flag is off — no timestamps, no payload
    // serialization, no entries.
    let request_timing_wiring = std::sync::Arc::new(
        crate::session_engine::request_timing::RequestTimingWiring::new(
            std::sync::Arc::new(move || {
                crate::session_engine::request_timing::is_request_timing_enabled(
                    request_timing_settings,
                )
            }),
            crate::session_engine::request_timing::RequestTimingLog::new(&config.agent_dir),
        )
        // The outbound body capture rides the same flag: while request
        // timing is on, every session — the daemon workers' included,
        // this is the one build path they all share — records each
        // request's final outbound body.
        .with_payload_capture(
            crate::session_engine::request_timing::RequestPayloadCapture::new(&config.agent_dir),
        ),
    );

    // The TS prewarm (agent-session.ts `_buildRuntime`, behind
    // `createDefaultRuntimeFactory`'s `prewarmIpythonKernel: true`): the
    // session boots its kernel in the background once the tool registry
    // shows `ipython` active. The TS `hasSnapshot` arm ORs in: a resumed
    // session whose artifact dir carries a kernel snapshot prewarms even
    // when the config flag is off, so its namespace revives before the first
    // turn and the `ipython_state_restored` notice lands ahead of it.
    // Failures are swallowed there and surface on the next `ensure()`, and
    // an already-started kernel short-circuits it, so the lazy first-call
    // start stays the fallback.
    // Agent-driven dynamic compaction (billion-context style): when
    // `compaction.agentDriven` is on, the model gets `<acp>` history tags and
    // the `compress` / `acp_status` tools. The runtime is built before the tool
    // set so the bridges can carry it; the agent is installed after it is
    // built (`set_agent` below).
    let acp_enabled = compaction_settings.agent_driven.unwrap_or(false);
    let acp_runtime = if acp_enabled {
        // R5: the status readout computes the threshold from the SAME inputs
        // as the live trigger (`_meta.unharnessed.usage.compactAt`): the
        // configured reserve and the request's output budget, never the
        // default reserve and a zero output budget.
        let acp_reserve_tokens = resolved_compaction.reserve_tokens;
        let acp_output_tokens = config.model_info.as_ref().map_or(0, |full| {
            crate::session_engine::compaction::output_reserve(
                full,
                uh_types::ai::ModelThinkingLevel::from(
                    config.thinking_level.unwrap_or(ThinkingLevel::Off),
                ),
            )
        });
        Some(Arc::new(
            crate::session_engine::compact_session::acp::AcpRuntime::new(
                wiring.session.clone(),
                model.context_window,
                resolved_compaction.keep_recent_tokens,
            )
            .with_threshold(acp_reserve_tokens, acp_output_tokens),
        ))
    } else {
        None
    };
    let mut tools = config.tools.clone();
    if !tools.iter().any(|tool| tool.name() == "ipython") {
        let definition = crate::tools::ipython::create_ipython_tool_definition(
            &cwd.to_string_lossy(),
            crate::session_engine::runtime_wiring::ipython_tool_options(
                provisioner.clone(),
                Arc::clone(&ipython_jobs),
                safe_session_id.clone(),
            ),
        );
        let usage_log = Arc::new(crate::session_engine::tool_usage_log::ToolUsageLog::new(
            &config.agent_dir,
        ));
        // The tool rows carry the same request correlation as the
        // `request_start`/`request_end` pair of the turn that admitted them.
        let tool_request_seq = request_timing_wiring.seq_counter();
        let tool_model = format!("{}/{}", model_info.provider, model_info.id);
        tools.push(Arc::new(
            crate::session_engine::tool_bridge::ToolDefinitionBridge::with_log(
                definition,
                usage_log,
                session_id.clone(),
                tool_request_seq,
                tool_model,
            ),
        ));
    }
    // The agent-driven nudge / escalation state. It has to exist BEFORE the
    // agent: the request-build seam below takes the pending nudge at every
    // request, and the session adopts this very `Arc` afterwards so both sides
    // see one state.
    let nudge_state: Arc<tokio::sync::Mutex<
        crate::session_engine::compact_session::nudge::NudgeState,
    >> = Arc::new(tokio::sync::Mutex::new(
        crate::session_engine::compact_session::nudge::NudgeState::default(),
    ));
    // The ACP agent-driven tools ride their runtime bridge.
    if let Some(runtime) = acp_runtime.clone() {
        for definition in crate::tools::acp::create_acp_tool_definitions() {
            tools.push(Arc::new(
                crate::session_engine::tool_bridge::AcpToolDefinitionBridge::new(
                    definition,
                    Arc::clone(&runtime),
                ),
            ));
        }
    }
    let active_tool_names: Vec<String> = tools.iter().map(|tool| tool.name().to_string()).collect();

    let prewarm_configured = config.prewarm_ipython_kernel.unwrap_or(false);
    if (prewarm_configured || has_snapshot)
        && active_tool_names.iter().any(|name| name == "ipython")
    {
        provisioner.prewarm();
    }

    let prompt_guidelines = config.prompt_guidelines.clone();

    // The prompt for a model: its `provider/id` selector picks its
    // instructions, its image input the image-input line. The session
    // builds it again for the model it switches to.
    let prompt_for: crate::session_engine::SystemPromptFor = {
        let custom_prompt = resources.system_prompt.clone();
        let cwd = cwd.display().to_string();
        let messages_path = conversation_log.clone();
        let context_files: Vec<(String, String)> = resources
            .agents_files
            .iter()
            .map(|file| (file.path.display().to_string(), file.content.clone()))
            .collect();
        let skills = resources.skills.clone();
        let active_tool_names = active_tool_names.clone();
        Arc::new(move |model: &str, vision_capable: bool| {
            crate::prompts::system_prompt::build_system_prompt(
                &crate::prompts::system_prompt::BuildSystemPromptOptions {
                    custom_prompt: custom_prompt.clone(),
                    model: Some(model),
                    model_instructions: &model_instructions,
                    vision_capable: Some(vision_capable),
                    cwd: cwd.clone(),
                    messages_path: messages_path.clone(),
                    context_files: context_files.clone(),
                    skills: skills.clone(),
                    selected_tools: Some(
                        active_tool_names
                            .iter()
                            .map(String::as_str)
                            .collect::<Vec<_>>(),
                    ),
                    generic_mcp_servers: generic_mcp_servers.clone(),
                    prompt_guidelines: Some(prompt_guidelines.clone()),
                },
            )
        })
    };
    // Captured before `model_info` moves into the turn-boundary handler.
    let system_prompt = prompt_for(
        &format!("{}/{}", model_info.provider, model_info.id),
        model_info.input.contains(&uh_types::ai::ModelInput::Image),
    );

    // sdk.ts `createAgentSession` parity: a session manager that already
    // holds messages is a resume — the loop starts from the persisted
    // context. Fresh sessions record the creation prefix (model_change +
    // thinking_level_change + service_tier_change); resumed sessions record
    // the thinking level and service tier only when no earlier entry set
    // them.
    let (existing_messages, has_thinking_entry, has_service_tier_entry) = {
        let session = wiring.session.lock().await;
        let messages =
            crate::session_engine::compact_session::rebuilt_context_after_compaction(&session);
        let has_thinking_entry = session.has_thinking_level();
        let has_service_tier_entry = session.has_service_tier();
        (messages, has_thinking_entry, has_service_tier_entry)
    };
    let thinking_level = config.thinking_level.unwrap_or(ThinkingLevel::Off);
    {
        let mut session = wiring.session.lock().await;
        if existing_messages.is_empty() {
            session.append_model_change(&model.provider, &model.id)?;
            session.append_thinking_level_change(&format!("{thinking_level:?}").to_lowercase())?;
        } else if !has_thinking_entry {
            session.append_thinking_level_change(&format!("{thinking_level:?}").to_lowercase())?;
        }
        if existing_messages.is_empty() || !has_service_tier_entry {
            session.append_service_tier_change(Some(service_tier_preference))?;
        }
    }
    // The loop consumes agent-side messages; session entries cross through
    // the shared wire shape (same conversion the compaction rebuild uses).
    let initial_messages = if existing_messages.is_empty() {
        None
    } else {
        Some(
            existing_messages
                .into_iter()
                .filter_map(|message| {
                    let value = serde_json::to_value(&message).ok()?;
                    serde_json::from_value(value).ok()
                })
                .collect(),
        )
    };

    // The lifecycle listener below logs the same identity.
    let log_session_id = session_id.clone();

    // The LLM-boundary conversion: the session rules and the large-result
    // placeholders, plus — when agent-driven compaction is on — the `<acp>`
    // history tags, all in ONE pass fed by the session's single rebuild
    // (`SessionContext.rows`). The tag names the row's persisted ref, so
    // nothing is renumbered per request and the tag survives a restart; the
    // tag is applied after the placeholder replaced the body, so it annotates
    // the final model-visible message.
    let convert_session = Arc::clone(&wiring.session);
    let convert_to_llm_fn: uh_agent::agent_loop::ConvertToLlmFn = Arc::new(move |messages| {
        let session = Arc::clone(&convert_session);
        Box::pin(async move {
            // The non-ACP path only needs the rows when a pointer has to name
            // its ref, so the common case never takes the session lock.
            if !crate::session_engine::messages::boundary_needs_rows(&messages, acp_enabled) {
                return Ok(crate::session_engine::messages::loop_convert_to_llm_ai(
                    messages,
                ));
            }
            let context = { session.lock().await.active_context() };
            Ok(
                crate::session_engine::messages::loop_convert_to_llm_ai_with_context(
                    messages,
                    Some(&context),
                    acp_enabled,
                ),
            )
        })
    });
    let agent = Agent::new(AgentOptions {
        initial_state: AgentInitialState {
            system_prompt: Some(system_prompt.clone()),
            model: Some(model),
            thinking_level: Some(thinking_level),
            tools: Some(tools),
            messages: initial_messages,
        },
        stream_fn: Some(crate::session_engine::request_timing::instrument_stream_fn(
            std::sync::Arc::clone(&request_timing_wiring),
            stream_fn,
        )),
        // The session conversion rules apply at the loop's LLM boundary
        // (TS `convertToLlm`): bookkeeping custom rows drop, everything
        // else becomes a user turn.
        convert_to_llm: Some(
            crate::session_engine::request_timing::instrument_convert_to_llm(
                std::sync::Arc::clone(&request_timing_wiring),
                convert_to_llm_fn,
            ),
        ),
        // TS wires the instrumented `transformContext` seam over the
        // session context transform; the Rust engine wires no transform,
        // so the instrumented seam wraps a pass-through that exists
        // to mark the turn's dispatch moment. Always wired like TS — the
        // wrapper's own per-request check keeps the disabled path free of
        // timestamps and entries, and a flag flipped on mid-session still
        // gets its dispatch timestamp.
        transform_context: Some(
            crate::session_engine::request_timing::instrument_transform_context(
                std::sync::Arc::clone(&request_timing_wiring),
                // The passive agent nudge rides the outgoing request's tail:
                // the seam appends it to this request only (the loop context,
                // the session file and the refs never see it).
                crate::session_engine::compaction_arms::with_ephemeral_nudge(Arc::clone(
                    &nudge_state,
                )),
            ),
        ),
        // TS `_steeringStopPending`: both the after-turn and the
        // before-turn hooks consult the same probe (a queued steer stops
        // the run at the boundary; the pump delivers it next). The
        // after-turn hook is the session's (see `install_stop_after_turn`).
        should_stop_before_turn: config.queued_steering_probe.clone(),
        // A response the provider cut at the output limit goes on: this row
        // asks the model to (a durable row like any the loop admits).
        output_limit_message: Some(Arc::new(|| {
            crate::session_engine::session_message_to_loop(
                &uh_types::session::AgentMessage::Custom(
                    crate::session_engine::messages::create_output_limit_message(),
                ),
            )
        })),
        // TS `sdk.ts` `sessionId`: the providers key their prompt cache on
        // it (OpenAI/Codex `prompt_cache_key`, the Codex `session_id`
        // header and its per-session WebSocket reuse).
        session_id: Some(session_id),
        ..Default::default()
    });

    let agent = Arc::new(agent);
    // Install the live agent into the ACP runtime so `compress` can rebuild the
    // loop context after it appends a compaction.
    if let Some(runtime) = acp_runtime.as_ref() {
        runtime.set_agent(Arc::clone(&agent));
    }
    let mut session = AgentSession::from_session_arc(
        agent.clone(),
        wiring.session.clone(),
        resources.prompts.clone(),
    )
    .await?;
    session.set_live_model(config.model_info.clone());
    // The usage report's TTFT/tok-s averages read the same store the
    // instrumented stream seam (wired above) feeds at each summary.
    session.set_timing_stats(request_timing_wiring.stats_handle());
    // Agent-driven adoption nudge (billion-context style): the turn boundary
    // reads this runtime to inject the gentle / emergency nudge.
    session.set_acp_runtime(acp_runtime.clone());
    // The one nudge / escalation state the request seam already holds, and the
    // policy the boundaries read (`compaction.agentDriven` / `forceTurn`).
    session.adopt_nudge_state(Arc::clone(&nudge_state));
    session.set_forcing_policy(crate::session_engine::compact_session::nudge::ForcingPolicy {
        agent_driven: acp_enabled,
        force_turn: compaction_settings.force_turn.unwrap_or(true),
    });
    // The escalation's seam: the loop's natural end asks whether a forced turn
    // is due (a no-op unless agent-driven compaction is on).
    session.install_continuation_hook();
    session.install_stop_after_turn(config.queued_steering_probe.take());
    // Every compaction path reads the session's resolved compaction
    // settings (TS `getCompactionSettings`).
    session.set_compaction_settings(resolved_compaction);
    session.set_cost_cap(cost_cap);
    // TS #2411: the session's summarizer passes (compaction summaries;
    // branch summaries route through the same context at the daemon seam)
    // resolve their model through the `auxiliaryModel` setting with the
    // session model as fallback, so their one-off prompts stay off the
    // session's prompt-cache prefix.
    session.set_auxiliary_model_context(
        crate::session_engine::auxiliary_model::AuxiliaryModelContext {
            cwd,
            agent_dir: config.agent_dir.clone(),
        },
    );
    // The kernel-state probe behind the post-compaction `ipython_state`
    // notice (TS `AgentSession._ipythonKernelProvisioner`): the engine's
    // provisioner is the session's kernel whether it added the `ipython`
    // tool itself or the caller supplied one backed by this provisioner.
    // A provisioner whose kernel never started reports no running kernel,
    // so the notice stays dormant until a kernel exists. The probe holds a
    // WEAK reference: the engine owns the provisioner (the session is part
    // of the graph the kernel's host handlers reach, so a strong edge here
    // would loop the graph and pin a dropped session's kernel).
    let kernel_state_probe: std::sync::Arc<
        dyn crate::session_engine::ipython_state::CompactionKernelProbe,
    > = std::sync::Arc::new(crate::session_engine::ipython_state::EngineOwnedProbe::new(
        std::sync::Arc::downgrade(&provisioner),
    ));
    session.set_kernel_state_probe(Some(kernel_state_probe));
    // The skill inventory `/skill:<name>` submissions expand against (TS
    // reads the resource loader at expansion time; the session snapshots
    // the engine's loaded list). None while `enableSkillCommands` is off:
    // the text then reaches the model as typed.
    session.set_skills(if skill_commands {
        resources.skills.clone()
    } else {
        Vec::new()
    });
    // The embedding's image-model routing seam (the headless surfaces
    // install theirs; the daemon worker's turn dispatch owns routing).
    session.set_image_model_router(config.image_model_router.clone());
    session.set_system_prompt_for(Some(prompt_for));
    // The turn lifecycle in the shared JSONL log: one line at each run
    // boundary, with the identity the rest of the trace correlates on.
    // The listener only reads the event, so it never changes the run.
    {
        let session_id = log_session_id;
        let model = format!("{}/{}", model_info.provider, model_info.id);
        let tools = config.tools.len();
        agent
            .subscribe(move |event, _signal| {
                let session_id = session_id.clone();
                let model = model.clone();
                Box::pin(async move {
                    match event {
                        uh_agent::types::AgentEvent::AgentStart => {
                            tracing::info!(
                                event = "turn_start",
                                session_id = %session_id,
                                request_seq = 0u64,
                                model = %model,
                                count = tools,
                            );
                        }
                        uh_agent::types::AgentEvent::AgentEnd { messages } => {
                            // The run's last assistant row carries the
                            // turn's usage and stop reason; a run that
                            // produced none logs the empty shape.
                            let last = messages.iter().rev().find_map(|message| match message {
                                uh_agent::types::AgentMessage::Standard(
                                    uh_agent::types::Message::Assistant(assistant),
                                ) => Some(assistant),
                                _ => None,
                            });
                            let (stop_reason, usage) = match last {
                                Some(assistant) => (
                                    format!("{:?}", assistant.stop_reason),
                                    assistant.usage.clone(),
                                ),
                                None => (String::from("none"), uh_agent::types::Usage::zero()),
                            };
                            tracing::info!(
                                event = "turn_end",
                                session_id = %session_id,
                                model = %model,
                                stop_reason = %stop_reason,
                                input = usage.input,
                                output = usage.output,
                                cache_read = usage.cache_read,
                                outcome = if stop_reason == "Error" { "error" } else { "ok" },
                            );
                        }
                        _ => {}
                    }
                    Ok(())
                })
            })
            .await;
    }

    // The armed image route never outlives the run that armed it (TS
    // `_clearModelOverrideWhenIdle`: the override drops once the turn is
    // idle, so a picker switch between turns is live immediately — the
    // settle's still-routed guard leaves the switched slot). The settle
    // here is idempotent: an un-armed episode's swap restores the slot
    // it already holds, and the next admission's own settle re-reads
    // fresh state either way.
    if let Some(router) = config.image_model_router.clone() {
        // A weak agent reference: the listener lives ON the agent, so a
        // strong edge would cycle and pin a dropped session's agent.
        let agent_at_end = std::sync::Arc::downgrade(&agent);
        agent
            .subscribe(move |event, _signal| {
                let router = router.clone();
                let agent_at_end = agent_at_end.clone();
                Box::pin(async move {
                    if matches!(event, uh_agent::types::AgentEvent::AgentEnd { .. }) {
                        (router.swap_target)(None);
                        // The agent's per-run override clears with the
                        // route (TS `_clearModelOverrideWhenIdle` drops
                        // it once the turn is idle): a leftover override
                        // would leak into a later `continue_run`'s loop
                        // config — the retry would snapshot the image
                        // model while the stream serves the session one.
                        if let Some(agent) = agent_at_end.upgrade() {
                            agent.set_model_override(None);
                        }
                    }
                    Ok(())
                })
            })
            .await;
    }
    // The boot-notice mailbox becomes the session's next-turn queue:
    // rows parked by a boot that settled mid-build merge in, and later
    // boots (a lazy first-call start) push straight into the live
    // session's queue.
    session.adopt_next_turn_rows(boot_notice_rows);
    // A durable ledger survives the process that wrote it. Show it before
    // the first turn of a reopened session, so the model doesn't discover
    // the notes a turn late. This goes straight into the session's queue:
    // the kernel-state notice fires only when a snapshot was revived, and
    // a ledger can be restored without one.
    if let Some(ledger) = wiring.session.lock().await.active_ledger_state() {
        if let Some(row) = crate::ledger::restored_notice(&ledger) {
            session.queue_next_turn_row(row);
        }
    }

    // Bind the model facts `model.info` reports.
    turn_boundary.bind(model_info);

    let todo_driver = wiring.runtime.todo_driver().clone();
    let ledger_driver = wiring.runtime.ledger_driver().clone();
    Ok(SessionEngine {
        session,
        skills: resources.skills,
        skill_commands,
        skill_diagnostics: resources.skill_diagnostics,
        prompt_templates: resources.prompts,
        agents_files: resources.agents_files,
        system_prompt,
        todo_driver,
        ledger_driver,
        mcp_manager,
        provisioner,
        wakes,
        ipython_jobs,
    })
}

/// The kernel's last background `bash()` settling (or the kernel tearing
/// down while one runs) wakes a host waiting on the session's wakes, then
/// runs the embedding's own callback.
fn background_work_settled(
    wakes: &Arc<crate::session_engine::wakes::SessionWakes>,
) -> crate::kernel::shared::BackgroundWorkSettledCallback {
    let wakes = Arc::clone(wakes);
    Arc::new(move || {
        wakes.poke();
    })
}
