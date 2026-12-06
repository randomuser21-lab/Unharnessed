#!/usr/bin/env python3
"""COMPLETE BEFORE/AFTER benchmark system for DYNAMIC (auto + agent-driven) compaction.

Standard library only. Deterministic (fixed faux script, fixed tool payload,
fixed conversation shape); only wall-clock figures vary.

It runs one or more `unharnessed` binaries with a scripted faux provider
(`UNHARNESSED_FAUX_SCRIPT`) over the prompts in `benchmarks/suite.json`, each
grown past a SMALL context window so compaction actually triggers, in
`--mode json`, and reports three failure-mode families plus comparison:

  F1  compaction_start count + peak assistant usage totalTokens vs contextWindow
  F2  final-answer non-empty + a simple per-suite-prompt correctness signal
  F3  (agent-driven runs) count of search_context / decompress / acp_status
      tool calls
  +   cost (sum usage.cost.total), latency p50/p90/wall, exit code

Outputs: one JSON per binary AND a markdown comparison table across binaries
(rows = binaries, cols = metrics).

Usage:
    python3 scripts/compaction-bench.py \
        --binary /path/to/unharnessed [--binary /path/to/other ...] \
        --out /path/to/resultbase [--repeats N] [--agent-driven] \
        [--settings '{"compaction":{"hierarchical":true}}' [--settings ...]] \
        [--label NAME]

`--settings` is repeatable: every JSON object is deep-merged, in order, into
a fresh isolated HOME's `.unharnessed/settings.json` before any run, so one
invocation compares one compaction variant (the BEFORE/AFTER comparison stays
valid per variant). `--label` names that variant in the comparison table.
The context window is still forced through `UNHARNESSED_FAUX_SCRIPT`.
"""

import argparse
import json
import os
import statistics
import subprocess
import sys
import tempfile
import time

# --- Deterministic conversation shape -------------------------------------
CONTEXT_WINDOW = 12000          # SMALL window: BEFORE bug never compacts here
TOOL_TURNS = 8                  # tool-calling assistant turns before the answer
BLOB = "Z" * 6000               # deterministic tool payload (~1.5k tokens each)
DEFAULT_SUITE = os.path.join(
    os.path.dirname(os.path.dirname(os.path.abspath(__file__))),
    "benchmarks", "suite.json",
)
# F3: agent-driven compaction tool names to count (TRACK B).
AGENT_TOOLS = ("search_context", "decompress", "acp_status")


def load_suite(path):
    with open(path, encoding="utf-8") as fh:
        data = json.load(fh)
    prompts = data.get("prompts") or []
    if not prompts:
        raise SystemExit("no prompts in suite: %s" % path)
    return prompts


def build_faux_script(prompt, agent_driven):
    """A fixed, tool-heavy faux script that grows past CONTEXT_WINDOW.

    The tool preamble is what pushes usage past the small window so the
    compaction arms engage. The final scripted answer is the suite prompt's
    `expect` value when present (so F2 correctness proves the answer survived
    compaction) or a fixed non-empty marker otherwise.
    """
    responses = []
    if agent_driven:
        # Exercise the TRACK B agent-driven tools; counts are read back in F3.
        for i in range(TOOL_TURNS):
            name = AGENT_TOOLS[i % len(AGENT_TOOLS)]
            responses.append({
                "content": [{
                    "type": "toolCall",
                    "name": name,
                    "arguments": {"query": BLOB, "range": [i, i + 1]},
                }]
            })
    else:
        for _ in range(TOOL_TURNS):
            responses.append({
                "content": [{
                    "type": "toolCall",
                    "name": "ipython",
                    "arguments": {"code": 'print("' + BLOB + '")'},
                }]
            })
    expect = prompt.get("expect")
    final = expect if isinstance(expect, str) and expect else "FINAL ANSWER"
    responses.append({"text": final})
    return {"contextWindow": CONTEXT_WINDOW, "responses": responses, "repeatLastResponse": True}


def _percentile(values, pct):
    if not values:
        return None
    s = sorted(values)
    if len(s) == 1:
        return round(s[0], 3)
    k = (len(s) - 1) * (pct / 100.0)
    lo = int(k)
    hi = min(lo + 1, len(s) - 1)
    frac = k - lo
    return round(s[lo] + (s[hi] - s[lo]) * frac, 3)


def merge_settings(base, overlay):
    """Deep-merge `overlay` into `base` (dicts recurse, everything else wins).

    `base` is left untouched; a fresh dict is returned.
    """
    out = dict(base)
    for key, value in overlay.items():
        if isinstance(value, dict) and isinstance(out.get(key), dict):
            out[key] = merge_settings(out[key], value)
        else:
            out[key] = value
    return out


def write_settings(home, settings_layers):
    """Write the merged `--settings` layers into `<home>/.unharnessed/settings.json`.

    Returns the merged object. A fresh isolated HOME is created when `home`
    is None, so a variant's settings never leak into the caller's real HOME.
    """
    merged = {}
    for layer in settings_layers:
        merged = merge_settings(merged, layer)
    if home is None:
        home = tempfile.mkdtemp(prefix="uh-bench-home-")
    agent_dir = os.path.join(home, ".unharnessed")
    os.makedirs(agent_dir, exist_ok=True)
    path = os.path.join(agent_dir, "settings.json")
    with open(path, "w", encoding="utf-8") as fh:
        json.dump(merged, fh, indent=2, sort_keys=True)
        fh.write("\n")
    return merged, home, path


