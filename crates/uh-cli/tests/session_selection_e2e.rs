//! Session selection and its two refusals, binary level.
//!
//! Both messages below had exactly one test each, and both of those tests
//! were deleted along with the public `--resume` surface they drove. The
//! behaviours they guarded are still live — a selector that matches nothing,
//! and a session already open in another process — so they are pinned here
//! through the surfaces that remain: the internal `--unharnessed-resume`
//! selector the terminal UI passes, and `-c` against the same session folder.

#![cfg(unix)]

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

fn sandbox() -> tempfile::TempDir {
    let sandbox = tempfile::TempDir::new().expect("sandbox");
    for dir in ["home", "cwd", "agent", "sessions"] {
        std::fs::create_dir_all(sandbox.path().join(dir)).expect("create sandbox directory");
    }
    sandbox
}

/// A binary invocation in the sandbox: fixture agent dir, no ambient
/// installation, no network, its own session folder.
fn command(binary: &Path, sandbox: &Path, args: &[&str]) -> Command {
    command_of(binary, sandbox, args, true)
}

/// The same invocation, optionally without the `timeout` wrapper. Without
/// it the pid of the child is the pid the refusal must name, which is what
/// the lease test checks.
fn command_of(binary: &Path, sandbox: &Path, args: &[&str], wrapped: bool) -> Command {
    let mut command = if wrapped {
        let mut command = Command::new("timeout");
        command.arg("30").arg(binary);
        command
    } else {
        Command::new(binary)
    };
    command
        .args(args)
        .arg("--session-dir")
        .arg(sandbox.join("sessions"))
        .env("UNHARNESSED_CODING_AGENT_DIR", sandbox.join("agent"))
        .env("HOME", sandbox.join("home"))
        .env("TMPDIR", sandbox.join("home"))
        .env("UNHARNESSED_OFFLINE", "1")
        .current_dir(sandbox.join("cwd"));
    command
}

fn script(text: &str) -> String {
    format!("{{\"responses\":[\"{text}\"]}}")
}

