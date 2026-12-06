//! End-to-end verifier for the tool-usage log rotation: the real binary,
//! an isolated agent dir, and the scripted faux provider drive one headless
//! turn that appends to `tool-usage.jsonl`. The log is pre-seeded past the
//! 64 MiB cap, so the process start must move it to `tool-usage.jsonl.1`.

use std::path::Path;
use std::process::Command;

const LOG: &str = "tool-usage.jsonl";
const ROTATED: &str = "tool-usage.jsonl.1";
/// The cap the code enforces (`tool_usage_log::MAX_BYTES`).
const CAP: u64 = 64 * 1024 * 1024;

fn run(agent_dir: &Path) -> (String, String, i32) {
    let home = tempfile::TempDir::new().unwrap();
    let bin = env!("CARGO_BIN_EXE_unharnessed");
    let script = serde_json::json!({ "responses": ["ok"] });
    let output = Command::new(bin)
        .args(["-p", "say something"])
        .env("HOME", home.path())
        .env("UNHARNESSED_CODING_AGENT_DIR", agent_dir)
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

fn len(path: &Path) -> u64 {
    std::fs::metadata(path).map_or(0, |meta| meta.len())
}

/// A log one byte past the cap must be moved aside at process start, the
/// previous `.1` is replaced (one generation kept), and the fresh log is
/// left for the run's appends. A turn that runs no tool writes no record,
/// so the assertions are on the rotation itself: the full log in `.1`, no
/// `tool-usage.jsonl` left behind, and the run's own session on disk.
#[test]
fn tool_usage_log_rotates_past_the_cap() {
    let dir = tempfile::TempDir::new().unwrap();
    let agent_dir = dir.path().join("agent");
    std::fs::create_dir_all(&agent_dir).unwrap();
    let log = agent_dir.join(LOG);
    let rotated = agent_dir.join(ROTATED);
    std::fs::write(&log, vec![b'x'; usize::try_from(CAP).unwrap() + 1]).unwrap();
    std::fs::write(&rotated, b"stale generation\n").unwrap();

    let (stdout, stderr, code) = run(&agent_dir);
    assert_eq!(code, 0, "stderr: {stderr}");
    assert_eq!(stdout, "ok\n");

    assert_eq!(len(&rotated), CAP + 1, "the full log moved to .1");
    assert!(
        !log.exists(),
        "no append handle is opened by a turn that runs no tool"
    );
    assert!(
        std::fs::read_dir(&agent_dir)
            .unwrap()
            .filter_map(Result::ok)
            .any(|entry| entry.path() == agent_dir.join("sessions")),
        "the run persisted its session"
    );
}

/// Under the cap nothing moves: the seeded log keeps its bytes and no
/// `.1` appears (a turn that runs no tool appends nothing, so the size is
/// the pre-seeded one).
#[test]
fn tool_usage_log_is_left_alone_under_the_cap() {
    let dir = tempfile::TempDir::new().unwrap();
    let agent_dir = dir.path().join("agent");
    std::fs::create_dir_all(&agent_dir).unwrap();
    let log = agent_dir.join(LOG);
    std::fs::write(&log, b"prior line\n").unwrap();

    let (stdout, stderr, code) = run(&agent_dir);
    assert_eq!(code, 0, "stderr: {stderr}");
    assert_eq!(stdout, "ok\n");

    assert!(
        !agent_dir.join(ROTATED).exists(),
        "no rotation under the cap"
    );
    assert_eq!(
        std::fs::read(&log).unwrap(),
        b"prior line\n",
        "the seeded log is untouched"
    );
}
