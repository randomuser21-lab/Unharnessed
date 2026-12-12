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
