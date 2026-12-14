//! Kernel client for the REPL runtime: the kernel is a JSON-lines subprocess
//! (`python -m rlm.repl`) — requests on stdin, events on stdout, stderr kept
//! as a diagnostics tail. The protocol is documented in
//! unharnessed-runtime/src/rlm/repl.md (protocol version 3).
//!
//! Ported from `core/kernel/repl-manager.ts`.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use std::io::Write;

use anyhow::anyhow;
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::sync::{oneshot, Notify};

use crate::kernel::cancellation::{merge_signals, AbortSignal};
use crate::kernel::live_kernels;
use crate::kernel::orphan_journal;
use crate::kernel::protocol::{parse_event, Event, Request, REPL_PROTOCOL_VERSION};
use crate::kernel::shared::{
    parse_attachment_display, parse_diff_display, AbortMode, ExecuteOptions, ExecuteResult,
    ExecuteStatus, HostRequestPayload, KernelAttachment, KernelChange, KernelChangeListener,
    KernelDiffDisplay, KernelError, KernelManagerOptions, KernelShutdownOptions, StreamName,
    ATTACHMENT_DISPLAY_MIME, BASH_ACTIVITY_DISPLAY_MIME, DEFAULT_MAX_OUTPUT_CHARS,
    DEFAULT_SNAPSHOT_DEBOUNCE_MS, DIFF_DISPLAY_MIME, HOST_REQUEST_SHUTDOWN_TIMEOUT_MS,
    KERNEL_ABORT_GRACE_MS, KERNEL_BUSY_AFTER_INTERRUPT_MESSAGE, KERNEL_BUSY_INTERRUPT_INTERVAL_MS,
    KERNEL_BUSY_REUSE_WAIT_MS, KERNEL_SHUTDOWN_TIMEOUT_MS, KERNEL_STDERR_LOG_BUDGET_MARKER,
    MAX_ATTACHMENT_DATA_CHARS, MAX_BACKGROUND_OUTPUT_CHARS, MAX_KERNEL_STDERR_CHARS,
    MAX_KERNEL_STDERR_LOG_BYTES, RESTORE_EXECUTION_TIMEOUT_MS, SNAPSHOT_EXECUTION_TIMEOUT_MS,
};
use crate::kernel::state_snapshot::{
    RestoreResult, SnapshotResult, SnapshotSkip, DEFAULT_SNAPSHOT_MAX_BYTES,
    DEFAULT_SNAPSHOT_MAX_VARIABLE_BYTES,
};

const READY_TIMEOUT_MS: u64 = 30_000;
const REPAIR_STEP_TIMEOUT_MS: u64 = 30_000;
/// Largest legit frame is an attachment display event, base64 capped at
/// `MAX_ATTACHMENT_DATA_CHARS`; a line that cannot complete within this ceiling
/// is corruption the protocol repair owns, not output worth buffering until OOM.
const MAX_PROTOCOL_LINE_BYTES: usize = 16 * 1024 * 1024;
/// Runtime-minted host-request ids never repeat; the bound only guards a
/// misbehaving runtime from growing the dedup set forever.
const MAX_HANDLED_HOST_REQUEST_IDS: usize = 1024;

use crate::kernel::bootstrap::KernelBootstrapProgressHandler;

#[derive(Default)]
pub struct KernelStartOptions {
    pub signal: Option<AbortSignal>,
    pub on_bootstrap_progress: Option<KernelBootstrapProgressHandler>,
}

/// Byte index where the last `n` chars of `s` begin (0 when `s` has <= `n`
/// chars). Walks at most `n` chars from the end — no `Vec<char>` allocation —
/// and always lands on a valid UTF-8 char boundary.
pub(crate) fn tail_start(s: &str, n: usize) -> usize {
    if n == 0 {
        return s.len();
    }
    s.char_indices().rev().nth(n - 1).map_or(0, |(i, _)| i)
}

