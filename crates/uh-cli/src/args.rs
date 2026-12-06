//! CLI argument parsing with `clap` v4 derive. `Cli` (in the `cli` submodule)
//! declares the full argv surface and clap does the real parsing (flag recognition, values, `--`,
//! positionals, unknown/missing-value errors). `parse_args` maps the typed
//! matches onto the legacy `Args`, adding only the argv-index bookkeeping the
//! agent rewrite needs (`global_flags::scan_arg_indices`) and the value
//! validation the TS product performed (`runtimeConfigFromArgs`).

use uh_types::ai::ModelThinkingLevel;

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
// The clap derive declaration of the argv surface (the flag list, arity
// and help grouping) lives in the child module; `parse_args` and
// `declared_flags` reach it through the `Cli` alias below.
mod cli;
use cli::Cli;

#[cfg(test)]
mod tests;

/// Parsed CLI arguments, mirroring `Args` in `cli/args.ts`.
#[derive(Debug, Clone, Default)]
#[allow(clippy::struct_excessive_bools)] // the TS `Args` surface mirrored verbatim
pub struct Args {
    // ---- Boolean flags (grouped; the clap `Cli` declaration is the source) ----
    pub continue_: bool,
    pub help: bool,
    pub version: bool,
    pub no_session: bool,
    pub print: bool,
    pub autonomous: bool,
    pub offline: bool,
    pub verbose: bool,
    /// `true` when `--resume` was given without a selector.
    pub resume_bare: bool,
    // ---- Value and list options ----
    pub provider: Option<String>,
    pub model: Option<String>,
    pub cwd: Option<String>,
    pub system_prompt: Option<String>,
    pub append_system_prompt: Vec<String>,
    pub thinking: Option<ModelThinkingLevel>,
    /// The `--resume` value.
    pub resume: Option<String>,
    pub mode: Option<Mode>,
    pub fork: Option<String>,
    pub session_dir: Option<String>,
    pub skills: Vec<String>,
    pub prompt_templates: Vec<String>,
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
                clap::error::ContextValue::String(text) => Some(
                    text.split_once(' ')
                        .map_or(text.as_str(), |(head, _)| head)
                        .to_string(),
                ),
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
    // clap treats the first iterator element as the binary name, so prepend a
    // dummy one (the real argv carries none: `main` already skipped argv[0]).
    let normalized: Vec<String> = std::iter::once("unharnessed".to_string())
        .chain(args.iter().skip(usize::from(internal)).cloned())
        .collect();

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
    result.autonomous = matches.get_flag("autonomous");
    result.version = matches.get_flag("version");
    result.help = matches.get_flag("help");

    result.provider = matches.get_one::<String>("provider").cloned();
    result.model = matches.get_one::<String>("model").cloned();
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
