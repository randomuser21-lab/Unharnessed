#!/usr/bin/env python3
"""End-to-end check of the durable task ledger on the real binary.

Drives ACP with the faux provider (no network) and a real kernel: write
durable notes, check validation errors and the entry cap, compact the
session, verify the notes were spliced verbatim into the compaction summary,
then reopen it with --resume and read them again. Each phase writes
<out-dir>/<name>.out: the command, then every ACP frame with its seconds
since start.

usage: scripts/unharnessed-ledger-e2e.py <out-dir>

UNHARNESSED_BIN picks the binary under test (default target/debug/unharnessed).
"""
import itertools
import json
import os
import shutil
import subprocess
import sys
import threading
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
BIN = str(Path(os.environ.get("UNHARNESSED_BIN", ROOT / "target/debug/unharnessed")).resolve())
OUT = Path(sys.argv[1]).resolve()
OUT.mkdir(parents=True, exist_ok=True)
ENV = {
    name: value
    for name, value in os.environ.items()
    if not name.endswith(("_API_KEY", "_TOKEN")) and not name.startswith("UNHARNESSED_")
}
(OUT / "tmp").mkdir(parents=True, exist_ok=True)
# This box's /tmp is a small zram volume shared with other agents; keep
# every temporary file of the scenario on the worktree's disk instead.
TRACE = OUT / "compact-trace.jsonl"
ENV.update(UNHARNESSED_KERNEL_VENV=str(OUT / "kernel-venv"), UNHARNESSED_OFFLINE="1",
           DO_NOT_TRACK="1", TMPDIR=str(OUT / "tmp"), TEMP=str(OUT / "tmp"),
           TMP=str(OUT / "tmp"), UH_COMPACTION_TRACE=str(TRACE))
FAILED = []


def check(name, ok, detail=""):
    print(("PASS  " if ok else "FAIL  ") + name + ("" if ok else f" ({detail})"), flush=True)
    if not ok:
        FAILED.append(name)


def cell(code):
    return {"content": [{"type": "toolCall", "name": "ipython", "arguments": {"code": code}}]}


def unharnessed(update):
    return update.get("_meta", {}).get("unharnessed", {})


class Agent:
    """One ACP process in its own agent dir and HOME (shared with `home`)."""

    def __init__(self, name, responses, settings=None, home=None, work="work", args=(), load=None):
        base = OUT / (home or name)
        if home is None:
            shutil.rmtree(base, ignore_errors=True)
        self.agent_dir = base / "agent"
        self.home = base / "home"
        self.work = base / work
        for folder in (self.agent_dir, self.home, self.work):
            folder.mkdir(parents=True, exist_ok=True)
        if settings is not None:
            (self.agent_dir / "settings.json").write_text(json.dumps(settings))
        extra = {"UNHARNESSED_CODING_AGENT_DIR": str(self.agent_dir), "HOME": str(self.home),
                 "UNHARNESSED_KERNEL_VENV": str(OUT / "kernel-venv"),
                 "UNHARNESSED_FAUX_SCRIPT": json.dumps(dict(responses=responses)),
                 "UNHARNESSED_PACKAGE_DIR": str(ROOT)}
        self.out = open(OUT / f"{name}.out", "w")
        command = " ".join(f"{key}='{value}'" for key, value in extra.items())
        self.out.write(f"$ cd {self.work} && {command} {BIN} --mode acp {' '.join(args)}\n")
        self.child = subprocess.Popen(
            [BIN, "--mode", "acp", *args], cwd=self.work, text=True,
            env=dict(ENV, **extra), stdin=subprocess.PIPE, stdout=subprocess.PIPE,
            stderr=open(base / f"stderr-{name}.log", "w"))
        self.start = time.time()
        self.lock = threading.Lock()
        self.frames = []
        self.arrived = threading.Condition(self.lock)
        self.ids = itertools.count(1)
        threading.Thread(target=self._read, daemon=True).start()
        self.request("initialize", {"protocolVersion": 1, "clientCapabilities": {}})
        self.session_id = None
        if load:
            self.request("session/load", {"sessionId": load, "cwd": str(self.work), "mcpServers": []})
            self.session_id = load
        else:
            answer = self.request("session/new", {"cwd": str(self.work), "mcpServers": []})
            self.session_id = answer["result"]["sessionId"]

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

    def answer(self, request_id, timeout=180):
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

    def request(self, method, params=None, timeout=180):
        return self.answer(self.send(method, params), timeout)

    def prompt(self, text):
        return self.request("session/prompt", {"sessionId": self.session_id,
                                               "prompt": [{"type": "text", "text": text}]})

    def updates(self):
        with self.lock:
            frames = list(self.frames)
        return [frame["params"]["update"] for frame in frames
                if frame.get("method") == "session/update"]

    def outputs(self, include_failed=False):
        found = []
        for update in self.updates():
            if update.get("sessionUpdate") == "tool_call_update" and (
                update.get("status") == "completed"
                or (include_failed and update.get("status") == "failed")
            ):
                content = update.get("content") or [{}]
                found.append(content[0].get("content", {}).get("text", ""))
        return found

    def sessions(self):
        return "".join(path.read_text() for path in self.agent_dir.rglob("*.jsonl"))

    def close(self):
        if self.session_id:
            self.request("session/close", {"sessionId": self.session_id})
        self.child.stdin.close()
        code = self.child.wait(timeout=60)
        self.out.close()
        return code


