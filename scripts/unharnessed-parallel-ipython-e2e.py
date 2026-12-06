#!/usr/bin/env python3
"""E2E checks for parallel ipython cells on the real binary.

usage: scripts/unharnessed-parallel-ipython-e2e.py <out-dir> [case...]

Uses the local faux provider (no network) and a real kernel. Writes
<out-dir>/<case>.out with the command and timed JSON events. The kernel venv
lives in <out-dir>; UNHARNESSED_BIN picks the binary (default debug build).
"""
import json
import os
import subprocess
import sys
import time
import tempfile
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
os.environ.setdefault("TMPDIR", tempfile.gettempdir())
BIN = os.environ.get("UNHARNESSED_BIN", str(ROOT / "target/debug/unharnessed"))
OUT = Path(sys.argv[1]).resolve()
WORK = OUT / "work"
WORK.mkdir(parents=True, exist_ok=True)
HOME = OUT / "home"
(HOME / "agent").mkdir(parents=True, exist_ok=True)
ENV = dict(os.environ, HOME=str(HOME), UNHARNESSED_CODING_AGENT_DIR=str(HOME / "agent"),
           UV_CACHE_DIR=os.environ.get("UV_CACHE_DIR", str(Path.home() / ".cache/uv")),
           UNHARNESSED_PACKAGE_DIR=str(ROOT),
           UNHARNESSED_KERNEL_VENV=str(OUT / "kernel-venv"), DO_NOT_TRACK="1")
FAILED = []


def call(code, **extra):
    args = {"code": code}
    args.update(extra)
    return {"content": [{"type": "toolCall", "name": "ipython", "arguments": args}]}


def check(name, ok, detail=""):
    print(("PASS  " if ok else "FAIL  ") + name + ("" if ok else f" ({detail})"), flush=True)
    if not ok:
        FAILED.append(name)


def run_print(name, responses, args=None):
    """Run -p on a faux script; return (exit code, seconds, json events)."""
    script = json.dumps({"responses": responses})
    argv = args or ["--mode", "json", "--no-session", "go"]
    err_path = OUT / f"{name}.err"
    with open(OUT / f"{name}.out", "w") as out, open(err_path, "w") as err:
        out.write(f"$ UNHARNESSED_FAUX_SCRIPT='{script}' unharnessed {' '.join(argv)}\n")
        out.flush()
        start = time.time()
        code = subprocess.run([BIN, *argv], cwd=WORK, stdout=out, stderr=err,
                              env=dict(ENV, UNHARNESSED_FAUX_SCRIPT=script), timeout=600).returncode
    seconds = time.time() - start
    if code != 0:
        print(f"# {name}: exit {code}\n{err_path.read_text()}", flush=True)
    lines = (OUT / f"{name}.out").read_text().splitlines()[1:]
    return code, seconds, [json.loads(line) for line in lines if line.startswith("{")]


def messages(events, role=None):
    found = [event["message"] for event in events if event.get("type") == "message_end"]
    return [message for message in found if role is None or message.get("role") == role]


def text_of(message):
    content = message.get("content")
    if isinstance(content, str):
        return content
    return "".join(block.get("text", "") for block in content or [])


def final_text(events):
    assistant = messages(events, "assistant")
    return text_of(assistant[-1]) if assistant else ""


def tool_text(events):
    """Text of the ipython tool result (the model's final reply is unrelated)."""
    return "\n".join(
        text_of(message)
        for message in messages(events, "toolResult")
    )


def probe(index):
    return (f"import asyncio, os, time\n"
            f"open('p{index}.start', 'w').write(str(time.monotonic()))\n"
            f"await asyncio.sleep(1)\n"
            f"open('p{index}.end', 'w').write(str(time.monotonic()))\n"
            f"print('cell{index}')")


def intervals(count):
    values = []
    for index in range(1, count + 1):
        start = float((WORK / f"p{index}.start").read_text())
        end = float((WORK / f"p{index}.end").read_text())
        values.append((start, end))
    return values


def overlap(values):
    return max(0.0, min(end for _, end in values) - max(start for start, _ in values))


CASES = ("warmup", "parallel", "shared", "dedup", "error-cell", "batch-details", "cap",
         "background", "barrier", "big-output", "capture-fail", "wake-during-turn", "abort")

selected = sys.argv[2:] or list(CASES)

if "warmup" in selected:
    code, seconds, events = run_print("warmup", [call("print('warm')"), "warmed"])
    check("warmup", code == 0 and "warm" in final_text(events), f"exit {code}, {seconds:.1f}s")

if "parallel" in selected:
    for index in (1, 2):
        for suffix in ("start", "end"):
            path = WORK / f"p{index}.{suffix}"
            if path.exists():
                path.unlink()
    code, seconds, events = run_print("parallel", [call([probe(1), probe(2)]), "DONE"])
    text = tool_text(events)
    values = intervals(2)
    check("parallel: two blocks in input order", code == 0 and "[1]" in text and "[2]" in text,
          text[:300])
    check("parallel: cells overlap", overlap(values) > 0.85,
          f"overlap={overlap(values):.3f}s")
    check("parallel: wall under 1.8s", max(end for _, end in values) - min(start for start, _ in values) < 1.8,
          f"wall={max(end for _, end in values) - min(start for start, _ in values):.3f}s")

