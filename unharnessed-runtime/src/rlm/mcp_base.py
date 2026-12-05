"""Base class for MCP-client integrations exposed in the RLM kernel.

An integration is a Python skill package that subclasses :class:`McpIntegration`,
declares the MCP ``server`` it targets, and is imported in the kernel like any
other skill. Tools are auto-discovered from the server and bound as async
methods, so the agent writes ordinary Python:

    import linear
    issues = await linear.list_issues(team="Engineering")

Credentials live in the host's ``auth.json`` (single store, survives kernel
rebuilds). This module reads that file directly for the common case; on token
expiry it asks the host to refresh via ``rlm.host_request("mcp.refresh", ...)``
and re-reads. Interactive login runs host-side, never here.
"""

from __future__ import annotations

import asyncio
import ipaddress
import json
import os
import time
from contextlib import AsyncExitStack
from pathlib import Path
from typing import Any
from urllib.parse import urlsplit

from . import host_request

__all__ = ["McpIntegration", "McpToolError", "NotEnabled"]

# Stored access tokens are treated as expired this many seconds early so a token
# never dies mid-request. Mirrors the host's refresh buffer.
_EXPIRY_SKEW_SECONDS = 30

# The same skew in milliseconds, for expiry stamps stored in ms.
_EXPIRY_SKEW_MS = _EXPIRY_SKEW_SECONDS * 1000

# A server that accepts the transport and then goes quiet must not wedge the
# agent's Python cell. This bounds initialize/list_tools/call_tool on the
# integration surface, mirroring mcp.py's startup/call deadlines.
_SESSION_TIMEOUT = 60.0

# Plaintext is tolerable for a local or private-network server; a remote bearer
# must not be handed to the public internet in the clear.
_LOOPBACK_HOSTS = frozenset({"localhost", "127.0.0.1", "::1"})


class NotEnabled(RuntimeError):
    """Raised when an integration has no usable credentials.

    The integration is installed but not logged in. The message tells the agent
    how to enable it so it can relay that to the user rather than retrying.
    """

    def __init__(self, server: str):
        self.server = server
        super().__init__(
            f"The '{server}' integration is not enabled: no credentials found. "
            f"Tell the user to run `/mcp login {server}` in Unharnessed to connect it. "
            f"Do not ask them to set environment variables."
        )


class McpToolError(RuntimeError):
    """Raised when an MCP tool call returns a result flagged as an error."""


def _agent_dir() -> Path:
    """Resolve the Unharnessed config dir the same way the rest of the runtime does."""
    raw = (
        os.environ.get("UNHARNESSED_CODING_AGENT_DIR")
        or str(Path.home() / ".unharnessed")
    )
    # resolve() so a relative env override reads auth.json from the right place,
    # not relative to the kernel's cwd.
    return Path(raw).expanduser().resolve()


# Cached auth.json documents, keyed by path. A hit is validated against the
# file's stat identity (mtime, size, inode) — the same check the host's Rust
# `FileAuthStorageBackend` uses — so an external rewrite (atomic rename or
# in-place) misses and re-reads. Without it, every tool call re-read and
# re-parsed the whole document.
_AUTH_CACHE: dict[str, tuple[tuple[int, int, int], dict[str, Any]]] = {}


def _read_auth(provider: str) -> dict[str, Any] | None:
    """Read one credential entry from auth.json. Returns None if absent/unreadable."""
    path = _agent_dir() / "auth.json"
    key = str(path)
    try:
        stat = path.stat()
        identity = (stat.st_mtime_ns, stat.st_size, stat.st_ino)
    except OSError:
        _AUTH_CACHE.pop(key, None)
        return None
    cached = _AUTH_CACHE.get(key)
    if cached is not None and cached[0] == identity:
        data: Any = cached[1]
    else:
        try:
            data = json.loads(path.read_text())
        except (OSError, ValueError):
            _AUTH_CACHE.pop(key, None)
            return None
        if not isinstance(data, dict):
            _AUTH_CACHE.pop(key, None)
            return None
        _AUTH_CACHE[key] = (identity, data)
    if not isinstance(data, dict):
        return None
    cred = data.get(provider)
    return cred if isinstance(cred, dict) else None


