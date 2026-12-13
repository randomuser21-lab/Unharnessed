"""Kernel-owned generic MCP client registry.

Two surfaces, one module:

- Dispatch: ``list_tools(connection)`` / ``call_tool(connection, tool, arguments)``
  open a configured MCP server (host-resolved via ``mcp.config``), discover its
  tools, and call them. Adding a service is data, not a new Python module.
- Discovery: ``list_connections`` (the user's connections), ``search_tools`` /
  ``describe_tool`` (live tool metadata). Inventory calls are bounded and never
  return credentials; live tool schemas and results are passed through
  unmodified.
- Host view: ``status(servers, timeout_ms)`` feeds the daemon's MCP
  connections view (one bounded per-server listing, errors reported per
  server).
"""

from __future__ import annotations

import asyncio
import copy
import hashlib
import io
import os
import re
import sys
import threading
import time
from contextlib import AsyncExitStack
from collections.abc import Awaitable, Callable
from typing import Any, TypeVar

from . import host_request
from .mcp_base import (
    _EXPIRY_SKEW_MS,
    McpToolError,
    _bearer_headers,
    _open_http_transport,
    _parse_result,
    _read_auth,
    _require_secure_url,
    _resolve_config_value,
    _resolve_streamable_http,
    _tool_row,
)

__all__ = [
    "McpCredentialsUnavailable",
    "McpDiscoveryError",
    "McpStartupError",
    "call_tool",
    "close",
    "describe_tool",
    "list_connections",
    "list_tools",
    "reload",
    "search_tools",
    "status",
]

_DEFAULT_STARTUP_TIMEOUT = 20.0
_DEFAULT_CALL_TIMEOUT = 60.0
# Host-supplied timeouts must stay finite even when a config asks for days.
# The host config (crates/uh-core/src/mcp/config.rs) has no upper bound, so this
# kernel-side cap is the only one: a value above it is rejected, never clamped.
_MAX_TIMEOUT_SECONDS = 300.0
# Cross-loop dispatches need their own backstop: the owner loop may be wedged.
# It must outlast every legitimate in-loop deadline: config load
# (_DEFAULT_STARTUP_TIMEOUT) + server startup (_MAX_TIMEOUT_SECONDS) + one tool
# call (_MAX_TIMEOUT_SECONDS), with a small margin.
_DEFAULT_DISPATCH_TIMEOUT = _DEFAULT_STARTUP_TIMEOUT + 2 * _MAX_TIMEOUT_SECONDS + 30.0
# The host gives the kernel KERNEL_SHUTDOWN_TIMEOUT_MS (5s) to acknowledge
# shutdown before SIGTERM, so every deadline below must fit inside it:
#   stack close (4.6s) + stderr drain join (0.2s) <= generation close (4.8s)
#   < registry shutdown (4.9s) < host deadline (5s).
# The stack-close budget must outlast the MCP SDK's own bounded stdio teardown
# (writer flush 0.5s + termination grace 2s + SIGKILL/reap 2s = 4.5s): cutting
# it earlier cancels the SDK's shielded shutdown mid-flight, the anyio task
# group then swallows that cancellation, stack.aclose() never returns, the
# lifecycle stays suspended and the server child survives the kernel. The host
# only kills the kernel pid (crates/uh-core/src/kernel/manager/teardown.rs),
# never the MCP children, so this chain is the child's only containment.
_SHUTDOWN_TIMEOUT = 4.9
_GENERATION_SHUTDOWN_TIMEOUT = 4.8
_STACK_CLOSE_TIMEOUT = 4.6
_T = TypeVar("_T")
_STDERR_BYTE_LIMIT = 8 * 1024
_STDERR_LINE_LIMIT = 40
# Inherited by stdio servers: no secrets, but enough for real servers to work
# (locale, certificates, a shell, a terminal). Windows-only names are gone: the
# fork is Unix-only.
_SAFE_ENV = (
    "HOME",
    "PATH",
    "SHELL",
    "TERM",
    "TMPDIR",
    "USER",
    "LOGNAME",
    "LANG",
    "LANGUAGE",
    "LC_ALL",
    "LC_CTYPE",
    "LC_MESSAGES",
    "TZ",
    "SSL_CERT_FILE",
    "SSL_CERT_DIR",
)
_ANSI_ESCAPE = re.compile(r"\x1b(?:\[[0-?]*[ -/]*[@-~]|\][^\x07]*(?:\x07|\x1b\\)?)")
_CONTROL_CHAR = re.compile(r"[\x00-\x08\x0b\x0c\x0e-\x1f\x7f-\x9f]")
# Host-backed inventory requests are interactive-sized, not tool-call-sized.
_INVENTORY_TIMEOUT = 15.0
# tools/list pagination: a server that paginates must not wedge discovery.
_MAX_TOOL_PAGES = 25
_DEFAULT_TOOL_SEARCH_LIMIT = 20
_MAX_TOOL_SEARCH_LIMIT = 50
_MAX_TOOL_SEARCH_SERVERS = 8
# The host's connections view must not open an unbounded number of MCP
# connections (sockets, threads, stdio subprocesses) from one request.
_MAX_STATUS_SERVERS = 8
_STATUS_TIMEOUT_CAP_SECONDS = _DEFAULT_CALL_TIMEOUT
_STATUS_OVERALL_TIMEOUT = _DEFAULT_CALL_TIMEOUT * 2
# Defensive only: the host must already whitelist safe metadata in inventory
# entries. Never applied to live tool schemas or results — argument names there
# are server-defined and legitimately credential-like.
_SECRET_KEY_PATTERN = re.compile(r"token|secret|password|credential|authorization|api[_-]?key|private[_-]?key", re.I)
# The host's connections view is a small summary, not a schema dump.
_STATUS_MAX_TOOLS = 50
_STATUS_MAX_DESCRIPTION = 500
# One search request fans out over servers: bound the whole walk, not just
# each connection, so a slow server cannot stretch it to ~10 minutes.
_TOOL_SEARCH_TIMEOUT = _DEFAULT_CALL_TIMEOUT * 2


def _warn(message: str) -> None:
    """Report a non-fatal MCP problem on the kernel's stderr (host diagnostics)."""
    print(f"rlm.mcp: {message}", file=sys.stderr, flush=True)


class McpStartupError(RuntimeError):
    """An MCP server failed while completing the startup handshake."""



class McpDiscoveryError(RuntimeError):
    """Raised when a server's tools/list pagination cannot complete honestly.

    A repeated or malformed pagination cursor, or more pages than allowed,
    means the inventory cannot be trusted — a partial tool map is never
    published as if complete."""