/// Bounded kernel-stderr diagnostics tail: the last
/// `MAX_KERNEL_STDERR_CHARS` chars, kept as a chunked ring
/// (`VecDeque<String>`) instead of one `String` trimmed by drain plus a
/// reverse `tail_start` scan on every append (R16/R17). Char counts are
/// accounted once per chunk on insert and once on eviction, so appends
/// and trims stay amortized O(chunk) and the tail retains a fixed cap no
/// matter how much the child writes.
#[derive(Default)]
struct KernelStderrTail {
    chunks: VecDeque<String>,
    chars: usize,
}

impl KernelStderrTail {
    fn push_str(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        // One insert larger than the whole tail keeps only its last
        // `MAX_KERNEL_STDERR_CHARS` chars.
        let text = if text.chars().count() > MAX_KERNEL_STDERR_CHARS {
            &text[tail_start(text, MAX_KERNEL_STDERR_CHARS)..]
        } else {
            text
        };
        self.chars += text.chars().count();
        self.chunks.push_back(text.to_string());
        while self.chars > MAX_KERNEL_STDERR_CHARS {
            let excess = self.chars - MAX_KERNEL_STDERR_CHARS;
            let front_chars = self.chunks.front().map_or(0, |c| c.chars().count());
            if front_chars <= excess {
                self.chunks.pop_front();
                self.chars -= front_chars;
            } else if let Some(front) = self.chunks.front_mut() {
                let start = front
                    .char_indices()
                    .nth(excess)
                    .map_or(front.len(), |(i, _)| i);
                front.drain(..start);
                self.chars -= excess;
            } else {
                break;
            }
        }
    }

    /// The last `limit` chars of the tail.
    fn tail(&self, limit: usize) -> String {
        if limit == 0 {
            return String::new();
        }
        if limit >= self.chars {
            return self.contents();
        }
        let mut remaining = limit;
        let mut parts: Vec<&str> = Vec::new();
        for chunk in self.chunks.iter().rev() {
            if remaining == 0 {
                break;
            }
            let chunk_chars = chunk.chars().count();
            if chunk_chars <= remaining {
                parts.push(chunk);
                remaining -= chunk_chars;
            } else {
                parts.push(&chunk[tail_start(chunk, remaining)..]);
                remaining = 0;
            }
        }
        parts.reverse();
        parts.concat()
    }

    /// The whole retained tail.
    fn contents(&self) -> String {
        self.chunks.iter().map(String::as_str).collect()
    }
}

/// Sanitization run when a mutex is recovered from poisoning, before the
/// poison flag is cleared and the guard handed out. Recovering the data is
/// not the same as recovering the invariants a panicked holder may have
/// left half-established, so each payload decides what "safe to continue"
/// means; plain-data payloads need none.
trait PoisonRecover {
    fn recover_poison(&mut self);
}

impl<T> PoisonRecover for Option<T> {
    fn recover_poison(&mut self) {}
}

impl PoisonRecover for ExecBuffers {
    fn recover_poison(&mut self) {}
}

impl PoisonRecover for StderrLog {
    fn recover_poison(&mut self) {}
}

impl PoisonRecover for Guarded {
    fn recover_poison(&mut self) {
        // A panic mid-mutation may have left this half-updated: an active
        // execution installed but never settled, a repair registered with
        // no live task, waiters stranded on senders that will never fire.
        // Do not trust the invariants -- park the kernel in terminal
        // `Shutdown` and drop every in-flight handle and waiter, so their
        // receivers resolve as shut down instead of waiting on a
        // half-mutated world. Only a fresh manager can serve again.
        self.state = KernelState::Shutdown;
        self.graceful_shutdown_generation = None;
        self.teardown_in_flight = 0;
        self.flushing_snapshot_for_dispose = false;
        self.startup_protocol_error = None;
        self.ready_tx = None;
        self.active_execution = None;
        self.pending_done_waiters.clear();
        self.side_waiters.clear();
        self.background_bash_handles.clear();
        // Dropping the set aborts host-request handlers still running.
        self.host_inflight = tokio::task::JoinSet::new();
        if let Some(handle) = self.protocol_repair.take() {
            handle.owner.superseded.store(true, Ordering::SeqCst);
            if let Some(task) = lock(&handle.task).take() {
                task.abort();
            }
            handle
                .slot
                .finish(Some(anyhow!("protocol repair superseded")));
        }
    }
}