fn run(binary: &Path, sandbox: &Path, args: &[&str], faux: &str) -> (Option<i32>, String, String) {
    let output = command(binary, sandbox, args)
        .env("UNHARNESSED_FAUX_SCRIPT", faux)
        .output()
        .expect("failed to spawn binary under test");
    (
        output.status.code(),
        String::from_utf8_lossy(&output.stdout).into_owned(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

fn session_files(sandbox: &Path) -> Vec<PathBuf> {
    let mut files: Vec<PathBuf> = std::fs::read_dir(sandbox.join("sessions"))
        .expect("read the session folder")
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "jsonl"))
        .collect();
    files.sort();
    files
}

#[test]
fn a_selector_that_matches_no_session_names_it_and_points_at_the_picker() {
    let sandbox = sandbox();
    let (code, _, stderr) = run(
        Path::new(env!("CARGO_BIN_EXE_unharnessed")),
        sandbox.path(),
        &["--unharnessed-resume", "zzz", "-p", "hello"],
        &script("unused"),
    );

    assert_eq!(code, Some(1), "stderr: {stderr}");
    assert!(
        stderr.contains("No session found matching 'zzz'"),
        "the message must name the selector it could not resolve; got: {stderr}"
    );
    assert!(
        stderr.contains("press Ctrl+R to browse sessions"),
        "the message must say where the picker is; got: {stderr}"
    );
}

#[test]
fn a_second_process_on_an_open_session_is_refused_and_names_the_holder() {
    let sandbox = sandbox();
    let binary = PathBuf::from(env!("CARGO_BIN_EXE_unharnessed"));

    // One saved session to contend over.
    let (code, _, stderr) = run(&binary, sandbox.path(), &["-p", "first"], &script("first"));
    assert_eq!(code, Some(0), "the first run must save a session: {stderr}");
    assert_eq!(session_files(sandbox.path()).len(), 1, "one session file");

    // The holder: a run whose answer is delayed, so it keeps the lease.
    let mut holder = command_of(&binary, sandbox.path(), &["-c", "-p", "slow"], false)
        .env(
            "UNHARNESSED_FAUX_SCRIPT",
            "{\"responses\":[{\"delayMs\":20000,\"text\":\"slow\"}]}",
        )
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("failed to spawn the holder");

    let sandbox_path: &Path = sandbox.path();
    // Wait for the lease artifact rather than for a fixed delay: the run is
    // refused only once the holder actually holds the file. The artifact is
    // `<agent dir>/session-leases/<hash>.lock/owner.json`.
    let leases = sandbox_path.join("agent").join("session-leases");
    let deadline = Instant::now() + Duration::from_secs(20);
    let held = || {
        std::fs::read_dir(&leases).is_ok_and(|entries| {
            entries
                .filter_map(Result::ok)
                .any(|entry| entry.path().is_dir() && entry.path().join("owner.json").exists())
        })
    };
    while !held() {
        assert!(
            Instant::now() < deadline,
            "the holder never took a lease under {}",
            leases.display()
        );
        std::thread::sleep(Duration::from_millis(50));
    }

    let (code, _, stderr) = run(
        &binary,
        sandbox.path(),
        &["-c", "-p", "concurrent"],
        &script("other"),
    );
    let _ = holder.kill();
    let _ = holder.wait();

    assert_eq!(
        code,
        Some(1),
        "a refused run must not pretend to work: {stderr}"
    );
    assert!(
        stderr.contains("This session is currently open in another Unharnessed process"),
        "the refusal must say what is open; got: {stderr}"
    );
    assert!(
        stderr.contains(&format!("pid {}", holder.id())),
        "the refusal must name the holder ({}) so it can be killed; got: {stderr}",
        holder.id()
    );
    assert!(
        stderr.contains(&format!("kill {}", holder.id())),
        "the refusal must hand over the command that ends it; got: {stderr}"
    );
}

// A path-like selector is used as-is, and opening a session file re-terminates
// and repairs it: pointed at any other text file, a resume rewrote that file
// (truncated, then given a session header) and exited 0.
#[test]
fn a_selector_naming_a_plain_file_neither_opens_nor_rewrites_it() {
    let sandbox = sandbox();
    let notes = sandbox.path().join("notes.txt");
    std::fs::write(&notes, "my own notes\nsecond line\n").expect("write the file");
    let selector = notes.to_string_lossy().into_owned();

    let (code, _, stderr) = run(
        Path::new(env!("CARGO_BIN_EXE_unharnessed")),
        sandbox.path(),
        &["--unharnessed-resume", &selector, "-p", "hello"],
        &script("unused"),
    );

    assert_eq!(code, Some(1), "stderr: {stderr}");
    assert!(
        stderr.contains("Not a session file"),
        "the refusal names what the file is not; got: {stderr}"
    );
    assert_eq!(
        std::fs::read_to_string(&notes).expect("the file is still readable"),
        "my own notes\nsecond line\n",
        "the file must be untouched"
    );
}

// The same path check keeps a FIFO from blocking the open forever.
#[test]
fn a_selector_naming_a_fifo_is_refused_instead_of_blocking() {
    let sandbox = sandbox();
    let pipe = sandbox.path().join("pipe.jsonl");
    assert!(
        std::process::Command::new("mkfifo")
            .arg(&pipe)
            .status()
            .expect("mkfifo")
            .success(),
        "the test needs mkfifo for its fixture"
    );
    let selector = pipe.to_string_lossy().into_owned();
    let started = Instant::now();

    let (code, _, stderr) = run(
        Path::new(env!("CARGO_BIN_EXE_unharnessed")),
        sandbox.path(),
        &["--unharnessed-resume", &selector, "-p", "hello"],
        &script("unused"),
    );

    assert_eq!(code, Some(1), "stderr: {stderr}");
    assert!(
        stderr.contains("not a regular file"),
        "the refusal says why; got: {stderr}"
    );
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "a FIFO must not be opened: took {:?}",
        started.elapsed()
    );
}