def _resolve_config_value(value: str) -> str:
    """Resolve a stored api_key value the way the host does.

    A value may be a literal, an env-var name, or a `!command` indirection. The
    command form can't run safely in the kernel (the host injects those resolved),
    so skip it; otherwise treat the value as an env-var name if set, else literal.
    """
    value = value.strip()
    if not value or value.startswith("!"):
        return ""
    return (os.environ.get(value) or value).strip()


def _bearer_headers(headers: dict[str, str], token: str) -> dict[str, str]:
    """Return headers carrying exactly one Authorization: our own credential.

    Configured headers are copied verbatim, but a differently-cased
    ``authorization`` entry would otherwise travel alongside (and can shadow)
    the real bearer.
    """
    cleaned = {
        key: value
        for key, value in headers.items()
        if not (isinstance(key, str) and key.lower() == "authorization")
    }
    cleaned["Authorization"] = f"Bearer {token}"
    return cleaned


def _allows_plaintext_http(host: str) -> bool:
    """Whether a bearer may travel in cleartext to ``host``.

    Loopback names and addresses, RFC1918 ranges (10/8, 172.16/12, 192.168/16),
    link-local 169.254/16, and the IPv6 loopback/link-local/private ranges are
    all local-network destinations, so the https requirement (which exists to
    protect credentials on the public internet) does not apply. Anything else —
    in particular a global address — and any hostname we cannot classify stays
    https-only, except the explicit loopback names above.
    """
    host = host.lower()
    if host in _LOOPBACK_HOSTS:
        return True
    try:
        address = ipaddress.ip_address(host)
    except ValueError:
        # Not a numeric address (a hostname, or empty): keep the conservative
        # behavior — only the well-known loopback names are allowed in cleartext.
        return False
    return bool(address.is_loopback or address.is_private or address.is_link_local)


def _require_secure_url(url: str) -> None:
    """Reject endpoints that would put a bearer on the wire in cleartext."""
    parsed = urlsplit(url)
    scheme = parsed.scheme.lower()
    if scheme == "https":
        return
    if scheme == "http" and _allows_plaintext_http(parsed.hostname or ""):
        return
    raise ValueError(f"MCP endpoint requires https:// (got {scheme or 'no'} scheme)")


def _resolve_streamable_http():
    """Return an SDK streamable-HTTP transport callable.

    SDK versions vary: some expose ``streamablehttp_client(url, headers=...)``,
    others ``streamable_http_client(url, *, http_client=...)``, and some expose
    both with *different* signatures. Imported lazily so importing an integration
    package never hard-fails when ``mcp`` is absent.
    """
    from mcp.client import streamable_http as mod  # noqa: PLC0415

    for name in ("streamablehttp_client", "streamable_http_client"):
        fn = getattr(mod, name, None)
        if fn is not None:
            return fn
    raise ImportError(
        "the installed `mcp` SDK exposes no streamable-HTTP client; upgrade `mcp`"
    )


def _open_http_transport(
    stack: AsyncExitStack, transport: Any, url: str, headers: dict[str, str], read_timeout: float
) -> Any:
    """Awaitable returning the SDK's (read, write, *rest) streams for ``url``.

    SDK signatures vary: some take headers=, others only http_client=.
    """
    import inspect  # noqa: PLC0415

    if "headers" in inspect.signature(transport).parameters:
        return stack.enter_async_context(transport(url, headers=headers))
    if "http_client" not in inspect.signature(transport).parameters:
        raise RuntimeError(
            f"unsupported mcp streamable-HTTP client signature: {tuple(inspect.signature(transport).parameters)}"
        )
    # This SDK shape requires its companion httpx2 client (the transport calls client.sse()).
    import httpx2  # noqa: PLC0415

    # SDK-factory timeouts; the read cap must outlast the caller's own deadline.
    # No redirects: a redirecting endpoint must not receive the bearer header.
    client = stack.enter_async_context(
        httpx2.AsyncClient(
            headers=headers,
            timeout=httpx2.Timeout(30.0, read=read_timeout),
            follow_redirects=False,
        )
    )

    async def _streams() -> Any:
        return await stack.enter_async_context(transport(url, http_client=await client))

    return _streams()


