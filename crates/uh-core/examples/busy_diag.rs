//! diagnostic: how does a busy time.sleep cell respond to interrupt, and how
//! long does the next execute wait?
#![allow(clippy::large_futures)]
#![allow(clippy::many_single_char_names)]
use std::collections::HashMap;
use std::path::PathBuf;
use std::time::Instant;
use uh_core::kernel::bootstrap::build_rlm_bootstrap_code;
use uh_core::kernel::manager::{KernelStartOptions, ReplKernelManager};
use uh_core::kernel::shared::{
    ExecuteOptions, ExecuteStatus, HostRequestHandlers, KernelManagerOptions,
};

fn kp() -> PathBuf {
    std::env::var_os("UH_CORE_KERNEL_PYTHON").map_or_else(
        || {
            PathBuf::from(std::env::var("HOME").unwrap_or_else(|_| "/root".into()))
                .join(".unharnessed/kernel-venv/bin/python")
        },
        PathBuf::from,
    )
}

#[tokio::main]
async fn main() {
    let options = KernelManagerOptions {
        python: Some(kp()),
        cwd: Some(std::env::temp_dir()),
        env: HashMap::new(),
        session_id: Some("diag".into()),
        host_handlers: HostRequestHandlers::new(),
        python_skills: Vec::new(),
        on_background_work_settled: None,
        snapshot: None,
        bootstrap_code: Some(build_rlm_bootstrap_code(&[])),
        stderr_log_path: None,
    };
    let m = ReplKernelManager::new(options);
    m.start(KernelStartOptions::default()).await.expect("start");
    let b = m
        .execute(&build_rlm_bootstrap_code(&[]), ExecuteOptions::default())
        .await
        .expect("boot");
    assert_eq!(b.status, ExecuteStatus::Ok);
    let busy = "import time\ntime.sleep(60)\nprint('busy done')";
    let m2 = m.clone();
    let t = tokio::spawn(async move { m2.execute(busy, ExecuteOptions::default()).await });
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    let s = Instant::now();
    let r = m
        .execute("print('second')", ExecuteOptions::default())
        .await;
    eprintln!("DIAG second waited {:?}: {:?}", s.elapsed(), r);
    let _ = t.await;
    m.kill();
}
