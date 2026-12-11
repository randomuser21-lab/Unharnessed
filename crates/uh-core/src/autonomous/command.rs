//! `/autonomous` slash command parsing and status formatting.
//! Moved from the standalone `slash_command_args.rs` (306 lines).

//! Session slash-command argument parsing and status formatting for
//! `/autonomous`. Ports of agent-session.ts `_parseAutonomousSlashCommand`,
//! `parseAutonomousBudgetOptions`, and `_formatAutonomousStatus`; the strings
//! are user-facing and byte-identical.

use super::{AgentAutonomousConfig, AgentAutonomousStatus, UNLIMITED_AUTONOMOUS_LIMIT};
use crate::skills::parse_command_args;

pub const AUTONOMOUS_BUDGET_USAGE: &str = "Usage: /autonomous [status|off] or /autonomous on [--max-continuations <n|unlimited>] [--max-turns <n|unlimited>] [--max-tokens <n|unlimited>] [--timeout-ms <n|unlimited>] [--gate <command>] [--gate-retries <n>] [--gate-timeout-ms <n>]";

/// A parsed `/autonomous` argument string.
#[derive(Debug, Clone, PartialEq)]
pub enum AutonomousCommand {
    Status,
    On { config: AgentAutonomousConfig },
    Off,
}

/// Parse `/autonomous [status|off|on [--max-continuations <n>] ...]`.
///
/// # Errors
///
/// Returns a usage-error string for an unexpected subcommand, trailing
/// arguments after `status`/`off`, or invalid budget options.
pub fn parse_autonomous_command(args: &str) -> Result<AutonomousCommand, String> {
    let tokens = parse_command_args(args);
    if tokens.is_empty() || tokens[0].to_lowercase() == "status" {
        if tokens.len() > 1 {
            return Err(format!(
                "Unexpected autonomous argument: {}. {AUTONOMOUS_BUDGET_USAGE}",
                tokens[1]
            ));
        }
        return Ok(AutonomousCommand::Status);
    }
    let subcommand = tokens[0].to_lowercase();
    if subcommand == "on" || subcommand == "enable" || subcommand == "enabled" {
        return Ok(AutonomousCommand::On {
            config: parse_autonomous_budget_options(&tokens[1..])?,
        });
    }
    if subcommand == "off" || subcommand == "disable" || subcommand == "disabled" {
        if tokens.len() > 1 {
            return Err(format!(
                "Unexpected autonomous argument: {}. {AUTONOMOUS_BUDGET_USAGE}",
                tokens[1]
            ));
        }
        return Ok(AutonomousCommand::Off);
    }
    Err(AUTONOMOUS_BUDGET_USAGE.to_string())
}

/// `/autonomous` budget flags mirror the `--autonomous-*` CLI options; the
/// CLI spelling is accepted as an alias.
const AUTONOMOUS_BUDGET_FLAGS: [&str; 7] = [
    "max-continuations",
    "max-turns",
    "max-tokens",
    "timeout-ms",
    "gate",
    "gate-retries",
    "gate-timeout-ms",
];

