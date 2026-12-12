// The Tier-C/D ruling (fleet-uniform, 2026-09-28): stack-resident futures
// by design on hot paths (boxing 130 fns is allocation-churn with zero
// correctness gain); the fn-length threshold is a style gate, not
// correctness (the harness fns are intentionally linear); 64-bit targets -
// the narrowing sits at OS/protocol boundaries where the values are
// bounded (pid syscalls, epoch/elapsed milliseconds, calendar math,
// guarded parses), and checked conversions would add panic paths where
// silent wrap was deliberate.
#![allow(
    clippy::large_futures,
    clippy::too_many_lines,
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_sign_loss,
    clippy::cast_precision_loss
)]

//! uh-cli: the `unharnessed` binary. The argument surface, command routing,
//! help output, and validation are faithful ports of the TypeScript product's
//! `packages/coding-agent/src/main.ts` and `src/cli/*.ts`. Runtime execution
//! lives behind the typed [`mode::RunOptions`] boundary, driven by
//! [`main_with_runtime`] over [`PrintRuntime`].

// Internal ported modules are crate-private: the only public API is the
// runtime boundary below (see crates/uh-cli/README.md).
pub(crate) mod args;
pub(crate) mod command_registry;
pub(crate) mod completions;
pub(crate) mod config;
pub(crate) mod file_processor;
pub(crate) mod fuzzy;
pub(crate) mod global_flags;
pub(crate) mod image_load;
pub(crate) mod initial_message;
pub(crate) mod list_models;
pub(crate) mod mcp_command;
pub(crate) mod mode;
pub(crate) mod public_command;
pub(crate) mod timed;
use std::path::PathBuf;

pub(crate) mod piped_stdin;
pub(crate) mod print_boundary;
pub(crate) mod print_faux;
pub(crate) mod print_image_route;
pub(crate) mod print_rows;
pub mod print_runtime;
pub(crate) mod print_session_command;
pub(crate) mod print_surface;
pub use print_runtime::PrintRuntime;

/// Install the process-wide harness diagnostic log
/// (`<agentDir>/logs/harness.jsonl`, `UNHARNESSED_LOG` to filter,
/// `off` to disable). Returns the log file path, or `None` when logging is
/// off. The binary calls this once before anything else; the integration
/// tests deliberately do not, so a test run never writes to the real agent
/// dir.
#[must_use]
pub fn init_logging() -> Option<PathBuf> {
    let agent_dir = crate::config::get_agent_dir();
    let path = uh_log::init_with_agent_dir(&agent_dir);
    // After the sink, never as its argument: an event evaluated while resolving
    // the directory went to the no-op dispatch, which is why this line used to
    // be missing from every log.
    tracing::debug!(target: "harness.cli", event = "cli_agent_dir", path = %agent_dir.display());
    path
}

/// Write one line to stdout without panicking on a closed pipe: a reader
/// that hung up early (`| head -1`) makes the write fail with `BrokenPipe`,
/// which every oneshot surface maps to the exit code it had already
/// decided (0 for help/list/prompt dumps) instead of a panic. Returns
/// `false` when the line could not be written, so multi-line dumps can
/// stop early rather than re-trying a dead pipe.
pub(crate) fn stdout_line(text: &str) -> bool {
    use std::io::Write as _;
    let stdout = std::io::stdout();
    let mut lock = stdout.lock();
    writeln!(lock, "{text}").is_ok()
}

/// Write one line to stderr, dropping the error when stderr is closed:
/// diagnostics must never panic the process over a hung-up stream.
pub(crate) fn stderr_line(text: &str) {
    use std::io::Write as _;
    let stderr = std::io::stderr();
    let mut lock = stderr.lock();
    let _ = writeln!(lock, "{text}");
}

