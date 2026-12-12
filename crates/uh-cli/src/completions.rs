//! `unharnessed completions <shell>` and `unharnessed man`: the argv surface
//! the clap derive declares, rendered as a shell completion script or a roff
//! man page.
//!
//! Both are generated from `<Cli as clap::CommandFactory>::command()`, never
//! from a hand-kept flag list: nothing here names a flag or a subcommand, so a
//! new one reaches every generated script and the man page without a line
//! changing in this module.
//!
//! Known gap: `clap_complete` 4 does not honour `hide = true` for flags, so the
//! scripts still offer the internal `--unharnessed-resume` selector (the man
//! page and `--help` do not). Removing it would mean rebuilding the tree without
//! that argument, which `clap::Command` cannot do; the flag's own help says it
//! is internal.

use std::io::Write as _;

use clap::ValueEnum as _;
use clap_complete::Shell;

use crate::config::APP_NAME;

/// The argv verb that prints a shell completion script.
const COMPLETIONS_VERB: &str = "completions";
/// The argv verb that prints the roff man page.
const MAN_VERB: &str = "man";

/// Answer the argv when it asks for a generated completion script or man page,
/// `None` when it does not (the launch then parses it as usual: `completions`
/// and `man` are verbs, not prompts, only as the first argument).
pub(crate) fn handle(args: &[String]) -> Option<Result<i32, String>> {
    match args.first().map(String::as_str) {
        Some(COMPLETIONS_VERB) => Some(completions_command(&args[1..])),
        Some(MAN_VERB) => Some(man_command(&args[1..])),
        _ => None,
    }
}

/// Serve a document the parser matched. `handle` above only sees a verb in
/// first position; a global flag pushes it later (`-p completions bash`), so
/// the parsed form is served through the same two functions.
pub(crate) fn serve(document: &crate::args::DocumentCommand) -> Result<i32, String> {
    match document {
        crate::args::DocumentCommand::Completions { shell: Some(shell) } => {
            completions_command(std::slice::from_ref(shell))
        }
        crate::args::DocumentCommand::Completions { shell: None } => completions_command(&[]),
        crate::args::DocumentCommand::Man => man_command(&[]),
    }
}

/// The generated command tree, the single source of both outputs.
fn command() -> clap::Command {
    crate::args::command_tree()
}

/// Every shell a script can be written for, in `clap_complete`'s own order.
fn shell_names() -> Vec<String> {
    Shell::value_variants()
        .iter()
        .map(ToString::to_string)
        .collect()
}

fn completions_usage() -> String {
    format!(
        "Usage: {APP_NAME} {COMPLETIONS_VERB} <{}>",
        shell_names().join("|")
    )
}

fn man_usage() -> String {
    format!(
        "Usage: {APP_NAME} {MAN_VERB}\n\nPrint the manual page (roff) of the {APP_NAME} command line."
    )
}

/// `unharnessed completions <shell>`: the script on stdout, exit 0. A missing or
/// unknown shell is an error naming the shells that exist.
fn completions_command(rest: &[String]) -> Result<i32, String> {
    let (name, extra) = match rest.split_first() {
        Some((name, extra)) => (name.as_str(), extra),
        None => {
            return Err(format!(
                "{COMPLETIONS_VERB} requires a shell: {}\n{}",
                shell_names().join(", "),
                completions_usage()
            ))
        }
    };
    if name == "-h" || name == "--help" {
        crate::stdout_line(&completions_usage());
        return Ok(0);
    }
    let Ok(shell) = name.parse::<Shell>() else {
        return Err(format!(
            "unknown shell \"{name}\": expected one of {}\n{}",
            shell_names().join(", "),
            completions_usage()
        ));
    };
    if let Some(extra) = extra.first() {
        return Err(format!(
            "unexpected argument \"{extra}\" after the shell \"{name}\"\n{}",
            completions_usage()
        ));
    }
    // Rendering into memory first keeps a hung-up reader (`| head -1`) from
    // aborting the generator mid-script, and a real write error reportable.
    let mut buffer = Vec::new();
    let mut command = command();
    let bin_name = command.get_name().to_string();
    clap_complete::generate(shell, &mut command, bin_name, &mut buffer);
    write_stdout(&buffer)
}

/// `unharnessed man`: the roff page on stdout, exit 0.
fn man_command(rest: &[String]) -> Result<i32, String> {
    if let Some(extra) = rest.first() {
        if extra == "-h" || extra == "--help" {
            crate::stdout_line(&man_usage());
            return Ok(0);
        }
        return Err(format!("unexpected argument \"{extra}\"\n{}", man_usage()));
    }
    let man = clap_mangen::Man::new(command())
        .section("1")
        .manual("User Commands")
        .source(format!("{APP_NAME} {}", crate::config::version()));
    let mut buffer = Vec::new();
    man.render(&mut buffer)
        .map_err(|error| format!("cannot render the man page: {error}"))?;
    let page = String::from_utf8_lossy(&buffer);
    write_stdout(typed_commands(&page).as_bytes())
}

/// How to run a subcommand, in the man page's SUBCOMMANDS section.
///
/// `clap_mangen` renders each entry as a reference to a manual page of its own
/// (`unharnessed\-mcp(1)`), but this ships one page: `man unharnessed-mcp`
/// finds nothing. Each such entry is rewritten to the command a reader can
/// actually type, which is what the section means.
fn typed_commands(page: &str) -> String {
    let mut out = String::with_capacity(page.len());
    for line in page.split_inclusive('\n') {
        let body = line.trim_end_matches('\n');
        match body
            .strip_prefix(&format!("{APP_NAME}\\-"))
            .and_then(|rest| rest.strip_suffix("(1)"))
        {
            Some(command) => {
                out.push_str(APP_NAME);
                out.push(' ');
                out.push_str(command);
                out.push('\n');
            }
            None => out.push_str(line),
        }
    }
    out
}

/// Write a generated document to stdout, exit 0. A reader that hung up early
/// (`| head -1`) is the pipe's business, not an error.
fn write_stdout(bytes: &[u8]) -> Result<i32, String> {
    let stdout = std::io::stdout();
    let mut lock = stdout.lock();
    match lock.write_all(bytes).and_then(|()| lock.flush()) {
        Ok(()) => Ok(0),
        Err(error) if error.kind() == std::io::ErrorKind::BrokenPipe => Ok(0),
        Err(error) => Err(format!("cannot write to stdout: {error}")),
    }
}
