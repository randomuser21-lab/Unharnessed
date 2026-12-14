use super::*;

fn parse(args: &[&str]) -> Args {
    let args: Vec<String> = args.iter().map(std::string::ToString::to_string).collect();
    parse_args(&args)
}

fn last_error(args: &Args) -> &str {
    // Every diagnostic is fatal, so the last one is the one the launch exits on.
    args.diagnostics
        .last()
        .map_or_default(|d| d.message.as_str())
}

/// The agent's arguments, and what the agent then reads in them.
fn for_agent(args: &[&str]) -> (Vec<String>, Args) {
    let args: Vec<String> = args.iter().map(std::string::ToString::to_string).collect();
    let out = agent_args(&parse_args(&args), AgentOn::Launch);
    let read = parse_args(&out);
    (out, read)
}

/// The agent's arguments for another conversation than the launch's.
fn for_agent_on(args: &[&str], on: AgentOn) -> Vec<String> {
    let args: Vec<String> = args.iter().map(std::string::ToString::to_string).collect();
    agent_args(&parse_args(&args), on)
}

// How an agent started on another conversation could open the wrong
// one: what chose the launch's stays, and wins over the one named; its
// value stays alone and becomes a message (refused in ACP mode);
// `--fork=<id>` is not seen as a choice; `--no-session` stays on a
// saved conversation, which then does not open, or goes from a new
// one, which is then saved against the launch's word.
#[test]
fn agent_args_for_another_conversation_drop_what_chose_the_first() {
    let launch = ["--model", "gpt-5", "--fork", "abc", "--no-session", "hi"];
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
            "--fork",
            "abc",
            "--no-session",
            "--mode",
            "acp"
        ]
    );

    for chose in [&["-c"][..], &["--continue"], &["--fork", "abc"]] {
        let launch = [chose, &["--provider", "openai"]].concat();
        for on in [AgentOn::New, AgentOn::Saved] {
            assert_eq!(
                for_agent_on(&launch, on),
                ["--provider", "openai", "--mode", "acp"],
                "{chose:?}"
            );
        }
    }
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
    // The agent's argv is rebuilt from the parsed launch, so it carries the
    // canonical long spelling whatever the launch typed; the choice it names
    // (`--continue`) is the same one.
    assert_eq!(out, ["--continue", "--mode", "acp"]);
    assert!(read.continue_ && !read.no_session && read.file_args.is_empty());
    assert_eq!(read.mode, Some(Mode::Acp));

    // A value stays with its option, whatever it looks like.
    let (out, read) = for_agent(&[
        "--system-prompt",
        "be brief",
        "--fork",
        "abc",
        "fix the tests",
        "--append-system-prompt",
        "--not-an-option",
    ]);
    assert_eq!(read.system_prompt.as_deref(), Some("be brief"));
    assert_eq!(read.fork.as_deref(), Some("abc"));
    assert_eq!(read.append_system_prompt, ["--not-an-option"]);
    assert!(read.messages.is_empty() && !out.contains(&"fix the tests".to_string()));

    // The launch's own mode does not win over the agent's.
    let (_, read) = for_agent(&["--mode", "json", "hello"]);
    assert_eq!(read.mode, Some(Mode::Acp));

    // A command's own argv never reaches the agent rewrite with a marker: the
    // subcommands are parsed by clap and never spawn an agent.
    let (out, _) = for_agent(&["--provider", "openai", "hello"]);
    assert_eq!(out, ["--provider", "openai", "--mode", "acp"]);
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
fn end_of_options_marker() {
    let parsed = parse(&["--", "-x", "--mode"]);
    assert_eq!(parsed.messages, vec!["-x", "--mode"]);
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
    // A value given to a boolean flag: the flag exists, the value is what it
    // cannot take.
    assert_eq!(
        last_error(&parse(&["--print=1"])),
        "Option --print takes no value"
    );
    // A multi-character single-dash token is an unknown option, not a
    // positional message (clap names the first short it cannot resolve).
    assert_eq!(last_error(&parse(&["-nt", "hello"])), "Unknown option: -n");
    // A word where the command takes none is an argument, not an option:
    // "Unknown option: extra" sent the user looking for a flag nobody typed.
    assert_eq!(
        last_error(&parse(&["man", "extra"])),
        "Unexpected argument: extra"
    );
}

#[test]
fn bare_dash_is_unknown_option() {
    assert_eq!(last_error(&parse(&["-"])), "Unknown option: -");
}

#[test]
fn model_list_is_a_subcommand_and_the_old_flag_is_unknown() {
    // The flag the product used to ship is gone, not hidden.
    assert_eq!(
        last_error(&parse(&["--list-models"])),
        "Unknown option: --list-models"
    );

    let bare = parse(&["model", "list"]);
    assert_eq!(bare.list_models, Some(None));
    assert_eq!(bare.messages.len(), 0);

    let search = parse(&["model", "list", "gpt"]);
    assert_eq!(search.list_models, Some(Some("gpt".to_string())));
    assert_eq!(search.messages.len(), 0);
}

