//! CLI argument parsing with `clap` v4 derive. `Cli` (in the `cli` submodule)
//! declares the full argv surface and clap does the real parsing (flag
//! recognition, values, `--`, positionals, unknown/missing-value errors).
//! `parse_args` maps the typed matches onto [`Args`], adding only the value
//! validation clap cannot express (the numbers, the `--mode`/`--thinking`
//! enumerations, the EOF marker on `--background-wait-ms`).
//!
//! Derived helper, not a second flag list: [`agent_args`] rebuilds the child
//! agent's command line from these parsed values.

use crate::config::APP_NAME;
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

/// A parse-time diagnostic. Every one of them fails the launch, so there is
/// no severity field: an `is_error: bool` used to exist and was `true` in
/// every construction, which left a `Warning` branch nobody could reach.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Diagnostic {
    pub message: String,
}

impl Diagnostic {
    fn error(message: impl Into<String>) -> Self {
        Diagnostic {
            message: message.into(),
        }
    }
}

// The clap derive declaration of the argv surface (the flag list, arity
// and help grouping) lives in the child module; `parse_args` and
// `declared_flags` reach it through the `Cli` alias below.
pub(crate) mod cli;

/// A document the argv asked for instead of a session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum DocumentCommand {
    /// `completions [shell]`
    Completions { shell: Option<String> },
    /// `man`
    Man,
}
use cli::Cli;

#[cfg(test)]
mod tests;

/// Parsed CLI arguments, mirroring `Args` in `cli/args.ts`.
#[derive(Debug, Clone, Default)]
#[allow(clippy::struct_excessive_bools)] // the TS `Args` surface mirrored verbatim
pub struct Args {
    // ---- Boolean flags (grouped; the clap `Cli` declaration is the source) ----
    pub continue_: bool,
    pub version: bool,
    pub no_session: bool,
    pub print: bool,
    // ---- Value and list options ----
    pub provider: Option<String>,
    pub model: Option<String>,
    pub cwd: Option<String>,
    pub system_prompt: Option<String>,
    pub append_system_prompt: Vec<String>,
    pub thinking: Option<ModelThinkingLevel>,
    /// The `--unharnessed-resume` selector: the saved conversation the
    /// agent opens (the internal wire, not a user flag).
    pub resume: Option<String>,
    pub mode: Option<Mode>,
    pub fork: Option<String>,
    pub session_dir: Option<String>,

    /// `--background-wait-ms`: how long `-p` waits for pending wakes.
    pub background_wait_ms: Option<u64>,
    /// The `model list` request: `None` when the subcommand is absent,
    /// `Some(None)` for a bare `model list`, `Some(Some(x))` with a search.
    #[allow(clippy::option_option)]
    pub list_models: Option<Option<String>>,
    pub messages: Vec<String>,
    #[allow(clippy::struct_field_names)]
    pub file_args: Vec<String>,
    /// Where the messages and `@file` arguments stand among the arguments
    /// parsed, and the `--` before them.
    pub diagnostics: Vec<Diagnostic>,
    /// `completions`/`man` matched by the parser. The pre-parse fast path only
    /// sees them in first position, and a global flag may come first
    /// (`unharnessed -p completions bash`).
    pub(crate) document: Option<DocumentCommand>,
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
        ErrorKind::InvalidSubcommand => {
            let typed = context_string(error, ContextKind::InvalidSubcommand).unwrap_or_default();
            // clap already computed the near miss; do not second-guess it.
            match context_strings(error, ContextKind::SuggestedSubcommand).first() {
                Some(suggestion) => format!("Unknown command: {typed}. Did you mean {suggestion}?"),
                None => format!("Unknown command: {typed}"),
            }
        }
        // A known command with no verb: clap records the command's real
        // children, so a parent with two verbs never answers with another
        // command's list.
        ErrorKind::MissingSubcommand => {
            let children = context_strings(error, ContextKind::ValidSubcommand);
            if children.is_empty() {
                "A command is required".to_string()
            } else {
                format!("A command is required: {}", children.join(", "))
            }
        }
        // clap records the missing arguments as `InvalidArg` strings, which
        // survives a reworded render (the text block used to be parsed).
        ErrorKind::MissingRequiredArgument => {
            let names = context_strings(error, ContextKind::InvalidArg);
            if names.is_empty() {
                "A required argument is missing".to_string()
            } else {
                format!("Missing required argument: {}", names.join(", "))
            }
        }
        // A value given to a flag that takes none (`--print=1`): the option
        // exists, so calling it unknown sends the user looking for a misspelt
        // flag when the offending part is the value.
        ErrorKind::TooManyValues => {
            let token = invalid_arg().unwrap_or_default();
            format!("Option {token} takes no value")
        }
        // A token clap could not place. A flag (`--bogus`) is an option; a bare
        // word is an argument that arrived where the command takes none —
        // calling it an option sends the user looking for a flag they never
        // typed.
        ErrorKind::UnknownArgument => {
            let token = invalid_arg().unwrap_or_default();
            // A short flag followed by `=value`: clap splits the cluster, hands
            // back the `=` it could not place, and that is not a word the user
            // typed (`-c=1` answered "Unknown option: -=").
            if token.starts_with("-=") {
                return Diagnostic::error(
                    "Short options take no =value: separate the value with a space.".to_string(),
                );
            }
            if token.starts_with('-') {
                match context_string(error, ContextKind::SuggestedArg) {
                    Some(suggestion) => {
                        format!("Unknown option: {token}. Did you mean {suggestion}?")
                    }
                    None => format!("Unknown option: {token}"),
                }
            } else {
                format!("Unexpected argument: {token}")
            }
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
        Some(clap::error::ContextValue::StyledStr(text)) => Some(text.to_string()),
        _ => None,
    }
}

