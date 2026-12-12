"""Base class for MCP-client integrations exposed in the RLM kernel.

An integration is a Python skill package that subclasses :class:`McpIntegration`,
declares the MCP ``server`` it targets, and is imported in the kernel like any
other skill. Tools are auto-discovered from the server and bound as async
methods, so the agent writes ordinary Python:

    import linear
    issues = await linear.list_issues(team="Engineering")

Credentials come from the environment variable a server configures
(``bearerTokenEnvVar``); there is no stored-credential file to read here and no
credential refresh or login flow.
"""

from __future__ import annotations

import asyncio
import copy
import ipaddress
import json
import os
from contextlib import AsyncExitStack
from typing import Any
from urllib.parse import urlsplit

__all__ = ["McpIntegration", "McpToolError", "NotEnabled"]

# A server that accepts the transport and then goes quiet must not wedge the
# agent's Python cell. This bounds initialize/list_tools/call_tool on the
# integration surface, mirroring mcp.py's startup/call deadlines.
_SESSION_TIMEOUT = 60.0

# tools/list pagination: a server that paginates must not wedge discovery.
_MAX_TOOL_PAGES = 25

# Plaintext is tolerable for a local or private-network server; a remote bearer
# must not be handed to the public internet in the clear.
_LOOPBACK_HOSTS = frozenset({"localhost", "127.0.0.1", "::1"})


class NotEnabled(RuntimeError):
    """Raised when an integration has no usable credentials.

    The integration is installed but not configured with a usable credential.
    The message tells the agent how to enable it so it can relay that to the
    user rather than retrying: there is no login flow to complete, and no
    credential store `unharnessed mcp add` could fill for an OAuth server.
    """

    def __init__(self, server: str):
        self.server = server
        super().__init__(
            f"The '{server}' integration is not enabled: no usable credentials. "
            f"If the server declares a bearer token environment variable, tell the user "
            f"to set it; otherwise tell the user to configure the server with "
            f"`unharnessed mcp add` (or in settings). "
            f"`unharnessed mcp add` cannot store an OAuth credential: the OAuth login "
            f"flow was removed."
        )


class McpToolError(RuntimeError):
    """Raised when an MCP tool call returns a result flagged as an error."""


class McpDiscoveryError(RuntimeError):
    """Raised when a server's tools/list pagination cannot complete honestly.

    A repeated or malformed pagination cursor, a duplicate tool name, or more
    pages than allowed means the inventory cannot be trusted - a partial tool
    map is never published as if complete."""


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
    # Userinfo is never a credential source here (the bearer comes from the
    # environment) and the URL can reach logs: name the rule, never the URL.
    if parsed.username or parsed.password:
        raise ValueError("MCP endpoint must not embed credentials")
    scheme = parsed.scheme.lower()
    if scheme == "https":
        return
    if scheme == "http" and _allows_plaintext_http(parsed.hostname or ""):
        return
    raise ValueError(f"MCP endpoint requires https:// (got {scheme or 'no'} scheme)")


def _resolve_streamable_http():
    """Return the SDK's streamable-HTTP transport callable.

    Imported lazily so importing an integration package never hard-fails when
    ``mcp`` is absent.
    """
    from mcp.client.streamable_http import streamable_http_client  # noqa: PLC0415

    return streamable_http_client


def _open_http_transport(
    stack: AsyncExitStack, transport: Any, url: str, headers: dict[str, str], read_timeout: float
) -> Any:
    """Awaitable returning the SDK's (read, write, *rest) streams for ``url``."""
    # The transport needs its companion httpx2 client (it calls client.sse()).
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
    schema = getattr(tool, "input_schema", None)
    return {
        "name": tool.name,
        "description": getattr(tool, "description", "") or "",
        "inputSchema": schema if isinstance(schema, dict) else {},
    }


