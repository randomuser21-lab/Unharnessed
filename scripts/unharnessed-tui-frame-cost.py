#!/usr/bin/env python3
"""What the TUI's animations cost: CPU and RSS of the real binary in a pty.

Manual tool, standard library only. Runs `target/debug/unharnessed` in a
pseudo-terminal against the faux provider (no network) and samples, from
/proc, the CPU time and RSS of the TUI and every process under it, phase by
phase:

  idle    nothing moves: the screen is redrawn when the wall clock turns (1 Hz)
  lively  a key was pressed, nothing on screen changes: the frame pace
          (FRAME = 33 ms) keeps running, and only the diff is skipped
  stream  an answer streams in: every frame lays the text out again and
          writes what changed
  big     after six long turns: the same pace over a long conversation
  rest    the session ends: what the process held is given back

Each phase reports CPU % of one core (whole process tree), the frames the
pace implies, the microseconds of CPU per frame, RSS before/after, and the
bytes written to the terminal per second.

usage:
  scripts/unharnessed-tui-frame-cost.py <out-dir> [--cols N] [--rows N]
"""

from __future__ import annotations

import json
import os
import resource
import select
import shutil
import struct
import sys
import time
import tempfile
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
os.environ.setdefault("TMPDIR", tempfile.gettempdir())
BIN = os.environ.get("UNHARNESSED_BIN", str(ROOT / "target/debug/unharnessed"))
CLK = os.sysconf("SC_CLK_TCK")
PAGE = os.sysconf("SC_PAGE_SIZE")

FRAME = 0.033  # desk::FRAME, the pace while something moves
IDLE = 0.250  # live::IDLE, the pace while something only breathes

ANSWER = (
    "The animation model here is a function of the clock: every frame is "
    "rebuilt from the wall time, so nothing is remembered between frames "
    "except what the layout kept. "
) * 10 + "END-OF-ANSWER."

SCRIPT = {
    "responses": [{"content": [{"type": "text", "text": ANSWER}]}],
    "repeatLastResponse": True,
    "tokensPerSecond": 60,
    "modelName": "Faux Model",
}


def proc_tree(root: int) -> tuple[float, int, int, float]:
    """CPU s of the whole tree, its RSS KiB, its size, and the TUI's own CPU s."""
    table = {}
    for name in os.listdir("/proc"):
        if not name.isdigit():
            continue
        pid = int(name)
        try:
            raw = open(f"/proc/{pid}/stat", "rb").read()
            fields = raw[raw.rindex(b")") + 2 :].split()
            table[pid] = (int(fields[1]), int(fields[11]), int(fields[12]), int(fields[21]))
        except (OSError, ValueError, IndexError):
            continue
    cpu = 0.0
    own = 0.0
    rss = 0
    count = 0
    stack = [root]
    seen = set()
    while stack:
        pid = stack.pop()
        if pid in seen or pid not in table:
            continue
        seen.add(pid)
        parent, utime, stime, pages = table[pid]
        cpu += (utime + stime) / CLK
        if pid == root:
            own = (utime + stime) / CLK
        rss += pages * PAGE // 1024
        count += 1
        stack.extend(p for p, entry in table.items() if entry[0] == pid)
    return cpu, rss, count, own


class Tui:
    def __init__(self, env, work, args, cols, rows):
        import fcntl
        import termios

        self.pid, self.fd = os.forkpty()
        if self.pid == 0:
            os.chdir(work)
            try:
                os.execve(BIN, [BIN, *args], env)
            finally:
                os._exit(127)
        fcntl.ioctl(self.fd, termios.TIOCSWINSZ, struct.pack("HHHH", rows, cols, 0, 0))
        self.raw = b""

    def read(self, seconds):
        end = time.time() + seconds
        while time.time() < end:
            ready, _, _ = select.select([self.fd], [], [], 0.05)
            if not ready:
                continue
            try:
                data = os.read(self.fd, 1 << 16)
            except OSError:
                return False
            if not data:
                return False
            self.raw += data
        return True

    def shown(self):
        import re

        strip = re.compile(r"\x1b\[[0-9;?]*[ -/]*[@-~]|\x1b\][^\x07]*\x07")
        return strip.sub("", self.raw.decode("utf-8", "replace"))

    def wait_for(self, words, timeout=180):
        end = time.time() + timeout
        while time.time() < end:
            text = self.shown()
            if all(word in text for word in words):
                return True
            if not self.read(0.1):
                return False
        return False

    def send(self, data: bytes):
        # Bytes read by the emulator rather than by us: keep the count right.
        os.write(self.fd, data)

    def quit(self):
        os.write(self.fd, b"\x11")  # Ctrl+Q
        self.read(1.0)
        try:
            os.close(self.fd)
        except OSError:
            pass
        _, status = os.waitpid(self.pid, 0)
        return os.waitstatus_to_exitcode(status)


def phase(tui: Tui, name: str, seconds: float, during=None) -> dict:
    """Sample the tree over `seconds`, optionally doing `during` after 0.3 s."""
    before = len(tui.raw)
    cpu0, _, procs, own0 = proc_tree(tui.pid)
    start = time.time()
    acted = during is None
    while True:
        left = seconds - (time.time() - start)
        if left <= 0:
            break
        if not acted and time.time() - start >= 0.3:
            during(tui)
            acted = True
        tui.read(min(left, 0.1))
    elapsed = time.time() - start
    cpu1, rss, procs, own1 = proc_tree(tui.pid)
    written = len(tui.raw) - before
    return {
        "phase": name,
        "seconds": round(elapsed, 2),
        "cpu_s": round(cpu1 - cpu0, 4),
        "cpu_pct": round(100.0 * (cpu1 - cpu0) / elapsed, 2),
        "tui_pct": round(100.0 * (own1 - own0) / elapsed, 2),
        "procs": procs,
        "rss_kib": rss,
        "bytes_out": written,
        "bytes_per_s": round(written / elapsed),
        "frames_if_lively": round(elapsed / FRAME),
        "frames_if_idle": round(elapsed / IDLE),
    }


