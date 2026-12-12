#!/usr/bin/env python3
"""End-to-end check of the agent-driven compaction FORCING on the real binary:
the passive nudge (45/75/95 % bands on the raw window), the forced turn, and
`/compact` in dynamic mode. A local fake Anthropic Messages API serves the
model (no network).

usage: scripts/unharnessed-dynamic-compaction-forcing-e2e.py <out-dir>

Ways it can fail, each checked below:
 1. the nudge is emitted again at a later boundary inside the same band;
 2. the nudge lands in the JSONL (it must stay ephemeral);
 3. the nudge takes a `mNNNNN` ref (it has no row, so it must stay untagged);
 4. the forced turn is issued at every boundary instead of once per crossing;
 5. a second forced turn is issued while the previous was not honored;
 6. the forced request row is not persisted, or is not visible;
 7. the forced request reveals the consumed percentage;
 8. agent-driven mode still runs the base 45 %/75 % automatic arms;
 9. `/compact` in dynamic mode runs the base summarizer as well;
10. `forceTurn: false` still escalates;
11. with agent-driven OFF nothing changes (the arms and `/compact` still work).

Writes <out-dir>/<case>.out (the command, its exit code and stdout),
<case>.err and <case>-requests.json for every run (UNHARNESSED_BIN picks the
binary, default target/debug/unharnessed). Exits non-zero when a check fails.
"""
import json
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

# The context window the model declares, and the input size the fake reports on
# every reply: the anchored estimate the bands read is that usage plus the
# trailing messages' chars/4.
WINDOW = 6000
INPUT_TOKENS = [4700]
# 4700 / 6000 = 78 % -> the eager (75 %) band.
EAGER = 4700
# 100 / 6000 = 1.7 % -> below every band.
NONE = 100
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


class Provider(BaseHTTPRequestHandler):
    """OpenAI-compatible chat completions, streamed: the fork's only API."""

    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        REQUESTS.append(body)
        text = chunk({"role": "assistant", "content": REPLY})
        done = chunk({}, "stop")
        # `stream_options.include_usage` is on, so the last chunk before
        # [DONE] carries the counts: the anchored estimate the bands read.
        done["usage"] = {"prompt_tokens": INPUT_TOKENS[0], "completion_tokens": 10,
                         "total_tokens": INPUT_TOKENS[0] + 10}
        wire = b"".join(b"data: " + json.dumps(item).encode() + b"\n\n"
                        for item in (text, done)) + b"data: [DONE]\n\n"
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

NUDGE_MARK = "This is an efficiency nudge"
REQUEST_MARK = "Context compaction request (engine-issued, not a new task)"
NUDGE_TYPE = "agent_nudge"
REQUEST_TYPE = "context_compaction_request"


def setup(name, compaction):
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
context_window = {WINDOW}
max_tokens = 1024
cost = {{ input = 0.0, output = 0.0, cache_read = 0.0, cache_write = 0.0 }}
""")
    (agent / "settings.json").write_text(json.dumps({"compaction": compaction}))
    return work


def run(work, label, prompt, resume=True):
    """One `-p --mode json` process; returns (exit code, stdout+stderr)."""
    env = dict(BASE_ENV, UNHARNESSED_AGENT_DIR=str(work / "agent"),
               UNHARNESSED_CODING_AGENT_DIR=str(work / "agent"))
    args = [BIN, "-p", "--mode", "json", "--model", "e2e/e2e-model",
            "--session-dir", str(work / "sessions")]
    if resume:
        args.append("-c")
    args.append(prompt)
    start = len(REQUESTS)
    result = subprocess.run(args, cwd=work, env=env, text=True, capture_output=True,
                            timeout=180, stdin=subprocess.DEVNULL)
    (OUT / f"{label}.out").write_text(f"$ {' '.join(args)}\n# exit {result.returncode}\n{result.stdout}")
    (OUT / f"{label}.err").write_text(result.stderr)
    (OUT / f"{label}-requests.json").write_text(json.dumps(REQUESTS[start:], indent=1))
    return result.returncode, result.stdout + result.stderr, REQUESTS[start:]


def entries(work):
    [session] = (work / "sessions").glob("*.jsonl")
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
check("dynamic: agent-driven mode runs no base compaction", not compactions(work),
      len(compactions(work)))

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

SERVER.shutdown()
print(f"\n{len(FAILED)} failed" if FAILED else "\nall passed")
sys.exit(1 if FAILED else 0)
