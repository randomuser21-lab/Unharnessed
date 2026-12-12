//! Leading global-flag scanning, ported from `cli/global-flags.ts`. Both the
//! public command router and the arg parser must agree on which token is the
//! subcommand, so flag consumption mirrors `parse_args` exactly. The flag
//! lists are derived from the clap `Cli` surface (`args::declared_flags`), so
//! the argv surface is declared in exactly one place.

use std::collections::HashSet;

use crate::args::declared_flags;

/// Value flags that also accept free-form text starting with a single dash.
const FREEFORM_VALUE_FLAGS: [&str; 1] = ["--autonomous-gate"];
/// Prompt value flags whose text may look like a long option.
const PROMPT_VALUE_FLAGS: [&str; 2] = ["--system-prompt", "--append-system-prompt"];

/// Flags that mark a one-shot prompt run; their positional is a message.
pub const PROMPT_RUN_FLAGS: [&str; 4] =
    ["--print", "-p", "--system-prompt", "--append-system-prompt"];

/// The set of long/short spellings for every flag that consumes a value token,
/// derived from the clap `Cli` surface (including `--resume`/`-r`).
fn value_flag_spellings() -> &'static HashSet<String> {
    static SET: std::sync::OnceLock<HashSet<String>> = std::sync::OnceLock::new();
    SET.get_or_init(|| {
        let mut set: HashSet<String> = HashSet::new();
        for meta in declared_flags() {
            if meta.takes_value {
                set.insert(format!("--{}", meta.long));
                for short in meta.shorts {
                    set.insert(format!("-{short}"));
                }
            }
        }
        // `--resume`/`-r` optionally consume a value; treat them as value
        // flags here so the scanner skips a following selector.
        set.insert("--resume".to_string());
        set.insert("-r".to_string());
        set
    })
}

/// The set of long/short spellings for every boolean (no-value) flag,
/// derived from the clap `Cli` surface.
fn boolean_flag_spellings() -> &'static HashSet<String> {
    static SET: std::sync::OnceLock<HashSet<String>> = std::sync::OnceLock::new();
    SET.get_or_init(|| {
        let mut set: HashSet<String> = HashSet::new();
        for meta in declared_flags() {
            if !meta.takes_value {
                set.insert(format!("--{}", meta.long));
                for short in meta.shorts {
                    set.insert(format!("-{short}"));
                }
            }
        }
        set
    })
}

/// A parsed short-flag cluster (`-pc`, `-pr<selector>`, `-cr`): the boolean
/// shorts seen before any value short, plus the `-r` remainder when present
/// (`Some(None)` = a trailing bare `-r` that may consume the next token,
/// `Some(Some(value))` = an attached `-r<value>`/`-r=<value>`).
struct ShortCluster {
    bool_shorts: Vec<char>,
    /// Three states, all load-bearing (absent / bare / attached value), so the
    /// nested `Option` is the model rather than an accident.
    #[allow(clippy::option_option)]
    resume: Option<Option<String>>,
}

/// Parse a short cluster the way clap does: boolean shorts may combine, and
/// the only value-taking short (`-r`) consumes the attached remainder (or,
/// at the end of the cluster, a following selector under the `--resume`
/// rule). Returns `None` for non-clusters and clusters with an unknown
/// short (clap owns that error; the scanner keeps its old fallback).
fn parse_short_cluster(arg: &str) -> Option<ShortCluster> {
    let rest = arg.strip_prefix('-')?;
    if rest.is_empty() || rest.starts_with('-') {
        return None;
    }
    let boolean_flags = boolean_flag_spellings();
    let mut cluster = ShortCluster {
        bool_shorts: Vec::new(),
        resume: None,
    };
    for (index, short) in rest.char_indices() {
        if boolean_flags.contains(&format!("-{short}")) {
            cluster.bool_shorts.push(short);
        } else if short == 'r' {
            let remainder = &rest[index + short.len_utf8()..];
            cluster.resume = Some(match remainder.strip_prefix('=') {
                Some(value) => Some(value.to_string()),
                None if remainder.is_empty() => None,
                None => Some(remainder.to_string()),
            });
            break;
        } else {
            return None;
        }
    }
    Some(cluster)
}

