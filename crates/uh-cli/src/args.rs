//! CLI argument parsing with `clap` v4 derive. `Cli` (below) declares the full
//! argv surface and clap does the real parsing (flag recognition, values, `--`,
//! positionals, unknown/missing-value errors). `parse_args` maps the typed
//! matches onto the legacy `Args`, adding only the argv-index bookkeeping the
//! agent rewrite needs (`global_flags::scan_arg_indices`) and the value
//! validation the TS product performed (`runtimeConfigFromArgs`).

use clap::Parser;
use uh_types::ai::ModelThinkingLevel;

/// Removed built-in tool names that used to exist and now produce an error.
const REMOVED_BUILTIN_TOOL_NAMES: [&str; 5] = ["read", "write", "grep", "find", "ls"];
/// Current built-in tool names reported in tool validation errors.
const BUILTIN_TOOL_NAMES: [&str; 1] = ["ipython"];

/// Marker argv token that re-enables the internal runtime-only flag
/// (`--list-models`) after the public command rewrite.
pub const INTERNAL_RUNTIME_COMMAND_MARKER: &str = "\0unharnessed-runtime-command";

/// Output mode selected by `--mode`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Json,
    Acp,
}

impl Mode {
    pub fn parse(value: &str) -> Option<Mode> {
        match value {
            "json" => Some(Mode::Json),
            "acp" => Some(Mode::Acp),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Mode::Json => "json",
            Mode::Acp => "acp",
        }
    }
}

/// A parse-time diagnostic: warnings are printed, errors also exit 1.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Diagnostic {
    pub is_error: bool,
    pub message: String,
}

impl Diagnostic {
    fn error(message: impl Into<String>) -> Self {
        Diagnostic {
            is_error: true,
            message: message.into(),
        }
    }
}

/// Autonomous gate options, mirroring `runtimeAutonomousConfigFromArgs`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AutonomousGates {
    pub commands: Vec<String>,
    pub max_retries: Option<u32>,
    pub timeout_ms: Option<u64>,
}

/// The autonomous configuration inferred from the CLI flags.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AutonomousConfig {
    pub max_continuations: Option<u32>,
    pub max_turns: Option<u32>,
    pub max_tokens: Option<u64>,
    pub timeout_ms: Option<u64>,
    pub gates: Option<AutonomousGates>,
}

impl AutonomousConfig {
    /// Build the autonomous runtime config from parsed args; `None` when no
    /// autonomous flag was given at all.
    pub fn from_args(args: &Args) -> Option<AutonomousConfig> {
        let has_autonomous_options = args.autonomous
            || args.autonomous_gates.is_some()
            || args.autonomous_gate_retries.is_some()
            || args.autonomous_gate_timeout_ms.is_some()
            || args.autonomous_max_continuations.is_some()
            || args.autonomous_max_turns.is_some()
            || args.autonomous_max_tokens.is_some()
            || args.autonomous_timeout_ms.is_some();
        if !has_autonomous_options {
            return None;
        }
        let has_gate_options = args.autonomous_gates.is_some()
            || args.autonomous_gate_retries.is_some()
            || args.autonomous_gate_timeout_ms.is_some();
        Some(AutonomousConfig {
            max_continuations: args.autonomous_max_continuations,
            max_turns: args.autonomous_max_turns,
            max_tokens: args.autonomous_max_tokens,
            timeout_ms: args.autonomous_timeout_ms,
            gates: has_gate_options.then(|| AutonomousGates {
                commands: args.autonomous_gates.clone().unwrap_or_default(),
                max_retries: args.autonomous_gate_retries,
                timeout_ms: args.autonomous_gate_timeout_ms,
            }),
        })
    }
}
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
struct Cli {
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
    /// Use an API key for this run
    #[arg(long = "api-key", value_name = "key", help_heading = "Model options")]
    api_key: Option<String>,
    /// Set comma-separated models for cycling
    #[arg(
        long = "models",
        value_name = "patterns",
        help_heading = "Model options"
    )]
    models: Option<String>,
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
    /// Allowlist comma-separated tool names
    #[arg(
        long = "tools",
        short = 't',
        value_name = "list",
        help_heading = "Tool and resource options"
    )]
    tools: Option<String>,
    /// Disable all tools by default
    #[arg(long = "no-tools", help_heading = "Tool and resource options")]
    no_tools: bool,
    /// Disable built-in tools by default
    #[arg(long = "no-builtin-tools", help_heading = "Tool and resource options")]
    no_builtin_tools: bool,
    /// Load a skill (repeatable)
    #[arg(
        long = "skill",
        value_name = "path",
        help_heading = "Tool and resource options"
    )]
    skill: Vec<String>,
    /// Disable skill discovery
    #[arg(long = "no-skills", help_heading = "Tool and resource options")]
    no_skills: bool,
    /// Load a prompt template (repeatable)
    #[arg(
        long = "prompt-template",
        value_name = "path",
        help_heading = "Tool and resource options"
    )]
    prompt_template: Vec<String>,
    /// Disable prompt template discovery
    #[arg(
        long = "no-prompt-templates",
        help_heading = "Tool and resource options"
    )]
    no_prompt_templates: bool,
    /// Disable AGENTS.md and CLAUDE.md discovery
    #[arg(long = "no-context-files", help_heading = "Tool and resource options")]
    no_context_files: bool,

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

