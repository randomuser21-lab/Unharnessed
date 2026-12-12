"""Minimal CPython REPL runtime speaking newline-delimited JSON over stdio.

Entry point: ``python -m rlm.repl``. The protocol is documented in repl.md
next to this file. Cells execute with top-level await in one persistent
``__main__`` namespace on a single asyncio event loop.
"""

from __future__ import annotations

import ast
import asyncio
import codecs
import contextvars
import inspect
import io
import json
import linecache
import os
import platform
import reprlib
import signal
import sys
import tempfile
import threading
import time
import traceback
import types
import uuid
import weakref
from collections import deque
from collections.abc import Awaitable, Callable
from typing import Any

from .bash import _kill_live_handles


PROTOCOL_VERSION = 3

DEFAULT_SNAPSHOT_MAX_BYTES = 256 * 1024 * 1024
DEFAULT_SNAPSHOT_MAX_VARIABLE_BYTES = 16 * 1024 * 1024

# Plain ASCII, never a pickle start: _restore_state sniffs it to tell v2 framed
# payloads from legacy (single dill-pickled dict) ones.
_SNAPSHOT_MAGIC = b"UNHARNESSED-KERNEL-SNAPSHOT-V1\n"

# Stream writes must fit one protocol frame: the host buffers whole lines
# before its per-execution truncation, and raw fd writes already arrive as
# 64 KiB pump chunks.
_STREAM_FRAME_TEXT_CAP = 64 * 1024
# The host truncates results at a smaller per-execution maxChars, so this only
# bounds a pathological repr or exception text in transit.
_RESULT_TEXT_CAP = 1_048_576
_RESULT_TRUNCATION_MARKER = f"\n[... result truncated at {_RESULT_TEXT_CAP} characters ...]"
# Oversized display and host_request payloads fail the cell instead of wedging host memory.
_PAYLOAD_CAP = 16 * 1024 * 1024
# Incoming NDJSON line cap, trailing newline included. The reader buffers one
# line before parsing it, so an unbounded line (or a peer that never sends one)
# could exhaust kernel memory; an oversized line is answered with a
# ProtocolError and discarded instead of killing the reader.
_MAX_REQUEST_LINE_BYTES = 16 * 1024 * 1024
# Synthetic cell sources registered in linecache. Recent tracebacks keep their
# source; sources for cells older than this may no longer be resolvable. The
# source is stored lazily and dropped when the cell finishes, so an error-free
# cell retains no copy of its code.
_CELL_LINECACHE_CAP = 256
_cell_filenames: deque[str] = deque()


# Read once at import: the flag is process-wide configuration, and a per-cell
# environ lookup on every execute is pure overhead.
_RESOURCE_STATS = os.environ.get("UH_RESOURCE_STATS") == "1"


def _resource_fields() -> dict[str, Any]:
    """Opt-in kernel counters for the execute `done` event; no cost when off."""
    if not _RESOURCE_STATS:
        return {}
    import resource

    own = resource.getrusage(resource.RUSAGE_SELF)
    children = resource.getrusage(resource.RUSAGE_CHILDREN)
    return {
        "resource": {
            "rss_peak_kib": own.ru_maxrss,
            "cpu_self_s": own.ru_utime + own.ru_stime,
            "cpu_children_s": children.ru_utime + children.ru_stime,
        }
    }


# Names the session bootstrap re-creates on every start; never snapshotted.
_ALWAYS_SKIP = {"rlm", "mcp", "bash", "bg", "asyncio", "In", "Out", "get_ipython", "exit", "quit", "open"}
# IPython-injected names that may appear in a snapshot payload; never restored.
_RESTORE_SKIP = {"In", "Out", "get_ipython"}
# The target of the last successful snapshot, remembered so an EOF shutdown
# (the host process died without a graceful dispose) can flush the final
# namespace before exit. `None` until this process has committed a snapshot:
# an EOF before that must not overwrite the on-disk payload with a namespace
# the host never considered durable.
_last_snapshot_target: dict[str, Any] | None = None

_protocol_fd: int = -1
# The process's original stderr, saved before _setup_fds routes fd 2 into the
# protocol pump: a dead protocol must still be able to report itself somewhere.
_real_stderr_fd: int = -1
_write_lock = threading.Lock()
_tagged_writers: list[_TaggedWriter] = []
# Per-thread reentrancy guard: a flush running on one thread must not make
# another thread skip shipping its own buffered output, which would put that
# output after a later frame (stdout/done inversion).
_tagged_flush_state = threading.local()
_loop: asyncio.AbstractEventLoop | None = None
_serve_task: asyncio.Task[Any] | None = None
# The cells' namespace, for the host's out-of-band variable requests.
_user_ns: dict[str, Any] | None = None


class _CellExecution:
    def __init__(self) -> None:
        self.finished = asyncio.Event()
        self.owner: asyncio.Task[Any] | None = None


# Asyncio tasks copy cell context at creation, so detached tasks retain their
# output attribution and completion barrier. Threads start with a fresh context.
_current_cell: contextvars.ContextVar[str | None] = contextvars.ContextVar("_current_cell", default=None)
_current_cell_execution: contextvars.ContextVar[_CellExecution | None] = contextvars.ContextVar(
    "_current_cell_execution", default=None
)
_active: dict[str, Any] = {"task": None, "rid": None, "interrupted": False}
# Cell-spawned asyncio tasks, registered by a task factory on the serve loop.
# Weak refs + a bounded id->cell map: finished tasks disappear without keeping
# their coroutine frames (and the namespace they close over) alive.
_user_tasks: "weakref.WeakSet[asyncio.Task[Any]]" = weakref.WeakSet()
_task_cells: dict[int, str] = {}
_task_registry_lock = threading.Lock()
_cell_counter = 0
_pending_host: dict[str, "asyncio.Future[dict[str, Any]]"] = {}
# Set on the loop thread once stdin hits EOF or a shutdown request arrives; no
# host reply can arrive after that, so waiting (and future) host_request calls fail.
_host_closed = False

# Interrupt bookkeeping shared between the reader thread and the loop thread.
_interrupt_lock = threading.Lock()
_inflight: set[str] = set()
_pending_interrupts: dict[str, Any] = {"ids": set(), "any": False}
_sigint_target: str | None = None
_finishing_rid: str | None = None
_handoff_interrupted = False

# Opt-in CPU budget per cell. ITIMER_VIRTUAL counts process CPU (all threads),
# excludes wall time spent sleeping/waiting, and resets on every cell, so it
# bounds a runaway cell without killing the persistent kernel. 0 disables it.
try:
    _CPU_BUDGET_S = max(0.0, float(os.environ.get("UH_CELL_CPU_BUDGET_S", "0")))
except ValueError:
    _CPU_BUDGET_S = 0.0


_protocol_dead = False


def _protocol_write_failed(exc: OSError) -> None:
    """A dead protocol pipe ends the serving loop: no frame can reach the host.

    The diagnostic is one-shot (a dead pipe fails on every write) and the
    loop, not the writer, owns the exit: `_write_frame` runs on whatever
    thread produced the frame, and `_exit` there would kill the process
    under a live cell.
    """
    global _protocol_dead
    if _protocol_dead:
        return
    _protocol_dead = True
    # Never sys.stderr here: it is a _TaggedWriter that would route the
    # diagnostic through _send, i.e. into the same dead protocol. Write to the
    # process's original stderr so a post-mortem can still read it.
    line = f"rlm.repl: protocol write failed: {exc}\n"
    try:
        if _real_stderr_fd >= 0:
            os.write(_real_stderr_fd, line.encode("utf-8", "replace"))
        elif sys.__stderr__ is not None:
            sys.__stderr__.write(line)
            sys.__stderr__.flush()
    except BaseException:  # noqa: BLE001 - a diagnostic must never mask the failure
        pass


_PROTOCOL_SIGNALS = (signal.SIGINT, signal.SIGVTALRM)


def _park_protocol_handlers() -> tuple[dict[int, Any], list[int]]:
    """Swap the protocol interrupt handlers for a recorder during one frame.

    A Python signal handler runs between bytecodes, including between two
    writes of the same frame, so letting it raise KeyboardInterrupt there
    truncates the frame and desynchronizes the host's line reader. Only the
    main thread may install handlers, and only our own are parked: a cell may
    have rebound SIGINT to a handler of its own whose semantics (it need not
    raise) must be left untouched. Returns the saved handlers and the signals
    received while parked, to be re-delivered once the frame is complete.
    """
    if threading.current_thread() is not threading.main_thread():
        return {}, []
    saved: dict[int, Any] = {}
    recorded: list[int] = []

    def record(received: int, _frame: types.FrameType | None) -> None:
        # Standard signals do not queue: several SIGINTs during one blocked
        # write are one interrupt, exactly as the kernel would coalesce them.
        if received not in recorded:
            recorded.append(received)

    for signum in _PROTOCOL_SIGNALS:
        handler = signal.getsignal(signum)
        if handler is not _sigint_handler and handler is not _cpu_budget_handler:
            continue
        saved[signum] = handler
        signal.signal(signum, record)
    return saved, recorded


def _restore_protocol_handlers(saved: dict[int, Any], recorded: list[int]) -> None:
    """Restore the parked handlers, then re-deliver what they recorded."""
    for signum, handler in saved.items():
        signal.signal(signum, handler)
    for signum in recorded:
        signal.raise_signal(signum)


def _write_frame_parts(parts: tuple[bytes, ...]) -> None:
    """Write one protocol frame (one or more buffers) as an indivisible unit.

    Runs under the write lock. On the main thread the interrupt handlers are
    parked for the duration (see _park_protocol_handlers) and the recorded
    signals are re-delivered right after the frame, so an interrupt is
    delayed, never lost. A write blocked on backpressure is therefore not
    interruptible: frame integrity wins over prompt Ctrl-C delivery, and the
    host draining the pipe ends the write.

    A KeyboardInterrupt from another source (a monkeypatched write, a C
    extension) is still re-raised, but the count of the interrupted call is
    lost: the frame is never rewritten from 0, which would duplicate the
    prefix that call may already have written. A known prefix is completed
    from the last count; an interrupt on the first write leaves the frame
    possibly torn, so the protocol is marked dead instead of emitting more.
    """
    if _protocol_dead:
        return
    total = sum(len(part) for part in parts)
    with _write_lock:
        if _protocol_dead:
            return
        saved, recorded = _park_protocol_handlers()
        interrupt: BaseException | None = None
        try:
            unknown = False
            try:
                if len(parts) == 1:
                    written = os.write(_protocol_fd, parts[0])
                else:
                    written = os.writev(_protocol_fd, parts)
            except KeyboardInterrupt as exc:
                interrupt, unknown = exc, True
            except OSError as exc:
                _protocol_write_failed(exc)
                return
            if unknown:
                # The call may have written a prefix whose count never reached
                # us: no safe offset exists, and a torn frame would desync every
                # later frame, so stop emitting.
                _protocol_write_failed(OSError("frame torn by KeyboardInterrupt"))
            elif written < total:
                view = memoryview(b"".join(parts))[written:]
                stalled = -1
                while view:
                    try:
                        view = view[os.write(_protocol_fd, view) :]
                    except KeyboardInterrupt as exc:
                        interrupt = interrupt or exc
                        if len(view) == stalled:
                            # No progress since the previous interrupt: stop
                            # instead of retrying a write that keeps tearing.
                            _protocol_write_failed(OSError("frame torn by KeyboardInterrupt"))
                            break
                        stalled = len(view)
                    except OSError as exc:
                        _protocol_write_failed(exc)
                        # Not `return`: a pending KeyboardInterrupt must escape.
                        break
        finally:
            _restore_protocol_handlers(saved, recorded)
        if interrupt is not None:
            raise interrupt


def _write_frame(data: bytes) -> None:
    """Write one encoded frame; the locked write keeps frames atomic."""
    _write_frame_parts((data,))


def _write_framev(parts: tuple[bytes, ...]) -> None:
    """Write one frame from several buffers without concatenating them first.

    POSIX writev ships the frame in a single syscall under the same lock as
    _write_frame; a short write falls back to the contiguous retry path, which
    is rare and costs one copy, while the common large-payload path copies
    nothing.
    """
    _write_frame_parts(parts)


def _flush_tagged_writers() -> None:
    """Ship buffered stdout/stderr before any other protocol frame."""
    if getattr(_tagged_flush_state, "active", False):
        return
    _tagged_flush_state.active = True
    try:
        for writer in tuple(_tagged_writers):
            writer.flush()
    finally:
        _tagged_flush_state.active = False


def _send(event: dict[str, Any]) -> None:
    """Serialize and write one protocol frame."""
    _flush_tagged_writers()
    _write_frame((json.dumps(event, separators=(",", ":")) + "\n").encode())