def run(out: Path, cols: int, rows: int) -> int:
    base = out / "run"
    shutil.rmtree(base, ignore_errors=True)
    for folder in ("agent", "home", "work", "sessions"):
        (base / folder).mkdir(parents=True, exist_ok=True)
    env = {
        name: value
        for name, value in os.environ.items()
        if not name.endswith(("_API_KEY", "_TOKEN")) and not name.startswith("UNHARNESSED_")
    }
    env.update(
        UNHARNESSED_CODING_AGENT_DIR=str(base / "agent"),
        HOME=str(base / "home"),
        UNHARNESSED_KERNEL_VENV=str(Path(env["TMPDIR"]) / "frame-cost-kernel-venv"),
        UNHARNESSED_OFFLINE="1",
        DO_NOT_TRACK="1",
        UNHARNESSED_FAUX_SCRIPT=json.dumps(SCRIPT),
        TERM="xterm-256color",
        COLORTERM="truecolor",
    )
    args = ["--session-dir", str(base / "sessions"), "--model", "faux-1"]
    tui = Tui(env, base / "work", [*args, "the first prompt"], cols, rows)
    if not tui.wait_for(["the first prompt"], timeout=240):
        print("FAIL  the TUI never drew the launch's message", file=sys.stderr)
        tui.quit()
        return 1
    if not tui.wait_for(["END-OF-ANSWER"], timeout=240):
        print("FAIL  the launch's answer never finished streaming", file=sys.stderr)
        tui.quit()
        return 1
    # Nothing changes now, but the pace keeps running for SETTLE (4 s) after
    # what came in: that window is a frame at 33 ms with no terminal write.
    tui.read(0.4)
    out_rows = []
    out_rows.append(phase(tui, "settle", 3.0))
    tui.read(6.0)
    out_rows.append(phase(tui, "idle", 5.0))

    # The prompt goes at 0.3 s; the answer streams at 60 tokens a second,
    # so every frame lays the growing text out again and writes the change.
    out_rows.append(phase(tui, "stream", 8.0, during=lambda t: t.send(b"again please\r")))
    if not tui.wait_for(["again please"], timeout=60):
        print("FAIL  the second prompt was never sent", file=sys.stderr)
    tui.read(1.0)
    out_rows.append(phase(tui, "stream-end", 3.0))
    tui.read(4.0)

    # Six more turns, so the pace then runs over a long conversation.
    for turn in range(6):
        tui.send(f"turn {turn} please\r".encode())
        time.sleep(0.3)
    end = time.time() + 180
    while time.time() < end and tui.shown().count("END-OF-ANSWER") < 8:
        if not tui.read(0.5):
            break
    tui.read(6.0)
    out_rows.append(phase(tui, "big", 5.0))
    out_rows.append(phase(tui, "big-lively", 4.0, during=lambda t: t.send(b"\x1b[D")))
    code = tui.quit()
    peak = resource.getrusage(resource.RUSAGE_CHILDREN).ru_maxrss
    out_rows.append({"phase": "exit", "code": code, "peak_rss_kib": peak,
                     "answers": tui.shown().count("END-OF-ANSWER")})

    (out / "phases.json").write_text(json.dumps(out_rows, indent=2))
    head = f"{'phase':<12}{'s':>6}{'cpu %':>8}{'tui %':>8}{'rss KiB':>10}{'KiB/s':>9}"
    print(head)
    print("-" * len(head))
    by = {}
    for row in out_rows:
        if row["phase"] == "exit":
            print(f"TUI exit code {row['code']}, peak RSS of any child {row['peak_rss_kib']} KiB,"
                  f" answers seen {row['answers']}")
            continue
        by[row["phase"]] = row
        print(
            f"{row['phase']:<12}{row['seconds']:>6.1f}{row['cpu_pct']:>8.2f}{row['tui_pct']:>8.2f}"
            f"{row['rss_kib']:>10}{row['bytes_per_s'] / 1024:>9.1f}"
        )
    # One frame's cost, from the two paces: idle draws once a second, lively 30 times.
    for pair, label in ((("idle", "settle"), "short"), (("big", "big-lively"), "long")):
        if all(name in by for name in pair):
            slow, fast = (by[name]["cpu_s"] for name in pair)
            frames = round(by[pair[1]]["seconds"] / FRAME) - round(by[pair[0]]["seconds"] * 1.0)
            print(f"\n{label} conversation: one frame of the pace costs "
                  f"{(fast - slow) * 1e6 / max(frames, 1):.0f} us of CPU "
                  f"({frames} frames, {fast:.2f} s vs {slow:.2f} s)")
    return 0


def main() -> int:
    if len(sys.argv) < 2:
        print(__doc__, file=sys.stderr)
        return 2
    out = Path(sys.argv[1]).resolve()
    out.mkdir(parents=True, exist_ok=True)
    cols = 120
    rows = 36
    args = sys.argv[2:]
    if "--cols" in args:
        cols = int(args[args.index("--cols") + 1])
    if "--rows" in args:
        rows = int(args[args.index("--rows") + 1])
    return run(out, cols, rows)


if __name__ == "__main__":
    sys.exit(main())