/// `parseAutonomousBudgetOptions`: `--flag value` and `--flag=value` pairs.
///
/// # Errors
///
/// Returns a usage-error string for an unknown budget flag or a missing or
/// invalid flag value.
pub fn parse_autonomous_budget_options(tokens: &[String]) -> Result<AgentAutonomousConfig, String> {
    let mut config = AgentAutonomousConfig::default();
    let mut gate_commands: Vec<String> = Vec::new();
    let mut index = 0;
    while index < tokens.len() {
        let token = &tokens[index];
        if !token.starts_with("--") {
            return Err(format!(
                "Unexpected autonomous argument: {token}. {AUTONOMOUS_BUDGET_USAGE}"
            ));
        }
        let (raw_flag, inline_value) = match token.find('=') {
            Some(equals) => (&token[..equals], Some(token[equals + 1..].to_string())),
            None => (token.as_str(), None),
        };
        let flag = raw_flag
            .strip_prefix("--autonomous-")
            .unwrap_or(raw_flag.strip_prefix("--").unwrap_or(raw_flag));
        if !AUTONOMOUS_BUDGET_FLAGS.contains(&flag) {
            return Err(format!(
                "Unknown autonomous budget flag: {raw_flag}. {AUTONOMOUS_BUDGET_USAGE}"
            ));
        }
        let mut value = inline_value;
        if value.is_none() {
            let next = tokens.get(index + 1);
            match next {
                None => {
                    return Err(format!(
                        "Missing value for {raw_flag}. {AUTONOMOUS_BUDGET_USAGE}"
                    ));
                }
                Some(next) if next.starts_with("--") => {
                    return Err(format!(
                        "Missing value for {raw_flag}. {AUTONOMOUS_BUDGET_USAGE}"
                    ));
                }
                Some(next) => {
                    value = Some(next.clone());
                    index += 1;
                }
            }
        }
        let value = value
            .filter(|value| !value.is_empty())
            .ok_or_else(|| format!("Missing value for {raw_flag}. {AUTONOMOUS_BUDGET_USAGE}"))?;
        match flag {
            "gate" => gate_commands.push(value),
            "gate-retries" => {
                let gates = config.gates.get_or_insert_with(Default::default);
                gates.max_retries = Some(parse_budget_int(flag, &value, false)?);
            }
            "gate-timeout-ms" => {
                let gates = config.gates.get_or_insert_with(Default::default);
                gates.timeout_ms = Some(parse_budget_int(flag, &value, false)?);
            }
            "max-continuations" => {
                config.max_continuations = Some(parse_budget_int(flag, &value, true)?);
            }
            "max-turns" => config.max_turns = Some(parse_budget_int(flag, &value, true)?),
            "max-tokens" => config.max_tokens = Some(parse_budget_int(flag, &value, true)?),
            "timeout-ms" => config.timeout_ms = Some(parse_budget_int(flag, &value, true)?),
            _ => unreachable!("flag membership checked above"),
        }
        index += 1;
    }
    if !gate_commands.is_empty() {
        let gates = config.gates.get_or_insert_with(Default::default);
        gates.commands = Some(gate_commands);
    }
    // Named budget flags define the whole budget: any limit the user did not
    // name stops cutting the run short. With no budget flags at all, the
    // configured or default limits still apply.
    if config.max_continuations.is_some()
        || config.max_turns.is_some()
        || config.max_tokens.is_some()
        || config.timeout_ms.is_some()
    {
        config.max_continuations = config
            .max_continuations
            .or(Some(UNLIMITED_AUTONOMOUS_LIMIT));
        config.max_turns = config.max_turns.or(Some(UNLIMITED_AUTONOMOUS_LIMIT));
        config.max_tokens = config.max_tokens.or(Some(UNLIMITED_AUTONOMOUS_LIMIT));
        config.timeout_ms = config.timeout_ms.or(Some(UNLIMITED_AUTONOMOUS_LIMIT));
    }
    Ok(config)
}

/// `parseAutonomousBudgetInt`: positive integer, commas/underscores accepted
/// as digit separators, `unlimited` when allowed.
fn parse_budget_int(flag: &str, value: &str, allow_unlimited: bool) -> Result<u64, String> {
    if allow_unlimited && value.to_lowercase() == "unlimited" {
        return Ok(UNLIMITED_AUTONOMOUS_LIMIT);
    }
    let digits: String = value.chars().filter(|c| *c != ',' && *c != '_').collect();
    if digits.is_empty() || digits.starts_with('0') || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return Err(format!(
            "--{flag} must be a positive integer{}. {AUTONOMOUS_BUDGET_USAGE}",
            if allow_unlimited {
                " or \"unlimited\""
            } else {
                ""
            }
        ));
    }
    let parsed = digits.parse::<u64>().map_err(|_| {
        format!(
            "--{flag} must be a positive integer{}. {AUTONOMOUS_BUDGET_USAGE}",
            if allow_unlimited {
                " or \"unlimited\""
            } else {
                ""
            }
        )
    })?;
    if parsed > UNLIMITED_AUTONOMOUS_LIMIT {
        return Err(format!(
            "--{flag} must not exceed {UNLIMITED_AUTONOMOUS_LIMIT}. {AUTONOMOUS_BUDGET_USAGE}"
        ));
    }
    Ok(parsed)
}

