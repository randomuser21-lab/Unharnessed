#!/usr/bin/env python3
"""End-to-end check of the base engine's empty-summary guard on the real
binary: a summarizer that answers with no text must fail `/compact` and leave
the session untouched. A local OpenAI-compatible fake provider serves the
model (no network).

usage: scripts/unharnessed-compaction-empty-summary-e2e.py <out-dir>

Why it exists: the summary and its commit are covered on the real binary by
`unharnessed-dynamic-compaction-forcing-e2e.py` (the `driven-off` case: the
base 45 % arm compacts, then `/compact` summarizes again). The guard that
keeps a text-less summarizer from landing as a checkpoint had only a unit
test, so nothing proved it on the binary a user runs.

Ways it can fail, each checked below:
 1. the summary request is never sent, so the guard is not what failed;
 2. `/compact` reports success on an empty summary;
 3. a compaction entry is still committed (an empty checkpoint);
 4. the guard runs after the writes: a compaction, or any conversation row,
    lands in the session besides the command's own record and its failure.

Writes <out-dir>/<case>.out (the command, its exit code and stdout),
<case>.err and <case>-requests.json for every run (UNHARNESSED_BIN picks the
binary, default target/debug/unharnessed). Exits non-zero when a check fails.
"""
import json
import os
import subprocess
import sys
import tempfile
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
os.environ.setdefault("TMPDIR", tempfile.gettempdir())
BIN = str(Path(os.environ.get("UNHARNESSED_BIN", ROOT / "target/debug/unharnessed")).resolve())
OUT = Path(sys.argv[1]).resolve()
HOME = OUT / "home"
HOME.mkdir(parents=True, exist_ok=True)
# A throwaway HOME: no credentials, so the fake provider is the only model the
# runs can reach. Inherited agent variables would steer them elsewhere.
BASE_ENV = {k: v for k, v in os.environ.items() if not k.startswith(("UNHARNESSED_", "UH_", "XDG_"))}
BASE_ENV.update(
    HOME=str(HOME),
    UNHARNESSED_OFFLINE="1",
    DO_NOT_TRACK="1",
    UV_CACHE_DIR=os.environ.get("UV_CACHE_DIR", str(Path.home() / ".cache/uv")),
    UNHARNESSED_PACKAGE_DIR=str(ROOT),
    UNHARNESSED_KERNEL_VENV=str(OUT / "kernel-venv"),
)
FAILED = []
REQUESTS = []
REPLY = "A model answer long enough to fill the kept tail. " * 4
# What the fake answers a summarizer request: no text at all, which is what a
# truncated or refused summarizer reply looks like to the harness.
SUMMARY_CONTENT = [""]


def check(name, ok, detail=""):
    print(("PASS  " if ok else "FAIL  ") + name + ("" if ok else f" ({detail})"), flush=True)
    if not ok:
        FAILED.append(name)


def is_summary_request(body):
    """A base compaction summarizer call: the history summary, or the split
    turn's prefix summary (a `/compact` that cuts mid-turn makes both)."""
    text = json.dumps(body)
    return "conversation to summarize" in text or "PREFIX of a turn" in text


def chunk(delta, finish=None):
    return {"id": "chatcmpl-e2e", "object": "chat.completion.chunk", "created": 1,
            "model": "e2e-model",
            "choices": [{"index": 0, "delta": delta, "finish_reason": finish}]}


class Provider(BaseHTTPRequestHandler):
    """OpenAI-compatible chat completions, streamed: the fork's only API."""

    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        REQUESTS.append(body)
        if is_summary_request(body):
            content = SUMMARY_CONTENT[0]
            # An assistant turn with no text: `content` is empty, not absent.
            items = (chunk({"role": "assistant", "content": content}), chunk({}, "stop"))
        else:
            items = (chunk({"role": "assistant", "content": REPLY}), chunk({}, "stop"))
        items[1]["usage"] = {"prompt_tokens": 100, "completion_tokens": 10, "total_tokens": 110}
        wire = b"".join(b"data: " + json.dumps(item).encode() + b"\n\n" for item in items) + b"data: [DONE]\n\n"
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.send_header("Cache-Control", "no-cache")
        self.send_header("Content-Length", str(len(wire)))
        self.end_headers()
        self.wfile.write(wire)

    def log_message(self, *args):
        pass