def _send_with_payload(event: str, event_id: str | None, payload: bytes) -> None:
    """Write one frame whose `data` was already serialized, capped and encoded."""
    _flush_tagged_writers()
    head = json.dumps({"event": event, "id": event_id}, separators=(",", ":"))
    # The head ends in `}`; appending data last preserves the frame's key order.
    # Four buffers go out in one writev, so a near-cap payload is never copied
    # into a second frame-sized string/bytes object.
    _write_framev((head[:-1].encode(), b',"data":', payload, b"}\n"))


def _serialize_payload(event: str, data: dict[str, Any]) -> bytes:
    """Fail the calling cell when a `data` payload would not fit one protocol frame.

    Strict-dumps validation: default allow_nan=True would let NaN/Infinity
    serialize as non-JSON text and tear the host's protocol framing (a
    non-serializable value raises TypeError here before any bytes are
    written, so NaN is the only corruption vector). The character length
    enforces the frame cap; the encoded bytes are shipped verbatim by
    _send_with_payload instead of being serialized a second time.
    """
    payload = json.dumps(data, allow_nan=False)
    if len(payload) > _PAYLOAD_CAP:
        raise ValueError(f"{event} payload exceeds the {_PAYLOAD_CAP}-character frame cap")
    return payload.encode("utf-8")


def emit(data: dict[str, Any]) -> None:
    """Ship one display event carrying a dict of MIME type -> JSON payload.

    Thread-safe; the event is tagged with the cell running at call time.
    """
    if not isinstance(data, dict) or not data or not all(isinstance(k, str) for k in data):
        raise TypeError("emit() requires a non-empty dict keyed by MIME type strings")
    payload = _serialize_payload("display", data)
    _send_with_payload("display", _current_cell.get(), payload)


def is_active() -> bool:
    """True when this process serves the repl protocol (not merely imported)."""
    return _protocol_fd >= 0


def current_cell_completion_context() -> tuple[asyncio.Event, asyncio.Task[Any] | None] | None:
    """Return the calling cell's completion barrier and owning execution task."""
    execution = _current_cell_execution.get()
    if execution is None:
        return None
    return execution.finished, execution.owner


def active_cell_task() -> asyncio.Task[Any] | None:
    """The cell body task executing right now, or None between cells (global
    state, not the cell contextvar — detached tasks keep stale context copies)."""
    with _interrupt_lock:
        task = _active["task"]
    return task if isinstance(task, asyncio.Task) and not task.done() else None


def _forget_user_task(task: asyncio.Task[Any]) -> None:
    with _task_registry_lock:
        _user_tasks.discard(task)
        _task_cells.pop(id(task), None)


def background(action: str, target: str | None = None) -> Any:
    """Inspect or stop work a cell left running after its ``done``.

    ``list`` returns rows with ids usable by ``cancel``; ``cancel`` takes one
    such id; ``kill_all`` cancels every cell-spawned task and bash handle.
    Threads expose their state but cannot be killed cooperatively, so they are
    reported with ``cancellable: false`` and never claimed as stopped.
    """
    if action not in ("list", "cancel", "kill_all"):
        raise ValueError("background action must be list, cancel or kill_all")

    def task_rows() -> list[dict[str, Any]]:
        with _task_registry_lock:
            tasks = [t for t in _user_tasks if not t.done()]
            cells = dict(_task_cells)
        rows: list[dict[str, Any]] = []
        for task in tasks:
            if not _foreign_code(_task_code(task)):
                continue
            cell = cells.get(id(task))
            rows.append(
                {
                    "id": f"task:{id(task):016x}",
                    "kind": "task",
                    "state": "running",
                    "createdByCell": cell,
                    "detached": cell is not None and cell != _active["rid"],
                    "cancellable": True,
                }
            )
        return rows

    def thread_rows() -> list[dict[str, Any]]:
        rows: list[dict[str, Any]] = []
        for thread in threading.enumerate():
            if thread is threading.current_thread() or thread is threading.main_thread():
                continue
            code = getattr(thread, "_target", None) or type(thread).run
            if _foreign_code(getattr(code, "__code__", None)):
                rows.append(
                    {
                        "id": f"thread:{thread.ident:x}",
                        "kind": "thread",
                        "state": "running" if thread.is_alive() else "finished",
                        "detached": True,
                        "cancellable": False,
                    }
                )
        return rows

    def bash_rows(activities: list[dict[str, Any]]) -> list[dict[str, Any]]:
        return [
            {
                "id": f"bash:{row['id']}",
                "kind": "bash",
                "state": row.get("status"),
                "command": row.get("command"),
                "createdByCell": None,
                "detached": True,
                "cancellable": True,
            }
            for row in activities
        ]

    from .bash import activity_request

    # Built once: the list action renders it and kill_all iterates it.
    activities = activity_request("list", None, 50).get("activities", [])

    if action == "list":
        return task_rows() + thread_rows() + bash_rows(activities)

    if action == "kill_all":
        with _task_registry_lock:
            tasks = [t for t in _user_tasks if not t.done()]
        stopped: list[str] = []
        active = active_cell_task()
        for task in tasks:
            if task is active or not _foreign_code(_task_code(task)):
                continue
            if _loop is not None:
                _loop.call_soon_threadsafe(task.cancel)
            stopped.append(f"task:{id(task):016x}")
        for row in activities:
            if row.get("status") == "running" and activity_request("kill", row["id"]).get("killed"):
                stopped.append(f"bash:{row['id']}")
        return stopped

    if not isinstance(target, str):
        raise ValueError("background cancel requires a string id")
    if target.startswith("task:"):
        with _task_registry_lock:
            tasks = [t for t in _user_tasks if not t.done()]
        for task in tasks:
            if target != f"task:{id(task):016x}":
                continue
            if task is active_cell_task() or not _foreign_code(_task_code(task)):
                return False
            if _loop is not None:
                _loop.call_soon_threadsafe(task.cancel)
            return True
        return False
    if target.startswith("bash:"):
        return bool(activity_request("kill", target[5:]).get("killed"))
    return False  # threads are cooperative-only; never claim a kill we cannot do


async def host_request(data: dict[str, Any]) -> dict[str, Any]:
    """Send one typed request to the host and await its raw reply dict."""
    if _loop is None:
        raise RuntimeError("repl runtime is not serving")
    if _host_closed:
        raise RuntimeError("host connection closed; host_request cannot be answered")
    payload = _serialize_payload("host_request", data)
    rid = uuid.uuid4().hex
    future: asyncio.Future[dict[str, Any]] = _loop.create_future()
    _pending_host[rid] = future
    try:
        _send_with_payload("host_request", rid, payload)
        return await future
    finally:
        _pending_host.pop(rid, None)


def _fail_pending_host_requests() -> None:
    """Loop-thread half of teardown: no host reply can arrive anymore, so every
    awaiting cell must unblock or the queued shutdown would never be served."""
    global _host_closed
    _host_closed = True
    for future in _pending_host.values():
        if not future.done():
            future.set_exception(RuntimeError("host connection closed; host_request cannot be answered"))


def _resolve_host_reply(rid: str, data: dict[str, Any]) -> None:
    """Reader-thread half of the host bridge; late/unknown replies are dropped."""
    assert _loop is not None

    def deliver() -> None:
        future = _pending_host.get(rid)
        if future is not None and not future.done():
            future.set_result(data)

    _loop.call_soon_threadsafe(deliver)


class _Pump:
    """Reads one captured-output pipe and ships its bytes as stream events."""

    def __init__(self, read_fd: int, write_fd: int, stream: str) -> None:
        self._read_fd = read_fd
        # Private write end: a cell closing/reclaiming fd 1/2 cannot hijack drain tokens.
        self._token_fd = os.dup(write_fd)
        self._stream = stream
        self._decoder = codecs.getincrementaldecoder("utf-8")("replace")
        self._lock = threading.Lock()
        self._watch: tuple[bytes, threading.Event] | None = None
        # One reusable token and Event per pump: the token is unique per drain via
        # the counter (only one drain is ever in flight, under _lock), so no
        # uuid4/Event allocation per cell. A drain left over from a dead pump is
        # cleared by the next one before it is reused.
        self._seen = threading.Event()
        self._drain_seq = 0
        self._token = b"\xff<drain:"
        self._buf = b""
        self._thread = threading.Thread(target=self._run, daemon=True)
        self._thread.start()

    def drain(self) -> None:
        """Block until every byte written to the fd so far has been shipped."""
        with self._lock:
            self._drain_seq += 1
            token = self._token + str(self._drain_seq).encode() + b">\xff"
            seen = self._seen
            seen.clear()
            self._watch = (token, seen)
        try:
            os.write(self._token_fd, token)
            # Backstop only: a dead pump (read end closed under it) can never set seen.
            while not seen.wait(0.1):
                if not self._thread.is_alive():
                    return
        except OSError:
            return
        finally:
            with self._lock:
                self._watch = None

    def _run(self) -> None:
        while True:
            try:
                chunk = os.read(self._read_fd, 65536)
            except OSError:
                break
            if not chunk:
                break
            self._feed(chunk)

    def _feed(self, chunk: bytes) -> None:
        data = self._buf + chunk
        self._buf = b""
        with self._lock:
            watch = self._watch
        if watch is None:
            self._emit(data)
            return
        token, seen = watch
        while True:
            i = data.find(token)
            if i == -1:
                break
            self._emit(data[:i])
            self._finish_decode()
            seen.set()
            data = data[i + len(token) :]
        # Hold back a tail that could be the start of a token split across reads.
        hold = 0
        for k in range(min(len(data), len(token) - 1), 0, -1):
            if data.endswith(token[:k]):
                hold = k
                break
        if hold:
            self._buf = data[len(data) - hold :]
            data = data[: len(data) - hold]
        self._emit(data)

    def _emit(self, data: bytes) -> None:
        if not data:
            return
        text = self._decoder.decode(data)
        if text:
            # Raw fd bytes have no provable owner (os.write, C extensions,
            # subprocesses, threads from earlier cells): never credit a cell.
            _send({"event": self._stream, "id": None, "text": text})

    def _finish_decode(self) -> None:
        text = self._decoder.decode(b"", final=True)
        self._decoder = codecs.getincrementaldecoder("utf-8")("replace")
        if text:
            _send({"event": self._stream, "id": None, "text": text})


class _TaggedBuffer(io.RawIOBase):
    """Binary proxy for _TaggedWriter.buffer: bytes go to the raw fd channel.

    Byte ownership cannot be proven at this layer, so buffer writes ride the
    captured pipe and surface as id:null stream events (drained before done
    like any other raw fd write).
    """

    def __init__(self, fallback_fd: int) -> None:
        self._fallback_fd = fallback_fd

    def write(self, data: Any) -> int:
        # memoryview (unlike bytes()) rejects int, matching a real buffer's TypeError.
        view = memoryview(data).cast("B")
        total = len(view)
        # Pipe writes can be short for payloads above the pipe capacity.
        while view:
            view = view[os.write(self._fallback_fd, view) :]
        return total

    def flush(self) -> None:
        pass

    def fileno(self) -> int:
        return self._fallback_fd

    def writable(self) -> bool:
        return True


