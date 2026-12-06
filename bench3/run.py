#!/usr/bin/env python3
"""Bench v3: one container per task, the agent binary inside it, and a
per-session record with resource, token and tool statistics.

Each task runs in a fresh container (no network, 2 cpus, 2 GB) with:

* the dev binary mounted read-only at /opt/unharnessed,
* the task directory mounted at /work,
* /out for the session artifacts (harness.jsonl, agent dir, pytest output).

A sampler thread polls `docker stats` while the container lives, and the
cgroup peak is read at the end, so every record carries CPU, memory peak
and the full action timeline parsed from the session JSONL.

Usage: python3 bench3/run.py [--tasks DIR] [--out DIR] [--jobs N] [--id a,b]
"""
from __future__ import annotations

import argparse
import json
import os
import shutil
import statistics
import subprocess
import tempfile
import threading
import time
from pathlib import Path

REPO = Path(__file__).resolve().parent.parent
IMAGE = "bench3:py"
CPU = "2"
MEMORY = "2g"


def sh(cmd: list[str], timeout: float = 60) -> tuple[int, str]:
    try:
        proc = subprocess.run(cmd, capture_output=True, text=True, timeout=timeout)
        return proc.returncode, proc.stdout + proc.stderr
    except subprocess.TimeoutExpired:
        return 124, "timeout"


def build() -> None:
    code, out = sh(["docker", "build", "-t", IMAGE, str(REPO / "bench3")], timeout=900)
    if code != 0:
        raise SystemExit(f"docker build failed:\n{out}")


def sample(pid_container: str, stop: threading.Event, sink: list[dict]) -> None:
    """Poll `docker stats` until the container exits."""
    while not stop.is_set():
        code, out = sh(
            ["docker", "stats", "--no-stream", "--format", "{{json .}}", pid_container],
            timeout=10,
        )
        if code == 0 and out.strip().startswith("{"):
            try:
                row = json.loads(out.strip().splitlines()[0])
                sink.append(
                    {
                        "t": time.time(),
                        "cpu_pct": float(str(row.get("CPUPerc", "0")).strip("%") or 0),
                        "mem_bytes": int(str(row.get("MemUsage", "0").split("/")[0]).strip() or 0),
                    }
                )
            except (ValueError, json.JSONDecodeError):
                pass
        stop.wait(1.0)


def cgroup_peak(container: str) -> int | None:
    code, out = sh(
        ["docker", "exec", container, "cat", "/sys/fs/cgroup/memory.peak"], timeout=15
    )
    if code == 0:
        try:
            return int(out.strip())
        except ValueError:
            return None
    return None


def parse_session(out_dir: Path) -> dict:
    """Token, retry, latency and tool statistics of one session."""
    log = out_dir / "config" / "logs" / "harness.jsonl"
    stats = {
        "requests": 0,
        "retries": 0,
        "input_tokens": 0,
        "output_tokens": 0,
        "request_ms": [],
        "tools": {},
        "tool_failures": 0,
        "actions": [],
    }
    if not log.exists():
        return stats
    for line in log.read_text(errors="ignore").splitlines():
        try:
            event = json.loads(line)
        except json.JSONDecodeError:
            continue
        name = event.get("event")
        stats["actions"].append({"event": name, "ts": event.get("ts")})
        if name == "request_end":
            stats["requests"] += 1
            stats["input_tokens"] += event.get("input_tokens", 0) or 0
            stats["output_tokens"] += event.get("output_tokens", 0) or 0
            stats["request_ms"].append(event.get("duration_ms", 0) or 0)
        elif name == "request_retry":
            stats["retries"] += 1
        elif name == "tool_start":
            tool = event.get("tool", "?")
            stats["tools"][tool] = stats["tools"].get(tool, 0) + 1
        elif name == "tool_end" and not event.get("ok", True):
            stats["tool_failures"] += 1
    return stats


def parse_bytes(text: str) -> int:
    """`docker stats` sizes: `1.402MiB`, `15.43GiB`, `283kB`, `0B`."""
    units = {"b": 1, "kb": 1000, "mb": 1000**2, "gb": 1000**3, "kib": 1024, "mib": 1024**2, "gib": 1024**3}
    cleaned = text.strip().replace(" ", "")
    for unit, scale in sorted(units.items(), key=lambda item: -len(item[0])):
        if cleaned.lower().endswith(unit):
            try:
                return int(float(cleaned[: -len(unit)]) * scale)
            except ValueError:
                return 0
    return 0