/// Entry point shared by the binary and the integration tests. Returns the
/// process exit code.
pub fn main_with_runtime(args: &[String]) -> i32 {
    let code = match std::panic::catch_unwind(|| main_impl(args)) {
        Ok(Ok(code)) => code,
        Ok(Err(error)) => {
            crate::stderr_line(&format!("Error: {error}"));
            1
        }
        Err(payload) => {
            // A panic used to leave no trace in harness.jsonl: its tail read
            // the same for a crash, a SIGKILL and a live process, so nothing
            // could attribute the end of a session. Log it (the sink writes
            // unbuffered, so the line is on disk) and let the panic finish the
            // process as it always did.
            tracing::error!(
                target: "harness.cli",
                event = "cli_panic",
                panic = %panic_message(payload.as_ref()),
            );
            std::panic::resume_unwind(payload);
        }
    };
    tracing::info!(target: "harness.cli", event = "cli_exit", code);
    code
}

/// The message a panic payload carries, when it carries one.
fn panic_message(payload: &(dyn std::any::Any + Send)) -> String {
    if let Some(text) = payload.downcast_ref::<&str>() {
        return (*text).to_string();
    }
    if let Some(text) = payload.downcast_ref::<String>() {
        return text.clone();
    }
    "<non-string panic payload>".to_string()
}

