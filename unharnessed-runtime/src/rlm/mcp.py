"""Kernel-owned generic MCP client registry.

Two surfaces, one module:

- Dispatch: ``list_tools(connection)`` / ``call_tool(connection, tool, arguments)``
  open a configured MCP server (host-resolved via ``mcp.config``), discover its
  tools, and call them. Adding a service is data, not a new Python module.
- Discovery: ``list_connections`` (the user's connections), ``search_tools`` /
  ``describe_tool`` (live tool metadata). Inventory calls are bounded and never
  return credentials; live tool schemas and results pass through, bounded by
  explicit size limits so one server cannot exhaust the kernel's memory.
"""

from __future__ import annotations

import asyncio
import copy
import hashlib
import io
import os
import re
import threading
from contextlib import AsyncExitStack, nullcontext
from collections.abc import Awaitable, Callable
from typing import Any, TypeVar

from . import host_request
from .mcp_base import (
    McpDiscoveryError,
    McpToolError,
    _MAX_TOOL_PAGES,
    _bearer_headers,
    _collect_tools,
    _open_http_transport,
    _parse_result,
    _require_secure_url,
    _resolve_streamable_http,
    _tool_row,
)

__all__ = [
    "McpCredentialsUnavailable",
    "McpDiscoveryError",
    "McpStartupError",
    "McpToolError",
    "call_tool",
    "close",
    "describe_tool",
    "list_connections",
    "list_tools",
    "search_tools",
]

_DEFAULT_STARTUP_TIMEOUT = 20.0
_DEFAULT_CALL_TIMEOUT = 60.0
# Host-supplied timeouts must stay finite even when a config asks for days.
_MAX_TIMEOUT_SECONDS = 300.0
# Cross-loop dispatches need their own bound: the owner loop may be wedged.
_DEFAULT_DISPATCH_TIMEOUT = _DEFAULT_CALL_TIMEOUT
# The host kills the kernel at KERNEL_SHUTDOWN_TIMEOUT_MS (5s). close() dispatches
# with _SHUTDOWN_TIMEOUT + 1s, so _SHUTDOWN_TIMEOUT must stay strictly below 4s.
_SHUTDOWN_TIMEOUT = 3.0
# Per-generation teardown: a shared deadline for waiting on an in-flight call and
# for the SDK stack close. The SDK's own graceful shutdown waits 2s for the child
# to exit after stdin closes, so the budget covers that common case.
_TEARDOWN_TIMEOUT = 2.0
# After the shutdown deadline, how long to join the lifecycles it started
# before handing the loop back (still inside the dispatch deadline above).
_LIFECYCLE_JOIN_TIMEOUT = 0.5
_T = TypeVar("_T")
_STDERR_BYTE_LIMIT = 8 * 1024
_STDERR_LINE_LIMIT = 40
# Unix-only fork: TEMP/TMP stay because cross-platform tools honor them on
# Unix too; the Windows-only SystemRoot/WINDIR are gone.
_SAFE_ENV = ("HOME", "PATH", "TMPDIR", "TEMP", "TMP")
_ANSI_ESCAPE = re.compile(r"\x1b(?:\[[0-?]*[ -/]*[@-~]|\][^\x07]*(?:\x07|\x1b\\)?)")
_CONTROL_CHAR = re.compile(r"[\x00-\x08\x0b\x0c\x0e-\x1f\x7f-\x9f]")
# Host-backed inventory requests are interactive-sized, not tool-call-sized.
_INVENTORY_TIMEOUT = 15.0
_DEFAULT_TOOL_SEARCH_LIMIT = 20
_MAX_TOOL_SEARCH_LIMIT = 50
_MAX_TOOL_SEARCH_SERVERS = 8
# The unscoped search opens servers one by one; its whole loop stays bounded.
_TOOL_SEARCH_TIMEOUT = 15.0
# Defensive only: the host must already whitelist safe metadata in inventory
# entries. Never applied to live tool schemas or results — argument names there
# are server-defined and legitimately credential-like.
_SECRET_KEY_PATTERN = re.compile(r"token|secret|password|credential|authorization|api[_-]?key|private[_-]?key", re.I)


class McpStartupError(RuntimeError):
    """An MCP server failed while completing the MCP startup handshake."""


