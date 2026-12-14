#!/usr/bin/env python3
"""E2E checks for the append-only tool-usage.jsonl log on the real binary.

usage: scripts/unharnessed-tool-usage-e2e.py <out-dir> [case...]

Uses the local faux provider (no network) and a real kernel. Writes
<out-dir>/<case>.out with the command and timed JSON events. The kernel venv
lives in <out-dir>; UNHARNESSED_BIN picks the binary (default debug build).

The log lives at <agent_dir>/tool-usage.jsonl (one JSON object per executed
TOOL CALL, not per cell). These cases prove the file is well formed, that the
line count tracks the number of tool calls, that the toolCallId order matches
the call order, and that a second process sharing the agent dir appends
without interleaving or losing a line.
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
AGENT_DIR = HOME / "agent"
LOG = AGENT_DIR / "tool-usage.jsonl"
ENV = dict(os.environ, HOME=str(HOME), UNHARNESSED_CODING_AGENT_DIR=str(AGENT_DIR),
           UV_CACHE_DIR=os.environ.get("UV_CACHE_DIR", str(Path.home() / ".cache/uv")),
           UNHARNESSED_PACKAGE_DIR=str(ROOT),
           UNHARNESSED_KERNEL_VENV=str(OUT / "kernel-venv"), DO_NOT_TRACK="1")
FAILED = []


def call(code, call_id, **extra):
    args = {"code": code}
    args.update(extra)
    return {"type": "toolCall", "name": "ipython", "arguments": args, "id": call_id}


def check(name, ok, detail=""):
    print(("PASS  " if ok else "FAIL  ") + name + ("" if ok else f" ({detail})"), flush=True)
    if not ok:
        FAILED.append(name)


def run_print(name, responses, cwd=WORK, env=None):
    """Run -p on a faux script; return (exit code, seconds, json events)."""
    script = json.dumps({"responses": responses})
    argv = ["--mode", "json", "--no-session", "go"]
    err_path = OUT / f"{name}.err"
    with open(OUT / f"{name}.out", "w") as out, open(err_path, "w") as err:
        out.write(f"$ UNHARNESSED_FAUX_SCRIPT='{script}' unharnessed {' '.join(argv)}\n")
        out.flush()
        start = time.time()
        code = subprocess.run([BIN, *argv], cwd=cwd, stdout=out, stderr=err,
                              env=env or dict(ENV, UNHARNESSED_FAUX_SCRIPT=script),
                              timeout=600).returncode
    seconds = time.time() - start
    if code != 0:
        print(f"# {name}: exit {code}\n{err_path.read_text()}", flush=True)
    lines = (OUT / f"{name}.out").read_text().splitlines()[1:]
    return code, seconds, [json.loads(line) for line in lines if line.startswith("{")]


def launch(name, responses, cwd, env):
    """Start a faux run in the background; return the Popen handle."""
    script = json.dumps({"responses": responses})
    argv = ["--mode", "json", "--no-session", "go"]
    out = open(OUT / f"{name}.out", "w")
    out.write(f"$ UNHARNESSED_FAUX_SCRIPT='{script}' unharnessed {' '.join(argv)}\n")
    out.flush()
    err = open(OUT / f"{name}.err", "w")
    proc = subprocess.Popen([BIN, *argv], cwd=cwd, stdout=out, stderr=err,
                            env=dict(ENV, UNHARNESSED_FAUX_SCRIPT=script))
    proc.logs = (out, err)
    return proc


def read_log():
    """Return the raw log lines (without their trailing newline)."""
    if not LOG.exists():
        return None
    return LOG.read_text().splitlines()


def reset_log():
    if LOG.exists():
        LOG.unlink()


def parse_lines(lines):
    """Parse each line as exactly one JSON object; return (objects, bad)."""
    objects, bad = [], []
    for index, line in enumerate(lines):
        if not line.strip():
            bad.append((index, "blank line"))
            continue
        try:
            value = json.loads(line)
        except json.JSONDecodeError as error:
            bad.append((index, f"not one JSON object: {error}"))
            continue
        if not isinstance(value, dict):
            bad.append((index, f"not a JSON object: {type(value).__name__}"))
            continue
        objects.append(value)
    return objects, bad


def has_core_fields(entry):
    return (isinstance(entry.get("tool"), str) and entry["tool"]
            and isinstance(entry.get("sessionId"), str) and entry["sessionId"]
            and isinstance(entry.get("ok"), bool))


def call_order(events):
    """The toolCall ids of the first assistant message, in call order."""
    for event in events:
        if event.get("type") == "message_end" and event["message"].get("role") == "assistant":
            content = event["message"].get("content") or []
            ids = [block.get("id") for block in content if block.get("type") == "toolCall"]
            if ids:
                return ids
    return []


CASES = ("warmup", "batch", "shared-dir")

selected = sys.argv[2:] or list(CASES)

if "warmup" in selected:
    # Boot the kernel venv once so the timed cases below don't pay for it.
    code, seconds, events = run_print("warmup", [call("print('warm')", "warm-1"), "warmed"])
    check("warmup", code == 0, f"exit {code}, {seconds:.1f}s")

if "batch" in selected:
    reset_log()
    # One assistant message with three concurrent ipython calls. The middle
    # call carries two cells: it is still ONE tool call, so the log must show
    # three lines, not four.
    ids = ["call-1", "call-2", "call-3"]
    responses = [
        {"content": [
            call(["print('a1')", "print('a2')"], "call-1"),
            call("print('b')", "call-2"),
            call("print('c')", "call-3"),
        ]},
        "DONE",
    ]
    code, seconds, events = run_print("batch", responses)
    order = call_order(events)
    lines = read_log()
    check("batch: run succeeded", code == 0 and order == ids, f"exit {code}, order={order}")
    check("batch: log exists", lines is not None, str(LOG))
    lines = lines or []
    objects, bad = parse_lines(lines)
    check("batch: every line is exactly one JSON object", not bad, repr(bad)[:300])
    check("batch: line count equals tool-call count", len(lines) == len(order),
          f"lines={len(lines)} calls={len(order)}")
    logged_ids = [entry.get("toolCallId") for entry in objects]
    check("batch: toolCallId order equals call order", logged_ids == order,
          f"logged={logged_ids} order={order}")
    check("batch: each line has tool/sessionId/ok",
          bool(objects) and all(has_core_fields(entry) for entry in objects),
          repr([{k: e.get(k) for k in ('tool', 'sessionId', 'ok')} for e in objects])[:300])
    check("batch: tool is ipython", all(entry.get("tool") == "ipython" for entry in objects),
          repr([e.get("tool") for e in objects]))

if "shared-dir" in selected:
    # Boot the venv, then clear the log so only the two racing runs count.
    run_print("shared-warm", [call("print('warm')", "sw"), "warmed"])
    reset_log()
    ids_a = ["a-1", "a-2"]
    ids_b = ["b-1", "b-2"]
    responses_a = [{"content": [call("print('a1')", "a-1"), call("print('a2')", "a-2")]}, "DONE"]
    responses_b = [{"content": [call("print('b1')", "b-1"), call("print('b2')", "b-2")]}, "DONE"]
    # Two processes share HOME/agent (and thus tool-usage.jsonl). The OS file
    # lock in ToolUsageLog::record must keep their appends from interleaving.
    proc_a = launch("shared-a", responses_a, WORK, ENV)
    proc_b = launch("shared-b", responses_b, WORK, ENV)
    codes = {}
    try:
        for name, proc in (("shared-a", proc_a), ("shared-b", proc_b)):
            try:
                codes[name] = proc.wait(timeout=600)
            except subprocess.TimeoutExpired:
                proc.kill()
                codes[name] = proc.wait(timeout=10)
    finally:
        for proc in (proc_a, proc_b):
            if proc.poll() is None:
                proc.kill()
                try:
                    proc.wait(timeout=10)
                except subprocess.TimeoutExpired:
                    pass
            for handle in proc.logs:
                try:
                    handle.close()
                except Exception:  # noqa: BLE001
                    pass
    code_a = codes.get("shared-a", -1)
    code_b = codes.get("shared-b", -1)
    for name, proc, code in (("shared-a", proc_a, code_a), ("shared-b", proc_b, code_b)):
        if code:
            print(f"# {name}: exit {code}\n{(OUT / f'{name}.err').read_text()}", flush=True)
    total_calls = len(ids_a) + len(ids_b)
    lines = read_log()
    check("shared-dir: both runs succeeded", code_a == 0 and code_b == 0,
          f"exit a={code_a} b={code_b}")
    check("shared-dir: log exists", lines is not None, str(LOG))
    lines = lines or []
    objects, bad = parse_lines(lines)
    check("shared-dir: every line is exactly one JSON object", not bad, repr(bad)[:300])
    check("shared-dir: line count equals total tool-call count", len(lines) == total_calls,
          f"lines={len(lines)} calls={total_calls}")
    logged_ids = [entry.get("toolCallId") for entry in objects]
    check("shared-dir: no line lost from either process",
          sorted(logged_ids) == sorted(ids_a + ids_b),
          f"logged={logged_ids}")
    check("shared-dir: each line has tool/sessionId/ok",
          bool(objects) and all(has_core_fields(entry) for entry in objects),
          repr([{k: e.get(k) for k in ('tool', 'sessionId', 'ok')} for e in objects])[:300])


if FAILED:
    print(f"{len(FAILED)} failed")
    sys.exit(1)
print("all passed")