fn main_impl(args: &[String]) -> Result<i32, String> {
    use std::io::IsTerminal;

    // The launch's own lifecycle, before any mode runs: the argv count only
    // (the arguments can carry prompts and keys), the log file the sink
    // resolved, and the process id the entries carry.
    tracing::info!(
        target: "harness.cli",
        event = "cli_start",
        argc = args.len(),
        log = uh_log::log_path().map_or_else(|| "-".to_string(), |path| path.display().to_string()),
    );
    // Install-time kernel preparation (TS cli-main.ts): the installer invokes
    // `unharnessed --unharnessed-bootstrap` after extracting a release, so
    // the venv is ready before the first session.
    if args.len() == 1 && args[0] == "--unharnessed-bootstrap" {
        return run_runtime_bootstrap();
    }

    // `completions <shell>` and `man` print a document generated from the clap
    // tree and exit, before any session machinery: the two are verbs only as
    // the first argument (`unharnessed -p "..."` still sees them as text).
    if let Some(result) = completions::handle(args) {
        return result;
    }

    // Public command routing: help requests, removed commands, management
    // commands, and the model/session rewrites.
    let public_command = public_command::handle_public_command(args);
    if public_command.handled {
        return Ok(public_command.exit_code.unwrap_or(0));
    }
    let args = public_command.args;

    let parsed = args::parse_args(&args);
    if !parsed.diagnostics.is_empty() {
        for diagnostic in &parsed.diagnostics {
            let label = if diagnostic.is_error {
                "Error"
            } else {
                "Warning"
            };
            crate::stderr_line(&format!("{label}: {}", diagnostic.message));
        }
        if parsed.diagnostics.iter().any(|d| d.is_error) {
            return Ok(1);
        }
    }

    // A clap subcommand runs and exits before any session is assembled.
    if let Some(invocation) = parsed.mcp.clone() {
        return match invocation.run() {
            Ok(message) => {
                crate::stdout_line(&message);
                Ok(0)
            }
            Err(error) => {
                crate::stderr_line(&format!("Error: {error}"));
                Ok(1)
            }
        };
    }

    let app_mode = mode::AppMode::resolve(&parsed, std::io::stdin().is_terminal());

    if parsed.version {
        crate::stdout_line(crate::config::version());
        return Ok(0);
    }
    if parsed.help {
        crate::stdout_line(&command_registry::format_top_level_help());
        return Ok(0);
    }

    if parsed.mode == Some(args::Mode::Acp) && !parsed.file_args.is_empty() {
        return Err("@file arguments are not supported in ACP mode".to_string());
    }

    if parsed.fork.is_some() {
        let mut conflicting_flags: Vec<&str> = Vec::new();
        if parsed.continue_ {
            conflicting_flags.push("--continue");
        }
        if parsed.no_session {
            conflicting_flags.push("--no-session");
        }
        if !conflicting_flags.is_empty() {
            return Err(format!(
                "--fork cannot be combined with {}",
                conflicting_flags.join(", ")
            ));
        }
    }

    // cwd: chdir before anything cwd-bound runs.
    let launched_in = std::env::current_dir().map_err(|e| e.to_string())?;
    let cwd = match &parsed.cwd {
        Some(cwd) => {
            let cwd = crate::config::expand_tilde_path(cwd);
            let from = std::env::current_dir().map_err(|e| e.to_string())?;
            if let Err(error) = std::env::set_current_dir(&cwd) {
                return Err(format!(
                    "Cannot use cwd {}: {}",
                    cwd.display(),
                    node_style_error(
                        &error,
                        "chdir",
                        &from.display().to_string(),
                        &cwd.display().to_string()
                    )
                ));
            }
            std::env::current_dir().map_err(|e| e.to_string())?
        }
        None => std::env::current_dir().map_err(|e| e.to_string())?,
    };

    let agent_dir = crate::config::get_agent_dir();
    // No whole-table lease sweep here: it walked (and, for every provably
    // dead owner, guard-locked and renamed) the shared lease table before
    // the first byte of output, on every mode's startup path - the `-p` and
    // ACP paths pay for dead sessions they will never touch. Correctness
    // does not depend on it: `acquire_runtime_session_lease` sweeps the
    // table on every acquisition, so the session this launch actually
    // opens is reclaimed before its lease is taken, and each abandoned
    // directory is reclaimed by the next acquisition that runs.
    let session_dir = parsed
        .session_dir
        .as_deref()
        .map(crate::config::expand_tilde_path)
        .or_else(crate::config::get_session_dir_env_override)
        // main.ts sessionDir resolution: the cwd-scoped settings manager is
        // consulted after the flag and env overrides, before the default.
        .or_else(|| uh_core::settings::SettingsManager::create(&cwd, &agent_dir).get_session_dir());

    let mut cli_messages = parsed.messages.clone();
    // TS main's startup branches read piped stdin for every mode but the
    // stdio-protocol one (acp keeps stdin for the transport),
    // with the idle window so an open, silent pipe cannot hang the boot.
    // The reader starts now and is joined after the engine build (just
    // before the initial message), so the idle window overlaps startup
    // instead of blocking the first output on a silent pipe.
    let mut deferred_stdin = if app_mode == mode::AppMode::Acp {
        None
    } else {
        piped_stdin::spawn_piped_stdin(piped_stdin::resolve_stdin_idle_timeout_ms(
            std::env::var(piped_stdin::STDIN_IDLE_TIMEOUT_MS_ENV)
                .ok()
                .as_deref(),
        ))
    };
    // TS `prepareInitialMessage`: `@file` arguments expand into text and
    // image attachments for the initial prompt; the file blocks ride
    // every mode's first message, the images the non-interactive prompt.
    let (file_text, initial_images) = if parsed.file_args.is_empty() {
        (None, Vec::new())
    } else {
        let auto_resize =
            uh_core::settings::SettingsManager::create(&cwd, &agent_dir).get_image_auto_resize();
        match file_processor::process_file_arguments(&parsed.file_args, &cwd, auto_resize) {
            Ok(processed) => (
                Some(processed.text).filter(|text| !text.is_empty()),
                processed.images,
            ),
            Err(error) => {
                // TS prints the failure through chalk on stderr and exits.
                crate::stderr_line(&error.message);
                return Ok(1);
            }
        }
    };
    let stdin_content = deferred_stdin
        .as_mut()
        .and_then(piped_stdin::DeferredStdinRead::finish);
    let initial_message = initial_message::build_initial_message(
        &mut cli_messages,
        file_text.as_deref(),
        stdin_content.as_deref(),
    );
    // Only the terminal UI starts an agent, so the launch keeps its argv
    // unexpanded: the `-p`/`--json`/ACP paths never clone the command line
    // three times before their first output.
    let agent_launch = AgentLaunchArgs::capture(&args, &parsed);
    let agent = mode::AgentLaunch {
        launch: agent_launch,
        dir: launched_in,
    };
    let options = mode::RunOptions {
        app_mode,
        config: mode::runtime_config_from_args(&parsed, cwd, agent_dir, session_dir.clone()),
        session: mode::SessionOptions {
            continue_recent: parsed.continue_,
            resume: parsed.resume.clone(),
            fork: parsed.fork.clone(),
            no_session: parsed.no_session,
            session_dir,
            cwd_from_flag: parsed.cwd.is_some(),
        },
        messages: cli_messages,
        initial_message,
        initial_images,
        file_args: parsed.file_args.clone(),
        list_models: parsed.list_models,
        agent,
        deferred_stdin,
    };

    Ok(print_runtime::PrintRuntime.run(&options))
}

