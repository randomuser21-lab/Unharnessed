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
        value_name = "text|json|acp",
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
    /// Disable startup network operations
    #[arg(long = "offline", help_heading = "Run options")]
    offline: bool,
    /// Force verbose startup
    #[arg(long = "verbose", help_heading = "Run options")]
    verbose: bool,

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
    /// Open the agents view, or resume a saved session
    #[arg(long = "resume", short = 'r', value_name = "path|id", num_args = 0..=1, help_heading = "Session options")]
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
    /// Seed a persistent goal for a new root session
    #[arg(
        long = "goal",
        value_name = "objective",
        help_heading = "Session options"
    )]
    goal: Option<String>,
    /// Set a positive token budget for --goal
    #[arg(
        long = "goal-token-budget",
        value_name = "n",
        help_heading = "Session options"
    )]
    goal_token_budget: Option<String>,

    // ---- Tool and resource options ----
    /// Load a skill (repeatable)
    #[arg(
        long = "skill",
        value_name = "path",
        help_heading = "Tool and resource options"
    )]
    skill: Vec<String>,
    /// Load a prompt template (repeatable)
    #[arg(
        long = "prompt-template",
        value_name = "path",
        help_heading = "Tool and resource options"
    )]
    prompt_template: Vec<String>,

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

    // ---- Autonomous options ----
    /// Continue until gates pass or a limit is reached
    #[arg(long = "autonomous", help_heading = "Autonomous options")]
    autonomous: bool,
    /// Run a completion gate (repeatable)
    #[arg(
        long = "autonomous-gate",
        value_name = "command",
        help_heading = "Autonomous options"
    )]
    autonomous_gate: Vec<String>,
    /// Set positive retries per failed gate (default: 3)
    #[arg(
        long = "autonomous-gate-retries",
        value_name = "n",
        help_heading = "Autonomous options"
    )]
    autonomous_gate_retries: Option<String>,
    /// Set positive per-gate timeout in ms (default: 300000)
    #[arg(
        long = "autonomous-gate-timeout-ms",
        value_name = "n",
        help_heading = "Autonomous options"
    )]
    autonomous_gate_timeout_ms: Option<String>,
    /// Set positive follow-up limit (default: 3)
    #[arg(
        long = "autonomous-max-continuations",
        value_name = "n",
        help_heading = "Autonomous options"
    )]
    autonomous_max_continuations: Option<String>,
    /// Set positive assistant-turn limit (default: 12)
    #[arg(
        long = "autonomous-max-turns",
        value_name = "n",
        help_heading = "Autonomous options"
    )]
    autonomous_max_turns: Option<String>,
    /// Set positive token limit (default: 80000)
    #[arg(
        long = "autonomous-max-tokens",
        value_name = "n",
        help_heading = "Autonomous options"
    )]
    autonomous_max_tokens: Option<String>,
    /// Set positive wall-clock limit in ms (default: 1800000)
    #[arg(
        long = "autonomous-timeout-ms",
        value_name = "n",
        help_heading = "Autonomous options"
    )]
    autonomous_timeout_ms: Option<String>,

    // ---- Help ----
    /// Show version and exit
    #[arg(long = "version", short = 'v', help_heading = "Help")]
    version: bool,
    /// Show this help
    #[arg(long = "help", short = 'h', help_heading = "Help")]
    help: bool,

    /// Internal runtime-only model listing (set by the public command rewrite).
    #[arg(long = "list-models", value_name = "search", num_args = 0..=1, hide = true)]
    list_models: Option<String>,

    /// Messages and `@file` arguments (and anything after `--`).
    #[arg(value_name = "message", num_args = 0..)]
    positional: Vec<String>,
}
