//! The boot gate: how many kernel boots may run at once, process-wide.
//!
//! Ported from `core/kernel/boot-gate.ts`.

use std::sync::{Arc, Mutex};

/// Above core count because boots are IO-bound, capped so a fan-out can't
/// thrash the FS past the ready-handshake window.
pub(crate) fn default_kernel_boot_concurrency() -> usize {
    let cores = std::thread::available_parallelism().map_or(4, std::num::NonZero::get);
    16.min((cores * 2).max(4))
}

/// One parser for the kernel's numeric env knobs: unset, empty, non-numeric
/// or below `min` yields `default`; anything else is clamped to `max`.
pub(crate) fn env_usize(name: &str, default: usize, min: usize, max: usize) -> usize {
    std::env::var(name)
        .ok()
        .and_then(|raw| raw.trim().parse::<usize>().ok())
        .filter(|value| *value >= min)
        .map_or(default, |value| value.min(max))
}

pub(crate) fn resolve_kernel_boot_concurrency() -> usize {
    env_usize(
        "UNHARNESSED_MAX_CONCURRENT_KERNEL_BOOTS",
        default_kernel_boot_concurrency(),
        1,
        64,
    )
}

/// Semaphore bounding concurrent kernel boots. Resolved lazily on first boot so
/// an env override set before the first kernel starts is honored.
static BOOT_PERMITS: Mutex<Option<Arc<tokio::sync::Semaphore>>> = Mutex::new(None);

pub(crate) async fn with_kernel_boot_permit<F, Fut>(boot: F) -> Fut::Output
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future,
{
    let permits = {
        let mut guard = BOOT_PERMITS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard
            .get_or_insert_with(|| {
                Arc::new(tokio::sync::Semaphore::new(
                    resolve_kernel_boot_concurrency(),
                ))
            })
            .clone()
    };
    let _permit = permits.acquire().await;
    boot().await
}