async def _collect_tools(session: Any, server: str, *, max_pages: int = _MAX_TOOL_PAGES) -> list[Any]:
    """Fetch a complete tools/list inventory, following pagination honestly.

    Returns ``[]`` when the server does not advertise the tools capability.
    Raises :class:`McpDiscoveryError` on a repeated or malformed cursor, a
    duplicate tool name, or more pages than ``max_pages``: a partial inventory
    is never returned as if complete.
    """
    capabilities = getattr(session, "server_capabilities", None)
    if capabilities is not None and getattr(capabilities, "tools", None) is None:
        # A resources-only (or prompts-only) server has no tools to list;
        # asking anyway turns a normal server into a startup error.
        return []
    tools: list[Any] = []
    names: set[str] = set()
    cursors: set[str] = set()
    cursor: str | None = None
    pages = 0
    while True:
        if cursor is None:
            response = await session.list_tools()
        else:
            from mcp.types import PaginatedRequestParams  # noqa: PLC0415

            response = await session.list_tools(params=PaginatedRequestParams(cursor=cursor))
        pages += 1
        # Validate the continuation cursor before trusting this page's payload:
        # a repeated cursor means the same page again, which is more precisely
        # reported as such than as duplicate tools.
        cursor = getattr(response, "next_cursor", None)
        if cursor is not None:
            if not isinstance(cursor, str) or not cursor:
                raise McpDiscoveryError(
                    f"MCP server '{server}' returned a malformed tools/list pagination cursor"
                )
            if cursor in cursors:
                raise McpDiscoveryError(
                    f"MCP server '{server}' repeated a tools/list pagination cursor; "
                    "its tool inventory cannot be completed"
                )
            if pages >= max_pages:
                raise McpDiscoveryError(
                    f"MCP server '{server}' paginated tools/list beyond {max_pages} pages; "
                    "refusing to publish a partial tool inventory"
                )
        for tool in getattr(response, "tools", None) or []:
            name = getattr(tool, "name", None)
            if not isinstance(name, str) or not name:
                continue
            if name in names:
                raise McpDiscoveryError(
                    f"MCP server '{server}' returned duplicate tool '{name}' in tools/list; "
                    "refusing to overwrite it"
                )
            names.add(name)
            tools.append(tool)
        if cursor is None:
            break
        cursors.add(cursor)
    return tools


class McpIntegration:
    """Subclass and set :attr:`server` (and :attr:`url` for remote servers).

    Tools are discovered on first use and bound as async methods via
    ``__getattr__``; ``await self.call_tool(name, args)`` is the explicit escape
    hatch and the hook for hand-written typed wrappers.
    """

    #: Config key for this integration (matches the mcpServers settings key).
    server: str = ""

    #: Remote MCP endpoint. Required unless a subclass overrides ``_open_streams``.
    url: str | None = None

    #: Optional env var holding the bearer token (the only credential source).
    bearer_token_env: str | None = None

    def __init__(self) -> None:
        if not self.server:
            raise ValueError(f"{type(self).__name__} must set a non-empty `server`")
        self._tools: dict[str, Any] | None = None
        self._lock = asyncio.Lock()

    # -- credentials --------------------------------------------------------

    def _token(self) -> str | None:
        """Bearer token from the configured env var, or None when unusable.

        The environment variable is the only credential source (matching the
        host's ``is_authed`` gate); an unset, empty or whitespace value means
        there is no token.
        """
        if not self.bearer_token_env:
            return None
        return os.environ.get(self.bearer_token_env, "").strip() or None

    async def _resolve_token(self) -> str:
        # No credential refresh or login exists: a missing token means the
        # integration is simply not enabled.
        token = self._token()
        if token:
            return token
        raise NotEnabled(self.server)

    # -- connection ---------------------------------------------------------

    async def _open_session(self, stack: AsyncExitStack):
        """Open an initialized MCP ClientSession bound to ``stack``.

        Override for non-HTTP transports (e.g. stdio). The default connects over
        streamable HTTP to the class ``url`` with the bearer token from the
        configured environment variable.

        Never consults user ``mcpServers`` entries: a same-named entry must not
        repoint an authored integration, whose credential (env-sourced) would
        follow.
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
        return [copy.deepcopy(t) for t in (self._tools or {}).values()]

    async def _ensure_tools(self) -> None:
        if self._tools is not None:
            return
        async with self._lock:
            if self._tools is not None:
                return
            async with AsyncExitStack() as stack:
                # One deadline covers connecting *and* listing: a server that
                # accepts the connection then stalls must not wedge the cell.
                async with asyncio.timeout(_SESSION_TIMEOUT):
                    session = await self._open_session(stack)
                    discovered = await _collect_tools(session, self.server, max_pages=_MAX_TOOL_PAGES)
                self._tools = {tool.name: _tool_row(tool) for tool in discovered}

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
    blocks = list(getattr(result, "content", None) or [])
    texts = [block.text for block in blocks if isinstance(getattr(block, "text", None), str)]
    structured = getattr(result, "structured_content", None)
    if getattr(result, "is_error", False):
        details = list(texts)
        if structured is not None:
            details.append(json.dumps(structured, ensure_ascii=False, default=str))
        raise McpToolError("\n".join(details) or "MCP tool returned an error")

    if structured is not None:  # falsy-but-valid payloads ({} / []) are real results
        return structured
    if blocks and len(texts) == len(blocks):
        return "\n".join(texts)

    # Mixed or non-text content (images, embedded resources): return every block
    # as a plain dict rather than silently dropping the non-text ones.
    if blocks:
        return [b.model_dump(mode="json") if hasattr(b, "model_dump") else b for b in blocks]
    return result
