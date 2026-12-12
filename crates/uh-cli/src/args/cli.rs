//! The clap derive declaration of the full argv surface (the single source
//! of truth for which flags exist, their arity and help grouping). `parse_args`
//! drives clap to do the real parsing; this module only declares the surface.

use clap::{Args as ClapArgs, Parser, Subcommand};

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
    // `help` is a word users type in a message (`help me fix the tests`); the
    // router decides when it asks about a command, and clap must not claim it.
    disable_help_subcommand = true,
    args_override_self = true,
    after_help = "Run \"unharnessed help <command>\" for command details."
)]
pub(super) struct Cli {
    // ---- Run options ----
    /// Print a response and exit
    #[arg(global = true, long = "print", short = 'p', help_heading = "Run options")]
    print: bool,
    /// Select the output mode (default: text)
    #[arg(
        global = true,
        long = "mode",
        value_name = "json|acp",
        help_heading = "Run options"
    )]
    mode: Option<String>,
    /// Use a specific working directory
    #[arg(global = true, long = "cwd", value_name = "dir", help_heading = "Run options")]
    cwd: Option<String>,
    /// With -p, wait up to <n> ms for pending background bash()/ipython wakes (default: 600000); at the limit, remaining work stops with the kernel
    #[arg(
        global = true,
        long = "background-wait-ms",
        value_name = "n",
        help_heading = "Run options"
    )]
    background_wait_ms: Option<String>,

    // ---- Model options ----
    /// Select a model provider
    #[arg(global = true, long = "provider", value_name = "name", help_heading = "Model options")]
    provider: Option<String>,
    /// Select a model
    #[arg(global = true, long = "model", value_name = "id", help_heading = "Model options")]
    model: Option<String>,
    /// Set reasoning: off, minimal, low, medium, high, xhigh, max
    #[arg(
        global = true,
        long = "thinking",
        value_name = "level",
        help_heading = "Model options"
    )]
    thinking: Option<String>,

    // ---- Session options ----
    /// Continue the previous session
    #[arg(global = true, long = "continue", short = 'c', help_heading = "Session options")]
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
        global = true,
        long = "fork",
        value_name = "path|id",
        help_heading = "Session options"
    )]
    fork: Option<String>,
    /// Use a custom session directory
    #[arg(
        global = true,
        long = "session-dir",
        value_name = "dir",
        help_heading = "Session options"
    )]
    session_dir: Option<String>,
    /// Do not save the session
    #[arg(global = true, long = "no-session", help_heading = "Session options")]
    no_session: bool,

    // ---- Tool and resource options ----
    // ---- Prompt options ----
    /// Replace the default system prompt
    #[arg(
        global = true,
        long = "system-prompt",
        value_name = "text",
        allow_hyphen_values = true,
        help_heading = "Prompt options"
    )]
    system_prompt: Option<String>,
    /// Append to the system prompt (repeatable)
    #[arg(
        global = true,
        long = "append-system-prompt",
        value_name = "text",
        allow_hyphen_values = true,
        help_heading = "Prompt options"
    )]
    append_system_prompt: Vec<String>,

    // ---- Help ----
    /// Show version and exit
    #[arg(global = true, long = "version", short = 'v', help_heading = "Help")]
    version: bool,
    /// Show this help
    #[arg(global = true, long = "help", short = 'h', help_heading = "Help")]
    help: bool,

    /// Messages and `@file` arguments (and anything after `--`).
    #[arg(value_name = "message", num_args = 0..)]
    positional: Vec<String>,

    #[command(subcommand)]
    command: Option<CliCommand>,
}

/// The commands clap owns. Everything that is not one of these is a message:
/// the top-level `help` verb stays intercepted before clap so that
/// `unharnessed help me fix this` keeps talking to the agent.
#[derive(Debug, Clone, Subcommand)]
pub(super) enum CliCommand {
    /// Manage user MCP servers
    #[command(
        disable_help_flag = true,
        disable_version_flag = true,
        disable_help_subcommand = true
    )]
    Mcp(McpArgs),
    /// Inspect available models
    #[command(
        disable_help_flag = true,
        disable_version_flag = true,
        disable_help_subcommand = true
    )]
    Model(ModelArgs),
}

#[derive(Debug, Clone, ClapArgs)]
pub(super) struct McpArgs {
    #[command(subcommand)]
    pub(super) command: McpCommand,
}

#[derive(Debug, Clone, Subcommand)]
pub(super) enum McpCommand {
    /// Add an HTTP or stdio MCP server
    Add(McpAddArgs),
    /// List user MCP servers
    List,
    /// Show a user MCP server
    Get {
        /// The server name
        name: String,
    },
    /// Remove a user MCP server
    Remove {
        /// The server name
        name: String,
    },
}

#[derive(Debug, Clone, ClapArgs)]
pub(super) struct McpAddArgs {
    /// The server name
    pub(super) name: String,
    /// An HTTP endpoint (mutually exclusive with a stdio command)
    #[arg(long, value_name = "url")]
    pub(super) url: Option<String>,
    /// The env var holding the bearer token
    #[arg(long = "bearer-token-env-var", value_name = "env")]
    pub(super) bearer_token_env_var: Option<String>,
    /// Replace an existing server
    #[arg(long)]
    pub(super) force: bool,
    /// The stdio server's working directory
    #[arg(long, value_name = "dir")]
    pub(super) cwd: Option<String>,
    /// A child environment variable, as CHILD=SOURCE (repeatable)
    #[arg(long = "env", value_name = "CHILD=SOURCE")]
    pub(super) env: Vec<String>,
    /// The stdio command and its arguments, after `--`
    #[arg(last = true, value_name = "command", allow_hyphen_values = true, num_args = 0..)]
    pub(super) command: Vec<String>,
}

#[derive(Debug, Clone, ClapArgs)]
pub(super) struct ModelArgs {
    #[command(subcommand)]
    pub(super) command: ModelCommand,
}

#[derive(Debug, Clone, Subcommand)]
pub(super) enum ModelCommand {
    /// List available models
    List {
        /// Only models matching this text
        search: Option<String>,
    },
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
