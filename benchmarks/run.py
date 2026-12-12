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

def voxel_iso_svg(text: str, size: int = 900) -> str:
    """Render a voxel JSON array as an isometric SVG (top + 2 side faces)."""
    body = text.strip()
    start, end = body.find("["), body.rfind("]")
    try:
        blocks = json.loads(body[start : end + 1]) if start >= 0 < end else []
    except ValueError:
        blocks = []
    blocks = [b for b in blocks if isinstance(b, dict)
              and all(isinstance(b.get(k), int) for k in ("x", "y", "z"))]
    if not blocks:
        return "<p>(voxel invalide ou vide)</p>"
    xs = [b["x"] for b in blocks]; ys = [b["y"] for b in blocks]; zs = [b["z"] for b in blocks]
    span = max(max(xs) - min(xs), max(ys) - min(ys), 1)
    s = max(2.0, (size * 0.7) / span)
    ox, oy = size / 2, size - 60
    def proj(x, y, z):
        return ox + (x - y) * s, oy - z * s + (x + y) * s * 0.5
    def shade(hexc, f):
        hexc = hexc.lstrip("#")
        r, g, b = (int(hexc[i:i+2], 16) for i in (0, 2, 4))
        return f"#{int(r*f):02x}{int(g*f):02x}{int(b*f):02x}"
    mat_col = {"stone": "#8a8f98", "wood": "#8a5a2b", "roof": "#c0392b"}
    polys = []
    for b in sorted(blocks, key=lambda b: (b["x"] + b["y"] + b["z"])):
        x, y, z = b["x"], b["y"], b["z"]
        col = mat_col.get(b.get("mat"), "#8a8f98")
        top = [proj(x, y, z+1), proj(x+1, y, z+1), proj(x+1, y+1, z+1), proj(x, y+1, z+1)]
        left = [proj(x, y+1, z+1), proj(x+1, y+1, z+1), proj(x+1, y+1, z), proj(x, y+1, z)]
        right = [proj(x+1, y, z+1), proj(x+1, y+1, z+1), proj(x+1, y+1, z), proj(x+1, y, z)]
        for pts, f in ((left, 0.7), (right, 0.55), (top, 1.0)):
            pstr = " ".join(f"{a:.1f},{c:.1f}" for a, c in pts)
            polys.append(f'<polygon points="{pstr}" fill="{shade(col, f)}" stroke="#000" stroke-width="0.2"/>')
    return (f'<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 {size} {size}" '
            f'width="100%" style="max-width:{size}px;background:#0b0e14;border-radius:8px">'
            + "".join(polys) + "</svg>")


def grade(kind: str, text: str, expect: str = "") -> dict:
    """Objective signal for the external-inspired events."""
    body = text.strip()
    if kind == "voxel-json":
        start, end = body.find("["), body.rfind("]")
        try:
            blocks = json.loads(body[start : end + 1]) if start >= 0 < end else []
        except ValueError:
            blocks = []
        mats = {b.get("mat") for b in blocks if isinstance(b, dict)}
        coords_ok = all(
            isinstance(b, dict)
            and isinstance(b.get("x"), int)
            and isinstance(b.get("y"), int)
            and isinstance(b.get("z"), int)
            and b.get("mat") in ("stone", "wood", "roof")
            for b in blocks
        )
        return {
            "blocks": len(blocks),
            "materials": sorted(m for m in mats if isinstance(m, str)),
            "coords_ok": coords_ok,
            "valid": bool(blocks) and coords_ok,
        }
    if kind == "voxel-eiffel":
        start, end = body.find("["), body.rfind("]")
        try:
            blocks = json.loads(body[start : end + 1]) if start >= 0 < end else []
        except ValueError:
            blocks = []
        coords_ok = all(
            isinstance(b, dict)
            and all(isinstance(b.get(k), int) for k in ("x", "y", "z"))
            and b.get("mat") in ("stone", "wood", "roof")
            for b in blocks
        )
        if not blocks or not coords_ok:
            return {"blocks": len(blocks), "coords_ok": coords_ok, "valid": False}
        zs = [b["z"] for b in blocks]
        minz, maxz = min(zs), max(zs)
        base = [b for b in blocks if b["z"] == minz]
        quads = {(b["x"] < 0, b["y"] < 0) for b in base}
        four_legs = len(quads) == 4
        xs = [b["x"] for b in base]
        ys = [b["y"] for b in base]
        area = (max(xs) - min(xs) + 1) * (max(ys) - min(ys) + 1) if base else 1
        sparse = len(base) < 0.85 * area
        perz = {}
        for b in blocks:
            perz.setdefault(b["z"], []).append(b)
        slabs = 0
        for layer in perz.values():
            lx = [b["x"] for b in layer]
            ly = [b["y"] for b in layer]
            w = max(lx) - min(lx) + 1
            h = max(ly) - min(ly) + 1
            if w >= 8 and h >= 8 and len(layer) / (w * h) > 0.6:
                slabs += 1
        lo = [b for b in blocks if b["z"] <= minz + (maxz - minz) * 0.25]
        hi = [b for b in blocks if b["z"] >= maxz - (maxz - minz) * 0.25]
        rad = lambda L: max((max(abs(b["x"]), abs(b["y"])) for b in L), default=0)
        taper = rad(hi) < rad(lo)
        top = [b for b in blocks if b["z"] == maxz]
        spire = len(top) <= 4
        valid = maxz >= 35 and four_legs and sparse and slabs >= 2 and taper and spire
        return {
            "blocks": len(blocks), "maxz": maxz, "four_legs": four_legs,
            "base_sparse": sparse, "slabs": slabs, "taper": taper,
            "spire": spire, "valid": bool(valid),
        }
    if kind == "svg":
        start = body.find("<svg")
        end = body.rfind("</svg>")
        svg = body[start : end + 6] if start >= 0 and end > start else ""
        elements = svg.count("<")
        has_viewbox = "viewBox" in svg
        has_defs = "<defs" in svg
        valid = bool(svg) and has_viewbox and has_defs and elements >= 6
        return {
            "elements": elements,
            "has_viewbox": has_viewbox,
            "has_defs": has_defs,
            "bytes": len(svg),
            "valid": valid,
        }
    if kind == "crux":
        norm = lambda s: "".join(s.split())
        got = norm(text)
        exp = norm(expect)
        return {
            "expect": expect,
            "match": bool(exp) and exp in got,
            "valid": bool(exp) and exp in got,
        }
    return {}