def json_outputs(agent):
    parsed = []
    for raw in agent.outputs():
        for line in raw.splitlines():
            line = line.strip()
            if line.startswith("{") and line.endswith("}"):
                try:
                    parsed.append(json.loads(line))
                except json.JSONDecodeError:
                    pass
    return parsed


NOTES = [
    "decision: use the v2 API because v1 fails above 8k tokens",
    "ruled_out: JSON round-trip loses Decimal, see test_inventory.py:42",
    "exact: normalize_sku raises ValueError on an empty string",
]
ADD = "import json\n" + "\n".join(
    f"print(json.dumps(await ledger.add({kind!r}, {text!r})))" for kind, text in [
        ("decision", NOTES[0]), ("ruled_out", NOTES[1]), ("exact_string", NOTES[2]),
    ]
)
ERRORS = ("import json\n"
          "for label, call in [\n"
          "    ('type', lambda: ledger.add(123)),\n"
          "    ('empty', lambda: ledger.add('decision', '   ')),\n"
          "    ('kind', lambda: ledger.add('nope', 'x')),\n"
          "    ('id', lambda: ledger.remove(999)),\n"
          "]:\n"
          "    try:\n"
          "        await call()\n"
          "        print(label + ': NO ERROR')\n"
          "    except Exception as error:\n"
          "        print(label + ': ' + type(error).__name__ + ': ' + str(error))\n"
          "for index in range(30):\n"
          "    try:\n"
          "        await ledger.add('decision', f'filler {index}')\n"
          "    except RuntimeError as error:\n"
          "        print('cap: ' + str(error))\n"
          "        break\n"
          "print(json.dumps(await ledger.clear()))")