/// True when `arg` is a short cluster carrying `short` as a boolean short
/// (a short after `-r` is part of its value, not a flag).
fn short_cluster_has(arg: &str, short: char) -> bool {
    parse_short_cluster(arg).is_some_and(|cluster| cluster.bool_shorts.contains(&short))
}

/// True when parseArgs consumes the token after `args[index]` as part of the
/// flag at `args[index]`, mirroring `consumesFollowingToken`.
fn consumes_following_token(args: &[String], index: usize) -> bool {
    let Some(next) = args.get(index + 1) else {
        return false;
    };
    if next == "--" {
        return false;
    }
    let arg = args[index].as_str();
    // `--resume`/`-r` has its own rule: a selector never starts with `-` or `@`.
    if arg == "--resume" || arg == "-r" {
        return !next.starts_with('-') && !next.starts_with('@');
    }
    // Short clusters (`-pc`, `-pr<selector>`): only a trailing bare `-r`
    // consumes the following token (under the `--resume` rule above);
    // boolean shorts and an attached `-r` remainder consume nothing.
    if arg.len() > 2 {
        if let Some(cluster) = parse_short_cluster(arg) {
            return cluster.resume == Some(None)
                && !next.starts_with('-')
                && !next.starts_with('@');
        }
    }
    let value_flags = value_flag_spellings();
    if value_flags.contains(arg) {
        if PROMPT_VALUE_FLAGS.contains(&arg) {
            return true;
        }
        // A free-form value may start with a single `-` but not `--`; other
        // value flags consume any non-`-` token (an `@file` after `--model`
        // is its value, as in the TS product).
        return if FREEFORM_VALUE_FLAGS.contains(&arg) {
            !next.starts_with("--")
        } else {
            !next.starts_with('-')
        };
    }
    if arg == "--print" || arg == "-p" {
        return !next.starts_with('@') && (!next.starts_with('-') || next.starts_with("---"));
    }
    let boolean_flags = boolean_flag_spellings();
    arg.starts_with("--")
        && !arg.contains('=')
        && !boolean_flags.contains(arg)
        && !next.starts_with('-')
        && !next.starts_with('@')
}

/// Which argv positions play which role for the agent-launch rewrite
/// (`args::agent_args`): the messages and `@file` arguments (and the `--`
/// before them), the flags that chose the conversation (`--continue`,
/// `--resume`/`--fork` with their value), and `--no-session`. This is argv
/// surgery, not parsing: clap produces the values, this produces the indices.
#[derive(Debug, Clone, Default)]
pub struct ArgIndexSets {
    pub positional: Vec<usize>,
    pub selecting: Vec<usize>,
    pub unsaved: Vec<usize>,
    /// `true` when a bare `--resume`/`-r` (no selector) was seen.
    pub resume_bare: bool,
    /// The `--resume`/`-r`/`--resume=` selector value, when present.
    pub resume: Option<String>,
    /// The message tokens (positionals that are not `@file` arguments).
    pub messages: Vec<String>,
    /// The `@file` argument paths (the `@` stripped), before any `--`.
    pub file_args: Vec<String>,
    /// `true` when a bare `-` token (an unknown option in the TS product) was
    /// seen among the positionals.
    pub bare_dash: bool,
}

