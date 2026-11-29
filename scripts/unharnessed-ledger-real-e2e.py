#!/usr/bin/env python3
"""End-to-end check of the ledger against the REAL configured model.

Uses the global ~/.unharnessed configuration (defaultProvider/defaultModel,
here kilo:baidu/ernie-5.5-flash-preview:free through ovh-proxy) and the real
kernel; only the session directory and temp files are isolated. No faux
provider, no scripted tool calls: the model decides what to run.

Flow: ask the model to write two durable notes -> /compact with the real
summarizer -> read them back -> --resume in a new process and read them
again. Each phase writes <out-dir>/<name>.out: the command, then every ACP
frame with its seconds since start.

usage: scripts/unharnessed-ledger-real-e2e.py <out-dir>

UNHARNESSED_BIN picks the binary under test (default target/debug/unharnessed).
"""
import itertools
import json
import os
import subprocess
import sys
import threading
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
BIN = str(Path(os.environ.get("UNHARNESSED_BIN", ROOT / "target/debug/unharnessed")).resolve())
OUT = Path(sys.argv[1]).resolve()
OUT.mkdir(parents=True, exist_ok=True)
SESSIONS = OUT / "sessions"
WORK = OUT / "work"
TMP = OUT / "tmp"
for folder in (SESSIONS, WORK, TMP):
    folder.mkdir(parents=True, exist_ok=True)
TRACE = OUT / "compact-trace.jsonl"
ENV = {
    name: value
    for name, value in os.environ.items()
    if not name.startswith("UNHARNESSED_")
}
ENV.update(TMPDIR=str(TMP), TEMP=str(TMP), TMP=str(TMP),
           UH_COMPACTION_TRACE=str(TRACE), DO_NOT_TRACK="1")
FAILED = []

# The global model configuration is copied as-is into an isolated agent dir;
# only the compaction window is narrowed so a short session can actually be
# summarised (the global 20k "keep recent" makes a small session uncompactable).
GLOBAL = Path.home() / ".unharnessed"
AGENT_DIR = OUT / "agent"


def prepare_agent_dir():
    AGENT_DIR.mkdir(parents=True, exist_ok=True)
    for name in ("models.json", "auth.json"):
        source = GLOBAL / name
        if source.is_file():
            (AGENT_DIR / name).write_bytes(source.read_bytes())
    global_settings = json.loads((GLOBAL / "settings.json").read_text())
    (AGENT_DIR / "settings.json").write_text(json.dumps({
        "defaultProvider": global_settings.get("defaultProvider"),
        "defaultModel": global_settings.get("defaultModel"),
        "compaction": {"enabled": True, "keepRecentTokens": 10},
        "retry": global_settings.get("retry", {}),
    }))
    ENV["UNHARNESSED_CODING_AGENT_DIR"] = str(AGENT_DIR)


prepare_agent_dir()

NOTES = [
    "decision: use the v2 API because v1 fails above 8k tokens",
    "ruled_out: JSON round-trip loses Decimal, see test_inventory.py:42",
]
WRITE_CODE = (
    "import json\n"
    "await ledger.add('decision', " + repr(NOTES[0]) + ")\n"
    "await ledger.add('ruled_out', " + repr(NOTES[1]) + ")\n"
    "print(json.dumps(await ledger.list()))"
)
READ_CODE = "import json\nprint(json.dumps(await ledger.list()))"


def check(name, ok, detail=""):
    print(("PASS  " if ok else "FAIL  ") + name + ("" if ok else f" ({detail})"), flush=True)
    if not ok:
        FAILED.append(name)