class McpCredentialsUnavailable(RuntimeError):
    """Raised when a configured connection has no usable credentials.

    The user must configure the server's credentials first: an ``mcpServers``
    entry in the MCP settings (a bearer env var, or a stored ``mcp:<server>``
    credential in ``auth.json``)."""


class _StderrTail(io.TextIOBase):
    """A pipe-backed, bounded stderr tail that is safe for subprocess writers."""

    def __init__(self) -> None:
        self._read_fd, self._write_fd = os.pipe()
        self._buffer = bytearray()
        self._lock = threading.Lock()
        self._capture = True
        self._pipe_closed = False
        self._reader = threading.Thread(target=self._drain, name="mcp-stderr-drain", daemon=True)
        try:
            self._reader.start()
        except BaseException:
            # No drain thread: both pipe ends would leak. close() must not
            # then join a thread that never started.
            self._pipe_closed = True
            os.close(self._read_fd)
            os.close(self._write_fd)
            raise

    def fileno(self) -> int:
        return self._write_fd

    def writable(self) -> bool:
        return True

    def write(self, value: str) -> int:
        if self._pipe_closed:
            return 0
        data = value.encode("utf-8", errors="replace")
        written = 0
        try:
            while written < len(data):
                count = os.write(self._write_fd, data[written:])
                if count <= 0:
                    break
                written += count
        except OSError:
            # The tail is closed (or the pipe broke): a diagnostic is
            # best-effort and must never raise into the subprocess writer.
            pass
        if written < len(data):
            # A short write is a partial diagnostic: never claim more.
            return len(data[:written].decode("utf-8", errors="ignore"))
        return len(value)

    def flush(self) -> None:
        return None

    def _drain(self) -> None:
        try:
            while chunk := os.read(self._read_fd, 4096):
                with self._lock:
                    if not self._capture:
                        continue
                    self._buffer.extend(chunk)
                    if len(self._buffer) > _STDERR_BYTE_LIMIT:
                        del self._buffer[: len(self._buffer) - _STDERR_BYTE_LIMIT]
                    lines = self._buffer.splitlines(keepends=True)
                    if len(lines) > _STDERR_LINE_LIMIT:
                        self._buffer[:] = b"".join(lines[-_STDERR_LINE_LIMIT:])
        finally:
            os.close(self._read_fd)

    def stop_capture(self) -> None:
        with self._lock:
            self._capture = False
            self._buffer.clear()

    def tail(self, secrets: tuple[str, ...], private_values: tuple[str, ...] = ()) -> str:
        with self._lock:
            raw = bytes(self._buffer)
        return _sanitize_diagnostic(raw.decode("utf-8", errors="replace"), secrets, private_values)

    def close(self) -> None:
        if self._pipe_closed:
            return
        self._pipe_closed = True
        os.close(self._write_fd)
        # The drain thread owns the read end and ends on EOF; a surviving
        # grandchild holding the write end can outlive this join. The join is
        # kept short so it fits the generation shutdown budget.
        # ponytail: the read fd is reclaimed when the process tree dies;
        # closing it from another thread is unsafe (fd reuse).
        self._reader.join(timeout=0.2)
        super().close()


