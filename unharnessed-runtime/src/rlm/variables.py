"""The REPL's variables as the panel shows them: one line per name, and a
bounded preview of a value on demand.

A line never runs code the value defines: sizes come from exact builtin
containers and shapes are read through C descriptors only. A preview may (a
`__repr__`), so it runs off the protocol threads, under a deadline and an
output cap.

The deadline is best effort, not a guarantee. Pure Python can neither
interrupt a C `__repr__` that holds the GIL nor kill a thread: a preview that
misses its deadline is abandoned as a daemon thread (at most _MAX_ABANDONED of
them) and a fresh one serves the next request. Restarting the kernel is the
only way to reclaim one that is truly stuck.
"""

from __future__ import annotations

import collections
import inspect
import itertools
import pprint
import threading
import types
from typing import Any

# A list stays a small frame: the panel shows the names the agent made, not a
# dump of the namespace.
_LIST_CAP = 200
_NAME_CAP = 100
_TYPE_CAP = 60
_VALUE_CAP = 40
_SIGNATURE_CAP = 80
_PREVIEW_LINES = 40
_PREVIEW_CHARS = 6_000
# Builtin containers are copied to at most this many elements in all before
# pprint sees them, so a huge list previews in bounded time.
_PREVIEW_BUDGET = 400
_PREVIEW_DEPTH = 4
_PREVIEW_TIMEOUT = 2.0
# The listing formats every value it shows; one odd value must not stall it.
_DESCRIBE_TIMEOUT = 2.0
# How many preview workers may be in flight or abandoned at once before the
# next request is refused instead of leaking another daemon thread.
_MAX_ABANDONED = 4
_SHAPE_MODULES = {"numpy", "pandas", "polars", "torch", "xarray", "jax", "jaxlib"}
# Exact types only: sizes are read with the C slots of these, never through a
# subclass's override.
_SIZED: tuple[tuple[type, str], ...] = (
    (bytes, "bytes"),
    (bytearray, "bytes"),
    (dict, "keys"),
    (list, "items"),
    (tuple, "items"),
    (set, "items"),
    (frozenset, "items"),
    (collections.deque, "items"),
)
_SCALARS = (bool, int, float, complex, type(None))
# A C data descriptor cannot run Python when read; a property can.
_C_DESCRIPTORS = (types.GetSetDescriptorType, types.MemberDescriptorType)
_MISSING = object()
# Workers in flight, or that missed their deadline and are still running. A
# slot is reserved before the thread starts and released when it ends; a
# thread cannot be killed, so abandoned ones are only ever pruned once they
# finish.
_ABANDONED: set[threading.Thread] = set()
_ABANDONED_LOCK = threading.Lock()


def _exact(value: Any, kinds: tuple[type, ...]) -> bool:
    """True when `value`'s type is exactly one of `kinds` (identity, no `__eq__`)."""
    kind = type(value)
    return any(kind is candidate for candidate in kinds)


def _is_class(value: Any) -> bool:
    """True for classes, without `isinstance(value, type)`: that consults
    `value.__class__`, which a metaclass may turn into running code."""
    return issubclass(type(value), type)


def _listed(name: Any, value: Any, skip: set[str]) -> bool:
    if type(name) is not str or name.startswith("_") or name in skip:
        return False
    # Modules and C functions are always imported, never made.
    kind = type(value)
    if kind is types.ModuleType or kind is types.BuiltinFunctionType:
        return False
    # Functions and classes the agent wrote, not the ones it imported.
    if kind is types.FunctionType or _is_class(value):
        return getattr(value, "__module__", None) == "__main__"
    # The bootstrap's stand-ins for skills that failed to import.
    return not kind.__name__.startswith("_Unharnessed")


def _signature(value: Any) -> str | None:
    try:
        text = str(inspect.signature(value))
    except (TypeError, ValueError):
        return None
    return text if len(text) <= _SIGNATURE_CAP else text[: _SIGNATURE_CAP - 1] + "…"


def _c_attribute(kind: type, value: Any, name: str) -> Any:
    """Read `name` only when the type exposes it as a C data descriptor.

    Anything else (a property, a custom descriptor) could run arbitrary code,
    so the listing refuses it and shows the type alone: no attribute access on
    a value is worth running code during a listing.
    """
    descriptor = getattr(kind, name, None)
    if not _exact(descriptor, _C_DESCRIPTORS):
        return _MISSING
    return descriptor.__get__(value, kind)