/// Multi-character single-dash flags clap cannot declare as shorts; normalized
/// to their long form (same token position) before parsing.
const MULTI_CHAR_SHORTS: [(&str, &str); 5] = [
    ("-nt", "--no-tools"),
    ("-nbt", "--no-builtin-tools"),
    ("-ns", "--no-skills"),
    ("-np", "--no-prompt-templates"),
    ("-nc", "--no-context-files"),
];

/// Parsed CLI arguments, mirroring `Args` in `cli/args.ts`.
#[derive(Debug, Clone, Default)]
#[allow(clippy::struct_excessive_bools)] // the TS `Args` surface mirrored verbatim
pub struct Args {
    pub provider: Option<String>,
    pub model: Option<String>,
    pub api_key: Option<String>,
    pub cwd: Option<String>,
    pub system_prompt: Option<String>,
    pub append_system_prompt: Vec<String>,
    pub thinking: Option<ModelThinkingLevel>,
    pub continue_: bool,
    /// `true` when `--resume` was given without a selector.
    pub resume_bare: bool,
    /// The `--resume` value.
    pub resume: Option<String>,
    pub help: bool,
    pub version: bool,
    pub mode: Option<Mode>,
    pub no_session: bool,
    pub fork: Option<String>,
    pub session_dir: Option<String>,
    pub models: Option<Vec<String>>,
    pub tools: Option<Vec<String>>,
    pub no_tools: bool,
    pub no_builtin_tools: bool,
    pub print: bool,
    pub no_skills: bool,
    pub skills: Vec<String>,
    pub prompt_templates: Vec<String>,
    pub no_prompt_templates: bool,
    pub no_context_files: bool,
    pub autonomous: bool,
    pub autonomous_gates: Option<Vec<String>>,
    pub autonomous_gate_retries: Option<u32>,
    pub autonomous_gate_timeout_ms: Option<u64>,
    pub autonomous_max_continuations: Option<u32>,
    pub autonomous_max_turns: Option<u32>,
    pub autonomous_max_tokens: Option<u64>,
    pub autonomous_timeout_ms: Option<u64>,
    /// `--background-wait-ms`: how long `-p` waits for pending wakes.
    pub background_wait_ms: Option<u64>,
    pub goal: Option<String>,
    pub goal_token_budget: Option<u32>,
    /// The `--list-models` tri-state (None = absent, Some(None) = bare,
    /// Some(Some(x)) = with a value).
    #[allow(clippy::option_option)]
    pub list_models: Option<Option<String>>,
    pub offline: bool,
    pub verbose: bool,
    pub messages: Vec<String>,
    #[allow(clippy::struct_field_names)]
    pub file_args: Vec<String>,
    /// Where the messages and `@file` arguments stand among the arguments
    /// parsed, and the `--` before them.
    pub positional: Vec<usize>,
    /// Where the arguments that choose the conversation stand.
    pub selecting: Vec<usize>,
    pub unsaved: Vec<usize>,
    pub diagnostics: Vec<Diagnostic>,
}

impl Args {
    /// True when `--resume` appeared.
    pub fn has_resume(&self) -> bool {
        self.resume_bare || self.resume.is_some()
    }
}