class _Generation:
    def __init__(self, server: str, config: dict[str, Any]):
        self.server = server
        self.config = config
        self.stack = AsyncExitStack()
        self.session: Any = None
        self.tools: dict[str, dict[str, Any]] = {}
        self.closed = False
        # Set by the SDK message handler: a transport fault makes the session
        # untrustworthy, a tools/list_changed notification makes the inventory
        # stale. Either way the registry stops serving this generation.
        self.broken = False
        self.stale = False
        self._call_lock = asyncio.Lock()
        self._stderr: _StderrTail | None = None
        self._stderr_secrets: tuple[str, ...] = ()
        self._stderr_disclosable = True
        self._diagnostic_private_values: tuple[str, ...] = ()
        self._close_requested = asyncio.Event()
        self._lifecycle: asyncio.Task[None] | None = None
        # Set by open() before it cancels the lifecycle: a CancelledError in
        # the lifecycle is then the caller's, not the SDK's cancel scope.
        self._caller_cancelled = False

    @property
    def startup_timeout(self) -> float:
        return _seconds(self.config.get("startupTimeoutMs"), _DEFAULT_STARTUP_TIMEOUT)

    @property
    def call_timeout(self) -> float:
        return _seconds(self.config.get("callTimeoutMs"), _DEFAULT_CALL_TIMEOUT)

    async def open(self) -> None:
        if self._lifecycle is not None:
            raise RuntimeError("MCP generation has already started")
        ready = asyncio.get_running_loop().create_future()
        lifecycle = self._lifecycle = asyncio.create_task(self._run_lifecycle(ready))
        try:
            await asyncio.shield(ready)
        except BaseException as exc:
            # Whatever cancelled this open (the caller, the host, loop
            # shutdown), the lifecycle's own cancellation is caller-driven
            # from now on: the SDK's internal cancel scope must not be
            # mistaken for it.
            self._caller_cancelled = True
            if ready.done():
                self._close_requested.set()
            else:
                # Nobody will ever await `ready`: cancel it so the lifecycle
                # cannot leave an unretrieved exception on it.
                ready.cancel()
                lifecycle.cancel()
            # Reap the lifecycle before propagating, across *repeated*
            # cancellation. A single `await asyncio.shield(lifecycle)` is not
            # enough: a second interrupt (the KeyboardInterrupt storm) lands
            # during this cleanup, is swallowed below, and the bare `raise`
            # would leave the lifecycle task orphaned — still running its
            # `finally` (anyio `aclose`, a blocking `_stderr.close()` join) on
            # the only loop thread and contaminating every later cell. The
            # lifecycle is bounded by its startup/shutdown deadlines, so this
            # wait always terminates.
            while not lifecycle.done():
                try:
                    await asyncio.shield(lifecycle)
                except asyncio.CancelledError:
                    continue
                except BaseException:
                    break
            if lifecycle.done() and not lifecycle.cancelled():
                lifecycle.exception()  # mark retrieved; never "never retrieved"
            raise exc

    async def _on_message(self, message: Any) -> None:
        """SDK callback: server notifications and transport-level faults."""
        if isinstance(message, Exception):
            # The transport failed: the session must not keep serving from cache.
            self.broken = True
            return
        from mcp import types

        if isinstance(message, types.ToolListChangedNotification):
            # The inventory changed: the next use rediscovers it.
            self.stale = True

    async def _run_lifecycle(self, ready: asyncio.Future[None]) -> None:
        startup_failure: Exception | None = None
        try:
            try:
                async with asyncio.timeout(self.startup_timeout):
                    read, write = await self._open_transport()
                    from mcp import ClientSession

                    self.session = await self.stack.enter_async_context(
                        ClientSession(
                            read,
                            write,
                            read_timeout_seconds=self.call_timeout,
                            message_handler=self._on_message,
                        )
                    )
                    try:
                        await self.session.initialize()
                        await self.discover()
                    except Exception as exc:
                        # Every startup failure is redacted, HTTP included and
                        # exception groups included: the SDK may echo the URL,
                        # headers or env values.
                        startup_failure = exc
                    if startup_failure is None and self._stderr is not None:
                        self._stderr.stop_capture()
            except BaseException as exc:
                if not ready.done():
                    if isinstance(exc, asyncio.CancelledError) and self._sdk_cancelled():
                        # The SDK's task group cancelled startup on its own
                        # (a transport fault), not the caller: report a
                        # redacted startup failure with the stderr tail
                        # instead of a bare cancellation the agent would read
                        # as its own.
                        ready.set_exception(self._startup_error(exc))
                    elif isinstance(exc, asyncio.CancelledError):
                        ready.cancel()
                    elif isinstance(exc, Exception):
                        # Every startup failure is redacted, HTTP included and
                        # exception groups included: the SDK may echo the URL,
                        # headers or env values. A transport that fails to
                        # open is a startup failure like any other.
                        ready.set_exception(self._startup_error(exc))
                    else:
                        # KeyboardInterrupt/SystemExit: never wrapped.
                        ready.set_exception(exc)
                return

            if startup_failure is not None:
                if not ready.done():
                    ready.set_exception(self._startup_error(startup_failure))
                return

            if not ready.done():
                ready.set_result(None)
            await self._close_requested.wait()
        finally:
            closed = False
            try:
                try:
                    async with asyncio.timeout(_STACK_CLOSE_TIMEOUT):
                        await self.stack.aclose()
                    closed = True
                except TimeoutError:
                    # Never claim a teardown that did not complete. The host
                    # kills only the kernel pid, so an MCP child left behind
                    # by a wedged transport survives: say so honestly.
                    _warn(
                        f"MCP server '{self.server}' did not close within "
                        f"{_STACK_CLOSE_TIMEOUT:g}s; its child process may survive this kernel"
                    )
            finally:
                if self._stderr is not None:
                    self._stderr.close()
                # Only what actually closed is marked closed; a timed-out
                # teardown must stay visible to the registry.
                self.closed = closed

    def _startup_error(self, exc: BaseException) -> McpStartupError:
        kind = self.config.get("type")
        # Configuration values are private even when the failing step never
        # reached the transport-specific redaction setup (a spawn failure, an
        # unsupported transport): always redact them, plus the cwd.
        private_values = tuple(
            dict.fromkeys(
                self._diagnostic_private_values + _private_config_values(self.config) + (os.getcwd(),)
            )
        )
        if self._stderr_disclosable:
            original = _sanitize_diagnostic(
                f"{type(exc).__name__}: {exc}",
                self._stderr_secrets,
                private_values,
                byte_limit=1024,
            ) or type(exc).__name__
        else:
            original = f"{type(exc).__name__}: details omitted for safe redaction"
        stderr = (
            self._stderr.tail(self._stderr_secrets, private_values)
            if self._stderr is not None and self._stderr_disclosable
            else ""
        )
        detail = f" Stderr tail:\n{stderr}" if stderr else ""
        return McpStartupError(f"MCP {kind} server failed during startup ({original}).{detail}")

    def _sdk_cancelled(self) -> bool:
        """Whether the in-flight cancellation came from the SDK, not the caller.

        open() marks every caller-driven cancellation of the lifecycle. A
        CancelledError backed by a real cancel request and no such mark is the
        SDK's shielded task group winding the transport down; a bare
        CancelledError raise (no cancel request) keeps propagating as before.
        """
        if self._caller_cancelled:
            return False
        task = asyncio.current_task()
        return task is not None and task.cancelling() > 0

    async def _open_transport(self):
        kind = self.config.get("type")
        if kind == "http":
            return await self._open_http()
        if kind == "stdio":
            return await self._open_stdio()
        raise ValueError(f"MCP server '{self.server}' has unsupported transport {kind!r}")

    async def _open_http(self):
        url = self.config.get("url")
        if not isinstance(url, str) or not url:
            raise ValueError(f"MCP server '{self.server}' requires a URL")
        _require_secure_url(url)
        headers = await _headers(self.server, self.config)
        # Startup diagnostics are redacted the same way for HTTP as for stdio:
        # the resolved bearer and the configured values never reach the agent.
        self._stderr_disclosable = not any(0 < len(value) < 4 for value in headers.values())
        self._stderr_secrets = tuple(
            sorted({value for value in headers.values() if len(value) >= 4}, key=len, reverse=True)
        )
        self._diagnostic_private_values = _private_config_values(self.config) + (os.getcwd(),)
        streams = await _open_http_transport(
            self.stack,
            _resolve_streamable_http(),
            url,
            headers,
            max(300.0, self.call_timeout + 30.0),
        )
        if not isinstance(streams, (tuple, list)) or len(streams) < 2:
            raise RuntimeError(f"MCP HTTP transport for '{self.server}' returned no read/write streams")
        return streams[0], streams[1]

    async def _open_stdio(self):
        from mcp import StdioServerParameters
        from mcp.client.stdio import stdio_client

        command = self.config.get("command")
        args = self.config.get("args", [])
        cwd = self.config.get("cwd")
        if not isinstance(command, str) or not command or not _strings(args):
            raise ValueError(f"MCP server '{self.server}' requires command and string args")
        if cwd is not None and not isinstance(cwd, str):
            raise ValueError(f"MCP server '{self.server}' cwd must be a string")
        env = _stdio_env(self.config)
        configured_values = _configured_stdio_values(self.config, env)
        self._stderr_disclosable = not any(0 < len(value) < 4 for value in configured_values)
        self._stderr_secrets = tuple(
            sorted({value for value in configured_values if len(value) >= 4}, key=len, reverse=True)
        )
        self._diagnostic_private_values = _private_config_values(self.config) + (os.getcwd(),)
        self._stderr = _StderrTail()
        params = StdioServerParameters(command=command, args=args, cwd=cwd, env=env)
        # stdio_client owns the spawned process and exposes no pid: the kernel
        # cannot kill a survivor itself. Its teardown is internally bounded and
        # the shutdown budget above outlasts it; a child that survives even its
        # SIGKILL escalation is out of reach (documented, not silently claimed).
        return await self.stack.enter_async_context(stdio_client(params, errlog=self._stderr))

    async def discover(self) -> None:
        """Fetch the complete tool inventory, following tools/list cursors.

        Raises McpDiscoveryError when pagination cannot complete honestly — a
        repeated or malformed continuation cursor, or more pages than allowed —
        so a partial inventory is never published as if complete.
        """
        tools: dict[str, dict[str, Any]] = {}
        cursors: set[str] = set()
        cursor: str | None = None
        pages = 0
        while True:
            response = await self._list_tools_page(cursor)
            pages += 1
            for tool in getattr(response, "tools", None) or []:
                name = getattr(tool, "name", None)
                if not isinstance(name, str):
                    continue
                tools[name] = _tool_row(tool)
            cursor = getattr(response, "next_cursor", None)
            if cursor is None:
                cursor = getattr(response, "nextCursor", None)
            if cursor is None:
                break
            if not isinstance(cursor, str) or not cursor:
                raise McpDiscoveryError(
                    f"MCP server '{self.server}' returned a malformed tools/list pagination cursor"
                )
            if cursor in cursors:
                raise McpDiscoveryError(
                    f"MCP server '{self.server}' repeated a tools/list pagination cursor; "
                    "its tool inventory cannot be completed"
                )
            if pages >= _MAX_TOOL_PAGES:
                raise McpDiscoveryError(
                    f"MCP server '{self.server}' paginated tools/list beyond {_MAX_TOOL_PAGES} pages; "
                    "refusing to publish a partial tool inventory"
                )
            cursors.add(cursor)
        self.tools = tools

    async def _list_tools_page(self, cursor: str | None) -> Any:
        if cursor is None:
            return await self.session.list_tools()
        from mcp.types import PaginatedRequestParams

        return await self.session.list_tools(params=PaginatedRequestParams(cursor=cursor))

    def allows(self, tool: str) -> bool:
        enabled = self.config.get("enabledTools")
        disabled = self.config.get("disabledTools")
        if isinstance(enabled, list) and tool not in enabled:
            return False
        return not (isinstance(disabled, list) and tool in disabled)

    async def call(self, tool: str, arguments: dict[str, Any]) -> Any:
        if not self.allows(tool):
            raise PermissionError(f"MCP tool '{tool}' is disabled for server '{self.server}'")
        if tool not in self.tools:
            raise KeyError(f"MCP server '{self.server}' has no tool '{tool}'")
        async with self._call_lock:
            if self.closed:
                raise RuntimeError(f"MCP server '{self.server}' is closed")
            async with asyncio.timeout(self.call_timeout):
                result = await self.session.call_tool(tool, arguments)
        return _parse_result(result)

    async def close(self) -> None:
        lifecycle = self._lifecycle
        if lifecycle is None:
            if not self.closed:
                async with self._call_lock:
                    if not self.closed:
                        await self.stack.aclose()
                        if self._stderr is not None:
                            self._stderr.close()
                        self.closed = True
            return
        if self.closed:
            return
        async with self._call_lock:
            if self.closed:
                return
            self._close_requested.set()
            try:
                async with asyncio.timeout(_GENERATION_SHUTDOWN_TIMEOUT):
                    await asyncio.shield(lifecycle)
            except TimeoutError:
                # The deadline expired while the lifecycle was still running:
                # cancel it instead of leaving it detached on the loop.
                lifecycle.cancel()
                raise
            except asyncio.CancelledError:
                if self.closed:
                    return
                if lifecycle.cancelled():
                    # A previous close timed out and abandoned it: not the
                    # caller's cancellation.
                    raise RuntimeError(f"MCP server '{self.server}' close was abandoned") from None
                raise
            except Exception as exc:
                # A terminal lifecycle error must not make a generation that
                # did close look unclosable (reload would fail for nothing).
                if not self.closed:
                    raise
                _warn(f"MCP server '{self.server}' closed with an error: {type(exc).__name__}")
            if not self.closed:
                raise RuntimeError(f"MCP server '{self.server}' did not close")