class _TaggedWriter(io.TextIOBase):
    """sys.stdout/sys.stderr replacement tagging writes with the writer's cell id.

    Python-level writes carry write-time provenance from the _current_cell
    contextvar (asyncio tasks inherit the spawning cell's id; user threads see
    None) and ship straight to the protocol, bypassing the fd pipe. fileno()
    and .buffer expose the captured pipe so subprocesses, C-level writers, and
    sys.stdout.buffer.write() keep working through the raw channel
    (null-attributed).
    """

    def __init__(self, stream: str, fallback_fd: int) -> None:
        self._stream = stream
        self._fallback_fd = fallback_fd
        # Keeps one write()'s frames contiguous under concurrent writers.
        self._frame_lock = threading.Lock()
        self._buffer = _TaggedBuffer(fallback_fd)
        # Writes made during one synchronous stretch of a cell are merged into
        # one frame per (cell, 64 KiB chunk). Scheduling the flush on the loop
        # keeps the grouping inside a turn: an `await` flushes before it yields,
        # and _drain_output flushes whatever remains before result/done.
        self._pending: list[tuple[str | None, str]] = []
        self._flush_scheduled = False

    def write(self, text: str) -> int:
        if not isinstance(text, str):
            raise TypeError(f"write() argument must be str, not {type(text).__name__}")
        if text:
            cell_id = _current_cell.get()
            if cell_id is None:
                # Unattributed (background) writes have no cell turn to merge
                # into: send them now so they precede any following event.
                with self._frame_lock:
                    self._send_chunks([(None, text)])
                return len(text)
            loop = None
            try:
                loop = asyncio.get_running_loop()
            except RuntimeError:
                pass
            if loop is None:
                # Threads have no loop turn to defer to: keep the old behaviour.
                with self._frame_lock:
                    self._send_chunks([(cell_id, text)])
                return len(text)
            with self._frame_lock:
                self._pending.append((cell_id, text))
                if not self._flush_scheduled:
                    self._flush_scheduled = True
                    try:
                        loop.call_soon(self.flush)
                    except BaseException:
                        # The flush never got scheduled: leave the pending text
                        # for the next write (or the drain) instead of wedging
                        # it behind a flag nothing would ever clear.
                        self._flush_scheduled = False
                        raise
        return len(text)

    def _send_chunks(self, chunks: list[tuple[str | None, str]]) -> None:
        groups: list[tuple[str | None, list[str]]] = []
        for cell_id, text in chunks:
            if groups and groups[-1][0] == cell_id:
                groups[-1][1].append(text)
            else:
                groups.append((cell_id, [text]))
        was_flushing = getattr(_tagged_flush_state, "active", False)
        _tagged_flush_state.active = True
        try:
            for cell_id, parts in groups:
                text = "".join(parts)
                for start in range(0, len(text), _STREAM_FRAME_TEXT_CAP):
                    _send(
                        {
                            "event": self._stream,
                            "id": cell_id,
                            "text": text[start : start + _STREAM_FRAME_TEXT_CAP],
                        }
                    )
        finally:
            _tagged_flush_state.active = was_flushing

    def flush(self) -> None:
        # Hold the frame lock through the send: releasing it after taking
        # _pending lets another thread interleave its own frame before this
        # text ships (stdout after done). Reentrancy is already handled by the
        # per-thread _tagged_flush_state guard, so _send cannot flush back in.
        with self._frame_lock:
            pending, self._pending = self._pending, []
            self._flush_scheduled = False
            if pending:
                self._send_chunks(pending)

    def fileno(self) -> int:
        return self._fallback_fd

    def writable(self) -> bool:
        return True

    @property
    def buffer(self) -> _TaggedBuffer:
        return self._buffer

    @property
    def encoding(self) -> str:
        return "utf-8"

    @property
    def errors(self) -> str:
        return "replace"


def _consume_task_exception(task: asyncio.Task[Any]) -> None:
    """Retrieve a killed task's exception so no never-retrieved noise is logged."""
    if not task.cancelled():
        task.exception()


def _task_code(task: asyncio.Task[Any]) -> Any:
    """The Python code object backing a task's coroutine/generator, if any."""
    coro = task.get_coro()
    return getattr(coro, "cr_code", None) or getattr(coro, "gi_code", None)


def _sigint_handler(signum: int, frame: types.FrameType | None) -> None:
    global _handoff_interrupted
    task = _active["task"]
    # No lock (the main thread may hold it): the rid equality revalidates the
    # target so a SIGINT delayed past its request's finish cannot hit a later cell.
    if task is None or task.done() or _active["rid"] != _sigint_target:
        if _sigint_target is not None and _sigint_target == _active["rid"]:
            # Handoff: the task is done but _run_guarded's finally has not run
            # yet. Record it; the finishing phase consumes it. A detached cell
            # task may hold the loop in its own step, so also break into that
            # step: raising into loop internals is forbidden, into user code is
            # the only way to let the finishing phase run at all.
            _handoff_interrupted = True
            running = asyncio.current_task(_loop) if _loop is not None else None
            if running is not None and running is not _serve_task and running is not task:
                if _foreign_code(_task_code(running)):
                    running.add_done_callback(_consume_task_exception)
                    raise KeyboardInterrupt
            return
        # Post-run repr/drain is synchronous main-thread work: raise into it.
        # The equality revalidation drops a SIGINT delayed past the done send.
        if _sigint_target is not None and _sigint_target == _finishing_rid:
            raise KeyboardInterrupt
        # No active cell task (already done, or none yet), but a task a cell
        # detached may be spinning on the only loop thread and starving the
        # finishing phase. Raise into that task: otherwise its done callback
        # never runs and the host's interrupt is silently lost.
        running = asyncio.current_task(_loop) if _loop is not None else None
        if running is not None and running is not _serve_task and running is not task:
            if _foreign_code(_task_code(running)):
                running.add_done_callback(_consume_task_exception)
                raise KeyboardInterrupt
        return
    _active["interrupted"] = True
    # Handler runs in the main (loop) thread: current_task is whose step the signal interrupted.
    running = asyncio.current_task(_loop) if _loop is not None else None
    if running is task:
        # The active request's own step (sync bytecode or an EINTR-woken syscall): raise into it.
        raise KeyboardInterrupt
    # Loop idle in select() or another task mid-step: cancel the active task (same thread, safe).
    task.cancel()
    if running is not None and running is not _serve_task:
        # A background task blocked in sync code occupies the only thread and would keep the
        # cancel from ever running: raise into it to unwind its step; it dies with the KI.
        running.add_done_callback(_consume_task_exception)
        raise KeyboardInterrupt


def _cpu_budget_handler(signum: int, frame: types.FrameType | None) -> None:
    """A per-cell CPU budget expired: feed it through the interrupt path.

    The timer has no client-supplied target, so bind it to the cell that is
    active at expiry. `_finish_locked` clears it when that cell finishes, which
    also prevents a late signal from hitting the next request.
    """
    global _sigint_target
    # Signal context: the interrupted thread may already hold _interrupt_lock
    # (_finish_request, _run_guarded, the request backstop, ...), so a blocking
    # acquire is a guaranteed deadlock. Take the lock only when it is free; the
    # fallback is a dict read plus two single reference/bool stores (atomic
    # under the GIL), and _sigint_handler revalidates the target against
    # _active/_finishing_rid before acting on it.
    locked = _interrupt_lock.acquire(blocking=False)
    try:
        rid = _active["rid"]
        if rid is None:
            return
        _sigint_target = rid
        _active["interrupted"] = True
    finally:
        if locked:
            _interrupt_lock.release()
    _sigint_handler(signum, frame)


def _request_interrupt(target: str | None) -> None:
    """Deliver an interrupt now, or park it for the request it targets.

    Runs on the reader thread. Without a target id the interrupt applies to
    the running request, else to the next queued one; with a target id it
    applies to that request only. A request finishing its post-run repr/drain
    is still interrupted (never parked: parking would hit the NEXT request).
    Interrupts for finished or unknown requests are dropped.
    """
    global _sigint_target
    with _interrupt_lock:
        rid = _active["rid"]
        if rid is not None and (target is None or target == rid):
            # Active, or in the done-task handoff before _run_guarded's finally:
            # either way the rid still owns the interrupt (parking here would
            # leak it onto the next request); the handler decides delivery.
            _sigint_target = rid
        elif _finishing_rid is not None and (target is None or target == _finishing_rid):
            _sigint_target = _finishing_rid
        elif target is not None:
            if target in _inflight:
                _pending_interrupts["ids"].add(target)
            return
        elif _inflight:
            _pending_interrupts["any"] = True
            # Fall through and send SIGINT even without an active cell: a
            # detached spinning task can hold the loop in the handoff after
            # the cell task is done, so only a signal into the loop thread can
            # unblock the finishing phase and let this interrupt be consumed.
        else:
            return
    # SIGINT must land on the main thread, where cells execute.
    signal.pthread_kill(threading.main_thread().ident, signal.SIGINT)
    if _loop is not None:
        # Wake the selector so a cancel scheduled by the handler runs promptly.
        _loop.call_soon_threadsafe(lambda: None)


def _consume_pending_interrupt(rid: str) -> bool:
    """Check-and-clear any interrupt parked for this request."""
    pending = _pending_interrupts["any"] or rid in _pending_interrupts["ids"]
    _pending_interrupts["any"] = False
    _pending_interrupts["ids"].discard(rid)
    return pending


def _consume_handoff_interrupt() -> bool:
    """Check-and-clear an interrupt that landed in the done-task handoff."""
    global _handoff_interrupted
    with _interrupt_lock:
        pending = _handoff_interrupted
        _handoff_interrupted = False
        return pending


def _finish_locked(rid: str) -> None:
    """Drop a finished request; a parked untargeted interrupt survives while others are inflight."""
    global _finishing_rid, _handoff_interrupted, _sigint_target
    if _finishing_rid == rid:
        # An unconsumed handoff interrupt dies with its request (state requests
        # have no cancellable post-run work); it must never hit the next request.
        _finishing_rid = None
        _handoff_interrupted = False
    if _sigint_target == rid:
        # The target dies with its request: a later request reusing this id must
        # not match a stale target when a delayed/external SIGINT arrives.
        _sigint_target = None
    _inflight.discard(rid)
    _pending_interrupts["ids"].discard(rid)
    if not _inflight:
        _pending_interrupts["any"] = False


def _finish_request(rid: str) -> None:
    with _interrupt_lock:
        _finish_locked(rid)


_RUNTIME_FILE = __file__


def _cell_stack(stack: traceback.StackSummary) -> traceback.StackSummary | None:
    """Frames from the first cell frame on, minus runtime-internal frames.

    Returns None when no cell frame exists (e.g. a compile-time SyntaxError).
    """
    start = next((i for i, f in enumerate(stack) if f.filename.startswith("<cell-")), None)
    if start is None:
        return None
    return traceback.StackSummary.from_list([f for f in stack[start:] if f.filename != _RUNTIME_FILE])


def _safe_str(exc: BaseException) -> str:
    try:
        return str(exc)
    except BaseException:  # noqa: BLE001 - a broken __str__ must not kill the runtime
        return "<exception str() failed>"


def _cap_text(text: str) -> str:
    if len(text) > _RESULT_TEXT_CAP:
        return text[:_RESULT_TEXT_CAP] + _RESULT_TRUNCATION_MARKER
    return text


def _bounded_repr(value: Any) -> str:
    """Bounded stand-in for a provably oversized builtin container/string repr."""
    limiter = reprlib.Repr()
    limiter.maxstring = 256
    limiter.maxother = 256
    limiter.maxlist = limiter.maxtuple = limiter.maxset = limiter.maxfrozenset = 8
    limiter.maxdict = 8
    return limiter.repr(value) + _RESULT_TRUNCATION_MARKER


def _result_repr(value: Any) -> str:
    """Render a trailing expression with one C-level ``repr``.

    The old guard walked builtin containers in Python to decide whether the
    repr would exceed the cap. That walk cost several times the repr itself on
    large containers, and the resulting boolean was not reproducible with a
    cheaper guard (it depends on each element's repr length). Oversized
    builtins now get the bounded stand-in; custom objects keep their own repr
    and are capped by `_cap_text` as before.
    """
    kind = type(value)
    if kind in (str, bytes, bytearray):
        return _bounded_repr(value) if len(value) > _RESULT_TEXT_CAP else repr(value)
    if kind not in (list, tuple, set, frozenset, dict):
        return repr(value)
    # A C-level repr of 150k-260k ints costs 13-18ms, and the old
    # `2 * len + 2` guard (2 chars/element) never fired for them even though
    # their real repr is ~7 chars/element. Estimate conservatively enough to
    # switch to the bounded form before paying for the full repr. Dicts count
    # one entry but print both a key and a value.
    per_entry = 16 if kind is dict else 8
    if (len(value) + 2) * per_entry > _RESULT_TEXT_CAP:
        return _bounded_repr(value)
    text = repr(value)
    return _bounded_repr(value) if len(text) > _RESULT_TEXT_CAP else text


def _cap_traceback_lines(lines: list[str]) -> list[str]:
    """Bound the aggregate, not just each entry: an exception chain can carry
    thousands of entries, and per-entry caps alone would still let one error
    event exceed the host's protocol line limit. Keep the newest entries — the
    outermost exception carries the actionable failure — and lead with a
    truncation marker."""
    total = sum(len(line) for line in lines)
    if total <= _RESULT_TEXT_CAP:
        return lines
    kept: list[str] = []
    remaining = _RESULT_TEXT_CAP
    for line in reversed(lines):
        if len(line) > remaining:
            if not kept:
                # Never drop the newest entry: it names the raised exception.
                kept.append(line)
            break
        kept.append(line)
        remaining -= len(line)
    kept.reverse()
    kept.insert(
        0,
        f"[... traceback truncated: kept the newest {len(kept)} of {len(lines)} entries "
        f"to fit {_RESULT_TEXT_CAP} characters ...]\n",
    )
    return kept


