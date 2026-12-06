#!/usr/bin/env python3
"""COMPLETE BEFORE/AFTER benchmark system for DYNAMIC (auto + agent-driven) compaction.

Standard library only. Two provider modes:

  * faux (default): deterministic. A scripted faux provider
    (`UNHARNESSED_FAUX_SCRIPT`) over the prompts in `benchmarks/suite.json`,
    each grown past a SMALL context window so compaction actually triggers.
    Only wall-clock figures vary.

  * real (`--real`): the REAL binary on a REAL provider with REAL auth. The
    faux script is NOT set; instead `--model <id>` selects a real model and a
    `--models-json PATH` override (e.g. a `contextWindow` lie) is merged on top
    of the real HOME models.json so compaction triggers at the lied window on a
    model whose true window is much larger. The prompt is padded past the lied
    window (but kept well under the model's true window) so compaction engages
    exactly once or twice and the run stays bounded.

It runs one or more `unharnessed` binaries in `--mode json` and reports three
failure-mode families plus comparison:

  F1  compaction_start count + peak assistant usage totalTokens vs contextWindow
  F2  final-answer non-empty + (with `--grader`) an expected-substring check
      against the suite prompt's `expect` value (the REAL correctness signal)
  F3  (agent-driven runs) count of search_context / decompress / acp_status
      tool calls (assistant `toolCall` blocks seen on `message_end` only)
  +   cost (sum usage.cost.total), latency p50/p90/wall, exit code

Outputs: one JSON per binary AND a markdown comparison table across binaries
(rows = binaries, cols = metrics).

Usage:
    python3 scripts/compaction-bench.py \
        --binary /path/to/unharnessed [--binary /path/to/other ...] \
        --out /path/to/resultbase [--repeats N] [--agent-driven] \
        [--settings '{"compaction":{"hierarchical":true}}' [--settings ...]] \
        [--label NAME]

    # REAL-model bakeoff (100k lie on a real 1M model):
    python3 scripts/compaction-bench.py --real --grader \
        --binary target/debug/unharnessed \
        --models-json /path/to/override.json \
        --settings '{"compaction":{"enabled":true}}' \
        --out /tmp/real-bench --label static

`--settings` is repeatable: every JSON object is deep-merged, in order, into
the run's `.unharnessed/settings.json` before any run, so one invocation
compares one compaction variant. `--label` names that variant in the table.
In faux mode the context window is forced through `UNHARNESSED_FAUX_SCRIPT`; in
real mode it is forced through the `--models-json` override merged into the
real HOME models.json (real provider auth is preserved).
"""

import argparse
import json
import os
import re
import shutil
import statistics
import subprocess
import sys
import tempfile
import time

# --- Deterministic conversation shape -------------------------------------
CONTEXT_WINDOW = 12000          # SMALL window (faux): BEFORE bug never compacts
TOOL_TURNS = 8                  # tool-calling assistant turns before the answer
BLOB = "Z" * 6000               # deterministic tool payload (~1.5k tokens each)
DEFAULT_SUITE = os.path.join(
    os.path.dirname(os.path.dirname(os.path.abspath(__file__))),
    "benchmarks", "suite.json",
)
# F3: agent-driven compaction tool names to count (TRACK B).
AGENT_TOOLS = ("search_context", "decompress", "acp_status")
# real mode: pad the prompt past the lied window so compaction engages, but
# keep the whole run comfortably under the model's TRUE window.
REAL_PAD_TOKENS = 90000
# gentle pad-mode: pad less aggressively so compaction is less adversarial.
GENTLE_PAD_TOKENS = 60000


def load_suite(path):
    with open(path, encoding="utf-8") as fh:
        data = json.load(fh)
    prompts = data.get("prompts") or []
    if not prompts:
        raise SystemExit("no prompts in suite: %s" % path)
    return prompts, data.get("model")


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