/// Lock a mutex, surviving poisoning: a panicked holder must not cascade
/// into an unusable kernel, but the recovered payload is first sanitized
/// (`PoisonRecover`) and the poison flag cleared -- `into_inner` alone
/// leaves the mutex poisoned for every later lock.
fn lock<T: PoisonRecover>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    loop {
        match m.lock() {
            Ok(guard) => return guard,
            Err(poison) => {
                let mut guard = poison.into_inner();
                guard.recover_poison();
                m.clear_poison();
                drop(guard);
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum KernelState {
    Idle,
    Starting,
    Running,
    Shutdown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ExitInfo {
    code: Option<i32>,
    signal: Option<i32>,
}

/// Fields of a settled execution shared with the stdout reader task.
#[derive(Default)]
// The mirrored TS API shape is deliberate (the booleans are the
// product's own surface, not a refactor target).
#[allow(clippy::struct_excessive_bools)]
struct ExecBuffers {
    stdout: String,
    stderr: String,
    stdout_chars: usize,
    stderr_chars: usize,
    stdout_truncated: bool,
    stderr_truncated: bool,
    result: Option<String>,
    diffs: Vec<KernelDiffDisplay>,
    attachments: Vec<KernelAttachment>,
    background_output: String,
    background_output_chars: usize,
    background_output_truncated: bool,
    error: Option<KernelError>,
    status: ExecuteStatus,
    done_fields: Option<Value>,
    settled: bool,
}

pub(crate) struct ActiveExecution {
    request_id: String,
    /// Shared with `last_cell_code` so the capped source is built once per
    /// execution instead of being capped and copied twice.
    code: Arc<str>,
    started: Instant,
    max_chars: usize,
    opts: ExecuteOptions,
    /// The request runs user-namespace code (an execute — the bootstrap
    /// class included, internal or not): its settle can rebind or mutate
    /// names, which ends the capture-freshness memo's description.
    namespace_code: bool,
    /// The request replaces the namespace wholesale (a restore).
    restores_namespace: bool,
    buffers: Mutex<ExecBuffers>,
    result_tx: Mutex<Option<oneshot::Sender<anyhow::Result<InternalExecuteResult>>>>,
}

/// `ExecuteResult` plus the raw fields of the request's `done` event (state ops).
pub(crate) struct InternalExecuteResult {
    result: ExecuteResult,
    done_fields: Option<Value>,
    /// Whether the request actually reached the kernel and was settled
    /// there. Pre-start aborts and pre-write errors return without an
    /// execution, so they must not announce a `KernelChange::Cell`.
    reached_kernel: bool,
}

impl InternalExecuteResult {
    fn aborted(started: Instant) -> Self {
        Self {
            reached_kernel: false,
            result: ExecuteResult {
                stdout: String::new(),
                stderr: String::new(),
                result: None,
                diffs: None,
                attachments: None,
                background_output: None,
                status: ExecuteStatus::Aborted,
                error: None,
                duration_ms: started.elapsed().as_millis() as u64,
            },
            done_fields: None,
        }
    }
}

/// A memoized one-shot operation (start / shutdown / repair / rebootstrap /
/// flush) that concurrent callers join, with an optional abort-aware wait.
struct MemoSlot {
    done: AtomicBool,
    failed: Mutex<Option<String>>,
    notify: Notify,
}

impl MemoSlot {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            done: AtomicBool::new(false),
            failed: Mutex::new(None),
            notify: Notify::new(),
        })
    }

    fn outcome(&self) -> anyhow::Result<()> {
        match &*lock(&self.failed) {
            Some(err) => Err(anyhow!("{err}")),
            None => Ok(()),
        }
    }

    async fn wait(&self) -> anyhow::Result<()> {
        loop {
            if self.done.load(Ordering::SeqCst) {
                return self.outcome();
            }
            self.notify.notified().await;
        }
    }

    /// Wait for completion, returning an abort error as soon as `signal` fires.
    async fn wait_or_abort(
        &self,
        signal: Option<&AbortSignal>,
        message: &str,
    ) -> anyhow::Result<()> {
        match signal {
            None => self.wait().await,
            Some(signal) => {
                if signal.is_aborted() {
                    return Err(anyhow!("{message}"));
                }
                let wait = self.wait();
                tokio::select! {
                    r = wait => r,
                    () = signal.cancelled() => Err(anyhow!("{message}")),
                }
            }
        }
    }

    fn finish(&self, error: Option<anyhow::Error>) {
        if let Some(err) = error {
            *lock(&self.failed) = Some(format!("{err:#}"));
        }
        self.done.store(true, Ordering::SeqCst);
        self.notify.notify_waiters();
    }
}

struct RepairOwner {
    superseded: AtomicBool,
}

struct RepairHandle {
    owner: Arc<RepairOwner>,
    slot: Arc<MemoSlot>,
    /// Handle of the repair task, kept so supersession can abort it
    /// instead of detaching it (R20); `None` until the spawn is stored.
    task: Mutex<Option<tokio::task::JoinHandle<()>>>,
}

/// File-stat identity of a snapshot manifest (TS `manifestStatOf`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ManifestStat {
    mtime: std::time::SystemTime,
    size: u64,
    /// Device + inode + ctime: witnesses an mtime+size pair cannot give.
    /// A replacement file (rename-over) changes inode even with preserved
    /// mtime; an in-place rewrite preserving mtime+size still moves ctime
    /// (ctime cannot be reset from user space).
    dev: u64,
    ino: u64,
    ctime: i64,
    ctime_nsec: i64,
}

