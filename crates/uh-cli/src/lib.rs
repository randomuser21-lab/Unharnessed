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

//! uh-cli: the `unharnessed` binary. It owns the argument surface, command
//! routing, help output and validation. Runtime execution lives behind the
//! typed [`mode::RunOptions`] boundary, driven by [`main_with_runtime`] over
//! the mode dispatch in [`print_runtime`].
//!
//! The CLI was ported from a TypeScript product; comments still name its
//! files (`main.ts`, `cli/*.ts`) to explain where a counterintuitive
//! behaviour comes from. None of them is a file in this repository.

// Internal ported modules are crate-private: the only public API is the
// runtime boundary below (see crates/uh-cli/README.md).
pub(crate) mod args;
pub(crate) mod completions;
pub(crate) mod config;
pub(crate) mod file_processor;
pub(crate) mod image_load;
pub(crate) mod initial_message;
pub(crate) mod list_models;
pub(crate) mod mode;
pub(crate) mod public_command;
pub(crate) mod runtime;
pub(crate) mod timed;
use std::path::PathBuf;

pub(crate) mod piped_stdin;
pub(crate) mod print_boundary;
/// The scripted-provider seam, for verification runs only: compiled out of
/// every release binary, so `UNHARNESSED_FAUX_SCRIPT` cannot replace the
/// model in a shipped build.
#[cfg(debug_assertions)]
pub(crate) mod print_faux;
pub(crate) mod print_image_route;
pub(crate) mod print_rows;
pub mod print_runtime;
pub(crate) mod print_session_command;
pub(crate) mod print_surface;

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
/// Write one rendered page. clap's `render_help` already ends with a newline,
/// so a page is written as-is: [`stdout_line`] would leave a blank line under
/// every page.
/// Latched when a stdout write fails for a reason other than BrokenPipe
/// (e.g. /dev/full): the run's answer/JSON was lost, so the exit code must
/// not stay 0. BrokenPipe keeps the historical exit-0 policy (`| head -1`).
static STDOUT_WRITE_FAILED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Record a stdout write error in the exit-code latch (no-op for BrokenPipe).
pub(crate) fn note_stdout_write_error(kind: std::io::ErrorKind) {
    if kind != std::io::ErrorKind::BrokenPipe {
        STDOUT_WRITE_FAILED.store(true, std::sync::atomic::Ordering::Relaxed);
    }
}

pub(crate) fn stdout_write_failed() -> bool {
    STDOUT_WRITE_FAILED.load(std::sync::atomic::Ordering::Relaxed)
}

pub(crate) fn stdout_page(text: &str) -> bool {
    use std::io::Write as _;
    let stdout = std::io::stdout();
    let mut lock = stdout.lock();
    match lock.write_all(text.as_bytes()) {
        Ok(()) => true,
        Err(error) => {
            note_stdout_write_error(error.kind());
            false
        }
    }
}