def _error_event(cell_id: str, exc: BaseException) -> dict[str, Any]:
    """Build the error event; never raises, whatever the exception does.

    Traceback formatting reads cell-controlled state (linecache, exception
    attributes, __str__): a formatter that raises or exhausts memory must
    degrade to the minimal report, not take the serve loop down with it.
    """
    try:
        # No cell frame (e.g. SyntaxError): exception-only keeps filename, source, and caret.
        te = traceback.TracebackException.from_exception(exc)
        stack = _cell_stack(te.stack)
        if stack is None:
            lines = traceback.format_exception_only(type(exc), exc)
        else:
            te.stack = stack
            lines = list(te.format())
        return {
            "event": "error",
            "id": cell_id,
            "ename": type(exc).__name__,
            "evalue": _cap_text(_safe_str(exc)),
            "traceback": _cap_traceback_lines([_cap_text(line) for line in lines]),
        }
    except BaseException:  # noqa: BLE001 - the error report must never become the error
        try:
            ename = type(exc).__name__
        except BaseException:  # noqa: BLE001 - a hostile metaclass must not escape either
            ename = "Exception"
        try:
            evalue = _cap_text(_safe_str(exc))
        except BaseException:  # noqa: BLE001 - an OOM while capping degrades to no text
            evalue = ""
        return {"event": "error", "id": cell_id, "ename": ename, "evalue": evalue, "traceback": []}


def _interrupt_event(cell_id: str, exc: BaseException) -> dict[str, Any]:
    """Report a cancelled await-suspended cell as a KeyboardInterrupt."""
    stack = _cell_stack(traceback.extract_tb(exc.__traceback__))
    lines = []
    if stack:
        lines = ["Traceback (most recent call last):\n"]
        lines.extend(stack.format())
    lines.append("KeyboardInterrupt\n")
    return {"event": "error", "id": cell_id, "ename": "KeyboardInterrupt", "evalue": "", "traceback": lines}


class _LazyCellLines:
    """Lazily split source for one synthetic cell, for `linecache` lookups.

    A linecache entry keeps a line sequence at index 2. Holding the raw source
    here instead of its split lines means a cell that never raises pays no
    `splitlines` cost and retains no code once the next cell starts. Traceback
    formatting is the reader: indexing the sequence materializes the lines
    once, then drops the raw source.
    """

    __slots__ = ("_code", "_lines")

    def __init__(self, code: str) -> None:
        self._code: str | None = code
        self._lines: list[str] | None = None

    def release(self) -> None:
        """Drop un-split source; lines already read by a traceback stay cached."""
        self._code = None

    def _materialize(self) -> list[str]:
        if self._lines is None:
            code = self._code
            self._lines = code.splitlines(keepends=True) if code is not None else []
            self._code = None
        return self._lines

    def __len__(self) -> int:
        return len(self._materialize())

    def __getitem__(self, index: int | slice) -> str | list[str]:
        return self._materialize()[index]

    def __iter__(self):
        return iter(self._materialize())


# Source of the cell currently executing; released as the next cell starts.
_active_cell_source: _LazyCellLines | None = None


def _compile_cell(code: str, filename: str) -> tuple[list[types.CodeType], bool]:
    """Compile a cell; a trailing expression compiles separately in eval mode."""
    global _active_cell_source
    if _active_cell_source is not None:
        _active_cell_source.release()
    source = _LazyCellLines(code)
    _active_cell_source = source
    linecache.cache[filename] = (len(code), None, source, filename)
    _cell_filenames.append(filename)
    while len(_cell_filenames) > _CELL_LINECACHE_CAP:
        linecache.cache.pop(_cell_filenames.popleft(), None)
    tree = ast.parse(code, filename)
    trailing: ast.Expression | None = None
    if tree.body and isinstance(tree.body[-1], ast.Expr):
        trailing = ast.Expression(tree.body.pop().value)
    flags = ast.PyCF_ALLOW_TOP_LEVEL_AWAIT
    codes: list[types.CodeType] = []
    if tree.body:
        codes.append(compile(tree, filename, "exec", flags=flags, dont_inherit=True))
    if trailing is not None:
        codes.append(compile(trailing, filename, "eval", flags=flags, dont_inherit=True))
    return codes, trailing is not None


async def _run_codes(codes: list[types.CodeType], ns: dict[str, Any]) -> Any:
    value: Any = None
    for code_obj in codes:
        value = eval(code_obj, ns)  # noqa: S307 - executing the model's cell is the runtime's job
        if code_obj.co_flags & inspect.CO_COROUTINE:
            value = await value
    return value


async def _run_guarded(task: asyncio.Task[Any], rid: str) -> tuple[str, Any, dict[str, Any] | None]:
    """Await a request task; returns (status, value, error event or None)."""
    with _interrupt_lock:
        _active["interrupted"] = False
        _active["rid"] = rid
        _active["task"] = task
        if _consume_pending_interrupt(rid):
            # Interrupt parked before activation: cancel before the first step.
            _active["interrupted"] = True
            task.cancel()
    try:
        value = await task
        return "ok", value, None
    except asyncio.CancelledError as exc:
        if _active["interrupted"]:
            return "error", None, _interrupt_event(rid, exc)
        return "error", None, _error_event(rid, exc)
    except BaseException as exc:  # noqa: BLE001 - every cell failure becomes an error event
        return "error", None, _error_event(rid, exc)
    finally:
        with _interrupt_lock:
            global _finishing_rid
            # The rid stays inflight and interrupt-targetable through the
            # post-run repr/drain; the handler closes the window via _finish_request.
            # Set before clearing _active: the lock-free handler must always see
            # the rid in one of the two slots, never a torn in-between state.
            _finishing_rid = rid
            _active["task"] = None
            _active["rid"] = None


async def _handle_execute(req: dict[str, Any], ns: dict[str, Any]) -> None:
    global _cell_counter
    cell_id = req["id"]
    _cell_counter += 1
    filename = f"<cell-{_cell_counter}>"
    execution = _CellExecution()
    cell_token = _current_cell.set(cell_id)
    execution_token = _current_cell_execution.set(execution)
    cpu_budget_armed = False
    try:
        if _CPU_BUDGET_S > 0:
            signal.setitimer(signal.ITIMER_VIRTUAL, _CPU_BUDGET_S)
            cpu_budget_armed = True
        codes, has_trailing = _compile_cell(req["code"], filename)
        assert _loop is not None
        task = _loop.create_task(_run_codes(codes, ns))
        execution.owner = task
        status, value, error = await _run_guarded(task, cell_id)
        result_text: str | None = None
        try:
            if _consume_handoff_interrupt() and status == "ok":
                # SIGINT landed between the task's completion and the finishing
                # phase: it targeted this request, so cancel its remaining work.
                status, error = "error", _error_event(cell_id, KeyboardInterrupt())
            if status == "ok" and has_trailing and value is not None:
                try:
                    ns["_"] = value
                    result_text = _result_repr(value)
                except BaseException as exc:  # noqa: BLE001 - a broken __repr__ is a cell error
                    status, error = "error", _error_event(cell_id, exc)
            if result_text is not None:
                result_text = _cap_text(result_text)
            _drain_output()
        finally:
            # Close the interrupt window before the protocol sends so a
            # handler-raised KeyboardInterrupt can never tear a frame mid-_send.
            _finish_request(cell_id)
        if result_text is not None:
            _send({"event": "result", "id": cell_id, "text": result_text})
        if error is not None:
            _send(error)
        _send({"event": "done", "id": cell_id, "status": status, **_resource_fields()})
    finally:
        if cpu_budget_armed:
            # Disarm before the next request can start; a signal already in
            # flight is bound to this cell's rid and is cleared by _finish_locked.
            signal.setitimer(signal.ITIMER_VIRTUAL, 0)
            with _interrupt_lock:
                if _sigint_target == cell_id:
                    _sigint_target = None
        execution.owner = None
        execution.finished.set()
        _current_cell_execution.reset(execution_token)
        _current_cell.reset(cell_token)


def _drain_output() -> None:
    # Per-stream, and ValueError too: a cell may close sys.stdout/sys.stderr, and
    # flushing a closed file raises ValueError, or rebind them to a flush-less
    # object (AttributeError); neither may kill the serve loop nor skip flushing
    # the other stream.
    for stream in (sys.stdout, sys.stderr):
        try:
            stream.flush()
        except (OSError, ValueError, AttributeError):
            pass
    _pump_out.drain()
    _pump_err.drain()


class _SnapshotSizeLimitExceeded(Exception):
    pass


class _CappedWriter:
    def __init__(self, sink: Any, limit: int) -> None:
        self._sink = sink
        self._limit = limit
        self.written = 0

    def write(self, chunk: Any) -> int:
        size = len(chunk)
        if self.written + size > self._limit:
            raise _SnapshotSizeLimitExceeded()
        self._sink.write(chunk)
        self.written += size
        return size


def _read_snapshot_records(fh: Any, max_bytes: int, max_variable_bytes: int) -> dict[str, bytes]:
    """Framing damage is a corrupt snapshot: a restore error, never a partial namespace.
    Length fields are bounds-checked before their reads, so a corrupt header cannot force a huge
    allocation; the writer's own per-record and aggregate caps bound every blob read, so a
    sparse multi-gigabyte file cannot OOM the process either."""
    fh.seek(0, os.SEEK_END)
    size = fh.tell()
    fh.seek(len(_SNAPSHOT_MAGIC))
    records: dict[str, bytes] = {}
    total = 0
    while fh.tell() < size:
        header = fh.read(4)
        if len(header) < 4:
            raise ValueError("truncated snapshot record")
        name_len = int.from_bytes(header, "little")
        if fh.tell() + name_len + 8 > size:
            raise ValueError("truncated snapshot record")
        # The name is bounded by the same aggregate cap as the blobs: a
        # corrupt or sparse snapshot declaring a multi-gigabyte name must
        # fail the cap BEFORE the read allocates it (the same OOM class
        # the blob caps close).
        if name_len > max_bytes:
            raise ValueError("snapshot record name exceeds the aggregate byte cap")
        name = fh.read(name_len)
        raw_len = fh.read(8)
        blob_len = int.from_bytes(raw_len, "little")
        if len(raw_len) < 8 or fh.tell() + blob_len > size:
            raise ValueError("truncated snapshot record")
        if blob_len > max_variable_bytes:
            raise ValueError("snapshot record exceeds the per-variable byte cap")
        total += blob_len
        if total > max_bytes:
            raise ValueError("snapshot payload exceeds the aggregate byte cap")
        blob = fh.read(blob_len)
        if len(blob) < blob_len:
            raise ValueError("truncated snapshot record")
        records[name.decode("utf-8")] = blob
    return records


# Attributes a fully-initialized ``dill`` package exposes. A ``dill`` left
# partially imported in ``sys.modules`` (a circular import that re-entered the
# snapshot path before ``dill/__init__.py`` finished) has none of these, so the
# first snapshot on a cold kernel would skip every variable with
# ``AttributeError: module 'dill' has no attribute '_dill'`` (dill's own
# ``logger.trace_setup`` reads ``dill._dill`` inside ``Pickler.dump``).
_DILL_REQUIRED_ATTRS = ("settings", "dump", "dumps", "load", "loads", "_dill")


def _fully_import_dill() -> Any:
    """Return a fully-initialized ``dill``, recovering from a partial import.

    ``import dill`` normally runs the whole package ``__init__`` (which binds
    ``_dill``, ``settings`` and the dump/load functions). If a circular import
    left a half-built ``dill`` in ``sys.modules``, the bare import returns that
    partial module and the snapshot/restore path fails on the first attribute
    access (``AttributeError: module 'dill' has no attribute '_dill'`` — dill's
    own ``logger.trace_setup`` reads ``dill._dill`` inside ``Pickler.dump``), so
    the first snapshot on a cold kernel skips every variable. Purge the partial
    ``dill`` modules and re-import cleanly: a partial ``dill`` is never a
    committed module (its ``__init__`` did not finish), so nothing holds a live
    reference worth keeping, and the snapshot path is never re-entered from
    within ``import dill`` itself.
    """
    import importlib

    dill = importlib.import_module("dill")
    if all(hasattr(dill, attr) for attr in _DILL_REQUIRED_ATTRS):
        return dill
    for name in [n for n in sys.modules if n == "dill" or n.startswith("dill.")]:
        del sys.modules[name]
    return importlib.import_module("dill")


def _snapshot_serializers() -> tuple[Any, Any | None]:
    """Snapshot codecs: dill is always available, cloudpickle is opportunistic.

    Blobs carry a one-byte codec tag so old snapshots (bare dill pickles) keep
    restoring. cloudpickle is dramatically faster on builtin containers; dill
    stays the fallback for objects cloudpickle cannot represent (notably locks).
    """
    dill = _fully_import_dill()

    try:
        import cloudpickle
    except Exception:  # noqa: BLE001 - an optional accelerator, not a hard dependency
        cloudpickle = None
    return dill, cloudpickle


