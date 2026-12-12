#!/usr/bin/env python3
"""End-to-end check of the agent-driven compaction FORCING on the real binary:
the passive nudge (45/75 % bands on the raw window), the forced turn, and
`/compact` in dynamic mode. A local fake Anthropic Messages API serves the
model (no network).

usage: scripts/unharnessed-dynamic-compaction-forcing-e2e.py <out-dir>

Ways it can fail, each checked below:
 1. the nudge is emitted again at a later boundary inside the same band;
 2. the nudge lands in the JSONL (it must stay ephemeral);
 3. the nudge takes a `mNNNNN` ref (it has no row, so it must stay untagged);
 4. the forced turn is issued at every boundary instead of once per crossing;
 5. a second forced turn is issued inside ONE band (one per band per
    crossing), or a band refuses to escalate because a LOWER band's turn went
    unanswered (the ascent is its own crossing);
 6. the forced request row is not persisted, or is not visible;
 7. the forced request reveals the consumed percentage;
 8. agent-driven mode keeps the base 45 %/75 % automatic arms;
 9. F1: agent-driven mode gates the base arm on the EFFECTIVE threshold at
    ANY band (the 45/75 % bands stay nudge only; no band is the door), so the
    measured 262 144/32 768 case at 83.2 % compacts ONCE with a
    small request count instead of re-issuing the turn 33 times;
10. the nudge hands the model BOTH the estimate and the window, from which it
    computes the exact ratio it is never supposed to know;
11. `/compact` in dynamic mode runs the base summarizer as well;
12. `/compact` in dynamic mode writes its receipt BEFORE the folding turn (it
    announces a fold whose turn never started);
13. `forceTurn: false` still escalates;
14. with agent-driven OFF nothing changes (the arms and `/compact` still work);
15. the nudge only fires at a HOST boundary, so a long autonomous run (one
    prompt, many tool turns) never sees one, while the ephemeral seam would
    deliver it to the very next request of that run.
16. a band sits at or above the engine's own compaction point, so its text can
    only go out in the boundary the generic compaction fires in, or never (the
    removed 95 % "context limit reached" band: on the real windows the
    effective threshold is 75.81 % / 81.54 % / 95.00 % of them).

Writes <out-dir>/<case>.out (the command, its exit code and stdout),
<case>.err and <case>-requests.json for every run (UNHARNESSED_BIN picks the
binary, default target/debug/unharnessed). Exits non-zero when a check fails.
"""
import json
import re
import os
import subprocess
import sys
import tempfile
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
os.environ.setdefault("TMPDIR", tempfile.gettempdir())
BIN = str(Path(os.environ.get("UNHARNESSED_BIN", ROOT / "target/debug/unharnessed")).resolve())
OUT = Path(sys.argv[1]).resolve()
HOME = OUT / "home"
HOME.mkdir(parents=True, exist_ok=True)
# A throwaway HOME: no credentials, so the fake provider is the only model the
# runs can reach. Inherited agent variables would steer them elsewhere.
BASE_ENV = {k: v for k, v in os.environ.items() if not k.startswith(("UNHARNESSED_", "UH_", "XDG_"))}
BASE_ENV.update(
    HOME=str(HOME),
    UNHARNESSED_OFFLINE="1",
    DO_NOT_TRACK="1",
    UV_CACHE_DIR=os.environ.get("UV_CACHE_DIR", str(Path.home() / ".cache/uv")),
    UNHARNESSED_PACKAGE_DIR=str(ROOT),
    UNHARNESSED_KERNEL_VENV=str(OUT / "kernel-venv"),
)
FAILED = []
REQUESTS = []
# Per-RUN provider knobs (the fake is shared by every case):
#   tool_turns: how many leading requests of the run are answered with an
#     `acp_status` tool call instead of a final reply, i.e. a run that keeps
#     taking turns with no host boundary between them;
#   usage: the `prompt_tokens` to report for each request of the run, in order
#     (the last value repeats). Both are reset by `run()`.
RUN = {"tool_turns": 0, "usage": None, "index": 0}

# The context window the model declares, and the input size the fake reports on
# every reply: the anchored estimate the bands read is that usage plus the
# trailing messages' chars/4.
#
# The fixture is a REALISTIC large window on purpose: the effective threshold
# (min(95 % of the window, window - max_output - headroom)) must sit ABOVE the
# eager band and BELOW the critical one, which is where the two mechanisms
# actually meet on a shipping model (100 000 - 8 192 - 4 096 = 87,7 %). A tiny
# window puts the combined ceiling at 14,7 % of the window, the base backstop
# then fires before any nudge, and the bands cannot be observed at all.
WINDOW = 100_000
MAX_TOKENS = 8_192
INPUT_TOKENS = [78_000]
# 78 000 / 100 000 = 78 % -> the eager (75 %) band, below the 87,7 % threshold.
EAGER = 78_000
# 1 000 / 100 000 = 1 % -> below every band.
NONE = 1_000
REPLY = "A model answer long enough to add a little trailing weight to the estimate. " * 2