def scenario_main():
    responses = [
        cell("import json\nprint(json.dumps(await ledger.list()))"), "Ledger read.",
        cell(ADD), "Notes recorded.",
        cell(ERRORS), "Errors checked.",
        cell(ADD), "Notes restored.",
        # The cut splits the last turn: two summarizer calls.
        "Summary: the ledger was written and checked.",
        "Turn context: the notes were restored.",
        cell("import json\nprint(json.dumps(await ledger.list()))"), "Ledger survived compaction.",
    ]
    agent = Agent("main", responses, settings={"compaction": {"enabled": True, "keepRecentTokens": 10}})
    agent.prompt("read the ledger")
    agent.prompt("record the notes")
    agent.prompt("check the validation errors")
    agent.prompt("restore the notes")
    replies = json_outputs(agent)
    check("ledger.list on a fresh session", replies and replies[0] == {"entries": []}, replies[:1])
    created = next((reply for reply in replies if len(reply.get("entries", [])) == 3), {})
    check("ledger.add returns 1-based ids and exact verbatim text",
          [entry["id"] for entry in created.get("entries", [])] == [1, 2, 3]
          and [entry["text"] for entry in created.get("entries", [])] == NOTES,
          created)
    text = "\n".join(agent.outputs())
    check("invalid types, kinds, texts and ids are rejected explicitly",
          all(fragment in text for fragment in [
              "type: TypeError", "empty: ValueError", "kind: ValueError",
              "id: RuntimeError", "no ledger entry with id 999",
          ]), text[-1500:])
    check("the entry cap is enforced", "cap: ledger is full (at most 24 entries)" in text,
          text[-1500:])
    # Ids are never reused: the 24 filler entries and the clear pushed the
    # restored notes to 25-27, and those ids must survive the compaction.
    restored = next((reply for reply in reversed(replies)
                     if len(reply.get("entries", [])) == 3), {})
    expected_ids = [entry["id"] for entry in restored.get("entries", [])]

    agent.prompt("/compact")
    agent.prompt("read the ledger after compaction")
    replies = json_outputs(agent)
    after = replies[-1] if replies else {}
    check("the ledger survives /compact with ids and text intact",
          [entry["text"] for entry in after.get("entries", [])] == NOTES
          and [entry["id"] for entry in after.get("entries", [])] == expected_ids, after)
    rows = []
    for line in agent.sessions().splitlines():
        try:
            row = json.loads(line)
        except json.JSONDecodeError:
            continue
        if row.get("type") == "compaction":
            rows.append(json.dumps(row))
    check("a compaction row was persisted", bool(rows), len(rows))
    check("all notes are spliced verbatim into the compaction summary",
          bool(rows) and all("[task-ledger]" in row and note in row
                             for row in rows for note in NOTES),
          [row[:400] for row in rows])
    entered = []
    for line in TRACE.read_text().splitlines():
        try:
            row = json.loads(line.split("compaction-trace: ", 1)[-1])
        except json.JSONDecodeError:
            continue
        if row.get("phase") == "compact.enter":
            entered.append(row.get("detail", {}))
    check("the ledger became the summarizer's guidance (no explicit /compact focus)",
          bool(entered) and all(item.get("customInstructions") is True for item in entered),
          entered)
    listed = agent.request("session/list", {})["result"]["sessions"]
    saved = listed[0]
    path = unharnessed(saved).get("path", "")
    session_id = saved["sessionId"]
    check("the session file is on disk", Path(path).is_file(), path)
    # Exit-code assertions are omitted: the pre-existing todo E2E shows the
    # same teardown panic on this binary, unrelated to the ledger.
    agent.close()
    return path, session_id


def scenario_resume(path, session_id):
    reader = Agent("resume", [
        cell("import json\nprint(json.dumps(await ledger.list()))"), "Ledger survived the resume.",
    ], home="main", args=("--resume", path), load=session_id)
    reader.prompt("read the ledger after resume")
    replies = json_outputs(reader)
    check("the ledger survives a --resume in a new process",
          replies and [entry["text"] for entry in replies[-1].get("entries", [])] == NOTES, replies)
    # Next-turn custom rows ride the turn's context and are persisted in the
    # session file; they are filtered out of the provider request (and thus
    # absent from ACP text frames) by design.
    check("the resumed session announces the restored ledger",
          "task_ledger_restored" in reader.sessions())
    reader.close()


if __name__ == "__main__":
    path, session_id = scenario_main()
    scenario_resume(path, session_id)
    print(("FAILED: " + ", ".join(FAILED)) if FAILED else "ALL LEDGER E2E CHECKS PASSED")
    sys.exit(1 if FAILED else 0)