_CLK = os.sysconf("SC_CLK_TCK")
_PAGE = os.sysconf("SC_PAGE_SIZE")


def _proc_fields(pid: int):
    try:
        with open(f"/proc/{pid}/stat", "rb") as f:
            data = f.read()
        return data[data.rfind(b")") + 2 :].split()
    except (OSError, ValueError):
        return []


def _proc_session(pid: int):
    rest = _proc_fields(pid)
    return int(rest[3]) if len(rest) > 3 else None


def _proc_cpu_rss(pid: int):
    rest = _proc_fields(pid)
    if len(rest) <= 21:
        return 0, 0
    return int(rest[11]) + int(rest[12]), int(rest[21]) * _PAGE


def sample_tree(root: int, stop: threading.Event, sink: list) -> None:
    """Sample CPU jiffies + RSS of every process in root's session."""
    while not stop.is_set():
        tj = trss = 0
        for entry in os.listdir("/proc"):
            if not entry.isdigit():
                continue
            if _proc_session(int(entry)) == root:
                j, r = _proc_cpu_rss(int(entry))
                tj += j
                trss += r
        sink.append((time.perf_counter(), tj, trss))
        stop.wait(0.2)


def run_once(
    binary: Path, model: str, prompt: str, timeout_s: int, offline: bool, kind: str = "", expect: str = ""
) -> dict:
    cmd = [str(binary), "--no-session", "--mode", "json", "--model", model, "-p", prompt]
    # `--offline` (the "build but do not fetch" switch) was removed from the
    # binary: the flag no longer exists, so passing it made every offline run
    # exit 1 on "Unknown option: --offline" before the model was called.
    before = resource.getrusage(resource.RUSAGE_CHILDREN).ru_maxrss
    stop = threading.Event()
    sink: list = []
    proc = subprocess.Popen(
        cmd, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True,
        start_new_session=True,
    )
    sampler = threading.Thread(target=sample_tree, args=(proc.pid, stop, sink), daemon=True)
    t0 = time.perf_counter()
    sampler.start()
    try:
        out, err = proc.communicate(timeout=timeout_s)
        code = proc.returncode
    except subprocess.TimeoutExpired:
        proc.kill()
        out, err = proc.communicate()
        code = -1
        err = (err or "") + "\n<timeout>"
    wall = time.perf_counter() - t0
    stop.set()
    sampler.join(timeout=1.0)
    after = resource.getrusage(resource.RUSAGE_CHILDREN).ru_maxrss
    if len(sink) >= 2:
        dj = sink[-1][1] - sink[0][1]
        dt = sink[-1][0] - sink[0][0]
        cpu_pct_avg = round(dj / _CLK / dt * 100, 1) if dt > 0 else 0.0
    else:
        cpu_pct_avg = 0.0
    rss_peak_kb = max([after, before] + [r for _, _, r in sink]) // 1024 if sink else max(after, before)
    rss_avg_kb = (sum(r for _, _, r in sink) // len(sink)) // 1024 if sink else after
    usage: dict = {}
    text = ""
    turns = 0
    tool_calls = 0
    for line in out.splitlines():
        try:
            event = json.loads(line)
        except ValueError:
            continue
        etype = event.get("type")
        if etype == "turn_start":
            turns += 1
        message = event.get("message") or {}
        if etype == "message_end" and message.get("role") == "assistant":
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
        "rss_peak_kb": rss_peak_kb,
        "rss_avg_kb": rss_avg_kb,
        "cpu_pct_avg": cpu_pct_avg,
        "samples": len(sink),
        "exit": code,
        "turns": turns,
        "tool_calls": tool_calls,
        "out_chars": len(text),
        "usage": usage,
        "score": grade(kind, text, expect) if kind else {},
        "stderr_tail": err[-300:] if code else "",
        "text": text,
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
    import shutil as _sh
    _art = out_dir / "artifacts"
    if _art.exists():
        _sh.rmtree(_art)
    _art.mkdir()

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
                prompt.get("kind", ""), prompt.get("expect", ""),
            )
            art_dir = out_dir / "artifacts"
            ext = {"svg": "svg", "voxel-json": "json", "voxel-eiffel": "json"}.get(prompt.get("kind", ""), "txt")
            art_path = art_dir / f"{prompt['id']}-r{rep}.{ext}"
            art_path.write_text(result.get("text", ""), encoding="utf-8")
            result.pop("text", None)
            row = {"prompt": prompt["id"], "rep": rep, **result}
            line = (
                f"{prompt['id']:14s} r{rep} {result['wall_s']:7.2f}s "
                f"out={result['usage'].get('output', 0):5d} "
                f"cpu={result.get('cpu_pct_avg', 0):5.1f}% "
                f"rss pk/avg={result['rss_peak_kb'] // 1024:4d}/{result.get('rss_avg_kb', 0) // 1024:4d}MiB "
                f"exit={result['exit']}"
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
    rss_avg = [r.get("rss_avg_kb", 0) for r in rows]
    cpu = [r.get("cpu_pct_avg", 0.0) for r in rows]
    outputs = [r["usage"].get("output", 0) for r in rows]
    summary = {
        "runs": len(rows),
        "wall_s": {
            "p50": round(percentile(walls, 0.5), 3),
            "p90": round(percentile(walls, 0.9), 3),
            "max": round(max(walls), 3) if walls else 0.0,
        },
        "rss_peak_kb": {"p50": percentile(rss, 0.5), "max": max(rss) if rss else 0},
        "rss_avg_kb": {"p50": percentile(rss_avg, 0.5), "max": max(rss_avg) if rss_avg else 0},
        "cpu_pct_avg": {"p50": round(percentile(cpu, 0.5), 1), "max": round(max(cpu), 1) if cpu else 0.0},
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

    # ---- artefacts index (visual + code review) ----
    cards = []
    for r in rows:
        pid, rep = r["prompt"], r["rep"]
        kind = next((p.get("kind", "") for p in prompts if p["id"] == pid), "")
        ext = {"svg": "svg", "voxel-json": "json", "voxel-eiffel": "json"}.get(kind, "txt")
        fn = f"artifacts/{pid}-r{rep}.{ext}"
        body = (out_dir / fn).read_text(encoding="utf-8") if (out_dir / fn).exists() else ""
        if kind == "svg":
            prev = body if "<svg" in body else "<p>(svg invalide)</p>"
        elif kind in ("voxel-json", "voxel-eiffel"):
            prev = voxel_iso_svg(body) + f"<details><summary>JSON brut</summary><pre>{body[:8000]}</pre></details>"
        else:
            prev = f"<pre>{body[:6000]}</pre>"
        cards.append(
            f"<section><h2>{pid} · run {rep} · {r['wall_s']}s · exit {r['exit']} · "
            f"score={r.get('score', {})}</h2><a href='{fn}'>(fichier brut)</a>{prev}</section>"
        )
    html = (
        "<!doctype html><meta charset='utf-8'><title>bench artefacts</title>"
        "<style>body{font-family:sans-serif;margin:2rem;background:#111;color:#eee}"
        "section{border:1px solid #333;margin:1rem 0;padding:1rem;border-radius:8px}"
        "pre{background:#000;padding:1rem;overflow:auto;max-height:400px}h2{font-size:1rem}</style>"
        + "".join(cards)
    )
    (out_dir / "index.html").write_text(html, encoding="utf-8")

    print(json.dumps({"key": key, "out_dir": str(out_dir), "summary": summary}, indent=2))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())