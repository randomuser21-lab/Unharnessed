#!/usr/bin/env python3
"""Replay the `BashHandle.tail()` race: 20 short commands, no empty tail.

Run from the repo root:

    PYTHONPATH=unharnessed-runtime/src python3 scripts/repro_tail.py

Exit code 0 means every `tail(2)` returned the final lines; 1 means the
race is present. It also checks the handle validation added with the fix.
"""

from __future__ import annotations

import asyncio
import sys

from rlm import bash, gather


async def main() -> int:
    empty = 0
    for index in range(20):
        handle = bash("printf ab/cd/ef")
        text = handle.tail(2)
        if not text:
            empty += 1
        print(f"{index:02d} tail={text!r}")
        await handle
    print(f"empty tails: {empty}/20")

    handle = bash("printf x")
    for value in (0, -1, True, "2"):
        try:
            handle.tail(value)
        except ValueError as error:
            print(f"tail({value!r}) rejected: {error}")
        else:
            empty += 1
            print(f"tail({value!r}) was accepted")
    await handle

    try:
        await gather("nope")  # type: ignore[arg-type]
    except TypeError as error:
        print(f"gather('nope') rejected: {error}")
    else:
        empty += 1
        print("gather('nope') was accepted")

    return 1 if empty else 0


if __name__ == "__main__":
    sys.exit(asyncio.run(main()))