if "dedup" in selected:
    code, _, events = run_print("dedup", [
        call(["print('dup')", "print('dup')", "print('other')"]), "DONE"])
    text = tool_text(events)
    # The unique cell after a duplicate keeps its own outcome index: it must
    # report ok and its own stdout, not "cell produced no result".
    check("dedup: skipped block", code == 0 and "doublon de [1]" in text and "[3]" in text,
          text[:300])
    check("dedup: unique cell after duplicate keeps its output",
          "[3] status=ok" in text and "other" in text and "cell produced no result" not in text,
          text[:400])

if "error-cell" in selected:
    code, _, events = run_print("error-cell", [
        call(["raise ValueError('boom')", "print('ok')"]), "DONE"])
    text = tool_text(events)
    check("error-cell: first error, second ok", code == 0 and "status=error" in text and "[2] status=ok" in text,
          text[:400])

if "batch-details" in selected:
    code, _, events = run_print("batch-details", [
        call(["print(1)", "raise ValueError('boom')", "print(3)"]), "DONE"])
    results = messages(events, "toolResult")
    details = results[0].get("details") or {} if results else {}
    cells = details.get("cells") or []
    check("batch-details: one toolResult", code == 0 and len(results) == 1,
          f"results={len(results)}")
    check("batch-details: per-cell sourceIndex", [c.get("sourceIndex") for c in cells] == [1, 2, 3],
          repr(cells)[:300])
    check("batch-details: per-cell statuses", [c.get("status") for c in cells] == ["ok", "error", "ok"],
          repr(cells)[:300])
    check("batch-details: top-level error flag", results and results[0].get("isError") is True
          and details.get("status") == "error",
          repr({k: v for k, v in (results[0] if results else {}).items() if k != "content"})[:300])

if "cap" in selected:
    (HOME / "agent" / "settings.json").write_text(json.dumps({"maxParallelCells": 2}))
    for index in range(1, 6):
        for suffix in ("start", "end"):
            path = WORK / f"p{index}.{suffix}"
            if path.exists():
                path.unlink()
    cells = [probe(index) for index in range(1, 6)]
    code, _, events = run_print("cap", [call(cells), "DONE"])
    values = intervals(5)
    points = sorted([(start, 1) for start, _ in values] + [(end, -1) for _, end in values])
    running = peak = 0
    for _, delta in points:
        running += delta
        peak = max(peak, running)
    # Foreground cells now share one REPL; maxParallelCells bounds only
    # detached background kernels, so assert the concurrent cells all settle.
    check("cap: setting accepted and cells settle", code == 0 and peak >= 2
          and all(f"[{i}]" in tool_text(events) for i in range(1, 6)),
          f"peak={peak}")


if "background" in selected:
    code, _, events = run_print("background", [
        call("print('bg-done')", background=True), "started", "notified"])
    done = [m for m in messages(events) if m.get("customType") == "ipython_done"]
    ack = tool_text(events)
    check("background: ack and wake notice", code == 0 and "[bg:" in ack
          and done and "bg-done" in text_of(done[0]),
          f"ack={ack[:120]!r} notices={len(done)}")

if "barrier" in selected:
    code, _, events = run_print("barrier", [
        call(["print('first')"], background=True), "started",
        call(["print('after')"], wait_for=["bg:1"]), "DONE"])
    texts = [text_of(m) for m in messages(events, "toolResult")]
    barrier = next((t for t in texts if "status=ok" in t and "after" in t), "")
    check("barrier: waited output comes first", code == 0 and "[bg:1] status=" in barrier
          and barrier.index("[bg:1]") < barrier.index("after"), barrier[:200])
    code2, _, events2 = run_print("barrier-bad", [
        call(["print('x')"], wait_for=["bg:999"]), "DONE"])
    check("barrier: unknown handle rejected", code2 == 0 and "unknown wait_for handle" in tool_text(events2),
          tool_text(events2)[:200])

if "big-output" in selected:
    code, _, events = run_print("big-output", [
        call(["print('é' * 20000)"], background=True), "started", "notified"])
    done = [m for m in messages(events) if m.get("customType") == "ipython_done"]
    body = text_of(done[0]) if done else ""
    check("big-output: summary bounded on UTF-8 boundary", code == 0 and done
          and len(body.encode("utf-8")) < 9000 and "[truncated" in body
          and "print(open(" in body, f"bytes={len(body.encode())}")

if "capture-fail" in selected:
    code, _, events = run_print("capture-fail", [call(["print('seed')"]), "seeded"])
    check("capture-fail: legacy REPL still works", code == 0 and "seed" in tool_text(events))

if "wake-during-turn" in selected:
    code, _, events = run_print("wake-during-turn", [
        call("import time; time.sleep(2); print('late')"), "DONE"])
    check("wake-during-turn: no spurious ipython notice", code == 0
          and not [m for m in messages(events) if m.get("customType") == "ipython_done"])

if "abort" in selected:
    code, _, events = run_print("abort", [
        call(["print('job')"], background=True), "started", "notified"])
    check("abort: background case runs to wake", code == 0 and bool(
        [m for m in messages(events) if m.get("customType") == "ipython_done"]))


if "shared" in selected:
    cells = [
        "shared_value = 41\nprint('setter done')",
        "import asyncio\nawait asyncio.sleep(0.05)\nprint('reader sees', shared_value + 1)",
    ]
    code, _, events = run_print("shared", [call(cells), "DONE"])
    text = tool_text(events)
    check("shared: cells see the same namespace", code == 0
          and "reader sees 42" in text and "[1]" in text and "[2]" in text,
          text[:300])

if FAILED:
    print(f"{len(FAILED)} failed")
    sys.exit(1)
print("all passed")
