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
    // A multi-character single-dash token is an unknown option, not a
    // positional message (clap names the first short it cannot resolve).
    assert_eq!(last_error(&parse(&["-nt", "hello"])), "Unknown option: -n");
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
    let args: Vec<String> = launch
        .iter()
        .map(std::string::ToString::to_string)
        .collect();
    let out = agent_args(&args, &parse_args(&args), AgentOn::New);
    assert_eq!(out, ["--verbose", "--mode", "acp"]);
}

#[test]
fn requires_value_names_only_the_flag() {
    assert_eq!(last_error(&parse(&["--mode"])), "--mode requires a value");
}