class Agent:
    """One ACP process using the global config, with an isolated session dir."""

    def __init__(self, name, args=()):
        self.out = open(OUT / f"{name}.out", "w")
        command = f"$ cd {WORK} && {BIN} --mode acp --session-dir {SESSIONS} {' '.join(args)}"
        self.out.write(command + "\n")
        self.child = subprocess.Popen(
            [BIN, "--mode", "acp", "--session-dir", str(SESSIONS), *args],
            cwd=WORK, text=True, env=ENV, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
            stderr=open(OUT / f"stderr-{name}.log", "w"))
        self.start = time.time()
        self.lock = threading.Lock()
        self.frames = []
        self.arrived = threading.Condition(self.lock)
        self.ids = itertools.count(1)
        threading.Thread(target=self._read, daemon=True).start()
        self.request("initialize", {"protocolVersion": 1, "clientCapabilities": {}}, timeout=120)
        # ACP hosts one session per connection: with --resume, session/new
        # reopens the saved conversation. `sessionId` is the ACP key for this
        # connection; `_meta.saved` names the conversation on disk.
        answer = self.request("session/new", {"cwd": str(WORK), "mcpServers": []}, timeout=120)
        self.session_id = answer["result"]["sessionId"]
        self.saved = (answer["result"].get("_meta", {}).get("unharnessed", {})
                      .get("saved") or {})

    def _read(self):
        for line in self.child.stdout:
            if line.strip():
                frame = json.loads(line)
                self.out.write(f"{time.time() - self.start:6.2f} < {json.dumps(frame)}\n")
                self.out.flush()
                with self.lock:
                    self.frames.append(frame)
                    self.arrived.notify_all()

    def send(self, method, params=None):
        request_id = next(self.ids)
        frame = {"jsonrpc": "2.0", "id": request_id, "method": method, "params": params or {}}
        self.out.write(f"{time.time() - self.start:6.2f} > {json.dumps(frame)}\n")
        self.out.flush()
        self.child.stdin.write(json.dumps(frame) + "\n")
        self.child.stdin.flush()
        return request_id

    def answer(self, request_id, timeout=420):
        deadline = time.time() + timeout
        with self.lock:
            while True:
                found = next((frame for frame in self.frames
                              if frame.get("id") == request_id and "method" not in frame), None)
                if found is not None:
                    return found
                if time.time() > deadline:
                    raise TimeoutError(f"no answer to {request_id}")
                self.arrived.wait(0.2)

    def request(self, method, params=None, timeout=420):
        return self.answer(self.send(method, params), timeout)

    def prompt(self, text):
        return self.request("session/prompt", {"sessionId": self.session_id,
                                               "prompt": [{"type": "text", "text": text}]})

    def outputs(self):
        with self.lock:
            frames = list(self.frames)
        found = []
        for frame in frames:
            update = (frame.get("params") or {}).get("update") or {}
            if update.get("sessionUpdate") != "tool_call_update":
                continue
            if update.get("status") != "completed":
                continue
            content = update.get("content") or [{}]
            found.append(content[0].get("content", {}).get("text", ""))
        return found

    def sessions(self):
        return "".join(path.read_text() for path in SESSIONS.rglob("*.jsonl"))

    def close(self):
        self.request("session/close", {"sessionId": self.session_id}, timeout=120)
        self.child.stdin.close()
        self.child.wait(timeout=60)


def ledger_rows(text):
    rows = []
    for line in text.splitlines():
        if "thread_ledger_state" not in line:
            continue
        try:
            row = json.loads(line)
        except json.JSONDecodeError:
            continue
        rows.append(row)
    return rows


def scenario():
    agent = Agent("write")
    agent.prompt(
        "Execute this Python in the ipython tool, exactly as written, and report the result:\n"
        + WRITE_CODE)
    rows = ledger_rows(agent.sessions())
    check("the real model wrote durable ledger notes",
          bool(rows) and all(note in agent.sessions() for note in NOTES),
          f"rows={len(rows)}; outputs={agent.outputs()[-1:]}")
    check("the real model's kernel read shows both notes",
          any(all(note in text for note in NOTES) for text in agent.outputs()),
          agent.outputs()[-2:])

    agent.prompt("/compact")
    check("the real summarizer received the ledger as guidance",
          TRACE.exists() and any(
              json.loads(line.split("compaction-trace: ", 1)[-1]).get("phase") == "compact.enter"
              and json.loads(line.split("compaction-trace: ", 1)[-1]).get("detail", {}).get(
                  "customInstructions") is True
              for line in TRACE.read_text().splitlines() if "compact.enter" in line),
          TRACE.read_text()[:500] if TRACE.exists() else "no trace")
    compaction = [line for line in agent.sessions().splitlines()
                  if '"type":"compaction"' in line or '"type": "compaction"' in line]
    check("the real summarizer's compaction carries the notes verbatim",
          bool(compaction) and all("[task-ledger]" in row and note in row
                                   for row in compaction for note in NOTES),
          [row[:300] for row in compaction])

    agent.prompt("Read the ledger again with this exact Python in ipython:\n" + READ_CODE)
    check("the ledger is readable after a real compaction",
          any(all(note in text for note in NOTES) for text in agent.outputs()),
          agent.outputs()[-2:])
    path = next(SESSIONS.glob("*.jsonl"))
    saved_id = agent.saved.get("sessionId")
    agent.close()

    resumed = Agent("resume", args=("--resume", str(path)))
    check("--resume reopened the same conversation",
          resumed.saved.get("sessionId") == saved_id,
          (resumed.saved, saved_id))
    resumed.prompt("Read the ledger with this exact Python in ipython:\n" + READ_CODE)
    check("the ledger is readable after --resume with the real model",
          any(all(note in text for note in NOTES) for text in resumed.outputs()),
          resumed.outputs()[-2:])
    check("the resumed session announces the restored ledger",
          "task_ledger_restored" in resumed.sessions())
    resumed.close()


if __name__ == "__main__":
    scenario()
    print(("FAILED: " + ", ".join(FAILED)) if FAILED else "ALL REAL-MODEL LEDGER E2E CHECKS PASSED")
    sys.exit(1 if FAILED else 0)
