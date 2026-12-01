"""Tiny rlm-compatible kernel shim for Unharnessed."""

from __future__ import annotations

from typing import Any

from .bash import BashHandle, BashResult, bash, gather


def _parse_host_reply(request_type: str, reply: dict[str, Any]) -> dict[str, Any]:
    status = reply.get("status")
    if status == "ok":
        return reply["result"]
    if status == "error":
        raise RuntimeError(str(reply.get("error") or f"host request {request_type} failed"))
    raise RuntimeError(f"host request {request_type} returned unexpected status: {status!r}")


async def host_request(request_type: str, payload: dict[str, Any] | None = None) -> dict[str, Any]:
    """Send a typed request to the Unharnessed host and await its reply.

    This is the kernel side of the generic host bridge: Python skills call
    ``await host_request("<type>", {...})`` and the TypeScript host dispatches
    on the type. Raises RuntimeError when the host reports an error or when no
    handler for the type is registered in this session.
    """
    if not isinstance(request_type, str) or not request_type:
        raise TypeError("request_type must be a non-empty str")
    if payload is not None and not isinstance(payload, dict):
        raise TypeError(f"payload must be a dict or None, got {type(payload).__name__}")
    from . import repl

    # request_type goes last so a payload "type" key cannot reroute the request.
    reply = await repl.host_request({**(payload or {}), "type": request_type})
    return _parse_host_reply(request_type, reply)


async def compress(key: str, content: str) -> str:
    """Move ``content`` out of live context into the host's disk-backed side
    store under ``key`` and return the tombstone that names the key.

    Thin wrapper over the ``context.compress`` host handler: the bytes live
    host-side (under the session directory) so a later cell, or a restored
    kernel, can still ``decompress``/``search_context`` them.
    """
    if not isinstance(key, str) or not key:
        raise TypeError("key must be a non-empty str")
    if not isinstance(content, str):
        raise TypeError(f"content must be a str, got {type(content).__name__}")
    result = await host_request("context.compress", {"key": key, "content": content})
    return str(result["placeholder"])


async def decompress(key: str) -> str:
    """Restore the exact content stored under ``key`` by :func:`compress`.

    Raises ``KeyError`` when nothing is stored for ``key`` (the side store is
    disk-backed, so this reads the same bytes a previous cell compressed).
    """
    if not isinstance(key, str) or not key:
        raise TypeError("key must be a non-empty str")
    result = await host_request("context.decompress", {"key": key})
    if not result.get("found"):
        raise KeyError(key)
    return str(result["content"])


async def search_context(query: str) -> list[dict[str, Any]]:
    """Return every stored blob whose content contains ``query``
    (case-insensitive), each a ``{"key", "chars", "snippet"}`` hit sorted by
    key. An empty query matches nothing.
    """
    if not isinstance(query, str):
        raise TypeError(f"query must be a str, got {type(query).__name__}")
    result = await host_request("context.search", {"query": query})
    return list(result["hits"])


def emit(data: dict[str, Any]) -> None:
    """Ship one display event (dict of MIME type -> JSON payload) to the host."""
    from . import repl

    repl.emit(data)


class _RlmNamespace:
    """The `rlm.rlm` handle legacy kernel cells import.

    The original RLM surface exposed sub-agent recursion through
    ``rlm.spawn``. Recursion was retired, so the handle stays as a
    compatibility surface: importing it still works, while ``spawn`` raises
    an actionable error instead of leaving old cells with an ImportError
    (or an AttributeError on a missing ``spawn``).
    """

    @staticmethod
    def spawn(*_args: Any, **_kwargs: Any) -> Any:
        raise RuntimeError(
            "rlm.spawn (sub-agents) is no longer supported in Unharnessed"
        )


rlm = _RlmNamespace()

__all__ = [
    "BashHandle",
    "BashResult",
    "McpIntegration",
    "McpToolError",
    "NotEnabled",
    "bash",
    "compress",
    "decompress",
    "emit",
    "gather",
    "host_request",
    "rlm",
    "search_context",
]

# Lazily re-export the MCP base class. Kept lazy so `import rlm` never requires
# the optional `mcp` SDK — only integration packages that subclass it do.
_LAZY_MCP = {"McpIntegration", "McpToolError", "NotEnabled"}


def __getattr__(name: str) -> Any:  # noqa: D401 - module-level lazy attr hook
    if name in _LAZY_MCP:
        from . import mcp_base

        return getattr(mcp_base, name)
    raise AttributeError(f"module {__name__!r} has no attribute {name!r}")
