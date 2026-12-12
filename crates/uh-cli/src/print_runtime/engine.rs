//! The headless engine assembly: model resolution, session persistence, the
//! session-manager/lease resolution, and the engine facade the print and ACP
//! modes share. The faux-script seam (`UNHARNESSED_FAUX_SCRIPT`) drives the
//! same assembly without the network (verification harness only).

use uh_agent::stream::{LlmContext, StreamFn, StreamRequestOptions};
use uh_agent::types::Model as AgentModel;
use uh_core::session::discovery::{
    find_most_recent_session_for_cwd, resolve_session_path, ResolvedSession, SessionSelectorError,
};
use uh_core::session_engine::provider_adapter::{map_thinking_level, stream_once, ProviderTarget};
use uh_types::ai::Model;

use crate::mode::RunOptions;

use std::sync::PoisonError;
/// Assemble the in-process session engine for a headless run: model
/// resolution, session persistence, and the engine facade. The faux-script
/// seam (`UNHARNESSED_FAUX_SCRIPT`) drives the same assembly without the
/// network; verification harness only, never set by the product.
///
/// The switchable provider target the session's stream reads per call
/// (shared with the ACP mode, whose picker model switches swap it live).
pub type ProviderTargetSlot = std::sync::Arc<std::sync::RwLock<Option<ProviderTarget>>>;

/// The assembled headless engine plus the model and request auth it runs
/// on, so host transports can drive session-command executors
/// (compact) with the session's own model.
pub(crate) struct HeadlessEngine {
    pub(crate) engine: uh_core::session_engine::engine::SessionEngine,
    pub(crate) model: Model,
    pub(crate) api_key: Option<String>,
    /// The live provider target: the stream reads it per call, and the
    /// ACP mode's picker switches swap it (TS `setModel`'s stream
    /// re-registration; `set_model` swaps it without rebuilding the
    /// session).
    pub(crate) provider_target: ProviderTargetSlot,
}

/// The same assembly, returning the opened session's runtime lease
/// alongside: the one-shot print modes hold it for the process lifetime,
/// while ACP hands it to the connection, which releases it on
/// `session/close` and re-acquires it for a replacement session.
pub(super) async fn build_headless_engine_parts_with_lease(
    options: &RunOptions,
) -> Result<(HeadlessEngine, Option<uh_daemon::lease::SessionLease>), String> {
    let (session_manager, lease) = select_session_manager_with_lease(options).await?;
    if let Ok(script) = std::env::var("UNHARNESSED_FAUX_SCRIPT") {
        let engine =
            crate::print_faux::build_faux_engine_with(options, &script, session_manager).await?;
        return Ok((engine, lease));
    }
    let engine = build_headless_engine_with(options, session_manager).await?;
    Ok((engine, lease))
}

/// The session-manager selection every engine build shares
/// (`--no-session` keeps the engine in-memory; anything else resolves
/// through the flag order), returning the opened session's runtime
/// lease.
async fn select_session_manager_with_lease(
    options: &RunOptions,
) -> Result<
    (
        Option<uh_core::session::manager::SessionManager>,
        Option<uh_daemon::lease::SessionLease>,
    ),
    String,
> {
    if options.session.no_session {
        return Ok((None, None));
    }
    let (manager, lease) = build_session_manager_with_lease(options).await?;
    Ok((Some(manager), lease))
}

