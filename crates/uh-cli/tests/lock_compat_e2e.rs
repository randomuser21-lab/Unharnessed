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

//! Lock-convention compatibility, binary level: the lock artifact at
//! `<file>.lock` is an empty DIRECTORY (the `proper-lockfile` convention the
//! TS product and older session stores use), and a stale regular FILE there
//! (the flock artifact of pre-compat Rust builds) is healed by the Rust
//! binary, which then proceeds. Fixture agent dirs only.
#![cfg(unix)]

use std::ops::Deref;
use std::path::{Path, PathBuf};
use std::process::Command;

/// A fixture sandbox: a unique directory tree kept for the test's lifetime
/// and removed when it ends (the `TempDir` guard is held, never leaked).
struct Sandbox {
    _dir: tempfile::TempDir,
    path: PathBuf,
}

impl Deref for Sandbox {
    type Target = Path;

    fn deref(&self) -> &Path {
        &self.path
    }
}

fn sandbox(prefix: &str) -> Sandbox {
    let dir = tempfile::Builder::new()
        .prefix(&format!("uh-cli-lock-compat-{prefix}-"))
        .tempdir()
        .expect("create sandbox");
    let base = dir.path().to_path_buf();
    for name in ["home", "cwd", "agent", "tmp"] {
        std::fs::create_dir_all(base.join(name)).expect("create sandbox directory");
    }
    Sandbox {
        _dir: dir,
        path: base,
    }
}