def _describe(name: str, value: Any) -> dict[str, Any]:
    kind = type(value)
    type_name = "class" if _is_class(value) else kind.__name__
    row: dict[str, Any] = {"name": name[:_NAME_CAP], "type": type_name[:_TYPE_CAP], "rev": f"{id(value):x}"}
    if _exact(value, _SCALARS):
        # Exact builtin scalars only: a numpy scalar subclasses these and its
        # repr is not ours to trust.
        text = repr(value)
        if len(text) <= _VALUE_CAP:
            row["value"] = text
        return row
    if kind is str:
        if len(value) <= _VALUE_CAP and "\n" not in value:
            row["value"] = repr(value)
        else:
            row["len"] = len(value)
            row["unit"] = "chars"
        return row
    if kind is types.FunctionType or _is_class(value):
        signature = _signature(value)
        if signature is not None:
            row["signature"] = signature
        return row
    for base, unit in _SIZED:
        if kind is base:
            row["len"] = len(value)
            row["unit"] = unit
            return row
    if kind.__module__.partition(".")[0] in _SHAPE_MODULES:
        shape = _c_attribute(kind, value, "shape")
        if shape is _MISSING:
            return row
        if type(shape) is tuple and not shape:
            # A numpy scalar: its value says more than its empty shape.
            text = str(value)
            if len(text) <= _VALUE_CAP:
                row["value"] = text
        elif type(shape) is tuple and all(type(n) is int for n in shape):
            row["shape"] = list(shape)
            dtype = _c_attribute(kind, value, "dtype")
            if dtype is not _MISSING and kind.__name__ != "DataFrame":
                row["dtype"] = str(dtype)[:_TYPE_CAP]
    return row


def _run_bounded(name: str, timeout: float, run: Any) -> bool:
    """Run `run` on a daemon worker and wait at most `timeout` seconds.

    Returns True when the worker is still running: it is then abandoned (a
    Python thread cannot be killed). Its slot is reserved before the thread
    starts and released when it ends, so at most _MAX_ABANDONED workers are in
    flight or abandoned at once; past that a TimeoutError refuses to leak
    another one.
    """

    def body() -> None:
        try:
            run()
        finally:
            with _ABANDONED_LOCK:
                _ABANDONED.discard(threading.current_thread())

    with _ABANDONED_LOCK:
        _ABANDONED.difference_update(worker for worker in list(_ABANDONED) if not worker.is_alive())
        if len(_ABANDONED) >= _MAX_ABANDONED:
            raise TimeoutError("Too many previews are stuck; restart the kernel to reclaim them")
        worker = threading.Thread(target=body, name=name, daemon=True)
        # Reserve the slot before starting, still under the lock: a concurrent
        # caller must count this worker even though it has not run yet.
        _ABANDONED.add(worker)
        try:
            worker.start()
        except BaseException:
            _ABANDONED.discard(worker)
            raise
    worker.join(timeout)
    return worker.is_alive()


def describe(ns: dict[str, Any], skip: set[str]) -> list[dict[str, Any]]:
    """One line per variable the agent made, in the order it made them.

    Runs under a deadline: when a value stalls the listing, the rows already
    computed are returned instead of freezing the panel.
    """
    rows: list[dict[str, Any]] = []
    items = list(ns.items())

    def run() -> None:
        for name, value in items:
            if len(rows) >= _LIST_CAP:
                return
            if not _listed(name, value, skip):
                continue
            try:
                rows.append(_describe(name, value))
            except Exception:  # noqa: BLE001 - one odd value must not hide the others
                rows.append({"name": name[:_NAME_CAP], "type": type(value).__name__[:_TYPE_CAP], "rev": f"{id(value):x}"})

    try:
        _run_bounded("unharnessed-variables", _DESCRIBE_TIMEOUT, run)
    except TimeoutError:
        pass  # the rows computed before the deadline are still worth showing
    return list(rows)[:_LIST_CAP]


def lookup(ns: dict[str, Any], skip: set[str], name: str) -> Any:
    if name not in ns or not _listed(name, ns[name], skip):
        raise KeyError(f"Unknown variable: {name}")
    return ns[name]


class _More:
    """What a bounded copy leaves out, shown where it was."""

    def __init__(self, count: int | None) -> None:
        self.count = count

    def __repr__(self) -> str:
        return "…" if self.count is None else f"… {self.count} more"