def _cloudpickle_safe(value: Any) -> bool:
    """Only large builtin containers of atoms take the fast serializer.

    Everything else (functions, closures, locks, small values) stays on dill:
    the existing revival hooks and per-variable tests are built around it, and
    cloudpickle's 74x win only appears on dill's pathological per-element
    dispatch over big builtin containers.
    """
    kind = type(value)
    if kind not in (list, tuple, set, frozenset, dict) or len(value) < 4096:
        return False
    atoms = (int, float, str, bytes, bool, type(None))
    stack = list(value.items()) if kind is dict else list(value)
    while stack:
        item = stack.pop()
        if kind is dict:
            if type(item[0]) not in atoms or type(item[1]) not in atoms:
                return False
        elif type(item) not in atoms:
            return False
    return True


def _snapshot_state(
    ns: dict[str, Any],
    path: str,
    manifest_path: str,
    max_bytes: int,
    max_variable_bytes: int,
    prune_oversized: bool,
    committed: list[dict[str, Any]] | None = None,
) -> dict[str, Any]:
    import datetime

    try:
        dill, cloudpickle = _snapshot_serializers()
    except Exception as err:  # noqa: BLE001 - dill is provisioned by the host, not a hard dep
        return {"error": f"dill unavailable: {err}"}
    dill.settings["recurse"] = True

    saved: list[str] = []
    skipped: list[dict[str, str]] = []
    oversized: list[str] = []
    missing = object()

    os.makedirs(os.path.dirname(path) or ".", exist_ok=True)
    temps: list[str] = []

    def stage_temp(target: str, mode: str):
        # Unique same-directory temps: a fixed '.tmp' name could alias the other
        # final path (clobbering it) or collide with a concurrent snapshot.
        fd, name = tempfile.mkstemp(
            dir=os.path.dirname(target) or ".", prefix=os.path.basename(target) + ".", suffix=".tmp"
        )
        temps.append(name)
        try:
            return os.fdopen(fd, mode), name
        except BaseException:
            os.close(fd)  # fdopen never took ownership: the raw fd would leak
            raise

    def discard_temps() -> None:
        for stale in temps:
            try:
                os.remove(stale)
            except OSError:
                pass

    # Stage both temps before replacing anything: any failure up to the first
    # replace leaves the previous payload+manifest pair fully intact.
    stage = "write"
    parked: list[int] = []
    handler_installed = False
    previous = None
    try:
        try:
            if max_bytes < len(_SNAPSHOT_MAGIC):
                # Even the header alone busts the cap: keep the committed-payload <= cap invariant.
                return {"error": "write failed: snapshot exceeds aggregate snapshot size cap"}
            fh, tmp = stage_temp(path, "wb")
            with fh:
                # Single pass: each variable is dill-serialized exactly once, streamed
                # into the staged temp. The record header is charged against the aggregate
                # cap up front, so a completed record can never overflow it (no prefix re-dump).
                total = fh.write(_SNAPSHOT_MAGIC)
                for name in list(ns.keys()):
                    if name.startswith("_") or name in _ALWAYS_SKIP:
                        continue
                    value = ns.get(name, missing)
                    if value is missing:
                        # A background thread deleted the name after the key listing.
                        skipped.append({"name": name, "reason": "deleted during snapshot"})
                        continue
                    try:
                        encoded = name.encode("utf-8")
                    except UnicodeEncodeError as err:
                        # A lone-surrogate name (e.g. "\ud800") cannot ride the
                        # v2 record header; skip it like any other unserializable
                        # name instead of failing the whole snapshot.
                        skipped.append({"name": name, "reason": f"{type(err).__name__}: {_safe_str(err)[:200]}"})
                        continue
                    # Record header: 4-byte name length + 8-byte blob length, plus the name itself.
                    budget = max_bytes - total - 12 - len(encoded)
                    # Prune mode measures at the full per-variable cap: only that cap decides
                    # pruned-ness, and the write always re-measures — in-place mutation
                    # defeats any name-based size tracking from an earlier dump.
                    limit = max_variable_bytes if prune_oversized else min(max_variable_bytes, budget)
                    buffer = io.BytesIO()
                    try:
                        if cloudpickle is not None and _cloudpickle_safe(value):
                            try:
                                cloudpickle.dump(value, _CappedWriter(buffer, limit - 1))
                                blob = b"c" + buffer.getvalue()
                            except _SnapshotSizeLimitExceeded:
                                raise
                            except Exception:  # noqa: BLE001 - codec mismatch, fall back
                                buffer = io.BytesIO()
                                dill.dump(value, _CappedWriter(buffer, limit - 1))
                                blob = b"d" + buffer.getvalue()
                        else:
                            dill.dump(value, _CappedWriter(buffer, limit - 1))
                            blob = b"d" + buffer.getvalue()
                    except _SnapshotSizeLimitExceeded:
                        if not prune_oversized and budget < max_variable_bytes:
                            skipped.append({"name": name, "reason": "exceeds aggregate snapshot size cap"})
                        else:
                            skipped.append({"name": name, "reason": "exceeds per-variable snapshot size cap"})
                            oversized.append(name)
                        continue
                    except Exception as err:  # noqa: BLE001 - one unpicklable name must not abort the snapshot
                        skipped.append({"name": name, "reason": f"{type(err).__name__}: {_safe_str(err)[:200]}"})
                        continue
                    if total + 12 + len(encoded) + len(blob) > max_bytes:
                        # Only reachable in prune mode, where the measurement cap ignores the budget.
                        skipped.append({"name": name, "reason": "exceeds aggregate snapshot size cap"})
                        continue
                    fh.write(len(encoded).to_bytes(4, "little"))
                    fh.write(encoded)
                    fh.write(len(blob).to_bytes(8, "little"))
                    fh.write(blob)
                    total += 12 + len(encoded) + len(blob)
                    saved.append(name)
                saved.sort()
                pruned = sorted(name for name in oversized if name in ns) if prune_oversized else []
                manifest = {
                    "version": 1,
                    "savedNames": saved,
                    "skipped": skipped,
                    "pruned": pruned,
                    "bytes": total,
                    "pythonVersion": sys.version.split()[0],
                    "timestamp": datetime.datetime.now(datetime.timezone.utc).isoformat(),
                }
                stage = "manifest write"
                fh, manifest_tmp = stage_temp(manifest_path, "w")
                with fh:
                    json.dump(manifest, fh)
        except BaseException as err:  # noqa: BLE001 - Exception -> error dict, rest propagates
            if not isinstance(err, Exception):
                raise  # e.g. KeyboardInterrupt: clean up (outer finally), then propagate
            return {"error": f"{stage} failed: {err}"}

        # A SIGINT-raised KeyboardInterrupt anywhere from the first commit through the
        # last cleanup removal would desync payload/manifest/namespace or misreport a
        # committed snapshot: park SIGINT until the end; it is consumed, see below.
        previous = signal.signal(signal.SIGINT, lambda signum, frame: parked.append(signum))
        handler_installed = True
        # Commit payload+manifest as a pair: the old payload is hard-linked aside
        # before the new one is published, and put back when the manifest rename
        # fails, so the disk never holds a new payload with the old manifest. A
        # crash (SIGKILL) between the two renames can still leave a mismatch plus a
        # stray .bak; a failed rename is rolled back.
        payload_backup: str | None = None
        pair_committed = False
        payload_published = False
        commit_error: str | None = None
        commit_stage = "write"
        if os.path.exists(path):
            try:
                fd, candidate = tempfile.mkstemp(
                    dir=os.path.dirname(path) or ".", prefix=os.path.basename(path) + ".", suffix=".bak"
                )
                os.close(fd)
                os.remove(candidate)
                os.link(path, candidate)
                payload_backup = candidate
            except OSError:
                # No hard links on this filesystem: keep the old window rather than fail the snapshot.
                payload_backup = None
        try:
            os.replace(tmp, path)
            payload_published = True
            commit_stage = "manifest write"
            os.replace(manifest_tmp, manifest_path)
            pair_committed = True
        except OSError as err:
            # Fail before the prune deletions so a bad manifest path never destroys state.
            commit_error = f"{commit_stage} failed: {err}"
        finally:
            if payload_backup is not None:
                if pair_committed or not payload_published:
                    # Committed, or the payload rename failed leaving the old file in
                    # place: the backup is a redundant hard link, drop it.
                    try:
                        os.remove(payload_backup)
                    except OSError:
                        pass
                else:
                    try:
                        os.replace(payload_backup, path)
                    except OSError as err:
                        detail = f"payload rollback failed: {err}"
                        commit_error = f"{commit_error}; {detail}" if commit_error else detail
        if commit_error is not None:
            return {"error": commit_error}
        for name in pruned:
            ns.pop(name, None)
        result = {"saved": saved, "skipped": skipped, "pruned": pruned, "bytes": total}
        # Publish while still parked: a later KeyboardInterrupt into this task finds the committed result (see _handle_state).
        if committed is not None:
            committed.append(result)
    finally:
        # The one guaranteed cleanup point (unique owned names: after a successful
        # commit the renamed temps no longer exist, so this is a no-op). It runs with
        # SIGINT still parked; the nested finally makes the restore the guaranteed
        # last action even when cleanup itself fails.
        try:
            discard_temps()
        finally:
            if handler_installed:
                signal.signal(signal.SIGINT, previous)
                # The parked SIGINT is consumed, not re-raised: with the manifest committed and
                # the namespace pruned, the destructive snapshot has succeeded, and re-raising
                # would misreport it as failed and risk the host discarding the only copy of
                # the pruned variables. The interrupt targeted this now-complete request.
    return result


def _revive_with_live_globals(
    value: Any,
    ns: dict[str, Any],
    backfill: list[tuple[str, Any]] | None = None,
    memo: dict[int, Any] | None = None,
) -> Any:
    """Rebind restored __main__ callables onto the live namespace, collecting
    names their saved globals carry but ns lacks as backfill for the caller
    to apply at commit (live ns values always win)."""
    import functools

    if memo is None:
        memo = {}
    if id(value) in memo:
        return memo[id(value)]

    def revive(dep: Any) -> Any:
        return _revive_with_live_globals(dep, ns, backfill, memo)

    if isinstance(value, functools.partial):
        # No placeholder memo entry: a partial is immutable, so it could never be patched;
        # every cycle passes through a function, which is memoized before recursing.
        rebuilt = revive(value.func)
        changed = rebuilt is not value.func
        args = []
        keywords = {}
        for arg in value.args:
            revived = revive(arg)
            changed = changed or revived is not arg
            args.append(revived)
        for key, arg in value.keywords.items():
            revived = revive(arg)
            changed = changed or revived is not arg
            keywords[key] = revived
        if not changed:
            # An unchanged partial still carries its original attributes:
            # __main__ callables there would keep frozen snapshot globals, so
            # revive them in place. Memoize first — an attribute can cycle
            # back to this partial.
            memo[id(value)] = value
            value.__dict__.update({key: revive(attr) for key, attr in value.__dict__.items()})
            return value
        rebuilt_partial = functools.partial(rebuilt, *args, **keywords)
        # Memoize before the attribute walk: attributes can hold the partial
        # itself (a self-cycle or mutual partials), and unlike the function
        # branch below there is no outer memo entry yet. Once set, the
        # not-changed fast path also returns the rebuilt one.
        memo[id(value)] = rebuilt_partial
        rebuilt_partial.__dict__.update({key: revive(attr) for key, attr in value.__dict__.items()})
        return rebuilt_partial
    atoms = (int, float, str, bytes, bool, type(None))
    # dill loads __main__.__dict__ by reference, so a saved globals() IS the live ns: never walk it.
    if value is ns:
        return value
    if isinstance(value, (list, dict, set)):
        # Memoized before recursing and revived in place: cycles and identity come for free.
        # Skipping atoms keeps the walk over million-element containers near dill.loads cost.
        memo[id(value)] = value
        if isinstance(value, set):
            # Iterate a snapshot: discard+add during iteration would skip members.
            for item in list(value):
                revived = item if type(item) in atoms else revive(item)
                if revived is not item:
                    value.discard(item)
                    value.add(revived)
        elif isinstance(value, list):
            for key, item in enumerate(value):
                revived = item if type(item) in atoms else revive(item)
                if revived is not item:
                    value[key] = revived
        else:
            # Keys can be __main__ callables too: revive them, or lookups
            # through the dict keep observing frozen globals. The snapshot
            # tolerates the delete+reinsert a rebuilt key needs.
            for key, item in list(value.items()):
                revived = item if type(item) in atoms else revive(item)
                revived_key = key if type(key) in atoms else revive(key)
                if revived_key is not key:
                    del value[key]
                    value[revived_key] = revived
                elif revived is not item:
                    value[key] = revived
        return value
    if type(value) is tuple:
        items = tuple(item if type(item) in atoms else revive(item) for item in value)
        if all(new is old for new, old in zip(items, value)):
            items = value
        return memo.setdefault(id(value), items)
    if type(value) is frozenset:
        # Immutable: rebuild when any member revived (identity equality makes
        # the comparison exact — a rebuilt function never equals the original).
        items = frozenset(item if type(item) in atoms else revive(item) for item in value)
        if items == value:
            items = value
        return memo.setdefault(id(value), items)
    if not isinstance(value, types.FunctionType) or value.__module__ != "__main__" or value.__globals__ is ns:
        return value
    # Defaults and cell contents are revived only after the rebound function is memoized, so a
    # function reachable from its own defaults or closure resolves to it. Cells are revived in
    # place: holders this walk never sees (attribute-held siblings) must keep sharing them.
    rebound = types.FunctionType(value.__code__, ns, value.__name__, None, value.__closure__)
    memo[id(value)] = rebound
    if backfill is not None:
        for name, dep in value.__globals__.items():
            # Snapshots never save _-prefixed or skip-listed names; backfill must not smuggle them past that policy.
            if name in ns or name.startswith("_") or name in _ALWAYS_SKIP or name in _RESTORE_SKIP:
                continue
            backfill.append((name, revive(dep)))
    if value.__defaults__:
        rebound.__defaults__ = tuple(revive(dep) for dep in value.__defaults__)
    if value.__kwdefaults__:
        rebound.__kwdefaults__ = {key: revive(dep) for key, dep in value.__kwdefaults__.items()}
    for cell in value.__closure__ or ():
        if id(cell) in memo:
            continue
        memo[id(cell)] = cell
        try:
            contents = cell.cell_contents
        except ValueError:
            continue
        cell.cell_contents = revive(contents)
    rebound.__doc__ = value.__doc__
    rebound.__dict__.update({key: revive(attr) for key, attr in value.__dict__.items()})
    rebound.__annotations__ = value.__annotations__
    rebound.__qualname__ = value.__qualname__
    rebound.__module__ = value.__module__
    # PEP 695 generics carry their type params here on 3.12+; plain 3.11
    # functions lack the attribute entirely, hence the getattr guard.
    params = getattr(value, "__type_params__", None)
    if params is not None:
        rebound.__type_params__ = params
    return rebound


