"""The REPL's byte scratchpad: ``rlm.stash.put/get/find``.

Bulk text you only need twice is cheaper parked on disk than carried in
context: ``put`` stores it under a key you choose and returns a one-line
tombstone, ``get`` returns the exact bytes, ``find`` greps every parked blob.

This is NOT conversation compaction. The compaction tools are ``compress``,
``decompress``, ``search_context`` and ``acp_status`` (folded ranges of the
conversation, reversible by block id) — the names here are deliberately
different so a call to this module can never look like a fold that succeeded.
"""

from __future__ import annotations

from typing import Any


async def put(key: str, content: str) -> str:
    """Park ``content`` under ``key`` and return the one-line tombstone.

    Thin wrapper over the ``scratchpad.put`` host handler: the bytes live
    host-side (under the session directory) so a later cell, or a restored
    kernel, can still ``get``/``find`` them.
    """
    if not isinstance(key, str) or not key:
        raise TypeError("key must be a non-empty str")
    if not isinstance(content, str):
        raise TypeError(f"content must be a str, got {type(content).__name__}")
    from . import host_request

    result = await host_request("scratchpad.put", {"key": key, "content": content})
    return str(result["placeholder"])


async def get(key: str) -> str:
    """Restore the exact content stored under ``key`` by :func:`put`.

    Raises ``KeyError`` when nothing is stored for ``key`` (the store is
    disk-backed, so this reads the same bytes a previous cell stashed).
    """
    if not isinstance(key, str) or not key:
        raise TypeError("key must be a non-empty str")
    from . import host_request

    result = await host_request("scratchpad.get", {"key": key})
    if not result.get("found"):
        raise KeyError(key)
    return str(result["content"])


async def find(query: str) -> list[dict[str, Any]]:
    """Return every stored blob whose content contains ``query``
    (case-insensitive), each a ``{"key", "chars", "snippet"}`` hit sorted by
    key. An empty query matches nothing.
    """
    if not isinstance(query, str):
        raise TypeError(f"query must be a str, got {type(query).__name__}")
    from . import host_request

    result = await host_request("scratchpad.find", {"query": query})
    return list(result["hits"])