def _bounded(value: Any, budget: list[int], depth: int) -> Any:
    """A copy of builtin containers small enough to format: past the budget or
    the depth, the rest is one `… N more`.

    Only ever called from the preview worker: `isinstance` and slicing may run
    a subclass's code there, which the deadline bounds. The copy it returns
    holds exact builtin containers, so formatting it is bounded.
    """
    if isinstance(value, str):
        return value if len(value) <= 300 else value[:300] + "…"
    if isinstance(value, (bytes, bytearray)):
        return value[:300] + b"..." if len(value) > 300 else value
    if not isinstance(value, (dict, list, tuple, set, frozenset, collections.deque)):
        return value
    if depth >= _PREVIEW_DEPTH:
        return _More(None)
    size = len(value)
    take = max(0, min(size, budget[0]))
    budget[0] -= take
    if isinstance(value, dict):
        out: Any = {
            key: _bounded(item, budget, depth + 1) for key, item in itertools.islice(value.items(), take)
        }
        if take < size:
            out[_More(size - take)] = _More(None)
        return out
    items = [_bounded(item, budget, depth + 1) for item in itertools.islice(value, take)]
    if take < size:
        items.append(_More(size - take))
    if isinstance(value, tuple):
        return tuple(items)
    if isinstance(value, collections.deque):
        return collections.deque(items)
    if isinstance(value, (set, frozenset)):
        try:
            return frozenset(items) if isinstance(value, frozenset) else set(items)
        except TypeError:
            # A bounded element that is no longer hashable.
            return items
    return items


def _source_line(value: Any) -> str:
    name = getattr(value, "__name__", "?")
    if _is_class(value):
        bases = ", ".join(base.__name__ for base in value.__bases__ if base is not object)
        head = f"class {name}({bases}):" if bases else f"class {name}:"
    else:
        prefix = "async def" if inspect.iscoroutinefunction(value) else "def"
        head = f"{prefix} {name}{_signature(value) or '(…)'}:"
    doc = inspect.getdoc(value)
    if not doc:
        return head
    lines = f'"""{doc}"""'.splitlines()
    return head + "\n" + "\n".join("    " + line if line else "" for line in lines)


def _format(value: Any) -> tuple[str, str]:
    """The preview's text, and how it reads: `text` wraps, `code` keeps its columns.

    Runs on the preview worker, so the `isinstance` checks below are safe:
    whatever code a subclass runs is under the deadline.
    """
    if isinstance(value, str):
        return value, "text"
    if isinstance(value, (types.FunctionType, type)):
        return _source_line(value), "code"
    if isinstance(value, (dict, list, tuple, set, frozenset, collections.deque)):
        bounded = _bounded(value, [_PREVIEW_BUDGET], 0)
        return pprint.pformat(bounded, width=60, compact=True, sort_dicts=False), "code"
    if isinstance(value, (bytes, bytearray)):
        return repr(value[:_PREVIEW_CHARS]), "code"
    return repr(value), "code"


def _cap(text: str) -> tuple[str, bool]:
    truncated = len(text) > _PREVIEW_CHARS
    lines = text[:_PREVIEW_CHARS].splitlines()
    if len(lines) > _PREVIEW_LINES:
        truncated = True
        lines = lines[:_PREVIEW_LINES]
    return "\n".join(lines), truncated


def preview(value: Any) -> dict[str, Any]:
    """A bounded preview of `value`, formatted on a worker thread under a
    deadline: a slow or hanging `__repr__` gives up instead of stalling.

    Exact builtin scalars, strings and byte strings are formatted in place
    (their work is capped before it starts). Anything else may run its own
    code, so it runs on the worker. A C `__repr__` that holds the GIL cannot
    be preempted: the deadline only holds for code that yields the GIL.
    """
    kind = type(value)
    if kind is str:
        text, truncated = _cap(value)
        return {"preview": text, "style": "text", "truncated": truncated}
    if _exact(value, _SCALARS):
        text, truncated = _cap(repr(value))
        return {"preview": text, "style": "code", "truncated": truncated}
    if kind is bytes or kind is bytearray:
        text, truncated = _cap(repr(value[:_PREVIEW_CHARS]))
        return {"preview": text, "style": "code", "truncated": truncated or len(value) > _PREVIEW_CHARS}
    outcome: dict[str, Any] = {}

    def run() -> None:
        try:
            text, style = _format(value)
            text, truncated = _cap(text)
            outcome.update(preview=text, style=style, truncated=truncated)
        except BaseException as exc:  # noqa: BLE001 - a broken __repr__ is the preview's answer
            outcome["error"] = f"{type(exc).__name__}: {exc}"[:300]

    if _run_bounded("unharnessed-preview", _PREVIEW_TIMEOUT, run):
        raise TimeoutError("The value took too long to show")
    if "error" in outcome:
        raise ValueError(outcome["error"])
    return outcome