class _Registry:
    def __init__(self):
        self._owner_loop: asyncio.AbstractEventLoop | None = None
        self._generations: dict[str, _Generation] = {}
        self._locks: dict[str, asyncio.Lock] = {}
        self._operations: set[asyncio.Task[Any]] = set()
        self._state = "open"
        self._shutdown_task: asyncio.Task[None] | None = None

    def bind_owner(self) -> asyncio.AbstractEventLoop:
        loop = asyncio.get_running_loop()
        if self._owner_loop is None:
            self._owner_loop = loop
        return self._owner_loop

    def _assert_owner(self) -> None:
        loop = asyncio.get_running_loop()
        if self._owner_loop is None:
            self._owner_loop = loop
        elif loop is not self._owner_loop:
            raise RuntimeError("MCP registry state must only be accessed on its owner loop")

    def _accepting_work(self) -> None:
        self._assert_owner()
        if self._state != "open":
            raise RuntimeError(f"MCP registry is {self._state.replace('_', ' ')}")

    async def _tracked(self, operation: Callable[[], Awaitable[_T]]) -> _T:
        self._accepting_work()
        task = asyncio.current_task()
        assert task is not None
        self._operations.add(task)
        try:
            return await operation()
        finally:
            self._operations.discard(task)

    async def get(self, server: str) -> _Generation:
        return await self._tracked(lambda: self._get(server))

    async def _get(self, server: str) -> _Generation:
        self._accepting_work()
        _validate_name(server, "server")
        lock = self._locks.setdefault(server, asyncio.Lock())
        async with lock:
            return await self._get_locked(server)

    async def _get_locked(self, server: str) -> _Generation:
        self._accepting_work()
        current = self._generations.get(server)
        config = await _config(server)
        self._accepting_work()
        # A broken session (transport fault) or a stale inventory
        # (tools/list_changed) is never served from cache: close and reopen.
        if current and current.config == config and not current.closed and not current.broken and not current.stale:
            return current
        if current:
            await current.close()
            if self._generations.get(server) is current:
                self._generations.pop(server, None)
        self._accepting_work()
        generation = _Generation(server, config)
        self._generations[server] = generation
        try:
            await generation.open()
        except BaseException:
            if self._generations.get(server) is generation:
                self._generations.pop(server, None)
            raise
        return generation

    async def tools(self, server: str) -> list[dict[str, Any]]:
        async def operation() -> list[dict[str, Any]]:
            generation = await self._get(server)
            return [
                copy.deepcopy(tool) for name, tool in generation.tools.items() if generation.allows(name)
            ]

        return await self._tracked(operation)

    async def search(self, server: str, query: str, limit: int) -> list[dict[str, Any]]:
        async def operation() -> list[dict[str, Any]]:
            generation = await self._get(server)
            return _match_tools(generation, query, limit)

        return await self._tracked(operation)

    async def describe(self, server: str, tool: str) -> dict[str, Any]:
        async def operation() -> dict[str, Any]:
            generation = await self._get(server)
            if tool not in generation.tools:
                raise KeyError(f"MCP server '{server}' has no tool '{tool}'")
            if not generation.allows(tool):
                raise PermissionError(f"MCP tool '{tool}' is disabled for server '{server}'")
            return copy.deepcopy(generation.tools[tool])

        return await self._tracked(operation)

    async def call(self, server: str, tool: str, arguments: dict[str, Any]) -> Any:
        async def operation() -> Any:
            # _get owns the per-server lock only for config/generation setup.
            # Holding it across a (possibly minute-long) tool call would queue
            # list_tools/describe_tool/search_tools/reload behind it and make a
            # healthy server look timed out in the host's connections view.
            generation = await self._get(server)
            try:
                return await generation.call(tool, arguments)
            except Exception as exc:
                if _invalidates_session(exc):
                    await self._invalidate(server, generation, exc)
                raise

        return await self._tracked(operation)

    async def _invalidate(self, server: str, generation: _Generation, exc: BaseException) -> None:
        """Drop a failed session so the next use reopens it instead of failing forever."""
        _warn(f"MCP server '{server}' session failed ({type(exc).__name__}); invalidating")
        try:
            await generation.close()
        except Exception as close_error:
            _warn(f"MCP server '{server}' did not close during invalidation ({type(close_error).__name__})")
        if self._generations.get(server) is generation:
            self._generations.pop(server, None)

    async def reload(self, server: str | None = None) -> None:
        async def operation() -> None:
            names = [server] if server is not None else sorted(set(self._locks) | set(self._generations))
            results = await asyncio.gather(*(self._close_name(name) for name in names), return_exceptions=True)
            for result in results:
                if isinstance(result, BaseException):
                    raise result

        await self._tracked(operation)

    async def _close_name(self, name: str) -> None:
        self._assert_owner()
        lock = self._locks.get(name)
        if lock is None:
            # Never create a lock (and grow _locks forever) for a name that was
            # never opened.
            if name not in self._generations:
                return
            lock = self._locks[name] = asyncio.Lock()
        async with lock:
            generation = self._generations.get(name)
            if generation:
                await generation.close()
                if generation.closed and self._generations.get(name) is generation:
                    self._generations.pop(name, None)

    async def shutdown(self) -> None:
        self._assert_owner()
        if self._state == "shut_down":
            return
        task = self._shutdown_task
        if task is None or task.done():
            self._state = "shutting_down"
            task = asyncio.create_task(self._shutdown_once())
            self._shutdown_task = task
        await asyncio.shield(task)

    async def _shutdown_once(self) -> None:
        self._assert_owner()
        names: list[str] = []
        results: list[Any] = []
        try:
            async with asyncio.timeout(_SHUTDOWN_TIMEOUT):
                operations = list(self._operations)
                for operation in operations:
                    operation.cancel()
                if operations:
                    await asyncio.gather(*operations, return_exceptions=True)
                names = sorted(set(self._locks) | set(self._generations))
                results = await asyncio.gather(
                    *(self._close_name(name) for name in names), return_exceptions=True
                )
        except TimeoutError:
            # Not everything closed inside the host's window. Never claim a
            # clean shutdown; a later shutdown() retries (the task is done).
            self._state = "shutdown_failed"
            _warn(f"MCP shutdown exceeded {_SHUTDOWN_TIMEOUT:g}s; some servers may still be running")
            raise
        failures: dict[str, BaseException] = {
            name: result for name, result in zip(names, results) if isinstance(result, BaseException)
        }
        # A generation still cached after its close returned did not close:
        # never claim a clean shutdown over it.
        for name in names:
            if name in self._generations:
                failures.setdefault(name, RuntimeError("still open"))
        for name, failure in failures.items():
            _warn(f"MCP server '{name}' did not close cleanly ({type(failure).__name__})")
        if failures:
            self._state = "shutdown_failed"
            raise RuntimeError(f"{len(failures)} MCP server(s) did not close cleanly")
        self._state = "shut_down"