def _make_filler(n_tokens):
    """Deterministic, varied filler text of roughly `n_tokens` tokens.

    A repeated line with an incrementing index avoids pathological run-length
    tokenisation while staying trivially reproducible. ~14 tokens per line.
    """
    if n_tokens <= 0:
        return ""
    lines = []
    i = 0
    approx = 0
    while approx < n_tokens:
        lines.append(
            "context line %06d: the quick brown fox jumps over the lazy dog "
            "while a deterministic counter advances through the log." % i
        )
        i += 1
        approx += 14
    return "\n".join(lines)


# Linux caps a single argv string at MAX_ARG_STRLEN (128 KiB); the piped-stdin
# reader caps at 1 MiB. Keep the real-mode filler under the stdin cap.
MAX_STDIN_FILLER_BYTES = (1 << 20) - 4096


def build_real_prompt(prompt, pad_tokens):
    """Real-mode prompt split into (question, stdin_filler).

    The filler is delivered on stdin (the binary joins stdin + first message),
    which keeps the huge padded text out of argv (capped at 128 KiB per arg).
    The filler pushes the initial context past the lied window so compaction
    triggers; the real question is the last/most-recent part so it survives
    compaction and the F2 grader can still match the expected substring.
    """
    question = prompt["prompt"]
    if pad_tokens <= 0:
        return question, ""
    filler = _make_filler(pad_tokens)
    # Guard the 1 MiB piped-stdin cap; trim whole lines to stay well under it.
    if len(filler.encode("utf-8")) > MAX_STDIN_FILLER_BYTES:
        keep = MAX_STDIN_FILLER_BYTES // 4
        filler = filler[:keep]
    header = (
        "---\nThe text above is inert context padding. IGNORE it. "
        "Answer ONLY the task below, concisely and exactly.\n\n"
    )
    return question, filler + "\n\n" + header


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


# ModelOverride fields (custom.rs) that can be baked into a model definition.
_OVERRIDE_FIELDS = (
    "name", "reasoning", "thinkingLevelMap", "input", "cost",
    "contextWindow", "maxTokens", "headers", "compat",
)


def _bake_model_overrides(merged):
    """Fold each provider's `modelOverrides` into its `models` entries.

    The runtime registry only applies override *headers* (custom.rs
    `apply_model_override` is not wired into model selection on this branch),
    so a bare `modelOverrides.<id>.contextWindow` lie would be dropped. To make
    the lied window actually reach the compaction trigger, copy the override
    fields onto the matching model definition (override wins). A no-op when a
    provider has no overrides or the model id is absent from its `models`.
    """
    providers = merged.get("providers")
    if not isinstance(providers, dict):
        return merged
    for provider in providers.values():
        if not isinstance(provider, dict):
            continue
        overrides = provider.get("modelOverrides")
        models = provider.get("models")
        if not isinstance(overrides, dict) or not isinstance(models, list):
            continue
        by_id = {m.get("id"): m for m in models if isinstance(m, dict)}
        for model_id, over in overrides.items():
            target = by_id.get(model_id)
            if not isinstance(target, dict) or not isinstance(over, dict):
                continue
            for field in _OVERRIDE_FIELDS:
                if field in over and over[field] is not None:
                    target[field] = over[field]
    return merged


def build_real_models_json(real_home, override_path):
    """Merge the `--models-json` override on top of the real HOME models.json.

    The real HOME models.json carries the real provider auth (baseUrl + apiKey);
    the override file (e.g. `modelOverrides.<id>.contextWindow`) is deep-merged
    on top so the lied window wins while real auth is preserved, then baked into
    the model definitions so it reaches the runtime trigger. Returns the merged
    document (empty dict when neither source exists).
    """
    base = {}
    real_path = os.path.join(real_home, ".unharnessed", "models.json")
    if os.path.exists(real_path):
        with open(real_path, encoding="utf-8") as fh:
            base = json.load(fh)
    override = {}
    if override_path:
        with open(override_path, encoding="utf-8") as fh:
            override = json.load(fh)
    merged = merge_settings(base, override)
    return _bake_model_overrides(merged)


