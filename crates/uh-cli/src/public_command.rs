//! Public command routing: the help pages, and nothing else (every command
//! clap owns is parsed there).

use crate::config::APP_NAME;

/// The outcome of routing the argv through the public command layer.
#[derive(Debug, Clone)]
pub struct PublicCommandResult {
    pub handled: bool,
    pub args: Vec<String>,
    /// The process exit code to use once handled.
    pub exit_code: Option<i32>,
}

fn continue_with(args: Vec<String>) -> PublicCommandResult {
    PublicCommandResult {
        handled: false,
        args,
        exit_code: None,
    }
}

/// Print a routed command's error: `Error: <message>` (plus the optional hint)
/// on stderr, yielding an exit-1 result.
fn fail(message: impl AsRef<str>, hint: Option<String>) -> PublicCommandResult {
    crate::stderr_line(&format!("Error: {}", message.as_ref()));
    if let Some(hint) = hint {
        crate::stderr_line(&hint);
    }
    PublicCommandResult {
        handled: true,
        args: vec![],
        exit_code: Some(1),
    }
}

/// The result for a command that was fully handled in-process (no runtime
/// needed): nothing left to run, no override exit code.
fn handled() -> PublicCommandResult {
    PublicCommandResult {
        handled: true,
        args: vec![],
        exit_code: None,
    }
}

/// Classify the first argv token for the persistent log: a known verb or
/// `flag`/`message`, never the token itself. A bare prompt's first word
/// is user text and must not land in harness.jsonl.
fn command_for_log(args: &[String]) -> &'static str {
    match args.first().map(String::as_str) {
        None => "-",
        Some("model") => "model",
        Some("completions") => "completions",
        Some("man") => "man",
        Some(token) if token.starts_with('-') && token.len() > 1 => "flag",
        Some(_) => "message",
    }
}

/// Route the argv through the public command layer, mirroring
/// `handlePublicCommand`. All errors are printed directly; the result reports
/// whether the invocation was fully handled and with which exit code.
pub fn handle_public_command(args: &[String]) -> PublicCommandResult {
    let command = command_for_log(args);
    let result = handle_public_command_inner(args);
    tracing::info!(
        target: "harness.cli",
        event = "cli_command",
        command,
        handled = result.handled,
        exit_code = result.exit_code.unwrap_or(0),
    );
    result
}

fn handle_public_command_inner(args: &[String]) -> PublicCommandResult {
    // One question, one reader: `args::help_request` owns which argument
    // shapes ask for help and which page they name.
    if let Some(path) = crate::args::help_request(args) {
        return print_requested_help(&path);
    }
    // Every command clap owns (`model`, `completions`, `man`) is parsed there; this layer
    // only routes help and hands everything else through unchanged (global
    // flags are clap's: it accepts them on either side of a subcommand).
    continue_with(args.to_vec())
}

fn print_requested_help(path: &[String]) -> PublicCommandResult {
    if path.is_empty() {
        crate::stdout_page(&crate::args::render_top_level_help());
        return handled();
    }
    let path_ref: Vec<&str> = path.iter().map(String::as_str).collect();
    if let Some(help) = crate::args::render_command_help(&path_ref) {
        crate::stdout_page(&help);
        return handled();
    }
    // `args::help_request` only names commands clap declares, so the page above
    // always renders; this arm answers if that ever stops holding.
    fail(
        format!("Unknown command: {}", path.join(" ")),
        Some(format!("Run \"{APP_NAME} --help\" for the command list.")),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn log_classification_never_carries_user_text() {
        let v = |xs: &[&str]| xs.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(command_for_log(&v(&[])), "-");
        assert_eq!(command_for_log(&v(&["fix", "the", "tests"])), "message");
        assert_eq!(command_for_log(&v(&["model", "list"])), "model");
        assert_eq!(command_for_log(&v(&["completions", "bash"])), "completions");
        assert_eq!(command_for_log(&v(&["man"])), "man");
        assert_eq!(command_for_log(&v(&["--help"])), "flag");
        assert_eq!(command_for_log(&v(&["--model=secret-model"])), "flag");
        assert_eq!(command_for_log(&v(&["-p"])), "flag");
        assert_eq!(command_for_log(&v(&["-"])), "message");
    }
}
