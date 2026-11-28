#!/usr/bin/env python3
"""End-to-end checks of the path the terminal driver takes on the real debug
binary: one full ACP prompt whose model calls the `ipython` tool, then a
terminal relaunch with `--continue` and the same `--session-dir`, which must
load that conversation instead of starting a new one.

usage: scripts/unharnessed-terminal-path-e2e.py <out-dir>

The faux provider answers both parts; nothing reaches the network. Each part
gets its own agent dir and HOME under <out-dir>, and the kernel venv is shared
there. The first part writes <out-dir>/acp.out, the second the terminal's
recordings and <out-dir>/tui.out. Exits non-zero when a check fails.
"""
import json
import os
import re
import select
import shutil
import subprocess
import sys
import threading
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
BIN = os.environ.get("UNHARNESSED_BIN", str(ROOT / "target/debug/unharnessed"))
OUT = Path(sys.argv[1]).resolve()
OUT.mkdir(parents=True, exist_ok=True)
ENV = {
    name: value
    for name, value in os.environ.items()
    if not name.endswith(("_API_KEY", "_TOKEN")) and not name.startswith("UNHARNESSED_")
}
ENV.update(UNHARNESSED_KERNEL_VENV=str(OUT / "kernel-venv"), UNHARNESSED_OFFLINE="1", DO_NOT_TRACK="1")
FAILED = []


def check(name, ok, detail=""):
    print(("PASS  " if ok else "FAIL  ") + name + ("" if ok or detail == "" else f" ({detail})"))
    if not ok:
        FAILED.append(name)


def sandbox(name, script):
    base = OUT / name
    shutil.rmtree(base, ignore_errors=True)
    agent, home, work = base / "agent", base / "home", base / "work"
    sessions = base / "sessions"
    for folder in (agent, home, work, sessions):
        folder.mkdir(parents=True, exist_ok=True)
    env = dict(ENV, UNHARNESSED_CODING_AGENT_DIR=str(agent), HOME=str(home),
               UNHARNESSED_FAUX_SCRIPT=json.dumps(script), TERM="xterm-256color", COLORTERM="truecolor")
    return base, env, work, sessions


FIRST = "Show me six times seven"
ANSWER = "The answer is forty-two."
SCRIPT = {
    "responses": [
        {"content": [{"type": "toolCall", "name": "ipython", "arguments": {"code": "print(6 * 7)"}}]},
        {"content": [{"type": "text", "text": ANSWER}]},
        {"content": [{"type": "text", "text": "A later answer."}]},
    ],
    "repeatLastResponse": True,
    "modelName": "Faux Model",
}
FLAGS = ["--session-dir", None, "--model", "faux-1", "--append-system-prompt", "mx brief"]


class Acp:
    """One `--mode acp` process, with every frame kept in order."""

    def __init__(self, env, work, sessions, log):
        args = [BIN, "--mode", "acp", *[str(sessions) if a is None else a for a in FLAGS]]
        log.write("$ " + " ".join(args) + "\n")
        self.log = log
        self.child = subprocess.Popen(args, cwd=work, text=True, env=env, stdin=subprocess.PIPE,
                                      stdout=subprocess.PIPE, stderr=subprocess.PIPE)
        self.frames = []
        self.ready = threading.Condition()
        self.ids = 0
        threading.Thread(target=self._read, daemon=True).start()

    def _read(self):
        for line in self.child.stdout:
            frame = json.loads(line)
            self.log.write("< " + json.dumps(frame) + "\n")
            self.log.flush()
            with self.ready:
                self.frames.append(frame)
                self.ready.notify_all()

    def request(self, method, params):
        self.ids += 1
        frame = {"jsonrpc": "2.0", "id": self.ids, "method": method, "params": params}
        self.log.write("> " + json.dumps(frame) + "\n")
        self.log.flush()
        self.child.stdin.write(json.dumps(frame) + "\n")
        self.child.stdin.flush()
        deadline = time.time() + 120
        with self.ready:
            while True:
                answer = next((f for f in self.frames if f.get("id") == self.ids and "method" not in f), None)
                if answer is not None:
                    return answer
                if time.time() > deadline:
                    raise TimeoutError(f"no answer to {method}")
                self.ready.wait(0.1)

    def close(self):
        self.child.stdin.close()
        return self.child.wait(timeout=60)