class McpCredentialsUnavailable(RuntimeError):
    """Raised when a configured connection has no usable credentials.

    The user must configure the connection (server entry and credentials)
    first."""


class _McpServerDisabled(RuntimeError):
    """The server entry is explicitly disabled in settings (a permanent state)."""


class _StderrTail(io.TextIOBase):
    """A pipe-backed, bounded stderr tail that is safe for subprocess writers."""

    def __init__(self) -> None:
        self._read_fd, self._write_fd = os.pipe()
        self._buffer = bytearray()
        # Two locks: _lock guards the captured tail (writer vs drain thread),
        # _fd_lock guards the write fd's lifecycle. They stay separate so a
        # blocked pipe write can never deadlock the drain thread (which needs
        # _lock to append): the drain keeps reading while the write waits.
        self._lock = threading.Lock()
        self._fd_lock = threading.Lock()
        self._capture = True
        self._pipe_closed = False
        self._reader = threading.Thread(target=self._drain, name="mcp-stderr-drain", daemon=True)
        self._reader.start()

    def fileno(self) -> int:
        return self._write_fd

    def writable(self) -> bool:
        return True

    def write(self, value: str) -> int:
        data = value.encode("utf-8", errors="replace")
        with self._fd_lock:
            # Held across the write so close() can never close (and the kernel
            # reuse) the fd underneath a concurrent SDK stderr write.
            if self._pipe_closed:
                return len(value)
            written = os.write(self._write_fd, data)
        if written < len(data):
            # A short pipe write is a partial diagnostic: never claim more.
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
                        # Keep whole lines only: a byte-trimmed line can hold
                        # half a secret, which whole-value redaction would miss.
                        cut = self._buffer.find(b"\n")
                        if cut < 0:
                            self._buffer.clear()
                        else:
                            del self._buffer[: cut + 1]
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
        # Non-blocking: closing the write end gives the drain thread EOF, and it
        # is a daemon that exits on its own (closing its own read fd). Joining it
        # here - even from a worker thread - would let a slow reader hold
        # teardown for up to the join timeout.
        with self._fd_lock:
            if self._pipe_closed:
                return
            self._pipe_closed = True
            os.close(self._write_fd)
        super().close()


