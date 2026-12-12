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


def _check_text(value: str, field: str) -> None:
    """Refuse text that cannot cross the JSON host bridge.

    A lone surrogate encodes as a ``\\udXXX`` JSON escape, which the Rust
    host's serde_json rejects; the request then never gets an answer, and
    host_request has no timeout to give up on it. Failing here keeps the
    kernel alive with a message naming the offending field.
    """
    try:
        value.encode("utf-8")
    except UnicodeEncodeError:
        raise ValueError(f"{field} contains a lone surrogate and cannot cross the host bridge") from None


def _reply_field(request: str, result: Any, name: str, kind: type) -> Any:
    """One validated field of a host reply.

    A malformed reply is a bridge error with a readable message, never a bare
    KeyError/AttributeError inside the cell.
    """
    if type(result) is not dict:
        raise RuntimeError(
            f"host request {request} returned a malformed reply: expected an object, got {type(result).__name__}"
        )
    if name not in result:
        raise RuntimeError(f"host request {request} returned a malformed reply: missing {name!r}")
    value = result[name]
    if type(value) is not kind:
        raise RuntimeError(
            f"host request {request} returned a malformed reply: {name!r} is {type(value).__name__}, "
            f"expected {kind.__name__}"
        )
    return value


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
    _check_text(key, "key")
    _check_text(content, "content")
    from . import host_request

    result = await host_request("scratchpad.put", {"key": key, "content": content})
    return _reply_field("scratchpad.put", result, "placeholder", str)


async def get(key: str) -> str:
    """Restore the exact content stored under ``key`` by :func:`put`.

    Raises ``KeyError`` when nothing is stored for ``key`` (the store is
    disk-backed, so this reads the same bytes a previous cell stashed).
    """
    if not isinstance(key, str) or not key:
        raise TypeError("key must be a non-empty str")
    _check_text(key, "key")
    from . import host_request

    result = await host_request("scratchpad.get", {"key": key})
    if not _reply_field("scratchpad.get", result, "found", bool):
        raise KeyError(key)
    return _reply_field("scratchpad.get", result, "content", str)


async def find(query: str) -> list[dict[str, Any]]:
    """Return every stored blob whose content contains ``query``
    (case-insensitive), each a ``{"key", "chars", "snippet"}`` hit sorted by
    key. An empty query matches nothing.
    """
    if not isinstance(query, str):
        raise TypeError(f"query must be a str, got {type(query).__name__}")
    _check_text(query, "query")
    from . import host_request

    result = await host_request("scratchpad.find", {"query": query})
    hits = _reply_field("scratchpad.find", result, "hits", list)
    if any(type(hit) is not dict for hit in hits):
        raise RuntimeError("host request scratchpad.find returned a malformed reply: hits must be objects")
    return hits