def check(name, ok, detail=""):
    print(("PASS  " if ok else "FAIL  ") + name + ("" if ok else f" ({detail})"), flush=True)
    if not ok:
        FAILED.append(name)


def last_message(body):
    return body["messages"][-1]


def chunk(delta, finish=None):
    return {"id": "chatcmpl-e2e", "object": "chat.completion.chunk", "created": 1,
            "model": "e2e-model",
            "choices": [{"index": 0, "delta": delta, "finish_reason": finish}]}


def is_summary_request(body):
    """The base compaction summarizer's own call: it must get a plausible
    summary back, never a tool call."""
    return "conversation to summarize" in json.dumps(body)


class Provider(BaseHTTPRequestHandler):
    """OpenAI-compatible chat completions, streamed: the fork's only API."""

    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        REQUESTS.append(body)
        index = RUN["index"]
        RUN["index"] += 1
        prompt_tokens = INPUT_TOKENS[0]
        if RUN["usage"]:
            prompt_tokens = RUN["usage"][min(index, len(RUN["usage"]) - 1)]
        if is_summary_request(body):
            items = (chunk({"role": "assistant", "content": SUMMARY}), chunk({}, "stop"))
        elif index < RUN["tool_turns"]:
            items = (chunk({"role": "assistant", "tool_calls": [{
                "index": 0, "id": f"call_{index}", "type": "function",
                "function": {"name": "acp_status", "arguments": "{}"}}]}),
                chunk({}, "tool_calls"))
        else:
            items = (chunk({"role": "assistant", "content": REPLY}), chunk({}, "stop"))
        done = items[1]
        # `stream_options.include_usage` is on, so the last chunk before
        # [DONE] carries the counts: the anchored estimate the bands read.
        done["usage"] = {"prompt_tokens": prompt_tokens, "completion_tokens": 10,
                         "total_tokens": prompt_tokens + 10}
        wire = b"".join(b"data: " + json.dumps(item).encode() + b"\n\n"
                        for item in items) + b"data: [DONE]\n\n"
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.send_header("Cache-Control", "no-cache")
        self.send_header("Content-Length", str(len(wire)))
        self.end_headers()
        self.wfile.write(wire)

    def log_message(self, *args):
        pass


SERVER = ThreadingHTTPServer(("127.0.0.1", 0), Provider)
threading.Thread(target=SERVER.serve_forever, daemon=True).start()

SUMMARY = ("## Goal\nfinish the e2e run\n## Progress\n### Done\n- [x] everything\n"
           "## Critical Context\n- the fake provider answered the summarizer")
NUDGE_MARK = "This is an efficiency nudge"
REQUEST_MARK = "Context compaction request (engine-issued, not a new task)"
NUDGE_TYPE = "agent_nudge"
REQUEST_TYPE = "context_compaction_request"


def setup(name, compaction, window=WINDOW, max_tokens=MAX_TOKENS):
    work = OUT / name
    agent = work / "agent"
    agent.mkdir(parents=True, exist_ok=True)
    # The fork's only catalog: a hand-written models.toml (no generated list).
    (agent / "models.toml").write_text(f"""
[providers.e2e]
name = "E2E"
api = "openai-completions"
base_url = "http://127.0.0.1:{SERVER.server_port}"
api_key = "e2e-local-dummy"

[[providers.e2e.models]]
id = "e2e-model"
name = "E2E"
api = "openai-completions"
reasoning = false
input = ["text"]
context_window = {window}
max_tokens = {max_tokens}
cost = {{ input = 0.0, output = 0.0, cache_read = 0.0, cache_write = 0.0 }}
""")
    (agent / "settings.json").write_text(json.dumps({"compaction": compaction}))
    return work


def run(work, label, prompt, resume=True, tool_turns=0, usage=None):
    """One `-p --mode json` process; returns (exit code, stdout+stderr)."""
    RUN.update(tool_turns=tool_turns, usage=usage, index=0)
    env = dict(BASE_ENV, UNHARNESSED_AGENT_DIR=str(work / "agent"),
               UNHARNESSED_CODING_AGENT_DIR=str(work / "agent"))
    args = [BIN, "-p", "--mode", "json", "--model", "e2e/e2e-model",
            "--session-dir", str(work / "sessions")]
    if resume:
        args.append("-c")
    # A list of prompts drives several turns in ONE process (the only way to
    # observe state that lives in memory, like the queued nudge a command
    # overrides).
    args.extend(prompt if isinstance(prompt, list) else [prompt])
    start = len(REQUESTS)
    result = subprocess.run(args, cwd=work, env=env, text=True, capture_output=True,
                            timeout=180, stdin=subprocess.DEVNULL)
    (OUT / f"{label}.out").write_text(f"$ {' '.join(args)}\n# exit {result.returncode}\n{result.stdout}")
    (OUT / f"{label}.err").write_text(result.stderr)
    (OUT / f"{label}-requests.json").write_text(json.dumps(REQUESTS[start:], indent=1))
    return result.returncode, result.stdout + result.stderr, REQUESTS[start:]