class _Generation:
    def __init__(self, server: str, config: dict[str, Any]):
        self.server = server
        self.config = config
        self.stack = AsyncExitStack()
        self.session: Any = None
        self.tools: dict[str, dict[str, Any]] = {}
        self.closed = False
        # Set synchronously when close() starts: the transport may still be
        # tearing down long after the awaiting caller was cancelled, so neither
        # the registry nor a tool call may hand this generation out again.
        self.closing = False
        # Set by the session's message handler when its transport faults or the
        # server's tool list changes: the cached inventory can no longer be
        # trusted, so the generation is never reused.
        self.dead = False
        self._call_lock = asyncio.Lock()
        self._stderr: _StderrTail | None = None
        self._stderr_secrets: tuple[str, ...] = ()
        self._stderr_disclosable = True
        self._diagnostic_private_values: tuple[str, ...] = ()
        self._close_requested = asyncio.Event()
        self._lifecycle: asyncio.Task[None] | None = None

    @property
    def startup_timeout(self) -> float:
        return _seconds(self.config.get("startupTimeoutMs"), _DEFAULT_STARTUP_TIMEOUT)

    @property
    def call_timeout(self) -> float:
        return _seconds(self.config.get("callTimeoutMs"), _DEFAULT_CALL_TIMEOUT)

    async def open(self) -> None:
        if self._lifecycle is not None:
            raise RuntimeError("MCP generation has already started")
        loop = asyncio.get_running_loop()
        ready = loop.create_future()
        lifecycle = self._lifecycle = asyncio.create_task(self._run_lifecycle(ready))
        try:
            await asyncio.shield(ready)
        except BaseException as exc:
            if ready.done():
                self._close_requested.set()
            else:
                lifecycle.cancel()
            # Reap the lifecycle before propagating, across *repeated*
            # cancellation. A single `await asyncio.shield(lifecycle)` is not
            # enough: a second interrupt (the KeyboardInterrupt storm) lands
            # during this cleanup, is swallowed below, and the bare `raise`
            # would leave the lifecycle task orphaned - still running its
            # `finally` (anyio `aclose`, the stderr drain) on the only loop
            # thread and contaminating every later cell. The deadline below
            # keeps even a teardown that never yields from wedging the cell.
            deadline = (
                loop.time() + self.startup_timeout + _TEARDOWN_TIMEOUT + _LIFECYCLE_JOIN_TIMEOUT
            )
            while not lifecycle.done():
                remaining = deadline - loop.time()
                if remaining <= 0:
                    break
                try:
                    await asyncio.wait({lifecycle}, timeout=remaining)
                except asyncio.CancelledError:
                    continue
            if lifecycle.done() and not lifecycle.cancelled():
                lifecycle.exception()  # mark retrieved; never "never retrieved"
            if ready.done() and not ready.cancelled():
                ready.exception()  # mark retrieved; never "never retrieved"
            raise exc

    async def _run_lifecycle(self, ready: asyncio.Future[None]) -> None:
        startup_failure: Exception | None = None
        try:
            try:
                async with asyncio.timeout(self.startup_timeout):
                    read, write = await self._open_transport()
                    from mcp import ClientSession

                    self.session = await self.stack.enter_async_context(
                        # No per-read cap: the handshake and tools/list are
                        # bounded by the startup deadline above, and a tool
                        # call by its own timeout. read_timeout_seconds would
                        # also cut the handshake and discovery short.
                        ClientSession(
                            read,
                            write,
                            read_timeout_seconds=None,
                            message_handler=self._on_session_message,
                        )
                    )
                    await self.session.initialize()
                    await self.discover()
                    if self._stderr is not None:
                        self._stderr.stop_capture()
            except asyncio.CancelledError as exc:
                if not ready.done():
                    ready.set_exception(exc)
                return
            except Exception as exc:
                # ExceptionGroups are formatted (and their stderr tail shown)
                # by _startup_error like any other failure.
                startup_failure = exc
            except BaseException as exc:
                if not ready.done():
                    ready.set_exception(exc)
                return

            if startup_failure is not None:
                if not ready.done():
                    if self._stderr is None and self.config.get("type") != "http":
                        # A stdio config error before the spawn: our own text.
                        ready.set_exception(startup_failure)
                    else:
                        ready.set_exception(self._startup_error(startup_failure))
                return

            ready.set_result(None)
            await self._close_requested.wait()
        finally:
            try:
                await self._teardown()
            finally:
                if self._stderr is not None:
                    await asyncio.to_thread(self._stderr.close)
                self.closed = True

    async def _on_session_message(self, message: Any) -> None:
        """Mark this generation dead when its session can no longer be trusted.

        The SDK delivers transport-level exceptions and server notifications
        here. A transport fault, or a tool-list-changed notification (the
        cached inventory is stale), means the next use must open a fresh
        generation instead of reusing this one.
        """
        if isinstance(message, Exception):
            self.dead = True
            return
        from mcp.types import ToolListChangedNotification

        if isinstance(message, ToolListChangedNotification):
            self.dead = True

    async def _teardown(self) -> None:
        """Close the SDK stack without ever cancelling its shutdown.

        ``asyncio.timeout`` around ``stack.aclose()`` cancels the SDK's
        shutdown before it can even signal the child: the SDK's own shield is
        an anyio shield, which a native task.cancel() bypasses. The close must
        also stay in this task - the one that entered the anyio contexts - as
        anyio cancel scopes are task-local and exiting them from another task
        raises. So aclose() runs here uncancelled, and the *callers* bound
        their wait on this task instead (close()/wait paths, shutdown's
        overall deadline): a stuck close delays nobody past those limits.
        """
        # Wait for an in-flight call before tearing down its session, but only
        # for so long: a wedged call must not hold teardown forever.
        loop = asyncio.get_running_loop()
        try:
            async with asyncio.timeout_at(loop.time() + _TEARDOWN_TIMEOUT):
                await self._call_lock.acquire()
        except TimeoutError:
            pass
        else:
            self._call_lock.release()
        await self.stack.aclose()

    def _startup_error(self, exc: BaseException) -> McpStartupError:
        """A redacted, bounded startup diagnostic for this generation.

        stdio servers explain themselves with their stderr tail; HTTP
        transports have no stderr, so only the sanitized exception text is
        shown - never the raw SDK/httpx error, which can embed the URL,
        headers and bearer.
        """
        if self._stderr_disclosable:
            original = _sanitize_diagnostic(
                _exception_text(exc),
                self._stderr_secrets,
                self._diagnostic_private_values,
                byte_limit=1024,
            ) or type(exc).__name__
        else:
            original = f"{type(exc).__name__}: details omitted for safe redaction"
        stderr = (
            self._stderr.tail(self._stderr_secrets, self._diagnostic_private_values)
            if self._stderr is not None and self._stderr_disclosable
            else ""
        )
        detail = f" Stderr tail:\n{stderr}" if stderr else ""
        transport = "stdio" if self._stderr is not None else "HTTP"
        return McpStartupError(f"MCP {transport} server failed during startup ({original}).{detail}")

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
        # HTTP failures have no stderr tail: their diagnostic must redact the
        # same connection values (plus the resolved bearer) instead.
        token = _bearer_token(self.config)
        self._diagnostic_private_values = _private_config_values(self.config) + (
            (token,) if token else ()
        )
        # A short bearer cannot be redacted reliably from arbitrary text.
        self._stderr_disclosable = not (0 < len(token) < 4)
        headers = await _headers(self.server, self.config)
        streams = await _open_http_transport(
            self.stack,
            _resolve_streamable_http(),
            url,
            headers,
            max(300.0, self.call_timeout + 30.0),
        )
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
        return await self.stack.enter_async_context(stdio_client(params, errlog=self._stderr))

    async def discover(self) -> None:
        """Fetch the complete tool inventory, following tools/list cursors.

        Raises McpDiscoveryError when pagination cannot complete honestly - a
        repeated or malformed continuation cursor, a duplicate tool name, or
        more pages than allowed - so a partial inventory is never published as
        if complete.
        """
        discovered = await _collect_tools(self.session, self.server, max_pages=_MAX_TOOL_PAGES)
        self.tools = {tool.name: _tool_row(tool) for tool in discovered}

    def allows(self, tool: str) -> bool:
        enabled = self.config.get("enabledTools")
        disabled = self.config.get("disabledTools")
        if isinstance(enabled, list) and tool not in enabled:
            return False
        return not (isinstance(disabled, list) and tool in disabled)

    async def call(self, tool: str, arguments: dict[str, Any]) -> Any:
        if self.closing or self.closed:
            raise RuntimeError(f"MCP server '{self.server}' is shutting down")
        # Existence first, like describe: an unknown tool is a KeyError even
        # when a policy filter would also exclude it.
        if tool not in self.tools:
            raise KeyError(f"MCP server '{self.server}' has no tool '{tool}'")
        if not self.allows(tool):
            raise PermissionError(f"MCP tool '{tool}' is disabled for server '{self.server}'")
        # One deadline covers both the lock wait and the call itself.
        async with asyncio.timeout(self.call_timeout):
            async with self._call_lock:
                # close() may have started while this call waited for the
                # lock: never start work on a generation being torn down.
                if self.closing or self.closed:
                    raise RuntimeError(f"MCP server '{self.server}' is shutting down")
                result = await self.session.call_tool(tool, arguments)
        return _parse_result(result)

    async def close(self) -> None:
        """Request teardown and wait for it, without letting cancellation skip it.

        ``closing`` is set synchronously, so even a cancelled wait leaves the
        generation permanently unusable and unregistered. Teardown waits
        (bounded) for an in-flight call's lock before unmounting the session,
        and never cancels the SDK's own shutdown.
        """
        self.closing = True
        lifecycle = self._lifecycle
        if lifecycle is None:
            if not self.closed:
                try:
                    await self._teardown()
                finally:
                    if self._stderr is not None:
                        await asyncio.to_thread(self._stderr.close)
                    self.closed = True
            return
        if self.closed:
            return
        self._close_requested.set()
        await asyncio.shield(lifecycle)