/// The real-provider engine assembly over one session-manager selection
/// (the print/json path and the RPC mode's replacement builds).
async fn build_headless_engine_with(
    options: &RunOptions,
    session_manager: Option<uh_core::session::manager::SessionManager>,
) -> Result<HeadlessEngine, String> {
    let config = &options.config;

    // Model registry: composed catalog + models.toml with real auth. Auth
    // resolution may refresh an expired subscription token (a thread join
    // plus the cross-process refresh lock), so keep the whole blocking
    // resolution off the async worker assembling the session.
    let agent_dir = config.agent_dir.clone();
    let cwd = config.cwd.clone();
    let provider_flag = config.provider.clone();
    let model_flag = config.model.clone();
    let (model, resolved) = tokio::task::spawn_blocking(move || {
        let auth = uh_core::auth::AuthStorage::create(&agent_dir);
        let mut registry =
            uh_core::models::ModelRegistry::create(auth, agent_dir.join("models.toml"));
        let settings = uh_core::settings::SettingsManager::create(&cwd, &agent_dir);
        let model = select_model(
            &mut registry,
            provider_flag.as_deref(),
            model_flag.as_deref(),
            &settings,
        )?;
        // Resolve request auth once (single-shot mode): the merged headers
        // ship on the request (the TS `getApiKeyAndHeaders` single-owner
        // path; TS #2497 removed the provider-side team-header fallback, so
        // the stored team / `PRIME_TEAM_ID` reach the wire through headers).
        let resolved = registry.get_api_key_and_headers(&model, model.headers.as_ref());
        // Prebuild the image-route catalog memo so the first `decide()` call
        // hits the cache instead of doing catalog/auth resolution on the
        // caller's thread.
        crate::print_image_route::prebuild_image_route_catalog(&agent_dir);
        Ok::<_, String>((model, resolved))
    })
    .await
    .map_err(|error| format!("model resolution task failed: {error}"))??;
    let settings = uh_core::settings::SettingsManager::create(&config.cwd, &config.agent_dir);

    // The stream reads the provider target per call (the switchable seam
    // the ACP pickers swap on a model switch; image-model routing swaps it
    // per dispatched batch).
    // The settings' service tier rides the target unclamped (the
    // completions params forward it only for the openai provider); the
    // default tier sends nothing.
    let service_tier = Some(settings.get_default_service_tier())
        .filter(|tier| *tier != uh_types::ai::ServiceTier::Default);
    let provider_target: ProviderTargetSlot =
        std::sync::Arc::new(std::sync::RwLock::new(Some(ProviderTarget {
            api_key: resolved.api_key.clone(),
            model: model.clone(),
            service_tier,
            headers: resolved.headers.clone(),
        })));
    // The armed image route's target, shared with the stream seam: while
    // an episode is armed the stream serves THIS target (TS keeps the
    // routed override over the whole turn, picker switches included), so
    // a concurrent `set_model` picker write to the slot below cannot
    // redirect an in-flight routed turn's continuation requests. The
    // settle clears the slot, and the switch lands there (the settle's
    // still-routed guard leaves it).
    let armed_target: std::sync::Arc<std::sync::Mutex<Option<ProviderTarget>>> =
        std::sync::Arc::new(std::sync::Mutex::new(None));
    let stream_fn = route_authoritative_stream_fn(
        std::sync::Arc::clone(&provider_target),
        std::sync::Arc::clone(&armed_target),
    );
    // TS settings.imageModel routing (the headless surfaces' host seam):
    // image-attaching batches on a session model without image input
    // route to the configured image model or fail the turn with the
    // actionable refusal naming the setting.
    // The routing decision reads the resolved session model live (a
    // mid-run switch rewrites the serving slot) and receives the LIVE
    // thinking level per batch (the engine passes its agent state's level,
    // so a mid-run `/effort` or model switch never routes at a stale level).
    let image_model_router = crate::print_image_route::headless_image_model_router(
        &provider_target,
        std::sync::Arc::clone(&armed_target),
        config.cwd.clone(),
        config.agent_dir.clone(),
        model.clone(),
    );
    let agent_model: AgentModel = uh_agent::types::Model::from(model.clone());

    // TS `createAgentSessionServices` builds every CLI session — print
    // included — on a manager whose `getUserServers` closure re-reads
    // settings on every resolution (construction and each later
    // `refresh()`). The session's `mcp.config` host handler keeps
    // serving the registration-time integrations (the uh-core handler
    // design, shared with the daemon worker). Auth construction blocks;
    // run it off the async runtime like the engine's own gating does.
    let mcp_manager = {
        let cwd = config.cwd.clone();
        let agent_dir = config.agent_dir.clone();
        let manager = tokio::task::spawn_blocking(move || {
            uh_core::mcp::McpManager::from_settings(&cwd, &agent_dir)
        })
        .await
        .map_err(|error| format!("MCP manager construction failed: {error}"))?;
        std::sync::Arc::new(std::sync::Mutex::new(manager))
    };
    let engine = uh_core::session_engine::engine::create_session(
        uh_core::session_engine::engine::SessionEngineConfig {
            cwd: config.cwd.clone(),
            agent_dir: config.agent_dir.clone(),
            mcp_manager: Some(mcp_manager),
            model: Some(agent_model),
            thinking_level: Some(resolve_thinking_level(config, &model)),
            stream_fn: Some(stream_fn),
            // No model-facing built-ins: the engine adds the kernel-backed
            // `ipython` tool itself (the TS product exposes only the REPL tool).
            tools: Vec::new(),
            custom_system_prompt: config.system_prompt.clone(),
            prompt_guidelines: config.append_system_prompt.clone(),
            session_manager,
            additional_skill_paths: config
                .skills
                .iter()
                .map(|path| path.display().to_string())
                .collect(),
            additional_prompt_paths: config
                .prompt_templates
                .iter()
                .map(|path| path.display().to_string())
                .collect(),
            extra_builtin_skill_overrides: vec![],
            model_info: Some(model.clone()),
            // TS print/headless sessions build through the same
            // `createDefaultRuntimeFactory` runtime (prewarmIpythonKernel:
            // true), so the kernel boots in the background at creation;
            // the engine's depth-0 gate matches the TS session's.
            prewarm_ipython_kernel: Some(true),
            queued_steering_probe: None,
            image_model_router: Some(image_model_router),
        },
    )
    .await
    .map_err(|error| format!("{error:#}"))?;
    Ok(HeadlessEngine {
        engine,
        model,
        api_key: resolved.api_key,
        provider_target,
    })
}