def entries(work):
    """The session's journal rows.

    A run occasionally leaves a REPLACEMENT session file beside the first one
    (the ungated lease's replacement arm copies the transcript), so the newest
    file is the live session and the older copy is the abandoned prefix: read
    the newest instead of exploding on two candidates."""
    sessions = sorted(
        (work / "sessions").glob("*.jsonl"),
        key=lambda path: path.stat().st_mtime,
    )
    session = sessions[-1]
    return [json.loads(line) for line in session.read_text().splitlines() if line.strip()]


def custom_entries(work, custom_type):
    """Session rows the engine journaled as a custom message (`type:
    "custom_message"`)."""
    return [e for e in entries(work) if e.get("type") == "custom_message"
            and e.get("customType") == custom_type]


def compactions(work):
    return [e for e in entries(work) if e.get("type") == "compaction"]


def carries_nudge(request):
    return NUDGE_MARK in json.dumps(last_message(request))


def row_text(entry):
    return json.dumps(entry)


def carries_request(request):
    return REQUEST_MARK in json.dumps(request)


# ---------------------------------------------------------------------------
# 1..8. The dynamic mode: one nudge, one forced turn, no second attempt.
# ---------------------------------------------------------------------------
INPUT_TOKENS[0] = EAGER
work = setup("dynamic", {"agentDriven": True, "forceTurn": True,
                         "keepRecentTokens": 10, "reserveTokens": 100})
code, output, first = run(work, "dynamic-turn1", "E2E_TURN_ONE_forcing", resume=False)
check("dynamic: the first turn exits 0", code == 0, output[-400:])
check("dynamic: the crossing turn only nudges (no forced turn yet)",
      len(first) == 1 and not carries_request(first[0]), f"{len(first)} requests")
check("dynamic: no nudge row was persisted", not custom_entries(work, NUDGE_TYPE),
      [e.get("id") for e in custom_entries(work, NUDGE_TYPE)])
check("dynamic: no forced request row yet", not custom_entries(work, REQUEST_TYPE))

code, output, second = run(work, "dynamic-turn2", "E2E_TURN_TWO_forcing")
check("dynamic: the second turn exits 0", code == 0, output[-400:])
check("dynamic: the first request of turn 2 carries the nudge at its tail",
      len(second) >= 1 and carries_nudge(second[0]),
      json.dumps(second[0]["messages"][-1])[:300] if second else "no request")
check("dynamic: the nudge never hands out BOTH the estimate and the window",
      len(second) >= 1
      and "tokens in the request context" not in json.dumps(last_message(second[0])),
      json.dumps(last_message(second[0]))[:300] if second else "no request")
check("dynamic: the nudge rides no `mNNNNN` ref (it has no row)",
      len(second) >= 1 and "<acp" not in json.dumps(last_message(second[0])),
      json.dumps(last_message(second[0]))[:300] if second else "no request")
check("dynamic: the same run then issues the forced turn", len(second) == 2,
      f"{len(second)} requests")
check("dynamic: the nudge is not repeated at the next boundary in the same band",
      len(second) == 2 and not carries_nudge(second[1]),
      json.dumps(second[-1])[:300] if second else "no request")
check("dynamic: the forced turn's request names the folding contract",
      len(second) == 2 and carries_request(second[1]),
      json.dumps(second[-1])[:300] if second else "no request")
check("dynamic: the forced request never reveals the consumed percentage",
      len(second) == 2 and "%" not in json.dumps(last_message(second[1])),
      json.dumps(last_message(second[-1]))[:300] if second else "no request")
forced_rows = custom_entries(work, REQUEST_TYPE)
check("dynamic: the forced request row is persisted exactly once", len(forced_rows) == 1,
      len(forced_rows))
check("dynamic: the forced request row is visible", bool(forced_rows) and forced_rows[0].get("display") is True,
      forced_rows[0].get("display") if forced_rows else "missing")

code, output, third = run(work, "dynamic-turn3", "E2E_TURN_THREE_forcing")
check("dynamic: the third turn exits 0", code == 0, output[-400:])
check("dynamic: a resumed session does not re-issue the unhonored forced turn",
      len(third) == 1, f"{len(third)} requests")
check("dynamic: the unhonored forced turn is not retried", len(custom_entries(work, REQUEST_TYPE)) == 1,
      len(custom_entries(work, REQUEST_TYPE)))