/// One of clap's recorded contexts, as a list of strings.
fn context_strings(error: &clap::Error, kind: clap::error::ContextKind) -> Vec<String> {
    match error.get(kind) {
        Some(clap::error::ContextValue::Strings(values)) => values.clone(),
        _ => Vec::new(),
    }
}

/// The index of the real `-->` separator in `args`, if any: the first
/// literal `--` clap consumed AS the separator, not as an option value.
/// `--system-prompt --` / `--append-system-prompt --` take `--` as their
/// (allow-hyphen) value, and a value option's next token is its value
/// whatever it spells; the naive first-`--` scan misclassified the
/// `@file` after such a value as a message.
fn real_separator(args: &[String]) -> Option<usize> {
    const VALUE_OPTIONS: &[&str] = &[
        "--mode", "--cwd", "--background-wait-ms", "--provider", "--model",
        "--thinking", "--unharnessed-resume", "--fork", "--session-dir",
        "--system-prompt", "--append-system-prompt",
    ];
    let mut i = 0;
    while i < args.len() {
        let arg = &args[i];
        if arg == "--" {
            return Some(i);
        }
        if let Some(long) = arg.strip_prefix("--") {
            let name = long.split('=').next().unwrap_or(long);
            let takes_value = VALUE_OPTIONS.contains(&format!("--{name}").as_str());
            if takes_value && !long.contains('=') {
                i += 1; // the next token is this option's value, even `--`
            }
        }
        i += 1;
    }
    None
}