/// `formatCount` for autonomous status values: unlimited or en-US grouping.
fn format_count(value: u64) -> String {
    if value == UNLIMITED_AUTONOMOUS_LIMIT {
        "unlimited".to_string()
    } else {
        let mut grouped = String::new();
        let digits = value.to_string();
        for (index, digit) in digits.chars().enumerate() {
            if index > 0 && (digits.len() - index).is_multiple_of(3) {
                grouped.push(',');
            }
            grouped.push(digit);
        }
        grouped
    }
}

/// `_formatAutonomousStatus`: the `[autonomous-status: ...]` block.
#[must_use]
pub fn format_autonomous_status(status: &AgentAutonomousStatus) -> String {
    let state = if status.enabled { "on" } else { "off" };
    let elapsed_seconds = status.started_at.map_or(0, |started_at| {
        now_millis().saturating_sub(started_at) / 1000
    });
    let gate_summary = if status.gates.commands.is_empty() {
        "none".to_string()
    } else {
        status
            .gates
            .commands
            .iter()
            .map(|command| format!("\"{command}\""))
            .collect::<Vec<_>>()
            .join(", ")
    };
    let time_budget = if status.limits.timeout_ms == UNLIMITED_AUTONOMOUS_LIMIT {
        "unlimited".to_string()
    } else {
        format!("{}s", format_count(status.limits.timeout_ms / 1000))
    };
    format!(
        "[autonomous-status: {state}]\n\nContinuations: {}/{}. Turns: {}/{}. Tokens: {}/{}. Time: {elapsed_seconds}s/{time_budget}. Gates: {gate_summary}.",
        format_count(status.continuations_used),
        format_count(status.limits.max_continuations),
        format_count(status.turns_used),
        format_count(status.limits.max_turns),
        format_count(status.tokens_used),
        format_count(status.limits.max_tokens),
    )
}

fn now_millis() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn autonomous_command_kinds() {
        assert_eq!(
            parse_autonomous_command("").unwrap(),
            AutonomousCommand::Status
        );
        assert_eq!(
            parse_autonomous_command("STATUS").unwrap(),
            AutonomousCommand::Status
        );
        assert_eq!(
            parse_autonomous_command("off").unwrap(),
            AutonomousCommand::Off
        );
        let AutonomousCommand::On { config } = parse_autonomous_command("on").unwrap() else {
            panic!("expected on");
        };
        assert_eq!(config, AgentAutonomousConfig::default());
        let AutonomousCommand::On { config } =
            parse_autonomous_command("on --max-turns 5 --max-tokens 1,000").unwrap()
        else {
            panic!("expected on");
        };
        assert_eq!(config.max_turns, Some(5));
        assert_eq!(config.max_tokens, Some(1_000));
        // Unnamed limits become unlimited once one limit is named.
        assert_eq!(config.max_continuations, Some(UNLIMITED_AUTONOMOUS_LIMIT));
        assert_eq!(
            parse_autonomous_command("bogus").unwrap_err(),
            AUTONOMOUS_BUDGET_USAGE
        );
        assert_eq!(
            parse_autonomous_command("status extra").unwrap_err(),
            format!("Unexpected autonomous argument: extra. {AUTONOMOUS_BUDGET_USAGE}")
        );
        assert!(parse_autonomous_command("on --nope 1")
            .unwrap_err()
            .starts_with("Unknown autonomous budget flag: --nope."));
    }

    #[test]
    fn autonomous_status_format() {
        let state = crate::autonomous::create_autonomous_runtime_state(None, None);
        let status = crate::autonomous::autonomous_status(&state);
        let text = format_autonomous_status(&status);
        assert!(text.starts_with("[autonomous-status: off]"));
        assert!(text.contains("Continuations: 0/3. Turns: 0/12. Tokens: 0/80,000."));
        assert!(text.contains("Time: 0s/1,800s. Gates: none."));
    }
}