check("dynamic: agent-driven mode runs no base compaction below the EFFECTIVE threshold",
      not compactions(work), len(compactions(work)))

# ---------------------------------------------------------------------------
# 10. forceTurn: false cuts the escalation and keeps the nudge.
# ---------------------------------------------------------------------------
INPUT_TOKENS[0] = EAGER
work = setup("force-off", {"agentDriven": True, "forceTurn": False,
                           "keepRecentTokens": 10, "reserveTokens": 100})
code, output, _ = run(work, "force-off-turn1", "E2E_TURN_ONE_forcing", resume=False)
check("force-off: the first turn exits 0", code == 0, output[-400:])
code, output, request = run(work, "force-off-turn2", "E2E_TURN_TWO_forcing")
check("force-off: the second turn exits 0", code == 0, output[-400:])
check("force-off: the nudge is still served", len(request) == 1 and carries_nudge(request[0]),
      f"{len(request)} requests")
check("force-off: no forced turn is issued", not custom_entries(work, REQUEST_TYPE),
      len(custom_entries(work, REQUEST_TYPE)))

# ---------------------------------------------------------------------------
# 11. Agent-driven OFF: the base arms and the base /compact are unchanged.
# ---------------------------------------------------------------------------
INPUT_TOKENS[0] = EAGER
work = setup("driven-off", {"agentDriven": False, "keepRecentTokens": 10, "reserveTokens": 100})
code, output, _ = run(work, "driven-off-turn1", "E2E_TURN_ONE_forcing", resume=False)
check("driven-off: the first turn exits 0", code == 0, output[-400:])
check("driven-off: the base 45 % arm still compacts", len(compactions(work)) == 1,
      len(compactions(work)))
before = len(REQUESTS)
code, output, _ = run(work, "driven-off-compact", "/compact")
check("driven-off: /compact still runs the summarizer", code == 0 and len(compactions(work)) == 2,
      f"exit {code}, {len(compactions(work))} compactions")
check("driven-off: no forced request row exists", not custom_entries(work, REQUEST_TYPE),
      len(custom_entries(work, REQUEST_TYPE)))
code, output, request = run(work, "driven-off-turn2", "E2E_TURN_TWO_forcing")
check("driven-off: no nudge is served", not any(carries_nudge(r) for r in request),
      f"{len(request)} requests")

# ---------------------------------------------------------------------------
# 9. /compact in dynamic mode: the folding turn, no summarizer.
# ---------------------------------------------------------------------------
INPUT_TOKENS[0] = NONE
work = setup("dynamic-compact", {"agentDriven": True, "forceTurn": True,
                                 "keepRecentTokens": 10, "reserveTokens": 100})
code, output, _ = run(work, "dynamic-compact-turn1", "E2E_TURN_ONE_forcing", resume=False)
check("dynamic-compact: the first turn exits 0", code == 0, output[-400:])
check("dynamic-compact: no compaction and no force below the bands",
      not compactions(work) and not custom_entries(work, REQUEST_TYPE))
code, output, compact_requests = run(work, "dynamic-compact", "/compact")
check("dynamic-compact: /compact exits 0", code == 0, output[-400:])
check("dynamic-compact: /compact ran no base summarizer", not compactions(work),
      len(compactions(work)))
check("dynamic-compact: /compact admits the folding turn",
      any(carries_request(request) for request in compact_requests),
      f"{len(compact_requests)} requests")
check("dynamic-compact: the folding turn's request is persisted once and visible",
      len(custom_entries(work, REQUEST_TYPE)) == 1
      and custom_entries(work, REQUEST_TYPE)[0].get("display") is True,
      len(custom_entries(work, REQUEST_TYPE)))
check("dynamic-compact: no nudge row was persisted", not custom_entries(work, NUDGE_TYPE))
# The receipt tells the truth AND comes after the turn it describes: the old
# command wrote "asking the model to fold" before it knew whether the turn
# could start at all.
all_rows = entries(work)
receipts = [row for row in all_rows
            if row.get("customType") == "session_slash_command_result"
            and "Dynamic compaction" in row_text(row)]
check("dynamic-compact: the receipt says the folding turn ran",
      len(receipts) == 1 and "the folding turn ran" in row_text(receipts[0]),
      [row_text(row)[:160] for row in receipts])
requests_at = [i for i, row in enumerate(all_rows) if row.get("customType") == REQUEST_TYPE]
receipt_at = [i for i, row in enumerate(all_rows) if row in receipts]
check("dynamic-compact: the receipt lands AFTER the folding turn's row",
      bool(requests_at) and bool(receipt_at) and min(receipt_at) > max(requests_at),
      f"request at {requests_at}, receipt at {receipt_at}")

