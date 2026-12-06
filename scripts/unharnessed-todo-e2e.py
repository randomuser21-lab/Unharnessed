#!/usr/bin/env python3
"""End-to-end check of the persistent todo skill on the real binary.

Drives ACP with the faux provider (no network) and a real kernel: create a
plan, update and complete an item, check validation errors and the goal
link, compact the session, then reopen it with --resume and read the plan
again. Each phase writes <out-dir>/<name>.out: the command, then every ACP
frame with its seconds since start.

usage: scripts/unharnessed-todo-e2e.py <out-dir>

UNHARNESSED_BIN picks the binary under test (default target/debug/unharnessed).
UNHARNESSED_BASE_BIN, when set, is probed first to record the pre-change
behaviour (no todo skill in the inventory).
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
BASE_BIN = os.environ.get("UNHARNESSED_BASE_BIN")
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
ENV.update(UNHARNESSED_KERNEL_VENV=str(OUT / "kernel-venv"), UNHARNESSED_OFFLINE="1",
           DO_NOT_TRACK="1", TMPDIR=str(OUT / "tmp"), TEMP=str(OUT / "tmp"),
           TMP=str(OUT / "tmp"))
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

    def __init__(self, name, responses, settings=None, home=None, work="work", args=(), load=None,
                 script=None, binary=BIN, venv=None, package_dir=True):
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
                 "UNHARNESSED_KERNEL_VENV": str(OUT / (venv or "kernel-venv")),
                 "UNHARNESSED_FAUX_SCRIPT": json.dumps(dict(script or {}, responses=responses))}
        if package_dir:
            extra["UNHARNESSED_PACKAGE_DIR"] = str(ROOT)
        self.out = open(OUT / f"{name}.out", "w")
        command = " ".join(f"{key}='{value}'" for key, value in extra.items())
        self.out.write(f"$ cd {self.work} && {command} {binary} --mode acp {' '.join(args)}\n")
        self.child = subprocess.Popen(
            [binary, "--mode", "acp", *args], cwd=self.work, text=True,
            env=dict(ENV, **extra), stdin=subprocess.PIPE, stdout=subprocess.PIPE,
            stderr=open(base / f"stderr-{name}.log", "w"))
        self.start = time.time()
        self.lock = threading.Lock()
        self.frames = []
        self.arrived = threading.Condition(self.lock)
        self.ids = itertools.count(1)
        threading.Thread(target=self._read, daemon=True).start()
        self.initialized = self.request("initialize", {"protocolVersion": 1, "clientCapabilities": {}})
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


def baseline_probe():
    if not BASE_BIN:
        return
    probe = Agent("baseline", [cell("import todo"), "no todo here"], binary=BASE_BIN,
                  venv="kernel-venv-baseline", package_dir=False)
    probe.prompt("probe the todo skill")
    text = "\n".join(probe.outputs(include_failed=True))
    commands = [command.get("name") for update in probe.updates()
                if update.get("sessionUpdate") == "available_commands_update"
                for command in update.get("availableCommands", [])]
    check("baseline: the pre-change binary has no pre-imported todo skill",
          "ModuleNotFoundError: No module named 'todo'" in text and "skill:todo" not in commands,
          f"commands: {commands}; output: {text[:400]}")
    probe.close()


def scenario_main():
    setup = "import json, todo\nprint(json.dumps(await todo.list()))"
    add = ("import json\n"
           "print(json.dumps(await todo.add('inspect the failure')))\n"
           "print(json.dumps(await todo.add('implement the fix')))")
    work = ("import json\n"
            "print(json.dumps(await todo.update(1, status='in_progress')))\n"
            "print(json.dumps(await todo.complete(1)))\n"
            "print(json.dumps(await todo.list()))")
    errors = ("import json\n"
              "for label, call in [\n"
              "    ('type', lambda: todo.add(123)),\n"
              "    ('empty', lambda: todo.add('   ')),\n"
              "    ('id', lambda: todo.complete(999)),\n"
              "    ('status', lambda: todo.update(2, status='doing')),\n"
            "]:\n"
              "    try:\n"
              "        await call()\n"
              "        print(label + ': NO ERROR')\n"
              "    except Exception as error:\n"
              "        print(label + ': ' + type(error).__name__ + ': ' + str(error))")
    goal_link = ("import json, goal\n"
                 "await goal.create('ship the fix')\n"
                 "print(json.dumps(await todo.list()))\n"
                 "await goal.complete()")
    after_compact = "import json\nprint(json.dumps(await todo.list()))"
    responses = [
        cell(setup), "Plan read.",
        cell(add), "Plan created.",
        cell(work), "Step one done.",
        cell(errors), "Errors checked.",
        cell(goal_link), "Goal linked.",
        # The cut splits the goal-link turn, so compaction asks the faux
        # provider for two summaries (history + turn context).
        "Summary: a two-step plan was created, step 1 was completed and step 2 is pending.",
        "Turn context: the goal was linked and completed.",
        cell(after_compact), "Plan survived compaction.",
    ]
    agent = Agent("main", responses, settings={"compaction": {"enabled": True, "keepRecentTokens": 10}})
    agent.prompt("read the plan")
    agent.prompt("create the plan")
    agent.prompt("start and finish step one")
    agent.prompt("check the validation errors")
    agent.prompt("link the plan to a goal")
    first = json_outputs(agent)
    check("todo.list on a fresh session", first and first[0] == {"items": [], "goal": None}, first[:1])
    check("todo.add returns the list with 1-based ids",
          len(first) >= 3 and [item["id"] for item in first[2]["items"]] == [1, 2]
          and all(item["status"] == "pending" for item in first[2]["items"]), first[1:3])
    state = next((reply for reply in reversed(first) if reply.get("items")), {})
    check("todo.update/complete move the item through in_progress to done",
          [item["status"] for item in state.get("items", [])] == ["done", "pending"], state)
    text = "\n".join(agent.outputs())
    check("invalid types, ids and statuses are rejected explicitly",
          all(fragment in text for fragment in [
              "type: TypeError", "empty: ValueError", "id: RuntimeError", "status: ValueError",
              "no todo item with id 999"]), text[-1200:])
    linked = next((reply for reply in first if reply.get("goal")), {})
    check("todo.list carries the active goal objective",
          linked.get("goal") == {"objective": "ship the fix", "status": "active"}, linked.get("goal"))

    agent.prompt("/compact")
    agent.prompt("read the plan after compaction")
    replies = json_outputs(agent)
    compacted = replies[-1] if replies else {}
    check("the plan survives /compact",
          [item["status"] for item in compacted.get("items", [])] == ["done", "pending"]
          and compacted.get("goal") == {"objective": "ship the fix", "status": "complete"},
          compacted)
    listed = agent.request("session/list", {})["result"]["sessions"]
    saved = listed[0]
    path = unharnessed(saved).get("path", "")
    session_id = saved["sessionId"]
    check("the session file is on disk", Path(path).is_file(), path)
    check("the agent exits cleanly", agent.close() == 0)
    return path, session_id


def scenario_add_traps():
    """Isolated checks for the two add() traps: the new id is returned at the
    top level, and status= is accepted so a step starts in_progress."""
    created = ("import json\n"
               "plan = await todo.add('already started', status='in_progress')\n"
               "print(json.dumps({'id': plan['id'], 'last': plan['items'][-1]}))\n"
               "new_id = plan['id']\n"
               "print(json.dumps(await todo.complete(new_id)))")
    responses = [cell(created), "Add traps covered."]
    agent = Agent("add-traps", responses)
    agent.prompt("exercise the add traps")
    replies = json_outputs(agent)
    created_reply = next((reply for reply in replies if "id" in reply), {})
    check("todo.add returns the new item id at the top level",
          created_reply.get("id") == 1
          and created_reply.get("last", {}).get("id") == 1, created_reply)
    check("todo.add accepts status= to create an in_progress step",
          created_reply.get("last", {}).get("status") == "in_progress",
          created_reply.get("last"))
    done = next((reply for reply in reversed(replies)
                 if reply.get("items") and reply["items"][0]["status"] == "done"), {})
    check("the captured id drives a later complete()",
          done.get("items", [{}])[0].get("status") == "done", done)
    check("the add-traps agent exits cleanly", agent.close() == 0)
    print("add-traps output:", json.dumps(created_reply))


def scenario_resume(path, session_id):
    reader = Agent("resume", [cell("import json\nprint(json.dumps(await todo.list()))"),
                              "Plan survived the resume."],
                   home="main", args=("--resume", path), load=session_id)
    reader.prompt("read the plan after resume")
    replies = json_outputs(reader)
    check("the plan survives a --resume in a new process",
          replies and [(item["id"], item["text"], item["status"])
                       for item in replies[-1].get("items", [])]
          == [(1, "inspect the failure", "done"), (2, "implement the fix", "pending")], replies)
    check("the resumed agent exits cleanly", reader.close() == 0)


if __name__ == "__main__":
    baseline_probe()
    scenario_add_traps()
    path, session_id = scenario_main()
    scenario_resume(path, session_id)
    print(("FAILED: " + ", ".join(FAILED)) if FAILED else "ALL TODO E2E CHECKS PASSED")
    sys.exit(1 if FAILED else 0)