def run_once(binary, home, prompt, agent_driven):
    """Run the binary once on one prompt; return a metrics dict."""
    agent_dir = tempfile.mkdtemp(prefix="uh-bench-agent-")
    env = dict(os.environ)
    env["HOME"] = home  # real HOME keeps the ipython kernel venv cached (fast)
    env["UNHARNESSED_AGENT_DIR"] = agent_dir
    env["UNHARNESSED_FAUX_SCRIPT"] = json.dumps(
        build_faux_script(prompt, agent_driven)
    )
    for key in (
        "UNHARNESSED_CODING_AGENT_DIR",
        "UNHARNESSED_SESSION_DIR",
        "UNHARNESSED_CODING_AGENT_SESSION_DIR",
        "RLM_DEPTH",
    ):
        env.pop(key, None)

    cmd = [binary, "--mode", "json", "--no-session", "-p", prompt["prompt"]]
    t0 = time.monotonic()
    proc = subprocess.run(cmd, env=env, capture_output=True, text=True, timeout=600)
    wall = time.monotonic() - t0

    compaction_start = 0
    peak_total = 0
    cost_total = 0.0
    final_text = ""
    saw_final = False
    agent_calls = {name: 0 for name in AGENT_TOOLS}

    for line in proc.stdout.splitlines():
        line = line.strip()
        if not line:
            continue
        try:
            ev = json.loads(line)
        except json.JSONDecodeError:
            continue
        etype = ev.get("type")
        if etype == "compaction_start":
            compaction_start += 1
        msg = ev.get("message")
        if isinstance(msg, dict):
            usage = msg.get("usage")
            if isinstance(usage, dict):
                tt = usage.get("totalTokens")
                if isinstance(tt, (int, float)) and tt > peak_total:
                    peak_total = tt
                cost = usage.get("cost")
                if isinstance(cost, dict):
                    ct = cost.get("total")
                    if isinstance(ct, (int, float)):
                        cost_total += ct
            # Count agent-driven tool calls from assistant toolCall blocks.
            if etype in ("message_end", "turn_end") and msg.get("role") == "assistant":
                for block in msg.get("content") or []:
                    if isinstance(block, dict) and block.get("type") == "toolCall":
                        name = block.get("name")
                        if name in agent_calls:
                            agent_calls[name] += 1
                if etype == "message_end":
                    texts = [
                        b.get("text", "")
                        for b in (msg.get("content") or [])
                        if isinstance(b, dict) and b.get("type") == "text"
                    ]
                    joined = "".join(texts).strip()
                    if joined:
                        final_text = joined
                        saw_final = True

    expect = prompt.get("expect")
    nonempty = bool(saw_final and final_text)
    if isinstance(expect, str) and expect:
        correct = expect in final_text
        basis = "expect-substring"
    else:
        correct = nonempty
        basis = "nonempty-only"

    return {
        "prompt_id": prompt.get("id"),
        "exit_code": proc.returncode,
        "compaction_start": compaction_start,
        "peak_total_tokens": peak_total,
        "context_window": CONTEXT_WINDOW,
        "final_answer_nonempty": nonempty,
        "correct": bool(correct),
        "correctness_basis": basis,
        "cost_total": round(cost_total, 6),
        "wall_seconds": round(wall, 3),
        "agent_tool_calls": agent_calls,
    }


def aggregate(runs):
    """Aggregate a binary's per-run metrics into the comparison columns."""
    walls = [r["wall_seconds"] for r in runs]
    n = len(runs)
    return {
        "runs": n,
        "exit_ok": all(r["exit_code"] == 0 for r in runs),
        "compaction_start_total": sum(r["compaction_start"] for r in runs),
        "compaction_start_max": max((r["compaction_start"] for r in runs), default=0),
        "peak_total_tokens": max((r["peak_total_tokens"] for r in runs), default=0),
        "context_window": CONTEXT_WINDOW,
        "final_nonempty_pct": round(
            100.0 * sum(1 for r in runs if r["final_answer_nonempty"]) / n, 1
        ) if n else 0.0,
        "correct_pct": round(
            100.0 * sum(1 for r in runs if r["correct"]) / n, 1
        ) if n else 0.0,
        "cost_total": round(sum(r["cost_total"] for r in runs), 6),
        "wall_p50": _percentile(walls, 50),
        "wall_p90": _percentile(walls, 90),
        "wall_mean": round(statistics.fmean(walls), 3) if walls else None,
        "agent_search_context": sum(r["agent_tool_calls"]["search_context"] for r in runs),
        "agent_decompress": sum(r["agent_tool_calls"]["decompress"] for r in runs),
        "agent_acp_status": sum(r["agent_tool_calls"]["acp_status"] for r in runs),
    }


