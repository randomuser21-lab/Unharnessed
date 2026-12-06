"""Unharnessed todo skill: manage the persistent multi-step plan from the kernel.

All state lives in the session on the host; these functions are thin typed
wrappers over the generic host bridge (`rlm.host_request`). They only work
inside the Unharnessed Python kernel. Every call returns the whole plan with
its current goal context.
"""

from __future__ import annotations

from typing import Any

from rlm import host_request

MAX_TEXT_CHARS = 500
STATUSES = ("pending", "in_progress", "done")


def _text(value: str) -> str:
    if not isinstance(value, str):
        raise TypeError(f"text must be str, got {type(value).__name__}")
    text = value.strip()
    if not text:
        raise ValueError("todo text must not be empty")
    if len(text) > MAX_TEXT_CHARS:
        raise ValueError(f"todo text must be at most {MAX_TEXT_CHARS} characters")
    return text


def _item_id(item_id: int) -> int:
    # bool is an int subclass in Python, but it is never a valid item id.
    if type(item_id) is not int:
        raise TypeError(f"id must be int, got {type(item_id).__name__}")
    if item_id <= 0:
        raise ValueError("id must be a positive integer")
    return item_id


async def list() -> dict[str, Any]:
    """Read the plan. Each item has `id`, `text`, and `status`; `goal` is the
    current goal's objective and status, or None when no goal is set."""
    return await host_request("todo.list")


async def add(text: str, status: str | None = None) -> dict[str, Any]:
    """Append one step and return the whole plan.

    The new item starts `pending` unless `status` is given
    (`pending`/`in_progress`/`done`). The reply's `id` is the new item's id,
    so `new_id = (await todo.add("step"))["id"]` is the easy way to capture it
    for a later `update`/`complete`. Text is trimmed; at most 50 items of 500
    characters each.
    """
    payload: dict[str, Any] = {"text": _text(text)}
    if status is not None:
        if not isinstance(status, str):
            raise TypeError(f"status must be str or None, got {type(status).__name__}")
        if status not in STATUSES:
            raise ValueError(
                f"status must be one of {', '.join(STATUSES)}, got {status!r}"
            )
        payload["status"] = status
    return await host_request("todo.add", payload)


async def update(
    id: int,
    text: str | None = None,
    status: str | None = None,
) -> dict[str, Any]:
    """Change an item's text and/or status (`pending`/`in_progress`/`done`).

    `None` means "keep the current value"; at least one field is required.
    """
    validated_id = _item_id(id)
    payload: dict[str, Any] = {"id": validated_id}
    if text is not None:
        payload["text"] = _text(text)
    if status is not None:
        if not isinstance(status, str):
            raise TypeError(f"status must be str or None, got {type(status).__name__}")
        if status not in STATUSES:
            raise ValueError(
                f"status must be one of {', '.join(STATUSES)}, got {status!r}"
            )
        payload["status"] = status
    if len(payload) == 1:
        raise ValueError("todo.update requires text and/or status")
    return await host_request("todo.update", payload)


async def complete(id: int) -> dict[str, Any]:
    """Mark an item done (shortcut for `update(id, status="done")`)."""
    return await host_request("todo.complete", {"id": _item_id(id)})


async def remove(id: int) -> dict[str, Any]:
    """Remove an item by id. Ids of removed items are never reused."""
    return await host_request("todo.remove", {"id": _item_id(id)})


async def clear() -> dict[str, Any]:
    """Drop every item. The goal, if any, is untouched."""
    return await host_request("todo.clear")
