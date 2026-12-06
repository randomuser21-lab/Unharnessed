use std::path::PathBuf;

use anyhow::anyhow;

use crate::kernel::cancellation::AbortSignal;

use super::boot_gate::{default_kernel_boot_concurrency, resolve_kernel_boot_concurrency};
use super::startup::startup_failure_is_retryable;
use super::{IpythonKernelProvisioner, IpythonKernelProvisionerOptions};

#[test]
fn boot_concurrency_defaults_and_override() {
    let default = default_kernel_boot_concurrency();
    assert!(default >= 4);
    std::env::set_var("UNHARNESSED_MAX_CONCURRENT_KERNEL_BOOTS", "2");
    assert_eq!(resolve_kernel_boot_concurrency(), 2);
    std::env::set_var("UNHARNESSED_MAX_CONCURRENT_KERNEL_BOOTS", "0");
    assert_eq!(resolve_kernel_boot_concurrency(), default);
    std::env::set_var("UNHARNESSED_MAX_CONCURRENT_KERNEL_BOOTS", "junk");
    assert_eq!(resolve_kernel_boot_concurrency(), default);
    std::env::set_var("UNHARNESSED_MAX_CONCURRENT_KERNEL_BOOTS", "1000");
    assert_eq!(resolve_kernel_boot_concurrency(), 64);
    std::env::remove_var("UNHARNESSED_MAX_CONCURRENT_KERNEL_BOOTS");
}

#[tokio::test]
async fn ensure_rejects_aborted_signal() {
    let provisioner =
        IpythonKernelProvisioner::new("/tmp", IpythonKernelProvisionerOptions::default());
    let error = provisioner
        .ensure(None, Some(AbortSignal::aborted()))
        .await
        .expect_err("aborted startup must reject");
    assert!(error.to_string().contains("aborted"));
}

#[tokio::test]
async fn dispose_then_ensure_fails() {
    let provisioner =
        IpythonKernelProvisioner::new("/tmp", IpythonKernelProvisionerOptions::default());
    provisioner.dispose(None).await;
    let error = provisioner
        .ensure(None, None)
        .await
        .expect_err("disposed provisioner");
    assert!(error.to_string().contains("disposed"));
}

#[test]
fn retryable_failure_classification() {
    assert!(startup_failure_is_retryable(&anyhow!(
        "failed to spawn kernel python /x"
    )));
    assert!(startup_failure_is_retryable(&anyhow!(
        "Kernel did not become ready within 30000ms. stderr tail: ..."
    )));
    assert!(!startup_failure_is_retryable(&anyhow!(
        "Kernel provisioner disposed before start"
    )));
    assert!(!startup_failure_is_retryable(&anyhow!(
        "Python execution aborted"
    )));
    assert!(!startup_failure_is_retryable(&anyhow!(
        "UNHARNESSED_KERNEL_PYTHON points to a Python missing a current unharnessed-runtime: /bad"
    )));
    assert!(!startup_failure_is_retryable(&anyhow!(
        "Kernel runtime speaks protocol 2, expected 3. \
         Update unharnessed-runtime in the kernel Python (UNHARNESSED_KERNEL_PYTHON) to match this unharnessed."
    )));
}

#[tokio::test]
async fn startup_failure_surfaces_cause_and_duration() {
    let options = IpythonKernelProvisionerOptions {
        python: Some(PathBuf::from("/nonexistent/kernel-python-for-test")),
        ..Default::default()
    };
    let provisioner = IpythonKernelProvisioner::new("/tmp", options);
    let error = provisioner
        .ensure(None, None)
        .await
        .expect_err("bogus python must fail");
    let message = format!("{error:#}");
    assert!(
        message.contains("kernel startup failed after "),
        "error must carry the duration: {message}"
    );
    assert!(
        message.contains("ms: "),
        "error must carry the duration unit: {message}"
    );
    assert!(
        message.contains("failed to spawn"),
        "error must carry the spawn cause: {message}"
    );
    // The next ensure() retries fresh rather than rethrowing the memo.
    assert!(provisioner.ensure(None, None).await.is_err());
}

#[tokio::test]
async fn startup_retries_transient_failure() {
    // One retry (the default), so the bogus-python boot fails twice and
    // the backoff (>= 250ms) shows up in the elapsed time.
    let started = std::time::Instant::now();
    let options = IpythonKernelProvisionerOptions {
        python: Some(PathBuf::from("/nonexistent/kernel-python-for-test")),
        ..Default::default()
    };
    let provisioner = IpythonKernelProvisioner::new("/tmp", options);
    assert!(provisioner.ensure(None, None).await.is_err());
    assert!(
        started.elapsed() >= std::time::Duration::from_millis(250),
        "the retry backoff must elapse before the failure surfaces"
    );
}

#[tokio::test]
async fn startup_retry_cancelled_by_dispose() {
    let options = IpythonKernelProvisionerOptions {
        python: Some(PathBuf::from("/nonexistent/kernel-python-for-test")),
        ..Default::default()
    };
    let provisioner = IpythonKernelProvisioner::new("/tmp", options);
    let p = provisioner.clone();
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        p.dispose(None).await;
    });
    // The boot fails; the dispose cancels any pending retry, so ensure()
    // settles without hanging on the backoff chain.
    let started = std::time::Instant::now();
    let _ = provisioner.ensure(None, None).await;
    assert!(
        started.elapsed() < std::time::Duration::from_secs(5),
        "dispose during retry must cancel the backoff promptly"
    );
}

#[tokio::test]
async fn clone_shares_kernel_state() {
    let provisioner =
        IpythonKernelProvisioner::new("/tmp", IpythonKernelProvisionerOptions::default());
    let clone = provisioner.clone();
    provisioner.dispose(None).await;
    assert!(clone.ensure(None, None).await.is_err());
}

/// The prewarm contract (TS `prewarm(): void this.ensure().catch(() =>
/// {})`): a background boot never surfaces its failure at the call site,
/// and the swallowed failure stays recoverable — the next `ensure()` runs
/// (and surfaces) a fresh attempt, the lazy first-call start.
#[tokio::test]
async fn prewarm_swallows_failure_and_keeps_lazy_fallback() {
    let options = IpythonKernelProvisionerOptions {
        python: Some(PathBuf::from("/nonexistent/kernel-python-for-test")),
        ..Default::default()
    };
    let provisioner = IpythonKernelProvisioner::new("/tmp", options);
    // Returns immediately; the background boot fails on its own.
    provisioner.prewarm();
    // Let the background startup settle into its failure.
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    assert!(
        !provisioner.has_running_kernel(),
        "the failed prewarm must not leave a running kernel"
    );
    // The next ensure() surfaces the prewarm's swallowed cause (or a
    // fresh attempt's identical one) instead of hanging on the memo.
    let error = provisioner
        .ensure(None, None)
        .await
        .expect_err("the bogus python must fail ensure too");
    assert!(
        format!("{error:#}").contains("failed to spawn"),
        "ensure must surface the spawn cause: {error:#}"
    );
}