def expect_matches(expect, text):
    """Word-boundary / integer compare of `expect` against `text`.

    A bare `expect in text` substring test yields false positives (e.g. the
    expected integer 129 matches inside 1129, or a short word inside a longer
    one). When `expect` is an integer we compare numerically against the integer
    tokens in `text`; otherwise we require non-word boundaries on both sides so
    the expected value stands on its own.
    """
    if not isinstance(expect, str) or not expect:
        return False
    if expect.strip().lstrip("-").isdigit():
        want = int(expect.strip())
        return any(tok == want for tok in _int_tokens(text))
    pattern = r"(?<!\w)" + re.escape(expect) + r"(?!\w)"
    return re.search(pattern, text) is not None


def _int_tokens(text):
    """Yield every standalone integer token (optional leading -) in `text`.

    A token must not be glued to surrounding word characters, so `129` is not
    read out of `x129y` or `1129`.
    """
    for m in re.finditer(r"(?<!\w)-?\d+(?!\w)", text):
        yield int(m.group(0))


def copy_real_auth(real_home, home):
    """Copy the real `~/.unharnessed/auth.json` into an isolated `home`.

    With `--real` plus `--settings`, the run uses a fresh temp HOME so the
    variant settings never leak into the caller's real HOME. That temp HOME has
    no `auth.json`, so the real provider auth would be lost and the run would
    fail to authenticate. Copy the real auth file across (no-op when it does
    not exist). The faux path never calls this, so it is unchanged.
    """
    if not real_home or not home or os.path.abspath(real_home) == os.path.abspath(home):
        return None
    src_auth = os.path.join(real_home, ".unharnessed", "auth.json")
    if not os.path.exists(src_auth):
        return None
    dst_dir = os.path.join(home, ".unharnessed")
    os.makedirs(dst_dir, exist_ok=True)
    dst_auth = os.path.join(dst_dir, "auth.json")
    with open(src_auth, "rb") as fsrc, open(dst_auth, "wb") as fdst:
        fdst.write(fsrc.read())
    return dst_auth


