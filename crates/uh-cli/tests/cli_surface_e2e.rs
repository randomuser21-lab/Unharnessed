//! The command-line surface, driven against the real binary.
//!
//! This file exists because that surface broke twice in ways no other test
//! could see: `-h` inside a short cluster (`-ph`) stopped printing a page and
//! silently ran a session, and a parent command with no verb (`model`) answered
//! with its about text as an error. Both were found by a reviewer reading the
//! code, not by a test. Each case below is one of those failures.

use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// The binary under test, spawned with a fresh HOME and a scripted provider so
/// that a wrongly-parsed prompt answers instead of reaching the network.
fn run(args: &[&str]) -> (String, String, i32) {
    let home = tempfile::TempDir::new().unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_unharnessed"))
        .args(args)
        .env("HOME", home.path())
        .env(
            "UNHARNESSED_FAUX_SCRIPT",
            r#"{"responses":["scripted answer"]}"#,
        )
        .current_dir(home.path())
        .stdin(Stdio::null())
        .output()
        .expect("binary present");
    (
        String::from_utf8_lossy(&output.stdout).into_owned(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
        output.status.code().unwrap_or(-1),
    )
}

/// The top-level page, for the cases that must all produce it.
fn top_level_page() -> String {
    let (stdout, _, code) = run(&["--help"]);
    assert_eq!(code, 0, "--help exits 0");
    assert!(stdout.contains("Usage:"), "--help prints a usage line");
    stdout
}

#[test]
fn the_help_flag_and_its_short_form_print_the_same_page() {
    let long = top_level_page();
    let (short, _, code) = run(&["-h"]);
    assert_eq!(code, 0);
    assert_eq!(short, long, "-h is the same page as --help");
}

// Regression: `-h` inside a short cluster was not seen by the argv scanner, so
// `-ph` ran a print-mode session instead of printing a page.
#[test]
fn a_help_flag_inside_a_short_cluster_still_prints_the_page() {
    let long = top_level_page();
    for args in [["-ph"], ["-hp"]] {
        let (stdout, _, code) = run(&args);
        assert_eq!(code, 0, "{args:?} exits 0");
        assert_eq!(stdout, long, "{args:?} prints the top-level page");
    }
}

#[test]
fn each_command_page_names_its_own_command() {
    // Every expectation here is also a substring of an ancestor page (the
    // top-level page lists `model` with the same about text), so "contains"
    // alone would pass if the routing picked the wrong page. The usage line
    // is what names the page asked for.
    let cases = [
        (
            vec!["model", "--help"],
            "Inspect available models",
            "Usage: unharnessed model",
        ),
        (
            vec!["model", "-h"],
            "Inspect available models",
            "Usage: unharnessed model",
        ),
        (
            vec!["model", "list", "--help"],
            "List available models",
            "Usage: unharnessed model list",
        ),
    ];
    for (args, about, usage) in cases {
        let (stdout, _, code) = run(&args);
        assert_eq!(code, 0, "{args:?} exits 0");
        assert!(
            stdout.contains(about),
            "{args:?} prints its own page, got: {stdout}"
        );
        assert!(
            stdout.contains(usage),
            "{args:?} is the page for `{usage}`, got: {stdout}"
        );
    }
}

// Regression: clap printed the command's help page as the error, so the most
// common mistake a user makes answered "Error: Inspect available models".
#[test]
fn a_parent_command_without_a_verb_names_its_own_verbs() {
    let (_, stderr, code) = run(&["model"]);
    assert_eq!(code, 1, "a missing subcommand fails the launch");
    // The list must come from the tree, not from the about text.
    assert!(
        stderr.contains("A command is required: list"),
        "model lists its own verb, got: {stderr}"
    );
    assert!(
        !stderr.contains("Inspect available models"),
        "the about text is not an error message, got: {stderr}"
    );
}

#[test]
fn a_mistyped_subcommand_gets_claps_suggestion() {
    let (_, stderr, code) = run(&["model", "lis"]);
    assert_eq!(code, 1);
    assert!(
        stderr.contains("Unknown command: lis. Did you mean list?"),
        "got: {stderr}"
    );
}

#[test]
fn a_stray_word_is_an_argument_not_an_option() {
    let (_, stderr, code) = run(&["man", "extra"]);
    assert_eq!(code, 1);
    assert!(
        stderr.contains("Unexpected argument: extra"),
        "a bare word is not an option, got: {stderr}"
    );
    assert!(!stderr.contains("Unknown option: extra"));
}

// The public flags that were removed must stay removed, with the removed-option
// message rather than a silent reinterpretation as a prompt.
#[test]
fn removed_flags_are_unknown_options() {
    for flag in [
        "--resume",
        "-r",
        "--list-models",
        "--verbose",
        "--offline",
        "--skills",
        "--skill",
        "--prompt-template",
        "--goal",
        "--autonomous",
    ] {
        let (_, stderr, code) = run(&[flag, "abc"]);
        assert_eq!(code, 1, "{flag} is refused");
        assert!(
            stderr.contains(&format!("Unknown option: {flag}")),
            "{flag}: got {stderr}"
        );
    }
}

// `help` is not a verb: with a scripted provider the words reach the model, so
// the answer comes back instead of a page.
#[test]
fn help_is_a_prompt_not_a_verb() {
    let (stdout, stderr, code) = run(&["help"]);
    assert_eq!(code, 0, "a prompt run exits 0, got: {stderr}");
    assert!(
        stdout.contains("scripted answer"),
        "`help` reached the model, got stdout: {stdout}"
    );
    assert!(
        !stdout.contains("Usage:"),
        "`help` printed no help page, got: {stdout}"
    );
}

// Regression: a silent stdin pipe kept open made every command wait for EOF
// (a `-p` run under a wrapper or a CI runner hung until the pipe closed).
#[test]
fn a_silent_open_stdin_pipe_does_not_block_the_launch() {
    let home = tempfile::TempDir::new().unwrap();
    let started = Instant::now();
    let mut child = Command::new(env!("CARGO_BIN_EXE_unharnessed"))
        .args(["model", "list"])
        .env("HOME", home.path())
        .current_dir(home.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("binary present");
    // Hold the write end open and silent, exactly like a parent process that
    // never writes and never closes.
    let _held_open = child.stdin.take().expect("stdin piped");

    let deadline = Duration::from_secs(10);
    let status = loop {
        if let Some(status) = child.try_wait().expect("wait works") {
            break status;
        }
        assert!(
            started.elapsed() < deadline,
            "the launch blocked on an open, silent stdin pipe for {:?}",
            started.elapsed()
        );
        std::thread::sleep(Duration::from_millis(20));
    };
    assert_eq!(status.code(), Some(0));

    let mut stderr = String::new();
    if let Some(mut pipe) = child.stderr.take() {
        use std::io::Read;
        let _ = pipe.read_to_string(&mut stderr);
    }
    assert!(
        stderr.contains("stdin did not close within"),
        "the idle window is reported, got: {stderr}"
    );
    // `_held_open` drops here, after the process already exited.
    let _ = child.wait();
}

// The generated documents are part of the surface too: they were the only
// place that mentioned `completions` and `man` while `--help` did not, and the
// man page pointed readers at pages this ships nothing for.
#[test]
fn the_generated_documents_describe_commands_a_reader_can_run() {
    let (man, _, code) = run(&["man"]);
    assert_eq!(code, 0);
    for command in ["model", "completions", "man"] {
        assert!(
            man.contains(&format!("unharnessed {command}")),
            "the man page lists `unharnessed {command}`, got:\n{man}"
        );
    }
    assert!(
        !man.contains("unharnessed\\-model(1)"),
        "the man page must not cite a page it does not produce, got:\n{man}"
    );
    assert!(
        !man.contains("[subcommands]"),
        "the SYNOPSIS must name its placeholder, got:\n{man}"
    );

    let (help, _, code) = run(&["--help"]);
    assert_eq!(code, 0);
    for verb in ["completions", "man"] {
        assert!(
            help.contains(&format!("  {verb}")),
            "`--help` lists `{verb}`, got:\n{help}"
        );
    }

    let (completions, _, code) = run(&["completions", "bash"]);
    assert_eq!(code, 0);
    for command in ["model", "completions", "man"] {
        assert!(
            completions.contains(command),
            "the completion script offers `{command}`"
        );
    }
}

// A global flag may come before the verb: the document must still be written,
// not silently dropped on the way to a session that answers nothing.
#[test]
fn a_document_verb_still_prints_after_a_global_flag() {
    let (script, _, code) = run(&["-p", "completions", "bash"]);
    assert_eq!(code, 0);
    assert!(
        script.contains("_unharnessed()"),
        "`-p completions bash` writes the script, got {} bytes",
        script.len()
    );

    let (page, _, code) = run(&["-p", "man"]);
    assert_eq!(code, 0);
    assert!(
        page.contains(".SH SYNOPSIS"),
        "`-p man` writes the page, got {} bytes",
        page.len()
    );
}

// A sub-page's usage line names the binary, like every other page.
#[test]
fn a_sub_page_usage_line_names_the_binary() {
    for (args, expected) in [
        (
            vec!["model", "--help"],
            "Usage: unharnessed model <COMMAND>",
        ),
        (
            vec!["model", "list", "--help"],
            "Usage: unharnessed model list",
        ),
    ] {
        let (stdout, _, code) = run(&args);
        assert_eq!(code, 0, "{args:?} exits 0");
        assert!(
            stdout.contains(expected),
            "{args:?} should print `{expected}`, got:\n{stdout}"
        );
    }
}

// A page ends with one newline, not two.
#[test]
fn a_page_does_not_end_with_a_blank_line() {
    for args in [vec!["--help"], vec!["model", "--help"]] {
        let (stdout, _, code) = run(&args);
        assert_eq!(code, 0, "{args:?} exits 0");
        assert!(
            stdout.contains("Usage:"),
            "{args:?} prints a page, got: {stdout:?}"
        );
        assert!(
            !stdout.ends_with("\n\n"),
            "{args:?} must not end with a blank line, got: {stdout:?}"
        );
    }
}

// clap's own suggestion for a misspelt option was thrown away; it is what a
// user needs most on the page that names forty flags.
#[test]
fn a_misspelt_option_gets_claps_suggestion() {
    let (_, stderr, code) = run(&["--provder", "x"]);
    assert_eq!(code, 1);
    assert!(
        stderr.contains("Unknown option: --provder. Did you mean --provider?"),
        "got: {stderr}"
    );

    // A word that is not a flag still reports as an argument, without a
    // suggestion that would name an option nobody typed.
    let (_, stderr, code) = run(&["man", "extra"]);
    assert_eq!(code, 1);
    assert!(
        stderr.contains("Unexpected argument: extra"),
        "got: {stderr}"
    );
}