/// Compute the positional/selecting/unsaved argv indices, mirroring the index
/// bookkeeping of `parse_args`. `args` is the post-routing argv (with the
/// internal runtime marker at index 0 when present).
pub fn scan_arg_indices(args: &[String]) -> ArgIndexSets {
    use crate::args::INTERNAL_RUNTIME_COMMAND_MARKER;
    let internal = args.first().map(String::as_str) == Some(INTERNAL_RUNTIME_COMMAND_MARKER);
    let first = usize::from(internal);
    let mut sets = ArgIndexSets::default();
    let value_flags = value_flag_spellings();
    let boolean_flags = boolean_flag_spellings();
    let mut end_of_options = false;
    let mut i = first;
    while i < args.len() {
        let arg = args[i].as_str();
        if end_of_options {
            sets.positional.push(i);
            sets.messages.push(arg.to_string());
            i += 1;
            continue;
        }
        if arg == "--" {
            end_of_options = true;
            sets.positional.push(i);
            i += 1;
            continue;
        }
        match arg {
            "--continue" | "-c" => sets.selecting.push(i),
            "--resume" | "-r" => {
                sets.selecting.push(i);
                match args.get(i + 1) {
                    Some(next)
                        if !next.starts_with('-') && !next.starts_with('@') && !next.is_empty() =>
                    {
                        sets.resume = Some(next.clone());
                        sets.selecting.push(i + 1);
                        i += 1;
                    }
                    Some(next) if next.is_empty() => {
                        sets.resume_bare = true;
                        sets.selecting.push(i + 1);
                        i += 1;
                    }
                    _ => sets.resume_bare = true,
                }
            }
            "--fork" => {
                sets.selecting.push(i);
                if consumes_following_token(args, i) {
                    sets.selecting.push(i + 1);
                    i += 1;
                }
            }
            "--no-session" => sets.unsaved.push(i),
            "--print" | "-p" => {
                if let Some(next) = args.get(i + 1) {
                    if !next.starts_with('@') && (!next.starts_with('-') || next.starts_with("---"))
                    {
                        sets.positional.push(i + 1);
                        sets.messages.push(next.clone());
                        i += 1;
                    }
                }
            }
            _ if arg.starts_with("--resume=") => {
                sets.selecting.push(i);
                let value = &arg["--resume=".len()..];
                if value.is_empty() {
                    sets.resume_bare = true;
                } else {
                    sets.resume = Some(value.to_string());
                }
            }
            // `-r=<value>` is the short spelling of `--resume=<value>`; clap
            // accepts it, so the scanner must too (a bare `-r=` is resume_bare).
            _ if arg.starts_with("-r=") => {
                sets.selecting.push(i);
                let value = &arg["-r=".len()..];
                if value.is_empty() {
                    sets.resume_bare = true;
                } else {
                    sets.resume = Some(value.to_string());
                }
            }
            // Short clusters clap accepts: boolean shorts combined
            // (`-pc`), with `-r` taking the attached remainder as its
            // selector (`-r<id>`, `-pr<id>`) or, trailing bare, a following
            // selector. The indices/messages match what clap dispatched.
            _ if parse_short_cluster(arg).is_some_and(|cluster| {
                cluster.bool_shorts.len() > 1
                    || cluster.resume.is_some()
                    || (cluster.bool_shorts.len() == 1 && arg.len() > 2)
            }) =>
            {
                let cluster = parse_short_cluster(arg).expect("guard checked the cluster");
                // One argv index, listed once even when the cluster carries
                // both `-c` and `-r`.
                let selecting_pushed = cluster.bool_shorts.contains(&'c');
                if selecting_pushed {
                    sets.selecting.push(i);
                }
                match cluster.resume {
                    Some(Some(value)) if value.is_empty() => {
                        if !selecting_pushed {
                            sets.selecting.push(i);
                        }
                        sets.resume_bare = true;
                    }
                    Some(Some(value)) => {
                        if !selecting_pushed {
                            sets.selecting.push(i);
                        }
                        sets.resume = Some(value);
                    }
                    Some(None) => {
                        if !selecting_pushed {
                            sets.selecting.push(i);
                        }
                        match args.get(i + 1) {
                            Some(next)
                                if !next.starts_with('-')
                                    && !next.starts_with('@')
                                    && !next.is_empty() =>
                            {
                                sets.resume = Some(next.clone());
                                sets.selecting.push(i + 1);
                                i += 1;
                            }
                            Some(next) if next.is_empty() => {
                                sets.resume_bare = true;
                                sets.selecting.push(i + 1);
                                i += 1;
                            }
                            _ => sets.resume_bare = true,
                        }
                    }
                    None if cluster.bool_shorts.contains(&'p') => {
                        if let Some(next) = args.get(i + 1) {
                            if !next.starts_with('@')
                                && (!next.starts_with('-') || next.starts_with("---"))
                            {
                                sets.positional.push(i + 1);
                                sets.messages.push(next.clone());
                                i += 1;
                            }
                        }
                    }
                    None => {}
                }
            }
            _ if arg.starts_with('@') => {
                sets.positional.push(i);
                sets.file_args.push(arg[1..].to_string());
            }
            _ if boolean_flags.contains(arg) => {}
            _ if value_flags.contains(arg) => {
                if consumes_following_token(args, i) {
                    i += 1;
                }
            }
            _ if arg.starts_with("--fork=") => sets.selecting.push(i),
            // `--flag=value` forms are self-contained; never positional.
            _ if arg.starts_with("--") && arg.contains('=') => {}
            "-" => {
                sets.positional.push(i);
                sets.bare_dash = true;
            }
            _ => {
                sets.positional.push(i);
                sets.messages.push(arg.to_string());
            }
        }
        i += 1;
    }
    sets
}