def _session_failure(exc: BaseException) -> bool:
    """Whether ``exc`` means the MCP session/transport is unusable.

    Only connection-level failures qualify: retrying a tool or policy error
    would duplicate a call that did reach the server.
    """
    try:
        from mcp import MCPError
        from mcp.types import CONNECTION_CLOSED, INVALID_REQUEST
    except ImportError:
        return False
    if isinstance(exc, MCPError):
        return exc.code in (CONNECTION_CLOSED, INVALID_REQUEST)
    if isinstance(exc, (PermissionError, TimeoutError)):
        # OSError subtypes, but these are policy/call-deadline outcomes: a
        # retry could duplicate a call that reached the server.
        return False
    try:
        from anyio import BrokenResourceError, ClosedResourceError
    except ImportError:
        return isinstance(exc, OSError)
    return isinstance(exc, (ClosedResourceError, BrokenResourceError, OSError))


class _Registry:
    def __init__(self):
        self._owner_loop: asyncio.AbstractEventLoop | None = None
        self._generations: dict[str, _Generation] = {}
        self._locks: dict[str, asyncio.Lock] = {}
        self._operations: set[asyncio.Task[Any]] = set()
        self._state = "open"
        self._shutdown_task: asyncio.Task[None] | None = None

    def bind_owner(self) -> asyncio.AbstractEventLoop:
        """The loop that serves this registry, binding it on first use.

        A live owner is preferred; a closed one (its ``asyncio.run`` returned)
        is replaced by the caller's loop instead of wedging every later call.
        """
        loop = asyncio.get_running_loop()
        owner = self._owner_loop
        if owner is None or owner.is_closed():
            self._owner_loop = loop
            return loop
        return owner

    def _assert_owner(self) -> None:
        loop = asyncio.get_running_loop()
        owner = self._owner_loop
        if owner is None or owner.is_closed():
            self._owner_loop = loop
        elif loop is not owner:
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
        """The live generation for ``server``, opened or replaced as needed.

        This is the dispatch surface's entry point; tests drive it through
        ``_get_locked`` (the per-server-locked seam) rather than the network.
        """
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
        try:
            config = await _config(server)
        except (KeyError, McpCredentialsUnavailable, _McpServerDisabled):
            # A deterministic config failure (server no longer declared,
            # disabled, or credentials unavailable): its cached generation
            # (with any live subprocess/session) must not stay open until
            # shutdown. Transient failures (bridge RuntimeError/TimeoutError)
            # preserve the cache.
            if current:
                # Unregister before awaiting teardown: a cancelled wait must
                # not leave a half-closed generation reachable by _get_locked.
                if self._generations.get(server) is current:
                    self._generations.pop(server, None)
                try:
                    await self._close_bounded(current)
                except Exception:
                    # A teardown failure must not mask the config error that
                    # explains why the generation is being dropped.
                    pass
            raise
        self._accepting_work()
        if (
            current
            and current.config == config
            and not current.closed
            and not current.closing
            and not current.dead
        ):
            return current
        if current:
            if self._generations.get(server) is current:
                self._generations.pop(server, None)
            # Bounded: one server's slow teardown must not hold the per-server
            # lock (or the new generation) hostage. close() shields the
            # lifecycle, so this abandons the wait, not the teardown.
            await self._close_bounded(current)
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
            # list_tools/describe_tool/search_tools behind it and make a
            # healthy server look timed out in the host's connections view.
            generation = await self._get(server)
            try:
                return await generation.call(tool, arguments)
            except asyncio.CancelledError:
                raise
            except Exception as exc:
                if not _session_failure(exc):
                    raise
                # The session is gone (a 404 "Session terminated", a stdio
                # crash, a broken transport): evict it and retry exactly once
                # on a fresh generation. A second failure propagates.
                await self._discard(server, generation)
                return await (await self._get(server)).call(tool, arguments)

        return await self._tracked(operation)

    async def _discard(self, server: str, generation: _Generation) -> None:
        """Evict a dead generation under the per-server lock, then close it."""
        self._assert_owner()
        generation.dead = True
        lock = self._locks.setdefault(server, asyncio.Lock())
        async with lock:
            if self._generations.get(server) is generation:
                self._generations.pop(server, None)
            try:
                await self._close_bounded(generation)
            except Exception:
                # A teardown failure must not mask the transport error that
                # made the retry necessary.
                pass

    async def _close_bounded(self, generation: _Generation) -> None:
        """Close one generation within the teardown budget, never longer.

        close() shields its lifecycle wait, so a timeout abandons the wait -
        not the teardown - and a slow server cannot hold the per-server lock.
        """
        try:
            async with asyncio.timeout(_TEARDOWN_TIMEOUT + _LIFECYCLE_JOIN_TIMEOUT):
                await generation.close()
        except TimeoutError:
            pass

    async def _close_name(self, name: str) -> None:
        self._assert_owner()
        lock = self._locks.setdefault(name, asyncio.Lock())
        async with lock:
            generation = self._generations.pop(name, None)
            if generation:
                await self._close_bounded(generation)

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
        lifecycles = [
            lifecycle
            for generation in self._generations.values()
            if (lifecycle := getattr(generation, "_lifecycle", None)) is not None
        ]
        try:
            async with asyncio.timeout(_SHUTDOWN_TIMEOUT):
                operations = list(self._operations)
                for operation in operations:
                    operation.cancel()
                if operations:
                    await asyncio.gather(*operations, return_exceptions=True)
                names = set(self._locks) | set(self._generations)
                # The teardown budget stays strictly inside the shutdown
                # budget so there is room left to reap the lifecycles below.
                async with asyncio.timeout(_TEARDOWN_TIMEOUT):
                    await asyncio.gather(
                        *(self._close_name(name) for name in names), return_exceptions=True
                    )
        finally:
            # Terminal even on timeout: no later caller may think the registry
            # can still open a server.
            self._state = "shut_down"
            pending = [lifecycle for lifecycle in lifecycles if not lifecycle.done()]
            if pending:
                # close() shields its lifecycle wait: a timed-out teardown
                # leaves the tasks running. Join them (bounded) so the loop is
                # not closed with MCP subprocesses still attached.
                done, _ = await asyncio.wait(pending, timeout=_LIFECYCLE_JOIN_TIMEOUT)
                for lifecycle in done:
                    if not lifecycle.cancelled():
                        lifecycle.exception()  # mark retrieved; never "never retrieved"