/// Parse the CLI arguments with clap. The flag surface, the value tokenizing
/// and the positional positions are clap's; the value validation mirrors the TS
/// product's `runtimeConfigFromArgs` checks.
pub fn parse_args(args: &[String]) -> Args {
    // clap treats the first iterator element as the binary name, so prepend a
    // dummy one (the real argv carries none: `main` already skipped argv[0]).
    let normalized: Vec<String> = std::iter::once("unharnessed".to_string())
        .chain(args.iter().cloned())
        .collect();

    let mut result = Args::default();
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
    let separator = real_separator(args);
    let mut bare_dash = false;
    if let (Some(positions), Some(values)) = (
        matches.indices_of("positional"),
        matches.get_many::<String>("positional"),
    ) {
        for (raw, value) in positions.zip(values) {
            let after_separator = separator.is_some_and(|sep| raw > sep); // clap indices are args-relative (validated by tests)
            if value == "-" && !after_separator {
                bare_dash = true;
            }
            if !after_separator && value.starts_with('@') && value.len() > 1 {
                result.file_args.push(value[1..].to_string());
            } else {
                result.messages.push(value.clone());
            }
        }
    }

    // A matched subcommand is not a message: its words belong to clap.
    if matches.subcommand().is_some() {
        result.messages.clear();
        result.file_args.clear();
    }
    match matches.subcommand() {
        // clap already built the typed subcommand: read it, do not re-read
        // the raw matches by flag name (a renamed flag would have silently
        // read as empty).
        Some(("completions", sub)) => {
            result.document = Some(DocumentCommand::Completions {
                shell: sub.get_one::<String>("shell").cloned(),
            });
        }
        Some(("man", _)) => result.document = Some(DocumentCommand::Man),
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

    result.provider = matches.get_one::<String>("provider").cloned();
    result.model = matches.get_one::<String>("model").cloned();
    result.cwd = matches.get_one::<String>("cwd").cloned();
    result.session_dir = matches.get_one::<String>("session_dir").cloned();
    result.fork = matches.get_one::<String>("fork").cloned();
    result.resume = matches.get_one::<String>("resume").cloned();
    result.system_prompt = matches.get_one::<String>("system_prompt").cloned();
    result.append_system_prompt = matches
        .get_many::<String>("append_system_prompt")
        .map_or_default(|values| values.cloned().collect());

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
        version = result.version,
        print = result.print,
        continue_ = result.continue_,
        resume = result.resume.is_some(),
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
pub fn agent_args(parsed: &Args, on: AgentOn) -> Vec<String> {
    // An agent is started from the launch's *configuration*, never from its
    // argv: filtering argv positions meant keeping a second, hand-written
    // parser in step with clap, and it printed whatever spelling the user
    // happened to type. Only the conversation choice is conditional.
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
        push_value(&mut out, "--unharnessed-resume", parsed.resume.as_ref());
        push_value(&mut out, "--fork", parsed.fork.as_ref());
    }
    if parsed.no_session && on != AgentOn::Saved {
        out.push("--no-session".to_string());
    }
    out.push("--mode".to_string());
    out.push("acp".to_string());
    out
}

/// The command tree clap declares: the same surface that parses the argv and
/// generates the completions, so help cannot drift from it.
pub(crate) fn command_tree() -> clap::Command {
    use clap::CommandFactory;
    Cli::command()
}

/// The same tree with every `subcommand_required` requirement relaxed: the
/// help probe reads where the flag sits, it does not validate the command.
fn relax_subcommand_requirements(command: clap::Command) -> clap::Command {
    let names: Vec<String> = command
        .get_subcommands()
        .map(|sub| sub.get_name().to_string())
        .collect();
    let mut command = command.subcommand_required(false);
    // Make every argument optional for the probe: a required positional must
    // not abort the parse of `cmd sub --help` before the help flag is seen.
    let arg_names: Vec<String> = command
        .get_arguments()
        .map(|a| a.get_id().to_string())
        .collect();
    for name in arg_names {
        command = command.mut_arg(name, |arg| arg.required(false));
    }
    for name in names {
        command = command.mut_subcommand(name, relax_subcommand_requirements);
    }
    command
}

/// The top-level help, rendered by clap.
#[must_use]
pub fn render_top_level_help() -> String {
    command_tree().render_help().to_string()
}

/// The help for the command at `path`, or `None` when clap declares no such
/// command (`help me fix the tests` is a message, not a request).
#[must_use]
pub fn render_command_help(path: &[&str]) -> Option<String> {
    let mut command = command_tree();
    let (last, parents) = path.split_last()?;
    for parent in parents {
        let next = command
            .get_subcommands()
            .find(|sub| sub.get_name() == *parent)
            .cloned()?;
        command = next;
    }
    let found = command
        .get_subcommands()
        .find(|sub| sub.get_name() == *last)
        .cloned()?;
    // A sub-page's usage line names the binary too (`Usage: unharnessed model
    // <COMMAND>`), instead of starting at the subcommand as if it were the
    // program.
    let bin = std::iter::once(APP_NAME)
        .chain(path.iter().copied())
        .collect::<Vec<_>>()
        .join(" ");
    Some(found.bin_name(bin).render_help().to_string())
}

/// The help page the argv asks for, read once by clap: the command path the
/// `--help`/`-h` flag sits in, the tree's own page (the empty path) when it
/// sits at the top. `None` when the argv asks for no page — `unharnessed help`
/// is a message, and a flag meant as a value still spells `--flag=-h`.
#[must_use]
/// Cheap gate for the probe parse: a help request must spell `-h`,
/// a short cluster containing `h`, `--help`, or `--help=...` somewhere
/// in the argv. Without such a token the full clap tree + relaxed probe
/// parse would only answer `None`, so skip building it on every launch.
/// (False positives from value positions still run the probe, which
/// answers correctly.)
fn help_token_present(args: &[String]) -> bool {
    args.iter().any(|arg| {
        arg == "-h"
            || arg.starts_with("--help=")
            || arg == "--help"
            || (arg.starts_with('-') && !arg.starts_with("--") && arg[1..].contains('h'))
    })
}

pub(crate) fn help_request(args: &[String]) -> Option<Vec<String>> {
    if !help_token_present(args) {
        return None;
    }
    // Ask clap, do not re-read the argv: it knows that `-ph` is a cluster of
    // `-p` and `-h`, that `--` ends the flags, and which subcommand a page
    // belongs to. A probe parse keeps one tokenizer in the crate.
    // A page can be asked for a parent that has no verb yet
    // (`unharnessed model --help`): the probe must not complain about the
    // missing subcommand, only report where the flag sits.
    let mut command = relax_subcommand_requirements(command_tree());
    let probe: Vec<&str> = std::iter::once("unharnessed")
        .chain(args.iter().map(String::as_str))
        .collect();
    let matches = command.try_get_matches_from_mut(probe).ok()?;
    if !matches.get_flag("help") {
        return None;
    }
    let mut path: Vec<String> = Vec::new();
    let mut cursor = &matches;
    while let Some((name, sub)) = cursor.subcommand() {
        path.push(name.to_string());
        cursor = sub;
    }
    Some(path)
}
