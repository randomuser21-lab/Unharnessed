//! Autonomous mode: run-state accounting, limits, continuation text, gate
//! evaluation, and the per-turn continuation driver.
//!
//! The runtime state (`AutonomousRuntimeState`) tracks usage and limits for
//! one autonomous run. The [`AutonomousDriver`] trait (in [`driver`]) is the
//! policy seam the session turn loop consults after every settled turn; the
//! engine never inspects autonomous state itself.

mod driver;
mod gates;

pub use driver::{
    AutonomousDriver, AutonomousFollowUp, AutonomousFollowUpFuture, AutonomousStopReason,
    ShellAutonomousDriver,
};
pub use gates::{
    should_autonomously_continue, ChildProcessResult, GateCommandRunner, ShellGateRunner,
};

use std::collections::HashMap;

use serde::{Deserialize, Serialize};

pub const DEFAULT_AUTONOMOUS_CONTINUATION_PROMPT: &str = "No human input is available in autonomous mode. Continue working until the host evaluator, verifier, or configured autonomous limits stop the run. If you were asking the user a question, make a reasonable assumption and verify it. If you believe you are blocked, prove it with host-observable evidence, preserve that evidence, and keep looking for safe progress while budget remains. Do not end the session yourself; the verifier/evaluator decides completion when configured gates pass.";

pub const DEFAULT_MAX_CONTINUATIONS: u64 = 3;
pub const DEFAULT_MAX_TURNS: u64 = 12;
pub const DEFAULT_MAX_TOKENS: u64 = 80_000;
pub const DEFAULT_TIMEOUT_MS: u64 = 30 * 60 * 1000;
pub const DEFAULT_GATE_MAX_RETRIES: u64 = 3;
pub const DEFAULT_GATE_TIMEOUT_MS: u64 = 5 * 60 * 1000;
/// JSON-safe sentinel meaning "no cap".
pub const UNLIMITED_AUTONOMOUS_LIMIT: u64 = 9_007_199_254_740_991;

/// The durable autonomous status row's custom type (`/autonomous` output and
/// the driver's stop rows share it).
pub const AUTONOMOUS_STATUS_CUSTOM_TYPE: &str = "autonomous_status";

/// User-facing configuration (`/autonomous` options).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct AgentAutonomousConfig {
    pub enabled: Option<bool>,
    pub max_continuations: Option<u64>,
    pub max_turns: Option<u64>,
    pub max_tokens: Option<u64>,
    pub timeout_ms: Option<u64>,
    pub continuation_prompt: Option<String>,
    pub gates: Option<AgentAutonomousGateConfig>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct AgentAutonomousGateConfig {
    pub commands: Option<Vec<String>>,
    pub max_retries: Option<u64>,
    pub timeout_ms: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentAutonomousGateFailure {
    pub command: String,
    pub attempt: u64,
    pub exit_text: String,
    pub output: String,
}

/// Hard limits after normalization.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AutonomousLimits {
    pub max_continuations: u64,
    pub max_turns: u64,
    pub max_tokens: u64,
    pub timeout_ms: u64,
}

/// The durable, serializable snapshot of one autonomous run: the row the
/// `/autonomous` output and the driver's stop events publish.
///
/// It is a projection of the mutable [`AutonomousRuntimeState`] built by
/// [`autonomous_status`]: every field is copied across one-for-one except
/// the two runtime-only fields the wire row omits —
/// `continuation_prompt` (the host's prompt text, not run telemetry) and
/// `last_gate_failure_snapshot` (the in-memory retry-valve evidence). The
/// remaining fields (`enabled`, the `*_used` counters, `started_at`,
/// `limits`, `gates`, `gate_attempts`, `last_gate_failure`) map directly.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentAutonomousStatus {
    pub enabled: bool,
    pub continuations_used: u64,
    pub turns_used: u64,
    pub tokens_used: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub started_at: Option<u64>,
    pub limits: AutonomousLimits,
    pub gates: NormalizedGateConfig,
    pub gate_attempts: HashMap<String, u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_gate_failure: Option<AgentAutonomousGateFailure>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NormalizedGateConfig {
    pub commands: Vec<String>,
    pub max_retries: u64,
    pub timeout_ms: u64,
}

