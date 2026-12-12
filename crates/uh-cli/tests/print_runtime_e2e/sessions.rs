use super::*;

#[test]
fn print_mode_persists_a_session_file_by_default() {
    let home = isolated_home();
    let script = serde_json::json!({ "responses": ["persisted answer"] });
    let (stdout, stderr, code) = run_in_home(home.path(), &["-p", "hello there"], &script);
    assert_eq!(code, 0, "stderr: {stderr}");
    assert_eq!(stdout, "persisted answer\n");

    let files = session_files(home.path());
    assert_eq!(files.len(), 1, "one session file, got {files:?}");
    let entries = read_entries(&files[0]);

    // Header first, then the creation prefix, then user + assistant.
    let types: Vec<&str> = entries
        .iter()
        .map(|entry| entry["type"].as_str().unwrap_or_default())
        .collect();
    assert_eq!(types[0], "session");
    assert!(types.contains(&"model_change"));
    assert!(types.contains(&"thinking_level_change"));
    let user = entries
        .iter()
        .find(|entry| entry["type"] == "message" && entry["message"]["role"] == "user")
        .expect("user message persisted");
    assert_eq!(user["message"]["content"][0]["text"], "hello there");
    let assistant = entries
        .iter()
        .find(|entry| entry["type"] == "message" && entry["message"]["role"] == "assistant")
        .expect("assistant message persisted");
    assert_eq!(
        assistant["message"]["content"][0]["text"],
        "persisted answer"
    );
    // The header records the run cwd (the isolated HOME).
    assert_eq!(entries[0]["cwd"], home.path().display().to_string());
}

#[test]
fn print_mode_no_session_writes_nothing() {
    let home = isolated_home();
    let script = serde_json::json!({ "responses": ["gone"] });
    let (stdout, stderr, code) = run_in_home(home.path(), &["-p", "hi", "--no-session"], &script);
    assert_eq!(code, 0, "stderr: {stderr}");
    assert_eq!(stdout, "gone\n");
    assert_eq!(session_files(home.path()).len(), 0);
}

#[test]
fn print_mode_continue_recent_reuses_the_latest_session() {
    let home = isolated_home();
    let script = serde_json::json!({ "responses": ["one"] });
    let (_, _, code) = run_in_home(home.path(), &["-p", "one"], &script);
    assert_eq!(code, 0);
    assert_eq!(session_files(home.path()).len(), 1);

    let script = serde_json::json!({ "responses": ["two"] });
    let (stdout, stderr, code) = run_in_home(home.path(), &["--continue", "-p", "two"], &script);
    assert_eq!(code, 0, "stderr: {stderr}");
    assert_eq!(stdout, "two\n");
    assert_eq!(
        session_files(home.path()).len(),
        1,
        "continue reuses the saved session"
    );
}

/// Headless regression for thinking-level resolution: `--thinking max` on a
/// reasoning faux model (supported levels `off`..`high`) must persist the
/// clamped effective level in the session JSONL — the same clamp the
/// interactive daemon path now applies.
#[test]
fn print_mode_thinking_max_persists_the_clamped_high_level() {
    let home = isolated_home();
    // `reasoning: true` without a thinkingLevelMap: supported levels are
    // off/minimal/low/medium/high, so max clamps up-to-down to high.
    let script = serde_json::json!({ "reasoning": true, "responses": ["clamped answer"] });
    let (stdout, stderr, code) =
        run_in_home(home.path(), &["-p", "--thinking", "max", "hello"], &script);
    assert_eq!(code, 0, "stderr: {stderr}");
    assert_eq!(stdout, "clamped answer\n");

    let files = session_files(home.path());
    assert_eq!(files.len(), 1, "one session file, got {files:?}");
    let entries = read_entries(&files[0]);
    let level = entries
        .iter()
        .find(|entry| entry["type"] == "thinking_level_change")
        .expect("thinking_level_change persisted");
    assert_eq!(level["thinkingLevel"], "high");
}

/// The clamp also applies on the way down: a non-reasoning faux model maps
/// any requested level to off.
#[test]
fn print_mode_thinking_clamps_to_off_for_non_reasoning_models() {
    let home = isolated_home();
    let script = serde_json::json!({ "responses": ["plain answer"] });
    let (stdout, stderr, code) =
        run_in_home(home.path(), &["-p", "--thinking", "high", "hello"], &script);
    assert_eq!(code, 0, "stderr: {stderr}");
    assert_eq!(stdout, "plain answer\n");

    let files = session_files(home.path());
    assert_eq!(files.len(), 1, "one session file, got {files:?}");
    let entries = read_entries(&files[0]);
    let level = entries
        .iter()
        .find(|entry| entry["type"] == "thinking_level_change")
        .expect("thinking_level_change persisted");
    assert_eq!(level["thinkingLevel"], "off");
}
