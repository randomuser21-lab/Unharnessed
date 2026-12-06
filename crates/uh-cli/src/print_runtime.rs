//! The headless print runtime: single-shot prompt -> answer over the uh-core
//! session engine with a real uh-ai provider. Port of the text-mode half of
//! modes/print-mode.ts wired onto `create_session` (the Rust engine facade).

use crate::headless_autonomous::autonomous_runtime_config;
use crate::mode::{AppMode, RunOptions};

// The engine assembly (model resolution, session persistence, the engine
// facade and its session-manager/lease resolution) moved to the child
// module; the mode drivers reach it through the `use` below, and the
// crate's other modules keep the `pub`/`pub(crate)` re-exports at this
// path (`print_runtime::HeadlessEngine` and friends).
mod engine;

// The prompt loop (the turn-boundary crossings, the json/text emission and
// the exit contract) moved to the child module; the print-mode driver
// reaches it through the `use` below.
mod prompts;

use engine::{build_headless_engine, build_headless_engine_parts_with_lease};
use prompts::run_prompts_and_emit;

pub use engine::ProviderTargetSlot;
pub(crate) use engine::{resolve_thinking_level, HeadlessEngine};

/// The runtime: implements the print (text) mode against the merged session
/// engine. Modes not wired here still report their typed missing subsystem.
pub struct PrintRuntime;

/// The mode dispatch, without the run bookends. It never fails: a runtime
/// failure prints itself and exits non-zero.
fn run_inner(options: &RunOptions) -> i32 {
    // `model list` takes the full runtime path in every mode and exits
    // (TS main: listModels runs after session assembly, before any mode
    // transport, and exits 0).
    if options.list_models.is_some() {
        return match crate::list_models::run(options) {
            Ok(code) => code,
            Err(message) => {
                eprintln!("Error: {message}");
                1
            }
        };
    }
    match options.app_mode {
        // Runtime failures print themselves and exit non-zero.
        AppMode::Print | AppMode::Json => match run_print_mode(options) {
            Ok(code) => code,
            Err(message) => {
                eprintln!("Error: {message}");
                1
            }
        },
        // A terminal launch without `-p`/`--mode`: the terminal UI,
        // over an agent process of its own.
        AppMode::Interactive => run_interactive(options),
        // ACP mode: a thin JSON-RPC stdio transport over the same
        // in-process session engine the print mode uses.
        AppMode::Acp => match run_acp_mode(options) {
            Ok(code) => code,
            Err(error) => {
                eprintln!("Error: {error:#}");
                1
            }
        },
    }
}

impl PrintRuntime {
    /// Execute the requested mode, returning the process exit code.
    #[must_use]
    pub fn run(&self, options: &RunOptions) -> i32 {
        crate::timed::timed_run_sync(&format!("{:?}", options.app_mode), || run_inner(options))
    }
}

/// The terminal UI (crates/uh-tui): it starts this binary again as its
/// agent (`--mode acp`, with the launch's own options) and is its ACP
/// client, as the terminal UI is.
fn run_interactive(options: &RunOptions) -> i32 {
    let program = match std::env::current_exe() {
        Ok(program) => program,
        Err(error) => {
            eprintln!("Error: cannot find this program to start the agent: {error}");
            return 1;
        }
    };
    let session = &options.session;
    // The argv copies are built here, not at startup: only this mode
    // starts an agent, so `-p`/`--json`/ACP never clone the command line.
    let (agent_args, fresh, saved) = options.agent.launch.expand();
    uh_tui::live::run(uh_tui::live::Start {
        launch: uh_tui::agent::Launch {
            program,
            args: agent_args,
            dir: options.agent.dir.clone(),
        },
        fresh,
        saved,
        cwd: options.config.cwd.display().to_string(),
        resumes: session.continue_recent || session.resume.is_some() || session.fork.is_some(),
        // `--resume` alone: the folder's saved conversations, to choose from.
        choose: session.resume_bare,
        first: options.initial_message.clone(),
        then: options.messages.clone(),
        images: options
            .initial_images
            .iter()
            .map(|image| uh_tui::live::Image {
                mime: image.mime_type.clone(),
                data: image.data.clone(),
            })
            .collect(),
        open: open_page,
    })
}

