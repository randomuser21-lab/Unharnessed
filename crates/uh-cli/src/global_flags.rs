//! Leading global-flag scanning, ported from `cli/global-flags.ts`. Both the
//! public command router and the arg parser must agree on which token is the
//! subcommand, so flag consumption mirrors `parse_args` exactly. The flag
//! lists are derived from the clap `Cli` surface (`args::declared_flags`), so
//! the argv surface is declared in exactly one place.

use std::collections::HashSet;

use crate::args::declared_flags;

/// Prompt value flags whose text may look like a long option.
const PROMPT_VALUE_FLAGS: [&str; 2] = ["--system-prompt", "--append-system-prompt"];

/// The set of long/short spellings for every flag that consumes a value token,
/// derived from the clap `Cli` surface (hidden flags included: the internal
/// `--unharnessed-resume` selector consumes one too).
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
    let value_flags = value_flag_spellings();
    if value_flags.contains(arg) {
        if PROMPT_VALUE_FLAGS.contains(&arg) {
            return true;
        }
        // A value flag consumes any non-`-` token (an `@file` after `--model`
        // is its value, as in the TS product).
        return !next.starts_with('-');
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

/// The command path a `help` request names, with the global run flags (and
/// their values) excluded.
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

    #[test]
    fn extracts_help_path_skipping_flag_values() {
        let path = extract_help_command_path(&args(&["--no-session", "status"]), 1);
        assert_eq!(path, Some(args(&["status"])));
        // `help --model status` asks about nothing: status is the value.
        let path = extract_help_command_path(&args(&["help", "--model", "status"]), 1);
        assert_eq!(path, Some(Vec::<String>::new()));
        let path = extract_help_command_path(&args(&["help", "--no-session", "status"]), 1);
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
        // Value flags (long + the multi-char shorts normalized away), the
        // hidden internal selector included.
        for long in ["--model", "--provider", "--mode", "--system-prompt"] {
            assert!(value.contains(long), "{long} should be a value flag");
        }
        assert!(value.contains("--unharnessed-resume"));
        // Boolean flags.
        for long in ["--no-session", "--continue", "--print"] {
            assert!(boolean.contains(long), "{long} should be a boolean flag");
        }
        // The two sets are disjoint on the long names.
        for long in ["--model", "--no-session"] {
            assert!(
                value.contains(long) != boolean.contains(long),
                "{long} in exactly one set"
            );
        }
    }
}
