//! E2E: a session file that loads as empty (corrupt / headerless) must be
//! quarantined as `<name>.bak` before the truncation rewrite lands.

use std::path::Path;

use uh_core::session::manager::SessionManager;

#[test]
fn corrupt_session_is_quarantined_before_truncation() {
    let dir = tempfile::tempdir().unwrap();
    let sessions = dir.path().join("sessions");
    std::fs::create_dir_all(&sessions).unwrap();
    let file = sessions.join("session-corrupt.jsonl");
    let transcription =
        "{\"type\":\"user\",\"message\":\"hello\"}\n{\"type\":\"assistant\",\"message\":\"hi\"}\n";
    std::fs::write(&file, transcription).unwrap();

    let manager = SessionManager::open(Path::new("/tmp"), &sessions, &file);

    let backup = sessions.join("session-corrupt.bak");
    let saved = std::fs::read_to_string(&backup).expect("transcription quarantined");
    assert_eq!(saved, transcription);
    let rewritten = std::fs::read_to_string(&file).unwrap();
    assert!(!rewritten.contains("hello"), "file truncated: {rewritten}");
    assert_eq!(manager.get_session_file(), Some(file.as_path()));
}
