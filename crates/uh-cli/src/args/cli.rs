//! The clap derive declaration of the full argv surface (the single source
//! of truth for which flags exist, their arity and help grouping). `parse_args`
//! drives clap to do the real parsing; this module only declares the surface.

use clap::{Args as ClapArgs, Parser, Subcommand};

/// The full argv surface: which flags exist, their arity, their help grouping.
/// `parse_args` drives clap to do the parsing (flag recognition, values, `--`,
/// positionals, unknown/missing-value errors) and maps the typed matches onto
/// `Args`, adding the argv-index bookkeeping the agent rewrite needs.
#[derive(Debug, Clone, Parser)]
#[allow(clippy::struct_excessive_bools)] // the CLI flag surface mirrors the TS `Args` verbatim
#[command(
    name = "unharnessed",
    about = "AI coding assistant with a Python REPL tool",
    disable_help_flag = true,
    disable_version_flag = true,
    // No `help` subcommand: the flag is the only way to ask for a page, so
    // `unharnessed help` stays a prompt like any other word.
    disable_help_subcommand = true,
    args_override_self = true,
    // The man page's SYNOPSIS prints the subcommand placeholder from this;
    // without it, it printed the literal `[subcommands]`.
    subcommand_value_name = "COMMAND",
    // `help` looks like a verb and is not one: the flag is the only way to
    // ask for a page, so the page says so where it is read.
    after_help = "Run \"unharnessed <command> --help\" for command details.\n\
                  Every other word is a message to the agent: \"unharnessed help\" asks it for help."
)]
pub(super) struct Cli {
    // ---- Run options ----
    /// Print a response and exit
    #[arg(
        global = true,
        long = "print",
        short = 'p',
        help_heading = "Run options"
    )]
    print: bool,
    /// Select the output mode (without it, the answer is written as text)
    #[arg(
        global = true,
        long = "mode",
        value_name = "json|acp",
        help_heading = "Run options"
    )]
    mode: Option<String>,
    /// Use a specific working directory
    // Not global: `mcp add` declares its own `--cwd` (the stdio server's
    // working directory), and a propagated launch flag with the same long made
    // `--cwd /var mcp add srv -- cmd` write the launch cwd into the server
    // config.
    #[arg(long = "cwd", value_name = "dir", help_heading = "Run options")]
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
    #[arg(
        global = true,
        long = "provider",
        value_name = "name",
        help_heading = "Model options"
    )]
    provider: Option<String>,
    /// Select a model
    #[arg(
        global = true,
        long = "model",
        value_name = "id",
        help_heading = "Model options"
    )]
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
    #[arg(
        global = true,
        long = "continue",
        short = 'c',
        help_heading = "Session options"
    )]
    continue_: bool,
    /// Reopen a saved session: the conversation the terminal UI, or a
    /// client of the ACP surface, starts its agent on. An internal wire no
    /// user spells: it is not in `--help`.
    #[arg(long = "unharnessed-resume", value_name = "path|id", hide = true)]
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
    /// Replace the system prompt's preamble (the REPL contract always stays)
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
    // The help router renders the page (`args::help_request`); the flag stays
    // declared so it is part of the surface and reads as a flag, not a word.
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
/// `unharnessed help me fix this` talks to the agent, and `help` alone does
/// too (there is no `help` verb; `--help` is the flag).
#[derive(Debug, Clone, Subcommand)]
pub(super) enum CliCommand {
    /// Manage user MCP servers
    #[command(
        disable_help_flag = true,
        disable_version_flag = true,
        disable_help_subcommand = true,
        subcommand_required = true,
        arg_required_else_help = false
    )]
    Mcp(McpArgs),
    /// Inspect available models
    #[command(
        disable_help_flag = true,
        disable_version_flag = true,
        disable_help_subcommand = true,
        subcommand_required = true,
        arg_required_else_help = false
    )]
    Model(ModelArgs),
    /// Print a shell completion script
    ///
    /// Declared here so the generated help, completions and man page list it.
    /// The argv is served before parsing (`completions::handle`), which owns
    /// the shell names and their errors.
    Completions {
        /// The shell to write a script for
        #[arg(value_name = "bash|elvish|fish|powershell|zsh")]
        shell: Option<String>,
    },
    /// Print the roff man page
    ///
    /// Declared here so the generated help, completions and man page list it;
    /// served before parsing by `completions::handle`.
    Man,
}

#[derive(Debug, Clone, ClapArgs)]
pub(crate) struct McpArgs {
    #[command(subcommand)]
    pub(super) command: McpCommand,
}

#[derive(Debug, Clone, Subcommand)]
pub(crate) enum McpCommand {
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
pub(crate) struct McpAddArgs {
    /// The server name
    pub(crate) name: String,
    /// An HTTP endpoint (mutually exclusive with a stdio command)
    #[arg(long, value_name = "url")]
    pub(crate) url: Option<String>,
    /// The env var holding the bearer token
    #[arg(long = "bearer-token-env-var", value_name = "env")]
    pub(crate) bearer_token_env_var: Option<String>,
    /// Replace an existing server
    #[arg(long)]
    pub(crate) force: bool,
    /// The stdio server's working directory
    #[arg(long, value_name = "dir")]
    pub(crate) cwd: Option<String>,
    /// A child environment variable, as CHILD=SOURCE (repeatable)
    #[arg(long = "env", value_name = "CHILD=SOURCE")]
    pub(crate) env: Vec<String>,
    /// The stdio command and its arguments, after `--`
    #[arg(last = true, value_name = "command", allow_hyphen_values = true, num_args = 0..)]
    pub(crate) command: Vec<String>,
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
