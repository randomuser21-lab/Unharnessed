//! CLI argument parsing with `clap` v4 derive. `Cli` (in the `cli` submodule)
//! declares the full argv surface and clap does the real parsing (flag recognition, values, `--`,
//! positionals, unknown/missing-value errors). `parse_args` maps the typed
//! matches onto the legacy `Args`, adding only the argv-index bookkeeping the
//! agent rewrite needs (`global_flags::scan_arg_indices`) and the value
//! validation the TS product performed (`runtimeConfigFromArgs`).

use uh_types::ai::ModelThinkingLevel;

/// Marker argv token that opens the internal runtime-only argv the public
/// command rewrite builds (`model list` -> marker + [`LIST_MODELS_VERB`]).
pub const INTERNAL_RUNTIME_COMMAND_MARKER: &str = "\0unharnessed-runtime-command";

/// The runtime-only verb the `model list` rewrite emits behind the marker.
/// It is not an option: nothing a user types spells it.
pub const LIST_MODELS_VERB: &str = "list-models";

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

    /// `--background-wait-ms`: how long `-p` waits for pending wakes.
    pub background_wait_ms: Option<u64>,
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
    /// The `mcp` subcommand, when clap parsed one.
    pub mcp: Option<crate::mcp_command::McpInvocation>,
}

impl Args {
    /// True when `--resume` appeared.
    pub fn has_resume(&self) -> bool {
        self.resume_bare || self.resume.is_some()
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
                // clap records `--mode <json|acp>`; the TS product named only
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
        // A word clap could not place under a command it does own: name it as a
        // command, not as an option it never was.
        ErrorKind::InvalidSubcommand => format!(
            "Unknown command: {}",
            context_string(error, ContextKind::InvalidSubcommand).unwrap_or_default()
        ),
        // Missing subcommand under a known command (`unharnessed mcp`): the
        // usage line, not clap's about text.
        ErrorKind::MissingSubcommand | ErrorKind::DisplayHelpOnMissingArgumentOrSubcommand => {
            "A command is required: add, list, get, remove".to_string()
        }
        // clap lists the missing arguments on the lines after "not provided:".
        ErrorKind::MissingRequiredArgument => {
            let text = error.to_string();
            let name = text
                .lines()
                .skip_while(|line| !line.contains("not provided"))
                .nth(1)
                .map(str::trim)
                .filter(|line| !line.is_empty() && !line.starts_with("Usage"))
                .unwrap_or_default();
            if name.is_empty() {
                "A required argument is missing".to_string()
            } else {
                format!("Missing required argument: {name}")
            }
        }
        // Unknown flag, or a value given to a flag that takes none
        // (`--print=1`): the TS product reported the whole token as unknown.
        ErrorKind::UnknownArgument | ErrorKind::TooManyValues => {
            format!("Unknown option: {}", invalid_arg().unwrap_or_default())
        }
        _ => {
            let text = error.to_string();
            if text.contains("a value is required") || text.contains("requires a value") {
                format!("{} requires a value", invalid_arg().unwrap_or_default())
            } else {
                // Never leak clap's multi-line usage block: keep the first line,
                // without clap's own `error: ` prefix (this crate prints its own).
                let first = text.lines().next().unwrap_or_default();
                first.strip_prefix("error: ").unwrap_or(first).to_string()
            }
        }
    };
    Diagnostic::error(message)
}

/// One of clap's recorded error contexts, as text.
fn context_string(error: &clap::Error, kind: clap::error::ContextKind) -> Option<String> {
    match error.get(kind) {
        Some(clap::error::ContextValue::String(text)) => Some(text.clone()),
        _ => None,
    }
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
    // The `model list` rewrite reaches the runtime as the marker plus the
    // runtime-only verb; the operand after it is the search term.
    if internal && result.messages.first().map(String::as_str) == Some(LIST_MODELS_VERB) {
        result.messages.remove(0);
        let search = result
            .messages
            .first()
            .cloned()
            .filter(|text| !text.is_empty());
        if search.is_some() {
            result.messages.remove(0);
        }
        result.list_models = Some(search);
    }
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

    if let Some(("mcp", sub)) = matches.subcommand() {
        match crate::mcp_command::McpInvocation::from_matches(sub) {
            Ok(invocation) => result.mcp = Some(invocation),
            Err(error) => result.diagnostics.push(Diagnostic::error(error.to_string())),
        }
    }
    result.print = matches.get_flag("print");
    result.continue_ = matches.get_flag("continue_");
    result.no_session = matches.get_flag("no_session");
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
        .map_or_default(|values| values.cloned().collect());

    // `--resume`/`-r`: a bare flag (or empty value) is `resume_bare`.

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

    if bare_dash {
        result
            .diagnostics
            .push(Diagnostic::error("Unknown option: -"));
    }

    finish(result)
}

fn finish(result: Args) -> Args {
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
        list_models = result.list_models.is_some(),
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