def run_one(task: Path, out_root: Path, timeout: int) -> dict:
    task_id = task.name
    out_dir = out_root / task_id
    out_dir.mkdir(parents=True, exist_ok=True)
    name = f"bench3-{task_id}"
    # Root-owned leftovers from a previous run: the container writes as
    # root, so the cleanup runs in a container too.
    sh(["docker", "run", "--rm", "-v", f"{out_dir}:/out", IMAGE, "rm -rf /out/*"], timeout=60)
    sh(["docker", "rm", "-f", name], timeout=30)
    # A writable copy of the config: the catalog cache is refreshed at
    # startup, and a read-only mount leaves the model list empty.
    config = out_dir / "config"
    if not config.exists():
        shutil.copytree(
            Path.home() / ".unharnessed",
            config,
            ignore=shutil.ignore_patterns("sessions", "logs", "session-artifacts", "kernel-venv"),
        )
    command = (
        "cp -a /task/. /work/ && "
        f"{os.environ.get('BENCH_AGENT', '/opt/unharnessed/unharnessed')} "
        "--model kilo:baidu/ernie-5.5-flash-preview:free "
        '"$(cat /work/TASK.md)" > /out/agent.txt 2>&1; '
        "python -m pytest -q /work/tests > /out/pytest.txt 2>&1"
    )
    # Detached: the sampler must read the cgroup peak while the container
    # lives, and the exit code comes from `docker wait`.
    code, out = sh(
        [
            "docker",
            "run",
            "-d",
            "--name",
            name,
            "--cpus",
            CPU,
            "--memory",
            MEMORY,
            "-v",
            f"{REPO / 'target/debug'}:/opt/unharnessed:ro",
            "-v",
            f"{config}:/root/.unharnessed",
            "-v",
            f"{task}:/task:ro",
            "-v",
            f"{out_dir}:/out",
            IMAGE,
            command,
        ],
        timeout=60,
    )
    container = out.strip().splitlines()[-1] if code == 0 else ""
    # Sampled in this thread: `docker stats` and the cgroup peak are only
    # readable while the container lives.
    samples: list[dict] = []
    deadline = time.time() + timeout
    while container and time.time() < deadline:
        state = sh(["docker", "inspect", "-f", "{{.State.Running}}", name], timeout=15)[1].strip()
        if state != "true":
            break
        code_stats, out_stats = sh(
            ["docker", "stats", "--no-stream", "--format", "{{json .}}", name], timeout=10
        )
        if code_stats == 0 and out_stats.strip().startswith("{"):
            try:
                row = json.loads(out_stats.strip().splitlines()[0])
                samples.append(
                    {
                        "t": time.time(),
                        "cpu_pct": float(str(row.get("CPUPerc", "0")).strip("%") or 0),
                        "mem_bytes": parse_bytes(
                            str(row.get("MemUsage", "0")).split("/")[0]
                        ),
                    }
                )
            except (ValueError, json.JSONDecodeError):
                pass
        time.sleep(1.0)
    peak = max((s["mem_bytes"] for s in samples), default=0)
    cpu_p50 = statistics.median([s["cpu_pct"] for s in samples]) if samples else 0.0
    stats = parse_session(out_dir)
    pytest = (out_dir / "pytest.txt").read_text(errors="ignore") if (out_dir / "pytest.txt").exists() else ""
    return {
        "id": task_id,
        "passed": "passed" in pytest and "failed" not in pytest,
        "exit_code": code,
        "requests": stats["requests"],
        "retries": stats["retries"],
        "input_tokens": stats["input_tokens"],
        "output_tokens": stats["output_tokens"],
        "request_ms_p50": statistics.median(stats["request_ms"]) if stats["request_ms"] else None,
        "tool_calls": sum(stats["tools"].values()),
        "tool_failures": stats["tool_failures"],
        "tool_success_rate": round(
            100 * (1 - stats["tool_failures"] / max(sum(stats["tools"].values()), 1)), 1
        ),
        "tools": stats["tools"],
        "actions": len(stats["actions"]),
        "peak_memory_bytes": peak,
        "cpu_p50_pct": round(cpu_p50, 1),
        "samples": len(samples),
        "output_tail": out.strip()[-400:],
    }


def main() -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument("--tasks", default=str(Path(tempfile.gettempdir()) / "bench2"))
    parser.add_argument("--out", default=str(Path(tempfile.gettempdir()) / "bench3-out"))
    parser.add_argument("--jobs", type=int, default=4)
    parser.add_argument("--timeout", type=int, default=900)
    parser.add_argument("--id")
    args = parser.parse_args()

    build()
    tasks = sorted(p for p in Path(args.tasks).iterdir() if (p / "TASK.md").exists())
    if args.id:
        wanted = set(args.id.split(","))
        tasks = [t for t in tasks if t.name in wanted]
    out_root = Path(args.out)
    out_root.mkdir(parents=True, exist_ok=True)

    records: list[dict] = []
    lock = threading.Lock()

    def worker(queue: list[Path]) -> None:
        while queue:
            task = queue.pop()
            record = run_one(task, out_root, args.timeout)
            with lock:
                records.append(record)
                print(f"{record['id']:<16} {'PASS' if record['passed'] else 'FAIL'}", flush=True)

    queue = list(tasks)
    threads = [threading.Thread(target=worker, args=(queue,)) for _ in range(max(1, args.jobs))]
    for thread in threads:
        thread.start()
    for thread in threads:
        thread.join()

    (out_root / "records.json").write_text(json.dumps(sorted(records, key=lambda r: r["id"]), indent=2))
    passed = sum(1 for r in records if r["passed"])
    print(f"\n{passed}/{len(records)} passed -> {out_root / 'records.json'}")


if __name__ == "__main__":
    main()