_registry = _Registry()


async def _dispatch(
    operation: Callable[[], Awaitable[_T]], *, timeout: float | None = None
) -> _T:
    current = asyncio.get_running_loop()
    owner = _registry.bind_owner()
    if current is owner:
        # An explicit deadline (reload, shutdown) must hold on the owner loop
        # too, not only cross-loop. Without one, the operation's own deadlines
        # (startup/call timeouts) are the bound.
        if timeout is None:
            return await operation()
        async with asyncio.timeout(timeout):
            return await operation()
    if owner.is_closed() or not owner.is_running():
        raise RuntimeError("MCP owner loop is unavailable")

    owner_task: asyncio.Task[Any] | None = None

    async def runner() -> _T:
        nonlocal owner_task
        owner_task = asyncio.current_task()
        return await operation()

    coroutine = runner()
    try:
        submitted = asyncio.run_coroutine_threadsafe(coroutine, owner)
    except BaseException:
        coroutine.close()
        raise RuntimeError("Could not schedule work on the MCP owner loop") from None
    wrapped = asyncio.wrap_future(submitted)

    async def wait_for_owner() -> _T:
        # No timeout kwarg on asyncio.wait: the owner's own deadlines remain the
        # primary bound for in-loop callers. The enclosing asyncio.timeout is
        # the cross-loop backstop for a wedged owner loop.
        done, _ = await asyncio.wait({wrapped})
        if not done:
            raise RuntimeError("Timed out waiting for the MCP owner loop")
        return await wrapped

    deadline: asyncio.Timeout | None = None
    try:
        # Cross-loop work needs its own bound: the owner loop may be wedged.
        async with asyncio.timeout(_DEFAULT_DISPATCH_TIMEOUT if timeout is None else timeout) as deadline:
            return await wait_for_owner()
    except TimeoutError:
        if deadline is None or not deadline.expired():
            # The operation's own deadline (startup, call, shutdown), not the
            # dispatch backstop: propagate it intact and do not cancel work
            # that already finished with that error.
            raise
        _cancel_owner_work(owner, owner_task, submitted)
        raise RuntimeError("Timed out waiting for the MCP owner loop") from None
    finally:
        if not wrapped.done():
            wrapped.cancel()
            # External cancellation of the caller must not leave orphaned work
            # running on the owner loop either.
            _cancel_owner_work(owner, owner_task, submitted)