/// One-shot post-restore snapshot skip: the debounced auto-snapshot that
/// follows a successful bootstrap would rewrite identical content — or, after
/// a failed restore, clobber the healthy on-disk payload with a skills-only
/// namespace — so it is skipped while the namespace is unchanged.
struct RestoredNamespaceSkip {
    manifest_stat: Option<ManifestStat>,
    completed_executions: u64,
}

/// The last committed capture, replayed while the namespace provably cannot
/// have changed since it: the recurring freshness memo. Fresh means no USER
/// execution settled since the commit — a settled cell is the only product
/// path that rebinds or mutates namespace objects; internal state requests
/// (the namespace listing, the captures themselves, the repair bootstrap)
/// settle without touching the user namespace — and the committed manifest
/// is still the one on disk (nothing external replaced the payload). A fresh
/// capture would reproduce the committed payload byte-for-byte, so the
/// kernel request — a full-namespace re-dump serialized on the kernel's
/// single request queue — is skipped wholesale. The same witness class as
/// the shipped post-restore skip and boot hold, held across every capture:
/// the compact-time prune, the dispose flush, and the debounced fire. A
/// capture that found a task, loop callback or thread a cell started still
/// alive (`background`) never arms: that work mutates the namespace between
/// cells.
#[derive(Clone)]
struct CaptureFreshness {
    /// Settled USER-execution count at the commit; any later user settle
    /// defeats the memo (internal state requests never move it), and any
    /// settled request that runs namespace code or restores the namespace
    /// clears the memo outright (see `resolve_execution`).
    user_executions: u64,
    /// The invalidation epoch at the commit: any later bump (a
    /// namespace-code or restore settle, a kernel start) defeats the
    /// memo even if the count and the stat pair still match.
    epoch: u64,
    /// The payload stat right after the commit: the load-bearing witness —
    /// it fingerprints the file a later restore actually reads, so an
    /// external payload replacement defeats the skip.
    payload_stat: Option<ManifestStat>,
    /// The manifest stat right after the commit, re-checked at every consult.
    manifest_stat: Option<ManifestStat>,
    /// The committed capture's result, replayed to callers while fresh: a
    /// fresh capture reports the same lists (the namespace is unchanged),
    /// except the prune, whose names are already gone from the live
    /// namespace (a fresh prune finds nothing).
    result: SnapshotResult,
    /// Live names above the per-variable cap survived the commit: a pruning
    /// capture must still run to remove and disclose them (#227 semantics).
    live_over_cap: bool,
}

