#!/usr/bin/env python3
"""What the TUI's animations cost: CPU and RSS of the real binary in a pty.

Manual tool, standard library only. Runs `target/debug/unharnessed` in a
pseudo-terminal against the faux provider (no network) and samples, from
/proc, the CPU time and RSS of the TUI and every process under it, phase by
phase. The paces are read from the crate (`desk::FRAME`, `live::IDLE`), never
guessed here, so what a phase says it measures is what it measures:

  rest-short      a key-less conversation at rest: the screen is redrawn when
                  the wall clock turns (1 Hz) and at no other time
  pace-short      the same conversation, a key pressed that changes nothing
                  visible: the frame pace (FRAME = 100 ms) keeps running and
                  only the diff is skipped
  stream          a long answer streams in (tens of kB of markdown): every
                  frame lays the text out again and writes what changed
  rest-stream     the same, after the answer finished: at rest, as above
  rest-long       after eight turns of long answers: at rest over a long
                  conversation, which is where markdown layout is paid
  pace-long       the same conversation, the pace running

Each phase reports CPU % of one core (whole process tree), the frames that
reached the terminal and their rate, the microseconds of CPU per frame, RSS
before/after, and the bytes written per second. Counted frames are observed,
not derived from the pace: every frame that reaches the terminal is wrapped
in a synchronized update (CSI ?2026 h), and a frame that changes no cell
writes nothing at all. A phase is only taken to be at rest once the pty has
written almost nothing for a while (`Tui.quiet`): counting `END-OF-ANSWER` in
the concatenated output does not mean an answer ended, it means an earlier
one was redrawn.

usage:
  scripts/unharnessed-tui-frame-cost.py <out-dir> [--cols N] [--rows N]

  UNHARNESSED_BIN  the binary to run (default: <checkout>/target/debug/unharnessed)
"""

from __future__ import annotations

import json
import os
import re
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
# `desk::draw` puts every frame that reaches the terminal between a begin and
# an end of synchronized update: this is how a frame is counted from outside.
SYNC = b"\x1b[?2026h"

PACE = re.compile(r"\bconst\s+(FRAME|FRAME_LEAST|IDLE)\b[^=]*=\s*([0-9_]+)")


def paces() -> dict[str, float]:
    """The paces, in seconds, read from the crate that names them.

    A tool that hard-codes them drifts the moment the crate changes (it said
    33 ms while the crate had said 100 for a while), and then every frame
    count it prints, and the verdict built on them, is wrong by that ratio.
    """
    found: dict[str, float] = {}
    for path in sorted((ROOT / "crates/uh-tui/src").rglob("*.rs")):
        for name, value in PACE.findall(path.read_text(encoding="utf-8", errors="replace")):
            found.setdefault(name, int(value.replace("_", "")) / 1000.0)
    missing = {"FRAME", "IDLE"} - found.keys()
    if missing:
        raise SystemExit(
            f"FAIL  {sorted(missing)} is not a const in crates/uh-tui/src: the paces are to be "
            "read from the crate, not guessed"
        )
    return found


PACE_S = paces()
FRAME = PACE_S["FRAME"]  # the pace while something moves
IDLE = PACE_S["IDLE"]  # the pace while something only breathes

SHORT = (
    "The animation model here is a function of the clock: every frame is "
    "rebuilt from the wall time, so nothing is remembered between frames "
    "except what the layout kept. "
) * 10 + "END-OF-ANSWER."


def long_answer() -> str:
    """A realistic long answer: tens of kilobytes of markdown.

    A short answer is blind to the cost that matters most — laying out
    headings, wrapped prose, bullets, inline code, fenced code and quotes is
    what a real answer makes the loop do on every frame of its length.
    """
    rows = [
        "## The loop, the pace and the frame\n",
        "Everything that arrives comes down **one** queue: keys, pastes, the\n"
        "agent's frames, the folder listing. The pace decides *when* a frame is\n"
        "drawn; what arrived decides *whether* one is drawn at all.\n",
        "| what | where | cost |",
        "|---|---|---|",
    ]
    for i in range(40):
        rows.append(f"| chunk {i} | `live/events.rs:{19 + i}` | {i * 37 % 971} us |")
    for step in range(28):
        rows.append(
            f"### Step {step}: the {step}th shape of the same problem\n\n"
            f"A paragraph of prose, because that is what an answer mostly is, and the\n"
            f"layout has to break it into rows of {62 + step % 17} cells and measure every\n"
            f"one of them. Inline `code`, a **bold** clause, and a\n"
            f"[link](https://example.com/{step}) at the end of it.\n\n"
            f"- a bullet, which wraps when it is long enough to wrap, as this one is meant to be\n"
            f"- another bullet, `with code`, and *emphasis* to give the wrap something to do\n"
            f"- a third, short\n\n"
            f"```rust\n"
            f"fn step_{step}(rows: &mut Vec<Row>) {{\n"
            f"    for row in rows.iter_mut().take({step + 1}) {{\n"
            f"        row.wrap({62 + step % 17});\n"
            f"    }}\n"
            f"}}\n"
            f"```\n\n"
            f"> quoted, {step}: a blockquote wraps too, and its bar takes a cell from\n"
            f"> every row it holds.\n"
        )
    rows.append("END-OF-LONG-ANSWER.")
    return "\n".join(rows)