_registry = _Registry()


async def _dispatch(
    operation: Callable[[], Awaitable[_T]], *, timeout: float | None = _DEFAULT_DISPATCH_TIMEOUT
) -> _T:
    current = asyncio.get_running_loop()
    owner = _registry.bind_owner()
    if current is owner:
        return await operation()
    if not owner.is_running():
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

    try:
        async with nullcontext() if timeout is None else asyncio.timeout(timeout):
            # No timeout kwarg on asyncio.wait: the owner's own deadlines remain
            # the primary bound for in-loop callers. The enclosing
            # asyncio.timeout is the cross-loop backstop for a wedged owner.
            await asyncio.wait({wrapped})
            return await wrapped
    except TimeoutError:
        if wrapped.done():
            # The operation itself finished - often raising TimeoutError: its
            # own result/exception wins over the dispatch deadline.
            return await wrapped
        raise RuntimeError("Timed out waiting for the MCP owner loop") from None
    finally:
        # Covers both the dispatch deadline above and external cancellation of
        # the caller: neither may leave orphaned work running on the owner.
        if not wrapped.done():
            wrapped.cancel()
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
    """The server's policy-allowed tools as isolated copies.

    Each row always has ``name``, ``description`` and ``inputSchema``;
    ``outputSchema``, ``title`` and ``annotations`` are present when the
    server provides them.
    """
    return await _dispatch(lambda: _registry.tools(server))