// The mirrored TS API shape is deliberate (the booleans are the
// product's own surface, not a refactor target).
#[allow(clippy::struct_excessive_bools)]
struct Guarded {
    state: KernelState,
    start_generation: u64,
    /// Generation whose graceful `shutdown()` owns the teardown, so the exit
    /// handler must not run it.
    graceful_shutdown_generation: Option<u64>,
    teardown_in_flight: u32,
    startup_protocol_error: Option<String>,
    /// A repair discarded its kernel: the next fresh start must re-run the runtime bootstrap.
    pending_rebootstrap: bool,
    /// Restore the saved namespace on that fresh start too (false when the
    /// snapshot itself is the declared culprit). A failed non-repair restore
    /// re-arms it: the namespace never got the saved state, so the on-disk
    /// payload must stay the fresher copy (dispose flush skips it).
    pending_restore: bool,
    /// Settled-execution counter: the post-restore skip arm and the debounced
    /// snapshot compare it to spot a real cell in between.
    completed_executions: u64,
    /// Settled USER executions only: internal state requests (the namespace
    /// listing, the captures, the repair bootstrap) settle like any request
    /// but never change the user namespace, so the capture-freshness memo
    /// compares this counter — a real cell is the only product path that
    /// rebinds or mutates namespace objects between captures.
    user_executions: u64,
    /// A restore attempt failed outright or revived only part of the saved
    /// namespace: the on-disk payload stays the fresher copy, so the dispose
    /// flush must not overwrite it. Unlike `pending_restore`, the reprovision
    /// retry does not clear it — only a fully-successful restore does.
    restore_incomplete: bool,
    /// The restore settle's execution count: the debounced auto-snapshot the
    /// bootstrap schedules stays suppressed until a third execution (any user
    /// cell) settles, so a zero/near-zero debounce cannot fire before the
    /// post-restore skip arm is installed (production order: bootstrap, then
    /// the arm).
    restore_boot_hold: Option<u64>,
    /// Tri-state manifest stat of the last non-repair restore ATTEMPT:
    /// `None` = no attempt yet, `Some(None)` = manifest was missing at it.
    #[allow(clippy::option_option)] // the tri-state IS the semantics
    restored_manifest_stat: Option<Option<ManifestStat>>,
    /// Armed one-shot post-restore snapshot skip (see `RestoredNamespaceSkip`).
    restored_namespace_skip: Option<RestoredNamespaceSkip>,
    /// The last committed capture while the namespace provably cannot have
    /// changed: the recurring freshness memo every capture entry consults
    /// (see `CaptureFreshness`).
    capture_freshness: Option<CaptureFreshness>,
    /// Bumped by every memo invalidation (a namespace-code or restore
    /// settle, a kernel start): the consult and the arm compare it, so an
    /// invalidation that lands while a capture's own request is in flight
    /// can never be re-described by that capture's post-await arm.
    freshness_epoch: u64,
    /// Bumped by every capture COMMIT: the arm compares it so only the
    /// LATEST capture's record arms — a straggling earlier capture's
    /// delayed stat probe could otherwise pair its stale result lists with
    /// the newer capture's files.
    capture_sequence: u64,
    /// Unattributed stream text that arrived between cells; surfaced on the next execution.
    pending_background_output: String,
    pending_background_output_chars: usize,
    pending_background_output_truncated: bool,
    flushing_snapshot_for_dispose: bool,
    protocol_repair: Option<Arc<RepairHandle>>,
    kernel_stderr: KernelStderrTail,
    background_bash_handles: HashMap<String, i32>,
    handled_host_request_ids: (HashSet<String>, VecDeque<String>),
    /// Resolvers for done events outside the active execution (the shutdown reply).
    pending_done_waiters: HashMap<String, oneshot::Sender<()>>,
    /// Resolvers for the out-of-band requests (bash activity, variables).
    side_waiters: HashMap<String, oneshot::Sender<Value>>,
    /// In-flight host-request tasks. A `JoinSet` (R21): completed tasks are
    /// reaped on every new spawn (`try_join_next`) instead of accumulating
    /// finished `JoinHandle`s in a Vec until teardown.
    host_inflight: tokio::task::JoinSet<()>,
    active_execution: Option<Arc<ActiveExecution>>,
    /// Source of the most recently started cell, retained after it finishes so
    /// rlm.run spawns from detached asyncio tasks (cell already idle) can
    /// still attribute their spawning program. Shares the capped allocation
    /// with the in-flight execution's `code`.
    last_cell_code: Option<Arc<str>>,
    ready_tx: Option<oneshot::Sender<anyhow::Result<i64>>>,
}