fn run(binary: &Path, args: &[&str], sandbox: &Path) -> (Option<i32>, String, String) {
    let output = Command::new("timeout")
        .arg("30")
        .arg(binary)
        .args(args)
        // Fixture agent dir only: never the ambient installation.
        .env("UNHARNESSED_CODING_AGENT_DIR", sandbox.join("agent"))
        .env("HOME", sandbox.join("home"))
        .env("TMPDIR", sandbox.join("tmp"))
        .env("UNHARNESSED_OFFLINE", "1")
        .current_dir(sandbox.join("cwd"))
        .output()
        .expect("failed to spawn binary under test");
    (
        output.status.code(),
        String::from_utf8_lossy(&output.stdout).into_owned(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

fn settings_path(sandbox: &Path) -> PathBuf {
    sandbox.join("agent").join("settings.json")
}

fn lock_path(sandbox: &Path) -> PathBuf {
    settings_path(sandbox).with_extension("json.lock")
}

/// Write a stale FILE artifact at the lock path (a pre-compat Rust flock
/// lock) with an mtime past every staleness threshold in play.
fn seed_stale_lock_file(sandbox: &Path) {
    let path = lock_path(sandbox);
    std::fs::write(&path, "pre-compat flock artifact").expect("seed stale lock file");
    age(&path);
}

/// Write a stale lock DIRECTORY artifact at the lock path: exactly what a
/// crashed TS (or Rust) holder leaves behind.
fn seed_stale_lock_dir(sandbox: &Path) {
    let path = lock_path(sandbox);
    std::fs::create_dir(&path).expect("seed stale lock directory");
    age(&path);
}

/// Set a path's mtime far past every staleness threshold in play.
fn age(path: &Path) {
    use std::os::unix::ffi::OsStrExt;
    let c_path = std::ffi::CString::new(path.as_os_str().as_bytes()).expect("path to cstring");
    let ancient = libc::timespec {
        tv_sec: 1_000_000_000,
        tv_nsec: 0,
    };
    let times = [ancient, ancient];
    let result = unsafe { libc::utimensat(-1, c_path.as_ptr(), times.as_ptr(), 0) };
    assert_eq!(result, 0, "aging {}", path.display());
}

fn assert_server_added(output: &str, name: &str) {
    assert!(
        output.contains(&format!("Added MCP server \"{name}\".")),
        "expected {name} to be added, stdout: {output:?}"
    );
}

fn assert_settings_has_server(sandbox: &Path, name: &str) {
    let content = std::fs::read_to_string(settings_path(sandbox)).expect("settings.json written");
    let value: serde_json::Value = serde_json::from_str(&content).expect("settings.json parses");
    assert!(
        value
            .get("mcpServers")
            .and_then(|servers| servers.get(name))
            .is_some(),
        "settings.json must contain server {name}: {content}"
    );
}

#[test]
fn rust_binary_reclaims_stale_lock_directory_artifact() {
    let rust = PathBuf::from(env!("CARGO_BIN_EXE_unharnessed"));
    let sandbox = sandbox("rs-stale-dir");
    seed_stale_lock_dir(&sandbox);
    let (exit, stdout, stderr) = run(
        &rust,
        &[
            "mcp",
            "add",
            "http-four",
            "--url",
            "https://example.invalid/mcp",
        ],
        &sandbox,
    );
    assert_eq!(exit, Some(0), "stdout: {stdout:?}, stderr: {stderr:?}");
    assert_server_added(&stdout, "http-four");
    assert_settings_has_server(&sandbox, "http-four");
    assert!(
        !lock_path(&sandbox).exists(),
        "the released lock directory must be gone"
    );
}

/// `mcp add --force` on a repointed endpoint keeps the server's settings
/// (`enabled: false` survives) and drops the credentials bound to the old
/// URL (headers, bearer env var).
#[test]
fn rust_binary_force_repoint_keeps_settings_and_drops_credentials() {
    let rust = PathBuf::from(env!("CARGO_BIN_EXE_unharnessed"));
    let sandbox = sandbox("rs-force");
    std::fs::write(
        settings_path(&sandbox),
        serde_json::json!({
            "mcpServers": {
                "remote": {
                    "type": "http",
                    "url": "https://old.example/mcp",
                    "headers": { "X-Test": "1" },
                    "bearerTokenEnvVar": "OLD_TOKEN",
                    "enabled": false
                }
            }
        })
        .to_string(),
    )
    .expect("seed settings.json");
    let (exit, stdout, stderr) = run(
        &rust,
        &[
            "mcp",
            "add",
            "remote",
            "--force",
            "--url",
            "https://new.example/mcp",
        ],
        &sandbox,
    );
    assert_eq!(exit, Some(0), "stdout: {stdout:?}, stderr: {stderr:?}");
    assert!(
        stdout.contains("Replaced MCP server \"remote\"."),
        "stdout: {stdout:?}"
    );
    let content = std::fs::read_to_string(settings_path(&sandbox)).expect("settings.json");
    let value: serde_json::Value = serde_json::from_str(&content).expect("settings.json parses");
    let entry = &value["mcpServers"]["remote"];
    assert_eq!(entry["url"], serde_json::json!("https://new.example/mcp"));
    assert!(entry.get("headers").is_none(), "headers dropped: {entry}");
    assert!(
        entry.get("bearerTokenEnvVar").is_none(),
        "bearer dropped: {entry}"
    );
    assert_eq!(entry["enabled"], serde_json::json!(false));
}

#[test]
fn rust_binary_heals_stale_lock_file_artifact() {
    // Pre-compat Rust builds left flock FILEs at the lock path. The Rust
    // binary removes the foreign artifact and proceeds; the TS binary cannot.
    let rust = PathBuf::from(env!("CARGO_BIN_EXE_unharnessed"));
    let sandbox = sandbox("rs-stale-file");
    seed_stale_lock_file(&sandbox);
    let (exit, stdout, stderr) = run(
        &rust,
        &[
            "mcp",
            "add",
            "http-five",
            "--url",
            "https://example.invalid/mcp",
        ],
        &sandbox,
    );
    assert_eq!(exit, Some(0), "stdout: {stdout:?}, stderr: {stderr:?}");
    assert_server_added(&stdout, "http-five");
    assert_settings_has_server(&sandbox, "http-five");
    assert!(
        !lock_path(&sandbox).exists(),
        "the healed artifact must be gone; release removes the lock directory"
    );
}