async def call_tool(server: str, tool: str, arguments: dict[str, Any] | None = None) -> Any:
    """Call one tool on a server and return its parsed result.

    Raises ``KeyError`` for an unknown tool, ``PermissionError`` when policy
    excludes it, and ``McpToolError`` when the server flags the result as an
    error.
    """
    _validate_name(tool, "tool")
    if arguments is not None and not isinstance(arguments, dict):
        raise TypeError("arguments must be a dict or None")
    return await _dispatch(lambda: _registry.call(server, tool, arguments or {}))


async def close() -> None:
    """Shut the registry down: running work is cancelled and later work is rejected."""
    await _dispatch(_registry.shutdown, timeout=_SHUTDOWN_TIMEOUT + 1)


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
        # Older hosts reported a bearer-authenticated HTTP connection as
        # "pending" (there is no login flow to complete), so it is still
        # accepted here; current hosts report it "connected".
        if entry.get("status") in ("connected", "pending")
    ]
    scoped = candidates[:_MAX_TOOL_SEARCH_SERVERS]
    tools: list[dict[str, Any]] = []
    searched: list[str] = []
    unavailable: list[dict[str, Any]] = []
    timed_out = False
    try:
        async with asyncio.timeout(_TOOL_SEARCH_TIMEOUT):
            for connection in scoped:
                if len(tools) >= limit:
                    # Do not open the remaining servers for nothing.
                    break
                try:
                    found = await _dispatch(lambda cid=connection: _registry.search(cid, needle, limit))
                except Exception as exc:
                    unavailable.append({"connectionId": connection, "error": _bounded_error(exc)})
                    continue
                searched.append(connection)
                tools.extend(found[: limit - len(tools)])
    except TimeoutError:
        timed_out = True
    if timed_out:
        reported = {entry["connectionId"] for entry in unavailable}
        for connection in scoped:
            if connection not in searched and connection not in reported:
                # In flight or never reached: both were cut off by the deadline.
                unavailable.append(
                    {"connectionId": connection, "error": _bounded_error(TimeoutError())}
                )
    truncated = len(tools) >= limit or len(candidates) > len(scoped) or timed_out
    return {"tools": tools, "searched": searched, "unavailable": unavailable, "truncated": truncated}