def _cancel_owner_work(
    owner: asyncio.AbstractEventLoop,
    owner_task: asyncio.Task[Any] | None,
    submitted: asyncio.Future[Any],
) -> None:
    """Cancelling the cross-loop future alone can leave the owner task running."""
    submitted.cancel()
    if owner_task is not None and not owner_task.done() and not owner.is_closed():
        try:
            owner.call_soon_threadsafe(owner_task.cancel)
        except RuntimeError:  # owner loop closed between the check and the call
            pass


async def list_tools(server: str) -> list[dict[str, Any]]:
    return await _dispatch(lambda: _registry.tools(server))


async def status(servers: list[str], timeout_ms: float) -> list[dict[str, Any]]:
    """Per-server tool listing for the host's MCP connections view.

    At most ``_MAX_STATUS_SERVERS`` servers are listed, with bounded concurrency
    (and a bounded per-server and overall deadline); a server that fails or
    times out reports a redacted, fixed error instead of failing the whole
    request. Opening a not-yet-connected server is intended: the view exists to
    show what each connection offers.
    """
    timeout = min(max(timeout_ms, 1.0), _STATUS_TIMEOUT_CAP_SECONDS * 1000) / 1000.0
    loop = asyncio.get_running_loop()
    overall_deadline = loop.time() + _STATUS_OVERALL_TIMEOUT
    capacity = asyncio.Semaphore(_MAX_STATUS_SERVERS)

    async def _one(server: str) -> dict[str, Any]:
        async with capacity:
            budget = min(timeout, overall_deadline - loop.time())
            if budget <= 0:
                # Queued behind earlier servers past the request deadline: do
                # not open another connection just to report the timeout.
                return {
                    "server": server,
                    "tools": None,
                    "error": _bounded_error(TimeoutError()),
                }
            try:
                tools = await asyncio.wait_for(list_tools(server), budget)
            except Exception as exc:  # noqa: BLE001 - one broken server reports alone
                # CancelledError is deliberately not caught: cancellation of
                # the whole status request must propagate to its caller.
                return {"server": server, "tools": None, "error": _bounded_error(exc)}
            return {
                "server": server,
                "tools": [
                    {
                        "name": tool.get("name"),
                        "description": (tool.get("description") or "")[:_STATUS_MAX_DESCRIPTION],
                    }
                    for tool in tools[:_STATUS_MAX_TOOLS]
                ],
                "error": None,
            }

    return list(await asyncio.gather(*(_one(server) for server in servers[:_MAX_STATUS_SERVERS])))


async def call_tool(server: str, tool: str, arguments: dict[str, Any] | None = None) -> Any:
    _validate_name(tool, "tool")
    if arguments is not None and not isinstance(arguments, dict):
        raise TypeError("arguments must be a dict or None")
    return await _dispatch(lambda: _registry.call(server, tool, arguments or {}))


async def reload(server: str | None = None) -> None:
    if server is not None:
        _validate_name(server, "server")
    await _dispatch(lambda: _registry.reload(server), timeout=_SHUTDOWN_TIMEOUT)


async def close() -> None:
    await _dispatch(_registry.shutdown, timeout=_SHUTDOWN_TIMEOUT)


# -- discovery / inventory surface ---------------------------------------------


async def list_connections() -> list[dict[str, Any]]:
    """The user's current MCP connections (host-owned records, no secrets).

    Each entry carries at least ``connectionId``; other fields are host-defined
    (label, service, status, account). ``connectionId`` is the name
    ``list_tools``/``call_tool`` accept.
    """
    result = await _host_inventory("mcp.list_connections", {})
    connections = _inventory_entries(result, "connections")
    for entry in connections:
        connection_id = entry.get("connectionId")
        if not isinstance(connection_id, str) or not connection_id:
            raise RuntimeError("MCP connection inventory from the host is malformed")
    return [_sanitize_inventory_entry(entry) for entry in connections]


async def search_tools(
    query: str,
    connection_id: str | None = None,
    limit: int = _DEFAULT_TOOL_SEARCH_LIMIT,
) -> dict[str, Any]:
    """Search live tool names/descriptions and report the search scope.

    With ``connection_id`` only that connection is searched and its errors
    propagate. Without it, at most ``_MAX_TOOL_SEARCH_SERVERS`` connections the
    host reports as connected are searched in host order; per-connection
    failures are reported as fixed, redaction-safe summaries, not raised.

    Returns ``{"tools": [{connectionId, name, description}, ...], "searched":
    [connectionId, ...], "unavailable": [{connectionId, error}, ...],
    "truncated": bool}``. ``truncated`` means matches or servers may remain —
    narrow the query or search a specific connection.
    """
    if not isinstance(query, str) or not query.strip():
        raise TypeError("query must be a non-empty string")
    _validate_limit(limit, "limit", _MAX_TOOL_SEARCH_LIMIT)
    needle = query.strip()
    if connection_id is not None:
        _validate_name(connection_id, "connection")
        tools = await _dispatch(lambda: _registry.search(connection_id, needle, limit))
        return {"tools": tools, "searched": [connection_id], "unavailable": [], "truncated": len(tools) >= limit}
    candidates = [
        entry["connectionId"]
        for entry in await list_connections()
        if entry.get("status") == "connected"
    ]
    scoped = candidates[:_MAX_TOOL_SEARCH_SERVERS]
    tools: list[dict[str, Any]] = []
    searched: list[str] = []
    unavailable: list[dict[str, Any]] = []
    index = 0
    timed_out = False
    try:
        async with asyncio.timeout(_TOOL_SEARCH_TIMEOUT):
            while index < len(scoped):
                connection = scoped[index]
                try:
                    found = await _dispatch(lambda cid=connection: _registry.search(cid, needle, limit))
                except Exception as exc:
                    unavailable.append({"connectionId": connection, "error": _bounded_error(exc)})
                    index += 1
                    continue
                searched.append(connection)
                if len(tools) < limit:
                    tools.extend(found[: limit - len(tools)])
                index += 1
    except TimeoutError:
        # The whole walk ran out of time: report what was not searched instead
        # of stretching the request to one call timeout per server.
        timed_out = True
        for connection in scoped[index:]:
            unavailable.append({"connectionId": connection, "error": _bounded_error(TimeoutError())})
    truncated = len(tools) >= limit or len(candidates) > len(scoped) or timed_out
    return {"tools": tools, "searched": searched, "unavailable": unavailable, "truncated": truncated}


