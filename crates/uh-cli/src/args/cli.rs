//! The clap derive declaration of the full argv surface (the single source
//! of truth for which flags exist, their arity and help grouping). `parse_args`
//! drives clap to do the real parsing; this module only declares the surface.

use clap::Parser;

/// The clap derive declaration of the full argv surface: the single source of
/// truth for which flags exist, their arity and help grouping. `parse_args`
/// drives clap to do the real parsing (flag recognition, values, `--`,
/// positionals, unknown/missing-value errors) and then maps the typed matches
/// onto the legacy `Args`, adding only the argv-index bookkeeping the agent
/// rewrite needs and the value validation the TS product performed.
#[derive(Debug, Clone, Parser)]
#[allow(clippy::struct_excessive_bools)] // the CLI flag surface mirrors the TS `Args` verbatim
#[command(
    name = "unharnessed",
    about = "AI coding assistant with a Python REPL tool",
    disable_help_flag = true,
    disable_version_flag = true,
    args_override_self = true
)]
pub(super) struct Cli {
    // ---- Run options ----
    /// Print a response and exit
    #[arg(long = "print", short = 'p', help_heading = "Run options")]
    print: bool,
    /// Select the output mode (default: text)
    #[arg(
        long = "mode",
        value_name = "json|acp",
        help_heading = "Run options"
    )]
    mode: Option<String>,
    /// Use a specific working directory
    #[arg(long = "cwd", value_name = "dir", help_heading = "Run options")]
    cwd: Option<String>,
    /// With -p, wait up to <n> ms for pending background bash()/ipython wakes
    #[arg(
        long = "background-wait-ms",
        value_name = "n",
        help_heading = "Run options"
    )]
    background_wait_ms: Option<String>,

    // ---- Model options ----
    /// Select a model provider
    #[arg(long = "provider", value_name = "name", help_heading = "Model options")]
    provider: Option<String>,
    /// Select a model
    #[arg(long = "model", value_name = "id", help_heading = "Model options")]
    model: Option<String>,
    /// Set reasoning: off, minimal, low, medium, high, xhigh, max
    #[arg(
        long = "thinking",
        value_name = "level",
        help_heading = "Model options"
    )]
    thinking: Option<String>,

    // ---- Session options ----
    /// Continue the previous session
    #[arg(long = "continue", short = 'c', help_heading = "Session options")]
    continue_: bool,
    /// Reopen a saved session: the conversation the terminal UI, or a
    /// client of the ACP surface, starts its agent on. An internal wire no
    /// user spells: it is not in `--help`.
    #[arg(
        long = "unharnessed-resume",
        value_name = "path|id",
        hide = true
    )]
    resume: Option<String>,
    /// Fork a saved session into a new session
    #[arg(
        long = "fork",
        value_name = "path|id",
        help_heading = "Session options"
    )]
    fork: Option<String>,
    /// Use a custom session directory
    #[arg(
        long = "session-dir",
        value_name = "dir",
        help_heading = "Session options"
    )]
    session_dir: Option<String>,
    /// Do not save the session
    #[arg(long = "no-session", help_heading = "Session options")]
    no_session: bool,

    // ---- Tool and resource options ----
    // ---- Prompt options ----
    /// Replace the default system prompt
    #[arg(
        long = "system-prompt",
        value_name = "text",
        allow_hyphen_values = true,
        help_heading = "Prompt options"
    )]
    system_prompt: Option<String>,
    /// Append to the system prompt (repeatable)
    #[arg(
        long = "append-system-prompt",
        value_name = "text",
        allow_hyphen_values = true,
        help_heading = "Prompt options"
    )]
    append_system_prompt: Vec<String>,

    // ---- Help ----
    /// Show version and exit
    #[arg(long = "version", short = 'v', help_heading = "Help")]
    version: bool,
    /// Show this help
    #[arg(long = "help", short = 'h', help_heading = "Help")]
    help: bool,

    /// Messages and `@file` arguments (and anything after `--`).
    #[arg(value_name = "message", num_args = 0..)]
    positional: Vec<String>,
}

// The completion scripts and the man page (`crate::completions`) render this
// tree: the trait so that the generation reads the surface from here, without
// a flag or a subcommand ever being listed a second time, and without `args.rs`
// carrying generation code.
impl crate::completions::ClapSurface for super::Args {
    fn clap_command() -> clap::Command {
        <Cli as clap::CommandFactory>::command()
    }
}