#[test]
fn resume_arrives_only_through_the_internal_flag() {
    // The public spellings are gone: the ordinary unknown-option error.
    assert_eq!(
        last_error(&parse(&["--resume", "abc"])),
        "Unknown option: --resume"
    );
    assert_eq!(last_error(&parse(&["-r", "abc"])), "Unknown option: -r");

    // The internal wire the terminal UI's agent is started with still selects.
    assert_eq!(
        parse(&["--unharnessed-resume=abc"]).resume.as_deref(),
        Some("abc")
    );
    assert_eq!(
        parse(&["--unharnessed-resume", "abc"]).resume.as_deref(),
        Some("abc")
    );
}

#[test]
fn at_file_after_separator_is_a_message() {
    let parsed = parse(&["--", "@foo"]);
    assert_eq!(parsed.file_args.len(), 0);
    assert_eq!(parsed.messages, ["@foo"]);
}

// Fixes from the wave-2 review: value flags consume an `@file` value,
// `--fork=<id>` is a conversation selector, a free-form flag rejects a
// `--`-prefixed value, and the value_name is stripped from diagnostics.
#[test]
fn value_flag_consumes_at_value_and_fork_equals_selects() {
    let parsed = parse(&["--model", "@x", "hi"]);
    assert_eq!(parsed.model.as_deref(), Some("@x"));
    assert_eq!(parsed.file_args.len(), 0);
    // `--fork=<id>` is a selecting argument (dropped for New/Saved).
    let launch = ["--fork=abc", "--provider", "openai"];
    let args: Vec<String> = launch
        .iter()
        .map(std::string::ToString::to_string)
        .collect();
    let out = agent_args(&parse_args(&args), AgentOn::New);
    assert_eq!(out, ["--provider", "openai", "--mode", "acp"]);
}

#[test]
fn requires_value_names_only_the_flag() {
    assert_eq!(last_error(&parse(&["--mode"])), "--mode requires a value");
}

#[test]
fn a_short_flag_with_an_equals_value_names_no_invented_option() {
    // clap hands back the `=` it could not place, so the message used to read
    // "Unknown option: -=", which is not a word anyone typed.
    for args in [["-c=1"], ["-p=1"]] {
        let parsed = parse(&args);
        let error = last_error(&parsed);
        assert!(
            error.contains("separate the value with a space"),
            "{args:?}: {error}"
        );
        assert!(!error.contains("-="), "{args:?}: {error}");
    }
}

#[test]
fn separator_is_the_real_one_not_an_option_value() {
    // `@a` before `--` is a file; `@b` after it is a message.
    let parsed = parse(&["@a", "--", "@b"]);
    assert_eq!(parsed.file_args, ["a"]);
    assert_eq!(parsed.messages, ["@b"]);

    // `--` as an allow-hyphen value is NOT the separator: the following
    // `@b` is still a file argument, not a message.
    let parsed = parse(&["--system-prompt", "--", "@b"]);
    assert_eq!(parsed.system_prompt.as_deref(), Some("--"));
    assert_eq!(parsed.file_args, ["b"]);
    assert!(parsed.messages.is_empty(), "{:?}", parsed.messages);

    let parsed = parse(&["--append-system-prompt", "--", "hello"]);
    assert_eq!(parsed.append_system_prompt, ["--"]);
    assert_eq!(parsed.messages, ["hello"]);

    // `=` form carries the value inline; nothing is consumed.
    let parsed = parse(&["--system-prompt=--", "@b"]);
    assert_eq!(parsed.system_prompt.as_deref(), Some("--"));
    assert_eq!(parsed.file_args, ["b"]);
}

#[test]
fn bare_dash_rejected_only_before_the_separator() {
    let parsed = parse(&["--", "-"]);
    assert_eq!(parsed.messages, ["-"]);
    assert!(
        !parsed.diagnostics.iter().any(|d| d.message.contains("Unknown option: -")),
        "{:?}",
        parsed.diagnostics
    );
    let parsed = parse(&["-"]);
    assert!(
        parsed.diagnostics.iter().any(|d| d.message == "Unknown option: -"),
        "{:?}",
        parsed.diagnostics
    );
}

#[test]
fn help_token_prescan_shapes() {
    let v = |xs: &[&str]| xs.iter().map(|s| s.to_string()).collect::<Vec<_>>();
    assert!(!help_token_present(&v(&["hello"])));
    assert!(!help_token_present(&v(&["--model", "x"])));
    assert!(!help_token_present(&v(&["--model=-h"])));
    assert!(help_token_present(&v(&["--help"])));
    assert!(help_token_present(&v(&["-h"])));
    assert!(help_token_present(&v(&["-ph"])));
    assert!(help_token_present(&v(&["--help=true"])));
    // Help still routes through the probe when present.
    assert_eq!(help_request(&v(&["--help"])), Some(Vec::<String>::new()));
    assert_eq!(help_request(&v(&["hello"])), None);
}