async def describe_tool(connection_id: str, tool: str) -> dict[str, Any]:
    """One live tool's metadata (``name``/``description``/``inputSchema``).

    ``outputSchema``, ``title`` and ``annotations`` are included when the
    server provides them. Raises ``KeyError`` when the tool or connection is
    unknown and ``PermissionError`` when policy (``enabledTools``/
    ``disabledTools``) excludes the tool. Schemas pass through bounded, not
    rewritten.
    """
    _validate_name(connection_id, "connection")
    _validate_name(tool, "tool")
    return await _dispatch(lambda: _registry.describe(connection_id, tool))


async def _host_inventory(request_type: str, payload: dict[str, Any]) -> dict[str, Any]:
    outcome: str | None = None
    result: Any = None
    try:
        # Host requests must run on the owner loop like every other registry
        # access; the enclosing deadline (not a second dispatch deadline) is
        # what bounds a wedged owner here.
        async with asyncio.timeout(_INVENTORY_TIMEOUT):
            result = await _dispatch(lambda: host_request(request_type, payload), timeout=None)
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
    defense for inventory entries only. Never applied to live tool schemas or
    tool results.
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


def _validate_limit(value: Any, label: str, maximum: int) -> None:
    if isinstance(value, bool) or not isinstance(value, int) or not 1 <= value <= maximum:
        raise ValueError(f"{label} must be an integer between 1 and {maximum}")


def _validate_name(value: str, label: str) -> None:
    if not isinstance(value, str) or not value:
        raise TypeError(f"{label} must be a non-empty string")


async def _config(server: str) -> dict[str, Any]:
    config: Any = None
    failed = False
    try:
        async with asyncio.timeout(_DEFAULT_STARTUP_TIMEOUT):
            config = await host_request("mcp.config", {"server": server})
    except Exception:
        failed = True
    if failed:
        # Raised outside the handler so the bridge's raw error text (which can
        # embed credential-bearing URLs, headers and bodies) is not reachable
        # through __cause__/__context__ either.
        raise RuntimeError(f"Could not load MCP configuration for '{server}'")
    if not config:
        raise KeyError(f"MCP server '{server}' is not declared in user settings")
    if config.get("enabled") is False:
        raise _McpServerDisabled(f"MCP server '{server}' is disabled")
    if config.get("type") == "http":
        config = dict(config)
        if config.get("credentialSource") != "acp":
            config["_authIdentity"] = _auth_identity(server, config)
    return config