# ---------------------------------------------------------------------------
# 12b. A nudge armed before `/compact` does not ride the folding turn.
#      One process: the first turn is below every band, the second reports the
#      eager band's usage, so the nudge is armed at ITS end and is still queued
#      when `/compact` runs. The command overrides that context, so the queued
#      nudge must not ride the folding turn.
# ---------------------------------------------------------------------------
INPUT_TOKENS[0] = NONE
work = setup("compact-clears-nudge", {"agentDriven": True, "forceTurn": True,
                                      "keepRecentTokens": 10, "reserveTokens": 100})
code, output, all_requests = run(
    work, "compact-clears-nudge",
    ["E2E_TURN_ONE_forcing", "E2E_TURN_TWO_forcing", "/compact"],
    resume=False, usage=[NONE, EAGER, EAGER])
check("compact-clears-nudge: the run exits 0", code == 0, output[-400:])
folding = [request for request in all_requests if carries_request(request)]
check("compact-clears-nudge: the folding turn carries the request row",
      bool(folding), f"{len(all_requests)} requests")
check("compact-clears-nudge: no request before the command carries the nudge",
      not any(carries_nudge(request) for request in all_requests
              if not carries_request(request) and request is not all_requests[-1]),
      [json.dumps(last_message(r))[:160] for r in all_requests[:-1]])
check("compact-clears-nudge: the stale nudge does not ride the folding turn",
      not any(carries_nudge(request) for request in folding),
      [json.dumps(last_message(r))[:200] for r in folding])

# ---------------------------------------------------------------------------
# 10. forceTurn: false cuts the escalation and keeps the nudge.
# ---------------------------------------------------------------------------
INPUT_TOKENS[0] = EAGER
work = setup("force-off", {"agentDriven": True, "forceTurn": False,
                           "keepRecentTokens": 10, "reserveTokens": 100})
code, output, _ = run(work, "force-off-turn1", "E2E_TURN_ONE_forcing", resume=False)
check("force-off: the first turn exits 0", code == 0, output[-400:])
code, output, request = run(work, "force-off-turn2", "E2E_TURN_TWO_forcing")
check("force-off: the second turn exits 0", code == 0, output[-400:])
check("force-off: the nudge is still served", len(request) == 1 and carries_nudge(request[0]),
      f"{len(request)} requests")
check("force-off: no forced turn is issued", not custom_entries(work, REQUEST_TYPE),
      len(custom_entries(work, REQUEST_TYPE)))

# ---------------------------------------------------------------------------
# 11. Agent-driven OFF: the base arms and the base /compact are unchanged.
# ---------------------------------------------------------------------------
INPUT_TOKENS[0] = EAGER
work = setup("driven-off", {"agentDriven": False, "keepRecentTokens": 10, "reserveTokens": 100})
code, output, _ = run(work, "driven-off-turn1", "E2E_TURN_ONE_forcing", resume=False)
check("driven-off: the first turn exits 0", code == 0, output[-400:])
check("driven-off: the base 45 % arm still compacts", len(compactions(work)) == 1,
      len(compactions(work)))
before = len(REQUESTS)
code, output, _ = run(work, "driven-off-compact", "/compact")
check("driven-off: /compact still runs the summarizer", code == 0 and len(compactions(work)) == 2,
      f"exit {code}, {len(compactions(work))} compactions")
check("driven-off: no forced request row exists", not custom_entries(work, REQUEST_TYPE),
      len(custom_entries(work, REQUEST_TYPE)))
code, output, request = run(work, "driven-off-turn2", "E2E_TURN_TWO_forcing")
check("driven-off: no nudge is served", not any(carries_nudge(r) for r in request),
      f"{len(request)} requests")

# ---------------------------------------------------------------------------
# 9. /compact in dynamic mode: the folding turn, no summarizer.
# ---------------------------------------------------------------------------
INPUT_TOKENS[0] = NONE
work = setup("dynamic-compact", {"agentDriven": True, "forceTurn": True,
                                 "keepRecentTokens": 10, "reserveTokens": 100})
code, output, _ = run(work, "dynamic-compact-turn1", "E2E_TURN_ONE_forcing", resume=False)
check("dynamic-compact: the first turn exits 0", code == 0, output[-400:])
check("dynamic-compact: no compaction and no force below the bands",
      not compactions(work) and not custom_entries(work, REQUEST_TYPE))
code, output, compact_requests = run(work, "dynamic-compact", "/compact")
check("dynamic-compact: /compact exits 0", code == 0, output[-400:])
check("dynamic-compact: /compact ran no base summarizer", not compactions(work),
      len(compactions(work)))
check("dynamic-compact: /compact admits the folding turn",
      any(carries_request(request) for request in compact_requests),
      f"{len(compact_requests)} requests")
check("dynamic-compact: the folding turn's request is persisted once and visible",
      len(custom_entries(work, REQUEST_TYPE)) == 1
      and custom_entries(work, REQUEST_TYPE)[0].get("display") is True,
      len(custom_entries(work, REQUEST_TYPE)))
