// The Tier-C/D ruling (fleet-uniform, 2026-09-28): stack-resident futures
// by design on hot paths (boxing 130 fns is allocation-churn with zero
// correctness gain); the fn-length threshold is a style gate, not
// correctness (the harness fns are intentionally linear); 64-bit targets -
// the narrowing sits at OS/protocol boundaries where the values are
// bounded (pid syscalls, epoch/elapsed milliseconds, calendar math,
// guarded parses), and checked conversions would add panic paths where
// silent wrap was deliberate.
#![allow(
    clippy::large_futures,
    clippy::too_many_lines,
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_sign_loss,
    clippy::cast_precision_loss
)]

//! End-to-end ACP-mode verification: the real binary speaks the ACP
//! JSON-RPC surface over stdio, driven by the scripted faux provider, and
//! the emitted frames are checked against the expected ACP shapes.

use std::process::{Command, Stdio};
use std::time::Duration;

use serde_json::{json, Value};

mod common;

use common::AcpChild;

fn initialize_params() -> Value {
    json!({
        "protocolVersion": 1,
        "clientCapabilities": {},
        "clientInfo": { "name": "acp-e2e", "title": "ACP E2E", "version": "0.0.1" },
    })
}

const TIMEOUT: Duration = Duration::from_mins(1);

/// Spawn with compaction settings written into the agent dir (the
/// in-process session resolves them at session assembly).
fn spawn_with_compaction_settings(
    args: &[&str],
    script: &serde_json::Value,
    reserve_tokens: u64,
    keep_recent_tokens: u64,
) -> AcpChild {
    let home = tempfile::TempDir::new().unwrap();
    let agent_dir = home.path().join("agent");
    std::fs::create_dir_all(&agent_dir).expect("agent dir");
    std::fs::write(
        agent_dir.join("settings.json"),
        json!({
            "compaction": {
                "enabled": true,
                "reserveTokens": reserve_tokens,
                "keepRecentTokens": keep_recent_tokens,
            }
        })
        .to_string(),
    )
    .expect("write settings.json");
    let bin = env!("CARGO_BIN_EXE_unharnessed");
    let child = Command::new(bin)
        .args(args)
        .env("HOME", home.path())
        .env("UNHARNESSED_CODING_AGENT_DIR", &agent_dir)
        .env("UNHARNESSED_FAUX_SCRIPT", script.to_string())
        .current_dir(home.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("binary present");
    AcpChild::wrap(child, home)
}

/// The compaction metas among a turn's updates (the ACP `compaction_end`
/// mapping; a ran compaction carries `tokensBefore`/`summary`, every
/// skipped, failed, or cancelled run the empty payload).
fn compaction_metas(updates: &[Value]) -> Vec<Value> {
    updates
        .iter()
        .filter_map(|update| {
            let meta = &update["params"]["update"]["_meta"]["unharnessed"];
            Some(meta["compaction"].clone()).filter(|value| !value.is_null())
        })
        .collect()
}

// The ACP end-to-end batteries are split by concern into the child
// modules; the shared harness (the child process spawn and the initialize
// params) stays here.
#[path = "acp_mode_e2e/commands.rs"]
mod commands;
#[path = "acp_mode_e2e/compaction.rs"]
mod compaction;
#[path = "acp_mode_e2e/errors.rs"]
mod errors;
#[path = "acp_mode_e2e/initialize.rs"]
mod initialize;
#[path = "acp_mode_e2e/mcp.rs"]
mod mcp;
#[path = "acp_mode_e2e/prompt.rs"]
mod prompt;