async def describe_tool(connection_id: str, tool: str) -> dict[str, Any]:
    """One live tool's ``{"name", "description", "inputSchema"}``.

    Raises ``KeyError`` when the tool or connection is unknown and
    ``PermissionError`` when policy (``enabledTools``/``disabledTools``)
    excludes the tool. Schemas pass through unmodified.
    """
    _validate_name(connection_id, "connection")
    _validate_name(tool, "tool")
    return await _dispatch(lambda: _registry.describe(connection_id, tool))


async def _host_inventory(request_type: str, payload: dict[str, Any]) -> dict[str, Any]:
    outcome: str | None = None
    try:
        async with asyncio.timeout(_INVENTORY_TIMEOUT):
            result = await host_request(request_type, payload)
    except TimeoutError:
        outcome = "timed out"
    except Exception:
        outcome = "failed"
    if outcome is not None:
        # Raised outside the handler so the original exception is not chained:
        # arbitrary host/bridge error text (which can embed credential-bearing
        # URLs, query strings, headers and HTTP bodies) is never echoed, and
        # not even reachable through __cause__/__context__.
        raise RuntimeError(f"MCP {request_type} request {outcome}")
    if not isinstance(result, dict):
        raise RuntimeError(f"MCP {request_type} returned a malformed response")
    return result


def _inventory_entries(result: dict[str, Any], key: str) -> list[dict[str, Any]]:
    entries = result.get(key)
    if not isinstance(entries, list) or not all(isinstance(entry, dict) for entry in entries):
        raise RuntimeError(f"MCP {key} inventory from the host is malformed")
    return entries


def _sanitize_inventory_entry(entry: dict[str, Any]) -> dict[str, Any]:
    """Copy one inventory entry, dropping secret-looking keys defensively.

    The host must already whitelist safe metadata; this is a second line of
    defense for catalog and connection records only. Never applied to live tool
    schemas or tool results.
    """
    cleaned: dict[str, Any] = {}
    for key, value in entry.items():
        if isinstance(key, str) and _SECRET_KEY_PATTERN.search(key):
            continue
        cleaned[key] = _sanitize_inventory_value(value)
    return cleaned


def _sanitize_inventory_value(value: Any) -> Any:
    if isinstance(value, dict):
        return _sanitize_inventory_entry(value)
    if isinstance(value, list):
        return [_sanitize_inventory_value(item) for item in value]
    return value


def _match_tools(generation: _Generation, query: str, limit: int) -> list[dict[str, Any]]:
    needle = query.lower()
    matches: list[dict[str, Any]] = []
    for name, tool in generation.tools.items():
        if not generation.allows(name):
            continue
        haystack = f"{name}\n{tool.get('description') or ''}".lower()
        if needle not in haystack:
            continue
        matches.append(
            {"connectionId": generation.server, "name": name, "description": tool.get("description") or ""}
        )
        if len(matches) >= limit:
            break
    return matches


_SEARCH_FAILURE_HINTS: tuple[tuple[type[BaseException], str], ...] = (
    (McpCredentialsUnavailable, "credentials for this connection are not available; the user must connect it"),
    (McpStartupError, "the MCP server failed during startup"),
    (KeyError, "the connection or tool is not declared"),
    (PermissionError, "policy excludes this connection or tool"),
    (TimeoutError, "opening or querying the connection timed out"),
)


def _bounded_error(exc: BaseException) -> str:
    """A fixed, redaction-safe summary of one connection's search failure.

    Raw exception text can embed credential-bearing URLs and HTTP bodies, so
    only the exception type name and a fixed hint are ever surfaced.
    """
    hint = "the connection could not be opened or searched"
    for failure_type, message in _SEARCH_FAILURE_HINTS:
        if isinstance(exc, failure_type):
            hint = message
            break
    return f"{type(exc).__name__}: {hint}"


def _invalidates_session(exc: BaseException) -> bool:
    """Whether a failed call means the cached session can no longer be trusted.

    Permission/key/tool errors are the server answering normally; anything
    else (transport faults, a wedged call timeout, protocol errors) may have
    left the session unusable, and reopening is cheaper than a poisoned cache.
    """
    return not isinstance(exc, (PermissionError, KeyError, McpToolError))



def _validate_limit(value: Any, label: str, maximum: int) -> None:
    if isinstance(value, bool) or not isinstance(value, int) or not 1 <= value <= maximum:
        raise ValueError(f"{label} must be an integer between 1 and {maximum}")


def _validate_name(value: str, label: str) -> None:
    if not isinstance(value, str) or not value:
        raise TypeError(f"{label} must be a non-empty string")


async def _config(server: str) -> dict[str, Any]:
    failed = False
    try:
        async with asyncio.timeout(_DEFAULT_STARTUP_TIMEOUT):
            config = await host_request("mcp.config", {"server": server})
    except Exception:
        failed = True
    if failed:
        # Raised outside the handler so the host/bridge error text (which can
        # embed credential-bearing URLs, headers or bodies) is not chained into
        # the traceback the model sees.
        raise RuntimeError(f"Could not load MCP configuration for '{server}'")
    if not isinstance(config, dict):
        # A malformed host reply is an error, never an AttributeError on .get.
        raise RuntimeError(f"MCP configuration for '{server}' from the host is malformed")
    if not config:
        raise KeyError(f"MCP server '{server}' is not declared in user settings")
    if config.get("enabled") is False:
        raise RuntimeError(f"MCP server '{server}' is disabled")
    if config.get("type") == "http":
        config = dict(config)
        if config.get("credentialSource") != "acp":
            config["_authIdentity"] = await _auth_identity(server, config)
    return config


def _bound_auth(provider: str, config: dict[str, Any]) -> dict[str, Any] | None:
    """The stored credential, only when bound to this exact endpoint: a token
    that is unbound or bound elsewhere (login finished after a retarget) must
    never be attached — re-login is required. Exact match: both strings come
    from the same settings entry, so any difference means the entry changed."""
    cred = _read_auth(provider)
    if cred is None:
        return None
    endpoint = cred.get("endpoint")
    if not isinstance(endpoint, str) or endpoint != str(config.get("url", "")):
        return None
    return cred