def _credentials_unavailable(
    server: str, config: dict[str, Any] | None = None
) -> McpCredentialsUnavailable:
    env_name = (config or {}).get("bearerTokenEnvVar")
    if isinstance(env_name, str) and env_name:
        hint = f"Ask the user to set the {env_name} environment variable."
    elif (config or {}).get("oauth") is True:
        hint = (
            "This server is configured for OAuth, but no OAuth credential can be stored "
            "(the login flow was removed) and `unharnessed mcp add` cannot provide one. "
            "Configure a bearer token environment variable or literal headers instead."
        )
    else:
        hint = "Ask the user to add or configure the server with `unharnessed mcp add` (or in settings)."
    return McpCredentialsUnavailable(f"MCP credentials for '{server}' are not available. {hint}")


def _bearer_token(config: dict[str, Any]) -> str:
    """The bearer for this server, or ``""`` when the connection is anonymous.

    ``bearerTokenEnvVar`` is the only credential source (matching the host's
    ``is_authed`` gate): an unset, empty-named or empty-valued variable means no
    bearer. One resolution feeds both the auth identity and the request headers.
    """
    env_name = config.get("bearerTokenEnvVar")
    if not isinstance(env_name, str) or not env_name:
        return ""
    return os.environ.get(env_name, "").strip()


def _auth_identity(server: str, config: dict[str, Any]) -> str:
    token = _bearer_token(config)
    if not token:
        if config.get("oauth") is True or config.get("bearerTokenEnvVar"):
            raise _credentials_unavailable(server, config)
        return "anonymous"
    return hashlib.sha256(token.encode()).hexdigest()


async def _headers(server: str, config: dict[str, Any]) -> dict[str, str]:
    raw = config.get("headers", {})
    if not isinstance(raw, dict) or not all(isinstance(k, str) and isinstance(v, str) for k, v in raw.items()):
        raise ValueError("MCP HTTP headers must contain strings")
    # The endpoint's https gate belongs to _open_http (the only caller that
    # dials it), not to header assembly.
    headers = dict(raw)
    if config.get("credentialSource") == "acp":
        return headers
    token = _bearer_token(config)
    if token:
        headers = _bearer_headers(headers, token)
    elif config.get("oauth") is True or config.get("bearerTokenEnvVar"):
        raise _credentials_unavailable(server, config)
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


def _exception_text(exc: BaseException) -> str:
    """One-line, sanitizable text for an exception, flattening groups."""
    if isinstance(exc, BaseExceptionGroup):
        return " | ".join(_exception_text(sub) for sub in exc.exceptions)
    return f"{type(exc).__name__}: {exc}"


def _normalize_diagnostic(value: str) -> str:
    """Flatten one diagnostic string into plain, single-line-ending text."""
    value = value.replace("\r\n", "\n").replace("\r", "\n").replace("\t", " ")
    return _CONTROL_CHAR.sub("", _ANSI_ESCAPE.sub("", value))


def _sanitize_diagnostic(
    value: str,
    secrets: tuple[str, ...],
    private_values: tuple[str, ...] = (),
    *,
    byte_limit: int = _STDERR_BYTE_LIMIT,
) -> str:
    """Normalize, bound, then redact one diagnostic string.

    Truncation happens *before* redaction: cutting afterwards can leave the
    tail half of a secret that no longer matches. The byte cut keeps the newest
    output and drops the first (partial) line; secrets are normalized exactly
    like the text so a tab or escape sequence cannot hide them.
    """
    value = _normalize_diagnostic(value)
    encoded = value.encode("utf-8", errors="replace")
    if len(encoded) > byte_limit:
        value = encoded[-byte_limit:].decode("utf-8", errors="ignore")
        newline = value.find("\n")
        value = value[newline + 1 :] if newline != -1 else ""
    secrets = tuple(filter(None, (_normalize_diagnostic(secret) for secret in secrets)))
    private_values = tuple(
        filter(None, (_normalize_diagnostic(private) for private in private_values))
    )
    for secret in secrets:
        value = value.replace(secret, "[REDACTED]")
    for private in private_values:
        if len(private) >= 4:
            value = value.replace(private, "[REDACTED]")
        else:
            value = re.sub(rf"(?<!\w){re.escape(private)}(?!\w)", "[REDACTED]", value)
    lines = [line.strip() for line in value.splitlines() if line.strip()][-_STDERR_LINE_LIMIT:]
    return "\n".join(lines).strip()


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