fn parse_positive_u32(value: &str, flag: &str, diagnostics: &mut Vec<Diagnostic>) -> Option<u32> {
    match value.trim().parse::<i128>() {
        Ok(parsed) if parsed > 0 && parsed <= i128::from(u32::MAX) => u32::try_from(parsed).ok(),
        _ => {
            diagnostics.push(Diagnostic::error(format!(
                "{flag} must be a positive integer between 1 and u32::MAX (4294967295)"
            )));
            None
        }
    }
}

fn parse_positive_u64(value: &str, flag: &str, diagnostics: &mut Vec<Diagnostic>) -> Option<u64> {
    match value.trim().parse::<i128>() {
        Ok(parsed) if parsed > 0 && parsed <= i128::from(u64::MAX) => u64::try_from(parsed).ok(),
        _ => {
            diagnostics.push(Diagnostic::error(format!(
                "{flag} must be a positive integer between 1 and u64::MAX (18446744073709551615)"
            )));
            None
        }
    }
}

fn parse_u64(value: &str, flag: &str, diagnostics: &mut Vec<Diagnostic>) -> Option<u64> {
    let parsed = value.trim().parse::<u64>().ok();
    if parsed.is_none() {
        diagnostics.push(Diagnostic::error(format!(
            "{flag} must be an integer between 0 and u64::MAX (18446744073709551615)"
        )));
    }
    parsed
}

/// Translate a clap parse error into the legacy single diagnostic text.
fn translate_error(error: &clap::Error) -> Diagnostic {
    use clap::error::{ContextKind, ErrorKind};
    // The offending flag spelling, when clap recorded one (e.g. `--print`).
    let invalid_arg = || {
        error
            .get(ContextKind::InvalidArg)
            .and_then(|value| match value {
                // clap records `--mode <text|json|acp>`; the TS product named only
                // the flag, so keep the part before the first space.
                clap::error::ContextValue::String(text) => {
                    Some(text.split(' ').next().unwrap_or(text).to_string())
                }
                _ => None,
            })
    };
    let message = match error.kind() {
        // Unknown flag/subcommand, or a value given to a flag that takes none
        // (`--print=1`): the TS product reported the whole token as unknown.
        ErrorKind::UnknownArgument | ErrorKind::InvalidSubcommand | ErrorKind::TooManyValues => {
            format!("Unknown option: {}", invalid_arg().unwrap_or_default())
        }
        _ => {
            let text = error.to_string();
            if text.contains("a value is required") || text.contains("requires a value") {
                format!("{} requires a value", invalid_arg().unwrap_or_default())
            } else {
                // Never leak clap's multi-line usage block: keep the first line.
                text.lines().next().unwrap_or_default().to_string()
            }
        }
    };
    Diagnostic::error(message)
}