/// The first positional argument, skipping global flags the way parseArgs does.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FirstPositionalArgument {
    pub index: usize,
    pub value: String,
    /// True when the token only became positional because of a `--` terminator.
    pub after_separator: bool,
}

/// Find the first positional argument, mirroring `findFirstPositionalArgument`.
pub fn find_first_positional_argument(args: &[String]) -> Option<FirstPositionalArgument> {
    let mut index = 0;
    while index < args.len() {
        let arg = args[index].as_str();
        if arg == "--" {
            return args.get(index + 1).map(|value| FirstPositionalArgument {
                index: index + 1,
                value: value.clone(),
                after_separator: true,
            });
        }
        if arg.starts_with('-') {
            if consumes_following_token(args, index) {
                index += 1;
            }
            index += 1;
            continue;
        }
        return Some(FirstPositionalArgument {
            index,
            value: arg.to_string(),
            after_separator: false,
        });
    }
    None
}

/// True when the first positional names a command instead of a message.
pub fn is_command_positional(
    positional: Option<&FirstPositionalArgument>,
    public_commands: &HashSet<&str>,
    removed_commands: &HashSet<&str>,
) -> bool {
    match positional {
        None => false,
        Some(p) if p.after_separator => false,
        Some(p) => {
            let value = p.value.as_str();
            public_commands.contains(value) || removed_commands.contains(value)
        }
    }
}

/// Move leading global flags behind the subcommand they were written in front
/// of, mirroring `rotateGlobalFlagsBeforeCommand`.
pub fn rotate_global_flags_before_command(
    args: &[String],
    public_commands: &HashSet<&str>,
    removed_commands: &HashSet<&str>,
) -> Vec<String> {
    let positional = find_first_positional_argument(args);
    let Some(positional) = positional else {
        return args.to_vec();
    };
    if positional.index == 0
        || !is_command_positional(Some(&positional), public_commands, removed_commands)
    {
        return args.to_vec();
    }
    if args[..positional.index].iter().any(|arg| {
        PROMPT_RUN_FLAGS.contains(&arg.as_str())
            || arg == "--version"
            || arg == "-v"
            || short_cluster_has(arg, 'p')
            || short_cluster_has(arg, 'v')
    }) {
        return args.to_vec();
    }
    // `mcp` parses its own argv strictly (`require_count` /
    // `parse_mcp_add_args`), so a rotated `--offline` or `--model X` becomes
    // an unknown option: consume the leading global flags instead of rotating
    // them after the subcommand.
    if positional.value == "mcp" {
        let mut consumed = vec![positional.value];
        consumed.extend_from_slice(&args[positional.index + 1..]);
        return consumed;
    }
    let moved = &args[..positional.index];
    let rest = &args[positional.index + 1..];
    let separator_index = rest.iter().position(|arg| arg == "--");
    let mut rotated = vec![positional.value];
    match separator_index {
        None => {
            rotated.extend(rest.iter().cloned());
            rotated.extend(moved.iter().cloned());
        }
        Some(sep) => {
            rotated.extend(rest[..sep].iter().cloned());
            rotated.extend(moved.iter().cloned());
            rotated.extend(rest[sep..].iter().cloned());
        }
    }
    rotated
}

