//! CLI end-to-end: the `mcp` management commands on the real binary.
//!
//! Fixture agent dir only (never the ambient installation): each sandbox
//! carries its own `agent/settings.json`, `cwd` (for the project scope),
//! `home` and `tmp`, and is removed when the test ends.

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
        .prefix(&format!("uh-cli-mcp-{prefix}-"))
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

#[track_caller]
fn assert_success(exit: Option<i32>, stdout: &str, stderr: &str) {
    assert_eq!(exit, Some(0), "stdout: {stdout:?}, stderr: {stderr:?}");
}

/// `add` -> `list` -> `get` -> `remove` -> gone, on the real binary.
#[test]
fn mcp_add_list_get_remove_round_trip() {
    let binary = PathBuf::from(env!("CARGO_BIN_EXE_unharnessed"));
    let sandbox = sandbox("lifecycle");

    let (exit, stdout, stderr) = run(&binary, &["mcp", "list"], &sandbox);
    assert_success(exit, &stdout, &stderr);
    assert!(stdout.contains("No MCP servers"), "{stdout}");

    let (exit, stdout, stderr) = run(
        &binary,
        &[
            "mcp",
            "add",
            "demo",
            "--url",
            "https://example.invalid/mcp",
        ],
        &sandbox,
    );
    assert_success(exit, &stdout, &stderr);
    assert!(stdout.contains("Added MCP server \"demo\"."), "{stdout}");

    let (exit, stdout, stderr) = run(&binary, &["mcp", "list"], &sandbox);
    assert_success(exit, &stdout, &stderr);
    assert!(stdout.contains("demo: http"), "{stdout}");

    let (exit, stdout, stderr) = run(&binary, &["mcp", "get", "demo"], &sandbox);
    assert_success(exit, &stdout, &stderr);
    assert!(
        stdout.contains("url: https://example.invalid/mcp"),
        "{stdout}"
    );

    let (exit, stdout, stderr) = run(&binary, &["mcp", "remove", "demo"], &sandbox);
    assert_success(exit, &stdout, &stderr);
    assert!(stdout.contains("Removed MCP server \"demo\"."), "{stdout}");

    // Gone for good: the second removal and the get both fail.
    let (exit, _stdout, stderr) = run(&binary, &["mcp", "remove", "demo"], &sandbox);
    assert_eq!(exit, Some(1), "stderr: {stderr:?}");
    assert!(stderr.contains("was not found"), "{stderr}");
    let (exit, _stdout, stderr) = run(&binary, &["mcp", "get", "demo"], &sandbox);
    assert_eq!(exit, Some(1), "stderr: {stderr:?}");
    assert!(stderr.contains("was not found"), "{stderr}");
}

/// A refused `add` (bad name, invalid URL, duplicate without `--force`)
/// exits 1 and leaves the settings file byte for byte unchanged.
#[test]
fn mcp_add_refusals_leave_the_settings_file_unchanged() {
    let binary = PathBuf::from(env!("CARGO_BIN_EXE_unharnessed"));
    let sandbox = sandbox("refusals");
    let (exit, stdout, stderr) = run(
        &binary,
        &[
            "mcp",
            "add",
            "demo",
            "--url",
            "https://example.invalid/mcp",
        ],
        &sandbox,
    );
    assert_success(exit, &stdout, &stderr);
    let before = std::fs::read_to_string(settings_path(&sandbox)).expect("settings.json");

    for args in [
        ["mcp", "add", "bad name", "--url", "https://example.invalid/mcp"],
        ["mcp", "add", "other", "--url", "notaurl"],
        // The duplicate without --force: the document is not rewritten.
        ["mcp", "add", "demo", "--url", "https://example.invalid/other"],
    ] {
        let (exit, _stdout, stderr) = run(&binary, &args, &sandbox);
        assert_eq!(exit, Some(1), "{args:?}: {stderr:?}");
        assert!(!stderr.is_empty(), "{args:?}: an error is reported");
        assert_eq!(
            std::fs::read_to_string(settings_path(&sandbox)).expect("settings.json"),
            before,
            "{args:?} rewrote the settings file"
        );
    }
}

/// `list`/`get` read the effective view: a project scope that disables a
/// global server is shown (`enabled: false`, project origin), while the
/// global file keeps the server enabled.
#[test]
fn mcp_get_and_list_show_the_effective_project_restriction() {
    let binary = PathBuf::from(env!("CARGO_BIN_EXE_unharnessed"));
    let sandbox = sandbox("project");
    let (exit, stdout, stderr) = run(
        &binary,
        &[
            "mcp",
            "add",
            "remote",
            "--url",
            "https://example.invalid/mcp",
        ],
        &sandbox,
    );
    assert_success(exit, &stdout, &stderr);

    let project = sandbox
        .join("cwd")
        .join(".unharnessed")
        .join("settings.json");
    std::fs::create_dir_all(project.parent().unwrap()).unwrap();
    std::fs::write(
        &project,
        serde_json::json!({"mcpServers": {"remote": {"enabled": false}}}).to_string(),
    )
    .unwrap();

    let (exit, stdout, stderr) = run(&binary, &["mcp", "get", "remote"], &sandbox);
    assert_success(exit, &stdout, &stderr);
    assert!(stdout.contains("enabled: false"), "{stdout}");
    assert!(stdout.contains("project"), "{stdout}");

    let (exit, stdout, stderr) = run(&binary, &["mcp", "list"], &sandbox);
    assert_success(exit, &stdout, &stderr);
    assert!(
        stdout.contains("remote: http (disabled) [project]"),
        "{stdout}"
    );
}