/// The headless stream seam over the shared provider-target slot with the
/// armed image route kept AUTHORITATIVE while an episode is armed (TS
/// keeps the routed override over the whole turn, mid-turn picker switches
/// included): a `set_model` picker write to the slot lands only when the
/// settle clears the armed target, exactly when TS's next dispatch would
/// re-evaluate against the new selection.
fn route_authoritative_stream_fn(
    provider_target: ProviderTargetSlot,
    armed_target: std::sync::Arc<std::sync::Mutex<Option<ProviderTarget>>>,
) -> StreamFn {
    std::sync::Arc::new(
        move |_requested: AgentModel, context: LlmContext, options: StreamRequestOptions| {
            let armed = armed_target
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clone();
            let target = armed
                .or_else(|| {
                    provider_target
                        .read()
                        .unwrap_or_else(PoisonError::into_inner)
                        .clone()
                })
                .expect("provider target set before the first stream");
            let ProviderTarget {
                api_key,
                model,
                service_tier,
                headers,
            } = target;
            Box::pin(async move {
                stream_once(&model, api_key, service_tier, headers, context, options)
            })
        },
    )
}

/// The engine alone (callers that do not drive session commands): the
/// assembly, with the opened session's runtime lease forgotten (the one-shot
/// print modes hold it for the process lifetime).
pub(super) async fn build_headless_engine(options: &RunOptions) -> Result<HeadlessEngine, String> {
    let (engine, lease) = build_headless_engine_parts_with_lease(options).await?;
    std::mem::forget(lease);
    Ok(engine)
}