/// Parse the CLI arguments with clap. The flag surface and value tokenizing are
/// clap's; the argv-index bookkeeping (for the agent rewrite) comes from
/// `global_flags::scan_arg_indices`, and the value validation mirrors the TS
/// product's `runtimeConfigFromArgs` checks.
pub fn parse_args(args: &[String]) -> Args {
    let internal = args.first().map(String::as_str) == Some(INTERNAL_RUNTIME_COMMAND_MARKER);
    let raw: Vec<String> = if internal {
        args[1..].to_vec()
    } else {
        args.to_vec()
    };
    // Normalize multi-character short flags to their long form, in place.
    // clap treats the first iterator element as the binary name, so prepend a
    // dummy one (the real argv carries none: `main` already skipped argv[0]).
    let mut normalized: Vec<String> = vec!["unharnessed".to_string()];
    normalized.extend(raw.iter().map(|arg| {
        MULTI_CHAR_SHORTS
            .iter()
            .find(|(short, _)| short == arg)
            .map_or_else(|| arg.clone(), |(_, long)| (*long).to_string())
    }));

    let mut result = Args::default();
    let indices = crate::global_flags::scan_arg_indices(args);
    result.positional = indices.positional;
    result.selecting = indices.selecting;
    result.unsaved = indices.unsaved;
    result.resume_bare = indices.resume_bare;
    result.resume = indices.resume;
    result.messages = indices.messages;
    result.file_args = indices.file_args;
    let bare_dash = indices.bare_dash;

    let command = <Cli as clap::CommandFactory>::command();
    let matches = match command.try_get_matches_from(normalized.iter()) {
        Ok(matches) => matches,
        Err(error) => {
            result.diagnostics.push(translate_error(&error));
            return finish(result);
        }
    };

    result.print = matches.get_flag("print");
    result.offline = matches.get_flag("offline");
    result.verbose = matches.get_flag("verbose");
    result.continue_ = matches.get_flag("continue_");
    result.no_session = matches.get_flag("no_session");
    result.no_tools = matches.get_flag("no_tools");
    result.no_builtin_tools = matches.get_flag("no_builtin_tools");
    result.no_skills = matches.get_flag("no_skills");
    result.no_prompt_templates = matches.get_flag("no_prompt_templates");
    result.no_context_files = matches.get_flag("no_context_files");
    result.autonomous = matches.get_flag("autonomous");
    result.version = matches.get_flag("version");
    result.help = matches.get_flag("help");

    result.provider = matches.get_one::<String>("provider").cloned();
    result.model = matches.get_one::<String>("model").cloned();
    result.api_key = matches.get_one::<String>("api_key").cloned();
    result.cwd = matches.get_one::<String>("cwd").cloned();
    result.session_dir = matches.get_one::<String>("session_dir").cloned();
    result.fork = matches.get_one::<String>("fork").cloned();
    result.system_prompt = matches.get_one::<String>("system_prompt").cloned();
    result.append_system_prompt = matches
        .get_many::<String>("append_system_prompt")
        .map(|values| values.cloned().collect())
        .unwrap_or_default();
    result.skills = matches
        .get_many::<String>("skill")
        .map(|values| values.cloned().collect())
        .unwrap_or_default();
    result.prompt_templates = matches
        .get_many::<String>("prompt_template")
        .map(|values| values.cloned().collect())
        .unwrap_or_default();

    // `--resume`/`-r`: a bare flag (or empty value) is `resume_bare`.
    // `--list-models`: only meaningful after the internal command rewrite.
    if let Some(search) = matches.get_one::<String>("list_models") {
        if internal {
            result.list_models = Some(if search.is_empty() {
                None
            } else {
                Some(search.clone())
            });
        } else {
            result.diagnostics.push(Diagnostic::error(
                "--list-models was removed. Use \"unharnessed model list [search]\".",
            ));
        }
    } else if matches.indices_of("list_models").is_some() {
        if internal {
            result.list_models = Some(None);
        } else {
            result.diagnostics.push(Diagnostic::error(
                "--list-models was removed. Use \"unharnessed model list [search]\".",
            ));
        }
    }

    if let Some(value) = matches.get_one::<String>("mode") {
        if let Some(mode) = Mode::parse(value) {
            result.mode = Some(mode);
        } else {
            result.diagnostics.push(Diagnostic::error(format!(
                "Invalid --mode \"{value}\". Valid values: json, acp"
            )));
        }
    }
    if let Some(value) = matches.get_one::<String>("thinking") {
        if let Some(level) = uh_types::ai::thinking_level_from_str(value) {
            result.thinking = Some(level);
        } else {
            result.diagnostics.push(Diagnostic::error(format!(
                "Invalid thinking level \"{value}\". Valid values: {}",
                uh_types::ai::EXTENDED_THINKING_LEVELS
                    .iter()
                    .map(|level| level.wire_name())
                    .collect::<Vec<_>>()
                    .join(", ")
            )));
        }
    }
    if let Some(value) = matches.get_one::<String>("models") {
        result.models = Some(
            value
                .split(',')
                .map(str::trim)
                .map(str::to_string)
                .collect(),
        );
    }
    if let Some(value) = matches.get_one::<String>("tools") {
        let tools: Vec<String> = value
            .split(',')
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .map(str::to_string)
            .collect();
        let removed: Vec<&str> = tools
            .iter()
            .filter(|name| REMOVED_BUILTIN_TOOL_NAMES.contains(&name.as_str()))
            .map(String::as_str)
            .collect();
        if !removed.is_empty() {
            result.diagnostics.push(Diagnostic::error(format!(
                "Unknown built-in tool(s): {}. Available built-in tools: {}",
                removed.join(", "),
                BUILTIN_TOOL_NAMES.join(", ")
            )));
        }
        result.tools = Some(tools);
    }
    if let Some(value) = matches.get_one::<String>("background_wait_ms") {
        result.background_wait_ms =
            parse_u64(value, "--background-wait-ms", &mut result.diagnostics);
    }
    if let Some(value) = matches.get_one::<String>("goal") {
        if value.trim().is_empty() {
            result
                .diagnostics
                .push(Diagnostic::error("--goal requires a non-empty objective"));
        } else {
            result.goal = Some(value.clone());
        }
    }
    if let Some(value) = matches.get_one::<String>("goal_token_budget") {
        result.goal_token_budget =
            parse_positive_u32(value, "--goal-token-budget", &mut result.diagnostics);
    }

    // Autonomous numeric flags (each also flips `autonomous` on).
    macro_rules! autonomous_u32 {
        ($id:literal, $flag:literal, $field:ident) => {
            if let Some(value) = matches.get_one::<String>($id) {
                result.autonomous = true;
                result.$field = parse_positive_u32(value, $flag, &mut result.diagnostics);
            }
        };
    }
    macro_rules! autonomous_u64 {
        ($id:literal, $flag:literal, $field:ident) => {
            if let Some(value) = matches.get_one::<String>($id) {
                result.autonomous = true;
                result.$field = parse_positive_u64(value, $flag, &mut result.diagnostics);
            }
        };
    }
    autonomous_u32!(
        "autonomous_gate_retries",
        "--autonomous-gate-retries",
        autonomous_gate_retries
    );
    autonomous_u64!(
        "autonomous_gate_timeout_ms",
        "--autonomous-gate-timeout-ms",
        autonomous_gate_timeout_ms
    );
    autonomous_u32!(
        "autonomous_max_continuations",
        "--autonomous-max-continuations",
        autonomous_max_continuations
    );
    autonomous_u32!(
        "autonomous_max_turns",
        "--autonomous-max-turns",
        autonomous_max_turns
    );
    autonomous_u64!(
        "autonomous_max_tokens",
        "--autonomous-max-tokens",
        autonomous_max_tokens
    );
    autonomous_u64!(
        "autonomous_timeout_ms",
        "--autonomous-timeout-ms",
        autonomous_timeout_ms
    );
    if let Some(values) = matches.get_many::<String>("autonomous_gate") {
        result.autonomous = true;
        result.autonomous_gates = Some(values.cloned().collect());
    }

    if bare_dash {
        result
            .diagnostics
            .push(Diagnostic::error("Unknown option: -"));
    }

    finish(result)
}