def write_markdown(path, binaries, agg_by_binary, labels=None):
    labels = labels or {}
    cols = [
        ("variant", lambda b, a: labels.get(b, b)),
        ("exit_ok", lambda b, a: a["exit_ok"]),
        ("compactions", lambda b, a: a["compaction_start_total"]),
        ("peakTokens", lambda b, a: a["peak_total_tokens"]),
        ("ctxWindow", lambda b, a: a["context_window"]),
        ("finalNonEmpty%", lambda b, a: a["final_nonempty_pct"]),
        ("correct%", lambda b, a: a["correct_pct"]),
        ("costTotal", lambda b, a: a["cost_total"]),
        ("wallP50", lambda b, a: a["wall_p50"]),
        ("wallP90", lambda b, a: a["wall_p90"]),
        ("search_ctx", lambda b, a: a["agent_search_context"]),
        ("decompress", lambda b, a: a["agent_decompress"]),
        ("acp_status", lambda b, a: a["agent_acp_status"]),
    ]
    header = "| " + " | ".join(c[0] for c in cols) + " |"
    sep = "| " + " | ".join("---" for _ in cols) + " |"
    lines = [
        "# Dynamic-compaction benchmark (BEFORE/AFTER comparison)",
        "",
        "Forced contextWindow=%d, tool_turns=%d, deterministic faux provider." % (
            CONTEXT_WINDOW, TOOL_TURNS),
        "",
        header,
        sep,
    ]
    for b in binaries:
        a = agg_by_binary[b]
        row = "| " + " | ".join(str(fn(b, a)) for _, fn in cols) + " |"
        lines.append(row)
    lines.append("")
    with open(path, "w", encoding="utf-8") as fh:
        fh.write("\n".join(lines))
    return "\n".join(lines)


def main(argv=None):
    parser = argparse.ArgumentParser(
        description="Dynamic-compaction BEFORE/AFTER benchmark system",
        formatter_class=argparse.RawDescriptionHelpFormatter,
    )
    parser.add_argument("--binary", action="append", required=True,
                        help="path to an unharnessed binary (repeatable)")
    parser.add_argument("--out", required=True,
                        help="result base path; writes <base>.<i>.json per binary and <base>.md")
    parser.add_argument("--repeats", type=int, default=1,
                        help="repeats per suite prompt (default 1)")
    parser.add_argument("--suite", default=DEFAULT_SUITE,
                        help="suite JSON (default benchmarks/suite.json)")
    parser.add_argument("--agent-driven", action="store_true",
                        help="drive search_context/decompress/acp_status tools (F3)")
    parser.add_argument("--settings", action="append", default=[],
                        metavar="JSON",
                        help="settings JSON object deep-merged into the isolated "
                             "HOME .unharnessed/settings.json (repeatable, "
                             "later layers win); e.g. "
                             "'{\"compaction\":{\"hierarchical\":true}}'")
    parser.add_argument("--label", default=None,
                        help="variant name shown in the comparison table row "
                             "(default: the binary path)")
    args = parser.parse_args(argv)

    settings_layers = []
    for raw in args.settings:
        try:
            layer = json.loads(raw)
        except json.JSONDecodeError as exc:
            parser.error("--settings is not valid JSON: %s" % exc)
        if not isinstance(layer, dict):
            parser.error("--settings must be a JSON object, got %s"
                         % type(layer).__name__)
        settings_layers.append(layer)

    for b in args.binary:
        if not os.path.exists(b):
            parser.error("binary not found: %s" % b)

    # The isolated HOME carries the merged variant settings; when no
    # --settings layer is given the real HOME is reused (kernel venv cache).
    if settings_layers:
        settings, home, settings_path = write_settings(None, settings_layers)
        print("settings ->", settings_path, json.dumps(settings, sort_keys=True),
              flush=True)
    else:
        home = os.environ.get("HOME") or tempfile.mkdtemp(prefix="uh-bench-home-")
    prompts = load_suite(args.suite)
    repeats = max(1, args.repeats)

    agg_by_binary = {}
    for idx, binary in enumerate(args.binary):
        runs = []
        for prompt in prompts:
            for _ in range(repeats):
                m = run_once(binary, home, prompt, args.agent_driven)
                m["binary"] = binary
                m["label"] = args.label or binary
                runs.append(m)
                print(json.dumps(m), flush=True)
        agg = aggregate(runs)
        agg_by_binary[binary] = agg
        out_json = "%s.%d.json" % (args.out, idx)
        out_dir = os.path.dirname(os.path.abspath(out_json))
        if out_dir:
            os.makedirs(out_dir, exist_ok=True)
        with open(out_json, "w", encoding="utf-8") as fh:
            json.dump({"binary": binary, "label": args.label or binary,
                       "settings": settings_layers, "agent_driven": args.agent_driven,
                       "repeats": repeats, "aggregate": agg, "runs": runs},
                      fh, indent=2)
            fh.write("\n")
        print("wrote", out_json)

    labels = {b: (args.label or b) for b in args.binary}
    md = write_markdown(args.out + ".md", args.binary, agg_by_binary, labels)
    print(md)
    print("wrote", args.out + ".md")
    return 0


if __name__ == "__main__":
    sys.exit(main())