/// The command path a `help` request names, with global run flags (and their
/// values) excluded, mirroring `extractHelpCommandPath`.
pub fn extract_help_command_path(args: &[String], from: usize) -> Option<Vec<String>> {
    let mut path: Vec<String> = Vec::new();
    let mut index = from;
    while index < args.len() {
        let arg = args[index].as_str();
        if arg == "--" {
            return None;
        }
        if arg == "--help" || arg == "-h" {
            return if path.is_empty() { None } else { Some(path) };
        }
        if arg.starts_with('-') {
            if consumes_following_token(args, index) {
                index += 1;
            }
            index += 1;
            continue;
        }
        path.push(arg.to_string());
        index += 1;
    }
    Some(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(std::string::ToString::to_string).collect()
    }

    fn sets() -> (HashSet<&'static str>, HashSet<&'static str>) {
        let mut public = HashSet::new();
        public.insert("status");
        let mut removed = HashSet::new();
        removed.insert("daemon");
        (public, removed)
    }

    #[test]
    fn rotates_flags_before_command() {
        let (public, removed) = sets();
        let rotated =
            rotate_global_flags_before_command(&args(&["--offline", "status"]), &public, &removed);
        assert_eq!(rotated, args(&["status", "--offline"]));
    }

    #[test]
    fn consumes_leading_global_flags_before_strict_argv_command() {
        // `--model x mcp list` used to rotate into `mcp list --model x`, which
        // mcp's strict argv parser rejected ("Usage: mcp list").
        let public: HashSet<&str> = HashSet::from(["mcp"]);
        let removed: HashSet<&str> = HashSet::new();
        let rotated = rotate_global_flags_before_command(
            &args(&["--model", "x", "mcp", "list"]),
            &public,
            &removed,
        );
        assert_eq!(rotated, args(&["mcp", "list"]));
    }

    #[test]
    fn keeps_flags_for_prompt_runs() {
        let (public, removed) = sets();
        let rotated =
            rotate_global_flags_before_command(&args(&["-p", "status"]), &public, &removed);
        assert_eq!(rotated, args(&["-p", "status"]));
    }

    #[test]
    fn keeps_version_ahead_of_routing() {
        let (public, removed) = sets();
        let rotated =
            rotate_global_flags_before_command(&args(&["--version", "status"]), &public, &removed);
        assert_eq!(rotated, args(&["--version", "status"]));
    }

    #[test]
    fn skips_consumed_flag_values() {
        let (public, removed) = sets();
        let rotated = rotate_global_flags_before_command(
            &args(&["--provider", "status", "status"]),
            &public,
            &removed,
        );
        assert_eq!(rotated, args(&["status", "--provider", "status"]));
    }

    #[test]
    fn extracts_help_path_skipping_flag_values() {
        let path = extract_help_command_path(&args(&["--offline", "status"]), 1);
        assert_eq!(path, Some(args(&["status"])));
        // `help --resume status` asks about nothing: status is the resume selector.
        let path = extract_help_command_path(&args(&["help", "--resume", "status"]), 1);
        assert_eq!(path, Some(Vec::<String>::new()));
        let path = extract_help_command_path(&args(&["help", "--offline", "status"]), 1);
        assert_eq!(path, Some(args(&["status"])));
        let path = extract_help_command_path(&args(&["help", "--", "status"]), 1);
        assert_eq!(path, None);
    }

    // The derived value/boolean spelling sets are the new single source of
    // truth for the scanner (replacing the old hand-kept GLOBAL_*_FLAGS const
    // lists): a flag declared with the wrong arity would drop out of the right
    // set and break rotation/help scanning.
    #[test]
    fn derived_flag_spellings_cover_the_declared_surface() {
        let value = value_flag_spellings();
        let boolean = boolean_flag_spellings();
        // Value flags (long + the multi-char shorts normalized away, plus the
        // optional-value `--resume`/`-r`).
        for long in ["--model", "--provider", "--mode", "--system-prompt"] {
            assert!(value.contains(long), "{long} should be a value flag");
        }
        assert!(value.contains("--resume") && value.contains("-r"));
        // Boolean flags.
        for long in [
            "--offline",
            "--verbose",
            "--no-session",
            "--continue",
            "--print",
        ] {
            assert!(boolean.contains(long), "{long} should be a boolean flag");
        }
        // The two sets are disjoint on the long names.
        for long in ["--model", "--offline"] {
            assert!(
                value.contains(long) != boolean.contains(long),
                "{long} in exactly one set"
            );
        }
    }
}