fn finish(mut result: Args) -> Args {
    if result.goal_token_budget.is_some() && result.goal.is_none() {
        result
            .diagnostics
            .push(Diagnostic::error("--goal-token-budget requires --goal"));
    }
    tracing::debug!(
        target: "harness.cli",
        event = "cli_args",
        mode = result.mode.map_or("auto", Mode::as_str),
        help = result.help,
        version = result.version,
        print = result.print,
        continue_ = result.continue_,
        resume = result.has_resume(),
        no_session = result.no_session,
        no_tools = result.no_tools,
        no_skills = result.no_skills,
        verbose = result.verbose,
        offline = result.offline,
        list_models = result.list_models.is_some(),
        goal = result.goal.is_some(),
        autonomous = result.autonomous,
        messages = result.messages.len(),
        file_args = result.file_args.len(),
        diagnostics = result.diagnostics.len(),
    );
    result
}

/// The conversation an agent process is started on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentOn {
    Launch,
    New,
    Saved,
}

/// The arguments of the agent process a client starts for this launch.
#[must_use]
pub fn agent_args(args: &[String], parsed: &Args, on: AgentOn) -> Vec<String> {
    let internal = args.first().map(String::as_str) == Some(INTERNAL_RUNTIME_COMMAND_MARKER);
    let on = match on {
        AgentOn::Launch if parsed.resume_bare => AgentOn::New,
        on => on,
    };
    let dropped = |index: &usize| {
        parsed.positional.contains(index)
            || (on != AgentOn::Launch && parsed.selecting.contains(index))
            || (on == AgentOn::Saved && parsed.unsaved.contains(index))
    };
    let mut out: Vec<String> = args
        .iter()
        .enumerate()
        .skip(usize::from(internal))
        .filter(|(index, _)| !dropped(index))
        .map(|(_, arg)| arg.clone())
        .collect();
    out.extend(["--mode".to_string(), "acp".to_string()]);
    out
}

