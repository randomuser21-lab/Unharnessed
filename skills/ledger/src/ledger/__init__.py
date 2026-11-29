"""Unharnessed ledger skill: record durable task notes from the kernel.

All state lives in the session on the host; these functions are thin typed
wrappers over the generic host bridge (`rlm.host_request`). They only work
inside the Unharnessed Python kernel. Every call returns the whole ledger.
"""

from __future__ import annotations

from typing import Any

from rlm import host_request

MAX_TEXT_CHARS = 300
KINDS = (
    "goal",
    "constraint",
    "decision",
    "ruled_out",
    "exact_string",
    "open_question",
    "artifact",
)


def _kind(value: str) -> str:
    if not isinstance(value, str):
        raise TypeError(f"kind must be str, got {type(value).__name__}")
    if value not in KINDS:
        raise ValueError(f"kind must be one of {', '.join(KINDS)}, got {value!r}")
    return value


def _text(value: str) -> str:
    if not isinstance(value, str):
        raise TypeError(f"text must be str, got {type(value).__name__}")
    text = value.strip()
    if not text:
        raise ValueError("ledger text must not be empty")
    if len(text) > MAX_TEXT_CHARS:
        raise ValueError(f"ledger text must be at most {MAX_TEXT_CHARS} characters")
    return text


def _item_id(entry_id: int) -> int:
    # bool is an int subclass in Python, but it is never a valid entry id.
    if type(entry_id) is not int:
        raise TypeError(f"id must be int, got {type(entry_id).__name__}")
    if entry_id <= 0:
        raise ValueError("id must be a positive integer")
    return entry_id


async def list() -> dict[str, Any]:
    """Read the ledger. Each entry has `id`, `kind` and `text`."""
    return await host_request("ledger.list")


async def add(kind: str, text: str) -> dict[str, Any]:
    """Append a durable note. At most 24 entries of 300 characters each."""
    return await host_request("ledger.add", {"kind": _kind(kind), "text": _text(text)})


async def decide(text: str) -> dict[str, Any]:
    """Record a decision. State the reason in the text."""
    return await add("decision", text)


async def constrain(text: str) -> dict[str, Any]:
    """Record an invariant that must keep holding."""
    return await add("constraint", text)


async def rule_out(approach: str, reason: str) -> dict[str, Any]:
    """Record an approach already tried and why not to retry it."""
    return await add("ruled_out", f"{_text(approach)} - {_text(reason)}")


async def exact(text: str) -> dict[str, Any]:
    """Record a string that must survive verbatim (error, path, id, version)."""
    return await add("exact_string", text)


async def open_question(text: str) -> dict[str, Any]:
    """Record something unresolved that must not be forgotten."""
    return await add("open_question", text)


async def artifact(text: str) -> dict[str, Any]:
    """Record where a durable artifact lives (file, commit, running server)."""
    return await add("artifact", text)


async def remove(id: int) -> dict[str, Any]:
    """Remove a note by id. Ids of removed notes are never reused."""
    return await host_request("ledger.remove", {"id": _item_id(id)})


async def clear() -> dict[str, Any]:
    """Drop every note. The goal and the todo list are untouched."""
    return await host_request("ledger.clear")
