//! CLI argument parsing with `clap` v4 derive. `Cli` (in the `cli` submodule)
//! declares the full argv surface and clap does the real parsing (flag recognition, values, `--`,
//! positionals, unknown/missing-value errors). `parse_args` maps the typed
//! matches onto the legacy `Args`, adding only the argv-index bookkeeping the
//! agent rewrite needs (`global_flags::scan_arg_indices`) and the value
//! validation the TS product performed (`runtimeConfigFromArgs`).

use uh_types::ai::ModelThinkingLevel;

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
    // clap treats the first iterator element as the binary name, so prepend a
    // dummy one (the real argv carries none: `main` already skipped argv[0]).
    // A bare `--resume`/`-r` never takes an `@file` or another option as its
    // selector: hand clap the bare form so those tokens stay positionals.
    let mut given: Vec<String> = Vec::with_capacity(args.len());
    let mut index = 0;
    while index < args.len() {
        let arg = &args[index];
        let usable = args
            .get(index + 1)
            .is_some_and(|next| !next.is_empty() && !next.starts_with('-') && !next.starts_with('@'));
        if (arg == "--resume" || arg == "-r") && !usable {
            given.push(format!("{arg}="));
        } else {
            given.push(arg.clone());
        }
        index += 1;
    }
    let normalized: Vec<String> = std::iter::once("unharnessed".to_string())
        .chain(given)
        .collect();

    let mut result = Args::default();
    (result.resume, result.resume_bare) = resume_from_argv(args);
    let command = <Cli as clap::CommandFactory>::command();
    let matches = match command.try_get_matches_from(normalized.iter()) {
        Ok(matches) => matches,
        Err(error) => {
            result.diagnostics.push(translate_error(&error));
            return finish(result);
        }
    };

    // clap reports where each positional landed in the argv it parsed; the
    // `--` separator it consumed is the only thing it does not report, so it
    // is read once from the raw args.
    let separator = args.iter().position(|arg| arg == "--");
    if let (Some(positions), Some(values)) = (
        matches.indices_of("positional"),
        matches.get_many::<String>("positional"),
    ) {
        for (raw, value) in positions.zip(values) {
            let after_separator = separator.is_some_and(|sep| raw > sep);
            if !after_separator && value.starts_with('@') && value.len() > 1 {
                result.file_args.push(value[1..].to_string());
            } else {
                result.messages.push(value.clone());
            }
        }
    }
    let bare_dash = result.messages.iter().any(|message| message == "-");

    // A matched subcommand is not a message: its words belong to clap.
    if matches.subcommand().is_some() {
        result.messages.clear();
        result.file_args.clear();
    }
    match matches.subcommand() {
        Some(("mcp", sub)) => match crate::mcp_command::McpInvocation::from_matches(sub) {
            Ok(invocation) => result.mcp = Some(invocation),
            Err(error) => result.diagnostics.push(Diagnostic::error(error.to_string())),
        },
        Some(("model", sub)) => {
            if let Some(("list", list)) = sub.subcommand() {
                result.list_models = Some(
                    list.get_one::<String>("search")
                        .cloned()
                        .filter(|text| !text.is_empty()),
                );
            }
        }
        _ => {}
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

fn push_value(out: &mut Vec<String>, flag: &str, given: Option<&String>) {
    if let Some(given) = given {
        out.push(flag.to_string());
        out.push(given.clone());
    }
}

/// The arguments of the agent process a client starts for this launch.
#[must_use]
pub fn agent_args(args: &[String], parsed: &Args, on: AgentOn) -> Vec<String> {
    let _ = args;
    // An agent is started from the launch's *configuration*, never from its
    // argv: filtering argv positions meant keeping a second, hand-written
    // parser in step with clap, and it printed whatever spelling the user
    // happened to type. Only the conversation choice is conditional.
    let on = match on {
        AgentOn::Launch if parsed.resume_bare => AgentOn::New,
        on => on,
    };
    let mut out: Vec<String> = Vec::new();
    push_value(&mut out, "--model", parsed.model.as_ref());
    push_value(&mut out, "--provider", parsed.provider.as_ref());
    if let Some(thinking) = parsed.thinking {
        out.push("--thinking".to_string());
        out.push(thinking.wire_name().to_string());
    }
    push_value(&mut out, "--cwd", parsed.cwd.as_ref());
    push_value(&mut out, "--session-dir", parsed.session_dir.as_ref());
    push_value(&mut out, "--system-prompt", parsed.system_prompt.as_ref());
    for appended in &parsed.append_system_prompt {
        out.push("--append-system-prompt".to_string());
        out.push(appended.clone());
    }
    if let Some(wait) = parsed.background_wait_ms {
        out.push("--background-wait-ms".to_string());
        out.push(wait.to_string());
    }
    if on == AgentOn::Launch {
        if parsed.continue_ {
            out.push("--continue".to_string());
        }
        push_value(&mut out, "--resume", parsed.resume.as_ref());
        push_value(&mut out, "--fork", parsed.fork.as_ref());
    }
    if parsed.no_session && on != AgentOn::Saved {
        out.push("--no-session".to_string());
    }
    out.push("--mode".to_string());
    out.push("acp".to_string());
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

/// Read the `--resume`/`-r` selector the way the agent rewrite needs it: the
/// selector when one is well-formed, `bare` when the option was given without a
/// usable one.
fn resume_from_argv(args: &[String]) -> (Option<String>, bool) {
    let mut index = 0;
    while index < args.len() {
        let arg = args[index].as_str();
        if arg == "--" {
            break;
        }
        let taken = if let Some(value) = arg
            .strip_prefix("--resume=")
            .or_else(|| arg.strip_prefix("-r="))
        {
            Some((value.to_string(), index + 1))
        } else if arg == "--resume" || arg == "-r" {
            match args.get(index + 1) {
                Some(next) if next.is_empty() => Some((String::new(), index + 2)),
                Some(next) if !next.starts_with('-') && !next.starts_with('@') => {
                    Some((next.clone(), index + 2))
                }
                _ => Some((String::new(), index + 1)),
            }
        } else if arg.len() > 2 && arg.starts_with("-r") && !arg.starts_with("--") {
            Some((arg[2..].to_string(), index + 1))
        } else {
            None
        };
        if let Some((value, _next)) = taken {
            return if value.is_empty() {
                (None, true)
            } else {
                (Some(value), false)
            };
        }
        index += 1;
    }
    (None, false)
}