/// Opens `url` for the terminal UI: with the command `BROWSER` names (its
/// words, then the address), as command-line tools do; else in the
/// platform's browser. Nothing is said when it cannot: the address is on
/// the screen.
fn open_page(url: &str) {
    let named = std::env::var("BROWSER").unwrap_or_default();
    let mut words = named.split_whitespace();
    let Some(program) = words.next() else {
        return uh_core::platform::browser::open_in_browser(url);
    };
    let _ = std::process::Command::new(program)
        .args(words)
        .arg(url)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn();
}

/// The ACP headless mode: build the in-process session engine the same way
/// the print mode does, then serve the ACP JSON-RPC surface over stdio until
/// the client disconnects.
fn run_acp_mode(options: &RunOptions) -> Result<i32, String> {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|error| error.to_string())?;
    let code = rt.block_on(acp_mode_main(options));
    // After SIGTERM the stdin reader is still blocked in its read, which
    // nothing can cancel: the runtime gives the other blocking work a
    // moment, not that read forever.
    rt.shutdown_timeout(std::time::Duration::from_secs(1));
    code
}

async fn acp_mode_main(options: &RunOptions) -> Result<i32, String> {
    let config = &options.config;
    // Unlike the one-shot print modes, ACP keeps the lease: it belongs to
    // the admitted session, which `session/close` ends before this process
    // exits (a client may admit a replacement on the same connection).
    let (engine, session_lease) = build_headless_engine_parts_with_lease(options).await?;
    let exit_code = uh_daemon::acp::run_acp_mode(uh_daemon::acp::AcpOptions {
        engine: std::sync::Arc::new(engine.engine),
        session_lease,
        actual_cwd: config.cwd.clone(),
        product_version: crate::config::version().to_string(),
        model: Some(engine.model),
        api_key: engine.api_key,
        agent_dir: config.agent_dir.clone(),
        provider_target: engine.provider_target,
        provider_auth: std::sync::Arc::new(crate::provider_login::ProviderAuth::new(
            config.cwd.clone(),
            config.agent_dir.clone(),
        )),
        autonomous_config: options
            .config
            .autonomous
            .as_ref()
            .map(autonomous_runtime_config),
    })
    .await
    .map_err(|error| format!("{error:#}"))?;
    Ok(exit_code)
}

fn run_print_mode(options: &RunOptions) -> Result<i32, String> {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|error| error.to_string())?;
    rt.block_on(print_mode_main(options))
}

async fn print_mode_main(options: &RunOptions) -> Result<i32, String> {
    let headless = build_headless_engine(options).await?;
    let engine = std::sync::Arc::new(headless.engine);
    // The CLI `--goal` seed (TS constructor seeding): a fresh root branch
    // starts the goal and queues its continuation context as the first
    // turn's leading row; a resumed or already-seeded branch keeps its
    // persisted goal. Say so when the seed was refused — otherwise the
    // flag is silently swallowed on a resumed/forked session.
    if let Some(goal) = &options.config.initial_goal {
        let seeded = engine
            .seed_initial_goal(&goal.objective, goal.token_budget.map(u64::from))
            .await
            .map_err(|error| format!("{error:#}"))?;
        if !seeded {
            eprintln!(
                "Warning: --goal was ignored because this session branch already has messages \
                 or a goal. Start a fresh session to seed a goal, or use /goal on this one."
            );
        }
    }
    let outcome = run_prompts_and_emit(
        &engine,
        &headless.model,
        headless.api_key.clone(),
        &headless.provider_target,
        options,
    )
    .await;
    // The kernel shutdown (TS session dispose): a persisted session takes
    // its final namespace snapshot here (the debounced flush cannot outlive
    // this process) for the next `-c`/`-r` run to revive, and the
    // background `bash()` commands still alive die with the kernel
    // (UNHARNESSED_PLAN.md Q7), with or without a session.
    engine.dispose_kernel().await;
    outcome
}
