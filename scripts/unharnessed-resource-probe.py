#!/usr/bin/env python3
"""Sample the RSS and CPU of a command and its whole process tree.

Manual tool: no other script or CI job calls it. Run it by hand to profile a
real run.

Standard library only; nothing is installed in the agent or the kernel venv.
The command's stdout/stderr are saved under <out-dir>; samples.csv has one row
per process per interval, with a role of agent / kernel / child.

usage:
  scripts/unharnessed-resource-probe.py <out-dir> [interval] -- <command> [args...]

example:
  TMPDIR=/home/lancelot/.cache/uh-tmp \\
    scripts/unharnessed-resource-probe.py /tmp/uh-resource 0.2 -- \\
    target/debug/unharnessed --mode json -p "hello"
"""
from __future__ import annotations

import csv
import os
import subprocess
import sys
import time
from collections import defaultdict


def role(cmd: str) -> str:
    if "rlm.repl" in cmd:
        return "kernel"
    if "/unharnessed" in cmd or cmd.startswith("unharnessed "):
        return "agent"
    return "child"


def proc_table() -> dict[int, tuple[int, int, float, str]]:
    table: dict[int, tuple[int, int, float, str]] = {}
    for name in os.listdir("/proc"):
        if not name.isdigit():
            continue
        pid = int(name)
        try:
            raw = open(f"/proc/{pid}/stat").read()
            fields = raw[raw.rindex(")") + 2:].split()
            parent = int(fields[1])
            rss_kib = int(fields[21]) * os.sysconf("SC_PAGE_SIZE") // 1024
            cpu_s = (int(fields[11]) + int(fields[12])) / os.sysconf("SC_CLK_TCK")
            cmd = open(f"/proc/{pid}/cmdline", "rb").read().replace(b"\0", b" ").decode(
                "utf-8", "replace"
            ).strip()
            table[pid] = (parent, rss_kib, cpu_s, cmd)
        except (OSError, ValueError, IndexError):
            continue
    return table


def main() -> int:
    args = sys.argv[1:]
    if not args or "--" not in args:
        print(__doc__, file=sys.stderr)
        return 2
    sep = args.index("--")
    out_dir = os.path.abspath(args[0])
    interval = float(args[1]) if sep > 1 else 0.2
    command = args[sep + 1:]
    if not command or interval <= 0:
        print(__doc__, file=sys.stderr)
        return 2
    os.makedirs(out_dir, exist_ok=True)

    stdout = open(os.path.join(out_dir, "stdout.txt"), "wb")
    stderr = open(os.path.join(out_dir, "stderr.txt"), "wb")
    started = time.perf_counter()
    process = subprocess.Popen(command, stdout=stdout, stderr=stderr)
    root = process.pid
    peaks: dict[str, int] = defaultdict(int)
    cpu_totals: dict[int, float] = {}
    samples = 0
    csv_path = os.path.join(out_dir, "samples.csv")
    with open(csv_path, "w", newline="") as stream:
        csv_writer = csv.writer(stream)
        csv_writer.writerow(["t_s", "pid", "ppid", "role", "rss_kib", "cpu_s", "cmd"])
        while process.poll() is None:
            now = time.perf_counter() - started
            table = proc_table()
            tree = {root}
            while True:
                before = len(tree)
                tree |= {pid for pid, (parent, _, _, _) in table.items() if parent in tree}
                if len(tree) == before:
                    break
            current: dict[str, int] = defaultdict(int)
            for pid in tree:
                parent, rss_kib, cpu_s, cmd = table.get(pid, (0, 0, 0.0, ""))
                which = role(cmd)
                current[which] += rss_kib
                cpu_totals[pid] = max(cpu_totals.get(pid, 0.0), cpu_s)
                csv_writer.writerow([f"{now:.3f}", pid, parent, which, rss_kib,
                                     f"{cpu_s:.3f}", cmd[:160]])
            for which, rss in current.items():
                peaks[which] = max(peaks[which], rss)
            samples += 1
            stream.flush()
            time.sleep(interval)
    stdout.close()
    stderr.close()
    wall = time.perf_counter() - started

    by_role: dict[str, float] = defaultdict(float)
    for pid, cpu in cpu_totals.items():
        cmd = ""
        try:
            raw = open(f"/proc/{pid}/cmdline", "rb").read()
            cmd = raw.replace(b"\0", b" ").decode("utf-8", "replace")
        except OSError:
            pass
        by_role[role(cmd)] += cpu
    total_peak = sum(peaks.values())
    print(f"exit={process.returncode} wall={wall:.2f}s samples={samples} interval={interval}s")
    print(f"peak concurrent RSS (all roles) = {total_peak / 1024:.1f} MiB")
    for which in ("agent", "kernel", "child"):
        print(f"  {which:<6} peak={peaks[which] / 1024:8.1f} MiB  cpu={by_role[which]:7.2f}s")
    print(f"command: {' '.join(command)}")
    print(f"samples: {csv_path} | stdout/stderr: {out_dir}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