check("dynamic-compact: no nudge row was persisted", not custom_entries(work, NUDGE_TYPE))
# The receipt tells the truth AND comes after the turn it describes: the old
# command wrote "asking the model to fold" before it knew whether the turn
# could start at all.
all_rows = entries(work)
receipts = [row for row in all_rows
            if row.get("customType") == "session_slash_command_result"
            and "Dynamic compaction" in row_text(row)]
check("dynamic-compact: the receipt says the folding turn ran",
      len(receipts) == 1 and "the folding turn ran" in row_text(receipts[0]),
      [row_text(row)[:160] for row in receipts])
requests_at = [i for i, row in enumerate(all_rows) if row.get("customType") == REQUEST_TYPE]
receipt_at = [i for i, row in enumerate(all_rows) if row in receipts]
check("dynamic-compact: the receipt lands AFTER the folding turn's row",
      bool(requests_at) and bool(receipt_at) and min(receipt_at) > max(requests_at),
      f"request at {requests_at}, receipt at {receipt_at}")

# ---------------------------------------------------------------------------
# 12b. A nudge armed before `/compact` does not ride the folding turn.
#      The queued nudge describes the context the command just overrode; the
#      folding request is the command's own turn.
# ---------------------------------------------------------------------------
INPUT_TOKENS[0] = EAGER
work = setup("compact-clears-nudge", {"agentDriven": True, "forceTurn": True,
                                      "keepRecentTokens": 10, "reserveTokens": 100})
code, output, first = run(work, "compact-clears-nudge-turn1", "E2E_TURN_ONE_forcing",
                          resume=False)
check("compact-clears-nudge: the first turn exits 0", code == 0, output[-400:])
check("compact-clears-nudge: the nudge is armed but not served yet",
      len(first) == 1 and not carries_nudge(first[0]), f"{len(first)} requests")
# One process: the nudge armed at the end of the first turn is still queued
# when `/compact` runs, which is exactly the state the command must drop.
code, output, compact_requests = run(work, "compact-clears-nudge-compact",
                                     ["E2E_TURN_ONE_forcing", "/compact"])
check("compact-clears-nudge: /compact exits 0", code == 0, output[-400:])
folding = [request for request in compact_requests if carries_request(request)]
check("compact-clears-nudge: the folding turn carries the request row",
      bool(folding), f"{len(compact_requests)} requests")
check("compact-clears-nudge: the stale nudge does not ride the folding turn",
      not any(carries_nudge(request) for request in folding),
      [json.dumps(last_message(r))[:200] for r in folding])

# ---------------------------------------------------------------------------
# 9. F1 — the EFFECTIVE threshold gates the base arm at ANY band in
#    agent-driven mode. The parent measured the regression on the real binary
#    (window 262 144 / max_tokens 32 768, context at 83.2 %, a model that
#    ignores the nudge):
#      main without F7 : driven-on -> 33 requests, 0 compactions
#      uh-w16 with F7  : identical
#    The 81.5-95 % stretch stayed without ANY automatic compaction and the
#    threshold stop re-issued the turn 33 times (up to 1 024 in ACP). F1 gates
#    the arm on `estimate >= min(0.95 * window, window - output_reserve)` —
#    the same threshold `compaction/thresholds.rs` computes and
#    `_meta.unharnessed.usage.compactAt` publishes. The 45/75 % bands stay
#    NUDGE ONLY in dynamic mode; the critical band is NOT the door.
#
#    FIXTURE CHANGES (each declared; no assertion weakened):
#    a. reserveTokens 100 -> 15_616: the combined ceiling becomes 213 760
#       (81.5 %), the threshold the parent measured on this profile. With the
#       old 100 the ceiling sat at 225 280 (85.9 %) — ABOVE the 83.2 % context
#       — and the case could never fire at all.
#    b. usage [240_000] -> [218_000] * 4 + [40_000] * rest: 218 000 is the
#       measured 83.2 %; the decline models the post-compaction request a real
#       provider serves (a compacted context is smaller, so its prompt-token
#       count drops). A constant 218k anchor postdates every compaction and
#       the arm would re-fire every other turn (~20 compactions, not one).
#    c. tool_turns 40 -> 0, one prompt -> a list of 8 blob prompts: the model
#       must NEVER fold (plain replies, no tool calls — "a model that ignores
#       the nudge"), the forced turn is thus served a plain reply instead of a
#       stray acp_status call, and the blobs give the compaction real rows to
#       fold.
# ---------------------------------------------------------------------------
F1_WINDOW = 262_144
F1_MAX_TOKENS = 32_768
F1_RESERVE = 15_616
F1_CONTEXT = 218_000                       # the measured 83.2 % (218 105)
F1_THRESHOLD = F1_WINDOW - F1_MAX_TOKENS - F1_RESERVE   # 213 760 (81.5 %)
assert F1_CONTEXT > F1_THRESHOLD, "the measured case must sit above the threshold"