def acp_part():
    _, env, work, sessions = sandbox("acp", SCRIPT)
    log = open(OUT / "acp.out", "w")
    client = Acp(env, work, sessions, log)
    init = client.request("initialize", {"protocolVersion": 1, "clientCapabilities": {},
                                         "clientInfo": {"name": "mx-path-e2e", "title": "mx path", "version": "0"}})
    check("acp: the real binary initializes over stdio", init["result"]["protocolVersion"] == 1, init)
    new = client.request("session/new", {"cwd": str(work), "mcpServers": []})
    session = new["result"]["sessionId"]
    answer = client.request("session/prompt", {"sessionId": session, "prompt": [
        {"type": "text", "text": "What is six times seven?"}]})
    updates = [f["params"]["update"] for f in client.frames
               if f.get("method") == "session/update" and f["params"].get("sessionId") == session]
    calls = [u for u in updates if u["sessionUpdate"] == "tool_call"]
    done = [u for u in updates if u["sessionUpdate"] == "tool_call_update"]
    output = done[0].get("content", [{}])[0].get("content", {}).get("text", "") if done else ""
    text = "".join(u["content"]["text"] for u in updates if u["sessionUpdate"] == "agent_message_chunk")
    check("acp: the prompt calls the ipython tool with Python code",
          len(calls) == 1 and calls[0]["rawInput"] == {"code": "print(6 * 7)"}, calls)
    check("acp: the tool returns the kernel's output",
          len(done) == 1 and done[0]["status"] == "completed" and output.strip() == "42", done)
    check("acp: the full prompt streams its answer and ends the turn",
          text == ANSWER and answer["result"] == {"stopReason": "end_turn"}, (text, answer))
    check("acp: the session is written in the driver's --session-dir",
          len(list(sessions.rglob("*.jsonl"))) == 1, list(sessions.rglob("*.jsonl")))
    client.request("session/close", {"sessionId": session})
    check("acp: the agent exits cleanly", client.close() == 0)
    log.close()


ANSI = re.compile(r"\x1b\[[0-9;?]*[ -/]*[@-~]|\x1b\][^\x07]*\x07")


def terminal(env, work, sessions, args, record=None):
    """`unharnessed ...` in a pseudo-terminal; the raw frames are kept."""
    child_env = dict(env)
    if record:
        child_env["UNHARNESSED_TUI_RECORD"] = str(record)
    pid, fd = os.forkpty()
    if pid == 0:
        os.chdir(work)
        os.execve(BIN, [BIN, *args], child_env)
    import fcntl
    import struct
    import termios
    fcntl.ioctl(fd, termios.TIOCSWINSZ, struct.pack("HHHH", 36, 120, 0, 0))
    raw = b""

    def read(seconds):
        nonlocal raw
        end = time.time() + seconds
        while time.time() < end:
            ready, _, _ = select.select([fd], [], [], 0.05)
            if not ready:
                continue
            try:
                data = os.read(fd, 65536)
            except OSError:
                return
            if not data:
                return
            raw += data

    def shown():
        return ANSI.sub("", raw.decode("utf-8", "replace"))

    def contains(word):
        # The TUI places spans with cursor moves, so a run of words may be
        # split by controls the emulator acts on but a raw capture does not.
        return word in shown() or re.sub(r"\s+", "", word) in re.sub(r"\s+", "", shown())

    def wait_for(words, timeout=120):
        end = time.time() + timeout
        while any(not contains(word) for word in words) and time.time() < end:
            read(0.1)
        return all(contains(word) for word in words)

    def quit():
        os.write(fd, b"\x11")  # Ctrl+Q
        read(1.0)
        try:
            os.close(fd)
        except OSError:
            pass
        _, status = os.waitpid(pid, 0)
        return os.waitstatus_to_exitcode(status)

    return wait_for, quit, shown


def sent(record, method):
    frames = []
    for line in Path(record).read_text().splitlines():
        parts = line.strip().split(" ", 2)
        if len(parts) == 3 and parts[1] == ">":
            frames.append(json.loads(parts[2]))
    return [frame for frame in frames if frame.get("method") == method]


def tui_part():
    _, env, work, sessions = sandbox("tui", SCRIPT)
    args = [FIRST, *[str(sessions) if a is None else a for a in FLAGS]]
    wait_for, quit_, screen = terminal(env, work, sessions, args)
    opened = wait_for([FIRST, ANSWER])
    check("terminal: the launch's task is answered in the real TUI",
          opened and "1 cell" in screen(), screen()[-400:])
    check("terminal: Ctrl+Q leaves cleanly", quit_() == 0)
    saved = list(sessions.rglob("*.jsonl"))
    check("terminal: --session-dir holds the conversation", len(saved) == 1, saved)

    record = OUT / "tui-resume.rec"
    resume = ["--continue", *[str(sessions) if a is None else a for a in FLAGS]]
    wait_for, quit_, screen = terminal(env, work, sessions, resume, record=record)
    back = wait_for([FIRST, ANSWER])
    check("terminal: --continue replays the conversation in the same --session-dir",
          back, screen()[-400:])
    check("terminal: it loads that session, it does not start a new one",
          len(sent(record, "session/load")) == 1 and sent(record, "session/new") == [],
          [f["method"] for f in sent(record, "session/load") + sent(record, "session/new")])
    check("terminal: the resumed TUI leaves cleanly", quit_() == 0)


acp_part()
tui_part()
print("\nall passed" if not FAILED else f"\n{len(FAILED)} failed")
sys.exit(1 if FAILED else 0)