struct ChildHandle {
    pid: i32,
    /// Platform start-id captured at spawn: witness that a pid still
    /// names THIS child. `None` when the platform could not read one
    /// at spawn (bare-pid fallback).
    start_id: Option<String>,
    stdin: Arc<tokio::sync::Mutex<Option<tokio::process::ChildStdin>>>,
    exit_rx: tokio::sync::watch::Receiver<Option<ExitInfo>>,
}

/// True when `pid` may still be signaled as the child this handle
/// describes: with a recorded start-id, only when the live process's
/// start-id still matches (a reused pid must never be killed as the
/// kernel); without one, the bare-pid fallback.
fn pid_identity_current(pid: i32, start_id: Option<&str>) -> bool {
    if pid <= 0 {
        return false;
    }
    match start_id {
        None => true,
        Some(recorded) => orphan_journal::get_process_start_id(pid).as_deref() == Some(recorded),
    }
}

/// The RLM kernel manager: owns one `python -m rlm.repl` subprocess and the
/// JSON-lines protocol v3 conversation with it.
#[derive(Clone)]
pub struct ReplKernelManager {
    pub(crate) inner: Arc<Inner>,
}

impl std::fmt::Debug for ReplKernelManager {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ReplKernelManager")
            .field("running", &self.is_running())
            .field("defunct", &self.is_defunct())
            .field("owner_session_id", &self.owner_session_id())
            .finish()
    }
}

pub(crate) struct Inner {
    options: KernelManagerOptions,
    freshness_stat_probe: Arc<std::sync::atomic::AtomicBool>,
    resolved_python: Mutex<Option<std::path::PathBuf>>,
    guarded: Mutex<Guarded>,
    child: Mutex<Option<ChildHandle>>,
    /// Signalled (permit-storing) whenever a child is wired, so a dispose that
    /// races startup can await the child becoming visible instead of polling.
    child_visible: Notify,
    busy_notify: Arc<Notify>,
    /// Set once the single busy-cell watchdog task has been spawned; every
    /// later `arm_busy_cell_watchdog` call is a no-op (one task per manager).
    busy_watchdog_armed: AtomicBool,
    /// Handle of the busy-cell watchdog task, kept so Drop can abort it
    /// instead of detaching it (R20). The task holds only a Weak to this
    /// Inner, so Drop can actually run.
    busy_watchdog: Mutex<Option<tokio::task::JoinHandle<()>>>,
    /// Serializes `execute()` calls — the runtime runs one request at a time.
    execution_queue: tokio::sync::Mutex<()>,
    start_memo: Mutex<Option<Arc<MemoSlot>>>,
    shutdown_memo: Mutex<Option<Arc<MemoSlot>>>,
    rebootstrap_memo: Mutex<Option<Arc<MemoSlot>>>,
    flush_memo: Mutex<Option<Arc<MemoSlot>>>,
    snapshot_timer: Mutex<Option<tokio::task::JoinHandle<()>>>,
    stderr_closed: Notify,
    stderr_closed_flag: AtomicBool,
    /// File receiving pre-ready kernel stderr, with its remaining write budget.
    stderr_log: Mutex<Option<Arc<Mutex<StderrLog>>>>,
    /// Outstanding registrations of the process-wide orphan journal. A
    /// manager can start several children over its life; each spawn owns one
    /// registration, and teardown (or Drop) releases every outstanding one.
    journal_users: std::sync::atomic::AtomicUsize,
    /// The host's live view of the kernel (`set_change_listener`).
    change_listener: Mutex<Option<KernelChangeListener>>,
}

