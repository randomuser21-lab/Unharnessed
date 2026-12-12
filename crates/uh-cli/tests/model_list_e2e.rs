//! `model list` and its search, against the real binary.
//!
//! The search rules themselves are unit-tested (`list_models.rs`), but nothing
//! covered what a user sees: which models are listed, in what order, what the
//! search matches (provider *and* id), the empty-result line and the exit code.
//! A fixture `models.toml` is enough: the command reads the catalog, it does
//! not call a provider.

#![cfg(unix)]

use std::path::Path;
use std::process::Command;

/// Two models on one provider, in one fixture agent dir.
const TWO_MODELS: &str = r#"
[providers.local]
base_url = "http://127.0.0.1:1/v1"
api = "openai-completions"
api_key = "test-key"
models = [{ id = "alpha-gpt" }, { id = "beta-1" }]
"#;

fn sandbox(models: &str) -> tempfile::TempDir {
    let sandbox = tempfile::TempDir::new().expect("sandbox");
    std::fs::create_dir_all(sandbox.path().join("home")).expect("home");
    std::fs::create_dir_all(sandbox.path().join("agent")).expect("agent dir");
    std::fs::write(sandbox.path().join("agent/models.toml"), models).expect("fixture models.toml");
    sandbox
}

fn run(sandbox: &Path, args: &[&str]) -> (String, String, i32) {
    let output = Command::new(env!("CARGO_BIN_EXE_unharnessed"))
        .args(args)
        .env("HOME", sandbox.join("home"))
        .env("TMPDIR", sandbox.join("home"))
        .env("UNHARNESSED_CODING_AGENT_DIR", sandbox.join("agent"))
        .env("UNHARNESSED_OFFLINE", "1")
        .current_dir(sandbox)
        .output()
        .expect("binary present");
    (
        String::from_utf8_lossy(&output.stdout).into_owned(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
        output.status.code().unwrap_or(-1),
    )
}

/// The model ids a table printed, in the order it printed them.
fn listed_models(stdout: &str) -> Vec<String> {
    stdout
        .lines()
        .skip(1)
        .filter(|line| !line.trim().is_empty())
        .map(|line| {
            line.split_whitespace()
                .nth(1)
                .unwrap_or_default()
                .to_string()
        })
        .collect()
}

#[test]
fn the_table_lists_every_model_in_provider_model_order() {
    let sandbox = sandbox(TWO_MODELS);
    let (stdout, stderr, code) = run(sandbox.path(), &["model", "list"]);
    assert_eq!(code, 0, "stderr: {stderr}");
    assert!(
        stdout.starts_with("provider"),
        "the table has a header row, got: {stdout}"
    );
    assert!(stdout.contains("local"), "the provider column is filled");
    assert_eq!(
        listed_models(&stdout),
        ["alpha-gpt", "beta-1"],
        "every model, in the catalog's order"
    );
}

#[test]
fn the_search_matches_the_model_id_and_the_provider() {
    let sandbox = sandbox(TWO_MODELS);
    let (by_id, _, code) = run(sandbox.path(), &["model", "list", "gpt"]);
    assert_eq!(code, 0);
    assert_eq!(listed_models(&by_id), ["alpha-gpt"], "a partial id matches");

    let (by_provider, _, code) = run(sandbox.path(), &["model", "list", "loc"]);
    assert_eq!(code, 0);
    assert_eq!(
        listed_models(&by_provider),
        ["alpha-gpt", "beta-1"],
        "the provider name is searched too, so one provider's prefix keeps its models"
    );

    // An empty query is not a query: the whole table comes back.
    let (empty, _, code) = run(sandbox.path(), &["model", "list", ""]);
    assert_eq!(code, 0);
    assert_eq!(listed_models(&empty), ["alpha-gpt", "beta-1"]);
}

#[test]
fn no_match_names_the_query_and_exits_zero() {
    let sandbox = sandbox(TWO_MODELS);
    let (stdout, stderr, code) = run(sandbox.path(), &["model", "list", "zzz"]);
    assert_eq!(code, 0, "an empty result is not a failure: {stderr}");
    assert_eq!(
        stdout.trim_end(),
        "No models matching \"zzz\"",
        "the line names what was searched for"
    );
}

#[test]
fn an_empty_catalog_says_where_models_come_from() {
    let sandbox = sandbox("");
    let (stdout, stderr, code) = run(sandbox.path(), &["model", "list"]);
    assert_eq!(code, 0, "stderr: {stderr}");
    assert_eq!(
        stdout.trim_end(),
        "No models available. Add a provider with models to models.toml."
    );
}