def _clear_user_namespace(ns: dict[str, Any]) -> None:
    """Drop every user-defined top-level name, keeping the injected surface.

    Used by a replacing restore (``replace=true``, the Rust manager's rewind/fork
    contract): names a prior session left behind but the snapshot never saved
    must not survive, so the namespace matches the target exactly (#12 phantom
    namespace variables). A merging restore (``replace=false``) keeps them.
    The filter mirrors the snapshot's own skip rule so the injected surface
    (``_ALWAYS_SKIP``) and ``_``-prefixed names (``__builtins__``, dunders,
    bootstrap stand-ins) are preserved.
    """
    stale = [
        name
        for name in ns
        if isinstance(name, str) and not name.startswith("_") and name not in _ALWAYS_SKIP
    ]
    for name in stale:
        del ns[name]


def _restore_state(
    ns: dict[str, Any],
    path: str,
    committed: list[dict[str, Any]] | None = None,
    max_bytes: int | None = None,
    max_variable_bytes: int | None = None,
    replace: bool = False,
) -> dict[str, Any]:
    if not os.path.exists(path):
        return {"restored": [], "failed": [], "reason": "snapshot not found"}
    try:
        dill, cloudpickle = _snapshot_serializers()
    except Exception as err:  # noqa: BLE001
        return {"error": f"dill unavailable: {err}"}
    saved_globals: list[dict[str, Any]] = []
    unhook = _hook_restore_unpickling(dill, ns, saved_globals)
    try:
        return _restore_loaded(
            ns, path, committed, max_bytes, max_variable_bytes, dill, saved_globals, cloudpickle,
            replace,
        )
    finally:
        unhook()


def _hook_restore_unpickling(dill: Any, ns: dict[str, Any], saved_globals: list[dict[str, Any]]) -> Callable[[], None]:
    """Patch dill's rebuilders for the restore's unpickling; returns the undo.

    Every lock revives free: dill rebuilds an RLock nobody held as one that
    can never be acquired again (owner 0 still takes it), and a lock held at
    the snapshot would stay held by a thread of the dead process.

    Every __main__ function revives onto the live namespace, wherever it sits
    (a bound method, a slot, a library object no walk reaches); the globals
    it was saved with go to `saved_globals` for the backfill. Without these
    hooks (a dill that renamed them) the restore walk rebinds what it reaches."""
    impl = getattr(dill, "_dill", None)
    names = ("_create_lock", "_create_rlock", "_create_function")
    if not all(callable(getattr(impl, name, None)) for name in names):
        return lambda: None
    originals = {name: getattr(impl, name) for name in names}
    create_function = originals["_create_function"]

    def create_live_function(fcode: Any, fglobals: Any, *args: Any, **kwargs: Any) -> Any:
        # dill fills the saved globals into this dict after the function exists.
        if isinstance(fglobals, dict) and fglobals is not ns and fglobals.get("__name__") == "__main__":
            saved_globals.append(fglobals)
            fglobals = ns
        return create_function(fcode, fglobals, *args, **kwargs)

    impl._create_lock = lambda *_args: threading.Lock()
    impl._create_rlock = lambda *_args: threading.RLock()
    impl._create_function = create_live_function

    def undo() -> None:
        for name, original in originals.items():
            setattr(impl, name, original)

    return undo


def _restore_loaded(
    ns: dict[str, Any],
    path: str,
    committed: list[dict[str, Any]] | None,
    max_bytes: int | None,
    max_variable_bytes: int | None,
    dill: Any,
    saved_globals: list[dict[str, Any]],
    cloudpickle: Any | None = None,
    replace: bool = False,
) -> dict[str, Any]:
    legacy = False
    try:
        with open(path, "rb") as fh:
            if fh.read(len(_SNAPSHOT_MAGIC)) == _SNAPSHOT_MAGIC:
                payload = _read_snapshot_records(
                    fh,
                    max_bytes if max_bytes is not None else DEFAULT_SNAPSHOT_MAX_BYTES,
                    (
                        max_variable_bytes
                        if max_variable_bytes is not None
                        else DEFAULT_SNAPSHOT_MAX_VARIABLE_BYTES
                    ),
                )
            else:
                # Legacy: one dill-pickled dict; old snapshot files must keep restoring.
                # The per-variable cap cannot apply here: the whole namespace is a
                # single pickle stream, so a variable's size is only known after the
                # dict has been decoded. The aggregate cap is still enforced on the
                # file size before any decode, so a huge or sparse legacy file cannot
                # OOM the kernel.
                legacy = True
                cap = max_bytes if max_bytes is not None else DEFAULT_SNAPSHOT_MAX_BYTES
                size = os.fstat(fh.fileno()).st_size
                if size > cap:
                    raise ValueError(f"legacy snapshot is {size} bytes, over the {cap}-byte aggregate cap")
                fh.seek(0)
                payload = dill.load(fh)
    except Exception as err:  # noqa: BLE001 - a corrupt snapshot yields an empty restore
        return {"error": f"load failed: {_safe_str(err)}"}
    if not isinstance(payload, dict):
        return {"error": "corrupt snapshot: not a dict"}

    staged: dict[str, Any] = {}
    # Per name: the saved globals its functions carried that ns lacks.
    saved_backfill: dict[str, list[tuple[str, Any]]] = {}
    failed: list[dict[str, str]] = []
    for name in list(payload):
        # Release each encoded record once it has been consumed: keeping every
        # blob alive until the loop ends doubles restore peak RSS (encoded
        # snapshot + decoded namespace). Iterate a saved key list so that
        # popping preserves the snapshot's order: failed/backfill reporting
        # and the backfill merge order depend on it (popitem() reverses it).
        blob = payload.pop(name)
        try:
            # Same filter as the snapshot writer: the injected surface and _-prefixed
            # names are never restored, so a crafted or legacy payload cannot mask
            # open/bash/rlm/mcp or __builtins__. Legacy files also skip the
            # IPython-injected names.
            if isinstance(name, str) and (name.startswith("_") or name in _ALWAYS_SKIP):
                continue
            if legacy and name in _RESTORE_SKIP:
                continue
            saved_globals.clear()
            try:
                tag = blob[:1]
                if tag == b"c":
                    if cloudpickle is None:
                        raise RuntimeError("cloudpickle unavailable for tagged snapshot record")
                    staged[name] = cloudpickle.loads(blob[1:])
                elif tag == b"d":
                    staged[name] = dill.loads(blob[1:])
                else:
                    # Pre-tag snapshots are plain dill pickles.
                    staged[name] = dill.loads(blob)
            except Exception as err:  # noqa: BLE001 - revive every other name regardless
                failed.append({"name": name, "reason": f"{type(err).__name__}: {_safe_str(err)[:200]}"})
                continue
            saved_backfill[name] = [
                (dep_name, dep)
                for fglobals in saved_globals
                for dep_name, dep in fglobals.items()
                # Snapshots never save _-prefixed or skip-listed names; backfill must not smuggle them past that policy.
                if not (dep_name in ns or dep_name.startswith("_") or dep_name in _ALWAYS_SKIP or dep_name in _RESTORE_SKIP)
            ]
        finally:
            # Also drop the loop's own reference before the revive/apply phase,
            # including on the skip and failed-load paths.
            del blob
    # Revive every staged name before parking: a failure must never abort the
    # apply halfway and leave the namespace half old, half new.
    prepared: dict[str, Any] = {}
    backfill: list[tuple[str, Any]] = []
    revive_failed: list[dict[str, str]] = []
    for name, value in staged.items():
        # The backfill entries a name's revival produced merge only if THAT
        # name revives: a failed revival adds nothing (its saved globals
        # would partially restore state the failure report says failed).
        name_backfill: list[tuple[str, Any]] = list(saved_backfill.get(name, ()))
        try:
            prepared[name] = _revive_with_live_globals(value, ns, name_backfill)
        except Exception as err:  # noqa: BLE001 - one broken revival must not abort the restore
            revive_failed.append({"name": name, "reason": f"{type(err).__name__}: {_safe_str(err)[:200]}"})
            continue
        backfill.extend(name_backfill)
    result = {"restored": sorted(prepared), "failed": failed + revive_failed}
    # Park SIGINT across the whole apply so it is all-or-nothing; the parked interrupt is consumed by the commit (as in snapshot).
    previous = signal.signal(signal.SIGINT, lambda signum, frame: None)
    # The mapping half of the apply is reversible: keep the pre-apply bindings and
    # reinstall them on any BaseException (MemoryError, a namespace hook raising).
    # The revived objects themselves were already mutated in place by the revive
    # walk (closure cells, containers): that part cannot be rolled back, so the
    # mapping is atomic but the objects it points at are not.
    before = dict(ns)
    try:
        # replace=true (rewind/fork): drop user vars the snapshot does not carry so
        # the namespace matches the target exactly (#12). replace=false (startup,
        # repair): merge, restored names overwrite while names created since the
        # snapshot survive.
        if replace:
            _clear_user_namespace(ns)
        for name, value in prepared.items():
            ns[name] = value
        for name, value in backfill:
            # prepared names already sit in ns here: a restored value always beats backfill.
            if name not in ns:
                ns[name] = value
        # Publish while still parked: a later KeyboardInterrupt into this task finds the committed result (see _handle_state).
        if committed is not None:
            committed.append(result)
    except BaseException:
        # dict.clear/update bypass an overridden __setitem__/__delitem__: the rollback
        # itself must not fail the way the apply just did.
        dict.clear(ns)
        dict.update(ns, before)
        raise
    finally:
        signal.signal(signal.SIGINT, previous)
    return result


# The runtime's own sources: its tasks, threads and callbacks (the request
# reader, the pumps, bash(), MCP) never change the user namespace.
_RUNTIME_DIR = os.path.dirname(os.path.abspath(__file__)) + os.sep


def _foreign_code(code: Any) -> bool:
    filename = getattr(code, "co_filename", None)
    return not (isinstance(filename, str) and os.path.abspath(filename).startswith(_RUNTIME_DIR))


