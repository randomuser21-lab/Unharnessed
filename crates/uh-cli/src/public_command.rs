//! Public command routing, ported from `cli/public-command.ts`.

use std::collections::HashSet;


use crate::command_registry::{
    format_command_help, format_top_level_help, get_child_command_specs, get_command_spec,
    is_help_command_request, public_command_names,
};
use crate::config::APP_NAME;
use crate::global_flags::extract_help_command_path;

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

/// Route the argv through the public command layer, mirroring
/// `handlePublicCommand`. All errors are printed directly; the result reports
/// whether the invocation was fully handled and with which exit code.
pub fn handle_public_command(args: &[String]) -> PublicCommandResult {
    let command = args.first().map_or("-", String::as_str);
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
    let public: HashSet<&str> = public_command_names().into_iter().collect();
    // Global flags are clap's now: it accepts them on either side of a
    // subcommand, so this layer no longer rewrites the argv.
    let args = args.to_vec();

    if args.first().map(String::as_str) == Some("help") {
        if let Some(help_path) = extract_help_command_path(&args, 1) {
            let help_path_ref: Vec<&str> = help_path.iter().map(String::as_str).collect();
            if is_help_command_request(&help_path_ref) {
                return print_requested_help(&help_path);
            }
        }
    }

    let Some(command) = args.first() else {
        return continue_with(args);
    };
    let command = command.as_str();

    if !public.contains(command) {
        return continue_with(args.clone());
    }

    let separator_index = args.iter().position(|a| a == "--");
    let help_index = args.iter().enumerate().position(|(index, arg)| {
        index > 0
            && (separator_index.is_none() || index < separator_index.unwrap())
            && (arg == "--help" || arg == "-h")
    });
    if let Some(help_index) = help_index {
        return print_requested_help(&get_command_path(&args[..help_index]));
    }

    // Every command clap owns (`mcp`, `model`) is parsed there; this layer
    // only routes `help` and hands everything else through.
    continue_with(args.clone())
}

fn print_requested_help(path: &[String]) -> PublicCommandResult {
    if path.is_empty() {
        crate::stdout_line(&format_top_level_help());
        return handled();
    }
    let path_ref: Vec<&str> = path.iter().map(String::as_str).collect();
    if let Some(help) = format_command_help(&path_ref) {
        crate::stdout_line(&help);
        return handled();
    }
    let parent: Vec<&str> = path[..path.len() - 1].iter().map(String::as_str).collect();
    let candidates: Vec<&str> = get_child_command_specs(&parent)
        .into_iter()
        .map(|spec| spec.path[spec.path.len() - 1])
        .collect();
    let suggestion =
        uh_types::slash_commands::find_slash_command_suggestion(&path[path.len() - 1], &candidates);
    let message = format!("Unknown command: {}", path.join(" "));
    let hint = suggestion.map(|suggestion| {
        let mut full = parent.clone();
        full.push(suggestion);
        format!("Did you mean \"{APP_NAME} help {}\"?", full.join(" "))
    });
    fail(message, hint)
}

fn get_command_path(args: &[String]) -> Vec<String> {
    let mut path: Vec<String> = Vec::new();
    for arg in args {
        let mut candidate: Vec<&str> = path.iter().map(String::as_str).collect();
        candidate.push(arg);
        if get_command_spec(&candidate).is_none() {
            break;
        }
        path.push(arg.clone());
    }
    path
}