LONG = long_answer()

SCRIPT = {
    # The launch's answer is short, so the short conversation is measured at
    # rest before a long one fills the screen; from the second answer on it is
    # the long one, repeated.
    "responses": [
        {"content": [{"type": "text", "text": SHORT}]},
        {"content": [{"type": "text", "text": LONG}]},
    ],
    "repeatLastResponse": True,
    # A 21 kB answer is ~5 200 tokens: ten seconds of streaming at this rate,
    # which is a stream's length in earnest and still short enough to wait for.
    "tokensPerSecond": 500,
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

    def quiet(self, calm=1.5, low=100, timeout=300):
        """Waits until the pty has written almost nothing for `calm` seconds.

        An answer is done when the screen stops changing, not when its marker
        has been seen: a redrawn row repeats the marker, so counting it in the
        whole output overcounts wildly (it read 58 answers out of 8). At rest
        the loop draws once a second and writes only the cells that changed;
        a streaming answer writes its new text every frame.
        """
        end = time.time() + timeout
        still = 0.0
        while time.time() < end:
            before = len(self.raw)
            if not self.read(0.1):
                return False
            still = still + 0.1 if len(self.raw) - before < low else 0.0
            if still >= calm:
                return True
        return False

    def send(self, data: bytes):
        # Bytes read by the emulator rather than by us: keep the count right.
        os.write(self.fd, data)

    def quit(self):
        os.write(self.fd, b"\x11")  # Ctrl+Q
        # The session hands the terminal back and only then saves its kernel:
        # closing the master under a live TUI SIGHUPs it, which is this
        # script's kill, not the TUI's failure.
        for _ in range(75):
            done, status = os.waitpid(self.pid, os.WNOHANG)
            if done:
                self.close()
                return os.waitstatus_to_exitcode(status)
            self.read(0.2)
        self.close()
        _, status = os.waitpid(self.pid, 0)
        return os.waitstatus_to_exitcode(status)

    def close(self):
        try:
            os.close(self.fd)
        except OSError:
            pass


def phase(tui: Tui, name: str, seconds: float, at: str, during=None) -> dict:
    """Sample the tree over `seconds`, optionally doing `during` after 0.3 s.

    `at` labels what the phase is meant to measure: `rest` (a screen that
    changes nothing, so nothing reaches the terminal) or `pace` (the frame
    pace running over a screen that changes little). The frames column says
    what the terminal actually saw, which is what makes the label checkable.
    """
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
    segment = tui.raw[before:]
    written = len(segment)
    # A frame that reaches the terminal is one the loop laid out: `desk::draw`
    # wraps each in a synchronized update (CSI ?2026 h). A frame that changed
    # no cell writes nothing at all, which is why a rest phase shows none.
    frames = segment.count(SYNC)
    return {
        "phase": name,
        "at": at,
        "seconds": round(elapsed, 2),
        "cpu_s": round(cpu1 - cpu0, 4),
        "cpu_pct": round(100.0 * (cpu1 - cpu0) / elapsed, 2),
        "tui_pct": round(100.0 * (own1 - own0) / elapsed, 2),
        "procs": procs,
        "rss_kib": rss,
        "bytes_out": written,
        "bytes_per_s": round(written / elapsed),
        "frames": frames,
        "fps": round(frames / elapsed, 2),
        "us_per_frame": round((cpu1 - cpu0) * 1e6 / frames) if frames else None,
    }


def check_binary() -> None:
    if not Path(BIN).exists():
        raise SystemExit(
            f"FAIL  no binary at {BIN}: forge build -p uh-cli, or point UNHARNESSED_BIN at one"
        )
    built = Path(BIN).stat().st_mtime
    newest = max((p.stat().st_mtime for p in (ROOT / "crates").rglob("*.rs")), default=0.0)
    if built < newest:
        print(
            f"warn  {BIN} was built {time.strftime('%H:%M', time.localtime(built))} but "
            f"crates/ holds source from {time.strftime('%H:%M', time.localtime(newest))}:"
            " these numbers are of an older tree",
            file=sys.stderr,
        )


def run(out: Path, cols: int, rows: int) -> int:
    check_binary()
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
    if not tui.quiet():
        print("FAIL  the launch's answer never settled", file=sys.stderr)
        tui.quit()
        return 1
    out_rows = []
    turns = 1

    # The short conversation at rest, then the same with the pace running.
    out_rows.append(phase(tui, "rest-short", 5.0, "rest"))
    out_rows.append(phase(tui, "pace-short", 4.0, "pace", during=lambda t: t.send(b"\x1b[D")))
    tui.read(1.0)

    # A long answer streams in: this is where laying markdown out is paid.
    out_rows.append(phase(tui, "stream", 8.0, "pace", during=lambda t: t.send(b"again please\r")))
    turns += 1
    if not tui.quiet():
        print("FAIL  the long answer never settled", file=sys.stderr)
        tui.quit()
        return 1
    out_rows.append(phase(tui, "rest-stream", 4.0, "rest"))

    # Six more turns, each waited for by the screen going still, so `rest-long`
    # is a long conversation at rest and not a stream wearing its name.
    for turn in range(6):
        tui.send(f"turn {turn} please\r".encode())
        turns += 1
        if not tui.quiet():
            print(f"FAIL  turn {turn} never settled", file=sys.stderr)
            tui.quit()
            return 1
    out_rows.append(phase(tui, "rest-long", 5.0, "rest"))
    out_rows.append(phase(tui, "pace-long", 4.0, "pace", during=lambda t: t.send(b"\x1b[D")))
    code = tui.quit()
    peak = resource.getrusage(resource.RUSAGE_CHILDREN).ru_maxrss
    out_rows.append({"phase": "exit", "code": code, "peak_rss_kib": peak, "turns": turns})

    (out / "phases.json").write_text(json.dumps(out_rows, indent=2))
    head = (
        f"{'phase':<12}{'at':<5}{'s':>6}{'frames':>7}{'fps':>7}{'cpu %':>8}{'tui %':>8}"
        f"{'rss KiB':>10}{'KiB/s':>9}{'us/frame':>10}"
    )
    print(head)
    print("-" * len(head))
    by = {}
    for row in out_rows:
        if row["phase"] == "exit":
            print(
                f"TUI exit code {row['code']}, peak RSS of any child {row['peak_rss_kib']} KiB,"
                f" {row['turns']} turns waited for at rest"
            )
            continue
        by[row["phase"]] = row
        cost = "-" if row["us_per_frame"] is None else f"{row['us_per_frame']}"
        print(
            f"{row['phase']:<12}{row['at']:<5}{row['seconds']:>6.1f}{row['frames']:>7}"
            f"{row['fps']:>7.2f}{row['cpu_pct']:>8.2f}{row['tui_pct']:>8.2f}"
            f"{row['rss_kib']:>10}{row['bytes_per_s'] / 1024:>9.1f}{cost:>10}"
        )
    # The gate, in one place: what the column above has to say.
    print(f"\npace {FRAME * 1000:.0f} ms ({1 / FRAME:.0f} fps) and the breathing pace"
          f" {IDLE * 1000:.0f} ms, both read from crates/uh-tui/src")
    print("a frame that changes no cell is laid out and never written: the frames column"
          " is what the terminal saw, so us/frame is the cost of a frame that reached it")
    for name in ("rest-short", "rest-stream", "rest-long"):
        row = by.get(name)
        if row is None:
            continue
        still = "writes nothing, as a screen at rest must" if not row["frames"] else (
            f"wrote {row['frames']} frames: something still moves on it"
        )
        print(f"{name}: {row['cpu_pct']:.2f} % of one core, {still}")
    live = by.get("stream")
    if live is not None:
        pace = 1 / FRAME
        verdict = "at the pace" if live["fps"] <= pace * 1.1 else (
            f"{live['fps'] / pace:.1f}x the pace: what arrives is drawing faster than FRAME"
        )
        print(
            f"stream: {live['fps']:.1f} frames a second over {live['seconds']:.1f} s"
            f" ({verdict}), {live['cpu_pct']:.2f} % of one core,"
            f" {live['us_per_frame']} us of CPU a frame"
        )
    for name in ("pace-short", "pace-long"):
        row = by.get(name)
        if row is not None:
            print(
                f"{name}: {row['cpu_pct']:.2f} % of one core laying the page out at the pace"
                f" with nothing to write"
            )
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