def _user_background_work() -> bool:
    """Whether code a cell started can still change the namespace with no cell
    settling: a pending task, a queued loop callback or a live thread that is
    not the runtime's own. Unknown shapes count as user work: a false alarm
    costs the host one re-dump, a miss lets it replay a stale snapshot."""
    import functools

    if _loop is not None:
        for task in asyncio.all_tasks(_loop):
            coro = task.get_coro()
            if not task.done() and _foreign_code(getattr(coro, "cr_code", None) or getattr(coro, "gi_code", None)):
                return True
        for handle in [*getattr(_loop, "_ready", ()), *getattr(_loop, "_scheduled", ())]:
            callback = getattr(handle, "_callback", None)
            while isinstance(callback, functools.partial):
                callback = callback.func
            # Task steps and asyncio's own wake-ups belong to the tasks checked above.
            module = getattr(callback, "__module__", None) or ""
            if (
                handle.cancelled()
                or isinstance(getattr(callback, "__self__", None), asyncio.Future)
                or module == "asyncio"
                or module.startswith("asyncio.")
            ):
                continue
            if _foreign_code(getattr(callback, "__code__", None)):
                return True
    for thread in threading.enumerate():
        if thread is threading.current_thread() or thread is threading.main_thread():
            continue
        target = getattr(thread, "_target", None)
        run = target if target is not None else type(thread).run
        if _foreign_code(getattr(run, "__code__", None)):
            return True
    return False


async def _handle_state(req: dict[str, Any], ns: dict[str, Any]) -> None:
    """Run snapshot/restore as an interruptible task and reply in the done event."""
    rid = req["id"]
    committed: list[dict[str, Any]] = []

    async def run() -> dict[str, Any]:
        if req["type"] == "snapshot":
            prune = req.get("prune_oversized", False)
            if not isinstance(prune, bool):
                return {"error": "prune_oversized must be a boolean"}
            for field in ("max_bytes", "max_variable_bytes"):
                # Any present value must be a non-negative int; a JSON null is not a valid way to ask
                # for the default, and a negative cap would prune every user variable from ns.
                if field in req and (
                    isinstance(req[field], bool) or not isinstance(req[field], int) or req[field] < 0
                ):
                    return {"error": f"{field} must be a non-negative integer"}
            # realpath resolves symlinks, so aliased paths cannot silently clobber the payload.
            if os.path.realpath(req["path"]) == os.path.realpath(req["manifest_path"]):
                return {"error": "path and manifest_path must differ"}
            # Checked on both sides of the dump: a thread can mutate while it runs.
            background = _user_background_work()
            result = _snapshot_state(
                ns,
                req["path"],
                req["manifest_path"],
                req.get("max_bytes", DEFAULT_SNAPSHOT_MAX_BYTES),
                req.get("max_variable_bytes", DEFAULT_SNAPSHOT_MAX_VARIABLE_BYTES),
                prune,
                committed,
            )
            if "error" not in result:
                result["background"] = background or _user_background_work()
            return result
        # Absent means a pre-contract caller: keep the historical wholesale
        # replace. The Rust manager always sends the field explicitly.
        replace = req.get("replace", True)
        if not isinstance(replace, bool):
            return {"error": "replace must be a boolean"}
        return _restore_state(
            ns,
            req["path"],
            committed,
            req.get("max_bytes", DEFAULT_SNAPSHOT_MAX_BYTES),
            req.get("max_variable_bytes", DEFAULT_SNAPSHOT_MAX_VARIABLE_BYTES),
            replace,
        )

    assert _loop is not None
    task = _loop.create_task(run())
    outcome: tuple[str, Any, dict[str, Any] | None] | None = None
    try:
        outcome = await _run_guarded(task, rid)
        _finish_request(rid)  # no post-run repr/drain: close the interrupt window now
    except KeyboardInterrupt:
        # A finishing-targeted SIGINT can raise anywhere between _run_guarded's
        # finally publishing _finishing_rid and _finish_request clearing it; the
        # handler only raises once _finishing_rid is set, so the task is already
        # complete (destructively so for a pruning snapshot). Consume the
        # interrupt and report the task's real outcome; escaping to the backstop
        # would misreport a committed snapshot as failed.
        _finish_request(rid)
        if outcome is None:
            # The KeyboardInterrupt pre-empted _run_guarded's return: recover
            # the completed task's outcome with _run_guarded's failure mapping.
            try:
                outcome = ("ok", task.result(), None)
            except asyncio.CancelledError as exc:
                event = _interrupt_event(rid, exc) if _active["interrupted"] else _error_event(rid, exc)
                outcome = ("error", None, event)
            except BaseException as exc:  # noqa: BLE001 - every request failure becomes an error event
                outcome = ("error", None, _error_event(rid, exc))
    status, result, error = outcome
    if (
        committed
        and _active["interrupted"]
        and error is not None
        and error.get("ename") == "KeyboardInterrupt"
    ):
        # Recover only a protocol interrupt that landed after the commit; a user KeyboardInterrupt keeps interrupted reporting.
        status, result, error = "ok", committed[0], None
    if status != "ok":
        reason = "interrupted" if error and error.get("ename") == "KeyboardInterrupt" else (
            f"{error.get('ename')}: {error.get('evalue')}" if error else "failed"
        )
        _send({"event": "done", "id": rid, "status": "error", "reason": reason})
        return
    if "error" in result:
        _send({"event": "done", "id": rid, "status": "error", "reason": result["error"]})
        return
    if req["type"] == "snapshot":
        global _last_snapshot_target
        _last_snapshot_target = {
            "path": req["path"],
            "manifest_path": req["manifest_path"],
            "max_bytes": req.get("max_bytes", DEFAULT_SNAPSHOT_MAX_BYTES),
            "max_variable_bytes": req.get("max_variable_bytes", DEFAULT_SNAPSHOT_MAX_VARIABLE_BYTES),
        }
    _send({"event": "done", "id": rid, "status": "ok", **result})


def _flush_final_snapshot(ns: dict[str, Any]) -> None:
    """EOF-only best-effort final snapshot before exit.

    The host died without a graceful dispose (crash, SIGKILL, worker exit
    path that skipped `shutdown`), so its debounced snapshots stop at the
    last one. Flush the current namespace to the last-known target so a
    resume revives state up to the EOF instead of up to the debounce.
    Atomic staging (temp + rename) means an interrupted flush leaves the
    previous payload intact, never a torn one.
    """
    target = _last_snapshot_target
    if target is None:
        return
    try:
        _snapshot_state(
            ns,
            target["path"],
            target["manifest_path"],
            target["max_bytes"],
            target["max_variable_bytes"],
            False,
            None,
        )
    except BaseException:  # noqa: BLE001 - never block or crash the shutdown path
        pass


def _list_names(ns: dict[str, Any]) -> list[str]:
    """User-defined top-level names, filtered like the snapshot."""
    # Non-string keys (globals()[1] = 1) are not user-listable names.
    return sorted(
        name for name in ns if isinstance(name, str) and not name.startswith("_") and name not in _ALWAYS_SKIP
    )


async def _handle_list_names(req: dict[str, Any], ns: dict[str, Any]) -> None:
    _send({"event": "done", "id": req["id"], "status": "ok", "names": _list_names(ns)})


async def _handle_mcp_status(req: dict[str, Any], ns: dict[str, Any]) -> None:
    from . import mcp as mcp_mod

    servers = req.get("servers")
    if not isinstance(servers, list) or not all(isinstance(name, str) for name in servers):
        raise ValueError("mcp_status requires a list of server names")
    timeout_ms = req.get("timeout_ms", 10_000)
    if isinstance(timeout_ms, bool) or not isinstance(timeout_ms, (int, float)) or timeout_ms <= 0:
        raise ValueError("mcp_status timeout_ms must be a positive number")
    connections = await mcp_mod.status(servers, float(timeout_ms))
    _send({"event": "done", "id": req["id"], "status": "ok", "connections": connections})


async def _handle_request(
    handler: Callable[[dict[str, Any], dict[str, Any]], Awaitable[None]],
    req: dict[str, Any],
    ns: dict[str, Any],
) -> None:
    # Backstop: one broken request (e.g. RecursionError in compile) fails alone, never the serve loop.
    try:
        await handler(req, ns)
    except BaseException as exc:  # noqa: BLE001 - any per-request failure becomes error+done
        rid = req.get("id")
        with _interrupt_lock:
            # Only a still-inflight request (never reached _run_guarded, e.g. compile
            # failure) owns a parked interrupt; after _run_guarded finished it, a parked
            # "any" belongs to the next request and must survive.
            if rid in _inflight:
                _consume_pending_interrupt(rid)
            _finish_locked(rid)
        try:
            _send(_error_event(rid, exc))
            _send({"event": "done", "id": rid, "status": "error"})
        except BaseException:  # noqa: BLE001 - reporting a failure must never escape either
            pass


async def _serve(queue: asyncio.Queue[dict[str, Any]], ns: dict[str, Any]) -> None:
    while not _protocol_dead:
        req = await queue.get()
        if _protocol_dead:
            return
        # A cell (or a snapshot-restored prior handler) may have rebound SIGINT; the
        # protocol handler must own it before each request. Mid-cell rebinds remain
        # that cell's own problem for that cell only.
        if signal.getsignal(signal.SIGINT) is not _sigint_handler:
            signal.signal(signal.SIGINT, _sigint_handler)
        if _CPU_BUDGET_S > 0:
            if signal.getsignal(signal.SIGVTALRM) is not _cpu_budget_handler:
                signal.signal(signal.SIGVTALRM, _cpu_budget_handler)
        rtype = req.get("type")
        if rtype == "shutdown":
            rid = req.get("id")
            if req.get("eof"):
                # Host stdin closed without a shutdown request: the host
                # process is gone, so this is the last chance to persist.
                _flush_final_snapshot(ns)
            # MCP children must close before the loop dies; close() is internally bounded under the host's 5s deadline.
            mcp_mod = sys.modules.get("rlm.mcp")
            if mcp_mod is not None:
                try:
                    await mcp_mod.close()
                except BaseException as exc:
                    print(f"MCP shutdown failed: {type(exc).__name__}: {exc}", file=sys.stderr)
            # Kill live bash children now; atexit would wait on parked executor threads.
            _kill_live_handles()
            if isinstance(rid, str):
                _send({"event": "done", "id": rid, "status": "ok"})
            return
        if rtype == "execute":
            await _handle_request(_handle_execute, req, ns)
        elif rtype in ("snapshot", "restore"):
            await _handle_request(_handle_state, req, ns)
        elif rtype == "list_names":
            await _handle_request(_handle_list_names, req, ns)
        elif rtype == "mcp_status":
            await _handle_request(_handle_mcp_status, req, ns)


def _handle_bash_activity(req: dict[str, Any]) -> None:
    """Out-of-band: a running cell must not block inspection or cancellation."""
    from .bash import activity_request

    rid = req["id"]
    try:
        response = activity_request(req["action"], req.get("activityId"), req.get("lines", 50))
        frame = {"event": "done", "id": rid, "status": "ok", **response}
        _write_frame((_cap_bash_activity_frame(frame) + "\n").encode())
    except (KeyError, ValueError) as exc:
        _send({"event": "done", "id": rid, "status": "error", "reason": str(exc)})


def _handle_task_activity(req: dict[str, Any]) -> None:
    """Out-of-band background-work inspection, like bash_activity."""
    rid = req["id"]
    action = req["action"]
    try:
        if action == "list":
            response: dict[str, Any] = {"background": background("list")}
        elif action == "cancel":
            response = {"cancelled": background("cancel", req.get("target"))}
        else:
            response = {"cancelled": background("kill_all")}
        if action in ("cancel", "kill_all"):
            # A cancel queued onto a loop held by a spinning detached task
            # would never run. Wake the loop through the signal path when no
            # cell body is active, so the cancel callback gets a turn.
            with _interrupt_lock:
                active = _active["task"]
                no_active = active is None or active.done()
            if no_active:
                _request_interrupt(None)
        frame = {"event": "done", "id": rid, "status": "ok", **response}
        _write_frame((_cap_bash_activity_frame(frame) + "\n").encode())
    except (KeyError, ValueError) as exc:
        _send({"event": "done", "id": rid, "status": "error", "reason": str(exc)})


def _handle_variables(req: dict[str, Any]) -> None:
    """Out-of-band, on a thread of its own: the panel's list of variables
    (`variables`) or one value's preview (`variable_preview`). A list reads
    only names, types and sizes; a value is formatted only between cells,
    and a slow `__repr__` must not hold up the request reader."""
    from .variables import describe, lookup, preview

    rid = req["id"]
    try:
        if _user_ns is None:
            raise RuntimeError("The kernel is not serving")
        if req["type"] == "variables":
            response: dict[str, Any] = {"variables": describe(_user_ns, _ALWAYS_SKIP)}
        else:
            with _interrupt_lock:
                busy = bool(_inflight)
            if busy:
                raise RuntimeError("busy")
            response = preview(lookup(_user_ns, _ALWAYS_SKIP, req["name"]))
    except Exception as exc:  # noqa: BLE001 - every failure is this request's answer
        reason = exc.args[0] if exc.args and isinstance(exc.args[0], str) else type(exc).__name__
        _send({"event": "done", "id": rid, "status": "error", "reason": reason[:300]})
        return
    _send({"event": "done", "id": rid, "status": "ok", **response})