struct StderrLog {
    file: std::fs::File,
    budget: u64,
    /// A write/flush failure was already reported to the diagnostics tail:
    /// later failures stay silent so a dead log cannot spam it per chunk.
    write_failed: bool,
}

impl Inner {
    /// Tell the host's live view what changed. A panicking listener lands
    /// in the diagnostics tail, never on the kernel's event path.
    pub(crate) fn notify_change(&self, change: KernelChange) {
        let Some(listener) = lock(&self.change_listener).clone() else {
            return;
        };
        if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| listener(change))).is_err() {
            self.append_diagnostic("kernel change listener failed");
        }
    }

    /// Fire the embedding's background-work settlement notice (TS
    /// `ReplKernelManager`'s `onBackgroundWorkSettled`): the settlement is
    /// already recorded on the activity map, so a host-callback panic
    /// neither breaks the kernel event path nor aborts the teardown — it
    /// lands in the diagnostics tail.
    fn notify_background_work_settled(&self) {
        let Some(callback) = self.options.on_background_work_settled.clone() else {
            return;
        };
        if let Err(panic) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| callback())) {
            let reason = panic
                .downcast_ref::<&str>()
                .map(|message| (*message).to_string())
                .or_else(|| panic.downcast_ref::<String>().cloned())
                .unwrap_or_else(|| "unknown panic".to_string());
            self.append_diagnostic(&format!(
                "background work settled callback failed: {reason}"
            ));
        }
    }
}

impl Drop for Inner {
    fn drop(&mut self) {
        if let Some(handle) = lock(&self.busy_watchdog).take() {
            handle.abort();
        }
        // Synchronous best-effort cleanup, mirroring disposeSync().
        self.supersede_protocol_repair();
        lock(&self.guarded).state = KernelState::Shutdown;
        live_kernels::remove(self);
        self.cleanup_resources(Signal::Kill);
    }
}

// The manager's sections live in child modules; all sections operate on the
// same [`Inner`] state defined here, so private fields stay in this module.
mod api;
mod delegations;
mod events;
mod execution;
mod host_requests;
mod repair;
mod requests;
mod snapshot;
mod startup;
mod teardown;

use requests::{append_truncated, describe_failure, Signal};

// ---------------------------------------------------------------------------
// Public API
// ---------------------------------------------------------------------------

