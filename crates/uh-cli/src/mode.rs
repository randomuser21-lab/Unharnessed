//! The launch boundary: what the parsed command line asked this process to do.
//! The real runtime is [`crate::print_runtime`] (the headless print engine over
//! the uh-core session engine), which `main_with_runtime` drives directly.

use std::path::PathBuf;

use crate::args::{Args, Mode};

/// How this process serves the launch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AppMode {
    Interactive,
    Print,
    Json,
    Acp,
}

impl AppMode {
    /// The name this mode carries in the run's telemetry (`run_start`/
    /// `run_end`): the same lowercase vocabulary as the run's other labels.
    #[must_use]
    pub fn log_name(self) -> &'static str {
        match self {
            AppMode::Interactive => "interactive",
            AppMode::Print => "print",
            AppMode::Json => "json",
            AppMode::Acp => "acp",
        }
    }

    /// Resolve the execution mode from parsed args and stdin TTY state: an
    /// explicit `--mode` wins, then `-p` (or anything reading piped stdin),
    /// then the terminal UI.
    #[must_use]
    pub fn resolve(parsed: &Args, stdin_is_tty: bool) -> AppMode {
        match parsed.mode {
            Some(Mode::Acp) => AppMode::Acp,
            Some(Mode::Json) => AppMode::Json,
            _ => {
                if parsed.print || !stdin_is_tty {
                    AppMode::Print
                } else {
                    AppMode::Interactive
                }
            }
        }
    }
}

/// Where this launch runs: the directories, resolved once, from the flags,
/// the environment and the cwd-scoped settings, plus those settings
/// themselves.
///
/// The settings manager is loaded once here and handed down: every consumer
/// used to build its own (each build re-read and re-merged both settings
/// files), so the run could read two different snapshots in one launch.
#[derive(Clone)]
pub struct Place {
    pub cwd: PathBuf,
    pub agent_dir: PathBuf,
    pub session_dir: Option<PathBuf>,
    /// The launch's settings, shared: `agent_dir/settings.json` merged with
    /// `cwd/.unharnessed/settings.json`.
    pub settings: std::sync::Arc<uh_core::settings::SettingsManager>,
}

impl std::fmt::Debug for Place {
    /// The paths and whether the settings carry load errors: the manager
    /// itself holds the whole document and has no terse rendering.
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Place")
            .field("cwd", &self.cwd)
            .field("agent_dir", &self.agent_dir)
            .field("session_dir", &self.session_dir)
            .finish_non_exhaustive()
    }
}

/// The launch: the parsed command line, plus the directories it resolved to.
///
/// The flags are read from [`Launch::cli`] where they are used instead of
/// being copied into a second structure, so a new flag costs its clap
/// declaration and its read site, and nothing else.
#[derive(Debug)]
pub struct Launch {
    pub cli: Args,
    pub place: Place,
}

/// Everything the CLI hands to the runtime.
#[derive(Debug)]
pub struct RunOptions {
    pub app_mode: AppMode,
    pub launch: Launch,
    /// The opening messages: the positional words, then the piped stdin / `@file`
    /// text folded into a single first prompt.
    pub messages: Vec<String>,
    /// The combined first prompt (stdin + @file text + first message).
    pub initial_message: Option<String>,
    /// The `@file` image attachments for the initial prompt (TS
    /// `initialImages`; only the non-interactive prompt path sends them -
    /// the interactive initial-message image arm is not yet wired).
    pub initial_images: Vec<uh_agent::types::ImageContent>,
    /// The launch again, for the agent process the terminal UI starts.
    pub agent: AgentLaunch,
}

/// How the terminal UI starts its agent (`--mode acp`) for this launch:
/// with the launch's own options, in the folder it was launched in (a
/// relative `--cwd` then names the same folder again). The argv is
/// deferred to the interactive mode, the only one that starts an agent.
#[derive(Debug, Clone, Default)]
pub struct AgentLaunch {
    /// The launch's argv, still unexpanded: only the mode that starts an
    /// agent pays the three command-line clones (see
    /// [`crate::AgentLaunchArgs`]).
    pub launch: crate::AgentLaunchArgs,
    pub dir: PathBuf,
}

/// Record the resolved launch shape: ids and paths only (no prompt, no key).
pub fn trace_launch(launch: &Launch) {
    tracing::info!(
        target: "harness.cli",
        event = "cli_mode",
        mode = launch.cli.mode.map_or("auto", Mode::as_str),
        cwd = %launch.place.cwd.display(),
        agent_dir = %launch.place.agent_dir.display(),
        session_dir = launch
            .place
            .session_dir
            .as_ref()
            .map_or_else(|| "-".to_string(), |dir| dir.display().to_string()),
        provider = launch.cli.provider.as_deref().unwrap_or("-"),
        model = launch.cli.model.as_deref().unwrap_or("-"),
    );
}
