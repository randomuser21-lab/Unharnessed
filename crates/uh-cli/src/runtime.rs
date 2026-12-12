//! The process's tokio runtime: one builder and one shutdown bound, so the
//! install-time kernel bootstrap, the `model list` oneshot and the print/ACP
//! transports all enter and leave their runtime the same way.

use std::future::Future;
use std::time::Duration;

/// How long a runtime gives its background work after the mode's body
/// returns. After SIGTERM the ACP stdin reader stays blocked in its read,
/// which nothing can cancel: the shutdown waits that other work a moment,
/// never for that read forever.
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(1);

/// Run `body` on a fresh runtime (the multi-threaded flavour every mode can
/// need: blocking session work, the kernel, the ACP transport) and shut it
/// down with the process-wide bound before returning the outcome.
pub(crate) fn block_on<T, Fut>(body: Fut) -> Result<T, String>
where
    Fut: Future<Output = Result<T, String>>,
{
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|error| error.to_string())?;
    let outcome = runtime.block_on(body);
    runtime.shutdown_timeout(SHUTDOWN_TIMEOUT);
    outcome
}
