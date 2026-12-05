//! P5-V1 verifier (not a test): a busy kernel cell must be killed after the
//! reuse window instead of holding the single REPL for the rest of its run.
//!
//! Drives a real `python -m rlm.repl` child: starts a cell that ignores the
//! out-of-band interrupt (a tight C-level sleep loop), then issues a second
//! execute and times how long it waits. With the cooperative-cancel-then-kill
//! escalation the second execute settles in ~the reuse window (5s) + grace,
//! not after the busy cell's full 60s run.
//!
//! Usage: `cargo run -p uh-core --example busy_kill --release-fast` (dev ok)
#![allow(clippy::large_futures, clippy::too_many_lines)]

use std::collections::HashMap;
use std::path::PathBuf;
use std::time::Instant;

use uh_core::kernel::bootstrap::build_rlm_bootstrap_code;
use uh_core::kernel::manager::{KernelStartOptions, ReplKernelManager};
use uh_core::kernel::shared::{
    ExecuteOptions, ExecuteStatus, HostRequestHandlers, KernelManagerOptions,
};

fn kernel_python() -> PathBuf {
    if let Some(explicit) = std::env::var_os("UH_CORE_KERNEL_PYTHON") {
        return PathBuf::from(explicit);
    }
    PathBuf::from(std::env::var("HOME").unwrap_or_else(|_| "/root".into()))
        .join(".unharnessed/kernel-venv/bin/python")
}

#[tokio::main]
async fn main() {
    let options = KernelManagerOptions {
        python: Some(kernel_python()),
        cwd: Some(std::env::temp_dir()),
        env: HashMap::new(),
        session_id: Some("busy-kill-verify".into()),
        host_handlers: HostRequestHandlers::new(),
        python_skills: Vec::new(),
        on_background_work_settled: None,
        snapshot: None,
        bootstrap_code: Some(build_rlm_bootstrap_code(&[])),
        stderr_log_path: None,
    };
    let manager = ReplKernelManager::new(options);
    manager
        .start(KernelStartOptions::default())
        .await
        .expect("start");
    let boot = manager
        .execute(&build_rlm_bootstrap_code(&[]), ExecuteOptions::default())
        .await
        .expect("bootstrap");
    assert_eq!(boot.status, ExecuteStatus::Ok, "bootstrap: {}", boot.stderr);

    // A cell that ignores the cooperative interrupt: a long C-level sleep the
    // runtime's KeyboardInterrupt cannot break out of quickly.
    let busy = "import time\ntime.sleep(60)\nprint('busy done')";
    let busy_mgr = manager.clone();
    let busy_task =
        tokio::spawn(async move { busy_mgr.execute(busy, ExecuteOptions::default()).await });
    // Let the busy cell reach the kernel and start running.
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;

    let second = Instant::now();
    let result = manager
        .execute("print('second ran')", ExecuteOptions::default())
        .await;
    let waited = second.elapsed();

    eprintln!("second execute waited {waited:?}: {result:?}");
    let _ = busy_task.await;

    // The second cell must settle well under the busy cell's 60s run.
    assert!(waited < std::time::Duration::from_secs(20), "second execute waited {waited:?}, expected < 20s (busy cell should be killed after the 5s reuse window)");
    match &result {
        Ok(r) => eprintln!("second status={:?} stdout={:?}", r.status, r.stdout),
        Err(e) => eprintln!("second error: {e:#}"),
    }
    manager.kill();
    eprintln!("PASS: busy cell killed, single REPL freed in {waited:?}");
}