fn select_model(
    registry: &mut uh_core::models::ModelRegistry,
    provider: Option<&str>,
    model: Option<&str>,
    settings: &uh_core::settings::SettingsManager,
) -> Result<Model, String> {
    let available: Vec<Model> = registry.get_available().into_iter().cloned().collect();
    let Some(model_name) = model else {
        // No model selection (TS `findInitialModel`): the saved default
        // (the last picker choice) while its provider has credentials,
        // then the registry's featured default, then the first model with
        // credentials.
        let saved = settings
            .get_default_provider()
            .zip(settings.get_default_model())
            .and_then(|(provider, id)| {
                available
                    .iter()
                    .find(|model| model.provider == provider && model.id == id)
            });
        if let Some(saved) = saved {
            return Ok(saved.clone());
        }
        if let Some(default) = uh_core::models::find_preferred_default_model(&available) {
            return Ok(default.clone());
        }
        if let Some(first) = available.first() {
            return Ok(first.clone());
        }
        let all: Vec<Model> = registry.get_all().to_vec();
        return all.first().cloned().ok_or_else(|| {
            "No models available. Check your installation or add models to models.toml.".to_string()
        });
    };
    let resolved = uh_core::models::resolve_cli_model(provider, model_name, &available);
    if let Some(error) = resolved.error {
        return Err(error);
    }
    resolved
        .model
        .ok_or_else(|| "No matching model found.".to_string())
}

/// Resolve the session thinking level with the sdk.ts `createAgentSession`
/// order: the CLI flag, then the settings default, then "medium" — always
/// clamped to what the model supports.
pub(crate) fn resolve_thinking_level(
    config: &crate::mode::RuntimeConfig,
    model: &Model,
) -> uh_agent::types::ThinkingLevel {
    use uh_types::ai::ModelThinkingLevel;
    let settings = uh_core::settings::SettingsManager::create(&config.cwd, &config.agent_dir);
    let requested = config
        .thinking
        .or_else(|| {
            settings
                .get_default_thinking_level()
                .map(uh_core::settings::ThinkingLevelSetting::model_level)
        })
        // TS `DEFAULT_THINKING_LEVEL`.
        .unwrap_or(ModelThinkingLevel::Medium);
    let clamped = uh_ai::models::clamp_thinking_level(model, requested);
    map_thinking_level(clamped)
}

/// The headless session-manager resolution, mirroring the flag order of
/// TS `createSessionManager` (noSession -> fork -> resume -> continue ->
/// create). `--no-session` never reaches here: the caller passes `None` to
/// the engine, which builds the in-memory manager itself. The opened
/// session's runtime lease returns alongside (a long-lived ACP connection
/// holds it for the admitted session; the one-shot modes hold it for the
/// process lifetime).
async fn build_session_manager_with_lease(
    options: &RunOptions,
) -> Result<
    (
        uh_core::session::manager::SessionManager,
        Option<uh_daemon::lease::SessionLease>,
    ),
    String,
> {
    use uh_core::session::manager::SessionManager;
    let cwd = options.config.cwd.clone();
    let session_dir = options
        .session
        .session_dir
        .clone()
        .unwrap_or_else(|| options.config.agent_dir.join("sessions"));
    // TS `createSessionManager`'s fork arm: every resolution shape forks —
    // a GLOBAL session is exactly what --fork is for (a different
    // project's session copied into this cwd) — with no daemon-active
    // guard: the copy writes a fresh file, never the hosted source.
    if let Some(selector) = &options.session.fork {
        // A leading `~` expands against the home dir (the resume
        // selector's convention; the interactive fork arm matches).
        let expanded = crate::config::expand_tilde_path(selector);
        let selector = expanded.to_string_lossy();
        let resolved = resolve_session_path(&selector, &cwd, &session_dir)
            .map_err(|error| render_selector_error(&error))?;
        let source = match resolved {
            ResolvedSession::Path(path)
            | ResolvedSession::Local(path)
            | ResolvedSession::Global { path, .. } => path,
        };
        let manager = SessionManager::fork_from(&source, &cwd, &session_dir)?;
        // The materialized fork leases its own file before the engine
        // writes it (the fresh-session rule): another process resuming
        // the new file can never become a second writer while this
        // engine appends — the source was only read, never leased.
        return Ok(lease_fresh_manager(manager).await);
    }
    // main.ts `explicitCwdOverride`: with --cwd, the flag's directory wins
    // over the stored session cwd on resume.
    let explicit_cwd_override = options.session.cwd_from_flag.then_some(cwd.as_path());
    if let Some(selector) = &options.session.resume {
        let resolved = resolve_session_path(selector, &cwd, &session_dir)
            .map_err(|error| render_selector_error(&error))?;
        return match resolved {
            ResolvedSession::Path(path) | ResolvedSession::Local(path) => {
                let lease = session_open_guard(&path).await?;
                // A failed open's early return drops the lease (released),
                // never leaving an orphaned hold behind.
                let manager =
                    open_session_file(&path, &session_dir, &cwd, explicit_cwd_override).await?;
                Ok((manager, Some(lease)))
            }
            ResolvedSession::Global {
                path: _,
                cwd: session_cwd,
            } => {
                // Print mode has no fork prompt; mirror the TS non-TTY path.
                Err(format!(
                    "session {selector} belongs to a different project ({}). Pass --fork {selector} to use it here, or run from that project's directory.",
                    session_cwd.display()
                ))
            }
        };
    }
    if options.session.continue_recent {
        let most_recent = find_most_recent_session_for_cwd(&session_dir, &cwd);
        return match most_recent {
            Some(path) => {
                let lease = session_open_guard(&path).await?;
                let manager =
                    open_session_file(&path, &session_dir, &cwd, explicit_cwd_override).await?;
                Ok((manager, Some(lease)))
            }
            None => Ok(fresh_session_with_lease(&cwd, &session_dir).await),
        };
    }
    Ok(fresh_session_with_lease(&cwd, &session_dir).await)
}

