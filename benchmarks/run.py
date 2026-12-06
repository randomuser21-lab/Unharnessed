#!/usr/bin/env python3
"""Benchmark one Unharnessed binary against a fixed suite.

Per binary version (sha256 + version + profile) it writes:

  benchmarks/results/<key>/runs.jsonl    one line per (prompt, repeat)
  benchmarks/results/<key>/summary.json  p50/p90/max, tokens, RSS, exit codes
  benchmarks/results/<key>/meta.json     binary identity + suite + tool versions

Nothing is installed and nothing is uploaded. Standard library only.

usage:
  benchmarks/run.py --binary target/release/unharnessed [--out benchmarks/results]
                    [--suite benchmarks/suite.json] [--model ID] [--repeats N]
                    [--jobs N] [--offline] [--build-missing {none,dev,release}]
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import platform
import resource
import subprocess
import sys
import threading
import time
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

REPO = Path(__file__).resolve().parent.parent
DEFAULT_SUITE = Path(__file__).resolve().parent / "suite.json"


def sha256_of(path: Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as f:
        for chunk in iter(lambda: f.read(1 << 20), b""):
            h.update(chunk)
    return h.hexdigest()


def profile_of(path: Path) -> str:
    parts = path.resolve().parts
    for name in ("release", "debug", "dist"):
        if name in parts:
            return name
    return "unknown"


def binary_identity(path: Path) -> dict:
    st = path.stat()
    version = subprocess.run([str(path), "--version"], capture_output=True, text=True)
    return {
        "path": str(path.resolve()),
        "sha256": sha256_of(path),
        "version": version.stdout.strip() or version.stderr.strip(),
        "profile": profile_of(path),
        "size_bytes": st.st_size,
        "mtime": int(st.st_mtime),
    }


def key_of(identity: dict) -> str:
    return f"{identity['profile']}-{identity['version'].split()[-1]}-{identity['sha256'][:12]}"

def grade(kind: str, text: str) -> dict:
    """Objective signal for the two external-inspired events."""
    body = text.strip()
    if kind == "voxel-json":
        start, end = body.find("["), body.rfind("]")
        try:
            blocks = json.loads(body[start : end + 1]) if start >= 0 < end else []
        except ValueError:
            blocks = []
        mats = {b.get("mat") for b in blocks if isinstance(b, dict)}
        return {
            "blocks": len(blocks),
            "materials": sorted(m for m in mats if isinstance(m, str)),
            "valid": bool(blocks),
        }
    if kind == "svg":
        start = body.find("<svg")
        end = body.rfind("</svg>")
        svg = body[start : end + 6] if start >= 0 > end else ""
        return {
            "elements": svg.count("<"),
            "has_viewbox": "viewBox" in svg,
            "bytes": len(svg),
            "valid": bool(svg),
        }
    return {}



def run_once(
    binary: Path, model: str, prompt: str, timeout_s: int, offline: bool, kind: str = ""
) -> dict:
    cmd = [str(binary), "--no-session", "--mode", "json", "--model", model, "-p", prompt]
    if offline:
        cmd.insert(1, "--offline")
    before = resource.getrusage(resource.RUSAGE_CHILDREN).ru_maxrss
    t0 = time.perf_counter()
    try:
        proc = subprocess.run(cmd, capture_output=True, text=True, timeout=timeout_s)
        code, out, err = proc.returncode, proc.stdout, proc.stderr
    except subprocess.TimeoutExpired as exc:
        code, out, err = -1, exc.stdout or "", (exc.stderr or "") + "\n<timeout>"
    wall = time.perf_counter() - t0
    after = resource.getrusage(resource.RUSAGE_CHILDREN).ru_maxrss

    usage: dict = {}
    text = ""
    turns = 0
    tool_calls = 0
    for line in out.splitlines():
        try:
            event = json.loads(line)
        except ValueError:
            continue
        kind = event.get("type")
        if kind == "turn_start":
            turns += 1
        message = event.get("message") or {}
        if kind == "message_end" and message.get("role") == "assistant":
            usage = message.get("usage") or usage
            text = "".join(
                block.get("text", "")
                for block in message.get("content", [])
                if block.get("type") == "text"
            )
            tool_calls += sum(
                1 for block in message.get("content", []) if block.get("type") == "toolCall"
            )
    return {
        "wall_s": round(wall, 3),
        "rss_peak_kb": max(after, before),
        "exit": code,
        "turns": turns,
        "tool_calls": tool_calls,
        "out_chars": len(text),
        "usage": usage,
        "score": grade(kind, text) if kind else {},
        "stderr_tail": err[-300:] if code else "",
    }


def percentile(values: list[float], p: float) -> float:
    if not values:
        return 0.0
    ordered = sorted(values)
    return ordered[min(len(ordered) - 1, int(len(ordered) * p))]


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--binary", required=True, type=Path)
    ap.add_argument("--out", type=Path, default=Path(__file__).resolve().parent / "results")
    ap.add_argument("--suite", type=Path, default=DEFAULT_SUITE)
    ap.add_argument("--model", default="")
    ap.add_argument("--repeats", type=int, default=0)
    ap.add_argument("--jobs", type=int, default=0)
    ap.add_argument("--timeout-s", type=int, default=0)
    ap.add_argument("--offline", action="store_true")
    ap.add_argument(
        "--build-missing",
        choices=["none", "dev", "release"],
        default="none",
        help="build the binary first when it does not exist (not a benchmark run)",
    )
    args = ap.parse_args()

    if not args.binary.exists():
        if args.build_missing == "none":
            print(f"binary missing: {args.binary}", file=sys.stderr)
            return 2
        target = "debug" if args.build_missing == "dev" else "release"
        script = REPO / "scripts" / "fast-cargo.sh"
        mode = "build-dev" if target == "debug" else "release-full"
        env = dict(os.environ, TMPDIR=os.environ.get("TMPDIR", "/tmp"), UH_ALLOW_RELEASE="1")
        subprocess.run([str(script), mode], cwd=REPO, env=env, check=True)

    suite = json.loads(args.suite.read_text())
    model = args.model or suite["model"]
    repeats = args.repeats or suite.get("repeats", 1)
    jobs = args.jobs or suite.get("jobs", 1)
    timeout_s = args.timeout_s or suite.get("timeout_s", 300)
    prompts = suite["prompts"]

    identity = binary_identity(args.binary)
    key = key_of(identity)
    out_dir = args.out / key
    out_dir.mkdir(parents=True, exist_ok=True)

    (out_dir / "meta.json").write_text(
        json.dumps(
            {
                "binary": identity,
                "model": model,
                "repeats": repeats,
                "jobs": jobs,
                "timeout_s": timeout_s,
                "prompts": [p["id"] for p in prompts],
                "platform": platform.platform(),
                "python": sys.version.split()[0],
                "started_at": int(time.time()),
            },
            indent=2,
        )
    )

    todo = [(p, i) for i in range(repeats) for p in prompts]
    lock = threading.Lock()
    rows: list[dict] = []
    runs_path = out_dir / "runs.jsonl"
    with runs_path.open("w") as fh:

        def work(item):
            prompt, rep = item
            result = run_once(
                args.binary, model, prompt["prompt"], timeout_s, args.offline,
                prompt.get("kind", ""),
            )
            row = {"prompt": prompt["id"], "rep": rep, **result}
            line = (
                f"{prompt['id']:14s} r{rep} {result['wall_s']:7.2f}s "
                f"out={result['usage'].get('output', 0):5d} "
                f"rss={result['rss_peak_kb'] // 1024:5d}MiB exit={result['exit']}"
            )
            with lock:
                fh.write(json.dumps(row) + "\n")
                fh.flush()
                rows.append(row)
                print(line, flush=True)

        with ThreadPoolExecutor(max_workers=jobs) as pool:
            list(pool.map(work, todo))

    walls = [r["wall_s"] for r in rows]
    rss = [r["rss_peak_kb"] for r in rows]
    outputs = [r["usage"].get("output", 0) for r in rows]
    summary = {
        "runs": len(rows),
        "wall_s": {
            "p50": round(percentile(walls, 0.5), 3),
            "p90": round(percentile(walls, 0.9), 3),
            "max": round(max(walls), 3) if walls else 0.0,
        },
        "rss_peak_kb": {"p50": percentile(rss, 0.5), "max": max(rss) if rss else 0},
        "output_tokens": {"p50": percentile(outputs, 0.5), "max": max(outputs) if outputs else 0},
        "exit_codes": sorted({r["exit"] for r in rows}),
        "tool_calls": sum(r["tool_calls"] for r in rows),
        "events": {
            p["id"]: {
                "valid": sum(1 for r in rows if r["prompt"] == p["id"] and r["score"].get("valid")),
                "runs": sum(1 for r in rows if r["prompt"] == p["id"]),
            }
            for p in prompts
            if p.get("kind")
        },
    }
    (out_dir / "summary.json").write_text(json.dumps(summary, indent=2))
    print(json.dumps({"key": key, "out_dir": str(out_dir), "summary": summary}, indent=2))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())