/// Metadata about a single declared flag, derived from the clap `Cli` surface.
pub struct FlagMeta {
    /// The canonical long flag, e.g. `--model`.
    pub long: String,
    /// Short aliases, e.g. `t` (the leading dash is added by callers).
    pub shorts: Vec<char>,
    /// True when the flag consumes a separate value token.
    pub takes_value: bool,
}

/// Every declared flag, derived once from the clap `Cli` command metadata.
/// `global_flags` and `command_registry` read their flag lists from here so
/// the argv surface is declared in exactly one place (`Cli`).
pub fn declared_flags() -> Vec<FlagMeta> {
    use clap::CommandFactory;
    let command = Cli::command();
    command
        .get_arguments()
        .filter(|arg| {
            arg.get_long().is_some()
                || arg
                    .get_short_and_visible_aliases()
                    .is_some_and(|v| !v.is_empty())
        })
        .map(|arg| {
            let mut shorts: Vec<char> = Vec::new();
            if let Some(short) = arg.get_short() {
                shorts.push(short);
            }
            shorts.extend(arg.get_visible_short_aliases().unwrap_or_default());
            FlagMeta {
                long: arg.get_long().map_or_else(String::new, str::to_string),
                shorts,
                takes_value: arg.get_action().takes_values(),
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Args {
        let args: Vec<String> = args.iter().map(std::string::ToString::to_string).collect();
        parse_args(&args)
    }

    fn last_error(args: &Args) -> &str {
        args.diagnostics
            .iter()
            .rev()
            .find(|d| d.is_error)
            .map(|d| d.message.as_str())
            .unwrap_or_default()
    }

    /// The agent's arguments, and what the agent then reads in them.
    fn for_agent(args: &[&str]) -> (Vec<String>, Args) {
        let args: Vec<String> = args.iter().map(std::string::ToString::to_string).collect();
        let out = agent_args(&args, &parse_args(&args), AgentOn::Launch);
        let read = parse_args(&out);
        (out, read)
    }

    /// The agent's arguments for another conversation than the launch's.
    fn for_agent_on(args: &[&str], on: AgentOn) -> Vec<String> {
        let args: Vec<String> = args.iter().map(std::string::ToString::to_string).collect();
        agent_args(&args, &parse_args(&args), on)
    }

    // How an agent started on another conversation could open the wrong
    // one: what chose the launch's stays, and wins over the one named; its
    // value stays alone and becomes a message (refused in ACP mode);
    // `--resume` alone stays and the agent, which cannot ask, refuses to
    // start; `--resume=<id>` is not seen as a choice; an option that
    // follows `--resume` alone goes with it; `--no-session` stays on a
    // saved conversation, which then does not open, or goes from a new
    // one, which is then saved against the launch's word.
    #[test]
    fn agent_args_for_another_conversation_drop_what_chose_the_first() {
        let launch = ["--model", "gpt-5", "--resume", "abc", "--no-session", "hi"];
        assert_eq!(
            for_agent_on(&launch, AgentOn::New),
            ["--model", "gpt-5", "--no-session", "--mode", "acp"]
        );
        assert_eq!(
            for_agent_on(&launch, AgentOn::Saved),
            ["--model", "gpt-5", "--mode", "acp"]
        );
        assert_eq!(
            for_agent_on(&launch, AgentOn::Launch),
            [
                "--model",
                "gpt-5",
                "--resume",
                "abc",
                "--no-session",
                "--mode",
                "acp"
            ]
        );

        for chose in [
            &["-c"][..],
            &["--continue"],
            &["--resume=abc"],
            &["-r", "abc"],
            &["--fork", "abc"],
            &["--resume", ""],
        ] {
            let launch = [chose, &["--verbose"]].concat();
            for on in [AgentOn::New, AgentOn::Saved] {
                assert_eq!(
                    for_agent_on(&launch, on),
                    ["--verbose", "--mode", "acp"],
                    "{chose:?}"
                );
            }
        }

        // `--resume` alone leaves the choice to the user: the first agent
        // starts on a new conversation, and the option after it stays.
        for on in [AgentOn::Launch, AgentOn::New, AgentOn::Saved] {
            assert_eq!(
                for_agent_on(&["--resume", "--verbose"], on),
                ["--verbose", "--mode", "acp"]
            );
        }
        assert_eq!(for_agent_on(&["-r"], AgentOn::Launch), ["--mode", "acp"]);
    }

    // How the agent the terminal UI starts could get the wrong launch: a
    // message or an `@file` reaches it (it refuses `@file` in ACP mode); a
    // message after `--` that looks like an option becomes that option; an
    // option's value that looks like a message goes with the messages, and
    // the option takes the next argument; the launch's own `--mode` wins
    // over `acp`; the `--` stays and `--mode acp` becomes a message; the
    // internal marker, which no process can be started with, stays first.
    #[test]
    fn agent_args_keep_the_options_and_drop_what_the_client_sends() {
        let (out, read) = for_agent(&["--model", "gpt-5", "hello", "@notes.md", "--no-session"]);
        assert_eq!(out, ["--model", "gpt-5", "--no-session", "--mode", "acp"]);
        assert_eq!(read.model.as_deref(), Some("gpt-5"));
        assert!(read.messages.is_empty() && read.file_args.is_empty() && read.no_session);
        assert_eq!(read.mode, Some(Mode::Acp));

        // A message after `--` that looks like an option stays a message.
        let (out, read) = for_agent(&["-c", "--", "--no-session", "@not-a-file"]);
        assert_eq!(out, ["-c", "--mode", "acp"]);
        assert!(read.continue_ && !read.no_session && read.file_args.is_empty());
        assert_eq!(read.mode, Some(Mode::Acp));

        // A value stays with its option, whatever it looks like.
        let (out, read) = for_agent(&[
            "--system-prompt",
            "be brief",
            "--resume",
            "abc",
            "fix the tests",
            "--append-system-prompt",
            "--not-an-option",
        ]);
        assert_eq!(read.system_prompt.as_deref(), Some("be brief"));
        assert_eq!(read.resume.as_deref(), Some("abc"));
        assert_eq!(read.append_system_prompt, ["--not-an-option"]);
        assert!(read.messages.is_empty() && !out.contains(&"fix the tests".to_string()));

        // The launch's own mode does not win over the agent's.
        let (_, read) = for_agent(&["--mode", "json", "hello"]);
        assert_eq!(read.mode, Some(Mode::Acp));

        // The internal marker is not an argument a process can be started with.
        let (out, _) = for_agent(&[INTERNAL_RUNTIME_COMMAND_MARKER, "--verbose", "hello"]);
        assert_eq!(out, ["--verbose", "--mode", "acp"]);
    }

    #[test]
    fn unknown_short_option_is_an_error() {
        let parsed = parse(&["-x"]);
        assert_eq!(last_error(&parsed), "Unknown option: -x");
    }

    #[test]
    fn unknown_long_flag_is_an_error() {
        let parsed = parse(&["--bogus-flag"]);
        assert_eq!(last_error(&parsed), "Unknown option: --bogus-flag");
        let parsed = parse(&["--bogus-flag", "value"]);
        assert_eq!(last_error(&parsed), "Unknown option: --bogus-flag");
    }

    #[test]
    fn print_consumes_next_message() {
        let parsed = parse(&["-p", "hello", "world"]);
        assert!(parsed.print);
        assert_eq!(parsed.messages, vec!["hello", "world"]);
    }

    #[test]
    fn resume_accepts_selector_bare_and_equals() {
        assert_eq!(parse(&["-r", "abc"]).resume.as_deref(), Some("abc"));
        assert!(parse(&["--resume", "--verbose"]).resume_bare);
        assert_eq!(parse(&["--resume=abc"]).resume.as_deref(), Some("abc"));
        assert!(parse(&["--resume="]).resume_bare);
        // A selector starting with - or @ stays bare.
        assert!(parse(&["-r", "-x"]).resume_bare);
    }

    #[test]
    fn end_of_options_marker() {
        let parsed = parse(&["--", "-x", "--mode"]);
        assert_eq!(parsed.messages, vec!["-x", "--mode"]);
    }

    #[test]
    fn goal_budget_requires_goal() {
        let parsed = parse(&["--goal-token-budget", "5"]);
        assert_eq!(last_error(&parsed), "--goal-token-budget requires --goal");
    }

    #[test]
    fn positive_int_rejects_zero_and_text() {
        let parsed = parse(&["--autonomous-max-turns", "0"]);
        assert_eq!(
            last_error(&parsed),
            "--autonomous-max-turns must be a positive integer between 1 and u32::MAX (4294967295)"
        );
        let parsed = parse(&["--autonomous-max-turns", "abc"]);
        assert_eq!(
            last_error(&parsed),
            "--autonomous-max-turns must be a positive integer between 1 and u32::MAX (4294967295)"
        );
    }

    #[test]
    fn positive_int_rejects_past_the_field_range() {
        // 2**32: the u32 flags reject it out loud instead of silently
        // truncating into the flag's u32 field.
        let parsed = parse(&["--autonomous-max-turns", "4294967296"]);
        assert_eq!(
            last_error(&parsed),
            "--autonomous-max-turns must be a positive integer between 1 and u32::MAX (4294967295)"
        );
        // The u64 flags accept the same value.
        let parsed = parse(&["--autonomous-timeout-ms", "4294967296"]);
        assert_eq!(parsed.autonomous_timeout_ms, Some(4_294_967_296));
    }

    // New clap-parsing paths (cases drawn from the review failure list): the
    // value tokenizing is clap's, so these guard the mapping onto `Args`.
    #[test]
    fn clap_value_forms_and_multi_char_shorts() {
        // `--flag=value` is accepted and mapped.
        assert_eq!(
            parse(&["--model=gpt-5", "hi"]).model.as_deref(),
            Some("gpt-5")
        );
        // A value given to a boolean flag is an unknown option, not a clap dump.
        assert_eq!(
            last_error(&parse(&["--print=1"])),
            "Unknown option: --print"
        );
        // Multi-character short flags are recognized, not positionals.
        let parsed = parse(&["-nt", "-ns", "hello"]);
        assert!(parsed.no_tools && parsed.no_skills);
        assert_eq!(parsed.messages, ["hello"]);
    }

    #[test]
    fn bare_dash_is_unknown_option() {
        assert_eq!(last_error(&parse(&["-"])), "Unknown option: -");
    }

    #[test]
    fn list_models_bare_outside_internal_is_removed() {
        let parsed = parse(&["--list-models"]);
        assert_eq!(
            last_error(&parsed),
            "--list-models was removed. Use \"unharnessed model list [search]\"."
        );
    }

    #[test]
    fn at_file_after_separator_is_a_message() {
        let parsed = parse(&["--", "@foo"]);
        assert!(parsed.file_args.is_empty());
        assert_eq!(parsed.messages, ["@foo"]);
    }

    #[test]
    fn resume_does_not_consume_an_at_file_as_selector() {
        let parsed = parse(&["--resume", "@x"]);
        assert!(parsed.resume_bare);
        assert_eq!(parsed.file_args, ["x"]);
    }

    // Fixes from the wave-2 review: value flags consume an `@file` value,
    // `--fork=<id>` is a conversation selector, a free-form flag rejects a
    // `--`-prefixed value, and the value_name is stripped from diagnostics.
    #[test]
    fn value_flag_consumes_at_value_and_fork_equals_selects() {
        let parsed = parse(&["--model", "@x", "hi"]);
        assert_eq!(parsed.model.as_deref(), Some("@x"));
        assert!(parsed.file_args.is_empty());
        // `--fork=<id>` is a selecting argument (dropped for New/Saved).
        let launch = ["--fork=abc", "--verbose"];
        let args: Vec<String> = launch.iter().map(|s| s.to_string()).collect();
        let out = agent_args(&args, &parse_args(&args), AgentOn::New);
        assert_eq!(out, ["--verbose", "--mode", "acp"]);
    }

    #[test]
    fn requires_value_names_only_the_flag() {
        assert_eq!(last_error(&parse(&["--mode"])), "--mode requires a value");
    }
}