SERVER = ThreadingHTTPServer(("127.0.0.1", 0), Provider)
threading.Thread(target=SERVER.serve_forever, daemon=True).start()


def setup(name):
    work = OUT / name
    agent = work / "agent"
    agent.mkdir(parents=True, exist_ok=True)
    # The fork's only catalog: a hand-written models.toml (no generated list).
    # A wide context window keeps the automatic arms out of the picture, so the
    # ONLY summarizer call is the one `/compact` makes.
    (agent / "models.toml").write_text(f"""
[providers.e2e]
name = "E2E"
api = "openai-completions"
base_url = "http://127.0.0.1:{SERVER.server_port}"
api_key = "e2e-local-dummy"

[[providers.e2e.models]]
id = "e2e-model"
name = "E2E"
api = "openai-completions"
reasoning = false
input = ["text"]
context_window = 128000
max_tokens = 4096
cost = {{ input = 0.0, output = 0.0, cache_read = 0.0, cache_write = 0.0 }}
""")
    # Keep 10 tokens: `/compact` cuts inside the last turn, so the history
    # summary is its own call.
    (agent / "settings.json").write_text(json.dumps({"compaction": {"keepRecentTokens": 10}}))
    return work


def run(work, label, prompt, resume=True):
    """One `-p --mode json` process; returns (exit code, stdout+stderr)."""
    env = dict(BASE_ENV, UNHARNESSED_AGENT_DIR=str(work / "agent"),
               UNHARNESSED_CODING_AGENT_DIR=str(work / "agent"))
    args = [BIN, "-p", "--mode", "json", "--model", "e2e/e2e-model",
            "--session-dir", str(work / "sessions")]
    if resume:
        args.append("-c")
    args.append(prompt)
    start = len(REQUESTS)
    result = subprocess.run(args, cwd=work, env=env, text=True, capture_output=True,
                            timeout=300, stdin=subprocess.DEVNULL)
    (OUT / f"{label}.out").write_text(f"$ {' '.join(args)}\n# exit {result.returncode}\n{result.stdout}")
    (OUT / f"{label}.err").write_text(result.stderr)
    (OUT / f"{label}-requests.json").write_text(json.dumps(REQUESTS[start:], indent=1))
    return result.returncode, result.stdout + result.stderr


def entries(work):
    """The session's journal rows (newest file: a run can leave a replacement
    session beside the first one)."""
    [session] = sorted((work / "sessions").glob("*.jsonl"),
                       key=lambda path: path.stat().st_mtime)[-1:]
    return [json.loads(line) for line in session.read_text().splitlines() if line.strip()]


def compactions(work):
    return [e for e in entries(work) if e.get("type") == "compaction"]


work = setup("empty-summary")
code, output = run(work, "empty-turn1", "E2E_TURN_ONE_77ab", resume=False)
check("turn 1 exits 0", code == 0, output[-400:])
code, output = run(work, "empty-turn2", "E2E_TURN_TWO_5e03")
check("turn 2 exits 0", code == 0, output[-400:])
before = entries(work)
before_requests = len(REQUESTS)
code, output = run(work, "empty-compact", "/compact")
summary_requests = [r for r in REQUESTS[before_requests:] if is_summary_request(r)]
check("the summarizer was asked", bool(summary_requests), len(summary_requests))
check("`/compact` reports the empty summary",
      "the model produced an empty summary" in output, output[-600:])
check("no compaction entry was committed", not compactions(work), len(compactions(work)))
new_rows = entries(work)[len(before):]
check("no conversation row was written",
      all(row.get("type") == "custom_message" for row in new_rows),
      [row.get("type") for row in new_rows])
check("the only new rows are the command and its failure",
      [row.get("customType") for row in new_rows]
      == ["session_slash_command", "session_slash_command_result"],
      [row.get("customType") for row in new_rows])

SERVER.shutdown()
print(f"\n{len(FAILED)} failed" if FAILED else "\nall passed")
sys.exit(1 if FAILED else 0)
