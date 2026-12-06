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

//! End-to-end print-runtime verification: the real binary, an isolated HOME,
//! and the scripted faux provider (`UNHARNESSED_FAUX_SCRIPT`) drive the complete
//! pipeline — CLI parse, session assembly, agent loop, tool bridge seam, event
//! emission, headless terminal selection — deterministically.

use std::process::Command;

fn run(args: &[&str], script: &serde_json::Value) -> (String, String, i32) {
    let home = tempfile::TempDir::new().unwrap();
    let bin = env!("CARGO_BIN_EXE_unharnessed");
    let output = Command::new(bin)
        .args(args)
        .env("HOME", home.path())
        .env("UNHARNESSED_AGENT_DIR", home.path().join("agent"))
        .env("UNHARNESSED_FAUX_SCRIPT", script.to_string())
        .env_remove("RLM_DEPTH")
        .current_dir(home.path())
        .output()
        .expect("binary present");
    (
        String::from_utf8_lossy(&output.stdout).to_string(),
        String::from_utf8_lossy(&output.stderr).to_string(),
        output.status.code().unwrap_or(-1),
    )
}

// ---------------------------------------------------------------------------
// Session persistence (headless print sessions must land on disk)
// ---------------------------------------------------------------------------

fn isolated_home() -> tempfile::TempDir {
    tempfile::TempDir::new().unwrap()
}

fn run_in_home(
    home: &std::path::Path,
    args: &[&str],
    script: &serde_json::Value,
) -> (String, String, i32) {
    let bin = env!("CARGO_BIN_EXE_unharnessed");
    let output = Command::new(bin)
        .args(args)
        .env("HOME", home)
        .env("UNHARNESSED_FAUX_SCRIPT", script.to_string())
        // Keep the isolated HOME authoritative: ambient agent/session dir
        // overrides from the test environment must not leak in.
        .env_remove("UNHARNESSED_CODING_AGENT_DIR")
        .env_remove("UNHARNESSED_SESSION_DIR")
        .env_remove("UNHARNESSED_CODING_AGENT_SESSION_DIR")
        .env_remove("RLM_DEPTH")
        .current_dir(home)
        .output()
        .expect("binary present");
    (
        String::from_utf8_lossy(&output.stdout).to_string(),
        String::from_utf8_lossy(&output.stderr).to_string(),
        output.status.code().unwrap_or(-1),
    )
}

fn session_files(home: &std::path::Path) -> Vec<std::path::PathBuf> {
    let dir = home.join(".unharnessed/sessions");
    let mut files: Vec<std::path::PathBuf> = std::fs::read_dir(&dir)
        .map(|entries| {
            entries
                .flatten()
                .map(|entry| entry.path())
                .filter(|path| path.extension().and_then(|e| e.to_str()) == Some("jsonl"))
                .collect()
        })
        .unwrap_or_default();
    files.sort();
    files
}

fn read_entries(path: &std::path::Path) -> Vec<serde_json::Value> {
    std::fs::read_to_string(path)
        .unwrap()
        .lines()
        .map(serde_json::from_str)
        .collect::<Result<_, _>>()
        .unwrap()
}

// ---------------------------------------------------------------------------
// Overflow compact-and-retry (TS `_checkCompaction` Case 1 in print mode)
// ---------------------------------------------------------------------------

/// Compaction settings into the isolated home's agent dir, resolved by the
/// session engine at assembly time.
fn write_compaction_settings(home: &std::path::Path, settings: &serde_json::Value) {
    let agent = home.join(".unharnessed");
    std::fs::create_dir_all(&agent).unwrap();
    std::fs::write(agent.join("settings.json"), settings.to_string()).unwrap();
}

/// The TS overflow error shape as a faux response entry (the `content`
/// form carries the stop reason and error message through the print
/// harness's script parser; `delayMs` paces the retried turn's timestamp
/// past the compaction boundary, like a real provider round-trip).
fn overflow_error(delay_ms: u64) -> serde_json::Value {
    let mut entry = serde_json::json!({
        "content": [{ "type": "text", "text": "" }],
        "stopReason": "error",
        "errorMessage": "prompt is too long: 213462 tokens > 200000 maximum",
    });
    if delay_ms > 0 {
        entry["delayMs"] = serde_json::json!(delay_ms);
    }
    entry
}

/// The compactable settings: the `keepRecentTokens` cut keeps ~10 tokens,
/// so an overflow recovery with pre-cut history summarizes it.
fn compactable_settings() -> serde_json::Value {
    serde_json::json!({
        "compaction": { "enabled": true, "reserveTokens": 1, "keepRecentTokens": 10 }
    })
}

/// Run the binary in the isolated HOME but a different working directory
/// (a "different project" for session-cwd resolution).
fn run_in_home_cwd(
    home: &std::path::Path,
    cwd: &std::path::Path,
    args: &[&str],
    script: &serde_json::Value,
) -> (String, String, i32) {
    let bin = env!("CARGO_BIN_EXE_unharnessed");
    let output = Command::new(bin)
        .args(args)
        .env("HOME", home)
        .env("UNHARNESSED_FAUX_SCRIPT", script.to_string())
        .env_remove("UNHARNESSED_CODING_AGENT_DIR")
        .env_remove("UNHARNESSED_SESSION_DIR")
        .env_remove("UNHARNESSED_CODING_AGENT_SESSION_DIR")
        .env_remove("RLM_DEPTH")
        .current_dir(cwd)
        .output()
        .expect("binary present");
    (
        String::from_utf8_lossy(&output.stdout).to_string(),
        String::from_utf8_lossy(&output.stderr).to_string(),
        output.status.code().unwrap_or(-1),
    )
}

// The end-to-end batteries are split by concern into the child modules;
// the shared binary harness (the isolated-HOME `run` helpers) stays here.
#[path = "print_runtime_e2e/basic.rs"]
mod basic;
#[path = "print_runtime_e2e/compaction.rs"]
mod compaction;
#[path = "print_runtime_e2e/fork.rs"]
mod fork;
#[path = "print_runtime_e2e/sessions.rs"]
mod sessions;
