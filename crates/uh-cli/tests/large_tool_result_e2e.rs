//! E2E (C4): a large `ipython` tool result reaches the model as a content-only
//! pointer, and the rendered context stops growing with the body. The session
//! keeps the raw result (nothing is destroyed), which the test reads back from
//! the session JSONL.
//!
//! Three foreground cells print 48 000 characters; each is followed by
//! `acp_status`, whose reported context estimate must grow by the pointer only
//! (~one line), not by the body. The closing `echoContext` turn echoes the
//! model-visible messages, where the three pointers must appear and the body
//! must not.

use std::path::PathBuf;
use std::process::Command;

/// The kernel interpreter: `UH_E2E_KERNEL_PYTHON`, else the default venv under
/// the real HOME. A missing kernel skips the test (it needs a live sidecar).
fn kernel_python() -> Option<PathBuf> {
    if let Some(explicit) = std::env::var_os("UH_E2E_KERNEL_PYTHON") {
        let explicit = PathBuf::from(explicit);
        assert!(
            explicit.exists(),
            "UH_E2E_KERNEL_PYTHON {} not found",
            explicit.display()
        );
        return Some(explicit);
    }
    let candidate = PathBuf::from(std::env::var("HOME").map_or_else(
        |_| "/home/ubuntu/.unharnessed/kernel-venv/bin/python".to_string(),
        |home| format!("{home}/.unharnessed/kernel-venv/bin/python"),
    ));
    if candidate.exists() {
        return Some(candidate);
    }
    eprintln!(
        "kernel python {} not found; skipping live kernel e2e",
        candidate.display()
    );
    None
}

fn text_of(message: &serde_json::Value) -> String {
    match message.get("content") {
        Some(serde_json::Value::String(text)) => text.clone(),
        Some(serde_json::Value::Array(blocks)) => blocks
            .iter()
            .filter_map(|block| block.get("text").and_then(serde_json::Value::as_str))
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

/// The `context: ~N tokens` number of one `acp_status` tool result.
fn context_tokens(text: &str) -> Option<u64> {
    let rest = text.strip_prefix("context: ~")?;
    rest.split_whitespace().next()?.parse().ok()
}

#[test]
fn large_ipython_result_is_a_pointer_and_context_stays_flat() {
    let _guard = serial_test_guard();
    let Some(kernel_python) = kernel_python() else {
        return;
    };
    let home = tempfile::TempDir::new().unwrap();
    let agent_dir = home.path().join(".unharnessed");
    std::fs::create_dir_all(&agent_dir).unwrap();
    std::fs::write(
        agent_dir.join("settings.json"),
        serde_json::json!({ "compaction": { "agentDriven": true } }).to_string(),
    )
    .unwrap();

    let cell = "print('x' * 48000)";
    let script = serde_json::json!({
        "responses": [
            { "content": [ { "type": "toolCall", "name": "ipython", "arguments": { "code": cell } } ] },
            { "content": [ { "type": "toolCall", "name": "acp_status", "arguments": {} } ] },
            { "content": [ { "type": "toolCall", "name": "ipython", "arguments": { "code": cell } } ] },
            { "content": [ { "type": "toolCall", "name": "acp_status", "arguments": {} } ] },
            { "content": [ { "type": "toolCall", "name": "ipython", "arguments": { "code": cell } } ] },
            { "content": [ { "type": "toolCall", "name": "acp_status", "arguments": {} } ] },
            { "echoContext": true },
            { "text": "done" },
        ]
    });
    let bin = env!("CARGO_BIN_EXE_unharnessed");
    let output = Command::new(bin)
        .args(["--mode", "json", "-p", "go"])
        .env("HOME", home.path())
        .env("UNHARNESSED_KERNEL_PYTHON", &kernel_python)
        .env("UNHARNESSED_FAUX_SCRIPT", script.to_string())
        .env_remove("UNHARNESSED_CODING_AGENT_DIR")
        .env_remove("UNHARNESSED_SESSION_DIR")
        .env_remove("UNHARNESSED_CODING_AGENT_SESSION_DIR")
        .current_dir(home.path())
        .output()
        .expect("binary present");
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    assert_eq!(output.status.code(), Some(0), "stderr: {stderr}");
    let events: Vec<serde_json::Value> = stdout
        .lines()
        .map(serde_json::from_str)
        .collect::<Result<_, _>>()
        .unwrap();

    // The three `acp_status` readings: each extra large result may add only its
    // pointer (~a line), not its body (~5 000 tokens after the capture cap).
    let mut context = Vec::new();
    // The echoed model-visible messages: three pointers, no body.
    let mut echoed = None;
    for event in &events {
        if event["type"] != "message_end" {
            continue;
        }
        let message = &event["message"];
        let text = text_of(message);
        if message["role"] == "toolResult" {
            if let Some(tokens) = context_tokens(&text) {
                context.push(tokens);
            }
        } else if message["role"] == "assistant" && text.contains("tool result elided") {
            echoed = Some(text);
        }
    }
    assert_eq!(context.len(), 3, "three acp_status readings: {context:?}");
    for pair in context.windows(2) {
        let growth = pair[1].saturating_sub(pair[0]);
        assert!(
            growth < 400,
            "a large tool result leaked its body into the context: {context:?}"
        );
    }
    let echoed = echoed.expect("the echoContext turn carrying the pointers");
    assert_eq!(
        echoed.matches("[tool result elided: ipython").count(),
        3,
        "one pointer per large result: {echoed}"
    );
    assert!(
        !echoed.contains(&"x".repeat(100)),
        "the raw body reached the model: {echoed}"
    );

    // Nothing is destroyed: the session entry keeps the raw capture.
    let sessions = agent_dir.join("sessions");
    let mut longest_run = 0usize;
    for entry in std::fs::read_dir(&sessions).unwrap().flatten() {
        let row = std::fs::read_to_string(entry.path()).unwrap_or_default();
        longest_run = longest_run.max(row.chars().filter(|c| *c == 'x').count());
    }
    assert!(
        longest_run > 20_000,
        "the session no longer holds the raw ipython output (longest x run {longest_run})"
    );
}

/// Serialize the live-kernel tests: each boots its own kernel and the kernel
/// bootstrap is CPU-heavy. Mirrors `packaged_layout_e2e::serial_guard`.
fn serial_test_guard() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    LOCK.lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}