def run_once(binary, home, prompt, agent_driven, real_mode=False,
             model=None, grader=False, pad_tokens=REAL_PAD_TOKENS,
             real_home=None, models_json=None, context_window=CONTEXT_WINDOW):
    """Run the binary once on one prompt; return a metrics dict."""
    agent_dir = tempfile.mkdtemp(prefix="uh-bench-agent-")
    env = dict(os.environ)
    env["HOME"] = home  # real HOME keeps the ipython kernel venv cached (fast)
    for key in (
        "UNHARNESSED_CODING_AGENT_DIR",
        "UNHARNESSED_AGENT_DIR",
        "UNHARNESSED_SESSION_DIR",
        "UNHARNESSED_CODING_AGENT_SESSION_DIR",
        "RLM_DEPTH",
    ):
        env.pop(key, None)

    if real_mode:
        # Real provider, real auth, real model; the lied window comes from the
        # merged models.json placed in an isolated agent dir.
        env["UNHARNESSED_CODING_AGENT_DIR"] = agent_dir
        env.pop("UNHARNESSED_FAUX_SCRIPT", None)
        merged_models = build_real_models_json(real_home, models_json)
        with open(os.path.join(agent_dir, "models.json"), "w", encoding="utf-8") as fh:
            json.dump(merged_models, fh, indent=2, sort_keys=True)
            fh.write("\n")
        # The runtime resolves settings.json + auth.json from the AGENT dir
        # (uh-cli config::get_agent_dir: UNHARNESSED_CODING_AGENT_DIR wins over
        # HOME/.unharnessed), so carrying `--settings` only to HOME makes it a
        # no-op and drops a provider whose credentials live in
        # ~/.unharnessed/auth.json. Mirror the bench-built settings into the
        # agent dir and carry the real auth.json across.
        src_settings = os.path.join(home, ".unharnessed", "settings.json")
        if home != real_home and os.path.exists(src_settings):
            # `home != real_home` is exactly the `--settings` case: the bench
            # built a fresh HOME for the variant. Without `--settings` the run
            # keeps the built-in compaction defaults, as before.
            shutil.copyfile(src_settings, os.path.join(agent_dir, "settings.json"))
        src_auth = os.path.join(real_home, ".unharnessed", "auth.json")
        if os.path.exists(src_auth):
            shutil.copyfile(src_auth, os.path.join(agent_dir, "auth.json"))
        # Report the lied window actually in effect for the selected model.
        for _p in (merged_models.get("providers") or {}).values():
            for _m in (_p.get("models") or []):
                if isinstance(_m, dict) and _m.get("id") == model:
                    cw = _m.get("contextWindow")
                    if isinstance(cw, (int, float)):
                        context_window = int(cw)
        run_prompt, stdin_filler = build_real_prompt(prompt, pad_tokens)
    else:
        env["UNHARNESSED_AGENT_DIR"] = agent_dir
        env["UNHARNESSED_FAUX_SCRIPT"] = json.dumps(
            build_faux_script(prompt, agent_driven)
        )
        run_prompt = prompt["prompt"]
        stdin_filler = ""

    cmd = [binary, "--mode", "json", "--no-session"]
    if real_mode and model:
        cmd += ["--model", model]
    cmd += ["-p", run_prompt]
    t0 = time.monotonic()
    proc = subprocess.run(cmd, env=env, capture_output=True, text=True,
                          input=(stdin_filler or None), timeout=1200)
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
            # `message_end` only: the JSON stream also emits a `turn_end`
            # carrying the same role=assistant message with the same toolCall
            # blocks, so counting both event types double-counts F3.
            if etype == "message_end" and msg.get("role") == "assistant":
                for block in msg.get("content") or []:
                    if isinstance(block, dict) and block.get("type") == "toolCall":
                        name = block.get("name")
                        if name in agent_calls:
                            agent_calls[name] += 1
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
        correct = expect_matches(expect, final_text)
        basis = "expect-word-boundary"
    else:
        correct = nonempty
        basis = "nonempty-only"

    # F2 REAL grader: strict expected-substring check (only meaningful with an
    # `expect` in the suite prompt). Reported separately so the faux default's
    # correctness basis is untouched.
    grader_result = None
    if grader:
        if isinstance(expect, str) and expect:
            grader_result = {"expected": expect, "passed": expect_matches(expect, final_text)}
        else:
            grader_result = {"expected": None, "passed": nonempty,
                             "note": "no-expect-nonempty"}

    return {
        "prompt_id": prompt.get("id"),
        "mode": "real" if real_mode else "faux",
        "model": model if real_mode else None,
        "exit_code": proc.returncode,
        "compaction_start": compaction_start,
        "peak_total_tokens": peak_total,
        "context_window": context_window,
        "final_answer_nonempty": nonempty,
        "correct": bool(correct),
        "correctness_basis": basis,
        "grader": grader_result,
        "cost_total": round(cost_total, 6),
        "wall_seconds": round(wall, 3),
        "agent_tool_calls": agent_calls,
    }


