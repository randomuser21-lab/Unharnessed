#!/usr/bin/env python3
"""Summarize one worker agent directory for benchmarking.

Manual tool: no other script or CI job calls it. Run it by hand on a worker
agent directory to read its benchmark numbers.

Reads the two JSONL logs a worker agent writes:

  - tool-usage.jsonl  (one line per executed tool call; see
    crates/uh-core/src/session_engine/tool_usage_log.rs)
  - harness.jsonl     (the process-wide tracing sink, usually under logs/;
    see crates/uh-log/src/lib.rs)

and prints, per tool: call count, p50/p90/p99 latency (ms), and the error
count.  It also prints token totals (input / output / cache read / cache
write / total) taken from the harness log's ``request_end`` events, the retry
count (``request_retry`` events), and the wall-clock time spanned by the logs.

``--json`` prints the same data as a machine-readable object.

Pure standard library; no third-party imports.

Usage:
    bench-stats.py AGENT_DIR [--json]

AGENT_DIR is searched for ``tool-usage.jsonl`` directly and for
``harness.jsonl`` both directly and under ``logs/``.
"""

from __future__ import annotations

import argparse
import json
import math
import os
import sys
from datetime import datetime

TOOL_USAGE_NAME = "tool-usage.jsonl"
HARNESS_NAME = "harness.jsonl"


# --------------------------------------------------------------------------
# Reading
# --------------------------------------------------------------------------

def _iter_jsonl(path):
    """Yield parsed JSON objects from a JSONL file, skipping bad lines."""
    with open(path, "r", encoding="utf-8", errors="replace") as handle:
        for line in handle:
            line = line.strip()
            if not line:
                continue
            try:
                obj = json.loads(line)
            except json.JSONDecodeError:
                continue
            if isinstance(obj, dict):
                yield obj


def _find(agent_dir, name):
    """Locate ``name`` directly in the agent dir or under its logs/ subdir."""
    direct = os.path.join(agent_dir, name)
    if os.path.isfile(direct):
        return direct
    nested = os.path.join(agent_dir, "logs", name)
    if os.path.isfile(nested):
        return nested
    return None


def _parse_iso_millis(text):
    """Parse an ISO-8601 timestamp (the harness ``ts``) to epoch millis."""
    if not isinstance(text, str) or not text:
        return None
    try:
        cleaned = text.strip()
        if cleaned.endswith("Z"):
            cleaned = cleaned[:-1] + "+00:00"
        return datetime.fromisoformat(cleaned).timestamp() * 1000.0
    except ValueError:
        return None


# --------------------------------------------------------------------------
# Percentiles
# --------------------------------------------------------------------------

def percentile(sorted_values, pct):
    """Nearest-rank percentile: the value at ceil(pct/100 * n), clamped.

    Returns 0.0 for an empty input.  ``sorted_values`` must be ascending.
    """
    n = len(sorted_values)
    if n == 0:
        return 0.0
    rank = math.ceil(pct / 100.0 * n)
    rank = max(1, min(rank, n))
    return float(sorted_values[rank - 1])


# --------------------------------------------------------------------------
# Aggregation
# --------------------------------------------------------------------------

def _number(value):
    """Coerce a JSON scalar to float, or None when it is not numeric."""
    if isinstance(value, bool):
        return None
    if isinstance(value, (int, float)):
        return float(value)
    return None


def collect(agent_dir):
    """Build the stats dict for one agent directory."""
    tool_usage_path = _find(agent_dir, TOOL_USAGE_NAME)
    harness_path = _find(agent_dir, HARNESS_NAME)

    # Per-tool latency samples and error counts.
    per_tool = {}
    timestamps = []  # epoch millis across every event we can date

    if tool_usage_path:
        for entry in _iter_jsonl(tool_usage_path):
            tool = entry.get("tool")
            tool = tool if isinstance(tool, str) and tool else "<unknown>"
            bucket = per_tool.setdefault(
                tool, {"calls": 0, "errors": 0, "durations": []}
            )
            bucket["calls"] += 1
            if entry.get("ok") is False:
                bucket["errors"] += 1
            duration = _number(entry.get("durationMs"))
            if duration is not None:
                bucket["durations"].append(duration)
            ts = _number(entry.get("timestamp"))
            if ts is not None:
                timestamps.append(ts)

    tokens = {"input": 0.0, "output": 0.0, "cache_read": 0.0,
              "cache_write": 0.0, "total": 0.0}
    request_count = 0
    retry_count = 0
    max_attempt = 0

    if harness_path:
        for entry in _iter_jsonl(harness_path):
            ts = _parse_iso_millis(entry.get("ts"))
            if ts is not None:
                timestamps.append(ts)
            event = entry.get("event")
            if event == "request_retry":
                retry_count += 1
                attempt = _number(entry.get("attempt"))
                if attempt is not None:
                    max_attempt = max(max_attempt, int(attempt))
            elif event == "request_end":
                request_count += 1
                _accumulate_tokens(entry, tokens)

    # Finalize per-tool rows with percentiles.
    tools = []
    for name in sorted(per_tool):
        bucket = per_tool[name]
        durations = sorted(bucket["durations"])
        tools.append({
            "tool": name,
            "calls": bucket["calls"],
            "errors": bucket["errors"],
            "p50_ms": round(percentile(durations, 50), 3),
            "p90_ms": round(percentile(durations, 90), 3),
            "p99_ms": round(percentile(durations, 99), 3),
        })

    total_calls = sum(row["calls"] for row in tools)
    total_errors = sum(row["errors"] for row in tools)

    wall_ms = (max(timestamps) - min(timestamps)) if len(timestamps) >= 2 else 0.0

    return {
        "agent_dir": os.path.abspath(agent_dir),
        "tool_usage_log": tool_usage_path,
        "harness_log": harness_path,
        "tools": tools,
        "total_tool_calls": total_calls,
        "total_tool_errors": total_errors,
        "tokens": {key: int(round(val)) for key, val in tokens.items()},
        "request_count": request_count,
        "retry_count": retry_count,
        "max_attempt": max_attempt,
        "wall_time_ms": int(round(wall_ms)),
    }


