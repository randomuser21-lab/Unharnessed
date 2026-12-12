//! `mcp add` and the one flag name it shares with the launch.
//!
//! `--cwd` means two things: the launch's working directory, and a stdio
//! server's working directory. While the launch's copy was a global flag it was
//! propagated into `mcp add`, so `unharnessed --cwd /var mcp add srv -- cmd`
//! wrote the launch's directory into the server's config. Both readings are
//! pinned here.

#![cfg(unix)]

use std::path::Path;
use std::process::Command;

fn sandbox() -> tempfile::TempDir {
    let sandbox = tempfile::TempDir::new().expect("sandbox");
    std::fs::create_dir_all(sandbox.path().join("home")).expect("home");
    std::fs::create_dir_all(sandbox.path().join("agent")).expect("agent dir");
    std::fs::create_dir_all(sandbox.path().join("work")).expect("work dir");
    sandbox
}

fn run(sandbox: &Path, args: &[&str]) -> (String, String, i32) {
    let output = Command::new(env!("CARGO_BIN_EXE_unharnessed"))
        .args(args)
        .env("HOME", sandbox.join("home"))
        .env("TMPDIR", sandbox.join("home"))
        .env("UNHARNESSED_CODING_AGENT_DIR", sandbox.join("agent"))
        .env("UNHARNESSED_OFFLINE", "1")
        .current_dir(sandbox.join("work"))
        .output()
        .expect("binary present");
    (
        String::from_utf8_lossy(&output.stdout).into_owned(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
        output.status.code().unwrap_or(-1),
    )
}

/// The entry `server` was written as.
fn server_entry(sandbox: &Path, server: &str) -> serde_json::Value {
    let text = std::fs::read_to_string(sandbox.join("agent/settings.json")).expect("settings.json");
    let config: serde_json::Value = serde_json::from_str(&text).expect("settings.json parses");
    config["mcpServers"][server].clone()
}

/// The `cwd` the config holds for `server`, if any.
fn server_cwd(sandbox: &Path, server: &str) -> Option<String> {
    let text = std::fs::read_to_string(sandbox.join("agent/settings.json")).expect("settings.json");
    let config: serde_json::Value = serde_json::from_str(&text).expect("settings.json parses");
    config["mcpServers"][server]["cwd"]
        .as_str()
        .map(ToString::to_string)
}

#[test]
fn the_launchs_working_directory_does_not_become_the_servers() {
    let sandbox = sandbox();
    let (stdout, stderr, code) = run(
        sandbox.path(),
        &["--cwd", "/var", "mcp", "add", "srv", "--", "/bin/true"],
    );
    assert_eq!(code, 0, "stdout: {stdout} stderr: {stderr}");
    assert_eq!(
        server_cwd(sandbox.path(), "srv"),
        None,
        "the launch's --cwd must not reach the server config"
    );
}

#[test]
fn the_servers_own_working_directory_is_still_recorded() {
    let sandbox = sandbox();
    let (stdout, stderr, code) = run(
        sandbox.path(),
        &["mcp", "add", "srv", "--cwd", "/srv/data", "--", "/bin/true"],
    );
    assert_eq!(code, 0, "stdout: {stdout} stderr: {stderr}");
    assert_eq!(
        server_cwd(sandbox.path(), "srv").as_deref(),
        Some("/srv/data"),
        "`mcp add --cwd` is the server's own directory"
    );
}

#[test]
fn the_written_entry_is_the_shape_the_reader_loads() {
    let sandbox = sandbox();
    let (stdout, stderr, code) = run(
        sandbox.path(),
        &[
            "mcp",
            "add",
            "docs",
            "--url",
            "https://example.test/mcp",
            "--bearer-token-env-var",
            "DOCS_TOKEN",
        ],
    );
    assert_eq!(code, 0, "stdout: {stdout} stderr: {stderr}");
    // The reader is `uh_core::mcp::config::McpServerConfig` (camelCase keys). A
    // key this writer spelled differently is accepted, stored, and then ignored
    // at connect time, which is silent: deserialise with the real type instead
    // of reading the JSON by hand.
    let entry = server_entry(sandbox.path(), "docs");
    let parsed: uh_core::mcp::McpServerConfig =
        serde_json::from_value(entry.clone()).expect("the reader accepts what the writer wrote");
    match parsed {
        uh_core::mcp::McpServerConfig::Http {
            bearer_token_env_var,
            ..
        } => assert_eq!(
            bearer_token_env_var.as_deref(),
            Some("DOCS_TOKEN"),
            "the token variable survives the round trip, got: {entry}"
        ),
        other @ uh_core::mcp::McpServerConfig::Stdio { .. } => {
            panic!("an HTTP server was asked for, got {other:?}")
        }
    }
}

#[test]
fn a_literal_token_is_refused_instead_of_persisted() {
    let sandbox = sandbox();
    let (_, stderr, code) = run(
        sandbox.path(),
        &[
            "mcp",
            "add",
            "bad",
            "--url",
            "https://example.test/mcp",
            "--bearer-token-env-var",
            "sk-live-abc123",
        ],
    );
    assert_eq!(code, 1, "a token is not a variable name");
    assert!(
        stderr.contains("requires an environment variable name"),
        "got: {stderr}"
    );
    assert!(
        !sandbox.path().join("agent/settings.json").exists(),
        "nothing is written when the value is refused"
    );
}