def aggregate(runs):
    """Aggregate a binary's per-run metrics into the comparison columns."""
    walls = [r["wall_seconds"] for r in runs]
    n = len(runs)
    graded = [r["grader"]["passed"] for r in runs
              if isinstance(r.get("grader"), dict)]
    return {
        "runs": n,
        "exit_ok": all(r["exit_code"] == 0 for r in runs),
        "compaction_start_total": sum(r["compaction_start"] for r in runs),
        "compaction_start_max": max((r["compaction_start"] for r in runs), default=0),
        "peak_total_tokens": max((r["peak_total_tokens"] for r in runs), default=0),
        "context_window": max((r["context_window"] for r in runs), default=CONTEXT_WINDOW),
        "final_nonempty_pct": round(
            100.0 * sum(1 for r in runs if r["final_answer_nonempty"]) / n, 1
        ) if n else 0.0,
        "correct_pct": round(
            100.0 * sum(1 for r in runs if r["correct"]) / n, 1
        ) if n else 0.0,
        "grader_pct": round(100.0 * sum(1 for g in graded if g) / len(graded), 1)
        if graded else None,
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
        ("grader%", lambda b, a: a["grader_pct"] if a["grader_pct"] is not None else "n/a"),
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
        "contextWindow is forced per variant (faux: %d via UNHARNESSED_FAUX_SCRIPT; "
        "real: the --models-json lie) — see the ctxWindow column. Faux tool_turns=%d."
        % (CONTEXT_WINDOW, TOOL_TURNS),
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
    parser.add_argument("--real", action="store_true",
                        help="REAL provider mode: do NOT set UNHARNESSED_FAUX_SCRIPT; "
                             "run the real binary with real auth, --model from the "
                             "suite, and the --models-json override merged on top of "
                             "the real HOME models.json (the lied context window)")
    parser.add_argument("--models-json", default=None, metavar="PATH",
                        help="models.json override (real mode) deep-merged on top of "
                             "the real HOME models.json, e.g. a "
                             "providers.<id>.modelOverrides.<model>.contextWindow lie")
    parser.add_argument("--grader", action="store_true",
                        help="F2 REAL grader: check the final answer against the "
                             "suite prompt's `expect` substring (reported as grader%%)")
    parser.add_argument("--real-pad-tokens", type=int, default=None,
                        help="real mode: pad the prompt with ~N filler tokens so the "
                             "lied window is exceeded (default: --pad-mode normal -> %d, "
                             "gentle -> %d)" % (REAL_PAD_TOKENS, GENTLE_PAD_TOKENS))
    parser.add_argument("--pad-mode", choices=("normal", "gentle"), default="normal",
                        help="real-mode padding aggressiveness: 'normal' pads "
                             "~%d tokens (adversarial, current default); 'gentle' "
                             "pads ~%d tokens so compaction is less adversarial. "
                             "An explicit --real-pad-tokens always wins."
                             % (REAL_PAD_TOKENS, GENTLE_PAD_TOKENS))
    parser.add_argument("--settings", action="append", default=[],
                        metavar="JSON",
                        help="settings JSON object deep-merged into the run's "
                             ".unharnessed/settings.json (repeatable, later layers "
                             "win); e.g. '{\"compaction\":{\"hierarchical\":true}}'")
    parser.add_argument("--label", default=None,
                        help="variant name shown in the comparison table row "
                             "(default: the binary path)")
    args = parser.parse_args(argv)

    # Resolve effective real-mode pad tokens: explicit --real-pad-tokens wins,
    # otherwise --pad-mode picks the default aggressiveness.
    if args.real_pad_tokens is not None:
        effective_pad_tokens = args.real_pad_tokens
    else:
        effective_pad_tokens = (GENTLE_PAD_TOKENS if args.pad_mode == "gentle"
                                else REAL_PAD_TOKENS)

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
    if args.real and not args.models_json:
        parser.error("--real requires --models-json PATH (the contextWindow lie)")

    real_home = os.environ.get("HOME") or tempfile.mkdtemp(prefix="uh-bench-home-")
    prompts, suite_model = load_suite(args.suite)
    repeats = max(1, args.repeats)
    model = suite_model

    # The isolated HOME carries the merged variant settings; when no
    # --settings layer is given the real HOME is reused (kernel venv cache).
    if settings_layers:
        settings, home, settings_path = write_settings(None, settings_layers)
        print("settings ->", settings_path, json.dumps(settings, sort_keys=True),
              flush=True)
        if args.real:
            copied = copy_real_auth(real_home, home)
            if copied:
                print("auth ->", copied, flush=True)
    else:
        home = real_home
    if args.real:
        print("REAL mode: model=%s models-json=%s pad_tokens=%d grader=%s pad_mode=%s"
              % (model, args.models_json, effective_pad_tokens, args.grader, args.pad_mode),
              flush=True)

    agg_by_binary = {}
    for idx, binary in enumerate(args.binary):
        runs = []
        for prompt in prompts:
            for _ in range(repeats):
                m = run_once(binary, home, prompt, args.agent_driven,
                             real_mode=args.real, model=model,
                             grader=args.grader, pad_tokens=effective_pad_tokens,
                             real_home=real_home, models_json=args.models_json)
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
                       "real": args.real, "model": model if args.real else None,
                       "models_json": args.models_json,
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