/// The mutable runtime state for one autonomous run.
#[derive(Debug, Clone, PartialEq)]
pub struct AutonomousRuntimeState {
    pub enabled: bool,
    pub continuations_used: u64,
    pub turns_used: u64,
    pub tokens_used: u64,
    pub started_at: Option<u64>,
    pub limits: AutonomousLimits,
    pub continuation_prompt: String,
    pub gates: NormalizedGateConfig,
    pub gate_attempts: HashMap<String, u64>,
    pub last_gate_failure: Option<AgentAutonomousGateFailure>,
    pub last_gate_failure_snapshot: Option<GitWorktreeSnapshot>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AutonomousLimitReason {
    MaxContinuations,
    MaxTurns,
    MaxTokens,
    TimeoutMs,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AutonomousGateResult {
    Passed,
    Failed,
    RetryExhausted,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AutonomousDecisionReason {
    MissingTerminalEvidence,
    GateFailed,
    NotNeeded,
    LimitReached,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AutonomousDecision {
    pub should_continue: bool,
    pub reason: AutonomousDecisionReason,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct GitWorktreeSnapshot {
    pub status: String,
    pub diff: String,
    pub untracked_hash: String,
}

fn normalize_limit(value: Option<u64>, default: u64) -> u64 {
    value.filter(|value| *value > 0).unwrap_or(default)
}

/// Drop empty/whitespace-only gate commands: `bash -c ""` passes vacuously,
/// so keeping one would complete the run without checking anything. With
/// none left the run has no gates (the continuation path), not a pass.
fn normalize_gate_commands(commands: &[String]) -> Vec<String> {
    commands
        .iter()
        .filter(|command| !command.trim().is_empty())
        .cloned()
        .collect()
}

pub fn create_autonomous_runtime_state(
    config: Option<&AgentAutonomousConfig>,
    default_limits: Option<&AgentAutonomousConfig>,
) -> AutonomousRuntimeState {
    let defaults = AgentAutonomousConfig::default();
    let defaults = default_limits.unwrap_or(&defaults);
    let enabled = config.is_some_and(|config| config.enabled == Some(true));
    let Some(config) = config else {
        return AutonomousRuntimeState {
            enabled: false,
            continuations_used: 0,
            turns_used: 0,
            tokens_used: 0,
            started_at: None,
            limits: AutonomousLimits {
                max_continuations: normalize_limit(
                    defaults.max_continuations,
                    DEFAULT_MAX_CONTINUATIONS,
                ),
                max_turns: normalize_limit(defaults.max_turns, DEFAULT_MAX_TURNS),
                max_tokens: normalize_limit(defaults.max_tokens, DEFAULT_MAX_TOKENS),
                timeout_ms: normalize_limit(defaults.timeout_ms, DEFAULT_TIMEOUT_MS),
            },
            continuation_prompt: DEFAULT_AUTONOMOUS_CONTINUATION_PROMPT.to_string(),
            gates: NormalizedGateConfig {
                commands: Vec::new(),
                max_retries: DEFAULT_GATE_MAX_RETRIES,
                timeout_ms: DEFAULT_GATE_TIMEOUT_MS,
            },
            gate_attempts: HashMap::new(),
            last_gate_failure: None,
            last_gate_failure_snapshot: None,
        };
    };
    let state = AutonomousRuntimeState {
        enabled,
        continuations_used: 0,
        turns_used: 0,
        tokens_used: 0,
        started_at: enabled.then(now_millis),
        limits: AutonomousLimits {
            max_continuations: normalize_limit(
                config.max_continuations,
                normalize_limit(defaults.max_continuations, DEFAULT_MAX_CONTINUATIONS),
            ),
            max_turns: normalize_limit(
                config.max_turns,
                normalize_limit(defaults.max_turns, DEFAULT_MAX_TURNS),
            ),
            max_tokens: normalize_limit(
                config.max_tokens,
                normalize_limit(defaults.max_tokens, DEFAULT_MAX_TOKENS),
            ),
            timeout_ms: normalize_limit(
                config.timeout_ms,
                normalize_limit(defaults.timeout_ms, DEFAULT_TIMEOUT_MS),
            ),
        },
        continuation_prompt: config
            .continuation_prompt
            .as_deref()
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .unwrap_or(DEFAULT_AUTONOMOUS_CONTINUATION_PROMPT)
            .to_string(),
        gates: NormalizedGateConfig {
            commands: config
                .gates
                .as_ref()
                .and_then(|gates| gates.commands.as_deref())
                .map(normalize_gate_commands)
                .unwrap_or_default(),
            // Unlike the caps, `0` retries is a real value (fail once and
            // stop); only an unset `maxRetries` falls back to the default.
            max_retries: config
                .gates
                .as_ref()
                .and_then(|gates| gates.max_retries)
                .unwrap_or(DEFAULT_GATE_MAX_RETRIES),
            timeout_ms: normalize_limit(
                config.gates.as_ref().and_then(|gates| gates.timeout_ms),
                DEFAULT_GATE_TIMEOUT_MS,
            ),
        },
        gate_attempts: HashMap::new(),
        last_gate_failure: None,
        last_gate_failure_snapshot: None,
    };
    tracing::info!(
        event = "autonomous_start",
        enabled = state.enabled,
        gates = state.gates.commands.len(),
        max_turns = state.limits.max_turns,
        max_tokens = state.limits.max_tokens,
        max_continuations = state.limits.max_continuations,
    );
    state
}

/// Enable/disable the run; enabling resets all counters and failure state.
pub fn set_autonomous_enabled(state: &mut AutonomousRuntimeState, enabled: bool) {
    state.enabled = enabled;
    state.gate_attempts.clear();
    state.last_gate_failure = None;
    state.last_gate_failure_snapshot = None;
    if enabled {
        state.continuations_used = 0;
        state.turns_used = 0;
        state.tokens_used = 0;
        state.started_at = Some(now_millis());
    } else {
        state.started_at = None;
    }
    tracing::info!(
        event = "autonomous_end",
        enabled = state.enabled,
        outcome = if state.enabled { "enabled" } else { "disabled" },
    );
}

/// Apply only the fields present in `config`; the rest keep their values.
pub fn set_autonomous_limits(state: &mut AutonomousRuntimeState, config: &AgentAutonomousConfig) {
    state.limits.max_continuations =
        normalize_limit(config.max_continuations, state.limits.max_continuations);
    state.limits.max_turns = normalize_limit(config.max_turns, state.limits.max_turns);
    state.limits.max_tokens = normalize_limit(config.max_tokens, state.limits.max_tokens);
    state.limits.timeout_ms = normalize_limit(config.timeout_ms, state.limits.timeout_ms);
    if let Some(prompt) = config.continuation_prompt.as_deref().map(str::trim) {
        if !prompt.is_empty() {
            state.continuation_prompt = prompt.to_string();
        }
    }
    if let Some(gates) = &config.gates {
        if let Some(commands) = &gates.commands {
            state.gates.commands = normalize_gate_commands(commands);
        }
        // `0` is a real retry budget here; only `None` keeps the old value.
        state.gates.max_retries = gates.max_retries.unwrap_or(state.gates.max_retries);
        state.gates.timeout_ms = normalize_limit(gates.timeout_ms, state.gates.timeout_ms);
    }
}

#[must_use]
pub fn autonomous_status(state: &AutonomousRuntimeState) -> AgentAutonomousStatus {
    AgentAutonomousStatus {
        enabled: state.enabled,
        continuations_used: state.continuations_used,
        turns_used: state.turns_used,
        tokens_used: state.tokens_used,
        started_at: state.started_at,
        limits: state.limits,
        gates: state.gates.clone(),
        gate_attempts: state.gate_attempts.clone(),
        last_gate_failure: state.last_gate_failure.clone(),
    }
}

/// Account one settled assistant message (per-message usage accounting).
pub fn add_autonomous_usage(
    state: &mut AutonomousRuntimeState,
    usage: Option<&uh_types::ai::Usage>,
) {
    if !state.enabled {
        return;
    }
    state.turns_used = state.turns_used.saturating_add(1);
    state.tokens_used = state
        .tokens_used
        .saturating_add(autonomous_token_delta(usage));
}

pub fn add_autonomous_continuation(state: &mut AutonomousRuntimeState) {
    if !state.enabled {
        return;
    }
    state.continuations_used = state.continuations_used.saturating_add(1);
}

/// Cache-read tokens are repeated context served from the provider cache;
/// count input + output + cache-write only.
#[must_use]
fn autonomous_token_delta(usage: Option<&uh_types::ai::Usage>) -> u64 {
    match usage {
        // Saturating: crafted/huge provider usage must trip the cap
        // (`>=` comparisons), never wrap past it.
        Some(usage) => usage
            .input
            .saturating_add(usage.output)
            .saturating_add(usage.cache_write),
        None => 0,
    }
}

/// Limit check against the current counters.
#[must_use]
pub fn autonomous_limit_reason(
    state: &AutonomousRuntimeState,
    now: u64,
) -> Option<AutonomousLimitReason> {
    if state.continuations_used >= state.limits.max_continuations {
        return Some(AutonomousLimitReason::MaxContinuations);
    }
    if state.turns_used >= state.limits.max_turns {
        return Some(AutonomousLimitReason::MaxTurns);
    }
    if state.tokens_used >= state.limits.max_tokens {
        return Some(AutonomousLimitReason::MaxTokens);
    }
    if let Some(started_at) = state.started_at {
        if now.saturating_sub(started_at) >= state.limits.timeout_ms {
            return Some(AutonomousLimitReason::TimeoutMs);
        }
    }
    None
}

/// Continuation prompt for a failed gate.
#[must_use]
pub fn build_autonomous_gate_failure_continuation(
    failure: &AgentAutonomousGateFailure,
    max_retries: u64,
    timestamp: u64,
) -> String {
    format!(
        "[autonomous-continuation: gate-failed]\n\nAutonomous quality gate failed (attempt {}/{}): `{}` {}.\n{}\n\nContinue working. Fix the failure, then produce terminal evidence. Timestamp: {}.",
        failure.attempt,
        max_retries,
        failure.command,
        failure.exit_text,
        if failure.output.is_empty() {
            String::new()
        } else {
            format!("\nOutput:\n{}\n", failure.output)
        },
        crate::session::manager::format_iso(timestamp as i64),
    )
}

/// The plain `[autonomous-continuation]` message body.
#[must_use]
pub fn autonomous_continuation_text(state: &AutonomousRuntimeState) -> String {
    format!("[autonomous-continuation]\n\n{}", state.continuation_prompt)
}

/// The continuation row an in-run continuation hook returns to the agent
/// loop (TS `createAutonomousContinuationMessage`: `{ role: "user", content:
/// [{ type: "text", text }], timestamp }`): the loop emits and persists the
/// row through its own message events, so the surface that mints it owns no
/// emission of its own.
#[must_use]
pub fn autonomous_continuation_loop_row(
    text: &str,
    timestamp: u64,
) -> uh_agent::types::AgentMessage {
    uh_agent::types::AgentMessage::Standard(uh_agent::types::Message::User(
        uh_agent::types::UserMessage {
            content: uh_agent::types::UserContent::Parts(vec![uh_agent::types::UserPart::Text(
                uh_agent::types::TextContent {
                    text: text.to_string(),
                    text_signature: None,
                    rest: uh_types::JsonMap::new(),
                },
            )]),
            timestamp: timestamp as i64,
            rest: uh_types::JsonMap::new(),
        },
    ))
}

/// Highest recorded gate attempt (across the failure record and per-command
/// counts): the terminal-gate headline a headless client prints.
#[must_use]
pub fn latest_autonomous_gate_attempt(status: &AgentAutonomousStatus) -> u64 {
    let from_failure = status
        .last_gate_failure
        .as_ref()
        .map_or(0, |failure| failure.attempt);
    let from_attempts = status.gate_attempts.values().copied().max().unwrap_or(0);
    from_failure.max(from_attempts)
}

/// Human description of an autonomous limit (`<limit> reached (used/cap)`).
#[must_use]
pub fn describe_autonomous_limit(
    status: &AgentAutonomousStatus,
    reason: AutonomousLimitReason,
    now: u64,
) -> String {
    match reason {
        AutonomousLimitReason::MaxContinuations => format!(
            "maxContinuations reached ({}/{})",
            status.continuations_used, status.limits.max_continuations
        ),
        AutonomousLimitReason::MaxTurns => format!(
            "maxTurns reached ({}/{})",
            status.turns_used, status.limits.max_turns
        ),
        AutonomousLimitReason::MaxTokens => format!(
            "maxTokens reached ({}/{})",
            status.tokens_used, status.limits.max_tokens
        ),
        AutonomousLimitReason::TimeoutMs => {
            let elapsed = status
                .started_at
                .map_or(0, |started_at| now.saturating_sub(started_at));
            format!("timeoutMs reached ({elapsed}/{})", status.limits.timeout_ms)
        }
    }
}

#[must_use]
pub fn now_millis() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(enabled: bool) -> AgentAutonomousConfig {
        AgentAutonomousConfig {
            enabled: Some(enabled),
            ..Default::default()
        }
    }

    fn usage(input: u64, output: u64) -> uh_types::ai::Usage {
        uh_types::ai::Usage {
            input,
            output,
            cache_read: 0,
            cache_write: input,
            ..Default::default()
        }
    }

    #[test]
    fn runtime_state_defaults_and_overrides() {
        let state = create_autonomous_runtime_state(Some(&config(true)), None);
        assert!(state.enabled);
        assert!(state.started_at.is_some());
        assert_eq!(state.limits.max_continuations, DEFAULT_MAX_CONTINUATIONS);
        assert_eq!(state.limits.max_tokens, DEFAULT_MAX_TOKENS);
        assert_eq!(
            state.continuation_prompt,
            DEFAULT_AUTONOMOUS_CONTINUATION_PROMPT
        );
        // Explicit limits win; invalid (zero) values fall back.
        let custom = AgentAutonomousConfig {
            enabled: Some(true),
            max_turns: Some(2),
            max_tokens: Some(0),
            ..Default::default()
        };
        let custom_state = create_autonomous_runtime_state(Some(&custom), None);
        assert_eq!(custom_state.limits.max_turns, 2);
        assert_eq!(custom_state.limits.max_tokens, DEFAULT_MAX_TOKENS);
        // Disabled by default.
        let off = create_autonomous_runtime_state(None, None);
        assert!(!off.enabled);
        assert_eq!(off.started_at, None);
        // Setting limits only changes provided fields.
        let mut state = off;
        set_autonomous_limits(
            &mut state,
            &AgentAutonomousConfig {
                max_continuations: Some(7),
                continuation_prompt: Some("  keep going  ".to_string()),
                ..Default::default()
            },
        );
        assert_eq!(state.limits.max_continuations, 7);
        assert_eq!(state.limits.max_turns, DEFAULT_MAX_TURNS);
        assert_eq!(state.continuation_prompt, "keep going");
    }

    #[test]
    fn enable_resets_and_disable_clears() {
        let mut state = create_autonomous_runtime_state(Some(&config(true)), None);
        add_autonomous_usage(&mut state, Some(&usage(10, 5)));
        add_autonomous_continuation(&mut state);
        set_autonomous_enabled(&mut state, false);
        assert!(!state.enabled);
        assert_eq!(state.started_at, None);
        assert_eq!(state.turns_used, 1, "disabling keeps counters");
        set_autonomous_enabled(&mut state, true);
        assert_eq!(state.turns_used, 0);
        assert_eq!(state.continuations_used, 0);
        assert!(state.started_at.is_some());
    }

    #[test]
    fn usage_accounting_excludes_cache_reads() {
        let mut state = create_autonomous_runtime_state(Some(&config(true)), None);
        add_autonomous_usage(&mut state, Some(&usage(100, 40)));
        // Disabled state ignores usage.
        add_autonomous_usage(
            &mut AutonomousRuntimeState {
                enabled: false,
                ..state.clone()
            },
            Some(&usage(9, 9)),
        );
        assert_eq!(state.turns_used, 1);
        // input 100 + output 40 + cacheWrite 100.
        assert_eq!(state.tokens_used, 240);
    }

    #[test]
    fn limit_reasons() {
        let mut state = create_autonomous_runtime_state(Some(&config(true)), None);
        let now = state.started_at.unwrap_or(0);
        assert_eq!(autonomous_limit_reason(&state, now), None);
        state.continuations_used = state.limits.max_continuations;
        assert_eq!(
            autonomous_limit_reason(&state, u64::MAX),
            Some(AutonomousLimitReason::MaxContinuations)
        );
        state.continuations_used = 0;
        state.turns_used = state.limits.max_turns;
        assert_eq!(
            autonomous_limit_reason(&state, now),
            Some(AutonomousLimitReason::MaxTurns)
        );
        state.turns_used = 0;
        state.tokens_used = state.limits.max_tokens;
        assert_eq!(
            autonomous_limit_reason(&state, now),
            Some(AutonomousLimitReason::MaxTokens)
        );
        state.tokens_used = 0;
        state.started_at = Some(1_000);
        assert_eq!(
            autonomous_limit_reason(&state, 1_000 + state.limits.timeout_ms),
            Some(AutonomousLimitReason::TimeoutMs)
        );
    }

    #[test]
    fn continuation_texts() {
        let state = create_autonomous_runtime_state(Some(&config(true)), None);
        assert_eq!(
            autonomous_continuation_text(&state),
            format!("[autonomous-continuation]\n\n{DEFAULT_AUTONOMOUS_CONTINUATION_PROMPT}")
        );
        let failure = AgentAutonomousGateFailure {
            command: "make check".to_string(),
            attempt: 2,
            exit_text: "exited with code 1".to_string(),
            output: "error here".to_string(),
        };
        let text = build_autonomous_gate_failure_continuation(&failure, 3, 0);
        assert!(text.starts_with("[autonomous-continuation: gate-failed]\n\nAutonomous quality gate failed (attempt 2/3): `make check` exited with code 1.\n\nOutput:\nerror here\n"));
        assert!(text.contains("Continue working. Fix the failure, then produce terminal evidence."));
    }

    #[test]
    fn unlimited_sentinel() {
        const { assert!(80_000 < UNLIMITED_AUTONOMOUS_LIMIT) };
    }

    #[test]
    fn limit_descriptions() {
        let mut state = create_autonomous_runtime_state(Some(&config(true)), None);
        state.turns_used = 3;
        state.limits.max_turns = 3;
        let status = autonomous_status(&state);
        assert_eq!(
            describe_autonomous_limit(&status, AutonomousLimitReason::MaxTurns, 0),
            "maxTurns reached (3/3)"
        );
        assert_eq!(
            describe_autonomous_limit(&status, AutonomousLimitReason::MaxTokens, 0),
            "maxTokens reached (0/80000)"
        );
        let started = status.started_at.unwrap_or(0);
        assert_eq!(
            describe_autonomous_limit(&status, AutonomousLimitReason::TimeoutMs, started + 5_000),
            format!("timeoutMs reached (5000/{})", state.limits.timeout_ms)
        );
    }
}
pub mod command;
pub use command::{format_autonomous_status, parse_autonomous_command, AutonomousCommand};