/// Build a FRESH persisted manager and lease its eagerly selected file
/// before the engine can write it (the replacement `New` path's rule —
/// TS leases the freshly created session too, `acquireReplacementLease`):
/// another process can never claim the first lease while this one writes.
async fn fresh_session_with_lease(
    cwd: &std::path::Path,
    session_dir: &std::path::Path,
) -> (
    uh_core::session::manager::SessionManager,
    Option<uh_daemon::lease::SessionLease>,
) {
    let manager = uh_core::session::manager::SessionManager::persisted(cwd, session_dir);
    lease_fresh_manager(manager).await
}

/// Lease a freshly materialized session file before the engine can write
/// it (the fresh `create`/`continue` paths and the `--fork` copy): the
/// UNGATED runtime acquire the resume path and the daemon's replacement
/// `New` arm share — `acquire_session_lease` answers `Ok(None)` whenever
/// the env gate is unset, so it would leave production fresh sessions
/// unleased. A fresh file's lease cannot be contended (its uuid is new);
/// an acquire failure here is environmental (the lease directory), so
/// the session proceeds with a warning instead of failing startup.
async fn lease_fresh_manager(
    manager: uh_core::session::manager::SessionManager,
) -> (
    uh_core::session::manager::SessionManager,
    Option<uh_daemon::lease::SessionLease>,
) {
    let lease = match manager.get_session_file() {
        Some(path) => {
            let path = path.to_path_buf();
            let agent_dir = crate::config::get_agent_dir();
            // The acquire sweeps the lease table, takes the guard and may
            // wait out a slow holder (file I/O and sleeps): keep it off the
            // async worker, like the ACP admission path.
            match tokio::task::spawn_blocking(move || {
                uh_daemon::lease::acquire_runtime_session_lease(&path, &agent_dir)
            })
            .await
            {
                Ok(Ok(lease)) => Some(lease),
                Ok(Err(error)) => {
                    crate::stderr_line(&format!(
                        "unharnessed: could not lease the fresh session file: {error:#}"
                    ));
                    None
                }
                Err(error) => {
                    crate::stderr_line(&format!(
                        "unharnessed: could not lease the fresh session file: {error}"
                    ));
                    None
                }
            }
        }
        None => None,
    };
    (manager, lease)
}