/// The launch's argv, kept unexpanded until the terminal UI asks for it.
///
/// `args::agent_args` clones the whole command line once per conversation
/// kind, so building the three copies up front made every `-p`/`--json`/ACP
/// run pay for an agent it never starts. The expansion is a pure function
/// of the captured argv, so deferring it to `run_interactive` - the one
/// mode that starts an agent - produces exactly what the eager version did.
#[derive(Debug, Clone, Default)]
pub struct AgentLaunchArgs {
    args: Vec<String>,
    parsed: Box<args::Args>,
}

impl AgentLaunchArgs {
    /// Capture what the expansion reads: `args` is the post-routing argv
    /// (after the public-command rewrites), exactly what the eager version
    /// expanded. An empty capture (the `Default` a `RunOptions` literal
    /// gets) expands to the bare `--mode acp` the agent always needs.
    #[must_use]
    pub fn capture(args: &[String], parsed: &args::Args) -> Self {
        Self {
            args: args.to_vec(),
            parsed: Box::new(parsed.clone()),
        }
    }

    /// The argv the terminal UI starts its agent with (`--mode acp`): the
    /// launch's own options, then the same for another conversation than
    /// the launch's - a new one, and a saved one (the terminal UI adds the
    /// internal `--unharnessed-resume=<file>` selector to that copy).
    #[must_use]
    pub fn expand(&self) -> (Vec<String>, Vec<String>, Vec<String>) {
        (
            args::agent_args(&self.args, &self.parsed, args::AgentOn::Launch),
            args::agent_args(&self.args, &self.parsed, args::AgentOn::New),
            args::agent_args(&self.args, &self.parsed, args::AgentOn::Saved),
        )
    }
}

/// Prepare the kernel runtime at install time (TS `runtime-bootstrap.ts`):
/// resolve or bootstrap the kernel Python and print its path. Failures print
/// the bootstrap error text and exit 1 (the installer surfaces them and the
/// retry happens on first Python use).
fn run_runtime_bootstrap() -> Result<i32, String> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| error.to_string())?;
    match runtime.block_on(uh_core::kernel::ensure_kernel_python(
        uh_core::kernel::EnsureKernelPythonOptions::default(),
    )) {
        Ok(python) => {
            crate::stdout_line(&format!("kernel python: {}", python.display()));
            Ok(0)
        }
        Err(error) => Err(format!("{error:#}")),
    }
}

/// Format an io error the way Node.js prints it for the same syscall, so the
/// `Error: Cannot use cwd <dir>: <message>` text matches the TS product.
fn node_style_error(error: &std::io::Error, syscall: &str, from: &str, to: &str) -> String {
    match error.kind() {
        std::io::ErrorKind::NotFound => {
            format!("ENOENT: no such file or directory, {syscall} '{from}' -> '{to}'")
        }
        std::io::ErrorKind::NotADirectory => {
            format!("ENOTDIR: not a directory, {syscall} '{from}' -> '{to}'")
        }
        std::io::ErrorKind::PermissionDenied => {
            format!("EACCES: permission denied, {syscall} '{from}' -> '{to}'")
        }
        _ => error.to_string(),
    }
}