def _cap_bash_activity_frame(frame: dict[str, Any]) -> str:
    """Keep the serialized response under the 16 KiB wire cap.

    json escaping can expand one character to six bytes (uXXXX-style), so
    the byte slices in `activity_request` cannot bound the frame alone. Trim
    from the oldest end: a tail keeps its newest lines, a list keeps its
    newest rows. Returns the serialization so the caller ships these exact
    bytes instead of dumping the frame a second time.
    """
    encoded = json.dumps(frame)
    size = len(encoded)
    tail = frame.get("tail")
    if isinstance(tail, str):
        while size > 16_384:
            excess = size - 16_384
            keep = max(0, len(tail) - excess // 6 - 1)
            if keep >= len(tail):
                # The frame cannot fit no matter how the payload shrinks
                # (oversized request metadata): emit the smallest frame
                # instead of looping forever on the reader thread.
                frame["tail"] = ""
                return json.dumps(frame)
            tail = tail[-keep:] if keep else ""
            frame["tail"] = tail
            encoded = json.dumps(frame)
            size = len(encoded)
        return encoded
    rows = frame.get("activities")
    if rows is None:
        rows = frame.get("background")
    while size > 16_384 and isinstance(rows, list) and len(rows) > 1:
        victim = next(
            (index for index, row in enumerate(rows) if row.get("status") != "running"),
            0,
        )
        rows.pop(victim)
        encoded = json.dumps(frame)
        size = len(encoded)
    return encoded



_REQUIRED_FIELDS = {
    "execute": ("id", "code"),
    "snapshot": ("id", "path", "manifest_path"),
    "restore": ("id", "path"),
    "list_names": ("id",),
    # mcp_status's server list is a JSON array, so only its id is a
    # string-required field; the handler validates the list itself.
    "mcp_status": ("id",),
    "bash_activity": ("id", "action"),
    "task_activity": ("id", "action"),
    "variables": ("id",),
    "variable_preview": ("id", "name"),
    "shutdown": (),
}


def _protocol_error(message: str) -> None:
    _send({"event": "error", "id": None, "ename": "ProtocolError", "evalue": message, "traceback": []})


def _handle_request_line(raw: bytes, queue: asyncio.Queue[dict[str, Any]]) -> None:
    assert _loop is not None
    req = json.loads(raw)
    if not isinstance(req, dict):
        raise ValueError("request is not a JSON object")
    rtype = req.get("type")
    if rtype == "interrupt":
        if "id" in req and not isinstance(req["id"], str):
            _protocol_error("interrupt request id must be a string")
            return
        _request_interrupt(req.get("id"))
        return
    if rtype == "host_reply":
        # Bypass the FIFO queue: the awaiting cell IS the in-flight
        # execute, so a queued reply would deadlock behind it.
        rid = req.get("id")
        data = req.get("data")
        if isinstance(rid, str) and isinstance(data, dict):
            _resolve_host_reply(rid, data)
        else:
            _protocol_error("host_reply request needs string id and dict data")
        return
    if not isinstance(rtype, str) or rtype not in _REQUIRED_FIELDS:
        _protocol_error(f"unknown request type: {rtype!r}")
        return
    missing = [f for f in _REQUIRED_FIELDS[rtype] if not isinstance(req.get(f), str)]
    if missing:
        _protocol_error(f"{rtype} request needs string fields: {', '.join(missing)}")
        return
    if rtype == "bash_activity":
        if req["action"] not in ("list", "tail", "kill", "kill_all"):
            _protocol_error("unknown bash activity action")
            return
        if req["action"] in ("tail", "kill") and not isinstance(req.get("activityId"), str):
            _protocol_error("bash activity tail/kill requires string activityId")
            return
        if len(req["id"]) > 256 or len(req.get("activityId") or "") > 256:
            # Frame metadata rides every response: an unbounded id would
            # leave no room for the capped payload.
            _protocol_error("bash activity ids must stay under 256 characters")
            return
        # Like host_reply, this bypasses the cell FIFO. Handles remain owned
        # by the runtime, not by an arbitrary PID supplied by the client.
        _handle_bash_activity(req)
        return
    if rtype == "task_activity":
        if req["action"] not in ("list", "cancel", "kill_all"):
            _protocol_error("unknown task activity action")
            return
        if req["action"] == "cancel" and not isinstance(req.get("target"), str):
            _protocol_error("task activity cancel requires string target")
            return
        if len(req["id"]) > 256 or len(req.get("target") or "") > 256:
            _protocol_error("task activity ids must stay under 256 characters")
            return
        # Like bash_activity, this bypasses the cell FIFO: it must answer while
        # a detached task is holding the loop.
        _handle_task_activity(req)
        return
    if rtype in ("variables", "variable_preview"):
        if len(req["id"]) > 256 or len(req.get("name") or "") > 256:
            _protocol_error("variable request ids and names must stay under 256 characters")
            return
        # Like bash_activity, this bypasses the cell FIFO.
        threading.Thread(target=_handle_variables, args=(req,), daemon=True).start()
        return
    if rtype in ("execute", "snapshot", "restore"):
        with _interrupt_lock:
            # A reused in-flight id would corrupt interrupt/finish bookkeeping.
            duplicate = req["id"] in _inflight
            if not duplicate:
                _inflight.add(req["id"])
        # The protocol write can block on backpressure: never send under the lock.
        if duplicate:
            _protocol_error(f"duplicate in-flight request id: {req['id']!r}")
            return
    if rtype == "shutdown":
        # No host reply follows a shutdown; a cell awaiting host_request
        # must fail now or it would block _serve from ever consuming this.
        _loop.call_soon_threadsafe(_fail_pending_host_requests)
    _loop.call_soon_threadsafe(queue.put_nowait, req)


def _read_requests(stdin_fd: int, queue: asyncio.Queue[dict[str, Any]]) -> None:
    assert _loop is not None
    with os.fdopen(stdin_fd, "rb") as stream:
        while True:
            raw = stream.readline(_MAX_REQUEST_LINE_BYTES + 1)
            if not raw:
                break
            if len(raw) > _MAX_REQUEST_LINE_BYTES:
                if not raw.endswith(b"\n"):
                    # Discard the rest of the oversized line so it cannot be
                    # parsed as several requests; the reader keeps serving.
                    while True:
                        rest = stream.readline(_MAX_REQUEST_LINE_BYTES + 1)
                        if not rest or rest.endswith(b"\n"):
                            break
                _protocol_error(f"request line exceeds {_MAX_REQUEST_LINE_BYTES} bytes")
                continue
            raw = raw.strip()
            if not raw:
                continue
            try:
                # The whole per-line handling sits inside the backstop: hostile
                # input (RecursionError from pathological nesting, unhashable
                # field types, ...) must never kill the reader thread.
                _handle_request_line(raw, queue)
            except BaseException as err:  # noqa: BLE001
                _protocol_error(f"{type(err).__name__}: {_safe_str(err)}")
    # Host closed stdin: shut the runtime down. The marker distinguishes
    # this from the host's explicit shutdown request (which runs after the
    # host flushed its own final snapshot, so no runtime-side flush runs).
    _loop.call_soon_threadsafe(_fail_pending_host_requests)
    _loop.call_soon_threadsafe(queue.put_nowait, {"type": "shutdown", "eof": True})


def _resolve_owner_pid() -> int:
    raw = os.environ.get("UNHARNESSED_KERNEL_OWNER_PID", "")
    try:
        owner = int(raw)
    except ValueError:
        owner = 0
    return owner if owner > 0 else os.getppid()


def _owner_alive_posix(owner: int, initial_ppid: int) -> bool:
    # Reparenting is the race-free parent-death signal when the owner is the
    # parent; the kill-0 probe covers an env-designated non-parent owner.
    if initial_ppid == owner and os.getppid() != initial_ppid:
        return False
    try:
        os.kill(owner, 0)
    except ProcessLookupError:
        return False
    except OSError:
        pass  # EPERM etc.: alive but unprobeable
    return True


def _owner_watchdog(owner: int, initial_ppid: int) -> None:
    while _owner_alive_posix(owner, initial_ppid):
        time.sleep(1.0)
    # Event-loop-independent by design: a synchronous cell monopolizes the
    # loop, so the queued EOF shutdown can never run; hard-exit from here.
    try:
        _kill_live_handles()
    except BaseException:  # noqa: BLE001
        pass
    os._exit(1)


def _start_owner_watchdog() -> None:
    threading.Thread(
        target=_owner_watchdog, args=(_resolve_owner_pid(), os.getppid()), daemon=True
    ).start()


_pump_out: _Pump
_pump_err: _Pump


def _setup_fds() -> int:
    """Reserve stdout for the protocol; route fds 1/2 through captured pipes."""
    global _protocol_fd, _real_stderr_fd, _pump_out, _pump_err
    _protocol_fd = os.dup(1)
    os.set_inheritable(_protocol_fd, False)
    # Keep the process's original stderr reachable: the tagged sys.stderr above
    # fd 2 can only speak protocol, and a dead protocol needs a raw channel.
    _real_stderr_fd = os.dup(2)
    out_r, out_w = os.pipe()
    err_r, err_w = os.pipe()
    os.dup2(out_w, 1)
    os.dup2(err_w, 2)
    os.close(out_w)
    os.close(err_w)
    _tagged_writers.clear()
    sys.stdout = _TaggedWriter("stdout", fallback_fd=os.dup(1))
    sys.stderr = _TaggedWriter("stderr", fallback_fd=os.dup(2))
    _tagged_writers.extend([sys.stdout, sys.stderr])
    stdin_fd = os.dup(0)
    devnull = os.open(os.devnull, os.O_RDONLY)
    os.dup2(devnull, 0)
    os.close(devnull)
    sys.stdin = open(os.devnull, "r")  # user input() sees EOF, never protocol frames
    _pump_out = _Pump(out_r, 1, "stdout")
    _pump_err = _Pump(err_r, 2, "stderr")
    return stdin_fd


def main() -> None:
    global _loop, _serve_task, _user_ns
    stdin_fd = _setup_fds()
    _start_owner_watchdog()

    # Alias the executing module so an in-cell `from rlm.repl import emit`
    # binds the live module, not a second copy.
    sys.modules.setdefault("rlm.repl", sys.modules[__name__])
    # A real __main__ module makes dill pickle user functions/classes by value.
    user_module = types.ModuleType("__main__")
    user_module.__dict__["__builtins__"] = __builtins__
    sys.modules["__main__"] = user_module
    _user_ns = user_module.__dict__

    _loop = asyncio.new_event_loop()
    asyncio.set_event_loop(_loop)
    _default_task_factory = _loop.get_task_factory()

    def _task_factory(loop: asyncio.AbstractEventLoop, coro: Any, **kwargs: Any) -> asyncio.Task[Any]:
        task = (
            _default_task_factory(loop, coro, **kwargs)
            if _default_task_factory is not None
            else asyncio.Task(coro, loop=loop, **kwargs)
        )
        cell = _current_cell.get()
        # The cell's own body task is not user background work: registering it
        # would put it in `background list` and cost a registry insert/remove per cell.
        if cell is not None and getattr(coro, "cr_code", None) is not _run_codes.__code__:
            with _task_registry_lock:
                _user_tasks.add(task)
                _task_cells[id(task)] = cell
            task.add_done_callback(_forget_user_task)
        return task

    _loop.set_task_factory(_task_factory)
    queue: asyncio.Queue[dict[str, Any]] = asyncio.Queue()
    signal.signal(signal.SIGINT, _sigint_handler)
    if _CPU_BUDGET_S > 0:
        signal.signal(signal.SIGVTALRM, _cpu_budget_handler)
    threading.Thread(target=_read_requests, args=(stdin_fd, queue), daemon=True).start()

    _send({"event": "ready", "protocol": PROTOCOL_VERSION, "python": platform.python_version()})

    _serve_task = _loop.create_task(_serve(queue, user_module.__dict__))
    # A KeyboardInterrupt escaping a cell or background task stops
    # run_until_complete; the interrupt is already recorded, so resume serving.
    while not _serve_task.done():
        try:
            _loop.run_until_complete(_serve_task)
        except KeyboardInterrupt:
            continue
    _loop.close()


if __name__ == "__main__":
    main()