/// Open a session file with the TS `SessionManager.open` cwd semantics: an
/// explicit `--cwd` override wins, else the header's cwd, falling back to the
/// process cwd for unreadable or new files. Resumed sessions keep the
/// missing-cwd guard from main.ts.
/// Guard an in-process open of a persisted session file: acquire the
/// runtime lease. Returns the HELD lease — the caller owns its lifetime
/// (the one-shot print paths forget it for the process lifetime; a
/// long-lived ACP connection holds it per session and releases it on
/// `session/close`).
async fn session_open_guard(
    session_path: &std::path::Path,
) -> Result<uh_daemon::lease::SessionLease, String> {
    // The session store is shared between processes (and with the
    // TypeScript product): the runtime lease table is the one ownership
    // record the shared agent dir offers, so a live holder refuses the
    // in-process open - a print-mode run over a held file would be a
    // second writer on it.
    let agent_dir = crate::config::get_agent_dir();
    // Acquire, not observe: a probe leaves a window where a daemon worker
    // (or another CLI) acquires the file's runtime lease after the check
    // and before this in-process open - two writers on one file. The
    // acquire is atomic against the shared lease table: a live foreign
    // holder answers with the session-hold refusal, and the returned
    // lease is the caller's to hold (the one-shot print run IS the
    // writer and forgets it for the process lifetime, whose dead pid
    // the liveness probes treat as released; ACP instead releases it on
    // `session/close`).
    // The acquire sweeps the lease table, takes the guard and may wait out
    // a slow holder (seconds of file I/O and sleeps): keep it off the
    // async worker, like the ACP admission path.
    let path = session_path.to_path_buf();
    let acquired = tokio::task::spawn_blocking(move || {
        uh_daemon::lease::acquire_runtime_session_lease(&path, &agent_dir)
    })
    .await
    .map_err(|error| format!("session lease task failed: {error}"))?;
    match acquired {
        Ok(lease) => Ok(lease),
        Err(error) => {
            let Some(active) = error.downcast_ref::<uh_daemon::lease::SessionAlreadyActiveError>()
            else {
                // The lease table itself failed (io, permissions): never
                // silently proceed over an undeterminable ownership record.
                return Err(format!(
                    "could not verify the session file is not held: {error:#}"
                ));
            };
            Err(uh_daemon::hold_refusal::refusal_message(
                &uh_daemon::hold_refusal::HoldIdentity {
                    pid: active.holder_pid,
                    active_session_id: active.active_session_id.clone(),
                },
                Some(session_path),
            ))
        }
    }
}

async fn open_session_file(
    path: &std::path::Path,
    session_dir: &std::path::Path,
    fallback_cwd: &std::path::Path,
    explicit_cwd_override: Option<&std::path::Path>,
) -> Result<uh_core::session::manager::SessionManager, String> {
    let session_cwd = explicit_cwd_override.map_or_else(
        || {
            let header = uh_core::session::manager::read_session_header(path);
            header.filter(|header| !header.cwd.is_empty()).map_or_else(
                || fallback_cwd.to_path_buf(),
                |header| std::path::PathBuf::from(&header.cwd),
            )
        },
        std::path::Path::to_path_buf,
    );
    let manager =
        uh_core::session::manager::SessionManager::open_windowed(&session_cwd, session_dir, path)
            .await
            .map_err(|error| format!("{error:#}"))?;
    // main.ts getMissingSessionCwdIssue: a session stored against a deleted
    // directory must not silently continue somewhere else.
    if !manager.get_cwd().exists() {
        let session_file = manager
            .get_session_file()
            .map_or_default(|path| format!("\nSession file: {}", path.display()));
        return Err(format!(
            "Stored session working directory does not exist: {}{session_file}\nCurrent working directory: {}",
            manager.get_cwd().display(),
            fallback_cwd.display()
        ));
    }
    Ok(manager)
}

/// Render a selector failure with the main.ts formatting: the error message
/// plus the browse hint.
pub(crate) fn render_selector_error(error: &SessionSelectorError) -> String {
    format!(
        "{}.{}\nOpen unharnessed and press left-arrow to browse sessions.",
        error.message(),
        error.suggestion().unwrap_or_default()
    )
}