def _tool_row(tool: Any) -> dict[str, Any]:
    """Normalize one SDK tool into the ``{name, description, inputSchema}`` row."""
    # mcp>=2 exposes the pydantic field input_schema; inputSchema is the wire alias.
    schema = getattr(tool, "input_schema", None)
    if schema is None:
        schema = getattr(tool, "inputSchema", None)
    return {
        "name": tool.name,
        "description": getattr(tool, "description", "") or "",
        "inputSchema": schema if isinstance(schema, dict) else {},
    }


class McpIntegration:
    """Subclass and set :attr:`server` (and :attr:`url` for remote servers).

    Tools are discovered on first use and bound as async methods via
    ``__getattr__``; ``await self.call_tool(name, args)`` is the explicit escape
    hatch and the hook for hand-written typed wrappers.
    """

    #: Credential / config key for this integration (matches the auth.json entry
    #: ``mcp:<server>`` and the mcpServers settings key).
    server: str = ""

    #: Remote MCP endpoint. Required unless a subclass overrides ``_open_streams``.
    url: str | None = None

    #: Optional env var holding a static bearer token (used instead of auth.json OAuth).
    bearer_token_env: str | None = None

    def __init__(self) -> None:
        if not self.server:
            raise ValueError(f"{type(self).__name__} must set a non-empty `server`")
        self._tools: dict[str, Any] | None = None
        self._lock = asyncio.Lock()

    # -- credentials --------------------------------------------------------

    @property
    def _provider_id(self) -> str:
        return f"mcp:{self.server}"

    def _token(self) -> str | None:
        """Current usable bearer token, or None if missing/expired (needs refresh).

        A static bearer-token env var wins (matches the host's `isAuthed` check);
        otherwise read auth.json. OAuth tokens are only returned while still fresh.
        """
        if self.bearer_token_env:
            env_token = os.environ.get(self.bearer_token_env, "").strip()
            if env_token:
                return env_token
        cred = _read_auth(self._provider_id)
        if cred is None:
            return None
        if cred.get("type") == "api_key":
            return _resolve_config_value(str(cred.get("key") or "")) or None
        # OAuth credential: {access, refresh, expires(ms)}.
        access = str(cred.get("access") or "")
        expires = cred.get("expires")
        fresh = isinstance(expires, (int, float)) and (
            time.time() * 1000 < expires - _EXPIRY_SKEW_MS
        )
        if access and fresh:
            return access
        return None  # signal: needs refresh

    async def _resolve_token(self) -> str:
        token = self._token()
        if token:
            return token
        # Expired or missing-access: ask the host to refresh, then re-validate via
        # _token() (which re-checks expiry) rather than trusting any access value.
        if _read_auth(self._provider_id) is not None:
            refresh_error: Exception | None = None
            try:
                await host_request("mcp.refresh", {"server": self.server})
            except RuntimeError as exc:
                refresh_error = exc
            token = self._token()
            if token:
                return token
            # A refresh that failed (vs. genuinely-absent creds) is a recoverable
            # error; don't mislabel it as "not enabled / re-login".
            if refresh_error is not None:
                raise RuntimeError(
                    f"Failed to refresh credentials for '{self.server}': {refresh_error}"
                ) from refresh_error
        raise NotEnabled(self.server)

    # -- connection ---------------------------------------------------------

    async def _open_session(self, stack: AsyncExitStack):
        """Open an initialized MCP ClientSession bound to ``stack``.

        Override for non-HTTP transports (e.g. stdio). The default connects over
        streamable HTTP to the class ``url`` with a Bearer token from auth.json.

        Never consults user ``mcpServers`` entries: a same-named entry must not
        repoint an authored integration, whose credentials (stored or
        env-sourced) would follow.
        """
        from mcp import ClientSession  # noqa: PLC0415

        if not self.url:
            raise ValueError(
                f"{type(self).__name__} must set `url` or override `_open_session`"
            )
        _require_secure_url(self.url)
        token = await self._resolve_token()
        # Strip every casing of a configured Authorization before attaching the
        # real credential; duplicates on the wire let the wrong one win.
        streams = await _open_http_transport(
            stack, _resolve_streamable_http(), self.url, _bearer_headers({}, token), 300.0
        )
        read, write, *_ = streams
        session = await stack.enter_async_context(
            ClientSession(read, write, read_timeout_seconds=_SESSION_TIMEOUT)
        )
        async with asyncio.timeout(_SESSION_TIMEOUT):
            await session.initialize()
        return session

    # -- tools --------------------------------------------------------------

    async def list_tools(self) -> list[dict[str, Any]]:
        """Return the server's tools as ``[{name, description, inputSchema}]``."""
        await self._ensure_tools()
        return [dict(t) for t in (self._tools or {}).values()]

    async def _ensure_tools(self) -> None:
        if self._tools is not None:
            return
        async with self._lock:
            if self._tools is not None:
                return
            async with AsyncExitStack() as stack:
                session = await self._open_session(stack)
                async with asyncio.timeout(_SESSION_TIMEOUT):
                    resp = await session.list_tools()
                tools: dict[str, Any] = {}
                for t in resp.tools:
                    tools[t.name] = _tool_row(t)
                self._tools = tools

    async def call_tool(self, tool: str, arguments: dict[str, Any] | None = None) -> Any:
        """Call ``tool`` on the server and return its parsed result.

        Opens a fresh session per call: MCP sessions are not safe to hold across
        the kernel's snapshot/restore, and per-call connect keeps this robust to
        idle sessions and token rotation at modest latency cost.
        """
        async with AsyncExitStack() as stack:
            async with asyncio.timeout(_SESSION_TIMEOUT):
                session = await self._open_session(stack)
                result = await session.call_tool(tool, arguments or {})
        return _parse_result(result)

    def __getattr__(self, name: str):
        # Only reached for names not found normally; bind as an async tool call.
        if name.startswith("_"):
            raise AttributeError(name)

        async def _call(**kwargs: Any) -> Any:
            await self._ensure_tools()
            if self._tools is not None and name not in self._tools:
                available = ", ".join(sorted(self._tools)) or "(none)"
                raise AttributeError(
                    f"'{self.server}' has no tool '{name}'. Available: {available}"
                )
            return await self.call_tool(name, kwargs)

        _call.__name__ = name
        _call.__qualname__ = f"{type(self).__name__}.{name}"
        if self._tools and name in self._tools:
            schema = self._tools[name].get("inputSchema") or {}
            desc = self._tools[name].get("description") or ""
            _call.__doc__ = f"{desc}\n\nArguments (JSON Schema):\n{json.dumps(schema, indent=2)}"
        return _call


def _parse_result(result: Any) -> Any:
    """Normalize a CallToolResult into plain Python (structured output preferred).

    Raises McpToolError when the server flags the result as an error, so a failed
    tool call doesn't look like a successful one to the caller.
    """
    texts: list[str] = []
    for block in getattr(result, "content", None) or []:
        text = getattr(block, "text", None)
        if text is not None:
            texts.append(text)
    is_error = getattr(result, "is_error", getattr(result, "isError", False))
    if is_error:
        raise McpToolError("\n".join(texts) or "MCP tool returned an error")

    structured = getattr(result, "structured_content", getattr(result, "structuredContent", None))
    if structured is not None:  # falsy-but-valid payloads ({} / []) are real results
        return structured
    if texts:
        return "\n".join(texts)

    # Non-text content (images, embedded resources): return them as plain dicts
    # rather than the opaque SDK object so callers get usable data.
    blocks = getattr(result, "content", None) or []
    if blocks:
        return [b.model_dump(mode="json") if hasattr(b, "model_dump") else b for b in blocks]
    return result