pub(crate) fn stdout_line(text: &str) -> bool {
    use std::io::Write as _;
    let stdout = std::io::stdout();
    let mut lock = stdout.lock();
    match writeln!(lock, "{text}") {
        Ok(()) => true,
        Err(error) => {
            note_stdout_write_error(error.kind());
            false
        }
    }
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
    STDOUT_WRITE_FAILED.store(false, std::sync::atomic::Ordering::Relaxed);
    let mut code = match std::panic::catch_unwind(|| main_impl(args)) {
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
    if code == 0 && stdout_write_failed() {
        crate::stderr_line("Error: cannot write to stdout");
        code = 1;
    }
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

    // Public command routing: help requests, removed commands, management
    // commands, and the model/session rewrites.
    let public_command = public_command::handle_public_command(args);
    if public_command.handled {
        return Ok(public_command.exit_code.unwrap_or(0));
    }
    let args = public_command.args;

    let parsed = args::parse_args(&args);
    if !parsed.diagnostics.is_empty() {
        // Every parse diagnostic is fatal: print them all, then stop, so a
        // launch never runs with half a command line.
        for diagnostic in &parsed.diagnostics {
            crate::stderr_line(&format!("Error: {}", diagnostic.message));
        }
        return Ok(1);
    }

    // `completions <shell>` and `man`: clap matched the verb, so serve the
    // document here instead of starting a session that answers nothing. The
    // parse is the only reader of the argv — a second, earlier one that looked
    // at the first word only missed the verb behind a global flag.
    if let Some(document) = parsed.document.clone() {
        return completions::serve(&document);
    }

    let app_mode = mode::AppMode::resolve(&parsed, std::io::stdin().is_terminal());

    if parsed.version {
        crate::stdout_line(crate::config::version());
        return Ok(0);
    }

    // `app_mode` was resolved just above: one decision, not a second test.
    if app_mode == mode::AppMode::Acp && !parsed.file_args.is_empty() {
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
        if parsed.resume.is_some() {
            conflicting_flags.push("--unharnessed-resume");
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
    // The launch's settings, loaded once: the session dir and the image
    // handling below read this manager, and the runtime reads the same one
    // instead of building its own copies.
    let settings =
        std::sync::Arc::new(uh_core::settings::SettingsManager::create(&cwd, &agent_dir));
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
        .or_else(|| settings.get_session_dir());

    let mut cli_messages = parsed.messages.clone();
    // TS main's startup branches read piped stdin for every mode but the
    // stdio-protocol one (acp keeps stdin for the transport),
    // with the idle window so an open, silent pipe cannot hang the boot.
    // The reader starts now and is finished after the engine build (just
    // before the initial message), so the idle window overlaps startup
    // instead of blocking the first output on a silent pipe.
    // `model list` ignores stdin entirely: do not spawn (or pay the
    // 250ms idle wait / stderr notice) for a reader nobody finishes.
    let mut piped_stdin = if app_mode == mode::AppMode::Acp || parsed.list_models.is_some() {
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
        let auto_resize = settings.get_image_auto_resize();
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
    let stdin_content = piped_stdin.take().and_then(piped_stdin::StdinRead::finish);
    let initial_message = initial_message::build_initial_message(
        &mut cli_messages,
        file_text.as_deref(),
        stdin_content.as_deref(),
    );
    // Only the terminal UI starts an agent, so the launch keeps its argv
    // unexpanded: the `-p`/`--mode json`/ACP paths never clone the command line
    // three times before their first output.
    let agent_launch = AgentLaunchArgs::capture(&parsed);
    let agent = mode::AgentLaunch {
        launch: agent_launch,
        dir: launched_in,
    };
    let launch = mode::Launch {
        cli: parsed,
        place: mode::Place {
            cwd,
            agent_dir,
            session_dir,
            settings,
        },
    };
    mode::trace_launch(&launch);
    let options = mode::RunOptions {
        app_mode,
        launch,
        messages: cli_messages,
        initial_message,
        initial_images,
        agent,
    };

    Ok(print_runtime::run(&options))
}

/// The launch's parsed options, kept unexpanded until the terminal UI asks
/// for them.
///
/// `args::agent_args` builds three child command lines, so building them up
/// front made every `-p`/`--mode json`/ACP run pay for an agent it never starts.
/// The expansion is a pure function of the parsed options, so deferring it
/// to `run_interactive` - the one mode that starts an agent - produces
/// exactly what the eager version did.
#[derive(Debug, Clone, Default)]
pub struct AgentLaunchArgs {
    // Only the fields `args::agent_args` reads. Capturing the whole
    // `Args` cloned messages/@files/prompts on every launch (the defer
    // intent); this slim capture copies just the agent options.
    model: Option<String>,
    provider: Option<String>,
    thinking: Option<uh_types::ai::ModelThinkingLevel>,
    cwd: Option<String>,
    session_dir: Option<String>,
    system_prompt: Option<String>,
    append_system_prompt: Vec<String>,
    background_wait_ms: Option<u64>,
    continue_: bool,
    resume: Option<String>,
    fork: Option<String>,
    no_session: bool,
}

impl AgentLaunchArgs {
    /// Capture what the expansion reads (see the field note).
    #[must_use]
    pub fn capture(parsed: &args::Args) -> Self {
        Self {
            model: parsed.model.clone(),
            provider: parsed.provider.clone(),
            thinking: parsed.thinking,
            cwd: parsed.cwd.clone(),
            session_dir: parsed.session_dir.clone(),
            system_prompt: parsed.system_prompt.clone(),
            append_system_prompt: parsed.append_system_prompt.clone(),
            background_wait_ms: parsed.background_wait_ms,
            continue_: parsed.continue_,
            resume: parsed.resume.clone(),
            fork: parsed.fork.clone(),
            no_session: parsed.no_session,
        }
    }

    /// The argv the terminal UI starts its agent with (`--mode acp`).
    #[must_use]
    pub fn expand(&self) -> (Vec<String>, Vec<String>, Vec<String>) {
        let parsed = args::Args {
            model: self.model.clone(),
            provider: self.provider.clone(),
            thinking: self.thinking,
            cwd: self.cwd.clone(),
            session_dir: self.session_dir.clone(),
            system_prompt: self.system_prompt.clone(),
            append_system_prompt: self.append_system_prompt.clone(),
            background_wait_ms: self.background_wait_ms,
            continue_: self.continue_,
            resume: self.resume.clone(),
            fork: self.fork.clone(),
            no_session: self.no_session,
            ..args::Args::default()
        };
        (
            args::agent_args(&parsed, args::AgentOn::Launch),
            args::agent_args(&parsed, args::AgentOn::New),
            args::agent_args(&parsed, args::AgentOn::Saved),
        )
    }
}

/// Prepare the kernel runtime at install time (TS `runtime-bootstrap.ts`):
/// resolve or bootstrap the kernel Python and print its path. Failures print
/// the bootstrap error text and exit 1 (the installer surfaces them and the
/// retry happens on first Python use).
fn run_runtime_bootstrap() -> Result<i32, String> {
    let python = crate::runtime::block_on(async {
        uh_core::kernel::ensure_kernel_python(uh_core::kernel::EnsureKernelPythonOptions::default())
            .await
            .map_err(|error| format!("{error:#}"))
    })?;
    crate::stdout_line(&format!("kernel python: {}", python.display()));
    Ok(0)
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