def _accumulate_tokens(entry, tokens):
    """Add one request_end event's token fields to the running totals.

    Two producers emit ``request_end`` with different field names:

      - uh-ai event_stream: input_tokens / output_tokens / total_tokens
      - request_timing:     input / output / cache_read / cache_write

    Each event contributes once; whichever field set is present is used.
    """
    usage = entry.get("usage")
    if isinstance(usage, dict):
        tokens["input"] += _number(usage.get("input")) or 0.0
        tokens["output"] += _number(usage.get("output")) or 0.0
        tokens["cache_read"] += _number(usage.get("cacheRead")) or 0.0
        tokens["cache_write"] += _number(usage.get("cacheWrite")) or 0.0
        tokens["total"] += _number(usage.get("totalTokens")) or 0.0
        return

    inp = _number(entry.get("input"))
    out = _number(entry.get("output"))
    cr = _number(entry.get("cache_read"))
    cw = _number(entry.get("cache_write"))
    if inp is not None or out is not None or cr is not None or cw is not None:
        tokens["input"] += inp or 0.0
        tokens["output"] += out or 0.0
        tokens["cache_read"] += cr or 0.0
        tokens["cache_write"] += cw or 0.0
        tokens["total"] += (inp or 0.0) + (out or 0.0) + (cr or 0.0) + (cw or 0.0)
        return

    inp = _number(entry.get("input_tokens"))
    out = _number(entry.get("output_tokens"))
    if inp is not None or out is not None:
        tokens["input"] += inp or 0.0
        tokens["output"] += out or 0.0
        tokens["total"] += _number(entry.get("total_tokens")) or (
            (inp or 0.0) + (out or 0.0)
        )


# --------------------------------------------------------------------------
# Rendering
# --------------------------------------------------------------------------

def render_text(stats):
    lines = []
    lines.append("agent dir: {}".format(stats["agent_dir"]))
    lines.append("")
    lines.append("{:<24} {:>7} {:>7} {:>10} {:>10} {:>10}".format(
        "tool", "calls", "errors", "p50(ms)", "p90(ms)", "p99(ms)"))
    lines.append("-" * 72)
    for row in stats["tools"]:
        lines.append("{:<24} {:>7} {:>7} {:>10.3f} {:>10.3f} {:>10.3f}".format(
            row["tool"], row["calls"], row["errors"],
            row["p50_ms"], row["p90_ms"], row["p99_ms"]))
    lines.append("-" * 72)
    lines.append("{:<24} {:>7} {:>7}".format(
        "TOTAL", stats["total_tool_calls"], stats["total_tool_errors"]))
    lines.append("")
    tok = stats["tokens"]
    lines.append("tokens:")
    lines.append("  input       : {}".format(tok["input"]))
    lines.append("  output      : {}".format(tok["output"]))
    lines.append("  cache read  : {}".format(tok["cache_read"]))
    lines.append("  cache write : {}".format(tok["cache_write"]))
    lines.append("  total       : {}".format(tok["total"]))
    lines.append("")
    lines.append("requests    : {}".format(stats["request_count"]))
    lines.append("retries     : {} (max attempt {})".format(
        stats["retry_count"], stats["max_attempt"]))
    lines.append("wall time   : {:.3f} s".format(stats["wall_time_ms"] / 1000.0))
    return "\n".join(lines)


def main(argv=None):
    parser = argparse.ArgumentParser(
        description="Summarize a worker agent dir (tool-usage + harness logs).")
    parser.add_argument("agent_dir", help="path to the worker agent directory")
    parser.add_argument("--json", action="store_true",
                        help="emit machine-readable JSON instead of text")
    args = parser.parse_args(argv)

    if not os.path.isdir(args.agent_dir):
        parser.error("not a directory: {}".format(args.agent_dir))

    stats = collect(args.agent_dir)

    if not stats["tool_usage_log"] and not stats["harness_log"]:
        sys.stderr.write(
            "warning: no {} or {} found under {}\n".format(
                TOOL_USAGE_NAME, HARNESS_NAME, args.agent_dir))

    if args.json:
        print(json.dumps(stats, indent=2, sort_keys=True))
    else:
        print(render_text(stats))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