impl ReplKernelManager {
    #[must_use]
    pub fn new(options: KernelManagerOptions) -> Self {
        let inner = Arc::new(Inner {
            options,
            freshness_stat_probe: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            resolved_python: Mutex::new(None),
            guarded: Mutex::new(Guarded {
                state: KernelState::Idle,
                start_generation: 0,
                graceful_shutdown_generation: None,
                teardown_in_flight: 0,
                startup_protocol_error: None,
                pending_rebootstrap: false,
                pending_restore: false,
                completed_executions: 0,
                user_executions: 0,
                restore_incomplete: false,
                restore_boot_hold: None,
                restored_manifest_stat: None,
                restored_namespace_skip: None,
                capture_freshness: None,
                freshness_epoch: 0,
                capture_sequence: 0,
                pending_background_output: String::new(),
                pending_background_output_chars: 0,
                pending_background_output_truncated: false,
                flushing_snapshot_for_dispose: false,
                protocol_repair: None,
                kernel_stderr: KernelStderrTail::default(),
                background_bash_handles: HashMap::new(),
                handled_host_request_ids: (HashSet::new(), VecDeque::new()),
                pending_done_waiters: HashMap::new(),
                side_waiters: HashMap::new(),
                host_inflight: tokio::task::JoinSet::new(),
                active_execution: None,
                last_cell_code: None,
                ready_tx: None,
            }),
            child: Mutex::new(None),
            child_visible: Notify::new(),
            busy_notify: Arc::new(Notify::new()),
            busy_watchdog_armed: AtomicBool::new(false),
            busy_watchdog: Mutex::new(None),
            execution_queue: tokio::sync::Mutex::new(()),
            start_memo: Mutex::new(None),
            shutdown_memo: Mutex::new(None),
            rebootstrap_memo: Mutex::new(None),
            flush_memo: Mutex::new(None),
            snapshot_timer: Mutex::new(None),
            stderr_closed: Notify::new(),
            stderr_closed_flag: AtomicBool::new(false),
            stderr_log: Mutex::new(None),
            journal_users: std::sync::atomic::AtomicUsize::new(0),
            change_listener: Mutex::new(None),
        });
        Self { inner }
    }

    /// Hear what changes in the kernel (`None` stops): its `bash()` handles
    /// and its cells.
    pub fn set_change_listener(&self, listener: Option<KernelChangeListener>) {
        *lock(&self.inner.change_listener) = listener;
    }

    #[must_use]
    pub fn owner_session_id(&self) -> Option<&str> {
        self.inner.options.session_id.as_deref()
    }

    #[must_use]
    pub fn has_background_work(&self) -> bool {
        !lock(&self.inner.guarded).background_bash_handles.is_empty()
    }

    /// Process id of the spawned kernel child, when present. Used by tests and
    /// orphan bookkeeping; not part of the TS surface.
    #[must_use]
    pub fn process_id(&self) -> Option<i32> {
        lock(&self.inner.child).as_ref().map(|c| c.pid)
    }

    /// Resolve once the spawned child is wired and visible via [`process_id`].
    /// Event-driven (a permit-storing `Notify` signalled in `wire_child`), so a
    /// dispose racing startup waits without polling; a stale permit only costs
    /// one extra re-check of `process_id`.
    pub(crate) async fn wait_for_child(&self) {
        loop {
            if self.process_id().is_some() {
                return;
            }
            self.inner.child_visible.notified().await;
        }
    }

    #[must_use]
    pub fn is_running(&self) -> bool {
        lock(&self.inner.guarded).state == KernelState::Running
    }

    /// Terminal: the kernel died or was torn down; only a fresh manager can serve again.
    #[must_use]
    pub fn is_defunct(&self) -> bool {
        lock(&self.inner.guarded).state == KernelState::Shutdown
    }

    /// Diagnostics tail (kernel stderr, at most the last 8 KiB).
    #[must_use]
    pub(crate) fn kernel_stderr(&self) -> String {
        lock(&self.inner.guarded).kernel_stderr.contents()
    }
}

#[cfg(test)]
mod tests {
    use super::pid_identity_current;
    #[test]
    fn recorded_identity_must_match_the_live_process() {
        let own_pid = std::process::id() as i32;
        let own_id = crate::kernel::orphan_journal::get_process_start_id(own_pid)
            .expect("own pid start-id must be readable");
        assert!(pid_identity_current(own_pid, Some(&own_id)));
        assert!(!pid_identity_current(own_pid, Some("proc:0")));
    }
    #[test]
    fn unrecorded_identity_falls_back_to_bare_pid() {
        assert!(pid_identity_current(std::process::id() as i32, None));
        assert!(!pid_identity_current(0, None));
        assert!(!pid_identity_current(-1, None));
    }
}