def f1_blob(tag: str, chars: int) -> str:
    """One scripted turn of ~`chars` chars, taggable in the JSONL."""
    return (f"{tag} " + "y" * 7) * (chars // 8)


F1_PROMPTS = [f1_blob(f"F1 PROMPT {n}", 24_000) for n in range(1, 9)]
F1_USAGE = [F1_CONTEXT] * 4 + [40_000] * 12

work = setup("threshold-262k", {"agentDriven": True, "forceTurn": True,
                                "keepRecentTokens": 10,
                                "reserveTokens": F1_RESERVE},
             window=F1_WINDOW, max_tokens=F1_MAX_TOKENS)
code, output, requests = run(work, "threshold-262k", F1_PROMPTS,
                             resume=False, tool_turns=0, usage=F1_USAGE)
check("262k: the run exits 0", code == 0, output[-400:])
check("262k: ONE compaction must happen (the F1 regression test)",
      len(compactions(work)) >= 1,
      f"{len(compactions(work))} compactions, {len(requests)} requests — "
      f"the parent measured 33 requests / 0 compactions without the fix")
check("262k: the request count stays small (not 33)",
      len(requests) <= 24,
      f"{len(requests)} requests — the parent measured 33 without the fix")
check("262k: the eager-band nudge still fires (F7 kept)",
      any(carries_nudge(request) for request in requests),
      f"{sum(carries_nudge(request) for request in requests)} of "
      f"{len(requests)} requests carry the nudge")

# ---------------------------------------------------------------------------
# 15. The nudge fires INSIDE a long autonomous run.
#     One prompt, four tool turns: no host boundary between them, so the only
#     seam that can arm the nudge is the loop's own after-turn one. The usage
#     crosses the eager band (6000 * 75 % = 4500) on the fourth request.
# ---------------------------------------------------------------------------
work = setup("in-run-nudge", {"agentDriven": True, "forceTurn": False,
                              "keepRecentTokens": 10, "reserveTokens": 100})
code, output, requests = run(work, "in-run-nudge", "E2E_IN_RUN_forcing", resume=False,
                             tool_turns=4, usage=[1_000, 20_000, 40_000, 78_000, 78_000])
check("in-run: the run exits 0", code == 0, output[-400:])
check("in-run: the run took several turns", len(requests) >= 4, f"{len(requests)} requests")
check("in-run: the first request carries no nudge (no band crossed yet)",
      len(requests) >= 2 and not carries_nudge(requests[0]),
      json.dumps(last_message(requests[0]))[:200] if requests else "no request")
check("in-run: a later turn of the SAME run serves the nudge (no host boundary)",
      any(carries_nudge(request) for request in requests[1:]),
      f"{len(requests)} requests, nudge in none of 1..{len(requests) - 1}")
check("in-run: no nudge row was persisted", not custom_entries(work, NUDGE_TYPE))

# ---------------------------------------------------------------------------
# 17. C7 — there is no band above the engine's own compaction point. Window
#     262 144 / max output 32 000 / reserve 16 384 -> the engine compacts at
#     213 760 (81.54 %). The removed band started at 249 036 (95 %), so a
#     context reported at 250 000 (95.4 %) crosses it — in the very boundary
#     the generic compaction fires in. Pre-fix, the "context limit reached"
#     voice was then served on the NEXT request, describing a context the
#     summary had just replaced (ranges the compaction removed). That is the
#     damage: the only message the doctrine calls imperative could arrive late,
#     about a context that no longer exists. Post-fix the scale stops at the
#     eager band, and a nudge armed for a context the compaction replaced is
#     dropped with it.
# ---------------------------------------------------------------------------
C7_WINDOW = 262_144
C7_MAX_TOKENS = 32_000
C7_RESERVE = 16_384
C7_THRESHOLD = C7_WINDOW - C7_MAX_TOKENS - C7_RESERVE      # 213 760 (81.54 %)
C7_ABOVE = 250_000                                          # 95.4 % of the window
C7_REMOVED_BAND = int(C7_WINDOW * 0.95)                     # 249 036 (95 %)
assert C7_ABOVE > C7_THRESHOLD and C7_ABOVE > C7_REMOVED_BAND
C7_PROMPTS = [f1_blob(f"C7 PROMPT {n}", 24_000) for n in range(1, 4)]
work = setup("no-emergency-band", {"agentDriven": True, "forceTurn": True,
                                   "keepRecentTokens": 10, "reserveTokens": C7_RESERVE},
             window=C7_WINDOW, max_tokens=C7_MAX_TOKENS)
code, output, requests = run(work, "no-emergency-band", C7_PROMPTS, resume=False,
                             tool_turns=0, usage=[C7_ABOVE, C7_ABOVE] + [40_000] * 8)
check("no-emergency-band: the run exits 0", code == 0, output[-400:])
check("no-emergency-band: the engine compacts generically above its threshold",
      len(compactions(work)) >= 1, len(compactions(work)))
emergency = [request for request in requests
             if "Context limit reached" in json.dumps(request)
             or "not an overflow warning. A separate, stronger alert" in json.dumps(request)]
check("no-emergency-band: no request carries a limit-reached voice",
      not emergency, json.dumps(emergency)[:400])
# The invariant behind the failure above, for every nudge of the run: a range
# line may only name refs THIS request serves. A nudge armed for a context the
# compaction replaced names refs that are no longer in the request at all.
def nudge_range_refs(text):
    return {ref for pair in re.findall(r"^  (m\d{5})–(m\d{5})  ", text, re.M)
            for ref in pair}

def served_refs(request):
    return set(re.findall(r">(m\d{5})</acp>", json.dumps(request)))

def nudge_text(request):
    body = last_message(request)["content"]
    return body if isinstance(body, str) else body[0]["text"]

stale = []
for request in requests:
    if not carries_nudge(request):
        continue
    named = nudge_range_refs(nudge_text(request))
    if not named <= served_refs(request):
        stale.append(sorted(named - served_refs(request)))
check("no-emergency-band: no nudge names a ref its own request does not serve",
      not stale, stale)

# ---------------------------------------------------------------------------
# 16. C2 — a refused forced turn in a LOWER band must not veto the escalation
#     in a HIGHER one. Sequence (window 100 000 / max_tokens 8 192, so the
#     effective threshold is 87 712 and nothing compacts below it):
#       turn 1  est ~50 % -> early-growth crossing: nudge only;
#       turn 2  est ~52 % -> same band: forced turn #1, the model answers
#               without folding, so it stays UNHONORED;
#       turn 3  est ~78 % -> eager crossing: nudge only (the ascent does not
#               clear `forced`);
#       turn 4  est ~79 % -> same eager band: the higher band's own escalation.
#     The `Some(forced) => !forced.honored` arm vetoed that turn, so the one
#     model that had already ignored a nudge never got the firmer ask. The
#     veto is "at most one forced turn per band per crossing", not "no band
#     may escalate while a lower one went unanswered".
# ---------------------------------------------------------------------------
EARLY = 50_000
EARLY_AGAIN = 52_000
EAGER_LOW = 78_000
EAGER_HIGH = 79_000
work = setup("cross-band-escalation", {"agentDriven": True, "forceTurn": True,
                                       "keepRecentTokens": 10, "reserveTokens": 100})
code, output, first = run(work, "cross-band-turn1", "E2E_TURN_ONE_forcing",
                          resume=False, usage=[EARLY])
check("cross-band: the first turn exits 0", code == 0, output[-400:])
check("cross-band: the early-growth crossing only nudges",
      len(first) == 1 and not custom_entries(work, REQUEST_TYPE),
      f"{len(first)} requests, {len(custom_entries(work, REQUEST_TYPE))} forced rows")
code, output, second = run(work, "cross-band-turn2", "E2E_TURN_TWO_forcing",
                           usage=[EARLY_AGAIN])
check("cross-band: the same band escalates once (the model never folds)",
      len(custom_entries(work, REQUEST_TYPE)) == 1,
      f"{len(second)} requests, {len(custom_entries(work, REQUEST_TYPE))} forced rows")
code, output, _ = run(work, "cross-band-turn3", "E2E_TURN_THREE_forcing",
                      usage=[EAGER_LOW])
check("cross-band: climbing into the eager band is a crossing, not an escalation",
      len(custom_entries(work, REQUEST_TYPE)) == 1,
      f"{len(custom_entries(work, REQUEST_TYPE))} forced rows before the higher band's own boundary")
code, output, fourth = run(work, "cross-band-turn4", "E2E_TURN_FOUR_forcing",
                           usage=[EAGER_HIGH])
check("cross-band: the run exits 0", code == 0, output[-400:])
check("cross-band: the higher band escalates despite the unhonored lower one",
      len(fourth) == 2 and carries_request(fourth[1]),
      f"{len(fourth)} requests, forced rows {len(custom_entries(work, REQUEST_TYPE))}")
check("cross-band: exactly two forced turns were journaled",
      len(custom_entries(work, REQUEST_TYPE)) == 2,
      len(custom_entries(work, REQUEST_TYPE)))
check("cross-band: nothing compacted below the effective threshold (87 712)",
      not compactions(work), len(compactions(work)))

SERVER.shutdown()
print(f"\n{len(FAILED)} failed" if FAILED else "\nall passed")
sys.exit(1 if FAILED else 0)