def _usable_stored_token(server: str, config: dict[str, Any]) -> str:
    """The endpoint-bound stored bearer, only while it is still fresh.

    One policy for both ``_auth_identity`` and ``_headers``: no credential
    refresh exists anymore (mcp.refresh removed), so an expired credential is
    simply unavailable and the caller fails closed.
    """
    cred = _bound_auth(f"mcp:{server}", config) or {}
    expires = cred.get("expires")
    if isinstance(expires, (int, float)) and expires <= time.time() * 1000 + _EXPIRY_SKEW_MS:
        return ""
    return _resolve_config_value(str(cred.get("access") or cred.get("key") or ""))


def _credentials_unavailable(server: str) -> McpCredentialsUnavailable:
    return McpCredentialsUnavailable(
        f"MCP credentials for '{server}' are not available. Ask the user to connect it "
        f"in Settings > MCP; do not ask them to set environment variables."
    )


async def _auth_identity(server: str, config: dict[str, Any]) -> str:
    if config.get("credentialSource") == "static-token":
        # A pasted static token has no refresh concept: it either resolves from
        # the bound stored credential or the connection fails closed.
        token = _static_token(server, config)
        if not token:
            raise _credentials_unavailable(server)
        return hashlib.sha256(token.encode()).hexdigest()
    env_name = config.get("bearerTokenEnvVar")
    token = os.environ.get(env_name, "").strip() if isinstance(env_name, str) else ""
    if config.get("oauth") is True and not token:
        token = _usable_stored_token(server, config)
    if not token:
        if config.get("oauth") is True or env_name:
            raise _credentials_unavailable(server)
        return "anonymous"
    return hashlib.sha256(token.encode()).hexdigest()


def _static_token(server: str, config: dict[str, Any]) -> str:
    """The pasted static token for a ``static-token`` connection.

    Only the endpoint-BOUND stored credential counts (``_bound_auth``): a token
    pasted for another endpoint never attaches here. The bearer is a literal
    pasted value — never resolved as an env-var name or a ``!command``.
    """
    cred = _bound_auth(f"mcp:{server}", config)
    bearer = (cred or {}).get("bearer")
    if not isinstance(bearer, str):
        return ""
    return bearer.strip()


async def _headers(server: str, config: dict[str, Any]) -> dict[str, str]:
    raw = config.get("headers", {})
    if not isinstance(raw, dict) or not all(isinstance(k, str) and isinstance(v, str) for k, v in raw.items()):
        raise ValueError("MCP HTTP headers must contain strings")
    url = config.get("url")
    if isinstance(url, str) and url:
        _require_secure_url(url)
    headers = dict(raw)
    if config.get("credentialSource") == "acp":
        return headers
    if config.get("credentialSource") == "static-token":
        token = _static_token(server, config)
        if not token:
            raise _credentials_unavailable(server)
        return _bearer_headers(headers, token)
    env_name = config.get("bearerTokenEnvVar")
    token = os.environ.get(env_name, "").strip() if isinstance(env_name, str) else ""
    if config.get("oauth") is True and not token:
        token = _usable_stored_token(server, config)
    if token:
        headers = _bearer_headers(headers, token)
    elif config.get("oauth") is True or env_name:
        raise _credentials_unavailable(server)
    return headers


def _stdio_env(config: dict[str, Any]) -> dict[str, str]:
    env = {key: value for key in _SAFE_ENV if (value := os.environ.get(key)) is not None}
    raw = config.get("env", {})
    if not isinstance(raw, dict):
        raise ValueError("MCP stdio env must be an object")
    if config.get("credentialSource") == "acp":
        if not all(isinstance(key, str) and isinstance(value, str) for key, value in raw.items()):
            raise ValueError("ACP MCP stdio env must contain string values")
        env.update(raw)
        return env
    for key, reference in raw.items():
        if not isinstance(key, str) or not isinstance(reference, dict) or set(reference) != {"env"}:
            raise ValueError("MCP stdio env values must use {\"env\": \"NAME\"} references")
        source = reference["env"]
        if not isinstance(source, str) or source not in os.environ:
            raise ValueError(f"MCP stdio environment reference for '{key}' is unavailable")
        env[key] = os.environ[source]
    return env


def _configured_stdio_values(config: dict[str, Any], env: dict[str, str]) -> tuple[str, ...]:
    """Return configured (not ordinarily inherited) env values for this generation."""
    raw = config.get("env", {})
    if not isinstance(raw, dict):
        return ()
    return tuple(env[key] for key in raw if isinstance(key, str) and key in env)


def _private_config_values(config: dict[str, Any]) -> tuple[str, ...]:
    """Strings an SDK exception must not echo from connection configuration."""
    values: set[str] = set()

    def collect(value: Any) -> None:
        if isinstance(value, str):
            if value:
                values.add(value)
        elif isinstance(value, dict):
            for key, item in value.items():
                collect(key)
                collect(item)
        elif isinstance(value, list):
            for item in value:
                collect(item)

    for key in ("command", "args", "cwd", "url", "headers", "env", "bearerTokenEnvVar"):
        collect(config.get(key))
    return tuple(sorted(values, key=len, reverse=True))


def _sanitize_diagnostic(
    value: str,
    secrets: tuple[str, ...],
    private_values: tuple[str, ...] = (),
    *,
    byte_limit: int = _STDERR_BYTE_LIMIT,
) -> str:
    value = _ANSI_ESCAPE.sub("", value.replace("\r\n", "\n").replace("\r", "\n").replace("\t", " "))
    value = _CONTROL_CHAR.sub("", value)
    for secret in secrets:
        value = value.replace(secret, "[REDACTED]")
    for private in private_values:
        if len(private) >= 4:
            value = value.replace(private, "[REDACTED]")
        else:
            value = re.sub(rf"(?<!\w){re.escape(private)}(?!\w)", "[REDACTED]", value)
    lines = [line.strip() for line in value.splitlines() if line.strip()][-_STDERR_LINE_LIMIT:]
    value = "\n".join(lines)
    encoded = value.encode("utf-8", errors="replace")
    if len(encoded) > byte_limit:
        value = encoded[-byte_limit:].decode("utf-8", errors="ignore")
    return value.strip()


def _seconds(value: Any, default: float) -> float:
    if value is None:
        return default
    if isinstance(value, bool) or not isinstance(value, (int, float)) or value <= 0:
        raise ValueError("MCP timeouts must be positive milliseconds")
    seconds = value / 1000
    if seconds > _MAX_TIMEOUT_SECONDS:
        raise ValueError(f"MCP timeouts must be at most {_MAX_TIMEOUT_SECONDS:g} seconds")
    return seconds


def _strings(value: Any) -> bool:
    return isinstance(value, list) and all(isinstance(item, str) for item in value)
